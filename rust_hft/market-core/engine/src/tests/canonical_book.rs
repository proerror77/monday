use super::*;
use crate::dataflow::{EventIngester, IngestionConfig};
use crate::execution_worker::ControlCommand;
use crate::feed_validity::FeedValidity;
use hft_core::{
    AccountId, DecimalStep, ExchangeEventTimestamp, InstrumentPrecision, LocalReceiveTimestamp,
    LotQty, MarketDataTimestamps, Price, Quantity, Side, Symbol, VenueId, VenueSymbol,
};
use ports::{BookLevel, BookUpdate, ExecutionEvent, MarketEvent, MarketSnapshot, Trade};
use rust_decimal::Decimal;
use std::collections::HashSet;
use std::str::FromStr;
use tokio::sync::mpsc;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid test decimal")
}

fn lvl(price: &str, qty: &str) -> BookLevel {
    BookLevel {
        price: Price(dec(price)),
        quantity: Quantity(dec(qty)),
    }
}

fn live_timestamps(ts: u64) -> MarketDataTimestamps {
    MarketDataTimestamps {
        exchange_event: Some(ExchangeEventTimestamp::new(ts)),
        exchange_trade: None,
        local_receive: Some(LocalReceiveTimestamp::new(ts)),
        exchange_publish: None,
    }
}

fn precision(tick: &str, lot: &str) -> InstrumentPrecision {
    InstrumentPrecision::new(
        DecimalStep::from_str_exact(tick).unwrap(),
        DecimalStep::from_str_exact(lot).unwrap(),
        LotQty::from_lots(1),
        None,
        Decimal::ZERO,
        None,
    )
    .unwrap()
}

fn admit_resting_order(
    engine: &mut Engine,
    venue: VenueId,
    symbol: &str,
    order_id: &str,
    client_id: &str,
    price: Decimal,
    ts: u64,
) {
    let mut intent = test_intent();
    intent.symbol = Symbol::new(symbol);
    intent.target_venue = Some(venue);
    intent.price = Some(Price(price));
    intent.quantity = Quantity(Decimal::ONE);
    intent.time_in_force = hft_core::TimeInForce::GTC;
    intent.strategy_id = "p0-2-test".to_string();
    let envelope = OrderIntentEnvelope::new(intent, OrderIntentLifecycle::default())
        .with_client_order_id(client_id.to_string())
        .with_account_id(AccountId("acct-p0-2".to_string()));
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope,
            timestamp_us: ts,
        })
        .unwrap();
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: hft_core::OrderId(order_id.to_string()),
            client_order_id: Some(client_id.to_string()),
            account_id: Some(AccountId("acct-p0-2".to_string())),
            symbol: Symbol::new(symbol),
            side: Side::Buy,
            quantity: Quantity(Decimal::ONE),
            requested_price: Some(Price(price)),
            arrival_price: Some(Price(price)),
            timestamp: ts,
            venue: Some(venue),
            strategy_id: "p0-2-test".to_string(),
        })
        .unwrap();
}

fn engine_with_ledger_and_ctrl() -> (
    Engine,
    EventIngester,
    mpsc::UnboundedReceiver<ControlCommand>,
) {
    let mut engine = Engine::new(EngineConfig::default());
    engine.account_ledger = AccountLedger::with_cash_balance(Decimal::from(100_000));
    engine
        .account_ledger
        .confirm_exchange_readback(&HashSet::new(), &HashSet::new(), now_micros())
        .unwrap();
    let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
    engine.set_execution_control_sender(ctrl_tx);
    let (ingester, consumer) = EventIngester::new(IngestionConfig::default());
    engine.register_event_consumer(consumer);
    (engine, ingester, ctrl_rx)
}

