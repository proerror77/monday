use super::*;
use hft_core::{OrderType, Price, Quantity, Side, Symbol};
use std::collections::HashSet;
use std::sync::Mutex as StdMutex;

#[tokio::test]
async fn traced_submission_records_response_without_polluting_market_latency() {
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(ConcurrentMockClient::new(1))],
        control_rx,
    );
    worker.venue_to_client.insert(VenueId::MOCK, 0);
    let mut intent = pause_readback_intent("latency-test");
    intent.lifecycle.timing.intent_emitted_mono_us = Some(hft_core::monotonic_micros());
    worker.process_order_intents(&mut vec![intent]).await;
    let stats = worker.latency_monitor().get_all_stats();
    assert_eq!(stats[&hft_core::LatencyStage::IntentToResponse].count, 1);
    assert_eq!(stats[&hft_core::LatencyStage::Submission].count, 1);
    assert!(!stats.contains_key(&hft_core::LatencyStage::EndToEnd));
}

#[test]
fn explicit_exchange_rejections_are_known_but_transport_failures_are_ambiguous() {
    assert!(!ExecutionWorker::submission_outcome_may_be_unknown(
        &HftError::RateLimit("429".to_string())
    ));
    assert!(!ExecutionWorker::submission_outcome_may_be_unknown(
        &HftError::Exchange("invalid quantity".to_string())
    ));
    assert!(!ExecutionWorker::submission_outcome_may_be_unknown(
        &HftError::SubmissionNotAttempted("private stream recovering".to_string())
    ));
    assert!(ExecutionWorker::submission_outcome_may_be_unknown(
        &HftError::Network("connection reset".to_string())
    ));
    assert!(ExecutionWorker::submission_outcome_may_be_unknown(
        &HftError::Execution("accepted response was malformed".to_string())
    ));
    assert!(ExecutionWorker::submission_outcome_may_be_unknown(
        &HftError::Serialization("malformed response".to_string())
    ));
}

