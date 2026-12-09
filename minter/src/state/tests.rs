use super::{event::*, *};
use crate::{
    constants::{FEE_PER_SIGNATURE, GET_BALANCE_CYCLES, RENT_EXEMPTION_THRESHOLD},
    rpc::BlockHeight,
    sol_transfer::MAX_SIGNATURES,
    state::{audit::process_event, read_state},
    storage::{RearmOutcome, automatic_deposit_rearm_count},
    test_fixtures::{
        AUTOMATIC_DEPOSIT_FEE, DEPOSIT_SOL_FEE, DEPOSIT_SOL_REQUIRED_CYCLES,
        MINIMUM_DEPOSIT_AMOUNT, MINIMUM_WITHDRAWAL_AMOUNT, WITHDRAWAL_FEE, account, address,
        arb::arb_event,
        deposit_id,
        events::{
            accept_withdrawal, accept_withdrawal_at, create_withdrawal_batch_transaction,
            credit_sweep, expire_transaction, fail_transaction, queue_deposit, submit_sweep,
            submit_withdrawal, submit_withdrawal_batch_transaction, succeed_transaction,
        },
        init_balance, init_schnorr_master_key, init_state, ledger_canister_id, planned_sweep,
        queued_deposit,
        runtime::TestCanisterRuntime,
        signature, sol_rpc_canister_id, valid_init_args,
    },
    utils::insertion_ordered_map::InsertionOrderedMap,
};
use assert_matches::assert_matches;
use cksol_types_internal::{Ed25519KeyName, InitArgs, SolanaNetwork, UpgradeArgs};
use ic_stable_structures::Storable;
use proptest::prelude::*;
use std::borrow::Cow;

proptest! {
    #[test]
    fn event_minicbor_roundtrip(event in arb_event()) {
        let bytes = event.to_bytes();
        let decoded = Event::from_bytes(Cow::Borrowed(&bytes));
        assert_eq!(event, decoded);
    }
}

#[test]
fn should_reset_deposit_cursors_with_state() {
    reset_state();
    init_state();
    mutate_state(|state| {
        state.deposit_cursors_mut().finalize.advance(signature(1));
        state.deposit_cursors_mut().mint.advance(deposit_id(1));
    });
    read_state(|state| assert_ne!(state.deposit_cursors, DepositCursors::default()));

    reset_state();
    init_state();

    read_state(|state| assert_eq!(state.deposit_cursors, DepositCursors::default()));
}

mod cache_minter_public_key {
    use super::*;
    use ic_ed25519::{PocketIcMasterPublicKeyId, PublicKey};

    #[test]
    fn should_ignore_caching_the_same_key_again() {
        let mut state = state();
        let key = schnorr_public_key(1);

        state.cache_minter_public_key(key.clone());
        state.cache_minter_public_key(key.clone());

        assert_eq!(state.minter_public_key(), Some(&key));
    }

    #[test]
    #[should_panic(expected = "BUG: attempt to overwrite the minter public key")]
    fn should_panic_when_caching_a_different_key() {
        let mut state = state();

        state.cache_minter_public_key(schnorr_public_key(1));
        state.cache_minter_public_key(schnorr_public_key(2));
    }

    fn state() -> State {
        State::try_from(valid_init_args()).unwrap()
    }

    fn schnorr_public_key(chain_code_byte: u8) -> SchnorrPublicKey {
        SchnorrPublicKey {
            public_key: PublicKey::pocketic_key(PocketIcMasterPublicKeyId::Key1),
            chain_code: [chain_code_byte; 32],
        }
    }
}

mod minter_public_key_fetched {
    use super::*;
    use crate::{
        state::audit::replay_events,
        test_fixtures::{minter_public_key_fetched_event, schnorr_master_key},
    };

    #[test]
    fn should_make_the_key_available_after_replay() {
        let state = replay_events(vec![
            Event {
                timestamp: 0,
                payload: EventType::Init(valid_init_args()),
            },
            Event {
                timestamp: 1,
                payload: minter_public_key_fetched_event(),
            },
        ]);

        assert_eq!(state.minter_public_key(), Some(&schnorr_master_key()));
    }
}

mod queued_deposits {
    use super::*;
    use crate::state::audit::replay_events;

    #[test]
    fn should_replay_queued_deposits_like_direct_transitions() {
        let queued_at = |deposit_id| 10 * (deposit_id + 1);
        let queued = |deposit_id| Event {
            timestamp: queued_at(deposit_id),
            payload: EventType::QueuedDeposit {
                deposit_id,
                account: queued_deposit(deposit_id).account,
                address: queued_deposit(deposit_id).address,
                balance: queued_deposit(deposit_id).balance,
                deposit_fee: None,
                origin: DepositOrigin::Manual,
            },
        };
        let init = Event {
            timestamp: 0,
            payload: EventType::Init(valid_init_args()),
        };
        let key_fetched = Event {
            timestamp: 0,
            payload: crate::test_fixtures::minter_public_key_fetched_event(),
        };
        let mut expected = State::try_from(valid_init_args()).unwrap();
        expected.cache_minter_public_key(crate::test_fixtures::schnorr_master_key());
        for deposit_id in 0..2 {
            expected.process_queued_deposit(
                deposit_id,
                queued_deposit(deposit_id),
                queued_at(deposit_id),
            );
        }

        let replayed = replay_events([init, key_fetched, queued(0), queued(1)]);

        assert_eq!(replayed, expected);
        assert_eq!(
            replayed.deposits().oldest_in_flight_queued_at(),
            Some(queued_at(0))
        );
    }
}

mod watched_deposit_addresses {
    use super::*;
    use crate::{
        lifecycle::pre_upgrade,
        state::{audit::process_dropped_sweep, watchlist::Watchlist},
        test_fixtures::{
            HOUR_NANOS, MINIMUM_DEPOSIT_AMOUNT, MINUTE_NANOS, REGISTERED_AT, WATCH_WINDOW_NANOS,
            at, flow::deposit::DepositFlow, register, replayed_recorded_log, watch,
        },
    };

    #[test]
    fn should_leave_the_watchlist_when_a_deposit_is_queued() {
        init_state();
        init_schnorr_master_key();
        watch(at(REGISTERED_AT), account(1));
        watch(at(REGISTERED_AT), account(2));

        DepositFlow::queue(account(1), MINIMUM_DEPOSIT_AMOUNT);

        read_state(|s| {
            assert_eq!(s.watchlist().get(at(REGISTERED_AT), &account(1)), None);
            assert!(s.watchlist().get(at(REGISTERED_AT), &account(2)).is_some());
        });
    }

    #[test]
    fn should_restore_the_watchlist_recorded_before_the_upgrade() {
        const DROPPED_AT: u64 = REGISTERED_AT + 2 * MINUTE_NANOS;
        const UPGRADED_AT: u64 = REGISTERED_AT + HOUR_NANOS;
        init_state();
        init_schnorr_master_key();
        watch(at(REGISTERED_AT), account(1));
        mutate_state(|s| {
            s.watchlist_mut()
                .record_scan(at(REGISTERED_AT + MINUTE_NANOS), &account(1))
        });
        let dropped = DepositFlow::queue_automatic(account(2), 20_000_000, AUTOMATIC_DEPOSIT_FEE)
            .sweep(signature(0xAA));
        mutate_state(|state| {
            process_dropped_sweep(
                state,
                EventType::FailedTransaction {
                    signature: dropped.signature,
                },
                &TestCanisterRuntime::new().add_times([DROPPED_AT; 3]),
            )
        });
        let watchlist_before = read_state(|s| s.watchlist().clone());
        assert_eq!(watchlist_before.len(), 2);

        pre_upgrade(TestCanisterRuntime::new().add_times([UPGRADED_AT; 2]));

        let replayed = replayed_recorded_log();
        assert_eq!(replayed.watchlist(), &watchlist_before);
        read_state(|live_state| assert_eq!(&replayed, live_state));
    }

    #[test]
    fn should_restore_nothing_but_expired_entries_when_no_snapshot_was_recorded() {
        const UPGRADED_AGAIN_AT: u64 = REGISTERED_AT + WATCH_WINDOW_NANOS + 1;
        init_state();
        init_schnorr_master_key();
        watch(at(REGISTERED_AT), account(1));
        watch(at(REGISTERED_AT), account(2));
        pre_upgrade(TestCanisterRuntime::new().add_times([REGISTERED_AT; 2]));
        DepositFlow::queue(account(2), MINIMUM_DEPOSIT_AMOUNT);
        mutate_state(|s| s.watchlist_mut().evict_expired(at(UPGRADED_AGAIN_AT)));
        read_state(|s| assert!(s.watchlist().is_empty()));

        pre_upgrade(TestCanisterRuntime::new().add_times([UPGRADED_AGAIN_AT; 2]));

        let mut replayed = replayed_recorded_log();
        assert_eq!(
            replayed
                .watchlist()
                .iter()
                .map(|watched| watched.account)
                .collect::<Vec<_>>(),
            vec![account(1)]
        );
        assert_eq!(replayed.watchlist().live_len(at(UPGRADED_AGAIN_AT)), 0);
        assert_eq!(replayed.watchlist().due(at(UPGRADED_AGAIN_AT)), vec![]);
        let registered_again =
            register(replayed.watchlist_mut(), at(UPGRADED_AGAIN_AT), account(1));
        assert_eq!(
            (registered_again.valid_until, registered_again.scan_count),
            (at(UPGRADED_AGAIN_AT + WATCH_WINDOW_NANOS), 0)
        );
        *replayed.watchlist_mut() = Watchlist::default();
        read_state(|live_state| assert_eq!(&replayed, live_state));
    }
}

