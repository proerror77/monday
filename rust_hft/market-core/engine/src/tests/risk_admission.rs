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
fn strategy_hot_path_preserves_risk_tightened_quantity_limit() {
    let mut engine = Engine::new(EngineConfig::default());
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);
    engine
        .set_intent_execution_limits(None, None, Some(rust_decimal::Decimal::from(2)))
        .unwrap();
    engine.register_risk_manager(TighteningRisk);
    engine.register_strategy(EmittingStrategy {
        id: "bounded".to_string(),
        emitted_strategy_id: None,
        delay: std::time::Duration::ZERO,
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
    assert!(worker_queues.receive_envelopes().is_empty());
    assert_eq!(
        engine
            .execution_queues
            .as_ref()
            .unwrap()
            .stats()
            .intent_order_quantity_count,
        1
    );
}

#[test]
fn paused_and_emergency_modes_reject_direct_intents() {
    let mut engine = Engine::new(EngineConfig::default());
    let (engine_queues, _worker_queues) = create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);

    engine.pause_trading();
    assert!(matches!(
        engine.submit_order_intent(test_intent()),
        Err(HftError::Risk(_))
    ));
    assert!(matches!(
        engine.submit_order_intent_envelope(
            OrderIntentEnvelope::new(test_intent(), OrderIntentLifecycle::new(1, 2)),
            1,
            None
        ),
        Err(HftError::Risk(_))
    ));

    engine.emergency_exit();
    assert!(matches!(
        engine.submit_order_intent(test_intent()),
        Err(HftError::Risk(_))
    ));
}

#[test]
fn configured_execution_limits_cannot_be_bypassed_by_direct_or_custom_envelopes() {
    let mut engine = Engine::new(EngineConfig::default());
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);
    engine
        .set_intent_execution_limits(
            Some(25),
            Some(rust_decimal::Decimal::from(50)),
            Some(rust_decimal::Decimal::new(5, 1)),
        )
        .expect("valid execution limits");

    let error = engine
        .submit_order_intent(test_intent())
        .expect_err("100 notional order exceeds configured ceiling");
    assert!(matches!(error, HftError::Risk(_)));
    assert!(worker_queues.receive_intents().is_empty());

    let mut permissive = OrderIntentLifecycle::new(1, 10);
    permissive.max_slippage_bps = Some(100);
    permissive.max_order_notional = Some(rust_decimal::Decimal::from(500));
    permissive.max_order_quantity = Some(rust_decimal::Decimal::from(5));
    let error = engine
        .submit_order_intent_envelope(OrderIntentEnvelope::new(test_intent(), permissive), 1, None)
        .expect_err("custom envelope cannot loosen configured ceiling");
    assert!(matches!(error, HftError::Execution(_)));
    assert!(worker_queues.receive_intents().is_empty());

    let mut allowed = test_intent();
    allowed.quantity = Quantity(rust_decimal::Decimal::new(4, 1));
    engine
        .market_snapshots
        .store(Arc::new(execution_test_market(now_micros(), 100.0)));
    engine
        .submit_order_intent(allowed)
        .expect("40 notional order stays within configured ceiling");
    let intents = worker_queues.receive_envelopes();
    assert_eq!(intents.len(), 1);
    assert!(intents[0].lifecycle.timing.intent_emitted_mono_us.is_some());
    assert_eq!(
        intents[0].lifecycle.timing.risk_completed_mono_us, None,
        "direct dry-run submission has no risk-stage evidence"
    );
    assert_eq!(intents[0].lifecycle.max_slippage_bps, Some(25));
    assert_eq!(
        intents[0].lifecycle.max_order_notional,
        Some(rust_decimal::Decimal::from(50))
    );
    assert_eq!(
        intents[0].lifecycle.max_order_quantity,
        Some(rust_decimal::Decimal::new(5, 1))
    );
}

