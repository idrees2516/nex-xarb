//! The Nex command surface — the client-facing verbs of Polymarket's
//! next-generation CLOB, mapped one-to-one onto engine commands.
//!
//! Polymarket's Nex is a drop-in replacement for their CLOB API, and the
//! four operations the company benchmarked publicly are exactly the four
//! order-lifecycle verbs every market maker hammers:
//!
//! | Nex verb (REST)        | [`NexCommand`] variant     | Engine command                |
//! |------------------------|----------------------------|-------------------------------|
//! | `POST /order`          | [`PlaceOrder`](NexCommand::PlaceOrder)         | [`Command::Place`]            |
//! | `DELETE /order`        | [`CancelOrder`](NexCommand::CancelOrder)       | [`Command::Cancel`]           |
//! | `DELETE /orders`       | [`CancelOrders`](NexCommand::CancelOrders)     | [`Command::CancelBatch`]      |
//! | `DELETE /cancel-market-orders` | [`CancelMarketOrders`](NexCommand::CancelMarketOrders) | [`Command::CancelAll`] (one market) |
//! | `DELETE /cancel-all`   | [`CancelAll`](NexCommand::CancelAll)           | [`Command::CancelAll`] (all)  |
//!
//! Every command carries the *authenticated* account — in Polymarket's CLOB
//! the caller is derived from the API credentials, never trusted from the
//! wire; here the venue front-end resolves auth before it ever reaches the
//! sequencer.
//!
//! Two Nex semantics are worth calling out because they are the ones the
//! announcement leaned on:
//!
//! * **Atomic cancel-all.** The legacy CLOB acknowledged `cancel-all`
//!   immediately and cancelled in the background (an extra ~600 ms–2 s of
//!   half-open orders). Nex "responds only after everything is actually
//!   cancelled". Our engine was already there: [`Command::CancelAll`] is a
//!   *single synchronous command* — plan, apply, journal — so when the ack
//!   returns, the book is already clean. See [`NexAck::AllCancelled`].
//! * **Deterministic core.** Nex removed the old CLOB's race conditions by
//!   rewriting deterministically in Rust. Our engine has been deterministic
//!   from day one (plan/apply separation, event-sourced journal,
//!   bit-for-bit replay), and [`crate::NexVenue::with_shadow`] ships the
//!   operational proof: every command is mirrored to a shadow replica whose
//!   journal must match bit-for-bit, the same validation technique Nex ran
//!   for four weeks on production traffic.

use poc_core::{OrderId, Side, SubaccountId, Symbol, TimestampMs};

/// Order kind in the Nex surface: plain limit or a market sweep.
///
/// The CLOB API also carries `GTD` (good-til-date); the engine supports it
/// via [`poc_core::TimeInForce::Gtd`] and the venue layer can pass it
/// through — the benchmark surface sticks to limit + market.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NexOrderKind {
    /// Resting limit order at `price_ticks`.
    Limit {
        /// Limit price in instrument ticks.
        price_ticks: u64,
    },
    /// Market order: sweep the book, cancel the remainder (IOC).
    Market,
}

/// Time-in-force, the CLOB/Nex spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NexTif {
    /// Good-til-cancelled.
    Gtc,
    /// Immediate-or-cancel.
    Ioc,
    /// Fill-or-kill.
    Fok,
}

impl NexTif {
    /// Map to the engine's time-in-force. Market orders are always IOC in
    /// the CLOB model — a market order that rests is a bug, not a feature.
    #[must_use]
    pub fn engine(self, market: bool) -> poc_core::TimeInForce {
        match (self, market) {
            (_, true) => poc_core::TimeInForce::Ioc,
            (Self::Gtc, false) => poc_core::TimeInForce::Gtc,
            (Self::Ioc, false) => poc_core::TimeInForce::Ioc,
            (Self::Fok, false) => poc_core::TimeInForce::Fok,
        }
    }
}

/// A client order in the Nex shape (the CLOB `POST /order` body).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NexOrder {
    /// Instrument symbol (the CLOB calls this the market / token id).
    pub market: Symbol,
    /// Buy or sell.
    pub side: Side,
    /// Limit or market.
    pub kind: NexOrderKind,
    /// Total quantity in lots.
    pub qty_lots: u64,
    /// Time-in-force.
    pub tif: NexTif,
    /// Reject if the order would take liquidity (CLOB `postOnly`).
    pub post_only: bool,
    /// Client wall-clock, reported through to the journal.
    pub client_ts: TimestampMs,
}

impl NexOrder {
    /// Convenience constructor for a plain GTC limit order.
    #[must_use]
    pub fn limit(market: impl Into<Symbol>, side: Side, price_ticks: u64, qty_lots: u64) -> Self {
        Self {
            market: market.into(),
            side,
            kind: NexOrderKind::Limit { price_ticks },
            qty_lots,
            tif: NexTif::Gtc,
            post_only: false,
            client_ts: 0,
        }
    }

    /// Convenience constructor for a market sweep.
    #[must_use]
    pub fn market(market: impl Into<Symbol>, side: Side, qty_lots: u64) -> Self {
        Self {
            market: market.into(),
            side,
            kind: NexOrderKind::Market,
            qty_lots,
            tif: NexTif::Ioc,
            post_only: false,
            client_ts: 0,
        }
    }
}

