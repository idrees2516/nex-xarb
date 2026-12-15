//! Functional, determinism and conservation tests for the prediction-
//! market engine — every Polymarket mechanic end to end.

use poc_pred::engine::{CloseReason, Event, PredConfig, PredState, Reject, Route};
use poc_pred::market::TICK_0_01;
use poc_pred::order::{SIDE_BUY, SIDE_SELL};
use poc_pred::signing;
use poc_pred::{
    Command, MarketId, PredAck, PredTif, PredVenue, SignatureType, SignedOrder, TokenId,
};

const SEED_BASE: u64 = 0x5EED_0000;
const FUND_MICRO: u128 = 10_000_000_000; // $10k per account, in µ$

fn acct(secret: u64) -> u64 {
    signing::identity(secret).0
}

struct Fixture {
    venue: PredVenue,
    /// Account addresses, index 0..4.
    accounts: Vec<u64>,
    /// The binary market id.
    binary: MarketId,
    /// The neg-risk event id.
    event: u32,
    /// Member market ids of the neg-risk event.
    event_markets: Vec<MarketId>,
}

fn fixture() -> Fixture {
    let mut venue = PredVenue::new(PredConfig::default());
    let binary = venue.create_market(
        "btc-100k",
        "Will BTC hit $100k by 2026-12-31?",
        TICK_0_01,
        5,
    );
    let event = venue.create_negrisk_event(
        "pres",
        "Who wins the 2028 election?",
        &["alice", "bob", "carol"],
        TICK_0_01,
        5,
    );
    venue.open_market(binary);
    let event_markets: Vec<MarketId> = venue
        .state()
        .events
        .get(&event)
        .map(|e| e.markets.clone())
        .unwrap_or_default();
    for &m in &event_markets {
        venue.open_market(m);
    }
    let mut accounts = Vec::new();
    for i in 1..=4_u64 {
        let a = venue.register_signer(SEED_BASE + i);
        venue.deposit(a, FUND_MICRO);
        accounts.push(a);
    }
    Fixture {
        venue,
        accounts,
        binary,
        event,
        event_markets,
    }
}

/// Sign-and-place through the venue helper.
fn place(
    venue: &mut PredVenue,
    _who: u64,
    token: TokenId,
    side: u8,
    price_micro: u64,
    shares: u64,
    salt: u64,
    tif: PredTif,
    secret: u64,
) -> PredAck {
    let maker = acct(secret);
    let order = SignedOrder::unsigned(
        salt,
        maker,
        maker,
        token,
        side,
        price_micro,
        shares,
        0,
        SignatureType::Eoa,
    );
    venue.place(order, tif, secret)
}

fn yes_of(venue: &PredVenue, market: MarketId) -> TokenId {
    venue
        .state()
        .markets
        .get(&market)
        .unwrap_or_else(|| unreachable_src())
        .yes_token
}
fn no_of(venue: &PredVenue, market: MarketId) -> TokenId {
    venue
        .state()
        .markets
        .get(&market)
        .unwrap_or_else(|| unreachable_src())
        .no_token
}
fn unreachable_src() -> ! {
    panic!("fixture market missing")
}

fn cash(venue: &PredVenue, who: u64) -> u128 {
    venue.state().accounts.get(&who).map_or(0, |a| a.cash_micro)
}
fn shares(venue: &PredVenue, who: u64, token: TokenId) -> u64 {
    venue
        .state()
        .accounts
        .get(&who)
        .map_or(0, |a| a.shares(token))
}
fn locked_usdc(venue: &PredVenue, who: u64) -> u128 {
    venue
        .state()
        .accounts
        .get(&who)
        .map_or(0, |a| a.locked_usdc_micro)
}
fn vault(venue: &PredVenue) -> u128 {
    venue.state().vault_micro
}

// ----------------------------------------------------------------------
// Order placement, reservations, rejections
// ----------------------------------------------------------------------

#[test]
fn resting_buy_locks_usdc_and_cancel_releases() {
    let f = fixture();
    let mut v = f.venue;
    let [a, _b, _c, _d] = [f.accounts[0], f.accounts[1], f.accounts[2], f.accounts[3]];
    let yes = yes_of(&v, f.binary);
    let before = cash(&v, a);
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        600_000,
        10,
        1,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(ack.order_resting(), "ack {ack:?}");
    assert_eq!(locked_usdc(&v, a), 6_000_000, "10 shares at $0.60 escrowed");
    assert_eq!(cash(&v, a), before, "resting BUY reserves, never spends");
    // Cancel releases.
    if let PredAck::Order {
        order_id: Some(id), ..
    } = ack
    {
        let ack = v.execute(&Command::Cancel {
            account: a,
            order_id: id,
        });
        assert!(matches!(ack, PredAck::OrderCancelled { .. }));
    }
    assert_eq!(locked_usdc(&v, a), 0);
    assert_eq!(cash(&v, a), before);
    assert!(v.invariants_hold().is_ok());
}

#[test]
fn sell_requires_inventory_and_locks_tokens() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let (yes, no) = (yes_of(&v, f.binary), no_of(&v, f.binary));
    // No tokens: SELL rejected.
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_SELL,
        600_000,
        10,
        1,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::InsufficientTokens),
                ..
            }
        ),
        "naked short must be rejected: {ack:?}"
    );
    // Split $20 → 20 YES + 20 NO, then SELL 10 YES rests with 10 locked.
    let ack = v.execute(&Command::Split {
        account: a,
        market: f.binary,
        shares: 20,
    });
    assert!(matches!(ack, PredAck::Split { shares: 20, .. }));
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_SELL,
        620_000,
        10,
        2,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(ack.order_resting());
    assert_eq!(shares(&v, a, yes), 20);
    assert_eq!(locked_usdc(&v, a), 0, "SELLs never lock USDC");
    // A SELL of NO needs NO inventory (split gave some).
    let ack = place(
        &mut v,
        a,
        no,
        SIDE_SELL,
        380_000,
        10,
        3,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(ack.order_resting());
    assert_eq!(cash(&v, a), FUND_MICRO - 20_000_000);
    assert!(v.invariants_hold().is_ok());
}

