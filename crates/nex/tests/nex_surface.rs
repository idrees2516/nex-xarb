//! Integration tests for the Nex functionality surface on our engine:
//! the five command verbs, atomic cancel-all semantics, WS-style fan-out,
//! shadow-mode determinism, and startup-by-replay.

use poc_core::{Instrument, PerpMarket, Side};
use poc_engine::EngineConfig;
use poc_nex::{
    MarketDataMsg, MsgKind, NexAck, NexCommand, NexOrder, NexOrderKind, NexReject, NexTif,
    NexVenue, FILL_MAKER, FILL_TAKER, SIDE_BID,
};

/// A venue with BTC-PERP + ETH-PERP registered, oracles primed, and
/// `accounts` funded with 1e9 quote minor each.
fn venue(accounts: u64) -> NexVenue {
    let mut v = NexVenue::new(EngineConfig::default());
    v.register_market(Instrument::Perp(PerpMarket::default()));
    v.register_market(poc_nex::aux_perp_market("ETH-PERP", "ETH"));
    // BTC mark 8_000_000 minor (80_000 ticks, ±10% band → 72k..88k);
    // ETH mark 400_000 minor (4_000 ticks, band → 3.6k..4.4k).
    for (base, price) in [("BTC", 8_000_000_u128), ("ETH", 400_000)] {
        for provider in ["pyth", "chainlink"] {
            v.oracle_update(base, provider, 1_000, price);
        }
    }
    v.tick();
    for account in 1..=accounts {
        v.fund(account, 1_000_000_000);
    }
    v
}

fn place_bid(v: &mut NexVenue, account: u64, market: &str, price: u64, qty: u64) -> u64 {
    let ack = v.execute(&NexCommand::PlaceOrder {
        account,
        order: NexOrder::limit(market, Side::Bid, price, qty),
    });
    match ack {
        NexAck::Order {
            order_id: Some(id),
            resting: true,
            rejected: None,
            ..
        } => id,
        other => panic!("expected resting order, got {other:?}"),
    }
}

// ------------------------------------------------------------------
// The five verbs
// ------------------------------------------------------------------

#[test]
fn place_order_rests_and_reports_id() {
    let mut v = venue(2);
    let ack = v.execute(&NexCommand::PlaceOrder {
        account: 1,
        order: NexOrder::limit("BTC-PERP", Side::Bid, 79_500, 5),
    });
    match ack {
        NexAck::Order {
            order_id: Some(id),
            resting: true,
            filled_lots: 0,
            rejected: None,
        } => assert_eq!(id, 1),
        other => panic!("{other:?}"),
    }
    let (bid, ask) = v.engine().book("BTC-PERP").unwrap().bbo();
    assert_eq!(bid, Some(79_500));
    assert_eq!(ask, None);
}

#[test]
fn crossing_place_fills_and_reports_quantity() {
    let mut v = venue(2);
    place_bid(&mut v, 1, "BTC-PERP", 79_500, 5);
    let ack = v.execute(&NexCommand::PlaceOrder {
        account: 2,
        order: NexOrder::limit("BTC-PERP", Side::Ask, 79_500, 3),
    });
    // Maker bid 5 @ 79,500; taker ask 3 crosses 3 lots.
    match ack {
        NexAck::Order {
            order_id: Some(_),
            resting: false,
            filled_lots: 3,
            rejected: None,
        } => {}
        other => panic!("{other:?}"),
    }
    // The maker still rests with 2 open.
    let book = v.engine().book("BTC-PERP").unwrap();
    assert_eq!(book.best_bid(), Some(79_500));
    assert_eq!(book.best_touch_sizes().0, 2);
}

#[test]
fn post_only_rejection_maps_to_wire_reason() {
    let mut v = venue(2);
    place_bid(&mut v, 1, "BTC-PERP", 79_500, 5);
    let ack = v.execute(&NexCommand::PlaceOrder {
        account: 2,
        order: NexOrder {
            market: "BTC-PERP".into(),
            side: Side::Ask,
            kind: NexOrderKind::Limit {
                price_ticks: 79_500,
            },
            qty_lots: 3,
            tif: NexTif::Gtc,
            post_only: true,
            client_ts: 0,
        },
    });
    assert_eq!(
        ack,
        NexAck::Order {
            order_id: Some(2),
            resting: false,
            filled_lots: 0,
            rejected: Some(NexReject::PostOnlyWouldCross),
        }
    );
}

#[test]
fn cancel_order_single_verb() {
    let mut v = venue(1);
    let id = place_bid(&mut v, 1, "BTC-PERP", 79_500, 5);
    assert_eq!(
        v.execute(&NexCommand::CancelOrder {
            account: 1,
            order_id: id
        }),
        NexAck::OrderCancelled { order_id: id }
    );
    // Unknown id, and foreign ownership, both answer UnknownOrder.
    assert_eq!(
        v.execute(&NexCommand::CancelOrder {
            account: 1,
            order_id: id
        }),
        NexAck::UnknownOrder
    );
}

