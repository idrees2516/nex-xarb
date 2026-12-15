//! `poc-pred` — Polymarket's **full prediction-market model** on this
//! repo's engine stack.
//!
//! This is the "run full Polymarket" layer requested on top of the Nex
//! port ([`poc_nex`]): not just the CLOB order verbs, but the way a
//! prediction market actually works —
//!
//! * **outcome tokens** (ERC-1155-shaped balances) with one book per
//!   token, priced in `$0.00–$1.00`;
//! * the **conditional-tokens invariant**: a complete YES/NO set is backed
//!   by exactly `$1`, enforced from the first [`Command::Split`] to the
//!   last [`Command::Redeem`];
//! * **complementary matching**: BUY×BUY across sibling books splits
//!   collateral into complete sets ([`Route::Mint`]), SELL×SELL merges
//!   them back ([`Route::Merge`]) — the routes that make price discovery
//!   on a prediction market possible at all (Polymarket docs, "Prices &
//!   Orderbook": *"someone places a limit order to buy Yes at $0.60,
//!   someone places a limit order to buy No at the complementary $0.40;
//!   since they sum to $1.00, the orders match; $1 of collateral creates a
//!   complete set"*);
//! * **neg-risk events** with the conversion operations (a NO share in any
//!   market converts into 1 YES share in every other market);
//! * **signed orders** — the EIP-712 field set with ECDSA-class
//!   verification on the sequencer path ([`crate::signing`]);
//! * **tick-size ladder** (`0.1 … $0.0001`), `min_order_size`, GTC/FOK/
//!   FAK/GTD;
//! * **market lifecycle** and **resolution + redemption** with per-side
//!   payouts (neg-risk never splits: exactly one outcome pays in full).
//!
//! The engine is deterministic, event-sourced, and bit-for-bit replayable
//! — the same properties `poc-engine` has, on the same channel book — and
//! the risk model is Polymarket's own (a resting BUY escrows
//! `price × size` in USDC, a resting SELL escrows tokens), which is why
//! the whole surface answers in nanoseconds: `poc-pred-bench` measures it
//! against Nex's published numbers.
//!
//! ```no_run
//! use poc_pred::market::TICK_0_01;
//! use poc_pred::order::{SIDE_BUY, SignatureType, SignedOrder};
//! use poc_pred::{Command, PredTif, PredVenue};
//!
//! let mut venue = PredVenue::new(Default::default());
//! let market = venue.create_market("btc-100k", "Will BTC hit $100k?", TICK_0_01, 5);
//! venue.open_market(market);
//! let alice = venue.register_signer(0xA11CE);
//! venue.deposit(alice, 10_000_000_000); // $10k
//!
//! let yes = venue.market(market).map(|m| m.yes_token).unwrap_or(0);
//! let mut order = SignedOrder::unsigned(
//!     1, alice, alice, yes, SIDE_BUY, 600_000, 10, 0, SignatureType::Eoa,
//! );
//! order.sign_with(0xA11CE, false);
//! let ack = venue.execute(&Command::Place { order, tif: PredTif::Gtc });
//! assert!(ack.order_resting());
//! ```

pub mod account;
pub mod engine;
pub mod market;
pub mod matching;
pub mod order;
pub mod signing;

pub use account::{AccountId, PredAccount};
pub use engine::{
    CloseReason, Command, Event, PredConfig, PredState, Reject, Route, Trade, MICRO_PER_DOLLAR,
};
pub use market::{MarketId, MarketStatus, PredEvent, PredEventId, PredMarket, TokenId};
pub use order::{PredTif, SignatureType, SignedOrder};
pub use signing::{Address, Sig};

use std::time::Instant;

use poc_core::{Side, TimestampMs};
use poc_nex::marketdata::{
    MarketDataBus, MarketDataMsg, CLOSE_CANCELED, CLOSE_EXPIRED, CLOSE_FILLED, CLOSE_IOC,
    FILL_MAKER, FILL_TAKER, SIDE_ASK, SIDE_BID,
};

