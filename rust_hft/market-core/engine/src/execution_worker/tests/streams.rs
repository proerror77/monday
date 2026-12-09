use super::*;
use hft_core::{OrderType, Price, Quantity, Side, Symbol};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Mutex as StdMutex;

#[tokio::test]
async fn downstream_backpressure_prevents_prefetching_the_next_adapter_event() {
    let queue_config = crate::ExecutionQueueConfig {
        intent_queue_capacity: 2,
        event_queue_capacity: 2,
        batch_size: 2,
    };
    let (_engine_queues, mut worker_queues) = crate::create_execution_queues(queue_config);
    worker_queues
        .send_event(ExecutionEvent::ConnectionStatus {
            connected: false,
            timestamp: 0,
        })
        .expect("fill the effective one-slot event ring");
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig {
            batch_size: 2,
            ..Default::default()
        },
        worker_queues,
        Vec::new(),
        control_rx,
    );
    let polls = Arc::new(AtomicUsize::new(0));
    let stream_polls = Arc::clone(&polls);
    let stream = futures::stream::unfold(0_u64, move |timestamp| {
        let stream_polls = Arc::clone(&stream_polls);
        async move {
            stream_polls.fetch_add(1, Ordering::AcqRel);
            Some((
                IndexedExecutionStreamItem::Event {
                    client_idx: 0,
                    result: Ok::<_, HftError>(ExecutionEvent::OrderCanceled {
                        order_id: OrderId(format!("event-{timestamp}")),
                        timestamp,
                    }),
                },
                timestamp + 1,
            ))
        }
    });
    worker.execution_streams.push(Box::pin(stream));

    let poll_task = tokio::spawn(async move { worker.poll_execution_events().await });
    for _ in 0..100 {
        if polls.load(Ordering::Acquire) > 0 {
            break;
        }
        tokio::task::yield_now().await;
    }

    assert_eq!(polls.load(Ordering::Acquire), 1);
    assert!(
        !poll_task.is_finished(),
        "first event must be backpressured"
    );
    poll_task.abort();
    let _ = poll_task.await;
}

