use super::*;
use hft_core::{Price, Quantity, Side, Symbol};
use std::collections::HashSet;
use std::sync::Mutex as StdMutex;

#[test]
fn reconciliation_account_scope_requires_one_complete_identity() {
    let client = |client_index, account_id: Option<&str>| ClientReconcileSnapshot {
        client_index,
        venue: None,
        account_id: account_id.map(|value| AccountId(value.to_string())),
        open_orders: Ok(Vec::new()),
        balances: None,
        positions: None,
        recent_fills: None,
        ..Default::default()
    };

    let one_account = WorkerReconcileSnapshot {
        clients: vec![client(0, Some("account-1")), client(1, Some("account-1"))],
    };
    assert_eq!(
        one_account.account_id(),
        Some(AccountId("account-1".to_string()))
    );
    assert!(WorkerReconcileSnapshot {
        clients: vec![client(0, Some("account-1")), client(1, Some("account-2"))],
    }
    .account_id()
    .is_none());
    assert!(WorkerReconcileSnapshot {
        clients: vec![client(0, Some("account-1")), client(1, None)],
    }
    .account_id()
    .is_none());
}

#[tokio::test]
async fn emergency_disables_intake_before_cancel_dispatch() {
    let state = Arc::new(StdMutex::new(MockExecutionState::default()));
    let client = MockExecutionClient {
        state: state.clone(),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    engine_queues
        .send_intent(
            AccountId("emergency-test".to_string()),
            create_test_intent("ETHUSDT"),
        )
        .expect("queue intent");
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    let order_id = OrderId("open-order".to_string());
    worker.order_to_client.insert(order_id.clone(), 0);
    worker.tracked_orders.insert(
        order_id.clone(),
        TrackedOrder {
            symbol: Symbol::new("ETHUSDT"),
            strategy_id: "test_strategy".to_string(),
            venue: Some(VenueId::MOCK),
            account_id: None,
            side: Side::Buy,
            limit_price: Some(Price::from_f64(100.0).unwrap()),
            remaining_quantity: Quantity::from_f64(1.0).unwrap(),
            processed_fill_ids: HashSet::new(),
        },
    );
    let (reply, report) = oneshot::channel();

    worker
        .handle_control_command(ControlCommand::EnterEmergency {
            targets: Vec::new(),
            reply,
        })
        .await;
    let report = report.await.expect("emergency report");
    assert!(report.is_complete());

    let (resume_reply, resume_result) = oneshot::channel();
    worker
        .handle_control_command(ControlCommand::SetIntake {
            enabled: true,
            reply: resume_reply,
        })
        .await;
    assert!(resume_result.await.expect("resume result").is_err());

    let mut queued = worker.queues.receive_envelopes();
    worker.process_order_intents(&mut queued).await;
    let state = state.lock().unwrap();
    assert_eq!(state.canceled, vec![order_id]);
    assert!(state.placed.is_empty());
    assert_eq!(worker.stats.orders_failed, 1);
}

#[test]
fn replacement_policy_is_tracked_routable_and_non_increasing() {
    let client = MockExecutionClient {
        state: Arc::new(StdMutex::new(MockExecutionState::default())),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    let order_id = OrderId("replace-order".to_string());
    let symbol = Symbol::new("123");
    worker.order_to_client.insert(order_id.clone(), 0);
    worker.tracked_orders.insert(
        order_id.clone(),
        TrackedOrder {
            symbol: symbol.clone(),
            strategy_id: "test".to_string(),
            venue: Some(VenueId::POLYMARKET),
            account_id: None,
            side: Side::Buy,
            limit_price: Some(Price::from_f64(0.5).unwrap()),
            remaining_quantity: Quantity::from_f64(10.0).unwrap(),
            processed_fill_ids: HashSet::new(),
        },
    );

    assert_eq!(
        worker
            .validate_replacement(
                &order_id,
                &symbol,
                Some(Quantity::from_f64(8.0).unwrap()),
                Some(Price::from_f64(0.4).unwrap()),
            )
            .expect("non-increasing replacement"),
        0
    );
    assert!(worker
        .validate_replacement(
            &order_id,
            &symbol,
            Some(Quantity::from_f64(11.0).unwrap()),
            None,
        )
        .expect_err("quantity increase")
        .contains("cannot increase"));
    assert!(worker
        .validate_replacement(
            &order_id,
            &symbol,
            None,
            Some(Price::from_f64(0.6).unwrap()),
        )
        .expect_err("more aggressive buy price")
        .contains("more aggressive"));

    worker.emergency_latched = true;
    assert!(worker
        .validate_replacement(
            &order_id,
            &symbol,
            None,
            Some(Price::from_f64(0.4).unwrap())
        )
        .expect_err("emergency replacement")
        .contains("disabled"));
}

#[tokio::test]
async fn ambiguous_replacement_latches_intake_and_requires_reconciliation() {
    let state = Arc::new(StdMutex::new(MockExecutionState {
        modify_error: true,
        ..Default::default()
    }));
    let client = MockExecutionClient {
        state,
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    engine_queues
        .send_intent(
            AccountId("replacement-test".to_string()),
            create_test_intent("BTCUSDT"),
        )
        .expect("queue intent before ambiguous replacement");
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    let order_id = OrderId("replace-order".to_string());
    let symbol = Symbol::new("123");
    worker.order_to_client.insert(order_id.clone(), 0);
    worker.tracked_orders.insert(
        order_id.clone(),
        TrackedOrder {
            symbol: symbol.clone(),
            strategy_id: "test".to_string(),
            venue: Some(VenueId::MOCK),
            account_id: None,
            side: Side::Buy,
            limit_price: Some(Price::from_f64(0.5).unwrap()),
            remaining_quantity: Quantity::from_f64(10.0).unwrap(),
            processed_fill_ids: HashSet::new(),
        },
    );
    let (reply, result) = oneshot::channel();

    worker
        .handle_control_command(ControlCommand::ReplaceOrder {
            order_id: order_id.clone(),
            symbol,
            new_quantity: Some(Quantity::from_f64(8.0).unwrap()),
            new_price: Some(Price::from_f64(0.4).unwrap()),
            reply,
        })
        .await;

    assert!(result
        .await
        .expect("replacement result")
        .expect_err("ambiguous replacement")
        .contains("reconciliation required"));
    assert!(!worker.accepting_intents);
    assert!(worker.emergency_latched);
    assert!(worker.queues.receive_envelopes().is_empty());
    let mut events = Vec::new();
    engine_queues.receive_events_into(&mut events);
    assert!(matches!(
        events.as_slice(),
        [ExecutionEvent::OrderReject { .. }]
    ));
    let tracked = worker.tracked_orders.get(&order_id).unwrap();
    assert_eq!(
        tracked.remaining_quantity,
        Quantity::from_f64(10.0).unwrap()
    );
    assert_eq!(tracked.limit_price, Some(Price::from_f64(0.5).unwrap()));
}

#[test]
fn regular_cancel_scopes_include_only_matching_worker_tracked_orders() {
    let client = MockExecutionClient {
        state: Arc::new(StdMutex::new(MockExecutionState::default())),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    worker.tracked_orders.insert(
        OrderId("alpha-btc".to_string()),
        TrackedOrder {
            symbol: Symbol::new("BTCUSDT"),
            strategy_id: "alpha".to_string(),
            venue: Some(VenueId::MOCK),
            account_id: None,
            side: Side::Buy,
            limit_price: Some(Price::from_f64(100.0).unwrap()),
            remaining_quantity: Quantity::from_f64(1.0).unwrap(),
            processed_fill_ids: HashSet::new(),
        },
    );
    worker.tracked_orders.insert(
        OrderId("beta-eth".to_string()),
        TrackedOrder {
            symbol: Symbol::new("ETHUSDT"),
            strategy_id: "beta".to_string(),
            venue: Some(VenueId::MOCK),
            account_id: None,
            side: Side::Buy,
            limit_price: Some(Price::from_f64(100.0).unwrap()),
            remaining_quantity: Quantity::from_f64(1.0).unwrap(),
            processed_fill_ids: HashSet::new(),
        },
    );

    let all = worker.include_worker_tracked_orders(Vec::new(), &CancelScope::All);
    assert_eq!(all.len(), 2);

    let alpha = worker
        .include_worker_tracked_orders(Vec::new(), &CancelScope::Strategy("alpha".to_string()));
    assert_eq!(alpha.len(), 1);
    assert_eq!(alpha[0].order_id, OrderId("alpha-btc".to_string()));

    let eth = worker.include_worker_tracked_orders(
        Vec::new(),
        &CancelScope::Filter {
            symbol: Some(Symbol::new("ETHUSDT")),
            venue: Some(VenueId::MOCK),
        },
    );
    assert_eq!(eth.len(), 1);
    assert_eq!(eth[0].order_id, OrderId("beta-eth".to_string()));

    let explicit = worker.include_worker_tracked_orders(Vec::new(), &CancelScope::Explicit);
    assert!(explicit.is_empty());
}

#[tokio::test]
async fn reconciliation_snapshot_is_incomplete_on_client_error() {
    let client = MockExecutionClient {
        state: Arc::new(StdMutex::new(MockExecutionState::default())),
        place_error: false,
        list_error: true,
        cancel_error: false,
    };
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );

    let snapshot = worker
        .collect_reconcile_snapshot(false, false, false)
        .await
        .unwrap();
    assert_eq!(snapshot.clients.len(), 1);
    assert!(snapshot.clients[0].open_orders.is_err());
    assert!(!snapshot.is_complete());
}

#[tokio::test]
async fn spot_inventory_reuses_the_authoritative_balance_snapshot() {
    let state = Arc::new(StdMutex::new(MockExecutionState {
        balances: vec![AccountBalance {
            asset: "USDT".to_string(),
            available: rust_decimal::Decimal::from(90),
            frozen: rust_decimal::Decimal::from(10),
            total: rust_decimal::Decimal::from(100),
            usd_value: Some(rust_decimal::Decimal::from(100)),
        }],
        spot_inventory: true,
        ..Default::default()
    }));
    let client = MockExecutionClient {
        state: Arc::clone(&state),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );

    let snapshot = worker
        .collect_reconcile_snapshot(true, true, false)
        .await
        .unwrap();

    assert_eq!(state.lock().unwrap().balance_reads, 1);
    assert!(matches!(
        snapshot.clients[0].asset_inventory.as_ref(),
        Some(Ok(inventory))
            if inventory.len() == 1
                && inventory[0].locked == rust_decimal::Decimal::from(10)
    ));
}

#[test]
fn pause_readback_prefix_does_not_expand_to_later_reports() {
    let (mut engine, mut worker) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let empty_prefix = engine.pending_report_count();
    worker
        .send_event(ExecutionEvent::ConnectionStatus {
            connected: true,
            timestamp: 1,
        })
        .unwrap();
    let mut reports = Vec::new();
    engine.receive_reports_into(&mut reports, empty_prefix);
    assert!(reports.is_empty(), "an empty captured prefix stays empty");
    let prefix = engine.pending_report_count();
    worker
        .send_event(ExecutionEvent::ConnectionStatus {
            connected: true,
            timestamp: 2,
        })
        .unwrap();
    engine.receive_reports_into(&mut reports, prefix);
    assert!(matches!(
        reports.as_slice(),
        [crate::execution_queues::ExecutionReport {
            event: ExecutionEvent::ConnectionStatus { timestamp: 1, .. },
            ..
        }]
    ));
    assert_eq!(engine.pending_report_count(), 1);
}

#[tokio::test]
async fn pause_readback_prefix_applies_all_unsent_reports_before_snapshot() {
    for mode in [
        crate::TradingMode::Normal,
        crate::TradingMode::Degraded,
        crate::TradingMode::Paused,
        crate::TradingMode::Emergency,
    ] {
        let (engine, worker, state, control) = pause_readback_fixture();
        for index in 0..6 {
            engine
                .lock()
                .await
                .submit_order_intent_envelope(
                    pause_readback_intent(&format!("pause-{index}")),
                    now_micros(),
                    None,
                )
                .unwrap();
        }
        {
            let mut engine = engine.lock().await;
            match mode {
                crate::TradingMode::Normal => {}
                crate::TradingMode::Degraded => engine.enter_degrade_mode(),
                crate::TradingMode::Paused => engine.pause_trading(),
                crate::TradingMode::Emergency => {
                    engine.emergency_exit();
                }
            }
            assert_eq!(engine.trading_mode(), mode);
        }
        let queued_at_snapshot = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
        let (stop, stopped) = oneshot::channel();
        // No background Engine tick: the control barrier must apply the real worker reports.
        let driver = tokio::spawn(drive_pause_readback_worker(
            worker,
            engine.clone(),
            queued_at_snapshot.clone(),
            stopped,
        ));
        let result =
            tokio::time::timeout(Duration::from_secs(2), control.reconcile_guarded(true)).await;
        let _ = stop.send(());
        let worker = driver.await.unwrap();
        let report = result.expect("guarded readback is bounded").unwrap();
        assert_eq!(
            queued_at_snapshot.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(report.healthy);
        let engine = engine.lock().await;
        assert!(!engine.account_ledger().has_queued_orders());
        assert_eq!(engine.get_statistics().orders_rejected, 6);
        assert_eq!(engine.trading_mode(), mode);
        assert_eq!(
            worker.accepting_intents,
            matches!(
                mode,
                crate::TradingMode::Normal | crate::TradingMode::Degraded
            )
        );
        assert!(state.lock().unwrap().placed.is_empty());
        assert_eq!(state.lock().unwrap().balance_reads, 1);
    }
}

#[tokio::test]
async fn pause_readback_prefix_keeps_first_error_and_later_accounting() {
    let (engine, mut worker, state, control) = pause_readback_fixture();
    engine
        .lock()
        .await
        .submit_order_intent_envelope(pause_readback_intent("accepted"), now_micros(), None)
        .unwrap();
    let mut accepted = worker.queues.receive_envelopes();
    worker.process_order_intents(&mut accepted).await;
    engine.lock().await.tick().unwrap();
    let order_id = OrderId("placed".into());
    for index in 0..2 {
        worker
            .queues
            .send_event(ExecutionEvent::Fill {
                order_id: OrderId(format!("unknown-prefix-{index}")),
                price: Price(rust_decimal::Decimal::from(60)),
                quantity: Quantity(rust_decimal::Decimal::ONE),
                timestamp: now_micros(),
                fill_id: format!("unknown-fill-{index}"),
            })
            .unwrap();
    }
    for index in 0..2 {
        worker
            .queues
            .send_event(ExecutionEvent::FeeCharged {
                order_id: order_id.clone(),
                amount: -rust_decimal::Decimal::ONE,
                timestamp: now_micros(),
                fill_id: format!("invalid-negative-fee-{index}"),
            })
            .unwrap();
    }
    worker
        .queues
        .send_event(ExecutionEvent::Fill {
            order_id: order_id.clone(),
            price: Price(rust_decimal::Decimal::from(60)),
            quantity: Quantity(rust_decimal::Decimal::new(5, 1)),
            timestamp: now_micros(),
            fill_id: "valid-prefix-fill".into(),
        })
        .unwrap();
    worker
        .queues
        .send_event(ExecutionEvent::ExecutionStreamSynchronized {
            stream_id: 77,
            connected: true,
            timestamp: now_micros(),
        })
        .unwrap();
    let queued_at_snapshot = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
    let (stop, stopped) = oneshot::channel();
    let driver = tokio::spawn(drive_pause_readback_worker(
        worker,
        engine.clone(),
        queued_at_snapshot.clone(),
        stopped,
    ));
    let result =
        tokio::time::timeout(Duration::from_secs(2), control.reconcile_guarded(true)).await;
    let _ = stop.send(());
    let mut worker = driver.await.unwrap();
    let error = result
        .expect("failed readback is bounded")
        .expect_err("the first report failed");
    assert!(error
        .to_string()
        .contains("canonical account ledger retained fill for reconciliation"));
    let engine = engine.lock().await;
    assert_eq!(
        engine
            .account_ledger()
            .order_by_id(&order_id)
            .unwrap()
            .filled_qty,
        Quantity(rust_decimal::Decimal::new(5, 1))
    );
    assert_eq!(
        engine.get_account_view().positions[&Symbol::new("BTCUSDT")].quantity,
        Quantity(rust_decimal::Decimal::new(5, 1))
    );
    assert_eq!(engine.account_ledger().reconciliation_exceptions().len(), 4);
    assert_eq!(engine.trading_mode(), crate::TradingMode::Paused);
    assert!(engine.reconciliation_halted());
    assert!(!worker.accepting_intents);
    assert_eq!(worker.queues.try_receive_applied_execution_stream(), None);
    assert_eq!(state.lock().unwrap().balance_reads, 0);
    assert_eq!(
        queued_at_snapshot.load(std::sync::atomic::Ordering::SeqCst),
        usize::MAX
    );
}

#[tokio::test]
async fn disabling_intake_acknowledges_only_after_queued_intents_are_rejected() {
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    engine_queues
        .send_intent(
            AccountId("intake-test".to_string()),
            create_test_intent("BTCUSDT"),
        )
        .expect("queue intent before reconciliation barrier");
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        Vec::new(),
        control_rx,
    );
    let (reply, result) = oneshot::channel();

    worker
        .handle_control_command(ControlCommand::SetIntake {
            enabled: false,
            reply,
        })
        .await;

    assert_eq!(result.await.expect("intake barrier reply"), Ok(()));
    assert!(worker.queues.receive_envelopes().is_empty());
    assert!(!worker.accepting_intents);
    assert_eq!(worker.stats.intents_processed, 1);
    assert_eq!(worker.stats.orders_failed, 1);
    let mut events = Vec::new();
    engine_queues.receive_events_into(&mut events);
    assert!(matches!(
        events.as_slice(),
        [ExecutionEvent::OrderReject { .. }]
    ));
}

#[tokio::test]
async fn ambiguous_cancel_latches_intake_and_reports_unknown_outcome() {
    let client = MockExecutionClient {
        state: Arc::new(StdMutex::new(MockExecutionState::default())),
        place_error: false,
        list_error: false,
        cancel_error: true,
    };
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    let order_id = OrderId("client-42".to_string());

    let report = worker
        .dispatch_cancellations(vec![CancelTarget {
            order_id: order_id.clone(),
            symbol: Symbol::new("BTCUSDT"),
            venue: None,
            account_id: None,
        }])
        .await;

    assert!(!worker.accepting_intents);
    assert!(worker.emergency_latched);
    assert!(matches!(
        report.failures.as_slice(),
        [CancelFailure {
            order_id: failed_id,
            outcome_unknown: true,
            ..
        }] if failed_id == &order_id
    ));
}

#[tokio::test]
async fn private_recovery_latch_still_allows_authoritative_exchange_only_cancel() {
    let state = Arc::new(StdMutex::new(MockExecutionState {
        healthy: Some(false),
        ..Default::default()
    }));
    let client = MockExecutionClient {
        state: state.clone(),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    worker.accepting_intents = false;
    worker.stream_recovery_pending = true;
    worker.client_connected[0] = false;
    worker.venue_to_client.insert(VenueId::POLYMARKET, 0);
    let external_id = OrderId("external-venue-order".to_string());
    let (reply, report) = oneshot::channel();

    worker
        .handle_control_command(ControlCommand::CancelOrders {
            targets: vec![CancelTarget {
                order_id: external_id.clone(),
                symbol: Symbol::new("123"),
                venue: Some(VenueId::POLYMARKET),
                account_id: None,
            }],
            scope: CancelScope::Explicit,
            reply,
        })
        .await;

    assert!(report.await.expect("cancel report").is_complete());
    assert_eq!(state.lock().unwrap().canceled, vec![external_id]);
    assert!(!worker.accepting_intents);
    assert!(worker.stream_recovery_pending);
}

#[derive(Default)]
struct SnapshotGate {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
    drained: std::sync::atomic::AtomicBool,
}

struct StalledSnapshot(Arc<SnapshotGate>);

#[async_trait::async_trait]
impl ExecutionClient for StalledSnapshot {
    fn supports_concurrent_dispatch(&self) -> bool {
        true
    }
    async fn place_order(&mut self, _: OrderIntent) -> HftResult<OrderId> {
        unreachable!()
    }
    async fn cancel_order(&mut self, _: &OrderId) -> HftResult<()> {
        unreachable!()
    }
    async fn cancel_order_concurrent(&self, _: &OrderId) -> HftResult<()> {
        Ok(())
    }
    async fn modify_order(
        &mut self,
        _: &OrderId,
        _: Option<Quantity>,
        _: Option<Price>,
    ) -> HftResult<OrderId> {
        unreachable!()
    }
    async fn execution_stream(&self) -> HftResult<BoxStream<ExecutionEvent>> {
        unreachable!()
    }
    async fn list_open_orders(&self) -> HftResult<Vec<OpenOrder>> {
        self.0.started.notify_one();
        self.0.release.notified().await;
        self.0
            .drained
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(vec![])
    }
    async fn connect(&mut self) -> HftResult<()> {
        unreachable!()
    }
    async fn disconnect(&mut self) -> HftResult<()> {
        unreachable!()
    }
    async fn health(&self) -> ConnectionHealth {
        unreachable!()
    }
}

async fn cancel_during_snapshot(timed: bool, backlog: usize) {
    let gate = Arc::new(SnapshotGate::default());
    let (_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (tx, rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(StalledSnapshot(gate.clone()))],
        rx,
    );
    let id = OrderId("cancel-during-snapshot".into());
    let (reply, snapshot) = oneshot::channel();
    let task = tokio::spawn(async move {
        worker
            .handle_control_command(ControlCommand::Reconcile {
                include_balances: false,
                include_positions: false,
                include_recent_fills: false,
                reply,
            })
            .await;
        while let Some(cmd) = worker.next_control() {
            worker.handle_control_command(cmd).await;
        }
        worker
    });
    gate.started.notified().await;
    let mut deferred = Vec::new();
    for _ in 0..backlog {
        let (reply, snapshot) = oneshot::channel();
        tx.send(ControlCommand::Reconcile {
            include_balances: false,
            include_positions: false,
            include_recent_fills: false,
            reply,
        })
        .unwrap();
        deferred.push(snapshot);
    }
    let pause = (backlog > 0).then(|| {
        let (reply, paused) = oneshot::channel();
        tx.send(ControlCommand::SetIntake {
            enabled: false,
            reply,
        })
        .unwrap();
        paused
    });
    let (reply, report) = oneshot::channel();
    let start = std::time::Instant::now();
    tx.send(ControlCommand::EnterEmergency {
        targets: vec![CancelTarget {
            order_id: id.clone(),
            symbol: Symbol::new("ETHUSDT"),
            venue: None,
            account_id: None,
        }],
        reply,
    })
    .unwrap();
    if timed {
        let release = gate.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            release.release.notify_one();
        });
    }
    let report = tokio::time::timeout(std::time::Duration::from_secs(5), report)
        .await
        .expect("cancel should not wait for snapshot")
        .unwrap();
    let elapsed = start.elapsed().as_micros();
    assert!(report.is_complete());
    assert_eq!(report.submitted, vec![id.clone()]);
    if !timed {
        assert!(!gate.drained.load(std::sync::atomic::Ordering::Acquire));
        gate.release.notify_one();
    }
    for stale in deferred {
        assert!(!stale.await.unwrap().is_complete());
    }
    if let Some(pause) = pause {
        assert!(
            pause.await.unwrap().is_err(),
            "overflow must not grant quiescence"
        );
    }
    let worker = task.await.unwrap();
    assert!(gate.drained.load(std::sync::atomic::Ordering::Acquire));
    assert!(worker.emergency_latched && !worker.accepting_intents);
    assert!(worker.in_flight_cancels.contains(&id));
    let complete = snapshot.await.unwrap().is_complete();
    if timed {
        eprintln!("snapshot_stall_ms=100 emergency_cancel_us={elapsed} stale_complete={complete}");
    } else {
        assert!(!complete);
    }
}

#[tokio::test]
async fn emergency_cancel_precedes_stalled_snapshot_release() {
    cancel_during_snapshot(false, 0).await;
}

#[tokio::test]
#[ignore = "manual 100 ms snapshot contention benchmark"]
async fn emergency_cancel_snapshot_latency() {
    for _ in 0..7 {
        cancel_during_snapshot(true, 0).await;
    }
}

#[tokio::test]
async fn emergency_preempts_saturated_reconcile_backlog_and_replies_to_every_waiter() {
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        cancel_during_snapshot(false, 64),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn prequeued_stop_does_not_start_a_new_snapshot_rpc() {
    let gate = Arc::new(SnapshotGate::default());
    let (_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (tx, rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(StalledSnapshot(gate.clone()))],
        rx,
    );
    let (reply, report) = oneshot::channel();
    tx.send(ControlCommand::EnterEmergency {
        targets: vec![],
        reply,
    })
    .unwrap();
    gate.release.notify_one();
    assert!(worker
        .collect_reconcile_snapshot(false, false, false)
        .await
        .is_none());
    assert!(report.await.unwrap().is_complete());
    assert!(!gate.drained.load(std::sync::atomic::Ordering::Acquire));
}
