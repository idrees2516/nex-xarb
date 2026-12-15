//! δ-hedging of the binary exposure on the market's own Binance symbol —
//! the multi-asset port of the v0.4 hedger (units are the market's asset,
//! not BTC: the cfg is rebuilt per market from its LOT_SIZE + USD knobs).
//!
//! Policy (all pure functions, time-injected):
//!   • **Target**: `target = −dir · shares · φ(d)/sd · ratio`
//!   • **Whalley–Wilmott band**: re-hedge only outside
//!     `max(min_qty, c_ww·(κ·S²·Γ_pos)^⅓)` (capped at 30% of target)
//!   • **Wind-down**: last `winddown_s` seconds, `|d| > 1.2` → risk-reduce
//!     only (never add fresh exposure into the expiry gamma)
//!   • **Force-flatten**: at `flatten_s` before close (reduce-only)
//!   • **Cost model**: `est_hedge_cost_c` — the per-share turnover estimate
//!     the net-edge gate subtracts (≈ 2.5 round trips of entry delta)

use xarb_core::{digital_delta_per_share, digital_gamma_per_share};

use crate::state::{SIDE_DOWN, SIDE_UP};

/// Hedge policy knobs (dashboard-tunable; rebuilt per market).
#[derive(Debug, Clone, PartialEq)]
pub struct HedgeCfg {
    /// Delta-hedging master switch.
    pub on: bool,
    /// Fraction of delta hedged (1.0 = fully neutral).
    pub ratio: f64,
    /// Binance taker fee in bps.
    pub fee_bps: f64,
    /// Whalley–Wilmott constant.
    pub c_ww: f64,
    /// Minimum band (market asset units).
    pub min_band: f64,
    /// Stop re-hedging this close to expiry when decided (|d| > 1.2).
    pub winddown_s: f64,
    /// Force-flatten the hedge this close to expiry.
    pub flatten_s: f64,
    /// Exchange minimum order quantity (asset units).
    pub min_qty: f64,
    /// Quantity step (asset units).
    pub qty_step: f64,
    /// Turnover multiplier of the cost model.
    pub cost_turnover_mult: f64,
    /// Hard cap on |target| (asset units) — blocks model-σ blow-ups near
    /// expiry from demanding absurd hedge notionals (stake × 600 USD).
    pub max_qty: f64,
}

impl Default for HedgeCfg {
    fn default() -> Self {
        HedgeCfg {
            on: true,
            ratio: 1.0,
            fee_bps: 4.5,
            c_ww: 20.0,
            min_band: 0.002,
            winddown_s: 20.0,
            flatten_s: 3.0,
            min_qty: 0.001,
            qty_step: 0.001,
            cost_turnover_mult: 2.5,
            max_qty: f64::INFINITY,
        }
    }
}

impl HedgeCfg {
    pub fn fee_frac(&self) -> f64 {
        self.fee_bps / 10_000.0
    }
}

/// Live hedge position (cash-flow accounting — exact by construction).
#[derive(Debug, Clone, Default)]
pub struct HedgePos {
    /// Trade (binary position) this hedge belongs to.
    pub trade_id: u64,
    /// Binary side held (SIDE_UP / SIDE_DOWN).
    pub side: u8,
    /// Binary shares held.
    pub shares: f64,
    /// Binary strike.
    pub strike: f64,
    /// Signed hedge quantity (asset units; negative = short).
    pub qty: f64,
    /// Average entry price (reporting/mark only; cash is exact).
    pub avg_px: f64,
    /// Cumulative hedge cash flow: fills add −qty·px.
    pub cash: f64,
    /// Cumulative hedge fees (USD).
    pub fees: f64,
    /// Number of hedge fills.
    pub fills: u64,
    /// Last computed target.
    pub target: f64,
    /// Last computed band.
    pub band: f64,
}

impl HedgePos {
    /// Mark-to-market hedge P&L at price `s`: `cash − fees + qty·s`.
    pub fn pnl_at(&self, s: f64) -> f64 {
        self.cash - self.fees + self.qty * s
    }

    pub fn is_flat(&self) -> bool {
        self.qty.abs() < 1e-9
    }
}

