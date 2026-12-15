//! `poc-nex` — the Polymarket **Nex** functionality surface on the
//! perp-options-clob engine.
//!
//! Nex is Polymarket's next-generation exchange: a from-scratch Rust
//! rewrite of their CLOB, announced with internal timings of
//! p99 3.76 ms place / 3.20 ms cancel / 5.14 ms cancel-market /
//! 3.14 ms atomic cancel-all, 100k commands/s sustained (150k burst),
//! 0.099 ms WebSocket write p99, a 15 s cold start, and a deterministic
//! design validated by four weeks of shadow-mode mirroring of production
//! traffic (Josh Stevens, VP of DeFi Engineering, Polymarket;
//! docs.polymarket.com/nex).
//!
//! This crate ports that *functionality* — the command surface, the WS
//! feed semantics, the atomic cancel-all, the shadow-mode validation, the
//! startup-by-replay model — onto our engine, whose matching core was
//! built nanosecond-first (pure plan/apply, event-sourced, zero external
//! dependencies). The result is the same feature set measured in
//! **nanoseconds**: see `poc-nex-bench` for the head-to-head report.
//!
//! ```no_run
//! use poc_core::{Instrument, PerpMarket, Side};
//! use poc_nex::{MarketDataMsg, NexCommand, NexOrder, NexVenue};
//!
//! // A venue with the shadow mirror armed (determinism proof on every command).
//! let mut venue = NexVenue::new(Default::default()).with_shadow();
//! venue.register_market(Instrument::Perp(PerpMarket::default()));
//! venue.fund(1, 1_000_000_000);
//!
//! // The four verbs Nex benchmarked, all synchronous, all journalled.
//! let ack = venue.execute(&NexCommand::PlaceOrder {
//!     account: 1,
//!     order: NexOrder::limit("BTC-PERP", Side::Bid, 79_500, 5),
//! });
//! assert!(ack.order_resting());
//! venue.execute(&NexCommand::CancelAll { account: 1 });
//! assert_eq!(venue.shadow_divergences(), 0);
//! ```

use std::collections::BTreeMap;
use std::time::Instant;

use poc_core::{Instrument, PerpMarket, SubaccountId, Symbol, TimestampMs};
use poc_engine::{Command, Engine, EngineConfig, Event, OrderCloseReason, OrderRequest};

pub mod command;
pub mod marketdata;
pub mod shadow;
pub mod stats;

pub use command::{NexAck, NexCommand, NexOrder, NexOrderKind, NexReject, NexTif};
pub use marketdata::{
    MarketDataBus, MarketDataMsg, MsgKind, SubscriberId, CLOSE_CANCELED, CLOSE_EXPIRED,
    CLOSE_FILLED, CLOSE_IOC, CLOSE_OCO, CLOSE_STP, FILL_MAKER, FILL_TAKER, SIDE_ASK, SIDE_BID,
    SIDE_NONE,
};
pub use shadow::{journals_match_since, ShadowReport};
pub use stats::{Histogram, NexStats};

/// A perp market shaped like `PerpMarket::default()` but renamed — used by
/// tests and benchmarks to build a second live market.
#[must_use]
pub fn aux_perp_market(symbol: &str, base: &str) -> Instrument {
    let m = PerpMarket {
        symbol: symbol.into(),
        base_symbol: base.into(),
        ..PerpMarket::default()
    };
    Instrument::Perp(m)
}

/// The Nex venue: a deterministic sequencer wrapping the engine, speaking
/// the Nex command surface, fanning market data out to subscribers, and
/// (optionally) mirroring every command into a shadow replica whose
/// journal must stay bit-for-bit identical.
pub struct NexVenue {
    engine: Engine,
    shadow: Option<Engine>,
    shadow_mirrored: u64,
    shadow_divergences: u64,
    /// `/ws/market`: the public tape — top-of-book updates and trade
    /// prints, broadcast to every market-data subscriber.
    market_bus: MarketDataBus,
    /// `/ws/user`: the authenticated per-account order/fill stream.
    /// Only user-channel subscribers' rings are written — an account's
    /// fills are never broadcast to the world.
    user_bus: MarketDataBus,
    symbol_ids: BTreeMap<Symbol, u32>,
    symbols: Vec<Symbol>,
    stats: NexStats,
    timing: bool,
    clock_ms: TimestampMs,
}

