//! Multi-symbol Binance combined feed — the live driver of the v0.5 universe.
//!
//! Port of the TS engine's `BinanceFeed` (mini-services/xarb-engine):
//!   • one combined WebSocket (`/stream?streams=sym@bookTicker/sym@aggTrade/...`)
//!     for every symbol the enabled universe requires
//!   • **live re-subscribe** — the symbol set can change at runtime
//!     (`set_symbols`); the socket reconnects exactly when the set changes
//!   • per-symbol realized vol: 1-second log-return sampling → σ in the
//!     symbol's own points/√s (EWMA 0.7/0.3, clamped to ±8× of the warm
//!     start `p·0.0009`)
//!   • staggered REST fallback (one symbol per 500 ms) while the WS is down
//!   • every accepted tick fires the shared `on_tick` mpsc so the strategy
//!     engine evaluates exactly the markets keyed to that symbol
//!
//! This is the live-path feed. Sim/replay mode injects ticks directly into
//! the engine (see `xarb-strategy` and `xarb-demo`) — no network anywhere.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// Feed status codes (mirrors [`crate::binance`]).
pub const STATUS_CONNECTING: u8 = 0;
pub const STATUS_LIVE: u8 = 1;
pub const STATUS_DEGRADED: u8 = 2;
pub const STATUS_DOWN: u8 = 3;

/// One symbol's live quote state — exactly the TS `Quote` interface.
#[derive(Debug, Clone, Copy, Default)]
pub struct MultiQuote {
    pub best_bid: f64,
    pub best_ask: f64,
    pub last_price: f64,
    /// Realized vol in the symbol's own points per √second (1s-sampled).
    pub vol_pts: f64,
    pub ticks_per_min: f64,
    /// Server event time lag (ms) of the last trade print.
    pub lag_ms: f64,
    /// Monotonic-ish ms of the last accepted tick (staleness).
    pub at_ms: u64,
}

impl MultiQuote {
    /// Mid price (book mid when both sides are set, else last trade).
    pub fn mid(&self) -> f64 {
        if self.best_bid > 0.0 && self.best_ask > 0.0 {
            (self.best_bid + self.best_ask) * 0.5
        } else {
            self.last_price
        }
    }
}

/// Vol tracker: 1-second samples → log-return stdev in own points.
#[derive(Default)]
struct VolState {
    vol_pts: f64,
    samples: Vec<(u64, f64)>,
    init: f64,
}

impl VolState {
    fn push_sample(&mut self, t: u64, p: f64) {
        if self.samples.is_empty() && self.vol_pts <= 0.0 {
            // warm start: 9 bp of price in own points
            self.vol_pts = p * 0.0009;
            self.init = self.vol_pts;
            self.samples.push((t, p));
            return;
        }
        let last_t = self.samples.last().map(|s| s.0).unwrap_or(0);
        if t.saturating_sub(last_t) >= 1_000 {
            self.samples.push((t, p));
            if self.samples.len() > 121 {
                self.samples.remove(0);
            }
            self.recompute();
        }
    }

    fn recompute(&mut self) {
        if self.samples.len() < 30 {
            return;
        }
        let mut sum = 0.0;
        let mut sum2 = 0.0;
        let mut n = 0.0;
        for w in self.samples.windows(2) {
            let r = (w[1].1 / w[0].1).ln();
            sum += r;
            sum2 += r * r;
            n += 1.0;
        }
        let variance = (sum2 / n - (sum / n) * (sum / n)).max(0.0);
        let last_p = self.samples[self.samples.len() - 1].1;
        let pts = variance.sqrt() * last_p;
        // keep σ within 8× of the warm start until the window fills
        let lo = self.init / 8.0;
        let hi = self.init * 8.0;
        self.vol_pts = (0.7 * self.vol_pts + 0.3 * pts).min(hi).max(lo);
    }
}

#[derive(Default)]
struct CounterState {
    n: u64,
    tpm: f64,
    win_start: u64,
}

struct Inner {
    quotes: Mutex<HashMap<String, MultiQuote>>,
    vols: Mutex<HashMap<String, VolState>>,
    counters: Mutex<HashMap<String, CounterState>>,
    /// Current symbol set (sorted, deduped) — reconnect on change.
    symbols: Mutex<Vec<String>>,
    status: AtomicU8,
    ticks: AtomicU64,
}

/// Shared handle to the running multi-symbol feed.
pub struct BinanceMulti {
    inner: Arc<Inner>,
    /// Fired (symbol, quote) on every accepted tick — engine evaluation hook.
    pub on_tick: mpsc::UnboundedSender<(String, MultiQuote)>,
}

