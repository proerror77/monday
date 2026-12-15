#![allow(unused_imports)]
use super::*;
use crate::aggregation::MarketView;
use crate::*;
use hft_core::{
    now_micros, HftError, LatencyCaptureBoundary, LatencyStage, MarketDataTimestamps, OrderType,
    Price, Quantity, Side, Symbol, VenueId, VenueSymbol,
};
use ports::{
    AggregateTradeMetadata, AggregatedBar, ExecutionEvent, MarketEvent, OrderIntent,
    OrderIntentEnvelope, OrderIntentLifecycle, Trade, TradeStreamMode,
};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;

#[test]
fn consumers_keep_independent_trade_bar_modes() {
    let timestamp = now_micros();
    let aggregate = Trade {
        symbol: Symbol::new("BTCUSDT"),
        timestamp,
        price: Price::from_f64(100.0).unwrap(),
        quantity: Quantity::from_f64(2.0).unwrap(),
        side: Side::Buy,
        trade_id: "20".to_string(),
        source_venue: Some(VenueId::BINANCE),
        timestamps: MarketDataTimestamps::default(),
        aggregate: Some(AggregateTradeMetadata {
            aggregate_trade_id: 20,
            first_trade_id: 10,
            last_trade_id: 11,
            is_buyer_maker: false,
        }),
    };
    let raw = Trade {
        symbol: aggregate.symbol.clone(),
        timestamp,
        price: aggregate.price,
        quantity: Quantity::from_f64(1.0).unwrap(),
        side: aggregate.side,
        trade_id: "10".to_string(),
        source_venue: aggregate.source_venue,
        timestamps: aggregate.timestamps,
        aggregate: None,
    };
    let mut engine = Engine::new(EngineConfig::default());
    let ingestion_config = IngestionConfig {
        stale_threshold_us: u64::MAX,
        ..Default::default()
    };
    let (mut aggregate_ingester, mut aggregate_consumer) =
        dataflow::EventIngester::new(ingestion_config.clone());
    aggregate_consumer.set_trade_stream_mode(TradeStreamMode::Aggregate);
    aggregate_ingester
        .ingest(MarketEvent::Trade(aggregate))
        .unwrap();
    let (mut raw_ingester, mut raw_consumer) = dataflow::EventIngester::new(ingestion_config);
    raw_consumer.set_trade_stream_mode(TradeStreamMode::Raw);
    raw_ingester.ingest(MarketEvent::Trade(raw)).unwrap();
    engine.register_event_consumer(aggregate_consumer);
    engine.register_event_consumer(raw_consumer);

    engine.tick().unwrap();

    let builder = engine
        .aggregation_engine
        .bar_builders
        .get(&(Symbol::new("BTCUSDT"), 60_000))
        .expect("trade consumers initialize the bar");
    assert_eq!(builder.volume, Quantity::from_f64(3.0).unwrap());
    assert_eq!(builder.trade_count, 2);
}

#[test]
fn production_recording_and_sync_preserve_real_end_to_end_samples() {
    let engine = Engine::new(EngineConfig::default());
    let monitor = engine.latency_monitor_arc();

    for sample in [1_u64, 1, 1_000] {
        monitor.record_latency(LatencyStage::EndToEnd, sample);
    }

    // Reading EngineTelemetry lock-free snapshot must not disturb raw latency samples.
    let snapshot = engine.telemetry().snapshot();
    assert_eq!(snapshot.counters.cycle_count, 0);

    let stats = monitor
        .get_stage_stats(LatencyStage::EndToEnd)
        .expect("end-to-end latency samples recorded");
    assert_eq!(stats.count, 3);
    assert_eq!(stats.min_micros, 1);
    assert!(
        stats.p50_micros <= 2,
        "p50 should reflect raw median, got {}",
        stats.p50_micros
    );
    assert!(
        stats.p99_micros >= 999,
        "p99 should reflect raw 1000us tail sample, got {}",
        stats.p99_micros
    );
    assert!(
        (stats.mean_micros - 334.0).abs() < 1.0,
        "mean should match (1 + 1 + 1000) / 3, got {}",
        stats.mean_micros
    );
}

#[test]
fn non_receive_boundary_clears_prior_receive_latency_anchor() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.recent_market_event_timestamp = Engine::receive_latency_anchor(
        LatencyCaptureBoundary::UserspaceWebSocketMessageDelivery,
        10,
    );
    assert_eq!(engine.recent_market_event_timestamp, Some(10));

    engine.recent_market_event_timestamp =
        Engine::receive_latency_anchor(LatencyCaptureBoundary::AdapterPublish, 20);
    assert_eq!(engine.recent_market_event_timestamp, None);
}