#[tokio::test]
async fn routine_source_book_stale_rejects_only_that_intent_without_emergency_or_cancels() {
    let now = now_micros();
    let existing_id = OrderId("resting-order".to_string());
    let state = Arc::new(StdMutex::new(MockExecutionState {
        simulated: true,
        ..Default::default()
    }));
    let client = MockExecutionClient {
        state: Arc::clone(&state),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (_engine_queues, mut queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let market = crate::tests::execution_test_market(now, 100.0);
    let book_identity = market
        .orderbooks
        .keys()
        .next()
        .cloned()
        .expect("test market has an orderbook");
    let latest_seq = market.orderbooks[&book_identity].sequence;
    let snapshots = snapshot::SnapshotContainer::new(market);
    queues.set_market_reader(snapshots.reader());
    let (_tx, rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        queues,
        vec![Box::new(client)],
        rx,
    );
    worker.venue_to_client.insert(VenueId::MOCK, 0);
    worker.order_to_client.insert(existing_id.clone(), 0);
    worker.tracked_orders.insert(
        existing_id.clone(),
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

    let mut stale_intent = create_test_intent("BTCUSDT");
    stale_intent.target_venue = Some(VenueId::MOCK);
    stale_intent.order_type = OrderType::Limit;
    let mut stale_lifecycle = ports::OrderIntentLifecycle::new(now, now + 1_000_000);
    stale_lifecycle.source_book_seq = Some(latest_seq.saturating_sub(1));
    stale_lifecycle.max_slippage_bps = Some(25);
    let mut stale_envelope = OrderIntentEnvelope::new(stale_intent, stale_lifecycle);
    stale_envelope.source_book_identity = Some(book_identity.clone());
    stale_envelope.price_reference = snapshots
        .load()
        .execution_price_reference(&stale_envelope.intent);

    let mut fresh_intent = create_test_intent("BTCUSDT");
    fresh_intent.target_venue = Some(VenueId::MOCK);
    fresh_intent.order_type = OrderType::Limit;
    let mut fresh_lifecycle = ports::OrderIntentLifecycle::new(now, now + 1_000_000);
    fresh_lifecycle.source_book_seq = Some(latest_seq);
    fresh_lifecycle.max_slippage_bps = Some(25);
    let mut fresh_envelope = OrderIntentEnvelope::new(fresh_intent, fresh_lifecycle);
    fresh_envelope.source_book_identity = Some(book_identity);
    fresh_envelope.price_reference = snapshots
        .load()
        .execution_price_reference(&fresh_envelope.intent);

    worker
        .process_order_intents(&mut vec![stale_envelope, fresh_envelope])
        .await;

    let state = state.lock().unwrap();
    assert_eq!(state.placed, vec![Symbol::new("BTCUSDT")]);
    assert!(
        state.canceled.is_empty(),
        "routine SourceBookStale must never cancel resting orders"
    );
    assert_eq!(worker.stats.orders_failed, 1);
    assert_eq!(worker.stats.orders_placed, 1);
    assert!(worker.accepting_intents);
    assert!(!worker.emergency_latched);
    assert!(!worker.stream_recovery_pending);
}

#[tokio::test]
async fn outcome_unknown_latches_recovery_and_cancels_tracked_and_provisional_orders() {
    let existing_id = OrderId("resting-order".to_string());
    let state = Arc::new(StdMutex::new(MockExecutionState::default()));
    let client = MockExecutionClient {
        state: Arc::clone(&state),
        place_error: true,
        list_error: false,
        cancel_error: false,
    };
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let account = AccountId("outcome-unknown-cancel-test".to_string());
    engine_queues
        .send_intent(account.clone(), create_test_intent("BTCUSDT"))
        .unwrap();
    let (_tx, rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        rx,
    );
    bind_ready_spot_admission(&mut worker, account.clone(), 0, VenueId::BYBIT);
    worker.order_to_client.insert(existing_id.clone(), 0);
    worker.tracked_orders.insert(
        existing_id.clone(),
        TrackedOrder {
            symbol: Symbol::new("ETHUSDT"),
            strategy_id: "test".to_string(),
            venue: Some(VenueId::BYBIT),
            account_id: Some(account),
            side: Side::Buy,
            limit_price: Some(Price::from_f64(100.0).unwrap()),
            remaining_quantity: Quantity::from_f64(1.0).unwrap(),
            processed_fill_ids: HashSet::new(),
        },
    );

    let mut queued = worker.queues.receive_envelopes();
    let provisional_id = OrderId(queued[0].client_order_id.clone());
    worker.process_order_intents(&mut queued).await;

    assert!(!worker.accepting_intents);
    assert!(worker.emergency_latched);
    assert!(worker.stream_recovery_pending);
    let canceled: HashSet<_> = state.lock().unwrap().canceled.iter().cloned().collect();
    assert_eq!(canceled, HashSet::from([existing_id, provisional_id]));
}

#[test]
fn arrival_price_requires_engine_quote_provenance() {
    let intent = create_test_intent("BTCUSDT");
    let mut envelope = OrderIntentEnvelope::new(intent.clone(), Default::default());
    assert_eq!(arrival_price(&envelope), None);

    envelope.lifecycle.arrival_price = intent.price;
    assert_eq!(arrival_price(&envelope), intent.price);
}

#[tokio::test]
async fn disconnect_during_first_submission_rejects_the_rest_of_the_batch() {
    let (disconnect_tx, disconnect_rx) = mpsc::unbounded_channel();
    let state = Arc::new(StdMutex::new(MockExecutionState {
        disconnect_on_first_place: Some(disconnect_tx),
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
    let account_id = AccountId("disconnect-test".to_string());
    engine_queues
        .send_intent(account_id.clone(), create_test_intent("FIRST"))
        .expect("queue first intent");
    engine_queues
        .send_intent(account_id.clone(), create_test_intent("SECOND"))
        .expect("queue second intent");
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    bind_ready_spot_admission(&mut worker, account_id, 0, VenueId::BYBIT);
    worker
        .execution_streams
        .push(Box::pin(futures::stream::unfold(
            disconnect_rx,
            |mut receiver| async move {
                receiver.recv().await.map(|event| {
                    (
                        IndexedExecutionStreamItem::Event {
                            client_idx: 0,
                            result: Ok(event),
                        },
                        receiver,
                    )
                })
            },
        )));
    let mut intents = worker.queues.receive_envelopes();

    worker.process_order_intents(&mut intents).await;

    assert_eq!(state.lock().unwrap().placed.len(), 1);
    assert_eq!(worker.stats.orders_placed, 1);
    assert_eq!(worker.stats.orders_failed, 1);
    assert!(!worker.accepting_intents);
    assert!(worker.stream_recovery_pending);
}

#[tokio::test]
async fn post_dispatch_rejection_keeps_risk_but_not_worker_open_order_tracking() {
    for failure in [
        TestPlacementFailure::NotAttempted,
        TestPlacementFailure::Rejected,
    ] {
        let state = Arc::new(StdMutex::new(MockExecutionState {
            simulated: true,
            placement_failure: Some(failure),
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
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let mut engine = crate::Engine::new(crate::EngineConfig {
            intent_max_latency_us: 60_000_000,
            ..Default::default()
        });
        engine.set_execution_queues(engine_queues);
        engine.set_execution_control_sender(control_tx);
        engine.set_execution_price_protection(HashMap::from([(
            VenueId::MOCK,
            ports::ExecutionPriceProtection::VenueQuote,
        )]));
        let mut worker = ExecutionWorker::new(
            ExecutionWorkerConfig::default(),
            worker_queues,
            vec![Box::new(client)],
            control_rx,
        );
        worker.venue_to_client.insert(VenueId::MOCK, 0);
        let mut intent = create_test_intent("BTCUSDT");
        intent.order_type = OrderType::Limit;
        intent.target_venue = Some(VenueId::MOCK);
        let mut envelope = OrderIntentEnvelope::new(
            intent,
            ports::OrderIntentLifecycle::new(now_micros(), u64::MAX),
        )
        .with_account_id(AccountId("simulated-venue:99".into()));
        envelope.client_order_id = "post-dispatch".into();
        engine
            .submit_order_intent_envelope(envelope, now_micros(), None)
            .unwrap();
        let mut pending = worker.queues.receive_envelopes();
        worker.process_order_intents(&mut pending).await;
        engine.tick().unwrap();
        assert_eq!(state.lock().unwrap().placed.len(), 1);
        assert!(worker.pending_acks.is_empty());
        assert!(worker.order_to_client.is_empty());
        assert!(worker.tracked_orders.is_empty());
        assert!(worker.execution_timelines.is_empty());
        assert!(!engine.account_ledger().has_queued_orders());
        if matches!(failure, TestPlacementFailure::NotAttempted) {
            assert!(engine.ledger_view().open_orders().is_empty());
            assert!(engine.ledger_view().pending_risk_exposures().is_empty());
        } else {
            let ord = engine
                .account_ledger()
                .order_by_id(&OrderId("post-dispatch".into()))
                .unwrap();
            assert_eq!(ord.state, crate::LedgerOrderState::Rejected);
            assert!(ord.reservation.awaiting_final_readback);
            assert_eq!(engine.ledger_view().pending_risk_exposures().len(), 1);
        }
    }
}

#[tokio::test]
async fn unknown_private_rejection_cannot_acknowledge_an_unsent_client_id() {
    for via_private_stream in [false, true] {
        // No prior submission, accepted OrderNew not yet applied, and unknown POST outcome.
        for prior_submission in [None, Some(false), Some(true)] {
            let state = Arc::new(StdMutex::new(MockExecutionState {
                simulated: true,
                ..Default::default()
            }));
            let client = MockExecutionClient {
                state: Arc::clone(&state),
                place_error: prior_submission == Some(true),
                list_error: false,
                cancel_error: false,
            };
            let (engine_queues, worker_queues) =
                crate::create_execution_queues(crate::ExecutionQueueConfig::default());
            let (control_tx, control_rx) = mpsc::unbounded_channel();
            let mut engine = crate::Engine::new(crate::EngineConfig {
                intent_max_latency_us: 60_000_000,
                ..Default::default()
            });
            engine.set_execution_queues(engine_queues);
            engine.set_execution_control_sender(control_tx);
            engine.set_execution_price_protection(HashMap::from([(
                VenueId::MOCK,
                ports::ExecutionPriceProtection::VenueQuote,
            )]));
            let mut worker = ExecutionWorker::new(
                ExecutionWorkerConfig::default(),
                worker_queues,
                vec![Box::new(client)],
                control_rx,
            );
            worker.venue_to_client.insert(VenueId::MOCK, 0);
            let candidate = |client_id: &str| {
                let mut intent = create_test_intent("BTCUSDT");
                intent.order_type = OrderType::Limit;
                intent.target_venue = Some(VenueId::MOCK);
                let mut envelope = OrderIntentEnvelope::new(
                    intent,
                    ports::OrderIntentLifecycle::new(now_micros(), u64::MAX),
                )
                .with_account_id(AccountId("simulated-venue:99".into()));
                envelope.client_order_id = client_id.into();
                envelope
            };
            if prior_submission.is_some() {
                engine
                    .submit_order_intent_envelope(candidate("earlier"), now_micros(), None)
                    .unwrap();
                let mut earlier = worker.queues.receive_envelopes();
                worker.process_order_intents(&mut earlier).await;
            }
            engine
                .submit_order_intent_envelope(candidate("collision"), now_micros(), None)
                .unwrap();
            let event = ExecutionEvent::OrderReject {
                order_id: OrderId("collision".into()),
                reason: "untracked private venue rejection".into(),
                timestamp: now_micros(),
            };
            if via_private_stream {
                worker
                    .handle_execution_stream_item(Some(IndexedExecutionStreamItem::Event {
                        client_idx: 0,
                        result: Ok(event),
                    }))
                    .await;
            } else {
                worker.queues.send_event(event).unwrap();
            }
            engine.tick().unwrap();
            assert!(
                engine.account_ledger().has_queued_client("collision"),
                "unproven private rejection must retain the queued reservation"
            );
            let bound_active = engine
                .ledger_view()
                .pending_risk_exposures()
                .len()
                .saturating_sub(1);
            assert_eq!(bound_active, usize::from(prior_submission.is_some()));
            assert!(engine.reconciliation_halted());
            assert_eq!(engine.trading_mode(), crate::TradingMode::Paused);
            assert!(engine
                .account_ledger()
                .order_by_id(&OrderId("collision".into()))
                .is_none());
            let mut pending = worker.queues.receive_envelopes();
            worker.process_order_intents(&mut pending).await;
            engine.tick().unwrap();
            assert!(
                !engine.account_ledger().has_queued_client("collision"),
                "only the worker's subsequent confirmed unsent rejection can release it"
            );
            assert_eq!(
                state.lock().unwrap().placed.len(),
                usize::from(prior_submission.is_some())
            );
        }
    }
}

#[tokio::test]
async fn engine_risk_halt_closes_worker_intake_for_an_already_dequeued_batch() {
    let state = Arc::new(StdMutex::new(MockExecutionState {
        simulated: true,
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
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let mut engine = crate::Engine::new(crate::EngineConfig {
        intent_max_latency_us: 60_000_000,
        ..Default::default()
    });
    engine.set_execution_queues(engine_queues);
    engine.set_execution_control_sender(control_tx);
    engine.set_execution_price_protection(std::collections::HashMap::from([(
        VenueId::MOCK,
        ports::ExecutionPriceProtection::VenueQuote,
    )]));
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    worker.venue_to_client.insert(VenueId::MOCK, 0);
    let candidate = |symbol| {
        let mut intent = create_test_intent(symbol);
        intent.order_type = OrderType::Limit;
        intent.target_venue = Some(VenueId::MOCK);
        OrderIntentEnvelope::new(
            intent,
            ports::OrderIntentLifecycle::new(now_micros(), u64::MAX),
        )
        .with_account_id(AccountId("simulated-venue:99".into()))
    };
    engine
        .submit_order_intent_envelope(candidate("BTCUSDT"), now_micros(), None)
        .unwrap();
    let mut first = worker.queues.receive_envelopes();
    worker.process_order_intents(&mut first).await;
    engine.tick().unwrap();
    assert_eq!(
        state.lock().unwrap().placed.len(),
        1,
        "the adapter path must be viable before the halt"
    );
    engine
        .submit_order_intent_envelope(candidate("ETHUSDT"), now_micros(), None)
        .unwrap();
    let mut queued = worker.queues.receive_envelopes();
    assert_eq!(queued.len(), 1);
    worker
        .queues
        .send_event(ExecutionEvent::OrderModified {
            order_id: OrderId("placed".into()),
            new_quantity: Some(Quantity(rust_decimal::Decimal::from(2))),
            new_price: None,
            timestamp: now_micros(),
        })
        .unwrap();
    engine.tick().unwrap();
    assert!(engine.reconciliation_halted());
    assert_eq!(engine.trading_mode(), crate::TradingMode::Paused);
    assert!(
        engine.account_ledger().has_queued_orders(),
        "a pause request alone is not rejection evidence"
    );
    // The worker consumes the existing control queue before its next submission.
    worker.process_order_intents(&mut queued).await;
    assert!(!worker.accepting_intents);
    assert!(!worker.operator_intake_enabled);
    assert_eq!(
        state.lock().unwrap().placed.len(),
        1,
        "the dequeued intent must not reach the adapter"
    );
    assert!(
        engine.account_ledger().has_queued_orders(),
        "only applying the definite rejection may release queued risk"
    );
    engine.tick().unwrap();
    assert!(!engine.account_ledger().has_queued_orders());
    assert_eq!(
        engine
            .account_ledger()
            .order_by_id(&OrderId("placed".into()))
            .unwrap()
            .original_qty,
        Quantity(rust_decimal::Decimal::from(2))
    );
    assert!(engine.reconciliation_halted());
}

#[tokio::test]
async fn ambiguous_submission_keeps_a_provisional_order_for_reconciliation() {
    let client = MockExecutionClient {
        state: Arc::new(StdMutex::new(MockExecutionState::default())),
        place_error: true,
        list_error: false,
        cancel_error: false,
    };
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let account_id = AccountId("ambiguous-test".to_string());
    engine_queues
        .send_intent(account_id.clone(), create_test_intent("BTCUSDT"))
        .expect("queue intent");
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    bind_ready_spot_admission(&mut worker, account_id, 0, VenueId::BYBIT);
    let mut queued = worker.queues.receive_envelopes();
    let client_order_id = queued[0].client_order_id.clone();

    worker.process_order_intents(&mut queued).await;

    let provisional_id = OrderId(client_order_id.clone());
    assert!(!worker.accepting_intents);
    assert!(worker.emergency_latched);
    assert!(worker.tracked_orders.contains_key(&provisional_id));
    assert!(worker.pending_acks.contains_key(&provisional_id));
    let mut events = Vec::new();
    engine_queues.receive_events_into(&mut events);
    assert!(matches!(
        events.as_slice(),
        [ExecutionEvent::OrderNew {
            order_id,
            client_order_id: Some(event_client_id),
            ..
        }] if order_id == &provisional_id && event_client_id == &client_order_id
    ));
}

#[test]
fn private_ack_keeps_its_actual_ordering_around_sync_response() {
    let lifecycle = ports::OrderIntentLifecycle {
        timing: ports::ExecutionTiming {
            intent_emitted_mono_us: Some(10),
            risk_completed_mono_us: Some(20),
            ..Default::default()
        },
        ..ports::OrderIntentLifecycle::default()
    };
    let receipt = ports::ExecutionSubmissionAttempt {
        outcome: Ok(OrderId("client-42".to_string())),
        userspace_write_started_mono_us: Some(30),
        userspace_write_returned_mono_us: Some(35),
        response_received_mono_us: Some(50),
    };

    let mut before = ExecutionTimeline::from_lifecycle(&lifecycle, 0);
    before.apply_submission(&receipt);
    before.apply_private(ports::PrivateOrderEventKind::Ack, 40);
    assert_eq!(before.spans().write_to_response_us, Some(15));
    assert_eq!(before.spans().write_to_private_ack_us, Some(5));
    before.apply_private(ports::PrivateOrderEventKind::Report, 45);
    assert_eq!(before.spans().write_to_private_report_us, Some(10));
    assert_eq!(before.spans().intent_to_private_report_us, Some(35));

    let mut after = ExecutionTimeline::from_lifecycle(&lifecycle, 0);
    after.apply_submission(&receipt);
    after.apply_private(ports::PrivateOrderEventKind::Ack, 60);
    assert_eq!(after.spans().write_to_response_us, Some(15));
    assert_eq!(after.spans().write_to_private_ack_us, Some(25));
}

#[test]
fn adapter_cannot_supply_worker_owned_lifecycle_timing() {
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

    let (captured, forwarded) = worker.capture_private_timing(
        0,
        &ExecutionEvent::OrderLifecycleTiming {
            order_id: OrderId("forged".to_string()),
            observed_at: now_micros(),
            write_to_private_ack_us: Some(1),
            write_to_private_report_us: Some(1),
            intent_to_private_report_us: Some(1),
        },
    );

    assert!(captured);
    assert!(forwarded.is_none());
    assert!(worker.emergency_latched);
    assert!(!worker.accepting_intents);
    assert!(worker.stream_recovery_pending);
}

#[tokio::test]
async fn duplicate_order_id_across_clients_latches_without_overwriting_first_order() {
    let first_state = Arc::new(StdMutex::new(MockExecutionState::default()));
    let second_state = Arc::new(StdMutex::new(MockExecutionState::default()));
    let clients = vec![
        Box::new(MockExecutionClient {
            state: first_state,
            place_error: false,
            list_error: false,
            cancel_error: false,
        }) as Box<dyn ExecutionClient>,
        Box::new(MockExecutionClient {
            state: second_state,
            place_error: false,
            list_error: false,
            cancel_error: false,
        }) as Box<dyn ExecutionClient>,
    ];
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let mut first = create_test_intent("BTCUSDT");
    first.order_type = OrderType::Limit;
    first.strategy_id = "binance".to_string();
    first.target_venue = Some(VenueId::BINANCE);
    let mut second = create_test_intent("ETHUSDT");
    second.strategy_id = "bitget".to_string();
    second.target_venue = Some(VenueId::BITGET);
    engine_queues
        .send_intent(AccountId("binance-main".to_string()), first)
        .expect("queue first intent");
    engine_queues
        .send_intent(AccountId("bitget-main".to_string()), second)
        .expect("queue second intent");
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        clients,
        control_rx,
    );
    bind_ready_spot_admission(
        &mut worker,
        AccountId("binance-main".to_string()),
        0,
        VenueId::BINANCE,
    );
    bind_ready_spot_admission(
        &mut worker,
        AccountId("bitget-main".to_string()),
        1,
        VenueId::BITGET,
    );
    let mut queued = worker.queues.receive_envelopes();

    worker.process_order_intents(&mut queued).await;

    let order_id = OrderId("placed".to_string());
    assert!(!worker.accepting_intents);
    assert!(worker.emergency_latched);
    assert_eq!(worker.order_to_client.get(&order_id), Some(&0));
    assert_eq!(
        worker
            .tracked_orders
            .get(&order_id)
            .map(|order| &order.symbol),
        Some(&Symbol::new("BTCUSDT"))
    );
    assert!(worker.pending_acks.contains_key(&order_id));
    assert_eq!(worker.execution_timelines.len(), 1);
    assert!(worker.execution_timelines.contains_key(&order_id));
    assert_eq!(
        worker
            .tracked_orders
            .get(&order_id)
            .and_then(|order| order.venue),
        Some(VenueId::BINANCE)
    );
    assert_eq!(
        worker
            .tracked_orders
            .get(&order_id)
            .and_then(|order| order.account_id.as_ref()),
        Some(&AccountId("binance-main".to_string()))
    );
    assert_eq!(worker.stats.orders_placed, 2);
    assert_eq!(worker.stats.orders_failed, 1);
    let mut events = Vec::new();
    engine_queues.receive_events_into(&mut events);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, ExecutionEvent::OrderNew { .. }))
            .count(),
        1
    );
    assert!(matches!(
        events.as_slice(),
        [ExecutionEvent::OrderNew {
            account_id: Some(account_id),
            arrival_price: None,
            ..
        }] if account_id == &AccountId("binance-main".to_string())
    ));

    worker
        .execution_streams
        .push(Box::pin(futures::stream::iter(
            [
                ExecutionEvent::Fill {
                    order_id: order_id.clone(),
                    price: Price::from_f64(100.0).unwrap(),
                    quantity: Quantity::from_f64(0.25).unwrap(),
                    timestamp: 1,
                    fill_id: "bitget-fill".to_string(),
                },
                ExecutionEvent::OrderCanceled {
                    order_id: order_id.clone(),
                    timestamp: 2,
                },
            ]
            .into_iter()
            .map(|event| IndexedExecutionStreamItem::Event {
                client_idx: 1,
                result: Ok::<_, HftError>(event),
            }),
        )));

    assert_eq!(worker.poll_execution_events().await, 2);
    assert!(worker.emergency_latched);
    assert!(worker.stream_recovery_pending);
    assert_eq!(worker.order_to_client.get(&order_id), Some(&0));
    assert_eq!(
        worker
            .tracked_orders
            .get(&order_id)
            .map(|order| order.remaining_quantity),
        Some(Quantity::from_f64(1.0).unwrap())
    );
    assert!(worker.pending_acks.contains_key(&order_id));
    events.clear();
    engine_queues.receive_events_into(&mut events);
    assert!(events.is_empty());
}

#[tokio::test]
async fn ack_timeout_latches_intake_and_keeps_the_order_pending_when_cancel_fails() {
    let state = Arc::new(StdMutex::new(MockExecutionState::default()));
    let client = MockExecutionClient {
        state: state.clone(),
        place_error: false,
        list_error: false,
        cancel_error: true,
    };
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig {
            ack_timeout_ms: 1,
            ..ExecutionWorkerConfig::default()
        },
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    let order_id = OrderId("unknown-order".to_string());
    worker.order_to_client.insert(order_id.clone(), 0);
    worker.pending_acks.insert(
        order_id.clone(),
        PendingAck {
            symbol: Symbol::new("BTCUSDT"),
            submitted_at: Instant::now() - Duration::from_millis(10),
            cancel_sent: false,
        },
    );

    assert_eq!(worker.check_ack_timeouts().await, 1);
    assert!(!worker.accepting_intents);
    assert!(worker.emergency_latched);
    assert!(worker.pending_acks.contains_key(&order_id));
    assert_eq!(state.lock().unwrap().canceled, vec![order_id]);
}

#[test]
fn terminal_fill_removes_worker_order_tracking() {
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
    let order_id = OrderId("filled-order".to_string());
    worker.order_to_client.insert(order_id.clone(), 0);
    worker.tracked_orders.insert(
        order_id.clone(),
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

    worker.update_execution_tracking(&ExecutionEvent::Fill {
        order_id: order_id.clone(),
        price: Price::from_f64(100.0).unwrap(),
        quantity: Quantity::from_f64(1.0).unwrap(),
        timestamp: now_micros(),
        fill_id: "fill-1".to_string(),
    });

    assert!(!worker.tracked_orders.contains_key(&order_id));
    assert!(!worker.order_to_client.contains_key(&order_id));
}

struct ConcurrentMockClient {
    delay_ms: u64,
    slow_id: Option<String>,
    release: Option<Arc<tokio::sync::Notify>>,
    canceled_one: Arc<tokio::sync::Notify>,
    cancel_started: Arc<tokio::sync::Notify>,
    hold_cancel: bool,
    ambiguous_place_ids: HashSet<String>,
    ambiguous_cancel_ids: HashSet<String>,
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
    max_in_flight: Arc<std::sync::atomic::AtomicUsize>,
    placed: Arc<StdMutex<Vec<String>>>,
    canceled: Arc<StdMutex<Vec<OrderId>>>,
}

impl ConcurrentMockClient {
    fn new(delay_ms: u64) -> Self {
        Self {
            delay_ms,
            slow_id: None,
            release: None,
            canceled_one: Default::default(),
            cancel_started: Default::default(),
            hold_cancel: false,
            ambiguous_place_ids: HashSet::new(),
            ambiguous_cancel_ids: HashSet::new(),
            in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            max_in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            placed: Arc::new(StdMutex::new(Vec::new())),
            canceled: Arc::new(StdMutex::new(Vec::new())),
        }
    }

    fn record_in_flight_enter(&self) {
        use std::sync::atomic::Ordering;
        let current = self.in_flight.fetch_add(1, Ordering::AcqRel) + 1;
        let mut prev = self.max_in_flight.load(Ordering::Acquire);
        while current > prev {
            match self.max_in_flight.compare_exchange_weak(
                prev,
                current,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => prev = actual,
            }
        }
    }

    fn record_in_flight_exit(&self) {
        self.in_flight
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

#[async_trait::async_trait]
impl ExecutionClient for ConcurrentMockClient {
    fn is_simulated_execution(&self) -> bool {
        true
    }

    fn supports_concurrent_dispatch(&self) -> bool {
        true
    }

    async fn place_order(&mut self, _intent: OrderIntent) -> HftResult<OrderId> {
        Ok(OrderId("unused".to_string()))
    }

    async fn place_order_envelope_traced_concurrent(
        &self,
        envelope: &OrderIntentEnvelope,
    ) -> ports::ExecutionSubmissionAttempt {
        self.record_in_flight_enter();
        let write_start = hft_core::monotonic_micros();
        let delay = if self.slow_id.as_ref() == Some(&envelope.client_order_id) {
            if let Some(release) = &self.release {
                release.notified().await;
                0
            } else {
                100
            }
        } else {
            self.delay_ms
        };
        tokio::time::sleep(Duration::from_millis(delay)).await;
        let resp_time = hft_core::monotonic_micros();
        self.placed
            .lock()
            .unwrap()
            .push(envelope.client_order_id.clone());
        self.record_in_flight_exit();

        let outcome = if self.ambiguous_place_ids.contains(&envelope.client_order_id) {
            Err(HftError::Network("ambiguous ws placement timeout".into()))
        } else {
            Ok(OrderId(envelope.client_order_id.clone()))
        };
        ports::ExecutionSubmissionAttempt {
            outcome,
            userspace_write_started_mono_us: Some(write_start),
            userspace_write_returned_mono_us: Some(write_start + 5),
            response_received_mono_us: Some(resp_time),
        }
    }

    async fn place_order_envelope_traced(
        &mut self,
        envelope: &OrderIntentEnvelope,
    ) -> ports::ExecutionSubmissionAttempt {
        self.place_order_envelope_traced_concurrent(envelope).await
    }

    async fn cancel_order(&mut self, order_id: &OrderId) -> HftResult<()> {
        self.cancel_order_concurrent(order_id).await
    }

    async fn cancel_order_concurrent(&self, order_id: &OrderId) -> HftResult<()> {
        self.record_in_flight_enter();
        self.cancel_started.notify_one();
        let delay = if self.slow_id.as_ref() == Some(&order_id.0) {
            if self.hold_cancel {
                self.release.as_ref().unwrap().notified().await;
                0
            } else {
                100
            }
        } else {
            self.delay_ms
        };
        tokio::time::sleep(Duration::from_millis(delay)).await;
        self.canceled.lock().unwrap().push(order_id.clone());
        self.canceled_one.notify_one();
        self.record_in_flight_exit();
        if self.ambiguous_cancel_ids.contains(&order_id.0) {
            Err(HftError::Network("ambiguous ws cancel timeout".into()))
        } else {
            Ok(())
        }
    }

    async fn modify_order(
        &mut self,
        order_id: &OrderId,
        _new_quantity: Option<Quantity>,
        _new_price: Option<Price>,
    ) -> HftResult<OrderId> {
        Ok(order_id.clone())
    }

    async fn execution_stream(&self) -> HftResult<BoxStream<ExecutionEvent>> {
        Ok(Box::pin(futures::stream::pending()))
    }

    async fn list_open_orders(&self) -> HftResult<Vec<OpenOrder>> {
        Ok(Vec::new())
    }

    async fn connect(&mut self) -> HftResult<()> {
        Ok(())
    }

    async fn disconnect(&mut self) -> HftResult<()> {
        Ok(())
    }

    async fn health(&self) -> ConnectionHealth {
        ConnectionHealth {
            connected: true,
            latency_ms: Some(1.0),
            last_heartbeat: now_micros(),
        }
    }
}

#[tokio::test]
async fn concurrent_placement_batch_dispatches_in_parallel_and_preserves_order() {
    let client = ConcurrentMockClient::new(40);
    let max_in_flight = Arc::clone(&client.max_in_flight);
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    worker.venue_to_client.insert(VenueId::MOCK, 0);

    let mut intents: Vec<OrderIntentEnvelope> = (0..4)
        .map(|i| pause_readback_intent(&format!("conc-place-{i}")))
        .collect();
    let started = Instant::now();
    worker.process_order_intents(&mut intents).await;
    let elapsed = started.elapsed();

    assert_eq!(
        max_in_flight.load(std::sync::atomic::Ordering::Acquire),
        4,
        "all 4 intents must be in flight simultaneously"
    );
    assert!(
        elapsed < Duration::from_millis(130),
        "expected ~1xRTT (<130ms) for 4x40ms concurrent placements, got {elapsed:?}"
    );
    assert_eq!(worker.stats.orders_placed, 4);
    assert_eq!(worker.tracked_orders.len(), 4);

    let mut events = Vec::new();
    engine_queues.receive_events_into(&mut events);
    let emitted_ids: Vec<String> = events
        .into_iter()
        .filter_map(|event| match event {
            ExecutionEvent::OrderNew { order_id, .. } => Some(order_id.0),
            _ => None,
        })
        .collect();
    assert_eq!(
        emitted_ids,
        vec![
            "conc-place-0",
            "conc-place-1",
            "conc-place-2",
            "conc-place-3"
        ]
    );
}

#[tokio::test]
async fn concurrent_placement_partial_ambiguity_latches_and_cancels_all_batch_siblings() {
    let mut client = ConcurrentMockClient::new(15);
    client
        .ambiguous_place_ids
        .insert("conc-ambig-1".to_string());
    let canceled = Arc::clone(&client.canceled);
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    worker.venue_to_client.insert(VenueId::MOCK, 0);

    let mut intents: Vec<OrderIntentEnvelope> = (0..4)
        .map(|i| pause_readback_intent(&format!("conc-ambig-{i}")))
        .collect();
    worker.process_order_intents(&mut intents).await;

    assert!(worker.emergency_latched);
    assert!(!worker.accepting_intents);
    assert_eq!(worker.tracked_orders.len(), 4);

    let canceled_ids: HashSet<String> = canceled
        .lock()
        .unwrap()
        .iter()
        .map(|oid| oid.0.clone())
        .collect();
    for expected in [
        "conc-ambig-0",
        "conc-ambig-1",
        "conc-ambig-2",
        "conc-ambig-3",
    ] {
        assert!(
            canceled_ids.contains(expected),
            "stream-uncertainty cancel must cover sibling order {expected}, got {canceled_ids:?}"
        );
    }

    let mut events = Vec::new();
    engine_queues.receive_events_into(&mut events);
    let order_new_count = events
        .iter()
        .filter(|event| matches!(event, ExecutionEvent::OrderNew { .. }))
        .count();
    assert_eq!(order_new_count, 4);
}

#[tokio::test]
async fn concurrent_placement_flushes_before_duplicate_client_order_id_in_same_batch() {
    let client = ConcurrentMockClient::new(10);
    let placed = Arc::clone(&client.placed);
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    worker.venue_to_client.insert(VenueId::MOCK, 0);

    let mut intents = vec![
        pause_readback_intent("dup-batch-cid"),
        pause_readback_intent("dup-batch-cid"),
    ];
    worker.process_order_intents(&mut intents).await;

    // Duplicate client_order_id must flush first, then latch fail-closed on the second occurrence.
    assert!(worker.emergency_latched);
    assert!(!worker.accepting_intents);
    assert_eq!(worker.stats.orders_placed, 2);
    assert_eq!(worker.stats.orders_failed, 1);
    assert_eq!(placed.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn concurrent_cancel_batch_dispatches_in_parallel_and_preserves_deterministic_report() {
    let client = ConcurrentMockClient::new(40);
    let max_in_flight = Arc::clone(&client.max_in_flight);
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );

    let targets: Vec<CancelTarget> = (0..4)
        .map(|i| CancelTarget {
            order_id: OrderId(format!("conc-cancel-{i}")),
            symbol: Symbol::new("BTCUSDT"),
            venue: Some(VenueId::MOCK),
            account_id: None,
        })
        .collect();
    let started = Instant::now();
    let report = worker.dispatch_cancellations(targets).await;
    let elapsed = started.elapsed();

    assert_eq!(
        max_in_flight.load(std::sync::atomic::Ordering::Acquire),
        4,
        "all 4 cancels must run concurrently"
    );
    assert!(
        elapsed < Duration::from_millis(130),
        "expected ~1xRTT (<130ms) for 4x40ms concurrent cancels, got {elapsed:?}"
    );
    assert!(report.is_complete());
    assert_eq!(
        report.submitted,
        vec![
            OrderId("conc-cancel-0".to_string()),
            OrderId("conc-cancel-1".to_string()),
            OrderId("conc-cancel-2".to_string()),
            OrderId("conc-cancel-3".to_string()),
        ]
    );
}

#[tokio::test]
async fn skewed_ws_latency() {
    measure_skewed_ws(false).await;
}

#[tokio::test]
async fn fast_ws_result_releases_slow_sibling() {
    // The slow response cannot complete before the fast result reaches the engine.
    // This verifies progress even when the test process is descheduled for >100ms.
    measure_skewed_ws(true).await;
}

async fn measure_skewed_ws(gated: bool) {
    for cancel in [false, true] {
        let mut client = ConcurrentMockClient::new(2);
        client.slow_id = Some("slow".into());
        let release = Arc::new(tokio::sync::Notify::new());
        if gated {
            client.release = Some(release.clone());
            client.hold_cancel = true;
        }
        client.ambiguous_cancel_ids.insert("fast".into());
        let (mut engine, mut queues) = crate::create_execution_queues(Default::default());
        let notify = Arc::new(tokio::sync::Notify::new());
        queues.set_engine_notify(notify.clone());
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut worker =
            ExecutionWorker::new(Default::default(), queues, vec![Box::new(client)], rx);
        worker.venue_to_client.insert(VenueId::MOCK, 0);
        let now = Instant::now();
        let dispatch = async {
            if cancel {
                let targets = ["slow", "fast"].map(|id| CancelTarget {
                    order_id: OrderId(id.into()),
                    symbol: Symbol::new("BTCUSDT"),
                    venue: Some(VenueId::MOCK),
                    account_id: None,
                });
                let report = worker.dispatch_cancellations(targets.into()).await;
                assert_eq!(report.submitted, [OrderId("slow".into())]);
                assert_eq!(report.failures[0].order_id.0, "fast");
            } else {
                let mut intents =
                    vec![pause_readback_intent("slow"), pause_readback_intent("fast")];
                worker.process_order_intents(&mut intents).await;
                assert_eq!(worker.tracked_orders.len(), 2);
            }
            now.elapsed()
        };
        let observe = async {
            loop {
                notify.notified().await;
                let mut events = Vec::new();
                engine.receive_events_into(&mut events);
                if events.into_iter().any(|event| matches!(event, ExecutionEvent::OrderNew { order_id, .. } | ExecutionEvent::CancelRejected { order_id, .. } if order_id.0 == "fast")) {
                    if gated {release.notify_one();}
                    return now.elapsed();
                }
            }
        };
        let (batch, fast) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(dispatch, observe)
        })
        .await
        .unwrap();
        eprintln!("cancel={cancel} fast={fast:?} batch={batch:?}");
        if gated {
            assert!(fast <= batch);
        }
    }
}

#[tokio::test]
async fn emergency_and_ambiguity_cancel_known_then_late_sibling_before_reopening() {
    for emergency in [true, false] {
        let release = Arc::new(tokio::sync::Notify::new());
        let mut client = ConcurrentMockClient::new(1);
        client.slow_id = Some("late".into());
        client.release = Some(release.clone());
        if !emergency {
            client.ambiguous_place_ids.insert("known".into());
        }
        let canceled = client.canceled.clone();
        let canceled_one = client.canceled_one.clone();
        let (_engine, mut queues) = crate::create_execution_queues(Default::default());
        let notify = Arc::new(tokio::sync::Notify::new());
        queues.set_engine_notify(notify.clone());
        let (tx, rx) = mpsc::unbounded_channel();
        let mut worker =
            ExecutionWorker::new(Default::default(), queues, vec![Box::new(client)], rx);
        worker.venue_to_client.insert(VenueId::MOCK, 0);
        let mut intents = vec![
            pause_readback_intent("late"),
            pause_readback_intent("known"),
        ];
        let dispatch = worker.process_order_intents(&mut intents);
        let (pause, mut pause_result) = oneshot::channel();
        let stop = async {
            notify.notified().await;
            let (reply, mut emergency_result) = oneshot::channel();
            if emergency {
                tx.send(ControlCommand::SetIntake {
                    enabled: false,
                    reply: pause,
                })
                .unwrap();
                tx.send(ControlCommand::EnterEmergency {
                    targets: vec![],
                    reply,
                })
                .unwrap();
            }
            canceled_one.notified().await;
            assert_eq!(*canceled.lock().unwrap(), [OrderId("known".into())]);
            if emergency {
                assert!(matches!(
                    pause_result.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                assert!(matches!(
                    emergency_result.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
            }
            release.notify_one();
            if emergency {
                let report = emergency_result.await.unwrap();
                assert!(report.is_complete());
                assert_eq!(report.requested, 2);
            }
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(dispatch, stop)
        })
        .await
        .unwrap();
        if emergency {
            let command = worker.next_control().expect("pause preserved");
            worker.handle_control_command(command).await;
            pause_result.await.unwrap().unwrap();
        }
        assert_eq!(
            *canceled.lock().unwrap(),
            [OrderId("known".into()), OrderId("late".into())]
        );
        assert!(worker.emergency_latched);
        assert!(!worker.accepting_intents);
    }
}

#[tokio::test]
async fn private_fill_waits_for_binding_but_not_the_slow_sibling() {
    let release = Arc::new(tokio::sync::Notify::new());
    let mut client = ConcurrentMockClient::new(10);
    client.slow_id = Some("late".into());
    client.release = Some(release.clone());
    let (mut engine, mut queues) = crate::create_execution_queues(Default::default());
    let notify = Arc::new(tokio::sync::Notify::new());
    queues.set_engine_notify(notify.clone());
    let (_tx, rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(Default::default(), queues, vec![Box::new(client)], rx);
    worker.venue_to_client.insert(VenueId::MOCK, 0);
    let mut intents = vec![
        pause_readback_intent("late"),
        pause_readback_intent("early"),
    ];
    let quantity = intents[1].intent.quantity;
    worker
        .execution_streams
        .push(Box::pin(futures::stream::once(async move {
            tokio::task::yield_now().await;
            IndexedExecutionStreamItem::Event {
                client_idx: 0,
                result: Ok(ExecutionEvent::Fill {
                    order_id: OrderId("early".into()),
                    price: Price(rust_decimal::Decimal::from(60)),
                    quantity,
                    timestamp: now_micros(),
                    fill_id: "fill-early".into(),
                }),
            }
        })));
    let dispatch = worker.process_order_intents(&mut intents);
    let observe = async {
        let mut events = Vec::new();
        while events.len() < 2 {
            notify.notified().await;
            engine.receive_events_into(&mut events);
        }
        assert!(
            matches!(&events[0], ExecutionEvent::OrderNew {order_id,..} if order_id.0=="early")
        );
        assert!(matches!(&events[1], ExecutionEvent::Fill {order_id,..} if order_id.0=="early"));
        release.notify_one();
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(dispatch, observe)
    })
    .await
    .unwrap();
    assert_eq!(worker.tracked_orders.len(), 1);
    assert!(worker.tracked_orders.contains_key(&OrderId("late".into())));
}

#[tokio::test]
async fn emergency_reports_a_failed_cancel_already_in_flight() {
    for ack_timeout in [false, true] {
        let mut client = ConcurrentMockClient::new(1);
        let release = Arc::new(tokio::sync::Notify::new());
        let cancel_started = client.cancel_started.clone();
        let canceled = client.canceled.clone();
        let canceled_one = client.canceled_one.clone();
        client.slow_id = Some("pending".into());
        client.release = Some(release.clone());
        client.hold_cancel = true;
        client.ambiguous_cancel_ids.insert("pending".into());
        let (_engine, queues) = crate::create_execution_queues(Default::default());
        let (tx, rx) = mpsc::unbounded_channel();
        let mut worker =
            ExecutionWorker::new(Default::default(), queues, vec![Box::new(client)], rx);
        worker.config.batch_size = 1;
        let target = CancelTarget {
            order_id: OrderId("pending".into()),
            symbol: Symbol::new("BTCUSDT"),
            venue: Some(VenueId::MOCK),
            account_id: None,
        };
        worker.pending_acks.insert(
            target.order_id.clone(),
            PendingAck {
                symbol: target.symbol.clone(),
                submitted_at: Instant::now() - Duration::from_secs(5),
                cancel_sent: false,
            },
        );
        let original_target = target.clone();
        let dispatch = async {
            if ack_timeout {
                assert_eq!(worker.check_ack_timeouts().await, 1);
            } else {
                let report = worker.dispatch_cancellations(vec![original_target]).await;
                assert!(!report.is_complete());
            }
        };
        let stop = async {
            cancel_started.notified().await;
            let (reply, response) = oneshot::channel();
            let urgent = CancelTarget {
                order_id: OrderId("urgent".into()),
                ..target.clone()
            };
            tx.send(ControlCommand::EnterEmergency {
                targets: vec![target, urgent],
                reply,
            })
            .unwrap();
            canceled_one.notified().await;
            assert_eq!(*canceled.lock().unwrap(), [OrderId("urgent".into())]);
            release.notify_one();
            let report = response.await.unwrap();
            assert!(!report.is_complete());
            assert_eq!(report.requested, 2);
            assert_eq!(report.failures[0].order_id.0, "pending");
            assert!(report.failures[0].outcome_unknown);
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(dispatch, stop)
        })
        .await
        .unwrap();
        assert_eq!(canceled.lock().unwrap().len(), 2);
        assert!(worker.emergency_latched);
        assert!(!worker.pending_acks[&OrderId("pending".into())].cancel_sent);
    }
}

mod priority;
