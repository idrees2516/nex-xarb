//! End-to-end engine scenarios on the reverse-engineered venue — the Rust
//! ports of the TS v0.5 port-test suite's key cases, now executing REAL
//! orders on the poc-pred matching engine (signature gating, FAK fills,
//! fees, complementary matching, resolution and redemption).

use xarb_core::{fv_eff, FvModel, Level};
use xarb_strategy::state::{BinanceQuote, BookTop, WindowInfo, SIDE_UP};
use xarb_strategy::{Engine, Settings};
use xarb_venue::{OutcomeToken, SimVenue};

const T0: u64 = 1_700_000_000_000; // a 5m window boundary
const EPOCH: u64 = 1_700_000_000;

fn eng() -> Engine<SimVenue> {
    let mut s = Settings::default();
    s.stake_usd = 25.0;
    Engine::new(s, SimVenue::default())
}

fn window(strike: f64) -> WindowInfo {
    WindowInfo {
        start_epoch: EPOCH,
        end_epoch: EPOCH + 300,
        slug: "updown-test".into(),
        question: "Up or Down".into(),
        strike: Some(strike),
        strike_estimated: true,
        tokens_loaded: true,
        accepting: true,
    }
}

/// σ in the market's OWN points/√s: 15.5 BTC-anchored pts scaled by price.
fn vol_at(price: f64) -> f64 {
    xarb_core::scale_sigma_pts(15.5, price)
}

fn quote(bid: f64, ask: f64, last: f64) -> BinanceQuote {
    BinanceQuote {
        best_bid: bid,
        best_ask: ask,
        last_price: last,
        vol_pts: vol_at(last),
        ticks_per_min: 0.0,
        lag_ms: 0.0,
    }
}

fn book(bid_c: f64, bid_sz: f64, ask_c: f64, ask_sz: f64) -> BookTop {
    BookTop {
        bid: Some(bid_c),
        bid_sz,
        ask: Some(ask_c),
        ask_sz,
        asks: vec![
            Level {
                p: ask_c / 100.0,
                s: ask_sz,
            },
            Level {
                p: (ask_c + 1.0) / 100.0,
                s: ask_sz * 2.0,
            },
        ],
        bids: vec![
            Level {
                p: bid_c / 100.0,
                s: bid_sz,
            },
            Level {
                p: (bid_c - 1.0) / 100.0,
                s: bid_sz * 2.0,
            },
        ],
        age_ms: 0,
    }
}

/// Mirror a pair of observed books into the venue (cents ladders).
fn mirror(e: &mut Engine<SimVenue>, id: &str, up: &BookTop, dn: &BookTop) {
    let up_bids: Vec<(f64, f64)> = up.bids.iter().map(|l| (l.p * 100.0, l.s)).collect();
    let up_asks: Vec<(f64, f64)> = up.asks.iter().map(|l| (l.p * 100.0, l.s)).collect();
    let dn_bids: Vec<(f64, f64)> = dn.bids.iter().map(|l| (l.p * 100.0, l.s)).collect();
    let dn_asks: Vec<(f64, f64)> = dn.asks.iter().map(|l| (l.p * 100.0, l.s)).collect();
    e.venue_mut()
        .mirror_market(id, EPOCH, (&up_bids, &up_asks), (&dn_bids, &dn_asks));
}