impl NexVenue {
    /// A venue over a fresh engine. Markets are registered with
    /// [`register_market`](Self::register_market); accounts are funded with
    /// [`fund`](Self::fund).
    #[must_use]
    pub fn new(config: EngineConfig) -> Self {
        Self {
            engine: Engine::new(config.clone()),
            shadow: None,
            shadow_mirrored: 0,
            shadow_divergences: 0,
            market_bus: MarketDataBus::default(),
            user_bus: MarketDataBus::default(),
            symbol_ids: BTreeMap::new(),
            symbols: Vec::new(),
            stats: NexStats::new(0),
            timing: true,
            clock_ms: 1_000,
        }
    }

    /// Builder: arm the shadow replica. The replica is **snapshotted from
    /// the current journal** (replay — bit-for-bit identical state, the
    /// engine's own determinism guarantee), so shadow mode can be armed
    /// at any point of a venue's life. From here on, every command —
    /// admin commands included — is mirrored, and the journals' new tails
    /// are compared bit-for-bit after every command.
    #[must_use]
    pub fn with_shadow(mut self) -> Self {
        let config = self.engine.config().clone();
        let snapshot = Engine::replay(config, self.engine.journal());
        self.shadow = Some(snapshot);
        self
    }

    /// Rebuild a venue from a journal — the startup path Nex rebuilt in
    /// 15 s (down from 5 min). Our engine replays the same events through
    /// the same `apply_event` the live path used, so the rebuilt state is
    /// bit-for-bit identical by construction.
    #[must_use]
    pub fn replay(config: EngineConfig, journal: &[Event]) -> Self {
        let engine = Engine::replay(config, journal);
        let mut venue = Self {
            engine,
            shadow: None,
            shadow_mirrored: 0,
            shadow_divergences: 0,
            market_bus: MarketDataBus::default(),
            user_bus: MarketDataBus::default(),
            symbol_ids: BTreeMap::new(),
            symbols: Vec::new(),
            stats: NexStats::new(0),
            timing: true,
            clock_ms: 1_000,
        };
        let symbols: Vec<Symbol> = venue.engine.instruments().keys().cloned().collect();
        for symbol in &symbols {
            venue.intern_symbol(symbol);
        }
        venue
    }

    // ------------------------------------------------------------------
    // Admin surface (mirrored to the shadow replica, not timed as client
    // commands — the same split Nex makes between operator actions and
    // client commands).
    // ------------------------------------------------------------------

    /// Register a tradable instrument; returns its interned market id
    /// (the `market_id` carried by fan-out messages).
    pub fn register_market(&mut self, instrument: Instrument) -> u32 {
        let symbol: Symbol = instrument.symbol().to_string();
        self.engine.register_instrument(instrument.clone());
        if let Some(shadow) = self.shadow.as_mut() {
            shadow.register_instrument(instrument);
        }
        self.intern_symbol(&symbol)
    }

    fn intern_symbol(&mut self, symbol: &str) -> u32 {
        if let Some(id) = self.symbol_ids.get(symbol) {
            return *id;
        }
        let id = self.symbols.len() as u32;
        self.symbol_ids.insert(symbol.to_string(), id);
        self.symbols.push(symbol.to_string());
        id
    }

    /// Credit an account (deposits are what create accounts — the engine
    /// is deposit-gated).
    pub fn fund(&mut self, account: SubaccountId, amount_quote_minor: u128) {
        self.process_admin(Command::Deposit {
            subaccount: account,
            amount_quote_minor,
        });
    }

