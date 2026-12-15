//! The XARB universe engine — the faithful Rust port of the v0.5 TS engine
//! (`mini-services/xarb-engine/src/engine.ts`), generalized over the
//! execution venue.
//!
//! Binance spot → fair value → 4-condition AND (jump · floor · gap ·
//! net-edge) on BOTH sides of EVERY enabled market, on every tick → taker
//! fill **on the venue** (the reverse-engineered NEX engine in sim/replay,
//! the production CLOB in live) → δ-hedge on the market's own Binance
//! symbol → early-exit value capture → settle at window close → redeem.
//!
//! Determinism: every entry point takes `now_ms`; no wall clock, no RNG,
//! no HashMap-iteration-order dependence (markets iterate in universe
//! order). The same event stream produces bit-identical trades, signals
//! and capture accounting.

use std::collections::HashMap;

use xarb_core::{
    fv_eff, scale_sigma_pts, sigma_pts_to_bps, spec_by_id, FvRing, MarketSpec, Ring, SigmaCalib,
    SigmaCfg, UNIVERSE,
};
use xarb_venue::{ExecutionVenue, OutcomeToken, SettlementVenue};

use crate::hedger::{
    apply_fill, est_hedge_cost_c, hedge_step, pm_fee_c_per_share, HedgeCfg, HedgePos,
};
use crate::settings::Settings;
use crate::state::{
    BinanceQuote, BookTop, CaptureCounters, ChartPoint, HedgeEvent, MarketStatusView, SideTrig,
    SignalAction, SignalLog, Snapshot, StatsBlock, Trade, TradeStatus, WindowInfo, SIDE_DOWN,
    SIDE_UP,
};

const FV_KEEP_MS: u64 = 20_000;
const CHART_PUSH_MS: u64 = 250;
const CHART_CAP: usize = 1_440;
const SIGNAL_COOLDOWN_MS: u64 = 5_000;
const SKIP_LOG_MS: u64 = 8_000;
const WATCH_LOG_MS: u64 = 10_000;
/// Built-in σ hard cap (BTC-anchored pts/√s) — scaled per asset.
const SIGMA_CAP_PTS: f64 = 90.0;
/// Legacy-mode σ floor (BTC-anchored pts/√s) — scaled per asset.
const SIGMA_LEGACY_PTS: f64 = 15.5;
const SIGNALS_CAP: usize = 120;
const TRADES_CAP: usize = 200;
const HEDGE_EVENTS_CAP: usize = 200;

/// Net-edge decomposition (the profit-gate preview), per side.
#[derive(Debug, Clone, Copy, Default)]
struct NetState {
    fee_c: Option<f64>,
    hedge_cost_c: f64,
    net_c: Option<f64>,
    dn_fee_c: Option<f64>,
    dn_net_c: Option<f64>,
}

/// Per-market runtime state (TS `Mkt`).
struct Mkt {
    spec: &'static MarketSpec,
    cal: SigmaCalib,
    last_cal_ver: u64,
    sigma_eff_now: f64,
    price_ref: f64,
    win: Option<WindowInfo>,
    fv_ring: FvRing,
    chart: Vec<ChartPoint>,
    last_chart_push: u64,
    last_fv: f64,
    trig: SideTrig,
    dn_trig: SideTrig,
    last_net: NetState,
    armed_prev: bool,
    episode_fired: bool,
    dn_armed_prev: bool,
    dn_episode_fired: bool,
    capture: CaptureCounters,
    hedge: Option<HedgePos>,
    last_signal_ts: u64,
    last_skip_log: HashMap<String, u64>,
    last_watch_log: u64,
    last_dn_watch_log: u64,
    last_price_5s: f64,
    last_price_5s_at: u64,
    /// Observed Polymarket books (both tokens).
    pm_up: BookTop,
    pm_dn: BookTop,
    /// Live PM taker fee (bps), when discovered.
    pm_fee_bps: Option<u64>,
    book_ver: u64,
}

impl Mkt {
    fn new(spec: &'static MarketSpec) -> Self {
        Mkt {
            spec,
            cal: SigmaCalib::new(SigmaCfg::default()),
            last_cal_ver: 0,
            sigma_eff_now: 0.0,
            price_ref: 0.0,
            win: None,
            fv_ring: FvRing::new(FV_KEEP_MS),
            chart: Vec::new(),
            last_chart_push: 0,
            last_fv: 50.0,
            trig: SideTrig::EMPTY,
            dn_trig: SideTrig::EMPTY,
            last_net: NetState::default(),
            armed_prev: false,
            episode_fired: false,
            dn_armed_prev: false,
            dn_episode_fired: false,
            capture: CaptureCounters::default(),
            hedge: None,
            last_signal_ts: 0,
            last_skip_log: HashMap::new(),
            last_watch_log: 0,
            last_dn_watch_log: 0,
            last_price_5s: 0.0,
            last_price_5s_at: 0,
            pm_up: BookTop::default(),
            pm_dn: BookTop::default(),
            pm_fee_bps: None,
            book_ver: 0,
        }
    }
}

/// The multi-asset universe engine over a generic venue.
pub struct Engine<V> {
    /// Live-tunable settings (clamped).
    pub settings: Settings,
    /// Running gate (stop freezes evaluation + firing).
    pub running: bool,
    venue: V,
    /// Market runtimes indexed by universe position.
    mkts: Vec<Option<Mkt>>,
    /// Binance symbol quote registry (hedge fills, settlement marks).
    quotes: HashMap<String, BinanceQuote>,
    signals: Vec<SignalLog>,
    trades: Vec<Trade>,
    hedge_events: Vec<HedgeEvent>,
    capture: CaptureCounters,
    early_exits: u64,
    net_edge_sum: f64,
    net_edge_n: u64,
    pnl_realized: f64,
    wins: u64,
    losses: u64,
    staked_usd: f64,
    edge_sum: f64,
    edge_n: u64,
    day_start: u64,
    triggers_today: u64,
    signal_seq: u64,
    trade_seq: u64,
    /// evaluate() latency telemetry (µs) — measurement only, never logic.
    pub decision_us: Ring,
}

