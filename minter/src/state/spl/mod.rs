use super::{InvalidStateError, State};
use candid::Principal;
use cksol_types::{CollectedSplDepositFees, CollectedSplWithdrawalFees, Lamport, SplTokenInfo};
use cksol_types_internal::{SplTokenRegistration, SplTokenUpdate};
use solana_address::{Address, address};
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

#[cfg(test)]
mod tests;

const CLASSIC_TOKEN_PROGRAM: Address = address!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const MAX_SYMBOL_BYTES: usize = 20;

/// Immutable token identity and mutable token settings, rebuilt from upgrade events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupportedSplToken {
    pub mint: Address,
    pub token_program: Address,
    pub decimals: u8,
    pub ledger_id: Principal,
    pub symbol: String,
    pub minimum_deposit_amount: u64,
    pub deposit_fee: u64,
    pub deposits_paused: bool,
    pub withdrawal_fee_token: u64,
}

fn invalid(message: impl Into<String>) -> InvalidStateError {
    InvalidStateError::InvalidSplToken(message.into())
}

fn parse_address(value: &str) -> Result<Address, InvalidStateError> {
    Address::from_str(value)
        .map_err(|error| invalid(format!("Invalid SPL address {value}: {error}")))
}

fn validate_canister_id(id: Principal) -> Result<(), InvalidStateError> {
    if id == Principal::anonymous() || id == Principal::management_canister() {
        return Err(invalid(
            "SPL ledger IDs cannot be anonymous or management principals",
        ));
    }
    Ok(())
}

impl SupportedSplToken {
    fn from_registration(args: SplTokenRegistration) -> Result<Self, InvalidStateError> {
        Ok(Self {
            mint: parse_address(&args.mint)?,
            token_program: parse_address(&args.token_program)?,
            decimals: args.decimals,
            ledger_id: args.ledger_id,
            symbol: args.symbol,
            minimum_deposit_amount: args.minimum_deposit_amount,
            deposit_fee: args.deposit_fee,
            deposits_paused: args.deposits_paused,
            withdrawal_fee_token: args.withdrawal_fee_token.unwrap_or(0),
        })
    }

    fn validate(&self) -> Result<(), InvalidStateError> {
        if self.token_program != CLASSIC_TOKEN_PROGRAM {
            return Err(invalid("Only the classic SPL Token program is supported"));
        }

        validate_canister_id(self.ledger_id)?;

        if self.symbol.is_empty()
            || self.symbol.len() > MAX_SYMBOL_BYTES
            || self.symbol.trim() != self.symbol
            || !self
                .symbol
                .bytes()
                .all(|byte| byte.is_ascii_graphic() || byte == b' ')
        {
            return Err(invalid(
                "SPL symbol must be 1 to 20 printable ASCII bytes with no leading or trailing spaces",
            ));
        }

        self.validate_amounts()
    }

    fn update_settings(&mut self, update: SplTokenUpdate) {
        if let Some(minimum) = update.minimum_deposit_amount {
            self.minimum_deposit_amount = minimum;
        }
        if let Some(fee) = update.deposit_fee {
            self.deposit_fee = fee;
        }
        if let Some(paused) = update.deposits_paused {
            self.deposits_paused = paused;
        }
        if let Some(fee) = update.withdrawal_fee_token {
            self.withdrawal_fee_token = fee;
        }
    }

    fn validate_amounts(&self) -> Result<(), InvalidStateError> {
        if self.minimum_deposit_amount == 0 {
            return Err(invalid("SPL minimum net deposit must be greater than zero"));
        }
        self.minimum_deposit_amount
            .checked_add(self.deposit_fee)
            .ok_or_else(|| invalid("SPL minimum deposit plus fee exceeds u64"))?;
        Ok(())
    }

    fn info(&self, withdrawal_fee_cksol: Lamport, refundable_rent: Lamport) -> SplTokenInfo {
        SplTokenInfo {
            mint: self.mint.into(),
            token_program: self.token_program.into(),
            decimals: self.decimals,
            ledger_id: self.ledger_id,
            symbol: self.symbol.clone(),
            minimum_deposit_amount: self.minimum_deposit_amount,
            deposit_fee: self.deposit_fee,
            deposits_paused: self.deposits_paused,
            withdrawal_fee_token: self.withdrawal_fee_token,
            minimum_withdrawal_amount: self.withdrawal_fee_token.saturating_add(1),
            withdrawal_fee_cksol,
            refundable_rent,
            // A query must not trap on a fee setting near the maximum.
            total_withdrawal_fee_cksol: withdrawal_fee_cksol.saturating_add(refundable_rent),
        }
    }
}