#[test]
fn time_bucketed_strategies_receive_clock_boundaries_without_market_events() {
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let slower_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut engine = Engine::new(EngineConfig::default());
    engine.register_strategy(ClockCaptureStrategy {
        interval: 1_000_000,
        calls: std::sync::Arc::clone(&calls),
    });
    engine.register_strategy(ClockCaptureStrategy {
        interval: 2_000_000,
        calls: std::sync::Arc::clone(&slower_calls),
    });

    engine.queue_due_strategy_clock(100_000);
    assert!(engine.pending_market_events.is_empty());
    engine.queue_due_strategy_clock(1_000_000);
    engine
        .run_strategies_sync(&mut EngineTickResult::default())
        .unwrap();

    assert_eq!(*calls.lock().unwrap(), vec![1_000_000]);
    assert!(slower_calls.lock().unwrap().is_empty());

    engine.queue_due_strategy_clock(2_000_000);
    engine
        .run_strategies_sync(&mut EngineTickResult::default())
        .unwrap();
    assert_eq!(*calls.lock().unwrap(), vec![1_000_000, 2_000_000]);
    assert_eq!(*slower_calls.lock().unwrap(), vec![2_000_000]);

    engine.queue_due_strategy_clock(4_100_000);
    assert_eq!(engine.trading_mode(), TradingMode::Paused);
    assert_eq!(engine.stats.data_integrity_gaps, 1);
}