/// The spec example, generalized: strike 3,328 → ETH sprints to 3,333.3 →
/// FV ≈ 77¢ while the venue mirrors a stale 53¢ ask → all conditions align
/// → EXECUTED on the reverse-engineered engine.
#[test]
fn spec_example_fires_on_the_re_venue() {
    let mut e = eng();
    e.set_window("eth-5m", window(3_328.0));
    e.venue_mut()
        .list_series("eth-5m", "eth-updown-5m-1700", "ETH Up or Down?", EPOCH);
    // strike-anchored start: FV ≈ 52¢ at K
    e.on_binance_tick("ETHUSDT", quote(3_327.9, 3_328.1, 3_328.0), T0 + 1_000);
    // stale PM book quoting ~53¢
    let stale = book(51.0, 500.0, 53.0, 500.0);
    let stale_dn = book(47.0, 500.0, 49.0, 500.0);
    e.on_pm_book(
        "eth-5m",
        stale.clone(),
        stale_dn.clone(),
        Some(1000),
        T0 + 1_100,
    );

    // 6 seconds later: ETH sprints +8.5 (≈ +0.26%) → FV jumps to ~79¢
    let t_sprint = T0 + 7_000;
    e.on_binance_tick("ETHUSDT", quote(3_336.4, 3_336.6, 3_336.5), t_sprint);
    // PM is STILL quoting ~53¢ (the lag the strategy monetizes) — mirror it
    mirror(&mut e, "eth-5m", &stale, &stale_dn);
    e.on_pm_book("eth-5m", stale, stale_dn, Some(1000), t_sprint + 50);

    let snap = e.snapshot(t_sprint + 100);
    assert_eq!(
        snap.trades.len(),
        1,
        "one trade must fire — signals: {:?}",
        snap.signals
            .iter()
            .map(|s| (s.action.as_str(), s.reason.clone()))
            .collect::<Vec<_>>()
    );
    let t = &snap.trades[0];
    assert_eq!(t.market, "eth-5m");
    assert_eq!(t.side, SIDE_UP);
    assert_eq!(t.status.as_str(), "OPEN");
    // filled on the venue: walked the 53¢ level ($25 stake / 0.53 ≈ 47 sh)
    assert!(t.shares >= 40 && t.shares <= 48, "shares {}", t.shares);
    assert!((t.price_c - 53.0).abs() < 1e-6, "fill px {}¢", t.price_c);
    // entry fee actually charged by the venue: 1000 bps on the notional
    let expect_fee = 0.53 * 0.10 * t.shares as f64;
    assert!(
        (t.fee_usd - expect_fee).abs() < 0.02,
        "fee {} vs {}",
        t.fee_usd,
        expect_fee
    );
    // hedge opened: fractional delta short on ETH
    assert!(t.hedge_fills.unwrap_or(0) >= 1, "hedge must open");
    assert!(t.hedge_qty.unwrap_or(0.0) > 0.0);
    // the venue actually holds the trader's shares now
    assert_eq!(
        e.venue().trader_shares("eth-5m", EPOCH, OutcomeToken::Up),
        t.shares
    );
    assert!(e.venue().invariants_hold().is_ok());
}

/// The full-ratio mid-gamma entry the cost gate rejects: hedging a 5m
/// digital near the money costs ≈ the whole edge — no fire.
#[test]
fn cost_gate_rejects_full_ratio_mid_gamma() {
    let mut e = eng();
    e.apply_setting("hedgeRatio", "1.0"); // full replication cost
    e.set_window("btc-5m", window(83_200.0));
    e.venue_mut()
        .list_series("btc-5m", "btc-updown-5m-1700", "BTC Up or Down?", EPOCH);
    e.on_binance_tick("BTCUSDT", quote(83_199.9, 83_200.1, 83_200.0), T0 + 1_000);
    // the original spec book: stale 56¢ ask against a 77.8¢ FV
    let stale = book(55.0, 500.0, 56.0, 500.0);
    let stale_dn = book(44.0, 500.0, 45.0, 500.0);
    e.on_pm_book(
        "btc-5m",
        stale.clone(),
        stale_dn.clone(),
        Some(1000),
        T0 + 1_100,
    );
    // periodic ticks keep the 20s FV ring populated; the spec sprint
    // (+130 pts) lands with exactly 120 s left — the original example
    for k in 1..=89u64 {
        e.on_binance_tick(
            "BTCUSDT",
            quote(83_199.9, 83_200.1, 83_200.0),
            T0 + k * 2_000,
        );
    }
    let t_sprint = T0 + 180_000;
    e.on_binance_tick("BTCUSDT", quote(83_329.9, 83_330.1, 83_330.0), t_sprint);
    mirror(&mut e, "btc-5m", &stale, &stale_dn);
    e.on_pm_book("btc-5m", stale, stale_dn, Some(1000), t_sprint + 50);

    let snap = e.snapshot(t_sprint + 100);
    assert!(
        snap.trades.is_empty(),
        "the cost gate must refuse the full-ratio mid-gamma entry"
    );
    // and the refusal is logged with an explicit reason (zero-miss proof)
    assert!(
        snap.signals.iter().any(|s| s.reason.contains("net edge")),
        "found: {:?}",
        snap.signals
            .iter()
            .map(|s| s.reason.clone())
            .collect::<Vec<_>>()
    );
}

