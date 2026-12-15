#![allow(unused_imports)]
use super::super::reconcile_balances::*;
use super::super::reconcile_holdings::*;
use super::super::*;
use super::*;
use crate::execution_worker::{CancelDispatchReport, CancelScope, CancelTarget, ControlCommand};
use crate::{EngineConfig, LedgerAction, LedgerOrderState, TradingMode};
use hft_core::{
    AccountCapability, AccountId, HftError, HftResult, OrderId, Price, ProductType, Quantity, Side,
    Symbol, VenueId,
};
use ports::{
    AccountBalance, AccountExecutionAdmission, AccountExecutionEnvironment,
    AccountExternalReadback, AccountReadbackState, AssetInventoryCapability, AssetInventoryRecord,
    ExecutionEvent, OrderStatus,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};

#[tokio::test]
async fn emergency_releases_engine_lock_before_waiting_for_worker() {
    let engine_value = Engine::new(EngineConfig::default());
    let engine = Arc::new(Mutex::new(engine_value));
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine.clone(), Some(worker_tx), true);
    let worker_engine = engine.clone();
    let worker = tokio::spawn(async move {
        let command = worker_rx.recv().await.expect("control command");
        let engine = worker_engine.lock().await;
        assert_eq!(engine.trading_mode(), TradingMode::Emergency);
        drop(engine);
        match command {
            ControlCommand::EnterEmergency { targets, reply } => {
                assert!(targets.is_empty());
                reply
                    .send(CancelDispatchReport::default())
                    .expect("send report");
            }
            _ => panic!("unexpected control command"),
        }
    });

    let report = control.emergency_stop(true).await.expect("emergency stop");
    assert!(report.is_complete());
    worker.await.expect("worker task");
}