mod swept_deposits {
    use super::*;
    use crate::{
        state::{
            audit::{process_dropped_sweep, replay_events},
            reset_state,
            watchlist::{MAX_WATCHED_ADDRESSES, Watchlist},
        },
        storage::{reset_events, with_event_iter},
        test_fixtures::{
            DEFAULT_BLOCK_HEIGHT, REGISTERED_AT, WATCH_WINDOW_NANOS, at,
            events::{credit_sweep, quarantine_sweep, queue_deposits, submit_sweep},
            flow::deposit::{CreditedSweepFlow, DepositFlow, SweepFlow},
            queued_deposit_of, replayed_recorded_log, sweep_message, watch,
        },
    };

    const SWEEP_SIGNATURE_INDEX: usize = 0xAA;

    #[test]
    fn should_move_queued_deposits_to_swept_with_signature_and_received_amount() {
        init_state();
        init_schnorr_master_key();
        let [first, _, third] = queue_deposits();
        let sweep_signature = signature(SWEEP_SIGNATURE_INDEX);

        submit_sweep(sweep_signature, vec![2, 0]);

        read_state(|s| {
            assert_eq!(
                s.deposits().swept().get(&sweep_signature),
                Some(&planned_sweep([(0, first), (2, third)]))
            );
            assert_eq!(s.deposits().queued().keys().collect::<Vec<_>>(), vec![&1]);
            assert_matches!(
                s.submitted_transactions().get(&sweep_signature).unwrap(),
                MinterTransaction::SweepDeposit { .. }
            );
            assert_eq!(s.balance(), 0);
        });
    }

    #[test]
    fn should_finalize_the_sweep_when_the_transaction_succeeds() {
        init_state();
        init_schnorr_master_key();
        let [first, _, third] = queue_deposits();
        let sweep_signature = signature(SWEEP_SIGNATURE_INDEX);
        submit_sweep(sweep_signature, vec![2, 0]);

        succeed_transaction(sweep_signature);

        read_state(|s| {
            assert!(s.submitted_transactions().is_empty());
            assert!(s.deposits().swept().is_empty());
            assert_eq!(
                s.deposits().finalized().get(&sweep_signature),
                Some(&planned_sweep([(0, first), (2, third)]))
            );
            assert_eq!(s.balance(), 0);
        });
    }

    #[test]
    fn should_drop_swept_deposits_when_the_sweep_fails_or_expires() {
        type RecordOutcome = fn(Signature);
        let outcomes: [(&str, RecordOutcome); 2] = [
            ("failed", fail_transaction),
            ("expired", expire_transaction),
        ];
        for (outcome, record_outcome) in outcomes {
            reset_state();
            reset_events();
            init_state();
            init_schnorr_master_key();
            queue_deposits::<3>();
            let sweep_signature = signature(SWEEP_SIGNATURE_INDEX);
            submit_sweep(sweep_signature, vec![2, 0]);

            record_outcome(sweep_signature);

            read_state(|s| {
                assert!(s.submitted_transactions().is_empty(), "{outcome}");
                assert!(s.deposits().swept().is_empty(), "{outcome}");
                assert_eq!(s.deposits().dropped().len(), 2, "{outcome}");
                assert_eq!(s.balance(), 0, "{outcome}");
            });
        }
    }

    #[test]
    fn should_rearm_the_automatic_deposits_of_a_dropped_sweep_without_replaying_the_rearm() {
        const DROPPED_AT: u64 = REGISTERED_AT + WATCH_WINDOW_NANOS + 1;
        let sweep_signature = signature(SWEEP_SIGNATURE_INDEX);
        let drop_events = [
            EventType::FailedTransaction {
                signature: sweep_signature,
            },
            EventType::ExpiredTransaction {
                signature: sweep_signature,
            },
        ];
        for drop_event in drop_events {
            reset_state();
            reset_events();
            init_state();
            init_schnorr_master_key();
            let manual = DepositFlow::queue(account(1), 10_000_000);
            let automatic =
                DepositFlow::queue_automatic(account(2), 20_000_000, AUTOMATIC_DEPOSIT_FEE);
            SweepFlow::of([manual, automatic]).submit(sweep_signature);
            let rearms_before = automatic_deposit_rearm_count(RearmOutcome::Rearmed);

            mutate_state(|state| {
                process_dropped_sweep(
                    state,
                    drop_event.clone(),
                    &TestCanisterRuntime::new().add_times([DROPPED_AT; 3]),
                )
            });

            let rearmed = WatchedAddress {
                account: account(2),
                address: automatic.address,
                valid_until: at(DROPPED_AT + WATCH_WINDOW_NANOS),
                scan_count: 0,
                last_scanned_at: None,
                next_scan_at: Some(at(DROPPED_AT)),
            };
            read_state(|s| {
                assert_eq!(s.deposits().dropped().len(), 2, "{drop_event:?}");
                assert_eq!(
                    s.watchlist().iter().collect::<Vec<_>>(),
                    vec![rearmed],
                    "{drop_event:?}"
                );
                assert_eq!(
                    s.watchlist().due(at(DROPPED_AT)),
                    vec![rearmed],
                    "{drop_event:?}"
                );
            });
            assert_eq!(
                automatic_deposit_rearm_count(RearmOutcome::Rearmed),
                rearms_before + 1,
                "{drop_event:?}"
            );
            assert_eq!(
                automatic_deposit_rearm_count(RearmOutcome::WatchlistFull),
                0,
                "{drop_event:?}"
            );
            let mut live_without_rearm = read_state(State::clone);
            *live_without_rearm.watchlist_mut() = Watchlist::default();
            assert_eq!(
                replayed_recorded_log(),
                live_without_rearm,
                "{drop_event:?}"
            );
        }
    }

    #[test]
    fn should_not_rearm_a_dropped_automatic_deposit_when_the_watchlist_is_full() {
        init_state();
        init_schnorr_master_key();
        let dropped = DepositFlow::queue_automatic(account(0), 20_000_000, AUTOMATIC_DEPOSIT_FEE)
            .sweep(signature(SWEEP_SIGNATURE_INDEX));
        for index in 1..=MAX_WATCHED_ADDRESSES.get() {
            watch(at(REGISTERED_AT), account(index));
        }

        mutate_state(|state| {
            process_dropped_sweep(
                state,
                EventType::FailedTransaction {
                    signature: dropped.signature,
                },
                &TestCanisterRuntime::new().add_times([REGISTERED_AT; 3]),
            )
        });

        read_state(|s| {
            assert_eq!(s.watchlist().get(at(REGISTERED_AT), &account(0)), None);
            assert_eq!(s.watchlist().len(), MAX_WATCHED_ADDRESSES.get());
            assert_eq!(s.deposits().in_flight_id(&account(0)), None);
        });
        assert_eq!(
            automatic_deposit_rearm_count(RearmOutcome::WatchlistFull),
            1
        );
        assert_eq!(automatic_deposit_rearm_count(RearmOutcome::Rearmed), 0);
    }

    #[test]
    fn should_credit_the_balance_with_the_amount_received_by_the_sweep() {
        init_state();
        init_schnorr_master_key();
        let [first, _, third] = queue_deposits();
        let sweep_signature = signature(SWEEP_SIGNATURE_INDEX);
        submit_sweep(sweep_signature, vec![2, 0]);
        succeed_transaction(sweep_signature);
        let amount_received = planned_sweep([(0, first), (2, third)]).expected_received();

        credit_sweep(sweep_signature, amount_received);

        read_state(|s| {
            assert!(s.deposits().finalized().is_empty());
            assert_eq!(
                s.deposits().pending_mints().keys().collect::<Vec<_>>(),
                vec![&0, &2]
            );
            assert_eq!(s.balance(), amount_received);
        });
    }

    #[test]
    #[should_panic(expected = "exceeding the 399 lamports received")]
    fn should_panic_when_the_mints_exceed_the_amount_received() {
        init_state();
        init_schnorr_master_key();
        queue_deposits::<3>();
        let sweep_signature = signature(SWEEP_SIGNATURE_INDEX);
        submit_sweep(sweep_signature, vec![2, 0]);
        succeed_transaction(sweep_signature);

        mutate_state(|s| {
            process_event(
                s,
                EventType::CreditedSweep {
                    signature: sweep_signature,
                    amount_received: 399,
                    mints: vec![
                        CreditedDeposit {
                            deposit_id: 0,
                            amount_to_mint: 100,
                        },
                        CreditedDeposit {
                            deposit_id: 2,
                            amount_to_mint: 300,
                        },
                    ],
                },
                &TestCanisterRuntime::new().add_times([0, 0]),
            )
        });
    }

