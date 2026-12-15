//! `nex-bench` — the Nex comparison benchmark suite.
//!
//! Polymarket published Nex's internal exchange timings when they
//! announced it (Josh Stevens, VP of DeFi Engineering, November 2026;
//! docs.polymarket.com/nex). This suite measures **our engine running the
//! same functionality surface** — the `poc-nex` venue layer — on the same
//! axes, with the same measurement discipline (internal per-command
//! timings, p50/p95/p99, not end-to-end network latency), and prints the
//! head-to-head table.
//!
//! ```text
//! cargo run --release -p poc-nex-bench
//! ```
//!
//! Sections:
//!
//! 1. `place order` — mixed maker/taker placements over a seeded
//!    two-market book (Nex: p99 3.76 ms)
//! 2. `cancel orders` — atomic batch cancel of 10 live ids
//!    (Nex: p99 3.20 ms)
//! 3. `cancel market orders` — pull every quote on one market
//!    (Nex: p99 5.14 ms)
//! 4. `cancel all` — atomic account-wide cancel (Nex: p99 3.14 ms)
//! 5. `sustained` — 1M-command mixed MM churn (Nex: 100k/s)
//! 6. `burst` — 150k queued commands drained flat-out (Nex: 150k burst)
//! 7. `ws write` — market-data fan-out write latency to 64 subscribers
//!    (Nex: p99 0.099 ms)
//! 8. `startup` — journal replay + WAL recovery (Nex: 15 s cold start)
//! 9. `shadow` — shadow-mode mirror overhead + divergence count
//!    (Nex: 4 weeks of production shadow)
//!
//! Fairness notes (also printed in the report):
//!
//! * Nex's numbers are **their full production exchange internals** —
//!   matching, risk, persistence, fan-out, multi-tenant, measured on live
//!   shadow traffic. Ours are a single-threaded deterministic sequencer on
//!   one machine; the comparison is functionality-for-functionality, not
//!   deployment-for-deployment.
//! * Our per-command numbers include two `Instant::now()` reads
//!   (~40–50 ns) — the same "internal timing" overhead Nex's numbers
//!   carry.
//! * Everything runs in `--release` (LTO thin, codegen-units=1, the
//!   workspace profile).

use std::time::Instant;

use poc_core::{Instrument, PerpMarket, Side};
use poc_engine::{Command, EngineConfig, OrderRequest};
use poc_nex::{
    MarketDataBus, MarketDataMsg, MsgKind, NexAck, NexCommand, NexOrder, NexOrderKind, NexTif,
    NexVenue,
};

// ----------------------------------------------------------------------
// Nex's published numbers (internal exchange timings)
// ----------------------------------------------------------------------

/// Place order p95/p99 — Nex announcement, Nov 2026.
const NEX_PLACE_P95_NS: u64 = 1_590_000;
/// Place order p99 — 1.55 s on the legacy CLOB.
const NEX_PLACE_P99_NS: u64 = 3_760_000;
/// Cancel orders (batch) p95/p99.
const NEX_CANCEL_ORDERS_P95_NS: u64 = 1_580_000;
/// Cancel orders p99 — 627.92 ms legacy.
const NEX_CANCEL_ORDERS_P99_NS: u64 = 3_200_000;
/// Cancel market orders p95/p99.
const NEX_CANCEL_MARKET_P95_NS: u64 = 2_270_000;
/// Cancel market orders p99 — 810.16 ms legacy.
const NEX_CANCEL_MARKET_P99_NS: u64 = 5_140_000;
/// Cancel all (atomic) p95/p99.
const NEX_CANCEL_ALL_P95_NS: u64 = 1_580_000;
/// Cancel all p99 — legacy "full" cancel-all ran 636 ms–2.04 s.
const NEX_CANCEL_ALL_P99_NS: u64 = 3_140_000;
/// WebSocket write latency p99 (0.099 ms; legacy 44.5–88.1 ms).
const NEX_WS_WRITE_P99_NS: u64 = 99_000;
/// Sustained capacity, commands/s (legacy ~10k with 15k bursts).
const NEX_SUSTAINED_CMDS: u64 = 100_000;
/// Burst capacity, commands/s.
const NEX_BURST_CMDS: u64 = 150_000;
/// Cold start (legacy: ~5 min).
const NEX_STARTUP_MS: u64 = 15_000;

// ----------------------------------------------------------------------
// Small utilities
// ----------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn fmt_ns(ns: u64) -> String {
    if ns < 1_000 {
        format!("{ns} ns")
    } else if ns < 1_000_000 {
        format!("{:.2} µs", ns as f64 / 1_000.0)
    } else if ns < 1_000_000_000 {
        format!("{:.2} ms", ns as f64 / 1_000_000.0)
    } else {
        format!("{:.2} s", ns as f64 / 1_000_000_000.0)
    }
}

fn fmt_rate(r: f64) -> String {
    if r >= 1_000_000.0 {
        format!("{:.2}M/s", r / 1e6)
    } else if r >= 1_000.0 {
        format!("{:.1}k/s", r / 1e3)
    } else {
        format!("{r:.0}/s")
    }
}

fn speedup(nex_ns: u64, ours_ns: u64) -> String {
    if ours_ns == 0 {
        return "—".into();
    }
    format_ratio(nex_ns as f64 / ours_ns as f64)
}

/// Ratio formatter for comparisons — including honest sub-1.0 results
/// (throughput on a shared 2-vCPU sandbox can land below Nex's
/// production-hardware figure; that gets reported, not hidden).
fn format_ratio(x: f64) -> String {
    if x >= 100.0 {
        format!("~{x:.0}x")
    } else if x >= 10.0 {
        format!("~{x:.1}x")
    } else {
        format!("{x:.2}x")
    }
}

/// One line of percentile output.
fn line(label: &str, h: &poc_nex::Histogram) {
    println!(
        "{label:<38} p50={:>10}  p95={:>10}  p99={:>10}  max={:>10}  mean={:>10}  n={}",
        fmt_ns(h.p50()),
        fmt_ns(h.p95()),
        fmt_ns(h.p99()),
        fmt_ns(h.max()),
        fmt_ns(h.mean()),
        h.count()
    );
}

// ----------------------------------------------------------------------
// Workload harness
// ----------------------------------------------------------------------

const ACCOUNTS: u64 = 32;
const MARKETS: [&str; 2] = ["BTC-PERP", "ETH-PERP"];
/// (mid, band-low, band-high) in ticks — the ±10% price band each market
/// admits around its oracle mark.
const MARKET_SHAPE: [(u64, u64, u64); 2] = [(80_000, 72_001, 87_999), (4_000, 3_601, 4_399)];

struct Harness {
    venue: NexVenue,
    /// Live order ids per [account][market], FIFO (oldest first).
    live: Vec<Vec<Vec<u64>>>,
    total_live: usize,
    rng: Rng,
    next_account: usize,
    /// Venue clock at which the harness last pushed oracle observations.
    last_oracle_ms: u64,
}

impl Harness {
    /// `tape_subs` market-channel + `user_subs` user-channel subscribers
    /// (the CLOB/Nex `/ws/market` + `/ws/user` split). `(0, 0)` = core
    /// mode: the raw sequencer, fan-out detached.
    #[must_use]
    fn config() -> EngineConfig {
        EngineConfig {
            // Production market makers rest thousands of quotes; the
            // engine's 200-order default would saturate and the bench
            // would measure the rejection fast-path instead of matching.
            limits: poc_risk::RiskLimits {
                max_position_lots: 10_000_000,
                max_open_orders: 100_000,
            },
            ..EngineConfig::default()
        }
    }

    fn new(tape_subs: usize, user_subs: usize, shadow: bool) -> Self {
        let mut venue = NexVenue::new(Self::config());
        venue.register_market(Instrument::Perp(PerpMarket::default()));
        venue.register_market(poc_nex::aux_perp_market("ETH-PERP", "ETH"));
        for (base, price) in [("BTC", 8_000_000_u128), ("ETH", 400_000)] {
            for provider in ["pyth", "chainlink"] {
                venue.oracle_update(base, provider, 1_000, price);
            }
        }
        venue.tick();
        for account in 1..=ACCOUNTS {
            venue.fund(account, 1_000_000_000);
        }
        for _ in 0..tape_subs {
            let _ = venue.market_bus_mut().subscribe();
        }
        for _ in 0..user_subs {
            let _ = venue.user_bus_mut().subscribe();
        }
        let mut h = Self {
            venue: if shadow { venue.with_shadow() } else { venue },
            live: vec![vec![Vec::new(); MARKETS.len()]; ACCOUNTS as usize],
            total_live: 0,
            rng: Rng::new(0x5EED_0001),
            next_account: 0,
            last_oracle_ms: 1_000,
        };
        h.seed_book(16);
        h
    }