#[test]
fn validation_rejects_off_tick_bounds_min_size_funds() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let yes = yes_of(&v, f.binary);
    // Off the $0.01 grid.
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        555_000,
        10,
        1,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::PriceOffTick),
                ..
            }
        ),
        "{ack:?}"
    );
    // $1.00 is out of bounds; $0.99 is fine.
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        1_000_000,
        10,
        2,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::PriceOutOfBounds | Reject::InvalidOrder(_)),
                ..
            }
        ),
        "$1.00 is outside the band (decode or bounds): {ack:?}"
    );
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        990_000,
        10,
        3,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(ack.order_resting(), "$0.99 is the top of the band: {ack:?}");
    // Below min size.
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        600_000,
        4,
        4,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::BelowMinSize),
                ..
            }
        ),
        "{ack:?}"
    );
    // Insufficient free USDC: exhaust most of the balance with one big lock.
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        990_000,
        10_000,
        5,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(ack.order_resting(), "{ack:?}");
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        990_000,
        10_000,
        6,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::InsufficientUSDC),
                ..
            }
        ),
        "{ack:?}"
    );
    assert!(v.invariants_hold().is_ok());
}

#[test]
fn signature_tampering_and_salt_rules() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let yes = yes_of(&v, f.binary);
    // Sign, then tamper with the price (makerAmount).
    let mut order =
        SignedOrder::unsigned(11, a, a, yes, SIDE_BUY, 600_000, 10, 0, SignatureType::Eoa);
    v.place(order.clone(), PredTif::Gtc, SEED_BASE + 1);
    order.maker_amount = 700_000; // $0.70 × 10 — tampered
    let ack = v.execute(&Command::Place {
        order,
        tif: PredTif::Gtc,
    });
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::BadSignature),
                ..
            }
        ),
        "tampered price must fail verification: {ack:?}"
    );
    // Rejected orders do not consume the salt: salt 11 was consumed by the
    // first (accepted) placement — a different salt proves the rule.
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        610_000,
        5,
        11,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::DuplicateSalt),
                ..
            }
        ),
        "salt reuse must be rejected: {ack:?}"
    );
    // FOK-unfillable rejections leave the salt free.
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        500_000,
        5,
        12,
        PredTif::Fok,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::FokUnfillable),
                ..
            }
        ),
        "{ack:?}"
    );
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        610_000,
        5,
        12,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(ack.order_resting(), "salt 12 was never consumed: {ack:?}");
    // Non-zero targeted taker is not the CLOB model.
    let mut order =
        SignedOrder::unsigned(13, a, a, yes, SIDE_BUY, 610_000, 5, 0, SignatureType::Eoa);
    order.taker = 99;
    v.place(order.clone(), PredTif::Gtc, SEED_BASE + 1); // signs as-is
    let ack = v.execute(&Command::Place {
        order,
        tif: PredTif::Gtc,
    });
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::TakerNotAllowed),
                ..
            }
        ),
        "{ack:?}"
    );
}

#[test]
fn proxy_and_safe_signature_types() {
    let f = fixture();
    let mut v = f.venue;
    let maker = f.accounts[0]; // secret SEED_BASE+1
    let signer_addr = acct(SEED_BASE + 2);
    let yes = yes_of(&v, f.binary);
    // Without authorization: rejected.
    let mut order = SignedOrder::unsigned(
        21,
        maker,
        signer_addr,
        yes,
        SIDE_BUY,
        600_000,
        5,
        0,
        SignatureType::PolyProxy,
    );
    order.sign_with(SEED_BASE + 2, false);
    let ack = v.execute(&Command::Place {
        order,
        tif: PredTif::Gtc,
    });
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::UnauthorizedSigner),
                ..
            }
        ),
        "{ack:?}"
    );
    // Authorize the signer for the maker, retry.
    v.authorize(SEED_BASE + 1, SEED_BASE + 2, SignatureType::PolyProxy);
    let mut order = SignedOrder::unsigned(
        22,
        maker,
        signer_addr,
        yes,
        SIDE_BUY,
        600_000,
        5,
        0,
        SignatureType::PolyProxy,
    );
    order.sign_with(SEED_BASE + 2, false);
    let ack = v.execute(&Command::Place {
        order,
        tif: PredTif::Gtc,
    });
    assert!(
        ack.order_resting(),
        "proxy signing works once authorized: {ack:?}"
    );
    // A Safe-type signature through a proxy authorization is a mismatch.
    let mut order = SignedOrder::unsigned(
        23,
        maker,
        signer_addr,
        yes,
        SIDE_BUY,
        600_000,
        5,
        0,
        SignatureType::PolyGnosisSafe,
    );
    order.sign_with(SEED_BASE + 2, false);
    let ack = v.execute(&Command::Place {
        order,
        tif: PredTif::Gtc,
    });
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::UnauthorizedSigner),
                ..
            }
        ),
        "type mismatch must fail: {ack:?}"
    );
    // Deposit-wallet type: signer must equal maker.
    let mut order = SignedOrder::unsigned(
        24,
        maker,
        signer_addr,
        yes,
        SIDE_BUY,
        600_000,
        5,
        0,
        SignatureType::DepositWallet,
    );
    order.sign_with(SEED_BASE + 1, false);
    let ack = v.execute(&Command::Place {
        order,
        tif: PredTif::Gtc,
    });
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::UnauthorizedSigner),
                ..
            }
        ),
        "deposit wallet requires signer == maker: {ack:?}"
    );
}

// ----------------------------------------------------------------------
// The three routes
// ----------------------------------------------------------------------

#[test]
fn transfer_route_token_and_dollar_math() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let b = f.accounts[1];
    let yes = yes_of(&v, f.binary);
    // A splits $5 and quotes SELL YES @ $0.55 × 5.
    v.execute(&Command::Split {
        account: a,
        market: f.binary,
        shares: 5,
    });
    place(
        &mut v,
        a,
        yes,
        SIDE_SELL,
        550_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    // B crosses.
    let ack = place(
        &mut v,
        b,
        yes,
        SIDE_BUY,
        560_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 2,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                filled_shares: 5,
                resting: false,
                ..
            }
        ),
        "filled at the maker's $0.55: {ack:?}"
    );
    assert_eq!(shares(&v, b, yes), 5);
    assert_eq!(shares(&v, a, yes), 0, "A delivered its inventory");
    assert_eq!(shares(&v, a, no_of(&v, f.binary)), 5, "NO untouched");
    assert_eq!(cash(&v, b), FUND_MICRO - 2_750_000);
    assert_eq!(cash(&v, a), FUND_MICRO - 5_000_000 + 2_750_000);
    assert_eq!(locked_usdc(&v, a), 0);
    assert!(v.invariants_hold().is_ok());
}