use poc_nex::stats::Histogram;

/// Latency/throughput stats for the prediction-market surface.
#[derive(Debug, Clone)]
pub struct PredStats {
    /// `Place` internal timings.
    pub place: Histogram,
    /// `Cancel` internal timings.
    pub cancel: Histogram,
    /// `CancelBatch` internal timings.
    pub cancel_orders: Histogram,
    /// `CancelMarketOrders` internal timings.
    pub cancel_market: Histogram,
    /// `CancelAll` (atomic) internal timings.
    pub cancel_all: Histogram,
    /// Split / merge / convert / redeem timings.
    pub ctf: Histogram,
    /// Total commands executed.
    pub commands: u64,
    /// Total events produced.
    pub events: u64,
    /// Total fan-out messages published.
    pub fanout: u64,
}

impl PredStats {
    /// Pre-allocated stats for an expected command count.
    #[must_use]
    pub fn new(expected: usize) -> Self {
        Self {
            place: Histogram::with_capacity(expected),
            cancel: Histogram::with_capacity(expected / 4 + 16),
            cancel_orders: Histogram::with_capacity(expected / 16 + 16),
            cancel_market: Histogram::with_capacity(expected / 32 + 16),
            cancel_all: Histogram::with_capacity(expected / 32 + 16),
            ctf: Histogram::with_capacity(64),
            commands: 0,
            events: 0,
            fanout: 0,
        }
    }

    /// Throughput implied by the recorded samples (commands/s).
    #[must_use]
    pub fn implied_throughput(&self) -> f64 {
        let total_ns: u128 = self.place.sum_ns()
            + self.cancel.sum_ns()
            + self.cancel_orders.sum_ns()
            + self.cancel_market.sum_ns()
            + self.cancel_all.sum_ns();
        if total_ns == 0 || self.commands == 0 {
            return 0.0;
        }
        self.commands as f64 * 1_000_000_000.0 / total_ns as f64
    }
}

/// The synchronous ack for one command — emitted only after the command
/// is fully executed and journalled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PredAck {
    /// `Place` outcome (rejections carry the engine-assigned id too).
    Order {
        /// Engine-assigned id.
        order_id: Option<u64>,
        /// Resting remainder on the book.
        resting: bool,
        /// Shares filled by this command.
        filled_shares: u64,
        /// Rejection, if any.
        rejected: Option<Reject>,
    },
    /// `Cancel` outcome.
    OrderCancelled {
        /// The order id.
        order_id: u64,
    },
    /// `CancelBatch` outcome.
    OrdersCancelled {
        /// Live ids cancelled.
        cancelled: u64,
        /// Ids requested.
        requested: u64,
    },
    /// `CancelMarketOrders` outcome.
    MarketOrdersCancelled {
        /// Count cancelled.
        cancelled: u64,
    },
    /// `CancelAll` outcome — atomic.
    AllCancelled {
        /// Count cancelled.
        cancelled: u64,
    },
    /// Split executed.
    Split {
        /// Shares per side.
        shares: u64,
        /// Collateral in, µ$.
        cost_micro: u128,
    },
    /// Merge executed.
    Merge {
        /// Shares per side.
        shares: u64,
        /// Collateral out, µ$.
        proceeds_micro: u128,
    },
    /// Event split executed.
    EventSplit {
        /// Shares per outcome.
        shares: u64,
        /// Collateral in, µ$.
        cost_micro: u128,
    },
    /// Event merge executed.
    EventMerge {
        /// Shares per outcome.
        shares: u64,
        /// Collateral out, µ$.
        proceeds_micro: u128,
    },
    /// Neg-risk conversion executed.
    Converted {
        /// Shares converted.
        shares: u64,
    },
    /// Redemption executed.
    Redeemed {
        /// Payout, µ$.
        proceeds_micro: u128,
    },
    /// Deposit credited.
    Deposit {
        /// Amount, µ$.
        amount_micro: u128,
    },
    /// Withdrawal debited.
    Withdrawn {
        /// Amount, µ$.
        amount_micro: u128,
    },
    /// Market created.
    MarketCreated {
        /// Market id.
        market: MarketId,
        /// YES token.
        yes_token: TokenId,
        /// NO token.
        no_token: TokenId,
    },
    /// Neg-risk event created.
    EventCreated {
        /// Event id.
        event: PredEventId,
        /// Member markets, one per outcome.
        markets: Vec<MarketId>,
    },
    /// Market opened.
    Opened,
    /// Market closed.
    Closed,
    /// Market resolved.
    Resolved {
        /// Payout per YES share, milli-`$`.
        yes_payout_milli: u16,
    },
    /// Neg-risk event resolved.
    EventResolved {
        /// Winning outcome.
        winner: usize,
    },
    /// Signer registered.
    Registered,
    /// Signer authorized.
    Authorized,
    /// Tick sweep result.
    Ticked {
        /// Orders expired by the sweep.
        expired: u64,
    },
    /// Nothing happened (unknown target, invalid transition, no-op).
    NoOp,
}

