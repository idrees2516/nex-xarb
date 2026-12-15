//! Markets, events and outcome tokens — the Polymarket world model.
//!
//! On Polymarket every prediction is an **outcome token** pair: one binary
//! question ("Will X happen by D?") lists a YES and a NO token, each with
//! its own order book, priced in dollars between `$0.00` and `$1.00`. A
//! complete YES/NO set is backed by exactly `$1` of collateral — that is
//! the Conditional Tokens invariant this engine enforces from the first
//! split to the last redeem.
//!
//! Multi-outcome events ("Who wins?") are **negative-risk** events: one
//! market per outcome (each still a binary YES/NO book on "outcome *i*
//! wins?"), related through the conversion operation — *a NO share in any
//! market converts into 1 YES share in every other market of the event*
//! (docs.polymarket.com/concepts/negative-risk).
//!
//! Tick sizes are Polymarket's exact ladder (docs.polymarket.com, "Place
//! Orders"): `0.1, 0.01, 0.005, 0.0025, 0.001, 0.0001`, with a per-market
//! `min_order_size` in shares (5 on most books) and prices strictly inside
//! `(0, 1)` — one tick above `$0.00` to one tick below `$1.00`.

use std::collections::BTreeMap;

use poc_core::Symbol;

/// Micro-dollars per `$1.00` — Polymarket encodes all amounts as
/// six-decimal integers; µ$ is the canonical internal unit.
pub const MICRO_PER_DOLLAR: u64 = 1_000_000;

/// Tick `$0.1` in µ$.
pub const TICK_0_1: u64 = 100_000;
/// Tick `$0.01` in µ$ (the default Polymarket grid).
pub const TICK_0_01: u64 = 10_000;
/// Tick `$0.005` in µ$.
pub const TICK_0_005: u64 = 5_000;
/// Tick `$0.0025` in µ$.
pub const TICK_0_0025: u64 = 2_500;
/// Tick `$0.001` in µ$.
pub const TICK_0_001: u64 = 1_000;
/// Tick `$0.0001` in µ$.
pub const TICK_0_0001: u64 = 100;

/// Neg-risk event id.
pub type PredEventId = u32;
/// Market id (one binary question).
pub type MarketId = u32;
/// Outcome-token id — the book key. Every market owns exactly two.
pub type TokenId = u32;

/// Market lifecycle, the Polymarket resolution-state model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketStatus {
    /// Created, not yet accepting orders.
    Prelive,
    /// Live: matching on, orders accepted.
    Live,
    /// Matching off (no new orders, cancels still allowed).
    Closed,
    /// Resolved: payout recorded, tokens redeemable, books frozen.
    Resolved {
        /// Payout per YES share in milli-dollars (1000 = `$1.00`, 0 = `$0`,
        /// 500 = a 50/50 split payout). NO shares pay `1000 - yes`.
        yes_payout_milli: u16,
    },
}

impl MarketStatus {
    /// Whether orders may be placed.
    #[must_use]
    pub fn accepts_orders(self) -> bool {
        matches!(self, Self::Live)
    }

    /// Whether the market is resolved (payout recorded).
    #[must_use]
    pub fn is_resolved(self) -> bool {
        matches!(self, Self::Resolved { .. })
    }
}

/// One binary prediction market: a question with a YES and a NO token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PredMarket {
    /// Market id.
    pub id: MarketId,
    /// Owning event (`None` for standalone binary markets).
    pub event: Option<PredEventId>,
    /// Short slug, used to build token symbols.
    pub slug: String,
    /// The question.
    pub question: String,
    /// Whether this market belongs to a neg-risk event.
    pub neg_risk: bool,
    /// Lifecycle state.
    pub status: MarketStatus,
    /// Tick size in µ$ per tick.
    pub tick_micro: u64,
    /// Ticks per `$1.00` (`1_000_000 / tick_micro`) — the complement map
    /// lives on this number: sibling prices `p + q` are compared against it.
    pub ticks_per_dollar: u64,
    /// Minimum order size in shares.
    pub min_size_shares: u64,
    /// Maker fee, bps of maker notional (0 on Polymarket).
    pub maker_fee_bps: u64,
    /// YES outcome token.
    pub yes_token: TokenId,
    /// NO outcome token.
    pub no_token: TokenId,
}