#[test]
fn mint_route_complete_set_math() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let b = f.accounts[1];
    let (yes, no) = (yes_of(&v, f.binary), no_of(&v, f.binary));
    // B quotes BUY NO @ $0.45 × 10 (rests).
    place(
        &mut v,
        b,
        no,
        SIDE_BUY,
        450_000,
        10,
        1,
        PredTif::Gtc,
        SEED_BASE + 2,
    );
    assert_eq!(locked_usdc(&v, b), 4_500_000);
    // A sends BUY YES @ $0.60 × 10. $0.60 + $0.45 > $1.00 → mint.
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        600_000,
        10,
        1,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                filled_shares: 10,
                ..
            }
        ),
        "{ack:?}"
    );
    // A paid the complement of B's limit: $0.55 per share (taker improvement).
    assert_eq!(cash(&v, a), FUND_MICRO - 5_500_000);
    assert_eq!(shares(&v, a, yes), 10);
    // B paid its own limit from its reservation.
    assert_eq!(cash(&v, b), FUND_MICRO - 4_500_000);
    assert_eq!(locked_usdc(&v, b), 0, "reservation consumed exactly");
    assert_eq!(shares(&v, b, no), 10);
    // Vault gained $10 backing two half-collateralized buyers.
    assert_eq!(vault(&v), 10_000_000);
    assert_eq!(v.state().supply.get(&yes).copied(), Some(10));
    assert_eq!(v.state().supply.get(&no).copied(), Some(10));
    assert!(v.invariants_hold().is_ok());
}

#[test]
fn merge_route_burns_complete_sets() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0]; // resting SELL NO
    let b = f.accounts[1]; // resting SELL YES
    let c = f.accounts[2]; // taker SELL YES
    let (yes, no) = (yes_of(&v, f.binary), no_of(&v, f.binary));
    for (who, seed) in [(a, 1_u64), (b, 2), (c, 3)] {
        v.execute(&Command::Split {
            account: who,
            market: f.binary,
            shares: 5,
        });
        let _ = seed;
    }
    // b: SELL YES @ $0.55; a: SELL NO @ $0.45 — a stale merge pair is NOT
    // possible while resting ($0.55 + $0.45 = $1.00 ≤ $1.00 would merge on
    // arrival), so quote a strict gap: SELL YES $0.62 + SELL NO $0.45 sums
    // above the dollar; the taker completes the dollar against the cheaper leg.
    place(
        &mut v,
        b,
        yes,
        SIDE_SELL,
        620_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 2,
    );
    place(
        &mut v,
        a,
        no,
        SIDE_SELL,
        450_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    // c sends SELL YES @ $0.55 × 5 (proceeds ≥ $0.55). Sibling asks: a's
    // SELL NO @ $0.45 → c receives $0.55; a receives $0.45; $5 burned.
    let ack = place(
        &mut v,
        c,
        yes,
        SIDE_SELL,
        550_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 3,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                filled_shares: 5,
                ..
            }
        ),
        "{ack:?}"
    );
    assert_eq!(cash(&v, c), FUND_MICRO - 5_000_000 + 2_750_000);
    assert_eq!(shares(&v, c, yes), 0);
    assert_eq!(cash(&v, a), FUND_MICRO - 5_000_000 + 2_250_000);
    assert_eq!(
        shares(&v, a, no),
        0,
        "a delivered its NO from the reservation"
    );
    // b's stale SELL YES @ $0.62 still rests.
    assert_eq!(shares(&v, b, yes), 5);
    assert_eq!(vault(&v), 10_000_000); // 3 splits ($15) − merge $5
    assert_eq!(
        v.state().supply.get(&yes).copied(),
        Some(10),
        "15 minted − 5 burned on the YES side"
    );
    assert!(v.invariants_hold().is_ok());
}

#[test]
fn unified_ladder_picks_the_cheaper_route_first() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0]; // taker
    let b = f.accounts[1]; // BUY NO @ $0.45 (mint route: taker price $0.55)
    let c = f.accounts[2]; // SELL YES @ $0.58 (own route: $0.58)
    let (yes, no) = (yes_of(&v, f.binary), no_of(&v, f.binary));
    v.execute(&Command::Split {
        account: c,
        market: f.binary,
        shares: 5,
    });
    place(
        &mut v,
        b,
        no,
        SIDE_BUY,
        450_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 2,
    );
    place(
        &mut v,
        c,
        yes,
        SIDE_SELL,
        580_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 3,
    );
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        600_000,
        10,
        1,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                filled_shares: 10,
                ..
            }
        ),
        "{ack:?}"
    );
    // The two trades, in price-priority order over the unified ladder.
    let trades: Vec<&Event> = v
        .journal()
        .iter()
        .filter(|e| matches!(e, Event::TradeExecuted(_)))
        .collect();
    assert_eq!(trades.len(), 2, "one per route: {trades:?}");
    match &trades[0] {
        Event::TradeExecuted(t) => {
            assert_eq!(t.route, Route::Mint);
            assert_eq!(t.taker_price_ticks, 55, "complement of the $0.45 bid");
            assert_eq!(t.maker_price_ticks, 45);
        }
        other => panic!("first fill must be the mint: {other:?}"),
    }
    match &trades[1] {
        Event::TradeExecuted(t) => {
            assert_eq!(t.route, Route::Transfer);
            assert_eq!(t.taker_price_ticks, 58);
        }
        other => panic!("second fill must be the transfer: {other:?}"),
    }
    // A pays $0.55 × 5 + $0.58 × 5 = $5.65 for 10 shares.
    assert_eq!(cash(&v, a), FUND_MICRO - 5_650_000);
    assert_eq!(shares(&v, a, yes), 10);
    assert_eq!(shares(&v, a, no), 0);
    assert_eq!(shares(&v, b, no), 5);
    assert!(v.invariants_hold().is_ok());
}

