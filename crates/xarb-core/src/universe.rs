//! XARB market universe (v0.5) — the multi-asset registry.
//!
//! Generalized registry of EVERY Polymarket short-window up/down series that
//! resolves against a live Binance spot feed. The engine is market-agnostic:
//! any (series × window) pair below is discovered, priced, triggered, hedged
//! and settled independently — enabling/disabling live from the dashboard.
//!
//! Discovered live (gamma API probe, all accepting orders):
//!   5m : btc, eth, sol, xrp, doge, bnb, hype   → slug {asset}-updown-5m-{epoch}
//!   15m: btc, eth, sol, xrp                    → slug {asset}-updown-15m-{epoch}
//!
//! σ UNITS — BTC-anchored points: settings express σ in "BTC points" where
//! 1 pt = price/ANCHOR of the market's own asset (a *relative* unit). This
//! keeps every existing knob (floor 6.0, cap 90, legacy 15.5) meaningful on
//! every asset: ETH σ 0.15 pts ≈ BTC σ 6 pts ≈ 7.2 bp/√s.

/// Price anchor for BTC-anchored σ points (≈ BTC price at spec calibration).
pub const SIGMA_ANCHOR: f64 = 83_200.0;

/// One tradable series in the universe.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MarketSpec {
    /// Stable id, e.g. `"btc-5m"`.
    pub id: &'static str,
    /// Short label, e.g. `"BTC 5m"`.
    pub label: &'static str,
    /// Underlying asset symbol, e.g. `"BTC"`.
    pub asset: &'static str,
    /// Gamma series slug prefix, e.g. `"btc-updown-5m"`.
    pub series: &'static str,
    /// Binance spot symbol (price feed + hedge leg).
    pub binance_sym: &'static str,
    /// Window length in seconds (300 = 5m, 900 = 15m).
    pub window_sec: u64,
    /// Binance LOT_SIZE step for the hedge leg (asset units).
    pub qty_step: f64,
    /// Binance LOT_SIZE min order qty (asset units).
    pub min_qty: f64,
    /// Display price decimals.
    pub price_dp: u32,
    /// Warm-start realized vol (bp/√s, relative).
    pub vol_bps: f64,
}

/// The full tradable universe — every series is independently switchable.
/// 7×5-minute + 4×15-minute rolling up/down series across seven assets.
pub const UNIVERSE: [MarketSpec; 11] = [
    // ── 5-minute series ─────────────────────────────────────────────────
    MarketSpec {
        id: "btc-5m",
        label: "BTC 5m",
        asset: "BTC",
        series: "btc-updown-5m",
        binance_sym: "BTCUSDT",
        window_sec: 300,
        qty_step: 0.00001,
        min_qty: 0.00001,
        price_dp: 1,
        vol_bps: 9.0,
    },
    MarketSpec {
        id: "eth-5m",
        label: "ETH 5m",
        asset: "ETH",
        series: "eth-updown-5m",
        binance_sym: "ETHUSDT",
        window_sec: 300,
        qty_step: 0.0001,
        min_qty: 0.0001,
        price_dp: 2,
        vol_bps: 11.0,
    },
    MarketSpec {
        id: "sol-5m",
        label: "SOL 5m",
        asset: "SOL",
        series: "sol-updown-5m",
        binance_sym: "SOLUSDT",
        window_sec: 300,
        qty_step: 0.001,
        min_qty: 0.001,
        price_dp: 2,
        vol_bps: 14.0,
    },
    MarketSpec {
        id: "xrp-5m",
        label: "XRP 5m",
        asset: "XRP",
        series: "xrp-updown-5m",
        binance_sym: "XRPUSDT",
        window_sec: 300,
        qty_step: 0.1,
        min_qty: 0.1,
        price_dp: 4,
        vol_bps: 16.0,
    },
    MarketSpec {
        id: "doge-5m",
        label: "DOGE 5m",
        asset: "DOGE",
        series: "doge-updown-5m",
        binance_sym: "DOGEUSDT",
        window_sec: 300,
        qty_step: 1.0,
        min_qty: 1.0,
        price_dp: 5,
        vol_bps: 17.0,
    },
    MarketSpec {
        id: "bnb-5m",
        label: "BNB 5m",
        asset: "BNB",
        series: "bnb-updown-5m",
        binance_sym: "BNBUSDT",
        window_sec: 300,
        qty_step: 0.001,
        min_qty: 0.001,
        price_dp: 2,
        vol_bps: 10.0,
    },
    MarketSpec {
        id: "hype-5m",
        label: "HYPE 5m",
        asset: "HYPE",
        series: "hype-updown-5m",
        binance_sym: "HYPEUSDT",
        window_sec: 300,
        qty_step: 0.001,
        min_qty: 0.001,
        price_dp: 2,
        vol_bps: 19.0,
    },
    // ── 15-minute series ────────────────────────────────────────────────
    MarketSpec {
        id: "btc-15m",
        label: "BTC 15m",
        asset: "BTC",
        series: "btc-updown-15m",
        binance_sym: "BTCUSDT",
        window_sec: 900,
        qty_step: 0.00001,
        min_qty: 0.00001,
        price_dp: 1,
        vol_bps: 9.0,
    },
    MarketSpec {
        id: "eth-15m",
        label: "ETH 15m",
        asset: "ETH",
        series: "eth-updown-15m",
        binance_sym: "ETHUSDT",
        window_sec: 900,
        qty_step: 0.0001,
        min_qty: 0.0001,
        price_dp: 2,
        vol_bps: 11.0,
    },
    MarketSpec {
        id: "sol-15m",
        label: "SOL 15m",
        asset: "SOL",
        series: "sol-updown-15m",
        binance_sym: "SOLUSDT",
        window_sec: 900,
        qty_step: 0.001,
        min_qty: 0.001,
        price_dp: 2,
        vol_bps: 14.0,
    },
    MarketSpec {
        id: "xrp-15m",
        label: "XRP 15m",
        asset: "XRP",
        series: "xrp-updown-15m",
        binance_sym: "XRPUSDT",
        window_sec: 900,
        qty_step: 0.1,
        min_qty: 0.1,
        price_dp: 4,
        vol_bps: 16.0,
    },
];