#[test]
fn strategy_clock_waits_until_market_input_is_drained() {
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let config = EngineConfig {
        max_events_per_cycle: 1,
        ..EngineConfig::default()
    };
    let mut engine = Engine::new(config);
    engine.register_strategy(ClockCaptureStrategy {
        interval: 1,
        calls: std::sync::Arc::clone(&calls),
    });
    let ingester = engine.create_event_ingester_pair();
    let now = now_micros();
    for sequence in 0..2 {
        ingester
            .lock()
            .unwrap()
            .ingest(MarketEvent::Bar(AggregatedBar {
                symbol: Symbol::new("BTCUSDT"),
                interval_ms: 1,
                open_time: now.saturating_sub(1),
                close_time: now,
                open: Price::from_f64(100.0).unwrap(),
                high: Price::from_f64(100.0).unwrap(),
                low: Price::from_f64(100.0).unwrap(),
                close: Price::from_f64(100.0).unwrap(),
                volume: Quantity::from_f64(1.0).unwrap(),
                quote_volume: None,
                trade_count: sequence,
                source_venue: Some(VenueId::BINANCE),
                timestamps: Default::default(),
            }))
            .unwrap();
    }

    engine.tick().unwrap();
    assert!(calls.lock().unwrap().is_empty());
    engine.tick().unwrap();
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[test]
fn dual_market_execution_references_remain_venue_keyed() {
    let received_at = now_micros();
    let spot = execution_test_market_for_venue(received_at, 100.0, VenueId::BINANCE);
    let futures = execution_test_market_for_venue(received_at, 200.0, VenueId::BINANCE_FUTURES);
    let market = MarketView {
        orderbooks: spot
            .orderbooks
            .into_iter()
            .chain(futures.orderbooks)
            .collect(),
        arbitrage_opportunities: Vec::new(),
        timestamp: received_at,
        version: 1,
    };

    let mut spot_intent = test_intent();
    spot_intent.target_venue = Some(VenueId::BINANCE);
    let mut futures_intent = spot_intent.clone();
    futures_intent.target_venue = Some(VenueId::BINANCE_FUTURES);

    assert_eq!(
        market
            .execution_price_reference(&spot_intent)
            .expect("Spot reference")
            .price,
        Price::from_f64(100.0).unwrap()
    );
    assert_eq!(
        market
            .execution_price_reference(&futures_intent)
            .expect("USD-M reference")
            .price,
        Price::from_f64(200.0).unwrap()
    );
}

#[test]
fn arrival_quote_binds_ioc_to_the_sequenced_venue_without_replacing_its_limit() {
    let mut intent = test_intent();
    intent.time_in_force = hft_core::TimeInForce::IOC;
    intent.target_venue = None;
    let protection_limit = intent.price;
    let symbol = intent.symbol.clone();
    let bid_prices = [Price::from_f64(100.0).unwrap()];
    let ask_prices = [Price::from_f64(101.0).unwrap()];
    let book = ports::L2BookView {
        symbol: &symbol,
        venue: VenueId::BINANCE,
        timestamp: 1,
        sequence: 1,
        bid_prices: &bid_prices,
        bid_quantities: &[],
        ask_prices: &ask_prices,
        ask_quantities: &[],
        is_synthetic: false,
    };
    let arrival = Engine::capture_arrival_price(&mut intent, Some(book));

    assert_eq!(arrival, Some(Price::from_f64(101.0).unwrap()));
    assert_eq!(intent.target_venue, Some(VenueId::BINANCE));
    assert_eq!(intent.price, protection_limit);

    let mut without_book = test_intent();
    without_book.time_in_force = hft_core::TimeInForce::IOC;
    assert_eq!(Engine::capture_arrival_price(&mut without_book, None), None);
}

#[test]
fn prediction_arrival_requires_exact_target_and_fresh_local_receipt() {
    let mut intent = ports::OrderIntent::prediction_market(
        ports::OrderIntentSpec {
            symbol: Symbol::new("456"),
            side: Side::Buy,
            quantity: hft_core::Quantity(Decimal::from(50)),
            order_type: OrderType::Limit,
            price: Some(Price(Decimal::new(20, 2))),
            time_in_force: hft_core::TimeInForce::IOC,
            strategy_id: "probability".into(),
        },
        VenueId::POLYMARKET,
    );
    let mut market = MarketView {
        orderbooks: FxHashMap::default(),
        arbitrage_opportunities: Vec::new(),
        timestamp: 100,
        version: 1,
    };
    assert_eq!(
        Engine::capture_prediction_arrival_price(&intent, &market, 100, 10),
        None
    );
    let mut book = TopNSnapshot::new(intent.symbol.clone(), 1);
    book.bid_prices.push(Price(Decimal::new(18, 2)));
    book.ask_prices.push(Price(Decimal::new(20, 2)));
    book.bid_quantities.push(hft_core::Quantity(Decimal::ONE));
    book.ask_quantities.push(hft_core::Quantity(Decimal::ONE));
    book.local_receive = Some(hft_core::LocalReceiveTimestamp::new(90));
    market.orderbooks.insert(
        VenueSymbol::new(VenueId::BYBIT, intent.symbol.clone()),
        Arc::new(book.clone()),
    );
    assert_eq!(
        Engine::capture_prediction_arrival_price(&intent, &market, 100, 10),
        None,
        "a foreign venue cannot fill the target book gap"
    );
    let key = VenueSymbol::new(VenueId::POLYMARKET, intent.symbol.clone());
    market
        .orderbooks
        .insert(key.clone(), Arc::new(book.clone()));
    assert_eq!(
        Engine::capture_prediction_arrival_price(&intent, &market, 100, 10),
        intent.price
    );
    intent.side = Side::Sell;
    assert_eq!(
        Engine::capture_prediction_arrival_price(&intent, &market, 100, 10),
        Some(Price(Decimal::new(18, 2)))
    );
    intent.target_venue = Some(VenueId::BYBIT);
    assert_eq!(
        Engine::capture_prediction_arrival_price(&intent, &market, 100, 10),
        None
    );
    intent.target_venue = Some(VenueId::POLYMARKET);
    for received in [None, Some(89), Some(101)] {
        book.local_receive = received.map(hft_core::LocalReceiveTimestamp::new);
        market
            .orderbooks
            .insert(key.clone(), Arc::new(book.clone()));
        assert_eq!(
            Engine::capture_prediction_arrival_price(&intent, &market, 100, 10),
            None
        );
    }
}

#[test]
fn strategy_handoffs_are_distinct_but_quote_age_stays_at_market_receive() {
    let config = EngineConfig {
        intent_max_latency_us: 100_000,
        ..EngineConfig::default()
    };
    let mut engine = Engine::new(config);
    engine.set_execution_price_protection(HashMap::from([(
        VenueId::MOCK,
        ports::ExecutionPriceProtection::VenueQuote,
    )]));
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);
    engine.register_strategy(EmittingStrategy {
        id: "first".to_string(),
        emitted_strategy_id: None,
        delay: std::time::Duration::ZERO,
    });
    engine.register_strategy(EmittingStrategy {
        id: "second".to_string(),
        emitted_strategy_id: None,
        delay: std::time::Duration::from_millis(2),
    });

    let received_at = now_micros();
    engine.pending_market_events.push(PendingMarketEvent {
        input: PendingStrategyInput::Market(MarketEvent::Bar(AggregatedBar {
            symbol: Symbol::new("BTCUSDT"),
            interval_ms: 60_000,
            open_time: received_at,
            close_time: received_at,
            open: Price::from_f64(100.0).unwrap(),
            high: Price::from_f64(100.0).unwrap(),
            low: Price::from_f64(100.0).unwrap(),
            close: Price::from_f64(100.0).unwrap(),
            volume: Quantity::from_f64(1.0).unwrap(),
            quote_volume: None,
            trade_count: 1,
            source_venue: Some(VenueId::MOCK),
            timestamps: Default::default(),
        })),
        received_at,
        capture_boundary: LatencyCaptureBoundary::AdapterPublish,
        book: None,
        canonical_book: None,
        markout_sample: None,
    });

    engine
        .run_strategies_sync(&mut EngineTickResult::default())
        .unwrap();
    let envelopes = worker_queues.receive_envelopes();
    assert_eq!(envelopes.len(), 2);
    let first = &envelopes[0].lifecycle;
    let second = &envelopes[1].lifecycle;
    assert_eq!(first.created_ts, received_at);
    assert_eq!(second.created_ts, received_at);
    assert_eq!(first.valid_until, received_at + 100_000);
    assert_eq!(first.timing.risk_completed_mono_us, None);
    assert_eq!(second.timing.risk_completed_mono_us, None);
    assert!(
        first.timing.intent_emitted_mono_us.unwrap()
            < second.timing.intent_emitted_mono_us.unwrap()
    );
}

