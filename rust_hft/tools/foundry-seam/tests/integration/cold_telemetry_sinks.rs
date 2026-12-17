use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::Router;
use chrono::{DateTime, Utc};
use hft_foundry_seam::exporter::{export_manifests, ExportConfig};
use hft_foundry_seam::redact::assert_no_secrets_str;
use hft_foundry_seam::seam_schema::{verify_manifest_bundle, DomainManifest, DomainName};
use hft_foundry_seam::telemetry::{
    ColdFillEvent, ColdOrderEvent, ColdTelemetryRecord, ColdTelemetrySink, ColdTickEvent,
    MondayV2RollupConfig, MondayV2RollupSink, QuestDbIlpConfig, QuestDbIlpSink,
    LIVE_TRADING_VPS_ENV_VAR,
};
use hft_foundry_seam::SeamError;
use hft_governance_contracts::cold_telemetry::{
    ExecutionEnvironment, ExecutionQualityRollup, FeedValidityTransitions, FillMarkoutsBps,
    SelectivityCounters, EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION,
};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;

fn env_test_lock() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}

struct EnvVarGuard {
    key: &'static str,
    previous: Option<String>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self { key, previous }
    }

    fn unset(key: &'static str) -> Self {
        let previous = std::env::var(key).ok();
        std::env::remove_var(key);
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        if let Some(ref prev) = self.previous {
            std::env::set_var(self.key, prev);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

fn ts(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn sample_tick() -> ColdTickEvent {
    ColdTickEvent {
        venue_id: "venue:bybit-usdt-perps".to_string(),
        symbol: "SOLUSDT".to_string(),
        environment: ExecutionEnvironment::Paper,
        ts_us: 1_765_252_800_100_000,
        bid_px: 215.40,
        ask_px: 215.44,
        mid_px: 215.42,
        spread_bps: 1.8568,
        seq: 1001,
    }
}

fn sample_order() -> ColdOrderEvent {
    ColdOrderEvent {
        venue_id: "venue:bybit-usdt-perps".to_string(),
        account_id: "acct:paper-bybit-tokyo-v2".to_string(),
        strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
        symbol: "SOLUSDT".to_string(),
        side: "Buy".to_string(),
        event_type: "ack".to_string(),
        environment: ExecutionEnvironment::Paper,
        ts_us: 1_765_252_800_150_000,
        order_id: "ord-paper-1001".to_string(),
        price: 215.40,
        qty: 12.5,
        latency_us: 340,
    }
}

fn sample_fill() -> ColdFillEvent {
    ColdFillEvent {
        venue_id: "venue:bybit-usdt-perps".to_string(),
        account_id: "acct:paper-bybit-tokyo-v2".to_string(),
        strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
        symbol: "SOLUSDT".to_string(),
        side: "Buy".to_string(),
        exit_reason: "tp".to_string(),
        environment: ExecutionEnvironment::Paper,
        ts_us: 1_765_252_800_250_000,
        order_id: "ord-paper-1001".to_string(),
        fill_id: "fill-paper-1001".to_string(),
        fill_px: 215.40,
        mid_px: 215.42,
        qty: 12.5,
        realized_half_spread_bps: 0.9284,
        net_bps: 14.8,
        fee_bps: -0.5,
        is_partial: false,
    }
}

fn sample_rollup(anomalous: bool, window_to: &str) -> ExecutionQualityRollup {
    ExecutionQualityRollup {
        schema_version: EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION.to_string(),
        generated_at: ts(window_to),
        strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
        account_id: "acct:paper-bybit-tokyo-v2".to_string(),
        venue_id: if anomalous {
            "venue:bybit-usdt-perps".to_string()
        } else {
            "venue:binance-usdm-perps".to_string()
        },
        environment: if anomalous {
            ExecutionEnvironment::Paper
        } else {
            ExecutionEnvironment::LiveSmall
        },
        window_from: ts("2026-12-08T04:00:00Z"),
        window_to: ts(window_to),
        trade_count: 18,
        tp_hits: 12,
        sl_hits: 2,
        ttl_exits: 4,
        selectivity_counters: SelectivityCounters {
            post_only_reject_count: if anomalous { 5 } else { 0 },
            cancel_race_fill_count: if anomalous { 1 } else { 0 },
            partial_fill_count: 3,
            burst_latency_applied_count: if anomalous { 2 } else { 0 },
            missed_touch_queue_count: if anomalous { 7 } else { 0 },
        },
        realized_half_spread_p50_bps: 1.8,
        realized_half_spread_p90_bps: 4.2,
        mean_net_bps: if anomalous { -2.35 } else { 14.8 },
        max_drawdown_pct: 1.45,
        payload_digest: String::new(),
        fill_selectivity_gap_bps: Some(-3.2),
        evaluated_armed_signals: Some(142),
        missed_deep_wicks_count: if anomalous { Some(9) } else { None },
        top_symbol: Some("SOLUSDT".to_string()),
        top_symbol_share_pct: Some(22.2),
        questdb_table_ref: Some("questdb:monday_exec_fills_v1".to_string()),
        portfolio_snapshot_id: Some("snap:paper-b-v2-20261209T0400".to_string()),
        execution_receipt_ids: Some(vec!["rcpt:exec:dep-001:rev-3:activate".to_string()]),
        notes: Some("24h cold rollup synced to QuestDB and MondayV2 Ontology SQL.".to_string()),
        feed_validity_transitions: if anomalous {
            Some(FeedValidityTransitions {
                stale_count: 2,
                crossed_count: 1,
                gapped_count: 3,
                cancel_all_triggers: 4,
            })
        } else {
            None
        },
        oms_reject_escalation: None,
        fill_markouts_bps: None,
        onchain_state_checks: None,
    }
    .finalize()
    .expect("finalize rollup")
}

#[derive(Clone)]
struct CapturedIlpRequest {
    params: HashMap<String, String>,
    auth: Option<String>,
    body: String,
}

#[derive(Clone, Default)]
struct MockQuestDbState {
    fail_writes: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<CapturedIlpRequest>>>,
}

async fn handle_ilp_write(
    State(state): State<MockQuestDbState>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, String) {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    if state.fail_writes.load(Ordering::SeqCst) {
        let synthetic_err = ["questdb overload ", "sk-shouldredact999999"].concat();
        return (StatusCode::SERVICE_UNAVAILABLE, synthetic_err);
    }
    state
        .requests
        .lock()
        .expect("lock")
        .push(CapturedIlpRequest { params, auth, body });
    (StatusCode::NO_CONTENT, String::new())
}

async fn start_mock_questdb(state: MockQuestDbState) -> String {
    let app = Router::new()
        .route("/write", post(handle_ilp_write))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn questdb_ilp_sink_flushes_chunked_batches_over_http_and_fails_closed_on_errors() {
    let _lock = env_test_lock().lock().await;
    let _env = EnvVarGuard::unset(LIVE_TRADING_VPS_ENV_VAR);

    let state = MockQuestDbState::default();
    let base_url = start_mock_questdb(state.clone()).await;

    let sink = QuestDbIlpSink::new(
        QuestDbIlpConfig::http(&base_url)
            .with_bearer_token("questdb-test-token")
            .with_max_batch_lines(2),
    )
    .expect("construct QuestDbIlpSink");

    let mut rollup = sample_rollup(true, "2026-12-09T04:00:00Z");
    rollup.fill_markouts_bps = Some(FillMarkoutsBps {
        h0s: "-5.5".to_string(),
        h1s: "4.5".to_string(),
        h2s: "14.5".to_string(),
        h4s: "34.5".to_string(),
        h8s: "-25.5".to_string(),
        h16s: "44.5".to_string(),
        sample_count: 9,
    });
    let rollup = rollup.finalize().expect("finalize rollup with markouts");
    let records = vec![
        ColdTelemetryRecord::tick(sample_tick()),
        ColdTelemetryRecord::order(sample_order()),
        ColdTelemetryRecord::fill(sample_fill()),
        ColdTelemetryRecord::rollup(rollup.clone()),
    ];

    let receipt = sink
        .emit_batch(&records)
        .await
        .expect("emit batch succeeds");
    assert_eq!(receipt.sink_name, "questdb-ilp");
    assert_eq!(receipt.accepted_records, 4);
    assert_eq!(receipt.skipped_records, 0);
    assert_eq!(receipt.batches_flushed, 2);
    assert!(receipt.bytes_written > 0);
    assert_eq!(receipt.payload_digests, vec![rollup.payload_digest.clone()]);

    let captured = state.requests.lock().expect("lock").clone();
    assert_eq!(
        captured.len(),
        2,
        "4 records with max_batch_lines=2 => 2 chunks"
    );
    for req in &captured {
        assert_eq!(req.params.get("precision").map(String::as_str), Some("ns"));
        assert_eq!(req.auth.as_deref(), Some("Bearer questdb-test-token"));
        assert_eq!(req.body.lines().count(), 2);
    }
    let combined = format!("{}{}", captured[0].body, captured[1].body);
    assert!(combined.contains(
        "monday_exec_ticks_v1,environment=paper,symbol=SOLUSDT,venue_id=venue:bybit-usdt-perps "
    ));
    assert!(combined.contains("monday_exec_orders_v1,"));
    assert!(combined.contains("monday_exec_fills_v1,"));
    assert!(combined.contains("monday_exec_rollups_v1,"));
    assert!(combined.contains("feed_cancel_all_triggers=4i"));
    assert!(combined.contains("feed_crossed_transitions=1i"));
    assert!(combined.contains("feed_gapped_transitions=3i"));
    assert!(combined.contains("feed_stale_transitions=2i"));
    assert!(combined.contains("markout_h0s_bps=-5.5"));
    assert!(combined.contains("markout_h16s_bps=44.5"));
    assert!(combined.contains("markout_sample_count=9i"));
    assert!(combined.contains(" 1765252800100000000\n"));

    // Non-2xx HTTP status fails closed and redacts response body secrets.
    state.fail_writes.store(true, Ordering::SeqCst);
    let err = sink
        .emit_batch(&records[..1])
        .await
        .expect_err("503 response must fail closed");
    assert!(matches!(err, SeamError::Http(_)));
    assert!(err.to_string().contains("503"));
    assert!(!err.to_string().contains("sk-shouldredact999999"));

    // Invalid record in batch fails before issuing any HTTP request.
    state.fail_writes.store(false, Ordering::SeqCst);
    let req_count_before = state.requests.lock().expect("lock").len();
    let mut bad_tick = sample_tick();
    bad_tick.spread_bps = f64::NAN;
    let err = sink
        .emit_batch(&[
            ColdTelemetryRecord::tick(sample_tick()),
            ColdTelemetryRecord::tick(bad_tick),
        ])
        .await
        .expect_err("NaN float must fail closed");
    assert!(matches!(err, SeamError::Validation(_)));
    assert_eq!(
        state.requests.lock().expect("lock").len(),
        req_count_before,
        "pre-validation failure must flush zero chunks"
    );
}

#[tokio::test]
async fn questdb_ilp_sink_refuses_execution_when_hft_live_trading_vps_is_set() {
    let _lock = env_test_lock().lock().await;

    // 1. Construct while unset, then set HFT_LIVE_TRADING_VPS=1 before emit_batch -> fail closed.
    let buf = Arc::new(Mutex::new(Vec::new()));
    let sink = {
        let _unset = EnvVarGuard::unset(LIVE_TRADING_VPS_ENV_VAR);
        QuestDbIlpSink::new(QuestDbIlpConfig::in_memory(buf.clone())).expect("construct off-box")
    };
    {
        let _set = EnvVarGuard::set(LIVE_TRADING_VPS_ENV_VAR, "1");
        // Constructing new sink on live trading VPS must fail closed.
        let new_err = QuestDbIlpSink::new(QuestDbIlpConfig::in_memory(buf.clone()))
            .err()
            .expect("new() must fail closed when HFT_LIVE_TRADING_VPS=1");
        assert!(new_err.to_string().contains(LIVE_TRADING_VPS_ENV_VAR));

        // Emitting on previously constructed sink must ALSO fail closed.
        let emit_err = sink
            .emit_batch(&[ColdTelemetryRecord::tick(sample_tick())])
            .await
            .expect_err("emit_batch() must fail closed when HFT_LIVE_TRADING_VPS=1");
        assert!(emit_err.to_string().contains(LIVE_TRADING_VPS_ENV_VAR));
        assert!(buf.lock().expect("lock").is_empty());
    }
}

#[tokio::test]
async fn questdb_ilp_sink_file_transport_writes_offline_replay_and_rejects_symlinks() {
    let _lock = env_test_lock().lock().await;
    let _env = EnvVarGuard::unset(LIVE_TRADING_VPS_ENV_VAR);

    let temp = TempDir::new().expect("tempdir");
    let ilp_path = temp.path().join("cold").join("exec.ilp");
    let sink = QuestDbIlpSink::new(QuestDbIlpConfig::file(&ilp_path)).expect("file sink");

    let r1 = sink
        .emit_batch(&[ColdTelemetryRecord::tick(sample_tick())])
        .await
        .expect("first batch");
    let r2 = sink
        .emit_batch(&[ColdTelemetryRecord::fill(sample_fill())])
        .await
        .expect("second batch");
    assert_eq!(r1.accepted_records, 1);
    assert_eq!(r2.accepted_records, 1);

    let text = fs::read_to_string(&ilp_path).expect("read ilp file");
    assert_eq!(text.lines().count(), 2);
    assert!(text.contains("monday_exec_ticks_v1"));
    assert!(text.contains("monday_exec_fills_v1"));

    // Symlink target must be rejected fail-closed.
    let outside = temp.path().join("outside.ilp");
    fs::write(&outside, "").expect("create outside");
    let symlink_path = temp.path().join("link.ilp");
    std::os::unix::fs::symlink(&outside, &symlink_path).expect("symlink");
    let symlink_sink =
        QuestDbIlpSink::new(QuestDbIlpConfig::file(&symlink_path)).expect("construct");
    assert!(symlink_sink
        .emit_batch(&[ColdTelemetryRecord::tick(sample_tick())])
        .await
        .is_err());
}

#[tokio::test]
async fn monday_v2_rollup_sink_and_export_manifests_roundtrip_cli_and_library() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();

    let sink_out = root.join("cold-telemetry");
    let sink = MondayV2RollupSink::new(MondayV2RollupConfig::new(&sink_out))
        .expect("construct MondayV2RollupSink");

    let clean_rollup = sample_rollup(false, "2026-12-09T04:00:00Z");
    let anomalous_rollup = sample_rollup(true, "2026-12-09T05:00:00Z");

    let mixed_batch = vec![
        ColdTelemetryRecord::tick(sample_tick()),
        ColdTelemetryRecord::order(sample_order()),
        ColdTelemetryRecord::fill(sample_fill()),
        ColdTelemetryRecord::rollup(clean_rollup.clone()),
        ColdTelemetryRecord::rollup(anomalous_rollup.clone()),
    ];

    let receipt = sink
        .emit_batch(&mixed_batch)
        .await
        .expect("MondayV2RollupSink emit_batch");
    assert_eq!(receipt.sink_name, "monday-v2-rollup");
    assert_eq!(receipt.accepted_records, 2);
    assert_eq!(receipt.skipped_records, 3);
    assert_eq!(receipt.batches_flushed, 1);
    assert_eq!(receipt.artifact_paths.len(), 2);
    assert_eq!(
        receipt.payload_digests,
        vec![
            clean_rollup.payload_digest.clone(),
            anomalous_rollup.payload_digest.clone()
        ]
    );

    for path_str in &receipt.artifact_paths {
        let mode = fs::metadata(path_str).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "rollup artifact must be 0o644");
        let parsed: ExecutionQualityRollup =
            serde_json::from_slice(&fs::read(path_str).expect("read rollup")).expect("parse");
        parsed.validate().expect("persisted rollup validates");
    }

    // 1. Library export_manifests roundtrip
    let lib_bundle_dir = root.join("bundle-lib");
    let cfg = ExportConfig {
        out_dir: lib_bundle_dir.clone(),
        system_config: None,
        feedback_log: None,
        trusted_keys: None,
        collector_receipts_dir: None,
        host_health_dir: None,
        research_dir: None,
        execution_rollups_dir: Some(sink.rollups_dir()),
        ledger_projections_dir: None,
        monday_commit: Some("d067ad63446be2e2c1c49ace8220df637f020204".to_string()),
        scope: "w2-pr3-test".to_string(),
        generated_at: ts("2026-12-09T05:05:00Z"),
    };
    let summary = export_manifests(&cfg).expect("export_manifests succeeds");
    verify_manifest_bundle(&lib_bundle_dir).expect("library bundle verifies");

    assert!(summary.index.domains["Trading"].complete);
    assert!(summary.index.domains["Strategy"].complete);

    let trading_raw = fs::read_to_string(lib_bundle_dir.join("trading.json")).expect("trading");
    assert_no_secrets_str(&trading_raw, "trading.json").expect("no secrets");
    let trading: DomainManifest = serde_json::from_str(&trading_raw).expect("parse trading");
    assert_eq!(
        trading
            .records
            .get("TradingPerformanceSnapshot")
            .expect("TradingPerformanceSnapshot")
            .len(),
        2
    );
    let exec_health = trading
        .records
        .get("ExecutionHealthObservation")
        .expect("ExecutionHealthObservation for anomalous rollup only");
    assert_eq!(
        exec_health.len(),
        1,
        "only anomalous rollup emits ExecutionHealthObservation"
    );

    let strategy_raw = fs::read_to_string(lib_bundle_dir.join("strategy.json")).expect("strategy");
    assert_no_secrets_str(&strategy_raw, "strategy.json").expect("no secrets");
    let strategy: DomainManifest = serde_json::from_str(&strategy_raw).expect("parse strategy");
    let perf_obs = strategy
        .records
        .get("PerformanceObservation")
        .expect("PerformanceObservation");
    assert_eq!(perf_obs.len(), 2);
    for obs in perf_obs {
        let id = obs["observationId"].as_str().expect("observationId");
        assert!(id.starts_with("src:perf-obs:"));
        assert!(obs.get("windowFrom").is_some());
        assert!(obs.get("windowTo").is_some());
        assert!(obs.get("source").is_some());
        assert!(obs.get("selectivityCounters").is_some());
    }

    // 2. CLI binary `monday-export-manifests --execution-rollups-dir` roundtrip
    let cli_bundle_dir = root.join("bundle-cli");
    let status = Command::new(env!("CARGO_BIN_EXE_monday-export-manifests"))
        .arg("--out")
        .arg(&cli_bundle_dir)
        .arg("--execution-rollups-dir")
        .arg(sink.rollups_dir())
        .arg("--scope")
        .arg("w2-pr3-cli")
        .arg("--generated-at")
        .arg("2026-12-09T05:05:00Z")
        .status()
        .expect("spawn monday-export-manifests");
    assert!(status.success(), "monday-export-manifests CLI must succeed");
    let cli_index = verify_manifest_bundle(&cli_bundle_dir).expect("CLI bundle verifies");
    assert_eq!(cli_index.domains["Trading"].record_count, 3);
    assert_eq!(cli_index.domains["Strategy"].record_count, 2);
}

#[test]
fn export_manifests_fails_closed_on_tampered_rollup_digest_in_execution_rollups_dir() {
    let temp = TempDir::new().expect("tempdir");
    let rollups_dir = temp.path().join("bad-rollups");
    fs::create_dir(&rollups_dir).expect("mkdir");

    let mut tampered = sample_rollup(false, "2026-12-09T04:00:00Z");
    tampered.mean_net_bps += 10.0; // invalidates payload_digest
    fs::write(
        rollups_dir.join("tampered.rollup.v1.json"),
        serde_json::to_vec_pretty(&tampered).expect("json"),
    )
    .expect("write tampered");

    // Also include a file smuggling a forbidden raw holdout field.
    let mut raw_leak =
        serde_json::to_value(sample_rollup(false, "2026-12-09T05:00:00Z")).expect("to_value");
    raw_leak
        .as_object_mut()
        .expect("obj")
        .insert("holdoutRows".to_string(), json!([{"px": 1.0}]));
    fs::write(
        rollups_dir.join("holdout-leak.rollup.v1.json"),
        serde_json::to_vec_pretty(&raw_leak).expect("json"),
    )
    .expect("write holdout leak");

    let out_dir = temp.path().join("bundle-out");
    let cfg = ExportConfig {
        out_dir: out_dir.clone(),
        system_config: None,
        feedback_log: None,
        trusted_keys: None,
        collector_receipts_dir: None,
        host_health_dir: None,
        research_dir: None,
        execution_rollups_dir: Some(rollups_dir),
        ledger_projections_dir: None,
        monday_commit: None,
        scope: "tamper-test".to_string(),
        generated_at: ts("2026-12-09T05:10:00Z"),
    };
    let summary = export_manifests(&cfg).expect("export writes incomplete bundle");
    verify_manifest_bundle(&out_dir).expect("index matches incomplete flags");

    for domain in [DomainName::Trading, DomainName::Strategy] {
        let entry = &summary.index.domains[domain.as_str()];
        assert!(
            !entry.complete,
            "domain {} must be marked complete=false on tampered/invalid rollup",
            domain.as_str()
        );
        assert_eq!(entry.record_count, 0);
    }
}

#[tokio::test]
async fn monday_v2_rollup_sink_emits_minimal_full_and_zero_trade_rollups() {
    let temp = TempDir::new().expect("tempdir");
    let root = std::env::var_os("MONDAY_W2_PR3_SCHEMA_EXPORT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temp.path().to_path_buf());
    fs::create_dir_all(&root).expect("mkdir root");

    let minimal = ExecutionQualityRollup {
        schema_version: EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION.to_string(),
        generated_at: ts("2026-12-09T04:00:00Z"),
        strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
        account_id: "acct:paper-bybit-tokyo-v2".to_string(),
        venue_id: "venue:bybit-usdt-perps".to_string(),
        environment: ExecutionEnvironment::Paper,
        window_from: ts("2026-12-08T04:00:00Z"),
        window_to: ts("2026-12-09T04:00:00Z"),
        trade_count: 18,
        tp_hits: 12,
        sl_hits: 2,
        ttl_exits: 4,
        selectivity_counters: SelectivityCounters {
            post_only_reject_count: 5,
            cancel_race_fill_count: 1,
            partial_fill_count: 3,
            burst_latency_applied_count: 2,
            missed_touch_queue_count: 7,
        },
        realized_half_spread_p50_bps: 1.8,
        realized_half_spread_p90_bps: 4.2,
        mean_net_bps: -2.35,
        max_drawdown_pct: 1.45,
        payload_digest: String::new(),
        fill_selectivity_gap_bps: None,
        evaluated_armed_signals: None,
        missed_deep_wicks_count: None,
        top_symbol: None,
        top_symbol_share_pct: None,
        questdb_table_ref: None,
        portfolio_snapshot_id: None,
        execution_receipt_ids: None,
        notes: None,
        feed_validity_transitions: None,
        oms_reject_escalation: None,
        fill_markouts_bps: None,
        onchain_state_checks: None,
    }
    .finalize()
    .expect("finalize minimal");

    let mut full = sample_rollup(false, "2026-12-09T05:00:00Z");
    full.missed_deep_wicks_count = Some(0);
    full.feed_validity_transitions = Some(FeedValidityTransitions {
        stale_count: 2,
        crossed_count: 1,
        gapped_count: 3,
        cancel_all_triggers: 4,
    });
    full.oms_reject_escalation = Some(
        hft_governance_contracts::cold_telemetry::OmsRejectEscalation {
            cancel_rejected_count: 3,
            pending_fill_transitions: 1,
            expected_reject_cooldowns: 2,
            fatal_reject_halts: 0,
        },
    );
    full.fill_markouts_bps = Some(FillMarkoutsBps {
        h0s: "-5.5".to_string(),
        h1s: "0".to_string(),
        h2s: "14.5".to_string(),
        h4s: "34.5".to_string(),
        h8s: "-25.5".to_string(),
        h16s: "44.5".to_string(),
        sample_count: 14,
    });
    full.onchain_state_checks = Some(vec![
        hft_governance_contracts::cold_telemetry::OnchainStateCheck {
            chain_id: 137,
            venue: "polymarket:polygon".to_string(),
            reorg_resync_count: 1,
            window_drift_count: 0,
            bloom_retry_timeouts: 2,
            last_verified_block: 65_123_456,
            chain_ref: None,
        },
        hft_governance_contracts::cold_telemetry::OnchainStateCheck {
            chain_id: 1,
            venue: "univ3:ethereum".to_string(),
            reorg_resync_count: 0,
            window_drift_count: 1,
            bloom_retry_timeouts: 0,
            last_verified_block: 21_000_042,
            chain_ref: None,
        },
    ]);
    let full = full.finalize().expect("finalize full 31-field rollup");

    let mut empty_onchain = sample_rollup(false, "2026-12-09T05:30:00Z");
    empty_onchain.onchain_state_checks = Some(Vec::new());
    let empty_onchain = empty_onchain
        .finalize()
        .expect("finalize empty onchain_state_checks rollup");

    let zero_trade = ExecutionQualityRollup {
        schema_version: EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION.to_string(),
        generated_at: ts("2026-12-09T06:00:00Z"),
        strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
        account_id: "acct:paper-bybit-tokyo-v2".to_string(),
        venue_id: "venue:bybit-usdt-perps".to_string(),
        environment: ExecutionEnvironment::Shadow,
        window_from: ts("2026-12-09T05:00:00Z"),
        window_to: ts("2026-12-09T06:00:00Z"),
        trade_count: 0,
        tp_hits: 0,
        sl_hits: 0,
        ttl_exits: 0,
        selectivity_counters: SelectivityCounters::default(),
        realized_half_spread_p50_bps: 0.0,
        realized_half_spread_p90_bps: 0.0,
        mean_net_bps: 0.0,
        max_drawdown_pct: 0.0,
        payload_digest: String::new(),
        fill_selectivity_gap_bps: None,
        evaluated_armed_signals: Some(0),
        missed_deep_wicks_count: Some(0),
        top_symbol: None,
        top_symbol_share_pct: None,
        questdb_table_ref: None,
        portfolio_snapshot_id: None,
        execution_receipt_ids: None,
        notes: None,
        feed_validity_transitions: None,
        oms_reject_escalation: None,
        fill_markouts_bps: None,
        onchain_state_checks: None,
    }
    .finalize()
    .expect("finalize zero_trade");

    let projected_full = hft_foundry_seam::telemetry::project_rollup_to_domain_records(&full)
        .expect("project full rollup");
    let full_health = projected_full
        .execution_health_observation
        .expect("feed_validity_transitions.cancel_all_triggers > 0 must emit health observation");
    assert!(
        full_health["orderAnomalies"]
            .as_str()
            .unwrap_or("")
            .contains("feed_cancel_all_triggers=4"),
        "expected feed_cancel_all_triggers=4 in {full_health}"
    );
    assert!(
        full_health["orderAnomalies"]
            .as_str()
            .unwrap_or("")
            .contains("onchain_reorg_resync_count=1"),
        "expected onchain_reorg_resync_count=1 in {full_health}"
    );

    let sink =
        MondayV2RollupSink::new(MondayV2RollupConfig::new(&root)).expect("construct rollup sink");
    let receipt = sink
        .emit_batch(&[
            ColdTelemetryRecord::rollup(minimal),
            ColdTelemetryRecord::rollup(full),
            ColdTelemetryRecord::rollup(empty_onchain),
            ColdTelemetryRecord::rollup(zero_trade),
        ])
        .await
        .expect("emit 4 schema rollups");
    assert_eq!(receipt.accepted_records, 4);
    assert_eq!(receipt.artifact_paths.len(), 4);

    let bundle_dir = root.join("bundle");
    let cfg = ExportConfig {
        out_dir: bundle_dir.clone(),
        system_config: None,
        feedback_log: None,
        trusted_keys: None,
        collector_receipts_dir: None,
        host_health_dir: None,
        research_dir: None,
        execution_rollups_dir: Some(sink.rollups_dir()),
        ledger_projections_dir: None,
        monday_commit: Some("d067ad63446be2e2c1c49ace8220df637f020204".to_string()),
        scope: "w2-pr3-cross-repo-verify".to_string(),
        generated_at: ts("2026-12-09T06:05:00Z"),
    };
    export_manifests(&cfg).expect("export bundle");
    let verified = verify_manifest_bundle(&bundle_dir).expect("verify bundle");
    assert!(verified.domains["Trading"].complete);
    assert!(verified.domains["Strategy"].complete);
    assert_eq!(verified.domains["Trading"].record_count, 6);
    assert_eq!(verified.domains["Strategy"].record_count, 4);
}