#[tokio::test]
async fn emergency_without_cancellation_drains_and_closes_worker_intake() {
    struct RecordingClient(Arc<std::sync::Mutex<(usize, usize)>>);

    #[async_trait::async_trait]
    impl ports::ExecutionClient for RecordingClient {
        fn price_protection(&self) -> ports::ExecutionPriceProtection {
            ports::ExecutionPriceProtection::VenueQuote
        }

        fn is_simulated_execution(&self) -> bool {
            true
        }

        async fn place_order(&mut self, _: ports::OrderIntent) -> HftResult<OrderId> {
            self.0.lock().unwrap().0 += 1;
            Ok(OrderId("unexpected-placement".into()))
        }

        async fn cancel_order(&mut self, _: &OrderId) -> HftResult<()> {
            self.0.lock().unwrap().1 += 1;
            Ok(())
        }

        async fn modify_order(
            &mut self,
            _: &OrderId,
            _: Option<Quantity>,
            _: Option<Price>,
        ) -> HftResult<OrderId> {
            unreachable!("stop must not modify existing orders")
        }

        async fn execution_stream(&self) -> HftResult<ports::BoxStream<ExecutionEvent>> {
            Ok(Box::pin(futures::stream::pending()))
        }

        async fn list_open_orders(&self) -> HftResult<Vec<ports::OpenOrder>> {
            Ok(Vec::new())
        }

        async fn connect(&mut self) -> HftResult<()> {
            Ok(())
        }

        async fn disconnect(&mut self) -> HftResult<()> {
            Ok(())
        }

        async fn health(&self) -> ports::ConnectionHealth {
            ports::ConnectionHealth {
                connected: true,
                latency_ms: None,
                last_heartbeat: hft_core::now_micros(),
            }
        }
    }

    let existing_order = OrderId("existing-open-order".into());
    let mut engine_value = Engine::new(EngineConfig::default());
    seed_admitted_open_order(
        &mut engine_value,
        SeedOrderSpec {
            order_id: existing_order.clone(),
            client_order_id: "cid-existing-open",
            account_id: Some(AccountId("paper".into())),
            venue: Some(VenueId::MOCK),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            qty: Quantity::from_f64(1.0).unwrap(),
            limit_price: Price::from_f64(100.0).unwrap(),
            strategy_id: "stop-test",
        },
    );
    let engine = Arc::new(Mutex::new(engine_value));
    let (mut queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let envelope = || {
        ports::OrderIntentEnvelope::new(
            ports::OrderIntent {
                symbol: Symbol::new("BTCUSDT"),
                asset_class: hft_core::AssetClass::Crypto,
                product_type: ProductType::Spot,
                compliance_context: hft_core::ComplianceContext::default(),
                side: Side::Buy,
                quantity: Quantity::from_f64(1.0).unwrap(),
                order_type: hft_core::OrderType::Limit,
                price: Some(Price::from_f64(100.0).unwrap()),
                time_in_force: hft_core::TimeInForce::GTC,
                strategy_id: "stop-test".into(),
                target_venue: Some(VenueId::MOCK),
            },
            ports::OrderIntentLifecycle::new(hft_core::now_micros(), u64::MAX),
        )
        .with_account_id(AccountId("paper".into()))
    };
    let queued = envelope();
    let queued_id = OrderId(queued.client_order_id.clone());
    queues.send_envelope(queued).unwrap();
    let calls = Arc::new(std::sync::Mutex::new((0, 0)));
    let (worker_tx, worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine.clone(), Some(worker_tx), true);

    // Stopping must wait for the real worker to reject every queued intent.
    let mut stopping = Box::pin(control.emergency_stop(false));
    assert!(futures::poll!(stopping.as_mut()).is_pending());
    let worker = crate::execution_worker::ExecutionWorker::new(
        crate::ExecutionWorkerConfig {
            ack_timeout_ms: 0,
            reconcile_interval_ms: 0,
            ..Default::default()
        },
        worker_queues,
        vec![Box::new(RecordingClient(calls.clone()))],
        worker_rx,
    );
    let worker = tokio::spawn(worker.run());
    let report = tokio::time::timeout(Duration::from_secs(1), stopping)
        .await
        .expect("worker stop acknowledgement")
        .expect("stop without cancellation");
    assert_eq!(report.requested, 0);
    let mut events = Vec::new();
    queues.receive_events_into(&mut events);
    assert!(events.iter().any(|event| matches!(event,
        ExecutionEvent::OrderReject { order_id, reason, .. }
            if order_id == &queued_id && reason.contains("intake disabled by control")
    )));

    // Intake remains closed after the acknowledgement, including late producers.
    let late = envelope();
    let late_id = OrderId(late.client_order_id.clone());
    queues.send_envelope(late).unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            queues.receive_events_into(&mut events);
            if events.iter().any(|event| {
                matches!(event,
                    ExecutionEvent::OrderReject { order_id, reason, .. }
                        if order_id == &late_id && reason.contains("intake disabled by control")
                )
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("late intent rejected");
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    assert_eq!(*calls.lock().unwrap(), (0, 0));
    let engine = engine.lock().await;
    assert_eq!(engine.trading_mode(), TradingMode::Paused);
    assert_eq!(
        engine
            .account_ledger()
            .order_by_id(&existing_order)
            .unwrap()
            .state,
        LedgerOrderState::Accepted
    );
}

#[tokio::test]
async fn emergency_without_cancellation_requires_worker_acknowledgement() {
    let engine = Arc::new(Mutex::new(Engine::new(EngineConfig::default())));
    let (worker_tx, worker_rx) = mpsc::unbounded_channel();
    drop(worker_rx);
    let control = ExecutionControlHandle::new(engine.clone(), Some(worker_tx), true);

    assert!(control.emergency_stop(false).await.is_err());
    assert_eq!(engine.lock().await.trading_mode(), TradingMode::Paused);
}

#[tokio::test]
async fn authoritative_exchange_only_cancel_preserves_venue_and_account_routing() {
    let engine = Arc::new(Mutex::new(Engine::new(EngineConfig::default())));
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true);
    let account_id = AccountId("poly-main".to_string());
    let worker = tokio::spawn({
        let account_id = account_id.clone();
        async move {
            match worker_rx.recv().await.expect("control command") {
                ControlCommand::CancelOrders {
                    targets,
                    scope: CancelScope::Explicit,
                    reply,
                } => {
                    assert_eq!(targets.len(), 1);
                    assert_eq!(targets[0].venue, Some(VenueId::POLYMARKET));
                    assert_eq!(targets[0].account_id.as_ref(), Some(&account_id));
                    reply
                        .send(CancelDispatchReport {
                            requested: 1,
                            submitted: vec![targets[0].order_id.clone()],
                            failures: Vec::new(),
                        })
                        .expect("send cancellation report");
                }
                _ => panic!("unexpected control command"),
            }
        }
    });

    let report = control
        .cancel_authoritative_order(
            OrderId("venue-order-1".to_string()),
            Symbol::new("123"),
            Some(VenueId::POLYMARKET),
            Some(account_id),
        )
        .await
        .expect("authoritative cancellation");
    assert!(report.is_complete());
    worker.await.expect("worker task");
}

#[tokio::test]
async fn active_degrade_preserves_known_queued_reservations() {
    let mut initial = Engine::new(EngineConfig::default());
    let admitted = ports::OrderIntentEnvelope::new(
        ports::OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(Decimal::ONE),
                order_type: hft_core::OrderType::Limit,
                price: Some(Price(Decimal::from(60))),
                time_in_force: hft_core::TimeInForce::GTC,
                strategy_id: "degrade-test".into(),
            },
            Some(VenueId::MOCK),
        ),
        ports::OrderIntentLifecycle::new(hft_core::now_micros(), u64::MAX),
    );
    initial
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: admitted,
            timestamp_us: hft_core::now_micros(),
        })
        .unwrap();
    let before = initial.export_ledger_checkpoint().canonical_state_digest;
    assert!(initial.ensure_risk_resume_ready().is_err());
    let engine = Arc::new(Mutex::new(initial));
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine.clone(), Some(worker_tx), true);

    control.enter_degrade_mode().await.unwrap();

    let engine = engine.lock().await;
    assert_eq!(engine.trading_mode(), TradingMode::Degraded);
    assert_eq!(
        engine.export_ledger_checkpoint().canonical_state_digest,
        before
    );
    assert!(engine.ensure_risk_resume_ready().is_err());
    assert!(
        worker_rx.try_recv().is_err(),
        "active degrade must not change intake"
    );
}

