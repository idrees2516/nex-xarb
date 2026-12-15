# The XARB trading layer — architecture and semantics

This document specifies the trading layer added to the venue by the merge:
what every crate does, the exact strategy semantics (the v0.5 TS engine
port), the venue integration contract, and the determinism model.

## The strategy (what fires, exactly)

On **every tick** (Binance book/trade print, or a Polymarket book event)
of **every enabled market**, **both sides** (UP and DOWN) are evaluated:

```
FV  = Φ( (S − K) / (σ_eff · √τ) )          # the UP fair value, in cents
FVd = 100 − FV                              # the DOWN mirror
jump     = FV − FV(≥5 s ago)                # from the FV ring (50 ms cadence, 20 s keep)
gap      = FV − PM_ask                      # the reaction-lag edge
fee      = bps/10⁴ · min(p, 1−p) · 100      # PM taker fee estimate (conservative shape)
hedge    = 2.5 × Δ·ratio·S × 4.5 bps        # predicted δ-hedge turnover cost, ¢/share
net      = gap − fee − hedge                # the profit gate
```

**Fire when, in the same tick:** `jump ≥ 20¢` AND `FV > 60¢` AND
`gap ≥ 10¢` (book fresh) AND `net ≥ 1.5¢` — the DOWN side mirrors all
four with `FVd`/`−jump`.

Guards re-checked at fire time (all live-trading lessons, ported from the
v0.5 engine): auto-trade on · ≥45 s to close · 5 s signal cooldown ·
per-window trade cap · no second open position · window loaded ·
ask ≥ 3¢ (dead-quote guard) · net edge gate · observed-book depth ≥ 40%
of stake.

### σ_eff — auto-calibration

Per market, in the market's **own points** (BTC-anchored settings scaled
by price/83,200):

- **implied**: invert live PM mids through Φ⁻¹ (identifiability gate
  `|z| ≥ 0.35`, i.e. mids outside 36.3–63.7¢), EWMA-blended with realized
  (w = 0.65), robust-clamped per quote;
- **floor**: `max(abs_floor, 0.75 × median(σ_imp history))` — the honesty
  bound that stops FV claiming more certainty than the market itself;
- **snap**: while the PM book is printing (≤2 s), σ_eff is pinned to the
  print-implied σ, so FV tracks Polymarket's own quote — edge only exists
  in the genuine reaction-lag window;
- **cap**: 90 BTC-anchored pts (scaled).

Fallback (auto off): realized σ clamped to `[15.5, 90]` BTC-anchored pts.

### Execution — on the venue, not a book-walk

The observed ask ladder sizes the order (`stake` USD walked through the
levels, whole shares, ≥5). The order then executes as a **signed FAK
order on the venue** at the walk limit:

- `SimVenue` (sim/replay/live-paper): `poc-pred` with a mirroring LP —
  signature verify → salt guard → tick/size/fee validation → USDC
  reservation → the complementary YES/NO unified walk (Transfer | Mint |
  Merge) → floor-rounded fees → journal. Partial fills are FAK-killed and
  accounted at actuals. Early exits sell back at the bid the same way;
  settlements resolve the market and **redeem** the tokens for collateral.
- `LiveVenue` (next step): the same trait over `xarb-feeds::ClobClient`
  (EIP-712 FOK), already implemented in `xarb-feeds`.

### δ-hedging

Every fill opens a hedge on the market's own Binance symbol (paper leg,
exact cash-flow accounting):

- target `= −dir · shares · φ(d)/sd · ratio` (ratio default 0.5 — the
  cost-aware optimum; full replication of a 5 m digital costs ≈ the whole
  entry edge);
- **Whalley–Wilmott** no-trade band `max(min_lot, c·(κS²Γ)^⅓)`, capped at
  30% of target;
- **wind-down** (last 20 s, |d| > 1.2): risk-reduce only — never add into
  the expiry gamma;
- **force-flatten** at 3 s; **notional cap** `stake × 600` blocks
  model-σ blow-ups near expiry.

### Early exit

10 Hz per open trade: sell back at the PM bid when
`bid + exitBand ≥ FV` AND `captured = bid − entry ≥ minCapture` AND
`captured − exit fee ≥ 1¢`. Below the 5-share minimum, hold to settlement.

### Settlement

At window close (+200 ms): final Binance mid decides UP/DOWN → the venue
**resolves** the market and **redeems** the trader's tokens (proceeds
must equal the winning payoff — asserted); the hedge flattens with exact
cash-flow PnL; the discovery driver installs the next window (strike =
settlement price).

### Capture accounting (the zero-miss proof)

Every trigger-episode arm/fire/disarm is counted per market and globally;
every refusal logs an explicit reason. `missed` counts episodes that ended
without a fill — each one has a logged decision; engine-side silent
misses are 0 by construction.

## Determinism model

- Every engine entry point takes `now_ms`; no wall clock in logic
  (latency telemetry is measurement-only).
- No RNG in the engine; the synthetic world is a seeded xorshift64*
  (`xarb_core::DetRng`) with **fixed iteration order** (universe order,
  anchor order — never HashMap order).
- The same event stream → bit-identical trades, signals and capture
  counters (test-locked). The venue journal replays bit-for-bit
  (`PredVenue::replay`), proven at demo scale (700k+ events).

## Server

- Engine + venue on a dedicated thread; the API thread reads a
  pre-serialized snapshot through `ArcSwap` (lock-free) and sends control
  commands over an mpsc channel — the hot path never contended.
- `GET /api/snapshot` — the full universe grid, stats, capture, venue
  state (journal size, trader balance, conservation flag), signals,
  trades, settings.
- `POST /api/control` — `start | stop | reset | settings {key,value} |
  market {id,on}` — same validation and clamping as the engine.
- `--sim` (default): the seeded synthetic world with a scripted jolt
  cadence. `--live`: the real feeds (`xarb-feeds` multi-symbol Binance WS
  + Polymarket sockets) driving the same engine; fills paper on the
  reverse-engineered venue against mirrors of the live books.

## Fee-shape note

The strategy gate estimates the PM taker fee as `bps·min(p,1−p)`
(≥ the documented `bps·p(1−p)` at every price — conservative). The
reverse-engineered venue charges `bps·notional` — accounting uses the
venue's actual charged fees everywhere (trade rows, PnL, conservation).
The difference is visible and honest: e.g. exit at 74¢ pays 7.4¢/share
venue fee vs 2.6¢ gate estimate.