#[tokio::test]
async fn stream_uncertainty_stale_private_state_rejects_action_until_reconciled() {
    let now = now_micros();
    let max_age = ExecutionWorkerConfig::default().private_stream_stale_us;
    for (heartbeat, connected) in [
        (0, true),
        (now - max_age - 1, true),
        (u64::MAX, true),
        (now, false),
    ] {
        let known_ids = [
            OrderId("venue-known".to_string()),
            OrderId("client-provisional".to_string()),
        ];
        let state = Arc::new(StdMutex::new(MockExecutionState {
            last_heartbeat: Some(heartbeat),
            healthy: Some(connected),
            open_orders: known_ids
                .iter()
                .map(|id| OpenOrder {
                    order_id: OrderId(format!("exchange-{}", id.0)),
                    client_order_id: Some(id.0.clone()),
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    order_type: OrderType::Limit,
                    original_quantity: Quantity::from_f64(1.0).unwrap(),
                    remaining_quantity: Quantity::from_f64(1.0).unwrap(),
                    filled_quantity: Quantity::zero(),
                    price: Some(Price::from_f64(100.0).unwrap()),
                    status: ports::OrderStatus::Acknowledged,
                    created_at: now,
                    updated_at: now,
                })
                .collect(),
            ..Default::default()
        }));
        let client = MockExecutionClient {
            state: Arc::clone(&state),
            place_error: false,
            list_error: false,
            cancel_error: false,
        };
        let (mut engine_queues, worker_queues) =
            crate::create_execution_queues(crate::ExecutionQueueConfig::default());
        let account = AccountId("stream-freshness-test".to_string());
        for symbol in ["BTCUSDT", "ETHUSDT"] {
            engine_queues
                .send_intent(account.clone(), create_test_intent(symbol))
                .expect("queue qualified intent");
        }
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut worker = ExecutionWorker::new(
            ExecutionWorkerConfig::default(),
            worker_queues,
            vec![Box::new(client)],
            rx,
        );
        bind_ready_spot_admission(&mut worker, account.clone(), 0, VenueId::BYBIT);
        for id in &known_ids {
            worker.order_to_client.insert(id.clone(), 0);
            worker.tracked_orders.insert(
                id.clone(),
                TrackedOrder {
                    symbol: Symbol::new("BTCUSDT"),
                    strategy_id: "test".to_string(),
                    venue: Some(VenueId::BYBIT),
                    account_id: Some(account.clone()),
                    side: Side::Buy,
                    limit_price: Some(Price::from_f64(100.0).unwrap()),
                    remaining_quantity: Quantity::from_f64(1.0).unwrap(),
                    processed_fill_ids: HashSet::new(),
                },
            );
        }
        let mut queued = worker.queues.receive_envelopes();
        let rejected_ids: HashSet<_> = queued
            .iter()
            .map(|envelope| OrderId(envelope.client_order_id.clone()))
            .collect();
        worker.process_order_intents(&mut queued).await;

        assert!(state.lock().unwrap().placed.is_empty());
        assert_eq!(worker.stats.orders_failed, 2);
        assert!(!worker.accepting_intents);
        assert!(worker.stream_recovery_pending);
        assert_eq!(
            state
                .lock()
                .unwrap()
                .canceled
                .iter()
                .cloned()
                .collect::<HashSet<_>>(),
            known_ids.iter().cloned().collect::<HashSet<_>>()
        );
        assert!(known_ids
            .iter()
            .all(|id| worker.tracked_orders.contains_key(id)));
        let mut events = Vec::new();
        engine_queues.receive_events_into(&mut events);
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    ExecutionEvent::OrderReject { order_id, .. } => Some(order_id.clone()),
                    _ => None,
                })
                .collect::<HashSet<_>>(),
            rejected_ids
        );

        // Even a complete REST order snapshot cannot override stale private-stream truth.
        worker.update_connection_tracking(
            0,
            &ExecutionEvent::ConnectionStatus {
                connected: true,
                timestamp: now_micros(),
            },
        );
        assert!(worker.reconcile_open_orders().await);
        assert!(!worker.accepting_intents);
        {
            let mut state = state.lock().unwrap();
            state.last_heartbeat = None;
            state.healthy = Some(true);
        }
        worker.enforce_private_stream_truth().await;
        assert!(
            !worker.accepting_intents,
            "fresh heartbeat alone cannot re-arm intake"
        );
        let (reply, result) = oneshot::channel();
        worker
            .handle_control_command(ControlCommand::SetIntake {
                enabled: true,
                reply,
            })
            .await;
        assert!(result.await.unwrap().is_err());
        assert!(worker.reconcile_open_orders().await);
        assert!(worker.accepting_intents);
        assert!(!worker.stream_recovery_pending);
        assert_eq!(state.lock().unwrap().canceled.len(), 2);
    }
}

