use crate::state::{mutate_state, read_state};
use crate::test_fixtures::{
    AUTOMATIC_DEPOSIT_FEE, HOUR_NANOS, MINIMUM_DEPOSIT_AMOUNT, MINIMUM_WITHDRAWAL_AMOUNT,
    MINUTE_NANOS, REGISTERED_AT, WATCH_WINDOW_NANOS, WITHDRAWAL_FEE, account, at, deposit_address,
    events::{
        accept_withdrawal, fail_transaction, quarantine_sweep, queue_deposit, submit_sweep,
        submit_withdrawal, succeed_transaction,
    },
    flow::deposit::DepositFlow,
    init_balance, init_schnorr_master_key, init_state, init_state_with_args, ledger_canister_id,
    runtime::TEST_CANISTER_ID,
    signature, sol_rpc_canister_id, valid_init_args, watch,
};
use crate::utils::timed_sized_map::Timestamp;
use crate::{
    dashboard::{DashboardPaginationParameters, DashboardTemplate},
    numeric::lamports_to_sol,
};
use askama::Template;
use cksol_types_internal::{InitArgs, SolanaNetwork};

fn dashboard() -> DashboardTemplate {
    dashboard_with_pagination(DashboardPaginationParameters::default())
}

fn dashboard_with_pagination(pagination: DashboardPaginationParameters) -> DashboardTemplate {
    dashboard_at(at(REGISTERED_AT), pagination)
}

fn dashboard_at(now: Timestamp, pagination: DashboardPaginationParameters) -> DashboardTemplate {
    read_state(|state| DashboardTemplate::from_state(state, TEST_CANISTER_ID, now, pagination))
}

fn init_state_with_network(network: SolanaNetwork) {
    let mut args = valid_init_args();
    args.solana_network = network;
    init_state_with_args(args);
}

#[test]
fn should_display_metadata() {
    init_state();

    DashboardAssert::assert_that(dashboard())
        .has_string_value(
            "#ledger-canister-id > td",
            &ledger_canister_id().to_string(),
            "wrong ledger canister ID",
        )
        .has_string_value(
            "#sol-rpc-canister-id > td",
            &sol_rpc_canister_id().to_string(),
            "wrong sol rpc canister ID",
        )
        .has_string_value(
            "#withdrawal-fee > td",
            &lamports_to_sol(WITHDRAWAL_FEE),
            "wrong withdrawal fee",
        )
        .has_string_value(
            "#minimum-deposit-amount > td",
            &lamports_to_sol(MINIMUM_DEPOSIT_AMOUNT),
            "wrong minimum deposit amount",
        )
        .has_string_value(
            "#minimum-withdrawal-amount > td",
            &lamports_to_sol(MINIMUM_WITHDRAWAL_AMOUNT),
            "wrong minimum withdrawal amount",
        )
        .has_string_value(
            "#automatic-deposit-fee > td",
            &lamports_to_sol(AUTOMATIC_DEPOSIT_FEE),
            "wrong automatic deposit fee",
        )
        .has_string_value(
            "#collected-automatic-deposit-fees > td",
            "0",
            "wrong collected automatic deposit fees",
        );
}

#[test]
fn should_display_operating_balance_and_top_up_account_without_a_pending_refill() {
    init_state();
    let mut subaccount = [0; 32];
    subaccount[30..].copy_from_slice(&[0xbe, 0xef]);
    let top_up_account = icrc_ledger_types::icrc1::account::Account {
        owner: TEST_CANISTER_ID,
        subaccount: Some(subaccount),
    };
    DashboardAssert::assert_that(dashboard())
        .has_string_value("#operating-balance-amount > td", "0", "operating balance")
        .has_string_value("#operating-refill-enabled > td", "true", "refill enabled")
        .has_string_value("#operating-low-water-mark > td", "0.01", "low-water mark")
        .has_string_value("#operating-target > td", "0.1", "refill target")
        .has_string_value(
            "#operating-top-up-account > td",
            &top_up_account.to_string(),
            "top-up account",
        )
        .has_string_value(
            "#no-pending-operating-refill",
            "No pending operating refill.",
            "no pending refill",
        )
        .has_no_elements_matching("#pending-operating-refill");
}