#[test]
fn sub_1e6_altcoin_prices_round_trip_with_registered_precision_and_fallback() {
    let venue = VenueId::BINANCE_FUTURES;
    let pepecoin = Symbol::new("PEPEUSDT");
    let microcoin = Symbol::new("MICROUSDT");
    let pepe_key = VenueSymbol::new(venue, pepecoin.clone());
    let micro_key = VenueSymbol::new(venue, microcoin.clone());
    let now = now_micros();

    let mut agg = AggregationEngine::new();
    agg.register_instrument_precision(pepe_key.clone(), precision("0.00000001", "1"));

    let mut out = Vec::new();
    // 1) Registered InstrumentPrecision -> TickPrice/LotQty backed, zero 6-dp truncation.
    agg.process_market_event_into(
        MarketEvent::Snapshot(MarketSnapshot {
            symbol: pepecoin.clone(),
            timestamp: now,
            bids: vec![lvl("0.00000012", "5000000"), lvl("0.00000011", "8000000")],
            asks: vec![lvl("0.00000013", "4000000"), lvl("0.00000014", "9000000")],
            sequence: 10,
            source_venue: Some(venue),
            timestamps: live_timestamps(now),
            provider_identity: None,
            is_synthetic: false,
        }),
        &mut out,
    );
    assert!(
        agg.is_canonical_book_tick_lot(&pepe_key),
        "registered InstrumentPrecision must back CanonicalDepthBook with TickPrice/LotQty"
    );

    // 2) Unregistered symbol -> exact high-scale Decimal fallback (even 12 decimal places!).
    agg.process_market_event_into(
        MarketEvent::Snapshot(MarketSnapshot {
            symbol: microcoin.clone(),
            timestamp: now,
            bids: vec![lvl("0.00000012", "250.5"), lvl("0.000000000012", "100")],
            asks: vec![lvl("0.00000013", "350.25"), lvl("0.000000000013", "200")],
            sequence: 20,
            source_venue: Some(venue),
            timestamps: live_timestamps(now),
            provider_identity: None,
            is_synthetic: false,
        }),
        &mut out,
    );
    assert!(!agg.is_canonical_book_tick_lot(&micro_key));

    let view = agg.build_market_view();

    // Verify exact round-trip for TickLot-backed PEPEUSDT.
    assert_eq!(
        view.get_best_bid_for_venue(&pepe_key),
        Some((Price(dec("0.00000012")), Quantity(dec("5000000"))))
    );
    assert_eq!(
        view.get_best_ask_for_venue(&pepe_key),
        Some((Price(dec("0.00000013")), Quantity(dec("4000000"))))
    );
    assert_eq!(
        view.get_mid_price_for_venue(&pepe_key),
        Some(Price(dec("0.000000125")))
    );
    assert_eq!(
        view.get_spread_bps_for_venue(&pepe_key),
        Some(hft_core::Bps(dec("800")))
    );

    // Verify exact round-trip for ExactDecimal fallback MICROUSDT (including 12-dp level!).
    let micro_book = view.get_orderbook(&micro_key).expect("fallback book");
    assert_eq!(micro_book.bid_prices[0], Price(dec("0.00000012")));
    assert_eq!(micro_book.bid_prices[1], Price(dec("0.000000000012")));
    assert_eq!(micro_book.ask_prices[0], Price(dec("0.000000000013")));
    assert_eq!(micro_book.ask_prices[1], Price(dec("0.00000013")));

    // Verify Engine::register_instrument_precision wires cleanly and preserves execution_price_reference.
    let mut engine = Engine::new(EngineConfig::default());
    engine.register_instrument_precision(pepe_key.clone(), precision("0.00000001", "1"));
    let (mut ingester, consumer) = EventIngester::new(IngestionConfig::default());
    engine.register_event_consumer(consumer);
    // Capture timestamp after Engine/queue initialization so slow CI runners never trip
    // `IngestionConfig::default().stale_threshold_us` (3000 us).
    let engine_now = now_micros();
    ingester
        .ingest(MarketEvent::Snapshot(MarketSnapshot {
            symbol: pepecoin.clone(),
            timestamp: engine_now,
            bids: vec![lvl("0.00000012", "1000")],
            asks: vec![lvl("0.00000013", "2000")],
            sequence: 1,
            source_venue: Some(venue),
            timestamps: live_timestamps(engine_now),
            provider_identity: None,
            is_synthetic: false,
        }))
        .unwrap();
    engine.tick().unwrap();
    let engine_view = engine.get_market_view();
    assert_eq!(
        engine_view.get_best_bid_for_venue(&pepe_key),
        Some((Price(dec("0.00000012")), Quantity(dec("1000"))))
    );
    assert_eq!(
        engine_view.get_best_ask_for_venue(&pepe_key),
        Some((Price(dec("0.00000013")), Quantity(dec("2000"))))
    );
    let buy_intent = OrderIntent {
        symbol: pepecoin,
        asset_class: hft_core::AssetClass::Crypto,
        product_type: hft_core::ProductType::Perp,
        compliance_context: hft_core::ComplianceContext::default(),
        side: Side::Buy,
        quantity: Quantity(dec("100")),
        order_type: OrderType::Limit,
        price: Some(Price(dec("0.00000013"))),
        time_in_force: hft_core::TimeInForce::IOC,
        strategy_id: "test".to_string(),
        target_venue: Some(venue),
    };
    let reference = engine_view
        .execution_price_reference(&buy_intent)
        .expect("sub-1e-6 execution price reference must not truncate to zero");
    assert_eq!(reference.price, Price(dec("0.00000013")));
}

