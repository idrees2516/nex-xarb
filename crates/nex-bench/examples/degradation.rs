//! Windowed diagnostic: replicate the sustained perp-surface workload on
//! NexVenue and dump engine-state growth per window, to locate the source
//! of the monotonic throughput decline (180k -> 57k over 1M commands).

use poc_core::{Instrument, PerpMarket, Side};
use poc_engine::EngineConfig;
use poc_nex::{NexCommand, NexOrder, NexOrderKind, NexTif, NexVenue};
use std::time::Instant;

const ACCOUNTS: u64 = 32;
const MARKETS: [&str; 2] = ["BTC-PERP", "ETH-PERP"];
const MARKET_SHAPE: [(u64, u64, u64); 2] = [(80_000, 72_001, 87_999), (4_000, 3_601, 4_399)];

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }
    fn below(&mut self, n: u64) -> u64 {
        // xorshift64*
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545F4914F6CDD1D) % n
    }
}

struct H {
    venue: NexVenue,
    live: Vec<Vec<Vec<u64>>>,
    total_live: usize,
    rng: Rng,
    next_account: usize,
    last_oracle_ms: u64,
    oracle_refresh: bool,
}

impl H {
    fn new(subs: usize, oracle_refresh: bool) -> Self {
        let cfg = EngineConfig {
            limits: poc_risk::RiskLimits {
                max_position_lots: 10_000_000,
                max_open_orders: 100_000,
            },
            ..EngineConfig::default()
        };
        let mut venue = NexVenue::new(cfg);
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
        for _ in 0..subs {
            let _ = venue.market_bus_mut().subscribe();
        }
        let mut h = Self {
            venue,
            live: vec![vec![Vec::new(); MARKETS.len()]; ACCOUNTS as usize],
            total_live: 0,
            rng: Rng::new(0x5EED_0001),
            next_account: 0,
            last_oracle_ms: 1_000,
            oracle_refresh,
        };
        h.seed(16);
        h
    }

    fn seed(&mut self, per_side: usize) {
        for m in 0..MARKETS.len() {
            let (mid, low, high) = MARKET_SHAPE[m];
            for i in 0..per_side {
                let acct = 1 + (i as u64 % ACCOUNTS);
                let off = 2 + (i as u64 % 20);
                let qty = 1 + (i as u64 % 3);
                let b = mid.saturating_sub(off).max(low);
                let a = mid.saturating_add(off).min(high);
                self.place(acct, m, Side::Bid, b, qty);
                self.place(acct, m, Side::Ask, a, qty);
            }
        }
    }

    fn place(&mut self, account: u64, m: usize, side: Side, price: u64, qty: u64) {
        let cmd = NexCommand::PlaceOrder {
            account,
            order: NexOrder {
                market: MARKETS[m].into(),
                side,
                kind: NexOrderKind::Limit { price_ticks: price },
                qty_lots: qty,
                tif: NexTif::Gtc,
                post_only: false,
                client_ts: 0,
            },
        };
        if let poc_nex::NexAck::Order {
            order_id: Some(id),
            resting: true,
            ..
        } = self.venue.execute(&cmd)
        {
            self.live[(account - 1) as usize][m].push(id);
            self.total_live += 1;
        }
    }

    fn gen_maker(&mut self, account: u64, m: usize) {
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
        let (price, qty) = match side {
            Side::Bid => (
                center.saturating_sub(offset).max(low),
                1 + self.rng.below(3),
            ),
            Side::Ask => (
                center.saturating_add(offset).min(high),
                1 + self.rng.below(3),
            ),
        };
        self.place(account, m, side, price, qty);
    }

    fn gen_taker(&mut self, account: u64, m: usize) {
        let (_, low, high) = MARKET_SHAPE[m];
        let bbo = self
            .venue
            .engine()
            .book(MARKETS[m])
            .map_or((None, None), |b| b.bbo());
        let side = if self.rng.below(2) == 0 {
            Side::Bid
        } else {
            Side::Ask
        };
        let price = match (side, bbo) {
            (Side::Bid, (_, Some(a))) => a,
            (Side::Bid, _) => low + 10,
            (Side::Ask, (Some(b), _)) => b,
            (Side::Ask, _) => high - 10,
        };
        let qty = 1 + self.rng.below(2);
        self.place(account, m, side, price, qty);
    }

    fn clear_account(&mut self, account: u64) {
        let a = (account - 1) as usize;
        for m in 0..MARKETS.len() {
            self.total_live -= self.live[a][m].len();
            self.live[a][m].clear();
        }
    }

    fn account(&mut self) -> u64 {
        self.next_account = (self.next_account + 1) % ACCOUNTS as usize;
        (self.next_account + 1) as u64
    }

    fn pop_ids(&mut self, account: u64, m: usize, n: usize) -> Vec<u64> {
        let a = (account - 1) as usize;
        let take = n.min(self.live[a][m].len());
        let ids: Vec<u64> = self.live[a][m].drain(..take).collect();
        self.total_live -= ids.len();
        ids
    }