impl PredAck {
    /// Whether a placed order rests on the book.
    #[must_use]
    pub fn order_resting(&self) -> bool {
        matches!(self, Self::Order { resting: true, .. })
    }

    /// Whether a placed order was rejected.
    #[must_use]
    pub fn order_rejected(&self) -> bool {
        matches!(
            self,
            Self::Order {
                rejected: Some(_),
                ..
            }
        )
    }
}

/// Shadow-mode report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowReport {
    /// Commands mirrored.
    pub commands_mirrored: u64,
    /// Journal divergences (0 is the only acceptable steady state).
    pub divergences: u64,
    /// Replica journal length.
    pub journal_len: usize,
}

/// The prediction-market venue: a deterministic sequencer over
/// [`PredState`], speaking the Polymarket surface, fanning market data out
/// to `/ws/market`- and `/ws/user`-style subscribers.
pub struct PredVenue {
    state: PredState,
    shadow: Option<PredState>,
    shadow_mirrored: u64,
    shadow_divergences: u64,
    market_bus: MarketDataBus,
    user_bus: MarketDataBus,
    stats: PredStats,
    timing: bool,
}

impl PredVenue {
    /// A venue over a fresh engine.
    #[must_use]
    pub fn new(config: PredConfig) -> Self {
        Self {
            state: PredState::new(config),
            shadow: None,
            shadow_mirrored: 0,
            shadow_divergences: 0,
            market_bus: MarketDataBus::default(),
            user_bus: MarketDataBus::default(),
            stats: PredStats::new(0),
            timing: true,
        }
    }

    /// Builder: arm the shadow replica (snapshotted from the journal).
    #[must_use]
    pub fn with_shadow(mut self) -> Self {
        let config = self.state.config.clone();
        let snapshot = PredState::replay(config, self.state.journal());
        self.shadow = Some(snapshot);
        self
    }

    /// Rebuild a venue from a journal — the startup path.
    #[must_use]
    pub fn replay(config: PredConfig, journal: &[Event]) -> Self {
        let state = PredState::replay(config, journal);
        Self {
            state,
            shadow: None,
            shadow_mirrored: 0,
            shadow_divergences: 0,
            market_bus: MarketDataBus::default(),
            user_bus: MarketDataBus::default(),
            stats: PredStats::new(0),
            timing: true,
        }
    }

    // ------------------------------------------------------------------
    // Admin surface
    // ------------------------------------------------------------------