#[test]
fn non_self_crossing_bid_jump_and_ask_drop_evict_stale_opposite_levels_in_both_modes() {
    for register_prec in [false, true] {
        let (mut engine, mut ingester, mut ctrl_rx) = engine_with_ledger_and_ctrl();
        let venue = VenueId::BYBIT_LINEAR;
        let symbol = Symbol::new("BTCUSDT");
        let key = VenueSymbol::new(venue, symbol.clone());
        if register_prec {
            engine.register_instrument_precision(key.clone(), precision("0.5", "0.1"));
        }
        let now = now_micros();

        // Seed uncrossed multi-level book: bids [98, 99, 100], asks [101, 102, 105].
        ingester
            .ingest(MarketEvent::Snapshot(MarketSnapshot {
                symbol: symbol.clone(),
                timestamp: now,
                bids: vec![lvl("100", "5"), lvl("99", "4"), lvl("98", "3")],
                asks: vec![lvl("101", "5"), lvl("102", "4"), lvl("105", "3")],
                sequence: 10,
                source_venue: Some(venue),
                timestamps: live_timestamps(now),
                provider_identity: None,
                is_synthetic: false,
            }))
            .unwrap();
        engine.tick().unwrap();
        assert_eq!(engine.feed_validity().state(&key), FeedValidity::Valid);
        assert_eq!(
            engine.aggregation_engine.is_canonical_book_tick_lot(&key),
            register_prec
        );

        // 1) Aggressive non-self-crossing bid jump to 103 above stale asks 101 & 102 -> evicts 101 & 102.
        ingester
            .ingest(MarketEvent::Update(BookUpdate {
                symbol: symbol.clone(),
                timestamp: now + 100,
                bids: vec![lvl("103", "6")],
                asks: vec![],
                first_sequence: Some(11),
                sequence: 11,
                is_snapshot: false,
                source_venue: Some(venue),
                timestamps: live_timestamps(now + 100),
                is_synthetic: false,
            }))
            .unwrap();
        engine.tick().unwrap();

        assert_eq!(engine.feed_validity().state(&key), FeedValidity::Valid);
        assert!(ctrl_rx.try_recv().is_err());
        let book = engine
            .get_market_view()
            .get_orderbook(&key)
            .unwrap()
            .clone();
        assert!(!book.is_crossed());
        assert_eq!(book.bid_prices[0], Price(dec("103")));
        assert_eq!(book.ask_prices.as_slice(), &[Price(dec("105"))]);

        // 2) Aggressive non-self-crossing ask drop to 99 below stale bids 103, 100, 99 -> evicts 103, 100, 99.
        ingester
            .ingest(MarketEvent::Update(BookUpdate {
                symbol: symbol.clone(),
                timestamp: now + 200,
                bids: vec![],
                asks: vec![lvl("99", "7")],
                first_sequence: Some(12),
                sequence: 12,
                is_snapshot: false,
                source_venue: Some(venue),
                timestamps: live_timestamps(now + 200),
                is_synthetic: false,
            }))
            .unwrap();
        engine.tick().unwrap();

        assert_eq!(engine.feed_validity().state(&key), FeedValidity::Valid);
        assert!(ctrl_rx.try_recv().is_err());
        let book = engine
            .get_market_view()
            .get_orderbook(&key)
            .unwrap()
            .clone();
        assert!(!book.is_crossed());
        assert_eq!(book.bid_prices.as_slice(), &[Price(dec("98"))]);
        assert_eq!(
            book.ask_prices.as_slice(),
            &[Price(dec("99")), Price(dec("105"))]
        );
    }
}