#[test]
fn custom_envelope_cannot_override_runtime_market_reference() {
    let mut engine = Engine::new(EngineConfig::default());
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);
    engine
        .set_intent_execution_limits(
            Some(25),
            Some(rust_decimal::Decimal::from(10_000)),
            Some(rust_decimal::Decimal::from(10)),
        )
        .unwrap();
    let now = now_micros();
    let mut envelope =
        OrderIntentEnvelope::new(test_intent(), OrderIntentLifecycle::new(now, now + 100_000));
    envelope.price_reference =
        execution_test_market(now, 100.0).execution_price_reference(&envelope.intent);
    engine
        .market_snapshots
        .store(Arc::new(execution_test_market(now, 99.0)));
    assert!(engine
        .submit_order_intent_envelope(envelope, now, None)
        .is_err());
    assert!(worker_queues.receive_envelopes().is_empty());
}

#[test]
fn adapter_owned_quote_protocol_retains_lifecycle_limits_without_cex_reference() {
    let mut engine = Engine::new(EngineConfig::default());
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);
    engine
        .set_intent_execution_limits(
            Some(25),
            Some(rust_decimal::Decimal::from(10_000)),
            Some(rust_decimal::Decimal::from(10)),
        )
        .unwrap();
    let intent = ports::OrderIntent::prediction_market(
        ports::OrderIntentSpec {
            symbol: Symbol::new("prediction-token"),
            side: Side::Buy,
            quantity: Quantity::from_f64(1.0).unwrap(),
            order_type: OrderType::Limit,
            price: Some(Price::from_f64(0.5).unwrap()),
            time_in_force: hft_core::TimeInForce::IOC,
            strategy_id: "prediction".into(),
        },
        VenueId::POLYMARKET,
    );
    assert!(
        engine.submit_order_intent(intent.clone()).is_err(),
        "unknown protocols default to canonical price protection"
    );
    engine.set_execution_price_protection(HashMap::from([(
        VenueId::POLYMARKET,
        ports::ExecutionPriceProtection::VenueQuote,
    )]));
    engine.submit_order_intent(intent).unwrap();
    let envelope = worker_queues.receive_envelopes().pop().unwrap();
    assert!(envelope.price_reference.is_none());
    assert_eq!(
        worker_queues.validate_execution_market_reference(
            &envelope,
            envelope.lifecycle.created_ts,
            ports::ExecutionPriceProtection::VenueQuote
        ),
        Ok(())
    );
    assert!(matches!(
        worker_queues.validate_execution_market_reference(
            &envelope,
            envelope.lifecycle.valid_until,
            ports::ExecutionPriceProtection::VenueQuote
        ),
        Err(ports::OrderIntentRejectReason::Expired { .. })
    ));
    assert_eq!(
        worker_queues.validate_current_market_reference(&envelope, envelope.lifecycle.created_ts),
        Err(ports::OrderIntentRejectReason::MissingSlippageReference)
    );
}

#[test]
fn emergency_mode_cannot_be_downgraded_to_pause() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.emergency_exit();

    engine.pause_trading();

    assert_eq!(engine.trading_mode(), TradingMode::Emergency);
}

#[test]
fn emergency_mode_cannot_be_downgraded_to_degraded() {
    let mut engine = Engine::new(EngineConfig::default());
    let (engine_queues, _worker_queues) = create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);
    engine.emergency_exit();

    engine.enter_degrade_mode();
    engine.resume_trading();
    engine.set_trading_mode(TradingMode::Degraded);
    engine.set_trading_mode(TradingMode::Normal);

    assert_eq!(engine.trading_mode(), TradingMode::Emergency);
    assert!(matches!(
        engine.submit_order_intent(test_intent()),
        Err(HftError::Risk(_))
    ));
}

#[test]
fn paused_mode_cannot_be_changed_to_degraded_locally() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.pause_trading();

    engine.enter_degrade_mode();

    assert_eq!(engine.trading_mode(), TradingMode::Paused);
}