    /// Create a standalone binary market; returns its id.
    pub fn create_market(
        &mut self,
        slug: &str,
        question: &str,
        tick_micro: u64,
        min_size_shares: u64,
    ) -> MarketId {
        let before = self.state.next_market;
        self.execute(&Command::CreateMarket {
            slug: slug.to_string(),
            question: question.to_string(),
            tick_micro,
            min_size_shares,
        });
        if self.state.next_market == before {
            return 0; // creation rejected (bad tick / zero size)
        }
        before
    }

    /// Create a neg-risk event with one market per outcome.
    pub fn create_negrisk_event(
        &mut self,
        slug: &str,
        question: &str,
        outcomes: &[&str],
        tick_micro: u64,
        min_size_shares: u64,
    ) -> PredEventId {
        let before = self.state.next_event;
        self.execute(&Command::CreateNegRiskEvent {
            slug: slug.to_string(),
            question: question.to_string(),
            outcomes: outcomes.iter().map(|s| s.to_string()).collect(),
            tick_micro,
            min_size_shares,
        });
        if self.state.next_event == before {
            return 0;
        }
        before
    }

    /// Register a signer identity derived from `secret`; returns the
    /// address (the account id used as the maker).
    pub fn register_signer(&mut self, secret: u64) -> Address {
        let (address, verification) = signing::identity(secret);
        self.execute(&Command::RegisterSigner {
            address,
            verification,
        });
        address
    }

    /// Authorize `signer_secret` to sign for `maker_secret`
    /// (proxy / Safe wallet shape).
    pub fn authorize(
        &mut self,
        maker_secret: u64,
        signer_secret: u64,
        signature_type: SignatureType,
    ) {
        let (maker, _) = signing::identity(maker_secret);
        let (signer, _) = signing::identity(signer_secret);
        self.execute(&Command::Authorize {
            maker,
            signer,
            signature_type,
        });
    }

    /// Credit an account (creates it).
    pub fn deposit(&mut self, account: AccountId, usdc_micro: u128) {
        self.execute(&Command::Deposit {
            account,
            usdc_micro,
        });
    }

    /// Open a market for trading.
    pub fn open_market(&mut self, market: MarketId) {
        self.execute(&Command::OpenMarket { market });
    }

    /// Close a market (matching off).
    pub fn close_market(&mut self, market: MarketId) {
        self.execute(&Command::CloseMarket { market });
    }

    /// Resolve a market with a per-YES payout in milli-`$`.
    pub fn resolve_market(&mut self, market: MarketId, yes_payout_milli: u16) {
        self.execute(&Command::ResolveMarket {
            market,
            yes_payout_milli,
        });
    }

    /// Resolve a neg-risk event to a winning outcome.
    pub fn resolve_event(&mut self, event: PredEventId, winner: usize) {
        self.execute(&Command::ResolveEvent { event, winner });
    }

    /// Advance the venue clock (expiry sweep).
    pub fn tick(&mut self) {
        let now = self.state.clock_ms + 1_000;
        self.execute(&Command::Tick { now });
    }

    /// Place a convenience: sign `order` with `secret` and execute.
    pub fn place(&mut self, mut order: SignedOrder, tif: PredTif, secret: u64) -> PredAck {
        let neg_risk = self
            .state
            .tokens
            .market_of(order.token_id)
            .and_then(|m| self.state.markets.get(&m))
            .is_some_and(|m| m.neg_risk);
        order.sign_with(secret, neg_risk);
        self.execute(&Command::Place { order, tif })
    }

    // ------------------------------------------------------------------
    // The sequencer
    // ------------------------------------------------------------------