#[test]
fn self_crossing_wire_batch_refuses_eviction_and_triggers_crossed_cancel_all() {
    for register_prec in [false, true] {
        let (mut engine, mut ingester, mut ctrl_rx) = engine_with_ledger_and_ctrl();
        let venue = VenueId::BYBIT_LINEAR;
        let symbol = Symbol::new("ETHUSDT");
        let key = VenueSymbol::new(venue, symbol.clone());
        if register_prec {
            engine.register_instrument_precision(key.clone(), precision("0.1", "0.1"));
        }
        let now = now_micros();

        ingester
            .ingest(MarketEvent::Snapshot(MarketSnapshot {
                symbol: symbol.clone(),
                timestamp: now,
                bids: vec![lvl("100", "5")],
                asks: vec![lvl("106", "5")],
                sequence: 1,
                source_venue: Some(venue),
                timestamps: live_timestamps(now),
                provider_identity: None,
                is_synthetic: false,
            }))
            .unwrap();
        engine.tick().unwrap();
        assert_eq!(engine.feed_validity().state(&key), FeedValidity::Valid);

        admit_resting_order(
            &mut engine,
            venue,
            "ETHUSDT",
            "ord-sc-1",
            "cid-sc-1",
            dec("99"),
            now,
        );

        // Self-crossing wire batch: bids [105] and asks [104] in the SAME update.
        ingester
            .ingest(MarketEvent::Update(BookUpdate {
                symbol: symbol.clone(),
                timestamp: now + 100,
                bids: vec![lvl("105", "4")],
                asks: vec![lvl("104", "3")],
                first_sequence: Some(2),
                sequence: 2,
                is_snapshot: false,
                source_venue: Some(venue),
                timestamps: live_timestamps(now + 100),
                is_synthetic: false,
            }))
            .unwrap();
        engine.tick().unwrap();

        assert!(
            matches!(
                engine.feed_validity().state(&key),
                FeedValidity::Crossed { .. }
            ),
            "self-crossing wire batch (register_prec={register_prec}) must trip FeedValidity::Crossed"
        );
        assert!(engine.aggregation_engine.is_canonical_book_crossed(&key));
        match ctrl_rx.try_recv().expect("sync cancel-all emitted") {
            ControlCommand::CancelOrders { targets, .. } => {
                assert_eq!(targets.len(), 1);
                assert_eq!(
                    targets[0].order_id,
                    hft_core::OrderId("ord-sc-1".to_string())
                );
            }
            other => panic!("expected CancelOrders on self-crossing delta, got {other:?}"),
        }
    }
}

#[test]
fn crossed_snapshot_trips_feed_validity_crossed_and_does_not_auto_heal_via_eviction() {
    let (mut engine, mut ingester, mut ctrl_rx) = engine_with_ledger_and_ctrl();
    let venue = VenueId::BYBIT_LINEAR;
    let symbol = Symbol::new("SOLUSDT");
    let key = VenueSymbol::new(venue, symbol.clone());
    let now = now_micros();

    ingester
        .ingest(MarketEvent::Snapshot(MarketSnapshot {
            symbol: symbol.clone(),
            timestamp: now,
            bids: vec![lvl("100", "2")],
            asks: vec![lvl("101", "2")],
            sequence: 1,
            source_venue: Some(venue),
            timestamps: live_timestamps(now),
            provider_identity: None,
            is_synthetic: false,
        }))
        .unwrap();
    engine.tick().unwrap();
    admit_resting_order(
        &mut engine,
        venue,
        "SOLUSDT",
        "ord-snap-1",
        "cid-snap-1",
        dec("99"),
        now,
    );

    // Crossed Snapshot (bid=105, ask=104) must trip Crossed + sync cancel-all.
    ingester
        .ingest(MarketEvent::Snapshot(MarketSnapshot {
            symbol: symbol.clone(),
            timestamp: now + 100,
            bids: vec![lvl("105", "2")],
            asks: vec![lvl("104", "2")],
            sequence: 2,
            source_venue: Some(venue),
            timestamps: live_timestamps(now + 100),
            provider_identity: None,
            is_synthetic: false,
        }))
        .unwrap();
    engine.tick().unwrap();

    assert!(matches!(
        engine.feed_validity().state(&key),
        FeedValidity::Crossed { .. }
    ));
    assert!(matches!(
        ctrl_rx.try_recv(),
        Ok(ControlCommand::CancelOrders { .. })
    ));

    // A subsequent one-sided aggressive bid delta MUST NOT mask an already-crossed book via eviction.
    ingester
        .ingest(MarketEvent::Update(BookUpdate {
            symbol: symbol.clone(),
            timestamp: now + 200,
            bids: vec![lvl("106", "1")],
            asks: vec![],
            first_sequence: Some(3),
            sequence: 3,
            is_snapshot: false,
            source_venue: Some(venue),
            timestamps: live_timestamps(now + 200),
            is_synthetic: false,
        }))
        .unwrap();
    engine.tick().unwrap();
    assert!(
        matches!(
            engine.feed_validity().state(&key),
            FeedValidity::Crossed { .. }
        ),
        "already-crossed book must not auto-heal via opposite-side eviction"
    );

    // A clean uncrossed Snapshot recovers cleanly to Valid.
    ingester
        .ingest(MarketEvent::Snapshot(MarketSnapshot {
            symbol,
            timestamp: now + 300,
            bids: vec![lvl("104", "2")],
            asks: vec![lvl("105", "2")],
            sequence: 4,
            source_venue: Some(venue),
            timestamps: live_timestamps(now + 300),
            provider_identity: None,
            is_synthetic: false,
        }))
        .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.feed_validity().state(&key), FeedValidity::Valid);
}