    /// Push an oracle observation (two providers per underlying is the
    /// engine's quorum default).
    pub fn oracle_update(
        &mut self,
        base: &str,
        provider: &str,
        ts: TimestampMs,
        price_quote_minor: u128,
    ) {
        self.process_admin(Command::OracleUpdate {
            base_symbol: base.to_string(),
            provider: provider.to_string(),
            ts,
            price_quote_minor,
        });
    }

    /// Advance the venue clock and run the engine's sweep heartbeat
    /// (funding boundaries, expiries, halts).
    pub fn tick(&mut self) {
        self.clock_ms += 1_000;
        self.process_admin(Command::Tick { now: self.clock_ms });
    }

    fn process_admin(&mut self, cmd: Command) {
        if let Some(shadow) = self.shadow.as_mut() {
            let before = self.engine.journal().len();
            let events = self.engine.process(cmd.clone());
            shadow.process(cmd);
            let p = self.engine.journal();
            let s = shadow.journal();
            if !journals_match_since(p, s, before) {
                self.shadow_divergences += 1;
            }
            self.shadow_mirrored += 1;
            self.stats.events += events.len() as u64;
        } else {
            let events = self.engine.process(cmd);
            self.stats.events += events.len() as u64;
        }
    }

    // ------------------------------------------------------------------
    // The Nex command surface
    // ------------------------------------------------------------------

    /// Execute one Nex command: translate → engine `process` (plan, apply,
    /// journal) → shadow mirror → market-data fan-out → synchronous ack.
    ///
    /// This is the "internal exchange timing" path — the ack returns only
    /// once the command is fully executed and journalled (never
    /// fire-and-forget), which is precisely the semantics Nex introduced
    /// for `cancel-all`.
    pub fn execute(&mut self, cmd: &NexCommand) -> NexAck {
        let t0 = self.timing.then(Instant::now);
        self.clock_ms = self.clock_ms.saturating_add(1);
        let now = self.clock_ms;
        let journal_before = self.engine.journal().len();

        let engine_cmd = translate(cmd, now);
        let events = if let Some(shadow) = self.shadow.as_mut() {
            let events = self.engine.process(engine_cmd.clone());
            shadow.process(engine_cmd);
            let p = self.engine.journal();
            let s = shadow.journal();
            if !journals_match_since(p, s, journal_before) {
                self.shadow_divergences += 1;
            }
            self.shadow_mirrored += 1;
            events
        } else {
            self.engine.process(engine_cmd)
        };

        self.publish_events(&events);
        let ack = derive_ack(cmd, &events);

        self.stats.commands += 1;
        self.stats.events += events.len() as u64;
        if let Some(t0) = t0 {
            let dt = t0.elapsed();
            match cmd {
                NexCommand::PlaceOrder { .. } => self.stats.place.record_duration(dt),
                NexCommand::CancelOrder { .. } => self.stats.cancel.record_duration(dt),
                NexCommand::CancelOrders { .. } => self.stats.cancel_orders.record_duration(dt),
                NexCommand::CancelMarketOrders { .. } => {
                    self.stats.cancel_market.record_duration(dt);
                }
                NexCommand::CancelAll { .. } => self.stats.cancel_all.record_duration(dt),
            }
        }
        ack
    }

