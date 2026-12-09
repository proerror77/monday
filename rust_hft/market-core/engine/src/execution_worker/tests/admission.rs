use super::*;
use hft_core::{OrderType, Price, ProductType, Quantity, Side, Symbol, TimeInForce};
use std::collections::HashSet;
use std::sync::Mutex as StdMutex;

#[tokio::test]
async fn rate_budget_breach_rejects_new_order_before_adapter_submission() {
    for (account_quota, egress_quota, dimension) in [(1, 2, "account"), (2, 1, "egress")] {
        let state = Arc::new(StdMutex::new(MockExecutionState::default()));
        let client = MockExecutionClient {
            state: Arc::clone(&state),
            place_error: false,
            list_error: false,
            cancel_error: false,
        };
        let (mut engine_queues, worker_queues) =
            crate::create_execution_queues(crate::ExecutionQueueConfig::default());
        let (_control_tx, control_rx) = mpsc::unbounded_channel();
        let mut worker = ExecutionWorker::new(
            ExecutionWorkerConfig::default(),
            worker_queues,
            vec![Box::new(client)],
            control_rx,
        );
        let account = AccountId("budget-account".into());
        bind_ready_spot_admission(&mut worker, account.clone(), 0, VenueId::BYBIT);
        let budget = RateBudget::new(test_rate_budget_specs(
            &account,
            "bound-ip",
            VenueId::BYBIT,
            ProductType::Spot,
            account_quota,
            egress_quota,
        ))
        .unwrap();
        worker = worker.with_rate_budget(
            budget,
            HashMap::from([(account.clone(), "bound-ip".into())]),
        );
        for symbol in ["ADMITTED", "REJECTED"] {
            engine_queues
                .send_intent(account.clone(), create_test_intent(symbol))
                .unwrap();
        }
        let mut queued = worker.queues.receive_envelopes();
        let rejected_id = OrderId(queued[1].client_order_id.clone());
        worker.process_order_intents(&mut queued).await;

        let state = state.lock().unwrap();
        assert_eq!(state.placed, vec![Symbol::new("ADMITTED")]);
        assert_eq!(
            state.placed_accounts.len(),
            1,
            "rejected envelope never reaches adapter"
        );
        assert_eq!(worker.stats.orders_placed, 1);
        assert_eq!(worker.stats.orders_failed, 1);
        assert!(!worker.tracked_orders.contains_key(&rejected_id));
        assert!(!worker.order_to_client.contains_key(&rejected_id));
        assert!(!worker.pending_acks.contains_key(&rejected_id));
        assert!(!worker.execution_timelines.contains_key(&rejected_id));
        assert!(worker.accepting_intents);
        assert!(
            !worker.emergency_latched,
            "local denial is a known rejection"
        );
        let mut events = Vec::new();
        engine_queues.receive_events_into(&mut events);
        assert!(
            matches!(events.as_slice(), [ExecutionEvent::OrderNew { .. }, ExecutionEvent::OrderReject { order_id, reason, .. }]
            if order_id == &rejected_id && reason == &format!("local rate budget rejected new order: {dimension} rate budget exhausted for NewOrder"))
        );
    }
}

#[tokio::test]
async fn rate_budget_missing_policy_or_egress_rejects_before_adapter_submission() {
    for missing_egress in [true, false] {
        let state = Arc::new(StdMutex::new(MockExecutionState::default()));
        let client = MockExecutionClient {
            state: Arc::clone(&state),
            place_error: false,
            list_error: false,
            cancel_error: false,
        };
        let (mut engine_queues, worker_queues) =
            crate::create_execution_queues(crate::ExecutionQueueConfig::default());
        let (_control_tx, control_rx) = mpsc::unbounded_channel();
        let mut worker = ExecutionWorker::new(
            ExecutionWorkerConfig::default(),
            worker_queues,
            vec![Box::new(client)],
            control_rx,
        );
        let account = AccountId("budget-account".into());
        bind_ready_spot_admission(&mut worker, account.clone(), 0, VenueId::BYBIT);
        if missing_egress {
            worker.account_egress.clear();
        } else {
            worker.rate_budget = RateBudget::default();
        }
        engine_queues
            .send_intent(account, create_test_intent("REJECTED"))
            .unwrap();
        let mut queued = worker.queues.receive_envelopes();
        let rejected_id = OrderId(queued[0].client_order_id.clone());
        worker.process_order_intents(&mut queued).await;
        assert!(state.lock().unwrap().placed_accounts.is_empty());
        assert!(worker.tracked_orders.is_empty());
        assert!(worker.pending_acks.is_empty());
        assert!(worker.execution_timelines.is_empty());
        assert_eq!(worker.stats.orders_failed, 1);
        let mut events = Vec::new();
        engine_queues.receive_events_into(&mut events);
        let expected = if missing_egress {
            "local rate budget rejected new order: missing runtime-bound egress identity for rate budget"
        } else {
            "local rate budget rejected new order: unconfigured account rate budget for NewOrder"
        };
        assert!(
            matches!(events.as_slice(), [ExecutionEvent::OrderReject { order_id, reason, .. }]
            if order_id == &rejected_id && reason == expected)
        );
    }
}