    #[test]
    #[should_panic(
        expected = "and deposit fees of 2000000 lamports exceeding the 19000000 lamports received"
    )]
    fn should_panic_when_the_mints_and_deposit_fees_exceed_the_amount_received() {
        init_state();
        init_schnorr_master_key();
        let sweep_signature = signature(SWEEP_SIGNATURE_INDEX);
        DepositFlow::queue_automatic(account(1), 20_000_000, AUTOMATIC_DEPOSIT_FEE)
            .sweep(sweep_signature)
            .succeed();

        // The mint of 20,000,000 - 5,000 - 2,000,000 lamports fits the amount received alone.
        credit_sweep(sweep_signature, 19_000_000);
    }

    #[test]
    #[should_panic(
        expected = "with mints of 18446744073708660735 lamports and deposit fees of 2000000 lamports"
    )]
    fn should_panic_when_the_mints_and_deposit_fees_overflow() {
        init_state();
        init_schnorr_master_key();
        let sweep_signature = signature(SWEEP_SIGNATURE_INDEX);
        let sweepable_amount = u64::MAX - RENT_EXEMPTION_THRESHOLD;
        let deposit =
            DepositFlow::queue_automatic(account(1), sweepable_amount, AUTOMATIC_DEPOSIT_FEE);
        deposit.sweep(sweep_signature).succeed();

        mutate_state(|s| {
            process_event(
                s,
                EventType::CreditedSweep {
                    signature: sweep_signature,
                    amount_received: sweepable_amount,
                    // The forged mint ignores the deposit fee, which overflows when added.
                    mints: vec![CreditedDeposit {
                        deposit_id: deposit.deposit_id,
                        amount_to_mint: sweepable_amount,
                    }],
                },
                &TestCanisterRuntime::new().add_times([0, 0]),
            )
        });
    }

    #[test]
    fn should_mint_pending_deposit_without_changing_the_balance() {
        init_state();
        let credited = credit_sweep_of_two_deposits(0);
        let [to_mint, _] = credited.pending_mints();

        to_mint.mint(42);

        read_state(|s| assert_eq!(s.balance(), credited.amount_received));
    }

    #[test]
    fn should_quarantine_pending_mint_without_changing_the_balance() {
        init_state();
        let credited = credit_sweep_of_two_deposits(0);
        let [to_quarantine, _] = credited.pending_mints();

        to_quarantine.quarantine();

        read_state(|s| assert_eq!(s.balance(), credited.amount_received));
    }

    #[test]
    fn should_replay_the_recorded_events_including_created_at_time() {
        const CREDITED_AT: u64 = 1_234_000_000;
        init_state();
        let credited = credit_sweep_of_two_deposits(CREDITED_AT);
        let [to_mint, sibling] = credited.pending_mints();
        to_mint.mint(42);
        // Scheduling positions are not recorded in the event log.
        mutate_state(|state| {
            state
                .deposit_cursors_mut()
                .finalize
                .advance(credited.signature);
            state.deposit_cursors_mut().mint.advance(to_mint.deposit_id);
        });
        let recorded_events: Vec<Event> = with_event_iter(|events| events.collect());

        let replayed = replay_events(
            [
                Event {
                    timestamp: 0,
                    payload: EventType::Init(crate::test_fixtures::init_args_with_nonce_account()),
                },
                Event {
                    timestamp: 0,
                    payload: crate::test_fixtures::minter_public_key_fetched_event(),
                },
            ]
            .into_iter()
            .chain(recorded_events),
        );

        assert_eq!(
            replayed.deposits().pending_mints()[&sibling.deposit_id].created_at_time,
            CREDITED_AT
        );
        assert_eq!(replayed.deposit_cursors, DepositCursors::default());
        let mut live_without_cursors = read_state(State::clone);
        assert_ne!(
            live_without_cursors.deposit_cursors,
            replayed.deposit_cursors
        );
        // Compare event-derived state after removing only the transient cursors on a clone.
        *live_without_cursors.deposit_cursors_mut() = DepositCursors::default();
        assert_eq!(replayed, live_without_cursors);
    }

    #[test]
    fn should_collect_the_automatic_deposit_fees_of_a_credited_sweep() {
        init_state();
        init_schnorr_master_key();
        let manual = DepositFlow::queue(account(1), 10_000_000);
        let first_automatic =
            DepositFlow::queue_automatic(account(2), 20_000_000, AUTOMATIC_DEPOSIT_FEE);
        let second_automatic =
            DepositFlow::queue_automatic(account(3), 30_000_000, AUTOMATIC_DEPOSIT_FEE / 2);
        let finalized = SweepFlow::of([manual, first_automatic, second_automatic])
            .submit(signature(SWEEP_SIGNATURE_INDEX))
            .succeed();
        read_state(|s| assert_eq!(s.collected_automatic_deposit_fees(), 0));

        let credited = finalized.credit();

        assert_eq!(credited.amount_received, 60_000_000 - 3 * FEE_PER_SIGNATURE);
        let [manual_mint, first_mint, second_mint] = credited.pending_mints();
        assert_eq!(manual_mint.amount_to_mint, 10_000_000 - FEE_PER_SIGNATURE);
        assert_eq!(
            first_mint.amount_to_mint,
            20_000_000 - FEE_PER_SIGNATURE - AUTOMATIC_DEPOSIT_FEE
        );
        assert_eq!(
            second_mint.amount_to_mint,
            30_000_000 - FEE_PER_SIGNATURE - AUTOMATIC_DEPOSIT_FEE / 2
        );
        read_state(|s| {
            assert_eq!(
                s.collected_automatic_deposit_fees(),
                AUTOMATIC_DEPOSIT_FEE + AUTOMATIC_DEPOSIT_FEE / 2
            );
            assert_eq!(s.balance(), credited.amount_received);
        });

        let replayed = replayed_recorded_log();
        read_state(|live_state| assert_eq!(&replayed, live_state));
    }

    #[test]
    fn should_not_collect_the_fee_of_a_manual_deposit_as_an_automatic_deposit_fee() {
        init_state();
        init_schnorr_master_key();
        let manual = DepositFlow::queue_deposit(QueuedDeposit {
            deposit_fee: Some(AUTOMATIC_DEPOSIT_FEE),
            ..queued_deposit_of(account(1), 10_000_000)
        });
        let automatic =
            DepositFlow::queue_automatic(account(2), 20_000_000, AUTOMATIC_DEPOSIT_FEE / 2);

        let credited = SweepFlow::of([manual, automatic])
            .submit(signature(SWEEP_SIGNATURE_INDEX))
            .succeed()
            .credit();

        let [manual_mint, _] = credited.pending_mints();
        assert_eq!(
            manual_mint.amount_to_mint,
            10_000_000 - FEE_PER_SIGNATURE - AUTOMATIC_DEPOSIT_FEE
        );
        read_state(|s| {
            assert_eq!(
                s.collected_automatic_deposit_fees(),
                AUTOMATIC_DEPOSIT_FEE / 2
            );
            assert_eq!(s.balance(), credited.amount_received);
        });

        let replayed = replayed_recorded_log();
        read_state(|live_state| assert_eq!(&replayed, live_state));
    }

    fn credit_sweep_of_two_deposits(credited_at: u64) -> CreditedSweepFlow {
        init_schnorr_master_key();
        let deposits = [1, 2].map(|i| DepositFlow::queue(account(i), 1_000_000 * i as u64));
        SweepFlow::of(deposits)
            .submit(signature(SWEEP_SIGNATURE_INDEX))
            .succeed()
            .credit_at(credited_at)
    }

    #[test]
    fn should_quarantine_finalized_deposits_without_crediting_the_balance() {
        init_state();
        init_schnorr_master_key();
        queue_deposits::<3>();
        let sweep_signature = signature(SWEEP_SIGNATURE_INDEX);
        submit_sweep(sweep_signature, vec![2, 0]);
        succeed_transaction(sweep_signature);

        quarantine_sweep(sweep_signature);

        read_state(|s| {
            assert!(s.deposits().finalized().is_empty());
            assert_eq!(s.deposits().quarantined().len(), 2);
            assert_eq!(s.balance(), 0);
        });
    }

    #[test]
    #[should_panic(
        expected = "BUG: a sweep was submitted before the minter public key was recorded"
    )]
    fn should_panic_when_a_sweep_is_submitted_without_the_minter_public_key() {
        let mut state = State::try_from(valid_init_args()).unwrap();

        state.process_transaction_submitted(
            &signature(SWEEP_SIGNATURE_INDEX),
            &sweep_message([(0, queued_deposit(0))]),
            &[Signer::Account(queued_deposit(0).account)],
            &TransactionPurpose::SweepDeposit {
                deposit_ids: vec![0],
                block_height: DEFAULT_BLOCK_HEIGHT,
            },
            0,
        );
    }
}

mod nonce_accounts {
    use super::*;
    use crate::{state::audit::replay_events, test_fixtures::durable_nonce};

    #[test]
    fn should_only_add_a_nonce_account_once_no_incomplete_withdrawal_targets_it() {
        init_state();
        init_balance();
        let destination = address(0);
        let add_destination = || {
            mutate_state(|s| {
                s.upgrade(UpgradeArgs {
                    nonce_accounts_to_add: Some(vec![destination.to_string()]),
                    ..Default::default()
                })
            })
        };

        accept_withdrawal(account(1), 0, MINIMUM_WITHDRAWAL_AMOUNT);
        assert_eq!(
            add_destination(),
            Err(InvalidStateError::NonceAccountIsWithdrawalDestination(
                destination
            ))
        );

        create_withdrawal_batch_transaction(durable_nonce(1), vec![0]);
        assert_eq!(
            add_destination(),
            Err(InvalidStateError::NonceAccountIsWithdrawalDestination(
                destination
            ))
        );

        submit_withdrawal_batch_transaction(signature(1), durable_nonce(1), vec![0]);
        assert_eq!(
            add_destination(),
            Err(InvalidStateError::NonceAccountIsWithdrawalDestination(
                destination
            ))
        );

        succeed_transaction(signature(1));
        add_destination().unwrap();
        assert!(read_state(|s| s
            .nonce_pool_addresses()
            .contains(&destination)));
    }

