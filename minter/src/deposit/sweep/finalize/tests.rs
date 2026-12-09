use super::credit_finalized_sweeps;
use crate::{
    constants::MAX_CONCURRENT_RPC_CALLS,
    deposit::sweep::deposit_status,
    state::{event::EventType, mutate_state, read_state, reset_state},
    storage::{FailedCreditReason, FinalizedQueue, failed_credit_attempt_count, reset_events},
    test_fixtures::{
        EventsAssert, GetTransactionResult, account, devnet_sweep,
        events::{queue, submit_sweep_to, succeed_transaction},
        init_state,
        runtime::TestCanisterRuntime,
        signature,
    },
};
use cksol_types::{DepositSolId, DepositSolStatus};
use sol_rpc_types::{GetTransactionParams, RpcConfig, RpcSources};
use solana_signature::Signature;
use solana_transaction_status_client_types::{
    EncodedConfirmedTransactionWithStatusMeta, EncodedTransaction, TransactionBinaryEncoding,
};

const FRESH_SWEEP_SIGNATURE_INDEX: usize = 0x80;

#[tokio::test]
async fn should_do_nothing_without_finalized_deposits() {
    setup();

    let run_again = credit_finalized_sweeps(&TestCanisterRuntime::new()).await;

    assert!(!run_again);
    EventsAssert::assert_no_events_recorded();
}

#[tokio::test]
async fn should_ask_for_another_round_only_after_crediting_with_sweeps_left_over() {
    let cases = [
        (
            "the devnet sweep was credited",
            transaction_response(devnet_sweep::derived_outcome()),
            true,
        ),
        (
            "no sweep was credited",
            GetTransactionResult::Consistent(Ok(None)),
            false,
        ),
    ];

    for (name, devnet_sweep_response, expected_run_again) in cases {
        setup();
        finalize_devnet_sweep();
        let mut runtime = TestCanisterRuntime::new()
            .with_increasing_time()
            .add_stub_response(devnet_sweep_response);
        for index in 0..MAX_CONCURRENT_RPC_CALLS {
            finalize_fresh_sweep(index, FRESH_SWEEP_SIGNATURE_INDEX + index);
            if index + 1 < MAX_CONCURRENT_RPC_CALLS {
                runtime = runtime.add_stub_response(GetTransactionResult::Consistent(Ok(None)));
            }
        }

        let run_again = credit_finalized_sweeps(&runtime).await;

        assert_eq!(run_again, expected_run_again, "{name}");
        read_state(|state| {
            let credited = if expected_run_again {
                devnet_sweep::DEPOSITS.len()
            } else {
                0
            };
            assert_eq!(state.deposits().pending_mints().len(), credited, "{name}");
            assert_eq!(
                state.deposits().finalized().len(),
                MAX_CONCURRENT_RPC_CALLS + 1 - usize::from(expected_run_again),
                "{name}"
            );
        });
    }
}

#[tokio::test]
async fn should_credit_the_amount_received_by_the_main_account() {
    setup();
    let sweep_signature = finalize_devnet_sweep();

    credit_finalized_sweeps(&runtime_returning(devnet_sweep::derived_outcome())).await;

    EventsAssert::from_recorded().expect_contains_event_eq(EventType::CreditedSweep {
        signature: sweep_signature,
        amount_received: devnet_sweep::AMOUNT_RECEIVED,
        mints: devnet_sweep::mints(),
    });
    read_state(|state| {
        assert!(state.deposits().finalized().is_empty());
        assert_eq!(
            state.deposits().pending_mints().len(),
            devnet_sweep::DEPOSITS.len()
        );
    });
    for reason in FailedCreditReason::ALL {
        assert_eq!(
            failed_credit_attempt_count(FinalizedQueue::Sol, reason),
            0,
            "{reason:?}"
        );
    }
}

