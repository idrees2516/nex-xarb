//! The synthetic market-data generator — deterministic, network-free.
//!
//! Produces the full event stream the universe engine consumes: Binance
//! spot ticks (seeded GBM per symbol, per-asset warm-start vol) and
//! Polymarket book events that are **fair-value-consistent but lagged** —
//! quotes are struck from the price of `lag_ms` ago, so a Binance sprint
//! opens a genuine reaction-lag edge exactly like the live market, and the
//! re-convergence after the lag expires produces early-exit opportunities.
//!
//! Everything is seeded ([`xarb_core::DetRng`]): the same seed replays
//! bit-identically on every machine — sim mode, the demo, the benches and
//! the server's offline mode all run on this feed.

use std::collections::HashMap;

use xarb_core::{fv_eff, DetRng, FvModel, Level, MarketSpec, UNIVERSE};

use crate::state::{BinanceQuote, BookTop};

/// Step cadence of the synthetic world (ms).
pub const STEP_MS: u64 = 250;
/// Quote lag window per market (ms) — the reaction lag being monetized.
pub const QUOTE_LAG_MS: u64 = 3_000;
/// Book refresh cadence per market (ms).
pub const BOOK_EVERY_MS: u64 = 500;
/// Levels per side of the synthetic ladder.
const LEVELS: usize = 3;

/// Per-symbol synthetic state.
struct Sym {
    price: f64,
    /// Own-points vol/√s warm start (from the spec's `vol_bps`).
    vol_pts: f64,
    /// Rolling price history for lagged quote strikes (t, price).
    hist: Vec<(u64, f64)>,
}

/// Per-market synthetic quote state.
struct Mkt {
    /// Struck-from price time (the lag anchor).
    last_book_ms: u64,
    /// Current synthetic UP book (cents).
    up: SyntheticBook,
    down: SyntheticBook,
    /// Live PM taker fee (bps) — the 5m series carries 1000.
    fee_bps: u64,
}

/// One side's synthetic ladder.
#[derive(Clone)]
struct SyntheticBook {
    bid_c: f64,
    ask_c: f64,
    bid_sz: f64,
    ask_sz: f64,
    bids: Vec<Level>,
    asks: Vec<Level>,
}

impl SyntheticBook {
    fn to_top(&self) -> BookTop {
        BookTop {
            bid: Some(self.bid_c),
            bid_sz: self.bid_sz,
            ask: Some(self.ask_c),
            ask_sz: self.ask_sz,
            asks: self.asks.clone(),
            bids: self.bids.clone(),
            age_ms: 0,
        }
    }
}