/// Apply a hedge fill (exact cash-flow accounting).
pub fn apply_fill(pos: &mut HedgePos, qty: f64, px: f64, fee_usd: f64) {
    if qty == 0.0 {
        return;
    }
    let new_qty = pos.qty + qty;
    if pos.avg_px > 0.0 && new_qty.abs() > 1e-9 && qty.signum() == pos.qty.signum() {
        let w = pos.qty.abs() / new_qty.abs();
        pos.avg_px = w * pos.avg_px + (1.0 - w) * px;
    } else {
        pos.avg_px = px;
    }
    pos.qty = round_step(new_qty.abs(), 0.000_000_1) * new_qty.signum();
    pos.cash += -qty * px;
    pos.fees += fee_usd;
    pos.fills += 1;
}

/// One hedge decision.
#[derive(Debug, Clone, PartialEq)]
pub struct HedgeAction {
    /// Signed order quantity (asset units), step-rounded.
    pub qty: f64,
    pub reason: &'static str,
}

/// Round to the exchange quantity step.
pub fn round_step(q: f64, step: f64) -> f64 {
    if step <= 0.0 {
        return q;
    }
    (q / step).round() * step
}

/// Pure hedge policy step.
pub fn hedge_step(
    pos: &HedgePos,
    s: f64,
    sigma_eff: f64,
    tau: f64,
    cfg: &HedgeCfg,
) -> Option<HedgeAction> {
    if !cfg.on || pos.shares <= 0.0 || pos.strike <= 0.0 || s <= 0.0 || tau <= 0.0 {
        return None;
    }
    // force-flatten: clean settlement
    if tau <= cfg.flatten_s {
        if pos.qty.abs() >= cfg.min_qty {
            let qty = round_step(-pos.qty, cfg.qty_step);
            if qty.abs() >= cfg.min_qty {
                return Some(HedgeAction {
                    qty,
                    reason: "force-flatten (expiry)",
                });
            }
        }
        return None;
    }

    // target hedge quantity (capped by the notional risk control)
    let dlt = digital_delta_per_share(s, pos.strike, tau, sigma_eff);
    let dir = if pos.side == SIDE_DOWN { -1.0 } else { 1.0 };
    let target = (-dir * pos.shares * dlt * cfg.ratio).clamp(-cfg.max_qty, cfg.max_qty);

    // wind-down: digital decided (|d| > 1.2) near expiry → risk-reduce only
    let sd = (sigma_eff * tau.max(1.0).sqrt()).max(5.0);
    let d = (s - pos.strike) / sd * dir;
    if tau <= cfg.winddown_s && d.abs() > 1.2 {
        let drift = pos.qty - target;
        if drift.abs() < cfg.min_band.max(pos.band) {
            return None;
        }
        let toward_flat = (target - pos.qty).abs() < pos.qty.abs();
        if !toward_flat {
            return None;
        }
    }

    // Whalley–Wilmott band, capped at 30% of the target
    let g = digital_gamma_per_share(s, pos.strike, tau, sigma_eff) * pos.shares;
    let ww = (cfg.fee_frac() * s * s * g).max(0.0).powf(1.0 / 3.0) * cfg.c_ww / s.max(1.0);
    let band = cfg
        .min_band
        .max(ww)
        .min((target.abs() * 0.30).max(cfg.min_band));

    let err = pos.qty - target;
    if err.abs() < band {
        return None;
    }
    let qty = round_step(-err, cfg.qty_step);
    if qty.abs() < cfg.min_qty {
        return None;
    }
    Some(HedgeAction {
        qty,
        reason: "re-hedge (band breach)",
    })
}

/// Predicted hedge cost in CENTS PER SHARE at entry — what the net-edge
/// gate subtracts.
pub fn est_hedge_cost_c(s: f64, k: f64, tau: f64, sigma_eff: f64, cfg: &HedgeCfg) -> f64 {
    if !cfg.on || cfg.ratio <= 0.0 {
        return 0.0;
    }
    let dlt = digital_delta_per_share(s, k, tau, sigma_eff);
    let notional_per_share = dlt * cfg.ratio * s;
    let cost_usd = cfg.cost_turnover_mult * notional_per_share * cfg.fee_frac();
    cost_usd * 100.0
}