// ----------------------------------------------------------------------
// TIF semantics
// ----------------------------------------------------------------------

#[test]
fn fok_fak_gtd_semantics() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let b = f.accounts[1];
    let (yes, no) = (yes_of(&v, f.binary), no_of(&v, f.binary));
    // FOK with nothing reachable: rejected, nothing mutated.
    let before_cash = cash(&v, a);
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        600_000,
        5,
        1,
        PredTif::Fok,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: Some(Reject::FokUnfillable),
                ..
            }
        ),
        "{ack:?}"
    );
    assert_eq!(cash(&v, a), before_cash);
    // FOK through the complementary route only.
    place(
        &mut v,
        b,
        no,
        SIDE_BUY,
        450_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 2,
    );
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        600_000,
        5,
        2,
        PredTif::Fok,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                filled_shares: 5,
                resting: false,
                ..
            }
        ),
        "{ack:?}"
    );
    // FAK partial: 5 available, 10 wanted → 5 filled, remainder canceled.
    place(
        &mut v,
        b,
        no,
        SIDE_BUY,
        450_000,
        5,
        2,
        PredTif::Gtc,
        SEED_BASE + 2,
    );
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        600_000,
        10,
        3,
        PredTif::Fak,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                filled_shares: 5,
                resting: false,
                ..
            }
        ),
        "{ack:?}"
    );
    assert_eq!(shares(&v, a, yes), 10);
    // GTD: rests, then expires on the tick sweep.
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        300_000,
        5,
        4,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(ack.order_resting());
    if let PredAck::Order {
        order_id: Some(id), ..
    } = ack
    {
        // Give it an expiry by re-placing with a real GTD order.
        let _ = v.execute(&Command::Cancel {
            account: a,
            order_id: id,
        });
    }
    // A true GTD order: expiration in 2 venue-seconds.
    let expiry = v.clock_ms() + 2_000;
    let maker = acct(SEED_BASE + 1);
    let mut order = SignedOrder::unsigned(
        5,
        maker,
        maker,
        yes,
        SIDE_BUY,
        300_000,
        5,
        0,
        SignatureType::Eoa,
    );
    order.expiration = expiry;
    let ack = v.place(order, PredTif::Gtc, SEED_BASE + 1);
    assert!(ack.order_resting());
    let locked_before = locked_usdc(&v, a);
    assert_eq!(locked_before, 1_500_000);
    for _ in 0..4 {
        v.tick();
    }
    assert_eq!(
        locked_usdc(&v, a),
        0,
        "expiry sweep released the reservation"
    );
    let closed = v.journal().iter().any(|e| {
        matches!(
            e,
            Event::OrderClosed {
                reason: CloseReason::Expired,
                ..
            }
        )
    });
    assert!(closed, "an Expired close must be journaled");
    assert!(v.invariants_hold().is_ok());
}

// ----------------------------------------------------------------------
// Self-trade prevention
// ----------------------------------------------------------------------

#[test]
fn stp_kills_the_taker_on_self_cross() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let yes = yes_of(&v, f.binary);
    v.execute(&Command::Split {
        account: a,
        market: f.binary,
        shares: 5,
    });
    place(
        &mut v,
        a,
        yes,
        SIDE_SELL,
        550_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    let trades_before = v
        .journal()
        .iter()
        .filter(|e| matches!(e, Event::TradeExecuted(_)))
        .count();
    let before_tokens = shares(&v, a, yes);
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        600_000,
        5,
        2,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    assert!(
        matches!(
            ack,
            PredAck::Order {
                rejected: None,
                resting: false,
                filled_shares: 0,
                ..
            }
        ),
        "self-cross must die, not trade: {ack:?}"
    );
    let trades_after = v
        .journal()
        .iter()
        .filter(|e| matches!(e, Event::TradeExecuted(_)))
        .count();
    assert_eq!(trades_before, trades_after);
    assert_eq!(shares(&v, a, yes), before_tokens);
    assert!(v.invariants_hold().is_ok());
}

// ----------------------------------------------------------------------
// Fees
// ----------------------------------------------------------------------

#[test]
fn taker_fees_flow_to_the_venue() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let b = f.accounts[1];
    let yes = yes_of(&v, f.binary);
    v.execute(&Command::Split {
        account: a,
        market: f.binary,
        shares: 5,
    });
    place(
        &mut v,
        a,
        yes,
        SIDE_SELL,
        550_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    let maker = acct(SEED_BASE + 2);
    let order = SignedOrder::unsigned(
        1,
        maker,
        maker,
        yes,
        SIDE_BUY,
        560_000,
        5,
        25,
        SignatureType::Eoa,
    );
    let ack = v.place(order, PredTif::Gtc, SEED_BASE + 2);
    assert!(
        matches!(
            ack,
            PredAck::Order {
                filled_shares: 5,
                ..
            }
        ),
        "{ack:?}"
    );
    // Taker fee: 25 bps of $2.75 = $0.006875 → 6875 µ$ (floor).
    assert_eq!(v.state().fees_collected_micro, 6_875);
    assert_eq!(cash(&v, b), FUND_MICRO - 2_750_000 - 6_875);
    // The identity includes collected fees.
    assert!(v.invariants_hold().is_ok());
}

// ----------------------------------------------------------------------
// Neg-risk: event splits/merges + conversions
// ----------------------------------------------------------------------

