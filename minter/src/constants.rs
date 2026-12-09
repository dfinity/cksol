use std::{num::NonZeroUsize, time::Duration};

/// Maximum number of concurrent calls to the SOL RPC canister.
pub const MAX_CONCURRENT_RPC_CALLS: usize = 10;

/// Maximum number of concurrent threshold signing requests to the management canister
/// in a single round of a timer.
pub const MAX_CONCURRENT_SIGNATURES: usize = 10;

/// Maximum number of attempts to fetch a recent block, each attempt consisting of
/// at most one `getSlot` and one `getBlock` call.
pub const GET_RECENT_BLOCK_MAX_TRIES: NonZeroUsize =
    NonZeroUsize::new(3).expect("BUG: the maximum number of tries must be non-zero");

/// Interval of the timer sweeping queued deposits, the same as withdrawal processing.
pub const SWEEP_DEPOSITS_DELAY: Duration = Duration::from_mins(1);

/// Interval of the timer scanning the balances of the watched deposit addresses that are
/// due for a scan. Together with the scan schedule and the capacity of the watchlist, the
/// tick rate bounds what the automatic deposit flow costs the minter (see section 3.1.1
/// of the design).
pub const SCAN_WATCHED_ADDRESSES_DELAY: Duration = Duration::from_mins(1);

/// Delay before retrying the minter public key fetch after it trapped. Deposits and
/// transfer creation stay unavailable until the key is recorded, so the retry is quick.
pub const MINTER_PUBLIC_KEY_RETRY_DELAY: Duration = Duration::from_secs(5);

/// Interval of the timer minting the pending mints of credited sweeps.
pub const PROCESS_PENDING_MINTS_DELAY: Duration = Duration::from_mins(1);

/// Maximum number of pending mints sent to the ckSOL ledger, one after the other,
/// in a single round of the minting timer.
pub const MAX_PENDING_MINTS_PER_ROUND: usize = 10;

/// Minimum configuration gap and amount of a new operating refill burn (0.001 SOL).
/// Keep this at least as large as the ckSOL ledger transfer fee, so burns do not
/// depend on the full-balance exception when another donation arrives.
pub const MIN_OPERATING_REFILL_LAMPORTS: u64 = 1_000_000;

/// The window within which the ckSOL ledger deduplicates transfers by their
/// `created_at_time`, matching `TRANSACTION_WINDOW` of the ICRC-1 ledger:
/// <https://github.com/dfinity/ic/blob/d3b3351fa343a893aea2cfa8d39ac6b0d507b477/rs/ledger_suite/icrc1/ledger/src/lib.rs#L65>
///
/// Retrying a pending mint beyond this window is no longer deduplicated, so a
/// pending mint older than that is quarantined instead of retried.
pub const LEDGER_DEDUPLICATION_WINDOW: Duration = Duration::from_hours(24);

/// Cycles to attach for `getTransaction` RPC calls.
///
/// The SOL RPC canister charges about 3.2B cycles for a `getTransaction`
/// request with the default 3-out-of-4 provider consensus and its default
/// response size estimate of 10 KiB, which fits a full sweep or withdrawal
/// transaction. The attached amount leaves a wide margin for provider or price
/// changes and for the SOL RPC canister doubling the response size estimate
/// after an oversized response; the unused part is refunded.
pub const GET_TRANSACTION_CYCLES: u128 = 50_000_000_000;

/// Cycles to attach for `getBalance` RPC calls.
///
/// The SOL RPC canister charges about 2.3B cycles for a `getBalance` request
/// with the default 3-out-of-4 provider consensus, comparable to `getSlot`
/// given the similarly small response (see section 3.3.2 of the design). The
/// attached amount leaves a wide margin for provider or price changes; the
/// unused part is refunded and never charged to the caller of `deposit_sol`.
pub const GET_BALANCE_CYCLES: u128 = 10_000_000_000;

/// Maximum number of addresses per `getMultipleAccounts` RPC call.
/// See <https://solana.com/docs/rpc/http/getmultipleaccounts>.
pub const MAX_ADDRESSES_PER_GET_MULTIPLE_ACCOUNTS: usize = 100;

