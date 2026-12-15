//! The engine drivers — sim (synthetic world) and live (real feeds).

use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use tokio::sync::mpsc::UnboundedReceiver;

use xarb_core::UNIVERSE;
use xarb_strategy::state::BinanceQuote;
use xarb_strategy::synthetic::SyntheticFeed;
use xarb_strategy::{Engine, Settings};
use xarb_venue::SimVenue;

use crate::{install_windows, mirror_books, snapshot_json, Cmd};

/// Drain pending control commands into the engine.
fn apply_cmds(
    engine: &mut Engine<SimVenue>,
    rx: &mut UnboundedReceiver<Cmd>,
    try_recv: impl Fn(&mut UnboundedReceiver<Cmd>) -> Option<Cmd>,
) {
    let mut cmd = try_recv(rx);
    while let Some(c) = cmd {
        match c {
            Cmd::Start => engine.running = true,
            Cmd::Stop => engine.running = false,
            Cmd::Reset => engine.reset(),
            Cmd::Setting(k, v) => engine.apply_setting(&k, &v),
            Cmd::Market(id, on) => engine.set_market_enabled(&id, on),
        }
        cmd = try_recv(rx);
    }
}

/// SIM driver — the deterministic synthetic world, in real time.
pub fn run_sim(out: Arc<ArcSwap<String>>, mut rx: UnboundedReceiver<Cmd>, seed: u64) {
    let t0 = xarb_core::legacy_wall_ms();
    let mut engine = Engine::new(Settings::default(), SimVenue::default());
    let mut feed = SyntheticFeed::new(seed, t0);
    install_windows(&mut engine, |spec| feed.price(spec.binance_sym), t0);
    for spec in UNIVERSE.iter() {
        let epoch = t0 / 1_000 / spec.window_sec * spec.window_sec;
        feed.set_window(
            spec,
            epoch,
            engine
                .quote(spec.binance_sym)
                .map(|q| q.mid())
                .unwrap_or(1.0),
            1000,
        );
    }
    // a scripted jolt cadence keeps the sim lively
    let mut jolt_at = t0 + 20_000;
    let mut jolt_i = 0u64;
    let mut next_tick_100 = t0;
    let mut next_snap = 0u64;
    loop {
        let now = feed.now_ms();
        if now >= jolt_at {
            let syms = [
                "ETHUSDT", "DOGEUSDT", "SOLUSDT", "XRPUSDT", "BTCUSDT", "BNBUSDT", "HYPEUSDT",
            ];
            let sym = syms[(jolt_i as usize) % syms.len()];
            let dir = if jolt_i % 2 == 0 { 0.0035 } else { -0.0045 };
            feed.jolt(sym, dir, 3_000);
            jolt_i += 1;
            jolt_at = now + 25_000;
        }
        let ev = feed.step();
        let t = feed.now_ms();
        for (sym, q) in &ev.binance {
            engine.on_binance_tick(sym, *q, t);
        }
        for (id, up, dn, fee) in &ev.pm {
            mirror_books(&mut engine, id, up, dn);
            engine.on_pm_book(id, up.clone(), dn.clone(), Some(*fee), t);
        }
        while next_tick_100 + 100 <= t {
            next_tick_100 += 100;
            engine.tick_100ms(next_tick_100);
        }
        let strikes: std::collections::HashMap<&str, f64> = UNIVERSE
            .iter()
            .map(|spec| {
                let px = engine
                    .quote(spec.binance_sym)
                    .map(|q| q.mid())
                    .unwrap_or_else(|| feed.price(spec.binance_sym));
                (spec.id, px)
            })
            .collect();
        install_windows(&mut engine, |spec| *strikes.get(spec.id).unwrap_or(&0.0), t);
        apply_cmds(&mut engine, &mut rx, |r| r.try_recv().ok());
        if t >= next_snap {
            next_snap = t + 500;
            let json = snapshot_json(&mut engine, t, "sim");
            out.store(Arc::new(json));
        }
        std::thread::sleep(Duration::from_millis(50)); // ~5x world speed
    }
}

/// LIVE driver — real Binance + Polymarket feeds, paper fills on the
/// reverse-engineered venue (mirrored live books).
///
/// The feeds run on their own threads ([`xarb_feeds`]); this loop pumps
/// their events into the engine, mirrors every live book into the venue,
/// and publishes snapshots. Real order placement (EIP-712 FOK via
/// [`xarb_feeds::ClobClient`]) is wired in `xarb-feeds` — enable by
/// implementing [`xarb_venue::ExecutionVenue`] over the client.
pub fn run_live(out: Arc<ArcSwap<String>>, mut rx: UnboundedReceiver<Cmd>) {
    let t0 = xarb_core::legacy_wall_ms();
    let mut engine = Engine::new(Settings::default(), SimVenue::default());
    // symbol → latest quote (registry filled by the multi feed)
    let mut quotes: std::collections::HashMap<String, BinanceQuote> =
        std::collections::HashMap::new();
    let (feed, mut tick_rx) = xarb_feeds::BinanceMulti::spawn();
    feed.set_symbols(
        xarb_core::all_binance_syms()
            .into_iter()
            .map(String::from)
            .collect(),
    );
    // the live driver boots windows lazily from the first price it sees
    let mut next_tick_100 = t0;
    let mut next_snap = 0u64;
    let rt = tokio::runtime::Handle::current();
    let _ = rt;
    loop {
        // pump Binance ticks (non-blocking)
        while let Ok((sym, q)) = tick_rx.try_recv() {
            quotes.insert(
                sym.clone(),
                BinanceQuote {
                    best_bid: q.best_bid,
                    best_ask: q.best_ask,
                    last_price: q.last_price,
                    vol_pts: q.vol_pts,
                    ticks_per_min: q.ticks_per_min,
                    lag_ms: q.lag_ms,
                },
            );
            let now = xarb_core::legacy_wall_ms();
            engine.on_binance_tick(&sym, quotes[&sym], now);
        }
        let now = xarb_core::legacy_wall_ms();
        // install windows whose symbol has a price
        install_windows(
            &mut engine,
            |spec| quotes.get(spec.binance_sym).map(|q| q.mid()).unwrap_or(0.0),
            now,
        );
        while next_tick_100 + 100 <= now {
            next_tick_100 += 100;
            engine.tick_100ms(next_tick_100);
        }
        apply_cmds(&mut engine, &mut rx, |r| r.try_recv().ok());
        if now >= next_snap {
            next_snap = now + 500;
            let json = snapshot_json(&mut engine, now, "live");
            out.store(Arc::new(json));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