#[test]
fn dirty_book_levels_and_dirty_trades_are_rejected_fail_closed() {
    let venue = VenueId::BINANCE_FUTURES;
    let symbol = Symbol::new("DOGEUSDT");
    let key = VenueSymbol::new(venue, symbol.clone());
    let now = now_micros();

    let mut agg = AggregationEngine::new();
    agg.register_instrument_precision(key.clone(), precision("0.0001", "1"));
    let mut out = Vec::new();

    // Snapshot with dirty levels (zero price, negative price, zero qty, negative qty) alongside valid levels.
    agg.process_market_event_into(
        MarketEvent::Snapshot(MarketSnapshot {
            symbol: symbol.clone(),
            timestamp: now,
            bids: vec![
                lvl("0", "10"),
                lvl("-0.1000", "10"),
                lvl("0.1000", "0"),
                lvl("0.1000", "-5"),
                lvl("0.1000", "15"),
            ],
            asks: vec![lvl("0", "10"), lvl("0.1005", "-1"), lvl("0.1005", "20")],
            sequence: 1,
            source_venue: Some(venue),
            timestamps: live_timestamps(now),
            provider_identity: None,
            is_synthetic: false,
        }),
        &mut out,
    );
    let book = agg.orderbooks.get(&key).expect("valid levels retained");
    assert_eq!(book.bid_prices.as_slice(), &[Price(dec("0.1000"))]);
    assert_eq!(book.bid_quantities.as_slice(), &[Quantity(dec("15"))]);
    assert_eq!(book.ask_prices.as_slice(), &[Price(dec("0.1005"))]);
    assert_eq!(book.ask_quantities.as_slice(), &[Quantity(dec("20"))]);

    // Update with dirty levels must not panic, mutate valid levels, or insert zero/negative prices.
    agg.process_market_event_into(
        MarketEvent::Update(BookUpdate {
            symbol: symbol.clone(),
            timestamp: now + 100,
            bids: vec![lvl("0", "5"), lvl("-1", "5"), lvl("0.1000", "-2")],
            asks: vec![lvl("0", "5"), lvl("0.1005", "-3")],
            first_sequence: Some(2),
            sequence: 2,
            is_snapshot: false,
            source_venue: Some(venue),
            timestamps: live_timestamps(now + 100),
            is_synthetic: false,
        }),
        &mut out,
    );
    let book = agg.orderbooks.get(&key).expect("book remains intact");
    assert_eq!(book.bid_prices.as_slice(), &[Price(dec("0.1000"))]);
    assert_eq!(book.bid_quantities.as_slice(), &[Quantity(dec("15"))]);
    assert_eq!(book.ask_prices.as_slice(), &[Price(dec("0.1005"))]);
    assert_eq!(book.ask_quantities.as_slice(), &[Quantity(dec("20"))]);

    // Dirty Trade prints (price <= 0 or qty <= 0) must be dropped before BarBuilder and output_events.
    out.clear();
    for (p, q, id) in [
        ("0", "10", "bad-zero-px"),
        ("-0.1", "10", "bad-neg-px"),
        ("0.1", "0", "bad-zero-qty"),
        ("0.1", "-5", "bad-neg-qty"),
    ] {
        agg.process_market_event_into(
            MarketEvent::Trade(Trade {
                symbol: symbol.clone(),
                timestamp: now + 200,
                price: Price(dec(p)),
                quantity: Quantity(dec(q)),
                side: Side::Buy,
                trade_id: id.to_string(),
                source_venue: Some(venue),
                timestamps: live_timestamps(now + 200),
                aggregate: None,
            }),
            &mut out,
        );
    }
    assert!(
        out.is_empty(),
        "dirty trades must not be forwarded to strategies"
    );
    assert!(
        agg.bar_builders.is_empty(),
        "dirty trades must not initialize or pollute BarBuilder"
    );

    // Valid Trade print still flows cleanly into BarBuilder and output_events.
    agg.process_market_event_into(
        MarketEvent::Trade(Trade {
            symbol: symbol.clone(),
            timestamp: now + 300,
            price: Price(dec("0.1002")),
            quantity: Quantity(dec("25")),
            side: Side::Buy,
            trade_id: "good-1".to_string(),
            source_venue: Some(venue),
            timestamps: live_timestamps(now + 300),
            aggregate: None,
        }),
        &mut out,
    );
    assert_eq!(out.len(), 1);
    let builder = agg
        .bar_builders
        .get(&(symbol, 60_000))
        .expect("valid trade creates bar");
    assert_eq!(builder.trade_count, 1);
    assert_eq!(builder.close, Some(Price(dec("0.1002"))));
}

