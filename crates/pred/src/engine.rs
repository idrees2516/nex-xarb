//! The prediction-market engine: deterministic plan/apply, event-sourced,
//! bit-for-bit replayable — the same discipline as `poc-engine`, with the
//! Polymarket domain model.
//!
//! Every state mutation happens in [`PredState::apply_event`], and live
//! trading performs exactly the same applies as replay; the two can never
//! diverge. Planning ([`PredState::process`]) reads state, chooses, and
//! emits events; it never mutates anything the planner itself observes
//! mid-command, so a whole command is one atomic, deterministic step.
//!
//! The matching core is this repo's channel book ([`poc_orderbook`]):
//! one book per outcome token, price-time priority, the pure
//! match/apply split. On top of it sits the Polymarket rule that makes a
//! prediction market what it is — **complementary matching across the
//! sibling book** (see [`crate::matching`]): a BUY YES can fill against a
//! resting SELL YES (token transfer), or against a resting BUY NO whose
//! price completes the dollar (the exchange splits `$1` of collateral and
//! both buyers take their token); SELLs symmetrically merge complete sets
//! back into collateral.

use std::collections::BTreeMap;

use poc_core::{OrderId, Side, TimestampMs};
use poc_orderbook::LimitOrderBook;

pub use crate::market::{
    MarketId, MarketStatus, PredEvent, PredEventId, PredMarket, TokenId, TokenIndex,
    MICRO_PER_DOLLAR,
};
pub use crate::order::{PredTif, SignatureType, SignedOrder};

use crate::account::{AccountId, PredAccount};
use crate::signing::Address;

/// Engine configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PredConfig {
    /// Cap on `feeRateBps` (taker fee) an order may carry. Polymarket
    /// trades at zero today; the cap keeps the field honest.
    pub max_fee_rate_bps: u64,
    /// Self-trade prevention on the own-book route.
    pub stp: poc_core::SelfTradePrevention,
}

impl Default for PredConfig {
    fn default() -> Self {
        Self {
            max_fee_rate_bps: 1_000,
            stp: poc_core::SelfTradePrevention::CancelNewest,
        }
    }
}

/// Why a command was rejected, pre-trade or pre-apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reject {
    /// Token does not map to a market.
    UnknownToken,
    /// Market is not Live (prelive / closed / resolved).
    NotLive,
    /// Signature failed verification.
    BadSignature,
    /// Signer not registered, or not authorized for this maker.
    UnauthorizedSigner,
    /// The CLOB matches any taker; a targeted taker is not supported.
    TakerNotAllowed,
    /// `salt` already consumed by this maker.
    DuplicateSalt,
    /// Account does not exist (deposit-gated).
    UnknownAccount,
    /// Malformed amounts / decode failure.
    InvalidOrder(String),
    /// Price not on the market's tick grid.
    PriceOffTick,
    /// Price not strictly inside (0, 1) — i.e. outside [1 tick, $1 - 1 tick].
    PriceOutOfBounds,
    /// Size below `min_order_size`.
    BelowMinSize,
    /// `feeRateBps` above the configured cap.
    FeeTooHigh,
    /// `expiration` in the past.
    Expired,
    /// Free USDC short of the worst-case buy cost.
    InsufficientUSDC,
    /// Free token balance short of the sell size.
    InsufficientTokens,
    /// FOK order not fillable against the current books.
    FokUnfillable,
    /// Unknown market id.
    UnknownMarket,
    /// Unknown event id.
    UnknownEvent,
    /// Order id not live (or not owned).
    UnknownOrder,
    /// Payout outside 0..=1000 milli.
    BadPayout,
    /// Market not resolved yet (redeem) — or resolved (split/merge).
    NotResolved,
    /// Market already resolved.
    AlreadyResolved,
    /// Nothing to redeem (zero balances).
    NothingToRedeem,
    /// Outcome index outside the event's outcomes.
    UnknownOutcome,
    /// Free balance short for a CTF operation.
    InsufficientShares(String),
    /// Withdrawal exceeds free cash.
    WithdrawalExceedsBalance,
    /// Any other invalid state transition.
    InvalidState(String),
}

/// Why an order left the book.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    /// Fully filled.
    Filled,
    /// Canceled by the owner, STP, or an admin sweep.
    Canceled,
    /// IOC (FAK) remainder canceled after the sweep.
    IocRemainder,
    /// GTD expiration swept.
    Expired,
    /// Order pulled by the resolution sweep.
    ResolvedSweep,
}

/// Which CTF route a trade took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// BUY met SELL on the same book: tokens and dollars changed hands.
    Transfer,
    /// BUY met BUY on sibling books at complementary prices: the exchange
    /// split `$1` of collateral into a complete set and each buyer took
    /// their token (Polymarket's price-discovery route).
    Mint,
    /// SELL met SELL on sibling books: a complete set was merged back into
    /// `$1` and each seller took their proceeds.
    Merge,
}

/// One executed trade, journaled with everything replay needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trade {
    /// Taker order id.
    pub taker_order_id: OrderId,
    /// Taker account (the maker address).
    pub taker_subaccount: AccountId,
    /// Taker side (`Bid` = BUY).
    pub taker_side: Side,
    /// The book the taker's order targets.
    pub taker_token: TokenId,
    /// Maker order id.
    pub maker_order_id: OrderId,
    /// Maker account.
    pub maker_subaccount: AccountId,
    /// The book the maker rests on (sibling for mint/merge).
    pub maker_token: TokenId,
    /// CTF route.
    pub route: Route,
    /// Per-share price the taker pays/receives, on the taker's token.
    pub taker_price_ticks: u64,
    /// Per-share price on the maker's own book (its limit).
    pub maker_price_ticks: u64,
    /// Shares traded.
    pub qty_shares: u64,
    /// Tick value in µ$ (both books of a market share it).
    pub tick_micro: u64,
    /// Taker fee, µ$.
    pub taker_fee_micro: u128,
    /// Maker fee, µ$.
    pub maker_fee_micro: u128,
}

impl Trade {
    /// µ$ value of one tick step on this market.
    #[must_use]
    pub fn price_micro(ticks: u64, tick_micro: u64) -> u128 {
        u128::from(ticks) * u128::from(tick_micro)
    }
}