/// The DOWN side mirrors the trigger: FV collapses → DOWN fires.
#[test]
fn down_side_fires_on_mirror_trigger() {
    let mut e = eng();
    e.set_window("sol-5m", window(210.0));
    e.venue_mut()
        .list_series("sol-5m", "sol-updown-5m-1700", "SOL Up or Down?", EPOCH);
    e.on_binance_tick("SOLUSDT", quote(209.98, 210.02, 210.0), T0 + 1_000);
    // start with UP-favored pricing
    let stale = book(63.0, 500.0, 65.0, 500.0);
    let stale_dn = book(35.0, 500.0, 37.0, 500.0);
    e.on_pm_book(
        "sol-5m",
        stale.clone(),
        stale_dn.clone(),
        Some(1000),
        T0 + 1_100,
    );
    // SOL dumps −1.7%: FV_UP collapses, FV_DN > 60
    let t_sprint = T0 + 7_000;
    e.on_binance_tick("SOLUSDT", quote(206.4, 206.5, 206.45), t_sprint);
    // stale book still prices UP at 65¢ → DOWN ask 37¢ is way under FV_DN
    mirror(&mut e, "sol-5m", &stale, &stale_dn);
    e.on_pm_book("sol-5m", stale, stale_dn, Some(1000), t_sprint + 50);

    let snap = e.snapshot(t_sprint + 100);
    assert_eq!(snap.trades.len(), 1);
    let t = &snap.trades[0];
    assert_eq!(
        t.side,
        xarb_strategy::state::SIDE_DOWN,
        "the DOWN side must fire"
    );
    assert!((t.price_c - 37.0).abs() < 1e-6, "fill px {}", t.price_c);
    assert_eq!(
        e.venue().trader_shares("sol-5m", EPOCH, OutcomeToken::Down),
        t.shares
    );
    assert!(e.venue().invariants_hold().is_ok());
}

/// Early exit: after the entry, PM re-converges — the exit engine sells
/// back at the bid on the venue and banks the captured edge.
#[test]
fn early_exit_banks_the_reprice() {
    let mut e = eng();
    e.set_window("eth-5m", window(3_328.0));
    e.venue_mut()
        .list_series("eth-5m", "eth-updown-5m-1700", "ETH Up or Down?", EPOCH);
    e.on_binance_tick("ETHUSDT", quote(3_327.9, 3_328.1, 3_328.0), T0 + 1_000);
    let stale = book(51.0, 500.0, 53.0, 500.0);
    let stale_dn = book(47.0, 500.0, 49.0, 500.0);
    e.on_pm_book(
        "eth-5m",
        stale.clone(),
        stale_dn.clone(),
        Some(1000),
        T0 + 1_100,
    );
    let t_sprint = T0 + 7_000;
    e.on_binance_tick("ETHUSDT", quote(3_336.4, 3_336.6, 3_336.5), t_sprint);
    mirror(&mut e, "eth-5m", &stale, &stale_dn);
    e.on_pm_book("eth-5m", stale, stale_dn, Some(1000), t_sprint + 50);
    let entry = e.snapshot(t_sprint + 100).trades[0].clone();

    // PM catches up: reprice the book to fair (bid 74¢, deep) and mirror it
    let t_conv = T0 + 20_000;
    e.on_binance_tick("ETHUSDT", quote(3_333.1, 3_333.3, 3_333.2), t_conv);
    let converged = book(74.0, 2_000.0, 76.0, 2_000.0);
    let converged_dn = book(24.0, 2_000.0, 26.0, 2_000.0);
    mirror(&mut e, "eth-5m", &converged, &converged_dn);
    e.on_pm_book("eth-5m", converged, converged_dn, Some(1000), t_conv + 50);
    // run the 100ms exit ticks
    for k in 0..5 {
        e.tick_100ms(t_conv + 100 + k * 100);
    }

    let snap = e.snapshot(t_conv + 700);
    let t = snap.trades.iter().find(|t| t.id == entry.id).unwrap();
    assert_eq!(t.status.as_str(), "EXITED", "must exit on reprice");
    let exit_px = t.exit_px_c.unwrap();
    assert!(exit_px >= 73.0, "exit px {exit_px}");
    // banked edge ≈ exit − entry ≈ 21¢/share gross; the venue charges its
    // notional-shaped taker fee on BOTH legs ($2.49 entry + $3.48 exit on
    // 47 sh), so the net after fees + hedge slippage lands ≈ +$3.4
    assert!(t.pnl_usd.unwrap() > 2.0, "pnl {}", t.pnl_usd.unwrap());
    // shares sold back on the venue
    assert_eq!(
        e.venue().trader_shares("eth-5m", EPOCH, OutcomeToken::Up),
        0
    );
    assert!(e.venue().invariants_hold().is_ok());
}