    /// Execute one command: clock bump → engine `process` (plan, apply,
    /// journal) → shadow mirror → market-data fan-out → synchronous ack.
    pub fn execute(&mut self, cmd: &Command) -> PredAck {
        let t0 = self.timing.then(Instant::now);
        // The logical clock advances inside `process` (primary and shadow in
        // lockstep); `Tick` sets it absolutely.
        let journal_before = self.state.journal().len();

        let events = if let Some(shadow) = self.shadow.as_mut() {
            let events = self.state.process(cmd.clone());
            shadow.process(cmd.clone());
            if !pred_journals_match_since(self.state.journal(), shadow.journal(), journal_before) {
                self.shadow_divergences += 1;
            }
            self.shadow_mirrored += 1;
            events
        } else {
            self.state.process(cmd.clone())
        };

        self.publish_events(&events);
        let ack = derive_ack(cmd, &events);

        self.stats.commands += 1;
        self.stats.events += events.len() as u64;
        if let Some(t0) = t0 {
            let dt = t0.elapsed();
            match cmd {
                Command::Place { .. } => self.stats.place.record_duration(dt),
                Command::Cancel { .. } => self.stats.cancel.record_duration(dt),
                Command::CancelBatch { .. } => self.stats.cancel_orders.record_duration(dt),
                Command::CancelMarketOrders { .. } => self.stats.cancel_market.record_duration(dt),
                Command::CancelAll { .. } => self.stats.cancel_all.record_duration(dt),
                Command::Split { .. }
                | Command::Merge { .. }
                | Command::EventSplit { .. }
                | Command::EventMerge { .. }
                | Command::ConvertNoToYeses { .. }
                | Command::ConvertYesesToNo { .. }
                | Command::Redeem { .. } => self.stats.ctf.record_duration(dt),
                _ => {}
            }
        }
        ack
    }

    /// Fan one command's events out over the market/user channels.
    fn publish_events(&mut self, events: &[Event]) {
        let market_bus = &mut self.market_bus;
        let user_bus = &mut self.user_bus;
        let state = &self.state;
        let clock = state.clock_ms;

        let mut published = 0_u64;
        let mut touched: Vec<TokenId> = Vec::new();
        let touch = |t: TokenId, touched: &mut Vec<TokenId>| {
            if !touched.contains(&t) {
                touched.push(t);
            }
        };

        for event in events {
            match event {
                Event::OrderResting {
                    order,
                    token,
                    price_ticks,
                    ..
                } => {
                    user_bus.publish(MarketDataMsg::user(
                        poc_nex::MsgKind::UserOpen,
                        *token,
                        order.subaccount,
                        order.id,
                        *price_ticks,
                        order.open_qty(),
                        side_u8(order.side),
                        0,
                        clock,
                    ));
                    published += 1;
                    touch(*token, &mut touched);
                }
                Event::OrderClosed {
                    order,
                    token,
                    reason,
                    was_resting,
                } => {
                    let detail = match reason {
                        CloseReason::Filled => CLOSE_FILLED,
                        CloseReason::Canceled => CLOSE_CANCELED,
                        CloseReason::IocRemainder => CLOSE_IOC,
                        CloseReason::Expired => CLOSE_EXPIRED,
                        CloseReason::ResolvedSweep => CLOSE_CANCELED,
                    };
                    let _ = was_resting;
                    user_bus.publish(MarketDataMsg::user(
                        poc_nex::MsgKind::UserClose,
                        *token,
                        order.subaccount,
                        order.id,
                        order.price_ticks.unwrap_or(0),
                        order.open_qty(),
                        side_u8(order.side),
                        detail,
                        clock,
                    ));
                    published += 1;
                    touch(*token, &mut touched);
                }
                Event::OrderRejected { order, token, .. } => {
                    user_bus.publish(MarketDataMsg::user(
                        poc_nex::MsgKind::UserRejected,
                        *token,
                        order.subaccount,
                        order.id,
                        order.price_ticks.unwrap_or(0),
                        order.qty_lots,
                        side_u8(order.side),
                        0,
                        clock,
                    ));
                    published += 1;
                }
                Event::TradeExecuted(t) => {
                    // Public print on the taker's book, at the taker's price.
                    market_bus.publish(MarketDataMsg::trade(
                        t.taker_token,
                        t.taker_price_ticks,
                        t.qty_shares,
                        side_u8(t.taker_side.opposite()), // maker side of the print
                        clock,
                    ));
                    // Both legs on the user channel, each at its own price on
                    // its own book (mint/merge legs differ by design).
                    user_bus.publish(MarketDataMsg::user(
                        poc_nex::MsgKind::UserFill,
                        t.taker_token,
                        t.taker_subaccount,
                        t.taker_order_id,
                        t.taker_price_ticks,
                        t.qty_shares,
                        side_u8(t.taker_side),
                        FILL_TAKER,
                        clock,
                    ));
                    user_bus.publish(MarketDataMsg::user(
                        poc_nex::MsgKind::UserFill,
                        t.maker_token,
                        t.maker_subaccount,
                        t.maker_order_id,
                        t.maker_price_ticks,
                        t.qty_shares,
                        side_u8(t.taker_side.opposite()),
                        FILL_MAKER,
                        clock,
                    ));
                    published += 3;
                    touch(t.taker_token, &mut touched);
                    touch(t.maker_token, &mut touched);
                }
                _ => {}
            }
        }

        // Top-of-book updates for every token the command touched.
        for token in touched {
            if let Some(book) = state.books.get(&token) {
                let (bid, ask) = book.bbo();
                market_bus.publish(MarketDataMsg::book(token, bid, ask, clock));
                published += 1;
            }
        }
        self.stats.fanout += published;
    }

