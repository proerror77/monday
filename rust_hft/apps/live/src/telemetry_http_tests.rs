use super::*;
use engine::{Engine, EngineConfig};
use snapshot::SnapshotContainer;
use std::sync::atomic::Ordering;
use std::time::Instant;
use tokio::sync::Mutex;

async fn send_raw_http(addr: SocketAddr, request: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect loopback");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write HTTP request");
    stream.flush().await.expect("flush request");

    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .await
        .expect("read HTTP response");
    let text = String::from_utf8(buf).expect("utf-8 response");
    let (head, body) = text
        .split_once("\r\n\r\n")
        .expect("HTTP response header/body split");
    let status_line = head.lines().next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    (status, head.to_string(), body.to_string())
}

#[test]
fn default_telemetry_http_config_binds_loopback_9090() {
    let config = TelemetryHttpConfig::default();
    assert_eq!(config.bind_address, "127.0.0.1");
    assert_eq!(config.port, 9090);
    assert_eq!(config.readiness_max_idle_secs, 5);
    assert!((config.readiness_max_utilization - 0.9).abs() < 1e-9);
}

#[tokio::test]
async fn all_endpoints_respond_lock_free_under_100ms_while_engine_mutex_is_held() {
    let engine = Engine::new(EngineConfig::default());
    let telemetry = engine.telemetry();
    let latency_monitor = engine.latency_monitor_arc();
    let truth_container = SnapshotContainer::new(RuntimeTruthStatus {
        reconciliation_complete: true,
        reconciliation_healthy: true,
        observed_at_us: now_micros(),
        account_id: None,
    });
    let runtime_truth_reader = truth_container.reader();

    // Populate counters, selectivity, and latency samples before locking Engine.
    telemetry.note_activity(now_micros());
    telemetry
        .counters
        .orders_submitted
        .fetch_add(7, Ordering::Relaxed);
    telemetry
        .counters
        .feed_stale_transitions
        .fetch_add(2, Ordering::Relaxed);
    telemetry
        .counters
        .feed_crossed_transitions
        .fetch_add(3, Ordering::Relaxed);
    telemetry
        .counters
        .feed_gapped_transitions
        .fetch_add(4, Ordering::Relaxed);
    telemetry
        .counters
        .feed_cancel_all_triggers
        .fetch_add(5, Ordering::Relaxed);
    telemetry
        .counters
        .cancel_rejected_count
        .fetch_add(6, Ordering::Relaxed);
    telemetry
        .counters
        .pending_fill_transitions
        .fetch_add(2, Ordering::Relaxed);
    telemetry
        .counters
        .expected_reject_cooldowns
        .fetch_add(3, Ordering::Relaxed);
    telemetry
        .counters
        .fatal_reject_halts
        .fetch_add(1, Ordering::Relaxed);
    telemetry
        .selectivity
        .post_only_reject_count
        .fetch_add(3, Ordering::Relaxed);
    telemetry
        .selectivity
        .cancel_race_fill_count
        .fetch_add(1, Ordering::Relaxed);
    telemetry
        .selectivity
        .partial_fill_count
        .fetch_add(4, Ordering::Relaxed);
    telemetry
        .selectivity
        .burst_latency_applied_count
        .fetch_add(2, Ordering::Relaxed);
    telemetry
        .selectivity
        .missed_touch_queue_count
        .fetch_add(5, Ordering::Relaxed);
    latency_monitor.record_latency(LatencyStage::EndToEnd, 120);
    latency_monitor.record_latency(LatencyStage::EndToEnd, 240);
    latency_monitor.record_latency(LatencyStage::IntentToResponse, 100_000);
    telemetry.fill_markouts.publish(
        [
            rust_decimal::Decimal::new(-55, 1),
            rust_decimal::Decimal::new(45, 1),
            rust_decimal::Decimal::new(145, 1),
            rust_decimal::Decimal::new(345, 1),
            rust_decimal::Decimal::new(-255, 1),
            rust_decimal::Decimal::new(445, 1),
        ],
        3,
    );

    let engine_arc = Arc::new(Mutex::new(engine));
    let server = BoundTelemetryHttpServer::bind(
        TelemetryHttpConfig::loopback(0),
        TelemetryHttpState::new(
            Arc::clone(&telemetry),
            Arc::clone(&latency_monitor),
            Arc::clone(&runtime_truth_reader),
        ),
    )
    .await
    .expect("bind ephemeral loopback server");
    let addr = server.local_addr();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server_handle = tokio::spawn(server.serve_with_shutdown(shutdown_rx));

    // Hold Mutex<Engine> across ALL concurrent HTTP probes!
    let _guard = engine_arc.lock().await;
    let started = Instant::now();
    let (r_health, r_healthz, r_ready, r_metrics) = tokio::join!(
        send_raw_http(addr, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        send_raw_http(addr, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        send_raw_http(addr, "GET /readiness HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        send_raw_http(
            addr,
            "GET /metrics.json HTTP/1.1\r\nHost: localhost\r\n\r\n"
        ),
    );
    let elapsed = started.elapsed();
    drop(_guard);

    assert!(
        elapsed < Duration::from_millis(100),
        "lock-free HTTP endpoints took {elapsed:?} while Mutex<Engine> was held"
    );

    assert_eq!(r_health.0, 200);
    let health_json: serde_json::Value = serde_json::from_str(&r_health.2).unwrap();
    assert_eq!(health_json["status"], "healthy");
    assert_eq!(health_json["service"], "hft-live");

    assert_eq!(r_healthz.0, 200);
    let healthz_json: serde_json::Value = serde_json::from_str(&r_healthz.2).unwrap();
    assert_eq!(healthz_json["status"], "healthy");

    assert_eq!(r_ready.0, 200);
    let ready_json: serde_json::Value = serde_json::from_str(&r_ready.2).unwrap();
    assert_eq!(ready_json["status"], "ready");

    assert_eq!(r_metrics.0, 200);
    let metrics_json: MetricsJsonResponse = serde_json::from_str(&r_metrics.2).unwrap();
    assert_eq!(metrics_json.counters.orders_submitted, 7);
    assert_eq!(metrics_json.counters.feed_stale_transitions, 2);
    assert_eq!(metrics_json.counters.feed_crossed_transitions, 3);
    assert_eq!(metrics_json.counters.feed_gapped_transitions, 4);
    assert_eq!(metrics_json.counters.feed_cancel_all_triggers, 5);
    assert_eq!(metrics_json.counters.cancel_rejected_count, 6);
    assert_eq!(metrics_json.counters.pending_fill_transitions, 2);
    assert_eq!(metrics_json.counters.expected_reject_cooldowns, 3);
    assert_eq!(metrics_json.counters.fatal_reject_halts, 1);
    assert_eq!(metrics_json.selectivity_counters.post_only_reject_count, 3);
    assert_eq!(metrics_json.selectivity_counters.cancel_race_fill_count, 1);
    assert_eq!(metrics_json.selectivity_counters.partial_fill_count, 4);
    assert_eq!(
        metrics_json
            .selectivity_counters
            .burst_latency_applied_count,
        2
    );
    assert_eq!(
        metrics_json.selectivity_counters.missed_touch_queue_count,
        5
    );
    assert_eq!(
        metrics_json.latency_us.end_to_end.as_ref().unwrap().count,
        2
    );
    let orders = metrics_json.latency_us.intent_to_response.unwrap();
    assert_eq!(orders.count, 1);
    assert_eq!(orders.p99_us, 100_000);
    assert_eq!(orders.p999_us, 100_000);
    assert_eq!(orders.max_us, 100_000);
    let [market, orders] = latency_monitor.take_sentinel_latency();
    assert_eq!(market.unwrap().count, 2);
    assert_eq!(orders.unwrap().count, 1);
    let markouts = metrics_json
        .fill_markouts_bps
        .as_ref()
        .expect("fill_markouts_bps exposed lock-free on /metrics.json");
    assert_eq!(markouts.h0s, "-5.5");
    assert_eq!(markouts.h1s, "4.5");
    assert_eq!(markouts.h2s, "14.5");
    assert_eq!(markouts.h4s, "34.5");
    assert_eq!(markouts.h8s, "-25.5");
    assert_eq!(markouts.h16s, "44.5");
    assert_eq!(markouts.sample_count, 3);

    let _ = shutdown_tx.send(());
    server_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn server_enforces_fail_closed_readiness_and_readonly_http_guards() {
    let engine = Engine::new(EngineConfig::default());
    let telemetry = engine.telemetry();
    let latency_monitor = engine.latency_monitor_arc();
    let runtime_truth_reader = engine.runtime_truth_reader();

    // Default RuntimeTruthStatus has observed_at_us = 0 -> fail-closed 503 on /readiness,
    // while /health remains 200 OK.
    telemetry.set_trading_mode(TradingMode::Paused);
    telemetry
        .counters
        .data_integrity_gaps
        .fetch_add(1, Ordering::Relaxed);

    let server = BoundTelemetryHttpServer::bind(
        TelemetryHttpConfig::loopback(0),
        TelemetryHttpState::new(telemetry, latency_monitor, runtime_truth_reader),
    )
    .await
    .expect("bind server");
    let addr = server.local_addr();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server_handle = tokio::spawn(server.serve_with_shutdown(shutdown_rx));

    let (health_status, _, _) =
        send_raw_http(addr, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert_eq!(health_status, 200);

    let (head_status, head_headers, head_body) =
        send_raw_http(addr, "HEAD /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert_eq!(head_status, 200);
    assert!(head_headers.contains("Content-Length:"));
    assert!(head_body.is_empty());

    let (ready_status, _, ready_body) =
        send_raw_http(addr, "GET /readiness HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert_eq!(ready_status, 503);
    let ready_json: ReadinessResponse = serde_json::from_str(&ready_body).unwrap();
    assert_eq!(ready_json.status, "not_ready");
    assert!(ready_json.detail.risk_halted);
    assert_eq!(ready_json.detail.data_integrity_gaps, 1);

    let (post_status, post_headers, _) =
        send_raw_http(addr, "POST /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert_eq!(post_status, 405);
    assert!(post_headers.contains("Allow: GET, HEAD"));

    let (not_found_status, _, _) =
        send_raw_http(addr, "GET /nope HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert_eq!(not_found_status, 404);

    let oversized = format!(
        "GET /health HTTP/1.1\r\nX-Pad: {}\r\n\r\n",
        "a".repeat(MAX_HEADER_BYTES + 64)
    );
    let (too_large_status, _, _) = send_raw_http(addr, &oversized).await;
    assert_eq!(too_large_status, 431);

    let _ = shutdown_tx.send(());
    server_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn engine_markouts_e2e_serves_metrics_lock_free_and_seals_cold_rollup_digest() {
    use chrono::{DateTime, Utc};
    use engine::{create_execution_queues, AccountLedger, ExecutionQueueConfig, LedgerAction};
    use governance::cold_telemetry::{
        ColdTelemetryError, ExecutionEnvironment, ExecutionQualityRollup, FillMarkoutsBps,
        SelectivityCounters, EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION,
    };
    use hft_core::{
        AccountId, AssetClass, ComplianceContext, OrderId, OrderType, Price, ProductType, Quantity,
        Side, Symbol, TimeInForce, VenueId,
    };
    use ports::{
        BookLevel, ExecutionEvent, MarketEvent, MarketSnapshot, OrderIntent, OrderIntentEnvelope,
        OrderIntentLifecycle,
    };
    use rust_decimal::Decimal;
    use std::str::FromStr;

    let dec = |s: &str| Decimal::from_str(s).unwrap();
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;

    let t0 = 1_000_000_u64;
    let mut engine = Engine::new_deterministic(cfg, t0);
    let mut ledger = AccountLedger::with_cash_balance(dec("100000"));
    let env_filled = OrderIntentEnvelope {
        intent: OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: AssetClass::Crypto,
            product_type: ProductType::Spot,
            compliance_context: ComplianceContext::default(),
            side: Side::Buy,
            quantity: Quantity(dec("1.0")),
            order_type: OrderType::Limit,
            price: Some(Price(dec("100.0"))),
            time_in_force: TimeInForce::PostOnly,
            strategy_id: "e2e_markout".to_string(),
            target_venue: Some(VenueId::BYBIT),
        },
        lifecycle: OrderIntentLifecycle {
            created_ts: t0,
            valid_until: u64::MAX,
            ..Default::default()
        },
        client_order_id: "cid-live-1".to_string(),
        account_id: None,
        price_reference: None,
        source_book_identity: None,
    };
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env_filled,
            timestamp_us: t0,
        })
        .unwrap();
    // Resting passive own bid at 99.95 (qty=90) must be excluded from markout microprice!
    let env_resting = OrderIntentEnvelope {
        intent: OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: AssetClass::Crypto,
            product_type: ProductType::Spot,
            compliance_context: ComplianceContext::default(),
            side: Side::Buy,
            quantity: Quantity(dec("90.0")),
            order_type: OrderType::Limit,
            price: Some(Price(dec("99.95"))),
            time_in_force: TimeInForce::PostOnly,
            strategy_id: "e2e_markout".to_string(),
            target_venue: Some(VenueId::BYBIT),
        },
        lifecycle: OrderIntentLifecycle {
            created_ts: t0,
            valid_until: u64::MAX,
            ..Default::default()
        },
        client_order_id: "cid-resting-own".to_string(),
        account_id: None,
        price_reference: None,
        source_book_identity: None,
    };
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env_resting,
            timestamp_us: t0,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("oid-resting-own".into()),
            client_order_id: Some("cid-resting-own".into()),
            account_id: None,
            venue: Some(VenueId::BYBIT),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("90.0")),
            requested_price: Some(Price(dec("99.95"))),
            strategy_id: "e2e_markout".to_string(),
            is_venue_ack: true,
            timestamp_us: t0,
        })
        .unwrap();
    engine.set_account_ledger(ledger);

    let ingester = engine.create_event_ingester_pair();
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);

    let snap_ev = |ts: u64, seq: u64, bid: &str, bid_q: &str, ask: &str, ask_q: &str| {
        MarketEvent::Snapshot(MarketSnapshot {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: ts,
            bids: vec![BookLevel {
                price: Price(dec(bid)),
                quantity: Quantity(dec(bid_q)),
            }],
            asks: vec![BookLevel {
                price: Price(dec(ask)),
                quantity: Quantity(dec(ask_q)),
            }],
            sequence: seq,
            source_venue: Some(VenueId::BYBIT),
            timestamps: Default::default(),
            provider_identity: None,
            is_synthetic: false,
        })
    };

    ingester
        .lock()
        .unwrap()
        .ingest(snap_ev(t0, 1, "99.95", "100", "100.05", "10"))
        .unwrap();
    engine.tick().unwrap();

    worker_queues
        .send_event(ExecutionEvent::OrderNew {
            order_id: OrderId("oid-live-1".into()),
            client_order_id: Some("cid-live-1".into()),
            account_id: Some(AccountId("acct-live".into())),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1.0")),
            requested_price: Some(Price(dec("100.0"))),
            arrival_price: None,
            timestamp: t0,
            venue: Some(VenueId::BYBIT),
            strategy_id: "e2e_markout".to_string(),
        })
        .unwrap();
    worker_queues
        .send_event(ExecutionEvent::Fill {
            order_id: OrderId("oid-live-1".into()),
            price: Price(dec("100.0")),
            quantity: Quantity(dec("1.0")),
            timestamp: t0,
            fill_id: "fill-live-1".to_string(),
        })
        .unwrap();
    worker_queues
        .send_event(ExecutionEvent::FeeCharged {
            order_id: OrderId("oid-live-1".into()),
            amount: dec("0.055"),
            timestamp: t0,
            fill_id: "fill-live-1".to_string(),
        })
        .unwrap();
    engine.tick().unwrap();

    // Advance through 1, 2, 4, 8, 16s with own resting bid present at 99.95 (qty=90).
    // Own-excluded microprices: 100.0, 100.1, 100.2, 100.4, 99.8, 100.5.
    for (seq, offset, bid, bid_q, ask) in [
        (2_u64, 1_000_000_u64, "100.05", "10", "100.15"),
        (3, 2_000_000, "100.15", "10", "100.25"),
        (4, 4_000_000, "100.35", "10", "100.45"),
        (5, 8_000_000, "99.75", "10", "99.85"),
        (6, 16_000_000, "100.45", "10", "100.55"),
    ] {
        ingester
            .lock()
            .unwrap()
            .ingest(snap_ev(t0 + offset, seq, bid, bid_q, ask, "10"))
            .unwrap();
        engine.tick().unwrap();
    }

    let telemetry = engine.telemetry();
    let latency_monitor = engine.latency_monitor_arc();
    let runtime_truth_reader = engine.runtime_truth_reader();
    let engine_arc = Arc::new(Mutex::new(engine));

    let server = BoundTelemetryHttpServer::bind(
        TelemetryHttpConfig::loopback(0),
        TelemetryHttpState::new(telemetry, latency_monitor, runtime_truth_reader),
    )
    .await
    .expect("bind loopback server");
    let addr = server.local_addr();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let handle = tokio::spawn(server.serve_with_shutdown(shutdown_rx));

    // Hold Mutex<Engine> while querying /metrics.json to prove zero lock contention!
    let guard = engine_arc.lock().await;
    let started = Instant::now();
    let (status, _, body) = send_raw_http(
        addr,
        "GET /metrics.json HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .await;
    assert!(started.elapsed() < Duration::from_millis(100));
    assert_eq!(status, 200);
    let metrics: MetricsJsonResponse = serde_json::from_str(&body).unwrap();
    let m = metrics
        .fill_markouts_bps
        .expect("matured markouts served over /metrics.json");
    assert_eq!(
        (
            m.h0s.as_str(),
            m.h1s.as_str(),
            m.h2s.as_str(),
            m.h4s.as_str(),
            m.h8s.as_str(),
            m.h16s.as_str(),
            m.sample_count,
        ),
        ("-5.5", "4.5", "14.5", "34.5", "-25.5", "44.5", 1)
    );
    drop(guard);

    let _ = shutdown_tx.send(());
    handle.await.unwrap().unwrap();

    // Seal into cold ExecutionQualityRollup and prove tamper detection on Some + parity on None.
    let parse_ts = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
    let base_rollup = ExecutionQualityRollup {
        schema_version: EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION.to_string(),
        generated_at: parse_ts("2026-12-09T04:00:00Z"),
        strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
        account_id: "acct:paper-bybit-tokyo-v2".to_string(),
        venue_id: "venue:bybit-usdt-perps".to_string(),
        environment: ExecutionEnvironment::Paper,
        window_from: parse_ts("2026-12-08T04:00:00Z"),
        window_to: parse_ts("2026-12-09T04:00:00Z"),
        trade_count: 1,
        tp_hits: 1,
        sl_hits: 0,
        ttl_exits: 0,
        selectivity_counters: SelectivityCounters::default(),
        realized_half_spread_p50_bps: 0.5,
        realized_half_spread_p90_bps: 0.5,
        mean_net_bps: 44.5,
        max_drawdown_pct: 0.0,
        payload_digest: String::new(),
        fill_selectivity_gap_bps: None,
        evaluated_armed_signals: None,
        missed_deep_wicks_count: None,
        top_symbol: Some("BTCUSDT".to_string()),
        top_symbol_share_pct: Some(100.0),
        questdb_table_ref: None,
        portfolio_snapshot_id: None,
        execution_receipt_ids: None,
        notes: None,
        feed_validity_transitions: None,
        oms_reject_escalation: None,
        fill_markouts_bps: None,
        onchain_state_checks: None,
    };
    let legacy_sealed = base_rollup.clone().finalize().expect("seal legacy");
    legacy_sealed.validate().expect("validate legacy");

    let mut with_markouts = base_rollup;
    with_markouts.fill_markouts_bps = Some(FillMarkoutsBps {
        h0s: m.h0s,
        h1s: m.h1s,
        h2s: m.h2s,
        h4s: m.h4s,
        h8s: m.h8s,
        h16s: m.h16s,
        sample_count: m.sample_count,
    });
    let sealed = with_markouts.finalize().expect("seal with markouts");
    sealed.validate().expect("validate with markouts");
    assert_ne!(sealed.payload_digest, legacy_sealed.payload_digest);

    let mut tampered = sealed.clone();
    tampered.fill_markouts_bps.as_mut().unwrap().h16s = "44.4".to_string();
    assert_eq!(
        tampered.validate().unwrap_err(),
        ColdTelemetryError::PayloadDigestMismatch
    );
}