/// Settlement: hold to window close, UP wins → venue resolves + redeems,
/// PnL is exactly shares − cost − fees (+ hedge), conservation holds.
#[test]
fn settlement_won_on_venue_resolution() {
    let mut e = eng();
    e.set_window("eth-5m", window(3_328.0));
    e.venue_mut()
        .list_series("eth-5m", "eth-updown-5m-1700", "ETH Up or Down?", EPOCH);
    e.on_binance_tick("ETHUSDT", quote(3_327.9, 3_328.1, 3_328.0), T0 + 1_000);
    let stale = book(51.0, 500.0, 53.0, 500.0);
    let stale_dn = book(47.0, 500.0, 49.0, 500.0);
    e.on_pm_book(
        "eth-5m",
        stale.clone(),
        stale_dn.clone(),
        Some(1000),
        T0 + 1_100,
    );
    let t_sprint = T0 + 7_000;
    e.on_binance_tick("ETHUSDT", quote(3_336.4, 3_336.6, 3_336.5), t_sprint);
    mirror(&mut e, "eth-5m", &stale, &stale_dn);
    e.on_pm_book("eth-5m", stale, stale_dn, Some(1000), t_sprint + 50);
    let entry = e.snapshot(t_sprint + 100).trades[0].clone();
    assert_eq!(entry.status.as_str(), "OPEN");

    // roll to the end of the window with the price still above strike
    let t_end = (EPOCH + 300) * 1_000;
    e.on_binance_tick("ETHUSDT", quote(3_334.0, 3_334.2, 3_334.1), t_end - 5_000);
    e.tick_100ms(t_end + 250); // 200ms past close → settle

    let snap = e.snapshot(t_end + 300);
    let t = snap.trades.iter().find(|t| t.id == entry.id).unwrap();
    assert_eq!(
        t.status.as_str(),
        "WON",
        "UP won (final 3334 > strike 3328)"
    );
    // exact PnL: shares×$1 − cost − fee + hedge pnl
    let expect = t.shares as f64 - t.cost_usd - t.fee_usd + t.hedge_pnl_usd.unwrap_or(0.0);
    assert!((t.pnl_usd.unwrap() - expect).abs() < 1e-9);
    // venue: redeemed — shares gone, proceeds credited
    assert_eq!(
        e.venue().trader_shares("eth-5m", EPOCH, OutcomeToken::Up),
        0
    );
    assert!(
        e.venue().invariants_hold().is_ok(),
        "money conservation after settlement"
    );
    // window rolled — the driver must supply the next one
    assert!(e.needs_window("eth-5m", t_end + 300));
}

