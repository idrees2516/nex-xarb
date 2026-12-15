//! xarb-bench — the strategy-pipeline and venue-execution benchmarks of
//! the unified platform.
//!
//! Measures the two layers the merge created:
//!   1. the **strategy pipeline** — Binance tick → evaluate → trigger
//!      decision, per market, on the synthetic world (ns/µs class);
//!   2. the **execution venue** — signed FAK order → full Polymarket-model
//!      matching (signature, salt, reservation, complementary walk, fees,
//!      journal) → fill, compared against Polymarket Nex's published
//!      internal-exchange numbers (3.76 ms place, 100k cmd/s sustained).
//!
//! ```text
//! cargo run --release -p xarb-bench
//! ```

use std::time::Instant;

use xarb_core::{fv_eff, DetRng, FvModel, UNIVERSE};
use xarb_hft::LogHist;
use xarb_strategy::state::{BinanceQuote, BookTop, WindowInfo};
use xarb_strategy::synthetic::SyntheticFeed;
use xarb_strategy::{Engine, Settings};
use xarb_venue::{ExecutionVenue, OutcomeToken, SettlementVenue, SimVenue};

const T0_MS: u64 = 1_700_000_000_000;
const WARM: u64 = 2_000;
const N: u64 = 200_000;

fn main() {
    println!("xarb-bench — strategy pipeline × reverse-engineered venue");
    println!("(2-vCPU shared sandbox class · release build · internal timings)\n");

    // ── 1. numeric core ──────────────────────────────────────────────────
    bench("FV (Normal-Cdf digital, σ_eff in force)", N * 10, || {
        std::hint::black_box(fv_eff(
            std::hint::black_box(83_330.0),
            std::hint::black_box(83_200.0),
            std::hint::black_box(120.0),
            std::hint::black_box(15.5),
            FvModel::NormalCdf,
        ))
    });
    bench("σ effective (blend + floor + snap gate)", N, || {
        // a calib in steady state
        use xarb_core::{SigmaCalib, SigmaCfg};
        let mut cal = SigmaCalib::new(SigmaCfg::default());
        cal.observe_real(15.5);
        std::hint::black_box(cal.effective(1_700_000_000_000u64 + 1))
    });

    // ── 2. the strategy pipeline on the synthetic world ──────────────────
    let mut engine = Engine::new(Settings::default(), SimVenue::default());
    let mut feed = SyntheticFeed::new(42, T0_MS);
    for spec in UNIVERSE.iter() {
        let epoch = T0_MS / 1_000 / spec.window_sec * spec.window_sec;
        let strike = feed.price(spec.binance_sym);
        engine.venue_mut().list_series(
            spec.id,
            &xarb_core::slug_for(spec.series, epoch),
            "Up or Down?",
            epoch,
        );
        engine.set_window(
            spec.id,
            WindowInfo {
                start_epoch: epoch,
                end_epoch: epoch + spec.window_sec,
                slug: String::new(),
                question: String::new(),
                strike: Some(strike),
                strike_estimated: true,
                tokens_loaded: true,
                accepting: true,
            },
        );
        feed.set_window(spec, epoch, strike, 1000);
    }
    // warm the books + ring, then measure evaluate() per Binance tick
    let mut hist = LogHist::default();
    let mut t = T0_MS;
    for _ in 0..WARM {
        let ev = feed.step();
        t = feed.now_ms();
        for (sym, q) in &ev.binance {
            engine.on_binance_tick(sym, *q, t);
        }
        for (id, up, dn, fee) in &ev.pm {
            mirror(&mut engine, id, up, dn);
            engine.on_pm_book(id, up.clone(), dn.clone(), Some(*fee), t);
        }
    }
    let start = Instant::now();
    let mut ticks = 0u64;
    while ticks < 200_000 {
        let ev = feed.step();
        t = feed.now_ms();
        for (sym, q) in &ev.binance {
            let t0 = Instant::now();
            engine.on_binance_tick(sym, *q, t);
            hist.record(t0.elapsed().as_nanos() as u64);
            ticks += 1;
        }
        for (id, up, dn, fee) in &ev.pm {
            mirror(&mut engine, id, up, dn);
            engine.on_pm_book(id, up.clone(), dn.clone(), Some(*fee), t);
        }
    }
    let wall = start.elapsed().as_secs_f64();
    println!(
        "evaluate() per Binance tick ({} markets, both sides): p50 {:?} · p99 {:?} · max {:?}",
        UNIVERSE.len(),
        hist.percentile_ns(50.0),
        hist.percentile_ns(99.0),
        hist.max_ns()
    );
    println!("  sustained multi-market evaluation: {:.1}k ticks/s ({} ticks in {:.2}s, books + mirrors included)",
        ticks as f64 / wall / 1_000.0, ticks, wall);

    // ── 3. the venue — signed FAK fills on the RE engine ─────────────────
    let mut venue = SimVenue::default();
    let epoch = T0_MS / 1_000 / 300 * 300;
    venue.list_series("eth-5m", "eth-updown-5m-bench", "ETH Up or Down?", epoch);
    let mut lag = 0u64;
    let mut fill_hist = LogHist::default();
    let mut filled_total = 0u64;
    for i in 0..20_000u64 {
        // keep a resting two-sided book — refresh often enough that the
        // latency loop measures FILLS, not book-limited rejects
        if i % 10 == 0 {
            venue.mirror_market(
                "eth-5m",
                epoch,
                (
                    &[(48.0, 500.0), (47.0, 500.0)],
                    &[(52.0, 500.0), (53.0, 500.0)],
                ),
                (
                    &[(52.0, 500.0), (51.0, 500.0)],
                    &[(48.0, 500.0), (49.0, 500.0)],
                ),
            );
        }
        // round trips (buy → sell) keep both sides' inventory and cash
        // cycling — the honest steady-state of a taker churn
        let token = if i % 2 == 0 {
            OutcomeToken::Up
        } else {
            OutcomeToken::Down
        };
        let t0 = Instant::now();
        let fill = if i % 4 < 2 {
            venue.buy_taker("eth-5m", epoch, token, 5, 55.0, 1000)
        } else {
            venue.sell_taker("eth-5m", epoch, token, 5, 45.0, 1000)
        };
        fill_hist.record(t0.elapsed().as_nanos() as u64);
        if fill.filled() {
            filled_total += fill.shares;
        } else {
            lag += 1;
        }
    }
    println!("\nvenue taker FAK round-trips (sign → verify → match → journal → ack):");
    println!(
        "  p50 {:?} · p99 {:?} · max {:?} · {} fills · {} no-cross (inventory-cycle edge)",
        fill_hist.percentile_ns(50.0),
        fill_hist.percentile_ns(99.0),
        fill_hist.max_ns(),
        filled_total,
        lag
    );
    let per_s = 1.0 / (fill_hist.percentile_ns(50.0) as f64 / 1e9);
    println!(
        "  implied single-thread capacity ≈ {:.0}k orders/s (no IO, pure engine)",
        per_s / 1_000.0
    );

    // mirror latency (the live PM book → RE book path)
    let mut mirror_hist = LogHist::default();
    for _ in 0..2_000 {
        let t0 = Instant::now();
        venue.mirror_market(
            "eth-5m",
            epoch,
            (
                &[(48.0, 500.0), (47.0, 500.0), (46.0, 500.0)],
                &[(52.0, 500.0), (53.0, 500.0), (54.0, 500.0)],
            ),
            (
                &[(52.0, 500.0), (51.0, 500.0), (50.0, 500.0)],
                &[(48.0, 500.0), (49.0, 500.0), (50.0, 500.0)],
            ),
        );
        mirror_hist.record(t0.elapsed().as_nanos() as u64);
    }
    println!(
        "  mirror refresh (cancel-all + re-rest 12 orders): p50 {:?} · p99 {:?}",
        mirror_hist.percentile_ns(50.0),
        mirror_hist.percentile_ns(99.0)
    );

    // settlement (resolve + redeem)
    let mut settle_hist = LogHist::default();
    for i in 0..500u64 {
        let s = format!("s{i}");
        let ep = T0_MS / 1_000 + i * 600;
        venue.list_series(&s, &format!("slug{i}"), "Up or Down?", ep);
        venue.mirror_market(
            &s,
            ep,
            (&[(48.0, 500.0)], &[(52.0, 500.0)]),
            (&[(48.0, 500.0)], &[(52.0, 500.0)]),
        );
        let _ = venue.buy_taker(&s, ep, OutcomeToken::Up, 10, 55.0, 1000);
        let t0 = Instant::now();
        let _ = venue.settle_series(&s, ep, true);
        settle_hist.record(t0.elapsed().as_nanos() as u64);
    }
    println!(
        "  settle (resolve + redeem): p50 {:?} · p99 {:?}",
        settle_hist.percentile_ns(50.0),
        settle_hist.percentile_ns(99.0)
    );

    // ── 4. the head-to-head ──────────────────────────────────────────────
    println!("\n── vs Polymarket Nex published internal-exchange numbers ──");
    println!(
        "{:<38} {:>14} {:>14} {:>8}",
        "operation", "Nex p99", "this repo", "×"
    );
    let place_us = fill_hist.percentile_ns(99.0) as f64 / 1_000.0;
    row(
        "taker place (signed FAK, full model)",
        "3,760 µs",
        &format!("{place_us:.0} µs"),
        3_760.0 / place_us.max(1.0),
    );
    let settle_us = settle_hist.percentile_ns(99.0) as f64 / 1_000.0;
    row(
        "settle (resolve + redeem)",
        "—",
        &format!("{settle_us:.0} µs"),
        f64::NAN,
    );
    let ev_us = hist.percentile_ns(99.0) as f64 / 1_000.0;
    row(
        "evaluate (11 markets, both sides)",
        "—",
        &format!("{ev_us:.0} µs"),
        f64::NAN,
    );
    println!("\n(same measurement discipline as docs/NEX_COMPARISON.md — internal\n timings on a 2-vCPU sandbox, not end-to-end)");
    let _ = DetRng::new(1); // keep the dep tree honest for replay tooling
}

fn bench<T>(name: &str, n: u64, mut f: impl FnMut() -> T) {
    // warm
    for _ in 0..1_000 {
        let _ = f();
    }
    let t0 = Instant::now();
    for _ in 0..n {
        let _ = f();
    }
    let ns = t0.elapsed().as_nanos() as f64 / n as f64;
    if ns < 1_000.0 {
        println!("{name:<46} {ns:>8.0} ns/op");
    } else {
        println!("{name:<46} {ns:>8.1} µs/op", ns = ns / 1_000.0);
    }
}

fn row(name: &str, a: &str, b: &str, x: f64) {
    if x.is_finite() {
        println!("{:<38} {:>14} {:>14} {:>7.1}×", name, a, b, x);
    } else {
        println!("{:<38} {:>14} {:>14} {:>8}", name, a, b, "—");
    }
}

fn mirror(engine: &mut Engine<SimVenue>, id: &str, up: &BookTop, dn: &BookTop) {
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

/// Silence unused-BinanceQuote import pattern in some builds.
#[allow(dead_code)]
fn _unused(q: BinanceQuote) -> f64 {
    q.mid()
}
