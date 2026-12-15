//! WS-style market-data fan-out — the `/ws/market` and `/ws/user` channels
//! of the CLOB/Nex surface, as an in-process bus.
//!
//! Nex's WebSocket headline: write latency p99 fell from 44.5–88.1 ms to
//! **0.099 ms** and slow readers/sec from 48.7–75.6 to ~0. The design goal
//! here is stronger: the writer never allocates, never locks, and **never
//! blocks on a reader** — a slow subscriber is lapped and flagged, never
//! allowed to stall the matching path.
//!
//! Layout:
//!
//! * [`MarketDataBus`] owns one [`Ring`] per subscriber, allocated once at
//!   `subscribe()` — the publish path touches only pre-faulted memory.
//! * Every [`MarketDataMsg`] is `Copy` (64 bytes, cold fields packed) and
//!   carries a global `seq`, so readers detect gaps deterministically.
//! * Publish is single-writer (the sequencer thread); each ring is
//!   single-reader. A full ring overwrites the oldest slot and increments
//!   `overruns` — the reader sees a `seq` gap and knows exactly what it
//!   missed, then re-snapshots from the venue. This is the "slow reader"
//!   answer: *by construction*, a lagging consumer can only lose its own
//!   liveness, never the venue's.
//!
//! Channel mapping (CLOB/Nex wire semantics):
//!
//! * market channel (`/ws/market`): [`MsgKind::Book`] (top-of-book after
//!   every command) and [`MsgKind::Trade`] (public tape prints).
//! * user channel (`/ws/user`): [`MsgKind::UserOpen`], [`UserClose`],
//!   [`UserRejected`], [`UserFill`] — the authenticated order and fill
//!   stream of one account.

/// Maximum subscribers a bus will hand out (matches the CLOB's per-IP
/// connection posture generously; the write cost is O(subscribers)).
pub const MAX_SUBSCRIBERS: usize = 4096;

/// Default per-subscriber ring capacity (power of two for masked indexing).
pub const DEFAULT_RING_CAPACITY: usize = 4096;

/// Message kind — which WS channel the message belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsgKind {
    /// Market channel: top-of-book change (bid/ask after a command).
    Book,
    /// Market channel: public trade print.
    Trade,
    /// User channel: order accepted & resting.
    UserOpen,
    /// User channel: order left the book (fill remainder, cancel, expiry).
    UserClose,
    /// User channel: order rejected pre-trade.
    UserRejected,
    /// User channel: fill on one of the account's orders.
    UserFill,
}

/// Side encoding inside [`MarketDataMsg::side`] (keeps the message `Copy`
/// without pulling `Side` in).
pub const SIDE_NONE: u8 = 0;
/// Bid side.
pub const SIDE_BID: u8 = 1;
/// Ask side.
pub const SIDE_ASK: u8 = 2;

/// UserClose reason encoding inside [`MarketDataMsg::detail`].
pub const CLOSE_CANCELED: u8 = 0;
/// Order fully filled.
pub const CLOSE_FILLED: u8 = 1;
/// Order expired.
pub const CLOSE_EXPIRED: u8 = 2;
/// IOC remainder cancelled.
pub const CLOSE_IOC: u8 = 3;
/// OCO sibling took the order out.
pub const CLOSE_OCO: u8 = 4;
/// Self-trade prevention cancelled the incoming (newest) order.
pub const CLOSE_STP: u8 = 5;

/// UserFill role encoding inside [`MarketDataMsg::detail`].
pub const FILL_TAKER: u8 = 0;
/// Maker leg of the fill.
pub const FILL_MAKER: u8 = 1;

/// One fan-out message — 64 bytes, `Copy`, allocation-free on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarketDataMsg {
    /// Global bus sequence (gap detection for readers).
    pub seq: u64,
    /// Which channel this message belongs to.
    pub kind: MsgKind,
    /// Interned instrument id (see [`crate::NexVenue::register_market`]).
    pub market_id: u32,
    /// Account for user-channel messages, `0` for market-channel ones.
    pub account: u64,
    /// Order id (0 when not applicable, e.g. book updates).
    pub order_id: u64,
    /// Price in ticks (trade price, resting price, or bid/ask depending on
    /// kind; `ask` rides in `qty_lots` for [`MsgKind::Book`]).
    pub price_ticks: u64,
    /// Quantity in lots (for [`MsgKind::Book`]: the ask price).
    pub qty_lots: u64,
    /// [`SIDE_*`] encoding for orders/trades.
    pub side: u8,
    /// [`CLOSE_*`] / [`FILL_*`] detail for close/fill messages.
    pub detail: u8,
    /// Venue logical clock at emission.
    pub ts: u64,
}

impl MarketDataMsg {
    /// A market-channel top-of-book message. `bid`/`ask` are tick prices;
    /// either may be absent (`None` → `0` with the side flag clear).
    #[must_use]
    pub fn book(market_id: u32, bid: Option<u64>, ask: Option<u64>, ts: u64) -> Self {
        Self {
            seq: 0,
            kind: MsgKind::Book,
            market_id,
            account: 0,
            order_id: 0,
            price_ticks: bid.unwrap_or(0),
            qty_lots: ask.unwrap_or(0),
            side: match (bid.is_some(), ask.is_some()) {
                (true, true) => SIDE_BID | SIDE_ASK,
                (true, false) => SIDE_BID,
                (false, true) => SIDE_ASK,
                (false, false) => SIDE_NONE,
            },
            detail: 0,
            ts,
        }
    }

