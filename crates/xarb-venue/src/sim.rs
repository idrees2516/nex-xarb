//! SimVenue — the XARB execution venue on top of the **reverse-engineered
//! Polymarket NEX engine** ([`poc_pred::PredVenue`]).
//!
//! The strategy's trades flow through the full Polymarket model:
//!
//! ```text
//! strategy intent ──► SignedOrder (PolySig, salt-unique, Eoa)
//!                        │ Command::Place { FAK }
//!                        ▼
//!        poc-pred sequencer: signature verify → salt replay guard →
//!        tick/size/fee validation → USDC reservation gate →
//!        complementary YES/NO unified walk (Transfer | Mint | Merge)
//!                        │ Event journal (bit-for-bit replayable)
//!                        ▼
//!        VenueFill { shares, avg_c, cost_µ$, fee_µ$ }
//! ```
//!
//! The liquidity provider (the "MM" account) mirrors the observed Polymarket
//! ladder — live in paper mode, synthetic in replay mode — by resting limit
//! orders on BOTH outcome tokens of every listed series. Its YES+NO inventory
//! comes from a genuine CTF **split** (`$1 → 1 YES + 1 NO`), so complementary
//! BUYs can route through the **mint** path exactly like the real exchange.
//!
//! Settlement is the real lifecycle too: [`SimVenue::resolve_series`] records
//! the resolution payout and [`SimVenue::redeem`] burns held outcome tokens
//! for collateral. [`PredVenue::invariants_hold`] proves money conservation
//! over the whole session.

use std::collections::HashMap;

use poc_pred::market::TICK_0_001;
use poc_pred::order::{SignatureType, SignedOrder, SIDE_BUY, SIDE_SELL};
use poc_pred::{
    Command, Event, MarketId, PredAck, PredConfig, PredTif, PredVenue, Reject, TokenId,
    MICRO_PER_DOLLAR,
};

use crate::{ExecutionVenue, OutcomeToken, VenueFill};

/// Signer secret of the strategy (taker) account.
pub const TRADER_SECRET: u64 = 0xA11CE;
/// Signer secret of the mirroring liquidity provider.
pub const MM_SECRET: u64 = 0xB0B;

/// Collateral seeded to the strategy account (µ$).
pub const TRADER_START_USDC_MICRO: u128 = 10_000 * MICRO_PER_DOLLAR as u128;
/// Collateral seeded to the mirroring MM (µ$) — covers the CTF split
/// inventory of every listed series plus the bid-side reservations of
/// every mirrored ladder.
pub const MM_START_USDC_MICRO: u128 = 5_000_000 * MICRO_PER_DOLLAR as u128;
/// CTF split size per listed series (YES+NO share pairs the MM mints).
pub const MM_SPLIT_SHARES: u64 = 100_000;

/// One listed up/down series window on the venue.
#[derive(Debug, Clone, Copy)]
pub struct SeriesMarket {
    /// The pred market id.
    pub market: MarketId,
    /// YES (= UP) outcome token.
    pub yes: TokenId,
    /// NO (= DOWN) outcome token.
    pub no: TokenId,
    /// Window-start epoch.
    pub epoch: u64,
}

/// The embedded reverse-engineered venue.
pub struct SimVenue {
    venue: PredVenue,
    trader: u64,
    mm: u64,
    /// `"series-id@epoch"` → market handle.
    listed: HashMap<String, SeriesMarket>,
    /// Series-id → every epoch ever listed (settlement lookups).
    history: HashMap<String, Vec<SeriesMarket>>,
    next_salt: u64,
    /// Taker fills executed (telemetry).
    pub taker_fills: u64,
    /// Mirror orders placed (telemetry).
    pub mirror_orders: u64,
}

impl Default for SimVenue {
    fn default() -> Self {
        Self::new(PredConfig::default())
    }
}

impl SimVenue {
    /// Boot the venue: register the trader + MM signers and fund them.
    pub fn new(config: PredConfig) -> Self {
        let mut venue = PredVenue::new(config);
        let trader = venue.register_signer(TRADER_SECRET);
        let mm = venue.register_signer(MM_SECRET);
        venue.deposit(trader, TRADER_START_USDC_MICRO);
        venue.deposit(mm, MM_START_USDC_MICRO);
        let v = SimVenue {
            venue,
            trader,
            mm,
            listed: HashMap::new(),
            history: HashMap::new(),
            next_salt: 1,
            taker_fills: 0,
            mirror_orders: 0,
        };
        v
    }

