//! xarb-server — the unified platform server.
//!
//! Runs the multi-asset XARB universe engine over the reverse-engineered
//! Polymarket NEX venue and serves it: a snapshot/control HTTP API plus an
//! embedded dashboard.
//!
//! Modes:
//!   • `--sim` (default) — the deterministic synthetic world (offline,
//!     seeded, replayable): the full strategy lifecycle in fast-forward.
//!   • `--live` — live market data (Binance spot + Polymarket CLOB
//!     WebSocket through [`xarb_feeds`]) driving the same engine, with
//!     fills executing on the reverse-engineered venue against mirrors of
//!     the live books (live-paper).
//!
//! ```text
//! cargo run --release -p xarb-server            # sim, :8080
//! XARB_PORT=9000 cargo run --release -p xarb-server
//! cargo run --release -p xarb-server -- --live  # live feeds, paper fills
//! ```

use std::sync::Arc;

use arc_swap::ArcSwap;
use tokio::sync::mpsc;

use xarb_core::{MarketSpec, UNIVERSE};
use xarb_strategy::state::{BookTop, WindowInfo};
use xarb_strategy::synthetic::SyntheticFeed;
use xarb_strategy::{Engine, Settings};
use xarb_venue::SimVenue;

mod dashboard;
mod driver;

