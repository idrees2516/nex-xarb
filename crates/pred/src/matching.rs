//! Placement and cancel planning — the complementary cross-book matcher.
//!
//! Polymarket's matching rule set, implemented on this repo's books:
//!
//! * every outcome token has its own book (price-time priority within it);
//! * a BUY can fill two ways: against a resting **SELL on the same book**
//!   (a plain transfer of tokens and dollars), or against a resting **BUY
//!   on the sibling book** whose limit completes the dollar — the exchange
//!   splits `$1` of collateral into a complete set and each buyer takes
//!   their token ([`Route::Mint`]);
//! * a SELL fills against a resting BUY (transfer), or against a resting
//!   **SELL on the sibling book**: the pair is merged back into `$1` of
//!   collateral and each seller takes their proceeds ([`Route::Merge`]).
//!
//! The walk is *unified across both routes*: the taker visits one price
//! ladder, sorted best-first, mixing own-book levels and
//! complement-of-sibling levels at their effective price (ties: own book
//! first — the older quote). The maker always trades at **its own limit**
//! (the taker pockets the improvement), exactly the CLOB convention.
//!
//! FOK feasibility sums the reachable volume of both ladders up front;
//! FAK cancels the remainder after the sweep; GTC rests the remainder with
//! the Polymarket reservations: a resting BUY escrows `price × size` in
//! USDC, a resting SELL escrows the tokens themselves.

use poc_core::{Order, OrderType, Side, TimeInForce};

use crate::engine::{CloseReason, Event, PredState, Reject, Route, Trade};
use crate::market::MICRO_PER_DOLLAR;
use crate::order::{PredTif, SignedOrder, SIDE_BUY};

