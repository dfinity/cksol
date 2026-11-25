use crate::{
    runtime::CanisterRuntime,
    state::event::{Event, EventType},
};
use ic_stable_structures::{
    DefaultMemoryImpl, StableLog,
    memory_manager::{MemoryId, MemoryManager, VirtualMemory},
};
use solana_address::Address;
use std::{cell::RefCell, collections::BTreeMap};

const EVENT_LOG_INDEX_MEMORY_ID: MemoryId = MemoryId::new(0);
const EVENT_LOG_DATA_MEMORY_ID: MemoryId = MemoryId::new(1);

type VMem = VirtualMemory<DefaultMemoryImpl>;
type EventLog = StableLog<Event, VMem, VMem>;

thread_local! {
    static MEMORY_MANAGER: RefCell<MemoryManager<DefaultMemoryImpl>> = RefCell::new(
        MemoryManager::init(DefaultMemoryImpl::default())
    );

    /// The log of the minter state modifications.
    static EVENTS: RefCell<EventLog> = MEMORY_MANAGER
        .with(|m|
              RefCell::new(
                  StableLog::init(
                      m.borrow().get(EVENT_LOG_INDEX_MEMORY_ID),
                      m.borrow().get(EVENT_LOG_DATA_MEMORY_ID)
                  ).expect("failed to initialize event log")
              )
        );

    static UNSTABLE_METRICS: RefCell<Metrics> = const { RefCell::new(Metrics::new()) };
}

/// The last successful read of the ckSOL top-up balance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TopUpBalanceRead {
    pub balance: u64,
    pub read_at: u64,
}

#[derive(Default)]
pub(crate) struct Metrics {
    pub post_upgrade_instructions_consumed: u64,
    pub failed_credit_attempts: BTreeMap<(FinalizedQueue, FailedCreditReason), u64>,
    pub failed_mint_attempts: BTreeMap<(MintQueue, FailedMintReason), u64>,
    pub withdrawal_transaction_rebroadcasts: u64,
    pub undecided_withdrawal_transactions: BTreeMap<UndecidedWithdrawalReason, u64>,
    pub deposit_address_scans: BTreeMap<ScanOutcome, u64>,
    pub automatic_deposit_rearms: BTreeMap<RearmOutcome, u64>,
    pub operating_top_up_balance: Option<TopUpBalanceRead>,
    pub operating_refill_errors: BTreeMap<OperatingRefillErrorReason, u64>,
    pub failed_spl_sweeps: BTreeMap<(Address, FailedSplTransferReason), u64>,
    pub failed_spl_withdrawals: BTreeMap<(Address, FailedSplTransferReason), u64>,
}

impl Metrics {
    const fn new() -> Self {
        Self {
            post_upgrade_instructions_consumed: 0,
            failed_credit_attempts: BTreeMap::new(),
            failed_mint_attempts: BTreeMap::new(),
            withdrawal_transaction_rebroadcasts: 0,
            undecided_withdrawal_transactions: BTreeMap::new(),
            deposit_address_scans: BTreeMap::new(),
            automatic_deposit_rearms: BTreeMap::new(),
            operating_top_up_balance: None,
            operating_refill_errors: BTreeMap::new(),
            failed_spl_sweeps: BTreeMap::new(),
            failed_spl_withdrawals: BTreeMap::new(),
        }
    }
}

/// Why an operating refill could not proceed or complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OperatingRefillErrorReason {
    BalanceOverflow,
    BalanceRead,
    DeduplicationExpired,
    TooOld,
    Rejected,
    CreatedInFuture,
    LedgerError,
    CallError,
}

impl OperatingRefillErrorReason {
    pub const ALL: [Self; 8] = [
        Self::BalanceOverflow,
        Self::BalanceRead,
        Self::DeduplicationExpired,
        Self::TooOld,
        Self::Rejected,
        Self::CreatedInFuture,
        Self::LedgerError,
        Self::CallError,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::BalanceOverflow => "balance_overflow",
            Self::BalanceRead => "balance_read",
            Self::DeduplicationExpired => "deduplication_expired",
            Self::TooOld => "too_old",
            Self::Rejected => "rejected",
            Self::CreatedInFuture => "created_in_future",
            Self::LedgerError => "ledger_error",
            Self::CallError => "call_error",
        }
    }
}

pub(crate) fn record_operating_refill_error(reason: OperatingRefillErrorReason) {
    with_unstable_metrics_mut(|m| *m.operating_refill_errors.entry(reason).or_insert(0) += 1);
}

pub(crate) fn operating_refill_error_count(reason: OperatingRefillErrorReason) -> u64 {
    with_unstable_metrics(|m| m.operating_refill_errors.get(&reason).copied().unwrap_or(0))
}