    #[test]
    fn should_fail_init_with_malformed_nonce_account() {
        let err = State::try_from(InitArgs {
            nonce_accounts: vec!["not-a-base58-address".to_string()],
            ..valid_init_args()
        })
        .unwrap_err();

        assert_matches!(err, InvalidStateError::InvalidNonceAccount(_));
    }

    #[test]
    fn should_add_nonce_accounts_through_upgrades() {
        let mut state = State::try_from(valid_init_args()).unwrap();

        state
            .upgrade(UpgradeArgs {
                nonce_accounts_to_add: Some(vec![nonce_account(1), nonce_account(2)]),
                ..Default::default()
            })
            .unwrap();

        assert_eq!(
            pool_addresses(&state),
            vec![nonce_account(1), nonce_account(2)]
        );
    }

    #[test]
    fn should_replay_nonce_accounts_like_direct_transitions() {
        let init_args = InitArgs {
            nonce_accounts: vec![nonce_account(1)],
            ..valid_init_args()
        };
        let upgrade_args = UpgradeArgs {
            nonce_accounts_to_add: Some(vec![nonce_account(2)]),
            ..Default::default()
        };
        let mut expected = State::try_from(init_args.clone()).unwrap();
        expected.upgrade(upgrade_args.clone()).unwrap();

        let replayed = replay_events([
            Event {
                timestamp: 0,
                payload: EventType::Init(init_args),
            },
            Event {
                timestamp: 1,
                payload: EventType::Upgrade(upgrade_args),
            },
        ]);

        assert_eq!(replayed, expected);
        assert_eq!(
            pool_addresses(&replayed),
            vec![nonce_account(1), nonce_account(2)]
        );
    }

    fn nonce_account(i: usize) -> String {
        address(i).to_string()
    }

    fn pool_addresses(state: &State) -> Vec<String> {
        state
            .nonce_pool_addresses()
            .iter()
            .map(Address::to_string)
            .collect()
    }
}

mod state_validation {
    use super::*;

    #[test]
    fn should_fail_with_invalid_args() {
        // minimum_deposit_amount below the fee of a full sweep + rent exemption threshold
        let maximum_sweep_fee = MAX_SIGNATURES * FEE_PER_SIGNATURE;
        let minimum_required = maximum_sweep_fee + RENT_EXEMPTION_THRESHOLD;
        assert_fails_both(
            InitArgs {
                minimum_deposit_amount: minimum_required - 1,
                ..valid_init_args()
            },
            UpgradeArgs {
                minimum_deposit_amount: Some(minimum_required - 1),
                ..Default::default()
            },
            |e| {
                e == &InvalidStateError::InvalidMinimumDepositAmount {
                    minimum_deposit_amount: minimum_required - 1,
                    maximum_sweep_fee,
                    rent_exemption_threshold: RENT_EXEMPTION_THRESHOLD,
                }
            },
        );
        // minimum_deposit_amount leaves an empty main address below the rent exemption threshold
        let minimum_funding_main_address = 2 * RENT_EXEMPTION_THRESHOLD + FEE_PER_SIGNATURE;
        assert_fails_both(
            InitArgs {
                minimum_deposit_amount: minimum_funding_main_address - 1,
                ..valid_init_args()
            },
            UpgradeArgs {
                minimum_deposit_amount: Some(minimum_funding_main_address - 1),
                ..Default::default()
            },
            |e| {
                e == &InvalidStateError::MinimumDepositAmountLeavesMainAddressBelowRent {
                    minimum_deposit_amount: minimum_funding_main_address - 1,
                    rent_exemption_threshold: RENT_EXEMPTION_THRESHOLD,
                    fee_per_signature: FEE_PER_SIGNATURE,
                }
            },
        );
        // withdrawal_fee exceeds minimum_withdrawal_amount - rent exemption threshold
        assert_fails_both(
            InitArgs {
                withdrawal_fee: MINIMUM_WITHDRAWAL_AMOUNT - RENT_EXEMPTION_THRESHOLD + 1,
                ..valid_init_args()
            },
            UpgradeArgs {
                withdrawal_fee: Some(MINIMUM_WITHDRAWAL_AMOUNT - RENT_EXEMPTION_THRESHOLD + 1),
                ..Default::default()
            },
            |e| matches!(e, InvalidStateError::InvalidMinimumWithdrawalAmount { .. }),
        );
        // minimum_withdrawal_amount below withdrawal_fee + rent exemption threshold
        assert_fails_both(
            InitArgs {
                minimum_withdrawal_amount: WITHDRAWAL_FEE + RENT_EXEMPTION_THRESHOLD - 1,
                ..valid_init_args()
            },
            UpgradeArgs {
                minimum_withdrawal_amount: Some(WITHDRAWAL_FEE + RENT_EXEMPTION_THRESHOLD - 1),
                ..Default::default()
            },
            |e| matches!(e, InvalidStateError::InvalidMinimumWithdrawalAmount { .. }),
        );
        let minimum_required = GET_BALANCE_CYCLES + DEPOSIT_SOL_FEE;
        assert_fails_both(
            InitArgs {
                deposit_sol_required_cycles: (minimum_required - 1) as u64,
                ..valid_init_args()
            },
            UpgradeArgs {
                deposit_sol_required_cycles: Some((minimum_required - 1) as u64),
                ..Default::default()
            },
            |e| {
                e == &InvalidStateError::DepositSolRequiredCyclesTooLow {
                    required_cycles: minimum_required - 1,
                    get_balance_cycles: GET_BALANCE_CYCLES,
                    deposit_sol_fee: DEPOSIT_SOL_FEE,
                }
            },
        );
        let maximum_fee = DEPOSIT_SOL_REQUIRED_CYCLES - GET_BALANCE_CYCLES;
        assert_fails_both(
            InitArgs {
                deposit_sol_fee: (maximum_fee + 1) as u64,
                ..valid_init_args()
            },
            UpgradeArgs {
                deposit_sol_fee: Some((maximum_fee + 1) as u64),
                ..Default::default()
            },
            |e| {
                e == &InvalidStateError::DepositSolRequiredCyclesTooLow {
                    required_cycles: DEPOSIT_SOL_REQUIRED_CYCLES,
                    get_balance_cycles: GET_BALANCE_CYCLES,
                    deposit_sol_fee: maximum_fee + 1,
                }
            },
        );
        let maximum_automatic_deposit_fee =
            MINIMUM_DEPOSIT_AMOUNT - RENT_EXEMPTION_THRESHOLD - FEE_PER_SIGNATURE - 1;
        assert_fails_both(
            InitArgs {
                automatic_deposit_fee: Some(maximum_automatic_deposit_fee + 1),
                ..valid_init_args()
            },
            UpgradeArgs {
                automatic_deposit_fee: Some(maximum_automatic_deposit_fee + 1),
                ..Default::default()
            },
            |e| {
                e == &InvalidStateError::AutomaticDepositFeeTooHigh {
                    automatic_deposit_fee: maximum_automatic_deposit_fee + 1,
                    max_automatic_deposit_fee: maximum_automatic_deposit_fee,
                }
            },
        );
        let minimum_deposit_amount_for_fee =
            AUTOMATIC_DEPOSIT_FEE + RENT_EXEMPTION_THRESHOLD + FEE_PER_SIGNATURE;
        assert_fails_both(
            InitArgs {
                minimum_deposit_amount: minimum_deposit_amount_for_fee,
                ..valid_init_args()
            },
            UpgradeArgs {
                minimum_deposit_amount: Some(minimum_deposit_amount_for_fee),
                ..Default::default()
            },
            |e| matches!(e, InvalidStateError::AutomaticDepositFeeTooHigh { .. }),
        );
    }

    #[test]
    fn should_not_constrain_an_unconfigured_automatic_deposit_fee() {
        let minimum_deposit_amount = 2 * RENT_EXEMPTION_THRESHOLD + FEE_PER_SIGNATURE;

        State::try_from(InitArgs {
            minimum_deposit_amount,
            automatic_deposit_fee: None,
            ..valid_init_args()
        })
        .unwrap();
    }