#[test]
fn should_display_credited_operating_funds_and_changed_refill_configuration() {
    use crate::{
        state::{audit::process_event, event::EventType},
        test_fixtures::runtime::TestCanisterRuntime,
    };
    use cksol_types_internal::{OperatingRefillConfig, UpgradeArgs};

    init_state();
    let runtime = TestCanisterRuntime::new().with_increasing_time();
    mutate_state(|state| {
        for event in [
            EventType::RequestedOperatingRefill {
                refill_id: 0,
                amount: 2_000_000,
                created_at_time: REGISTERED_AT,
            },
            EventType::CompletedOperatingRefill {
                refill_id: 0,
                burn_block_index: 42,
            },
            EventType::Upgrade(UpgradeArgs {
                operating_balance_refill: Some(OperatingRefillConfig {
                    enabled: false,
                    low_water_mark: 2_000_000,
                    target: 5_000_000,
                }),
                ..Default::default()
            }),
        ] {
            process_event(state, event, &runtime);
        }
    });
    DashboardAssert::assert_that(dashboard())
        .has_string_value(
            "#operating-balance-amount > td",
            "0.002",
            "credited balance",
        )
        .has_string_value(
            "#operating-refill-enabled > td",
            "false",
            "refills disabled",
        )
        .has_string_value(
            "#operating-low-water-mark > td",
            "0.002",
            "changed low-water mark",
        )
        .has_string_value("#operating-target > td", "0.005", "changed target")
        .has_no_elements_matching("#pending-operating-refill");
}

#[test]
fn should_display_pending_and_quarantined_operating_refills() {
    use crate::{
        state::{audit::process_event, event::EventType},
        test_fixtures::runtime::TestCanisterRuntime,
    };

    init_state();
    let runtime = TestCanisterRuntime::new().with_increasing_time();
    // Complete one refill so the displayed pending ID is non-zero.
    mutate_state(|state| {
        for event in [
            EventType::RequestedOperatingRefill {
                refill_id: 0,
                amount: 1_000_000,
                created_at_time: REGISTERED_AT,
            },
            EventType::CompletedOperatingRefill {
                refill_id: 0,
                burn_block_index: 42,
            },
            EventType::RequestedOperatingRefill {
                refill_id: 1,
                amount: 3_000_000,
                created_at_time: REGISTERED_AT + 123,
            },
        ] {
            process_event(state, event, &runtime);
        }
    });
    let expected_time = "2023-11-14T22:13:20+00:00 (1700000000000000123 ns since epoch)";
    DashboardAssert::assert_that(dashboard())
        .has_table_row_value(
            "#pending-operating-refill + table > tbody > tr",
            &["1", "0.003", expected_time, "false"],
            "pending refill",
        )
        .has_no_elements_matching("#no-pending-operating-refill");

    mutate_state(|state| {
        process_event(
            state,
            EventType::QuarantinedOperatingRefill { refill_id: 1 },
            &runtime,
        )
    });
    DashboardAssert::assert_that(dashboard())
        .has_table_row_value(
            "#pending-operating-refill + table > tbody > tr",
            &["1", "0.003", expected_time, "true"],
            "quarantined refill",
        )
        .has_string_value(
            "#operating-balance-amount > td",
            "0.001",
            "pending burn does not credit funds",
        );
}

#[test]
fn should_display_an_unconfigured_automatic_deposit_fee_as_not_available() {
    init_state_with_args(InitArgs {
        automatic_deposit_fee: None,
        ..valid_init_args()
    });

    DashboardAssert::assert_that(dashboard()).has_string_value(
        "#automatic-deposit-fee > td",
        "N/A",
        "expected N/A when the automatic deposit fee is not configured",
    );
}

#[test]
fn should_display_the_collected_automatic_deposit_fees() {
    init_state();
    init_schnorr_master_key();
    DepositFlow::queue_automatic(account(1), 400_000_000, AUTOMATIC_DEPOSIT_FEE)
        .sweep(signature(0xAA))
        .succeed()
        .credit();

    DashboardAssert::assert_that(dashboard()).has_string_value(
        "#collected-automatic-deposit-fees > td",
        &lamports_to_sol(AUTOMATIC_DEPOSIT_FEE),
        "wrong collected automatic deposit fees",
    );
}