/// Cycles to attach for a `getMultipleAccounts` RPC call reading one address,
/// on top of [`GET_MULTIPLE_ACCOUNTS_CYCLES_PER_ADDRESS`] for every address.
///
/// The SOL RPC canister prices the call like `getBalance` for a single
/// address: about 2.3B cycles with the default 3-out-of-4 provider consensus.
/// The attached amount, which the SOL RPC client attaches by default too,
/// leaves a wide margin for provider or price changes; the unused part is
/// refunded.
pub const GET_MULTIPLE_ACCOUNTS_BASE_CYCLES: u128 = 10_000_000_000;

/// Cycles to attach per address of a `getMultipleAccounts` RPC call, covering
/// the roughly 150 bytes of response an address without data adds, which
/// the SOL RPC canister charges about 23M cycles for (see section 3.3.2 of
/// the design); the unused part is refunded.
pub const GET_MULTIPLE_ACCOUNTS_CYCLES_PER_ADDRESS: u128 = 100_000_000;

/// Cycles to attach for `getSignatureStatuses` RPC calls.
///
/// The SOL RPC canister charges about 2.3B cycles for a `getSignatureStatuses`
/// request for one signature and about 10.7B cycles for 256 signatures, the
/// largest batch, with the default 3-out-of-4 provider consensus and its
/// default response size estimate of 256 bytes per signature. The attached
/// amount leaves a wide margin for provider or price changes and for the SOL
/// RPC canister doubling the response size estimate after an oversized
/// response; the unused part is refunded. Up to `MAX_CONCURRENT_RPC_CALLS`
/// requests run at once, so the minter needs that many times this amount
/// available.
pub const GET_SIGNATURE_STATUSES_CYCLES: u128 = 50_000_000_000;

/// Cycles to attach for `getAccountInfo` RPC calls.
///
/// The SOL RPC canister charges about 2.3B cycles for a `getAccountInfo`
/// request with the default 3-out-of-4 provider consensus, comparable to
/// `getBalance` since a nonce account holds only 80 bytes of state. The
/// attached amount leaves a wide margin for provider or price changes; the
/// unused part is refunded.
pub const GET_ACCOUNT_INFO_CYCLES: u128 = 10_000_000_000;

/// Cost in lamports per signature included in a Solana transaction.
///
/// See <https://solana.com/docs/core/fees#base-fee>.
pub const FEE_PER_SIGNATURE: u64 = 5_000;

/// Minimum lamport balance required to keep a zero-data Solana account
/// rent-exempt (i.e. exempt from being purged by the runtime).
///
/// See <https://solana.com/docs/core/rent#rent-exempt-minimum>.
pub const RENT_EXEMPTION_THRESHOLD: u64 = 890_880;

/// Transfer fee of the ckSOL ledger in lamports.
///
/// Deducted from the fee reimbursement of an SPL withdrawal whose ckSPL
/// burn the ledger rejected for a user-caused reason.
pub const CKSOL_LEDGER_TRANSACTION_FEE: u64 = 500;

/// Minimum lamport balance required to keep a classic SPL token account
/// (165 bytes of data) rent-exempt.
///
/// See <https://solana.com/docs/core/rent#rent-exempt-minimum>.
pub const CLASSIC_TOKEN_ACCOUNT_RENT_EXEMPTION: u64 = 2_039_280;

// The reserve must cover the highest rent that Solana charged for a classic token account.
const _: () = {
    const CLASSIC_TOKEN_ACCOUNT_SIZE: u64 = 165;
    const ACCOUNT_STORAGE_OVERHEAD: u64 = 128;
    const HIGHEST_LAMPORTS_PER_BYTE: u64 = 6_960;
    assert!(
        CLASSIC_TOKEN_ACCOUNT_RENT_EXEMPTION
            >= (CLASSIC_TOKEN_ACCOUNT_SIZE + ACCOUNT_STORAGE_OVERHEAD) * HIGHEST_LAMPORTS_PER_BYTE
    );
};

/// Initial ckSOL fee in lamports charged for an SPL withdrawal, excluding
/// the rent of the destination token account.
///
/// Later changes are recorded through `UpgradeArgs`.
pub const DEFAULT_SPL_WITHDRAWAL_FEE: u64 = 1_000_000;

/// Initial manual SPL consolidation fee. Later changes are recorded through UpgradeArgs.
pub const DEFAULT_SPL_DEPOSIT_CONSOLIDATION_FEE: u128 = 70_000_000_000;
