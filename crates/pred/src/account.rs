//! Trader accounts: USDC cash, outcome-token balances, and the two
//! reservation ledgers that make the Polymarket risk model what it is.
//!
//! Polymarket has no margin. A resting **BUY** escrows the full
//! `price × size` in USDC (`locked_usdc`); a resting **SELL** must be
//! covered by actually held outcome tokens (`locked_tokens`) — you can
//! only sell inventory, never short. The pre-trade gate is therefore two
//! O(1) comparisons, with no portfolio scans, no marks, and no
//! revaluations: the reason this venue answers in nanoseconds.

use std::collections::{BTreeMap, HashSet};

use poc_core::{OrderId, Side};

use crate::market::TokenId;

/// Account id (the maker address stand-in).
pub type AccountId = u64;

/// Everything one trader holds on the prediction-market venue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PredAccount {
    /// Account id.
    pub id: AccountId,
    /// Free + reserved USDC, µ$ (6dp). Never negative.
    pub cash_micro: u128,
    /// USDC reserved by resting BUY orders (at their limit prices).
    pub locked_usdc_micro: u128,
    /// Outcome-token balances (free + reserved), in shares.
    pub tokens: BTreeMap<TokenId, u64>,
    /// Shares reserved by resting SELL orders, per token.
    pub locked_tokens: BTreeMap<TokenId, u64>,
    /// Lifetime fees paid, µ$ (reporting only).
    pub fees_paid_micro: u128,
    /// Order salts already consumed by this maker (replay guard).
    pub used_salts: HashSet<u64>,
    /// Live resting orders of this account: id → token (cancel routing).
    pub open_orders: BTreeMap<OrderId, TokenId>,
}

impl PredAccount {
    /// A funded account.
    #[must_use]
    pub fn new(id: AccountId, cash_micro: u128) -> Self {
        Self {
            id,
            cash_micro,
            locked_usdc_micro: 0,
            tokens: BTreeMap::new(),
            locked_tokens: BTreeMap::new(),
            fees_paid_micro: 0,
            used_salts: HashSet::new(),
            open_orders: BTreeMap::new(),
        }
    }

    /// Free USDC = cash minus BUY reservations.
    #[must_use]
    pub fn available_usdc_micro(&self) -> u128 {
        self.cash_micro.saturating_sub(self.locked_usdc_micro)
    }

    /// Free shares of `token` = balance minus SELL reservations.
    #[must_use]
    pub fn available_shares(&self, token: TokenId) -> u64 {
        let held = self.tokens.get(&token).copied().unwrap_or(0);
        let locked = self.locked_tokens.get(&token).copied().unwrap_or(0);
        held.saturating_sub(locked)
    }

    /// Balance of `token` (free + reserved).
    #[must_use]
    pub fn shares(&self, token: TokenId) -> u64 {
        self.tokens.get(&token).copied().unwrap_or(0)
    }

    /// Credit USDC (deposits).
    pub fn credit_usdc(&mut self, amount_micro: u128) {
        self.cash_micro = self.cash_micro.saturating_add(amount_micro);
    }

    /// Debit USDC (withdrawals). `false` when free cash is insufficient.
    pub fn debit_usdc(&mut self, amount_micro: u128) -> bool {
        if self.available_usdc_micro() < amount_micro {
            return false;
        }
        self.cash_micro = self.cash_micro.saturating_sub(amount_micro);
        true
    }

    /// Add `shares` of `token` (fills, splits, mints, conversions).
    pub fn add_shares(&mut self, token: TokenId, shares: u64) {
        if shares == 0 {
            return;
        }
        *self.tokens.entry(token).or_insert(0) += shares;
    }

    /// Remove `shares` of `token` from the free balance. `false` when the
    /// free balance is insufficient (the pre-trade gate should have caught
    /// it; failing here would be an engine bug).
    pub fn remove_shares(&mut self, token: TokenId, shares: u64) -> bool {
        if self.available_shares(token) < shares {
            return false;
        }
        let entry = self.tokens.entry(token).or_insert(0);
        *entry = entry.saturating_sub(shares);
        if *entry == 0 {
            self.tokens.remove(&token);
        }
        true
    }