#[test]
fn should_display_watched_deposit_addresses_by_ascending_window_end() {
    init_state();
    init_schnorr_master_key();
    watch(at(REGISTERED_AT + 1), account(1));
    watch(at(REGISTERED_AT), account(2));
    watch(at(REGISTERED_AT + 2), account(3));
    mutate_state(|s| {
        s.watchlist_mut()
            .record_scan(at(REGISTERED_AT + MINUTE_NANOS), &account(2));
        s.watchlist_mut()
            .record_scan(at(REGISTERED_AT + WATCH_WINDOW_NANOS), &account(3));
    });

    DashboardAssert::assert_that(dashboard())
        .has_table_row_value(
            "#watched-deposit-addresses + table > tbody > tr:nth-child(1)",
            &[
                &account(2).to_string(),
                &deposit_address(account(2)).to_string(),
                "2023-11-15T22:13:20+00:00",
                "1",
                "2023-11-14T22:14:20+00:00",
                "2023-11-14T22:15:20+00:00",
            ],
            "watched deposit addresses",
        )
        .has_table_row_value(
            "#watched-deposit-addresses + table > tbody > tr:nth-child(2)",
            &[
                &account(1).to_string(),
                &deposit_address(account(1)).to_string(),
                "2023-11-15T22:13:20+00:00",
                "0",
                "-",
                "2023-11-14T22:13:20+00:00",
            ],
            "watched deposit addresses",
        )
        .has_table_row_value(
            "#watched-deposit-addresses + table > tbody > tr:nth-child(3)",
            &[
                &account(3).to_string(),
                &deposit_address(account(3)).to_string(),
                "2023-11-15T22:13:20+00:00",
                "1",
                "2023-11-15T22:13:20+00:00",
                "-",
            ],
            "watched deposit addresses",
        )
        .has_link_matching(
            "#watched-deposit-addresses + table > tbody > tr:nth-child(1) a",
            |href| href == format!("https://solscan.io/account/{}", deposit_address(account(2))),
        );
}

#[test]
fn should_display_only_the_live_watched_deposit_addresses() {
    init_state();
    init_schnorr_master_key();
    watch(at(REGISTERED_AT), account(1));
    watch(at(REGISTERED_AT + HOUR_NANOS), account(2));
    let expired_at = REGISTERED_AT + WATCH_WINDOW_NANOS + 1;

    let page = dashboard_at(at(expired_at), DashboardPaginationParameters::default());

    let listed: Vec<&str> = page
        .watched_deposit_addresses_table
        .current_page
        .iter()
        .map(|watched| watched.account.as_str())
        .collect();
    assert_eq!(listed, vec![account(2).to_string()]);
    assert_eq!(read_state(|s| s.watchlist().len()), 2);
    DashboardAssert::assert_that(dashboard_at(
        at(expired_at + HOUR_NANOS),
        DashboardPaginationParameters::default(),
    ))
    .has_no_elements_matching("#watched-deposit-addresses + table");
}

#[test]
fn should_paginate_watched_deposit_addresses_across_multiple_pages() {
    use crate::dashboard::DEFAULT_PAGE_SIZE;

    init_state();
    init_schnorr_master_key();
    for index in 0..DEFAULT_PAGE_SIZE + 1 {
        watch(at(REGISTERED_AT), account(index));
    }

    let page1 = dashboard();
    assert_eq!(
        page1.watched_deposit_addresses_table.current_page.len(),
        DEFAULT_PAGE_SIZE
    );
    assert_eq!(
        page1.watched_deposit_addresses_table.pagination.pages.len(),
        2
    );
    assert_eq!(
        page1.watched_deposit_addresses_table.pagination.table_width,
        6
    );

    let page2 = dashboard_with_pagination(DashboardPaginationParameters {
        watched_deposit_addresses_start: DEFAULT_PAGE_SIZE,
        ..Default::default()
    });
    assert_eq!(page2.watched_deposit_addresses_table.current_page.len(), 1);
    assert_eq!(
        page2
            .watched_deposit_addresses_table
            .pagination
            .current_page_index,
        2
    );
}