    fn maybe_refresh_oracles(&mut self) {
        if !self.oracle_refresh {
            return;
        }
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

    fn step(&mut self) {
        self.maybe_refresh_oracles();
        if self.total_live > 2_048 {
            let account = self.account();
            self.venue.execute(&NexCommand::CancelAll { account });
            self.clear_account(account);
            return;
        }
        let account = self.account();
        let m = self.rng.below(MARKETS.len() as u64) as usize;
        match self.rng.below(1_000) {
            0..=674 => {
                if self.rng.below(4) == 0 {
                    self.gen_taker(account, m);
                } else {
                    self.gen_maker(account, m);
                }
            }
            675..=824 => {
                let ids = self.pop_ids(account, m, 1);
                if ids.is_empty() {
                    self.gen_maker(account, m);
                } else {
                    self.venue.execute(&NexCommand::CancelOrder {
                        account,
                        order_id: ids[0],
                    });
                }
            }
            825..=899 => {
                let ids = self.pop_ids(account, m, 5);
                if ids.is_empty() {
                    self.gen_maker(account, m);
                } else {
                    self.venue.execute(&NexCommand::CancelOrders {
                        account,
                        order_ids: ids,
                    });
                }
            }
            900..=959 => {
                self.venue.execute(&NexCommand::CancelMarketOrders {
                    account,
                    market: MARKETS[m].into(),
                });
                self.total_live -= self.live[(account - 1) as usize][m].len();
                self.live[(account - 1) as usize][m].clear();
            }
            _ => {
                self.venue.execute(&NexCommand::CancelAll { account });
                self.clear_account(account);
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let variant = args.get(1).map_or("base", |s| s.as_str());
    let n: usize = args
        .get(2)
        .map_or(1_000_000, |s| s.parse().unwrap_or(1_000_000));
    let oracle_refresh = variant != "nooracle";
    println!(
        "variant={variant} n={n} oracle_refresh={oracle_refresh} size_of_event={}",
        std::mem::size_of::<poc_engine::Event>()
    );
    let mut h = H::new(0, oracle_refresh);
    let window = n / 10;
    let mut t_win = Instant::now();
    let mut first_orphan: Option<(u64, u64)> = None;
    for i in 0..n {
        h.step();
        if (i + 1) % window == 0 {
            let r = window as f64 / t_win.elapsed().as_secs_f64();
            let e = h.venue.engine();
            let btc = e.book("BTC-PERP").map_or(0, |b| b.open_order_count());
            let eth = e.book("ETH-PERP").map_or(0, |b| b.open_order_count());
            let ix = e.index_sizes();
            let st = e.stats();
            // Orphans: tracked in account.open_orders but absent from every
            // book (and not parked stops).
            let mut orphans = 0usize;
            let mut orphan_ids: Vec<(u64, u64)> = Vec::new();
            for acct in 1..=ACCOUNTS {
                if let Some(a) = e.account(acct) {
                    for (id, info) in &a.open_orders {
                        let booked = e.book(&info.symbol).is_some_and(|b| b.get(*id).is_some());
                        if !booked {
                            orphans += 1;
                            if orphan_ids.len() < 4 {
                                orphan_ids.push((acct, *id));
                            }
                            if first_orphan.is_none() {
                                first_orphan = Some((acct, *id));
                            }
                        }
                    }
                }
            }
            println!(
                "win {:>2}: {:>7.0}/s  jrn={:>7} live={:>4} (btc {btc} eth {eth}) rsv={:>4} oo={:>4} ORPHANS={:>4} sample={:?} marks={:>6} trades={:>6} rss={:>5} MB",
                (i + 1) / window,
                r,
                ix.journal,
                h.total_live,
                ix.reservations,
                ix.open_orders,
                orphans,
                orphan_ids,
                ix.mark_samples,
                st.trades,
                rss_mb()
            );
            t_win = Instant::now();
        }
    }

    // Trace the first orphan's lifecycle through the journal.
    if let Some(&(acct, id)) = first_orphan.as_ref() {
        println!("\n--- journal trace for order {id} (account {acct}) ---");
        let j = h.venue.engine().journal();
        let mut shown = 0;
        for ev in j {
            let mentions = match ev {
                poc_engine::Event::OrderResting { order, .. } => order.id == id,
                poc_engine::Event::OrderClosed { order_id, .. } => *order_id == id,
                poc_engine::Event::TradeExecuted(t) => {
                    t.maker_order_id == id || t.taker_order_id == id
                }
                poc_engine::Event::OrderRejection(r) => r.order_id == id,
                poc_engine::Event::StpCancels { maker_ids, .. } => maker_ids.contains(&id),
                _ => false,
            };
            if mentions && shown < 12 {
                shown += 1;
                println!("  {ev:?}");
            }
        }
        if shown == 0 {
            println!("  (no events mention order {id})");
        }
    }
}

fn rss_mb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find(|l| l.starts_with("VmRSS:")).and_then(|l| {
                l.split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<u64>().ok())
            })
        })
        .unwrap_or(0)
}