/// Control commands into the engine thread.
pub enum Cmd {
    Start,
    Stop,
    Reset,
    Setting(String, String),
    Market(String, bool),
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let live = std::env::args().any(|a| a == "--live");
    let port: u16 = std::env::var("XARB_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);
    let seed: u64 = std::env::var("XARB_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5EED);

    // the engine thread owns the engine+venue exclusively; the API reads a
    // pre-serialized snapshot through ArcSwap (lock-free) and sends commands
    let snapshot: Arc<ArcSwap<String>> = Arc::new(ArcSwap::from_pointee(String::new()));
    let (tx, rx) = mpsc::unbounded_channel::<Cmd>();
    let snap_for_thread = snapshot.clone();

    std::thread::Builder::new()
        .name("xarb-engine".into())
        .spawn(move || {
            if live {
                driver::run_live(snap_for_thread, rx);
            } else {
                driver::run_sim(snap_for_thread, rx, seed);
            }
        })?;

    let app = axum::Router::new()
        .route(
            "/",
            axum::routing::get(|| async { axum::response::Html(dashboard::HTML) }),
        )
        .route(
            "/api/snapshot",
            axum::routing::get({
                let snap = snapshot.clone();
                move || {
                    let snap = snap.clone();
                    async move {
                        axum::response::Response::builder()
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from((*snap.load_full()).clone()))
                            .unwrap_or_else(|_| {
                                axum::response::Response::new(axum::body::Body::from("{}"))
                            })
                    }
                }
            }),
        )
        .route(
            "/api/control",
            axum::routing::post({
                let tx = tx.clone();
                move |body: axum::body::Bytes| {
                    let tx = tx.clone();
                    async move {
                        match serde_json::from_slice::<serde_json::Value>(&body) {
                            Ok(v) => {
                                let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
                                let cmd = match kind {
                                    "start" => Some(Cmd::Start),
                                    "stop" => Some(Cmd::Stop),
                                    "reset" => Some(Cmd::Reset),
                                    "settings" => {
                                        let k = v
                                            .get("key")
                                            .and_then(|k| k.as_str())
                                            .unwrap_or("")
                                            .to_string();
                                        let val = v
                                            .get("value")
                                            .map(|x| match x {
                                                serde_json::Value::String(s) => s.clone(),
                                                other => other.to_string(),
                                            })
                                            .unwrap_or_default();
                                        if k.is_empty() {
                                            None
                                        } else {
                                            Some(Cmd::Setting(k, val))
                                        }
                                    }
                                    "market" => {
                                        let id = v
                                            .get("id")
                                            .and_then(|k| k.as_str())
                                            .unwrap_or("")
                                            .to_string();
                                        let on =
                                            v.get("on").and_then(|k| k.as_bool()).unwrap_or(true);
                                        if id.is_empty() {
                                            None
                                        } else {
                                            Some(Cmd::Market(id, on))
                                        }
                                    }
                                    _ => None,
                                };
                                let body = match cmd {
                                    Some(c) => {
                                        if tx.send(c).is_ok() {
                                            r#"{"ok":true}"#.to_string()
                                        } else {
                                            r#"{"ok":false,"error":"engine gone"}"#.to_string()
                                        }
                                    }
                                    None => r#"{"ok":false,"error":"bad command"}"#.to_string(),
                                };
                                axum::response::Response::builder()
                                    .header("content-type", "application/json")
                                    .body(axum::body::Body::from(body))
                                    .unwrap_or_else(|_| {
                                        axum::response::Response::new(axum::body::Body::from("{}"))
                                    })
                            }
                            Err(_) => axum::response::Response::builder()
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(r#"{"ok":false,"error":"bad json"}"#))
                                .unwrap_or_else(|_| {
                                    axum::response::Response::new(axum::body::Body::from("{}"))
                                }),
                        }
                    }
                }
            }),
        );

    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    println!(
        "xarb-server — {} mode on http://0.0.0.0:{port}  (dashboard: / · snapshot: /api/snapshot · control: POST /api/control)",
        if live { "live" } else { "sim" }
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

/// Serialize the typed snapshot into the dashboard JSON shape.
pub fn snapshot_json(engine: &mut Engine<SimVenue>, now_ms: u64, feed_note: &str) -> String {
    let snap = engine.snapshot(now_ms);
    let universe: Vec<serde_json::Value> = snap
        .universe
        .iter()
        .map(|v| {
            serde_json::json!({
                "id": v.spec.id,
                "label": v.spec.label,
                "asset": v.spec.asset,
                "windowSec": v.spec.window_sec,
                "enabled": v.enabled,
                "status": v.status,
                "secondsLeft": (v.seconds_left as i64),
                "price": v.price,
                "fv": v.fv,
                "fvDown": v.fv_down,
                "jump5s": v.jump5s,
                "sigmaEffPts": v.sigma_eff_pts,
                "sigmaEffBps": v.sigma_eff_bps,
                "pmBid": v.pm_bid,
                "pmAsk": v.pm_ask,
                "dnBid": v.dn_bid,
                "dnAsk": v.dn_ask,
                "netEdgeC": v.net_edge_c,
                "dnNetEdgeC": v.dn_net_edge_c,
                "trig": { "jump": v.trig.jump, "above60": v.trig.above60, "gap": v.trig.gap, "all": v.trig.all, "net": v.trig.net },
                "dnTrig": { "jump": v.dn_trig.jump, "above60": v.dn_trig.above60, "gap": v.dn_trig.gap, "all": v.dn_trig.all, "net": v.dn_trig.net },
                "capture": { "opportunities": v.capture.opportunities, "fired": v.capture.fired, "missed": v.capture.missed },
                "openPositions": v.open_positions,
                "hedgeActive": v.hedge_active,
                "hedgeQty": v.hedge_qty,
            })
        })
        .collect();
    let signals: Vec<serde_json::Value> = snap
        .signals
        .iter()
        .map(|s| {
            serde_json::json!({
                "id": s.id, "ts": s.ts, "market": s.market_label, "side": if s.side == 0 { "UP" } else { "DOWN" },
                "action": s.action.as_str(), "reason": s.reason, "fv": s.fv, "ask": s.ask,
                "edge": s.edge, "fillPrice": s.fill_price, "shares": s.shares, "netEdgeC": s.net_edge_c,
            })
        })
        .collect();
    let trades: Vec<serde_json::Value> = snap
        .trades
        .iter()
        .map(|t| {
            serde_json::json!({
                "id": t.id, "market": t.market_label, "side": if t.side == 0 { "UP" } else { "DOWN" },
                "shares": t.shares, "priceC": t.price_c, "status": t.status.as_str(),
                "pnlUsd": t.pnl_usd, "netEdgeC": t.net_edge_c, "hedgePnl": t.hedge_pnl_usd,
                "exitPxC": t.exit_px_c, "feeUsd": t.fee_usd,
            })
        })
        .collect();
    serde_json::json!({
        "ts": snap.ts,
        "running": snap.running,
        "mode": feed_note,
        "focusId": snap.focus_id,
        "marketsLive": snap.markets_live,
        "marketsTotal": snap.markets_total,
        "stats": {
            "pnlRealized": snap.stats.pnl_realized,
            "pnlUnrealized": snap.stats.pnl_unrealized,
            "pnlTotal": snap.stats.pnl_realized + snap.stats.pnl_unrealized,
            "trades": snap.stats.trades, "open": snap.stats.open,
            "wins": snap.stats.wins, "losses": snap.stats.losses, "exits": snap.stats.exits,
            "winRate": snap.stats.win_rate, "avgEdgeC": snap.stats.avg_edge_c,
            "stakedUsd": snap.stats.staked_usd,
        },
        "capture": {
            "opportunities": snap.capture.opportunities, "fired": snap.capture.fired,
            "missed": snap.capture.missed, "earlyExits": snap.early_exits,
            "avgNetEdgeC": snap.avg_net_edge_c,
        },
        "venue": {
            "journalEvents": engine.venue().journal_len(),
            "traderBalanceUsd": engine.venue().trader_balance() as f64 / 1e6,
            "invariantsOk": engine.venue().invariants_hold().is_ok(),
        },
        "settings": {
            "stakeUsd": engine.settings.stake_usd,
            "jumpThreshC": engine.settings.jump_thresh_c,
            "fvFloorC": engine.settings.fv_floor_c,
            "edgeThreshC": engine.settings.edge_thresh_c,
            "minNetEdgeC": engine.settings.min_net_edge_c,
            "hedgeRatio": engine.settings.hedge_ratio,
            "minCaptureC": engine.settings.min_capture_c,
            "sideDown": engine.settings.side_down,
        },
        "universe": universe,
        "signals": signals,
        "trades": trades,
    })
    .to_string()
}

/// Install the next window for every market that needs one (shared by both
/// drivers).
pub fn install_windows(
    engine: &mut Engine<SimVenue>,
    strike_of: impl Fn(&MarketSpec) -> f64,
    now_ms: u64,
) {
    for spec in UNIVERSE.iter() {
        if engine.needs_window(spec.id, now_ms) {
            let epoch = now_ms / 1_000 / spec.window_sec * spec.window_sec;
            let strike = strike_of(spec);
            let slug = xarb_core::slug_for(spec.series, epoch);
            let question = format!("{} Up or Down — window {}", spec.asset, epoch);
            engine
                .venue_mut()
                .list_series(spec.id, &slug, &question, epoch);
            engine.set_window(
                spec.id,
                WindowInfo {
                    start_epoch: epoch,
                    end_epoch: epoch + spec.window_sec,
                    slug,
                    question,
                    strike: Some(strike),
                    strike_estimated: false,
                    tokens_loaded: true,
                    accepting: true,
                },
            );
        }
    }
}

/// Mirror an observed book pair into the venue.
pub fn mirror_books(engine: &mut Engine<SimVenue>, id: &str, up: &BookTop, dn: &BookTop) {
    let epoch = engine
        .venue()
        .series_history(id)
        .last()
        .map(|m| m.epoch)
        .unwrap_or(0);
    if epoch == 0 {
        return;
    }
    let up_bids: Vec<(f64, f64)> = up.bids.iter().map(|l| (l.p * 100.0, l.s)).collect();
    let up_asks: Vec<(f64, f64)> = up.asks.iter().map(|l| (l.p * 100.0, l.s)).collect();
    let dn_bids: Vec<(f64, f64)> = dn.bids.iter().map(|l| (l.p * 100.0, l.s)).collect();
    let dn_asks: Vec<(f64, f64)> = dn.asks.iter().map(|l| (l.p * 100.0, l.s)).collect();
    engine
        .venue_mut()
        .mirror_market(id, epoch, (&up_bids, &up_asks), (&dn_bids, &dn_asks));
}

/// Default settings for the server run.
pub fn server_settings() -> Settings {
    Settings::default()
}
