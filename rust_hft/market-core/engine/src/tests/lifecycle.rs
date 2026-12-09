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
fn test_engine_creation() {
    let config = EngineConfig::default();
    let engine = Engine::new(config);

    assert_eq!(engine.strategies.len(), 0);
    assert_eq!(engine.event_consumers.len(), 0);
}

#[test]
fn execution_stream_ack_is_emitted_only_after_engine_applies_the_marker() {
    let mut engine = Engine::new(EngineConfig::default());
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);
    worker_queues
        .send_event(ExecutionEvent::ExecutionStreamSynchronized {
            stream_id: 42,
            connected: true,
            timestamp: 1,
        })
        .expect("queue synchronization marker");

    assert_eq!(worker_queues.try_receive_applied_execution_stream(), None);
    engine.tick().expect("apply execution marker");
    assert_eq!(
        worker_queues.try_receive_applied_execution_stream(),
        Some(42)
    );
}

#[test]
fn replayed_fill_fee_batch_is_idempotent_before_risk_metrics_and_broadcasts() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_account_ledger(AccountLedger::with_cash_balance(Decimal::from(1_000)));
    let accounting_events = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    engine.register_risk_manager(AccountingEventCounter(std::sync::Arc::clone(
        &accounting_events,
    )));
    let order_id = hft_core::OrderId("logical-1".to_string());
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: order_id.clone(),
            client_order_id: Some("cid-logical-1".to_string()),
            account_id: Some(hft_core::AccountId("acct-1".to_string())),
            symbol: Symbol::new("BTCUSDT"),
            side: hft_core::Side::Buy,
            quantity: Quantity(rust_decimal::Decimal::ONE),
            requested_price: Some(Price(rust_decimal::Decimal::new(5, 1))),
            arrival_price: None,
            timestamp: 1,
            venue: Some(VenueId::BYBIT_LINEAR),
            strategy_id: "strat-1".to_string(),
        })
        .expect("register order");
    let mut broadcasts = engine.subscribe_execution_events();
    let fill = ExecutionEvent::Fill {
        order_id: order_id.clone(),
        price: Price(rust_decimal::Decimal::new(5, 1)),
        quantity: Quantity(rust_decimal::Decimal::ONE),
        timestamp: 2,
        fill_id: "fill-1".to_string(),
    };
    let fee = ExecutionEvent::FeeCharged {
        order_id,
        amount: rust_decimal::Decimal::new(1, 2),
        timestamp: 2,
        fill_id: "fill-1".to_string(),
    };

    engine.handle_execution_event(&fill).expect("first fill");
    engine.handle_execution_event(&fee).expect("first fee");
    engine.handle_execution_event(&fill).expect("replayed fill");
    engine.handle_execution_event(&fee).expect("replayed fee");

    assert_eq!(engine.stats.orders_filled, 1);
    assert_eq!(
        accounting_events.load(std::sync::atomic::Ordering::Acquire),
        2,
        "risk sees one Fill and one FeeCharged"
    );
    assert!(matches!(
        broadcasts.try_recv().unwrap(),
        ExecutionEvent::Fill { .. }
    ));
    assert!(matches!(
        broadcasts.try_recv().unwrap(),
        ExecutionEvent::OrderCompleted { .. }
    ));
    assert!(matches!(
        broadcasts.try_recv().unwrap(),
        ExecutionEvent::FeeCharged { .. }
    ));
    assert!(broadcasts.try_recv().is_err());
}