    // ------------------------------------------------------------------
    // Introspection
    // ------------------------------------------------------------------

    /// The underlying engine state (read-only).
    #[must_use]
    pub fn state(&self) -> &PredState {
        &self.state
    }

    /// The market registry entry.
    #[must_use]
    pub fn market(&self, market: MarketId) -> Option<&PredMarket> {
        self.state.markets.get(&market)
    }

    /// The full journal (the replay log).
    #[must_use]
    pub fn journal(&self) -> &[Event] {
        self.state.journal()
    }

    /// `/ws/market` bus.
    #[must_use]
    pub fn market_bus(&self) -> &MarketDataBus {
        &self.market_bus
    }

    /// Mutable market-bus access (subscribing).
    pub fn market_bus_mut(&mut self) -> &mut MarketDataBus {
        &mut self.market_bus
    }

    /// `/ws/user` bus.
    #[must_use]
    pub fn user_bus(&self) -> &MarketDataBus {
        &self.user_bus
    }

    /// Mutable user-bus access (subscribing).
    pub fn user_bus_mut(&mut self) -> &mut MarketDataBus {
        &mut self.user_bus
    }

    /// Latency/throughput stats.
    #[must_use]
    pub fn stats(&self) -> &PredStats {
        &self.stats
    }

    /// Toggle per-command timing (the burst benchmark disables it).
    pub fn set_timing(&mut self, on: bool) {
        self.timing = on;
    }

    /// The venue's logical clock (ms).
    #[must_use]
    pub fn clock_ms(&self) -> TimestampMs {
        self.state.clock_ms
    }

    /// Shadow-mode health (`None` when not armed).
    #[must_use]
    pub fn shadow_report(&self) -> Option<ShadowReport> {
        self.shadow.as_ref().map(|s| ShadowReport {
            commands_mirrored: self.shadow_mirrored,
            divergences: self.shadow_divergences,
            journal_len: s.journal().len(),
        })
    }

    /// Divergences between primary and shadow journals.
    #[must_use]
    pub fn shadow_divergences(&self) -> u64 {
        self.shadow_divergences
    }

    /// Check all engine invariants.
    pub fn invariants_hold(&self) -> Result<(), String> {
        self.state.invariants_hold()
    }
}

#[inline]
fn side_u8(side: Side) -> u8 {
    match side {
        Side::Bid => SIDE_BID,
        Side::Ask => SIDE_ASK,
    }
}

/// Compare journal tails from `from` (the shadow check).
fn pred_journals_match_since(a: &[Event], b: &[Event], from: usize) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a[from..] == b[from..]
}