#[test]
fn should_display_empty_state() {
    init_state();

    DashboardAssert::assert_that(dashboard())
        .has_no_elements_matching("#minted-sweeps + table")
        .has_no_elements_matching("#withdrawals + table")
        .has_no_elements_matching("#watched-deposit-addresses + table");
}

#[test]
fn should_display_minter_address_when_not_set() {
    init_state();

    DashboardAssert::assert_that(dashboard()).has_string_value(
        "#minter-address > td",
        "N/A",
        "expected N/A when minter address not set",
    );
}

#[test]
fn should_display_minter_address_with_mainnet_solscan_link() {
    init_state_with_network(SolanaNetwork::Mainnet);
    init_schnorr_master_key();

    let assert = DashboardAssert::assert_that(dashboard());
    let address = assert.text_value("#minter-address > td");
    assert
        .has_link_matching("#minter-address a", |href| {
            href == format!("https://solscan.io/account/{address}")
        })
        .has_link_matching("#solana-cluster a", |href| href == "https://solscan.io/");
}

#[test]
fn should_display_minter_address_with_devnet_solscan_link() {
    init_state_with_network(SolanaNetwork::Devnet);
    init_schnorr_master_key();

    let assert = DashboardAssert::assert_that(dashboard());
    let address = assert.text_value("#minter-address > td");
    assert
        .has_link_matching("#minter-address a", |href| {
            href == format!("https://solscan.io/account/{address}?cluster=devnet")
        })
        .has_link_matching("#solana-cluster a", |href| {
            href == "https://solscan.io/?cluster=devnet"
        });
}

#[test]
fn should_display_quarantined_swept_deposits_with_the_sweep_signature() {
    init_state();
    init_schnorr_master_key();
    let sweep_signature = signature(0xAA);
    let sweepable_amount = 400_000_000;
    queue_deposit(0, account(1), sweepable_amount);
    submit_sweep(sweep_signature, vec![0]);
    succeed_transaction(sweep_signature);
    quarantine_sweep(sweep_signature);

    DashboardAssert::assert_that(dashboard())
        .has_table_row_value(
            "#quarantined-swept-deposits + table > tbody > tr:nth-child(1)",
            &[
                "0",
                &account(1).to_string(),
                &sweep_signature.to_string(),
                "Sweep unreadable",
                &lamports_to_sol(sweepable_amount),
                "-",
            ],
            "quarantined swept deposits",
        )
        .has_links_satisfying(
            |href| href.contains("solscan.io/tx/"),
            |href| href.contains(&sweep_signature.to_string()),
        );
}

#[test]
fn should_display_a_quarantined_pending_mint_with_the_amount_it_is_owed() {
    init_state();
    init_schnorr_master_key();
    let sweepable_amount = 400_000_000;
    let pending = DepositFlow::queue(account(1), sweepable_amount)
        .sweep(signature(0xAA))
        .succeed()
        .credit()
        .single_pending_mint();
    let amount_to_mint = pending.amount_to_mint;
    let quarantined = pending.quarantine();

    DashboardAssert::assert_that(dashboard()).has_table_row_value(
        "#quarantined-swept-deposits + table > tbody > tr:nth-child(1)",
        &[
            &quarantined.deposit_id.to_string(),
            &quarantined.account.to_string(),
            &quarantined.sweep_signature.to_string(),
            "Mint unresolved",
            &lamports_to_sol(sweepable_amount),
            &lamports_to_sol(amount_to_mint),
        ],
        "quarantined swept deposits",
    );
}

#[test]
fn should_display_minted_swept_deposits_with_amount_and_block_index() {
    init_state();
    init_schnorr_master_key();
    let minted = DepositFlow::queue(account(1), 400_000_000)
        .sweep(signature(0xAA))
        .succeed()
        .credit()
        .single_pending_mint()
        .mint(42);

    DashboardAssert::assert_that(dashboard()).has_table_row_value(
        "#minted-sweeps + table > tbody > tr:nth-child(1)",
        &[
            &minted.deposit_id.to_string(),
            &minted.account.to_string(),
            &lamports_to_sol(minted.minted_amount),
            &minted.mint_block_index.to_string(),
        ],
        "minted swept deposits",
    );
}