/// The cooldown + max-trades guards: no second fire in the same window.
#[test]
fn max_trades_per_window_guard() {
    let mut e = eng();
    e.set_window("doge-5m", window(0.42));
    e.venue_mut()
        .list_series("doge-5m", "doge-updown-5m-1700", "DOGE Up or Down?", EPOCH);
    e.on_binance_tick("DOGEUSDT", quote(0.419_99, 0.420_01, 0.42), T0 + 1_000);
    let stale = book(51.0, 500.0, 53.0, 500.0);
    let stale_dn = book(47.0, 500.0, 49.0, 500.0);
    e.on_pm_book(
        "doge-5m",
        stale.clone(),
        stale_dn.clone(),
        Some(1000),
        T0 + 1_100,
    );
    // fire once
    let t1 = T0 + 7_000;
    e.on_binance_tick("DOGEUSDT", quote(0.423_8, 0.424_0, 0.423_9), t1);
    mirror(&mut e, "doge-5m", &stale, &stale_dn);
    e.on_pm_book(
        "doge-5m",
        stale.clone(),
        stale_dn.clone(),
        Some(1000),
        t1 + 50,
    );
    assert_eq!(e.snapshot(t1 + 100).trades.len(), 1);
    // re-arm the trigger with dip→sprint cycles (a constant price has no
    // 5s jump): each sprint re-triggers try_fire, which the window guard
    // must refuse — one open position already
    for k in 0..4u64 {
        let t_dip = T0 + 12_000 + k * 12_000;
        let t_sprint2 = t_dip + 6_000;
        e.on_binance_tick("DOGEUSDT", quote(0.419_9, 0.420_1, 0.420_0), t_dip);
        e.on_binance_tick("DOGEUSDT", quote(0.423_8, 0.424_0, 0.423_9), t_sprint2);
        e.on_pm_book(
            "doge-5m",
            stale.clone(),
            stale_dn.clone(),
            Some(1000),
            t_sprint2 + 50,
        );
    }
    let snap = e.snapshot(T0 + 70_000);
    assert_eq!(snap.trades.len(), 1, "max 1 trade per window (default)");
    assert!(
        snap.signals
            .iter()
            .any(|s| s.reason.contains("already open") || s.reason.contains("max trades")),
        "guard must log: {:?}",
        snap.signals
            .iter()
            .map(|s| s.reason.clone())
            .collect::<Vec<_>>()
    );
}

/// Determinism: the same event stream → identical trades and signals.
#[test]
fn deterministic_replay_of_the_same_stream() {
    fn run() -> (Vec<(u64, String, u64, f64, f64, f64)>, String) {
        let mut e = eng();
        e.set_window("eth-5m", window(3_328.0));
        e.venue_mut()
            .list_series("eth-5m", "eth-updown-5m-1700", "ETH Up or Down?", EPOCH);
        for i in 0..60u64 {
            let px = 3_328.0 + ((i as f64) * 0.09).sin() * 2.0;
            let t = T0 + i * 500;
            e.on_binance_tick("ETHUSDT", quote(px - 0.1, px + 0.1, px), t);
            if t % 2_000 == 0 {
                let b = book(51.0, 500.0, 53.0, 500.0);
                let d = book(47.0, 500.0, 49.0, 500.0);
                mirror(&mut e, "eth-5m", &b, &d);
                e.on_pm_book("eth-5m", b, d, Some(1000), t + 50);
            }
        }
        let snap = e.snapshot(T0 + 60_000);
        let trades = snap
            .trades
            .iter()
            .map(|t| {
                (
                    t.id,
                    t.market.clone(),
                    t.shares,
                    t.price_c,
                    t.cost_usd,
                    t.fee_usd,
                )
            })
            .collect();
        let signals = snap
            .signals
            .iter()
            .map(|s| format!("{}:{}:{}", s.id, s.action.as_str(), s.reason))
            .collect::<Vec<_>>()
            .join("|");
        (trades, signals)
    }
    let a = run();
    let b = run();
    assert_eq!(a.0, b.0, "trades must be bit-identical");
    assert_eq!(a.1, b.1, "signals must be bit-identical");
}

/// FV model spec point through the public API: strike 3,328, S 3,333.3,
/// τ=120s, σ_eff 15.5 BTC-anchored → ETH own pts → Φ(z) ≈ 78¢.
#[test]
fn fv_model_spec_point_via_public_api() {
    let sigma_eth = xarb_core::scale_sigma_pts(15.5, 3_328.0);
    let out = fv_eff(3_333.3, 3_328.0, 120.0, sigma_eth, FvModel::NormalCdf);
    // +5.3 move, sd = 0.6205×√120 ≈ 6.797 → z ≈ 0.78 → Φ ≈ 78¢
    assert!(out.value > 74.0 && out.value < 82.0, "FV {}¢", out.value);
}