/// Polymarket taker fee estimate in CENTS PER SHARE at price `p` (dollars)
/// with `bps`: `bps/10⁴ · min(p, 1−p) · 100` — the conservative
/// fee-on-proceeds shape the v0.5 TS engine gates on (≥ the documented
/// p·(1−p) shape at every price).
pub fn pm_fee_c_per_share(p: f64, bps: f64) -> f64 {
    if p <= 0.0 || p >= 1.0 {
        return 0.0;
    }
    (bps / 10_000.0) * p.min(1.0 - p) * 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos_up(shares: f64, qty: f64) -> HedgePos {
        HedgePos {
            trade_id: 1,
            side: SIDE_UP,
            shares,
            strike: 83_200.0,
            qty,
            ..HedgePos::default()
        }
    }

    #[test]
    fn target_sign_long_up_shorts() {
        let p = pos_up(100.0, 0.0);
        let a = hedge_step(&p, 83_300.0, 15.5, 120.0, &HedgeCfg::default());
        assert!(a.is_some());
        assert!(a.unwrap().qty < 0.0, "long UP must short the asset");
        let mut p_dn = pos_up(100.0, 0.0);
        p_dn.side = SIDE_DOWN;
        let a = hedge_step(&p_dn, 83_100.0, 15.5, 120.0, &HedgeCfg::default());
        assert!(a.is_some());
        assert!(a.unwrap().qty > 0.0, "long DOWN must buy the asset");
    }

    #[test]
    fn band_suppresses_small_drift() {
        let cfg = HedgeCfg::default();
        let p = pos_up(100.0, -0.196);
        assert!(hedge_step(&p, 83_302.0, 15.5, 119.0, &cfg).is_none());
        let a = hedge_step(&p, 84_100.0, 15.5, 60.0, &cfg);
        assert!(a.is_some());
    }

    #[test]
    fn force_flatten_before_expiry() {
        let cfg = HedgeCfg::default();
        let p = pos_up(100.0, -0.190);
        assert_eq!(
            hedge_step(&p, 83_500.0, 15.5, 2.0, &cfg).unwrap().reason,
            "force-flatten (expiry)"
        );
        let p = pos_up(100.0, 0.0);
        assert!(hedge_step(&p, 83_500.0, 15.5, 2.0, &cfg).is_none());
    }

    #[test]
    fn winddown_blocks_fresh_exposure_when_decided() {
        let cfg = HedgeCfg::default();
        let p = pos_up(100.0, 0.0);
        assert!(hedge_step(&p, 83_700.0, 15.5, 15.0, &cfg).is_none());
        let p = pos_up(100.0, -0.250);
        let a = hedge_step(&p, 83_700.0, 15.5, 15.0, &cfg);
        assert!(a.is_some());
        assert!(a.unwrap().qty > 0.0, "must buy back toward flat");
    }

    #[test]
    fn max_qty_cap_blocks_model_blowups() {
        // σ blow-up near expiry: uncapped target would demand a huge short;
        // the cap clamps it and the band then suppresses nothing — but the
        // ORDER itself is capped by construction (target is clamped).
        let mut cfg = HedgeCfg::default();
        cfg.max_qty = 0.05;
        let p = pos_up(10_000.0, 0.0);
        let a = hedge_step(&p, 83_210.0, 900.0, 30.0, &cfg).expect("action");
        assert!(a.qty >= -0.05 - 1e-9, "capped qty {}", a.qty);
    }

    #[test]
    fn cash_flow_accounting_is_exact() {
        let mut p = pos_up(100.0, 0.0);
        apply_fill(&mut p, -0.190, 83_300.0, 0.709);
        assert_eq!(p.qty, -0.190);
        assert!((p.cash - 0.190 * 83_300.0).abs() < 1e-9);
        assert!((p.pnl_at(83_200.0) - (19.0 - 0.709)).abs() < 1e-6);
        apply_fill(&mut p, 0.190, 83_200.0, 0.709);
        assert!(p.is_flat());
        assert!((p.cash - 19.0).abs() < 1e-9);
    }

    #[test]
    fn pm_fee_shape_conservative_vs_documented() {
        // v0.5 gate: 1000 bps, min(p,1−p) shape
        assert!((pm_fee_c_per_share(0.56, 1000.0) - 4.4).abs() < 1e-9);
        assert!((pm_fee_c_per_share(0.30, 1000.0) - 3.0).abs() < 1e-9);
        assert_eq!(pm_fee_c_per_share(0.5, 1000.0), 5.0);
        // always ≥ the documented p(1−p) shape
        for i in 1..100 {
            let p = i as f64 / 100.0;
            assert!(pm_fee_c_per_share(p, 1000.0) >= p * (1.0 - p) * 0.1 * 100.0 - 1e-9);
        }
    }
}
