//! Engine settings — the full v0.5 knob set with TS-parity validation and
//! clamping (a bad patch can never NaN the hot path).

use std::collections::BTreeMap;

use xarb_core::UNIVERSE;

/// Fair-value model selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FvModelSel {
    Linear,
    Cdf,
}

impl FvModelSel {
    pub fn from_str(s: &str) -> FvModelSel {
        match s {
            "linear" => FvModelSel::Linear,
            _ => FvModelSel::Cdf,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            FvModelSel::Linear => "linear",
            FvModelSel::Cdf => "cdf",
        }
    }
}

impl From<FvModelSel> for xarb_core::FvModel {
    fn from(m: FvModelSel) -> xarb_core::FvModel {
        match m {
            FvModelSel::Linear => xarb_core::FvModel::Linear,
            FvModelSel::Cdf => xarb_core::FvModel::NormalCdf,
        }
    }
}

/// The engine control block (dashboard-tunable, applied live).
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub auto_trade: bool,
    pub stake_usd: f64,
    pub jump_thresh_c: f64,
    pub fv_floor_c: f64,
    pub edge_thresh_c: f64,
    pub min_secs_left: f64,
    pub max_trades_per_window: u32,
    pub model: FvModelSel,
    pub taker_fee_bps: f64,
    pub max_book_age_ms: u64,
    /// Per-series enable map (universe ids → on/off).
    pub markets: BTreeMap<String, bool>,
    /// Market id the detail panels follow.
    pub focus_market: String,
    /// Evaluate AND fire the DOWN side (mirrored trigger set).
    pub side_down: bool,
    // σ auto-calibration
    pub sigma_auto: bool,
    pub sigma_w_imp: f64,
    pub sigma_z_gate: f64,
    pub sigma_floor_k: f64,
    /// Absolute σ floor — BTC-anchored pts/√s (scaled per asset).
    pub sigma_abs_floor: f64,
    // δ-hedging
    pub hedge_on: bool,
    pub hedge_ratio: f64,
    pub hedge_fee_bps: f64,
    /// Minimum hedge band notional (USD).
    pub hedge_min_band_usd: f64,
    pub hedge_winddown_s: f64,
    // profitability & value capture
    pub min_net_edge_c: f64,
    pub exit_band_c: f64,
    pub min_capture_c: f64,
}

impl Default for Settings {
    fn default() -> Self {
        let mut markets = BTreeMap::new();
        for s in UNIVERSE.iter() {
            markets.insert(s.id.to_string(), true);
        }
        Settings {
            auto_trade: true,
            stake_usd: 25.0,
            jump_thresh_c: 20.0,
            fv_floor_c: 60.0,
            edge_thresh_c: 10.0,
            min_secs_left: 45.0,
            max_trades_per_window: 1,
            model: FvModelSel::Cdf,
            taker_fee_bps: 0.0,
            max_book_age_ms: 3_000,
            markets,
            focus_market: "btc-5m".to_string(),
            side_down: true,
            sigma_auto: true,
            sigma_w_imp: 0.65,
            sigma_z_gate: 0.35,
            sigma_floor_k: 0.75,
            sigma_abs_floor: 6.0,
            hedge_on: true,
            hedge_ratio: 0.5,
            hedge_fee_bps: 4.5,
            hedge_min_band_usd: 170.0,
            hedge_winddown_s: 20.0,
            min_net_edge_c: 1.5,
            exit_band_c: 2.0,
            min_capture_c: 5.0,
        }
    }
}

#[inline]
fn clamp(v: f64, lo: f64, hi: f64) -> f64 {
    v.min(hi).max(lo)
}

impl Settings {
    /// Clamp every knob into its sane range (TS `control()` parity).
    pub fn clamp_all(&mut self) {
        self.stake_usd = clamp(self.stake_usd, 1.0, 5_000.0);
        self.jump_thresh_c = clamp(self.jump_thresh_c, 1.0, 60.0);
        self.fv_floor_c = clamp(self.fv_floor_c, 40.0, 90.0);
        self.edge_thresh_c = clamp(self.edge_thresh_c, 1.0, 60.0);
        self.min_secs_left = clamp(self.min_secs_left, 5.0, 600.0);
        self.max_trades_per_window = self.max_trades_per_window.clamp(1, 20);
        self.taker_fee_bps = clamp(self.taker_fee_bps, 0.0, 3_000.0);
        self.max_book_age_ms = self.max_book_age_ms.clamp(500, 30_000);
        self.sigma_w_imp = clamp(self.sigma_w_imp, 0.0, 1.0);
        self.sigma_z_gate = clamp(self.sigma_z_gate, 0.05, 1.5);
        self.sigma_floor_k = clamp(self.sigma_floor_k, 0.1, 2.0);
        self.sigma_abs_floor = clamp(self.sigma_abs_floor, 1.0, 40.0);
        self.hedge_ratio = clamp(self.hedge_ratio, 0.0, 1.0);
        self.hedge_fee_bps = clamp(self.hedge_fee_bps, 0.0, 200.0);
        self.hedge_min_band_usd = clamp(self.hedge_min_band_usd, 10.0, 5_000.0);
        self.hedge_winddown_s = clamp(self.hedge_winddown_s, 3.0, 120.0);
        self.min_net_edge_c = clamp(self.min_net_edge_c, 0.0, 50.0);
        self.exit_band_c = clamp(self.exit_band_c, 0.0, 30.0);
        self.min_capture_c = clamp(self.min_capture_c, -1.0, 90.0);
        // validate the universe map: known ids, booleans only
        let mut clean = BTreeMap::new();
        for s in UNIVERSE.iter() {
            clean.insert(
                s.id.to_string(),
                self.markets.get(s.id).copied().unwrap_or(true),
            );
        }
        self.markets = clean;
        if !UNIVERSE.iter().any(|s| s.id == self.focus_market) {
            self.focus_market = UNIVERSE[0].id.to_string();
        }
    }