    /// Fan out one command's events over the market/user channels.
    ///
    /// Split-borrowed fields (buses mutable, engine immutable) so the
    /// whole publish pass stays allocation-free for the common
    /// single-market command. Messages route the way the CLOB/Nex wire
    /// does: `Book`/`Trade` broadcast on the market bus, `User*` kinds on
    /// the user bus — and an empty bus costs one length check, nothing
    /// else.
    fn publish_events(&mut self, events: &[Event]) {
        let market_bus = &mut self.market_bus;
        let user_bus = &mut self.user_bus;
        let engine = &self.engine;
        let symbol_ids = &self.symbol_ids;
        let symbols = &self.symbols;
        let clock = self.clock_ms;

        let mut touched: Vec<u32> = Vec::new(); // no alloc until >0 markets
        let touch = |mid: u32, touched: &mut Vec<u32>| {
            if !touched.contains(&mid) {
                touched.push(mid);
            }
        };

        let mut published = 0_u64;
        for event in events {
            match event {
                Event::OrderResting { order, .. } => {
                    if let Some(&mid) = symbol_ids.get(&order.symbol) {
                        user_bus.publish(MarketDataMsg::user(
                            MsgKind::UserOpen,
                            mid,
                            order.subaccount,
                            order.id,
                            order.price_ticks.unwrap_or(0),
                            order.open_qty(),
                            side_u8(order.side),
                            0,
                            clock,
                        ));
                        published += 1;
                        touch(mid, &mut touched);
                    }
                }
                Event::OrderClosed {
                    order_id,
                    subaccount,
                    symbol,
                    reason,
                    ..
                } => {
                    if let Some(&mid) = symbol_ids.get(symbol) {
                        user_bus.publish(MarketDataMsg::user(
                            MsgKind::UserClose,
                            mid,
                            *subaccount,
                            *order_id,
                            0,
                            0,
                            0,
                            close_u8(reason),
                            clock,
                        ));
                        published += 1;
                        touch(mid, &mut touched);
                    }
                }
                Event::OrderRejection(r) => {
                    if let Some(&mid) = symbol_ids.get(&r.request.symbol) {
                        user_bus.publish(MarketDataMsg::user(
                            MsgKind::UserRejected,
                            mid,
                            r.request.subaccount,
                            r.order_id,
                            r.request.price_ticks.unwrap_or(0),
                            r.request.qty_lots,
                            0,
                            0,
                            clock,
                        ));
                        published += 1;
                    }
                }
                Event::TradeExecuted(t) => {
                    if let Some(&mid) = symbol_ids.get(&t.symbol) {
                        market_bus.publish(MarketDataMsg::trade(
                            mid,
                            t.price_ticks,
                            t.qty_lots,
                            side_u8(t.maker_side),
                            clock,
                        ));
                        user_bus.publish(MarketDataMsg::user(
                            MsgKind::UserFill,
                            mid,
                            t.taker_subaccount,
                            t.taker_order_id,
                            t.price_ticks,
                            t.qty_lots,
                            flip(side_u8(t.maker_side)),
                            FILL_TAKER,
                            clock,
                        ));
                        user_bus.publish(MarketDataMsg::user(
                            MsgKind::UserFill,
                            mid,
                            t.maker_subaccount,
                            t.maker_order_id,
                            t.price_ticks,
                            t.qty_lots,
                            side_u8(t.maker_side),
                            FILL_MAKER,
                            clock,
                        ));
                        published += 3;
                        touch(mid, &mut touched);
                    }
                }
                _ => {}
            }
        }

        // Top-of-book update for every market the command touched
        // (market channel).
        for mid in touched {
            if let Some(symbol) = symbols.get(mid as usize) {
                if let Some(book) = engine.book(symbol) {
                    let (bid, ask) = book.bbo();
                    market_bus.publish(MarketDataMsg::book(mid, bid, ask, clock));
                    published += 1;
                }
            }
        }
        self.stats.fanout += published;
    }

    // ------------------------------------------------------------------
    // Introspection
    // ------------------------------------------------------------------

    /// The underlying engine (read-only).
    #[must_use]
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// The full event journal (the replay log — also the WAL payload).
    #[must_use]
    pub fn journal(&self) -> &[Event] {
        self.engine.journal()
    }

    /// The market-data bus — `/ws/market`: book + trade prints.
    #[must_use]
    pub fn market_bus(&self) -> &MarketDataBus {
        &self.market_bus
    }

    /// Mutable market-bus access, for subscribing.
    pub fn market_bus_mut(&mut self) -> &mut MarketDataBus {
        &mut self.market_bus
    }

