use crate::{
    constants::MAX_CONCURRENT_RPC_CALLS,
    queue_cursor::QueueCursor,
    rpc::get_transaction,
    runtime::CanisterRuntime,
    state::{
        Sweep, SweepSettlementError, audit::process_event, event::EventType, mutate_state,
        read_state,
    },
    storage::{FailedCreditReason, record_failed_credit_attempt},
};
use canlog::log;
use cksol_types_internal::log::Priority;
use solana_signature::Signature;
use std::cell::RefCell;

thread_local! {
    static CURSOR: RefCell<QueueCursor<Signature>> = const { RefCell::new(QueueCursor::new()) };
}

#[cfg(any(test, feature = "canbench-rs"))]
pub(super) fn reset_cursor() {
    CURSOR.with(|cursor| cursor.borrow_mut().clear());
}

#[cfg(test)]
mod tests;

/// Credits the deposits of the sweep transactions that have been finalized successfully.
///
/// Each sweep is settled against the plan it was submitted with, so that only an outcome
/// matching exactly what the minter built is credited. A sweep whose outcome cannot be read
/// is left finalized and retried on the next run, while a sweep whose outcome does not match
/// its plan is quarantined instead of credited.
///
/// Returns whether the finalization timer must run again immediately, which is the case
/// only when this round credited or quarantined a sweep and finalized sweeps are left. A
/// round whose fetches all failed is retried at the timer interval instead of in a hot loop.
pub async fn credit_finalized_sweeps<R: CanisterRuntime>(runtime: &R) -> bool {
    let (finalized_count, round): (usize, Vec<(Signature, Sweep)>) = read_state(|state| {
        let finalized = state.deposits().finalized();
        (
            finalized.len(),
            CURSOR
                .with(|cursor| {
                    cursor
                        .borrow()
                        .round(finalized.by_signature(), MAX_CONCURRENT_RPC_CALLS)
                })
                .into_iter()
                .map(|(signature, sweep)| (*signature, sweep.clone()))
                .collect(),
        )
    });
    let Some((last_signature, _)) = round.last() else {
        // Restart from the head when new entries arrive after the queue drains.
        CURSOR.with(|cursor| cursor.borrow_mut().clear());
        return false;
    };
    // Continue past this round even if all its RPC reads fail.
    CURSOR.with(|cursor| cursor.borrow_mut().advance(*last_signature));

    let outcomes = futures::future::join_all(
        round
            .iter()
            .map(|(signature, _)| get_transaction(runtime, *signature)),
    )
    .await;

    let mut settled_count = 0;
    for ((signature, sweep), outcome) in round.into_iter().zip(outcomes) {
        let outcome = match outcome {
            Ok(Some(outcome)) => outcome,
            Ok(None) => {
                log!(
                    Priority::Error,
                    "Finalized sweep {signature} was not returned by getTransaction, retrying later"
                );
                record_failed_credit_attempt(FailedCreditReason::NotFound);
                continue;
            }
            Err(e) if e.is_response_untrustworthy() => {
                log!(
                    Priority::Error,
                    "Failed to fetch finalized sweep {signature}: {e}, retrying later"
                );
                record_failed_credit_attempt(FailedCreditReason::InvalidResponse);
                continue;
            }
            Err(e) => {
                log!(
                    Priority::Info,
                    "Failed to fetch finalized sweep {signature}: {e}, retrying later"
                );
                record_failed_credit_attempt(FailedCreditReason::RpcError);
                continue;
            }
        };
        let event = match sweep.settle(&outcome.transaction, outcome.meta.as_ref()) {
            Ok(settled) => EventType::CreditedSweep {
                signature,
                amount_received: settled.amount_received(),
                mints: settled.into_mints(),
            },
            Err(SweepSettlementError::Unreadable(e)) => {
                log!(
                    Priority::Error,
                    "Could not read the outcome of sweep {signature}: {e}, retrying later"
                );
                record_failed_credit_attempt(FailedCreditReason::Unreadable);
                continue;
            }
            Err(SweepSettlementError::Mismatch(e)) => {
                log!(
                    Priority::Error,
                    "Quarantining the deposits of sweep {signature}: {e}"
                );
                record_failed_credit_attempt(FailedCreditReason::Mismatch);
                EventType::QuarantinedSweep { signature }
            }
        };
        mutate_state(|state| process_event(state, event, runtime));
        settled_count += 1;
    }

    if read_state(|state| state.deposits().finalized().is_empty()) {
        // Restart from the head when new entries arrive after the queue drains.
        CURSOR.with(|cursor| cursor.borrow_mut().clear());
    }
    settled_count > 0 && settled_count < finalized_count
}