#[test]
fn paused_trading_mode_blocks_opening_entries_but_allows_verified_reduce_only_exits() {
    use hft_core::{OrderId, TimeInForce};
    use ports::{BookLevel, MarketSnapshot};

    struct DualIntentStrategy {
        emit_open: bool,
        emit_valid_close: bool,
        emit_invalid_close: bool,
    }

    impl Strategy for DualIntentStrategy {
        fn intent_is_reduce_only(&self, intent: &ports::OrderIntent) -> bool {
            intent.side == Side::Sell
        }

        fn on_market_event(
            &mut self,
            _event: &MarketEvent,
            _account: &AccountView,
        ) -> Vec<ports::OrderIntent> {
            let mut intents = Vec::new();
            if self.emit_open {
                intents.push(ports::OrderIntent {
                    symbol: Symbol::new("ETHUSDT"),
                    asset_class: hft_core::AssetClass::Crypto,
                    product_type: hft_core::ProductType::Perp,
                    compliance_context: Default::default(),
                    side: Side::Buy,
                    quantity: Quantity(Decimal::ONE),
                    order_type: OrderType::Limit,
                    price: Some(Price(Decimal::from(100))),
                    time_in_force: TimeInForce::PostOnly,
                    strategy_id: "dual-strat".to_string(),
                    target_venue: Some(VenueId::BYBIT_LINEAR),
                });
            }
            if self.emit_valid_close {
                intents.push(ports::OrderIntent {
                    symbol: Symbol::new("BTCUSDT"),
                    asset_class: hft_core::AssetClass::Crypto,
                    product_type: hft_core::ProductType::Perp,
                    compliance_context: Default::default(),
                    side: Side::Sell,
                    quantity: Quantity(Decimal::from(2)),
                    order_type: OrderType::Limit,
                    price: Some(Price(Decimal::from(90))),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "dual-strat".to_string(),
                    target_venue: Some(VenueId::BYBIT_LINEAR),
                });
            }
            if self.emit_invalid_close {
                // Flat symbol reduce_only close must still be rejected in Paused mode!
                intents.push(ports::OrderIntent {
                    symbol: Symbol::new("SOLUSDT"),
                    asset_class: hft_core::AssetClass::Crypto,
                    product_type: hft_core::ProductType::Perp,
                    compliance_context: Default::default(),
                    side: Side::Sell,
                    quantity: Quantity(Decimal::ONE),
                    order_type: OrderType::Limit,
                    price: Some(Price(Decimal::from(90))),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "dual-strat".to_string(),
                    target_venue: Some(VenueId::BYBIT_LINEAR),
                });
            }
            intents
        }

        fn on_execution_event(
            &mut self,
            _event: &ExecutionEvent,
            _account: &AccountView,
        ) -> Vec<ports::OrderIntent> {
            Vec::new()
        }

        fn name(&self) -> &str {
            "dual-strat"
        }
    }

    let mut engine = Engine::new(EngineConfig {
        intent_max_latency_us: 60_000_000,
        aggregation_symbols: vec![
            Symbol::new("BTCUSDT"),
            Symbol::new("ETHUSDT"),
            Symbol::new("SOLUSDT"),
        ],
        ..Default::default()
    });
    engine
        .set_intent_execution_limits(
            Some(250),
            Some(Decimal::from(250)),
            Some(Decimal::from(1_000)),
        )
        .unwrap();
    let (engine_queues, mut worker_queues) =
        execution_queues::create_execution_queues(execution_queues::ExecutionQueueConfig {
            intent_queue_capacity: 64,
            event_queue_capacity: 64,
            ..Default::default()
        });
    engine.set_execution_queues(engine_queues);
    let now_us = now_micros();
    let mut ledger = AccountLedger::with_cash_balance(Decimal::from(1_000));
    let seed_envelope = OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(Decimal::from(2)),
                order_type: OrderType::Limit,
                price: Some(Price(Decimal::from(100))),
                time_in_force: TimeInForce::GTC,
                strategy_id: "dual-strat".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        ),
        OrderIntentLifecycle::new(now_us, u64::MAX),
    )
    .with_client_order_id("seed-cid-1");
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: seed_envelope,
            timestamp_us: now_us,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("seed-open-1".to_string()),
            client_order_id: Some("seed-cid-1".to_string()),
            account_id: None,
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(Decimal::from(2)),
            requested_price: Some(Price(Decimal::from(100))),
            strategy_id: "dual-strat".to_string(),
            is_venue_ack: true,
            timestamp_us: now_us,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("seed-open-1".to_string()),
            fill_id: "seed-fill-1".to_string(),
            price: Price(Decimal::from(100)),
            quantity: Quantity(Decimal::from(2)),
            timestamp_us: now_us + 1,
        })
        .unwrap();
    engine.account_ledger = ledger;
    engine.sync_account_snapshot_now();
    engine.register_strategy(DualIntentStrategy {
        emit_open: true,
        emit_valid_close: true,
        emit_invalid_close: true,
    });

    let (mut ingester, consumer) = dataflow::EventIngester::new(IngestionConfig {
        stale_threshold_us: u64::MAX,
        ..Default::default()
    });
    engine.register_event_consumer(consumer);

    // Enter TradingMode::Paused (Sentinel pause).
    engine.pause_trading();
    assert_eq!(engine.trading_mode(), TradingMode::Paused);

    assert_eq!(
        engine
            .get_account_view()
            .positions
            .get(&Symbol::new("BTCUSDT"))
            .map(|p| p.quantity.0),
        Some(Decimal::from(2)),
        "seeded portfolio must hold BTCUSDT=2"
    );

    // Provide fresh BBO for BTCUSDT and SOLUSDT so IOC arrival quotes are available.
    let snap_now_us = now_micros();
    for sym in ["BTCUSDT", "ETHUSDT", "SOLUSDT"] {
        ingester
            .ingest(MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new(sym),
                timestamp: snap_now_us,
                bids: vec![BookLevel {
                    price: Price(Decimal::from(91)),
                    quantity: Quantity(Decimal::from(100)),
                }],
                asks: vec![BookLevel {
                    price: Price(Decimal::from(92)),
                    quantity: Quantity(Decimal::from(100)),
                }],
                sequence: 1,
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: hft_core::MarketDataTimestamps {
                    exchange_event: Some(hft_core::ExchangeEventTimestamp::new(snap_now_us)),
                    exchange_trade: None,
                    local_receive: Some(hft_core::LocalReceiveTimestamp::new(snap_now_us)),
                    exchange_publish: None,
                },
                provider_identity: None,
                is_synthetic: false,
            }))
            .unwrap();
    }
    let tick = engine.tick().unwrap();
    let envelopes = worker_queues.receive_envelopes();
    assert!(
        !envelopes.is_empty(),
        "Paused mode must retain verified reduce_only closing intents; tick={tick:?}, stats={:?}",
        engine.get_statistics()
    );
    assert!(
        envelopes.iter().all(|e| e.lifecycle.reduce_only && e.intent.symbol == Symbol::new("BTCUSDT")),
        "Paused mode must block opening ETHUSDT and invalid flat SOLUSDT reduce_only, allowing only verified BTCUSDT close"
    );

    // TradingMode::Emergency must still block ALL intents (including reduce_only).
    engine.set_trading_mode(TradingMode::Emergency);
    assert_eq!(engine.trading_mode(), TradingMode::Emergency);
    ingester
        .ingest(MarketEvent::Snapshot(MarketSnapshot {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: now_us + 2_000,
            bids: vec![BookLevel {
                price: Price(Decimal::from(91)),
                quantity: Quantity(Decimal::from(100)),
            }],
            asks: vec![BookLevel {
                price: Price(Decimal::from(92)),
                quantity: Quantity(Decimal::from(100)),
            }],
            sequence: 2,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
            provider_identity: None,
            is_synthetic: false,
        }))
        .unwrap();
    engine.tick().unwrap();
    assert!(
        worker_queues.receive_envelopes().is_empty(),
        "Emergency mode must block all intents"
    );
}