/// The client-facing command set — the verbs Nex benchmarked.
///
/// Sequenced through a single deterministic path in
/// [`crate::NexVenue::execute`]; see the module docs for the engine mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NexCommand {
    /// Place an order (`POST /order`).
    PlaceOrder {
        /// Authenticated owner.
        account: SubaccountId,
        /// The order.
        order: NexOrder,
    },
    /// Cancel one resting order (`DELETE /order`).
    CancelOrder {
        /// Authenticated owner.
        account: SubaccountId,
        /// Engine-assigned order id.
        order_id: OrderId,
    },
    /// Cancel a batch of orders in one atomic command (`DELETE /orders`).
    CancelOrders {
        /// Authenticated owner.
        account: SubaccountId,
        /// Order ids to cancel.
        order_ids: Vec<OrderId>,
    },
    /// Cancel every resting order of the account on one market
    /// (`DELETE /cancel-market-orders`).
    CancelMarketOrders {
        /// Authenticated owner.
        account: SubaccountId,
        /// Market to clear.
        market: Symbol,
    },
    /// Cancel every resting order of the account, atomically
    /// (`DELETE /cancel-all`). The ack is emitted **after** the book is
    /// clean — Nex's headline fix for the legacy CLOB's fire-and-forget
    /// cancel-all.
    CancelAll {
        /// Authenticated owner.
        account: SubaccountId,
    },
}

/// Why an order was rejected, flattened from the engine's
/// [`poc_risk::Rejection`] for the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NexReject {
    /// Instrument does not exist.
    UnknownMarket,
    /// Account does not exist (deposit-gated).
    UnknownAccount,
    /// Constraint violation (tick/size/band).
    InvalidOrder,
    /// Market halted.
    MarketHalted,
    /// Price outside the instrument band.
    OutsidePriceBand,
    /// Post-only order would cross.
    PostOnlyWouldCross,
    /// Reduce-only would increase.
    ReduceOnlyWouldIncrease,
    /// Position cap exceeded.
    PositionLimit,
    /// Too many resting orders.
    TooManyOpenOrders,
    /// Not enough margin.
    InsufficientMargin,
    /// No mark price.
    MissingMark,
    /// Anything else.
    Other,
}

impl NexReject {
    /// Map an engine rejection to the wire spelling.
    #[must_use]
    pub fn from_engine(rejection: &poc_risk::Rejection) -> Self {
        use poc_risk::Rejection;
        match rejection {
            Rejection::UnknownInstrument => Self::UnknownMarket,
            Rejection::UnknownAccount => Self::UnknownAccount,
            Rejection::InvalidOrder(_) => Self::InvalidOrder,
            Rejection::MarketHalted => Self::MarketHalted,
            Rejection::OutsidePriceBand { .. } => Self::OutsidePriceBand,
            Rejection::PostOnlyWouldCross => Self::PostOnlyWouldCross,
            Rejection::ReduceOnlyWouldIncrease => Self::ReduceOnlyWouldIncrease,
            Rejection::PositionLimitExceeded { .. } => Self::PositionLimit,
            Rejection::TooManyOpenOrders { .. } => Self::TooManyOpenOrders,
            Rejection::InsufficientMargin { .. } => Self::InsufficientMargin,
            Rejection::MissingMark => Self::MissingMark,
            _ => Self::Other,
        }
    }
}

/// The synchronous ack for one [`NexCommand`] — what the exchange responds
/// with once the command is *fully executed and journalled* (never a
/// fire-and-forget acceptance).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NexAck {
    /// `PlaceOrder` outcome. `order_id` is engine-assigned (present even
    /// for rejections, matching the CLOB). `resting` = the (possibly
    /// remaining) order is on the book; `filled_lots` = what matched.
    Order {
        /// Engine-assigned id (`None` only if the request never reached
        /// id assignment, which cannot happen on this path).
        order_id: Option<OrderId>,
        /// Any portion of the order resting on the book.
        resting: bool,
        /// Lots filled by this command (immediate matches).
        filled_lots: u64,
        /// Engine rejection, if any.
        rejected: Option<NexReject>,
    },
    /// `CancelOrder` outcome.
    OrderCancelled {
        /// The cancelled order.
        order_id: OrderId,
    },
    /// `CancelOrders` (batch) outcome: `cancelled` of `requested` ids were
    /// live and owned; the rest were already gone or foreign.
    OrdersCancelled {
        /// Ids actually cancelled by this command.
        cancelled: u64,
        /// Ids requested.
        requested: u64,
    },
    /// `CancelMarketOrders` outcome: every order the account had on that
    /// market is gone when this ack is emitted.
    MarketOrdersCancelled {
        /// Orders cancelled.
        cancelled: u64,
    },
    /// `CancelAll` outcome — atomic. Like Nex, "responds only after
    /// everything is actually cancelled".
    AllCancelled {
        /// Orders cancelled across all markets.
        cancelled: u64,
    },
    /// The order id was not live (or not owned by the account).
    UnknownOrder,
}