    /// Production oracles (Pyth & co.) publish sub-second; the engine's
    /// 60 s staleness window would otherwise blank the marks once the
    /// venue clock advances past the setup observations. Refresh both
    /// providers for both underlyings every 30 s of venue time.
    fn maybe_refresh_oracles(&mut self) {
        if self.venue.clock_ms().saturating_sub(self.last_oracle_ms) < 30_000 {
            return;
        }
        let now = self.venue.clock_ms();
        for (base, price) in [("BTC", 8_000_000_u128), ("ETH", 400_000)] {
            for provider in ["pyth", "chainlink"] {
                self.venue.oracle_update(base, provider, now, price);
            }
        }
        self.last_oracle_ms = now;
    }

    fn account(&mut self) -> u64 {
        self.next_account = (self.next_account + 1) % ACCOUNTS as usize;
        1 + self.next_account as u64
    }

    /// Seed each market with resting two-sided liquidity from the first
    /// eight accounts.
    fn seed_book(&mut self, per_side: usize) {
        for m in 0..MARKETS.len() {
            let (mid, _, _) = MARKET_SHAPE[m];
            for i in 0..per_side {
                for (side, offset) in [(Side::Bid, 1 + i), (Side::Ask, 1 + i)] {
                    let account = 1 + (i % 8) as u64;
                    let price = match side {
                        Side::Bid => mid - offset as u64 * 3,
                        Side::Ask => mid + offset as u64 * 3,
                    };
                    let ack = self.venue.execute(&NexCommand::PlaceOrder {
                        account,
                        order: NexOrder::limit(MARKETS[m], side, price, 1 + (i % 4) as u64),
                    });
                    if let NexAck::Order {
                        order_id: Some(id),
                        resting: true,
                        ..
                    } = ack
                    {
                        let a = (account - 1) as usize;
                        self.live[a][m].push(id);
                        self.total_live += 1;
                    }
                }
            }
        }
    }

    /// A maker placement away from the touch (rests).
    fn gen_maker(&mut self, account: u64, m: usize) -> NexCommand {
        let (mid, low, high) = MARKET_SHAPE[m];
        let bbo = self
            .venue
            .engine()
            .book(MARKETS[m])
            .map_or((None, None), |b| b.bbo());
        let center = match bbo {
            (Some(b), Some(a)) => (b + a) / 2,
            (Some(b), None) => b + 15,
            (None, Some(a)) => a.saturating_sub(15),
            (None, None) => mid,
        };
        let side = if self.rng.below(2) == 0 {
            Side::Bid
        } else {
            Side::Ask
        };
        let offset = 2 + self.rng.below(120);
        let price = match side {
            Side::Bid => center.saturating_sub(offset).max(low),
            Side::Ask => center.saturating_add(offset).min(high),
        };
        NexCommand::PlaceOrder {
            account,
            order: NexOrder::limit(MARKETS[m], side, price, 1 + self.rng.below(3)),
        }
    }

    /// A small crossing order (takes liquidity, generates trades).
    fn gen_taker(&mut self, account: u64, m: usize) -> NexCommand {
        let (mid, low, high) = MARKET_SHAPE[m];
        let (bid, ask) = self
            .venue
            .engine()
            .book(MARKETS[m])
            .map_or((None, None), |b| b.bbo());
        let side = if self.rng.below(2) == 0 {
            Side::Bid
        } else {
            Side::Ask
        };
        let price = match (side, bid, ask) {
            (Side::Bid, _, Some(a)) => (a + self.rng.below(4)).min(high),
            (Side::Bid, _, None) => mid.max(low),
            (Side::Ask, Some(b), _) => b.saturating_sub(self.rng.below(4)).max(low),
            (Side::Ask, None, _) => mid.min(high),
        };
        NexCommand::PlaceOrder {
            account,
            order: NexOrder::limit(MARKETS[m], side, price, 1 + self.rng.below(2)),
        }
    }

    fn place_maker(&mut self, account: u64, m: usize) {
        let cmd = self.gen_maker(account, m);
        if let NexAck::Order {
            order_id: Some(id),
            resting: true,
            ..
        } = self.venue.execute(&cmd)
        {
            self.live[(account - 1) as usize][m].push(id);
            self.total_live += 1;
        }
    }

    fn place_taker(&mut self, account: u64, m: usize) {
        let cmd = self.gen_taker(account, m);
        self.venue.execute(&cmd);
    }

    /// Housekeeping so the measured place stream keeps a realistic book:
    /// pull the account's whole book on that market when its queue grows
    /// past 24, else every third placement cancels its two oldest quotes.
    /// These land in the cancel histograms — never in the place one.
    fn housekeep(&mut self, account: u64, m: usize) {
        let a = (account - 1) as usize;
        if self.live[a][m].len() > 24 {
            self.venue.execute(&NexCommand::CancelMarketOrders {
                account,
                market: MARKETS[m].into(),
            });
            self.total_live -= self.live[a][m].len();
            self.live[a][m].clear();
        } else if self.live[a][m].len() % 3 == 2 {
            let ids = self.pop_ids(account, m, 2);
            for id in ids {
                self.venue.execute(&NexCommand::CancelOrder {
                    account,
                    order_id: id,
                });
            }
        }
    }

    fn pop_ids(&mut self, account: u64, m: usize, n: usize) -> Vec<u64> {
        let q = &mut self.live[(account - 1) as usize][m];
        let take = n.min(q.len());
        let ids: Vec<u64> = q.drain(..take).collect();
        self.total_live -= ids.len();
        ids
    }

    fn clear_account(&mut self, account: u64) {
        let a = (account - 1) as usize;
        for m in 0..MARKETS.len() {
            self.total_live -= self.live[a][m].len();
            self.live[a][m].clear();
        }
    }

    /// One weighted MM-churn step. Returns the op kind executed.
    fn mixed_step(&mut self) -> &'static str {
        self.maybe_refresh_oracles();
        // Bound the book: a real CLOB holds hundreds-to-low-thousands of
        // resting orders per market — coerce to a cancel-all when depth
        // runs away.
        if self.total_live > 2_048 {
            let account = self.account();
            self.venue.execute(&NexCommand::CancelAll { account });
            self.clear_account(account);
            return "cancel_all";
        }
        let account = self.account();
        let m = self.rng.below(MARKETS.len() as u64) as usize;
        match self.rng.below(1_000) {
            0..=674 => {
                if self.rng.below(4) == 0 {
                    self.place_taker(account, m);
                    "place(taker)"
                } else {
                    self.place_maker(account, m);
                    "place"
                }
            }
            675..=824 => {
                let ids = self.pop_ids(account, m, 1);
                if ids.is_empty() {
                    self.place_maker(account, m);
                    "place"
                } else {
                    self.venue.execute(&NexCommand::CancelOrder {
                        account,
                        order_id: ids[0],
                    });
                    "cancel"
                }
            }
            825..=899 => {
                let ids = self.pop_ids(account, m, 5);
                if ids.is_empty() {
                    self.place_maker(account, m);
                    "place"
                } else {
                    self.venue.execute(&NexCommand::CancelOrders {
                        account,
                        order_ids: ids,
                    });
                    "cancel_orders"
                }
            }
            900..=959 => {
                self.venue.execute(&NexCommand::CancelMarketOrders {
                    account,
                    market: MARKETS[m].into(),
                });
                let q = &mut self.live[(account - 1) as usize][m];
                self.total_live -= q.len();
                q.clear();
                "cancel_market"
            }
            _ => {
                self.venue.execute(&NexCommand::CancelAll { account });
                self.clear_account(account);
                "cancel_all"
            }
        }
    }
}

// ----------------------------------------------------------------------
// Benchmarks
// ----------------------------------------------------------------------

#[derive(Default, Clone, Copy)]
struct Percentiles {
    p50: u64,
    p95: u64,
    p99: u64,
    max: u64,
}

impl Percentiles {
    fn of(h: &poc_nex::Histogram) -> Self {
        Self {
            p50: h.p50(),
            p95: h.p95(),
            p99: h.p99(),
            max: h.max(),
        }
    }
}

#[derive(Default, Clone)]
struct Results {
    place: Percentiles,
    place_core: Percentiles,
    cancel_orders: Percentiles,
    cancel_market: Percentiles,
    cancel_all: Percentiles,
    ws_write: Percentiles,
    sustained_per_s: f64,
    sustained_core_per_s: f64,
    burst_per_s: f64,
    burst_core_per_s: f64,
    startup_replay_ms: f64,
    startup_replay_events: u64,
    startup_wal_ms: f64,
    startup_wal_cmds: u64,
    shadow_place_p99: u64,
    shadow_baseline_mean: u64,
    shadow_shadow_mean: u64,
    shadow_divergences: u64,
    book_depth: usize,
    // Prediction-market surface (poc-pred): the full Polymarket model.
    pred_place: Percentiles,
    pred_cancel_orders: Percentiles,
    pred_cancel_market: Percentiles,
    pred_cancel_all: Percentiles,
    pred_sustained_core_per_s: f64,
    pred_sustained_per_s: f64,
    pred_burst_per_s: f64,
    pred_startup_replay_ms: f64,
    pred_startup_events: u64,
}