impl<V> Engine<V>
where
    V: ExecutionVenue + SettlementVenue,
{
    /// Boot the engine over `venue` with the given settings.
    pub fn new(settings: Settings, venue: V) -> Self {
        let mut s = settings;
        s.clamp_all();
        let mkts = UNIVERSE.iter().map(|_| None).collect();
        Engine {
            settings: s,
            running: true,
            venue,
            mkts,
            quotes: HashMap::new(),
            signals: Vec::new(),
            trades: Vec::new(),
            hedge_events: Vec::new(),
            capture: CaptureCounters::default(),
            early_exits: 0,
            net_edge_sum: 0.0,
            net_edge_n: 0,
            pnl_realized: 0.0,
            wins: 0,
            losses: 0,
            staked_usd: 0.0,
            edge_sum: 0.0,
            edge_n: 0,
            day_start: 0,
            triggers_today: 0,
            signal_seq: 0,
            trade_seq: 0,
            decision_us: Ring::new(400),
        }
        .with_universe()
    }

    /// Create/remove market runtimes to match `settings.markets`. Markets
    /// with open trades keep running (settle + hedge) until flat.
    pub fn apply_universe(&mut self) {
        let mut to_remove: Vec<usize> = Vec::new();
        for (i, spec) in UNIVERSE.iter().enumerate() {
            let enabled = self.settings.enabled(spec.id);
            if enabled && self.mkts[i].is_none() {
                self.mkts[i] = Some(Mkt::new(spec));
            }
            if !enabled && self.mkts[i].is_some() {
                let open = self
                    .trades
                    .iter()
                    .any(|t| t.market == spec.id && t.status == TradeStatus::Open);
                let hedged = self.mkts[i]
                    .as_ref()
                    .map(|m| m.hedge.is_some())
                    .unwrap_or(false);
                if !open && !hedged {
                    to_remove.push(i);
                }
            }
        }
        for i in to_remove {
            self.mkts[i] = None;
        }
    }

    fn with_universe(mut self) -> Self {
        self.apply_universe();
        self
    }

    /// Read access to the venue.
    pub fn venue(&self) -> &V {
        &self.venue
    }

    /// Write access to the venue (drivers that mirror books).
    pub fn venue_mut(&mut self) -> &mut V {
        &mut self.venue
    }

    /// Latest quote of a Binance symbol.
    pub fn quote(&self, sym: &str) -> Option<BinanceQuote> {
        self.quotes.get(sym).copied()
    }

    fn idx(&self, id: &str) -> Option<usize> {
        UNIVERSE.iter().position(|s| s.id == id)
    }

    fn mkt(&self, id: &str) -> Option<&Mkt> {
        self.idx(id).and_then(|i| self.mkts[i].as_ref())
    }

    fn mkt_mut(&mut self, id: &str) -> Option<&mut Mkt> {
        let idx = self.idx(id)?;
        self.mkts[idx].as_mut()
    }

    /// Install (or replace) the rolling window of a market — the discovery
    /// driver (synthetic, replay, or live gamma) calls this on rollover.
    pub fn set_window(&mut self, market_id: &str, win: WindowInfo) {
        self.apply_universe();
        if let Some(m) = self.mkt_mut(market_id) {
            m.fv_ring = FvRing::new(FV_KEEP_MS);
            m.win = Some(win);
        }
    }

    /// Does this market need a window installed? (enabled && none, or the
    /// previous window rolled past its end). The discovery driver polls
    /// this on every tick.
    pub fn needs_window(&self, market_id: &str, now_ms: u64) -> bool {
        if !self.settings.enabled(market_id) {
            return false;
        }
        match self.mkt(market_id) {
            None => true,
            Some(m) => match &m.win {
                None => true,
                Some(w) => now_ms >= w.end_epoch * 1_000 + 200,
            },
        }
    }

    /// Binance symbol set required = enabled markets ∪ markets with open
    /// trades (the live feed subscribes exactly to this).
    pub fn required_symbols(&self) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = Vec::new();
        for spec in UNIVERSE.iter() {
            if self.settings.enabled(spec.id) && !out.contains(&spec.binance_sym) {
                out.push(spec.binance_sym);
            }
        }
        for t in &self.trades {
            if t.status == TradeStatus::Open {
                if let Some(spec) = spec_by_id(&t.market) {
                    if !out.contains(&spec.binance_sym) {
                        out.push(spec.binance_sym);
                    }
                }
            }
        }
        out
    }

    // ── event ingestion ─────────────────────────────────────────────────

    /// One Binance tick (book or trade print) on `sym` — evaluates every
    /// enabled market keyed to that symbol (event-driven hot path).
    pub fn on_binance_tick(&mut self, sym: &str, quote: BinanceQuote, now_ms: u64) {
        self.quotes.insert(sym.to_string(), quote);
        if !self.running {
            return;
        }
        let t0 = std::time::Instant::now();
        for i in 0..UNIVERSE.len() {
            if UNIVERSE[i].binance_sym != sym {
                continue;
            }
            let id = UNIVERSE[i].id;
            if self.settings.enabled(id) {
                self.evaluate(id, now_ms);
            }
        }
        let us = t0.elapsed().as_secs_f64() * 1e6;
        self.decision_us.push(us);
    }

    /// One Polymarket book event of a market (both tokens) — triggers an
    /// evaluation of that market.
    pub fn on_pm_book(
        &mut self,
        market_id: &str,
        up: BookTop,
        down: BookTop,
        fee_bps: Option<u64>,
        now_ms: u64,
    ) {
        if let Some(m) = self.mkt_mut(market_id) {
            m.pm_up = up;
            m.pm_dn = down;
            m.book_ver += 1;
            if let Some(bps) = fee_bps {
                m.pm_fee_bps = Some(bps);
            }
        }
        if !self.running {
            return;
        }
        if self.settings.enabled(market_id) {
            self.evaluate(market_id, now_ms);
        }
    }

    // ── evaluation (the hot path) ───────────────────────────────────────

    /// σ cfg in the market's own points (BTC-anchored settings scaled).
    fn sync_sigma_cfg(&mut self, id: &str) {
        let Some(price_ref) = self.mkt(id).map(|m| m.price_ref).filter(|p| *p > 0.0) else {
            return;
        };
        let s = &self.settings;
        let cfg = SigmaCfg {
            auto: s.sigma_auto,
            w_imp: s.sigma_w_imp,
            z_gate: s.sigma_z_gate,
            kappa: 0.30,
            floor_k: s.sigma_floor_k,
            abs_floor: scale_sigma_pts(s.sigma_abs_floor, price_ref),
            cap: scale_sigma_pts(SIGMA_CAP_PTS, price_ref),
            hist_cap: 240,
        };
        if let Some(m) = self.mkt_mut(id) {
            m.cal.set_cfg(cfg);
        }
    }

    /// Hedge policy config for a market (its own LOT_SIZE + USD→asset band).
    fn hedge_cfg(&self, m: &Mkt) -> HedgeCfg {
        let s = &self.settings;
        let q = self.quotes.get(m.spec.binance_sym).copied();
        let price = q
            .map(|q| {
                if q.best_ask > 0.0 {
                    q.best_ask
                } else if q.last_price > 0.0 {
                    q.last_price
                } else {
                    m.price_ref
                }
            })
            .filter(|p| *p > 0.0)
            .unwrap_or(if m.price_ref > 0.0 { m.price_ref } else { 1.0 });
        HedgeCfg {
            on: s.hedge_on,
            ratio: s.hedge_ratio,
            fee_bps: s.hedge_fee_bps,
            c_ww: 20.0,
            min_band: s.hedge_min_band_usd / price.max(1e-9),
            winddown_s: s.hedge_winddown_s,
            flatten_s: 3.0,
            min_qty: m.spec.min_qty,
            qty_step: m.spec.qty_step,
            cost_turnover_mult: 2.5,
            // hard notional cap: stake × 600 (risk control)
            max_qty: (s.stake_usd * 600.0 / price.max(1e-9)).max(m.spec.min_qty * 2.0),
        }
    }

    fn evaluate(&mut self, id: &str, now_ms: u64) {
        let Some(spec) = spec_by_id(id) else { return };
        let (strike, end_epoch) = {
            let Some(m) = self.mkt(id) else { return };
            let Some(w) = &m.win else { return };
            let Some(k) = w.strike else { return };
            if k <= 0.0 {
                return;
            }
            (k, w.end_epoch)
        };
        let t_sec = (end_epoch * 1_000).saturating_sub(now_ms) as f64 / 1_000.0;
        if t_sec <= 0.0 {
            return;
        }
        let Some(q) = self.quotes.get(spec.binance_sym).copied() else {
            return;
        };
        let price = q.mid();
        if price <= 0.0 {
            return;
        }
        // price-ref warm-up / drift resync (10%)
        {
            let (first, needs_resync, accepted0) = {
                let Some(m) = self.mkt(id) else { return };
                (
                    m.price_ref <= 0.0,
                    (price / m.price_ref - 1.0).abs() > 0.1,
                    m.cal.accepted,
                )
            };
            if first || needs_resync {
                if let Some(m) = self.mkt_mut(id) {
                    m.price_ref = price;
                }
                self.sync_sigma_cfg(id);
                if first && accepted0 == 0 {
                    if let Some(m) = self.mkt_mut(id) {
                        m.cal
                            .set_imp_for_test(scale_sigma_pts(SIGMA_LEGACY_PTS, price));
                    }
                }
            }
        }

        // σ calibration (realized every tick; implied on fresh book prints)
        {
            let book_ver = self.mkt(id).map(|m| m.book_ver).unwrap_or(0);
            let last_ver = self.mkt(id).map(|m| m.last_cal_ver).unwrap_or(0);
            if book_ver != last_ver {
                let (mid_up, mid_dn, fresh) = {
                    let Some(m) = self.mkt(id) else { return };
                    let age = m.pm_up.age_ms.min(m.pm_dn.age_ms);
                    (
                        m.pm_up.mid(),
                        m.pm_dn.mid(),
                        age < self.settings.max_book_age_ms,
                    )
                };
                if let Some(m) = self.mkt_mut(id) {
                    m.last_cal_ver = book_ver;
                    m.cal
                        .observe_pm(mid_up, mid_dn, price, strike, t_sec, now_ms, fresh);
                }
            }
            if let Some(m) = self.mkt_mut(id) {
                m.cal.observe_real(q.vol_pts);
            }
        }
        // σ_eff in force
        let sigma_eff_now = if self.settings.sigma_auto {
            self.mkt_mut(id)
                .map(|m| m.cal.effective(now_ms))
                .unwrap_or(0.0)
        } else {
            let legacy = scale_sigma_pts(SIGMA_LEGACY_PTS, price);
            let cap = scale_sigma_pts(SIGMA_CAP_PTS, price);
            q.vol_pts.max(legacy).min(cap)
        };
        if let Some(m) = self.mkt_mut(id) {
            m.sigma_eff_now = sigma_eff_now;
        }

        // fair value (UP; DOWN is the mirror)
        let fv = fv_eff(
            price,
            strike,
            t_sec,
            sigma_eff_now,
            self.settings.model.into(),
        )
        .value;
        if let Some(m) = self.mkt_mut(id) {
            m.last_fv = fv;
            m.fv_ring.push(now_ms, fv);
        }
        let fv_dn = 100.0 - fv;
        let jump = self
            .mkt(id)
            .map(|m| m.fv_ring.jump5s(now_ms))
            .unwrap_or(0.0);
        let jump_dn = -jump;

        // net-edge decomposition — per side
        let (ask_c, ask_dn_c, ask_sz, ask_dn_sz, fresh_up, fresh_dn) = {
            let Some(m) = self.mkt(id) else { return };
            (
                m.pm_up.ask,
                m.pm_dn.ask,
                m.pm_up.ask_sz,
                m.pm_dn.ask_sz,
                m.pm_up.age_ms < self.settings.max_book_age_ms,
                m.pm_dn.age_ms < self.settings.max_book_age_ms,
            )
        };
        let gap_c = ask_c.map(|a| fv - a);
        let gap_dn_c = ask_dn_c.map(|a| fv_dn - a);
        let pm_fee_bps = self
            .mkt(id)
            .and_then(|m| m.pm_fee_bps)
            .map(|b| b as f64)
            .unwrap_or(self.settings.taker_fee_bps);
        let fee_c = ask_c.map(|a| pm_fee_c_per_share((a / 100.0).clamp(0.01, 0.99), pm_fee_bps));
        let fee_dn_c =
            ask_dn_c.map(|a| pm_fee_c_per_share((a / 100.0).clamp(0.01, 0.99), pm_fee_bps));
        let hedge_cfg = {
            let Some(m) = self.mkt(id) else { return };
            self.hedge_cfg(m)
        };
        let hedge_cost_c = est_hedge_cost_c(price, strike, t_sec, sigma_eff_now, &hedge_cfg);
        let net_c = match (gap_c, fee_c) {
            (Some(g), Some(f)) => Some(g - f - hedge_cost_c),
            _ => None,
        };
        let net_dn_c = match (gap_dn_c, fee_dn_c) {
            (Some(g), Some(f)) => Some(g - f - hedge_cost_c),
            _ => None,
        };
        if let Some(m) = self.mkt_mut(id) {
            m.last_net = NetState {
                fee_c,
                hedge_cost_c,
                net_c,
                dn_fee_c: fee_dn_c,
                dn_net_c: net_dn_c,
            };
        }

        // ── trigger sets — UP and DOWN evaluated on EVERY tick ──────────
        let trig = {
            let t = SideTrig {
                jump: jump >= self.settings.jump_thresh_c,
                above60: fv > self.settings.fv_floor_c,
                gap: gap_c
                    .map(|g| fresh_up && g >= self.settings.edge_thresh_c)
                    .unwrap_or(false),
                all: false,
                net: net_c
                    .map(|n| n >= self.settings.min_net_edge_c)
                    .unwrap_or(false),
            };
            SideTrig {
                all: t.jump && t.above60 && t.gap,
                ..t
            }
        };
        let dn_trig = {
            let t = SideTrig {
                jump: jump_dn >= self.settings.jump_thresh_c,
                above60: fv_dn > self.settings.fv_floor_c,
                gap: gap_dn_c
                    .map(|g| fresh_dn && g >= self.settings.edge_thresh_c)
                    .unwrap_or(false),
                all: false,
                net: net_dn_c
                    .map(|n| n >= self.settings.min_net_edge_c)
                    .unwrap_or(false),
            };
            SideTrig {
                all: t.jump && t.above60 && t.gap,
                ..t
            }
        };

        // ── capture accounting (zero-miss proof) ────────────────────────
        self.track_capture(id, trig.all, gap_c, true);
        if self.settings.side_down {
            self.track_capture(id, dn_trig.all, gap_dn_c, false);
        }
        if let Some(m) = self.mkt_mut(id) {
            m.trig = trig;
            m.dn_trig = dn_trig;
        }

        // ── fire (UP always; DOWN when side capture is on) ──────────────
        if trig.all {
            self.try_fire(
                id,
                SIDE_UP,
                fv,
                jump,
                ask_c.unwrap_or(0.0),
                gap_c.unwrap_or(0.0),
                t_sec,
                ask_sz,
                net_c,
                fee_c,
                hedge_cost_c,
                now_ms,
            );
        } else {
            self.log_watch_or_skip(
                id,
                SIDE_UP,
                fv,
                jump,
                gap_c,
                trig.jump,
                trig.above60,
                t_sec,
                now_ms,
            );
        }
        if dn_trig.all && self.settings.side_down {
            self.try_fire(
                id,
                SIDE_DOWN,
                fv_dn,
                jump_dn,
                ask_dn_c.unwrap_or(0.0),
                gap_dn_c.unwrap_or(0.0),
                t_sec,
                ask_dn_sz,
                net_dn_c,
                fee_dn_c,
                hedge_cost_c,
                now_ms,
            );
        } else if self.settings.side_down {
            self.log_watch_or_skip(
                id,
                SIDE_DOWN,
                fv_dn,
                jump_dn,
                gap_dn_c,
                dn_trig.jump,
                dn_trig.above60,
                t_sec,
                now_ms,
            );
        }
    }

    fn track_capture(&mut self, id: &str, all: bool, gap_c: Option<f64>, up_side: bool) {
        let (new_opp, new_miss, edge_add) = {
            let Some(m) = self.mkt_mut(id) else { return };
            let was_armed = if up_side {
                m.armed_prev
            } else {
                m.dn_armed_prev
            };
            if all && !was_armed {
                if up_side {
                    m.armed_prev = true;
                    m.episode_fired = false;
                } else {
                    m.dn_armed_prev = true;
                    m.dn_episode_fired = false;
                }
                m.capture.opportunities += 1;
                let edge = gap_c.unwrap_or(0.0);
                m.capture.edge_seen_c += edge;
                (1u64, 0u64, edge)
            } else if !all && was_armed {
                let fired = if up_side {
                    m.episode_fired
                } else {
                    m.dn_episode_fired
                };
                if up_side {
                    m.armed_prev = false;
                } else {
                    m.dn_armed_prev = false;
                }
                if !fired {
                    m.capture.missed += 1;
                    (0u64, 1u64, 0.0)
                } else {
                    (0u64, 0u64, 0.0)
                }
            } else {
                (0u64, 0u64, 0.0)
            }
        };
        self.capture.opportunities += new_opp;
        self.capture.missed += new_miss;
        self.capture.edge_seen_c += edge_add;
    }

    /// Fire a taker buy on one side of a market (all guards re-checked).
    #[allow(clippy::too_many_arguments)]
    fn try_fire(
        &mut self,
        id: &str,
        side: u8,
        fv: f64,
        jump: f64,
        ask_c: f64,
        gap_c: f64,
        t_sec: f64,
        _ask_size: f64,
        net_edge_c: Option<f64>,
        fee_c: Option<f64>,
        hedge_cost_c: f64,
        now_ms: u64,
    ) {
        let s = self.settings.clone();
        let (spec, start_epoch, end_epoch, strike, tokens_loaded) = {
            let Some(m) = self.mkt(id) else { return };
            let Some(w) = &m.win else { return };
            (
                m.spec,
                w.start_epoch,
                w.end_epoch,
                w.strike.unwrap_or(0.0),
                w.tokens_loaded,
            )
        };
        if !s.auto_trade {
            self.log_skip(
                id,
                side,
                "auto-trade off",
                fv,
                jump,
                Some(gap_c),
                t_sec,
                now_ms,
            );
            return;
        }
        if t_sec < s.min_secs_left {
            self.log_skip(
                id,
                side,
                "too close to close",
                fv,
                jump,
                Some(gap_c),
                t_sec,
                now_ms,
            );
            return;
        }
        let last_signal_ts = self.mkt(id).map(|m| m.last_signal_ts).unwrap_or(0);
        if now_ms.saturating_sub(last_signal_ts) < SIGNAL_COOLDOWN_MS {
            return;
        }
        let window_trades: Vec<bool> = self
            .trades
            .iter()
            .filter(|t| t.market == id && t.window_end == end_epoch)
            .map(|t| t.status == TradeStatus::Open)
            .collect();
        if window_trades.len() as u32 >= s.max_trades_per_window {
            self.log_skip(
                id,
                side,
                "max trades for window",
                fv,
                jump,
                Some(gap_c),
                t_sec,
                now_ms,
            );
            return;
        }
        if window_trades.iter().any(|open| *open) {
            self.log_skip(
                id,
                side,
                "position already open",
                fv,
                jump,
                Some(gap_c),
                t_sec,
                now_ms,
            );
            return;
        }
        if !tokens_loaded {
            self.log_skip(
                id,
                side,
                "window book not loaded",
                fv,
                jump,
                Some(gap_c),
                t_sec,
                now_ms,
            );
            return;
        }
        // dead-quote guard: sub-3¢ asks near expiry are stale ghost liquidity
        if ask_c < 3.0 {
            self.log_skip(
                id,
                side,
                "dead quote (< 3¢)",
                fv,
                jump,
                Some(gap_c),
                t_sec,
                now_ms,
            );
            return;
        }
        // net-edge profitability gate
        if net_edge_c.map(|n| n < s.min_net_edge_c).unwrap_or(true) {
            self.log_skip(
                id,
                side,
                "net edge below floor (fee + hedge)",
                fv,
                jump,
                Some(gap_c),
                t_sec,
                now_ms,
            );
            return;
        }
        // walk the observed ask ladder of THIS side to size the order
        let ladder = {
            let Some(m) = self.mkt(id) else { return };
            if side == SIDE_UP {
                m.pm_up.asks.clone()
            } else {
                m.pm_dn.asks.clone()
            }
        };
        if ladder.is_empty() {
            self.log_skip(
                id,
                side,
                "no asks on book",
                fv,
                jump,
                Some(gap_c),
                t_sec,
                now_ms,
            );
            return;
        }
        let stake = s.stake_usd;
        let depth_usd: f64 = ladder.iter().map(|l| l.p * l.s).sum();
        if depth_usd < stake * 0.4 {
            self.log_skip(id, side, "thin book", fv, jump, Some(gap_c), t_sec, now_ms);
            return;
        }
        let mut cost = 0.0_f64;
        let mut shares = 0.0_f64;
        let mut worst_p = 0.0_f64;
        for lvl in &ladder {
            if cost >= stake {
                break;
            }
            let lvl_usd = lvl.p * lvl.s;
            let take_usd = (stake - cost).min(lvl_usd);
            shares += take_usd / lvl.p;
            cost += take_usd;
            worst_p = worst_p.max(lvl.p);
        }
        let shares_u = shares.floor() as u64;
        if shares_u < 5 {
            self.log_skip(id, side, "empty fill", fv, jump, Some(gap_c), t_sec, now_ms);
            return;
        }
        // execute on the venue — the REAL matching engine (FAK at the walk limit)
        let token = if side == SIDE_UP {
            OutcomeToken::Up
        } else {
            OutcomeToken::Down
        };
        let limit_c = worst_p * 100.0 + 0.1; // one-tick walk slack
        let venue_fee_bps = self
            .mkt(id)
            .and_then(|m| m.pm_fee_bps)
            .unwrap_or(s.taker_fee_bps as u64);
        let fill = self
            .venue
            .buy_taker(id, start_epoch, token, shares_u, limit_c, venue_fee_bps);
        if !fill.filled() {
            let reason = fill
                .rejected
                .clone()
                .unwrap_or_else(|| "no cross at limit".into());
            self.log_skip(
                id,
                side,
                &format!("venue: {reason}"),
                fv,
                jump,
                Some(gap_c),
                t_sec,
                now_ms,
            );
            return;
        }
        let cost_usd = fill.cost_micro as f64 / 1e6;
        let fee_usd = fill.fee_micro as f64 / 1e6;
        let avg_c = fill.avg_price_c;

        // record signal + trade
        self.signal_seq += 1;
        let sigma_eff = self.mkt(id).map(|m| m.sigma_eff_now).unwrap_or(0.0);
        let signal = SignalLog {
            id: self.signal_seq,
            ts: now_ms,
            market: id.to_string(),
            market_label: spec.label.to_string(),
            side,
            window_end: end_epoch,
            fv,
            ask: Some(ask_c),
            edge: Some(gap_c),
            jump5s: jump,
            seconds_left: t_sec,
            action: SignalAction::Executed,
            reason: format!(
                "edge {gap_c:.1}¢ · net {net:.1}¢ (−fee {fdelta:.1} −hedge {hedge_cost_c:.1}) · filled {filled} sh @ {avg_c:.1}¢ [venue]",
                net = net_edge_c.unwrap_or(0.0),
                fdelta = gap_c - net_edge_c.unwrap_or(0.0) - hedge_cost_c,
                filled = fill.shares,
            ),
            fill_price: Some(avg_c),
            shares: Some(fill.shares),
            stake: Some(cost_usd),
            net_edge_c,
            sigma_eff_pts: Some(sigma_eff),
        };
        self.push_signal(signal);
        let _ = fee_c;
        self.trade_seq += 1;
        let trade_id = self.trade_seq;
        let trade = Trade {
            id: trade_id,
            ts: now_ms,
            market: id.to_string(),
            market_label: spec.label.to_string(),
            side,
            window_end: end_epoch,
            strike,
            price_c: avg_c,
            shares: fill.shares,
            cost_usd,
            fee_usd,
            status: TradeStatus::Open,
            pnl_usd: None,
            final_price: None,
            fv_at_entry: fv,
            edge_at_entry: gap_c,
            net_edge_c,
            sigma_eff_pts: sigma_eff,
            hedge_asset: spec.asset,
            hedge_qty: None,
            hedge_pnl_usd: None,
            hedge_fees_usd: None,
            hedge_fills: None,
            exit_px_c: None,
            exit_reason: None,
        };
        self.trades.push(trade);
        if self.trades.len() > TRADES_CAP {
            self.trades.remove(0);
        }
        self.staked_usd += cost_usd;
        self.edge_sum += gap_c;
        self.edge_n += 1;
        self.triggers_today += 1;
        self.capture.fired += 1;
        if let Some(n) = net_edge_c {
            self.net_edge_sum += n;
            self.net_edge_n += 1;
        }
        {
            let Some(m) = self.mkt_mut(id) else { return };
            m.last_signal_ts = now_ms;
            m.capture.fired += 1;
            if side == SIDE_UP {
                m.episode_fired = true;
            } else {
                m.dn_episode_fired = true;
            }
        }
        // open the delta hedge immediately on the market's symbol
        if s.hedge_on {
            let pos = HedgePos {
                trade_id,
                side,
                shares: fill.shares as f64,
                strike,
                ..HedgePos::default()
            };
            if let Some(m) = self.mkt_mut(id) {
                m.hedge = Some(pos);
            }
            self.run_hedge_policy(id, Some(t_sec), now_ms);
        }
    }

    fn push_signal(&mut self, s: SignalLog) {
        self.signals.push(s);
        if self.signals.len() > SIGNALS_CAP {
            self.signals.remove(0);
        }
    }

    fn log_skip(
        &mut self,
        id: &str,
        side: u8,
        reason: &str,
        fv: f64,
        jump: f64,
        gap_c: Option<f64>,
        t_sec: f64,
        now_ms: u64,
    ) {
        let key = reason.to_string();
        let last = self
            .mkt(id)
            .and_then(|m| m.last_skip_log.get(&key).copied())
            .unwrap_or(0);
        if now_ms.saturating_sub(last) < SKIP_LOG_MS {
            return;
        }
        if let Some(m) = self.mkt_mut(id) {
            m.last_skip_log.insert(key, now_ms);
        }
        self.triggers_today += 1;
        let (label, ask) = self.mkt_label_and_ask(id, side);
        let window_end = self
            .mkt(id)
            .and_then(|m| m.win.as_ref())
            .map(|w| w.end_epoch)
            .unwrap_or(0);
        self.signal_seq += 1;
        self.push_signal(SignalLog {
            id: self.signal_seq,
            ts: now_ms,
            market: id.to_string(),
            market_label: label,
            side,
            window_end,
            fv,
            ask,
            edge: gap_c,
            jump5s: jump,
            seconds_left: t_sec,
            action: SignalAction::Skipped,
            reason: reason.to_string(),
            fill_price: None,
            shares: None,
            stake: None,
            net_edge_c: None,
            sigma_eff_pts: None,
        });
    }

    fn log_watch_or_skip(
        &mut self,
        id: &str,
        side: u8,
        fv: f64,
        jump: f64,
        gap_c: Option<f64>,
        jump_ok: bool,
        floor_ok: bool,
        t_sec: f64,
        now_ms: u64,
    ) {
        // near-miss watch: gap approaching the threshold on this side
        if let Some(g) = gap_c {
            let near = g >= self.settings.edge_thresh_c - 3.0 && g < self.settings.edge_thresh_c;
            let last = if side == SIDE_UP {
                self.mkt(id).map(|m| m.last_watch_log).unwrap_or(0)
            } else {
                self.mkt(id).map(|m| m.last_dn_watch_log).unwrap_or(0)
            };
            if near && now_ms.saturating_sub(last) > WATCH_LOG_MS {
                if let Some(m) = self.mkt_mut(id) {
                    if side == SIDE_UP {
                        m.last_watch_log = now_ms;
                    } else {
                        m.last_dn_watch_log = now_ms;
                    }
                }
                let (label, ask) = self.mkt_label_and_ask(id, side);
                let window_end = self
                    .mkt(id)
                    .and_then(|m| m.win.as_ref())
                    .map(|w| w.end_epoch)
                    .unwrap_or(0);
                self.signal_seq += 1;
                self.push_signal(SignalLog {
                    id: self.signal_seq,
                    ts: now_ms,
                    market: id.to_string(),
                    market_label: label,
                    side,
                    window_end,
                    fv,
                    ask,
                    edge: gap_c,
                    jump5s: jump,
                    seconds_left: t_sec,
                    action: SignalAction::Watch,
                    reason: format!("gap {g:.1}¢ (needs {:.0}¢)", self.settings.edge_thresh_c),
                    fill_price: None,
                    shares: None,
                    stake: None,
                    net_edge_c: None,
                    sigma_eff_pts: None,
                });
            }
        }
        // momentum present but PM already repriced
        if jump_ok
            && floor_ok
            && gap_c
                .map(|g| g < self.settings.edge_thresh_c)
                .unwrap_or(false)
        {
            self.log_skip(
                id,
                side,
                "momentum, but PM already repriced",
                fv,
                jump,
                gap_c,
                t_sec,
                now_ms,
            );
        }
    }

    fn mkt_label_and_ask(&self, id: &str, side: u8) -> (String, Option<f64>) {
        match self.mkt(id) {
            Some(m) => {
                let ask = if side == SIDE_UP {
                    m.pm_up.ask
                } else {
                    m.pm_dn.ask
                };
                (m.spec.label.to_string(), ask)
            }
            None => (id.to_string(), None),
        }
    }

    // ── δ-hedge policy + early exit (per market) ────────────────────────

    /// One hedge policy step: W–W band re-hedge, wind-down risk-reduction,
    /// force-flatten at expiry. Fills cross the live top-of-book of the
    /// market's symbol (paper Binance leg, exact cash accounting).
    fn run_hedge_policy(&mut self, id: &str, t_sec_override: Option<f64>, now_ms: u64) {
        let (spec, end_epoch, sigma) = {
            let Some(m) = self.mkt(id) else { return };
            (
                m.spec,
                m.win.as_ref().map(|w| w.end_epoch).unwrap_or(0),
                m.sigma_eff_now,
            )
        };
        if self.mkt(id).map(|m| m.hedge.is_some()).unwrap_or(false) != true {
            return;
        }
        let Some(q) = self.quotes.get(spec.binance_sym).copied() else {
            return;
        };
        let price = q.mid();
        if price <= 0.0 {
            return;
        }
        let t_sec = t_sec_override
            .unwrap_or_else(|| (end_epoch * 1_000).saturating_sub(now_ms) as f64 / 1_000.0);
        if t_sec <= 0.0 {
            return;
        }
        let cfg = {
            let Some(m) = self.mkt(id) else { return };
            self.hedge_cfg(m)
        };
        let action = {
            let Some(m) = self.mkt(id) else { return };
            let Some(h) = &m.hedge else { return };
            hedge_step(h, price, sigma, t_sec, &cfg)
        };
        if let Some(act) = action {
            self.fill_hedge(id, act.qty, act.reason, now_ms, price, 0.0);
        }
    }

    fn fill_hedge(
        &mut self,
        id: &str,
        qty: f64,
        reason: &str,
        now_ms: u64,
        mark: f64,
        fallback_px: f64,
    ) {
        let spec = match self.mkt(id) {
            Some(m) => m.spec,
            None => return,
        };
        let q = self.quotes.get(spec.binance_sym).copied();
        let mut px = if qty < 0.0 {
            q.map(|q| q.best_bid).unwrap_or(0.0)
        } else {
            q.map(|q| q.best_ask).unwrap_or(0.0)
        };
        if px <= 0.0 {
            px = fallback_px;
        }
        if px <= 0.0 {
            return; // no live book — the next policy tick retries
        }
        let cfg = {
            let Some(m) = self.mkt(id) else { return };
            self.hedge_cfg(m)
        };
        let fee = qty.abs() * px * cfg.fee_frac();
        let (trade_id, pos_after, pnl, fills, fees) = {
            let Some(m) = self.mkt_mut(id) else { return };
            let Some(h) = m.hedge.as_mut() else { return };
            apply_fill(h, qty, px, fee);
            (h.trade_id, h.qty, h.pnl_at(mark), h.fills, h.fees)
        };
        let sigma = self.mkt(id).map(|m| m.sigma_eff_now).unwrap_or(0.0);
        self.hedge_events.push(HedgeEvent {
            ts: now_ms,
            trade_id,
            market: id.to_string(),
            asset: spec.asset,
            qty,
            px,
            fee_usd: fee,
            reason: reason.to_string(),
            pos_qty: pos_after,
            pnl_usd: pnl,
            sigma_eff_pts: sigma,
        });
        if self.hedge_events.len() > HEDGE_EVENTS_CAP {
            self.hedge_events.remove(0);
        }
        // mirror onto the trade row
        if let Some(t) = self.trades.iter_mut().find(|t| t.id == trade_id) {
            if fills == 1 {
                t.hedge_qty = Some(pos_after.abs());
            }
            t.hedge_fills = Some(fills);
            t.hedge_fees_usd = Some(fees);
        }
    }

    /// 100ms early-exit tick for one open trade: bank the mispricing when
    /// PM re-converges on the trade's own side.
    fn exit_tick(&mut self, id: &str, trade_idx: usize, now_ms: u64) {
        let s = self.settings.clone();
        if s.min_capture_c < 0.0 {
            return;
        }
        let (end_epoch, strike) = {
            let Some(m) = self.mkt(id) else { return };
            let Some(w) = &m.win else { return };
            (w.end_epoch, w.strike.unwrap_or(0.0))
        };
        if strike <= 0.0 {
            return;
        }
        let t_sec = (end_epoch * 1_000).saturating_sub(now_ms) as f64 / 1_000.0;
        if t_sec <= 0.0 {
            return;
        }
        let (side, last_fv, bid, pm_fee) = {
            let Some(m) = self.mkt(id) else { return };
            let t = &self.trades[trade_idx];
            let book = if t.side == SIDE_UP {
                &m.pm_up
            } else {
                &m.pm_dn
            };
            (t.side, m.last_fv, book.bid, m.pm_fee_bps)
        };
        let Some(bid) = bid else { return };
        let t = &self.trades[trade_idx];
        let fv_ref = if side == SIDE_UP {
            last_fv
        } else {
            100.0 - last_fv
        };
        let captured = bid - t.price_c;
        let fee_bps = pm_fee.map(|b| b as f64).unwrap_or(s.taker_fee_bps);
        let exit_fee_c = pm_fee_c_per_share(bid / 100.0, fee_bps);
        if bid + s.exit_band_c >= fv_ref
            && captured >= s.min_capture_c
            && captured - exit_fee_c >= 1.0
        {
            self.execute_exit(id, trade_idx, bid, fee_bps, "reprice-exit", now_ms);
        }
    }

    /// Sell the binary back at the bid (on the venue) and flatten the hedge.
    fn execute_exit(
        &mut self,
        id: &str,
        trade_idx: usize,
        bid_c: f64,
        fee_bps: f64,
        reason: &str,
        now_ms: u64,
    ) {
        let (spec, start_epoch, end_epoch, side, shares, cost_usd, entry_fee) = {
            let t = &self.trades[trade_idx];
            let w_start = self
                .mkt(id)
                .and_then(|m| m.win.as_ref())
                .map(|w| w.start_epoch)
                .unwrap_or(t.window_end.saturating_sub(300));
            (
                spec_by_id(&t.market).unwrap(),
                w_start,
                t.window_end,
                t.side,
                t.shares,
                t.cost_usd,
                t.fee_usd,
            )
        };
        let bid_sz = {
            let Some(m) = self.mkt(id) else { return };
            let book = if side == SIDE_UP { &m.pm_up } else { &m.pm_dn };
            book.bid_sz
        };
        let sell_shares = (shares as f64).min(bid_sz.max(0.0)).floor() as u64;
        if sell_shares < 5 {
            return; // below the 5-share order minimum — hold to settlement
        }
        let token = if side == SIDE_UP {
            OutcomeToken::Up
        } else {
            OutcomeToken::Down
        };
        let fill =
            self.venue
                .sell_taker(id, start_epoch, token, sell_shares, bid_c, fee_bps as u64);
        if !fill.filled() {
            return; // book moved — next tick retries
        }
        let proceeds = fill.cost_micro as f64 / 1e6;
        let exit_fee = fill.fee_micro as f64 / 1e6;
        let mark = self.quote(spec.binance_sym).map(|q| q.mid()).unwrap_or(0.0);
        // flatten the hedge at market
        let mut hedge_pnl = 0.0;
        let flat_qty = self
            .mkt(id)
            .and_then(|m| m.hedge.as_ref())
            .filter(|h| h.trade_id == self.trades[trade_idx].id && !h.is_flat())
            .map(|h| -h.qty);
        if let Some(qty) = flat_qty {
            self.fill_hedge(id, qty, "flatten (early exit)", now_ms, mark, mark);
        }
        let hvals = self
            .mkt(id)
            .and_then(|m| m.hedge.as_ref())
            .filter(|h| h.trade_id == self.trades[trade_idx].id)
            .map(|h| (h.fills, h.fees, h.pnl_at(mark)));
        if let Some((fills, fees, pnl)) = hvals {
            hedge_pnl = pnl;
            let t = &mut self.trades[trade_idx];
            t.hedge_fills = Some(fills);
            t.hedge_fees_usd = Some(fees);
        }
        if let Some(m) = self.mkt_mut(id) {
            m.hedge = None;
        }
        let filled = fill.shares;
        let cost_basis_per_share = cost_usd / shares as f64;
        let realized_cost = cost_basis_per_share * filled as f64;
        let realized_entry_fee = entry_fee * (filled as f64 / shares as f64);
        let binary_pnl = proceeds - realized_cost - realized_entry_fee - exit_fee;
        let total = binary_pnl + hedge_pnl;
        let entry_px = self.trades[trade_idx].price_c;
        // partial exit keeps the remainder open
        if filled < shares {
            let rem_shares = shares - filled;
            let rem_cost = cost_usd - realized_cost;
            let rem_fee = entry_fee - realized_entry_fee;
            let t = &mut self.trades[trade_idx];
            t.shares = rem_shares;
            t.cost_usd = rem_cost;
            t.fee_usd = rem_fee;
            if let Some(m) = self.mkt_mut(id) {
                if let Some(h) = m.hedge.as_mut() {
                    h.shares = rem_shares as f64;
                }
            }
        } else {
            let t = &mut self.trades[trade_idx];
            t.status = TradeStatus::Exited;
            t.exit_px_c = Some(fill.avg_price_c);
            t.exit_reason = Some(reason.to_string());
            t.hedge_pnl_usd = Some(hedge_pnl);
            t.pnl_usd = Some(total);
            t.final_price = Some(mark);
        }
        self.pnl_realized += total;
        self.early_exits += 1;
        let fv_ref = self
            .mkt(id)
            .map(|m| {
                if side == SIDE_UP {
                    m.last_fv
                } else {
                    100.0 - m.last_fv
                }
            })
            .unwrap_or(50.0);
        let jump = self
            .mkt(id)
            .map(|m| m.fv_ring.jump5s(now_ms))
            .unwrap_or(0.0);
        self.signal_seq += 1;
        self.push_signal(SignalLog {
            id: self.signal_seq,
            ts: now_ms,
            market: id.to_string(),
            market_label: spec.label.to_string(),
            side,
            window_end: end_epoch,
            fv: fv_ref,
            ask: Some(bid_c),
            edge: None,
            jump5s: jump,
            seconds_left: (end_epoch * 1_000).saturating_sub(now_ms) as f64 / 1_000.0,
            action: SignalAction::Exit,
            reason: format!(
                "banked +{:.1}¢/sh early · binary {binary_pnl:.2} + hedge {hedge_pnl:.2} [venue]",
                fill.avg_price_c - entry_px
            ),
            fill_price: Some(fill.avg_price_c),
            shares: Some(filled),
            stake: None,
            net_edge_c: None,
            sigma_eff_pts: None,
        });
    }

    // ── the 100ms loop ──────────────────────────────────────────────────

    /// Periodic tick: window rollovers + settlement, hedge policy, early
    /// exits, chart points, day counters. Call at ~10 Hz.
    pub fn tick_100ms(&mut self, now_ms: u64) {
        if self.day_start == 0 {
            self.day_start = now_ms - (now_ms % 86_400_000);
        } else if now_ms.saturating_sub(self.day_start) > 86_400_000 {
            self.day_start = now_ms - (now_ms % 86_400_000);
            self.triggers_today = 0;
        }
        for i in 0..UNIVERSE.len() {
            let id = UNIVERSE[i].id.to_string();
            let (roll, sym) = {
                let Some(m) = self.mkt(&id) else { continue };
                let roll = m
                    .win
                    .as_ref()
                    .map(|w| now_ms >= w.end_epoch * 1_000 + 200)
                    .unwrap_or(false);
                (roll, m.spec.binance_sym)
            };
            if roll {
                self.settle_market(&id, now_ms);
            }
            if !self.running {
                continue;
            }
            // hedge policy + early-exit ticks for the market's open trades
            let hedge_trade = self
                .mkt(&id)
                .and_then(|m| m.hedge.as_ref())
                .map(|h| h.trade_id);
            if let Some(ht) = hedge_trade {
                let open = self
                    .trades
                    .iter()
                    .position(|t| t.id == ht && t.status == TradeStatus::Open);
                match open {
                    Some(idx) => {
                        self.run_hedge_policy(&id, None, now_ms);
                        self.exit_tick(&id, idx, now_ms);
                    }
                    None => {
                        if let Some(m) = self.mkt_mut(&id) {
                            m.hedge = None;
                        }
                    }
                }
            } else {
                let idxs: Vec<usize> = self
                    .trades
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.status == TradeStatus::Open && t.market == id)
                    .map(|(k, _)| k)
                    .collect();
                for idx in idxs {
                    self.exit_tick(&id, idx, now_ms);
                }
            }
            // chart point (250 ms cadence)
            let (strike_ok, last_push) = {
                let Some(m) = self.mkt(&id) else { continue };
                (
                    m.win.as_ref().and_then(|w| w.strike).is_some(),
                    m.last_chart_push,
                )
            };
            if strike_ok && now_ms.saturating_sub(last_push) >= CHART_PUSH_MS {
                if let Some(q) = self.quotes.get(sym).copied() {
                    let price = q.mid();
                    if price > 0.0 {
                        let last_fv = self.mkt(&id).map(|m| m.last_fv).unwrap_or(50.0);
                        let prev = self.mkt(&id).and_then(|m| m.chart.last()).copied();
                        let (pm_ask, pm_bid) = {
                            let Some(m) = self.mkt(&id) else { continue };
                            (m.pm_up.ask, m.pm_up.bid)
                        };
                        let pt = ChartPoint {
                            t: now_ms,
                            price,
                            bid: q.best_bid,
                            ask: q.best_ask,
                            fv: last_fv,
                            pm_ask: pm_ask
                                .map(|a| a / 100.0)
                                .or(prev.map(|p| p.pm_ask))
                                .unwrap_or(0.0),
                            pm_bid: pm_bid
                                .map(|b| b / 100.0)
                                .or(prev.map(|p| p.pm_bid))
                                .unwrap_or(0.0),
                            edge: pm_ask
                                .map(|a| (last_fv - a) / 100.0)
                                .or(prev.map(|p| p.edge))
                                .unwrap_or(0.0),
                        };
                        if let Some(m) = self.mkt_mut(&id) {
                            m.last_chart_push = now_ms;
                            m.chart.push(pt);
                            if m.chart.len() > CHART_CAP {
                                m.chart.remove(0);
                            }
                        }
                    }
                }
            }
            // 5s price-change anchor for the universe view
            let anchor_at = self.mkt(&id).map(|m| m.last_price_5s_at).unwrap_or(0);
            if now_ms.saturating_sub(anchor_at) >= 1_000 {
                if let Some(q) = self.quotes.get(sym).copied() {
                    let px = if q.last_price > 0.0 {
                        q.last_price
                    } else {
                        (q.best_bid + q.best_ask) / 2.0
                    };
                    if px > 0.0 {
                        if let Some(m) = self.mkt_mut(&id) {
                            m.last_price_5s_at = now_ms;
                            m.last_price_5s = px;
                        }
                    }
                }
            }
        }
    }

    /// Settle open trades of a market at window close (on the venue), then
    /// clear the window — the discovery driver installs the next one.
    fn settle_market(&mut self, id: &str, now_ms: u64) {
        let (spec, end_epoch, epoch_start, strike) = {
            let Some(m) = self.mkt(id) else { return };
            let Some(w) = &m.win else { return };
            (m.spec, w.end_epoch, w.start_epoch, w.strike.unwrap_or(0.0))
        };
        let final_price = self.quote(spec.binance_sym).map(|q| q.mid()).unwrap_or(0.0);
        let up_won = final_price >= strike;
        // settle every open trade of this window on the venue
        let idxs: Vec<usize> = self
            .trades
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.market == id && t.window_end == end_epoch && t.status == TradeStatus::Open
            })
            .map(|(k, _)| k)
            .collect();
        if !idxs.is_empty() {
            let proceeds_micro = self.venue.settle_series(id, epoch_start, up_won);
            let proceeds_usd = proceeds_micro as f64 / 1e6;
            // redemption proceeds must equal Σ winning shares (conservation
            // proof — asserted by the demo and the venue test-suite)
            let expected: f64 = idxs
                .iter()
                .map(|&k| {
                    let t = &self.trades[k];
                    let won = if t.side == SIDE_UP { up_won } else { !up_won };
                    if won {
                        t.shares as f64
                    } else {
                        0.0
                    }
                })
                .sum();
            debug_assert!(
                (proceeds_usd - expected).abs() < 1e-6,
                "venue proceeds {proceeds_usd} != payoff {expected}"
            );
        }
        for idx in idxs {
            // flatten any residual hedge; fold exact cash-flow P&L
            let flat_qty = self
                .mkt(id)
                .and_then(|m| m.hedge.as_ref())
                .filter(|h| h.trade_id == self.trades[idx].id && !h.is_flat())
                .map(|h| -h.qty);
            if let Some(qty) = flat_qty {
                self.fill_hedge(
                    id,
                    qty,
                    "flatten (settlement)",
                    now_ms,
                    final_price,
                    final_price,
                );
            }
            let hvals = self
                .mkt(id)
                .and_then(|m| m.hedge.as_ref())
                .filter(|h| h.trade_id == self.trades[idx].id)
                .map(|h| (h.fills, h.fees, h.pnl_at(final_price)));
            if let Some(m) = self.mkt_mut(id) {
                m.hedge = None;
            }
            let mut hedge_pnl = 0.0;
            if let Some((fills, fees, pnl)) = hvals {
                hedge_pnl = pnl;
                let t = &mut self.trades[idx];
                t.hedge_fills = Some(fills);
                t.hedge_fees_usd = Some(fees);
            }
            let t = &mut self.trades[idx];
            let won = if t.side == SIDE_UP { up_won } else { !up_won };
            let payoff = if won { t.shares as f64 } else { 0.0 };
            t.status = if won {
                TradeStatus::Won
            } else {
                TradeStatus::Lost
            };
            t.final_price = Some(final_price);
            let binary_pnl = payoff - t.cost_usd - t.fee_usd;
            let total = binary_pnl + hedge_pnl;
            t.hedge_pnl_usd = Some(hedge_pnl);
            t.pnl_usd = Some(total);
            self.pnl_realized += total;
            if won {
                self.wins += 1;
            } else {
                self.losses += 1;
            }
        }
        // roll: clear the window so the driver installs the next epoch
        if let Some(m) = self.mkt_mut(id) {
            m.armed_prev = false;
            m.dn_armed_prev = false;
            m.win = None;
        }
    }

    // ── control ─────────────────────────────────────────────────────────

    /// Apply a settings patch (`field → value string`, TS key names), then
    /// clamp and sync the universe.
    pub fn apply_setting(&mut self, k: &str, v: &str) {
        self.settings.patch(k, v);
        self.apply_universe();
        for i in 0..UNIVERSE.len() {
            let id = UNIVERSE[i].id.to_string();
            self.sync_sigma_cfg(&id);
        }
    }

    /// Toggle a series in the universe map.
    pub fn set_market_enabled(&mut self, id: &str, on: bool) {
        if let Some(v) = self.settings.markets.get_mut(id) {
            *v = on;
        }
        self.settings.clamp_all();
        self.apply_universe();
    }

    /// Reset accounting (signals, trades, capture, stats).
    pub fn reset(&mut self) {
        self.signals.clear();
        self.trades.clear();
        self.hedge_events.clear();
        self.capture = CaptureCounters::default();
        self.early_exits = 0;
        self.net_edge_sum = 0.0;
        self.net_edge_n = 0;
        self.pnl_realized = 0.0;
        self.wins = 0;
        self.losses = 0;
        self.staked_usd = 0.0;
        self.edge_sum = 0.0;
        self.edge_n = 0;
        self.triggers_today = 0;
        for i in 0..UNIVERSE.len() {
            let id = UNIVERSE[i].id.to_string();
            if let Some(m) = self.mkt_mut(&id) {
                m.hedge = None;
                m.armed_prev = false;
                m.episode_fired = false;
                m.dn_armed_prev = false;
                m.dn_episode_fired = false;
                m.capture = CaptureCounters::default();
                m.chart.clear();
            }
        }
    }

    // ── snapshot ────────────────────────────────────────────────────────

    /// Build the typed snapshot (universe grid + global stats + logs).
    pub fn snapshot(&mut self, now_ms: u64) -> Snapshot {
        let mut universe = Vec::with_capacity(UNIVERSE.len());
        let mut markets_live = 0;
        for spec in UNIVERSE.iter() {
            let enabled = self.settings.enabled(spec.id);
            let m = self.mkt(spec.id);
            let q = self.quotes.get(spec.binance_sym).copied();
            let price = q.map(|q| q.mid()).unwrap_or(0.0);
            let view = match m {
                None => MarketStatusView {
                    status: if enabled { "loading" } else { "off" },
                    ..self.empty_view(spec, enabled)
                },
                Some(m) => {
                    let live = m.pm_up.ask.is_some()
                        && m.win.as_ref().map(|w| w.tokens_loaded).unwrap_or(false);
                    if live {
                        markets_live += 1;
                    }
                    let seconds_left = m
                        .win
                        .as_ref()
                        .map(|w| {
                            ((w.end_epoch * 1_000).saturating_sub(now_ms) as f64 / 1_000.0).max(0.0)
                        })
                        .unwrap_or(0.0);
                    let change5s = if m.last_price_5s > 0.0 && price > 0.0 {
                        price - m.last_price_5s
                    } else {
                        0.0
                    };
                    MarketStatusView {
                        spec,
                        enabled,
                        status: if live { "live" } else { "loading" },
                        window: m.win.clone().unwrap_or_default(),
                        seconds_left,
                        price,
                        bid: q.map(|q| q.best_bid).unwrap_or(0.0),
                        ask: q.map(|q| q.best_ask).unwrap_or(0.0),
                        change5s,
                        ticks_per_min: q.map(|q| q.ticks_per_min).unwrap_or(0.0),
                        fv: m.last_fv,
                        fv_down: 100.0 - m.last_fv,
                        jump5s: m.fv_ring.jump5s(now_ms),
                        sigma_eff_pts: m.sigma_eff_now,
                        sigma_eff_bps: sigma_pts_to_bps(m.sigma_eff_now, price),
                        pm_bid: m.pm_up.bid,
                        pm_ask: m.pm_up.ask,
                        pm_bid_sz: m.pm_up.bid_sz,
                        pm_ask_sz: m.pm_up.ask_sz,
                        dn_bid: m.pm_dn.bid,
                        dn_ask: m.pm_dn.ask,
                        net_edge_c: m.last_net.net_c,
                        dn_net_edge_c: m.last_net.dn_net_c,
                        trig: m.trig,
                        dn_trig: m.dn_trig,
                        capture: m.capture,
                        open_positions: self
                            .trades
                            .iter()
                            .filter(|t| t.market == spec.id && t.status == TradeStatus::Open)
                            .count(),
                        hedge_active: m.hedge.is_some(),
                        hedge_qty: m.hedge.as_ref().map(|h| h.qty).unwrap_or(0.0),
                        hedge_target: m.hedge.as_ref().map(|h| h.target).unwrap_or(0.0),
                        hedge_band: m.hedge.as_ref().map(|h| h.band).unwrap_or(0.0),
                        hedge_pnl_usd: m
                            .hedge
                            .as_ref()
                            .map(|h| if price > 0.0 { h.pnl_at(price) } else { 0.0 })
                            .unwrap_or(0.0),
                        winddown: m.hedge.is_some()
                            && seconds_left <= self.settings.hedge_winddown_s,
                    }
                }
            };
            universe.push(view);
        }
        let open: Vec<&Trade> = self
            .trades
            .iter()
            .filter(|t| t.status == TradeStatus::Open)
            .collect();
        // unrealized: binary MTM at each market's FV + live hedge marks
        let mut unreal = 0.0;
        for t in open.iter() {
            if let Some(m) = self.mkt(&t.market) {
                let fv_ref = if t.side == SIDE_UP {
                    m.last_fv
                } else {
                    100.0 - m.last_fv
                };
                unreal += t.shares as f64 * fv_ref / 100.0 - t.cost_usd - t.fee_usd;
            }
        }
        for spec in UNIVERSE.iter() {
            if let Some(m) = self.mkt(spec.id) {
                if let Some(h) = &m.hedge {
                    if let Some(q) = self.quotes.get(spec.binance_sym) {
                        let price = q.mid();
                        if price > 0.0 {
                            unreal += h.pnl_at(price);
                        }
                    }
                }
            }
        }
        let settled = self.wins + self.losses;
        let focus = if self.mkt(&self.settings.focus_market).is_some() {
            self.settings.focus_market.clone()
        } else {
            UNIVERSE
                .iter()
                .find(|s| self.settings.enabled(s.id))
                .map(|s| s.id.to_string())
                .unwrap_or_else(|| UNIVERSE[0].id.to_string())
        };
        Snapshot {
            ts: now_ms,
            running: self.running,
            focus_id: focus,
            universe,
            markets_live,
            markets_total: UNIVERSE.len(),
            side_down: self.settings.side_down,
            stats: StatsBlock {
                pnl_realized: self.pnl_realized,
                pnl_unrealized: unreal,
                trades: self.edge_n,
                open: open.len(),
                wins: self.wins,
                losses: self.losses,
                exits: self.early_exits,
                win_rate: if settled > 0 {
                    self.wins as f64 / settled as f64 * 100.0
                } else {
                    0.0
                },
                avg_edge_c: if self.edge_n > 0 {
                    self.edge_sum / self.edge_n as f64
                } else {
                    0.0
                },
                staked_usd: self.staked_usd,
            },
            capture: self.capture,
            early_exits: self.early_exits,
            avg_net_edge_c: if self.net_edge_n > 0 {
                self.net_edge_sum / self.net_edge_n as f64
            } else {
                0.0
            },
            signals: self.signals.iter().rev().take(40).cloned().collect(),
            trades: self.trades.iter().rev().take(50).cloned().collect(),
            hedge_events: self.hedge_events.iter().rev().take(50).cloned().collect(),
        }
    }

    fn empty_view(&self, spec: &'static MarketSpec, enabled: bool) -> MarketStatusView {
        MarketStatusView {
            spec,
            enabled,
            status: "off",
            window: WindowInfo::default(),
            seconds_left: 0.0,
            price: 0.0,
            bid: 0.0,
            ask: 0.0,
            change5s: 0.0,
            ticks_per_min: 0.0,
            fv: 50.0,
            fv_down: 50.0,
            jump5s: 0.0,
            sigma_eff_pts: 0.0,
            sigma_eff_bps: 0.0,
            pm_bid: None,
            pm_ask: None,
            pm_bid_sz: 0.0,
            pm_ask_sz: 0.0,
            dn_bid: None,
            dn_ask: None,
            net_edge_c: None,
            dn_net_edge_c: None,
            trig: SideTrig::EMPTY,
            dn_trig: SideTrig::EMPTY,
            capture: CaptureCounters::default(),
            open_positions: 0,
            hedge_active: false,
            hedge_qty: 0.0,
            hedge_target: 0.0,
            hedge_band: 0.0,
            hedge_pnl_usd: 0.0,
            winddown: false,
        }
    }
}