/// What the balance scan of one watched deposit address led to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScanOutcome {
    Queued,
    BelowMinimum,
    Failed,
}

impl ScanOutcome {
    pub const ALL: [Self; 3] = [Self::Queued, Self::BelowMinimum, Self::Failed];

    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::BelowMinimum => "below_minimum",
            Self::Failed => "failed",
        }
    }
}

pub(crate) fn record_deposit_address_scans(outcome: ScanOutcome, count: u64) {
    with_unstable_metrics_mut(|m| *m.deposit_address_scans.entry(outcome).or_insert(0) += count);
}

pub(crate) fn deposit_address_scan_count(outcome: ScanOutcome) -> u64 {
    with_unstable_metrics(|m| m.deposit_address_scans.get(&outcome).copied().unwrap_or(0))
}

/// Whether the account of an automatic deposit dropped with its sweep was put back on the
/// watchlist.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RearmOutcome {
    Rearmed,
    WatchlistFull,
}

impl RearmOutcome {
    pub const ALL: [Self; 2] = [Self::Rearmed, Self::WatchlistFull];

    pub fn label(self) -> &'static str {
        match self {
            Self::Rearmed => "rearmed",
            Self::WatchlistFull => "watchlist_full",
        }
    }
}

pub(crate) fn record_automatic_deposit_rearm(outcome: RearmOutcome) {
    with_unstable_metrics_mut(|m| *m.automatic_deposit_rearms.entry(outcome).or_insert(0) += 1);
}

pub(crate) fn automatic_deposit_rearm_count(outcome: RearmOutcome) -> u64 {
    with_unstable_metrics(|m| {
        m.automatic_deposit_rearms
            .get(&outcome)
            .copied()
            .unwrap_or(0)
    })
}

/// The queues of observed sweeps that settle on a timer, each with its own rotation cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FinalizedQueue {
    Sol,
    Spl,
    FailedSpl,
}

impl FinalizedQueue {
    pub(crate) const ALL: [Self; 3] = [Self::Sol, Self::Spl, Self::FailedSpl];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Sol => "sol",
            Self::Spl => "spl",
            Self::FailedSpl => "failed_spl",
        }
    }

    pub(crate) fn record_failed_credit(self, reason: FailedCreditReason) {
        with_unstable_metrics_mut(|m| {
            *m.failed_credit_attempts.entry((self, reason)).or_insert(0) += 1
        });
    }
}

/// Why an attempt to credit the deposits of a finalized sweep failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FailedCreditReason {
    NotFound,
    RpcError,
    InvalidResponse,
    Unreadable,
    Mismatch,
}

impl FailedCreditReason {
    pub const ALL: [Self; 5] = [
        Self::NotFound,
        Self::RpcError,
        Self::InvalidResponse,
        Self::Unreadable,
        Self::Mismatch,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::RpcError => "rpc_error",
            Self::InvalidResponse => "invalid_response",
            Self::Unreadable => "unreadable",
            Self::Mismatch => "mismatch",
        }
    }
}

pub(crate) fn failed_credit_attempt_count(
    queue: FinalizedQueue,
    reason: FailedCreditReason,
) -> u64 {
    with_unstable_metrics(|m| {
        m.failed_credit_attempts
            .get(&(queue, reason))
            .copied()
            .unwrap_or(0)
    })
}

/// The queues of pending mints whose failures are counted separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum MintQueue {
    Sol,
    Spl,
    SplCkSolRefund,
    SplReimbursement,
}

impl MintQueue {
    pub(crate) const ALL: [Self; 4] = [
        Self::Sol,
        Self::Spl,
        Self::SplCkSolRefund,
        Self::SplReimbursement,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Sol => "sol",
            Self::Spl => "spl",
            Self::SplCkSolRefund => "spl_cksol_refund",
            Self::SplReimbursement => "spl_reimbursement",
        }
    }

    pub(crate) fn record_failed_mint(self, reason: FailedMintReason) {
        with_unstable_metrics_mut(|m| {
            *m.failed_mint_attempts.entry((self, reason)).or_insert(0) += 1
        });
    }
}

/// Why an attempt to mint a pending deposit on the ckSOL ledger failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FailedMintReason {
    Expired,
    Rejected,
    LedgerError,
    CreatedInFuture,
    CallError,
    UnknownOutcome,
}

impl FailedMintReason {
    pub const ALL: [Self; 6] = [
        Self::Expired,
        Self::Rejected,
        Self::LedgerError,
        Self::CreatedInFuture,
        Self::CallError,
        Self::UnknownOutcome,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Rejected => "rejected",
            Self::LedgerError => "ledger_error",
            Self::CreatedInFuture => "created_in_future",
            Self::CallError => "call_error",
            Self::UnknownOutcome => "unknown_outcome",
        }
    }
}