#[test]
fn same_batch_insert_and_cancel_is_not_false_self_cross_and_off_grid_promotes_cleanly() {
    let venue = VenueId::BINANCE_FUTURES;
    let symbol = Symbol::new("AVAXUSDT");
    let key = VenueSymbol::new(venue, symbol.clone());
    let now = now_micros();

    let mut agg = AggregationEngine::new();
    agg.register_instrument_precision(key.clone(), precision("0.01", "0.1"));
    let mut out = Vec::new();

    agg.process_market_event_into(
        MarketEvent::Snapshot(MarketSnapshot {
            symbol: symbol.clone(),
            timestamp: now,
            bids: vec![lvl("20.00", "5.0")],
            asks: vec![lvl("20.05", "5.0")],
            sequence: 1,
            source_venue: Some(venue),
            timestamps: live_timestamps(now),
            provider_identity: None,
            is_synthetic: false,
        }),
        &mut out,
    );
    assert!(agg.is_canonical_book_tick_lot(&key));

    // Same batch adds bid 20.10 then cancels bid 20.10 in wire order, while adding ask 20.04 -> not self-crossing!
    agg.process_market_event_into(
        MarketEvent::Update(BookUpdate {
            symbol: symbol.clone(),
            timestamp: now + 100,
            bids: vec![lvl("20.10", "3.0"), lvl("20.10", "0")],
            asks: vec![lvl("20.04", "2.0")],
            first_sequence: Some(2),
            sequence: 2,
            is_snapshot: false,
            source_venue: Some(venue),
            timestamps: live_timestamps(now + 100),
            is_synthetic: false,
        }),
        &mut out,
    );
    assert!(!agg.is_canonical_book_crossed(&key));
    let book = agg.orderbooks.get(&key).unwrap();
    assert_eq!(book.bid_prices.as_slice(), &[Price(dec("20.00"))]);
    assert_eq!(
        book.ask_prices.as_slice(),
        &[Price(dec("20.04")), Price(dec("20.05"))]
    );

    // Off-grid price (0.005 step when tick_size=0.01) atomically promotes TickLot -> ExactDecimal
    // without losing existing levels or truncating precision.
    agg.process_market_event_into(
        MarketEvent::Update(BookUpdate {
            symbol,
            timestamp: now + 200,
            bids: vec![lvl("20.005", "1.5")],
            asks: vec![],
            first_sequence: Some(3),
            sequence: 3,
            is_snapshot: false,
            source_venue: Some(venue),
            timestamps: live_timestamps(now + 200),
            is_synthetic: false,
        }),
        &mut out,
    );
    assert!(!agg.is_canonical_book_tick_lot(&key));
    let book = agg.orderbooks.get(&key).unwrap();
    assert_eq!(
        book.bid_prices.as_slice(),
        &[Price(dec("20.005")), Price(dec("20.00"))]
    );
}