impl PredState {
    /// `POST /order` — validate, match both routes, rest the remainder.
    pub(crate) fn plan_place(&mut self, signed: SignedOrder, tif: PredTif, out: &mut Vec<Event>) {
        let order_id = self.next_order_id;
        self.next_order_id += 1;
        let token = signed.token_id;

        // ---- market ---------------------------------------------------
        let Some(market_id) = self.tokens.market_of(token) else {
            out.push(Event::OrderRejected {
                order: skeleton(order_id, signed.maker, token, 0, 0),
                token,
                reason: Reject::UnknownToken,
            });
            return;
        };
        // The token index and the market registry move in lockstep (both are
        // maintained by the same `MarketCreated` apply), so this arm is for
        // the type system, not for reality.
        let Some(market) = self.markets.get(&market_id).cloned() else {
            out.push(Event::OrderRejected {
                order: skeleton(order_id, signed.maker, token, 0, 0),
                token,
                reason: Reject::UnknownMarket,
            });
            return;
        };
        if !market.status.accepts_orders() {
            out.push(Event::OrderRejected {
                order: skeleton(order_id, signed.maker, token, 0, market.tick_micro),
                token,
                reason: Reject::NotLive,
            });
            return;
        }
        if signed.taker != 0 {
            out.push(Event::OrderRejected {
                order: skeleton(order_id, signed.maker, token, 0, market.tick_micro),
                token,
                reason: Reject::TakerNotAllowed,
            });
            return;
        }

        // ---- signature ------------------------------------------------
        let signer_token: Option<u64> = match signed.signature_type {
            st if st.signer_is_maker() => {
                if signed.signer != signed.maker {
                    out.push(Event::OrderRejected {
                        order: skeleton(order_id, signed.maker, token, 0, market.tick_micro),
                        token,
                        reason: Reject::UnauthorizedSigner,
                    });
                    return;
                }
                self.signers.get(&signed.maker).copied()
            }
            _ => match self.auth.get(&(signed.maker, signed.signer)) {
                Some(bound) if *bound == signed.signature_type => {
                    self.signers.get(&signed.signer).copied()
                }
                _ => None,
            },
        };
        let Some(verification) = signer_token else {
            out.push(Event::OrderRejected {
                order: skeleton(order_id, signed.maker, token, 0, market.tick_micro),
                token,
                reason: Reject::UnauthorizedSigner,
            });
            return;
        };
        let hash = signed.struct_hash(market.neg_risk);
        if !crate::signing::verify(verification, hash, &signed.sig) {
            out.push(Event::OrderRejected {
                order: skeleton(order_id, signed.maker, token, 0, market.tick_micro),
                token,
                reason: Reject::BadSignature,
            });
            return;
        }

        // ---- account + replay guard -----------------------------------
        if !self.accounts.contains_key(&signed.maker) {
            out.push(Event::OrderRejected {
                order: skeleton(order_id, signed.maker, token, 0, market.tick_micro),
                token,
                reason: Reject::UnknownAccount,
            });
            return;
        }
        if self
            .accounts
            .get(&signed.maker)
            .is_some_and(|a| a.used_salts.contains(&signed.salt))
        {
            out.push(Event::OrderRejected {
                order: skeleton(order_id, signed.maker, token, 0, market.tick_micro),
                token,
                reason: Reject::DuplicateSalt,
            });
            return;
        }

        // ---- amounts ---------------------------------------------------
        let decoded = match signed.decode() {
            Ok(d) => d,
            Err(e) => {
                out.push(Event::OrderRejected {
                    order: skeleton(order_id, signed.maker, token, 0, market.tick_micro),
                    token,
                    reason: Reject::InvalidOrder(format!("{e:?}")),
                });
                return;
            }
        };
        let shares = decoded.shares;
        if decoded.price_micro % market.tick_micro != 0 {
            out.push(Event::OrderRejected {
                order: skeleton(order_id, signed.maker, token, 0, market.tick_micro),
                token,
                reason: Reject::PriceOffTick,
            });
            return;
        }
        let price_ticks = decoded.price_micro / market.tick_micro;
        let tpd = market.ticks_per_dollar;
        if price_ticks == 0 || price_ticks >= tpd {
            out.push(Event::OrderRejected {
                order: skeleton(
                    order_id,
                    signed.maker,
                    token,
                    price_ticks,
                    market.tick_micro,
                ),
                token,
                reason: Reject::PriceOutOfBounds,
            });
            return;
        }
        if shares < market.min_size_shares {
            out.push(Event::OrderRejected {
                order: skeleton(
                    order_id,
                    signed.maker,
                    token,
                    price_ticks,
                    market.tick_micro,
                ),
                token,
                reason: Reject::BelowMinSize,
            });
            return;
        }
        if signed.fee_rate_bps > self.config.max_fee_rate_bps {
            out.push(Event::OrderRejected {
                order: skeleton(
                    order_id,
                    signed.maker,
                    token,
                    price_ticks,
                    market.tick_micro,
                ),
                token,
                reason: Reject::FeeTooHigh,
            });
            return;
        }
        if signed.expiration > 0 && self.clock_ms >= signed.expiration {
            out.push(Event::OrderRejected {
                order: skeleton(
                    order_id,
                    signed.maker,
                    token,
                    price_ticks,
                    market.tick_micro,
                ),
                token,
                reason: Reject::Expired,
            });
            return;
        }

        // ---- funds -----------------------------------------------------
        let worst_cost =
            u128::from(price_ticks) * u128::from(market.tick_micro) * u128::from(shares);
        match decoded.side {
            Side::Bid => {
                let fee_worst = fee_micro(worst_cost, signed.fee_rate_bps);
                let available = self
                    .accounts
                    .get(&signed.maker)
                    .map_or(0, |a| a.available_usdc_micro());
                if available < worst_cost + fee_worst {
                    out.push(Event::OrderRejected {
                        order: skeleton(
                            order_id,
                            signed.maker,
                            token,
                            price_ticks,
                            market.tick_micro,
                        ),
                        token,
                        reason: Reject::InsufficientUSDC,
                    });
                    return;
                }
            }
            Side::Ask => {
                let available = self
                    .accounts
                    .get(&signed.maker)
                    .map_or(0, |a| a.available_shares(token));
                if available < shares {
                    out.push(Event::OrderRejected {
                        order: skeleton(
                            order_id,
                            signed.maker,
                            token,
                            price_ticks,
                            market.tick_micro,
                        ),
                        token,
                        reason: Reject::InsufficientTokens,
                    });
                    return;
                }
            }
        }

        // ---- the order object -------------------------------------------
        let engine_tif = match tif {
            PredTif::Gtc => {
                if signed.expiration > 0 {
                    TimeInForce::Gtd(signed.expiration)
                } else {
                    TimeInForce::Gtc
                }
            }
            PredTif::Fak => TimeInForce::Ioc,
            PredTif::Fok => TimeInForce::Fok,
        };
        let taker_order = Order {
            id: order_id,
            subaccount: signed.maker,
            symbol: market.token_symbol(token),
            side: decoded.side,
            order_type: OrderType::Limit,
            price_ticks: Some(price_ticks),
            qty_lots: shares,
            filled_lots: 0,
            tif: engine_tif,
            post_only: false,
            reduce_only: false,
            stp: self.config.stp,
            display_lots: None,
            trailing_extreme_quote_minor: None,
            oco_group: None,
            client_ts: signed.timestamp,
            engine_ts: self.clock_ms,
        };

        // ---- FOK feasibility --------------------------------------------
        if tif == PredTif::Fok {
            let reachable = self.reachable_volume(token, decoded.side, price_ticks);
            if reachable < shares {
                out.push(Event::OrderRejected {
                    order: taker_order,
                    token,
                    reason: Reject::FokUnfillable,
                });
                return;
            }
        }

        // ---- accepted: consume the salt ---------------------------------
        out.push(Event::SaltConsumed {
            account: signed.maker,
            salt: signed.salt,
        });

        // ---- the unified walk -------------------------------------------
        let mut remaining = shares;
        let mut stp_killed = false;
        let sibling = market.sibling_of(token);
        let own_book = self.books.get(&token);
        let sib_book = self.books.get(&sibling);
        (|| {
            let (Some(own_book), Some(sib_book)) = (own_book, sib_book) else {
                return;
            };
            match decoded.side {
                Side::Bid => {
                    // BUY: own asks (transfer) + sibling bids (mint at TPD - q).
                    let own_levels = own_book.level_prices(Side::Ask);
                    let sib_levels = sib_book.level_prices(Side::Bid);
                    let mut oi = 0_usize;
                    let mut si = 0_usize;
                    while remaining > 0 && !stp_killed {
                        let own_eff = own_levels.get(oi).copied();
                        let sib_eff = sib_levels.get(si).map(|&q| tpd.saturating_sub(q));
                        let chosen_is_own = match (own_eff, sib_eff) {
                            (Some(a), Some(e)) => a <= e,
                            (Some(_), None) => true,
                            (None, Some(_)) => false,
                            (None, None) => break,
                        };
                        let eff = if chosen_is_own { own_eff } else { sib_eff };
                        let Some(eff) = eff else { break };
                        if eff > price_ticks {
                            break;
                        }
                        if chosen_is_own {
                            let a = eff;
                            let Some(ids) = own_book.level_live_ids(Side::Ask, a) else {
                                oi += 1;
                                continue;
                            };
                            for maker_id in ids {
                                let Some(resting) = own_book.get(maker_id) else {
                                    continue;
                                };
                                if resting.order.subaccount == signed.maker {
                                    stp_killed = true;
                                    break;
                                }
                                let qty = remaining.min(resting.visible_lots);
                                self.emit_trade(
                                    &taker_order,
                                    resting.order.id,
                                    resting.order.subaccount,
                                    token,
                                    token, // transfer: the maker rests on the taker's book
                                    Route::Transfer,
                                    a,
                                    a,
                                    qty,
                                    &market,
                                    &signed,
                                    out,
                                );
                                self.maybe_close_maker(resting, qty, token, out);
                                remaining -= qty;
                                if remaining == 0 {
                                    break;
                                }
                            }
                            oi += 1;
                        } else {
                            let q = tpd - eff;
                            let Some(ids) = sib_book.level_live_ids(Side::Bid, q) else {
                                si += 1;
                                continue;
                            };
                            for maker_id in ids {
                                let Some(resting) = sib_book.get(maker_id) else {
                                    continue;
                                };
                                if resting.order.subaccount == signed.maker {
                                    continue; // no self-pair on the mint route
                                }
                                let qty = remaining.min(resting.visible_lots);
                                self.emit_trade(
                                    &taker_order,
                                    resting.order.id,
                                    resting.order.subaccount,
                                    token,
                                    sibling,
                                    Route::Mint,
                                    tpd - q,
                                    q,
                                    qty,
                                    &market,
                                    &signed,
                                    out,
                                );
                                self.maybe_close_maker(resting, qty, sibling, out);
                                remaining -= qty;
                                if remaining == 0 {
                                    break;
                                }
                            }
                            si += 1;
                        }
                    }
                }
                Side::Ask => {
                    // SELL: own bids (transfer) + sibling asks (merge at TPD - q).
                    let own_levels = own_book.level_prices(Side::Bid);
                    let sib_levels = sib_book.level_prices(Side::Ask);
                    let mut oi = 0_usize;
                    let mut si = 0_usize;
                    while remaining > 0 && !stp_killed {
                        let own_eff = own_levels.get(oi).copied();
                        let sib_eff = sib_levels.get(si).map(|&q| tpd.saturating_sub(q));
                        // Taker proceeds: descending; own first on ties.
                        let chosen_is_own = match (own_eff, sib_eff) {
                            (Some(b), Some(e)) => b >= e,
                            (Some(_), None) => true,
                            (None, Some(_)) => false,
                            (None, None) => break,
                        };
                        let eff = if chosen_is_own { own_eff } else { sib_eff };
                        let Some(eff) = eff else { break };
                        if eff < price_ticks {
                            break;
                        }
                        if chosen_is_own {
                            let b = eff;
                            let Some(ids) = own_book.level_live_ids(Side::Bid, b) else {
                                oi += 1;
                                continue;
                            };
                            for maker_id in ids {
                                let Some(resting) = own_book.get(maker_id) else {
                                    continue;
                                };
                                if resting.order.subaccount == signed.maker {
                                    stp_killed = true;
                                    break;
                                }
                                let qty = remaining.min(resting.visible_lots);
                                self.emit_trade(
                                    &taker_order,
                                    resting.order.id,
                                    resting.order.subaccount,
                                    token,
                                    token, // transfer: the maker rests on the taker's book
                                    Route::Transfer,
                                    b,
                                    b,
                                    qty,
                                    &market,
                                    &signed,
                                    out,
                                );
                                self.maybe_close_maker(resting, qty, token, out);
                                remaining -= qty;
                                if remaining == 0 {
                                    break;
                                }
                            }
                            oi += 1;
                        } else {
                            let q = tpd - eff;
                            let Some(ids) = sib_book.level_live_ids(Side::Ask, q) else {
                                si += 1;
                                continue;
                            };
                            for maker_id in ids {
                                let Some(resting) = sib_book.get(maker_id) else {
                                    continue;
                                };
                                if resting.order.subaccount == signed.maker {
                                    continue; // no self-pair on the merge route
                                }
                                let qty = remaining.min(resting.visible_lots);
                                self.emit_trade(
                                    &taker_order,
                                    resting.order.id,
                                    resting.order.subaccount,
                                    token,
                                    sibling,
                                    Route::Merge,
                                    tpd - q,
                                    q,
                                    qty,
                                    &market,
                                    &signed,
                                    out,
                                );
                                self.maybe_close_maker(resting, qty, sibling, out);
                                remaining -= qty;
                                if remaining == 0 {
                                    break;
                                }
                            }
                            si += 1;
                        }
                    }
                }
            }
        })();

        // ---- disposition -------------------------------------------------
        if stp_killed {
            let mut order = taker_order;
            order.filled_lots = shares - remaining;
            out.push(Event::OrderClosed {
                order,
                token,
                reason: CloseReason::Canceled,
                was_resting: false,
            });
            return;
        }
        if remaining == 0 {
            let mut order = taker_order;
            order.filled_lots = shares;
            out.push(Event::OrderClosed {
                order,
                token,
                reason: CloseReason::Filled,
                was_resting: false,
            });
            return;
        }
        if tif == PredTif::Fak {
            let mut order = taker_order;
            order.filled_lots = shares - remaining;
            out.push(Event::OrderClosed {
                order,
                token,
                reason: CloseReason::IocRemainder,
                was_resting: false,
            });
            return;
        }
        // GTC / GTD: rest the remainder with its reservation.
        let mut order = taker_order;
        order.filled_lots = shares - remaining;
        out.push(Event::OrderResting {
            order,
            token,
            resting_side: decoded.side,
            price_ticks,
            tick_micro: market.tick_micro,
        });
    }