    /// The user bus — `/ws/user`: per-account orders and fills.
    #[must_use]
    pub fn user_bus(&self) -> &MarketDataBus {
        &self.user_bus
    }

    /// Mutable user-bus access, for subscribing.
    pub fn user_bus_mut(&mut self) -> &mut MarketDataBus {
        &mut self.user_bus
    }

    /// Interned market id of a registered symbol.
    #[must_use]
    pub fn market_id(&self, symbol: &str) -> Option<u32> {
        self.symbol_ids.get(symbol).copied()
    }

    /// Latency/throughput stats recorded by `execute`.
    #[must_use]
    pub fn stats(&self) -> &NexStats {
        &self.stats
    }

    /// Enable/disable per-command timing (the burst benchmark disables it
    /// to measure the pure drain rate).
    pub fn set_timing(&mut self, on: bool) {
        self.timing = on;
    }

    /// Whether per-command timing is armed.
    #[must_use]
    pub fn timing(&self) -> bool {
        self.timing
    }

    /// The venue's logical clock (ms).
    #[must_use]
    pub fn clock_ms(&self) -> TimestampMs {
        self.clock_ms
    }

    /// Shadow-mode health. `None` when the mirror is not armed.
    #[must_use]
    pub fn shadow_report(&self) -> Option<ShadowReport> {
        self.shadow.as_ref().map(|s| ShadowReport {
            commands_mirrored: self.shadow_mirrored,
            divergences: self.shadow_divergences,
            journal_len: s.journal().len(),
        })
    }

    /// Divergences between primary and shadow journals (0 is the only
    /// acceptable steady state).
    #[must_use]
    pub fn shadow_divergences(&self) -> u64 {
        self.shadow_divergences
    }
}

/// Translate a Nex command into the engine command. Pure, allocation
/// limited to the engine's own `String` symbols (the same allocations the
/// engine's native API performs).
fn translate(cmd: &NexCommand, now: TimestampMs) -> Command {
    match cmd {
        NexCommand::PlaceOrder { account, order } => Command::Place {
            request: OrderRequest {
                subaccount: *account,
                symbol: order.market.clone(),
                side: order.side,
                order_type: match order.kind {
                    NexOrderKind::Limit { .. } => poc_core::OrderType::Limit,
                    NexOrderKind::Market => poc_core::OrderType::Market,
                },
                price_ticks: match order.kind {
                    NexOrderKind::Limit { price_ticks } => Some(price_ticks),
                    NexOrderKind::Market => None,
                },
                qty_lots: order.qty_lots,
                tif: order.tif.engine(matches!(order.kind, NexOrderKind::Market)),
                post_only: order.post_only,
                reduce_only: false,
                stp: poc_core::SelfTradePrevention::CancelNewest,
                display_lots: None,
                oco_group: None,
                client_ts: order.client_ts,
            },
            now,
        },
        NexCommand::CancelOrder { account, order_id } => Command::Cancel {
            subaccount: *account,
            order_id: *order_id,
            now,
        },
        NexCommand::CancelOrders { account, order_ids } => Command::CancelBatch {
            subaccount: *account,
            order_ids: order_ids.clone(),
            now,
        },
        NexCommand::CancelMarketOrders { account, market } => Command::CancelAll {
            subaccount: *account,
            symbol: Some(market.clone()),
            now,
        },
        NexCommand::CancelAll { account } => Command::CancelAll {
            subaccount: *account,
            symbol: None,
            now,
        },
    }
}