#[tokio::test]
async fn should_keep_deposits_finalized_until_the_outcome_can_be_read() {
    type Response = fn() -> GetTransactionResult;
    let cases: [(&str, Response, FailedCreditReason); 4] = [
        (
            "the transaction is not returned",
            || GetTransactionResult::Consistent(Ok(None)),
            FailedCreditReason::NotFound,
        ),
        (
            "fetching the transaction fails",
            || GetTransactionResult::Inconsistent(vec![]),
            FailedCreditReason::RpcError,
        ),
        (
            "the providers agree on a transaction that cannot be decoded",
            || {
                let mut outcome = devnet_sweep::derived_outcome();
                outcome.transaction.transaction = EncodedTransaction::Binary(
                    "not a transaction".to_string(),
                    TransactionBinaryEncoding::Base64,
                );
                transaction_response(outcome)
            },
            FailedCreditReason::InvalidResponse,
        ),
        (
            "the metadata cannot be read",
            || {
                let mut outcome = devnet_sweep::derived_outcome();
                outcome.transaction.meta = None;
                transaction_response(outcome)
            },
            FailedCreditReason::Unreadable,
        ),
    ];

    for (name, response, expected_reason) in cases {
        setup();
        let sweep_signature = finalize_devnet_sweep();
        let events_before = EventsAssert::from_recorded();
        let counts_before = [
            (FailedCreditReason::NotFound, "not_found"),
            (FailedCreditReason::RpcError, "rpc_error"),
            (FailedCreditReason::InvalidResponse, "invalid_response"),
            (FailedCreditReason::Unreadable, "unreadable"),
            (FailedCreditReason::Mismatch, "mismatch"),
        ]
        .map(|(reason, label)| {
            (
                reason,
                label,
                failed_credit_attempt_count(FinalizedQueue::Sol, reason),
            )
        });
        let runtime = TestCanisterRuntime::new()
            .with_increasing_time()
            .add_stub_response(response());

        credit_finalized_sweeps(&runtime).await;

        assert_eq!(events_before, EventsAssert::from_recorded(), "{name}");
        read_state(|state| {
            assert_eq!(
                state.deposits().finalized().deposit_count(),
                devnet_sweep::DEPOSITS.len(),
                "{name}"
            );
            assert!(state.deposits().pending_mints().is_empty(), "{name}");
            assert!(state.deposits().quarantined().is_empty(), "{name}");
        });
        assert_eq!(
            deposit_status(0),
            DepositSolStatus::Finalized {
                signature: sweep_signature.into()
            },
            "{name}"
        );
        assert_eq!(
            failed_credit_attempt_count(FinalizedQueue::Sol, expected_reason),
            1,
            "{name}"
        );
        let mut encoder = ic_metrics_encoder::MetricsEncoder::new(Vec::new(), 0);
        crate::metrics::encode_failed_credit_metrics(&mut encoder).unwrap();
        let metrics = String::from_utf8(encoder.into_inner()).unwrap();
        for (reason, label, before) in counts_before {
            let count = before + u64::from(reason == expected_reason);
            let expected =
                format!("failed_credit_attempts{{queue=\"sol\",reason=\"{label}\"}} {count} 0");
            assert!(
                metrics.lines().any(|line| line == expected),
                "{name}: missing {expected} in {metrics}"
            );
        }
    }
}

#[tokio::test]
async fn should_quarantine_deposits_if_the_outcome_does_not_match_the_plan() {
    setup();
    let sweep_signature = finalize_devnet_sweep();
    let mut outcome = devnet_sweep::derived_outcome();
    devnet_sweep::set_balances(&mut outcome, devnet_sweep::minter_main_address(), 1, 0);

    credit_finalized_sweeps(&runtime_returning(outcome)).await;

    EventsAssert::from_recorded().expect_contains_event_eq(EventType::QuarantinedSweep {
        signature: sweep_signature,
    });
    read_state(|state| {
        assert!(state.deposits().finalized().is_empty());
        assert!(state.deposits().pending_mints().is_empty());
        assert_eq!(
            state.deposits().quarantined().len(),
            devnet_sweep::DEPOSITS.len()
        );
    });
    assert_eq!(
        deposit_status(0),
        DepositSolStatus::Quarantined {
            signature: sweep_signature.into()
        }
    );
    assert_eq!(
        failed_credit_attempt_count(FinalizedQueue::Sol, FailedCreditReason::Mismatch),
        1
    );
}

