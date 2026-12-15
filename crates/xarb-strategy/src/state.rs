//! Shared types of the multi-asset strategy engine (v0.5 universe port).

use xarb_core::{Level, MarketSpec};

/// Binary side: UP (long the up-move) or DOWN (long the down-move).
pub const SIDE_UP: u8 = 0;
pub const SIDE_DOWN: u8 = 1;

/// One side's observed Polymarket book top.
#[derive(Debug, Clone, Default)]
pub struct BookTop {
    pub bid: Option<f64>,
    pub bid_sz: f64,
    pub ask: Option<f64>,
    pub ask_sz: f64,
    /// Best-N ask ladder (price $, size shares), best first.
    pub asks: Vec<Level>,
    /// Best-N bid ladder.
    pub bids: Vec<Level>,
    /// Age of the book data at observation (ms).
    pub age_ms: u64,
}

impl BookTop {
    pub fn mid(&self) -> Option<f64> {
        match (self.bid, self.ask) {
            (Some(b), Some(a)) => Some((b + a) / 2.0),
            _ => None,
        }
    }
}

/// A Binance symbol's live quote (injected by the feed driver).
#[derive(Debug, Clone, Copy, Default)]
pub struct BinanceQuote {
    pub best_bid: f64,
    pub best_ask: f64,
    pub last_price: f64,
    /// Realized vol, own points/√s (1s-sampled EWMA).
    pub vol_pts: f64,
    pub ticks_per_min: f64,
    pub lag_ms: f64,
}

impl BinanceQuote {
    pub fn mid(&self) -> f64 {
        if self.best_bid > 0.0 && self.best_ask > 0.0 {
            (self.best_bid + self.best_ask) / 2.0
        } else {
            self.last_price
        }
    }
}

/// One market's rolling window (per epoch).
#[derive(Debug, Clone, Default)]
pub struct WindowInfo {
    pub start_epoch: u64,
    pub end_epoch: u64,
    pub slug: String,
    pub question: String,
    pub strike: Option<f64>,
    pub strike_estimated: bool,
    pub tokens_loaded: bool,
    pub accepting: bool,
}

/// The 5-flag trigger state of one side (TS `SideTrig`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SideTrig {
    pub jump: bool,
    pub above60: bool,
    pub gap: bool,
    pub all: bool,
    pub net: bool,
}

impl SideTrig {
    pub const EMPTY: SideTrig = SideTrig {
        jump: false,
        above60: false,
        gap: false,
        all: false,
        net: false,
    };
}

/// Signal severity / action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalAction {
    Executed,
    Skipped,
    Watch,
    Exit,
}

impl SignalAction {
    pub fn as_str(self) -> &'static str {
        match self {
            SignalAction::Executed => "EXECUTED",
            SignalAction::Skipped => "SKIPPED",
            SignalAction::Watch => "WATCH",
            SignalAction::Exit => "EXIT",
        }
    }
}

/// One signal log row (newest first).
#[derive(Debug, Clone)]
pub struct SignalLog {
    pub id: u64,
    pub ts: u64,
    pub market: String,
    pub market_label: String,
    pub side: u8,
    pub window_end: u64,
    pub fv: f64,
    pub ask: Option<f64>,
    pub edge: Option<f64>,
    pub jump5s: f64,
    pub seconds_left: f64,
    pub action: SignalAction,
    pub reason: String,
    pub fill_price: Option<f64>,
    pub shares: Option<u64>,
    pub stake: Option<f64>,
    pub net_edge_c: Option<f64>,
    pub sigma_eff_pts: Option<f64>,
}

/// Trade lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TradeStatus {
    Open,
    Won,
    Lost,
    Exited,
}

impl TradeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TradeStatus::Open => "OPEN",
            TradeStatus::Won => "WON",
            TradeStatus::Lost => "LOST",
            TradeStatus::Exited => "EXITED",
        }
    }
}

