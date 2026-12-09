use candid::Principal;
use canlog::{Log, Sort};
use cksol_minter::{
    address::{fetch_and_record_minter_public_key, minter_address},
    deposit::{
        automatic::{SCAN_WATCHED_ADDRESSES_DELAY, scan_watched_addresses},
        spl::{SWEEP_SPL_DEPOSITS_DELAY, process_pending_spl_mints, sweep_queued_spl_deposits},
        sweep::{
            PROCESS_PENDING_MINTS_DELAY, SWEEP_DEPOSITS_DELAY, process_pending_mints,
            sweep_queued_deposits,
        },
    },
    monitor::{FINALIZE_TRANSACTIONS_DELAY, finalize_transactions},
    operating_balance::{
        OPERATING_REFILL_DELAY, operating_top_up_account, refill_operating_balance,
    },
    runtime::IcCanisterRuntime,
    state::read_state,
    utils::timed_sized_map::Timestamp,
    withdraw::{
        WITHDRAWAL_PROCESSING_DELAY, process_pending_withdrawals,
        spl::{process_pending_cksol_refunds, process_pending_reimbursements},
    },
};
use cksol_types::{
    Address, DepositSolArgs, DepositSolError, DepositSolId, DepositSolStatus, DepositSplArgs,
    DepositSplError, DepositSplId, DepositSplStatus, GetDepositAddressArgs, MinterInfo,
    OperatingBalance, StandardRecord, WatchDepositAddressArgs, WatchDepositAddressError,
    WatchDepositAddressOk, WithdrawSolArgs, WithdrawSolError, WithdrawSolOk, WithdrawSolStatus,
    WithdrawSolStatusArgs, WithdrawSplArgs, WithdrawSplError, WithdrawSplOk, WithdrawSplStatus,
    WithdrawSplStatusArgs,
};
use cksol_types_internal::{MinterArg, log::Priority};
use ic_http_types::{HttpRequest, HttpResponse, HttpResponseBuilder};
use ic_metrics_encoder::MetricsEncoder;
use icrc_ledger_types::{
    icrc1::account::{Account, Subaccount},
    icrc21::{errors::Icrc21Error, requests::ConsentMessageRequest, responses::ConsentInfo},
};
use std::{str::FromStr, time::Duration};

#[cfg(not(feature = "canbench-rs"))]
#[ic_cdk::init]
fn init(args: MinterArg) {
    match args {
        MinterArg::Init(init) => {
            cksol_minter::lifecycle::init(init, IcCanisterRuntime::new());
        }
        MinterArg::Upgrade(_) => {
            ic_cdk::trap("cannot init canister state with upgrade args");
        }
    }
    setup_timers();
}

// Benchmark functions handle their own state setup,
// so the canister init is a no-op.
#[cfg(feature = "canbench-rs")]
#[ic_cdk::init]
fn init() {}

#[ic_cdk::pre_upgrade]
fn pre_upgrade() {
    cksol_minter::lifecycle::pre_upgrade(IcCanisterRuntime::new());
}

#[ic_cdk::post_upgrade]
fn post_upgrade(args: Option<MinterArg>) {
    match args {
        Some(MinterArg::Init(_)) => {
            ic_cdk::trap("cannot upgrade canister state with init args");
        }
        Some(MinterArg::Upgrade(args)) => {
            cksol_minter::lifecycle::post_upgrade(Some(args), IcCanisterRuntime::new());
        }
        None => {
            cksol_minter::lifecycle::post_upgrade(None, IcCanisterRuntime::new());
        }
    }
    setup_timers();
}

#[ic_cdk::update]
fn get_deposit_address(args: GetDepositAddressArgs) -> Address {
    let account = assert_valid_deposit_account(args.owner, args.subaccount);
    cksol_minter::address::get_deposit_address(&account).into()
}

#[ic_cdk::update]
async fn deposit_sol(args: DepositSolArgs) -> Result<DepositSolId, DepositSolError> {
    let account = resolve_account(args.owner, args.subaccount);
    cksol_minter::deposit::sweep::deposit_sol(&IcCanisterRuntime::new(), account).await
}