#[tokio::test]
async fn rate_budget_preserves_size_gate_without_charging_rejected_intent() {
    let state = Arc::new(StdMutex::new(MockExecutionState::default()));
    let client = MockExecutionClient {
        state: Arc::clone(&state),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    let account = AccountId("budget-account".into());
    bind_ready_spot_admission(&mut worker, account.clone(), 0, VenueId::BYBIT);
    worker = worker.with_rate_budget(
        RateBudget::new(test_rate_budget_specs(
            &account,
            "bound-ip",
            VenueId::BYBIT,
            ProductType::Spot,
            1,
            1,
        ))
        .unwrap(),
        HashMap::from([(account.clone(), "bound-ip".into())]),
    );
    engine_queues
        .send_intent(account.clone(), create_test_intent("TOO_LARGE"))
        .unwrap();
    engine_queues
        .send_intent(account, create_test_intent("ADMITTED"))
        .unwrap();
    let mut queued = worker.queues.receive_envelopes();
    queued[0].lifecycle.max_order_quantity = Some(rust_decimal::Decimal::new(5, 1));
    worker.process_order_intents(&mut queued).await;
    assert_eq!(state.lock().unwrap().placed, vec![Symbol::new("ADMITTED")]);
    let mut events = Vec::new();
    engine_queues.receive_events_into(&mut events);
    assert!(
        matches!(events.as_slice(), [ExecutionEvent::OrderReject { reason, .. }, ExecutionEvent::OrderNew { .. }]
        if reason.starts_with("execution lifecycle gate rejected intent:"))
    );
}

#[test]
fn test_consistent_hash_selection() {
    let client_count = 3;
    let symbols = ["BTCUSDT", "ETHUSDT", "ADAUSDT", "DOTUSDT"];

    // 測試一致性哈希：相同的符號應該總是選擇相同的客戶端
    for symbol in &symbols {
        // 模擬一致性哈希計算
        let mut hash: u32 = 2166136261;
        for byte in symbol.as_bytes() {
            hash ^= *byte as u32;
            hash = hash.wrapping_mul(16777619);
        }
        let expected_client = (hash as usize) % client_count;

        // 多次計算應該得到相同結果
        for _ in 0..10 {
            let mut test_hash: u32 = 2166136261;
            for byte in symbol.as_bytes() {
                test_hash ^= *byte as u32;
                test_hash = test_hash.wrapping_mul(16777619);
            }
            let actual_client = (test_hash as usize) % client_count;
            assert_eq!(
                expected_client, actual_client,
                "一致性哈希對於符號 '{}' 應該總是返回相同的客戶端",
                symbol
            );
        }
    }
}

#[test]
fn test_round_robin_distribution() {
    let client_count = 3;
    let rounds = 9; // 3 輪循環

    // 模擬輪詢分配
    let mut distribution = vec![0; client_count];
    for i in 0..rounds {
        let client_idx = i % client_count;
        distribution[client_idx] += 1;
    }

    // 驗證分配均勻性
    let expected_per_client = rounds / client_count;
    for (client_idx, count) in distribution.iter().enumerate() {
        assert_eq!(
            *count, expected_per_client,
            "輪詢策略應該均勻分配負載，客戶端 {} 期望 {} 次，實際 {} 次",
            client_idx, expected_per_client, count
        );
    }
}

#[test]
fn test_hash_distribution_quality() {
    // 測試哈希分佈質量
    let client_count = 4;
    let symbols = [
        "BTCUSDT",
        "ETHUSDT",
        "ADAUSDT",
        "DOTUSDT",
        "BNBUSDT",
        "XRPUSDT",
        "SOLUSDT",
        "LINKUSDT",
        "AVAXUSDT",
        "MATICUSDT",
    ];

    let mut distribution = vec![0; client_count];
    let mut used_clients = HashSet::new();

    for symbol in &symbols {
        let mut hash: u32 = 2166136261;
        for byte in symbol.as_bytes() {
            hash ^= *byte as u32;
            hash = hash.wrapping_mul(16777619);
        }
        let client_idx = (hash as usize) % client_count;
        distribution[client_idx] += 1;
        used_clients.insert(client_idx);
    }

    // 應該至少使用 2 個不同的客戶端（避免所有流量集中在單個客戶端）
    assert!(
        used_clients.len() >= 2,
        "哈希分佈應該使用多個客戶端，實際只使用了 {} 個",
        used_clients.len()
    );

    // 列印分佈以供調試
    println!("哈希分佈: {:?}", distribution);
}

#[tokio::test]
async fn missing_or_mismatched_account_is_rejected_before_submission() {
    let state = Arc::new(StdMutex::new(MockExecutionState::default()));
    let client = MockExecutionClient {
        state: Arc::clone(&state),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    engine_queues
        .send_envelope(ports::OrderIntentEnvelope::new(
            create_test_intent("MISSING"),
            ports::OrderIntentLifecycle::default(),
        ))
        .expect("queue missing-account intent");
    let mismatched_account = AccountId("mismatched-account".to_string());
    engine_queues
        .send_envelope(
            ports::OrderIntentEnvelope::new(
                create_test_intent("MISMATCHED"),
                ports::OrderIntentLifecycle::default(),
            )
            .with_account_id(mismatched_account.clone()),
        )
        .expect("queue mismatched-account intent");
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    worker.account_to_client = [(mismatched_account, 1usize)].into_iter().collect();
    let mut queued = worker.queues.receive_envelopes();

    worker.process_order_intents(&mut queued).await;

    assert!(state.lock().unwrap().placed.is_empty());
    let mut events = Vec::new();
    engine_queues.receive_events_into(&mut events);
    assert!(matches!(
        events.as_slice(),
        [
            ExecutionEvent::OrderReject { reason: missing, .. },
            ExecutionEvent::OrderReject { reason: mismatched, .. },
        ] if missing == "missing canonical account identity"
            && mismatched == "account identity does not match selected execution client"
    ));
}

#[tokio::test]
async fn simulated_execution_assigns_a_canonical_local_account_before_submission() {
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
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let mut intent = create_test_intent("SIMULATED");
    intent.target_venue = Some(VenueId::MOCK);
    intent.product_type = ProductType::Perp;
    engine_queues
        .send_envelope(OrderIntentEnvelope::new(
            intent,
            ports::OrderIntentLifecycle::default(),
        ))
        .expect("queue simulated intent");
    let mut mismatched_intent = create_test_intent("MISMATCHED_SIMULATED");
    mismatched_intent.target_venue = Some(VenueId::BYBIT);
    engine_queues
        .send_envelope(OrderIntentEnvelope::new(
            mismatched_intent,
            ports::OrderIntentLifecycle::default(),
        ))
        .expect("queue venue-mismatched simulated intent");
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    worker.venue_to_client.insert(VenueId::MOCK, 0);
    let mut queued = worker.queues.receive_envelopes();

    worker.process_order_intents(&mut queued).await;

    let expected = AccountId("simulated-venue:99".to_string());
    assert_eq!(
        state.lock().unwrap().placed_accounts,
        vec![Some(expected.clone())]
    );
    let mut events = Vec::new();
    engine_queues.receive_events_into(&mut events);
    assert!(matches!(
        events.as_slice(),
        [
            ExecutionEvent::OrderNew {
                account_id: Some(account_id),
                venue: Some(VenueId::MOCK),
                ..
            },
            ExecutionEvent::OrderReject { reason, .. },
        ] if account_id == &expected
            && reason == "simulated execution target venue does not match selected client"
    ));
}

#[tokio::test]
async fn usdm_perp_routes_to_the_explicit_futures_client_after_account_admission() {
    let state = Arc::new(StdMutex::new(MockExecutionState {
        usdm_capability: true,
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
    let account_id = AccountId("usdm-account".to_string());
    let mut intent = create_test_intent("BTCUSDT");
    intent.product_type = ProductType::Perp;
    intent.target_venue = Some(VenueId::BINANCE_FUTURES);
    intent.order_type = OrderType::Limit;
    intent.time_in_force = TimeInForce::GTC;
    engine_queues
        .send_intent(account_id.clone(), intent)
        .expect("queue USD-M intent");
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    bind_ready_usdm_admission(&mut worker, account_id, 0, VenueId::BINANCE_FUTURES);
    worker.binance_usdm_client_indices.insert(0);
    let mut queued = worker.queues.receive_envelopes();

    worker.process_order_intents(&mut queued).await;

    assert_eq!(state.lock().unwrap().placed, vec![Symbol::new("BTCUSDT")]);
}

#[tokio::test]
async fn usdm_perp_rejects_a_futures_venue_without_the_dedicated_marker() {
    let events = reject_unqualified_usdm_intent(VenueId::BINANCE_FUTURES, false, true).await;
    assert!(events.iter().any(|event| matches!(
        event,
        ExecutionEvent::OrderReject { reason, .. }
            if reason == "product requires a dedicated Binance USD-M execution client"
    )));
}

#[tokio::test]
async fn usdm_perp_rejects_a_marker_when_the_bound_venue_is_not_futures() {
    let events = reject_unqualified_usdm_intent(VenueId::BINANCE, true, true).await;
    assert!(events.iter().any(|event| matches!(
        event,
        ExecutionEvent::OrderReject { reason, .. }
            if reason == "product requires a dedicated Binance USD-M execution client"
    )));
}

#[tokio::test]
async fn usdm_perp_rejects_a_marker_without_position_snapshot_capability() {
    let events = reject_unqualified_usdm_intent(VenueId::BINANCE_FUTURES, true, false).await;
    assert!(events.iter().any(|event| matches!(
        event,
        ExecutionEvent::OrderReject { reason, .. }
            if reason == "product requires a dedicated Binance USD-M execution client"
    )));
}

#[tokio::test]
async fn changed_market_reference_rejects_before_adapter_submission() {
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
    let (_, mut queues) = crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let now = now_micros();
    let snapshots =
        snapshot::SnapshotContainer::new(crate::tests::execution_test_market(now, 100.0));
    queues.set_market_reader(snapshots.reader());
    let (_tx, rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        queues,
        vec![Box::new(client)],
        rx,
    );
    worker.venue_to_client.insert(VenueId::MOCK, 0);
    let mut intent = create_test_intent("BTCUSDT");
    intent.target_venue = Some(VenueId::MOCK);
    intent.price = Some(Price(rust_decimal::Decimal::new(1001, 1)));
    intent.order_type = OrderType::Limit;
    let mut life = ports::OrderIntentLifecycle::new(now, now + 1_000_000);
    life.max_slippage_bps = Some(25);
    life.max_order_notional = Some(rust_decimal::Decimal::from(10_000));
    let mut envelope = OrderIntentEnvelope::new(intent, life);
    envelope.price_reference = snapshots.load().execution_price_reference(&envelope.intent);
    assert!(envelope.validate_pre_execution(now, None).is_ok());
    snapshots.store(Arc::new(crate::tests::execution_test_market(now, 99.0)));
    worker
        .process_order_intents(&mut vec![envelope.clone()])
        .await;
    assert!(state.lock().unwrap().placed.is_empty());
    assert_eq!(worker.stats.orders_failed, 1);
    snapshots.store(Arc::new(crate::tests::execution_test_market(now, 100.0)));
    worker.process_order_intents(&mut vec![envelope]).await;
    assert_eq!(state.lock().unwrap().placed.len(), 1);
    assert_eq!(worker.stats.orders_placed, 1);
}

#[tokio::test]
async fn account_admission_requires_current_evidence_kill_clearance_and_limits() {
    let state = Arc::new(StdMutex::new(MockExecutionState::default()));
    let client = MockExecutionClient {
        state: Arc::clone(&state),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let missing = AccountId("missing-admission".to_string());
    let stale = AccountId("stale-admission".to_string());
    let disabled = AccountId("disabled-admission".to_string());
    let killed = AccountId("killed-admission".to_string());
    let limited = AccountId("limited-admission".to_string());
    let incomplete = AccountId("incomplete-admission".to_string());
    let malformed_asset = AccountId("malformed-asset-admission".to_string());
    let inconsistent_asset = AccountId("inconsistent-asset-admission".to_string());
    let venue_mismatch = AccountId("venue-mismatch-admission".to_string());
    let environment_mismatch = AccountId("environment-mismatch-admission".to_string());
    let product_mismatch = AccountId("product-mismatch-admission".to_string());
    let intent_venue_mismatch = AccountId("intent-venue-mismatch-admission".to_string());
    let blank_credential = AccountId("blank-credential-admission".to_string());
    let incomplete_evidence = AccountId("incomplete-evidence-admission".to_string());
    let no_spot_capability = AccountId("no-spot-capability-admission".to_string());
    let zero_open_orders = AccountId("zero-open-orders-admission".to_string());
    let unpriced = AccountId("unpriced-admission".to_string());
    let ready = AccountId("ready-admission".to_string());
    for (account_id, symbol) in [
        (&missing, "MISSING"),
        (&stale, "STALE"),
        (&disabled, "DISABLED"),
        (&killed, "KILLED"),
        (&limited, "LIMITED"),
        (&incomplete, "INCOMPLETE"),
        (&malformed_asset, "MALFORMED_ASSET"),
        (&inconsistent_asset, "INCONSISTENT_ASSET"),
        (&venue_mismatch, "VENUE_MISMATCH"),
        (&environment_mismatch, "ENVIRONMENT_MISMATCH"),
        (&product_mismatch, "PRODUCT_MISMATCH"),
        (&intent_venue_mismatch, "INTENT_VENUE_MISMATCH"),
        (&blank_credential, "BLANK_CREDENTIAL"),
        (&incomplete_evidence, "INCOMPLETE_EVIDENCE"),
        (&no_spot_capability, "NO_SPOT_CAPABILITY"),
        (&zero_open_orders, "ZERO_OPEN_ORDERS"),
        (&unpriced, "UNPRICED"),
        (&ready, "READY"),
    ] {
        let mut intent = create_test_intent(symbol);
        if symbol == "INTENT_VENUE_MISMATCH" {
            intent.target_venue = Some(VenueId::BINANCE);
        } else if symbol == "UNPRICED" {
            intent.price = None;
        }
        engine_queues
            .send_intent(account_id.clone(), intent)
            .expect("queue account-gated intent");
    }
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    worker.venue_to_client.insert(VenueId::BYBIT, 0);
    worker.account_to_client.insert(missing, 0);

    bind_ready_spot_admission(&mut worker, stale.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&stale)
        .expect("stale admission")
        .readback
        .valid_until = now_micros().saturating_sub(1);

    bind_ready_spot_admission(&mut worker, disabled.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&disabled)
        .expect("disabled admission")
        .readback
        .state = AccountReadbackState::Restricted;

    bind_ready_spot_admission(&mut worker, killed.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&killed)
        .expect("killed admission")
        .kill_switch_active = true;

    bind_ready_spot_admission(&mut worker, limited.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&limited)
        .expect("limited admission")
        .max_order_notional = rust_decimal::Decimal::from(99);

    bind_ready_spot_admission(&mut worker, incomplete.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&incomplete)
        .expect("incomplete admission")
        .readback
        .balances
        .clear();

    bind_ready_spot_admission(&mut worker, malformed_asset.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&malformed_asset)
        .expect("malformed-asset admission")
        .readback
        .balances[0]
        .usd_value = Some(-rust_decimal::Decimal::ONE);

    bind_ready_spot_admission(&mut worker, inconsistent_asset.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&inconsistent_asset)
        .expect("inconsistent-asset admission")
        .readback
        .balances[0]
        .total = rust_decimal::Decimal::ONE;

    bind_ready_spot_admission(&mut worker, venue_mismatch.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&venue_mismatch)
        .expect("venue-mismatch admission")
        .venue = VenueId::BINANCE;

    bind_ready_spot_admission(&mut worker, environment_mismatch.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&environment_mismatch)
        .expect("environment-mismatch admission")
        .environment = AccountExecutionEnvironment::Live;

    bind_ready_spot_admission(&mut worker, product_mismatch.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&product_mismatch)
        .expect("product-mismatch admission")
        .product_type = ProductType::TokenizedSecuritySpot;

    bind_ready_spot_admission(
        &mut worker,
        intent_venue_mismatch.clone(),
        0,
        VenueId::BYBIT,
    );

    bind_ready_spot_admission(&mut worker, blank_credential.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&blank_credential)
        .expect("blank-credential admission")
        .credential_reference = "   ".to_string();

    bind_ready_spot_admission(&mut worker, incomplete_evidence.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&incomplete_evidence)
        .expect("incomplete-evidence admission")
        .readback
        .evidence_digest = String::new();

    bind_ready_spot_admission(&mut worker, no_spot_capability.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&no_spot_capability)
        .expect("no-spot-capability admission")
        .readback
        .capability
        .can_trade_crypto_spot = false;

    bind_ready_spot_admission(&mut worker, zero_open_orders.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&zero_open_orders)
        .expect("zero-open-orders admission")
        .max_open_orders = 0;

    bind_ready_spot_admission(&mut worker, unpriced.clone(), 0, VenueId::BYBIT);

    bind_ready_spot_admission(&mut worker, ready, 0, VenueId::BYBIT);
    let mut queued = worker.queues.receive_envelopes();

    worker.process_order_intents(&mut queued).await;

    assert_eq!(state.lock().unwrap().placed, vec![Symbol::new("READY")]);
    let mut events = Vec::new();
    engine_queues.receive_events_into(&mut events);
    let rejects = events
        .iter()
        .filter_map(|event| match event {
            ExecutionEvent::OrderReject { reason, .. } => Some(reason.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rejects,
        vec![
            "account has no current external admission",
            "account external readback is stale or invalid",
            "external account readback is not enabled",
            "account kill switch is active",
            "account order-notional limit exceeded",
            "account admission has no externally read-back assets",
            "account admission has malformed externally read-back assets",
            "account admission has malformed externally read-back assets",
            "account admission venue does not match selected execution client",
            "account admission environment does not match execution client",
            "account admission product scope does not match intent",
            "intent venue does not match selected execution client",
            "account admission has no credential reference",
            "account admission has incomplete external evidence",
            "account capability does not permit crypto spot execution",
            "account open-order limit is not positive",
            "account notional limit requires a priced intent",
        ]
    );
}

#[test]
fn account_admission_counts_reconciled_open_orders() {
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
    let account_id = AccountId("restored-account".to_string());
    bind_ready_spot_admission(&mut worker, account_id.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&account_id)
        .expect("account admission")
        .max_open_orders = 1;
    worker.update_reconciled_open_orders(&WorkerReconcileSnapshot {
        clients: vec![ClientReconcileSnapshot {
            client_index: 0,
            venue: Some(VenueId::BYBIT),
            account_id: Some(account_id.clone()),
            open_orders: Ok(vec![OpenOrder {
                order_id: OrderId("restored-order".to_string()),
                client_order_id: Some("restored-client".to_string()),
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
            }]),
            balances: None,
            positions: None,
            recent_fills: None,
            ..Default::default()
        }],
    });

    assert_eq!(
        worker
            .validate_account_admission(
                &account_id,
                &create_test_intent("BTCUSDT"),
                0,
                now_micros(),
            )
            .unwrap_err(),
        "account open-order limit reached"
    );
}

#[test]
fn same_venue_account_binding_keeps_each_client_venue_identity() {
    let clients = vec![
        Box::new(MockExecutionClient {
            state: Arc::new(StdMutex::new(MockExecutionState::default())),
            place_error: false,
            list_error: false,
            cancel_error: false,
        }) as Box<dyn ExecutionClient>,
        Box::new(MockExecutionClient {
            state: Arc::new(StdMutex::new(MockExecutionState::default())),
            place_error: false,
            list_error: false,
            cancel_error: false,
        }) as Box<dyn ExecutionClient>,
    ];
    let (_engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        clients,
        control_rx,
    );
    let first_account = AccountId("same-venue-first".to_string());
    let second_account = AccountId("same-venue-second".to_string());
    bind_ready_spot_admission(&mut worker, first_account.clone(), 0, VenueId::BYBIT);
    bind_ready_spot_admission(&mut worker, second_account, 1, VenueId::BYBIT);

    assert!(worker
        .validate_account_admission(
            &first_account,
            &create_test_intent("BTCUSDT"),
            0,
            now_micros(),
        )
        .is_ok());
}

#[test]
fn zero_unvalued_balance_row_does_not_block_admission() {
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
    let account_id = AccountId("zero-balance-row".to_string());
    bind_ready_spot_admission(&mut worker, account_id.clone(), 0, VenueId::BYBIT);
    worker
        .account_admissions
        .get_mut(&account_id)
        .expect("account admission")
        .readback
        .balances
        .push(AccountBalance {
            asset: "EMPTY".to_string(),
            available: rust_decimal::Decimal::ZERO,
            frozen: rust_decimal::Decimal::ZERO,
            total: rust_decimal::Decimal::ZERO,
            usd_value: None,
        });

    assert!(worker
        .validate_account_admission(&account_id, &create_test_intent("BTCUSDT"), 0, now_micros(),)
        .is_ok());
}