#[test]
fn duplicate_strategy_ids_keep_each_intent_emission_boundary() {
    let mut engine = Engine::new(EngineConfig {
        intent_max_latency_us: 100_000,
        ..EngineConfig::default()
    });
    engine.set_execution_price_protection(HashMap::from([(
        VenueId::MOCK,
        ports::ExecutionPriceProtection::VenueQuote,
    )]));
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);
    for (id, delay) in [
        ("first", std::time::Duration::ZERO),
        ("second", std::time::Duration::from_millis(2)),
    ] {
        engine.register_strategy(EmittingStrategy {
            id: id.to_string(),
            emitted_strategy_id: Some("shared".to_string()),
            delay,
        });
    }

    let received_at = now_micros();
    engine.pending_market_events.push(PendingMarketEvent {
        input: PendingStrategyInput::Market(MarketEvent::Bar(AggregatedBar {
            symbol: Symbol::new("BTCUSDT"),
            interval_ms: 60_000,
            open_time: received_at,
            close_time: received_at,
            open: Price::from_f64(100.0).unwrap(),
            high: Price::from_f64(100.0).unwrap(),
            low: Price::from_f64(100.0).unwrap(),
            close: Price::from_f64(100.0).unwrap(),
            volume: Quantity::from_f64(1.0).unwrap(),
            quote_volume: None,
            trade_count: 1,
            source_venue: Some(VenueId::MOCK),
            timestamps: Default::default(),
        })),
        received_at,
        capture_boundary: LatencyCaptureBoundary::AdapterPublish,
        book: None,
        canonical_book: None,
        markout_sample: None,
    });

    engine
        .run_strategies_sync(&mut EngineTickResult::default())
        .unwrap();
    let envelopes = worker_queues.receive_envelopes();
    assert_eq!(envelopes.len(), 2);
    assert!(
        envelopes[0]
            .lifecycle
            .timing
            .intent_emitted_mono_us
            .unwrap()
            < envelopes[1]
                .lifecycle
                .timing
                .intent_emitted_mono_us
                .unwrap()
    );
}

#[test]
fn strategy_account_mapping_falls_back_to_base_strategy_id() {
    let mut engine = Engine::new(EngineConfig::default());
    let account_id = hft_core::AccountId("base-account".to_string());
    engine.set_strategy_account_mapping(HashMap::from([("base".to_string(), account_id.clone())]));

    let calls = Arc::default();
    engine.register_strategy(SingleVenueStub::new("base:BTCUSDT", Arc::clone(&calls)));
    assert_eq!(engine.strategy_account_by_idx, [Some(account_id.clone())]);

    let exact = hft_core::AccountId("exact-account".to_string());
    engine.set_strategy_account_mapping(HashMap::from([
        ("base".to_string(), account_id.clone()),
        ("base:BTCUSDT".to_string(), exact.clone()),
    ]));
    assert_eq!(engine.strategy_account_by_idx, [Some(exact)]);
    engine
        .replace_strategy(0, Box::new(SingleVenueStub::new("base:ETHUSDT", calls)))
        .unwrap();
    assert_eq!(engine.strategy_account_by_idx, [Some(account_id)]);
}

#[test]
fn test_strategy_event_filtering_trait_based() {
    // 構造引擎
    let config = EngineConfig::default();
    let mut engine = Engine::new(config);

    // 建立共享記錄容器
    let calls: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();

    // 註冊策略：單場與跨場
    engine.register_strategy(SingleVenueStub::new("single1", calls.clone()));
    engine.register_strategy(CrossVenueStub::new("cross1", calls.clone()));

    // 配置策略到場館映射：單場策略綁定 BITGET
    let mut mapping = HashMap::new();
    mapping.insert("single1".to_string(), VenueId::BITGET);
    engine.set_strategy_venue_mapping(mapping);

    // 事件：Bar 來自 BINANCE（應該只命中 cross1）
    let bar_event = MarketEvent::Bar(AggregatedBar {
        symbol: Symbol::new("BTCUSDT"),
        interval_ms: 60000,
        open_time: 1000000,
        close_time: 1060000,
        open: Price::from_f64(50000.0).unwrap(),
        high: Price::from_f64(51000.0).unwrap(),
        low: Price::from_f64(49000.0).unwrap(),
        close: Price::from_f64(50500.0).unwrap(),
        volume: Quantity::from_f64(10.0).unwrap(),
        quote_volume: None,
        trade_count: 100,
        source_venue: Some(VenueId::BINANCE),
        timestamps: Default::default(),
    });

    let account = AccountView::default();
    engine.process_market_event_for_strategies(&bar_event, &account);

    let got = calls.lock().unwrap().clone();
    assert!(got.contains(&"cross1".to_string()));
    assert!(!got.contains(&"single1".to_string()));
}