    /// Reachable volume for a FOK order across both routes.
    fn reachable_volume(&self, token: u32, side: Side, limit_ticks: u64) -> u64 {
        let Some(market_id) = self.tokens.market_of(token) else {
            return 0;
        };
        let Some(market) = self.markets.get(&market_id) else {
            return 0;
        };
        let tpd = market.ticks_per_dollar;
        let sibling = market.sibling_of(token);
        let (Some(own), Some(sib)) = (self.books.get(&token), self.books.get(&sibling)) else {
            return 0;
        };
        let mut total = own.available_within(side, Some(limit_ticks));
        match side {
            Side::Bid => {
                // Sibling bids at q ≥ TPD - p complete the dollar.
                for &q in &sib.level_prices(Side::Bid) {
                    if q + limit_ticks < tpd {
                        break;
                    }
                    total =
                        total.saturating_add(sib.level_visible_total(Side::Bid, q).unwrap_or(0));
                }
            }
            Side::Ask => {
                // Sibling asks at q ≤ TPD - p complete the dollar.
                for &q in &sib.level_prices(Side::Ask) {
                    if q + limit_ticks > tpd {
                        break;
                    }
                    total =
                        total.saturating_add(sib.level_visible_total(Side::Ask, q).unwrap_or(0));
                }
            }
        }
        total
    }