#[test]
fn neg_risk_event_split_merge_and_conversions() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let [ma, mb, mc] = [f.event_markets[0], f.event_markets[1], f.event_markets[2]];
    let (yes_a, no_a) = (yes_of(&v, ma), no_of(&v, ma));
    let (yes_b, _no_b) = (yes_of(&v, mb), no_of(&v, mb));
    let (yes_c, _no_c) = (yes_of(&v, mc), no_of(&v, mc));
    // Event split: $5 → 5 YES of every outcome.
    let ack = v.execute(&Command::EventSplit {
        account: a,
        event: f.event,
        shares: 5,
    });
    assert!(matches!(
        ack,
        PredAck::EventSplit {
            shares: 5,
            cost_micro: 5_000_000
        }
    ));
    assert_eq!(shares(&v, a, yes_a), 5);
    assert_eq!(shares(&v, a, yes_b), 5);
    assert_eq!(shares(&v, a, yes_c), 5);
    assert_eq!(shares(&v, a, no_a), 0, "event split mints YES only");
    assert_eq!(vault(&v), 5_000_000);
    // Split market a: $3 → 3 YES_a + 3 NO_a.
    v.execute(&Command::Split {
        account: a,
        market: ma,
        shares: 3,
    });
    assert_eq!(shares(&v, a, no_a), 3);
    // Convert NO_a → YES_b + YES_c (3 shares).
    let ack = v.execute(&Command::ConvertNoToYeses {
        account: a,
        event: f.event,
        outcome: 0,
        shares: 3,
    });
    assert!(matches!(ack, PredAck::Converted { shares: 3 }));
    assert_eq!(shares(&v, a, no_a), 0);
    assert_eq!(shares(&v, a, yes_b), 8);
    assert_eq!(shares(&v, a, yes_c), 8);
    // Convert back: YES_b + YES_c (2 shares) → NO_a.
    let ack = v.execute(&Command::ConvertYesesToNo {
        account: a,
        event: f.event,
        outcome: 0,
        shares: 2,
    });
    assert!(matches!(ack, PredAck::Converted { shares: 2 }));
    assert_eq!(shares(&v, a, no_a), 2);
    assert_eq!(shares(&v, a, yes_b), 6);
    assert_eq!(shares(&v, a, yes_c), 6);
    // Event merge: 5 YES of every outcome → $5.
    let ack = v.execute(&Command::EventMerge {
        account: a,
        event: f.event,
        shares: 5,
    });
    assert!(matches!(
        ack,
        PredAck::EventMerge {
            shares: 5,
            proceeds_micro: 5_000_000
        }
    ));
    // yes_a held 8 (5 from the event split + 3 from the market-a split);
    // merging 5 leaves 3. yes_b / yes_c held 6, leaving 1.
    assert_eq!(shares(&v, a, yes_a), 3);
    assert_eq!(shares(&v, a, yes_b), 1);
    assert_eq!(shares(&v, a, yes_c), 1);
    // Cash: $10k − $5 (event split) − $3 (market split) + $5 (event merge).
    assert_eq!(cash(&v, a), FUND_MICRO - 5_000_000 - 3_000_000 + 5_000_000);
    assert!(v.invariants_hold().is_ok());
}

// ----------------------------------------------------------------------
// Resolution and redemption
// ----------------------------------------------------------------------

#[test]
fn binary_resolution_split_payout_and_redemption() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let b = f.accounts[1];
    let (yes, no) = (yes_of(&v, f.binary), no_of(&v, f.binary));
    // a: splits totalling $10 → 10 YES + 10 NO. b: the same.
    v.execute(&Command::Split {
        account: a,
        market: f.binary,
        shares: 10,
    });
    v.execute(&Command::Split {
        account: b,
        market: f.binary,
        shares: 10,
    });
    assert_eq!(shares(&v, a, yes), 10);
    assert_eq!(shares(&v, a, no), 10);
    assert_eq!(shares(&v, b, yes), 10);
    assert_eq!(shares(&v, b, no), 10);
    // A resting order gets swept by the resolution.
    place(
        &mut v,
        a,
        yes,
        SIDE_SELL,
        990_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    // Resolve 40/60.
    v.resolve_market(f.binary, 400);
    let swept = v.journal().iter().any(|e| {
        matches!(
            e,
            Event::OrderClosed {
                reason: CloseReason::ResolvedSweep,
                ..
            }
        )
    });
    assert!(swept, "resolution sweeps the books");
    // Redeem: a gets 10×$0.40 + 10×$0.60 = $10; b the same.
    let ack = v.execute(&Command::Redeem {
        account: a,
        market: f.binary,
    });
    assert!(matches!(
        ack,
        PredAck::Redeemed {
            proceeds_micro: 10_000_000
        }
    ));
    let ack = v.execute(&Command::Redeem {
        account: b,
        market: f.binary,
    });
    assert!(matches!(
        ack,
        PredAck::Redeemed {
            proceeds_micro: 10_000_000
        }
    ));
    assert_eq!(shares(&v, a, yes), 0);
    assert_eq!(shares(&v, a, no), 0);
    assert_eq!(vault(&v), 0, "everything redeemed → pool empty");
    assert_eq!(cash(&v, a), FUND_MICRO - 10_000_000 + 10_000_000);
    assert!(v.invariants_hold().is_ok());
    // A second redeem is a no-op (nothing left).
    let ack = v.execute(&Command::Redeem {
        account: a,
        market: f.binary,
    });
    assert!(matches!(ack, PredAck::NoOp), "{ack:?}");
}

#[test]
fn neg_risk_resolution_one_winner_takes_all() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let [ma, mb, mc] = [f.event_markets[0], f.event_markets[1], f.event_markets[2]];
    // a event-splits $5 → 5 YES of every outcome; also market-splits b for NO_b.
    v.execute(&Command::EventSplit {
        account: a,
        event: f.event,
        shares: 5,
    });
    v.execute(&Command::Split {
        account: a,
        market: mb,
        shares: 2,
    });
    // a now: YES_a5 YES_b7 YES_c5, NO_b2.
    // Resolve: bob (outcome 1) wins.
    v.resolve_event(f.event, 1);
    // Redeem every market of the event.
    let total: u128 = [ma, mb, mc]
        .iter()
        .map(|&m| {
            match v.execute(&Command::Redeem {
                account: a,
                market: m,
            }) {
                PredAck::Redeemed { proceeds_micro } => proceeds_micro,
                other => panic!("redeem failed: {other:?}"),
            }
        })
        .sum();
    // Market b is "bob wins?" and bob won: YES_b 7 × $1 = $7, NO_b $0.
    // YES_a / YES_c pay $0 (their markets resolved NO — but a holds no NO_a /
    // NO_c, only the worthless YES side). $7 = the $5 event split + the $2
    // market-b split, fully released.
    assert_eq!(total, 7_000_000, "the winning YES of the winning market");
    assert_eq!(vault(&v), 0);
    assert!(v.invariants_hold().is_ok());
}