#[test]
fn order_new_cannot_rebind_canonical_account_identity() {
    let mut engine = Engine::new(EngineConfig::default());
    let order_id = hft_core::OrderId("account-bound-order".to_string());
    let canonical = hft_core::AccountId("canonical-account".to_string());
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: order_id.clone(),
            client_order_id: Some("client-1".to_string()),
            account_id: Some(canonical.clone()),
            symbol: Symbol::new("BTCUSDT"),
            side: hft_core::Side::Buy,
            quantity: Quantity::from_f64(1.0).expect("valid quantity"),
            requested_price: Some(Price::from_f64(100.0).expect("valid price")),
            arrival_price: None,
            timestamp: 1,
            venue: Some(VenueId::BYBIT),
            strategy_id: "strategy-1".to_string(),
        })
        .expect("initial registration");
    let mut broadcasts = engine.subscribe_execution_events();

    let error = engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: order_id.clone(),
            client_order_id: Some("client-1".to_string()),
            account_id: Some(hft_core::AccountId("wrong-account".to_string())),
            symbol: Symbol::new("BTCUSDT"),
            side: hft_core::Side::Buy,
            quantity: Quantity::from_f64(1.0).expect("valid quantity"),
            requested_price: Some(Price::from_f64(100.0).expect("valid price")),
            arrival_price: None,
            timestamp: 2,
            venue: Some(VenueId::BYBIT),
            strategy_id: "strategy-1".to_string(),
        })
        .expect_err("account identity changes must fail closed");

    assert!(error
        .to_string()
        .contains("changed canonical account identity"));
    assert_eq!(engine.get_account_for_order(&order_id), Some(canonical));
    assert!(broadcasts.try_recv().is_err());
}

#[test]
fn full_fill_broadcasts_fill_before_synthesized_order_completed() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_account_ledger(AccountLedger::with_cash_balance(
        rust_decimal::Decimal::from(1_000),
    ));
    let mut broadcasts = engine.subscribe_execution_events();
    let order_id = hft_core::OrderId("full-fill-order".to_string());
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: order_id.clone(),
            client_order_id: Some("client-full-fill".to_string()),
            account_id: Some(hft_core::AccountId("paper-account".to_string())),
            symbol: Symbol::new("BTCUSDT"),
            side: hft_core::Side::Buy,
            quantity: Quantity::from_f64(2.5).unwrap(),
            requested_price: Some(Price::from_f64(98.0).unwrap()),
            arrival_price: None,
            timestamp: 1,
            venue: Some(VenueId::BYBIT_LINEAR),
            strategy_id: "bundle-strategy-b-v2".to_string(),
        })
        .expect("order registration");
    assert!(matches!(
        broadcasts.try_recv().expect("OrderNew broadcast"),
        ExecutionEvent::OrderNew { .. }
    ));

    engine
        .handle_execution_event(&ExecutionEvent::Fill {
            order_id: order_id.clone(),
            price: Price::from_f64(98.0).unwrap(),
            quantity: Quantity::from_f64(2.5).unwrap(),
            timestamp: 2,
            fill_id: "full-fill-1".to_string(),
        })
        .expect("full fill");

    assert!(
        matches!(
            broadcasts.try_recv().expect("Fill broadcast first"),
            ExecutionEvent::Fill { order_id: id, .. } if id == order_id
        ),
        "Fill must be broadcast BEFORE synthesized OrderCompleted"
    );
    assert!(
        matches!(
            broadcasts.try_recv().expect("OrderCompleted broadcast second"),
            ExecutionEvent::OrderCompleted { order_id: id, .. } if id == order_id
        ),
        "synthesized OrderCompleted must follow Fill"
    );
    assert!(broadcasts.try_recv().is_err());
}

#[test]
fn confirmed_overfill_is_atomic_across_canonical_oms_and_portfolio() {
    let mut engine = Engine::new(EngineConfig::default());
    let order_id = hft_core::OrderId("atomic-overfill".to_string());
    let account_id = hft_core::AccountId("canonical-account".to_string());
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: order_id.clone(),
            client_order_id: Some("atomic-client".to_string()),
            account_id: Some(account_id),
            symbol: Symbol::new("TOKEN-UP"),
            side: hft_core::Side::Buy,
            quantity: Quantity::from_f64(1.0).unwrap(),
            requested_price: Some(Price::from_f64(0.50).unwrap()),
            arrival_price: None,
            timestamp: 1,
            venue: Some(VenueId::POLYMARKET),
            strategy_id: "prediction".to_string(),
        })
        .expect("order registration");

    let error = engine
        .handle_execution_event(&ExecutionEvent::Fill {
            order_id: order_id.clone(),
            price: Price::from_f64(0.50).unwrap(),
            quantity: Quantity::from_f64(2.0).unwrap(),
            timestamp: 2,
            fill_id: "confirmed-overfill".to_string(),
        })
        .expect_err("overfill must halt for reconciliation");
    assert!(error.to_string().contains("reconciliation"));
    assert_eq!(
        engine
            .account_ledger()
            .order_by_id(&order_id)
            .unwrap()
            .filled_qty,
        Quantity::zero()
    );
    let account = engine.account_reader().load();
    assert!(account.positions.is_empty());
    assert!(engine.reconciliation_halted());
    assert_eq!(engine.account_ledger().reconciliation_exceptions().len(), 1);
    let blocked = engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id,
            client_order_id: Some("retry-after-halt".to_string()),
            account_id: Some(hft_core::AccountId("canonical-account".to_string())),
            symbol: Symbol::new("TOKEN-UP"),
            side: hft_core::Side::Buy,
            quantity: Quantity::from_f64(0.5).unwrap(),
            requested_price: Some(Price::from_f64(0.50).unwrap()),
            arrival_price: None,
            timestamp: 3,
            venue: Some(VenueId::POLYMARKET),
            strategy_id: "prediction".to_string(),
        })
        .expect_err("halt must block retry before independent reconciliation");
    assert!(blocked.to_string().contains("halted"));
}