impl State {
    /// Supported SPL tokens in deterministic mint-address order.
    pub fn supported_spl_tokens(&self) -> Vec<SplTokenInfo> {
        self.supported_spl_tokens
            .values()
            .map(|token| {
                token.info(
                    self.spl_withdrawal_fee(),
                    self.spl_withdrawal_rent_reserve(),
                )
            })
            .collect()
    }

    /// Supported SPL mints in deterministic mint-address order.
    pub fn supported_spl_mints(&self) -> impl Iterator<Item = &Address> {
        self.supported_spl_tokens.keys()
    }

    /// The collected deposit fees of every supported SPL token, in mint-address order.
    pub fn collected_spl_deposit_fees(&self) -> Vec<CollectedSplDepositFees> {
        self.supported_spl_tokens
            .keys()
            .map(|mint| CollectedSplDepositFees {
                mint: (*mint).into(),
                amount: self.spl_deposits.collected_deposit_fees(mint),
            })
            .collect()
    }

    /// The collected withdrawal fees of every supported SPL token, in mint-address order.
    pub fn all_collected_spl_withdrawal_fees(&self) -> Vec<CollectedSplWithdrawalFees> {
        self.supported_spl_tokens
            .keys()
            .map(|mint| CollectedSplWithdrawalFees {
                mint: (*mint).into(),
                amount: self.collected_spl_withdrawal_fees(mint),
            })
            .collect()
    }

    /// The registered identity and current settings for one mint.
    pub fn supported_spl_token(&self, mint: &Address) -> Option<&SupportedSplToken> {
        self.supported_spl_tokens.get(mint)
    }

    /// Stages an entire registry update before changing the live registry.
    /// No RPC or ledger call is needed, including during replay.
    pub(super) fn updated_spl_tokens(
        &self,
        additions: Option<Vec<SplTokenRegistration>>,
        updates: Option<Vec<SplTokenUpdate>>,
    ) -> Result<BTreeMap<Address, SupportedSplToken>, InvalidStateError> {
        // Only this copy is mutated. State::upgrade assigns it before validating the complete state.
        let mut tokens = self.supported_spl_tokens.clone();
        let added_mints = register_tokens(&mut tokens, additions.unwrap_or_default())?;
        update_settings(&mut tokens, updates.unwrap_or_default(), &added_mints)?;

        Ok(tokens)
    }
}

/// Adds registrations without replacing an existing mint.
fn register_tokens(
    tokens: &mut BTreeMap<Address, SupportedSplToken>,
    additions: Vec<SplTokenRegistration>,
) -> Result<BTreeSet<Address>, InvalidStateError> {
    let mut added_mints = BTreeSet::new();
    for args in additions {
        let token = SupportedSplToken::from_registration(args)?;
        if tokens.contains_key(&token.mint) {
            return Err(invalid(format!(
                "SPL mint {} is already registered",
                token.mint
            )));
        }
        added_mints.insert(token.mint);
        tokens.insert(token.mint, token);
    }
    Ok(added_mints)
}

/// Updates each existing mint at most once. New registrations cannot also be updated.
fn update_settings(
    tokens: &mut BTreeMap<Address, SupportedSplToken>,
    updates: Vec<SplTokenUpdate>,
    added_mints: &BTreeSet<Address>,
) -> Result<(), InvalidStateError> {
    let mut updated_mints = BTreeSet::new();
    for args in updates {
        let mint = parse_address(&args.mint)?;
        if updated_mints.contains(&mint) {
            return Err(invalid(format!("Duplicate SPL update for {mint}")));
        }
        updated_mints.insert(mint);
        if added_mints.contains(&mint) {
            return Err(invalid(format!(
                "Cannot register and update SPL mint {mint} together"
            )));
        }
        let token = tokens
            .get_mut(&mint)
            .ok_or_else(|| invalid(format!("SPL mint {mint} is not registered")))?;
        token.update_settings(args);
    }
    Ok(())
}

/// Validates stored token settings and registry-wide canister identities.
/// Called by State::validate after applying upgrade settings.
pub(super) fn validate_tokens(
    tokens: &BTreeMap<Address, SupportedSplToken>,
    cksol_ledger_id: Principal,
    sol_rpc_canister_id: Principal,
) -> Result<(), InvalidStateError> {
    let mut canister_ids = BTreeSet::from([cksol_ledger_id, sol_rpc_canister_id]);
    for token in tokens.values() {
        token.validate()?;
        // Native token transfers also move lamports. SOL uses the ckSOL flow.
        if token.mint == spl_token_interface::native_mint::ID {
            return Err(invalid("The wrapped SOL mint is not supported"));
        }
        if !canister_ids.insert(token.ledger_id) {
            return Err(invalid(format!(
                "SPL ledger {} is already in use",
                token.ledger_id
            )));
        }
    }
    Ok(())
}