// ----------------------------------------------------------------------
// Cancel verbs
// ----------------------------------------------------------------------

#[test]
fn cancel_batch_market_all_are_atomic_and_counted() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let (yes, no) = (yes_of(&v, f.binary), no_of(&v, f.binary));
    v.execute(&Command::Split {
        account: a,
        market: f.binary,
        shares: 40,
    });
    let mut ids = Vec::new();
    for i in 0..3_u64 {
        let ack = place(
            &mut v,
            a,
            yes,
            SIDE_BUY,
            300_000 + 10_000 * i,
            5,
            100 + i,
            PredTif::Gtc,
            SEED_BASE + 1,
        );
        if let PredAck::Order {
            order_id: Some(id), ..
        } = ack
        {
            ids.push(id);
        }
        let ack = place(
            &mut v,
            a,
            no,
            SIDE_SELL,
            700_000 - 10_000 * i,
            5,
            200 + i,
            PredTif::Gtc,
            SEED_BASE + 1,
        );
        if let PredAck::Order {
            order_id: Some(id), ..
        } = ack
        {
            ids.push(id);
        }
    }
    assert_eq!(
        v.state()
            .accounts
            .get(&a)
            .map_or(0, |x| x.open_orders.len()),
        6
    );
    // Batch: 4 of the 6.
    let ack = v.execute(&Command::CancelBatch {
        account: a,
        order_ids: ids[..4].to_vec(),
    });
    assert!(
        matches!(
            ack,
            PredAck::OrdersCancelled {
                cancelled: 4,
                requested: 4
            }
        ),
        "{ack:?}"
    );
    assert_eq!(
        v.state()
            .accounts
            .get(&a)
            .map_or(0, |x| x.open_orders.len()),
        2
    );
    // Market: everything on the binary market.
    let ack = v.execute(&Command::CancelMarketOrders {
        account: a,
        market: f.binary,
    });
    assert!(
        matches!(ack, PredAck::MarketOrdersCancelled { cancelled: 2 }),
        "{ack:?}"
    );
    assert_eq!(
        v.state()
            .accounts
            .get(&a)
            .map_or(0, |x| x.open_orders.len()),
        0
    );
    // Rest two on the binary + one on an event market, then cancel-all.
    place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        200_000,
        5,
        300,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    let yes_event_a = yes_of(&v, f.event_markets[0]);
    place(
        &mut v,
        a,
        yes_event_a,
        SIDE_BUY,
        300_000,
        5,
        301,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    let ack = v.execute(&Command::CancelAll { account: a });
    assert!(
        matches!(ack, PredAck::AllCancelled { cancelled: 2 }),
        "{ack:?}"
    );
    assert_eq!(
        v.state()
            .accounts
            .get(&a)
            .map_or(0, |x| x.open_orders.len()),
        0
    );
    assert_eq!(locked_usdc(&v, a), 0);
    assert!(v.invariants_hold().is_ok());
}

// ----------------------------------------------------------------------
// Determinism: replay + shadow
// ----------------------------------------------------------------------

#[test]
fn journal_replay_is_bit_for_bit() {
    let f = fixture();
    let accounts = f.accounts.clone();
    let event_markets = f.event_markets.clone();
    let (binary, event) = (f.binary, f.event);
    let mut v = f.venue;
    scenario(&mut v, &accounts, binary, event, &event_markets);
    let journal: Vec<Event> = v.journal().to_vec();
    let rebuilt = PredState::replay(PredConfig::default(), &journal);
    // Identical money, supply, reservations, and books.
    assert_eq!(rebuilt.vault_micro, v.state().vault_micro);
    assert_eq!(rebuilt.fees_collected_micro, v.state().fees_collected_micro);
    assert_eq!(rebuilt.net_deposited_micro, v.state().net_deposited_micro);
    assert_eq!(rebuilt.next_order_id, v.state().next_order_id);
    assert_eq!(rebuilt.supply, v.state().supply);
    for (id, account) in &v.state().accounts {
        assert_eq!(
            rebuilt.accounts.get(id),
            Some(account),
            "account {id} must replay identically"
        );
    }
    for (token, book) in &v.state().books {
        let other = rebuilt.books.get(token);
        assert!(other.is_some(), "book {token} missing");
        let b2 = other.unwrap_or_else(|| panic!("book missing"));
        assert_eq!(book.bbo(), b2.bbo());
        assert_eq!(book.open_order_count(), b2.open_order_count());
        let ids = |b: &poc_orderbook::LimitOrderBook| {
            b.resting_orders()
                .map(|r| (r.order.id, r.price_ticks, r.visible_lots))
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(book), ids(b2), "book {token} must replay identically");
    }
    // Continue on the rebuilt state: the next command produces the same
    // journal tail.
    let a = accounts[0];
    let yes = yes_of(&v, binary);
    let mut v2 = PredVenue::replay(PredConfig::default(), &journal);
    let cmd = Command::Place {
        order: {
            let mut o =
                SignedOrder::unsigned(777, a, a, yes, SIDE_BUY, 330_000, 5, 0, SignatureType::Eoa);
            o.sign_with(SEED_BASE + 1, false);
            o
        },
        tif: PredTif::Gtc,
    };
    let ack1 = v.execute(&cmd);
    let ack2 = v2.execute(&cmd);
    assert_eq!(ack1, ack2);
    assert_eq!(v.journal().len(), v2.journal().len());
    assert_eq!(v.journal().last(), v2.journal().last());
}

#[test]
fn shadow_mirror_proves_determinism_live() {
    let f = fixture();
    let accounts = f.accounts.clone();
    let event_markets = f.event_markets.clone();
    let (binary, event) = (f.binary, f.event);
    let mut v = f.venue.with_shadow();
    scenario(&mut v, &accounts, binary, event, &event_markets);
    let report = v.shadow_report().unwrap_or_else(|| panic!("shadow"));
    assert_eq!(report.divergences, 0);
    assert!(report.commands_mirrored > 0);
}

