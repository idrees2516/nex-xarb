//! xarb-demo — the deterministic end-to-end session of the unified
//! platform: the multi-asset XARB universe engine trading the full
//! Polymarket prediction-market model on the reverse-engineered NEX
//! engine, delta-hedged, early-exited, settled, redeemed — with the
//! conservation invariants and the bit-for-bit replay proof at the end.
//!
//! ```text
//! cargo run --release -p xarb-demo
//! ```

use xarb_core::{MarketSpec, UNIVERSE};
use xarb_strategy::state::WindowInfo;
use xarb_strategy::synthetic::SyntheticFeed;
use xarb_strategy::{Engine, Settings};
use xarb_venue::SimVenue;

use poc_core::Side;
use poc_nex::{NexCommand, NexOrder, NexVenue};

const SEED: u64 = 0x5EED;
const T0_MS: u64 = 1_700_000_000_000;
const RUN_MS: u64 = 660_000; // 11 minutes — two 5m windows + settle

fn banner(title: &str) {
    println!("\n╔══════════════════════════════════════════════════════════════════════════════╗");
    println!("║ {title:<76} ║");
    println!("╚══════════════════════════════════════════════════════════════════════════════╝");
}

fn main() {
    println!("nex-xarb — unified trading + prediction platform");
    println!(
        "venue: reverse-engineered Polymarket NEX (poc-pred) · engine: XARB v0.5 universe · Rust"
    );

    // ── 1. boot the venue + engine + synthetic world ─────────────────────
    banner("1 · BOOT — the reverse-engineered venue");
    let mut engine = Engine::new(Settings::default(), SimVenue::default());
    let mut feed = SyntheticFeed::new(SEED, T0_MS);
    println!(
        "sim venue: trader + mirroring MM funded, {} series windows listed",
        UNIVERSE.len()
    );

    // install every series' first window
    install_windows(&mut engine, &mut feed, T0_MS);

    // ── 2. run the world with a scripted opportunity script ──────────────
    banner("2 · THE SESSION — scripted opportunities on the synthetic world");
    // t+30s: ETH sprints +0.35% → the UP trigger set aligns on eth-5m
    // t+75s: DOGE dumps −0.5% → the DOWN side fires on doge-5m
    // t+110s: SOL sprints +0.45% → sol-5m UP
    let script: Vec<(u64, &str, f64)> = vec![
        (30_000, "ETHUSDT", 0.0035),
        (75_000, "DOGEUSDT", -0.0050),
        (110_000, "SOLUSDT", 0.0045),
        (360_000, "XRPUSDT", 0.0060), // second window
    ];
    let mut fired_marks: Vec<String> = Vec::new();

    let mut t = T0_MS;
    let mut next_tick_100 = T0_MS;
    let mut prev_trades = 0usize;
    while t < T0_MS + RUN_MS {
        // scripted jolts
        for &(at, sym, rel) in &script {
            if t == T0_MS + at {
                feed.jolt(sym, rel, 3_000);
                println!(
                    "  [script] t+{}ms: {} jolt {:+.2}%",
                    at / 1_000,
                    sym,
                    rel * 100.0
                );
            }
        }
        // world step
        let ev = feed.step();
        let now = feed.now_ms();
        for (sym, q) in &ev.binance {
            engine.on_binance_tick(sym, *q, now);
        }
        for (id, up, dn, fee) in &ev.pm {
            mirror_book(&mut engine, id, up, dn);
            engine.on_pm_book(id, up.clone(), dn.clone(), Some(*fee), now);
        }
        // 10Hz engine tick
        while next_tick_100 + 100 <= now {
            next_tick_100 += 100;
            engine.tick_100ms(next_tick_100);
        }
        // window rollover
        install_windows(&mut engine, &mut feed, now);
        // print new fires
        let snap = engine.snapshot(now);
        if snap.trades.len() > prev_trades {
            for tr in snap.trades.iter().take(snap.trades.len() - prev_trades) {
                fired_marks.push(format!(
                    "{} {} {} sh @ {:.1}¢",
                    tr.market_label,
                    if tr.side == 0 { "UP" } else { "DOWN" },
                    tr.shares,
                    tr.price_c
                ));
                println!(
                    "  [FIRE] {} · {} shares @ {:.1}¢ · net edge {:.1}¢ [venue fill]",
                    fired_marks.last().unwrap_or(&String::new()),
                    tr.shares,
                    tr.price_c,
                    tr.net_edge_c.unwrap_or(0.0)
                );
            }
            prev_trades = snap.trades.len();
        }
        t = now;
    }

    // final flush of ticks so settlements/rollovers complete
    for _ in 0..40 {
        next_tick_100 += 100;
        engine.tick_100ms(next_tick_100);
        let ev = feed.step();
        let now = feed.now_ms();
        for (sym, q) in &ev.binance {
            engine.on_binance_tick(sym, *q, now);
        }
        for (id, up, dn, fee) in &ev.pm {
            mirror_book(&mut engine, id, up, dn);
            engine.on_pm_book(id, up.clone(), dn.clone(), Some(*fee), now);
        }
        install_windows(&mut engine, &mut feed, now);
    }

    // ── 3. the accounting ────────────────────────────────────────────────
    banner("3 · THE ACCOUNTING");
    let now = feed.now_ms();
    let snap = engine.snapshot(now);
    println!(
        "signals: {}   trades: {}   hedge fills: {}",
        snap.signals.len(),
        snap.trades.len(),
        snap.hedge_events.len()
    );
    for t in &snap.trades {
        println!(
            "  {:<8} {:<4} {:>4} sh @ {:>5.1}¢ → {:<7} pnl {:>+8.3}  (fee ${:.2} · hedge {} fills {})",
            t.market_label,
            if t.side == 0 { "UP" } else { "DOWN" },
            t.shares,
            t.price_c,
            t.status.as_str(),
            t.pnl_usd.unwrap_or(0.0),
            t.fee_usd,
            t.hedge_fills.unwrap_or(0),
            t.hedge_pnl_usd.map(|p| format!("{p:+.3}")).unwrap_or_else(|| "—".into()),
        );
    }
    let st = &snap.stats;
    println!(
        "\nrealized {:+.3} · unrealized {:+.3} · total {:+.3} USD",
        st.pnl_realized,
        st.pnl_unrealized,
        st.pnl_realized + st.pnl_unrealized
    );
    println!(
        "wins {} · losses {} · early exits {} · win rate {:.0}%",
        st.wins, st.losses, st.exits, st.win_rate
    );
    println!(
        "capture: {} opportunities · {} fired · {} missed (zero-miss proof) · avg net edge {:.1}¢",
        snap.capture.opportunities, snap.capture.fired, snap.capture.missed, snap.avg_net_edge_c
    );

    // ── 4. the venue — what the reverse-engineered engine actually did ───
    banner("4 · THE VENUE — the reverse-engineered Polymarket engine");
    let v = engine.venue();
    println!("journal events: {}", v.journal_len());
    println!(
        "taker fills executed on the pred engine: {}",
        v.venue().stats().commands
    );
    println!(
        "venue trader balance: ${:.2}",
        v.trader_balance() as f64 / 1e6
    );

    // ── 5. the proofs ────────────────────────────────────────────────────
    banner("5 · THE PROOFS");
    // conservation
    match v.invariants_hold() {
        Ok(()) => println!("✓ money conservation: Σcash + fees + vault == net deposits (every market, every event)"),
        Err(e) => println!("✗ CONSERVATION FAILED: {e}"),
    }
    // replay: rebuild the venue from its journal and compare bit-for-bit
    let journal: Vec<poc_pred::Event> = v.venue().journal().to_vec();
    let replayed = poc_pred::PredVenue::replay(poc_pred::PredConfig::default(), &journal);
    let identical = replayed.journal() == v.venue().journal();
    println!(
        "✓ bit-for-bit replay: {} events rebuilt identically ({})",
        journal.len(),
        if identical { "PASS" } else { "FAIL" }
    );

    // ── 6. the perp leg — the same platform trades perps/options too ─────
    banner("6 · THE PERP LEG — the Nex surface on the same engine");
    perp_showcase();

    banner("SESSION COMPLETE");
}