#[test]
fn cancel_orders_batch_is_atomic_and_counts() {
    let mut v = venue(1);
    let a = place_bid(&mut v, 1, "BTC-PERP", 79_400, 1);
    let b = place_bid(&mut v, 1, "BTC-PERP", 79_500, 1);
    let c = place_bid(&mut v, 1, "ETH-PERP", 3_900, 1);
    // Cancel [a, b, 999_999 (gone), c].
    assert_eq!(
        v.execute(&NexCommand::CancelOrders {
            account: 1,
            order_ids: vec![a, b, 999_999, c],
        }),
        NexAck::OrdersCancelled {
            cancelled: 3,
            requested: 4,
        }
    );
    assert_eq!(v.engine().book("BTC-PERP").unwrap().open_order_count(), 0);
    assert_eq!(v.engine().book("ETH-PERP").unwrap().open_order_count(), 0);
}

#[test]
fn cancel_market_orders_only_touches_that_market() {
    let mut v = venue(1);
    place_bid(&mut v, 1, "BTC-PERP", 79_400, 1);
    place_bid(&mut v, 1, "BTC-PERP", 79_500, 1);
    let eth = place_bid(&mut v, 1, "ETH-PERP", 3_900, 1);
    assert_eq!(
        v.execute(&NexCommand::CancelMarketOrders {
            account: 1,
            market: "BTC-PERP".into(),
        }),
        NexAck::MarketOrdersCancelled { cancelled: 2 }
    );
    assert_eq!(v.engine().book("BTC-PERP").unwrap().open_order_count(), 0);
    // ETH order untouched.
    let book = v.engine().book("ETH-PERP").unwrap();
    assert_eq!(book.open_order_count(), 1);
    assert_eq!(book.best_bid(), Some(3_900));
    assert!(v.engine().book("ETH-PERP").unwrap().get(eth).is_some());
}

#[test]
fn cancel_all_is_atomic_across_markets() {
    let mut v = venue(1);
    for price in [79_400, 79_500, 79_600] {
        place_bid(&mut v, 1, "BTC-PERP", price, 1);
    }
    place_bid(&mut v, 1, "ETH-PERP", 3_900, 1);
    place_bid(&mut v, 1, "ETH-PERP", 3_950, 1);
    // The atomic verb: the ack arrives with the book already clean —
    // Nex's headline fix for the legacy fire-and-forget cancel-all.
    assert_eq!(
        v.execute(&NexCommand::CancelAll { account: 1 }),
        NexAck::AllCancelled { cancelled: 5 }
    );
    assert_eq!(v.engine().book("BTC-PERP").unwrap().open_order_count(), 0);
    assert_eq!(v.engine().book("ETH-PERP").unwrap().open_order_count(), 0);
    // And it is idempotent from clean state.
    assert_eq!(
        v.execute(&NexCommand::CancelAll { account: 1 }),
        NexAck::AllCancelled { cancelled: 0 }
    );
}