impl BinanceMulti {
    /// Spawn the feed on a dedicated thread with its own current-thread
    /// runtime. Returns the shared handle plus the tick receiver.
    pub fn spawn() -> (Arc<Self>, mpsc::UnboundedReceiver<(String, MultiQuote)>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let feed = Arc::new(Self {
            inner: Arc::new(Inner {
                quotes: Mutex::new(HashMap::new()),
                vols: Mutex::new(HashMap::new()),
                counters: Mutex::new(HashMap::new()),
                symbols: Mutex::new(Vec::new()),
                status: AtomicU8::new(STATUS_CONNECTING),
                ticks: AtomicU64::new(0),
            }),
            on_tick: tx,
        });
        let f = feed.clone();
        std::thread::Builder::new()
            .name("binance-multi".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap_or_else(|_| {
                        // a feed thread without IO makes no sense; crash loudly
                        std::process::abort();
                    });
                rt.block_on(async move {
                    let rest = f.clone();
                    tokio::spawn(async move {
                        // staggered REST fallback while the WS is down
                        loop {
                            if rest.inner.status.load(Ordering::Relaxed) != STATUS_LIVE {
                                rest.rest_sweep().await;
                            }
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                    });
                    f.run_ws().await;
                });
            })
            .expect("spawn binance-multi thread");
        (feed, rx)
    }