#[test]
fn fill_realized_pnl_delta_updates_risk_manager_on_account_update() {
    use hft_core::OrderId;

    struct AccountUpdateRecorder {
        updates: std::sync::Arc<std::sync::Mutex<Vec<(Decimal, Decimal, Timestamp)>>>,
    }
    impl ports::RiskManager for AccountUpdateRecorder {
        fn review_envelopes_with_venue_specs(
            &mut self,
            envelopes: Vec<OrderIntentEnvelope>,
            _context: ports::RiskReviewContext<'_>,
            _venue_specs: &HashMap<VenueId, ports::VenueSpec>,
        ) -> Vec<OrderIntentEnvelope> {
            envelopes
        }
        fn on_execution_event(&mut self, _event: &ExecutionEvent) {}
        fn on_account_update(
            &mut self,
            account: &AccountView,
            realized_pnl_delta: Decimal,
            timestamp: Timestamp,
        ) {
            self.updates
                .lock()
                .unwrap()
                .push((account.equity(), realized_pnl_delta, timestamp));
        }
        fn emergency_stop(&mut self) -> Result<(), HftError> {
            Ok(())
        }
        fn get_risk_metrics(&self) -> HashMap<String, Decimal> {
            HashMap::new()
        }
        fn should_halt_trading(&self, _account: &AccountView) -> bool {
            false
        }
        fn risk_metrics(&self) -> ports::RiskMetrics {
            ports::RiskMetrics {
                max_drawdown: Decimal::ZERO,
                current_drawdown: Decimal::ZERO,
                var_1d: Decimal::ZERO,
                leverage: Decimal::ZERO,
                concentration_risk: Decimal::ZERO,
                order_rate: Decimal::ZERO,
                last_update: 0,
            }
        }
    }

    let updates = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_account_ledger(AccountLedger::with_cash_balance(Decimal::from(1_000)));
    engine.register_risk_manager(AccountUpdateRecorder {
        updates: std::sync::Arc::clone(&updates),
    });

    let sym = Symbol::new("BTCUSDT");
    let buy_id = OrderId("buy-1".to_string());
    let sell_id = OrderId("sell-1".to_string());
    let account_id = Some(hft_core::AccountId("paper-acct".to_string()));
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: buy_id.clone(),
            client_order_id: Some("cid-buy-1".to_string()),
            account_id: account_id.clone(),
            symbol: sym.clone(),
            side: Side::Buy,
            quantity: Quantity(Decimal::from(2)),
            requested_price: Some(Price(Decimal::from(100))),
            arrival_price: None,
            timestamp: 1000,
            venue: Some(VenueId::BYBIT_LINEAR),
            strategy_id: "s1".to_string(),
        })
        .unwrap();
    engine
        .handle_execution_event(&ExecutionEvent::Fill {
            order_id: buy_id,
            price: Price(Decimal::from(100)),
            quantity: Quantity(Decimal::from(2)),
            timestamp: 2000,
            fill_id: "f-buy".to_string(),
        })
        .unwrap();
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: sell_id.clone(),
            client_order_id: Some("cid-sell-1".to_string()),
            account_id,
            symbol: sym,
            side: Side::Sell,
            quantity: Quantity(Decimal::from(2)),
            requested_price: Some(Price(Decimal::from(90))),
            arrival_price: None,
            timestamp: 3000,
            venue: Some(VenueId::BYBIT_LINEAR),
            strategy_id: "s1".to_string(),
        })
        .unwrap();
    engine
        .handle_execution_event(&ExecutionEvent::Fill {
            order_id: sell_id,
            price: Price(Decimal::from(90)),
            quantity: Quantity(Decimal::from(2)),
            timestamp: 4000,
            fill_id: "f-sell".to_string(),
        })
        .unwrap();

    let recorded = updates.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0], (Decimal::from(1_000), Decimal::ZERO, 2000));
    assert_eq!(recorded[1], (Decimal::from(980), Decimal::from(-20), 4000));
}

