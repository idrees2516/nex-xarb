//! xarb-strategy — the multi-asset XARB universe engine.
//!
//! The Rust port of the v0.5 TypeScript engine: every rolling Polymarket
//! up/down series (7 assets × 5-minute + 4 × 15-minute windows), BOTH sides
//! (UP and DOWN), the full 4-condition trigger set evaluated on every tick,
//! net-edge profitability gating, δ-hedging on each market's own Binance
//! symbol, early-exit value capture, window settlement — with fills
//! executing on a **real venue** ([`xarb_venue`]): the reverse-engineered
//! Polymarket NEX engine in sim/replay mode, the production CLOB in live
//! mode.
//!
//! The engine core is dependency-free and deterministic: every entry point
//! takes `now_ms`, no wall clock, no RNG, universe-order iteration only.
//!
//! Layout:
//!   • [`engine`] — the universe engine (evaluate · fire · hedge · exit ·
//!     settle · snapshot · control)
//!   • [`settings`] — the full knob set with TS-parity validation/clamping
//!   • [`state`] — signals, trades, hedges, views, snapshots
//!   • [`hedger`] — Whalley–Wilmott δ-hedger + fee/cost models

pub mod engine;
pub mod hedger;
pub mod settings;
pub mod state;
pub mod synthetic;

pub use engine::Engine;
pub use hedger::{
    apply_fill, est_hedge_cost_c, hedge_step, pm_fee_c_per_share, round_step, HedgeAction,
    HedgeCfg, HedgePos,
};
pub use settings::{FvModelSel, Settings};
pub use state::{
    BinanceQuote, BookTop, CaptureCounters, ChartPoint, HedgeEvent, MarketStatusView, SideTrig,
    SignalAction, SignalLog, Snapshot, StatsBlock, Trade, TradeStatus, WindowInfo, SIDE_DOWN,
    SIDE_UP,
};