    /// (Re)set the symbol set — reconnects when the set actually changes.
    pub fn set_symbols(&self, syms: Vec<String>) {
        let mut next: Vec<String> = syms.into_iter().filter(|s| !s.is_empty()).collect();
        next.sort();
        next.dedup();
        let mut cur = self.inner.symbols.lock().unwrap_or_else(|e| e.into_inner());
        if *cur == next {
            return;
        }
        // drop state for symbols no longer required (keeps others warm)
        let keep: std::collections::HashSet<&String> = next.iter().collect();
        self.inner
            .quotes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, _| keep.contains(k));
        self.inner
            .vols
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, _| keep.contains(k));
        *cur = next;
    }

    pub fn quote(&self, sym: &str) -> Option<MultiQuote> {
        self.inner
            .quotes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(sym)
            .copied()
    }

    pub fn status(&self) -> u8 {
        self.inner.status.load(Ordering::Relaxed)
    }

    pub fn status_str(&self) -> &'static str {
        crate::binance::status_str(self.status())
    }

    pub fn ticks(&self) -> u64 {
        self.inner.ticks.load(Ordering::Relaxed)
    }

    pub fn symbols(&self) -> Vec<String> {
        self.inner
            .symbols
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Worst per-symbol tick lag (ms) — 0 when nothing has printed.
    pub fn worst_lag(&self) -> f64 {
        self.inner
            .quotes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|q| q.lag_ms)
            .fold(0.0_f64, f64::max)
    }

    /// Total ticks/min across every symbol.
    pub fn total_tpm(&self) -> f64 {
        self.inner
            .counters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|c| c.tpm)
            .sum()
    }

    // ── internals ──────────────────────────────────────────────────────

    fn accept(&self, sym: &str, q: MultiQuote, t_ms: u64) {
        self.inner.ticks.fetch_add(1, Ordering::Relaxed);
        // 1-second price sampling → realized vol EWMA (per symbol, own points)
        let vol = {
            let mut vols = self.inner.vols.lock().unwrap_or_else(|e| e.into_inner());
            let v = vols.entry(sym.to_string()).or_default();
            v.push_sample(q.at_ms.max(1), q.mid().max(q.last_price));
            v.vol_pts
        };
        // ticks-per-minute counter (10s window)
        let tpm = {
            let mut counters = self
                .inner
                .counters
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let c = counters.entry(sym.to_string()).or_default();
            c.n += 1;
            if t_ms.saturating_sub(c.win_start) >= 10_000 {
                let mins = (t_ms.saturating_sub(c.win_start)).max(1) as f64 / 60_000.0;
                c.tpm = c.n as f64 / mins;
                c.n = 0;
                c.win_start = t_ms;
            }
            c.tpm
        };
        let mut out = q;
        out.vol_pts = vol;
        out.ticks_per_min = tpm;
        self.inner
            .quotes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(sym.to_string(), out);
        let _ = self.on_tick.send((sym.to_string(), out));
    }

    async fn run_ws(&self) {
        let mut retries = 0u32;
        loop {
            let syms = self.symbols();
            if syms.is_empty() {
                self.inner
                    .status
                    .store(STATUS_CONNECTING, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            let streams = syms
                .iter()
                .flat_map(|s| {
                    let l = s.to_lowercase();
                    [format!("{l}@bookTicker"), format!("{l}@aggTrade")]
                })
                .collect::<Vec<_>>()
                .join("/");
            let url = format!("wss://stream.binance.com:9443/stream?streams={streams}");
            match tokio_tungstenite::connect_async(&url).await {
                Ok((mut ws, _)) => {
                    retries = 0;
                    self.inner.status.store(STATUS_LIVE, Ordering::Relaxed);
                    let _ = ws
                        .send(Message::Text("{\"method\":\"SUBSCRIBE\"}".into()))
                        .await;
                    loop {
                        // symbol set changed → reconnect with the new stream set
                        if self.symbols() != syms {
                            break;
                        }
                        match ws.next().await {
                            Some(Ok(Message::Text(txt))) => self.handle_frame(&txt),
                            Some(Ok(Message::Ping(p))) => {
                                let _ = ws.send(Message::Pong(p)).await;
                            }
                            Some(Ok(_)) => {}
                            Some(Err(_)) | None => break,
                        }
                    }
                }
                Err(_) => {}
            }
            self.inner.status.store(STATUS_DEGRADED, Ordering::Relaxed);
            let delay = (1_000_u64.saturating_mul(1 << retries.min(4))).min(15_000);
            retries += 1;
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }

    fn handle_frame(&self, raw: &str) {
        let now = xarb_core::now_ms();
        let v: serde_json::Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => return,
        };
        let data = match v.get("data") {
            Some(d) => d,
            None => return,
        };
        let stream = v.get("stream").and_then(|s| s.as_str()).unwrap_or("");
        let sym = stream.split('@').next().unwrap_or("").to_uppercase();
        if sym.is_empty() {
            return;
        }
        let ev = data.get("e").and_then(|e| e.as_str()).unwrap_or("");
        let mut q = self.quote(&sym).unwrap_or_default();
        match ev {
            "bookTicker" => {
                q.best_bid = data
                    .get("b")
                    .and_then(|x| x.as_str())
                    .and_then(|x| x.parse().ok())
                    .unwrap_or(q.best_bid);
                q.best_ask = data
                    .get("a")
                    .and_then(|x| x.as_str())
                    .and_then(|x| x.parse().ok())
                    .unwrap_or(q.best_ask);
                if q.best_bid > 0.0 && q.best_ask > 0.0 {
                    q.last_price = (q.best_bid + q.best_ask) * 0.5;
                }
                q.at_ms = now;
                self.accept(&sym, q, now);
            }
            "aggTrade" => {
                let p: f64 = data
                    .get("p")
                    .and_then(|x| x.as_str())
                    .and_then(|x| x.parse().ok())
                    .unwrap_or(0.0);
                let t_ms = data.get("T").and_then(|x| x.as_u64()).unwrap_or(now);
                if p > 0.0 {
                    q.last_price = p;
                    q.lag_ms = now.saturating_sub(t_ms) as f64;
                    q.at_ms = now;
                    self.accept(&sym, q, now);
                }
            }
            _ => {}
        }
    }

    async fn rest_sweep(&self) {
        let syms = self.symbols();
        if syms.is_empty() {
            return;
        }
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
        {
            Ok(c) => c,
            Err(_) => return,
        };
        for sym in &syms {
            let url = format!("https://api.binance.com/api/v3/ticker/bookTicker?symbol={sym}");
            if let Ok(resp) = client.get(&url).send().await {
                if let Ok(v) = resp.json::<serde_json::Value>().await {
                    let now = xarb_core::now_ms();
                    let bid = v
                        .get("bidPrice")
                        .and_then(|x| x.as_str())
                        .and_then(|x| x.parse::<f64>().ok())
                        .unwrap_or(0.0);
                    let ask = v
                        .get("askPrice")
                        .and_then(|x| x.as_str())
                        .and_then(|x| x.parse::<f64>().ok())
                        .unwrap_or(0.0);
                    if bid > 0.0 && ask > 0.0 {
                        let mut q = self.quote(sym).unwrap_or_default();
                        q.best_bid = bid;
                        q.best_ask = ask;
                        q.last_price = (bid + ask) * 0.5;
                        q.at_ms = now;
                        if self.status() != STATUS_LIVE {
                            self.inner.status.store(STATUS_DEGRADED, Ordering::Relaxed);
                        }
                        self.accept(sym, q, now);
                    }
                }
            }
            // stagger: one symbol per sweep tick (500 ms)
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vol_state_warm_start_and_ewma() {
        let mut v = VolState::default();
        v.push_sample(1_000, 83_200.0);
        // warm start = 9 bp of price
        assert!((v.vol_pts - 83_200.0 * 0.0009).abs() < 1e-9);
        // feed a smooth ramp of 1s samples — vol stays clamped near init
        for i in 1..200 {
            v.push_sample(
                1_000 + i * 1_000,
                83_200.0 * (1.0 + 0.0001 * (i % 7) as f64),
            );
        }
        // after ≥30 samples the EWMA runs; clamp keeps it within [init/8, init*8]
        assert!(v.vol_pts > 0.0);
        assert!(v.vol_pts <= 83_200.0 * 0.0009 * 8.0 + 1e-6);
    }

    #[test]
    fn vol_state_rejects_fast_samples() {
        let mut v = VolState::default();
        v.push_sample(1_000, 100.0);
        // 8 samples within 800 ms — every gap < 1 s, all ignored
        for i in 0..8 {
            v.push_sample(1_100 + i * 100, 100.0 + i as f64);
        }
        assert_eq!(v.samples.len(), 1);
        // exactly 1 s apart IS a sample (the TS cadence)
        v.push_sample(2_000, 101.0);
        assert_eq!(v.samples.len(), 2);
    }

    #[test]
    fn quote_mid_fallback() {
        let q = MultiQuote {
            last_price: 50.0,
            ..Default::default()
        };
        assert_eq!(q.mid(), 50.0);
        let q = MultiQuote {
            best_bid: 10.0,
            best_ask: 12.0,
            ..Default::default()
        };
        assert_eq!(q.mid(), 11.0);
    }
}