    /// A public trade print.
    #[must_use]
    pub fn trade(market_id: u32, price_ticks: u64, qty_lots: u64, maker_side: u8, ts: u64) -> Self {
        Self {
            seq: 0,
            kind: MsgKind::Trade,
            market_id,
            account: 0,
            order_id: 0,
            price_ticks,
            qty_lots,
            side: maker_side,
            detail: 0,
            ts,
        }
    }

    /// A user-channel message (open/close/rejected/fill share the shape).
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn user(
        kind: MsgKind,
        market_id: u32,
        account: u64,
        order_id: u64,
        price_ticks: u64,
        qty_lots: u64,
        side: u8,
        detail: u8,
        ts: u64,
    ) -> Self {
        Self {
            seq: 0,
            kind,
            market_id,
            account,
            order_id,
            price_ticks,
            qty_lots,
            side,
            detail,
            ts,
        }
    }
}

/// A single-subscriber SPSC ring. Writer: [`Ring::write`]. Reader:
/// [`Ring::poll`].
struct Ring {
    buf: Vec<MarketDataMsg>,
    mask: usize,
    head: usize,
    tail: usize,
    pending: usize,
    overruns: u64,
    written: u64,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(2).next_power_of_two();
        Self {
            buf: vec![MarketDataMsg::book(0, None, None, 0); cap],
            mask: cap - 1,
            head: 0,
            tail: 0,
            pending: 0,
            overruns: 0,
            written: 0,
        }
    }

    #[inline]
    fn write(&mut self, msg: MarketDataMsg) {
        if self.pending == self.buf.len() {
            // Slow reader: overwrite the oldest unread slot. The reader's
            // seq-gap check surfaces the loss; the writer never waits.
            self.tail = (self.tail + 1) & self.mask;
            self.pending -= 1;
            self.overruns += 1;
        }
        self.buf[self.head] = msg;
        self.head = (self.head + 1) & self.mask;
        self.pending += 1;
        self.written += 1;
    }

    #[inline]
    fn poll(&mut self) -> Option<MarketDataMsg> {
        if self.pending == 0 {
            return None;
        }
        let msg = self.buf[self.tail];
        self.tail = (self.tail + 1) & self.mask;
        self.pending -= 1;
        Some(msg)
    }
}

/// Subscriber handle — an index into the bus's ring table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriberId(pub(crate) usize);

/// The fan-out bus: market + user channels multiplexed over per-subscriber
/// rings.
///
/// Publish cost is `O(active_subscribers)` masked writes — no allocation,
/// no locks, no syscalls. See the module docs for the slow-reader policy.
pub struct MarketDataBus {
    rings: Vec<Ring>,
    capacity: usize,
    seq: u64,
    published: u64,
}

impl Default for MarketDataBus {
    fn default() -> Self {
        Self::new(DEFAULT_RING_CAPACITY)
    }
}

impl MarketDataBus {
    /// A bus whose subscribers will each get `capacity` buffered messages
    /// (rounded up to a power of two for masked indexing).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            rings: Vec::new(),
            capacity: capacity.max(2).next_power_of_two(),
            seq: 0,
            published: 0,
        }
    }

    /// Builder: set the per-subscriber ring capacity.
    #[must_use]
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity.max(2).next_power_of_two();
        self
    }

    /// Attach a subscriber. `None` once [`MAX_SUBSCRIBERS`] are attached.
    pub fn subscribe(&mut self) -> Option<SubscriberId> {
        if self.rings.len() >= MAX_SUBSCRIBERS {
            return None;
        }
        self.rings.push(Ring::new(self.capacity));
        Some(SubscriberId(self.rings.len() - 1))
    }

    /// Number of attached subscribers.
    #[must_use]
    pub fn subscribers(&self) -> usize {
        self.rings.len()
    }

    /// Total messages published since construction.
    #[must_use]
    pub fn published(&self) -> u64 {
        self.published
    }

    /// Latest sequence number handed out.
    #[must_use]
    pub fn last_seq(&self) -> u64 {
        self.seq
    }

    /// Publish one message to every subscriber. Returns the stamped seq.
    #[inline]
    pub fn publish(&mut self, mut msg: MarketDataMsg) -> u64 {
        msg.seq = self.seq;
        self.seq += 1;
        for ring in &mut self.rings {
            ring.write(msg);
        }
        self.published += 1;
        msg.seq
    }

    /// Drain the next message for one subscriber.
    pub fn poll(&mut self, sub: SubscriberId) -> Option<MarketDataMsg> {
        self.rings.get_mut(sub.0)?.poll()
    }

    /// How many times this subscriber's ring was lapped by the writer
    /// (each unit = one message the slow reader lost).
    #[must_use]
    pub fn overruns(&self, sub: SubscriberId) -> u64 {
        self.rings.get(sub.0).map_or(0, |r| r.overruns)
    }

    /// Buffered, unread messages for one subscriber.
    #[must_use]
    pub fn backlog(&self, sub: SubscriberId) -> usize {
        self.rings.get(sub.0).map_or(0, |r| r.pending)
    }
}