#[tokio::test]
async fn stream_uncertainty_mid_batch_staleness_rejects_next_action_and_cancels_first() {
    let state = Arc::new(StdMutex::new(MockExecutionState {
        heartbeat_after_first_place: Some(0),
        ..Default::default()
    }));
    let client = MockExecutionClient {
        state: Arc::clone(&state),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let account = AccountId("mid-batch-staleness".to_string());
    for symbol in ["BTCUSDT", "ETHUSDT"] {
        engine_queues
            .send_intent(account.clone(), create_test_intent(symbol))
            .unwrap();
    }
    let (_tx, rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        rx,
    );
    bind_ready_spot_admission(&mut worker, account, 0, VenueId::BYBIT);
    let mut queued = worker.queues.receive_envelopes();
    worker.process_order_intents(&mut queued).await;

    let state = state.lock().unwrap();
    assert_eq!(state.placed, vec![Symbol::new("BTCUSDT")]);
    assert_eq!(state.canceled, vec![OrderId("placed".to_string())]);
    assert_eq!(worker.stats.orders_failed, 1);
    assert!(!worker.accepting_intents);
    assert!(worker.stream_recovery_pending);
    assert!(worker
        .tracked_orders
        .contains_key(&OrderId("placed".to_string())));
}

#[tokio::test]
async fn stream_barrier_ignores_old_ready_until_matching_tail_after_fill_fee() {
    let client = MockExecutionClient {
        state: Arc::new(StdMutex::new(MockExecutionState {
            healthy: Some(true),
            ..Default::default()
        })),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig {
            batch_size: 1,
            ..Default::default()
        },
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    let fill_id = "startup-fill".to_string();
    let events = vec![
        ExecutionEvent::ExecutionStreamBarrier {
            stream_id: 2,
            timestamp: 1,
        },
        ExecutionEvent::ConnectionStatus {
            connected: true,
            timestamp: 2,
        },
        ExecutionEvent::ExecutionStreamSynchronized {
            stream_id: 1,
            connected: true,
            timestamp: 3,
        },
        ExecutionEvent::Fill {
            order_id: OrderId("logical-1".to_string()),
            price: Price::from_f64(0.5).unwrap(),
            quantity: Quantity::from_f64(1.0).unwrap(),
            timestamp: 4,
            fill_id: fill_id.clone(),
        },
        ExecutionEvent::FeeCharged {
            order_id: OrderId("logical-1".to_string()),
            amount: rust_decimal::Decimal::new(1, 2),
            timestamp: 4,
            fill_id,
        },
        ExecutionEvent::ExecutionStreamSynchronized {
            stream_id: 2,
            connected: true,
            timestamp: 5,
        },
    ];
    worker
        .execution_streams
        .push(Box::pin(futures::stream::iter(events.into_iter().map(
            |event| IndexedExecutionStreamItem::Event {
                client_idx: 0,
                result: Ok::<_, HftError>(event),
            },
        ))));

    for _ in 0..5 {
        assert_eq!(worker.poll_execution_events().await, 1);
        assert!(!worker.accepting_intents);
        assert_eq!(worker.client_stream_barriers[0], Some(2));
        assert!(!worker.client_connected[0]);
    }

    assert_eq!(worker.poll_execution_events().await, 1);
    assert!(!worker.accepting_intents);
    assert!(worker.stream_recovery_pending);
    assert_eq!(worker.client_stream_barriers[0], None);
    assert_eq!(worker.client_engine_ack_pending[0], Some(2));

    for _ in 0..40 {
        engine_queues
            .send_intent(
                AccountId("recovery-test".to_string()),
                create_test_intent("BTCUSDT"),
            )
            .expect("queue stale recovery intent");
    }
    engine_queues.acknowledge_applied_execution_stream(2);
    assert_eq!(worker.poll_applied_execution_streams().await, 1);
    assert!(!worker.accepting_intents);
    assert!(worker.stream_recovery_pending);
    assert_eq!(worker.client_engine_ack_pending[0], None);
    assert!(worker.client_connected[0]);
    assert!(worker.queues.has_pending_intents());
    assert_eq!(worker.stats.orders_failed, 32);

    let mut remaining = worker.queues.receive_envelopes();
    worker.process_order_intents(&mut remaining).await;
    assert!(!worker.queues.has_pending_intents());
    assert_eq!(worker.stats.orders_failed, 40);
    assert!(worker.attempt_stream_recovery().await);
    assert!(worker.accepting_intents);
    assert!(!worker.stream_recovery_pending);
}

#[test]
fn replacement_barrier_cannot_be_overwritten_by_an_older_stream_backlog() {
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

    worker.update_connection_tracking(
        0,
        &ExecutionEvent::ExecutionStreamBarrier {
            stream_id: 20,
            timestamp: 1,
        },
    );
    worker.update_connection_tracking(
        0,
        &ExecutionEvent::ExecutionStreamBarrier {
            stream_id: 10,
            timestamp: 2,
        },
    );
    worker.update_connection_tracking(
        0,
        &ExecutionEvent::ExecutionStreamSynchronized {
            stream_id: 10,
            connected: true,
            timestamp: 3,
        },
    );

    assert_eq!(worker.client_latest_stream_id[0], 20);
    assert_eq!(worker.client_stream_barriers[0], Some(20));
    assert_eq!(worker.client_engine_ack_pending[0], None);
    assert!(!worker.client_connected[0]);

    worker.update_connection_tracking(
        0,
        &ExecutionEvent::ExecutionStreamSynchronized {
            stream_id: 20,
            connected: true,
            timestamp: 4,
        },
    );
    assert_eq!(worker.client_stream_barriers[0], None);
    assert_eq!(worker.client_engine_ack_pending[0], Some(20));
    assert!(worker.client_connected[0]);
}

#[tokio::test]
async fn synchronized_marker_retries_recovery_after_current_health_recovers() {
    let state = Arc::new(StdMutex::new(MockExecutionState {
        healthy: Some(false),
        ..Default::default()
    }));
    let client = MockExecutionClient {
        state: Arc::clone(&state),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig {
            batch_size: 1,
            ..Default::default()
        },
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    worker
        .execution_streams
        .push(Box::pin(futures::stream::iter(
            [
                ExecutionEvent::ExecutionStreamBarrier {
                    stream_id: 7,
                    timestamp: 1,
                },
                ExecutionEvent::ExecutionStreamSynchronized {
                    stream_id: 7,
                    connected: true,
                    timestamp: 2,
                },
            ]
            .into_iter()
            .map(|event| IndexedExecutionStreamItem::Event {
                client_idx: 0,
                result: Ok::<_, HftError>(event),
            }),
        )));

    assert_eq!(worker.poll_execution_events().await, 1);
    assert_eq!(worker.poll_execution_events().await, 1);
    assert_eq!(worker.client_engine_ack_pending[0], Some(7));
    engine_queues.acknowledge_applied_execution_stream(7);
    assert_eq!(worker.poll_applied_execution_streams().await, 1);
    assert!(!worker.accepting_intents);
    assert!(worker.stream_recovery_pending);
    assert_eq!(worker.client_stream_barriers[0], None);
    assert_eq!(worker.client_engine_ack_pending[0], None);

    state.lock().unwrap().healthy = Some(true);
    worker.last_stream_recovery_attempt = Instant::now() - STREAM_RECOVERY_RETRY_INTERVAL;
    assert!(worker.retry_stream_recovery_if_due().await);
    assert!(worker.accepting_intents);
    assert!(!worker.stream_recovery_pending);
}

#[tokio::test]
async fn stream_completion_requires_an_explicit_finite_contract_and_healthy_client() {
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let live_client = MockExecutionClient {
        state: Arc::new(StdMutex::new(MockExecutionState::default())),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let mut live_worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(live_client)],
        control_rx,
    );
    live_worker.handle_execution_stream_completion(0).await;
    assert!(!live_worker.accepting_intents);
    assert!(live_worker.stream_recovery_pending);

    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let healthy_client = MockExecutionClient {
        state: Arc::new(StdMutex::new(MockExecutionState {
            finite_stream: true,
            ..Default::default()
        })),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let mut healthy_worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(healthy_client)],
        control_rx,
    );
    healthy_worker.handle_execution_stream_completion(0).await;
    assert!(healthy_worker.accepting_intents);
    assert!(!healthy_worker.stream_recovery_pending);

    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let disconnected_client = MockExecutionClient {
        state: Arc::new(StdMutex::new(MockExecutionState {
            healthy: Some(false),
            finite_stream: true,
            ..Default::default()
        })),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let mut disconnected_worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(disconnected_client)],
        control_rx,
    );
    disconnected_worker
        .handle_execution_stream_completion(0)
        .await;
    assert!(!disconnected_worker.accepting_intents);
    assert!(disconnected_worker.stream_recovery_pending);
}