#[tokio::test]
async fn should_credit_a_later_sweep_after_a_round_of_unavailable_outcomes() {
    type Response = fn() -> GetTransactionResult;
    let cases: [(&str, Response, FailedCreditReason); 3] = [
        (
            "the transaction is not returned",
            || GetTransactionResult::Consistent(Ok(None)),
            FailedCreditReason::NotFound,
        ),
        (
            "fetching the transaction fails",
            || GetTransactionResult::Inconsistent(vec![]),
            FailedCreditReason::RpcError,
        ),
        (
            "the response belongs to a different sweep",
            // The response belongs to the healthy sweep, not to any blocked sweep.
            || transaction_response(devnet_sweep::derived_outcome()),
            FailedCreditReason::InvalidResponse,
        ),
    ];

    for (name, unavailable, expected_reason) in cases {
        setup();
        let healthy_signature = finalize_devnet_sweep();
        for index in 0..MAX_CONCURRENT_RPC_CALLS {
            finalize_fresh_sweep(index, index);
        }
        let mut first = TestCanisterRuntime::new().with_increasing_time();
        for _ in 0..MAX_CONCURRENT_RPC_CALLS {
            first = first.add_stub_response(unavailable());
        }
        let failed_before = FailedCreditReason::ALL.map(|reason| {
            (
                reason,
                failed_credit_attempt_count(FinalizedQueue::Sol, reason),
            )
        });
        assert!(!credit_finalized_sweeps(&first).await, "{name}");
        let first_calls = first.sent_update_calls();
        assert_eq!(first_calls.len(), MAX_CONCURRENT_RPC_CALLS, "{name}");
        for (reason, before) in failed_before {
            let expected_increase = if reason == expected_reason {
                MAX_CONCURRENT_RPC_CALLS as u64
            } else {
                0
            };
            assert_eq!(
                failed_credit_attempt_count(FinalizedQueue::Sol, reason) - before,
                expected_increase,
                "{name}: {reason:?}"
            );
        }

        let mut second = runtime_returning(devnet_sweep::derived_outcome());
        for _ in 1..MAX_CONCURRENT_RPC_CALLS {
            second = second.add_stub_response(unavailable());
        }
        assert!(credit_finalized_sweeps(&second).await, "{name}");
        assert_eq!(
            second.sent_update_calls().len(),
            MAX_CONCURRENT_RPC_CALLS,
            "{name}"
        );
        assert_eq!(
            second.sent_update_calls()[1..],
            first_calls[..MAX_CONCURRENT_RPC_CALLS - 1],
            "{name}"
        );
        EventsAssert::from_recorded().expect_contains_event_eq(EventType::CreditedSweep {
            signature: healthy_signature,
            amount_received: devnet_sweep::AMOUNT_RECEIVED,
            mints: devnet_sweep::mints(),
        });
        read_state(|state| {
            assert_eq!(state.deposits().finalized().len(), MAX_CONCURRENT_RPC_CALLS);
            assert_eq!(
                state.deposits().pending_mints().len(),
                devnet_sweep::DEPOSITS.len()
            );
            assert!(state.deposits().quarantined().is_empty());
        });

        let mut third = TestCanisterRuntime::new().with_increasing_time();
        for _ in 0..MAX_CONCURRENT_RPC_CALLS {
            third = third.add_stub_response(unavailable());
        }
        assert!(!credit_finalized_sweeps(&third).await, "{name}");
        let expected: Vec<_> = std::iter::once(first_calls.last().unwrap())
            .chain(first_calls[..MAX_CONCURRENT_RPC_CALLS - 1].iter())
            .cloned()
            .collect();
        assert_eq!(third.sent_update_calls(), expected, "{name}");
    }
}