#[ic_cdk::query]
fn deposit_sol_status(deposit_id: DepositSolId) -> DepositSolStatus {
    cksol_minter::deposit::sweep::deposit_status(deposit_id)
}

#[ic_cdk::update]
fn watch_deposit_address(
    args: WatchDepositAddressArgs,
) -> Result<WatchDepositAddressOk, WatchDepositAddressError> {
    let account = assert_non_anonymous_account(None, args.subaccount);
    cksol_minter::deposit::automatic::watch_deposit_address(&IcCanisterRuntime::new(), account)
}

#[ic_cdk::update]
async fn withdraw_sol(args: WithdrawSolArgs) -> Result<WithdrawSolOk, WithdrawSolError> {
    let account = assert_non_anonymous_account(None, args.from_subaccount);

    cksol_minter::withdraw::withdraw(
        &IcCanisterRuntime::new(),
        account,
        args.amount,
        args.address,
    )
    .await
}

#[ic_cdk::update]
fn withdraw_sol_status(args: WithdrawSolStatusArgs) -> WithdrawSolStatus {
    cksol_minter::withdraw::withdrawal_status(args.block_index)
}

#[ic_cdk::update]
async fn withdraw_spl(args: WithdrawSplArgs) -> Result<WithdrawSplOk, WithdrawSplError> {
    let account = assert_non_anonymous_account(None, args.from_subaccount);

    cksol_minter::withdraw::spl::withdraw(
        &IcCanisterRuntime::new(),
        account,
        args.mint.into(),
        args.amount,
        &args.address,
    )
    .await
}

#[ic_cdk::update]
fn withdraw_spl_status(args: WithdrawSplStatusArgs) -> WithdrawSplStatus {
    cksol_minter::withdraw::spl::withdrawal_status(args.cksol_burn_block_index)
}

#[ic_cdk::update]
fn icrc21_canister_call_consent_message(
    consent_msg_request: ConsentMessageRequest,
) -> Result<ConsentInfo, Icrc21Error> {
    cksol_minter::icrc21::icrc21_canister_call_consent_message(consent_msg_request)
}

#[ic_cdk::query]
fn icrc10_supported_standards() -> Vec<StandardRecord> {
    cksol_minter::icrc21::icrc10_supported_standards()
}

#[ic_cdk::query]
fn get_events(
    args: cksol_types_internal::event::GetEventsArgs,
) -> cksol_types_internal::event::GetEventsResult {
    use cksol_types_internal::event;

    const MAX_EVENTS_PER_RESPONSE: u64 = 2_000;

    let events = cksol_minter::storage::with_event_iter(|it| {
        it.skip(args.start as usize)
            .take(args.length.min(MAX_EVENTS_PER_RESPONSE) as usize)
            .map(event::Event::from)
            .collect()
    });
    event::GetEventsResult {
        events,
        total_event_count: cksol_minter::storage::total_event_count(),
    }
}

#[ic_cdk::query]
fn get_minter_info() -> MinterInfo {
    read_state(|s| MinterInfo {
        deposit_sol_fee: s.deposit_sol_fee(),
        minimum_withdrawal_amount: s.minimum_withdrawal_amount(),
        minimum_deposit_amount: s.minimum_deposit_amount(),
        withdrawal_fee: s.withdrawal_fee(),
        deposit_sol_required_cycles: s.deposit_sol_required_cycles(),
        balance: s.balance(),
        minter_address: s
            .minter_public_key()
            .map(|key| minter_address(key).to_string()),
        nonce_accounts: s
            .nonce_pool_addresses()
            .iter()
            .map(|address| address.to_string())
            .collect(),
        automatic_deposit_fee: s.automatic_deposit_fee(),
        collected_automatic_deposit_fees: Some(s.collected_automatic_deposit_fees()),
        supported_spl_tokens: Some(s.supported_spl_tokens()),
        deposit_spl_required_cycles: Some(s.deposit_spl_required_cycles()),
        spl_deposit_consolidation_fee: Some(s.spl_deposit_consolidation_fee()),
        collected_spl_deposit_fees: Some(s.collected_spl_deposit_fees()),
        collected_spl_withdrawal_fees: Some(s.all_collected_spl_withdrawal_fees()),
        spl_withdrawals_halted: Some(s.spl_withdrawals_halted()),
    })
}