#[tokio::test]
async fn one_live_client_stream_completion_latches_a_multi_client_worker() {
    let clients = (0..2)
        .map(|_| {
            Box::new(MockExecutionClient {
                state: Arc::new(StdMutex::new(MockExecutionState::default())),
                place_error: false,
                list_error: false,
                cancel_error: false,
            }) as Box<dyn ExecutionClient>
        })
        .collect();
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        clients,
        control_rx,
    );
    worker
        .execution_streams
        .push(Box::pin(futures::stream::iter([
            IndexedExecutionStreamItem::Completed { client_idx: 0 },
        ])));
    worker
        .execution_streams
        .push(Box::pin(futures::stream::pending::<
            IndexedExecutionStreamItem,
        >()));

    assert_eq!(worker.poll_execution_events().await, 0);
    assert!(!worker.accepting_intents);
    assert!(worker.stream_recovery_pending);
    assert!(!worker.client_connected[0]);
    assert!(worker.client_connected[1]);
    assert!(!worker.execution_streams.is_empty());
}

#[tokio::test]
async fn automatic_stream_recovery_does_not_override_operator_pause() {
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
    let (pause_tx, pause_rx) = oneshot::channel();
    worker
        .handle_control_command(ControlCommand::SetIntake {
            enabled: false,
            reply: pause_tx,
        })
        .await;
    assert!(pause_rx.await.expect("pause reply").is_ok());
    assert!(!worker.operator_intake_enabled);

    worker.latch_stream_recovery();
    assert!(worker.reconcile_open_orders().await);
    assert!(!worker.stream_recovery_pending);
    assert!(!worker.accepting_intents);

    let (resume_tx, resume_rx) = oneshot::channel();
    worker
        .handle_control_command(ControlCommand::SetIntake {
            enabled: true,
            reply: resume_tx,
        })
        .await;
    assert!(resume_rx.await.expect("resume reply").is_ok());
    assert!(worker.accepting_intents);
}

