//! xarb-core — the numeric core of the XARB cross-exchange arbitrage engine,
//! generalized to the multi-asset universe.
//!
//! Shared math and state of the trading layer:
//!   • [`fv`] — fair-value models for the UP/DOWN binaries (linear spec +
//!     Normal-CDF digital with σ floor), digital delta/gamma for hedging
//!   • [`sigma`] — per-market σ auto-calibration (implied inversion from
//!     live Polymarket mids, EWMA blend, dynamic median floor, print snap)
//!   • [`book`] — order-book ladder state (top of book + depth, age guards)
//!   • [`stats`] — FV ring (5-second jump) + percentile rings
//!   • [`trigger`] — the 3-condition AND trigger set
//!   • [`universe`] — the tradable series registry (7×5m + 4×15m up/down)
//!   • [`rng`] — deterministic RNG for replayable simulation
//!
//! Model spec (user example, T=120s): strike 83,200 · BTC 83,215 → UP ≈ 55¢ ·
//! BTC 83,330 → UP ≈ 77¢.

pub mod book;
pub mod coarse;
pub mod fv;
pub mod rng;
pub mod sigma;
pub mod stats;
pub mod trigger;
pub mod types;
pub mod universe;

pub use book::Book;
pub use coarse::{mono_ns, now_ms, start_coarse_clock};
pub use fv::{
    digital_delta_per_share, digital_gamma_per_share, fv, fv_eff, sd_of, sigma_eff, FvModel,
    FvOut, SIGMA_CAP_PTS, SIGMA_FLOOR_PTS,
};
pub use rng::DetRng;
pub use sigma::{norm_inv, SigmaCalib, SigmaCfg};
pub use stats::{percentile, FvRing, Ring};
pub use trigger::Trig;
pub use types::{Level, Side};
pub use universe::{
    all_binance_syms, scale_sigma_pts, sigma_pts_to_bps, slug_for, spec_by_id, MarketSpec,
    UNIVERSE, SIGMA_ANCHOR,
};

/// Unix time in milliseconds — coarse-clock fast path (see `coarse`).
#[inline]
pub fn legacy_wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Legacy window length of the original single-market engine (BTC 5m).
pub const WINDOW_SEC: u64 = 300;

/// Cent constants used across the trading layer.
pub const CENTS_PER_DOLLAR: f64 = 100.0;