/// A deterministic mixed scenario used by the determinism tests.
fn scenario(
    v: &mut PredVenue,
    accounts: &[u64],
    binary: MarketId,
    event: u32,
    event_markets: &[MarketId],
) {
    let a = accounts[0];
    let b = accounts[1];
    let c = accounts[2];
    let (yes, no) = (yes_of(v, binary), no_of(v, binary));
    let [ma, _mb, mc] = [event_markets[0], event_markets[1], event_markets[2]];
    let (yes_a, no_a) = (yes_of(v, ma), no_of(v, ma));
    let yes_c = yes_of(v, mc);
    for who in [a, b, c] {
        v.execute(&Command::Split {
            account: who,
            market: binary,
            shares: 30,
        });
        v.execute(&Command::Split {
            account: who,
            market: ma,
            shares: 30,
        });
    }
    // Resting quotes everywhere.
    place(
        v,
        b,
        yes,
        SIDE_SELL,
        620_000,
        10,
        1,
        PredTif::Gtc,
        SEED_BASE + 2,
    );
    place(
        v,
        b,
        yes,
        SIDE_BUY,
        380_000,
        10,
        2,
        PredTif::Gtc,
        SEED_BASE + 2,
    );
    place(
        v,
        c,
        no,
        SIDE_BUY,
        430_000,
        10,
        3,
        PredTif::Gtc,
        SEED_BASE + 3,
    );
    place(
        v,
        c,
        yes_a,
        SIDE_SELL,
        710_000,
        10,
        4,
        PredTif::Gtc,
        SEED_BASE + 3,
    );
    place(
        v,
        b,
        no_a,
        SIDE_BUY,
        310_000,
        10,
        5,
        PredTif::Gtc,
        SEED_BASE + 2,
    );
    // Takers across all three routes.
    place(
        v,
        a,
        yes,
        SIDE_BUY,
        630_000,
        8,
        11,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    place(
        v,
        a,
        yes,
        SIDE_SELL,
        370_000,
        8,
        12,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    place(
        v,
        a,
        yes_c,
        SIDE_BUY,
        750_000,
        8,
        13,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    // FOK + FAK.
    place(
        v,
        a,
        yes,
        SIDE_BUY,
        700_000,
        5,
        14,
        PredTif::Fok,
        SEED_BASE + 1,
    );
    place(
        v,
        a,
        yes,
        SIDE_BUY,
        700_000,
        5,
        15,
        PredTif::Fak,
        SEED_BASE + 1,
    );
    // Cancels.
    v.execute(&Command::CancelAll { account: a });
    // Conversions and event ops.
    v.execute(&Command::ConvertNoToYeses {
        account: a,
        event,
        outcome: 0,
        shares: 5,
    });
    v.execute(&Command::EventMerge {
        account: a,
        event,
        shares: 2,
    });
    // Fees.
    let maker = acct(SEED_BASE + 1);
    let mut order = SignedOrder::unsigned(
        16,
        maker,
        maker,
        yes,
        SIDE_BUY,
        640_000,
        5,
        30,
        SignatureType::Eoa,
    );
    let _ = v.place(order.clone(), PredTif::Gtc, SEED_BASE + 1);
    order.salt = 17;
    let _ = v.place(order, PredTif::Gtc, SEED_BASE + 1);
}

// ----------------------------------------------------------------------
// Conservation under randomized churn
// ----------------------------------------------------------------------

struct Rng(u64);
impl Rng {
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

#[test]
fn conservation_and_invariants_under_churn() {
    let f = fixture();
    let mut v = f.venue;
    // Deep inventory for every account on every market.
    let all_markets: Vec<MarketId> = std::iter::once(f.binary)
        .chain(f.event_markets.iter().copied())
        .collect();
    for who in &f.accounts {
        for &m in &all_markets {
            v.execute(&Command::Split {
                account: *who,
                market: m,
                shares: 400,
            });
        }
    }
    let yes = yes_of(&v, f.binary);
    let no = no_of(&v, f.binary);
    let yes_a = yes_of(&v, f.event_markets[0]);
    let mut rng = Rng(0xC0FFEE);
    let mut live: Vec<u64> = Vec::new();
    let mut salt = 0_u64;
    for step in 0..4_000_u32 {
        let who = f.accounts[rng.below(4) as usize];
        let pick = rng.below(1000);
        if pick < 620 {
            // A placement on one of four books at a plausible price.
            let (token, side, price) = match rng.below(4) {
                0 => (yes, SIDE_BUY, 250_000 + 10_000 * rng.below(50)),
                1 => (yes, SIDE_SELL, 250_000 + 10_000 * rng.below(50)),
                2 => (no, SIDE_BUY, 250_000 + 10_000 * rng.below(50)),
                _ => (
                    yes_a,
                    if rng.below(2) == 0 {
                        SIDE_BUY
                    } else {
                        SIDE_SELL
                    },
                    250_000 + 10_000 * rng.below(50),
                ),
            };
            salt += 1;
            let tif = if rng.below(10) == 0 {
                PredTif::Fak
            } else {
                PredTif::Gtc
            };
            let seed = SEED_BASE + 1 + rng.below(4);
            let ack = place(
                &mut v,
                who,
                token,
                side,
                price,
                5 + 5 * rng.below(4),
                salt,
                tif,
                seed,
            );
            if let PredAck::Order {
                order_id: Some(id),
                resting: true,
                ..
            } = ack
            {
                live.push(id);
            }
        } else if pick < 760 {
            // Cancel one live order.
            if !live.is_empty() {
                let idx = rng.below(live.len() as u64) as usize;
                let id = live.swap_remove(idx);
                v.execute(&Command::Cancel {
                    account: who,
                    order_id: id,
                });
            }
        } else if pick < 800 {
            v.execute(&Command::CancelAll { account: who });
            live.retain(|id| {
                v.state()
                    .accounts
                    .get(&who)
                    .is_some_and(|a| a.open_orders.contains_key(id))
            });
        } else if pick < 830 {
            // CTF churn.
            let shares = 5 * (1 + rng.below(6));
            match rng.below(3) {
                0 => {
                    v.execute(&Command::Split {
                        account: who,
                        market: f.binary,
                        shares,
                    });
                }
                1 => {
                    v.execute(&Command::Merge {
                        account: who,
                        market: f.binary,
                        shares,
                    });
                }
                _ => {
                    v.execute(&Command::EventSplit {
                        account: who,
                        event: f.event,
                        shares,
                    });
                }
            }
        } else {
            // Splits on event markets keep inventory mixed.
            let m = f.event_markets[rng.below(3) as usize];
            v.execute(&Command::Split {
                account: who,
                market: m,
                shares: 5 * (1 + rng.below(5)),
            });
        }
        if step % 400 == 399 {
            assert!(
                v.invariants_hold().is_ok(),
                "invariant break at step {step}"
            );
        }
    }
    // Final: every resting order still counted, every invariant holds, and
    // the money identity is exact.
    assert!(v.invariants_hold().is_ok());
    let total_cash: u128 = v.state().accounts.values().map(|a| a.cash_micro).sum();
    assert_eq!(
        total_cash + v.state().fees_collected_micro + v.state().vault_micro,
        v.state().net_deposited_micro,
        "money identity after churn"
    );
}

// ----------------------------------------------------------------------
// The WS-style feed
// ----------------------------------------------------------------------

#[test]
fn market_and_user_channels_carry_the_right_messages() {
    let f = fixture();
    let mut v = f.venue;
    let market_sub = v.market_bus_mut().subscribe();
    let user_sub = v.user_bus_mut().subscribe();
    let a = f.accounts[0];
    let b = f.accounts[1];
    let (yes, no) = (yes_of(&v, f.binary), no_of(&v, f.binary));
    // b quotes BUY NO; a splits and quotes SELL YES; a taker crosses both.
    place(
        &mut v,
        b,
        no,
        SIDE_BUY,
        450_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 2,
    );
    v.execute(&Command::Split {
        account: a,
        market: f.binary,
        shares: 5,
    });
    place(
        &mut v,
        a,
        yes,
        SIDE_SELL,
        550_000,
        5,
        1,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    place(
        &mut v,
        b,
        yes,
        SIDE_BUY,
        560_000,
        5,
        2,
        PredTif::Fak,
        SEED_BASE + 2,
    );

    let mut kinds = Vec::new();
    if let Some(sub) = market_sub {
        while let Some(msg) = v.market_bus_mut().poll(sub) {
            kinds.push((msg.kind, msg.market_id, msg.price_ticks, msg.qty_lots));
        }
    }
    // Market channel: trades + book updates only, keyed by token id.
    assert!(kinds.iter().any(|(k, t, p, _)| {
        *k == poc_nex::marketdata::MsgKind::Trade && *t == yes && *p == 55
    }));
    assert!(kinds
        .iter()
        .any(|(k, t, _, _)| { *k == poc_nex::marketdata::MsgKind::Book && *t == no }));
    assert!(kinds
        .iter()
        .any(|(k, t, _, _)| { *k == poc_nex::marketdata::MsgKind::Book && *t == yes }));
    let mut user_msgs = Vec::new();
    if let Some(sub) = user_sub {
        while let Some(msg) = v.user_bus_mut().poll(sub) {
            user_msgs.push((msg.kind, msg.account, msg.order_id, msg.detail));
        }
    }
    // User channel: opens, closes, rejections never broadcast, fills for
    // both legs.
    assert!(user_msgs
        .iter()
        .any(|(k, acct_, _, _)| *k == poc_nex::marketdata::MsgKind::UserOpen && *acct_ == b));
    assert!(user_msgs.iter().any(
        |(k, acct_, _, d)| *k == poc_nex::marketdata::MsgKind::UserFill
            && *acct_ == a
            && *d == poc_nex::marketdata::FILL_MAKER
    ));
    assert!(user_msgs.iter().any(
        |(k, acct_, _, d)| *k == poc_nex::marketdata::MsgKind::UserFill
            && *acct_ == b
            && *d == poc_nex::marketdata::FILL_TAKER
    ));
    assert_eq!(
        user_msgs
            .iter()
            .filter(|(k, _, _, _)| *k == poc_nex::marketdata::MsgKind::UserRejected)
            .count(),
        0
    );
}

// ----------------------------------------------------------------------
// The price/priority sanity of resting books
// ----------------------------------------------------------------------

#[test]
fn resting_pairs_never_carry_a_stale_route() {
    let f = fixture();
    let mut v = f.venue;
    let a = f.accounts[0];
    let b = f.accounts[1];
    let (yes, no) = (yes_of(&v, f.binary), no_of(&v, f.binary));
    // Both sides quote around a fair of $0.60 with the books uncrossed and
    // no resting BUY×BUY / SELL×SELL route left open.
    place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        580_000,
        10,
        1,
        PredTif::Gtc,
        SEED_BASE + 1,
    );
    place(
        &mut v,
        b,
        no,
        SIDE_BUY,
        410_000,
        10,
        1,
        PredTif::Gtc,
        SEED_BASE + 2,
    );
    // $0.58 + $0.41 = $0.99 < $1.00 — no mint route while resting.
    assert!(v.invariants_hold().is_ok());
    // The moment the sum crosses a dollar, an incoming order can mint.
    let ack = place(
        &mut v,
        a,
        yes,
        SIDE_BUY,
        600_000,
        5,
        2,
        PredTif::Fak,
        SEED_BASE + 1,
    );
    // a is self-paired on the own route (a's resting BUY is on YES bids, not
    // asks) — nothing self-trades; the sibling route pairs a's taker with b's
    // BUY NO: $0.60 + $0.41 ≥ $1.00 → mint.
    assert!(
        matches!(
            ack,
            PredAck::Order {
                filled_shares: 5,
                ..
            }
        ),
        "complementary route must fire: {ack:?}"
    );
    assert_eq!(shares(&v, a, yes), 5);
    assert_eq!(shares(&v, b, no), 5);
    assert_eq!(cash(&v, a), FUND_MICRO - 5 * 590_000);
    assert_eq!(cash(&v, b), FUND_MICRO - 5 * 410_000);
    assert!(v.invariants_hold().is_ok());
}