    /// Emit one trade event (used by both routes).
    #[allow(clippy::too_many_arguments)]
    fn emit_trade(
        &self,
        taker_order: &Order,
        maker_id: u64,
        maker_sub: u64,
        taker_token: u32,
        maker_token: u32,
        route: Route,
        taker_price: u64,
        maker_price: u64,
        qty: u64,
        market: &crate::market::PredMarket,
        signed: &SignedOrder,
        out: &mut Vec<Event>,
    ) {
        let taker_notional =
            u128::from(taker_price) * u128::from(market.tick_micro) * u128::from(qty);
        let maker_notional =
            u128::from(maker_price) * u128::from(market.tick_micro) * u128::from(qty);
        out.push(Event::TradeExecuted(Trade {
            taker_order_id: taker_order.id,
            taker_subaccount: taker_order.subaccount,
            taker_side: taker_order.side,
            taker_token,
            maker_order_id: maker_id,
            maker_subaccount: maker_sub,
            maker_token,
            route,
            taker_price_ticks: taker_price,
            maker_price_ticks: maker_price,
            qty_shares: qty,
            tick_micro: market.tick_micro,
            taker_fee_micro: fee_micro(taker_notional, signed.fee_rate_bps),
            maker_fee_micro: fee_micro(maker_notional, market.maker_fee_bps),
        }));
    }

