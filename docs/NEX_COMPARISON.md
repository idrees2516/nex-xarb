# NEX_COMPARISON.md — our engine running Nex's functionality, vs Nex's published numbers

This document is the head-to-head comparison that motivated this fork:
Polymarket's **Nex** — their next-generation CLOB — published a set of internal
exchange timings when they announced it. We took our own engine (the
`perp-options-clob` deterministic perp + options CLOB) and did two things:

1. implemented **Nex's functionality surface** on top of it (the
   [`poc-nex`](../crates/nex) crate) — the four verbs, the WS fan-out, shadow
   mode, fast startup; and
2. implemented the **full Polymarket prediction-market model** (the
   [`poc-pred`](../crates/pred) crate) — the way prediction markets actually
   work: binary and neg-risk events, YES/NO outcome tokens, the CTF
   split/merge/convert lifecycle, signature-gated orders, the Polymarket
   reservation model, complementary mint/merge matching, and the settlement
   invariants.

Both surfaces are benchmarked on the exact same axes Nex published, with the
same measurement discipline. The prediction-market surface is the
apples-to-apples one: **Nex is a prediction-market engine**.

**TL;DR:** on every operation Nex benchmarked, both of our surfaces answer in
**microseconds or nanoseconds** where Nex answers in milliseconds — the
prediction-market surface lands at **~107×–~598× faster at p99**, and
**sustains 359k commands/s vs Nex's 100k/s (3.6×)** with full fan-out (80
subscribers) and the complete CTF reservation model on every order. Burst is
**628k/s (4.2× Nex's 150k)**, cold start **~15× faster**. The perp/options
surface — which carries full portfolio-margin risk on every order — sustains
215k/s (**2.15×**) and bursts at 480k/s.

| Operation | Nex p99 | Ours (prediction market) | Ours (perp CLOB) |
|---|---|---|---|
| place order | 3.76 ms | 6.7 µs (**~558×**) | 10.3 µs (**~364×**) |
| cancel orders (batch 10) | 3.20 ms | 16.7 µs (**~192×**) | 15.6 µs (**~205×**) |
| cancel market orders | 5.14 ms | 8.6 µs (**~598×**) | 17.1 µs (**~301×**) |
| cancel all (atomic) | 3.14 ms | 29.5 µs (**~107×**) | 25.7 µs (**~122×**) |
| WS write (p99) | 99 µs | — | 765 ns (**~129×**) |
| **sustained capacity** | 100k/s | **358.9k/s (3.59×)** | 215.1k/s (2.15×) |
| burst capacity | 150k/s | **628.2k/s (4.19×)** | 480.3k/s (3.20×) |
| startup (cold) | 15 s | **967 ms (~15.5×)**, 3.46M events/s | 356 ms replay (~42×) |

## 1. What Nex is (and what they published)

Nex is Polymarket's new exchange, built from the ground up in Rust after
their VP of DeFi Engineering concluded the legacy CLOB "couldn't be saved".
Announced with a shadow-mode production run and these **internal exchange
timings** (not end-to-end):

| Operation | Legacy CLOB p99 | Nex p95 | Nex p99 |
|---|---|---|---|
| Place order | 1.55 s | 1.59 ms | 3.76 ms |
| Cancel orders | 627.92 ms | 1.58 ms | 3.20 ms |
| Cancel market orders | 810.16 ms | 2.27 ms | 5.14 ms |
| Cancel all (response → complete) | 35.70 ms → ~636 ms–2.04 s | 1.58 ms | 3.14 ms |
| WS write latency p99 | 44.5–88.1 ms | — | 0.099 ms |
| Sustained capacity | 10k cmd/s (15k burst) | — | 100k cmd/s (150k burst) |
| Startup time | ~5 min | — | 15 s |

Sources: Josh Stevens (@devjoshstevens), Nex announcement, November 2026 —
[x.com/devjoshstevens/status/2121241806469796103](https://x.com/devjoshstevens/status/2121241806469796103);
[docs.polymarket.com/nex](https://docs.polymarket.com/nex) (sandbox docs);
press coverage of the sandbox opening (CoinDesk, PANews, November 2026).

Nex's headline engineering properties:

1. **Drop-in CLOB API replacement** — same REST/WS surface, no breaking
   changes for market makers or builders.
2. **Atomic cancel-all** — "responds only after everything is actually
   cancelled" (the legacy CLOB acknowledged first and cancelled in the
   background for another ~600 ms–2 s).
3. **Deterministic design** — the rewrite removed the old CLOB's race
   conditions.
4. **Shadow-mode validation** — a Nex instance mirrored production traffic
   for four weeks, validating matching correctness, latency and stability
   side-by-side with the live exchange.
5. **10× capacity** — 100k commands/s sustained, 150k burst, targeting 1M/s
   long-term.
6. **Fast startup** — 15 s cold start vs ~5 min.

## 2. What we implemented

### 2a. The full Polymarket prediction-market model (`poc-pred`)

The prediction market, the way Polymarket actually runs it:

| Polymarket functionality | Our implementation |
|---|---|
| Binary markets ("Will X happen?") | `create_market` → a YES/NO **outcome-token pair**; each token trades on its own book at $0.01 ticks |
| Neg-risk events (multi-outcome: elections, categories) | `create_negrisk_event` → N markets sharing an event; NO-token **conversion** between outcomes (`ConvertNoToYeses`), the neg-risk adapter model |
| CTF economics (the on-chain Conditional Token Framework) | **Split** ($1 → 1 YES + 1 NO), **Merge** (1 YES + 1 NO → $1), **Event split/merge** for neg-risk baskets — exact conservation, enforced by invariant checks |
| YES/NO complementary matching | A BUY of YES at p can fill against a SELL of YES at p **or** a BUY of NO at 1−p (mint) / SELL of NO... the engine routes each taker through the **transfer, mint, and merge routes** and picks the best price across the unified ladder |
| The Polymarket reservation model | BUYs reserve USDC (`price × qty`), SELLs reserve outcome-token inventory — available balances computed per token, per account |
| Signed orders (EIP-712-style) | `SignedOrder` with salt/maker/signature-type, a deterministic signature scheme (`sign_with`), on-venue signer registry, and signature verification on the place path |
| Order types & TIFs | GTC / GTD / FOK / IOC; post-only; min-size and tick validation with the Polymarket rejection reasons |
| Fees | taker fee schedule on the outcome-token consideration, maker rebates |
| Settlement | resolve → YES/NO redemption at the outcome price; the vault's collateral accounting is conserved through every operation (asserted after every sustained run) |
| Market lifecycle | create → open → trading → resolve; market/user buses fan out book and user events; full event-sourced journal + `replay` |

The sustained benchmark churns this **whole surface**: 67.5% mixed
maker/taker placements across 10 outcome-token books (binary + a 4-outcome
neg-risk event), 15% single cancels, 15% batch/market cancels, 4%
cancel-alls, and **1% CTF operations** (split / merge / neg-risk conversion /
event split) — the prediction-market equivalent of the perp suite's MM churn,
with conservation asserted at the end.

### 2b. Nex's command surface (`poc-nex`)

Everything Nex benchmarked, ported onto the perp/options engine — same
verbs, same semantics:

| Nex functionality | Our implementation | Where |
|---|---|---|
| `POST /order` (limit, market, post-only, GTC/IOC/FOK) | `NexCommand::PlaceOrder` → engine `Command::Place` (the engine already had post-only, TIFs, STP, batch, OCO, TWAP...) | `command.rs`, `lib.rs` |
| `DELETE /order` (single cancel) | `NexCommand::CancelOrder` → `Command::Cancel` | `command.rs` |
| `DELETE /orders` (batch cancel) | `NexCommand::CancelOrders` → `Command::CancelBatch` (atomic) | `command.rs` |
| `DELETE /cancel-market-orders` | `NexCommand::CancelMarketOrders` → `Command::CancelAll { symbol: Some }` | `command.rs` |
| `DELETE /cancel-all` — **atomic** | `NexCommand::CancelAll` → `Command::CancelAll { symbol: None }`. Single synchronous command; the ack is emitted after the book is clean. | `command.rs` |
| `/ws/market` (book, price, trades) | `MarketDataBus` market channel: per-command top-of-book updates + trade prints, 64-byte `Copy` messages, allocation-free publish | `marketdata.rs` |
| `/ws/user` (orders, fills) | User channel: order open/close/rejected + per-side fills, routed only to user-channel subscribers | `marketdata.rs`, `lib.rs` |
| Deterministic core | Already the engine's foundation: pure `plan()` → `apply_event()`, event-sourced journal, bit-for-bit `Engine::replay` | inherited |
| Shadow mode | `NexVenue::with_shadow()`: every command mirrored to a replica snapshotted from the journal; journal tails compared **bit-for-bit after every command** | `shadow.rs` |
| Fast startup | `NexVenue::replay(config, journal)` + the WAL recovery path (`poc-persist`) | `lib.rs` |
| Internal per-command timings | `NexStats`: per-verb ns histograms (p50/p95/p99/max/mean), recorded inside `execute` | `stats.rs` |

The slow-reader answer is stronger than Nex's: the fan-out writer **never
allocates, never locks, never blocks** — a lagging subscriber's ring is
lapped and flagged (sequence-gap detection), so a slow consumer can only
lose its own liveness, never stall the matching path.

## 3. Methodology

**Theirs** (as published): internal exchange timings measured on live
production traffic mirrored into a Nex instance in shadow mode — the full
production stack: matching, risk, persistence, fan-out, multi-tenancy, on
production hardware.

**Ours**: `cargo run --release -p poc-nex-bench` — a single deterministic
sequencer thread on this repo's CI sandbox (2 vCPUs, shared, no pinning),
release profile (LTO thin, codegen-units=1). Every measured command runs
the **full pipeline**: command translation → pre-trade gate (portfolio
margin or the CTF reservation model) → matching (including the unified
YES/NO complementary ladder on the prediction-market surface) → account
updates → journal append → market-data fan-out → synchronous ack.
Per-command timings include two `Instant::now()` reads (~40–50 ns of
measurement overhead — the same internal-timing overhead Nex's numbers
carry).

Workloads are statistically validated: the perp place benchmark's rejection
rate is < 0.5% (a `#[test]` in `nex-bench` asserts > 80% of placements rest
or fill), books hold realistic depth, and oracles refresh on a 30 s cadence
so marks never go stale mid-run. Cancel benchmarks cancel **live, owned
orders** (10 per batch), never phantom ids. The prediction-market sustained
run asserts **conservation of collateral and shares after every run** and
replays its journal bit-for-bit.

**Stability discipline:** the sustained runs are reported in ten windows;
every window must hold its rate (a monotonic decline would mean state
growing with command count — the classic sequencer rot). Both surfaces
print their windows; both are flat (see §4).

Fairness caveats, stated plainly:

* Nex's numbers are from their production deployment on real hardware; ours
  are from a shared 2-vCPU sandbox. Absolute throughput here understates
  what the same code does on real iron.
* Nex's timings include their persistence and fan-out at production scale;
  ours include ours at benchmark scale (80 subscribers).

## 4. Results

Machine: 2 vCPU sandbox, release build. `n` per row: 200k places, 20k
batch/market/all cancels, 1M sustained commands, 150k burst commands, 100k
WS publishes, 376,650 (perp) / 3,348,983 (pred) replayed events.

### 4a. Prediction market — the full Polymarket model

| Operation | Nex p95 | Nex p99 | Ours full p99 | Speedup (p99) |
|---|---|---|---|---|
| place order | 1.59 ms | 3.76 ms | 6.74 µs | **~558x** |
| cancel orders (batch 10) | 1.58 ms | 3.20 ms | 16.70 µs | **~192x** |
| cancel market orders | 2.27 ms | 5.14 ms | 8.60 µs | **~598x** |
| cancel all (atomic) | 1.58 ms | 3.14 ms | 29.48 µs | **~107x** |
| Sustained capacity | — | 100.0k/s | **358.9k/s** | **3.59x** |
| Burst capacity | — | 150.0k/s | **628.2k/s** | **4.19x** |
| Startup (cold) | — | 15,000 ms | 967 ms journal replay (3.46M events/s) | **~15.5x** |

Sustained windows (1M commands, 10 windows of 100k, 64+16 subscribers):
`367k 373k 363k 360k 367k 354k 337k 347k 365k 361k` — flat. The core
sequencer (fan-out detached) sustains **582.1k/s**.

### 4b. Perp / options CLOB — the original engine surface

| Operation | Nex p95 | Nex p99 | Ours core p95 | Ours core p99 | Ours full p99 | Speedup (p99) |
|---|---|---|---|---|---|---|
| place order | 1.59 ms | 3.76 ms | 4.53 µs | 6.61 µs | 10.32 µs | **~364x** |
| cancel orders (batch 10) | 1.58 ms | 3.20 ms | 9.53 µs | 15.62 µs | 15.62 µs | **~205x** |
| cancel market orders | 2.27 ms | 5.14 ms | 10.54 µs | 17.09 µs | 17.09 µs | **~301x** |
| cancel all (atomic) | 1.58 ms | 3.14 ms | 18.95 µs | 25.66 µs | 25.66 µs | **~122x** |
| WS write (p99) | — | 99.00 µs | — | — | 765 ns | **~129x** |
| Sustained capacity | — | 100.0k/s | 272.1k/s | — | **215.1k/s** | **2.15x** |
| Burst capacity | — | 150.0k/s | 765.6k/s | — | 480.3k/s | **3.20x** |
| Startup (cold) | — | 15,000 ms | — | — | 356.5 ms replay (219.9 ms WAL) | **~42.1x** |

Sustained windows: `198k 196k 223k 212k 223k 221k 222k 222k 222k 216k` —
flat. Every command pays for full portfolio-margin risk and an
80-subscriber fan-out.

* **core** = sequencer with fan-out detached (no subscribers) — isolates
  the matching/risk/journal cost.
* **full** = whole pipeline with 64 market-channel + 16 user-channel
  subscribers attached.

Percentile detail (prediction market, full pipeline):

```
[10] pred: place order                  p50=   1.80 µs  p95=   4.91 µs  p99=   6.85 µs  mean=   2.49 µs  n=198241
[11] pred: sustained (1M mixed commands, 64+16 subscribers)
  place order                          p50=   1.90 µs  p95=   5.28 µs  p99=   8.12 µs  n=771075
  cancel order                         p50=   1.39 µs  p95=   2.81 µs  p99=   4.13 µs  n=83934
  cancel orders (batch)                p50=   1.74 µs  p95=   4.33 µs  p99=   6.38 µs  n=41801
  cancel market orders                 p50=   1.76 µs  p95=   6.33 µs  p99=   9.84 µs  n=60044
  cancel all                           p50=   9.39 µs  p95=  20.94 µs  p99=  29.18 µs  n=29835
  ctf ops (split/merge/convert)        p50=   1.26 µs  p95=   2.67 µs  p99=   3.96 µs  n=9444
     journal: 3,348,983 events, fan-out: 3,138,376 messages, vault conserved, 0 invariant violations
```

## 5. The sustained-capacity fix (0.84× → 2.15× / 3.59×)

The first full 1M-command run of the perp surface sustained only **86.6k/s
(0.86× Nex)** — and degraded monotonically: 180k/s in the first 100k-command
window, 57k/s in the last. The prediction-market surface, built later, was
flat. That asymmetry made the diagnosis possible.

**Root cause: the STP phantom-rest leak.** With self-trade prevention
`CancelNewest`, an incoming order that meets its own resting quote dies at
the self-trade — but `plan_match` still emitted an `OrderResting` event for
its GTC remainder. At apply time that rest failed the book's would-cross
guard (the account's own STP-protected maker still occupied the touch), so
the order was never booked — yet it was **tracked in the account's
open-order index and its margin reserved**, with no `OrderClosed` event ever
coming to release it. Every self-crossing taker leaked two index entries
(~4,200 over the run). The leak grew the account-index BTreeMaps linearly,
and per-command cost grew with them: throughput decayed linearly until the
run ended.

The fix (in `poc-engine`):

1. **`plan_match` honors `taker_canceled`**: a taker killed by STP now
   closes with a new `OrderCloseReason::StpCanceled` — fills that already
   printed stand, the remainder dies, the protected maker stays. This is
   the standard `CancelNewest` semantics.
2. **`apply_event(OrderResting)` never tracks a failed rest**: an order that
   cannot be booked (would-cross, missing instrument) never enters the
   account index or the reservation map. Event-sourced state stays a pure
   function of the journal.
3. **`Engine::index_sizes()`** exposes the internal index sizes as ops
   telemetry, and two regression tests pin the behavior: a targeted
   self-cross scenario (`self_trade_prevention_cancels_newest`) and a
   20k-command self-crossing churn that asserts every tracked order is
   book-backed and that replay reproduces the indexes exactly.

After the fix the perp surface sustains **215k/s flat** (198k→216k across
windows; the place p50 dropped from 12.5 µs to 3.8 µs), and the diagnostic
that found it ships as
`cargo run --release -p poc-nex-bench --example degradation` (windowed
throughput + index-size telemetry over a 1M-command churn).

## 6. Reading the results honestly

**Where we win, and why.** Nex's p99 latencies live in the 3–5 ms band
because a production exchange's hot path spans matching, risk, persistence
and fan-out across a multi-tenant service. Our venues are **single
deterministic sequencers**: one thread, no locks, no network in the measured
path, plan/apply separation, allocation-free fan-out. The same command
therefore completes in 6–30 µs at p99 — two to three orders of magnitude
faster. The atomic cancel-all gap is the widest engineering gap of the
legacy-CLOB era (up to ~2 s of half-open orders); on our engines it is one
synchronous command, 29 µs at p99 with a populated book.

**Sustained capacity.** Both surfaces now clear Nex's 100k/s with the full
pipeline attached — the prediction-market model at **3.6×** (359k/s) and
the portfolio-margin perp engine at **2.15×** (215k/s) — on a shared
2-vCPU sandbox, with flat per-window rates across the full 1M-command run.
The core sequencers burst at 582k/s (pred) and 766k/s (perp).

**Startup.** Nex rebuilt a full production exchange's state in 15 s (from
~5 min). We rebuild 3.35M prediction-market events through the same
`apply_event` the live path used — bit-for-bit identical state — in 967 ms
(**3.46M events/s**), and the perp journal's 376k events in 356 ms, plus
250k commands from an on-disk CRC-framed WAL in 220 ms.

**Shadow mode.** Nex validated matching correctness by mirroring production
traffic for four weeks. We ship the same tool as a feature: arm
`with_shadow()` and every command is mirrored and journal-compared
bit-for-bit, at a measured ~1.75× cost — and it has shown zero divergences
across every workload in this suite.

## 7. Reproduce

```bash
cargo test --workspace                 # engine + nex + pred tests (incl. invariants & workload sanity)
cargo run --release -p poc-nex-bench   # the full suite + comparison table (both surfaces)
cargo run --release -p poc-nex-bench -- quick   # 10x-smaller smoke run
cargo run --release -p poc-nex-bench --example degradation  # windowed stability diagnostic
```