#[tokio::test]
async fn replacement_round_trips_through_execution_worker_control() {
    let mut engine = Engine::new(EngineConfig::default());
    seed_admitted_open_order(
        &mut engine,
        SeedOrderSpec {
            order_id: OrderId("venue-order-1".to_string()),
            client_order_id: "admitted-client",
            account_id: None,
            venue: Some(VenueId::POLYMARKET),
            symbol: Symbol::new("123"),
            side: Side::Buy,
            qty: Quantity(Decimal::from(3)),
            limit_price: Price(Decimal::new(60, 2)),
            strategy_id: "test",
        },
    );
    let engine = Arc::new(Mutex::new(engine));
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true);
    let worker = tokio::spawn(async move {
        match worker_rx.recv().await.expect("control command") {
            ControlCommand::ReplaceOrder {
                order_id,
                symbol,
                new_quantity,
                new_price,
                reply,
            } => {
                assert_eq!(order_id.0, "venue-order-1");
                assert_eq!(symbol.as_str(), "123");
                assert_eq!(new_quantity, Some(Quantity(Decimal::from(2))));
                assert_eq!(new_price, Some(Price(Decimal::new(51, 2))));
                reply.send(Ok(())).expect("send replacement result");
            }
            _ => panic!("unexpected control command"),
        }
    });

    control
        .replace_order(
            OrderId("venue-order-1".to_string()),
            Symbol::new("123"),
            Some(Quantity(Decimal::from(2))),
            Some(Price(Decimal::new(51, 2))),
        )
        .await
        .expect("replace order");
    worker.await.expect("worker task");
}