#[test]
fn locked_self_crossing_wire_batch_trips_feed_validity_cancels_orders_and_refuses_auto_eviction() {
    for register_prec in [false, true] {
        let (mut engine, mut ingester, mut ctrl_rx) = engine_with_ledger_and_ctrl();
        let venue = VenueId::BYBIT_LINEAR;
        let symbol = Symbol::new("ETHUSDT");
        let key = VenueSymbol::new(venue, symbol.clone());
        if register_prec {
            engine.register_instrument_precision(key.clone(), precision("0.1", "0.1"));
        }
        let now = now_micros();

        ingester
            .ingest(MarketEvent::Snapshot(MarketSnapshot {
                symbol: symbol.clone(),
                timestamp: now,
                bids: vec![lvl("100", "5")],
                asks: vec![lvl("106", "5")],
                sequence: 1,
                source_venue: Some(venue),
                timestamps: live_timestamps(now),
                provider_identity: None,
                is_synthetic: false,
            }))
            .unwrap();
        engine.tick().unwrap();
        assert_eq!(engine.feed_validity().state(&key), FeedValidity::Valid);

        admit_resting_order(
            &mut engine,
            venue,
            "ETHUSDT",
            "ord-lock-1",
            "cid-lock-1",
            dec("99"),
            now,
        );

        // Locked self-crossing wire batch: bids [(105, 2)] and asks [(105, 2)] in the same update.
        ingester
            .ingest(MarketEvent::Update(BookUpdate {
                symbol: symbol.clone(),
                timestamp: now + 100,
                bids: vec![lvl("105", "2")],
                asks: vec![lvl("105", "2")],
                first_sequence: Some(2),
                sequence: 2,
                is_snapshot: false,
                source_venue: Some(venue),
                timestamps: live_timestamps(now + 100),
                is_synthetic: false,
            }))
            .unwrap();
        engine.tick().unwrap();

        assert!(
            engine.aggregation_engine.is_canonical_book_crossed(&key),
            "locked self-crossing batch (register_prec={register_prec}) must keep canonical book crossed"
        );
        let view = engine.get_market_view();
        let snap = view.get_orderbook(&key).expect("locked snapshot");
        assert!(
            snap.is_crossed(),
            "locked TopNSnapshot (register_prec={register_prec}) must report is_crossed() == true"
        );
        assert!(
            matches!(
                engine.feed_validity().state(&key),
                FeedValidity::Crossed { .. }
            ),
            "locked self-crossing batch (register_prec={register_prec}) must trip FeedValidity::Crossed"
        );
        match ctrl_rx.try_recv().expect("sync cancel-all emitted") {
            ControlCommand::CancelOrders { targets, .. } => {
                assert_eq!(targets.len(), 1);
                assert_eq!(
                    targets[0].order_id,
                    hft_core::OrderId("ord-lock-1".to_string())
                );
            }
            other => panic!("expected CancelOrders on locked self-crossing batch, got {other:?}"),
        }

        let probe_intent = OrderIntent {
            symbol: symbol.clone(),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Perp,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            order_type: OrderType::Limit,
            price: Some(Price(dec("105"))),
            time_in_force: hft_core::TimeInForce::IOC,
            strategy_id: "test".to_string(),
            target_venue: Some(venue),
        };
        assert!(
            view.execution_price_reference(&probe_intent).is_none(),
            "locked book (register_prec={register_prec}) must not emit an execution price reference"
        );

        // Follow-up single-sided refresh bids: [(105, 3)] must NOT auto-evict ask=105.
        ingester
            .ingest(MarketEvent::Update(BookUpdate {
                symbol: symbol.clone(),
                timestamp: now + 200,
                bids: vec![lvl("105", "3")],
                asks: vec![],
                first_sequence: Some(3),
                sequence: 3,
                is_snapshot: false,
                source_venue: Some(venue),
                timestamps: live_timestamps(now + 200),
                is_synthetic: false,
            }))
            .unwrap();
        engine.tick().unwrap();

        assert!(engine.aggregation_engine.is_canonical_book_crossed(&key));
        assert!(matches!(
            engine.feed_validity().state(&key),
            FeedValidity::Crossed { .. }
        ));
        let followup_book = engine
            .get_market_view()
            .get_orderbook(&key)
            .expect("followup book")
            .clone();
        assert!(followup_book.is_crossed());
        assert_eq!(
            followup_book.bid_prices.as_slice(),
            &[Price(dec("105")), Price(dec("100"))]
        );
        assert_eq!(
            followup_book.ask_prices.as_slice(),
            &[Price(dec("105")), Price(dec("106"))]
        );
    }
}