/// Engine events — the journal. Every field needed to reproduce the
/// mutation lives inside the event; replay applies them and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A market was created (its two tokens and books with it).
    MarketCreated {
        /// New market id.
        market: MarketId,
        /// Owning event, if any.
        event: Option<PredEventId>,
        /// Slug.
        slug: String,
        /// Question.
        question: String,
        /// Neg-risk membership.
        neg_risk: bool,
        /// Tick size, µ$.
        tick_micro: u64,
        /// Min order size, shares.
        min_size_shares: u64,
        /// YES token id.
        yes_token: TokenId,
        /// NO token id.
        no_token: TokenId,
    },
    /// A neg-risk event was created (before its `MarketCreated`s).
    EventCreated {
        /// Event id.
        event: PredEventId,
        /// Slug.
        slug: String,
        /// Question.
        question: String,
        /// Outcome labels.
        outcomes: Vec<String>,
        /// The market ids, one per outcome.
        markets: Vec<MarketId>,
    },
    /// A signer identity was registered with the venue.
    SignerRegistered {
        /// Signer address.
        address: Address,
        /// Public verification token.
        verification: u64,
    },
    /// A signer was authorized for a maker (proxy / Safe).
    Authorized {
        /// Maker address.
        maker: Address,
        /// Signer address.
        signer: Address,
        /// The signature type bound.
        signature_type: SignatureType,
    },
    /// Market went Live.
    MarketOpened {
        /// Market id.
        market: MarketId,
    },
    /// Market closed (matching off).
    MarketClosed {
        /// Market id.
        market: MarketId,
    },
    /// Market resolved; payout recorded per YES share.
    MarketResolved {
        /// Market id.
        market: MarketId,
        /// Payout per YES share, milli-`$` (0..=1000).
        yes_payout_milli: u16,
    },
    /// A neg-risk event resolved to `winner`; each member market resolves
    /// with YES payout = (winner == i) ? 1000 : 0.
    EventResolved {
        /// Event id.
        event: PredEventId,
        /// Winning outcome index.
        winner: usize,
    },
    /// USDC credited (deposits create accounts).
    Deposited {
        /// Account.
        account: AccountId,
        /// Amount, µ$.
        amount_micro: u128,
    },
    /// Bookkeeping: the venue clock at the end of one command. Journaled
    /// per command so replay (and shadow snapshots) restore the clock
    /// exactly — order id stamps depend on it.
    ClockAdvanced {
        /// The clock value, epoch-ms.
        to: TimestampMs,
    },
    /// USDC debited.
    Withdrawn {
        /// Account.
        account: AccountId,
        /// Amount, µ$.
        amount_micro: u128,
    },
    /// An order's `salt` was consumed (accepted for processing).
    SaltConsumed {
        /// Maker.
        account: AccountId,
        /// The salt.
        salt: u64,
    },
    /// An order rests on a book, with its reservations taken.
    OrderResting {
        /// The resting order (post-partial-fill state).
        order: poc_core::Order,
        /// Book it rests on.
        token: TokenId,
        /// Side (mirrors `order.side`; for feed encode).
        resting_side: Side,
        /// Resting price, ticks.
        price_ticks: u64,
        /// Tick value, µ$.
        tick_micro: u64,
    },
    /// An order left the book.
    OrderClosed {
        /// Final order state (carries `filled_lots`).
        order: poc_core::Order,
        /// Book it was on.
        token: TokenId,
        /// Why it left.
        reason: CloseReason,
        /// Whether it was resting (takers close without ever resting).
        was_resting: bool,
    },
    /// An order was rejected pre-trade (nothing mutated but the id).
    OrderRejected {
        /// The rejected order (id assigned, unfilled).
        order: poc_core::Order,
        /// Token targeted.
        token: TokenId,
        /// Why.
        reason: Reject,
    },
    /// A trade executed (any route).
    TradeExecuted(Trade),
    /// Split: `$1 × shares` → `shares` YES + `shares` NO of one market.
    SplitExecuted {
        /// Account.
        account: AccountId,
        /// Market.
        market: MarketId,
        /// Shares per side.
        shares: u64,
        /// Collateral in, µ$.
        cost_micro: u128,
    },
    /// Merge: `shares` YES + `shares` NO → `$1 × shares`.
    MergeExecuted {
        /// Account.
        account: AccountId,
        /// Market.
        market: MarketId,
        /// Shares per side.
        shares: u64,
        /// Collateral out, µ$.
        proceeds_micro: u128,
    },
    /// Event split (neg-risk): `$1 × shares` → `shares` YES of *every* market.
    EventSplitExecuted {
        /// Account.
        account: AccountId,
        /// Event.
        event: PredEventId,
        /// Shares per outcome.
        shares: u64,
        /// Collateral in, µ$.
        cost_micro: u128,
    },
    /// Event merge (neg-risk): `shares` YES of every market → `$1 × shares`.
    EventMergeExecuted {
        /// Account.
        account: AccountId,
        /// Event.
        event: PredEventId,
        /// Shares per outcome.
        shares: u64,
        /// Collateral out, µ$.
        proceeds_micro: u128,
    },
    /// Neg-risk conversion: NO of one outcome → YES of every other.
    NoConverted {
        /// Account.
        account: AccountId,
        /// Event.
        event: PredEventId,
        /// The outcome whose NO was burned.
        outcome: usize,
        /// Shares converted.
        shares: u64,
    },
    /// Neg-risk conversion: YES of every other outcome → NO of one.
    YesesConverted {
        /// Account.
        account: AccountId,
        /// Event.
        event: PredEventId,
        /// The outcome whose NO was minted.
        outcome: usize,
        /// Shares converted.
        shares: u64,
    },
    /// Post-resolution redemption: tokens burned, payout credited.
    RedeemExecuted {
        /// Account.
        account: AccountId,
        /// Market.
        market: MarketId,
        /// Payout, µ$.
        proceeds_micro: u128,
        /// YES shares burned.
        burned_yes: u64,
        /// NO shares burned.
        burned_no: u64,
    },
}