    #[test]
    fn should_succeed_at_boundary_conditions() {
        // minimum_deposit_amount can equal twice the rent exemption threshold + one signature fee
        let minimum_required = 2 * RENT_EXEMPTION_THRESHOLD + FEE_PER_SIGNATURE;
        let init_args_without_automatic_deposit_fee = InitArgs {
            automatic_deposit_fee: None,
            ..valid_init_args()
        };
        State::try_from(InitArgs {
            minimum_deposit_amount: minimum_required,
            ..init_args_without_automatic_deposit_fee.clone()
        })
        .unwrap();
        State::try_from(init_args_without_automatic_deposit_fee)
            .unwrap()
            .upgrade(UpgradeArgs {
                minimum_deposit_amount: Some(minimum_required),
                ..Default::default()
            })
            .unwrap();
        // minimum_withdrawal_amount can equal withdrawal_fee + rent exemption threshold
        let minimum_required = WITHDRAWAL_FEE + RENT_EXEMPTION_THRESHOLD;
        assert_succeeds_both(
            InitArgs {
                minimum_withdrawal_amount: minimum_required,
                ..valid_init_args()
            },
            UpgradeArgs {
                minimum_withdrawal_amount: Some(minimum_required),
                ..Default::default()
            },
        );
        let minimum_required = GET_BALANCE_CYCLES + DEPOSIT_SOL_FEE;
        assert_succeeds_both(
            InitArgs {
                deposit_sol_required_cycles: minimum_required as u64,
                ..valid_init_args()
            },
            UpgradeArgs {
                deposit_sol_required_cycles: Some(minimum_required as u64),
                ..Default::default()
            },
        );
        let maximum_fee = DEPOSIT_SOL_REQUIRED_CYCLES - GET_BALANCE_CYCLES;
        assert_succeeds_both(
            InitArgs {
                deposit_sol_fee: maximum_fee as u64,
                ..valid_init_args()
            },
            UpgradeArgs {
                deposit_sol_fee: Some(maximum_fee as u64),
                ..Default::default()
            },
        );
        let maximum_automatic_deposit_fee =
            MINIMUM_DEPOSIT_AMOUNT - RENT_EXEMPTION_THRESHOLD - FEE_PER_SIGNATURE - 1;
        assert_succeeds_both(
            InitArgs {
                automatic_deposit_fee: Some(maximum_automatic_deposit_fee),
                ..valid_init_args()
            },
            UpgradeArgs {
                automatic_deposit_fee: Some(maximum_automatic_deposit_fee),
                ..Default::default()
            },
        );
    }

    fn assert_fails_both(
        init_args: InitArgs,
        upgrade_args: UpgradeArgs,
        check: impl Fn(&InvalidStateError) -> bool + Copy,
    ) {
        let err = State::try_from(init_args).unwrap_err();
        assert!(check(&err), "init: unexpected error: {err:?}");
        let mut state = State::try_from(valid_init_args()).unwrap();
        let err = state.upgrade(upgrade_args).unwrap_err();
        assert!(check(&err), "upgrade: unexpected error: {err:?}");
    }

    fn assert_succeeds_both(init_args: InitArgs, upgrade_args: UpgradeArgs) {
        State::try_from(init_args).unwrap();
        let mut state = State::try_from(valid_init_args()).unwrap();
        state.upgrade(upgrade_args).unwrap();
    }
}

mod state_from_init_args {
    use super::*;

    #[test]
    fn should_succeed() {
        let state = State::try_from(valid_init_args()).unwrap();

        assert_eq!(
            state,
            State {
                minter_public_key: None,
                master_key_name: Ed25519KeyName::MainnetProdKey1,
                ledger_canister_id: ledger_canister_id(),
                sol_rpc_canister_id: sol_rpc_canister_id(),
                solana_network: SolanaNetwork::Mainnet,
                deposit_sol_fee: DEPOSIT_SOL_FEE,
                withdrawal_fee: WITHDRAWAL_FEE,
                minimum_withdrawal_amount: MINIMUM_WITHDRAWAL_AMOUNT,
                minimum_deposit_amount: MINIMUM_DEPOSIT_AMOUNT,
                deposit_sol_required_cycles: DEPOSIT_SOL_REQUIRED_CYCLES,
                automatic_deposit_fee: Some(AUTOMATIC_DEPOSIT_FEE),
                collected_automatic_deposit_fees: 0,
                pending_deposit_sol_request_guards: BTreeSet::new(),
                pending_withdrawal_request_guards: BTreeSet::new(),
                deposits: Deposits::default(),
                deposit_cursors: DepositCursors::default(),
                pending_withdrawal_requests: BTreeMap::new(),
                created_withdrawal_requests: BTreeMap::new(),
                sent_withdrawal_requests: BTreeMap::new(),
                successful_withdrawal_requests: BTreeMap::new(),
                failed_withdrawal_requests: BTreeMap::new(),
                submitted_transactions: InsertionOrderedMap::new(),
                created_withdrawal_txs: BTreeMap::new(),
                succeeded_transactions: BTreeSet::new(),
                failed_transactions: InsertionOrderedMap::new(),
                nonce_pool: DurableNoncePool::default(),
                active_tasks: BTreeSet::new(),
                balance: 0,
                supported_spl_tokens: BTreeMap::new(),
                operating_balance: super::operating_balance::OperatingBalance::default(),
                spl_deposits: SplDeposits::default(),
                spl_deposit_consolidation_fee:
                    crate::constants::DEFAULT_SPL_DEPOSIT_CONSOLIDATION_FEE,
                spl_withdrawal_fee: crate::constants::DEFAULT_SPL_WITHDRAWAL_FEE,
                spl_treasury_balances: BTreeMap::new(),
                pending_spl_withdrawal_requests: BTreeMap::new(),
                created_spl_withdrawal_requests: BTreeMap::new(),
                created_spl_withdrawal_txs: BTreeMap::new(),
                sent_spl_withdrawal_requests: BTreeMap::new(),
                successful_spl_withdrawal_requests: BTreeMap::new(),
                failed_spl_withdrawal_requests: BTreeMap::new(),
                pending_spl_withdrawal_reimbursements: BTreeMap::new(),
                completed_spl_withdrawal_reimbursements: BTreeMap::new(),
                quarantined_spl_withdrawal_reimbursements: BTreeMap::new(),
                collected_spl_withdrawal_fees: BTreeMap::new(),
                spl_withdrawals_above_rent_reserve: 0,
                spl_rent_above_reserve: 0,
                spl_withdrawals_halted: false,
                spl_withdrawal_token_burns: BTreeSet::new(),
                rejected_spl_withdrawal_requests: BTreeMap::new(),
                pending_spl_cksol_refunds: BTreeMap::new(),
                completed_spl_cksol_refunds: BTreeMap::new(),
                quarantined_spl_cksol_refunds: BTreeMap::new(),
                pending_deposit_spl_request_guards: BTreeSet::new(),
            }
        );
    }

    #[test]
    fn should_fail_with_invalid_canister_ids() {
        fn assert_init_fails(args: InitArgs, check: impl Fn(&InvalidStateError) -> bool) {
            let err = State::try_from(args).unwrap_err();
            assert!(check(&err), "unexpected error: {err:?}");
        }
        // Anonymous sol_rpc_canister_id
        assert_init_fails(
            InitArgs {
                sol_rpc_canister_id: Principal::anonymous(),
                ..valid_init_args()
            },
            |e| matches!(e, InvalidStateError::InvalidCanisterId(_)),
        );
        // Anonymous ledger_canister_id
        assert_init_fails(
            InitArgs {
                ledger_canister_id: Principal::anonymous(),
                ..valid_init_args()
            },
            |e| matches!(e, InvalidStateError::InvalidCanisterId(_)),
        );
        // Identical canister IDs
        assert_init_fails(
            InitArgs {
                sol_rpc_canister_id: sol_rpc_canister_id(),
                ledger_canister_id: sol_rpc_canister_id(),
                ..valid_init_args()
            },
            |e| matches!(e, InvalidStateError::InvalidCanisterId(_)),
        );
    }
}

mod state_upgrade {
    use super::*;

    fn initial_state() -> State {
        State::try_from(valid_init_args()).unwrap()
    }