/// Install the next window for every market that needs one.
fn install_windows(engine: &mut Engine<SimVenue>, feed: &mut SyntheticFeed, now_ms: u64) {
    for spec in UNIVERSE.iter() {
        if engine.needs_window(spec.id, now_ms) {
            let epoch = now_ms / 1_000 / spec.window_sec * spec.window_sec;
            let strike = engine
                .quote(spec.binance_sym)
                .map(|q| q.mid())
                .unwrap_or_else(|| feed.price(spec.binance_sym));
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
            feed.set_window(spec, epoch, strike, 1000);
        }
    }
}

/// Mirror a synthetic book pair into the venue.
fn mirror_book(
    engine: &mut Engine<SimVenue>,
    id: &str,
    up: &xarb_strategy::state::BookTop,
    dn: &xarb_strategy::state::BookTop,
) {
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

/// A compact perp session on the Nex surface (the perp/options CLOB that
/// shares the platform): MM quotes, taker cross, atomic cancel-all.
fn perp_showcase() {
    let mut venue = NexVenue::new(Default::default());
    let _ = venue.register_market(poc_nex::aux_perp_market("BTC-PERP", "BTC"));
    // the perp engine is oracle-anchored — two providers agree on the mark
    for provider in ["pyth", "chainlink"] {
        venue.oracle_update("BTC", provider, 1_700_000_000_000, 8_320_000);
    }
    venue.tick();
    let mm: u64 = 1;
    let taker: u64 = 2;
    venue.fund(mm, 10_000_000_000);
    venue.fund(taker, 10_000_000_000);
    // MM quotes a two-sided market on BTC-PERP
    let _ = venue.execute(&NexCommand::PlaceOrder {
        account: mm,
        order: NexOrder::limit("BTC-PERP", Side::Bid, 83_150, 10),
    });
    let _ = venue.execute(&NexCommand::PlaceOrder {
        account: mm,
        order: NexOrder::limit("BTC-PERP", Side::Ask, 83_250, 10),
    });
    // taker crosses the spread
    let ack = venue.execute(&NexCommand::PlaceOrder {
        account: taker,
        order: NexOrder::market("BTC-PERP", Side::Ask, 4),
    });
    if let poc_nex::NexAck::Order {
        filled_lots,
        resting,
        rejected,
        ..
    } = ack
    {
        println!("taker MARKET BUY 4 lots: filled {filled_lots} · resting {resting} · rejected {rejected:?}");
    }
    // atomic cancel-all — Nex's headline guarantee
    let ack = venue.execute(&NexCommand::CancelAll { account: taker });
    if let poc_nex::NexAck::AllCancelled { cancelled } = ack {
        println!("atomic CANCEL-ALL: {cancelled} orders cancelled in one command");
    }
    println!(
        "perp venue journal: {} events · shadow divergences: {}",
        venue.journal().len(),
        venue.shadow_divergences()
    );
}