/// Client and admin commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Create a standalone binary market.
    CreateMarket {
        /// Slug (token symbols derive from it).
        slug: String,
        /// Question.
        question: String,
        /// Tick size, µ$.
        tick_micro: u64,
        /// Min order size, shares.
        min_size_shares: u64,
    },
    /// Create a neg-risk event with one market per outcome.
    CreateNegRiskEvent {
        /// Slug.
        slug: String,
        /// Question.
        question: String,
        /// Outcome labels.
        outcomes: Vec<String>,
        /// Tick size, µ$.
        tick_micro: u64,
        /// Min order size, shares.
        min_size_shares: u64,
    },
    /// Accepting orders.
    OpenMarket {
        /// Market id.
        market: MarketId,
    },
    /// Matching off.
    CloseMarket {
        /// Market id.
        market: MarketId,
    },
    /// Resolve a market (payout per YES share, milli-`$`).
    ResolveMarket {
        /// Market id.
        market: MarketId,
        /// 0..=1000.
        yes_payout_milli: u16,
    },
    /// Resolve a neg-risk event to a winning outcome.
    ResolveEvent {
        /// Event id.
        event: PredEventId,
        /// Winning outcome index.
        winner: usize,
    },
    /// Credit an account (creates it).
    Deposit {
        /// Account (maker address).
        account: AccountId,
        /// Amount, µ$.
        usdc_micro: u128,
    },
    /// Debit an account (free cash only).
    Withdraw {
        /// Account.
        account: AccountId,
        /// Amount, µ$.
        usdc_micro: u128,
    },
    /// Register a signer identity (address + public verification token).
    RegisterSigner {
        /// Signer address.
        address: Address,
        /// Verification token (from `signing::identity`).
        verification: u64,
    },
    /// Authorize a signer for a maker (proxy / Safe types).
    Authorize {
        /// Maker address.
        maker: Address,
        /// Signer address.
        signer: Address,
        /// Which wallet type binds them.
        signature_type: SignatureType,
    },
    /// Place a signed order.
    Place {
        /// The signed order.
        order: SignedOrder,
        /// Time in force.
        tif: PredTif,
    },
    /// Cancel one order.
    Cancel {
        /// Owner.
        account: AccountId,
        /// Order id.
        order_id: OrderId,
    },
    /// Cancel a batch atomically.
    CancelBatch {
        /// Owner.
        account: AccountId,
        /// Order ids.
        order_ids: Vec<OrderId>,
    },
    /// Cancel every order of the account on one market (both books).
    CancelMarketOrders {
        /// Owner.
        account: AccountId,
        /// Market id.
        market: MarketId,
    },
    /// Cancel every order of the account, atomically.
    CancelAll {
        /// Owner.
        account: AccountId,
    },
    /// Split collateral into a complete set of one market.
    Split {
        /// Owner.
        account: AccountId,
        /// Market.
        market: MarketId,
        /// Shares per side.
        shares: u64,
    },
    /// Merge a complete set of one market back into collateral.
    Merge {
        /// Owner.
        account: AccountId,
        /// Market.
        market: MarketId,
        /// Shares per side.
        shares: u64,
    },
    /// Event split (neg-risk): collateral into YES of every outcome.
    EventSplit {
        /// Owner.
        account: AccountId,
        /// Event.
        event: PredEventId,
        /// Shares per outcome.
        shares: u64,
    },
    /// Event merge (neg-risk): YES of every outcome back into collateral.
    EventMerge {
        /// Owner.
        account: AccountId,
        /// Event.
        event: PredEventId,
        /// Shares per outcome.
        shares: u64,
    },
    /// Convert NO of one outcome into YES of every other outcome.
    ConvertNoToYeses {
        /// Owner.
        account: AccountId,
        /// Event.
        event: PredEventId,
        /// Outcome index whose NO is burned.
        outcome: usize,
        /// Shares.
        shares: u64,
    },
    /// Convert YES of every other outcome into NO of one outcome.
    ConvertYesesToNo {
        /// Owner.
        account: AccountId,
        /// Event.
        event: PredEventId,
        /// Outcome index whose NO is minted.
        outcome: usize,
        /// Shares.
        shares: u64,
    },
    /// Redeem resolved balances for collateral.
    Redeem {
        /// Owner.
        account: AccountId,
        /// Market.
        market: MarketId,
    },
    /// Advance the clock and run the expiry sweep.
    Tick {
        /// New clock, epoch-ms.
        now: TimestampMs,
    },
}

/// The engine state.
pub struct PredState {
    /// Configuration.
    pub config: PredConfig,
    /// Markets by id.
    pub markets: BTreeMap<MarketId, PredMarket>,
    /// Events by id.
    pub events: BTreeMap<PredEventId, PredEvent>,
    /// Books by token.
    pub books: BTreeMap<TokenId, LimitOrderBook>,
    /// Accounts by id.
    pub accounts: BTreeMap<AccountId, PredAccount>,
    /// Token → market index.
    pub tokens: TokenIndex,
    /// Registered signers: address → verification token.
    pub signers: BTreeMap<Address, u64>,
    /// Proxy/Safe authorizations: (maker, signer) → type.
    pub auth: BTreeMap<(Address, Address), SignatureType>,
    /// CTF collateral pool, µ$ (backs every complete set in existence).
    pub vault_micro: u128,
    /// Tokens in existence, per token.
    pub supply: BTreeMap<TokenId, u64>,
    /// Fees collected by the venue, µ$.
    pub fees_collected_micro: u128,
    /// Lifetime deposits minus withdrawals, µ$ (conservation identity).
    pub net_deposited_micro: u128,
    /// Next order id.
    pub next_order_id: OrderId,
    /// Next market id.
    pub next_market: MarketId,
    /// Next event id.
    pub next_event: PredEventId,
    /// Next token id.
    pub next_token: TokenId,
    /// Clock, epoch-ms.
    pub clock_ms: TimestampMs,
    /// The journal.
    pub journal: Vec<Event>,
}

impl PredState {
    /// A fresh engine.
    #[must_use]
    pub fn new(config: PredConfig) -> Self {
        Self {
            config,
            markets: BTreeMap::new(),
            events: BTreeMap::new(),
            books: BTreeMap::new(),
            accounts: BTreeMap::new(),
            tokens: TokenIndex::new(),
            signers: BTreeMap::new(),
            auth: BTreeMap::new(),
            vault_micro: 0,
            supply: BTreeMap::new(),
            fees_collected_micro: 0,
            net_deposited_micro: 0,
            next_order_id: 1,
            next_market: 1,
            next_event: 1,
            next_token: 1,
            clock_ms: 1_000,
            journal: Vec::new(),
        }
    }

    /// Replay a journal into a bit-for-bit identical state.
    #[must_use]
    pub fn replay(config: PredConfig, journal: &[Event]) -> Self {
        let mut state = Self::new(config);
        for event in journal {
            state.apply_event(event);
        }
        // Reconstruct the non-journalled id allocators from the ids the
        // events carry (the clock is restored by `ClockAdvanced` applies).
        let mut next_order = 1_u64;
        let mut next_market = 1_u32;
        let mut next_event = 1_u32;
        let mut next_token = 1_u32;
        for event in journal {
            match event {
                Event::OrderResting { order, .. }
                | Event::OrderClosed { order, .. }
                | Event::OrderRejected { order, .. } => {
                    next_order = next_order.max(order.id.saturating_add(1));
                }
                Event::MarketCreated {
                    market,
                    yes_token,
                    no_token,
                    ..
                } => {
                    next_market = next_market.max(market.saturating_add(1));
                    next_token = next_token
                        .max(yes_token.saturating_add(1))
                        .max(no_token.saturating_add(1));
                }
                Event::EventCreated { event, .. } => {
                    next_event = next_event.max(event.saturating_add(1));
                }
                _ => {}
            }
        }
        state.next_order_id = next_order;
        state.next_market = next_market;
        state.next_event = next_event;
        state.next_token = next_token;
        state.journal = journal.to_vec();
        state
    }

    /// The full event journal.
    #[must_use]
    pub fn journal(&self) -> &[Event] {
        &self.journal
    }

    /// Process one command: plan (pure) then apply, appending to the
    /// journal. Returns the events of this command.
    ///
    /// The logical clock advances by 1 ms per command (`Tick` sets it
    /// absolutely), and the final value is journaled as a trailing
    /// [`Event::ClockAdvanced`] — so a replay (or a shadow snapshot taken
    /// at any point) restores the clock exactly.
    pub fn process(&mut self, cmd: Command) -> Vec<Event> {
        self.clock_ms = self.clock_ms.saturating_add(1);
        let mut out = Vec::new();
        self.plan(cmd, &mut out);
        for event in &out {
            self.apply_event(event);
        }
        let to = self.clock_ms;
        out.push(Event::ClockAdvanced { to });
        self.journal.append(&mut out.clone());
        out
    }