#[test]
fn oms_and_portfolio_lifecycle_scales_o1_with_bounded_terminal_pruning() {
    use hft_core::OrderId;
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_account_ledger(AccountLedger::with_cash_balance(Decimal::from(100_000)));
    engine.set_final_cancellation_venues(HashSet::from([VenueId::BYBIT_LINEAR]));

    let account_id = AccountId("acc-o1".to_string());
    let symbol = Symbol::new("BTCUSDT");

    let run_batch = |eng: &mut Engine, start_idx: usize, count: usize| {
        for i in start_idx..(start_idx + count) {
            let oid = OrderId(format!("ord-{i}"));
            let new_ev = ExecutionEvent::OrderNew {
                order_id: oid.clone(),
                client_order_id: None,
                symbol: symbol.clone(),
                side: Side::Buy,
                quantity: Quantity(Decimal::ONE),
                requested_price: Some(Price(Decimal::from(100))),
                arrival_price: Some(Price(Decimal::from(100))),
                timestamp: 1_000 + i as u64,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "strat-o1".to_string(),
                account_id: Some(account_id.clone()),
            };
            eng.handle_execution_report(
                &new_ev,
                execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
            )
            .unwrap();

            if i % 10 == 0 {
                let fill_ev = ExecutionEvent::Fill {
                    order_id: oid.clone(),
                    price: Price(Decimal::from(100)),
                    quantity: Quantity(Decimal::ONE),
                    timestamp: 1_001 + i as u64,
                    fill_id: format!("fill-{i}"),
                };
                eng.handle_execution_report(
                    &fill_ev,
                    execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
                )
                .unwrap();
            } else {
                let cancel_ev = ExecutionEvent::OrderCanceled {
                    order_id: oid.clone(),
                    timestamp: 1_001 + i as u64,
                };
                eng.handle_execution_report(
                    &cancel_ev,
                    execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
                )
                .unwrap();
            }
        }
    };

    // Warm 50 terminal orders, then grow to 5,050 terminal orders.
    run_batch(&mut engine, 0, 50);
    let after_50 = engine.account_ledger().terminal_order_count();
    assert_eq!(after_50, 50);

    run_batch(&mut engine, 50, 5_000);
    let retained_orders = engine.account_ledger().terminal_order_count();
    assert!(
        retained_orders <= OMS_MAX_RETAINED_TERMINAL_ORDERS,
        "ledger retained terminal orders {retained_orders} must stay bounded <= {OMS_MAX_RETAINED_TERMINAL_ORDERS}"
    );
    assert!(
        engine.order_submit_ts.len() <= OMS_MAX_RETAINED_TERMINAL_ORDERS,
        "order_submit_ts len {} must stay bounded",
        engine.order_submit_ts.len()
    );
    // Most recent terminal order is still retained for late-event idempotency.
    assert!(engine
        .account_ledger()
        .order_by_id(&OrderId("ord-5049".to_string()))
        .is_some());
    // Oldest terminal order was pruned.
    assert!(engine
        .account_ledger()
        .order_by_id(&OrderId("ord-0".to_string()))
        .is_none());

    // Verify conflicting OrderNew fails cleanly without mutating the existing order.
    let bad_oid = OrderId("ord-rollback-check".to_string());
    let reg_ev = ExecutionEvent::OrderNew {
        order_id: bad_oid.clone(),
        client_order_id: None,
        symbol: symbol.clone(),
        side: Side::Buy,
        quantity: Quantity(Decimal::ONE),
        requested_price: Some(Price(Decimal::from(100))),
        arrival_price: Some(Price(Decimal::from(100))),
        timestamp: 99_999,
        venue: Some(VenueId::BYBIT_LINEAR),
        strategy_id: "strat-o1".to_string(),
        account_id: Some(account_id),
    };
    engine
        .handle_execution_report(
            &reg_ev,
            execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
        )
        .unwrap();
    let conflict_ev = ExecutionEvent::OrderNew {
        order_id: bad_oid.clone(),
        client_order_id: None,
        symbol,
        side: Side::Sell,
        quantity: Quantity(Decimal::ONE),
        requested_price: Some(Price(Decimal::from(100))),
        arrival_price: Some(Price(Decimal::from(100))),
        timestamp: 100_000,
        venue: Some(VenueId::BYBIT_LINEAR),
        strategy_id: "strat-o1".to_string(),
        account_id: None,
    };
    assert!(engine
        .handle_execution_report(
            &conflict_ev,
            execution_queues::ExecutionReportOrigin::PrivateOrUnknown
        )
        .is_err());
    assert_eq!(
        engine.account_ledger().order_by_id(&bad_oid).unwrap().state,
        LedgerOrderState::PendingNew
    );
}

