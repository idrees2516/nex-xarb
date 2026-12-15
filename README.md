# nex-xarb

**One repo for trading and prediction across many assets: the 100%
reverse-engineered Polymarket NEX exchange, with the XARB multi-asset
latency-arbitrage and prediction engine running on top of it — in Rust.**

This is the merge of two lineages:

| lineage | repo | what it contributed |
|---|---|---|
| the **venue** | [`perp-nex-clob`](https://github.com/idrees2516/perp-nex-clob) (fork of `perp-options-clob`) | the reverse-engineered Polymarket **Nex** command surface, the full **prediction-market model** (binary + neg-risk events, YES/NO outcome tokens, CTF split/merge/convert, reservation balances, complementary matching, fees, settlement), and the perp/options CLOB engine underneath it all |
| the **trader** | [`xarb`](https://github.com/idrees2516/xarb) (evolved from `polymarket-btc-arb`) | the **multi-asset strategy**: every Polymarket up/down series (7 assets × 5-minute + 4 × 15-minute windows, UP **and** DOWN), σ-auto-calibrated digital fair values from live Binance spot, the 4-condition trigger set, net-edge profitability gating, Whalley–Wilmott δ-hedging per asset, early-exit value capture, live market-data clients (Binance WS, Polymarket gamma/CLOB WS/REST, EIP-712 signing) |

The integration is **real**, not simulated book-walks: the strategy's fills
are signed FAK orders on the embedded reverse-engineered engine — signature
gating, salt replay protection, USDC/share reservations, complementary
YES/NO mint-merge matching, floor-rounded fees, market resolution and CTF
redemption, all under conservation invariants and bit-for-bit replay.

```
┌─────────────────────────── nex-xarb ────────────────────────────────┐
│  TRADING LAYER (xarb-*)                                             │
│  universe engine · FV/σ models · triggers · net-edge gate ·         │
│  δ-hedger · early exit · capture accounting · server + dashboard    │
│        │ signed FAK orders (PolySig, salt-unique)                   │
│        ▼                                                             │
│  VENUE (poc-pred + poc-nex on poc-engine)                           │
│  the reverse-engineered Polymarket model: YES/NO books, mint/merge  │
│  complementary matching, reservation balances, fees, resolution,    │
│  redemption — deterministic, replayable, invariant-checked          │
│        plus the perp/options CLOB (poc-engine) for derivatives      │
└──────────────────────────────────────────────────────────────────────┘
   feeds: Binance spot WS · Polymarket gamma + CLOB WS/REST · EIP-712
```

---

## Quickstart

```bash
cargo test --workspace                        # 569 tests, zero failures
cargo run --release -p xarb-demo              # the full deterministic session:
                                              #   fires → venue fills → δ-hedge →
                                              #   early exit → settle → redeem →
                                              #   conservation + replay proofs
cargo run --release -p xarb-server            # sim world + dashboard on :8080
cargo run --release -p xarb-server -- --live  # live feeds, paper fills
cargo run --release -p xarb-bench             # pipeline + venue benchmarks

# the venue-side suites (kept from perp-nex-clob)
cargo run --release -p poc-nex-bench          # Nex head-to-head comparison
cargo run -p poc-demo                         # full perp/options venue session
cargo run --release -p poc-bench -- micro     # engine micro-benchmarks
```

## What the demo proves (`xarb-demo`)

A scripted 11-minute session on the seeded synthetic world (deterministic —
identical output on every machine):

1. **Boot** — the reverse-engineered venue lists all 11 series windows;
   the mirroring liquidity provider splits CTF inventory for both tokens.
2. **The session** — Binance sprints (ETH, DOGE, SOL, XRP) open genuine
   reaction-lag edges; every fire executes as a **signed FAK order** on
   the venue and delta-hedges on the asset's own symbol.
3. **The accounting** — per-trade PnL (binary + venue fees + hedge cash
   flow), win/loss/exit stats, and the zero-miss capture proof.
4. **The venue** — 700k+ journal events, every fill a real match.
5. **The proofs** — money conservation
   (`Σcash + fees + vault == net deposits`) and a **bit-for-bit replay**
   of the whole session from the journal.
6. **The perp leg** — the same platform trades BTC-PERP through the Nex
   surface (MM quotes → taker cross → atomic cancel-all).

## Benchmarks (measured here, 2-vCPU shared sandbox, release build)

| operation | Polymarket Nex (published) | this repo | × |
|---|---|---|---|
| taker place — signed FAK, full model | 3.76 ms p99 | **≈0.22–0.37 ms p50/p99** | **10–17×** |
| settle (resolve + redeem) | — | ≈13–185 µs | — |
| evaluate — 11 markets, both sides, per tick | — | ≈12–23 µs p99 | — |
| sustained multi-market evaluation | — | **≈3.3M ticks/s** | — |
| FV (Normal-Cdf digital) | — | ≈20 ns | — |
| prediction-market sustained capacity (nex-bench) | 100k cmd/s | **358.9k/s** | 3.59× |
| perp/options CLOB sustained capacity (nex-bench) | 100k cmd/s | **215.1k/s** | 2.15× |

Full venue-side methodology and percentile detail:
[docs/NEX_COMPARISON.md](docs/NEX_COMPARISON.md) · strategy-side: run
`cargo run --release -p xarb-bench`.

## Repo layout

```
crates/
├── core · orderbook · oracle · economics · margin · volsurface · risk ·
│   rfq · engine · settlement · persist · api · governance · fix · bench ·
│   demo                                    ← the perp/options CLOB engine
├── nex · nex-bench                         ← the Nex command-surface port
│                                             + the head-to-head suite
├── pred                                    ← the full Polymarket
│                                             prediction-market model
└── xarb-core · xarb-hft · xarb-feeds ·      ← the trading layer
    xarb-venue · xarb-strategy ·              (math · lock-free kernel ·
    xarb-bench · xarb-server · xarb-demo      live clients · venue adapter ·
                                               universe engine · bench ·
                                               server · demo)
docs/                                        ← every design doc, kept + new
```

## The trading layer (crates/xarb-*)

- **`xarb-core`** — dependency-free numeric core: digital-option fair
  values (`Φ((S−K)/(σ√τ))` with the σ floor), per-market σ
  auto-calibration (implied inversion from live PM mids, EWMA blend,
  dynamic median floor, print-time snap), order-book ladders, the FV
  jump ring, the multi-asset universe registry (BTC-anchored σ units
  generalize every knob to every asset), a deterministic RNG.
- **`xarb-hft`** — the lock-free kernel ported from the v0.4 HFT core:
  Vyukov SPSC rings, bit-packed hot words, token parker, CPU affinity,
  alloc-free log histograms. (The one place `unsafe` is allowed.)
- **`xarb-feeds`** — the live clients: multi-symbol Binance combined WS
  with live re-subscribe and staggered REST fallback; Polymarket gamma
  window discovery; dual-token CLOB WebSocket; the CLOB REST client with
  L1/L2 auth and FOK orders; **EIP-712 order signing byte-compatible with
  the official client**.
- **`xarb-venue`** — the bridge to the reverse engineering: `SimVenue`
  wraps `poc-pred` with a mirroring liquidity provider (its YES+NO
  inventory comes from genuine CTF splits), converts strategy intents
  into signed FAK orders, aggregates fills from the event journal, and
  settles windows by resolution + redemption. `LiveVenue` is the same
  trait over the production CLOB.
- **`xarb-strategy`** — the v0.5 universe engine (the faithful Rust port
  of the TS engine): every enabled market evaluated on every tick, both
  sides, the 4-condition AND (jump · floor · gap · net-edge after PM fee
  + hedge cost), all live-trading risk controls (dead-quote guard, hedge
  notional cap, wind-down add-block, cooldown, per-window caps), the
  Whalley–Wilmott δ-hedger, early-exit value capture, settlement, the
  zero-miss capture accounting, live settings with clamping, and the
  seeded synthetic world for offline replay.
- **`xarb-server`** — the platform server: engine on a dedicated thread,
  lock-free snapshot API (`GET /api/snapshot`), control API
  (`POST /api/control` — start/stop/reset/live settings), embedded
  dashboard, sim and live drivers.
- **`xarb-bench` / `xarb-demo`** — the measurement and the proof.

Detailed docs: [docs/XARB_TRADING.md](docs/XARB_TRADING.md) ·
[ARCHITECTURE.md](ARCHITECTURE.md) · [docs/NEX_COMPARISON.md](docs/NEX_COMPARISON.md)

## Multi-asset in one table

| | BTC | ETH | SOL | XRP | DOGE | BNB | HYPE |
|---|---|---|---|---|---|---|---|
| 5-minute up/down | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| 15-minute up/down | ✓ | ✓ | ✓ | ✓ | | | |

Every series: both sides evaluated every tick, σ in BTC-anchored points
scaled per asset (every knob means the same thing everywhere), hedge leg
on the market's own Binance symbol with its own LOT_SIZE.

## Honest notes

- The strategy's fee **gate** uses the conservative `min(p, 1−p)` shape;
  the reverse-engineered venue charges its own notional-based fee —
  accounting always uses the venue's actual charged fees.
- `--live` mode trades on live data with **paper fills** on the
  reverse-engineered venue (mirrored live books). Real order placement
  (`xarb-feeds::ClobClient`, EIP-712 FOK) is implemented and compiled in;
  wiring it as an `ExecutionVenue` impl is the marked next step.
- Trading bots lose real money in ways simulations don't show.
  Polymarket restricts access by jurisdiction; automated trading must
  comply with its terms. See [docs/RISKS](docs/) in the original xarb
  lineage before going anywhere near live capital.

## License

MIT.