    fn plan(&mut self, cmd: Command, out: &mut Vec<Event>) {
        match cmd {
            Command::CreateMarket {
                slug,
                question,
                tick_micro,
                min_size_shares,
            } => self.plan_create_market(slug, question, tick_micro, min_size_shares, out),
            Command::CreateNegRiskEvent {
                slug,
                question,
                outcomes,
                tick_micro,
                min_size_shares,
            } => self.plan_create_event(slug, question, outcomes, tick_micro, min_size_shares, out),
            Command::OpenMarket { market } => {
                if let Some(m) = self.markets.get_mut(&market) {
                    if m.status == MarketStatus::Prelive {
                        m.status = MarketStatus::Live;
                        out.push(Event::MarketOpened { market });
                    }
                }
            }
            Command::CloseMarket { market } => self.plan_close(market, None, out),
            Command::ResolveMarket {
                market,
                yes_payout_milli,
            } => {
                if yes_payout_milli > 1000 {
                    return;
                }
                self.plan_close(market, Some(yes_payout_milli), out);
            }
            Command::ResolveEvent { event, winner } => self.plan_resolve_event(event, winner, out),
            Command::Deposit {
                account,
                usdc_micro,
            } => {
                out.push(Event::Deposited {
                    account,
                    amount_micro: usdc_micro,
                });
            }
            Command::Withdraw {
                account,
                usdc_micro,
            } => {
                let Some(a) = self.accounts.get(&account) else {
                    return;
                };
                if a.available_usdc_micro() >= usdc_micro {
                    out.push(Event::Withdrawn {
                        account,
                        amount_micro: usdc_micro,
                    });
                }
            }
            Command::RegisterSigner {
                address,
                verification,
            } => {
                out.push(Event::SignerRegistered {
                    address,
                    verification,
                });
            }
            Command::Authorize {
                maker,
                signer,
                signature_type,
            } => {
                if matches!(
                    signature_type,
                    SignatureType::PolyProxy | SignatureType::PolyGnosisSafe
                ) {
                    out.push(Event::Authorized {
                        maker,
                        signer,
                        signature_type,
                    });
                }
            }
            Command::Place { order, tif } => self.plan_place(order, tif, out),
            Command::Cancel { account, order_id } => self.plan_cancel(account, order_id, out),
            Command::CancelBatch { account, order_ids } => {
                for id in order_ids {
                    self.plan_cancel(account, id, out);
                }
            }
            Command::CancelMarketOrders { account, market } => {
                self.plan_cancel_market(account, market, out);
            }
            Command::CancelAll { account } => self.plan_cancel_all(account, out),
            Command::Split {
                account,
                market,
                shares,
            } => self.plan_split(account, market, shares, out),
            Command::Merge {
                account,
                market,
                shares,
            } => self.plan_merge(account, market, shares, out),
            Command::EventSplit {
                account,
                event,
                shares,
            } => self.plan_event_split(account, event, shares, out),
            Command::EventMerge {
                account,
                event,
                shares,
            } => self.plan_event_merge(account, event, shares, out),
            Command::ConvertNoToYeses {
                account,
                event,
                outcome,
                shares,
            } => self.plan_convert_no(account, event, outcome, shares, out),
            Command::ConvertYesesToNo {
                account,
                event,
                outcome,
                shares,
            } => self.plan_convert_yeses(account, event, outcome, shares, out),
            Command::Redeem { account, market } => self.plan_redeem(account, market, out),
            Command::Tick { now } => self.plan_tick(now, out),
        }
    }

    // ------------------------------------------------------------------
    // Admin planning
    // ------------------------------------------------------------------

    fn plan_create_market(
        &mut self,
        slug: String,
        question: String,
        tick_micro: u64,
        min_size_shares: u64,
        out: &mut Vec<Event>,
    ) {
        if tick_micro == 0 || MICRO_PER_DOLLAR % tick_micro != 0 || min_size_shares == 0 {
            return;
        }
        let market = self.next_market;
        self.next_market += 1;
        let yes = self.next_token;
        self.next_token += 1;
        let no = self.next_token;
        self.next_token += 1;
        out.push(Event::MarketCreated {
            market,
            event: None,
            slug,
            question,
            neg_risk: false,
            tick_micro,
            min_size_shares,
            yes_token: yes,
            no_token: no,
        });
    }

    fn plan_create_event(
        &mut self,
        slug: String,
        question: String,
        outcomes: Vec<String>,
        tick_micro: u64,
        min_size_shares: u64,
        out: &mut Vec<Event>,
    ) {
        if outcomes.len() < 2
            || tick_micro == 0
            || MICRO_PER_DOLLAR % tick_micro != 0
            || min_size_shares == 0
        {
            return;
        }
        let event = self.next_event;
        self.next_event += 1;
        let mut markets = Vec::with_capacity(outcomes.len());
        for outcome in &outcomes {
            let market = self.next_market;
            self.next_market += 1;
            let yes = self.next_token;
            self.next_token += 1;
            let no = self.next_token;
            self.next_token += 1;
            markets.push(market);
            out.push(Event::MarketCreated {
                market,
                event: Some(event),
                slug: format!("{slug}-{outcome}"),
                question: question.clone(),
                neg_risk: true,
                tick_micro,
                min_size_shares,
                yes_token: yes,
                no_token: no,
            });
        }
        out.push(Event::EventCreated {
            event,
            slug,
            question,
            outcomes,
            markets,
        });
    }

    /// Close (and optionally resolve) a market: sweep every resting order
    /// on both books, then transition the status.
    fn plan_close(&mut self, market: MarketId, payout: Option<u16>, out: &mut Vec<Event>) {
        let Some(m) = self.markets.get(&market) else {
            return;
        };
        if m.status.is_resolved() {
            return;
        }
        if m.status != MarketStatus::Live && m.status != MarketStatus::Closed {
            return;
        }
        // Sweep every resting order of every account on this market's
        // books, deterministic order (account id, then order id).
        let tokens = m.tokens();
        let account_ids: Vec<AccountId> = self.accounts.keys().copied().collect();
        for account in account_ids {
            let Some(a) = self.accounts.get(&account) else {
                continue;
            };
            let ids: Vec<OrderId> = a
                .open_orders
                .keys()
                .copied()
                .filter(|id| a.open_orders.get(id).is_some_and(|t| tokens.contains(t)))
                .collect();
            for id in ids {
                let Some(&token) = a.open_orders.get(&id) else {
                    continue;
                };
                let Some(book) = self.books.get(&token) else {
                    continue;
                };
                if let Some(resting) = book.get(id) {
                    let order = resting.order.clone();
                    out.push(Event::OrderClosed {
                        order,
                        token,
                        reason: CloseReason::ResolvedSweep,
                        was_resting: true,
                    });
                }
            }
        }
        match payout {
            Some(p) => out.push(Event::MarketResolved {
                market,
                yes_payout_milli: p,
            }),
            None => out.push(Event::MarketClosed { market }),
        }
    }