#[test]
fn engine_updates_lockfree_telemetry_and_streams_spsc_records() {
    let mut engine = Engine::new(EngineConfig::default());
    let telemetry = engine.telemetry();
    let (producer, mut consumer) = create_telemetry_event_ring(16, Arc::clone(&telemetry));
    engine.set_telemetry_event_producer(producer);

    engine.tick().unwrap();
    assert_eq!(telemetry.counters.cycle_count.load(Ordering::Relaxed), 1);

    let account = AccountId("paper-1".to_string());
    let order_id = hft_core::OrderId("ord-telemetry-1".to_string());
    let symbol = Symbol::new("BTCUSDT");
    engine
        .handle_execution_report(
            &ExecutionEvent::OrderNew {
                order_id: order_id.clone(),
                client_order_id: None,
                symbol: symbol.clone(),
                side: Side::Buy,
                quantity: Quantity(Decimal::ONE),
                requested_price: Some(Price(Decimal::from(50_000))),
                arrival_price: None,
                timestamp: 10_000,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "strat-1".to_string(),
                account_id: Some(account),
            },
            execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
        )
        .unwrap();
    engine
        .handle_execution_report(
            &ExecutionEvent::OrderAck {
                order_id: order_id.clone(),
                timestamp: 10_250,
            },
            execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
        )
        .unwrap();
    engine
        .handle_execution_report(
            &ExecutionEvent::OrderCanceled {
                order_id: order_id.clone(),
                timestamp: 10_500,
            },
            execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
        )
        .unwrap();

    let snap = telemetry.snapshot();
    assert_eq!(snap.counters.orders_submitted, 1);
    assert_eq!(snap.counters.orders_ack, 1);
    assert_eq!(snap.counters.orders_canceled, 1);

    let mut drained = Vec::new();
    assert_eq!(consumer.drain_batch(&mut drained, 16), 3);
    assert!(matches!(
        &drained[0],
        TelemetryEventRecord::OrderSubmitted { order_id: id, .. } if id == "ord-telemetry-1"
    ));
    assert!(matches!(
        &drained[1],
        TelemetryEventRecord::OrderAck {
            order_id: id,
            ack_latency_us: Some(250),
            ..
        } if id == "ord-telemetry-1"
    ));
    assert!(matches!(
        &drained[2],
        TelemetryEventRecord::OrderCancel { order_id: id, .. } if id == "ord-telemetry-1"
    ));
}