#[tokio::test]
async fn should_wrap_without_duplicates_after_a_mixed_round_shrinks_the_queue() {
    // One sweep returns a valid transaction and is credited; the others remain unavailable.
    // The next round must wrap through the smaller queue and request each remaining sweep once.
    setup();
    // Fill exactly one round, with retryable sweeps sorting on both sides of the healthy one.
    let healthy_signature = finalize_devnet_sweep();
    // Verify the fixture's byte ordering rather than assuming these numeric indices bracket it.
    assert!(signature(MAX_CONCURRENT_RPC_CALLS / 2 - 1) < healthy_signature);
    assert!(healthy_signature < signature(FRESH_SWEEP_SIGNATURE_INDEX));
    for index in 0..MAX_CONCURRENT_RPC_CALLS - 1 {
        finalize_sweep_for_mixed_round(index);
    }
    let signatures = read_state(|state| {
        state
            .deposits()
            .finalized()
            .signatures()
            .copied()
            .collect::<Vec<_>>()
    });
    assert_eq!(signatures.len(), MAX_CONCURRENT_RPC_CALLS);
    // Model a previous round stopping at the smallest key. Selection visits the larger
    // keys first, then wraps to this key last, leaving the cursor here again.
    mutate_state(|state| state.deposit_cursors_mut().finalize.advance(signatures[0]));
    let round: Vec<_> = signatures
        .iter()
        .cycle()
        .skip(1)
        .take(signatures.len())
        .copied()
        .collect();
    let healthy_index = round
        .iter()
        .position(|signature| *signature == healthy_signature)
        .unwrap();
    assert!(healthy_index > 0 && healthy_index + 1 < round.len());

    let requested_signatures = |runtime: &TestCanisterRuntime| {
        runtime
            .sent_update_calls()
            .iter()
            .map(|call| {
                assert_eq!(call.method, "getTransaction");
                let (_, _, params): (RpcSources, Option<RpcConfig>, GetTransactionParams) =
                    call.args();
                Signature::from(params.signature)
            })
            .collect::<Vec<_>>()
    };

    // Stub responses in selection order: only the middle healthy entry settles.
    // The remaining sweeps stay finalized, leaving fewer entries than the round limit.
    let mut first = TestCanisterRuntime::new().with_increasing_time();
    for sweep_signature in &round {
        first = first.add_stub_response(if *sweep_signature == healthy_signature {
            transaction_response(devnet_sweep::derived_outcome())
        } else {
            GetTransactionResult::Consistent(Ok(None))
        });
    }
    assert!(credit_finalized_sweeps(&first).await);
    let first_signatures = requested_signatures(&first);
    assert_eq!(first_signatures.len(), MAX_CONCURRENT_RPC_CALLS);
    assert_eq!(first_signatures, round);
    read_state(|state| {
        assert_eq!(
            state.deposits().finalized().len(),
            MAX_CONCURRENT_RPC_CALLS - 1
        );
        assert_eq!(
            state.deposits().pending_mints().len(),
            devnet_sweep::DEPOSITS.len()
        );
        assert!(state.deposits().quarantined().is_empty());
    });
    EventsAssert::from_recorded().expect_contains_event_eq(EventType::CreditedSweep {
        signature: healthy_signature,
        amount_received: devnet_sweep::AMOUNT_RECEIVED,
        mints: devnet_sweep::mints(),
    });
    let events_before_retry = EventsAssert::from_recorded();

    // The cursor still marks the smallest remaining key. Retrying must visit the larger
    // keys, wrap to that smallest key, and stop before repeating any larger key.
    let mut retry = TestCanisterRuntime::new().with_increasing_time();
    for _ in 0..MAX_CONCURRENT_RPC_CALLS - 1 {
        retry = retry.add_stub_response(GetTransactionResult::Consistent(Ok(None)));
    }
    assert!(!credit_finalized_sweeps(&retry).await);
    // Derive expectations from the planned round, independently of the recorded RPC calls.
    // Comparing the complete signature sequence catches duplicates, omissions, and ordering changes.
    let expected_retry_signatures: Vec<_> = round
        .iter()
        .copied()
        .filter(|signature| *signature != healthy_signature)
        .collect();
    assert_eq!(requested_signatures(&retry), expected_retry_signatures);
    // Unavailable outcomes must leave the event log unchanged on this retry.
    assert_eq!(EventsAssert::from_recorded(), events_before_retry);
}

/// Adds a finalized sweep with a synthetic signature. The first half sort before the
/// devnet sweep and the rest after it, placing the readable outcome mid-round.
fn finalize_sweep_for_mixed_round(index: usize) {
    let signature_index = if index < MAX_CONCURRENT_RPC_CALLS / 2 {
        index
    } else {
        FRESH_SWEEP_SIGNATURE_INDEX + index
    };
    finalize_fresh_sweep(index, signature_index);
}

/// Queues a fresh deposit and finalizes its sweep. Deposit ids start after the devnet
/// fixture's deposits; callers choose the signature index to control queue ordering.
fn finalize_fresh_sweep(index: usize, signature_index: usize) {
    let deposit_id = (devnet_sweep::DEPOSITS.len() + index) as DepositSolId;
    queue(
        deposit_id,
        devnet_sweep::fresh_deposit(account(deposit_id as usize + 1), 25_000_000),
    );
    let sweep_signature = signature(signature_index);
    submit_sweep_to(
        sweep_signature,
        vec![deposit_id],
        devnet_sweep::minter_main_address(),
    );
    succeed_transaction(sweep_signature);
}

fn setup() {
    reset_state();
    reset_events();
    init_state();
    devnet_sweep::init_master_key();
}

/// Queues the deposits of the devnet sweep, submits it and finalizes it.
fn finalize_devnet_sweep() -> Signature {
    let deposits = devnet_sweep::derived_deposits();
    for (deposit_id, deposit) in &deposits {
        queue(*deposit_id, *deposit);
    }
    let sweep_signature = devnet_sweep::transaction_signature();
    submit_sweep_to(
        sweep_signature,
        deposits.iter().map(|(deposit_id, _)| *deposit_id).collect(),
        devnet_sweep::minter_main_address(),
    );
    succeed_transaction(sweep_signature);
    sweep_signature
}

fn runtime_returning(outcome: EncodedConfirmedTransactionWithStatusMeta) -> TestCanisterRuntime {
    TestCanisterRuntime::new()
        .with_increasing_time()
        .add_stub_response(transaction_response(outcome))
}

fn transaction_response(
    outcome: EncodedConfirmedTransactionWithStatusMeta,
) -> GetTransactionResult {
    GetTransactionResult::Consistent(Ok(Some(
        outcome.try_into().expect("failed to convert transaction"),
    )))
}