    fn plan_resolve_event(&mut self, event: PredEventId, winner: usize, out: &mut Vec<Event>) {
        let Some(e) = self.events.get(&event) else {
            return;
        };
        let winner_ok = e.neg_risk && winner < e.outcomes.len() && !e.markets.is_empty();
        if !winner_ok {
            return;
        }
        let member_markets = e.markets.clone();
        // Every member market must be unresolved.
        for &mid in &member_markets {
            if let Some(m) = self.markets.get(&mid) {
                if m.status.is_resolved() {
                    return;
                }
            }
        }
        out.push(Event::EventResolved { event, winner });
        for (i, mid) in member_markets.iter().enumerate() {
            self.plan_close(*mid, Some(if i == winner { 1000 } else { 0 }), out);
        }
    }

    // ------------------------------------------------------------------
    // CTF position operations
    // ------------------------------------------------------------------

    fn plan_split(
        &mut self,
        account: AccountId,
        market: MarketId,
        shares: u64,
        out: &mut Vec<Event>,
    ) {
        let Some(m) = self.markets.get(&market) else {
            return;
        };
        if m.status.is_resolved() || shares == 0 {
            return;
        }
        let Some(a) = self.accounts.get(&account) else {
            return;
        };
        let cost = u128::from(shares) * u128::from(MICRO_PER_DOLLAR);
        if a.available_usdc_micro() < cost {
            return;
        }
        out.push(Event::SplitExecuted {
            account,
            market,
            shares,
            cost_micro: cost,
        });
    }

    fn plan_merge(
        &mut self,
        account: AccountId,
        market: MarketId,
        shares: u64,
        out: &mut Vec<Event>,
    ) {
        let Some(m) = self.markets.get(&market) else {
            return;
        };
        if m.status.is_resolved() || shares == 0 {
            return;
        }
        let Some(a) = self.accounts.get(&account) else {
            return;
        };
        if a.available_shares(m.yes_token) < shares || a.available_shares(m.no_token) < shares {
            return;
        }
        let proceeds = u128::from(shares) * u128::from(MICRO_PER_DOLLAR);
        out.push(Event::MergeExecuted {
            account,
            market,
            shares,
            proceeds_micro: proceeds,
        });
    }

    fn plan_event_split(
        &mut self,
        account: AccountId,
        event: PredEventId,
        shares: u64,
        out: &mut Vec<Event>,
    ) {
        let Some(e) = self.events.get(&event) else {
            return;
        };
        if !e.neg_risk || shares == 0 || e.markets.is_empty() {
            return;
        }
        for &mid in &e.markets {
            if let Some(m) = self.markets.get(&mid) {
                if m.status.is_resolved() {
                    return;
                }
            }
        }
        let Some(a) = self.accounts.get(&account) else {
            return;
        };
        let cost = u128::from(shares) * u128::from(MICRO_PER_DOLLAR);
        if a.available_usdc_micro() < cost {
            return;
        }
        out.push(Event::EventSplitExecuted {
            account,
            event,
            shares,
            cost_micro: cost,
        });
    }

    fn plan_event_merge(
        &mut self,
        account: AccountId,
        event: PredEventId,
        shares: u64,
        out: &mut Vec<Event>,
    ) {
        let Some(e) = self.events.get(&event) else {
            return;
        };
        if !e.neg_risk || shares == 0 || e.markets.is_empty() {
            return;
        }
        for &mid in &e.markets {
            if let Some(m) = self.markets.get(&mid) {
                if m.status.is_resolved() {
                    return;
                }
            }
        }
        let Some(a) = self.accounts.get(&account) else {
            return;
        };
        for &mid in &e.markets {
            if let Some(m) = self.markets.get(&mid) {
                if a.available_shares(m.yes_token) < shares {
                    return;
                }
            }
        }
        let proceeds = u128::from(shares) * u128::from(MICRO_PER_DOLLAR);
        out.push(Event::EventMergeExecuted {
            account,
            event,
            shares,
            proceeds_micro: proceeds,
        });
    }

    fn plan_convert_no(
        &mut self,
        account: AccountId,
        event: PredEventId,
        outcome: usize,
        shares: u64,
        out: &mut Vec<Event>,
    ) {
        let Some(e) = self.events.get(&event) else {
            return;
        };
        if !e.neg_risk || shares == 0 || outcome >= e.outcomes.len() {
            return;
        }
        for &mid in &e.markets {
            if let Some(m) = self.markets.get(&mid) {
                if m.status.is_resolved() {
                    return;
                }
            }
        }
        let Some(a) = self.accounts.get(&account) else {
            return;
        };
        let no_token = match self.markets.get(&e.markets[outcome]) {
            Some(m) if outcome < e.markets.len() => m.no_token,
            _ => return,
        };
        if a.available_shares(no_token) < shares {
            return;
        }
        out.push(Event::NoConverted {
            account,
            event,
            outcome,
            shares,
        });
    }

    fn plan_convert_yeses(
        &mut self,
        account: AccountId,
        event: PredEventId,
        outcome: usize,
        shares: u64,
        out: &mut Vec<Event>,
    ) {
        let Some(e) = self.events.get(&event) else {
            return;
        };
        if !e.neg_risk || shares == 0 || outcome >= e.outcomes.len() {
            return;
        }
        for &mid in &e.markets {
            if let Some(m) = self.markets.get(&mid) {
                if m.status.is_resolved() {
                    return;
                }
            }
        }
        let Some(a) = self.accounts.get(&account) else {
            return;
        };
        for (i, &mid) in e.markets.iter().enumerate() {
            if i == outcome {
                continue;
            }
            if let Some(m) = self.markets.get(&mid) {
                if a.available_shares(m.yes_token) < shares {
                    return;
                }
            }
        }
        out.push(Event::YesesConverted {
            account,
            event,
            outcome,
            shares,
        });
    }

    fn plan_redeem(&mut self, account: AccountId, market: MarketId, out: &mut Vec<Event>) {
        let Some(m) = self.markets.get(&market) else {
            return;
        };
        let Some(per_yes) = m.payout_micro_per_share(m.yes_token) else {
            return; // not resolved
        };
        let per_no = m
            .payout_micro_per_share(m.no_token)
            .unwrap_or(1_000_000 - per_yes);
        let Some(a) = self.accounts.get(&account) else {
            return;
        };
        let burned_yes = a.shares(m.yes_token);
        let burned_no = a.shares(m.no_token);
        if burned_yes == 0 && burned_no == 0 {
            return;
        }
        let proceeds = u128::from(burned_yes) * u128::from(per_yes)
            + u128::from(burned_no) * u128::from(per_no);
        out.push(Event::RedeemExecuted {
            account,
            market,
            proceeds_micro: proceeds,
            burned_yes,
            burned_no,
        });
    }