/// Stable spec lookup by id.
pub fn spec_by_id(id: &str) -> Option<&'static MarketSpec> {
    UNIVERSE.iter().find(|s| s.id == id)
}

/// Convert a BTC-anchored σ setting into the market's own points.
#[inline]
pub fn scale_sigma_pts(pts_btc: f64, price: f64) -> f64 {
    (pts_btc * price) / SIGMA_ANCHOR
}

/// Convert a market's own points σ into comparable bp/√s (for display).
#[inline]
pub fn sigma_pts_to_bps(pts: f64, price: f64) -> f64 {
    if price > 0.0 {
        (pts / price) * 1e4
    } else {
        0.0
    }
}

/// Gamma event slug for a series at a window-start epoch.
pub fn slug_for(series: &str, epoch: u64) -> String {
    format!("{series}-{epoch}")
}

/// All Binance symbols the universe can require (deduped, insertion order).
pub fn all_binance_syms() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for s in UNIVERSE.iter() {
        if !out.contains(&s.binance_sym) {
            out.push(s.binance_sym);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn universe_shape() {
        assert_eq!(UNIVERSE.len(), 11);
        let n5 = UNIVERSE.iter().filter(|s| s.window_sec == 300).count();
        let n15 = UNIVERSE.iter().filter(|s| s.window_sec == 900).count();
        assert_eq!((n5, n15), (7, 4));
        assert!(spec_by_id("eth-5m").is_some());
        assert!(spec_by_id("nope").is_none());
        // every id unique
        for i in 0..UNIVERSE.len() {
            for j in i + 1..UNIVERSE.len() {
                assert_ne!(UNIVERSE[i].id, UNIVERSE[j].id);
            }
        }
    }

    #[test]
    fn sigma_anchor_units() {
        // ETH at $3,328: BTC 6 pts → ETH 0.24 pts (same relative vol)
        let eth = scale_sigma_pts(6.0, 3_328.0);
        assert!((eth - 0.24).abs() < 1e-9);
        // 0.24 pts on a $3,328 price ≈ 0.7212 bp/√s — the same relative
        // vol as BTC 6 pts on $83,200 (6/83,200 = 7.21e-5)
        assert!((sigma_pts_to_bps(eth, 3_328.0) - 0.7212).abs() < 1e-3);
        assert!((sigma_pts_to_bps(6.0, 83_200.0) - 0.7212).abs() < 1e-3);
        // BTC anchor is identity
        assert!((scale_sigma_pts(15.5, 83_200.0) - 15.5).abs() < 1e-9);
    }

    #[test]
    fn slug_format() {
        assert_eq!(
            slug_for("eth-updown-5m", 1_700_000_000),
            "eth-updown-5m-1700000000"
        );
    }

    #[test]
    fn binance_syms_deduped() {
        let syms = all_binance_syms();
        assert_eq!(syms.len(), 7); // BTCUSDT etc. shared across windows
        assert!(syms.contains(&"BTCUSDT"));
        assert_eq!(syms.iter().filter(|s| **s == "BTCUSDT").count(), 1);
    }
}