#[ic_cdk::query(hidden = true)]
fn http_request(request: HttpRequest) -> HttpResponse {
    match request.path() {
        "/dashboard" => {
            use askama::Template;
            use cksol_minter::dashboard::{DashboardPaginationParameters, DashboardTemplate};
            let pagination = match DashboardPaginationParameters::from_query_params(&request) {
                Ok(p) => p,
                Err(e) => {
                    return HttpResponseBuilder::bad_request()
                        .with_body_and_content_length(e)
                        .build();
                }
            };
            let now = Timestamp::from_nanos(ic_cdk::api::time());
            let dashboard = read_state(|state| {
                DashboardTemplate::from_state(state, ic_cdk::api::canister_self(), now, pagination)
            });
            HttpResponseBuilder::ok()
                .header("Content-Type", "text/html; charset=utf-8")
                .with_body_and_content_length(dashboard.render().unwrap())
                .build()
        }
        "/metrics" => {
            let mut writer = MetricsEncoder::new(vec![], ic_cdk::api::time() as i64 / 1_000_000);

            match read_state(|s| cksol_minter::metrics::encode_metrics(&mut writer, s)) {
                Ok(()) => HttpResponseBuilder::ok()
                    .header("Content-Type", "text/plain; version=0.0.4")
                    .header("Cache-Control", "no-store")
                    .with_body_and_content_length(writer.into_inner())
                    .build(),
                Err(err) => {
                    HttpResponseBuilder::server_error(format!("Failed to encode metrics: {err}"))
                        .build()
                }
            }
        }
        "/logs" => {
            let max_skip_timestamp = match request.raw_query_param("time") {
                Some(arg) => match u64::from_str(arg) {
                    Ok(value) => value,
                    Err(_) => {
                        return HttpResponseBuilder::bad_request()
                            .with_body_and_content_length("failed to parse the 'time' parameter")
                            .build();
                    }
                },
                None => 0,
            };

            let mut log: Log<Priority> = Default::default();

            match request.raw_query_param("priority").map(Priority::from_str) {
                Some(Ok(priority)) => match priority {
                    Priority::Error => log.push_logs(Priority::Error),
                    Priority::Info => log.push_logs(Priority::Info),
                    Priority::Debug => log.push_logs(Priority::Debug),
                },
                Some(Err(_)) | None => {
                    log.push_logs(Priority::Error);
                    log.push_logs(Priority::Info);
                    log.push_logs(Priority::Debug);
                }
            }

            log.entries
                .retain(|entry| entry.timestamp >= max_skip_timestamp);

            fn ordering_from_query_params(sort: Option<&str>, max_skip_timestamp: u64) -> Sort {
                match sort.map(Sort::from_str) {
                    Some(Ok(order)) => order,
                    Some(Err(_)) | None => {
                        if max_skip_timestamp == 0 {
                            Sort::Ascending
                        } else {
                            Sort::Descending
                        }
                    }
                }
            }

            log.sort_logs(ordering_from_query_params(
                request.raw_query_param("sort"),
                max_skip_timestamp,
            ));

            const MAX_BODY_SIZE: usize = 2_000_000;
            HttpResponseBuilder::ok()
                .header("Content-Type", "application/json; charset=utf-8")
                .with_body_and_content_length(log.serialize_logs(MAX_BODY_SIZE))
                .build()
        }
        _ => HttpResponseBuilder::not_found().build(),
    }
}