/// Derive the ack from the executed events. Pure.
fn derive_ack(cmd: &Command, events: &[Event]) -> PredAck {
    match cmd {
        Command::Place { .. } => {
            let mut rejection: Option<Reject> = None;
            for event in events {
                if let Event::OrderRejected { reason, .. } = event {
                    rejection = Some(reason.clone());
                }
            }
            if let Some(reason) = rejection {
                return PredAck::Order {
                    order_id: events.iter().find_map(|e| match e {
                        Event::OrderRejected { order, .. } => Some(order.id),
                        _ => None,
                    }),
                    resting: false,
                    filled_shares: 0,
                    rejected: Some(reason),
                };
            }
            // Newest order id in this batch = the taker (consumed makers were
            // placed earlier, so their ids are lower).
            let mut taker: Option<(u64, bool, u64)> = None;
            for event in events {
                let lifecycle = match event {
                    Event::OrderResting { order, .. } => Some((order.id, true, order.filled_lots)),
                    Event::OrderClosed {
                        order, was_resting, ..
                    } => Some((order.id, *was_resting, order.filled_lots)),
                    _ => None,
                };
                if let Some((id, resting, filled)) = lifecycle {
                    if taker.map_or(true, |(t, _, _)| id > t) {
                        taker = Some((id, resting, filled));
                    }
                }
            }
            match taker {
                Some((id, resting, filled)) => PredAck::Order {
                    order_id: Some(id),
                    resting,
                    filled_shares: filled,
                    rejected: None,
                },
                None => PredAck::Order {
                    order_id: None,
                    resting: false,
                    filled_shares: 0,
                    rejected: None,
                },
            }
        }
        Command::Cancel { order_id, .. } => {
            let cancelled = events.iter().any(|e| {
                matches!(
                    e,
                    Event::OrderClosed {
                        order: o,
                        reason: CloseReason::Canceled,
                        ..
                    } if o.id == *order_id
                )
            });
            if cancelled {
                PredAck::OrderCancelled {
                    order_id: *order_id,
                }
            } else {
                PredAck::NoOp
            }
        }
        Command::CancelBatch { order_ids, .. } => {
            let cancelled = events
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        Event::OrderClosed {
                            reason: CloseReason::Canceled,
                            ..
                        }
                    )
                })
                .count() as u64;
            if cancelled == 0 {
                PredAck::NoOp
            } else {
                PredAck::OrdersCancelled {
                    cancelled,
                    requested: order_ids.len() as u64,
                }
            }
        }
        Command::CancelMarketOrders { .. } | Command::CancelAll { .. } => {
            let cancelled = events
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        Event::OrderClosed {
                            reason: CloseReason::Canceled,
                            ..
                        }
                    )
                })
                .count() as u64;
            if matches!(cmd, Command::CancelMarketOrders { .. }) {
                PredAck::MarketOrdersCancelled { cancelled }
            } else {
                PredAck::AllCancelled { cancelled }
            }
        }
        Command::Split { .. } => events
            .iter()
            .find_map(|e| match e {
                Event::SplitExecuted {
                    shares, cost_micro, ..
                } => Some(PredAck::Split {
                    shares: *shares,
                    cost_micro: *cost_micro,
                }),
                _ => None,
            })
            .unwrap_or(PredAck::NoOp),
        Command::Merge { .. } => events
            .iter()
            .find_map(|e| match e {
                Event::MergeExecuted {
                    shares,
                    proceeds_micro,
                    ..
                } => Some(PredAck::Merge {
                    shares: *shares,
                    proceeds_micro: *proceeds_micro,
                }),
                _ => None,
            })
            .unwrap_or(PredAck::NoOp),
        Command::EventSplit { .. } => events
            .iter()
            .find_map(|e| match e {
                Event::EventSplitExecuted {
                    shares, cost_micro, ..
                } => Some(PredAck::EventSplit {
                    shares: *shares,
                    cost_micro: *cost_micro,
                }),
                _ => None,
            })
            .unwrap_or(PredAck::NoOp),
        Command::EventMerge { .. } => events
            .iter()
            .find_map(|e| match e {
                Event::EventMergeExecuted {
                    shares,
                    proceeds_micro,
                    ..
                } => Some(PredAck::EventMerge {
                    shares: *shares,
                    proceeds_micro: *proceeds_micro,
                }),
                _ => None,
            })
            .unwrap_or(PredAck::NoOp),
        Command::ConvertNoToYeses { shares, .. } | Command::ConvertYesesToNo { shares, .. } => {
            let done = events
                .iter()
                .any(|e| matches!(e, Event::NoConverted { .. } | Event::YesesConverted { .. }));
            if done {
                PredAck::Converted { shares: *shares }
            } else {
                PredAck::NoOp
            }
        }
        Command::Redeem { .. } => events
            .iter()
            .find_map(|e| match e {
                Event::RedeemExecuted { proceeds_micro, .. } => Some(PredAck::Redeemed {
                    proceeds_micro: *proceeds_micro,
                }),
                _ => None,
            })
            .unwrap_or(PredAck::NoOp),
        Command::Deposit { usdc_micro, .. } => {
            if events.iter().any(|e| matches!(e, Event::Deposited { .. })) {
                PredAck::Deposit {
                    amount_micro: *usdc_micro,
                }
            } else {
                PredAck::NoOp
            }
        }
        Command::Withdraw { usdc_micro, .. } => {
            if events.iter().any(|e| matches!(e, Event::Withdrawn { .. })) {
                PredAck::Withdrawn {
                    amount_micro: *usdc_micro,
                }
            } else {
                PredAck::NoOp
            }
        }
        Command::CreateMarket { .. } => events
            .iter()
            .find_map(|e| match e {
                Event::MarketCreated {
                    market,
                    yes_token,
                    no_token,
                    ..
                } => Some(PredAck::MarketCreated {
                    market: *market,
                    yes_token: *yes_token,
                    no_token: *no_token,
                }),
                _ => None,
            })
            .unwrap_or(PredAck::NoOp),
        Command::CreateNegRiskEvent { .. } => events
            .iter()
            .find_map(|e| match e {
                Event::EventCreated { event, markets, .. } => Some(PredAck::EventCreated {
                    event: *event,
                    markets: markets.clone(),
                }),
                _ => None,
            })
            .unwrap_or(PredAck::NoOp),
        Command::OpenMarket { .. } => {
            if events
                .iter()
                .any(|e| matches!(e, Event::MarketOpened { .. }))
            {
                PredAck::Opened
            } else {
                PredAck::NoOp
            }
        }
        Command::CloseMarket { .. } => {
            if events
                .iter()
                .any(|e| matches!(e, Event::MarketClosed { .. }))
            {
                PredAck::Closed
            } else {
                PredAck::NoOp
            }
        }
        Command::ResolveMarket {
            yes_payout_milli, ..
        } => {
            if events
                .iter()
                .any(|e| matches!(e, Event::MarketResolved { .. }))
            {
                PredAck::Resolved {
                    yes_payout_milli: *yes_payout_milli,
                }
            } else {
                PredAck::NoOp
            }
        }
        Command::ResolveEvent { winner, .. } => {
            if events
                .iter()
                .any(|e| matches!(e, Event::EventResolved { .. }))
            {
                PredAck::EventResolved { winner: *winner }
            } else {
                PredAck::NoOp
            }
        }
        Command::RegisterSigner { .. } => PredAck::Registered,
        Command::Authorize { .. } => PredAck::Authorized,
        Command::Tick { .. } => {
            let expired = events
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        Event::OrderClosed {
                            reason: CloseReason::Expired,
                            ..
                        }
                    )
                })
                .count() as u64;
            PredAck::Ticked { expired }
        }
    }
}