    fn key(market: &str, epoch: u64) -> String {
        format!("{market}@{epoch}")
    }

    /// List one up/down window for a series. Creates the market, opens it,
    /// splits MM inventory, and returns the handle.
    pub fn list_series(
        &mut self,
        series_id: &str,
        slug: &str,
        question: &str,
        epoch: u64,
    ) -> SeriesMarket {
        if let Some(m) = self.listed.get(&Self::key(series_id, epoch)) {
            return *m;
        }
        let market = self.venue.create_market(slug, question, TICK_0_001, 5);
        self.venue.open_market(market);
        let (yes, no) = {
            let m = self.venue.market(market).expect("just created");
            (m.yes_token, m.no_token)
        };
        let handle = SeriesMarket {
            market,
            yes,
            no,
            epoch,
        };
        // MM CTF split: $1 → 1 YES + 1 NO, the inventory both mirror sides
        // sell from (BUY-side mirrors reserve USDC instead).
        let ack = self.venue.execute(&Command::Split {
            account: self.mm,
            market,
            shares: MM_SPLIT_SHARES,
        });
        let _ = ack;
        self.listed.insert(Self::key(series_id, epoch), handle);
        self.history
            .entry(series_id.to_string())
            .or_default()
            .push(handle);
        handle
    }

    /// The currently listed window of a series, if any.
    pub fn series(&self, series_id: &str, epoch: u64) -> Option<SeriesMarket> {
        self.listed.get(&Self::key(series_id, epoch)).copied()
    }