pub(crate) fn failed_mint_attempt_count(queue: MintQueue, reason: FailedMintReason) -> u64 {
    with_unstable_metrics(|m| {
        m.failed_mint_attempts
            .get(&(queue, reason))
            .copied()
            .unwrap_or(0)
    })
}

/// Why the token transfer of an SPL sweep or an SPL withdrawal failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FailedSplTransferReason {
    FrozenAccount,
    MissingAccount,
    Other,
}

impl FailedSplTransferReason {
    pub const ALL: [Self; 3] = [Self::FrozenAccount, Self::MissingAccount, Self::Other];

    pub fn label(self) -> &'static str {
        match self {
            Self::FrozenAccount => "frozen_account",
            Self::MissingAccount => "missing_account",
            Self::Other => "other",
        }
    }
}

pub(crate) fn record_failed_spl_sweep(mint: Address, reason: FailedSplTransferReason) {
    with_unstable_metrics_mut(|m| *m.failed_spl_sweeps.entry((mint, reason)).or_insert(0) += 1);
}

pub(crate) fn failed_spl_sweep_count(mint: Address, reason: FailedSplTransferReason) -> u64 {
    with_unstable_metrics(|m| {
        m.failed_spl_sweeps
            .get(&(mint, reason))
            .copied()
            .unwrap_or(0)
    })
}

pub(crate) fn record_failed_spl_withdrawal(mint: Address, reason: FailedSplTransferReason) {
    with_unstable_metrics_mut(|m| {
        *m.failed_spl_withdrawals.entry((mint, reason)).or_insert(0) += 1
    });
}

pub(crate) fn failed_spl_withdrawal_count(mint: Address, reason: FailedSplTransferReason) -> u64 {
    with_unstable_metrics(|m| {
        m.failed_spl_withdrawals
            .get(&(mint, reason))
            .copied()
            .unwrap_or(0)
    })
}

/// Why an in-flight withdrawal transaction was left undecided by a finalization round.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum UndecidedWithdrawalReason {
    StaleNonce,
    NonceReadFailed,
    UnresolvedOutcome,
}

impl UndecidedWithdrawalReason {
    pub const ALL: [Self; 3] = [
        Self::StaleNonce,
        Self::NonceReadFailed,
        Self::UnresolvedOutcome,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::StaleNonce => "stale_nonce",
            Self::NonceReadFailed => "nonce_read_failed",
            Self::UnresolvedOutcome => "unresolved_outcome",
        }
    }
}

pub(crate) fn set_undecided_withdrawal_transactions(
    counts: BTreeMap<UndecidedWithdrawalReason, u64>,
) {
    with_unstable_metrics_mut(|m| m.undecided_withdrawal_transactions = counts);
}

pub(crate) fn undecided_withdrawal_transaction_count(reason: UndecidedWithdrawalReason) -> u64 {
    with_unstable_metrics(|m| {
        m.undecided_withdrawal_transactions
            .get(&reason)
            .copied()
            .unwrap_or(0)
    })
}

/// Appends the event to the event log.
pub fn record_event<R: CanisterRuntime>(payload: EventType, runtime: &R) {
    EVENTS
        .with(|events| {
            events.borrow().append(&Event {
                timestamp: runtime.time(),
                payload,
            })
        })
        .expect("recording an event should succeed");
}

/// Returns the total number of events in the audit log.
pub fn total_event_count() -> u64 {
    EVENTS.with(|events| events.borrow().len())
}

pub(crate) fn with_unstable_metrics<F, R>(f: F) -> R
where
    F: FnOnce(&Metrics) -> R,
{
    UNSTABLE_METRICS.with(|m| f(&m.borrow()))
}

pub(crate) fn with_unstable_metrics_mut<F, R>(f: F) -> R
where
    F: FnOnce(&mut Metrics) -> R,
{
    UNSTABLE_METRICS.with(|m| f(&mut m.borrow_mut()))
}

pub fn with_event_iter<F, R>(f: F) -> R
where
    F: for<'a> FnOnce(Box<dyn Iterator<Item = Event> + 'a>) -> R,
{
    EVENTS.with(|events| f(Box::new(events.borrow().iter())))
}

#[cfg(any(test, feature = "canbench-rs"))]
pub(crate) fn reset_events() {
    MEMORY_MANAGER.with(|m| {
        EVENTS.with(|events| {
            *events.borrow_mut() = StableLog::new(
                m.borrow().get(EVENT_LOG_INDEX_MEMORY_ID),
                m.borrow().get(EVENT_LOG_DATA_MEMORY_ID),
            );
        });
    });
}