impl PredMarket {
    /// Build a market (used by the engine's create paths).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: MarketId,
        event: Option<PredEventId>,
        slug: &str,
        question: &str,
        neg_risk: bool,
        tick_micro: u64,
        min_size_shares: u64,
        yes_token: TokenId,
        no_token: TokenId,
    ) -> Self {
        let ticks_per_dollar = MICRO_PER_DOLLAR.checked_div(tick_micro).unwrap_or(0);
        Self {
            id,
            event,
            slug: slug.to_string(),
            question: question.to_string(),
            neg_risk,
            status: MarketStatus::Prelive,
            tick_micro,
            ticks_per_dollar,
            min_size_shares,
            maker_fee_bps: 0,
            yes_token,
            no_token,
        }
    }

    /// The token pair of this market.
    #[must_use]
    pub fn tokens(&self) -> [TokenId; 2] {
        [self.yes_token, self.no_token]
    }

    /// The other token of the market (the sibling book).
    #[must_use]
    pub fn sibling_of(&self, token: TokenId) -> TokenId {
        if token == self.yes_token {
            self.no_token
        } else {
            self.yes_token
        }
    }

    /// Token symbol used on the wire and in books (`SLUG-YES` / `SLUG-NO`).
    #[must_use]
    pub fn token_symbol(&self, token: TokenId) -> Symbol {
        let side = if token == self.yes_token { "YES" } else { "NO" };
        format!("{}-{}", self.slug, side)
    }

    /// Whether `token` belongs to this market.
    #[must_use]
    pub fn owns(&self, token: TokenId) -> bool {
        token == self.yes_token || token == self.no_token
    }

    /// Per-share payout of `token` after resolution, in µ$ (`None` before).
    #[must_use]
    pub fn payout_micro_per_share(&self, token: TokenId) -> Option<u64> {
        match self.status {
            MarketStatus::Resolved { yes_payout_milli } => {
                let per_yes = u64::from(yes_payout_milli) * 1_000; // milli-$ → µ$
                let per_token = if token == self.yes_token {
                    per_yes
                } else {
                    1_000_000 - per_yes
                };
                Some(per_token)
            }
            _ => None,
        }
    }
}

/// A (possibly neg-risk) event grouping markets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PredEvent {
    /// Event id.
    pub id: PredEventId,
    /// Short slug.
    pub slug: String,
    /// The question.
    pub question: String,
    /// Whether this is a neg-risk event (enables the conversion operations).
    pub neg_risk: bool,
    /// Outcome labels, one per market.
    pub outcomes: Vec<String>,
    /// The markets of this event (one per outcome for neg-risk events).
    pub markets: Vec<MarketId>,
}

/// Registry helper used by the engine state: token → owning market.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenIndex {
    by_token: BTreeMap<TokenId, MarketId>,
}

impl TokenIndex {
    /// An empty index.
    #[must_use]
    pub fn new() -> Self {
        Self {
            by_token: BTreeMap::new(),
        }
    }

    /// Register a market's two tokens.
    pub fn register(&mut self, market: &PredMarket) {
        self.by_token.insert(market.yes_token, market.id);
        self.by_token.insert(market.no_token, market.id);
    }

    /// Owning market of `token`.
    #[must_use]
    pub fn market_of(&self, token: TokenId) -> Option<MarketId> {
        self.by_token.get(&token).copied()
    }
}

impl Default for TokenIndex {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_ladder_divides_the_dollar() {
        for tick in [
            TICK_0_1,
            TICK_0_01,
            TICK_0_005,
            TICK_0_0025,
            TICK_0_001,
            TICK_0_0001,
        ] {
            assert_eq!(MICRO_PER_DOLLAR % tick, 0, "tick {tick} must divide $1");
        }
        // 0.01 book: 100 ticks per dollar; 0.001 book: 1000.
        assert_eq!(MICRO_PER_DOLLAR / TICK_0_01, 100);
        assert_eq!(MICRO_PER_DOLLAR / TICK_0_001, 1000);
    }

    #[test]
    fn payout_math_per_side() {
        let m = PredMarket::new(1, None, "q", "?", false, TICK_0_01, 5, 10, 11);
        let mut r = m.clone();
        r.status = MarketStatus::Resolved {
            yes_payout_milli: 400,
        };
        assert_eq!(r.payout_micro_per_share(10), Some(400_000)); // YES 40¢
        assert_eq!(r.payout_micro_per_share(11), Some(600_000)); // NO 60¢
        assert_eq!(m.payout_micro_per_share(10), None);
    }

    #[test]
    fn sibling_and_ownership() {
        let m = PredMarket::new(1, None, "q", "?", false, TICK_0_01, 5, 10, 11);
        assert_eq!(m.sibling_of(10), 11);
        assert_eq!(m.sibling_of(11), 10);
        assert!(m.owns(10) && m.owns(11) && !m.owns(9));
        assert_eq!(m.token_symbol(10), "q-YES");
        assert_eq!(m.token_symbol(11), "q-NO");
    }
}