#[test]
fn strategy_cancel_requests_route_to_execution_control_worker() {
    use hft_core::OrderId;

    struct CancelEmittingStrategy {
        cancels: Vec<OrderId>,
    }
    impl Strategy for CancelEmittingStrategy {
        fn on_market_event(
            &mut self,
            _event: &MarketEvent,
            _account: &AccountView,
        ) -> Vec<ports::OrderIntent> {
            self.cancels.push(OrderId("ord-from-market".to_string()));
            Vec::new()
        }
        fn on_execution_event(
            &mut self,
            _event: &ExecutionEvent,
            _account: &AccountView,
        ) -> Vec<ports::OrderIntent> {
            Vec::new()
        }
        fn observe_execution_state(&mut self, _event: &ExecutionEvent, _account: &AccountView) {
            self.cancels.push(OrderId("ord-from-exec".to_string()));
        }
        fn drain_cancel_requests(&mut self) -> Vec<OrderId> {
            std::mem::take(&mut self.cancels)
        }
        fn name(&self) -> &str {
            "cancel-emitter"
        }
    }

    let mut engine = Engine::new(EngineConfig::default());
    let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
    engine.set_execution_control_sender(control_tx);
    engine.register_strategy(CancelEmittingStrategy { cancels: vec![] });
    engine.set_strategy_venue_mapping(HashMap::from([(
        "cancel-emitter".to_string(),
        VenueId::BYBIT_LINEAR,
    )]));

    let now = now_micros();
    engine.pending_market_events.push(PendingMarketEvent {
        input: PendingStrategyInput::Market(MarketEvent::Bar(AggregatedBar {
            symbol: Symbol::new("BTCUSDT"),
            interval_ms: 60_000,
            open_time: now,
            close_time: now,
            open: Price::from_f64(100.0).unwrap(),
            high: Price::from_f64(100.0).unwrap(),
            low: Price::from_f64(100.0).unwrap(),
            close: Price::from_f64(100.0).unwrap(),
            volume: Quantity::from_f64(1.0).unwrap(),
            quote_volume: Some(Decimal::from(100)),
            trade_count: 1,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
        })),
        received_at: now,
        capture_boundary: LatencyCaptureBoundary::AdapterPublish,
        book: None,
        canonical_book: None,
        markout_sample: None,
    });
    engine
        .run_strategies_sync(&mut EngineTickResult::default())
        .unwrap();

    let cmd1 = control_rx.try_recv().expect("cancel command from market");
    match cmd1 {
        execution_worker::ControlCommand::CancelOrders { targets, scope, .. } => {
            assert!(matches!(scope, execution_worker::CancelScope::Explicit));
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].order_id, OrderId("ord-from-market".to_string()));
            assert_eq!(targets[0].venue, Some(VenueId::BYBIT_LINEAR));
        }
        other => panic!("expected CancelOrders, got {other:?}"),
    }

    // Also verify drain_cancel_requests after observe_execution_state for a tracked order
    let seed = OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(Decimal::ONE),
                order_type: OrderType::Limit,
                price: Some(Price(Decimal::from(100))),
                time_in_force: hft_core::TimeInForce::GTC,
                strategy_id: "cancel-strat".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        ),
        OrderIntentLifecycle::new(now, u64::MAX),
    )
    .with_client_order_id("cid-ord-from-market");
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: seed,
            timestamp_us: now,
        })
        .unwrap();
    engine
        .account_ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-from-market".to_string()),
            client_order_id: Some("cid-ord-from-market".to_string()),
            account_id: None,
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(Decimal::ONE),
            requested_price: Some(Price(Decimal::from(100))),
            strategy_id: "cancel-strat".to_string(),
            is_venue_ack: false,
            timestamp_us: now,
        })
        .unwrap();
    engine
        .handle_execution_event(&ExecutionEvent::OrderAck {
            order_id: OrderId("ord-from-market".to_string()),
            timestamp: now,
        })
        .unwrap();
    let cmd2 = control_rx.try_recv().expect("cancel command from exec");
    match cmd2 {
        execution_worker::ControlCommand::CancelOrders { targets, scope, .. } => {
            assert!(matches!(scope, execution_worker::CancelScope::Explicit));
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].order_id, OrderId("ord-from-exec".to_string()));
        }
        other => panic!("expected CancelOrders, got {other:?}"),
    }
}