#[tokio::test]
async fn private_stream_event_gap_restores_intake_after_exact_order_match() {
    let local_id = OrderId("client-1".to_string());
    let state = Arc::new(StdMutex::new(MockExecutionState {
        open_orders: vec![OpenOrder {
            order_id: OrderId("exchange-7".to_string()),
            client_order_id: Some(local_id.0.clone()),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            order_type: OrderType::Limit,
            original_quantity: Quantity::from_f64(1.0).unwrap(),
            remaining_quantity: Quantity::from_f64(1.0).unwrap(),
            filled_quantity: Quantity::zero(),
            price: Some(Price::from_f64(100.0).unwrap()),
            status: ports::OrderStatus::Acknowledged,
            created_at: 1,
            updated_at: 1,
        }],
        ..Default::default()
    }));
    let client = MockExecutionClient {
        state,
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    worker.order_to_client.insert(local_id.clone(), 0);
    worker.tracked_orders.insert(
        local_id,
        TrackedOrder {
            symbol: Symbol::new("BTCUSDT"),
            strategy_id: "test".to_string(),
            venue: Some(VenueId::MOCK),
            account_id: None,
            side: Side::Buy,
            limit_price: Some(Price::from_f64(100.0).unwrap()),
            remaining_quantity: Quantity::from_f64(1.0).unwrap(),
            processed_fill_ids: HashSet::new(),
        },
    );
    worker.update_connection_tracking(
        0,
        &ExecutionEvent::ReconciliationRequired {
            reason: "broadcast subscriber lagged".to_string(),
            timestamp: 1,
        },
    );
    assert!(!worker.client_connected[0]);
    assert!(!worker.accepting_intents);

    worker.update_connection_tracking(
        0,
        &ExecutionEvent::ExecutionStreamBarrier {
            stream_id: 17,
            timestamp: 2,
        },
    );
    worker.update_connection_tracking(
        0,
        &ExecutionEvent::ExecutionStreamSynchronized {
            stream_id: 17,
            connected: true,
            timestamp: 3,
        },
    );
    assert!(!worker.accepting_intents);
    assert_eq!(worker.client_engine_ack_pending[0], Some(17));

    engine_queues.acknowledge_applied_execution_stream(17);
    assert_eq!(worker.poll_applied_execution_streams().await, 1);
    assert!(worker.accepting_intents);
    assert!(!worker.stream_recovery_pending);
}

#[tokio::test]
async fn private_stream_reconnect_stays_latched_when_local_order_is_missing() {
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
    let local_id = OrderId("client-missing".to_string());
    worker.order_to_client.insert(local_id.clone(), 0);
    worker.tracked_orders.insert(
        local_id,
        TrackedOrder {
            symbol: Symbol::new("BTCUSDT"),
            strategy_id: "test".to_string(),
            venue: Some(VenueId::MOCK),
            account_id: None,
            side: Side::Buy,
            limit_price: Some(Price::from_f64(100.0).unwrap()),
            remaining_quantity: Quantity::from_f64(1.0).unwrap(),
            processed_fill_ids: HashSet::new(),
        },
    );
    worker.update_connection_tracking(
        0,
        &ExecutionEvent::ConnectionStatus {
            connected: false,
            timestamp: 1,
        },
    );
    worker.update_connection_tracking(
        0,
        &ExecutionEvent::ConnectionStatus {
            connected: true,
            timestamp: 2,
        },
    );

    assert!(worker.reconcile_open_orders().await);
    assert!(!worker.accepting_intents);
    assert!(worker.stream_recovery_pending);
}