#[test]
fn should_paginate_minted_swept_deposits_across_multiple_pages() {
    use crate::dashboard::DEFAULT_PAGE_SIZE;

    init_state();
    init_schnorr_master_key();

    let total_minted_sweeps = DEFAULT_PAGE_SIZE + 1;
    for i in 0..total_minted_sweeps {
        DepositFlow::queue(account(i + 1), 400_000_000)
            .sweep(signature(i))
            .succeed()
            .credit()
            .single_pending_mint()
            .mint(i as u64);
    }

    let page1 = dashboard();
    assert_eq!(
        page1.minted_sweeps_table.current_page.len(),
        DEFAULT_PAGE_SIZE
    );
    assert!(page1.minted_sweeps_table.has_more_than_one_page());
    assert_eq!(page1.minted_sweeps_table.pagination.pages.len(), 2);
    assert_eq!(page1.minted_sweeps_table.pagination.current_page_index, 1);

    let page2 = dashboard_with_pagination(DashboardPaginationParameters {
        minted_sweeps_start: DEFAULT_PAGE_SIZE,
        ..Default::default()
    });
    assert_eq!(page2.minted_sweeps_table.current_page.len(), 1);
    assert_eq!(page2.minted_sweeps_table.pagination.current_page_index, 2);
}

#[test]
fn should_not_display_pagination_for_small_tables() {
    init_state();

    let rendered = dashboard().render().unwrap();
    assert!(
        !rendered.contains("Pages:"),
        "should not show pagination when tables are empty"
    );
}

#[test]
fn should_paginate_quarantined_swept_deposits_across_multiple_pages() {
    use crate::dashboard::DEFAULT_PAGE_SIZE;

    init_state();
    init_schnorr_master_key();

    let total_deposits = DEFAULT_PAGE_SIZE + 1;
    for deposit_id in 0..total_deposits {
        let sweep_signature = signature(deposit_id);
        queue_deposit(deposit_id as u64, account(deposit_id), 400_000_000);
        submit_sweep(sweep_signature, vec![deposit_id as u64]);
        succeed_transaction(sweep_signature);
        quarantine_sweep(sweep_signature);
    }

    let page1 = dashboard();
    assert_eq!(
        page1.quarantined_swept_deposits_table.current_page.len(),
        DEFAULT_PAGE_SIZE
    );
    assert_eq!(
        page1
            .quarantined_swept_deposits_table
            .pagination
            .pages
            .len(),
        2
    );
    assert_eq!(
        page1
            .quarantined_swept_deposits_table
            .pagination
            .current_page_index,
        1
    );

    let page2 = dashboard_with_pagination(DashboardPaginationParameters {
        quarantined_swept_deposits_start: DEFAULT_PAGE_SIZE,
        ..Default::default()
    });
    assert_eq!(page2.quarantined_swept_deposits_table.current_page.len(), 1);
    assert_eq!(
        page2
            .quarantined_swept_deposits_table
            .pagination
            .current_page_index,
        2
    );
}

// --- Withdrawal table tests ---

#[test]
fn should_display_all_withdrawal_statuses() {
    init_state();
    init_balance();

    // Pending
    accept_withdrawal(account(1), 0, 100_000_000);

    // Sent
    accept_withdrawal(account(2), 1, 200_000_000);
    submit_withdrawal(signature(0xCC), vec![1]);

    // Succeeded
    accept_withdrawal(account(3), 2, 300_000_000);
    submit_withdrawal(signature(0xDD), vec![2]);
    succeed_transaction(signature(0xDD));

    // Failed
    accept_withdrawal(account(4), 3, 400_000_000);
    submit_withdrawal(signature(0xEE), vec![3]);
    fail_transaction(signature(0xEE));

    let rendered_dashboard = dashboard();
    assert_eq!(rendered_dashboard.withdrawals_table.current_page.len(), 4);

    let statuses: Vec<&str> = rendered_dashboard
        .withdrawals_table
        .current_page
        .iter()
        .map(|withdrawal| withdrawal.status)
        .collect();
    assert!(statuses.contains(&"Pending"));
    assert!(statuses.contains(&"Sent"));
    assert!(statuses.contains(&"Succeeded"));
    assert!(statuses.contains(&"Failed"));
}