#[test]
fn confirmed_exchange_bars_pass_through_without_synthetic_trade_bar_collision() {
    struct BarRecorder {
        bars: std::sync::Arc<std::sync::Mutex<Vec<AggregatedBar>>>,
    }
    impl Strategy for BarRecorder {
        fn on_market_event(
            &mut self,
            event: &MarketEvent,
            _account: &AccountView,
        ) -> Vec<ports::OrderIntent> {
            if let MarketEvent::Bar(bar) = event {
                self.bars.lock().unwrap().push(bar.clone());
            }
            Vec::new()
        }
        fn on_execution_event(
            &mut self,
            _event: &ExecutionEvent,
            _account: &AccountView,
        ) -> Vec<ports::OrderIntent> {
            Vec::new()
        }
        fn name(&self) -> &str {
            "bar-recorder"
        }
    }

    let bars = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut engine = Engine::new(EngineConfig::default());
    engine.register_strategy(BarRecorder {
        bars: std::sync::Arc::clone(&bars),
    });
    let ingestion_config = IngestionConfig {
        stale_threshold_us: u64::MAX,
        ..Default::default()
    };
    let (mut ingester, mut consumer) = dataflow::EventIngester::new(ingestion_config);
    consumer.set_trade_stream_mode(TradeStreamMode::None);
    engine.register_event_consumer(consumer);

    let t0 = 1_765_152_000_000_000u64;
    let t1 = t0 + 60_000_000;
    ingester
        .ingest(MarketEvent::Trade(Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: t0 + 10_000_000,
            price: Price::from_f64(100.0).unwrap(),
            quantity: Quantity::from_f64(1.0).unwrap(),
            side: Side::Buy,
            trade_id: "t1".to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
            aggregate: None,
        }))
        .unwrap();
    ingester
        .ingest(MarketEvent::Trade(Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: t1 + 5_000_000,
            price: Price::from_f64(101.0).unwrap(),
            quantity: Quantity::from_f64(1.0).unwrap(),
            side: Side::Buy,
            trade_id: "t2".to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
            aggregate: None,
        }))
        .unwrap();
    ingester
        .ingest(MarketEvent::Bar(AggregatedBar {
            symbol: Symbol::new("BTCUSDT"),
            interval_ms: 60_000,
            open_time: t0,
            close_time: t1,
            open: Price::from_f64(100.0).unwrap(),
            high: Price::from_f64(102.0).unwrap(),
            low: Price::from_f64(99.0).unwrap(),
            close: Price::from_f64(101.0).unwrap(),
            volume: Quantity::from_f64(50.0).unwrap(),
            quote_volume: Some(Decimal::from(5050)),
            trade_count: 0,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
        }))
        .unwrap();

    engine.tick().unwrap();
    let seen = bars.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "only the confirmed exchange bar must arrive");
    assert_eq!(seen[0].quote_volume, Some(Decimal::from(5050)));
    assert_eq!(seen[0].open_time, t0);
    assert_eq!(seen[0].close_time, t1);
}

struct PredictionProposal {
    submissions: Arc<std::sync::Mutex<Vec<Option<String>>>>,
}

impl ports::Strategy for PredictionProposal {
    fn name(&self) -> &str {
        "probability:alpha"
    }

    fn on_market_event(&mut self, _: &MarketEvent, _: &AccountView) -> Vec<OrderIntent> {
        vec![OrderIntent::prediction_market(
            ports::OrderIntentSpec {
                symbol: Symbol::new("456"),
                side: Side::Buy,
                quantity: Quantity(Decimal::ONE),
                order_type: OrderType::Limit,
                price: Some(Price(Decimal::new(21, 2))),
                time_in_force: hft_core::TimeInForce::IOC,
                strategy_id: String::new(),
            },
            VenueId::POLYMARKET,
        )]
    }

    fn on_execution_event(&mut self, _: &ExecutionEvent, _: &AccountView) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn observe_intent_submission(
        &mut self,
        intent: &OrderIntent,
        result: ports::IntentSubmissionResult<'_>,
    ) {
        assert_eq!(intent.strategy_id, self.name());
        let id = match result {
            ports::IntentSubmissionResult::Enqueued { client_order_id } => {
                Some(client_order_id.to_owned())
            }
            ports::IntentSubmissionResult::NotSubmitted => None,
        };
        self.submissions.lock().unwrap().push(id);
    }
}