#[test]
fn re_registering_instrument_precision_requantizes_active_tick_lot_book() {
    let venue = VenueId::BINANCE_FUTURES;
    let symbol = Symbol::new("LINKUSDT");
    let key = VenueSymbol::new(venue, symbol.clone());
    let now = now_micros();

    let mut agg = AggregationEngine::new();
    agg.register_instrument_precision(key.clone(), precision("0.10", "0.1"));
    let mut out = Vec::new();

    agg.process_market_event_into(
        MarketEvent::Snapshot(MarketSnapshot {
            symbol: symbol.clone(),
            timestamp: now,
            bids: vec![lvl("9.90", "5.0")],
            asks: vec![lvl("10.10", "4.0")],
            sequence: 1,
            source_venue: Some(venue),
            timestamps: live_timestamps(now),
            provider_identity: None,
            is_synthetic: false,
        }),
        &mut out,
    );
    assert!(agg.is_canonical_book_tick_lot(&key));

    // Re-register finer precision (0.10 -> 0.01) on active TickLot book.
    agg.register_instrument_precision(key.clone(), precision("0.01", "0.1"));
    assert!(
        agg.is_canonical_book_tick_lot(&key),
        "re-registering finer precision must keep resting book on TickLot"
    );

    // Next delta aligned to new 0.01 grid must stay on TickLot without demoting to ExactDecimal.
    agg.process_market_event_into(
        MarketEvent::Update(BookUpdate {
            symbol: symbol.clone(),
            timestamp: now + 100,
            bids: vec![lvl("9.95", "2.5")],
            asks: vec![],
            first_sequence: Some(2),
            sequence: 2,
            is_snapshot: false,
            source_venue: Some(venue),
            timestamps: live_timestamps(now + 100),
            is_synthetic: false,
        }),
        &mut out,
    );
    assert!(
        agg.is_canonical_book_tick_lot(&key),
        "0.01-aligned update after re-registration must stay on TickLot"
    );
    let book = agg.orderbooks.get(&key).expect("requantized book");
    assert_eq!(
        book.bid_prices.as_slice(),
        &[Price(dec("9.95")), Price(dec("9.90"))]
    );
    assert_eq!(book.ask_prices.as_slice(), &[Price(dec("10.10"))]);

    // Re-registering coarser precision (0.01 -> 0.10) when resting 9.95 is off the new grid
    // must fall back cleanly to ExactDecimal without losing resting levels.
    agg.register_instrument_precision(key.clone(), precision("0.10", "0.1"));
    assert!(
        !agg.is_canonical_book_tick_lot(&key),
        "off-grid resting level must promote cleanly to ExactDecimal on coarser re-registration"
    );
    agg.process_market_event_into(
        MarketEvent::Update(BookUpdate {
            symbol,
            timestamp: now + 200,
            bids: vec![lvl("9.96", "1.0")],
            asks: vec![],
            first_sequence: Some(3),
            sequence: 3,
            is_snapshot: false,
            source_venue: Some(venue),
            timestamps: live_timestamps(now + 200),
            is_synthetic: false,
        }),
        &mut out,
    );
    let book = agg.orderbooks.get(&key).expect("fallback book");
    assert_eq!(
        book.bid_prices.as_slice(),
        &[Price(dec("9.96")), Price(dec("9.95")), Price(dec("9.90"))]
    );
    assert_eq!(book.ask_prices.as_slice(), &[Price(dec("10.10"))]);
}