#[tokio::test]
async fn replacement_rejects_unknown_partial_and_quantity_increasing_orders() {
    let order_id = OrderId("venue-order-1".to_string());
    let symbol = Symbol::new("123");
    let mut engine = Engine::new(EngineConfig::default());
    seed_admitted_open_order(
        &mut engine,
        SeedOrderSpec {
            order_id: order_id.clone(),
            client_order_id: "admitted-venue-order-1",
            account_id: None,
            venue: Some(VenueId::POLYMARKET),
            symbol: symbol.clone(),
            side: Side::Buy,
            qty: Quantity(Decimal::from(3)),
            limit_price: Price(Decimal::new(50, 2)),
            strategy_id: "test",
        },
    );
    engine
        .account_ledger
        .apply(LedgerAction::ApplyFill {
            order_id: order_id.clone(),
            fill_id: "partial-1".into(),
            price: Price(Decimal::new(50, 2)),
            quantity: Quantity(Decimal::ONE),
            timestamp_us: hft_core::now_micros(),
        })
        .unwrap();
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(Arc::new(Mutex::new(engine)), Some(worker_tx), true);

    let unknown = control
        .replace_order(
            OrderId("unknown".to_string()),
            symbol.clone(),
            Some(Quantity(Decimal::ONE)),
            None,
        )
        .await
        .expect_err("unknown replacement must fail");
    assert!(unknown.to_string().contains("OMS-tracked"));

    let partial = control
        .replace_order(order_id, symbol, Some(Quantity(Decimal::from(4))), None)
        .await
        .expect_err("partial replacement must fail before quantity evaluation");
    assert!(partial.to_string().contains("partially filled"));
    assert!(
        worker_rx.try_recv().is_err(),
        "rejected replacements must not reach the worker"
    );

    let mut engine = Engine::new(EngineConfig::default());
    seed_admitted_open_order(
        &mut engine,
        SeedOrderSpec {
            order_id: OrderId("unfilled-order".to_string()),
            client_order_id: "admitted-unfilled-order",
            account_id: None,
            venue: Some(VenueId::POLYMARKET),
            symbol: Symbol::new("123"),
            side: Side::Buy,
            qty: Quantity(Decimal::from(3)),
            limit_price: Price(Decimal::ONE),
            strategy_id: "test",
        },
    );
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(Arc::new(Mutex::new(engine)), Some(worker_tx), true);
    let increase = control
        .replace_order(
            OrderId("unfilled-order".to_string()),
            Symbol::new("123"),
            Some(Quantity(Decimal::from(4))),
            None,
        )
        .await
        .expect_err("quantity-increasing replacement must fail");
    assert!(increase.to_string().contains("cannot increase"));
    assert!(
        worker_rx.try_recv().is_err(),
        "risk-increasing replacement must not reach the worker"
    );
}

#[tokio::test]
async fn emergency_resume_does_not_reenable_worker_intake() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.emergency_exit();
    let engine = Arc::new(Mutex::new(engine));
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true);

    let error = control
        .resume_trading()
        .await
        .expect_err("sticky emergency");
    assert!(error.to_string().contains("sticky"));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), worker_rx.recv())
            .await
            .is_err(),
        "resume must not send an intake-enable command while emergency-latched"
    );
}