#[test]
fn live_and_replay_share_prediction_pricing_risk_mode_and_mandatory_feedback() {
    for replay in [false, true] {
        for (receipt_age, paused, tighten) in [
            (Some(0), false, false),
            (None, false, false),
            (Some(1_000_001), false, false),
            (Some(0), true, false),
            (Some(0), false, true),
        ] {
            let mut engine = Engine::new(EngineConfig {
                intent_max_latency_us: 1_000_000,
                ..Default::default()
            });
            let submissions = Arc::new(std::sync::Mutex::new(Vec::new()));
            engine.register_strategy(PredictionProposal {
                submissions: submissions.clone(),
            });
            let account = hft_core::AccountId("paper".to_owned());
            engine.set_strategy_account_mapping(HashMap::from([(
                "probability".into(),
                account.clone(),
            )]));
            engine.set_strategy_venue_mapping(HashMap::from([(
                "probability:alpha".into(),
                VenueId::MOCK,
            )]));
            let (queues, mut worker) = create_execution_queues(ExecutionQueueConfig::default());
            engine.set_execution_queues(queues);
            if tighten {
                engine.register_risk_manager(TighteningRisk);
            }
            if paused {
                engine.pause_trading();
            }
            let now = if replay { 1_234_567 } else { now_micros() };
            let mut market = execution_test_market(now, 100.0);
            let source = VenueSymbol::new(VenueId::MOCK, Symbol::new("BTCUSDT"));
            let source_book = market.orderbooks[&source].clone();
            engine
                .aggregation_engine
                .orderbooks
                .insert(source.clone(), source_book.clone());
            let mut target = TopNSnapshot::new(Symbol::new("456"), 1);
            target.ask_prices.push(Price(Decimal::new(20, 2)));
            target.bid_prices.push(Price(Decimal::new(18, 2)));
            target.ask_quantities.push(Quantity(Decimal::ONE));
            target.bid_quantities.push(Quantity(Decimal::ONE));
            target.local_receive =
                receipt_age.map(|age| hft_core::LocalReceiveTimestamp::new(now - age));
            market.orderbooks.insert(
                VenueSymbol::new(VenueId::POLYMARKET, target.symbol.clone()),
                Arc::new(target),
            );
            engine.market_snapshots.store(Arc::new(market));
            let mut event = venue_snapshot(VenueId::MOCK, 7, 99.99, 100.0);
            if let MarketEvent::Snapshot(snapshot) = &mut event {
                snapshot.timestamp = now;
            }
            let envelopes = if replay {
                let mut out = Vec::new();
                engine
                    .dispatch_frame_events_deterministic(now, &[event], &mut out)
                    .unwrap();
                assert!(worker.receive_envelopes().is_empty());
                out
            } else {
                engine.pending_market_events.push(PendingMarketEvent {
                    input: PendingStrategyInput::Market(event),
                    received_at: now,
                    capture_boundary: LatencyCaptureBoundary::AdapterPublish,
                    book: Some((VenueId::MOCK, source_book)),
                    canonical_book: None,
                    markout_sample: None,
                });
                engine
                    .run_strategies_sync(&mut EngineTickResult::default())
                    .unwrap();
                worker.receive_envelopes()
            };
            let accepted = receipt_age == Some(0) && !paused && !tighten;
            assert_eq!(
                envelopes.len(),
                usize::from(accepted),
                "replay={replay} receipt_age={receipt_age:?} paused={paused} tighten={tighten}"
            );
            let expected = envelopes.first().map(|e| e.client_order_id.clone());
            assert_eq!(submissions.lock().unwrap().as_slice(), &[expected]);
            assert_eq!(engine.account_ledger.has_active_orders(), accepted);
            if let Some(envelope) = envelopes.first() {
                assert_eq!(envelope.account_id, Some(account));
                assert_eq!(envelope.lifecycle.created_ts, now);
                assert_eq!(
                    envelope.lifecycle.arrival_price,
                    Some(Price(Decimal::new(20, 2)))
                );
                assert_eq!(envelope.intent.price, Some(Price(Decimal::new(21, 2))));
                assert_eq!(envelope.lifecycle.source_book_seq, Some(7));
                assert_eq!(envelope.source_book_identity.as_ref(), Some(&source));
                assert_eq!(
                    envelope.lifecycle.timing.intent_emitted_mono_us.is_none(),
                    replay
                );
                if replay {
                    assert_eq!(envelope.client_order_id, format!("r{now:x}_1"));
                }
            }
        }
    }
}