    /// Is a series enabled?
    pub fn enabled(&self, id: &str) -> bool {
        self.markets.get(id).copied().unwrap_or(false)
    }

    /// Patch from a partial settings map (field name → new value as string),
    /// then clamp. Unknown names are ignored.
    pub fn patch(&mut self, k: &str, v: &str) {
        let num = || v.parse::<f64>().ok().filter(|x| x.is_finite());
        let b = || v.parse::<bool>().ok();
        match k {
            "autoTrade" => {
                if let Some(x) = b() {
                    self.auto_trade = x;
                }
            }
            "stakeUsd" => {
                if let Some(x) = num() {
                    self.stake_usd = x;
                }
            }
            "jumpThreshC" => {
                if let Some(x) = num() {
                    self.jump_thresh_c = x;
                }
            }
            "fvFloorC" => {
                if let Some(x) = num() {
                    self.fv_floor_c = x;
                }
            }
            "edgeThreshC" => {
                if let Some(x) = num() {
                    self.edge_thresh_c = x;
                }
            }
            "minSecsLeft" => {
                if let Some(x) = num() {
                    self.min_secs_left = x;
                }
            }
            "maxTradesPerWindow" => {
                if let Some(x) = num() {
                    self.max_trades_per_window = x as u32;
                }
            }
            "model" => self.model = FvModelSel::from_str(v),
            "takerFeeBps" => {
                if let Some(x) = num() {
                    self.taker_fee_bps = x;
                }
            }
            "maxBookAgeMs" => {
                if let Some(x) = num() {
                    self.max_book_age_ms = x as u64;
                }
            }
            "focusMarket" => self.focus_market = v.to_string(),
            "sideDown" => {
                if let Some(x) = b() {
                    self.side_down = x;
                }
            }
            "sigmaAuto" => {
                if let Some(x) = b() {
                    self.sigma_auto = x;
                }
            }
            "sigmaWImp" => {
                if let Some(x) = num() {
                    self.sigma_w_imp = x;
                }
            }
            "sigmaZGate" => {
                if let Some(x) = num() {
                    self.sigma_z_gate = x;
                }
            }
            "sigmaFloorK" => {
                if let Some(x) = num() {
                    self.sigma_floor_k = x;
                }
            }
            "sigmaAbsFloor" => {
                if let Some(x) = num() {
                    self.sigma_abs_floor = x;
                }
            }
            "hedgeOn" => {
                if let Some(x) = b() {
                    self.hedge_on = x;
                }
            }
            "hedgeRatio" => {
                if let Some(x) = num() {
                    self.hedge_ratio = x;
                }
            }
            "hedgeFeeBps" => {
                if let Some(x) = num() {
                    self.hedge_fee_bps = x;
                }
            }
            "hedgeMinBandUsd" => {
                if let Some(x) = num() {
                    self.hedge_min_band_usd = x;
                }
            }
            "hedgeWinddownS" => {
                if let Some(x) = num() {
                    self.hedge_winddown_s = x;
                }
            }
            "minNetEdgeC" => {
                if let Some(x) = num() {
                    self.min_net_edge_c = x;
                }
            }
            "exitBandC" => {
                if let Some(x) = num() {
                    self.exit_band_c = x;
                }
            }
            "minCaptureC" => {
                if let Some(x) = num() {
                    self.min_capture_c = x;
                }
            }
            _ => {}
        }
        self.clamp_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_ts_spec() {
        let s = Settings::default();
        assert_eq!(s.stake_usd, 25.0);
        assert_eq!(s.jump_thresh_c, 20.0);
        assert_eq!(s.fv_floor_c, 60.0);
        assert_eq!(s.edge_thresh_c, 10.0);
        assert_eq!(s.min_secs_left, 45.0);
        assert_eq!(s.max_trades_per_window, 1);
        assert_eq!(s.model, FvModelSel::Cdf);
        assert_eq!(s.sigma_w_imp, 0.65);
        assert_eq!(s.sigma_z_gate, 0.35);
        assert_eq!(s.hedge_ratio, 0.5);
        assert_eq!(s.min_net_edge_c, 1.5);
        assert_eq!(s.exit_band_c, 2.0);
        assert_eq!(s.min_capture_c, 5.0);
        assert!(s.side_down && s.sigma_auto && s.hedge_on && s.auto_trade);
        assert_eq!(s.markets.len(), 11);
        assert!(s.enabled("eth-5m"));
    }

    #[test]
    fn patch_clamps_bad_values() {
        let mut s = Settings::default();
        s.patch("stakeUsd", "999999");
        assert_eq!(s.stake_usd, 5_000.0);
        s.patch("jumpThreshC", "0.1");
        assert_eq!(s.jump_thresh_c, 1.0);
        s.patch("hedgeRatio", "7");
        assert_eq!(s.hedge_ratio, 1.0);
        s.patch("model", "linear");
        assert_eq!(s.model, FvModelSel::Linear);
        // NaN never enters the hot path
        s.patch("stakeUsd", "NaN");
        assert_eq!(s.stake_usd, 5_000.0);
        // unknown key ignored
        s.patch("garbage", "1");
        assert_eq!(s.stake_usd, 5_000.0);
    }

    #[test]
    fn focus_market_validated() {
        let mut s = Settings::default();
        s.patch("focusMarket", "not-a-market");
        assert_eq!(s.focus_market, "btc-5m");
        s.patch("focusMarket", "doge-5m");
        assert_eq!(s.focus_market, "doge-5m");
    }
}
