//! xarb-venue — execution venues for the XARB strategy.
//!
//! This crate is the bridge between the **XARB trading layer** and the
//! **reverse-engineered Polymarket NEX exchange** ([`poc-pred`] /
//! [`poc-nex`]): the strategy's orders stop being simulated book-walks and
//! become real signed orders on a full Polymarket-model venue — EIP-712-style
//! signature gating, salt replay protection, the USDC/share reservation
//! model, complementary YES/NO mint-merge matching, the exact fee schedule,
//! market resolution and CTF redemption, all under conservation invariants.
//!
//! Two execution targets exist:
//!
//!   • [`SimVenue`] — the embedded reverse-engineered venue. The strategy's
//!     paper trades execute as genuine [`poc_pred`] commands against a
//!     designated liquidity provider whose resting orders mirror the live
//!     Polymarket ladder (or a synthetic one in replay mode). Every fill is
//!     real matching: queue priority, partial fills, FAK remainders, the
//!     mint/merge complementary routes, floor-rounded fees.
//!   • the live path ([`xarb-feeds::ClobClient`]) — the same strategy posts
//!     FOK orders to the production Polymarket CLOB with byte-compatible
//!     EIP-712 signatures (server live mode).
//!
//! The strategy core ([`xarb-strategy`]) is venue-agnostic: it emits
//! intents, an [`ExecutionVenue`] fills them.

pub mod sim;

pub use sim::SimVenue;

/// Which side of an up/down series a token represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeToken {
    /// The UP / YES token.
    Up,
    /// The DOWN / NO token.
    Down,
}

impl OutcomeToken {
    /// Flip to the complementary token.
    pub fn flip(self) -> OutcomeToken {
        match self {
            OutcomeToken::Up => OutcomeToken::Down,
            OutcomeToken::Down => OutcomeToken::Up,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            OutcomeToken::Up => "UP",
            OutcomeToken::Down => "DOWN",
        }
    }
}

/// The result of a taker execution on a venue.
#[derive(Debug, Clone, PartialEq)]
pub struct VenueFill {
    /// Shares actually filled (0 when rejected).
    pub shares: u64,
    /// Average fill price in cents (0..100).
    pub avg_price_c: f64,
    /// Gross cost in micro-dollars (price × shares, no fee).
    pub cost_micro: u128,
    /// Taker fee paid in micro-dollars.
    pub fee_micro: u128,
    /// Rejection reason, if the order did not trade.
    pub rejected: Option<String>,
}

impl VenueFill {
    /// A clean rejection (nothing traded).
    pub fn rejected(reason: impl Into<String>) -> Self {
        VenueFill {
            shares: 0,
            avg_price_c: 0.0,
            cost_micro: 0,
            fee_micro: 0,
            rejected: Some(reason.into()),
        }
    }

    /// Did anything trade?
    pub fn filled(&self) -> bool {
        self.shares > 0
    }
}

/// Where a strategy intent executes.
///
/// Implemented by [`SimVenue`] (the reverse-engineered NEX engine, in-process,
/// deterministic) and by the live adapter in the server (production
/// Polymarket CLOB). All prices cross the boundary in **cents** (strategy
/// units) and **micro-dollars** (venue units), converted exactly.
pub trait ExecutionVenue {
    /// Taker BUY of `shares` of one outcome token, filling at up to
    /// `limit_c` cents (FAK semantics: fill what crosses, kill the rest).
    fn buy_taker(
        &mut self,
        market: &str,
        epoch: u64,
        token: OutcomeToken,
        shares: u64,
        limit_c: f64,
        fee_bps: u64,
    ) -> VenueFill;

    /// Taker SELL of `shares` (early exit), filling down to `limit_c` cents.
    fn sell_taker(
        &mut self,
        market: &str,
        epoch: u64,
        token: OutcomeToken,
        shares: u64,
        limit_c: f64,
        fee_bps: u64,
    ) -> VenueFill;
}

/// Settlement hook — how a resolved series pays out.
///
/// [`SimVenue`] resolves the market on the reverse-engineered engine and
/// redeems the trader's tokens (returning actual collateral proceeds in
/// µ$). A live adapter returns the equivalent paper claim (shares × `$1`
/// when the side won) — settlement on the production exchange is claimed
/// on-chain separately.
pub trait SettlementVenue {
    /// Resolve the window (`up_won` picks the `$1` side) and redeem every
    /// token the strategy still holds of it. Returns the collateral
    /// proceeds in micro-dollars.
    fn settle_series(&mut self, market: &str, epoch: u64, up_won: bool) -> u128;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_flip() {
        assert_eq!(OutcomeToken::Up.flip(), OutcomeToken::Down);
        assert_eq!(OutcomeToken::Down.flip(), OutcomeToken::Up);
        assert_eq!(OutcomeToken::Up.as_str(), "UP");
    }

    #[test]
    fn rejected_fill_shape() {
        let f = VenueFill::rejected("FokUnfillable");
        assert!(!f.filled());
        assert_eq!(f.shares, 0);
        assert_eq!(f.rejected.as_deref(), Some("FokUnfillable"));
    }
}