    fn plan_tick(&mut self, now: TimestampMs, out: &mut Vec<Event>) {
        // The tick sets the venue clock absolutely.
        self.clock_ms = now;
        // Deterministic sweep: accounts in id order, orders in id order.
        let account_ids: Vec<AccountId> = self.accounts.keys().copied().collect();
        for account in account_ids {
            let Some(a) = self.accounts.get(&account) else {
                continue;
            };
            let ids: Vec<OrderId> = a.open_orders.keys().copied().collect();
            for id in ids {
                let Some(&token) = a.open_orders.get(&id) else {
                    continue;
                };
                let Some(book) = self.books.get(&token) else {
                    continue;
                };
                if let Some(resting) = book.get(id) {
                    if let poc_core::TimeInForce::Gtd(expiry) = resting.order.tif {
                        if now >= expiry {
                            let order = resting.order.clone();
                            out.push(Event::OrderClosed {
                                order,
                                token,
                                reason: CloseReason::Expired,
                                was_resting: true,
                            });
                        }
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Applies
    // ------------------------------------------------------------------

    /// Apply one event. This is the *only* mutation path; replay runs it
    /// and nothing else.
    pub fn apply_event(&mut self, event: &Event) {
        match event {
            Event::MarketCreated {
                market,
                event: ev,
                slug,
                question,
                neg_risk,
                tick_micro,
                min_size_shares,
                yes_token,
                no_token,
            } => {
                let m = PredMarket::new(
                    *market,
                    *ev,
                    slug,
                    question,
                    *neg_risk,
                    *tick_micro,
                    *min_size_shares,
                    *yes_token,
                    *no_token,
                );
                self.tokens.register(&m);
                self.books.insert(
                    m.yes_token,
                    LimitOrderBook::new(m.token_symbol(m.yes_token)),
                );
                self.books
                    .insert(m.no_token, LimitOrderBook::new(m.token_symbol(m.no_token)));
                self.markets.insert(*market, m);
            }
            Event::EventCreated {
                event,
                slug,
                question,
                outcomes,
                markets,
            } => {
                self.events.insert(
                    *event,
                    PredEvent {
                        id: *event,
                        slug: slug.clone(),
                        question: question.clone(),
                        neg_risk: true,
                        outcomes: outcomes.clone(),
                        markets: markets.clone(),
                    },
                );
            }
            Event::SignerRegistered {
                address,
                verification,
            } => {
                self.signers.insert(*address, *verification);
            }
            Event::Authorized {
                maker,
                signer,
                signature_type,
            } => {
                self.auth.insert((*maker, *signer), *signature_type);
            }
            Event::MarketOpened { market } => {
                if let Some(m) = self.markets.get_mut(market) {
                    if m.status == MarketStatus::Prelive {
                        m.status = MarketStatus::Live;
                    }
                }
            }
            Event::MarketClosed { market } => {
                if let Some(m) = self.markets.get_mut(market) {
                    if m.status == MarketStatus::Live {
                        m.status = MarketStatus::Closed;
                    }
                }
            }
            Event::MarketResolved {
                market,
                yes_payout_milli,
            } => {
                if let Some(m) = self.markets.get_mut(market) {
                    if !m.status.is_resolved() {
                        m.status = MarketStatus::Resolved {
                            yes_payout_milli: *yes_payout_milli,
                        };
                    }
                }
            }
            Event::EventResolved { event, winner } => {
                let markets: Vec<MarketId> = self
                    .events
                    .get(event)
                    .map_or(Vec::new(), |e| e.markets.clone());
                for (i, mid) in markets.iter().enumerate() {
                    if let Some(m) = self.markets.get_mut(mid) {
                        if !m.status.is_resolved() {
                            m.status = MarketStatus::Resolved {
                                yes_payout_milli: if i == *winner { 1000 } else { 0 },
                            };
                        }
                    }
                }
            }
            Event::Deposited {
                account,
                amount_micro,
            } => {
                let a = self
                    .accounts
                    .entry(*account)
                    .or_insert_with(|| PredAccount::new(*account, 0));
                a.credit_usdc(*amount_micro);
                self.net_deposited_micro = self.net_deposited_micro.saturating_add(*amount_micro);
            }
            Event::Withdrawn {
                account,
                amount_micro,
            } => {
                if let Some(a) = self.accounts.get_mut(account) {
                    a.debit_usdc(*amount_micro);
                    self.net_deposited_micro =
                        self.net_deposited_micro.saturating_sub(*amount_micro);
                }
            }
            Event::ClockAdvanced { to } => {
                self.clock_ms = *to;
            }
            Event::SaltConsumed { account, salt } => {
                if let Some(a) = self.accounts.get_mut(account) {
                    a.used_salts.insert(*salt);
                }
            }
            Event::OrderResting {
                order,
                token,
                price_ticks,
                tick_micro,
                ..
            } => {
                let open = order.open_qty();
                if let Some(a) = self.accounts.get_mut(&order.subaccount) {
                    match order.side {
                        Side::Bid => {
                            let lock = u128::from(open)
                                * u128::from(*price_ticks)
                                * u128::from(*tick_micro);
                            a.lock_usdc(lock);
                        }
                        Side::Ask => a.lock_shares(*token, open),
                    }
                    a.open_orders.insert(order.id, *token);
                }
                if let Some(book) = self.books.get_mut(token) {
                    book.insert_resting(order.clone(), order.price_ticks.unwrap_or(0));
                }
            }
            Event::OrderClosed {
                order,
                token,
                reason,
                was_resting,
            } => {
                if *was_resting {
                    let price = order.price_ticks.unwrap_or(0);
                    let tick_micro = self
                        .markets
                        .get(&self.tokens.market_of(*token).unwrap_or(0))
                        .map_or(0, |m| m.tick_micro);
                    let open = order.open_qty();
                    if let Some(a) = self.accounts.get_mut(&order.subaccount) {
                        match order.side {
                            Side::Bid => {
                                let lock =
                                    u128::from(open) * u128::from(price) * u128::from(tick_micro);
                                a.unlock_usdc(lock);
                            }
                            Side::Ask => a.unlock_shares(*token, open),
                        }
                        a.open_orders.remove(&order.id);
                    }
                    if matches!(
                        reason,
                        CloseReason::Canceled | CloseReason::Expired | CloseReason::ResolvedSweep
                    ) {
                        if let Some(book) = self.books.get_mut(token) {
                            book.cancel(order.id);
                        }
                    }
                }
            }
            Event::OrderRejected { .. } => {}
            Event::TradeExecuted(t) => self.apply_trade(t),
            Event::SplitExecuted {
                account,
                market,
                shares,
                cost_micro,
            } => {
                let Some(m) = self.markets.get(market) else {
                    return;
                };
                if let Some(a) = self.accounts.get_mut(account) {
                    a.cash_micro = a.cash_micro.saturating_sub(*cost_micro);
                    a.add_shares(m.yes_token, *shares);
                    a.add_shares(m.no_token, *shares);
                }
                *self.supply.entry(m.yes_token).or_insert(0) += *shares;
                *self.supply.entry(m.no_token).or_insert(0) += *shares;
                self.vault_micro = self.vault_micro.saturating_add(*cost_micro);
            }
            Event::MergeExecuted {
                account,
                market,
                shares,
                proceeds_micro,
            } => {
                let Some(m) = self.markets.get(market) else {
                    return;
                };
                if let Some(a) = self.accounts.get_mut(account) {
                    let _ = a.remove_shares(m.yes_token, *shares);
                    let _ = a.remove_shares(m.no_token, *shares);
                    a.cash_micro = a.cash_micro.saturating_add(*proceeds_micro);
                }
                *self.supply.entry(m.yes_token).or_insert(0) -= *shares;
                *self.supply.entry(m.no_token).or_insert(0) -= *shares;
                self.vault_micro = self.vault_micro.saturating_sub(*proceeds_micro);
            }
            Event::EventSplitExecuted {
                account,
                event,
                shares,
                cost_micro,
            } => {
                let markets: Vec<MarketId> = self
                    .events
                    .get(event)
                    .map_or(Vec::new(), |e| e.markets.clone());
                if let Some(a) = self.accounts.get_mut(account) {
                    a.cash_micro = a.cash_micro.saturating_sub(*cost_micro);
                }
                for mid in markets {
                    if let Some(m) = self.markets.get(&mid) {
                        if let Some(a) = self.accounts.get_mut(account) {
                            a.add_shares(m.yes_token, *shares);
                        }
                        *self.supply.entry(m.yes_token).or_insert(0) += *shares;
                    }
                }
                self.vault_micro = self.vault_micro.saturating_add(*cost_micro);
            }
            Event::EventMergeExecuted {
                account,
                event,
                shares,
                proceeds_micro,
            } => {
                let markets: Vec<MarketId> = self
                    .events
                    .get(event)
                    .map_or(Vec::new(), |e| e.markets.clone());
                if let Some(a) = self.accounts.get_mut(account) {
                    a.cash_micro = a.cash_micro.saturating_add(*proceeds_micro);
                }
                for mid in markets {
                    if let Some(m) = self.markets.get(&mid) {
                        if let Some(a) = self.accounts.get_mut(account) {
                            let _ = a.remove_shares(m.yes_token, *shares);
                        }
                        *self.supply.entry(m.yes_token).or_insert(0) -= *shares;
                    }
                }
                self.vault_micro = self.vault_micro.saturating_sub(*proceeds_micro);
            }
            Event::NoConverted {
                account,
                event,
                outcome,
                shares,
            } => {
                let markets: Vec<MarketId> = self
                    .events
                    .get(event)
                    .map_or(Vec::new(), |e| e.markets.clone());
                for (i, mid) in markets.iter().enumerate() {
                    if let Some(m) = self.markets.get(mid) {
                        if let Some(a) = self.accounts.get_mut(account) {
                            if i == *outcome {
                                let _ = a.remove_shares(m.no_token, *shares);
                                *self.supply.entry(m.no_token).or_insert(0) -= *shares;
                            } else {
                                a.add_shares(m.yes_token, *shares);
                                *self.supply.entry(m.yes_token).or_insert(0) += *shares;
                            }
                        }
                    }
                }
            }
            Event::YesesConverted {
                account,
                event,
                outcome,
                shares,
            } => {
                let markets: Vec<MarketId> = self
                    .events
                    .get(event)
                    .map_or(Vec::new(), |e| e.markets.clone());
                for (i, mid) in markets.iter().enumerate() {
                    if let Some(m) = self.markets.get(mid) {
                        if let Some(a) = self.accounts.get_mut(account) {
                            if i == *outcome {
                                a.add_shares(m.no_token, *shares);
                                *self.supply.entry(m.no_token).or_insert(0) += *shares;
                            } else {
                                let _ = a.remove_shares(m.yes_token, *shares);
                                *self.supply.entry(m.yes_token).or_insert(0) -= *shares;
                            }
                        }
                    }
                }
            }
            Event::RedeemExecuted {
                account,
                market,
                proceeds_micro,
                burned_yes,
                burned_no,
            } => {
                let Some(m) = self.markets.get(market) else {
                    return;
                };
                if let Some(a) = self.accounts.get_mut(account) {
                    let _ = a.remove_shares(m.yes_token, *burned_yes);
                    let _ = a.remove_shares(m.no_token, *burned_no);
                    a.cash_micro = a.cash_micro.saturating_add(*proceeds_micro);
                }
                *self.supply.entry(m.yes_token).or_insert(0) -= *burned_yes;
                *self.supply.entry(m.no_token).or_insert(0) -= *burned_no;
                self.vault_micro = self.vault_micro.saturating_sub(*proceeds_micro);
            }
        }
    }

    /// Apply one trade — book mutations, account mutations, vault/supply
    /// for the mint/merge routes.
    fn apply_trade(&mut self, t: &Trade) {
        let maker_notional =
            Trade::price_micro(t.maker_price_ticks, t.tick_micro) * u128::from(t.qty_shares);
        let taker_notional =
            Trade::price_micro(t.taker_price_ticks, t.tick_micro) * u128::from(t.qty_shares);
        // Book mutation on the maker's book (the taker is not in a book).
        let fill = poc_orderbook::Fill {
            taker_order_id: t.taker_order_id,
            maker_order_id: t.maker_order_id,
            taker_subaccount: t.taker_subaccount,
            maker_subaccount: t.maker_subaccount,
            maker_side: match t.route {
                Route::Transfer => t.taker_side.opposite(),
                Route::Mint => Side::Bid, // maker is a resting BUY on the sibling book
                Route::Merge => Side::Ask, // maker is a resting SELL on the sibling book
            },
            price_ticks: t.maker_price_ticks,
            qty_lots: t.qty_shares,
        };
        if let Some(book) = self.books.get_mut(&t.maker_token) {
            book.apply_fill(&fill);
        }
        // Fees collected by the venue.
        self.fees_collected_micro = self
            .fees_collected_micro
            .saturating_add(t.taker_fee_micro)
            .saturating_add(t.maker_fee_micro);

        match t.route {
            Route::Transfer => {
                if let Some(ta) = self.accounts.get_mut(&t.taker_subaccount) {
                    match t.taker_side {
                        Side::Bid => {
                            // Taker buys: pays, receives tokens.
                            ta.cash_micro = ta.cash_micro.saturating_sub(taker_notional);
                            ta.pay_fee(t.taker_fee_micro);
                            ta.add_shares(t.taker_token, t.qty_shares);
                        }
                        Side::Ask => {
                            // Taker sells: delivers free tokens, receives dollars.
                            let _ = ta.remove_shares(t.taker_token, t.qty_shares);
                            ta.cash_micro = ta.cash_micro.saturating_add(taker_notional);
                            ta.pay_fee(t.taker_fee_micro);
                        }
                    }
                }
                if let Some(ma) = self.accounts.get_mut(&t.maker_subaccount) {
                    match t.taker_side {
                        Side::Bid => {
                            // Maker (resting SELL) delivers from its reservation.
                            let _ = ma.resting_sell_delivers(t.maker_token, t.qty_shares);
                            ma.cash_micro = ma.cash_micro.saturating_add(maker_notional);
                            ma.pay_fee(t.maker_fee_micro);
                        }
                        Side::Ask => {
                            // Maker (resting BUY) pays out of its reservation.
                            let _ = ma.resting_buy_pays(maker_notional);
                            ma.pay_fee(t.maker_fee_micro);
                            ma.add_shares(t.maker_token, t.qty_shares);
                        }
                    }
                }
            }
            Route::Mint => {
                // Both buyers; $1 × qty of collateral enters the vault and a
                // complete set is minted to the two buyers.
                self.vault_micro = self
                    .vault_micro
                    .saturating_add(u128::from(MICRO_PER_DOLLAR) * u128::from(t.qty_shares));
                *self.supply.entry(t.taker_token).or_insert(0) += t.qty_shares;
                *self.supply.entry(t.maker_token).or_insert(0) += t.qty_shares;
                if let Some(ta) = self.accounts.get_mut(&t.taker_subaccount) {
                    // Taker BUY: pays its price from cash.
                    ta.cash_micro = ta.cash_micro.saturating_sub(taker_notional);
                    ta.pay_fee(t.taker_fee_micro);
                    ta.add_shares(t.taker_token, t.qty_shares);
                }
                if let Some(ma) = self.accounts.get_mut(&t.maker_subaccount) {
                    // Maker (resting BUY on the sibling book) pays its limit
                    // from its exact reservation.
                    let _ = ma.resting_buy_pays(maker_notional);
                    ma.pay_fee(t.maker_fee_micro);
                    ma.add_shares(t.maker_token, t.qty_shares);
                }
            }
            Route::Merge => {
                // Both sellers; a complete set is burned and $1 × qty leaves
                // the vault.
                self.vault_micro = self
                    .vault_micro
                    .saturating_sub(u128::from(MICRO_PER_DOLLAR) * u128::from(t.qty_shares));
                *self.supply.entry(t.taker_token).or_insert(0) -= t.qty_shares;
                *self.supply.entry(t.maker_token).or_insert(0) -= t.qty_shares;
                if let Some(ta) = self.accounts.get_mut(&t.taker_subaccount) {
                    // Taker SELL: delivers free tokens, receives its price.
                    let _ = ta.remove_shares(t.taker_token, t.qty_shares);
                    ta.cash_micro = ta.cash_micro.saturating_add(taker_notional);
                    ta.pay_fee(t.taker_fee_micro);
                }
                if let Some(ma) = self.accounts.get_mut(&t.maker_subaccount) {
                    // Maker (resting SELL on the sibling book) delivers from
                    // its reservation and receives its limit.
                    let _ = ma.resting_sell_delivers(t.maker_token, t.qty_shares);
                    ma.cash_micro = ma.cash_micro.saturating_add(maker_notional);
                    ma.pay_fee(t.maker_fee_micro);
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Invariants (tests + health checks)
    // ------------------------------------------------------------------

    /// Check every invariant the venue promises. `Err` carries the first
    /// violation.
    pub fn invariants_hold(&self) -> Result<(), String> {
        // 1. Accounts: reservations within balances.
        for a in self.accounts.values() {
            a.invariants_hold()?;
        }
        // 2. Money identity: Σ cash + fees + vault == net deposits.
        let total_cash: u128 = self
            .accounts
            .values()
            .map(|a| a.cash_micro)
            .sum::<u128>()
            .saturating_add(0);
        let identity = total_cash
            .saturating_add(self.fees_collected_micro)
            .saturating_add(self.vault_micro);
        if identity != self.net_deposited_micro {
            return Err(format!(
                "money identity: cash+fees+vault = {identity} ≠ net deposits {}",
                self.net_deposited_micro
            ));
        }
        // 3. Every minted token is held by an account.
        for (token, &supply) in &self.supply {
            if supply == 0 {
                continue;
            }
            let held: u64 = self
                .accounts
                .values()
                .map(|a| a.shares(*token))
                .sum::<u64>();
            if held != supply {
                return Err(format!("token {token}: held {held} ≠ supply {supply}"));
            }
        }
        // 4. Books: never crossed, and the cross-book resting pairs of each
        //    market carry no stale route (no resting BUY×BUY ≥ $1, no
        //    resting SELL×SELL ≤ $1).
        for m in self.markets.values() {
            let (Some(yes_book), Some(no_book)) =
                (self.books.get(&m.yes_token), self.books.get(&m.no_token))
            else {
                continue;
            };
            for (book, name) in [(yes_book, "YES"), (no_book, "NO")] {
                if let (Some(bid), Some(ask)) = book.bbo() {
                    if bid >= ask {
                        return Err(format!(
                            "market {}: {} book crossed ({bid} ≥ {ask})",
                            m.id, name
                        ));
                    }
                }
            }
            if m.status.accepts_orders() {
                // A stale complementary route between *different* accounts.
                // Same-account pairs are skipped by the walk (no self-trades),
                // so they may legitimately rest at complementary prices.
                let y_bid = extreme_maker(yes_book, Side::Bid);
                let n_bid = extreme_maker(no_book, Side::Bid);
                if let (Some((y, ys)), Some((n, ns))) = (y_bid, n_bid) {
                    if y + n >= m.ticks_per_dollar && ys != ns {
                        return Err(format!(
                            "market {}: resting BUY×BUY pair would mint ({} + {} ≥ {})",
                            m.id, y, n, m.ticks_per_dollar
                        ));
                    }
                }
                let y_ask = extreme_maker(yes_book, Side::Ask);
                let n_ask = extreme_maker(no_book, Side::Ask);
                if let (Some((y, ys)), Some((n, ns))) = (y_ask, n_ask) {
                    if y + n <= m.ticks_per_dollar && ys != ns {
                        return Err(format!(
                            "market {}: resting SELL×SELL pair would merge ({} + {} ≤ {})",
                            m.id, y, n, m.ticks_per_dollar
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// The best extreme on one side of a book with its owner: `(price,
/// subaccount)` of the first live order at the best level — the resting
/// order a complementary walk would meet first.
fn extreme_maker(book: &LimitOrderBook, side: Side) -> Option<(u64, u64)> {
    let price = match side {
        Side::Bid => book.best_bid()?,
        Side::Ask => book.best_ask()?,
    };
    let ids = book.level_live_ids(side, price)?;
    for id in ids {
        if let Some(r) = book.get(id) {
            return Some((price, r.order.subaccount));
        }
    }
    None
}