fn resolve_account(owner: Option<Principal>, subaccount: Option<Subaccount>) -> Account {
    let owner = owner.unwrap_or_else(ic_cdk::api::msg_caller);
    Account { owner, subaccount }
}

fn assert_non_anonymous_account(
    owner: Option<Principal>,
    subaccount: Option<Subaccount>,
) -> Account {
    let account = resolve_account(owner, subaccount);
    cksol_minter::utils::assert_non_anonymous_account(&account);
    account
}

fn assert_valid_deposit_account(
    owner: Option<Principal>,
    subaccount: Option<Subaccount>,
) -> Account {
    let account = resolve_account(owner, subaccount);
    cksol_minter::utils::assert_valid_deposit_owner(&account, ic_cdk::api::canister_self());
    account
}

#[ic_cdk::query]
fn get_operating_balance() -> OperatingBalance {
    OperatingBalance {
        balance: read_state(|s| s.operating_balance().balance()),
        top_up_account: operating_top_up_account(ic_cdk::api::canister_self()),
    }
}

#[ic_cdk::update]
async fn deposit_spl(args: DepositSplArgs) -> Result<DepositSplId, DepositSplError> {
    let account = resolve_account(args.owner, args.subaccount);
    cksol_minter::deposit::spl::deposit_spl(&IcCanisterRuntime::new(), account, args.mint).await
}

#[ic_cdk::query]
fn deposit_spl_status(deposit_id: DepositSplId) -> DepositSplStatus {
    cksol_minter::deposit::spl::deposit_spl_status(deposit_id)
}

fn setup_timers() {
    ic_cdk_timers::set_timer(Duration::from_secs(0), async {
        fetch_and_record_minter_public_key(IcCanisterRuntime::new()).await;
    });
    ic_cdk_timers::set_timer_interval(WITHDRAWAL_PROCESSING_DELAY, async || {
        process_pending_withdrawals(IcCanisterRuntime::new()).await;
    });
    ic_cdk_timers::set_timer_interval(SWEEP_DEPOSITS_DELAY, async || {
        sweep_queued_deposits(IcCanisterRuntime::new()).await;
    });
    ic_cdk_timers::set_timer_interval(SWEEP_SPL_DEPOSITS_DELAY, async || {
        sweep_queued_spl_deposits(IcCanisterRuntime::new()).await;
    });
    ic_cdk_timers::set_timer_interval(PROCESS_PENDING_MINTS_DELAY, async || {
        process_pending_mints(IcCanisterRuntime::new()).await;
    });
    ic_cdk_timers::set_timer_interval(PROCESS_PENDING_MINTS_DELAY, async || {
        process_pending_spl_mints(IcCanisterRuntime::new()).await;
    });
    ic_cdk_timers::set_timer_interval(PROCESS_PENDING_MINTS_DELAY, async || {
        process_pending_cksol_refunds(IcCanisterRuntime::new()).await;
    });
    ic_cdk_timers::set_timer_interval(PROCESS_PENDING_MINTS_DELAY, async || {
        process_pending_reimbursements(IcCanisterRuntime::new()).await;
    });
    ic_cdk_timers::set_timer_interval(FINALIZE_TRANSACTIONS_DELAY, async || {
        finalize_transactions(IcCanisterRuntime::new()).await;
    });
    ic_cdk_timers::set_timer_interval(SCAN_WATCHED_ADDRESSES_DELAY, async || {
        scan_watched_addresses(IcCanisterRuntime::new()).await;
    });
    ic_cdk_timers::set_timer_interval(OPERATING_REFILL_DELAY, async || {
        refill_operating_balance(IcCanisterRuntime::new()).await;
    });
}

fn main() {}

#[test]
fn check_candid_interface_compatibility() {
    use candid_parser::utils::{CandidSource, service_equal};

    candid::export_service!();

    let new_interface = __export_service();

    // check the public interface against the actual one
    let old_interface = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("cksol_minter.did");

    service_equal(
        CandidSource::Text(dbg!(&new_interface)),
        CandidSource::File(old_interface.as_path()),
    )
    .unwrap();
}