    /// Reserve USDC for a resting BUY (`price × shares` at its limit).
    pub fn lock_usdc(&mut self, amount_micro: u128) {
        self.locked_usdc_micro = self.locked_usdc_micro.saturating_add(amount_micro);
    }

    /// Release USDC reserved by a resting BUY (cancel/expiry of the
    /// remainder; fills consume their exact reservation on the way out).
    pub fn unlock_usdc(&mut self, amount_micro: u128) {
        self.locked_usdc_micro = self.locked_usdc_micro.saturating_sub(amount_micro);
    }

    /// Consume reservation as the resting BUY pays for a fill: the payment
    /// leaves cash and the matching reservation leaves the ledger in one
    /// step (the amounts are identical by construction — a resting order
    /// always fills at its own limit).
    pub fn resting_buy_pays(&mut self, amount_micro: u128) -> bool {
        if self.cash_micro < amount_micro || self.locked_usdc_micro < amount_micro {
            return false;
        }
        self.cash_micro -= amount_micro;
        self.locked_usdc_micro -= amount_micro;
        true
    }

    /// Reserve shares for a resting SELL.
    pub fn lock_shares(&mut self, token: TokenId, shares: u64) {
        if shares == 0 {
            return;
        }
        *self.locked_tokens.entry(token).or_insert(0) += shares;
    }

    /// Release shares reserved by a resting SELL (cancel/expiry of the
    /// remainder).
    pub fn unlock_shares(&mut self, token: TokenId, shares: u64) {
        if shares == 0 {
            return;
        }
        if let Some(entry) = self.locked_tokens.get_mut(&token) {
            *entry = entry.saturating_sub(shares);
            if *entry == 0 {
                self.locked_tokens.remove(&token);
            }
        }
    }

    /// A resting SELL delivers tokens on a fill: shares leave the balance
    /// and the matching reservation leaves the ledger in one step.
    pub fn resting_sell_delivers(&mut self, token: TokenId, shares: u64) -> bool {
        let held = self.tokens.get(&token).copied().unwrap_or(0);
        let locked = self.locked_tokens.get(&token).copied().unwrap_or(0);
        if held < shares || locked < shares {
            return false;
        }
        let entry = self.tokens.get_mut(&token);
        if let Some(e) = entry {
            *e -= shares;
            if *e == 0 {
                self.tokens.remove(&token);
            }
        }
        self.unlock_shares(token, shares);
        true
    }

    /// Record fees paid.
    pub fn pay_fee(&mut self, fee_micro: u128) {
        if fee_micro == 0 {
            return;
        }
        self.fees_paid_micro = self.fees_paid_micro.saturating_add(fee_micro);
        self.cash_micro = self.cash_micro.saturating_sub(fee_micro);
    }

    /// Stringent sanity for tests and the invariants pass.
    pub fn invariants_hold(&self) -> Result<(), String> {
        if self.locked_usdc_micro > self.cash_micro {
            return Err(format!(
                "account {}: locked {} > cash {}",
                self.id, self.locked_usdc_micro, self.cash_micro
            ));
        }
        for (token, locked) in &self.locked_tokens {
            let held = self.tokens.get(token).copied().unwrap_or(0);
            if locked > &held {
                return Err(format!(
                    "account {}: locked {locked} > held {held} on token {token}",
                    self.id
                ));
            }
        }
        Ok(())
    }
}

/// One resting order's routing info kept per account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOrderInfo {
    /// Token whose book the order rests on.
    pub token: TokenId,
    /// Side of the resting order.
    pub side: Side,
    /// Resting price in ticks (the reservation amount derives from it).
    pub price_ticks: u64,
    /// Tick value in µ$ (cached for the unlock math).
    pub tick_micro: u64,
}

impl OpenOrderInfo {
    /// Reservation in µ$ for a resting BUY of `shares` at this price.
    #[must_use]
    pub fn buy_lock_micro(shares: u64, price_ticks: u64, tick_micro: u64) -> u128 {
        u128::from(shares) * u128::from(price_ticks) * u128::from(tick_micro)
    }
}