/// Same 100 ms worker stall on both revisions. Check causality, not a wall-clock budget.
#[tokio::test]
async fn emergency_preempts_guarded_reconciliation_before_snapshot_returns() {
    let mut initial = Engine::new(EngineConfig::default());
    initial.set_trading_mode(TradingMode::Normal);
    let engine = Arc::new(Mutex::new(initial));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine.clone(), Some(tx), true);
    let other = control.clone();
    let reconcile = tokio::spawn(async move { other.reconcile_guarded(false).await });
    let Some(ControlCommand::SetIntake {
        enabled: false,
        reply,
    }) = rx.recv().await
    else {
        panic!("expected intake barrier");
    };
    reply.send(Ok(())).unwrap();
    let Some(ControlCommand::Reconcile {
        reply: snapshot, ..
    }) = rx.recv().await
    else {
        panic!("expected reconcile");
    };

    let mut stop = Box::pin(control.emergency_stop(true));
    let started = std::time::Instant::now();
    assert!(futures::poll!(stop.as_mut()).is_pending());
    let latched = engine.lock().await.trading_mode() == TradingMode::Emergency;
    let early = rx.try_recv().ok();
    let dispatched_early = early.is_some();
    let early_us = started.elapsed().as_micros();

    tokio::time::sleep(Duration::from_millis(100)).await;
    snapshot
        .send(WorkerReconcileSnapshot {
            clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                client_index: 0,
                venue: Some(VenueId::POLYMARKET),
                open_orders: Ok(Vec::new()),
                ..Default::default()
            }],
        })
        .unwrap();

    let mut reenabled = false;
    let mut next = early;
    let mut dispatch_us = None;
    let report = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let command = match next.take() {
                Some(command) => command,
                None => tokio::select! {
                    result = &mut stop => break result.unwrap(),
                    command = rx.recv() => command.unwrap(),
                },
            };
            match command {
                ControlCommand::EnterEmergency { reply, .. } => {
                    dispatch_us = Some(if dispatched_early {
                        early_us
                    } else {
                        started.elapsed().as_micros()
                    });
                    reply.send(CancelDispatchReport::default()).unwrap();
                }
                ControlCommand::SetIntake { enabled, reply } => {
                    reenabled |= enabled;
                    reply.send(Ok(())).unwrap();
                }
                _ => panic!("unexpected worker command"),
            }
        }
    })
    .await
    .expect("emergency reply");
    assert!(report.is_complete());
    let outcome = reconcile.await.unwrap();
    eprintln!("snapshot_delay_ms=100 emergency_dispatch_us={} latched_before_reply={latched} reenabled={reenabled}", dispatch_us.unwrap());
    assert!(latched && dispatched_early);
    assert!(!reenabled && rx.is_empty());
    assert!(matches!(outcome, Err(HftError::Risk(_))));
    assert_eq!(engine.lock().await.trading_mode(), TradingMode::Emergency);
}

#[tokio::test]
async fn emergency_supersedes_in_flight_resume_ack() {
    let mut initial = Engine::new(EngineConfig::default());
    initial.pause_trading();
    let (tx, mut rx) = mpsc::unbounded_channel();
    initial.set_execution_control_sender(tx.clone());
    assert!(matches!(
        rx.try_recv(),
        Ok(ControlCommand::SetIntake { enabled: false, .. })
    ));
    let engine = Arc::new(Mutex::new(initial));
    let control = ExecutionControlHandle::new(engine.clone(), Some(tx), true);
    let mut resume = Box::pin(control.resume_trading());
    assert!(futures::poll!(resume.as_mut()).is_pending());
    let Ok(ControlCommand::SetIntake {
        enabled: true,
        reply: enable,
    }) = rx.try_recv()
    else {
        panic!("expected intake enable");
    };
    let mut stop = Box::pin(control.emergency_stop(true));
    assert!(futures::poll!(stop.as_mut()).is_pending());
    assert!(matches!(
        rx.try_recv(),
        Ok(ControlCommand::SetIntake { enabled: false, .. })
    ));
    let Ok(ControlCommand::EnterEmergency { reply, .. }) = rx.try_recv() else {
        panic!("emergency must not wait for enable ACK");
    };
    assert_eq!(engine.lock().await.trading_mode(), TradingMode::Emergency);
    enable.send(Ok(())).unwrap();
    assert!(futures::poll!(resume.as_mut()).is_pending());
    let Ok(ControlCommand::SetIntake {
        enabled: false,
        reply: disable,
    }) = rx.try_recv()
    else {
        panic!("a stale ACK must close intake");
    };
    reply.send(CancelDispatchReport::default()).unwrap();
    disable.send(Ok(())).unwrap();
    assert!(stop.await.unwrap().is_complete());
    assert!(matches!(resume.await, Err(HftError::Risk(_))));
    assert_eq!(engine.lock().await.trading_mode(), TradingMode::Emergency);
    assert!(rx.is_empty());
}
