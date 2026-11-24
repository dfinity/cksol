//! Settlement rounds of observed sweeps: selection, fetching, retry classification and events.
use crate::{
    constants::MAX_CONCURRENT_RPC_CALLS,
    queue_cursor::{KeyRange, QueueCursor},
    rpc::{FetchedTransaction, get_transaction},
    runtime::CanisterRuntime,
    state::{State, SweepSettlementError, audit::process_event, event::EventType, mutate_state},
    storage::{FailedCreditReason, record_failed_credit_attempt},
};
use canlog::log;
use cksol_types_internal::log::Priority;
use solana_signature::Signature;

/// The queues of observed sweeps that settle on a timer, each with its own rotation cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FinalizedQueue {
    Sol,
}

impl FinalizedQueue {
    fn record_failed_credit(self, reason: FailedCreditReason) {
        match self {
            Self::Sol => record_failed_credit_attempt(reason),
        }
    }
}

/// Settles matching sweep outcomes and quarantines mismatches. Unreadable outcomes stay queued.
/// Returns whether this round made progress and sweeps are left in the queue.
pub(crate) async fn credit_finalized_sweep_round<
    R: CanisterRuntime,
    S: Clone,
    Q: KeyRange<Signature, S>,
>(
    runtime: &R,
    queue: FinalizedQueue,
    queue_and_cursor: impl Fn(&mut State) -> (&Q, &mut QueueCursor<Signature>),
    settle: impl Fn(Signature, S, &FetchedTransaction) -> Result<EventType, SweepSettlementError>,
    quarantine: impl Fn(Signature) -> EventType,
    label: &str,
) -> bool {
    let (finalized_count, round) = mutate_state(|state| {
        let (finalized, cursor) = queue_and_cursor(state);
        let round: Vec<_> = cursor
            .round(finalized, MAX_CONCURRENT_RPC_CALLS)
            .into_iter()
            .map(|(signature, sweep)| (*signature, sweep.clone()))
            .collect();
        // Continue past this round even if all its RPC reads fail.
        if let Some((last_signature, _)) = round.last() {
            cursor.advance(*last_signature);
        }
        (finalized.len(), round)
    });
    if round.is_empty() {
        return false;
    }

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
                    "Finalized {label} {signature} was not returned by getTransaction, retrying later"
                );
                queue.record_failed_credit(FailedCreditReason::NotFound);
                continue;
            }
            Err(e) if e.is_response_untrustworthy() => {
                log!(
                    Priority::Error,
                    "Failed to fetch finalized {label} {signature}: {e}, retrying later"
                );
                queue.record_failed_credit(FailedCreditReason::InvalidResponse);
                continue;
            }
            Err(e) => {
                log!(
                    Priority::Info,
                    "Failed to fetch finalized {label} {signature}: {e}, retrying later"
                );
                queue.record_failed_credit(FailedCreditReason::RpcError);
                continue;
            }
        };
        let event = match settle(signature, sweep, &outcome) {
            Ok(event) => event,
            Err(SweepSettlementError::Unreadable(e)) => {
                log!(
                    Priority::Error,
                    "Could not read the outcome of {label} {signature}: {e}, retrying later"
                );
                queue.record_failed_credit(FailedCreditReason::Unreadable);
                continue;
            }
            Err(SweepSettlementError::Mismatch(e)) => {
                log!(
                    Priority::Error,
                    "Quarantining the deposits of {label} {signature}: {e}"
                );
                queue.record_failed_credit(FailedCreditReason::Mismatch);
                quarantine(signature)
            }
        };
        mutate_state(|state| process_event(state, event, runtime));
        settled_count += 1;
    }

    mutate_state(|state| {
        let (finalized, cursor) = queue_and_cursor(state);
        if finalized.len() == 0 {
            // Restart from the head when new entries arrive after the queue drains.
            cursor.clear();
        }
    });
    settled_count > 0 && settled_count < finalized_count
}