    #[test]
    fn should_update_fields() {
        let new_canister_id = Principal::from_slice(&[3_u8; 20]);
        let new_minimum_deposit_amount = MINIMUM_DEPOSIT_AMOUNT * 2;
        let new_minimum_withdrawal_amount = MINIMUM_WITHDRAWAL_AMOUNT * 2;
        let new_withdrawal_fee = WITHDRAWAL_FEE / 2;
        let new_deposit_sol_required_cycles = (DEPOSIT_SOL_REQUIRED_CYCLES * 2) as u64;
        let new_automatic_deposit_fee = AUTOMATIC_DEPOSIT_FEE * 2;

        let mut state = initial_state();
        state
            .upgrade(UpgradeArgs {
                sol_rpc_canister_id: Some(new_canister_id),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(state.sol_rpc_canister_id(), new_canister_id);

        let mut state = initial_state();
        state
            .upgrade(UpgradeArgs {
                ..Default::default()
            })
            .unwrap();

        let mut state = initial_state();
        state
            .upgrade(UpgradeArgs {
                minimum_deposit_amount: Some(new_minimum_deposit_amount),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(state.minimum_deposit_amount(), new_minimum_deposit_amount);

        let mut state = initial_state();
        state
            .upgrade(UpgradeArgs {
                minimum_withdrawal_amount: Some(new_minimum_withdrawal_amount),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            state.minimum_withdrawal_amount(),
            new_minimum_withdrawal_amount
        );

        let mut state = initial_state();
        state
            .upgrade(UpgradeArgs {
                withdrawal_fee: Some(new_withdrawal_fee),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(state.withdrawal_fee(), new_withdrawal_fee);

        let mut state = initial_state();
        state
            .upgrade(UpgradeArgs {
                deposit_sol_required_cycles: Some(new_deposit_sol_required_cycles),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            state.deposit_sol_required_cycles(),
            new_deposit_sol_required_cycles as u128
        );

        let mut state = initial_state();
        state
            .upgrade(UpgradeArgs {
                automatic_deposit_fee: Some(new_automatic_deposit_fee),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            state.automatic_deposit_fee(),
            Some(new_automatic_deposit_fee)
        );
    }

    #[test]
    fn should_keep_the_automatic_deposit_fee_when_the_upgrade_omits_it() {
        let mut state = State::try_from(InitArgs {
            automatic_deposit_fee: None,
            ..valid_init_args()
        })
        .unwrap();
        assert_eq!(state.automatic_deposit_fee(), None);

        state
            .upgrade(UpgradeArgs {
                automatic_deposit_fee: Some(AUTOMATIC_DEPOSIT_FEE),
                ..Default::default()
            })
            .unwrap();
        state.upgrade(UpgradeArgs::default()).unwrap();

        assert_eq!(state.automatic_deposit_fee(), Some(AUTOMATIC_DEPOSIT_FEE));
    }

    #[test]
    fn should_fail_when_sol_rpc_canister_id_is_anonymous() {
        assert_matches!(
            initial_state().upgrade(UpgradeArgs {
                sol_rpc_canister_id: Some(Principal::anonymous()),
                ..Default::default()
            }),
            Err(InvalidStateError::InvalidCanisterId(_))
        );
    }

    // This test ensures the canister state is rolled back after a failed upgrade
    #[test]
    #[should_panic = "InvalidMinimumDepositAmount"]
    fn should_panic_when_upgrade_fails() {
        let mut state = initial_state();
        let new_minimum_deposit_amount = 1;

        process_event(
            &mut state,
            EventType::Upgrade(UpgradeArgs {
                minimum_deposit_amount: Some(new_minimum_deposit_amount),
                ..Default::default()
            }),
            &TestCanisterRuntime::new().add_times([0, 0]),
        );
    }
}

#[test]
fn should_track_balance_through_deposits_withdrawals_and_failures() {
    const DEPOSIT_1: u64 = 500_000_000;
    const DEPOSIT_2: u64 = 300_000_000;
    const DEPOSIT_3: u64 = 200_000_000;
    const WITHDRAWAL_1: u64 = 50_000_000;
    const WITHDRAWAL_2: u64 = 80_000_000;
    const TRANSFER_1: u64 = WITHDRAWAL_1 - WITHDRAWAL_FEE;
    const TRANSFER_2: u64 = WITHDRAWAL_2 - WITHDRAWAL_FEE;

    init_state();
    init_schnorr_master_key();
    assert_eq!(read_state(|s| s.balance()), 0);

    // Queueing and sweeping deposits does not change the balance
    queue_deposit(deposit_id(0), account(1), DEPOSIT_1);
    queue_deposit(deposit_id(1), account(2), DEPOSIT_2);
    submit_sweep(signature(0xAA), vec![deposit_id(0), deposit_id(1)]);
    assert_eq!(read_state(|s| s.balance()), 0);

    // A finalized sweep does not change the balance until it is credited
    succeed_transaction(signature(0xAA));
    assert_eq!(read_state(|s| s.balance()), 0);

    // Crediting the sweep adds the amount received: balance += total_deposits - tx_fee(2 signers)
    let expected = DEPOSIT_1 + DEPOSIT_2 - 2 * FEE_PER_SIGNATURE;
    credit_sweep(signature(0xAA), expected);
    assert_eq!(read_state(|s| s.balance()), expected);

    // Accepting withdrawals does not change the balance
    accept_withdrawal(account(3), 0, WITHDRAWAL_1);
    accept_withdrawal(account(4), 1, WITHDRAWAL_2);
    assert_eq!(read_state(|s| s.balance()), expected);

    // Creating a withdrawal transaction (1 signature): balance -= total_transfers + tx_fee
    submit_withdrawal(signature(0xBB), vec![0, 1]);
    let expected = expected - TRANSFER_1 - TRANSFER_2 - FEE_PER_SIGNATURE;
    assert_eq!(read_state(|s| s.balance()), expected);

    // Finalizing a withdrawal does not change the balance
    succeed_transaction(signature(0xBB));
    assert_eq!(read_state(|s| s.balance()), expected);

    // A failed sweep does not credit the balance
    queue_deposit(deposit_id(2), account(5), DEPOSIT_3);
    submit_sweep(signature(0xCC), vec![deposit_id(2)]);
    fail_transaction(signature(0xCC));
    assert_eq!(read_state(|s| s.balance()), expected);
}

mod oldest_incomplete_withdrawal_created_at {
    use super::*;

    const AMOUNT: u64 = 50_000_000;

    #[test]
    fn should_be_none_when_no_incomplete_withdrawals() {
        init_state();
        assert_eq!(
            read_state(|s| s.oldest_incomplete_withdrawal_created_at()),
            None
        );
    }

    #[test]
    fn should_return_timestamp_of_single_pending_withdrawal() {
        init_state();
        init_balance();
        accept_withdrawal_at(account(1), 0, AMOUNT, 1_000_000_000);
        assert_eq!(
            read_state(|s| s.oldest_incomplete_withdrawal_created_at()),
            Some(1_000_000_000)
        );
    }

    #[test]
    fn should_return_oldest_timestamp_with_multiple_pending_withdrawals() {
        init_state();
        init_balance();
        accept_withdrawal_at(account(1), 0, AMOUNT, 1_000_000_000);
        accept_withdrawal_at(account(2), 1, AMOUNT, 2_000_000_000);
        accept_withdrawal_at(account(3), 2, AMOUNT, 3_000_000_000);
        assert_eq!(
            read_state(|s| s.oldest_incomplete_withdrawal_created_at()),
            Some(1_000_000_000)
        );
    }

    #[test]
    fn should_persist_through_submission() {
        init_state();
        init_balance();
        accept_withdrawal_at(account(1), 0, AMOUNT, 1_000_000_000);
        accept_withdrawal_at(account(2), 1, AMOUNT, 2_000_000_000);

        submit_withdrawal(signature(0xAA), vec![0, 1]);

        // Both withdrawals are now sent but still incomplete
        assert_eq!(
            read_state(|s| s.oldest_incomplete_withdrawal_created_at()),
            Some(1_000_000_000)
        );
    }

    #[test]
    fn should_update_when_oldest_withdrawal_succeeds() {
        init_state();
        init_balance();
        accept_withdrawal_at(account(1), 0, AMOUNT, 1_000_000_000);
        accept_withdrawal_at(account(2), 1, AMOUNT, 2_000_000_000);

        submit_withdrawal(signature(0xAA), vec![0]);
        submit_withdrawal(signature(0xBB), vec![1]);
        succeed_transaction(signature(0xAA));

        assert_eq!(
            read_state(|s| s.oldest_incomplete_withdrawal_created_at()),
            Some(2_000_000_000)
        );
    }

    #[test]
    fn should_update_when_oldest_withdrawal_fails() {
        init_state();
        init_balance();
        accept_withdrawal_at(account(1), 0, AMOUNT, 1_000_000_000);
        accept_withdrawal_at(account(2), 1, AMOUNT, 2_000_000_000);

        submit_withdrawal(signature(0xAA), vec![0]);
        submit_withdrawal(signature(0xBB), vec![1]);
        fail_transaction(signature(0xAA));

        assert_eq!(
            read_state(|s| s.oldest_incomplete_withdrawal_created_at()),
            Some(2_000_000_000)
        );
    }

    #[test]
    fn should_be_none_when_all_withdrawals_are_finalized() {
        init_state();
        init_balance();
        accept_withdrawal_at(account(1), 0, AMOUNT, 1_000_000_000);
        accept_withdrawal_at(account(2), 1, AMOUNT, 2_000_000_000);

        submit_withdrawal(signature(0xAA), vec![0, 1]);
        succeed_transaction(signature(0xAA));

        assert_eq!(
            read_state(|s| s.oldest_incomplete_withdrawal_created_at()),
            None
        );
    }
}

mod withdrawal_plans {
    use super::*;
    use crate::{
        sol_transfer::{BATCH_WITHDRAWAL_TX_FEE, MAX_WITHDRAWALS_PER_NONCE_TX},
        test_fixtures::durable_nonce,
    };

    const MAX_AMOUNT_TO_TRANSFER: Lamport =
        u64::MAX - WITHDRAWAL_FEE - BATCH_WITHDRAWAL_TX_FEE - RENT_EXEMPTION_THRESHOLD;
    const NUM_REQUESTS_FOR_TWO_BATCHES: usize = MAX_WITHDRAWALS_PER_NONCE_TX + 1;
    const COST_OF_TWO_BATCHES: Lamport = NUM_REQUESTS_FOR_TWO_BATCHES as u64
        * MINIMUM_WITHDRAWAL_AMOUNT
        + 2 * BATCH_WITHDRAWAL_TX_FEE
        + RENT_EXEMPTION_THRESHOLD;

    #[test]
    fn should_be_empty_when_no_pending_withdrawals() {
        let state = state();

        assert_eq!(state.withdrawal_plans().next(), None);
    }

    proptest! {
        #[test]
        fn should_batch_single_request_when_balance_covers_amount_and_fee(
            amount_to_transfer in MINIMUM_WITHDRAWAL_AMOUNT..=MAX_AMOUNT_TO_TRANSFER
        ) {
            let mut state = state();
            state.balance = amount_to_transfer + BATCH_WITHDRAWAL_TX_FEE + RENT_EXEMPTION_THRESHOLD;
            let requests = [withdrawal_request(0, amount_to_transfer)];
            accept_withdrawal_requests(&mut state, requests.clone());

            let plans: Vec<_> = state.withdrawal_plans().collect();

            prop_assert_eq!(plans, vec![WithdrawalPlan::Sol(vec![requests[0].clone()])]);
        }

        #[test]
        fn should_be_empty_when_balance_does_not_cover_amount_and_fee(
            amount_to_transfer in MINIMUM_WITHDRAWAL_AMOUNT..=MAX_AMOUNT_TO_TRANSFER,
            shortfall in 1..=MINIMUM_WITHDRAWAL_AMOUNT + BATCH_WITHDRAWAL_TX_FEE
        ) {
            let mut state = state();
            state.balance = amount_to_transfer + BATCH_WITHDRAWAL_TX_FEE + RENT_EXEMPTION_THRESHOLD
                - shortfall;
            let requests = [withdrawal_request(0, amount_to_transfer)];
            accept_withdrawal_requests(&mut state, requests);

            prop_assert_eq!(state.withdrawal_plans().next(), None);
        }

        #[test]
        fn should_split_requests_into_batches_of_max_size_when_balance_covers_both_fees(
            balance in COST_OF_TWO_BATCHES..=u64::MAX
        ) {
            let mut state = state();
            state.balance = balance;
            let requests = withdrawal_requests(NUM_REQUESTS_FOR_TWO_BATCHES);
            accept_withdrawal_requests(&mut state, requests.clone());

            let plans: Vec<_> = state.withdrawal_plans().collect();

            prop_assert_eq!(
                plans,
                vec![
                    WithdrawalPlan::Sol(requests[..MAX_WITHDRAWALS_PER_NONCE_TX].to_vec()),
                    WithdrawalPlan::Sol(requests[MAX_WITHDRAWALS_PER_NONCE_TX..].to_vec())
                ]
            );
        }

        #[test]
        fn should_not_start_second_batch_when_balance_does_not_cover_its_amount_and_fee(
            shortfall in 1..=MINIMUM_WITHDRAWAL_AMOUNT + BATCH_WITHDRAWAL_TX_FEE
        ) {
            let mut state = state();
            state.balance = COST_OF_TWO_BATCHES - shortfall;
            let requests = withdrawal_requests(NUM_REQUESTS_FOR_TWO_BATCHES);
            accept_withdrawal_requests(&mut state, requests.clone());

            let plans: Vec<_> = state.withdrawal_plans().collect();

            prop_assert_eq!(
                plans,
                vec![WithdrawalPlan::Sol(requests[..MAX_WITHDRAWALS_PER_NONCE_TX].to_vec())]
            );
        }
    }

    #[test]
    fn should_hold_back_the_rent_exemption_threshold() {
        let mut state = state();
        let requests = [withdrawal_request(0, MINIMUM_WITHDRAWAL_AMOUNT)];
        accept_withdrawal_requests(&mut state, requests.clone());
        state.balance =
            MINIMUM_WITHDRAWAL_AMOUNT + BATCH_WITHDRAWAL_TX_FEE + RENT_EXEMPTION_THRESHOLD - 1;

        assert_eq!(state.withdrawal_plans().next(), None);

        state.balance += 1;

        assert_eq!(
            state.withdrawal_plans().next(),
            Some(WithdrawalPlan::Sol(requests.to_vec()))
        );
    }

    #[test]
    fn should_be_empty_when_cost_overflows() {
        let mut state = state();
        state.balance = u64::MAX;
        let request = WithdrawalRequest {
            amount_to_transfer: u64::MAX,
            burned_amount: u64::MAX,
            ..withdrawal_request(0, MINIMUM_WITHDRAWAL_AMOUNT)
        };
        accept_withdrawal_requests(&mut state, [request]);

        assert_eq!(state.withdrawal_plans().next(), None);
    }

    #[test]
    fn should_stop_at_first_unaffordable_request_without_skipping_it() {
        let mut state = state();
        state.balance =
            2 * MINIMUM_WITHDRAWAL_AMOUNT + BATCH_WITHDRAWAL_TX_FEE + RENT_EXEMPTION_THRESHOLD;
        let requests = [
            withdrawal_request(0, MINIMUM_WITHDRAWAL_AMOUNT),
            withdrawal_request(1, 2 * MINIMUM_WITHDRAWAL_AMOUNT),
            withdrawal_request(2, MINIMUM_WITHDRAWAL_AMOUNT),
        ];
        accept_withdrawal_requests(&mut state, requests.clone());

        let plans: Vec<_> = state.withdrawal_plans().collect();

        assert_eq!(plans, vec![WithdrawalPlan::Sol(vec![requests[0].clone()])]);
    }

    #[test]
    fn should_not_create_a_transaction_without_pending_withdrawals() {
        let mut state = state();
        state.balance = u64::MAX;
        state.nonce_pool.add_accounts([address(1)]).unwrap();

        assert!(!state.can_create_withdrawal_transaction());
    }

    #[test]
    fn should_not_create_a_transaction_without_a_free_nonce_account() {
        let mut state = state();
        state.balance = u64::MAX;
        accept_withdrawal_requests(
            &mut state,
            [withdrawal_request(0, MINIMUM_WITHDRAWAL_AMOUNT)],
        );
        state.nonce_pool.add_accounts([address(1)]).unwrap();
        state.nonce_pool.bind(&address(1), durable_nonce(1));

        assert!(!state.can_create_withdrawal_transaction());
    }

    #[test]
    fn should_not_create_a_transaction_without_an_affordable_batch() {
        let mut state = state();
        state.balance =
            MINIMUM_WITHDRAWAL_AMOUNT + BATCH_WITHDRAWAL_TX_FEE + RENT_EXEMPTION_THRESHOLD - 1;
        accept_withdrawal_requests(
            &mut state,
            [withdrawal_request(0, MINIMUM_WITHDRAWAL_AMOUNT)],
        );
        state.nonce_pool.add_accounts([address(1)]).unwrap();

        assert!(!state.can_create_withdrawal_transaction());
    }

    #[test]
    fn should_create_a_transaction_with_an_affordable_batch_and_a_free_nonce_account() {
        let mut state = state();
        state.balance =
            MINIMUM_WITHDRAWAL_AMOUNT + BATCH_WITHDRAWAL_TX_FEE + RENT_EXEMPTION_THRESHOLD;
        accept_withdrawal_requests(
            &mut state,
            [withdrawal_request(0, MINIMUM_WITHDRAWAL_AMOUNT)],
        );
        state.nonce_pool.add_accounts([address(1)]).unwrap();

        assert!(state.can_create_withdrawal_transaction());
    }

    fn state() -> State {
        State::try_from(valid_init_args()).unwrap()
    }

    fn accept_withdrawal_requests<I: IntoIterator<Item = WithdrawalRequest>>(
        state: &mut State,
        requests: I,
    ) {
        for (index, request) in requests.into_iter().enumerate() {
            state.process_accepted_withdrawal(&request, index as u64);
        }
    }

    fn withdrawal_requests(count: usize) -> Vec<WithdrawalRequest> {
        (0..count)
            .map(|burn_index| withdrawal_request(burn_index, MINIMUM_WITHDRAWAL_AMOUNT))
            .collect()
    }

    fn withdrawal_request(burn_index: usize, amount_to_transfer: Lamport) -> WithdrawalRequest {
        WithdrawalRequest {
            account: account(burn_index),
            solana_address: [0u8; 32],
            burn_block_index: LedgerBurnIndex::from(burn_index as u64),
            amount_to_transfer,
            burned_amount: amount_to_transfer + WITHDRAWAL_FEE,
        }
    }
}

mod withdrawal_transactions {
    use super::*;
    use crate::{
        sol_transfer::BATCH_WITHDRAWAL_TX_FEE,
        state::audit::replay_events,
        test_fixtures::{
            MINTER_ADDRESS, NONCE_ACCOUNT, durable_nonce,
            events::{create_withdrawal_batch_transaction, submit_withdrawal_batch_transaction},
            minter_public_key_fetched_event, queued_deposit_of, sweep_message,
            withdrawal_batch_message,
        },
    };
    use cksol_types::{TxFinalizedStatus, WithdrawSolStatus};

    const AMOUNT_TO_TRANSFER: u64 = MINIMUM_WITHDRAWAL_AMOUNT - WITHDRAWAL_FEE;

    #[test]
    fn should_debit_the_balance_and_bucket_the_requests_at_creation() {
        init_state();
        init_balance();
        let balance_before = read_state(|s| s.balance());
        accept_withdrawal(account(1), 0, MINIMUM_WITHDRAWAL_AMOUNT);

        create_withdrawal_batch_transaction(durable_nonce(1), vec![0]);

        read_state(|s| {
            assert_eq!(
                s.balance(),
                balance_before - AMOUNT_TO_TRANSFER - BATCH_WITHDRAWAL_TX_FEE
            );
            assert!(s.pending_withdrawal_requests().is_empty());
            assert!(s.created_withdrawal_requests().contains_key(&0_u64.into()));
            assert!(s.created_withdrawal_txs().contains_key(&NONCE_ACCOUNT));
            assert_eq!(s.withdrawal_status(0), WithdrawSolStatus::Pending);
        });
    }

    #[test]
    fn should_move_the_created_transaction_in_flight_once_submitted() {
        init_state();
        init_balance();
        accept_withdrawal(account(1), 0, MINIMUM_WITHDRAWAL_AMOUNT);
        create_withdrawal_batch_transaction(durable_nonce(1), vec![0]);
        let balance_after_creation = read_state(|s| s.balance());

        submit_withdrawal_batch_transaction(signature(7), durable_nonce(1), vec![0]);

        read_state(|s| {
            assert_eq!(s.balance(), balance_after_creation);
            assert!(s.created_withdrawal_txs().is_empty());
            assert!(s.created_withdrawal_requests().is_empty());
            let transaction = s.submitted_transactions().get(&signature(7)).unwrap();
            let MinterTransaction::Withdrawal {
                nonce_account,
                nonce_value,
                ..
            } = transaction
            else {
                panic!("expected a withdrawal transaction, got {transaction:?}");
            };
            assert_eq!(*nonce_account, NONCE_ACCOUNT);
            assert_eq!(*nonce_value, durable_nonce(1));
            assert_eq!(
                s.withdrawal_status(0),
                WithdrawSolStatus::TxSent {
                    transaction_id: signature(7).into()
                }
            );
        });
    }

    #[test]
    fn should_free_the_nonce_account_and_settle_the_request_on_success() {
        init_state();
        init_balance();
        accept_withdrawal(account(1), 0, MINIMUM_WITHDRAWAL_AMOUNT);
        create_withdrawal_batch_transaction(durable_nonce(1), vec![0]);
        submit_withdrawal_batch_transaction(signature(7), durable_nonce(1), vec![0]);

        succeed_transaction(signature(7));

        read_state(|s| {
            assert!(s.submitted_transactions().is_empty());
            assert_eq!(
                s.withdrawal_status(0),
                WithdrawSolStatus::TxFinalized(TxFinalizedStatus::Success {
                    transaction_id: signature(7).into(),
                })
            );
        });
        assert_nonce_account_free();
    }

    #[test]
    fn should_free_the_nonce_account_and_settle_the_request_on_failure() {
        init_state();
        init_balance();
        accept_withdrawal(account(1), 0, MINIMUM_WITHDRAWAL_AMOUNT);
        create_withdrawal_batch_transaction(durable_nonce(1), vec![0]);
        submit_withdrawal_batch_transaction(signature(7), durable_nonce(1), vec![0]);

        fail_transaction(signature(7));

        read_state(|s| {
            assert!(s.submitted_transactions().is_empty());
            assert_matches!(
                s.failed_transactions().get(&signature(7)),
                Some(MinterTransaction::Withdrawal { .. })
            );
            assert_eq!(
                s.withdrawal_status(0),
                WithdrawSolStatus::TxFinalized(TxFinalizedStatus::Failure {
                    transaction_id: signature(7).into(),
                })
            );
        });
        assert_nonce_account_free();
    }

    #[test]
    fn should_rebuild_the_bound_pool_and_created_bucket_from_a_log_ending_after_creation() {
        let replayed = replay_events(log_of(funded_log_until_created_transaction()));

        assert_eq!(
            replayed.balance(),
            DEPOSIT_AMOUNT - FEE_PER_SIGNATURE - AMOUNT_TO_TRANSFER - BATCH_WITHDRAWAL_TX_FEE
        );
        assert!(
            replayed
                .created_withdrawal_requests()
                .contains_key(&0_u64.into())
        );
        assert_eq!(
            replayed
                .created_withdrawal_txs()
                .get(&NONCE_ACCOUNT)
                .map(|tx| tx.nonce_value),
            Some(durable_nonce(1))
        );
        assert_eq!(replayed.withdrawal_status(0), WithdrawSolStatus::Pending);
        assert_eq!(replayed.nonce_pool().num_free_accounts(), 0);
    }

    #[test]
    fn should_rebuild_the_in_flight_map_from_a_log_ending_after_submission() {
        let mut events = funded_log_until_created_transaction();
        events.push(EventType::SubmittedTransaction {
            signature: signature(7),
            message: withdrawal_batch_message(
                NONCE_ACCOUNT,
                durable_nonce(1),
                &[(Address::from([0u8; 32]), AMOUNT_TO_TRANSFER)],
            )
            .into(),
            signers: vec![Signer::Minter],
            purpose: TransactionPurpose::Withdrawal {
                burn_indices: vec![0_u64.into()],
            },
        });

        let replayed = replay_events(log_of(events));

        assert!(replayed.created_withdrawal_txs().is_empty());
        let transaction = replayed
            .submitted_transactions()
            .get(&signature(7))
            .unwrap();
        let MinterTransaction::Withdrawal {
            nonce_account,
            nonce_value,
            ..
        } = transaction
        else {
            panic!("expected a withdrawal transaction, got {transaction:?}");
        };
        assert_eq!(*nonce_account, NONCE_ACCOUNT);
        assert_eq!(*nonce_value, durable_nonce(1));
        assert_eq!(
            replayed.withdrawal_status(0),
            WithdrawSolStatus::TxSent {
                transaction_id: signature(7).into()
            }
        );
    }

    #[test]
    #[should_panic(expected = "does not start with an AdvanceNonceAccount instruction")]
    fn should_panic_when_a_nonce_withdrawal_does_not_advance_a_nonce_account() {
        init_state();
        init_balance();
        accept_withdrawal(account(1), 0, MINIMUM_WITHDRAWAL_AMOUNT);
        create_withdrawal_batch_transaction(durable_nonce(1), vec![0]);
        let message_without_nonce_advance = solana_message::Message::new_with_blockhash(
            &[solana_system_interface::instruction::transfer(
                &MINTER_ADDRESS,
                &NONCE_ACCOUNT,
                AMOUNT_TO_TRANSFER,
            )],
            Some(&MINTER_ADDRESS),
            &durable_nonce(1),
        );

        mutate_state(|s| {
            s.process_transaction_submitted(
                &signature(7),
                &message_without_nonce_advance.into(),
                &[Signer::Minter],
                &TransactionPurpose::Withdrawal {
                    burn_indices: vec![0_u64.into()],
                },
                0,
            )
        });
    }

    #[test]
    #[should_panic(expected = "does not carry the message bound to nonce account")]
    fn should_panic_when_a_nonce_withdrawal_differs_from_the_bound_message() {
        init_state();
        init_balance();
        accept_withdrawal(account(1), 0, MINIMUM_WITHDRAWAL_AMOUNT);
        create_withdrawal_batch_transaction(durable_nonce(1), vec![0]);
        let message_with_another_amount = withdrawal_batch_message(
            NONCE_ACCOUNT,
            durable_nonce(1),
            &[(Address::from([0u8; 32]), AMOUNT_TO_TRANSFER + 1)],
        );

        mutate_state(|s| {
            s.process_transaction_submitted(
                &signature(7),
                &message_with_another_amount.into(),
                &[Signer::Minter],
                &TransactionPurpose::Withdrawal {
                    burn_indices: vec![0_u64.into()],
                },
                0,
            )
        });
    }

    #[test]
    #[should_panic(expected = "does not serve the withdrawal requests bound to nonce account")]
    fn should_panic_when_a_nonce_withdrawal_serves_other_withdrawal_requests() {
        init_state();
        init_balance();
        accept_withdrawal(account(1), 0, MINIMUM_WITHDRAWAL_AMOUNT);
        accept_withdrawal(account(2), 1, MINIMUM_WITHDRAWAL_AMOUNT);
        create_withdrawal_batch_transaction(durable_nonce(1), vec![0, 1]);

        submit_withdrawal_batch_transaction(signature(7), durable_nonce(1), vec![0]);
    }

    const DEPOSIT_AMOUNT: u64 = 500_000_000;

    fn funded_log_until_created_transaction() -> Vec<EventType> {
        let credited_amount = DEPOSIT_AMOUNT - FEE_PER_SIGNATURE;
        let funding_deposit = queued_deposit_of(account(9), credited_amount);
        vec![
            minter_public_key_fetched_event(),
            EventType::QueuedDeposit {
                deposit_id: deposit_id(0),
                account: funding_deposit.account,
                address: funding_deposit.address,
                balance: funding_deposit.balance,
                deposit_fee: None,
                origin: DepositOrigin::Manual,
            },
            EventType::SubmittedTransaction {
                signature: signature(9),
                message: sweep_message([(deposit_id(0), funding_deposit)]),
                signers: vec![Signer::Account(funding_deposit.account)],
                purpose: TransactionPurpose::SweepDeposit {
                    deposit_ids: vec![deposit_id(0)],
                    block_height: BlockHeight::new(0),
                },
            },
            EventType::SucceededTransaction {
                signature: signature(9),
            },
            EventType::CreditedSweep {
                signature: signature(9),
                amount_received: credited_amount,
                mints: vec![CreditedDeposit {
                    deposit_id: deposit_id(0),
                    amount_to_mint: credited_amount,
                }],
            },
            EventType::MintedSweptDeposit {
                deposit_id: deposit_id(0),
                mint_block_index: 9_u64.into(),
            },
            EventType::AcceptedWithdrawalRequest(WithdrawalRequest {
                account: account(1),
                solana_address: [0u8; 32],
                burn_block_index: 0_u64.into(),
                burned_amount: MINIMUM_WITHDRAWAL_AMOUNT,
                amount_to_transfer: AMOUNT_TO_TRANSFER,
            }),
            EventType::CreatedWithdrawalTransaction {
                burn_indices: vec![0_u64.into()],
                nonce_account: NONCE_ACCOUNT,
                nonce_value: durable_nonce(1),
            },
        ]
    }

    fn log_of(events: Vec<EventType>) -> Vec<Event> {
        std::iter::once(EventType::Init(InitArgs {
            nonce_accounts: vec![NONCE_ACCOUNT.to_string()],
            ..valid_init_args()
        }))
        .chain(events)
        .map(|payload| Event {
            timestamp: 0,
            payload,
        })
        .collect()
    }

    fn assert_nonce_account_free() {
        read_state(|s| {
            assert_eq!(
                s.nonce_pool().free_accounts().collect::<Vec<_>>(),
                vec![&NONCE_ACCOUNT]
            )
        });
    }
}