#[test]
fn recovery_after_successful_review_pauses_before_reusing_the_context() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.register_risk_manager(TighteningRisk);
    let request = || {
        vec![
            OrderIntentEnvelope::new(test_intent(), OrderIntentLifecycle::new(1, 10))
                .with_client_order_id("risk-readiness"),
        ]
    };
    assert_eq!(engine.review_risk_envelopes(request()).unwrap().len(), 1);
    engine.account_ledger.require_recovery();
    assert!(matches!(
        engine.review_risk_envelopes(request()),
        Err(HftError::Risk(_))
    ));
    assert_eq!(engine.trading_mode(), TradingMode::Paused);
}

#[test]
fn failed_admission_rolls_back_only_the_returned_envelope() {
    let mut engine = Engine::new(EngineConfig::default());
    let (queues, mut worker) = create_execution_queues(ExecutionQueueConfig {
        intent_queue_capacity: 2,
        ..Default::default()
    });
    engine.set_execution_queues(queues);
    engine.set_execution_price_protection(HashMap::from([(
        VenueId::MOCK,
        ports::ExecutionPriceProtection::VenueQuote,
    )]));
    let proposal = |id: &str| {
        let mut lifecycle = OrderIntentLifecycle::new(10, 100);
        lifecycle.max_order_quantity = Some(Decimal::from(2));
        lifecycle.max_order_notional = Some(Decimal::from(500));
        lifecycle.max_slippage_bps = Some(25);
        OrderIntentEnvelope::new(test_intent(), lifecycle).with_client_order_id(id)
    };
    engine
        .enqueue_reserved_intent(proposal("keep"), 10, None)
        .unwrap();
    let first = engine.account_ledger.view().state_digest();
    for reduce_only in [false, true] {
        let mut duplicate = proposal("keep");
        duplicate.lifecycle.reduce_only = reduce_only;
        let error = engine
            .enqueue_reserved_intent(duplicate, 10, None)
            .unwrap_err();
        assert!(
            matches!(error, HftError::Risk(message) if message.contains("duplicate client_order_id"))
        );
        assert_eq!(engine.account_ledger.view().state_digest(), first);
    }
    assert!(matches!(
        engine.enqueue_reserved_intent(proposal("full"), 10, None),
        Err(HftError::Execution(_))
    ));
    assert!(matches!(
        engine.enqueue_reserved_intent(proposal("expired"), 101, None),
        Err(HftError::Risk(_))
    ));
    assert!(engine.account_ledger.has_queued_client("keep"));
    assert_eq!(engine.account_ledger.pending_risk_exposures().len(), 1);
    for id in ["full", "expired"] {
        let rejected = engine.account_ledger.order_by_client(id).unwrap();
        assert_eq!(rejected.state, account_ledger::LedgerOrderState::Rejected);
    }
    let delivered = worker.receive_envelopes();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].client_order_id, "keep");
    assert!(worker.receive_envelopes().is_empty());
}