struct AllExecEventRiskCounter(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl ports::RiskManager for AllExecEventRiskCounter {
    fn review_envelopes_with_venue_specs(
        &mut self,
        envelopes: Vec<OrderIntentEnvelope>,
        _context: ports::RiskReviewContext<'_>,
        _venue_specs: &HashMap<VenueId, VenueSpec>,
    ) -> Vec<OrderIntentEnvelope> {
        envelopes
    }
    fn on_execution_event(&mut self, _event: &ExecutionEvent) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
    fn emergency_stop(&mut self) -> Result<(), HftError> {
        Ok(())
    }
    fn get_risk_metrics(&self) -> HashMap<String, Decimal> {
        HashMap::new()
    }
    fn should_halt_trading(&self, _account: &AccountView) -> bool {
        false
    }
    fn risk_metrics(&self) -> ports::RiskMetrics {
        ports::RiskManager::risk_metrics(&AccountingEventCounter(Default::default()))
    }
}

struct ObserveExecEventStrategy(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl ports::Strategy for ObserveExecEventStrategy {
    fn on_market_event(
        &mut self,
        _event: &MarketEvent,
        _account: &AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }
    fn on_execution_event(
        &mut self,
        _event: &ExecutionEvent,
        _account: &AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }
    fn observe_execution_state(&mut self, _event: &ExecutionEvent, _account: &AccountView) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
    fn name(&self) -> &str {
        "observe-exec-counter"
    }
}

#[test]
fn quarantined_order_modified_on_terminal_order_does_not_leak_to_consumers() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_account_ledger(AccountLedger::with_cash_balance(Decimal::from(10_000)));
    let risk_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let strat_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    engine.register_risk_manager(AllExecEventRiskCounter(Arc::clone(&risk_seen)));
    engine.register_strategy(ObserveExecEventStrategy(Arc::clone(&strat_seen)));

    let order_id = hft_core::OrderId("term-mod-1".into());
    let now = now_micros();
    let envelope = OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(Decimal::from(2)),
                order_type: OrderType::Limit,
                price: Some(Price(Decimal::from(100))),
                time_in_force: hft_core::TimeInForce::GTC,
                strategy_id: "observe-exec-counter".into(),
            },
            Some(VenueId::BINANCE),
        ),
        OrderIntentLifecycle::new(now, u64::MAX),
    )
    .with_client_order_id("cid-term-mod-1")
    .with_account_id(AccountId("acct-1".into()));
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope,
            timestamp_us: now,
        })
        .unwrap();
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: order_id.clone(),
            client_order_id: Some("cid-term-mod-1".into()),
            account_id: Some(AccountId("acct-1".into())),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(Decimal::from(2)),
            requested_price: Some(Price(Decimal::from(100))),
            arrival_price: Some(Price(Decimal::from(100))),
            timestamp: now + 1,
            venue: Some(VenueId::BINANCE),
            strategy_id: "observe-exec-counter".into(),
        })
        .unwrap();
    engine
        .handle_execution_event(&ExecutionEvent::OrderCanceled {
            order_id: order_id.clone(),
            timestamp: now + 2,
        })
        .unwrap();

    let mut broadcasts = engine.subscribe_execution_events();
    let risk_before = risk_seen.load(Ordering::Acquire);
    let strat_before = strat_seen.load(Ordering::Acquire);

    // Case 1A: OrderModified targeting a terminal (Canceled) order must be quarantined with zero leak.
    engine
        .handle_execution_event(&ExecutionEvent::OrderModified {
            order_id: order_id.clone(),
            new_quantity: Some(Quantity(Decimal::from(1))),
            new_price: Some(Price(Decimal::from(90))),
            timestamp: now + 3,
        })
        .unwrap();

    assert!(engine.reconciliation_halted());
    assert_eq!(engine.trading_mode(), TradingMode::Paused);
    assert_eq!(engine.account_ledger().reconciliation_exceptions().len(), 1);
    let stored = engine.account_ledger().order_by_id(&order_id).unwrap();
    assert_eq!(stored.original_qty, Quantity(Decimal::from(2)));
    assert_eq!(stored.limit_price, Some(Price(Decimal::from(100))));
    assert_eq!(stored.state, LedgerOrderState::Canceled);
    assert!(
        broadcasts.try_recv().is_err(),
        "quarantined OrderModified on terminal order must not broadcast to exec_event_tx"
    );
    assert_eq!(
        risk_seen.load(Ordering::Acquire),
        risk_before,
        "quarantined OrderModified on terminal order must not leak to RiskManager"
    );
    assert_eq!(
        strat_seen.load(Ordering::Acquire),
        strat_before,
        "quarantined OrderModified on terminal order must not leak to Strategy"
    );
}