#[test]
fn market_order_sweeps_and_ioc_remainder_cancels() {
    let mut v = venue(2);
    place_bid(&mut v, 1, "BTC-PERP", 79_500, 2);
    let ack = v.execute(&NexCommand::PlaceOrder {
        account: 2,
        order: NexOrder::market("BTC-PERP", Side::Ask, 5),
    });
    match ack {
        NexAck::Order {
            filled_lots: 2,
            resting: false,
            rejected: None,
            ..
        } => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(v.engine().book("BTC-PERP").unwrap().open_order_count(), 0);
}

// ------------------------------------------------------------------
// Fan-out (WS semantics)
// ------------------------------------------------------------------

#[test]
fn fanout_carries_user_trades_and_book_updates() {
    let mut v = venue(2);
    let tape = v.market_bus_mut().subscribe().unwrap();
    let user = v.user_bus_mut().subscribe().unwrap();
    place_bid(&mut v, 1, "BTC-PERP", 79_500, 5);
    v.execute(&NexCommand::PlaceOrder {
        account: 2,
        order: NexOrder::limit("BTC-PERP", Side::Ask, 79_500, 3),
    });

    // Market bus: the public tape — trade print + book updates only.
    let mut tape_msgs = Vec::new();
    while let Some(m) = v.market_bus_mut().poll(tape) {
        tape_msgs.push(m);
    }
    let kinds: Vec<MsgKind> = tape_msgs.iter().map(|m| m.kind).collect();
    assert!(kinds.contains(&MsgKind::Book));
    assert!(kinds.contains(&MsgKind::Trade));
    assert!(!kinds.contains(&MsgKind::UserOpen));
    for pair in tape_msgs.windows(2) {
        assert_eq!(pair[1].seq, pair[0].seq + 1);
    }
    let trade = tape_msgs.iter().find(|m| m.kind == MsgKind::Trade).unwrap();
    assert_eq!(trade.side, SIDE_BID);
    assert_eq!(trade.price_ticks, 79_500);
    assert_eq!(trade.qty_lots, 3);

    // User bus: the account-scoped stream — opens, fills, closes; never
    // broadcast on the market bus.
    let mut user_msgs = Vec::new();
    while let Some(m) = v.user_bus_mut().poll(user) {
        user_msgs.push(m);
    }
    let ukinds: Vec<MsgKind> = user_msgs.iter().map(|m| m.kind).collect();
    assert!(ukinds.contains(&MsgKind::UserOpen));
    assert!(ukinds.contains(&MsgKind::UserFill));
    assert!(ukinds.contains(&MsgKind::UserClose));
    for pair in user_msgs.windows(2) {
        assert_eq!(pair[1].seq, pair[0].seq + 1);
    }
    // The taker's close (fully filled) is on the user bus.
    let closes: Vec<_> = user_msgs
        .iter()
        .filter(|m| m.kind == MsgKind::UserClose)
        .collect();
    assert_eq!(closes.len(), 1);
    assert_eq!(closes[0].detail, poc_nex::CLOSE_FILLED);
    assert_eq!(closes[0].account, 2);
    // Both fill legs exist: one taker, one maker.
    let fills: Vec<_> = user_msgs
        .iter()
        .filter(|m| m.kind == MsgKind::UserFill)
        .collect();
    assert_eq!(fills.len(), 2);
    assert!(fills
        .iter()
        .any(|m| m.detail == FILL_TAKER && m.account == 2));
    assert!(fills
        .iter()
        .any(|m| m.detail == FILL_MAKER && m.account == 1));
}

#[test]
fn slow_reader_never_blocks_the_writer() {
    let mut v = venue(2);
    let sleepy_tape = v.market_bus_mut().subscribe().unwrap();
    let sleepy_user = v.user_bus_mut().subscribe().unwrap();
    let eager_tape = v.market_bus_mut().subscribe().unwrap();
    let eager_user = v.user_bus_mut().subscribe().unwrap();

    // Sleepy never polls; the writer keeps placing orders without stalling.
    for i in 0..100_u64 {
        place_bid(&mut v, 1, "BTC-PERP", 78_000 + i, 1);
    }
    assert_eq!(v.market_bus().subscribers(), 2);
    assert_eq!(v.user_bus().subscribers(), 2);
    assert_eq!(v.market_bus().overruns(sleepy_tape), 0); // ring 4096
    assert_eq!(v.user_bus().overruns(sleepy_user), 0);
    // Eager sees everything in order on both channels.
    {
        let bus = v.market_bus_mut();
        let mut last_seq: Option<u64> = None;
        while let Some(m) = bus.poll(eager_tape) {
            assert!(last_seq.map_or(true, |l| m.seq > l));
            last_seq = Some(m.seq);
        }
        assert!(last_seq.is_some());
    }
    {
        let bus = v.user_bus_mut();
        let mut last_seq: Option<u64> = None;
        while let Some(m) = bus.poll(eager_user) {
            assert!(last_seq.map_or(true, |l| m.seq > l));
            last_seq = Some(m.seq);
        }
        assert!(last_seq.is_some());
    }
    // Sleepy's backlog is intact too (nothing was lost — no overrun).
    assert!(v.market_bus().backlog(sleepy_tape) > 0);
    assert!(v.user_bus().backlog(sleepy_user) > 0);
}

#[test]
fn ring_overrun_flags_the_laggard_not_the_writer() {
    use poc_nex::MarketDataBus;
    let mut bus = MarketDataBus::new(4); // capacity rounded to 4
    let sub = bus.subscribe().unwrap();
    for i in 0..10_u64 {
        bus.publish(MarketDataMsg::book(0, Some(i), Some(i + 1), 0));
    }
    // 10 published, 4 buffered: 6 overruns, and the writer never waited.
    assert_eq!(bus.overruns(sub), 6);
    // The surviving messages are the newest four, with intact seqs.
    let mut seen = Vec::new();
    while let Some(m) = bus.poll(sub) {
        seen.push(m.seq);
    }
    assert_eq!(seen, vec![6, 7, 8, 9]);
    // Gap detection: reader sees seq jumped from nothing to 6 → it knows
    // it missed 0..6.
    assert_eq!(seen.first(), Some(&6));
}

// ------------------------------------------------------------------
// Shadow mode (determinism proof)
// ------------------------------------------------------------------

#[test]
fn shadow_mirror_stays_bit_for_bit_identical() {
    let mut v = venue(4).with_shadow();
    // Churn: places, crosses, cancels of every verb.
    let mut ids = Vec::new();
    for i in 0..50_u64 {
        let id = place_bid(
            &mut v,
            1 + (i % 4),
            "BTC-PERP",
            78_000 + (i % 500),
            1 + i % 3,
        );
        ids.push(id);
        if i % 3 == 0 {
            place_bid(&mut v, 1 + (i % 4), "ETH-PERP", 3_800 + (i % 100), 2);
        }
        if i % 5 == 0 && i > 0 {
            v.execute(&NexCommand::CancelOrder {
                account: 1 + (i % 4),
                order_id: ids[(i / 5) as usize],
            });
        }
        if i % 7 == 0 {
            v.execute(&NexCommand::CancelMarketOrders {
                account: 2,
                market: "ETH-PERP".into(),
            });
        }
    }
    v.execute(&NexCommand::CancelAll { account: 3 });
    let report = v.shadow_report().expect("shadow armed");
    assert_eq!(report.divergences, 0);
    assert!(report.commands_mirrored > 0);
    assert_eq!(v.shadow_divergences(), 0);
}

#[test]
fn replay_rebuilds_the_identical_journal() {
    let mut v = venue(2);
    for i in 0..20_u64 {
        place_bid(&mut v, 1, "BTC-PERP", 78_000 + i, 1);
    }
    v.execute(&NexCommand::PlaceOrder {
        account: 2,
        order: NexOrder::limit("BTC-PERP", Side::Ask, 78_010, 5),
    });
    v.execute(&NexCommand::CancelAll { account: 1 });
    let journal = v.journal().to_vec();

    // Startup path: rebuild from the journal, state identical.
    let mut rebuilt = NexVenue::replay(EngineConfig::default(), &journal);
    assert_eq!(rebuilt.journal().len(), journal.len());
    // The rebuilt venue behaves identically: place on the same config.
    let ack = rebuilt.execute(&NexCommand::PlaceOrder {
        account: 1,
        order: NexOrder::limit("BTC-PERP", Side::Bid, 79_000, 1),
    });
    assert!(ack.order_resting());
    // And the market ids survived the rebuild.
    assert_eq!(rebuilt.market_id("BTC-PERP"), v.market_id("BTC-PERP"));
}

// ------------------------------------------------------------------
// Rejections map cleanly
// ------------------------------------------------------------------

#[test]
fn unknown_market_and_account_rejections() {
    let mut v = venue(1);
    assert_eq!(
        v.execute(&NexCommand::PlaceOrder {
            account: 1,
            order: NexOrder::limit("NOPE-PERP", Side::Bid, 100, 1),
        }),
        NexAck::Order {
            order_id: Some(1),
            resting: false,
            filled_lots: 0,
            rejected: Some(NexReject::UnknownMarket),
        }
    );
    assert_eq!(
        v.execute(&NexCommand::PlaceOrder {
            account: 77,
            order: NexOrder::limit("BTC-PERP", Side::Bid, 100, 1),
        }),
        NexAck::Order {
            order_id: Some(2),
            resting: false,
            filled_lots: 0,
            rejected: Some(NexReject::UnknownAccount),
        }
    );
}

#[test]
fn stats_record_every_verb() {
    let mut v = venue(1);
    let id = place_bid(&mut v, 1, "BTC-PERP", 79_500, 1);
    place_bid(&mut v, 1, "ETH-PERP", 3_900, 1);
    v.execute(&NexCommand::CancelOrder {
        account: 1,
        order_id: id,
    });
    v.execute(&NexCommand::CancelOrders {
        account: 1,
        order_ids: vec![id],
    });
    v.execute(&NexCommand::CancelMarketOrders {
        account: 1,
        market: "ETH-PERP".into(),
    });
    v.execute(&NexCommand::CancelAll { account: 1 });
    let s = v.stats();
    assert_eq!(s.place.count(), 2);
    assert_eq!(s.cancel.count(), 1);
    assert_eq!(s.cancel_orders.count(), 1);
    assert_eq!(s.cancel_market.count(), 1);
    assert_eq!(s.cancel_all.count(), 1);
    assert_eq!(s.commands, 6);
    assert!(s.fanout > 0);
    // Latencies are sane ns-scale numbers (not zero, not seconds).
    for h in [
        &s.place,
        &s.cancel,
        &s.cancel_orders,
        &s.cancel_market,
        &s.cancel_all,
    ] {
        assert!(h.p50() > 0);
        assert!(h.p99() >= h.p50());
        assert!(h.max() < 10_000_000_000, "unreasonable: {:?}", h.max());
    }
}