// --- Assertion helpers ---

struct DashboardAssert {
    rendered_html: String,
    actual: scraper::Html,
}

impl DashboardAssert {
    fn assert_that(dashboard: DashboardTemplate) -> Self {
        let rendered_html = dashboard.render().unwrap();
        Self {
            actual: scraper::Html::parse_document(&rendered_html),
            rendered_html,
        }
    }

    fn text_value(&self, selector: &str) -> String {
        let css_selector = scraper::Selector::parse(selector).unwrap();
        let element = self.actual.select(&css_selector).next().unwrap_or_else(|| {
            panic!(
                "expected element for selector '{selector}', got none. Rendered html: {}",
                self.rendered_html
            )
        });
        element.text().collect::<String>().trim().to_string()
    }

    fn has_link_matching(&self, selector: &str, predicate: impl Fn(&str) -> bool) -> &Self {
        let css_selector = scraper::Selector::parse(selector).unwrap();
        let element = self.actual.select(&css_selector).next().unwrap_or_else(|| {
            panic!(
                "expected element for selector '{selector}', got none. Rendered html: {}",
                self.rendered_html
            )
        });
        let href = element.value().attr("href").unwrap_or_else(|| {
            panic!(
                "expected href for selector '{selector}'. Rendered html: {}",
                self.rendered_html
            )
        });
        assert!(
            predicate(href),
            "Link href '{href}' did not match predicate for selector '{selector}'. Rendered html: {}",
            self.rendered_html
        );
        self
    }

    fn has_no_elements_matching(&self, selector: &str) -> &Self {
        let selector = scraper::Selector::parse(selector).unwrap();
        assert!(
            self.actual.select(&selector).next().is_none(),
            "expected no elements matching '{selector:?}', but found some. Rendered html: {}",
            self.rendered_html
        );
        self
    }

    fn has_string_value(&self, selector: &str, expected_value: &str, error_msg: &str) -> &Self {
        let css_selector = scraper::Selector::parse(selector).unwrap();
        let element = self.actual.select(&css_selector).next().unwrap_or_else(|| {
            panic!(
                "expected element for selector '{selector}', got none. Rendered html: {}",
                self.rendered_html
            )
        });
        let string_value = element.text().collect::<String>();
        assert_eq!(
            string_value.trim(),
            expected_value,
            "{}. Rendered html: {}",
            error_msg,
            self.rendered_html
        );
        self
    }

    fn has_table_row_value(
        &self,
        selector: &str,
        expected_values: &[&str],
        error_msg: &str,
    ) -> &Self {
        let css_selector = scraper::Selector::parse(selector).unwrap();
        let element = self.actual.select(&css_selector).next().unwrap_or_else(|| {
            panic!(
                "expected element for selector '{selector}', got none. Rendered html: {}",
                self.rendered_html
            )
        });
        let values: Vec<_> = element
            .text()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        assert_eq!(
            values, expected_values,
            "{}. Rendered html: {}",
            error_msg, self.rendered_html
        );
        self
    }

    fn has_links_satisfying<F: Fn(&str) -> bool, P: Fn(&str) -> bool>(
        &self,
        filter: F,
        predicate: P,
    ) -> &Self {
        let selector = scraper::Selector::parse("a").unwrap();
        let mut found = false;
        for link in self.actual.select(&selector) {
            let href = link.value().attr("href").expect("href not found");
            if filter(href) {
                found = true;
                assert!(
                    predicate(href),
                    "Link '{href}' does not satisfy predicate. Rendered html: {}",
                    self.rendered_html
                );
            }
        }
        assert!(
            found,
            "no links matched the filter. Rendered html: {}",
            self.rendered_html
        );
        self
    }
}