#[test]
fn failed_reservation_rollback_requires_recovery_before_any_new_admission() {
    let mut engine = Engine::new(EngineConfig::default());
    let (queues, mut worker) = create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(queues);
    engine.set_execution_price_protection(HashMap::from([(
        VenueId::MOCK,
        ports::ExecutionPriceProtection::VenueQuote,
    )]));

    // Readback and reservation consume the final two sequence numbers.
    let mut checkpoint = engine.account_ledger.export_checkpoint();
    checkpoint.ledger_sequence = u64::MAX - 2;
    engine
        .account_ledger
        .import_checkpoint(checkpoint.seal())
        .unwrap();
    engine
        .account_ledger
        .confirm_exchange_readback(&HashSet::new(), &HashSet::new(), 1)
        .unwrap();
    assert!(engine.account_ledger.is_risk_ready());

    let mut lifecycle = OrderIntentLifecycle::new(10, 100);
    lifecycle.max_order_quantity = Some(Decimal::from(2));
    lifecycle.max_order_notional = Some(Decimal::from(500));
    lifecycle.max_slippage_bps = Some(25);
    let expired =
        OrderIntentEnvelope::new(test_intent(), lifecycle).with_client_order_id("expired");
    let error = engine
        .enqueue_reserved_intent(expired, 101, None)
        .unwrap_err();
    assert!(matches!(error, HftError::Risk(message)
        if message.contains("Expired") && message.contains("ledger_sequence overflow")));
    assert!(worker.receive_envelopes().is_empty());
    assert_eq!(engine.trading_mode(), TradingMode::Paused);
    assert!(!engine.account_ledger.is_risk_ready());
    assert!(engine.account_ledger.has_queued_client("expired"));
    for reduce_only in [false, true] {
        assert!(matches!(
            engine.ensure_accepting_intent(reduce_only),
            Err(HftError::Risk(_))
        ));
    }
}