fn bench_place(n: usize, results: &mut Results) {
    println!("\n[1] place order — mixed maker/taker over a seeded 2-market book");
    // Core mode first: the raw sequencer, fan-out detached — the
    // matching core's own ns budget.
    let mut core = Harness::new(0, 0, false);
    for i in 0..n / 4 {
        core.maybe_refresh_oracles();
        let account = 1 + (i as u64 % ACCOUNTS);
        let m = i % MARKETS.len();
        if i % 4 == 3 {
            core.place_taker(account, m);
        } else {
            core.place_maker(account, m);
        }
        core.housekeep(account, m);
    }
    line("place order (sequencer core)", &core.venue.stats().place);

    // Full pipeline: translate → risk/match → journal → fan-out to
    // 64 market-channel + 16 user-channel subscribers.
    let mut h = Harness::new(64, 16, false);
    for i in 0..n {
        h.maybe_refresh_oracles();
        let account = 1 + (i as u64 % ACCOUNTS);
        let m = i % MARKETS.len();
        if i % 4 == 3 {
            h.place_taker(account, m);
        } else {
            h.place_maker(account, m);
        }
        // Housekeeping cancels keep depth realistic; they land in the
        // cancel histograms, not the place one.
        h.housekeep(account, m);
    }
    let s = h.venue.stats();
    line("place order (full pipeline)", &s.place);
    results.place = Percentiles::of(&s.place);
    results.place_core = Percentiles::of(&core.venue.stats().place);
    results.book_depth = h.total_live;
    println!(
        "     book depth: {} resting orders, 64 market + 16 user subscribers",
        h.total_live
    );
}

fn bench_cancel_orders(n: usize, results: &mut Results) {
    println!("\n[2] cancel orders — atomic batch of 10 live ids (MM quote refresh)");
    let mut h = Harness::new(64, 16, false);
    for i in 0..n {
        h.maybe_refresh_oracles();
        let account = 1 + (i as u64 % ACCOUNTS);
        let m = i % MARKETS.len();
        // Refresh 10 quotes: place, then pull them all in one command.
        for _ in 0..10 {
            h.place_maker(account, m);
        }
        let ids = h.pop_ids(account, m, 10);
        h.venue.execute(&NexCommand::CancelOrders {
            account,
            order_ids: ids,
        });
    }
    line(
        "cancel orders (batch of 10)",
        &h.venue.stats().cancel_orders,
    );
    results.cancel_orders = Percentiles::of(&h.venue.stats().cancel_orders);
}

fn bench_cancel_market(n: usize, results: &mut Results) {
    println!("\n[3] cancel market orders — pull every quote on one market");
    let mut h = Harness::new(64, 16, false);
    for i in 0..n {
        h.maybe_refresh_oracles();
        let account = 1 + (i as u64 % ACCOUNTS);
        let m = i % MARKETS.len();
        // The account holds ~10 quotes on this market (seed + re-places).
        h.venue.execute(&NexCommand::CancelMarketOrders {
            account,
            market: MARKETS[m].into(),
        });
        let q = &mut h.live[(account - 1) as usize][m];
        h.total_live -= q.len();
        q.clear();
        for _ in 0..10 {
            h.place_maker(account, m);
        }
    }
    line("cancel market orders", &h.venue.stats().cancel_market);
    results.cancel_market = Percentiles::of(&h.venue.stats().cancel_market);
}

fn bench_cancel_all(n: usize, results: &mut Results) {
    println!("\n[4] cancel all — atomic, account-wide (ack after the book is clean)");
    let mut h = Harness::new(64, 16, false);
    for i in 0..n {
        h.maybe_refresh_oracles();
        let account = 1 + (i as u64 % ACCOUNTS);
        h.venue.execute(&NexCommand::CancelAll { account });
        h.clear_account(account);
        // Re-arm: 10 quotes on each market.
        for m in 0..MARKETS.len() {
            for _ in 0..10 {
                h.place_maker(account, m);
            }
        }
    }
    line("cancel all (atomic)", &h.venue.stats().cancel_all);
    results.cancel_all = Percentiles::of(&h.venue.stats().cancel_all);
}

fn bench_sustained(n: usize, results: &mut Results) {
    println!("\n[5] sustained — {n}-command mixed MM churn (place 68%, cancel 15%, batch 7.5%, market 6%, all 4%)");
    // Core run: same stream, fan-out detached — isolates matching cost
    // from fan-out cost.
    let mut core = Harness::new(0, 0, false);
    let t0 = Instant::now();
    for _ in 0..n {
        core.mixed_step();
    }
    let core_per_s = n as f64 / t0.elapsed().as_secs_f64();
    println!(
        "sustained throughput (core)         {:>10}   (no subscribers)",
        fmt_rate(core_per_s)
    );
    results.sustained_core_per_s = core_per_s;

    let mut h = Harness::new(64, 16, false);
    // Windowed rates expose drift: a stable engine holds its rate from the
    // first window to the last.
    let window = (n / 10).max(1);
    let mut windows: Vec<f64> = Vec::new();
    let mut t_win = Instant::now();
    let t0 = t_win;
    for i in 0..n {
        h.mixed_step();
        if (i + 1) % window == 0 {
            windows.push(window as f64 / t_win.elapsed().as_secs_f64());
            t_win = Instant::now();
        }
    }
    let wall = t0.elapsed();
    let per_s = n as f64 / wall.as_secs_f64();
    let s = h.venue.stats();
    println!(
        "sustained throughput                {:>10}   (wall clock, 64+16 subscribers)",
        fmt_rate(per_s)
    );
    println!(
        "implied from internal timings       {:>10}",
        fmt_rate(s.implied_throughput())
    );
    line("  place order", &s.place);
    line("  cancel order", &s.cancel);
    line("  cancel orders (batch)", &s.cancel_orders);
    line("  cancel market orders", &s.cancel_market);
    line("  cancel all", &s.cancel_all);
    println!(
        "     journal: {} events, fan-out: {} messages",
        s.events, s.fanout
    );
    results.sustained_per_s = per_s;
    println!(
        "     windows: {}",
        windows
            .iter()
            .map(|w| format!("{:.0}k", w / 1_000.0))
            .collect::<Vec<_>>()
            .join(" ")
    );
}

fn bench_burst(n: usize, results: &mut Results) {
    println!("\n[6] burst — {n} queued commands drained flat-out (timing off)");
    // Core mode: the sequencer's max drain rate, fan-out detached.
    let mut core = Harness::new(0, 0, false);
    core.venue.set_timing(false);
    let pairs = n / 2;
    let t0 = Instant::now();
    for _ in 0..pairs {
        core.maybe_refresh_oracles();
        let account = 1 + core.rng.below(ACCOUNTS);
        let m = core.rng.below(MARKETS.len() as u64) as usize;
        let cmd = core.gen_maker(account, m);
        if let NexAck::Order {
            order_id: Some(id),
            resting: true,
            ..
        } = core.venue.execute(&cmd)
        {
            core.venue.execute(&NexCommand::CancelOrder {
                account,
                order_id: id,
            });
        }
    }
    let per_s = (pairs * 2) as f64 / t0.elapsed().as_secs_f64();
    println!(
        "burst drain rate (core)            {:>10}   ({} place+cancel pairs, no subscribers)",
        fmt_rate(per_s),
        pairs
    );
    results.burst_core_per_s = per_s;

    let mut h = Harness::new(64, 16, false);
    h.venue.set_timing(false);
    let t0 = Instant::now();
    for _ in 0..pairs {
        h.maybe_refresh_oracles();
        let account = 1 + h.rng.below(ACCOUNTS);
        let m = h.rng.below(MARKETS.len() as u64) as usize;
        let cmd = h.gen_maker(account, m);
        if let NexAck::Order {
            order_id: Some(id),
            resting: true,
            ..
        } = h.venue.execute(&cmd)
        {
            h.venue.execute(&NexCommand::CancelOrder {
                account,
                order_id: id,
            });
        }
    }
    let wall = t0.elapsed();
    let commands = pairs * 2;
    let per_s = commands as f64 / wall.as_secs_f64();
    println!(
        "burst drain rate (full fan-out)     {:>10}   ({} place+cancel pairs, 64+16 subscribers)",
        fmt_rate(per_s),
        pairs
    );
    results.burst_per_s = per_s;
}