    /// Every window ever listed for a series (oldest first).
    pub fn series_history(&self, series_id: &str) -> &[SeriesMarket] {
        self.history
            .get(series_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Cancel every MM order resting on the series' market (both books),
    /// then rest the mirrored ladders of BOTH outcome tokens atomically.
    /// Prices are in **cents** (0..100), sizes in whole shares. Bids must
    /// be sorted descending, asks ascending — as observed on the live books.
    ///
    /// Mirroring both sides together keeps the pair complementary (UP bid
    /// b ≡ DOWN ask 100−b), so the venue's unified walk can route genuine
    /// cross-token **mint** fills exactly like the production exchange.
    pub fn mirror_market(
        &mut self,
        series_id: &str,
        epoch: u64,
        up: (&[(f64, f64)], &[(f64, f64)]),
        down: (&[(f64, f64)], &[(f64, f64)]),
    ) {
        let Some(handle) = self.series(series_id, epoch) else {
            return;
        };
        // cancel all MM orders on this market (both books), then re-rest
        let _ = self.venue.execute(&Command::CancelMarketOrders {
            account: self.mm,
            market: handle.market,
        });
        for &(p_c, s) in up.1.iter() {
            self.mm_rest(handle.yes, SIDE_SELL, p_c, s);
        }
        for &(p_c, s) in up.0.iter() {
            self.mm_rest(handle.yes, SIDE_BUY, p_c, s);
        }
        for &(p_c, s) in down.1.iter() {
            self.mm_rest(handle.no, SIDE_SELL, p_c, s);
        }
        for &(p_c, s) in down.0.iter() {
            self.mm_rest(handle.no, SIDE_BUY, p_c, s);
        }
    }

    fn mm_rest(&mut self, token_id: TokenId, side: u8, price_c: f64, size: f64) {
        let shares = size as u64;
        if shares == 0 {
            return;
        }
        let Some(price_micro) = cents_to_tick(price_c, TICK_0_001) else {
            return;
        };
        if price_micro <= 0 || price_micro >= MICRO_PER_DOLLAR {
            return; // outside the (0, $1) band
        }
        // SELLs need free shares; BUYs need free USDC — clamp to keep the
        // mirror honest instead of spraying rejections into the journal.
        match side {
            SIDE_SELL => {
                let free = self.free_shares(self.mm, token_id);
                if free == 0 {
                    return;
                }
                let shares = shares.min(free);
                self.place_mm(token_id, side, price_micro, shares);
            }
            _ => {
                let free = self.free_usdc(self.mm);
                let need = u128::from(price_micro) * u128::from(shares);
                if free < need {
                    let affordable = (free / u128::from(price_micro.max(1))) as u64;
                    if affordable < 5 {
                        return;
                    }
                    self.place_mm(token_id, side, price_micro, affordable);
                } else {
                    self.place_mm(token_id, side, price_micro, shares);
                }
            }
        }
    }

    fn place_mm(&mut self, token_id: TokenId, side: u8, price_micro: u64, shares: u64) {
        let salt = self.next_salt;
        self.next_salt += 1;
        let order = SignedOrder::unsigned(
            salt,
            self.mm,
            self.mm,
            token_id,
            side,
            price_micro,
            shares,
            0, // maker fee rate on the mirror
            SignatureType::Eoa,
        );
        let ack = self.venue.place(order, PredTif::Gtc, MM_SECRET);
        if ack.order_resting() {
            self.mirror_orders += 1;
        }
    }

    /// Resolve a series window: `up_won` records the $1 payout side.
    pub fn resolve_series(&mut self, series_id: &str, epoch: u64, up_won: bool) -> bool {
        let Some(handle) = self.series(series_id, epoch) else {
            return false;
        };
        let payout: u16 = if up_won { 1000 } else { 0 };
        self.venue.resolve_market(handle.market, payout);
        true
    }

    /// Redeem every resolved token the trader still holds of a series
    /// window; returns the collateral proceeds (µ$).
    pub fn redeem(&mut self, series_id: &str, epoch: u64) -> u128 {
        let Some(handle) = self.series(series_id, epoch) else {
            return 0;
        };
        let before = self.trader_cash();
        let _ = self.venue.execute(&Command::Redeem {
            account: self.trader,
            market: handle.market,
        });
        self.trader_cash() - before
    }

    /// Trader's available USDC (µ$).
    pub fn trader_cash(&self) -> u128 {
        self.venue
            .state()
            .accounts
            .get(&self.trader)
            .map(|a| a.available_usdc_micro())
            .unwrap_or(0)
    }

    /// Trader's total USDC balance incl. reservations (µ$).
    pub fn trader_balance(&self) -> u128 {
        self.venue
            .state()
            .accounts
            .get(&self.trader)
            .map(|a| a.cash_micro as u128)
            .unwrap_or(0)
    }

    /// Trader's held shares of a token.
    pub fn trader_shares(&self, series_id: &str, epoch: u64, token: OutcomeToken) -> u64 {
        let Some(handle) = self.series(series_id, epoch) else {
            return 0;
        };
        let token_id = match token {
            OutcomeToken::Up => handle.yes,
            OutcomeToken::Down => handle.no,
        };
        self.venue
            .state()
            .accounts
            .get(&self.trader)
            .map(|a| a.shares(token_id))
            .unwrap_or(0)
    }

    /// MM free shares of a token (unreserved).
    fn free_shares(&self, account: u64, token_id: TokenId) -> u64 {
        self.venue
            .state()
            .accounts
            .get(&account)
            .map(|a| a.available_shares(token_id))
            .unwrap_or(0)
    }

    /// MM free USDC (µ$).
    fn free_usdc(&self, account: u64) -> u128 {
        self.venue
            .state()
            .accounts
            .get(&account)
            .map(|a| a.available_usdc_micro())
            .unwrap_or(0)
    }

    /// Best bid/ask (cents) of a token's mirrored book.
    pub fn book_top(
        &self,
        series_id: &str,
        epoch: u64,
        token: OutcomeToken,
    ) -> (Option<f64>, Option<f64>) {
        let Some(handle) = self.series(series_id, epoch) else {
            return (None, None);
        };
        let token_id = match token {
            OutcomeToken::Up => handle.yes,
            OutcomeToken::Down => handle.no,
        };
        let Some(book) = self.venue.state().books.get(&token_id) else {
            return (None, None);
        };
        let tick = self
            .venue
            .state()
            .markets
            .get(&handle.market)
            .map(|m| m.tick_micro)
            .unwrap_or(TICK_0_001);
        let bid = book.best_bid().map(|ticks| ticks_to_cents(ticks, tick));
        let ask = book.best_ask().map(|ticks| ticks_to_cents(ticks, tick));
        (bid, ask)
    }

    /// Venue journal length (replay handles).
    pub fn journal_len(&self) -> usize {
        self.venue.journal().len()
    }

    /// The wrapped venue (read access for benches and the demo).
    pub fn venue(&self) -> &PredVenue {
        &self.venue
    }

    /// Mutable access (admin commands, tick).
    pub fn venue_mut(&mut self) -> &mut PredVenue {
        &mut self.venue
    }

    /// Conservation invariants over the whole session.
    pub fn invariants_hold(&self) -> Result<(), String> {
        self.venue.invariants_hold()
    }

    /// Execute a taker order and derive the fill from the event journal.
    fn taker_exec(
        &mut self,
        series_id: &str,
        epoch: u64,
        token: OutcomeToken,
        side: u8,
        shares: u64,
        limit_c: f64,
        fee_bps: u64,
    ) -> VenueFill {
        if shares < 5 {
            return VenueFill::rejected("below 5-share minimum");
        }
        let Some(handle) = self.series(series_id, epoch) else {
            return VenueFill::rejected("series not listed");
        };
        let token_id = match token {
            OutcomeToken::Up => handle.yes,
            OutcomeToken::Down => handle.no,
        };
        let Some(price_micro) = cents_to_tick(limit_c, TICK_0_001) else {
            return VenueFill::rejected("limit off tick grid");
        };
        let journal_before = self.venue.journal().len();
        let salt = self.next_salt;
        self.next_salt += 1;
        let order = SignedOrder::unsigned(
            salt,
            self.trader,
            self.trader,
            token_id,
            side,
            price_micro,
            shares,
            fee_bps,
            SignatureType::Eoa,
        );
        let ack = self.venue.place(order, PredTif::Fak, TRADER_SECRET);
        let (our_order, rejected): (Option<u64>, Option<Reject>) = match &ack {
            PredAck::Order {
                order_id, rejected, ..
            } => (*order_id, rejected.clone()),
            _ => (None, None),
        };
        // aggregate this order's fills from the new journal slice
        let mut filled: u64 = 0;
        let mut cost: u128 = 0;
        let mut fees: u128 = 0;
        for ev in &self.venue.journal()[journal_before..] {
            if let Event::TradeExecuted(t) = ev {
                if t.taker_subaccount == self.trader && Some(t.taker_order_id) == our_order {
                    filled += t.qty_shares;
                    cost += u128::from(t.taker_price_ticks)
                        * u128::from(t.qty_shares)
                        * u128::from(t.tick_micro);
                    fees += t.taker_fee_micro;
                }
            }
        }
        if filled == 0 {
            let reason = rejected
                .as_ref()
                .map(reject_label_str)
                .unwrap_or_else(|| "no cross at limit".to_string());
            return VenueFill::rejected(reason);
        }
        self.taker_fills += 1;
        let avg_c = (cost as f64) / (filled as f64) / 10_000.0;
        VenueFill {
            shares: filled,
            avg_price_c: avg_c,
            cost_micro: cost,
            fee_micro: fees,
            rejected: None,
        }
    }
}

impl ExecutionVenue for SimVenue {
    fn buy_taker(
        &mut self,
        market: &str,
        epoch: u64,
        token: OutcomeToken,
        shares: u64,
        limit_c: f64,
        fee_bps: u64,
    ) -> VenueFill {
        self.taker_exec(market, epoch, token, SIDE_BUY, shares, limit_c, fee_bps)
    }

    fn sell_taker(
        &mut self,
        market: &str,
        epoch: u64,
        token: OutcomeToken,
        shares: u64,
        limit_c: f64,
        fee_bps: u64,
    ) -> VenueFill {
        self.taker_exec(market, epoch, token, SIDE_SELL, shares, limit_c, fee_bps)
    }
}

impl crate::SettlementVenue for SimVenue {
    fn settle_series(&mut self, market: &str, epoch: u64, up_won: bool) -> u128 {
        if !self.resolve_series(market, epoch, up_won) {
            return 0;
        }
        self.redeem(market, epoch)
    }
}

/// Convert cents (0..100) to a price on the tick grid (µ$). `None` when the
/// price is outside the tradable band or not representable.
fn cents_to_tick(price_c: f64, tick_micro: u64) -> Option<u64> {
    if !price_c.is_finite() || price_c <= 0.0 || price_c >= 100.0 {
        return None;
    }
    let micro = (price_c * 10_000.0).round() as u64; // cents → µ$
    if micro == 0 || micro >= MICRO_PER_DOLLAR {
        return None;
    }
    Some(micro / tick_micro * tick_micro) // snap down onto the grid
}

/// Tick-count price → cents.
fn ticks_to_cents(ticks: u64, tick_micro: u64) -> f64 {
    (ticks as f64 * tick_micro as f64) / 10_000.0
}

/// Human label for a pred rejection.
fn reject_label_str(r: &Reject) -> String {
    format!("{r:?}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mirror_bid_ask(venue: &mut SimVenue, series: &str, epoch: u64) {
        // A simple two-level mirrored market: UP 40/41¢ asks, 38/37¢ bids;
        // DOWN is the exact complement (DOWN bid = 100 − UP ask) — the way
        // an arbitraged Polymarket pair actually quotes.
        venue.mirror_market(
            series,
            epoch,
            (
                &[(38.0, 500.0), (37.0, 500.0)],
                &[(40.0, 400.0), (41.0, 600.0)],
            ),
            (
                &[(60.0, 400.0), (59.0, 600.0)],
                &[(62.0, 500.0), (63.0, 500.0)],
            ),
        );
    }

    #[test]
    fn list_mirror_fill_settle_redeem_roundtrip() {
        let mut v = SimVenue::new(PredConfig::default());
        let series = "eth-5m";
        let epoch = 1_700_000_000_u64 / 300 * 300;
        let handle = v.list_series(
            series,
            "eth-updown-5m-test",
            "ETH Up or Down — test window?",
            epoch,
        );
        assert!(handle.market > 0);
        mirror_bid_ask(&mut v, series, epoch);

        // book top reflects the mirror
        let (bid, ask) = v.book_top(series, epoch, OutcomeToken::Up);
        assert!((bid.unwrap() - 38.0).abs() < 1e-9);
        assert!((ask.unwrap() - 40.0).abs() < 1e-9);

        // taker BUY 100 UP at ≤ 42¢ — walks the 40¢ level
        let fill = v.buy_taker(series, epoch, OutcomeToken::Up, 100, 42.0, 1000);
        assert!(fill.filled(), "fill rejected: {:?}", fill.rejected);
        assert_eq!(fill.shares, 100);
        assert!(
            (fill.avg_price_c - 40.0).abs() < 1e-6,
            "avg {}",
            fill.avg_price_c
        );
        assert_eq!(fill.cost_micro, 40_000_000); // 100 sh × $0.40
                                                 // pred fee shape: notional × bps/10⁴ = $40 × 0.1 = $4
        assert_eq!(fill.fee_micro, 4_000_000);

        // trader holds the shares; reservation taken from cash
        assert_eq!(v.trader_shares(series, epoch, OutcomeToken::Up), 100);
        let cash_after_buy = v.trader_balance();

        // early-exit SELL back at the bid (38¢)
        let sell = v.sell_taker(series, epoch, OutcomeToken::Up, 100, 37.5, 1000);
        assert!(sell.filled(), "sell rejected: {:?}", sell.rejected);
        assert_eq!(sell.shares, 100);
        assert!((sell.avg_price_c - 38.0).abs() < 1e-6);

        // money conserved through the whole round trip:
        // buy 100@40¢ + $4 fee, sell 100@38¢ − $3.8 fee → net −$9.80
        assert!(v.invariants_hold().is_ok());
        assert_eq!(
            v.trader_balance(),
            TRADER_START_USDC_MICRO - 9_800_000,
            "round-trip P&L must be the spread + both fees"
        );
        assert_eq!(v.trader_shares(series, epoch, OutcomeToken::Up), 0);
    }

    #[test]
    fn fak_partial_fill_when_book_thin() {
        let mut v = SimVenue::new(PredConfig::default());
        let series = "btc-5m";
        let epoch = 1_700_000_100_u64 / 300 * 300;
        v.list_series(
            series,
            "btc-updown-5m-test",
            "BTC Up or Down — thin?",
            epoch,
        );
        v.mirror_market(
            series,
            epoch,
            (&[(30.0, 200.0)], &[(33.0, 30.0), (34.0, 50.0)]),
            (&[(50.0, 500.0)], &[(70.0, 200.0)]),
        );
        // ask for 100 at ≤ 35¢ — only 80 available on the own book (the
        // DOWN side quotes deep, no complementary cross) → FAK fills 80,
        // kills the remaining 20
        let fill = v.buy_taker(series, epoch, OutcomeToken::Up, 100, 35.0, 1000);
        assert_eq!(fill.shares, 80);
        // 30 @ 33¢ + 50 @ 34¢ → (990 + 1700) / 80 = 33.625¢
        assert!(
            (fill.avg_price_c - 33.625).abs() < 1e-6,
            "avg {}",
            fill.avg_price_c
        );
        assert!(v.invariants_hold().is_ok());
    }

    #[test]
    fn no_cross_at_limit_rejects() {
        let mut v = SimVenue::new(PredConfig::default());
        let series = "sol-5m";
        let epoch = 1_700_000_200_u64 / 300 * 300;
        v.list_series(series, "sol-updown-5m-test", "SOL Up or Down?", epoch);
        v.mirror_market(
            series,
            epoch,
            (&[(50.0, 100.0)], &[(60.0, 100.0)]),
            (&[(40.0, 100.0)], &[(50.0, 100.0)]),
        );
        let fill = v.buy_taker(series, epoch, OutcomeToken::Up, 50, 55.0, 1000);
        assert!(!fill.filled());
        assert!(fill.rejected.is_some());
    }

    #[test]
    fn resolution_and_redemption_pay_the_winner() {
        let mut v = SimVenue::new(PredConfig::default());
        let series = "xrp-5m";
        let epoch = 1_700_000_300_u64 / 300 * 300;
        v.list_series(series, "xrp-updown-5m-test", "XRP Up or Down?", epoch);
        v.mirror_market(
            series,
            epoch,
            (&[(55.0, 100.0)], &[(60.0, 300.0)]),
            (&[(40.0, 300.0)], &[(45.0, 100.0)]),
        );
        let cash_before = v.trader_balance();
        let fill = v.buy_taker(series, epoch, OutcomeToken::Up, 200, 61.0, 1000);
        assert_eq!(fill.shares, 200);

        // UP wins → each YES pays $1
        assert!(v.resolve_series(series, epoch, true));
        let proceeds = v.redeem(series, epoch);
        assert_eq!(proceeds, 200 * MICRO_PER_DOLLAR as u128);
        // net: +$200 − $0.60·200 cost − entry taker fee (no exit — held to
        // resolution, redemption is free)
        let cash_after = v.trader_balance();
        let net = cash_after as i128 - cash_before as i128;
        let fees = fill.fee_micro as i128;
        assert_eq!(
            net,
            200_000_000i128 - (fill.cost_micro as i128) - fees,
            "net {net}"
        );
        assert!(v.invariants_hold().is_ok());
    }

    #[test]
    fn complementary_mint_route_crosses_sibling_book() {
        // A BUY YES at 62¢ when the DOWN book bids 38¢ is complementary
        // (62 + 38 = 100¢ ≥ $1): the engine can route it as a MINT —
        // both buyers pay, the exchange mints the pair. Verify the route
        // actually appears in the journal (this is the Polymarket YES/NO
        // matching behavior the reverse engineering captured).
        let mut v = SimVenue::new(PredConfig::default());
        let series = "doge-5m";
        let epoch = 1_700_000_400_u64 / 300 * 300;
        v.list_series(series, "doge-updown-5m-test", "DOGE Up or Down?", epoch);
        // UP asks are far away (95¢) but the DOWN book bids 38¢ — a BUY YES
        // at 62¢+ mints against the DOWN bid.
        v.mirror_market(
            series,
            epoch,
            (&[(20.0, 100.0)], &[(95.0, 100.0)]),
            (&[(38.0, 250.0)], &[(45.0, 100.0)]),
        );
        let before = v.journal_len();
        let fill = v.buy_taker(series, epoch, OutcomeToken::Up, 100, 62.5, 1000);
        assert!(
            fill.filled(),
            "mint-route fill rejected: {:?}",
            fill.rejected
        );
        assert_eq!(fill.shares, 100);
        // the fill came through the MINT route (or own-book transfer — but
        // the UP ask at 95¢ can't fill a 62.5¢ limit, so it must be a mint)
        let mut saw_mint = false;
        for ev in &v.venue().journal()[before..] {
            if let Event::TradeExecuted(t) = ev {
                if matches!(t.route, poc_pred::Route::Mint) {
                    saw_mint = true;
                }
            }
        }
        assert!(saw_mint, "expected a Mint route fill");
        // the mint minted 100 YES to the taker AND 100 NO to the MM's bid
        assert_eq!(v.trader_shares(series, epoch, OutcomeToken::Up), 100);
        assert!(v.invariants_hold().is_ok());
    }

    #[test]
    fn cents_to_tick_grid() {
        assert_eq!(cents_to_tick(40.0, TICK_0_001), Some(400_000));
        assert_eq!(cents_to_tick(62.34, TICK_0_001), Some(623_000)); // snapped down
        assert_eq!(cents_to_tick(0.0, TICK_0_001), None);
        assert_eq!(cents_to_tick(100.0, TICK_0_001), None);
        assert_eq!(cents_to_tick(f64::NAN, TICK_0_001), None);
    }

    #[test]
    fn below_minimum_rejected() {
        let mut v = SimVenue::new(PredConfig::default());
        let fill = v.buy_taker("nope", 0, OutcomeToken::Up, 3, 50.0, 1000);
        assert!(!fill.filled());
        assert_eq!(fill.rejected.as_deref(), Some("below 5-share minimum"));
    }
}