/// One strategy trade (binary leg + its hedge).
#[derive(Debug, Clone)]
pub struct Trade {
    pub id: u64,
    pub ts: u64,
    pub market: String,
    pub market_label: String,
    pub side: u8,
    pub window_end: u64,
    pub strike: f64,
    pub price_c: f64,
    pub shares: u64,
    pub cost_usd: f64,
    pub fee_usd: f64,
    pub status: TradeStatus,
    pub pnl_usd: Option<f64>,
    pub final_price: Option<f64>,
    pub fv_at_entry: f64,
    pub edge_at_entry: f64,
    pub net_edge_c: Option<f64>,
    pub sigma_eff_pts: f64,
    pub hedge_asset: &'static str,
    pub hedge_qty: Option<f64>,
    pub hedge_pnl_usd: Option<f64>,
    pub hedge_fees_usd: Option<f64>,
    pub hedge_fills: Option<u64>,
    pub exit_px_c: Option<f64>,
    pub exit_reason: Option<String>,
}

/// A Binance hedge fill event.
#[derive(Debug, Clone)]
pub struct HedgeEvent {
    pub ts: u64,
    pub trade_id: u64,
    pub market: String,
    pub asset: &'static str,
    /// Signed fill quantity (asset units): negative = short more.
    pub qty: f64,
    pub px: f64,
    pub fee_usd: f64,
    pub reason: String,
    pub pos_qty: f64,
    pub pnl_usd: f64,
    pub sigma_eff_pts: f64,
}

/// One chart point of a market (250 ms cadence).
#[derive(Debug, Clone, Copy, Default)]
pub struct ChartPoint {
    pub t: u64,
    pub price: f64,
    pub bid: f64,
    pub ask: f64,
    pub fv: f64,
    pub pm_ask: f64,
    pub pm_bid: f64,
    pub edge: f64,
}

/// Compact per-market view for the universe grid / snapshot.
#[derive(Debug, Clone)]
pub struct MarketStatusView {
    pub spec: &'static MarketSpec,
    pub enabled: bool,
    pub status: &'static str,
    pub window: WindowInfo,
    pub seconds_left: f64,
    pub price: f64,
    pub bid: f64,
    pub ask: f64,
    pub change5s: f64,
    pub ticks_per_min: f64,
    pub fv: f64,
    pub fv_down: f64,
    pub jump5s: f64,
    pub sigma_eff_pts: f64,
    pub sigma_eff_bps: f64,
    pub pm_bid: Option<f64>,
    pub pm_ask: Option<f64>,
    pub pm_bid_sz: f64,
    pub pm_ask_sz: f64,
    pub dn_bid: Option<f64>,
    pub dn_ask: Option<f64>,
    pub net_edge_c: Option<f64>,
    pub dn_net_edge_c: Option<f64>,
    pub trig: SideTrig,
    pub dn_trig: SideTrig,
    pub capture: CaptureCounters,
    pub open_positions: usize,
    pub hedge_active: bool,
    pub hedge_qty: f64,
    pub hedge_target: f64,
    pub hedge_band: f64,
    pub hedge_pnl_usd: f64,
    pub winddown: bool,
}

/// Per-market (and global) opportunity-capture accounting — the zero-miss proof.
#[derive(Debug, Clone, Copy, Default)]
pub struct CaptureCounters {
    pub opportunities: u64,
    pub fired: u64,
    pub missed: u64,
    pub edge_seen_c: f64,
}

/// Global stats block.
#[derive(Debug, Clone, Copy, Default)]
pub struct StatsBlock {
    pub pnl_realized: f64,
    pub pnl_unrealized: f64,
    pub trades: u64,
    pub open: usize,
    pub wins: u64,
    pub losses: u64,
    pub exits: u64,
    pub win_rate: f64,
    pub avg_edge_c: f64,
    pub staked_usd: f64,
}

/// The typed snapshot the server serializes.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub ts: u64,
    pub running: bool,
    pub focus_id: String,
    pub universe: Vec<MarketStatusView>,
    pub markets_live: usize,
    pub markets_total: usize,
    pub side_down: bool,
    pub stats: StatsBlock,
    pub capture: CaptureCounters,
    pub early_exits: u64,
    pub avg_net_edge_c: f64,
    pub signals: Vec<SignalLog>,
    pub trades: Vec<Trade>,
    pub hedge_events: Vec<HedgeEvent>,
}