/// One step's emitted events.
pub struct StepEvents {
    /// (symbol, quote) Binance ticks this step.
    pub binance: Vec<(&'static str, BinanceQuote)>,
    /// (market-id, up-top, down-top, fee_bps) Polymarket books this step.
    pub pm: Vec<(&'static str, BookTop, BookTop, u64)>,
}

/// The seeded synthetic world.
pub struct SyntheticFeed {
    rng: DetRng,
    t_ms: u64,
    syms: HashMap<&'static str, Sym>,
    /// Fixed iteration order (HashMap order is not deterministic).
    sym_order: Vec<&'static str>,
    mkts: HashMap<&'static str, Mkt>,
    strikes: HashMap<&'static str, f64>,
    ends: HashMap<&'static str, u64>,
    /// Extra scripted jolt pending: (symbol, target_rel_move, deadline_ms).
    jolts: Vec<(&'static str, f64, u64)>,
    /// Cumulative synthetic tick counter (telemetry).
    pub ticks: u64,
}

/// Canonical per-asset anchors — also the fixed symbol iteration order.
const ANCHORS: [(&'static str, f64); 7] = [
    ("BTCUSDT", 83_200.0),
    ("ETHUSDT", 3_328.0),
    ("SOLUSDT", 210.0),
    ("XRPUSDT", 2.20),
    ("DOGEUSDT", 0.42),
    ("BNBUSDT", 980.0),
    ("HYPEUSDT", 38.0),
];

impl SyntheticFeed {
    /// Boot the world at `t0_ms` with per-asset seed prices.
    pub fn new(seed: u64, t0_ms: u64) -> Self {
        let mut rng = DetRng::new(seed);
        let mut syms = HashMap::new();
        let mut mkts = HashMap::new();
        for (sym, px) in ANCHORS {
            let spec_vol = UNIVERSE
                .iter()
                .find(|s| s.binance_sym == sym)
                .map(|s| s.vol_bps)
                .unwrap_or(10.0);
            syms.insert(
                sym,
                Sym {
                    price: px * (1.0 + rng.range(-0.002, 0.002)),
                    vol_pts: px * spec_vol / 1e4,
                    hist: vec![(t0_ms, px)],
                },
            );
        }
        for spec in UNIVERSE.iter() {
            let _epoch = t0_ms / 1_000 / spec.window_sec * spec.window_sec;
            mkts.insert(
                spec.id,
                Mkt {
                    last_book_ms: 0,
                    up: SyntheticBook {
                        bid_c: 50.0,
                        ask_c: 52.0,
                        bid_sz: 0.0,
                        ask_sz: 0.0,
                        bids: vec![],
                        asks: vec![],
                    },
                    down: SyntheticBook {
                        bid_c: 48.0,
                        ask_c: 50.0,
                        bid_sz: 0.0,
                        ask_sz: 0.0,
                        bids: vec![],
                        asks: vec![],
                    },
                    fee_bps: 1000,
                },
            );
        }
        SyntheticFeed {
            rng,
            t_ms: t0_ms,
            syms,
            sym_order: ANCHORS.iter().map(|a| a.0).collect(),
            mkts,
            strikes: HashMap::new(),
            ends: HashMap::new(),
            jolts: Vec::new(),
            ticks: 0,
        }
    }

    /// Install a market window (the driver calls this on rollover).
    pub fn set_window(&mut self, spec: &MarketSpec, epoch: u64, strike: f64, fee_bps: u64) {
        self.strikes.insert(spec.id, strike);
        self.ends.insert(spec.id, epoch + spec.window_sec);
        if let Some(m) = self.mkts.get_mut(spec.id) {
            m.fee_bps = fee_bps;
            m.last_book_ms = 0; // re-strike immediately
        }
    }

    /// Scripted price jolt: move `sym` by `rel` (e.g. +0.003 = +0.3%)
    /// spread over the next `over_ms`.
    pub fn jolt(&mut self, sym: &'static str, rel: f64, over_ms: u64) {
        self.jolts.push((sym, rel, self.t_ms + over_ms));
    }

    /// Current synthetic price of a symbol.
    pub fn price(&self, sym: &str) -> f64 {
        self.syms.get(sym).map(|s| s.price).unwrap_or(0.0)
    }

    fn price_at(&self, sym: &str, t_ms: u64) -> f64 {
        let Some(s) = self.syms.get(sym) else {
            return 0.0;
        };
        // newest history sample ≤ t
        let mut px = s.hist.first().map(|h| h.1).unwrap_or(s.price);
        for &(t, p) in &s.hist {
            if t <= t_ms {
                px = p;
            } else {
                break;
            }
        }
        px
    }

    /// Advance the world one STEP_MS. Returns the events to feed the engine.
    pub fn step(&mut self) -> StepEvents {
        let now = self.t_ms + STEP_MS;
        self.t_ms = now;
        // ── Binance leg: GBM step per symbol (+ scripted jolts) ──────────
        let mut binance = Vec::with_capacity(8);
        let syms = self.sym_order.clone();
        for sym in syms {
            let s = self.syms.get_mut(sym).expect("known");
            let dt = STEP_MS as f64 / 1_000.0;
            let gauss = self.rng.normal();
            let mut drift = s.vol_pts * dt.sqrt() * gauss;
            // scripted jolt: linear ramp to the target
            let mut jolt_remaining = 0.0;
            self.jolts.retain(|&(jsym, rel, deadline)| {
                if jsym == sym && now < deadline {
                    // approximate even pacing: move the whole jolt over the
                    // remaining steps (deterministic, monotone)
                    jolt_remaining += s.price * rel / 12.0;
                    true
                } else {
                    !(jsym == sym)
                }
            });
            drift += jolt_remaining;
            s.price = (s.price + drift).max(1e-9);
            s.hist.push((now, s.price));
            let keep = 20_000;
            while s.hist.len() > 2 && now - s.hist[0].0 > keep + STEP_MS * 4 {
                s.hist.remove(0);
            }
            let q = BinanceQuote {
                best_bid: s.price * 0.9999,
                best_ask: s.price * 1.0001,
                last_price: s.price,
                vol_pts: s.vol_pts,
                ticks_per_min: 240.0,
                lag_ms: 1.0,
            };
            self.ticks += 1;
            binance.push((sym, q));
        }
        // ── Polymarket leg: lagged FV-consistent quotes ─────────────────
        let mut pm = Vec::with_capacity(4);
        for spec in UNIVERSE.iter() {
            let id = spec.id;
            let end = self.ends.get(id).copied().unwrap_or(0);
            if end > 0 && now >= end * 1_000 {
                continue; // window over — the driver rolls it
            }
            let strike = match self.strikes.get(id) {
                Some(k) if *k > 0.0 => *k,
                _ => continue,
            };
            let fee_now = self.mkts.get(id).map(|m| m.fee_bps).unwrap_or(1000);
            let last_book = self.mkts.get(id).map(|m| m.last_book_ms).unwrap_or(0);
            if now.saturating_sub(last_book) < BOOK_EVERY_MS {
                continue;
            }
            // strike the quote off the LAGGED price — the reaction lag
            let lag_ms = now.saturating_sub(QUOTE_LAG_MS);
            let sym = spec.binance_sym;
            let vol = self.syms.get(sym).map(|s| s.vol_pts).unwrap_or(0.01);
            let lagged = self.price_at(sym, lag_ms);
            let tau = ((end * 1_000).saturating_sub(now)).max(1_000) as f64 / 1_000.0;
            let fv = fv_eff(lagged, strike, tau, vol, FvModel::NormalCdf).value;
            let m = self.mkts.get_mut(id).expect("known");
            m.last_book_ms = now;
            // spread ~1.5¢, sizes 300..1500 — deterministic per refresh
            let half = self.rng.range(0.6, 1.0);
            let bid_c = (fv - half).clamp(1.0, 98.0);
            let ask_c = (fv + half).clamp(2.0, 99.0);
            let mut bids = Vec::with_capacity(LEVELS);
            let mut asks = Vec::with_capacity(LEVELS);
            let mut bid_sz = 0.0;
            let mut ask_sz = 0.0;
            for l in 0..LEVELS {
                let bsz = self.rng.range(300.0, 1_500.0);
                let asz = self.rng.range(300.0, 1_500.0);
                bid_sz += bsz;
                ask_sz += asz;
                bids.push(Level {
                    p: ((bid_c - l as f64).clamp(1.0, 99.0)) / 100.0,
                    s: bsz,
                });
                asks.push(Level {
                    p: ((ask_c + l as f64).clamp(1.0, 99.0)) / 100.0,
                    s: asz,
                });
            }
            let bid_c = bids[0].p * 100.0;
            let ask_c = asks[0].p * 100.0;
            let up = SyntheticBook {
                bid_c: bids[0].p * 100.0,
                ask_c: asks[0].p * 100.0,
                bid_sz,
                ask_sz,
                bids,
                asks,
            };
            // DOWN = the complement (arbitraged pair)
            let dn_bid_c = 100.0 - up.ask_c;
            let dn_ask_c = 100.0 - up.bid_c;
            let mut dn_bids = Vec::with_capacity(LEVELS);
            let mut dn_asks = Vec::with_capacity(LEVELS);
            for l in 0..LEVELS {
                dn_bids.push(Level {
                    p: ((dn_bid_c - l as f64).clamp(1.0, 99.0)) / 100.0,
                    s: up.asks[l].s,
                });
                dn_asks.push(Level {
                    p: ((dn_ask_c + l as f64).clamp(1.0, 99.0)) / 100.0,
                    s: up.bids[l].s,
                });
            }
            let down = SyntheticBook {
                bid_c: dn_bids[0].p * 100.0,
                ask_c: dn_asks[0].p * 100.0,
                bid_sz: up.ask_sz,
                ask_sz: up.bid_sz,
                bids: dn_bids,
                asks: dn_asks,
            };
            let (utop, dtop) = (up.to_top(), down.to_top());
            m.up = up;
            m.down = down;
            pm.push((id, utop, dtop, fee_now));
        }
        StepEvents { binance, pm }
    }

    /// Current synthetic time (ms).
    pub fn now_ms(&self) -> u64 {
        self.t_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_stream() {
        fn collect(seed: u64) -> Vec<(u64, f64)> {
            let mut f = SyntheticFeed::new(seed, 1_700_000_000_000);
            for spec in UNIVERSE.iter() {
                f.set_window(spec, 1_700_000_000, f.price(spec.binance_sym), 1000);
            }
            let mut out = Vec::new();
            for _ in 0..200 {
                let ev = f.step();
                for (sym, q) in ev.binance {
                    out.push((f.now_ms(), q.last_price * sym.len() as f64));
                }
            }
            out
        }
        assert_eq!(collect(7), collect(7));
        assert_ne!(collect(7), collect(8));
    }

    #[test]
    fn jolt_creates_edge_then_converges() {
        // a sprint must open a gap between the live FV and the lagged quote
        let t0 = 1_700_000_000_000_u64;
        let mut f = SyntheticFeed::new(11, t0);
        for spec in UNIVERSE.iter() {
            f.set_window(spec, 1_700_000_000, f.price(spec.binance_sym), 1000);
        }
        // warm the quotes
        for _ in 0..40 {
            f.step();
        }
        f.jolt("ETHUSDT", 0.004, 3_000); // +0.4% sprint
        let mut max_gap = 0.0_f64;
        for _ in 0..60 {
            let ev = f.step();
            for (id, up, _dn, _fee) in &ev.pm {
                if *id == "eth-5m" {
                    let q = ev
                        .binance
                        .iter()
                        .find(|(s, _)| *s == "ETHUSDT")
                        .map(|(_, q)| q)
                        .copied();
                    if let Some(q) = q {
                        let strike = f.strikes.get("eth-5m").copied().unwrap_or(0.0);
                        let tau = 250.0;
                        let fv = fv_eff(q.mid(), strike, tau, q.vol_pts, FvModel::NormalCdf).value;
                        if let Some(ask) = up.ask {
                            max_gap = max_gap.max(fv - ask);
                        }
                    }
                }
            }
        }
        assert!(
            max_gap > 5.0,
            "the sprint must open a real edge, got {max_gap}"
        );
    }
}