#[test]
fn venue_subscriptions_keep_registration_order_and_refresh_after_changes() {
    use crate::engine_decision::{DecisionClock, Trigger};
    let calls: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let mut engine = Engine::new(EngineConfig::default());
    let a = VenueId::BINANCE;
    let b = VenueId::BITGET;
    let unknown = VenueId(u16::MAX);
    engine.set_strategy_venue_mapping(HashMap::from([
        ("a".to_string(), a),
        ("cross".to_string(), b),
        ("b".to_string(), b),
    ]));
    engine.register_strategy(SingleVenueStub::new("a", calls.clone()));
    engine.register_strategy_boxed(Box::new(CrossVenueStub::new("cross", calls.clone())));
    engine.register_strategy(SingleVenueStub::new("b", calls.clone()));
    engine.register_strategy(SingleVenueStub::new("unmapped", calls.clone()));
    let check = |engine: &mut Engine, event: &MarketEvent, expected: &[&str]| {
        for clock in [DecisionClock::Live, DecisionClock::Replay(10)] {
            engine.collect_proposals(Trigger::Market(event), clock, None, None);
            assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected);
        }
    };
    let snapshot = venue_snapshot(a, 1, 100.0, 101.0);
    let disconnect = |source_venue| MarketEvent::Disconnect {
        reason: "test".to_string(),
        source_venue,
        symbol: None,
        connection_started_at: None,
    };
    check(&mut engine, &snapshot, &["a", "cross", "unmapped"]);
    check(
        &mut engine,
        &disconnect(Some(b)),
        &["cross", "b", "unmapped"],
    );
    check(
        &mut engine,
        &disconnect(Some(unknown)),
        &["cross", "unmapped"],
    );
    check(
        &mut engine,
        &disconnect(None),
        &["a", "cross", "b", "unmapped"],
    );
    let liquidation = MarketEvent::Liquidation(ports::LiquidationEvent {
        symbol: Symbol::new("BTCUSDT"),
        timestamp: 10,
        price: Price(Decimal::from(100)),
        quantity: Quantity(Decimal::ONE),
        raw_side: Side::Sell,
        is_long_liquidation: true,
        source_venue: Some(b),
        timestamps: Default::default(),
    });
    check(&mut engine, &liquidation, &["a", "cross", "b", "unmapped"]);
    engine.set_strategy_enabled("cross", false).unwrap();
    check(&mut engine, &snapshot, &["a", "unmapped"]);
    engine.set_strategy_enabled("cross", true).unwrap();
    check(&mut engine, &snapshot, &["a", "cross", "unmapped"]);
    *engine.get_strategy_mut_by_id("cross").unwrap() =
        Box::new(SingleVenueStub::new("cross", calls.clone()));
    check(&mut engine, &snapshot, &["a", "unmapped"]);
    engine
        .replace_strategy(2, Box::new(CrossVenueStub::new("b", calls.clone())))
        .unwrap();
    check(&mut engine, &snapshot, &["a", "b", "unmapped"]);
    engine.set_strategy_venue_mapping(HashMap::from([
        ("a".to_string(), b),
        ("unmapped".to_string(), unknown),
    ]));
    check(&mut engine, &snapshot, &["cross", "b"]);
    check(
        &mut engine,
        &disconnect(Some(unknown)),
        &["cross", "b", "unmapped"],
    );
}

#[test]
fn clocks_and_packet_end_reach_all_enabled_venues() {
    use crate::engine_decision::{DecisionClock, Trigger};

    struct PacketObserver(Arc<std::sync::Mutex<Vec<u64>>>);
    impl Strategy for PacketObserver {
        fn name(&self) -> &str {
            "packet"
        }

        fn on_market_event(&mut self, _: &MarketEvent, _: &AccountView) -> Vec<OrderIntent> {
            Vec::new()
        }

        fn on_execution_event(&mut self, _: &ExecutionEvent, _: &AccountView) -> Vec<OrderIntent> {
            Vec::new()
        }

        fn on_packet_end(&mut self, ts: u64) {
            self.0.lock().unwrap().push(ts);
        }
    }
    let mut engine = Engine::new(EngineConfig::default());
    let clocks = Arc::new(std::sync::Mutex::new(Vec::new()));
    let packets = Arc::new(std::sync::Mutex::new(Vec::new()));
    engine.register_strategy(ClockCaptureStrategy {
        interval: 10,
        calls: clocks.clone(),
    });
    engine.register_strategy(PacketObserver(packets.clone()));
    engine.set_strategy_venue_mapping(HashMap::from([
        ("clock-capture".to_string(), VenueId::BINANCE),
        ("packet".to_string(), VenueId::BYBIT),
    ]));
    for (ts, clock, packet) in [
        (10, true, true),
        (20, false, true),
        (30, true, false),
        (40, true, true),
    ] {
        engine.set_strategy_enabled("clock-capture", clock).unwrap();
        engine.set_strategy_enabled("packet", packet).unwrap();
        engine.collect_proposals(Trigger::Clock(ts), DecisionClock::Live, None, None);
        engine.notify_strategies_packet_end(ts);
    }
    assert_eq!(*clocks.lock().unwrap(), [10, 30, 40]);
    assert_eq!(*packets.lock().unwrap(), [10, 20, 40]);
}