    /// When a walk consumes a resting maker entirely, close it: the user
    /// channel and the account's open-order index need the lifecycle event
    /// (the book removes it via `apply_fill` on the trade).
    fn maybe_close_maker(
        &self,
        resting: &poc_orderbook::RestingOrder,
        qty: u64,
        maker_book_token: u32,
        out: &mut Vec<Event>,
    ) {
        if qty >= resting.visible_lots {
            let mut order = resting.order.clone();
            order.filled_lots = order.filled_lots.saturating_add(qty);
            out.push(Event::OrderClosed {
                order,
                token: maker_book_token,
                reason: CloseReason::Filled,
                was_resting: true,
            });
        }
    }

    /// `DELETE /order` — one live, owned order.
    pub(crate) fn plan_cancel(&mut self, account: u64, order_id: u64, out: &mut Vec<Event>) {
        let token = match self.accounts.get(&account) {
            Some(a) => match a.open_orders.get(&order_id) {
                Some(&t) => t,
                None => return,
            },
            None => return,
        };
        let Some(book) = self.books.get(&token) else {
            return;
        };
        let Some(resting) = book.get(order_id) else {
            return;
        };
        out.push(Event::OrderClosed {
            order: resting.order.clone(),
            token,
            reason: CloseReason::Canceled,
            was_resting: true,
        });
    }