#[test]
fn quarantined_order_modified_with_invalid_qty_or_price_does_not_leak_to_consumers() {
    for (new_quantity, new_price) in [
        (Some(Quantity(Decimal::from(2))), None), // below filled_qty=5
        (Some(Quantity(Decimal::ZERO)), None),    // non-positive qty
        (None, Some(Price(Decimal::ZERO))),       // non-positive price
    ] {
        let mut engine = Engine::new(EngineConfig::default());
        engine.set_account_ledger(AccountLedger::with_cash_balance(Decimal::from(10_000)));
        let risk_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let strat_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        engine.register_risk_manager(AllExecEventRiskCounter(Arc::clone(&risk_seen)));
        engine.register_strategy(ObserveExecEventStrategy(Arc::clone(&strat_seen)));

        let order_id = hft_core::OrderId("part-mod-1".into());
        let now = now_micros();
        let envelope = OrderIntentEnvelope::new(
            OrderIntent::crypto_spot(
                ports::OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity(Decimal::from(10)),
                    order_type: OrderType::Limit,
                    price: Some(Price(Decimal::from(100))),
                    time_in_force: hft_core::TimeInForce::GTC,
                    strategy_id: "observe-exec-counter".into(),
                },
                Some(VenueId::BINANCE),
            ),
            OrderIntentLifecycle::new(now, u64::MAX),
        )
        .with_client_order_id("cid-part-mod-1")
        .with_account_id(AccountId("acct-1".into()));
        engine
            .account_ledger
            .apply(LedgerAction::SubmitOrder {
                envelope,
                timestamp_us: now,
            })
            .unwrap();
        engine
            .handle_execution_event(&ExecutionEvent::OrderNew {
                order_id: order_id.clone(),
                client_order_id: Some("cid-part-mod-1".into()),
                account_id: Some(AccountId("acct-1".into())),
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(Decimal::from(10)),
                requested_price: Some(Price(Decimal::from(100))),
                arrival_price: Some(Price(Decimal::from(100))),
                timestamp: now + 1,
                venue: Some(VenueId::BINANCE),
                strategy_id: "observe-exec-counter".into(),
            })
            .unwrap();
        engine
            .handle_execution_event(&ExecutionEvent::Fill {
                order_id: order_id.clone(),
                price: Price(Decimal::from(100)),
                quantity: Quantity(Decimal::from(5)),
                timestamp: now + 2,
                fill_id: "part-fill-1".into(),
            })
            .unwrap();

        let mut broadcasts = engine.subscribe_execution_events();
        let risk_before = risk_seen.load(Ordering::Acquire);
        let strat_before = strat_seen.load(Ordering::Acquire);

        // Case 1B: invalid OrderModified must quarantine without mutating ledger or leaking.
        engine
            .handle_execution_event(&ExecutionEvent::OrderModified {
                order_id: order_id.clone(),
                new_quantity,
                new_price,
                timestamp: now + 3,
            })
            .unwrap();

        assert!(engine.reconciliation_halted());
        assert_eq!(engine.trading_mode(), TradingMode::Paused);
        assert_eq!(engine.account_ledger().reconciliation_exceptions().len(), 1);
        let stored = engine.account_ledger().order_by_id(&order_id).unwrap();
        assert_eq!(stored.original_qty, Quantity(Decimal::from(10)));
        assert_eq!(stored.filled_qty, Quantity(Decimal::from(5)));
        assert_eq!(stored.limit_price, Some(Price(Decimal::from(100))));
        assert!(
            broadcasts.try_recv().is_err(),
            "quarantined invalid OrderModified must not broadcast to exec_event_tx"
        );
        assert_eq!(
            risk_seen.load(Ordering::Acquire),
            risk_before,
            "quarantined invalid OrderModified must not leak to RiskManager"
        );
        assert_eq!(
            strat_seen.load(Ordering::Acquire),
            strat_before,
            "quarantined invalid OrderModified must not leak to Strategy"
        );
    }
}