/// Derive the synchronous ack from the executed events. Pure.
fn derive_ack(cmd: &NexCommand, events: &[Event]) -> NexAck {
    match cmd {
        NexCommand::PlaceOrder { .. } => {
            // A rejection is a single-event answer.
            for event in events {
                if let Event::OrderRejection(r) = event {
                    return NexAck::Order {
                        order_id: Some(r.order_id),
                        resting: false,
                        filled_lots: 0,
                        rejected: Some(NexReject::from_engine(&r.reason)),
                    };
                }
            }
            // Otherwise the placed order is the *newest* order on the
            // book: its lifecycle event carries the highest order id in
            // this batch (consumed makers were placed earlier, so their
            // ids are lower). The lifecycle event's `filled_lots` already
            // accounts for every fill and STP decrement.
            let mut taker: Option<(u64, bool, u64)> = None; // (id, resting, filled)
            for event in events {
                let lifecycle = match event {
                    Event::OrderResting { order, .. } => Some((order.id, true, order.filled_lots)),
                    Event::OrderClosed { order, .. } => Some((order.id, false, order.filled_lots)),
                    _ => None,
                };
                if let Some((id, resting, filled)) = lifecycle {
                    if taker.map_or(true, |(t, _, _)| id > t) {
                        taker = Some((id, resting, filled));
                    }
                }
            }
            match taker {
                Some((id, resting, filled)) => NexAck::Order {
                    order_id: Some(id),
                    resting,
                    filled_lots: filled,
                    rejected: None,
                },
                None => NexAck::Order {
                    order_id: None,
                    resting: false,
                    filled_lots: 0,
                    rejected: None,
                },
            }
        }
        NexCommand::CancelOrder { order_id, .. } => {
            let cancelled = events.iter().any(|e| {
                matches!(
                    e,
                    Event::OrderClosed {
                        order_id: id,
                        reason: OrderCloseReason::Canceled,
                        ..
                    } if id == order_id
                )
            });
            if cancelled {
                NexAck::OrderCancelled {
                    order_id: *order_id,
                }
            } else {
                NexAck::UnknownOrder
            }
        }
        NexCommand::CancelOrders { order_ids, .. } => {
            let cancelled = events
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        Event::OrderClosed {
                            reason: OrderCloseReason::Canceled,
                            ..
                        }
                    )
                })
                .count() as u64;
            NexAck::OrdersCancelled {
                cancelled,
                requested: order_ids.len() as u64,
            }
        }
        NexCommand::CancelMarketOrders { .. } | NexCommand::CancelAll { .. } => {
            let cancelled = events
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        Event::OrderClosed {
                            reason: OrderCloseReason::Canceled,
                            ..
                        }
                    )
                })
                .count() as u64;
            if matches!(cmd, NexCommand::CancelMarketOrders { .. }) {
                NexAck::MarketOrdersCancelled { cancelled }
            } else {
                NexAck::AllCancelled { cancelled }
            }
        }
    }
}

#[inline]
fn side_u8(side: poc_core::Side) -> u8 {
    match side {
        poc_core::Side::Bid => SIDE_BID,
        poc_core::Side::Ask => SIDE_ASK,
    }
}

#[inline]
fn flip(side: u8) -> u8 {
    if side == SIDE_BID {
        SIDE_ASK
    } else {
        SIDE_BID
    }
}

#[inline]
fn close_u8(reason: &OrderCloseReason) -> u8 {
    match reason {
        OrderCloseReason::Filled => CLOSE_FILLED,
        OrderCloseReason::Canceled => CLOSE_CANCELED,
        OrderCloseReason::Expired => CLOSE_EXPIRED,
        OrderCloseReason::IocRemainder => CLOSE_IOC,
        OrderCloseReason::OcoSibling => CLOSE_OCO,
        OrderCloseReason::StpCanceled => CLOSE_STP,
    }
}

impl NexAck {
    /// Whether a placed order (or its remainder) is resting on the book.
    #[must_use]
    pub fn order_resting(&self) -> bool {
        matches!(self, NexAck::Order { resting: true, .. })
    }

    /// Whether a placed order was rejected pre-trade.
    #[must_use]
    pub fn order_rejected(&self) -> bool {
        matches!(
            self,
            NexAck::Order {
                rejected: Some(_),
                ..
            }
        )
    }
}