    /// `DELETE /cancel-orders-for-a-market` — both books of the market.
    pub(crate) fn plan_cancel_market(
        &mut self,
        account: u64,
        market_id: u32,
        out: &mut Vec<Event>,
    ) {
        let Some(market) = self.markets.get(&market_id) else {
            return;
        };
        let tokens = market.tokens();
        let Some(a) = self.accounts.get(&account) else {
            return;
        };
        let ids: Vec<(u64, u32)> = a
            .open_orders
            .iter()
            .filter(|(_, &t)| tokens.contains(&t))
            .map(|(&id, &t)| (id, t))
            .collect();
        for (id, token) in ids {
            let Some(book) = self.books.get(&token) else {
                continue;
            };
            let Some(resting) = book.get(id) else {
                continue;
            };
            out.push(Event::OrderClosed {
                order: resting.order.clone(),
                token,
                reason: CloseReason::Canceled,
                was_resting: true,
            });
        }
    }

    /// `DELETE /cancel-all` — atomic, account-wide. The ack is emitted
    /// only after every order is actually gone.
    pub(crate) fn plan_cancel_all(&mut self, account: u64, out: &mut Vec<Event>) {
        let Some(a) = self.accounts.get(&account) else {
            return;
        };
        let ids: Vec<(u64, u32)> = a.open_orders.iter().map(|(&id, &t)| (id, t)).collect();
        for (id, token) in ids {
            let Some(book) = self.books.get(&token) else {
                continue;
            };
            let Some(resting) = book.get(id) else {
                continue;
            };
            out.push(Event::OrderClosed {
                order: resting.order.clone(),
                token,
                reason: CloseReason::Canceled,
                was_resting: true,
            });
        }
    }
}

/// Fee on a notional, floor division (µ$).
fn fee_micro(notional: u128, bps: u64) -> u128 {
    if bps == 0 {
        return 0;
    }
    notional * u128::from(bps) / 10_000
}

/// Minimal order object for rejection events (price may be off-grid).
fn skeleton(order_id: u64, maker: u64, token: u32, price_ticks: u64, tick_micro: u64) -> Order {
    let tpd = MICRO_PER_DOLLAR.checked_div(tick_micro).unwrap_or(0);
    Order {
        id: order_id,
        subaccount: maker,
        symbol: format!("T{token}"),
        side: Side::Bid,
        order_type: OrderType::Limit,
        price_ticks: Some(price_ticks.min(tpd.saturating_sub(1))),
        qty_lots: 0,
        filled_lots: 0,
        tif: TimeInForce::Gtc,
        post_only: false,
        reduce_only: false,
        stp: poc_core::SelfTradePrevention::CancelNewest,
        display_lots: None,
        trailing_extreme_quote_minor: None,
        oco_group: None,
        client_ts: 0,
        engine_ts: 0,
    }
}

/// Whether the signed order's side byte is BUY (feed helper).
#[must_use]
pub fn is_buy(signed: &SignedOrder) -> bool {
    signed.side == SIDE_BUY
}