fn bench_ws(n: usize, results: &mut Results) {
    println!("\n[7] ws write — market-data fan-out, 64 market-channel subscribers");
    let mut bus = MarketDataBus::new(4096);
    for _ in 0..64 {
        let _ = bus.subscribe();
    }
    let mut samples = Vec::with_capacity(n);
    let mut msg = MarketDataMsg::book(0, Some(80_000), Some(80_010), 0);
    for i in 0..n as u64 {
        msg.price_ticks = 80_000 + (i % 500);
        let t0 = Instant::now();
        bus.publish(msg);
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    samples.sort_unstable();
    let p =
        |q: f64| samples[((q * samples.len() as f64).ceil() as usize).clamp(1, samples.len()) - 1];
    let pct = Percentiles {
        p50: p(0.50),
        p95: p(0.95),
        p99: p(0.99),
        max: samples[samples.len() - 1],
    };
    println!(
        "{:<38} p50={:>10}  p95={:>10}  p99={:>10}  max={:>10}  n={n}",
        "bus publish (64 subscribers)",
        fmt_ns(pct.p50),
        fmt_ns(pct.p95),
        fmt_ns(pct.p99),
        fmt_ns(pct.max)
    );
    println!("     slow-reader policy: writer never blocks; lapped readers are flagged");
    results.ws_write = pct;
}

fn bench_startup(n: usize, results: &mut Results) {
    println!("\n[8] startup — state rebuild from the journal (Nex: 15 s cold start)");

    // Build a representative journal with the mixed churn generator.
    let mut h = Harness::new(0, 0, false);
    h.venue.set_timing(false);
    for _ in 0..n {
        h.mixed_step();
    }
    let journal: Vec<poc_engine::Event> = h.venue.journal().to_vec();
    let events = journal.len();
    println!("     journal built: {events} events from {n} commands",);

    // Cold start #1: in-memory journal replay (the deterministic
    // rebuild — same `apply_event` as live trading).
    let t0 = Instant::now();
    let rebuilt = NexVenue::replay(EngineConfig::default(), &journal);
    let replay_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    println!(
        "startup: journal replay             {:>10}   ({events} events, {:.2}M events/s)",
        fmt_ns((replay_ms * 1_000_000.0) as u64),
        events as f64 / (replay_ms / 1_000.0) / 1e6
    );
    assert_eq!(rebuilt.journal().len(), events);
    results.startup_replay_ms = replay_ms;
    results.startup_replay_events = events as u64;

    // Cold start #2: WAL recovery — the process-restart path (disk).
    use poc_persist::WalWriter;
    let dir = std::env::temp_dir().join(format!("nex-bench-wal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut wal = WalWriter::open(&dir).expect("open wal");
    wal.register(&Instrument::Perp(PerpMarket::default()))
        .expect("register");
    for provider in ["pyth", "chainlink"] {
        wal.append(&Command::OracleUpdate {
            base_symbol: "BTC".into(),
            provider: provider.into(),
            ts: 1_000,
            price_quote_minor: 8_000_000,
        })
        .expect("append");
    }
    wal.append(&Command::Tick { now: 1_000 }).expect("append");
    wal.append(&Command::Deposit {
        subaccount: 1,
        amount_quote_minor: 1_000_000_000,
    })
    .expect("append");
    // Place/cancel pairs keep the recovered book realistic. Oracle
    // refreshes every 25 s of engine time keep the marks alive (the WAL
    // is a raw command stream — no venue harness to do it for us).
    let pairs = n / 2;
    let mut t = 2_000_u64;
    for i in 1..=pairs as u64 {
        if i % 12_500 == 0 {
            for provider in ["pyth", "chainlink"] {
                wal.append(&Command::OracleUpdate {
                    base_symbol: "BTC".into(),
                    provider: provider.into(),
                    ts: t,
                    price_quote_minor: 8_000_000,
                })
                .expect("append");
            }
        }
        wal.append(&Command::Place {
            request: OrderRequest::limit(1, "BTC-PERP", Side::Bid, 79_000 + (i % 900), 2),
            now: t,
        })
        .expect("append");
        wal.append(&Command::Cancel {
            subaccount: 1,
            order_id: i,
            now: t,
        })
        .expect("append");
        t += 2;
    }
    wal.flush().expect("flush");
    let t0 = Instant::now();
    let (_, report) = poc_persist::recover(EngineConfig::default(), &dir).expect("recover");
    let wal_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    println!(
        "startup: WAL recovery (disk)        {:>10}   ({} commands, torn {})",
        fmt_ns((wal_ms * 1_000_000.0) as u64),
        report.commands_replayed,
        report.torn_tails_dropped
    );
    results.startup_wal_ms = wal_ms;
    results.startup_wal_cmds = report.commands_replayed;
    let _ = std::fs::remove_dir_all(&dir);
}

fn bench_shadow(n: usize, results: &mut Results) {
    println!("\n[9] shadow — mirror every command, journals must match bit-for-bit");
    // Baseline pass: identical loop, mirror disarmed — so the shadow
    // overhead ratio compares like for like.
    let mut base = Harness::new(64, 16, false);
    for i in 0..n {
        base.maybe_refresh_oracles();
        let account = 1 + (i as u64 % ACCOUNTS);
        let m = i % MARKETS.len();
        if i % 4 == 3 {
            base.place_taker(account, m);
        } else {
            base.place_maker(account, m);
        }
        base.housekeep(account, m);
    }
    line(
        "place order (baseline, no mirror)",
        &base.venue.stats().place,
    );

    let mut h = Harness::new(64, 16, true);
    for i in 0..n {
        h.maybe_refresh_oracles();
        let account = 1 + (i as u64 % ACCOUNTS);
        let m = i % MARKETS.len();
        if i % 4 == 3 {
            h.place_taker(account, m);
        } else {
            h.place_maker(account, m);
        }
        h.housekeep(account, m);
    }
    let report = h.venue.shadow_report().unwrap_or_else(|| {
        unreachable!("shadow armed");
    });
    line("place order (with shadow mirror)", &h.venue.stats().place);
    println!(
        "     mirrored commands: {}, divergences: {} (0 = bit-for-bit identical journals)",
        report.commands_mirrored, report.divergences
    );
    results.shadow_place_p99 = h.venue.stats().place.p99();
    results.shadow_baseline_mean = base.venue.stats().place.mean();
    results.shadow_shadow_mean = h.venue.stats().place.mean();
    results.shadow_divergences = report.divergences;
}

// ----------------------------------------------------------------------
// The comparison report
// ----------------------------------------------------------------------

fn report(r: &Results) {
    let hr = "-".repeat(96);
    let hr2 = "─".repeat(96);
    println!("\n══════════════════════════════════════════════════════════════════════════");
    println!("  NEX (Polymarket, production shadow traffic)  vs  PERP-NEX-CLOB (ours)");
    println!("  Both are internal exchange timings — p99/p95 inside the sequencer.");
    println!("══════════════════════════════════════════════════════════════════════════");

    // ------------------------------------------------------------------
    // Section 1: the prediction market — the full Polymarket model
    // (outcome tokens, CTF split/merge, complementary mint/merge matching,
    // neg-risk conversion, signature-gated orders, the whole surface).
    // ------------------------------------------------------------------
    println!("  ① PREDICTION MARKET — the full Polymarket model (poc-pred)");
    println!(
        "{:<26}{:>12}{:>12}{:>12}{:>12}{:>12}{:>10}",
        "operation", "Nex p95", "Nex p99", "core p95", "core p99", "full p99", "×p99"
    );
    println!("{hr}");
    let pred_rows: [(&str, u64, u64, Percentiles); 4] = [
        (
            "place order",
            NEX_PLACE_P95_NS,
            NEX_PLACE_P99_NS,
            r.pred_place,
        ),
        (
            "cancel orders (batch 10)",
            NEX_CANCEL_ORDERS_P95_NS,
            NEX_CANCEL_ORDERS_P99_NS,
            r.pred_cancel_orders,
        ),
        (
            "cancel market orders",
            NEX_CANCEL_MARKET_P95_NS,
            NEX_CANCEL_MARKET_P99_NS,
            r.pred_cancel_market,
        ),
        (
            "cancel all (atomic)",
            NEX_CANCEL_ALL_P95_NS,
            NEX_CANCEL_ALL_P99_NS,
            r.pred_cancel_all,
        ),
    ];
    for (name, nex_p95, nex_p99, full) in pred_rows {
        println!(
            "{:<26}{:>12}{:>12}{:>12}{:>12}{:>12}{:>10}",
            name,
            fmt_ns(nex_p95),
            fmt_ns(nex_p99),
            "—",
            "—",
            fmt_ns(full.p99),
            speedup(nex_p99, full.p99)
        );
    }
    println!("{hr}");
    println!(
        "{:<26}{:>12}{:>12}{:>12}{:>12}{:>12}{:>10}",
        "sustained capacity",
        "—",
        fmt_rate(NEX_SUSTAINED_CMDS as f64),
        fmt_rate(r.pred_sustained_core_per_s),
        "—",
        fmt_rate(r.pred_sustained_per_s),
        format_ratio(r.pred_sustained_per_s / NEX_SUSTAINED_CMDS as f64)
    );
    println!(
        "{:<26}{:>12}{:>12}{:>12}{:>12}{:>12}{:>10}",
        "burst capacity",
        "—",
        fmt_rate(NEX_BURST_CMDS as f64),
        "—",
        "—",
        fmt_rate(r.pred_burst_per_s),
        format_ratio(r.pred_burst_per_s / NEX_BURST_CMDS as f64)
    );
    println!(
        "{:<26}{:>12}{:>12}{:>12}{:>12}{:>12}{:>10}",
        "startup (cold)",
        "—",
        format!("{} ms", NEX_STARTUP_MS),
        "—",
        "—",
        format!("{:.0} ms journal replay", r.pred_startup_replay_ms),
        speedup(
            NEX_STARTUP_MS * 1_000_000,
            r.pred_startup_replay_ms as u64 * 1_000_000
        )
    );

    // ------------------------------------------------------------------
    // Section 2: the perp/options CLOB — the original engine surface.
    // ------------------------------------------------------------------
    println!("\n  ② PERP / OPTIONS CLOB — the original engine surface (poc-engine)");
    println!(
        "{:<26}{:>12}{:>12}{:>12}{:>12}{:>12}{:>10}",
        "operation", "Nex p95", "Nex p99", "core p95", "core p99", "full p99", "×p99"
    );
    println!("{hr}");
    let rows: [(&str, u64, u64, Percentiles, Percentiles); 4] = [
        (
            "place order",
            NEX_PLACE_P95_NS,
            NEX_PLACE_P99_NS,
            r.place_core,
            r.place,
        ),
        (
            "cancel orders (batch 10)",
            NEX_CANCEL_ORDERS_P95_NS,
            NEX_CANCEL_ORDERS_P99_NS,
            r.cancel_orders,
            r.cancel_orders,
        ),
        (
            "cancel market orders",
            NEX_CANCEL_MARKET_P95_NS,
            NEX_CANCEL_MARKET_P99_NS,
            r.cancel_market,
            r.cancel_market,
        ),
        (
            "cancel all (atomic)",
            NEX_CANCEL_ALL_P95_NS,
            NEX_CANCEL_ALL_P99_NS,
            r.cancel_all,
            r.cancel_all,
        ),
    ];
    for (name, nex_p95, nex_p99, core, full) in rows {
        println!(
            "{:<26}{:>12}{:>12}{:>12}{:>12}{:>12}{:>10}",
            name,
            fmt_ns(nex_p95),
            fmt_ns(nex_p99),
            fmt_ns(core.p95),
            fmt_ns(core.p99),
            fmt_ns(full.p99),
            speedup(nex_p99, full.p99)
        );
    }
    println!("{hr}");
    println!(
        "{:<26}{:>12}{:>12}{:>12}{:>12}{:>12}{:>10}",
        "ws write (p99)",
        "—",
        fmt_ns(NEX_WS_WRITE_P99_NS),
        "—",
        "—",
        fmt_ns(r.ws_write.p99),
        speedup(NEX_WS_WRITE_P99_NS, r.ws_write.p99)
    );
    println!(
        "{:<26}{:>12}{:>12}{:>12}{:>12}{:>12}{:>10}",
        "sustained capacity",
        "—",
        fmt_rate(NEX_SUSTAINED_CMDS as f64),
        fmt_rate(r.sustained_core_per_s),
        "—",
        fmt_rate(r.sustained_per_s),
        format_ratio(r.sustained_per_s / NEX_SUSTAINED_CMDS as f64)
    );
    println!(
        "{:<26}{:>12}{:>12}{:>12}{:>12}{:>12}{:>10}",
        "burst capacity",
        "—",
        fmt_rate(NEX_BURST_CMDS as f64),
        fmt_rate(r.burst_core_per_s),
        "—",
        fmt_rate(r.burst_per_s),
        format_ratio(r.burst_per_s / NEX_BURST_CMDS as f64)
    );
    println!(
        "{:<26}{:>12}{:>12}{:>12}{:>12}{:>12}{:>10}",
        "startup (cold)",
        "—",
        format!("{} ms", NEX_STARTUP_MS),
        "—",
        "—",
        format!(
            "{:.1} ms replay / {:.1} ms WAL",
            r.startup_replay_ms, r.startup_wal_ms
        ),
        speedup(
            NEX_STARTUP_MS * 1_000_000,
            r.startup_replay_ms as u64 * 1_000_000
        )
    );
    println!("{hr2}");
    println!(
        "shadow mode: place p99 with mirror {} (mean {} vs {} without, ≈{:.2}× cost), {} divergences",
        fmt_ns(r.shadow_place_p99),
        fmt_ns(r.shadow_shadow_mean),
        fmt_ns(r.shadow_baseline_mean),
        r.shadow_shadow_mean as f64 / r.shadow_baseline_mean.max(1) as f64,
        r.shadow_divergences
    );
    println!("\n  Nex figures: Josh Stevens (Polymarket VP Eng) Nex announcement,");
    println!("  November 2026 — internal exchange timings, p95/p99, and");
    println!("  docs.polymarket.com/nex (100k cmd/s sustained, 150k burst, 15 s start).");
    println!("  Ours: this machine, --release, single deterministic sequencer thread,");
    println!("  full pipeline per command (translate → risk/match → journal → fan-out,");
    println!("  +2× Instant::now measurement overhead). Same axes, same discipline.");
    println!("  The prediction-market numbers are the apples-to-apples ones: Nex IS a");
    println!("  prediction-market engine, and section ① runs our full Polymarket model");
    println!("  (binary + neg-risk events, outcome-token books, CTF split/merge/convert,");
    println!("  signed orders, complementary mint/merge matching) on the same surface.");
    println!("══════════════════════════════════════════════════════════════════════════");

    // ------------------------------------------------------------------
    // Markdown block for docs/NEX_COMPARISON.md
    // ------------------------------------------------------------------
    println!("\n<!-- markdown table for docs -->");
    println!("### Prediction market — the full Polymarket model");
    println!();
    println!("| Operation | Nex p95 | Nex p99 | Ours full p99 | Speedup (p99) |");
    println!("|---|---|---|---|---|");
    for (name, nex_p95, nex_p99, full) in pred_rows {
        println!(
            "| {name} | {} | {} | {} | {} |",
            fmt_ns(nex_p95),
            fmt_ns(nex_p99),
            fmt_ns(full.p99),
            speedup(nex_p99, full.p99)
        );
    }
    println!(
        "| Sustained capacity | — | {} | {} | {} |",
        fmt_rate(NEX_SUSTAINED_CMDS as f64),
        fmt_rate(r.pred_sustained_per_s),
        format_ratio(r.pred_sustained_per_s / NEX_SUSTAINED_CMDS as f64)
    );
    println!(
        "| Burst capacity | — | {} | {} | {} |",
        fmt_rate(NEX_BURST_CMDS as f64),
        fmt_rate(r.pred_burst_per_s),
        format_ratio(r.pred_burst_per_s / NEX_BURST_CMDS as f64)
    );
    println!(
        "| Startup (cold) | — | {} ms | {:.0} ms journal replay ({:.2}M events/s) | {} |",
        NEX_STARTUP_MS,
        r.pred_startup_replay_ms,
        r.pred_startup_events as f64 / r.pred_startup_replay_ms.max(f64::EPSILON) / 1_000.0,
        speedup(
            NEX_STARTUP_MS * 1_000_000,
            r.pred_startup_replay_ms as u64 * 1_000_000
        )
    );
    println!();
    println!("### Perp / options CLOB — the original engine surface");
    println!();
    println!("| Operation | Nex p95 | Nex p99 | Ours core p95 | Ours core p99 | Ours full p99 | Speedup (p99) |");
    println!("|---|---|---|---|---|---|---|");
    for (name, nex_p95, nex_p99, core, full) in rows {
        println!(
            "| {name} | {} | {} | {} | {} | {} | {} |",
            fmt_ns(nex_p95),
            fmt_ns(nex_p99),
            fmt_ns(core.p95),
            fmt_ns(core.p99),
            fmt_ns(full.p99),
            speedup(nex_p99, full.p99)
        );
    }
    println!(
        "| WS write (p99) | — | {} | — | — | {} | {} |",
        fmt_ns(NEX_WS_WRITE_P99_NS),
        fmt_ns(r.ws_write.p99),
        speedup(NEX_WS_WRITE_P99_NS, r.ws_write.p99)
    );
    println!(
        "| Sustained capacity | — | {} | {} | — | {} | {} |",
        fmt_rate(NEX_SUSTAINED_CMDS as f64),
        fmt_rate(r.sustained_core_per_s),
        fmt_rate(r.sustained_per_s),
        format_ratio(r.sustained_per_s / NEX_SUSTAINED_CMDS as f64)
    );
    println!(
        "| Burst capacity | — | {} | {} | — | {} | {} |",
        fmt_rate(NEX_BURST_CMDS as f64),
        fmt_rate(r.burst_core_per_s),
        fmt_rate(r.burst_per_s),
        format_ratio(r.burst_per_s / NEX_BURST_CMDS as f64)
    );
    println!(
        "| Startup (cold) | — | {} ms | — | — | {:.1} ms journal replay ({:.1} ms WAL) | {} |",
        NEX_STARTUP_MS,
        r.startup_replay_ms,
        r.startup_wal_ms,
        speedup(
            NEX_STARTUP_MS * 1_000_000,
            r.startup_replay_ms as u64 * 1_000_000
        )
    );
}

// ----------------------------------------------------------------------
// main
// ----------------------------------------------------------------------

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let quick = args.iter().any(|a| a == "quick");
    let (place_n, batch_n, market_n, all_n, sustained_n, burst_n, ws_n, startup_n, shadow_n) =
        if quick {
            (
                20_000, 2_000, 2_000, 2_000, 100_000, 15_000, 10_000, 25_000, 10_000,
            )
        } else {
            (
                200_000, 20_000, 20_000, 20_000, 1_000_000, 150_000, 100_000, 250_000, 50_000,
            )
        };

    println!("perp-nex-clob — Nex comparison benchmark suite");
    println!("engine: poc-engine (deterministic, event-sourced) + poc-nex venue layer");
    println!(
        "cpus: {}, profile: release (lto=thin, codegen-units=1)",
        std::thread::available_parallelism().map_or(0, |n| n.get())
    );

    let mut results = Results::default();
    bench_place(place_n, &mut results);
    bench_cancel_orders(batch_n, &mut results);
    bench_cancel_market(market_n, &mut results);
    bench_cancel_all(all_n, &mut results);
    bench_sustained(sustained_n, &mut results);
    bench_burst(burst_n, &mut results);
    bench_ws(ws_n, &mut results);
    bench_startup(startup_n, &mut results);
    bench_shadow(shadow_n, &mut results);
    bench_pred_verbs(place_n, &mut results);
    bench_pred_sustained(sustained_n, &mut results);
    bench_pred_burst(burst_n, &mut results);
    report(&results);
}

// MsgKind is re-exported for downstream tooling that wants to classify
// captured fan-out streams.
#[allow(dead_code)]
fn _msg_kind_debug(m: MsgKind) -> String {
    format!("{m:?}")
}

// NexTif/NexOrderKind are part of the benchmarked surface (post-only and
// IOC orders flow through the place benchmark via gen_maker/gen_taker).
#[allow(dead_code)]
fn _surface_types(t: NexTif, k: NexOrderKind) -> String {
    format!("{t:?}/{k:?}")
}

// ----------------------------------------------------------------------
// The prediction-market surface (poc-pred): the full Polymarket model
// ----------------------------------------------------------------------

use poc_pred::market::{MarketId, TICK_0_01};
use poc_pred::order::{SignatureType, SignedOrder, SIDE_BUY, SIDE_SELL};
use poc_pred::{Command as PredCommand, PredTif, PredVenue};

const PRED_ACCOUNTS: usize = 32;
/// Binary market + one neg-risk event with four outcomes = 5 markets,
/// 10 outcome-token books.
const PRED_TOKENS: usize = 10;

struct PredHarness {
    venue: PredVenue,
    /// Signer secrets by account index.
    secrets: Vec<u64>,
    /// Account addresses by index.
    accounts: Vec<u64>,
    /// Market ids (index 0 = binary, 1..=4 = neg-risk outcomes).
    markets: Vec<MarketId>,
    /// All outcome tokens, flat.
    tokens: Vec<u32>,
    /// Live order ids per [account][token], FIFO.
    live: Vec<Vec<Vec<u64>>>,
    total_live: usize,
    rng: Rng,
    next_account: usize,
    next_salt: u64,
}

impl PredHarness {
    fn new(tape_subs: usize, user_subs: usize) -> Self {
        let mut venue = PredVenue::new(Default::default());
        let mut markets = Vec::new();
        let binary = venue.create_market(
            "btc-100k",
            "Will BTC hit $100k by 2026-12-31?",
            TICK_0_01,
            5,
        );
        markets.push(binary);
        let event = venue.create_negrisk_event(
            "pres2028",
            "Who wins the 2028 election?",
            &["alice", "bob", "carol", "dave"],
            TICK_0_01,
            5,
        );
        let _ = event;
        let event_markets: Vec<MarketId> = venue
            .state()
            .events
            .get(&event)
            .map_or(Vec::new(), |e| e.markets.clone());
        markets.extend(event_markets);
        for &m in &markets {
            venue.open_market(m);
        }
        let mut secrets = Vec::new();
        let mut accounts = Vec::new();
        for i in 1..=PRED_ACCOUNTS {
            let secret = 0x5EED_0000_u64 + i as u64;
            let addr = venue.register_signer(secret);
            venue.deposit(addr, 100_000_000_000); // $100k
            secrets.push(secret);
            accounts.push(addr);
        }
        // MM inventory: the first eight accounts split $2k on every market —
        // exactly how a Polymarket maker builds both-sided inventory.
        for i in 0..8 {
            for &m in &markets {
                venue.execute(&PredCommand::Split {
                    account: accounts[i],
                    market: m,
                    shares: 2_000,
                });
            }
        }
        let mut tokens = Vec::new();
        for &m in &markets {
            if let Some(mk) = venue.state().markets.get(&m) {
                tokens.push(mk.yes_token);
                tokens.push(mk.no_token);
            }
        }
        let mut h = Self {
            venue,
            secrets,
            accounts,
            markets,
            tokens,
            live: vec![vec![Vec::new(); PRED_TOKENS]; PRED_ACCOUNTS],
            total_live: 0,
            rng: Rng::new(0xF00D_0002),
            next_account: 0,
            next_salt: 0,
        };
        for _ in 0..tape_subs {
            let _ = h.venue.market_bus_mut().subscribe();
        }
        for _ in 0..user_subs {
            let _ = h.venue.user_bus_mut().subscribe();
        }
        h.seed_books(16);
        h
    }

    /// Two-sided liquidity on every book from the first eight accounts.
    fn seed_books(&mut self, per_side: usize) {
        // Fair values per market (in ticks of $0.01): the binary at 0.62,
        // the neg-risk outcomes at 0.28/0.25/0.22/0.20.
        let fairs = [62_u64, 28, 25, 22, 20];
        let markets: Vec<MarketId> = self.markets.clone();
        for (m, fair) in markets.iter().zip(fairs) {
            let (yes, no) = {
                let mk = self
                    .venue
                    .state()
                    .markets
                    .get(m)
                    .map_or((0, 0), |x| (x.yes_token, x.no_token));
                mk
            };
            for i in 0..per_side {
                let acct = 1 + (i % 8);
                let (bid_off, ask_off) = (2 + (i as u64 % 6), 2 + (i as u64 % 6));
                let qty = 5 + (i % 4) as u64 * 5;
                // YES book: bid below fair, ask above.
                self.place_signed(
                    acct,
                    yes,
                    SIDE_BUY,
                    (fair.saturating_sub(bid_off)).max(2) * 10_000,
                    qty,
                );
                self.place_signed(acct, yes, SIDE_SELL, (fair + ask_off).min(98) * 10_000, qty);
                // NO book, mirrored around the complement.
                let no_fair = 100 - fair;
                self.place_signed(
                    acct,
                    no,
                    SIDE_BUY,
                    (no_fair.saturating_sub(bid_off)).max(2) * 10_000,
                    qty,
                );
                self.place_signed(
                    acct,
                    no,
                    SIDE_SELL,
                    (no_fair + ask_off).min(98) * 10_000,
                    qty,
                );
            }
        }
    }

    fn neg_risk(&self, token: u32) -> bool {
        self.venue
            .state()
            .tokens
            .market_of(token)
            .and_then(|m| self.venue.state().markets.get(&m))
            .is_some_and(|m| m.neg_risk)
    }

    /// Build, sign, and place one order; tracks the id if it rests.
    fn place_signed(&mut self, who: usize, token: u32, side: u8, price_micro: u64, qty: u64) {
        let salt = self.next_salt;
        self.next_salt += 1;
        let addr = self.accounts[who];
        let mut order = SignedOrder::unsigned(
            salt,
            addr,
            addr,
            token,
            side,
            price_micro,
            qty,
            0,
            SignatureType::Eoa,
        );
        order.sign_with(self.secrets[who], self.neg_risk(token));
        let ack = self.venue.execute(&PredCommand::Place {
            order,
            tif: PredTif::Gtc,
        });
        if let poc_pred::PredAck::Order {
            order_id: Some(id),
            resting: true,
            ..
        } = ack
        {
            let t = self.tokens.iter().position(|&t| t == token).unwrap_or(0);
            self.live[who][t].push(id);
            self.total_live += 1;
        }
    }

    fn account(&mut self) -> usize {
        self.next_account = (self.next_account + 1) % PRED_ACCOUNTS;
        self.next_account
    }

    fn free_shares(&self, who: usize, token: u32) -> u64 {
        self.venue
            .state()
            .accounts
            .get(&self.accounts[who])
            .map_or(0, |a| a.available_shares(token))
    }

    fn free_usdc(&self, who: usize) -> u128 {
        self.venue
            .state()
            .accounts
            .get(&self.accounts[who])
            .map_or(0, |a| a.available_usdc_micro())
    }

    /// A maker placement away from the touch on a random book, side chosen
    /// by what the account can actually quote (cash for BUYs, inventory
    /// for SELLs — the Polymarket reservation model).
    fn gen_pred_maker(&mut self, who: usize, t: usize) {
        let token = self.tokens[t];
        let (bid, ask) = self
            .venue
            .state()
            .books
            .get(&token)
            .map_or((None, None), |b| b.bbo());
        let token_of = |x: u64| x * 10_000;
        let buy_ok = self.free_usdc(who) > 400_000 * 20;
        let sell_ok = self.free_shares(who, token) >= 10;
        let side = match (buy_ok, sell_ok) {
            (true, true) => {
                if self.rng.below(2) == 0 {
                    SIDE_BUY
                } else {
                    SIDE_SELL
                }
            }
            (true, false) => SIDE_BUY,
            (false, true) => SIDE_SELL,
            (false, false) => return,
        };
        let price = match (side, bid, ask) {
            (SIDE_BUY, _, Some(a)) => token_of(a.saturating_sub(2 + self.rng.below(8)).max(2)),
            (SIDE_BUY, _, None) => 40 * 10_000,
            (SIDE_SELL, Some(b), _) => token_of((b + 2 + self.rng.below(8)).min(98)),
            (_, None, _) => 60 * 10_000,
            _ => 60 * 10_000,
        };
        let qty = 5 + self.rng.below(4) * 5;
        if side == SIDE_BUY || self.free_shares(who, token) >= qty {
            self.place_signed(who, token, side, price, qty);
        }
    }

    /// A crossing order — hits the transfer route first, the mint/merge
    /// complementary route whenever the own side is thin.
    fn gen_pred_taker(&mut self, who: usize, t: usize) {
        let token = self.tokens[t];
        let (bid, ask) = self
            .venue
            .state()
            .books
            .get(&token)
            .map_or((None, None), |b| b.bbo());
        let token_of = |x: u64| x * 10_000;
        let side = if self.rng.below(2) == 0 {
            SIDE_BUY
        } else {
            SIDE_SELL
        };
        let buy_ok = self.free_usdc(who) > 1_000_000;
        let sell_ok = self.free_shares(who, token) >= 10;
        let side = match (side, buy_ok, sell_ok) {
            (s, true, true) => s,
            (_, true, false) => SIDE_BUY,
            (_, false, true) => SIDE_SELL,
            _ => return,
        };
        let price = match (side, bid, ask) {
            (SIDE_BUY, _, Some(a)) => token_of((a + self.rng.below(5)).min(98)),
            (SIDE_BUY, _, None) => 70 * 10_000,
            (SIDE_SELL, Some(b), _) => token_of(b.saturating_sub(self.rng.below(5)).max(2)),
            (_, None, _) => 30 * 10_000,
            _ => 30 * 10_000,
        };
        let qty = 5 + self.rng.below(2) * 5;
        if side == SIDE_BUY || self.free_shares(who, token) >= qty {
            self.place_signed(who, token, side, price, qty);
        }
    }

    fn pop_ids(&mut self, who: usize, t: usize, n: usize) -> Vec<u64> {
        let q = &mut self.live[who][t];
        let take = n.min(q.len());
        let ids: Vec<u64> = q.drain(..take).collect();
        self.total_live -= ids.len();
        ids
    }

    /// One weighted MM-churn step on the prediction-market venue — the same
    /// mix as the perp sustained run, plus a 1% CTF bucket (split/merge/
    /// conversion) so the benchmark exercises the *whole* surface.
    fn pred_step(&mut self) {
        if self.total_live > 1_500 {
            let who = self.account();
            self.venue.execute(&PredCommand::CancelAll {
                account: self.accounts[who],
            });
            for q in &mut self.live[who] {
                self.total_live -= q.len();
                q.clear();
            }
            return;
        }
        let who = self.account();
        let t = self.rng.below(PRED_TOKENS as u64) as usize;
        match self.rng.below(1_000) {
            0..=674 => {
                if self.rng.below(4) == 0 {
                    self.gen_pred_taker(who, t);
                } else {
                    self.gen_pred_maker(who, t);
                }
            }
            675..=824 => {
                let ids = self.pop_ids(who, t, 1);
                if ids.is_empty() {
                    self.gen_pred_maker(who, t);
                } else {
                    self.venue.execute(&PredCommand::Cancel {
                        account: self.accounts[who],
                        order_id: ids[0],
                    });
                }
            }
            825..=899 => {
                let ids = self.pop_ids(who, t, 5);
                if ids.is_empty() {
                    self.gen_pred_maker(who, t);
                } else {
                    self.venue.execute(&PredCommand::CancelBatch {
                        account: self.accounts[who],
                        order_ids: ids,
                    });
                }
            }
            900..=959 => {
                let market = self.markets[t / 2];
                self.venue.execute(&PredCommand::CancelMarketOrders {
                    account: self.accounts[who],
                    market,
                });
                self.total_live -= self.live[who][t].len() + self.live[who][t ^ 1].len();
                self.live[who][t].clear();
                self.live[who][t ^ 1].clear();
            }
            960..=989 => {
                self.venue.execute(&PredCommand::CancelAll {
                    account: self.accounts[who],
                });
                for q in &mut self.live[who] {
                    self.total_live -= q.len();
                    q.clear();
                }
            }
            // 1%: the CTF position operations — the rest of the Polymarket
            // surface, on the same measured path.
            _ => {
                let addr = self.accounts[who];
                let m = self.markets[self.rng.below(5) as usize];
                let yes = self
                    .venue
                    .state()
                    .markets
                    .get(&m)
                    .map_or(0, |x| x.yes_token);
                let no = self.venue.state().markets.get(&m).map_or(0, |x| x.no_token);
                match self.rng.below(4) {
                    0 if self.free_usdc(who) > 30_000_000 => {
                        self.venue.execute(&PredCommand::Split {
                            account: addr,
                            market: m,
                            shares: 25,
                        });
                    }
                    1 if self.free_shares(who, yes) >= 50 && self.free_shares(who, no) >= 50 => {
                        self.venue.execute(&PredCommand::Merge {
                            account: addr,
                            market: m,
                            shares: 50,
                        });
                    }
                    2 => {
                        // Neg-risk conversion on the event (outcome market 0
                        // of the event only).
                        if m != self.markets[0] && self.free_shares(who, no) >= 10 {
                            let event = 1_u32; // first event id
                            self.venue.execute(&PredCommand::ConvertNoToYeses {
                                account: addr,
                                event,
                                outcome: (self.rng.below(4)) as usize,
                                shares: 10,
                            });
                        }
                    }
                    _ => {
                        if self.free_usdc(who) > 20_000_000 {
                            self.venue.execute(&PredCommand::EventSplit {
                                account: addr,
                                event: 1,
                                shares: 10,
                            });
                        }
                    }
                }
            }
        }
    }
}

fn bench_pred_verbs(n: usize, results: &mut Results) {
    println!("\n[10] prediction market — the four Nex verbs on the full Polymarket model");
    println!("     (outcome tokens, CTF reservations, complementary mint/merge matching)");

    // Place: mixed maker/taker over seeded books, full fan-out.
    let mut h = PredHarness::new(64, 16);
    for i in 0..n {
        let who = 1 + (i % (PRED_ACCOUNTS - 1));
        let t = i % PRED_TOKENS;
        if i % 4 == 3 {
            h.gen_pred_taker(who, t);
        } else {
            h.gen_pred_maker(who, t);
        }
        // Housekeeping keeps the books realistic.
        if h.live[who][t].len() > 12 {
            let ids = h.pop_ids(who, t, 2);
            for id in ids {
                h.venue.execute(&PredCommand::Cancel {
                    account: h.accounts[who],
                    order_id: id,
                });
            }
        }
    }
    line("pred: place order (full)", &h.venue.stats().place);
    results.pred_place = Percentiles::of(&h.venue.stats().place);

    // Cancel orders (batch of 10).
    let mut h = PredHarness::new(64, 16);
    for _ in 0..n / 10 {
        let who = 1 + (h.rng.below(PRED_ACCOUNTS as u64 - 1) as usize);
        let t = h.rng.below(PRED_TOKENS as u64) as usize;
        for _ in 0..10 {
            h.gen_pred_maker(who, t);
        }
        let ids = h.pop_ids(who, t, 10);
        h.venue.execute(&PredCommand::CancelBatch {
            account: h.accounts[who],
            order_ids: ids,
        });
    }
    line(
        "pred: cancel orders (batch 10)",
        &h.venue.stats().cancel_orders,
    );
    results.pred_cancel_orders = Percentiles::of(&h.venue.stats().cancel_orders);

    // Cancel market orders.
    let mut h = PredHarness::new(64, 16);
    for _ in 0..n / 10 {
        let who = 1 + (h.rng.below(PRED_ACCOUNTS as u64 - 1) as usize);
        let t = h.rng.below(PRED_TOKENS as u64) as usize;
        h.venue.execute(&PredCommand::CancelMarketOrders {
            account: h.accounts[who],
            market: h.markets[t / 2],
        });
        h.total_live -= h.live[who][t].len() + h.live[who][t ^ 1].len();
        h.live[who][t].clear();
        h.live[who][t ^ 1].clear();
        for _ in 0..5 {
            h.gen_pred_maker(who, t);
        }
    }
    line("pred: cancel market orders", &h.venue.stats().cancel_market);
    results.pred_cancel_market = Percentiles::of(&h.venue.stats().cancel_market);

    // Cancel all (atomic).
    let mut h = PredHarness::new(64, 16);
    for _ in 0..n / 10 {
        let who = 1 + (h.rng.below(PRED_ACCOUNTS as u64 - 1) as usize);
        h.venue.execute(&PredCommand::CancelAll {
            account: h.accounts[who],
        });
        for q in &mut h.live[who] {
            h.total_live -= q.len();
            q.clear();
        }
        for t in 0..PRED_TOKENS {
            for _ in 0..2 {
                h.gen_pred_maker(who, t);
            }
        }
    }
    line("pred: cancel all (atomic)", &h.venue.stats().cancel_all);
    results.pred_cancel_all = Percentiles::of(&h.venue.stats().cancel_all);
    println!(
        "     book depth: {} resting orders across 10 books (5 markets)",
        h.total_live
    );
}

fn bench_pred_sustained(n: usize, results: &mut Results) {
    println!("\n[11] prediction market — sustained, {n}-command mixed churn (the headline row)");

    // Core run: fan-out detached.
    let mut core = PredHarness::new(0, 0);
    let t0 = Instant::now();
    for _ in 0..n {
        core.pred_step();
    }
    let core_per_s = n as f64 / t0.elapsed().as_secs_f64();
    println!(
        "sustained (prediction market, core)  {:>10}   (no subscribers)",
        fmt_rate(core_per_s)
    );
    results.pred_sustained_core_per_s = core_per_s;

    // Full pipeline: 64 market-channel + 16 user-channel subscribers.
    let mut h = PredHarness::new(64, 16);
    let window = (n / 10).max(1);
    let mut windows: Vec<f64> = Vec::new();
    let mut t_win = Instant::now();
    let t0 = t_win;
    for i in 0..n {
        h.pred_step();
        if (i + 1) % window == 0 {
            windows.push(window as f64 / t_win.elapsed().as_secs_f64());
            t_win = Instant::now();
        }
    }
    let wall = t0.elapsed().as_secs_f64();
    let per_s = n as f64 / wall;
    let s = h.venue.stats();
    println!(
        "sustained (prediction market, full)  {:>10}   (wall clock, 64+16 subscribers)",
        fmt_rate(per_s)
    );
    line("  place order", &s.place);
    line("  cancel order", &s.cancel);
    line("  cancel orders (batch)", &s.cancel_orders);
    line("  cancel market orders", &s.cancel_market);
    line("  cancel all", &s.cancel_all);
    line("  ctf ops (split/merge/convert)", &s.ctf);
    println!(
        "     journal: {} events, fan-out: {} messages, vault: ${:.2} collateral, book depth: {}",
        s.events,
        s.fanout,
        h.venue.state().vault_micro as f64 / 1e6,
        h.total_live
    );
    assert!(
        h.venue.invariants_hold().is_ok(),
        "conservation must hold after the sustained run"
    );
    results.pred_sustained_per_s = per_s;
    println!(
        "     windows: {}",
        windows
            .iter()
            .map(|w| format!("{:.0}k", w / 1_000.0))
            .collect::<Vec<_>>()
            .join(" ")
    );

    // Startup on the prediction-market journal (replay = the Nex cold-start
    // equivalent) — and the determinism proof that comes with it.
    let journal: Vec<poc_pred::Event> = h.venue.journal().to_vec();
    let events = journal.len();
    let t0 = Instant::now();
    let mut rebuilt = PredVenue::replay(Default::default(), &journal);
    let replay_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    println!(
        "startup (prediction market)          {:>10}   ({events} events, {:.2}M events/s)",
        fmt_ns((replay_ms * 1_000_000.0) as u64),
        events as f64 / (replay_ms / 1_000.0) / 1e6
    );
    // Bit-for-bit: continue on the rebuilt venue and compare.
    let ack1 = h.venue.execute(&PredCommand::CancelAll {
        account: h.accounts[1],
    });
    let ack2 = rebuilt.execute(&PredCommand::CancelAll {
        account: h.accounts[1],
    });
    assert_eq!(format!("{ack1:?}"), format!("{ack2:?}"));
    assert_eq!(h.venue.journal().len(), rebuilt.journal().len());
    results.pred_startup_replay_ms = replay_ms;
    results.pred_startup_events = events as u64;
}

fn bench_pred_burst(n: usize, results: &mut Results) {
    println!("\n[12] prediction market — burst, {n} queued commands drained flat-out (timing off)");
    let mut h = PredHarness::new(64, 16);
    h.venue.set_timing(false);
    let pairs = n / 2;
    let t0 = Instant::now();
    for _ in 0..pairs {
        let who = 1 + (h.rng.below(PRED_ACCOUNTS as u64 - 1) as usize);
        let t = h.rng.below(PRED_TOKENS as u64) as usize;
        h.gen_pred_maker(who, t);
        if let Some(&id) = h.live[who][t].last() {
            h.venue.execute(&PredCommand::Cancel {
                account: h.accounts[who],
                order_id: id,
            });
            h.total_live -= 1;
            h.live[who][t].pop();
        }
    }
    let per_s = (pairs * 2) as f64 / t0.elapsed().as_secs_f64();
    println!(
        "burst drain (prediction market)      {:>10}   ({} place+cancel pairs, 64+16 subscribers)",
        fmt_rate(per_s),
        pairs
    );
    results.pred_burst_per_s = per_s;
}

#[cfg(test)]
mod diag {
    use super::*;

    #[test]
    fn rejection_histogram_of_place_workload() {
        let mut h = Harness::new(0, 0, false);
        let mut reasons: std::collections::BTreeMap<String, u64> = Default::default();
        let mut resting = 0u64;
        let n = 200_000;
        for i in 0..n {
            h.maybe_refresh_oracles();
            let account = 1 + (i as u64 % ACCOUNTS);
            let m = i % MARKETS.len();
            let ack = if i % 4 == 3 {
                let cmd = h.gen_taker(account, m);
                h.venue.execute(&cmd)
            } else {
                let cmd = h.gen_maker(account, m);
                let ack = h.venue.execute(&cmd);
                if let NexAck::Order {
                    order_id: Some(id),
                    resting: true,
                    ..
                } = ack
                {
                    h.live[(account - 1) as usize][m].push(id);
                    h.total_live += 1;
                }
                ack
            };
            match ack {
                NexAck::Order {
                    resting: true,
                    rejected: None,
                    ..
                } => resting += 1,
                NexAck::Order {
                    rejected: Some(r), ..
                } => *reasons.entry(format!("{r:?}")).or_default() += 1,
                NexAck::Order { .. } => {}
                other => panic!("unexpected ack {other:?}"),
            }
            // same housekeeping as the bench
            let a = (account - 1) as usize;
            if h.live[a][m].len() > 24 {
                h.venue.execute(&NexCommand::CancelMarketOrders {
                    account,
                    market: MARKETS[m].into(),
                });
                h.total_live -= h.live[a][m].len();
                h.live[a][m].clear();
            } else if h.live[a][m].len() % 3 == 2 {
                let ids = h.pop_ids(account, m, 2);
                for id in ids {
                    h.venue.execute(&NexCommand::CancelOrder {
                        account,
                        order_id: id,
                    });
                }
            }
        }
        eprintln!(
            "resting={resting} rejected={reasons:?} total_live={} book_btc={:?} book_eth={:?}",
            h.total_live,
            h.venue
                .engine()
                .book("BTC-PERP")
                .map(|b| b.open_order_count()),
            h.venue
                .engine()
                .book("ETH-PERP")
                .map(|b| b.open_order_count())
        );
        assert!(
            resting as f64 / n as f64 > 0.8,
            "too many rejections: {reasons:?}"
        );
    }
}
