use chrono::{DateTime, Utc};
use ed25519_dalek::SigningKey;
use hft_foundry_seam::exporter::{export_manifests, ExportConfig};
use hft_foundry_seam::redact::{assert_no_secrets_str, redact_text};
use hft_foundry_seam::seam_schema::{
    normalize_pipeline_record, verify_manifest_bundle, DomainManifest, DomainName,
    DOMAIN_SOURCE_SPECS, MANIFEST_INDEX_SCHEMA_VERSION,
};
use hft_fs_safety::sha256_file;
use hft_governance_contracts::attribution::{
    sign_runtime_attribution_event, AttributionKind, AttributionMode, AttributionOutcome,
    RuntimeAttributionEvent,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use tempfile::TempDir;

fn fixed_time() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-07T12:00:00Z")
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn sample_system_yaml() -> &'static str {
    r#"
schema_version: "2.0"
engine:
  queue_capacity: 1024
  stale_us: 500000
  top_n: 20
venues:
  - name: "binance_usdm"
    account_id: "acct_paper_01"
    venue_type: "BINANCE"
    symbol_catalog:
      - "BTCUSDT@BINANCE"
    simulate_execution: true
    execution_mode: "Paper"
strategies:
  - name: "ofi_maker_v1"
    strategy_type: Formula
    symbols:
      - "BTCUSDT"
risk:
  risk_type: "Enhanced"
  global_position_limit: "5"
  global_notional_limit: "10000"
  max_daily_trades: 200
  max_orders_per_second: 10
  staleness_threshold_us: 250000
  max_daily_loss: "250"
  max_drawdown_pct: 3.5
portfolios:
  - name: "paper_main"
    strategies:
      - "ofi_maker_v1"
    max_notional: "10000"
"#
}

#[test]
fn v2_domain_source_catalog_matches_37_types_across_7_domains() {
    assert_eq!(DomainName::ALL.len(), 7);
    assert_eq!(DOMAIN_SOURCE_SPECS.len(), 37);

    let names: BTreeSet<&str> = DOMAIN_SOURCE_SPECS.iter().map(|s| s.object_type).collect();
    assert_eq!(names.len(), 37);

    // Spot-check critical V2 *Source types including 37th ResourceHealthObservation.
    for expected in [
        "Experiment",
        "BacktestReport",
        "DatasetVersion",
        "DataQualityReport",
        "ValidationSplit",
        "Strategy",
        "TrialDeployment",
        "Portfolio",
        "TradingAccount",
        "PortfolioSnapshot",
        "RiskPolicy",
        "RiskLimit",
        "ExecutionVenue",
        "TradingRuntime",
        "Order",
        "Fill",
        "ResourceHealthObservation",
    ] {
        assert!(names.contains(expected), "missing expected V2 type {expected}");
    }
}

#[test]
fn exports_valid_atomic_bundle_with_verified_sha256_index_and_signed_feedback() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();

    // 1. system.yaml
    let system_yaml_path = root.join("system.yaml");
    fs::write(&system_yaml_path, sample_system_yaml()).expect("write yaml");

    // 2. Signed feedback.jsonl + trusted-keys.json
    let signing_key = SigningKey::from_bytes(&[7_u8; 32]);
    let verifying_hex = hex::encode(signing_key.verifying_key().to_bytes());
    let trusted_keys_path = root.join("trusted-keys.json");
    fs::write(
        &trusted_keys_path,
        serde_json::to_vec(&BTreeMap::from([("rt-key-1", verifying_hex)])).expect("json"),
    )
    .expect("write keys");

    let fill_event = RuntimeAttributionEvent {
        event_id: "ev-fill-001".to_string(),
        deployment_id: "dep-paper-1".to_string(),
        asset_revision_id: "cand-1".to_string(),
        mission_id: Some("m-1".to_string()),
        mode: AttributionMode::Paper,
        outcome: AttributionOutcome::Healthy,
        kind: AttributionKind::Fill,
        strategy_id: Some("ofi_maker_v1".to_string()),
        order_id: Some("ord-999".to_string()),
        account_id: Some("acct_paper_01".to_string()),
        venue: Some("binance".to_string()),
        symbol: Some("BTCUSDT".to_string()),
        metrics: BTreeMap::from([("notional_usd".to_string(), 150.0)]),
        reason: None,
        observed_at: fixed_time(),
    };
    let snap_event = RuntimeAttributionEvent {
        event_id: "ev-snap-001".to_string(),
        deployment_id: "dep-paper-1".to_string(),
        asset_revision_id: "cand-1".to_string(),
        mission_id: Some("m-1".to_string()),
        mode: AttributionMode::Paper,
        outcome: AttributionOutcome::Healthy,
        kind: AttributionKind::PortfolioSnapshot,
        strategy_id: Some("ofi_maker_v1".to_string()),
        order_id: None,
        account_id: Some("acct_paper_01".to_string()),
        venue: Some("binance".to_string()),
        symbol: None,
        metrics: BTreeMap::from([
            ("net_pnl_usd".to_string(), 12.5),
            ("drawdown_pct".to_string(), 0.4),
        ]),
        reason: None,
        observed_at: fixed_time(),
    };
    let signed_fill =
        sign_runtime_attribution_event(fill_event, "rt-key-1", &signing_key).expect("sign fill");
    let signed_snap =
        sign_runtime_attribution_event(snap_event, "rt-key-1", &signing_key).expect("sign snap");
    let feedback_path = root.join("feedback.jsonl");
    fs::write(
        &feedback_path,
        format!(
            "{}\n{}\n",
            serde_json::to_string(&signed_fill).expect("json"),
            serde_json::to_string(&signed_snap).expect("json")
        ),
    )
    .expect("write feedback");

    // 3. Collector receipts dir
    let collector_dir = root.join("collector");
    fs::create_dir(&collector_dir).expect("mkdir collector");
    let sample_sha = "a".repeat(64);
    fs::write(
        collector_dir.join("binance-lob.sha256"),
        format!("{sample_sha}  btcusdt_20261207.parquet\n"),
    )
    .expect("write sha256");
    fs::write(
        collector_dir.join("completeness.json"),
        serde_json::to_vec(&json!({
            "datasetId": "binance-usdm-l2",
            "title": "Binance USD-M L2",
            "venue": "binance",
            "assetClass": "crypto",
            "granularity": "100ms",
            "hash": "b".repeat(64),
            "completeness": "99.98%",
            "duplicates": 0,
            "missing": 1,
            "outOfOrder": 0,
            "result": "pass"
        }))
        .expect("json"),
    )
    .expect("write completeness");

    // 4. Host health dir (includes private IP & synthetic token to confirm redaction)
    let health_dir = root.join("health");
    fs::create_dir(&health_dir).expect("mkdir health");
    let synthetic_bearer = ["Bearer ", "eyJhbGciOiJIUzI1NiJ9.payload.sig"].concat();
    fs::write(
        health_dir.join("collector-tokyo.json"),
        serde_json::to_vec(&json!({
            "observationId": "tokyo-ecs-1",
            "title": "Collector host 10.20.30.40 health",
            "resourceRef": "aliyun:acct1:tokyo:ecs-1",
            "status": "healthy",
            "source": format!("probe 192.168.1.55 {synthetic_bearer}"),
            "freshnessTTL": 60
        }))
        .expect("json"),
    )
    .expect("write health");

    // 5. Research metadata dir
    let research_dir = root.join("research");
    fs::create_dir(&research_dir).expect("mkdir research");
    fs::write(
        research_dir.join("run-summary.json"),
        serde_json::to_vec(&json!({
            "records": {
                "BacktestReport": [{
                    "reportId": "src:bt:run-001",
                    "title": "Backtest summary run-001",
                    "version": "v1",
                    "returnSummary": "+4.2 bps net",
                    "markings": ["FOLD_VALIDATION"]
                }]
            }
        }))
        .expect("json"),
    )
    .expect("write research");

    let out_dir = root.join("bundle-out");
    let cfg = ExportConfig {
        out_dir: out_dir.clone(),
        system_config: Some(system_yaml_path),
        feedback_log: Some(feedback_path),
        trusted_keys: Some(trusted_keys_path),
        collector_receipts_dir: Some(collector_dir),
        host_health_dir: Some(health_dir),
        research_dir: Some(research_dir),
        execution_rollups_dir: None,
        ledger_projections_dir: None,
        monday_commit: Some("99dc60ed0e580317312250b44dbdb939067a501d".to_string()),
        scope: "tokyo-prod".to_string(),
        generated_at: fixed_time(),
    };

    let summary = export_manifests(&cfg).expect("export succeeds");
    assert_eq!(summary.index.schema_version, MANIFEST_INDEX_SCHEMA_VERSION);
    assert_eq!(summary.index.domains.len(), 7);

    // Independently verify bundle integrity and SHA-256 digests.
    let verified = verify_manifest_bundle(&out_dir).expect("bundle verifies");
    for domain in DomainName::ALL {
        let entry = verified
            .domains
            .get(domain.as_str())
            .expect("domain entry exists");
        assert!(entry.complete, "domain {} should be complete", domain.as_str());
        let actual_sha = sha256_file(&out_dir.join(&entry.file)).expect("sha256_file");
        assert_eq!(entry.sha256, actual_sha);
    }

    // Verify Trading has summary-only Order & Fill with ledgerRef.
    let trading: DomainManifest =
        serde_json::from_slice(&fs::read(out_dir.join("trading.json")).expect("read trading"))
            .expect("parse trading");
    let orders = trading.records.get("Order").expect("Order records");
    assert_eq!(orders.len(), 1);
    assert!(orders[0].get("ledgerRef").is_some());
    assert!(orders[0].get("summary").is_some());
    assert_eq!(trading.records.get("Fill").expect("Fill records").len(), 1);

    // Verify Infrastructure has ResourceHealthObservation with IPs and bearer token redacted.
    let infra_raw = fs::read_to_string(out_dir.join("infrastructure.json")).expect("read infra");
    assert_no_secrets_str(&infra_raw, "infrastructure.json").expect("no secrets");
    assert!(!infra_raw.contains("10.20.30.40"));
    assert!(!infra_raw.contains("192.168.1.55"));
    assert!(!infra_raw.contains("eyJhbGciOiJIUzI1NiJ9"));
    let infra: DomainManifest = serde_json::from_str(&infra_raw).expect("parse infra");
    assert_eq!(
        infra
            .records
            .get("ResourceHealthObservation")
            .expect("ResourceHealthObservation")
            .len(),
        1
    );
}

#[test]
fn corrupt_inputs_and_bad_signatures_mark_domains_incomplete_fail_closed() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();

    // Corrupt YAML
    let bad_yaml = root.join("bad-system.yaml");
    fs::write(&bad_yaml, "venues: [not: valid: yaml: :::").expect("write bad yaml");

    // Signed feedback with tampered signature
    let signing_key = SigningKey::from_bytes(&[9_u8; 32]);
    let trusted_keys_path = root.join("trusted-keys.json");
    fs::write(
        &trusted_keys_path,
        serde_json::to_vec(&BTreeMap::from([(
            "rt-key-1",
            hex::encode(signing_key.verifying_key().to_bytes()),
        )]))
        .expect("json"),
    )
    .expect("write keys");

    let event = RuntimeAttributionEvent {
        event_id: "ev-tampered".to_string(),
        deployment_id: "dep-1".to_string(),
        asset_revision_id: "cand-1".to_string(),
        mission_id: None,
        mode: AttributionMode::Paper,
        outcome: AttributionOutcome::Activated,
        kind: AttributionKind::Activation,
        strategy_id: None,
        order_id: None,
        account_id: None,
        venue: None,
        symbol: None,
        metrics: BTreeMap::new(),
        reason: None,
        observed_at: fixed_time(),
    };
    let mut signed = sign_runtime_attribution_event(event, "rt-key-1", &signing_key).expect("sign");
    signed.signature_hex = "00".repeat(64);
    let feedback_path = root.join("feedback.jsonl");
    fs::write(
        &feedback_path,
        format!("{}\n", serde_json::to_string(&signed).expect("json")),
    )
    .expect("write tampered feedback");

    // Research file smuggling forbidden raw holdout rows
    let research_dir = root.join("research");
    fs::create_dir(&research_dir).expect("mkdir research");
    fs::write(
        research_dir.join("leak.json"),
        serde_json::to_vec(&json!({
            "records": {
                "BacktestReport": [{
                    "reportId": "src:bt:leak",
                    "title": "Bad leak",
                    "version": "v1",
                    "holdoutRows": [{"price": 99999.0}],
                    "markings": ["SEALED_HOLDOUT"]
                }]
            }
        }))
        .expect("json"),
    )
    .expect("write leak");

    let out_dir = root.join("out");
    let cfg = ExportConfig {
        out_dir: out_dir.clone(),
        system_config: Some(bad_yaml),
        feedback_log: Some(feedback_path),
        trusted_keys: Some(trusted_keys_path),
        collector_receipts_dir: None,
        host_health_dir: None,
        research_dir: Some(research_dir),
        execution_rollups_dir: None,
        ledger_projections_dir: None,
        monday_commit: None,
        scope: "test".to_string(),
        generated_at: fixed_time(),
    };

    let summary = export_manifests(&cfg).expect("export writes incomplete markers");
    for domain in [
        DomainName::Trading,
        DomainName::Strategy,
        DomainName::Portfolio,
        DomainName::Risk,
        DomainName::Research,
    ] {
        let entry = summary
            .index
            .domains
            .get(domain.as_str())
            .expect("entry present");
        assert!(
            !entry.complete,
            "domain {} must be complete=false on corrupt/tampered input",
            domain.as_str()
        );
        assert_eq!(
            entry.record_count, 0,
            "domain {} must emit zero partial rows from failed inputs",
            domain.as_str()
        );
    }
    // Index itself must still be self-consistent and verifiable!
    verify_manifest_bundle(&out_dir).expect("manifest-index matches incomplete flags");
}

#[test]
fn single_writer_and_secret_redaction_guards_work() {
    // Reject governance-reserved key prefix.
    let err = normalize_pipeline_record(
        DomainName::Strategy,
        "Strategy",
        &json!({
            "strategyId": "gov:strat-1",
            "title": "Forged governance strategy",
            "owner": "alice"
        }),
    )
    .expect_err("must reject gov: prefix");
    assert!(err.to_string().contains("single-writer"));

    // Reject forged ValidationSplit holdout claim.
    let err = normalize_pipeline_record(
        DomainName::Data,
        "ValidationSplit",
        &json!({
            "splitId": "src:split:1",
            "title": "Forged claim",
            "role": "holdout",
            "rule": "{\"kind\":\"holdout_claim\"}"
        }),
    )
    .expect_err("must reject forged holdout_claim");
    assert!(err.to_string().contains("single-writer"));

    // Verify dynamic synthetic secrets are redacted cleanly.
    let pem = [
        "-----BEGIN ",
        "PRIVATE KEY-----\nMIIBVQIBADANBgkqhkiG9w0BAQEFAASCAT8=\n-----END ",
        "PRIVATE KEY-----",
    ]
    .concat();
    let gh = ["ghp_", "0123456789abcdefABCD"].concat();
    let aws = ["AKIA", "0123456789ABCDEF"].concat();
    let uri = ["postgres://", "admin:supersecret@db.internal:5432/monday"].concat();
    let combined = format!("{pem} {gh} {aws} {uri} 10.0.0.1 alice@example.com");
    let redacted = redact_text(&combined);
    assert_no_secrets_str(&redacted, "redacted sample").expect("fully redacted");
    assert!(!redacted.contains("supersecret"));
    assert!(!redacted.contains("alice@example.com"));
}

#[test]
fn verify_manifest_bundle_rejects_tampered_digest_and_symlinks() {
    let temp = TempDir::new().expect("tempdir");
    let out_dir = temp.path().join("bundle");
    let cfg = ExportConfig {
        out_dir: out_dir.clone(),
        system_config: None,
        feedback_log: None,
        trusted_keys: None,
        collector_receipts_dir: None,
        host_health_dir: None,
        research_dir: None,
        execution_rollups_dir: None,
        ledger_projections_dir: None,
        monday_commit: None,
        scope: "verify-test".to_string(),
        generated_at: fixed_time(),
    };
    export_manifests(&cfg).expect("export");
    verify_manifest_bundle(&out_dir).expect("clean bundle verifies");

    // Tamper trading.json bytes without updating manifest-index.json -> must fail closed.
    let trading_path = out_dir.join("trading.json");
    let mut content = fs::read_to_string(&trading_path).expect("read");
    content.push(' ');
    fs::write(&trading_path, content).expect("write tampered");
    let err = verify_manifest_bundle(&out_dir).expect_err("tampered digest must fail");
    assert!(err.to_string().contains("SHA-256 mismatch"));

    // Replace trading.json with a symlink -> must fail closed.
    let target = temp.path().join("outside.json");
    fs::write(&target, "{}").expect("write outside");
    fs::remove_file(&trading_path).expect("rm");
    std::os::unix::fs::symlink(&target, &trading_path).expect("symlink");
    assert!(verify_manifest_bundle(&out_dir).is_err());
}

#[test]
fn multi_fill_order_aggregates_cleanly_and_ledger_projection_exports_positions() {
    use hft_governance_contracts::account_ledger_projection::{
        AccountLedgerProjectionParams, AccountLedgerProjectionV1, AccountModeV1,
        LedgerOpenOrderProjectionV1, LedgerOpenOrderStateV1, LedgerOrderSideV1, LedgerOrderTypeV1,
        LedgerPositionProjectionV1, LedgerReconciliationProjectionV1, LedgerTimeInForceV1,
        MondayV2RefsV1,
    };

    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();

    // 1. Modern system.yaml exercising GbdtWick, BinancePrediction, BybitLinear, quotes_only & portfolio currency.
    let system_yaml_path = root.join("system-modern.yaml");
    fs::write(
        &system_yaml_path,
        r#"
schema_version: "3.0"
quotes_only: false
engine:
  queue_capacity: 1024
  stale_us: 1000000
  top_n: 5
venues:
  - name: bybit-linear
    account_id: acct-bybit-1
    venue_type: BybitLinear
    simulate_execution: true
    symbol_catalog:
      - "BTCUSDT@BYBIT_LINEAR"
  - name: binance-prediction
    account_id: acct-pred-1
    venue_type: BinancePrediction
    simulate_execution: true
strategies:
  - name: strategy-b-v2
    strategy_type: GbdtWick
    symbols:
      - "BTCUSDT"
    params:
      kind: gbdt_wick
      model_path: "/models/gbdt.json"
portfolios:
  - name: crypto-perp
    currency: USDT
    max_notional: 25000
risk:
  risk_type: Enhanced
  global_position_limit: 5
  global_notional_limit: 50000
  max_daily_trades: 200
  max_orders_per_second: 10
  staleness_threshold_us: 500000
  max_concurrent_positions: 4
  max_pending_order_notional: 10000
  enhanced:
    max_concurrent_positions: 2
    max_pending_order_notional: 15000
    circuit_breaker_enabled: true
    cb_daily_loss_threshold: 2500
    cb_drawdown_threshold: 15.0
"#,
    )
    .expect("write modern yaml");

    // 2. Signed feedback.jsonl with 2 partial fills + 1 cancel on the SAME external order_id.
    let signing_key = SigningKey::from_bytes(&[9u8; 32]);
    let verifying_hex = hex::encode(signing_key.verifying_key().to_bytes());
    let trusted_keys_path = root.join("keys.json");
    fs::write(&trusted_keys_path, json!({ "k1": verifying_hex }).to_string()).expect("write keys");

    let mk_order_ev = |event_id: &str, kind: AttributionKind| {
        sign_runtime_attribution_event(
            RuntimeAttributionEvent {
                event_id: event_id.to_string(),
                deployment_id: "dep-strat-b".to_string(),
                asset_revision_id: "rev-3".to_string(),
                mission_id: Some("crypto-perp".to_string()),
                mode: AttributionMode::Shadow,
                outcome: AttributionOutcome::Healthy,
                kind,
                strategy_id: Some("strategy-b-v2".to_string()),
                order_id: Some("ord-multi-99".to_string()),
                account_id: Some("acct-bybit-1".to_string()),
                venue: Some("BYBIT_LINEAR".to_string()),
                symbol: Some("BTCUSDT".to_string()),
                metrics: BTreeMap::new(),
                reason: None,
                observed_at: fixed_time(),
            },
            "k1",
            &signing_key,
        )
        .expect("sign")
    };
    let ev_fill_1 = mk_order_ev("fill-1", AttributionKind::Fill);
    let ev_fill_2 = mk_order_ev("fill-2", AttributionKind::Fill);
    let ev_cancel = mk_order_ev("cancel-1", AttributionKind::Cancel);
    // Partial fill on `open-ord-7` WITHOUT cancel and WITHOUT remaining_qty=0:
    // must NOT infer terminal `filled`, and must unify with `open-ord-7` in AccountLedgerProjectionV1!
    let ev_partial_only = sign_runtime_attribution_event(
        RuntimeAttributionEvent {
            event_id: "fill-open-7".to_string(),
            deployment_id: "dep-strat-b".to_string(),
            asset_revision_id: "rev-3".to_string(),
            mission_id: None,
            mode: AttributionMode::Shadow,
            outcome: AttributionOutcome::Healthy,
            kind: AttributionKind::Fill,
            strategy_id: Some("strategy-b-v2".to_string()),
            order_id: Some("open-ord-7".to_string()),
            account_id: Some("acct-bybit-1".to_string()),
            venue: Some("BYBIT_LINEAR".to_string()),
            symbol: Some("BTCUSDT".to_string()),
            metrics: BTreeMap::new(),
            reason: None,
            observed_at: fixed_time(),
        },
        "k1",
        &signing_key,
    )
    .expect("sign partial fill");
    // Standalone partial fill NOT present in ledger open_orders -> still `partially_filled`, NOT `filled`.
    let ev_partial_standalone = sign_runtime_attribution_event(
        RuntimeAttributionEvent {
            event_id: "fill-partial-only".to_string(),
            deployment_id: "dep-strat-b".to_string(),
            asset_revision_id: "rev-3".to_string(),
            mission_id: None,
            mode: AttributionMode::Shadow,
            outcome: AttributionOutcome::Healthy,
            kind: AttributionKind::Fill,
            strategy_id: Some("strategy-b-v2".to_string()),
            order_id: Some("ord-partial-only".to_string()),
            account_id: Some("acct-bybit-1".to_string()),
            venue: Some("BYBIT_LINEAR".to_string()),
            symbol: Some("BTCUSDT".to_string()),
            metrics: BTreeMap::new(),
            reason: None,
            observed_at: fixed_time(),
        },
        "k1",
        &signing_key,
    )
    .expect("sign standalone partial");
    let t_old = fixed_time() - chrono::Duration::minutes(10);
    let t_after = fixed_time() + chrono::Duration::minutes(1);

    // Newer feedback Cancel at t_after (1 min AFTER seq 42 ledger projection) on `open-ord-8`:
    // must preserve newer `cancelled` status & newer `knownAt`, NOT revert to `open`!
    let ev_cancel_after_proj = sign_runtime_attribution_event(
        RuntimeAttributionEvent {
            event_id: "cancel-after-proj".to_string(),
            deployment_id: "dep-strat-b".to_string(),
            asset_revision_id: "rev-3".to_string(),
            mission_id: None,
            mode: AttributionMode::Shadow,
            outcome: AttributionOutcome::Healthy,
            kind: AttributionKind::Cancel,
            strategy_id: Some("strategy-b-v2".to_string()),
            order_id: Some("open-ord-8".to_string()),
            account_id: Some("acct-bybit-1".to_string()),
            venue: Some("BYBIT_LINEAR".to_string()),
            symbol: Some("BTCUSDT".to_string()),
            metrics: BTreeMap::new(),
            reason: None,
            observed_at: t_after,
        },
        "k1",
        &signing_key,
    )
    .expect("sign newer cancel");

    // Pre-transfer historical PortfolioSnapshot at t_old: must resolve PIT to `src:portfolio:old-portfolio`!
    let ev_snap_old = sign_runtime_attribution_event(
        RuntimeAttributionEvent {
            event_id: "snap-old".to_string(),
            deployment_id: "dep-strat-b".to_string(),
            asset_revision_id: "rev-2".to_string(),
            mission_id: None,
            mode: AttributionMode::Shadow,
            outcome: AttributionOutcome::Healthy,
            kind: AttributionKind::PortfolioSnapshot,
            strategy_id: Some("strategy-b-v2".to_string()),
            order_id: None,
            account_id: Some("acct-bybit-1".to_string()),
            venue: Some("BYBIT_LINEAR".to_string()),
            symbol: None,
            metrics: BTreeMap::from([("net_pnl_usd".to_string(), 10.0)]),
            reason: None,
            observed_at: t_old,
        },
        "k1",
        &signing_key,
    )
    .expect("sign old snap");

    // PortfolioSnapshot with mission_id = None (exact live runtime shape): must resolve to
    // `src:portfolio:crypto-perp`, NOT `src:portfolio:acct-bybit-1`!
    let ev_snap = sign_runtime_attribution_event(
        RuntimeAttributionEvent {
            event_id: "snap-1".to_string(),
            deployment_id: "dep-strat-b".to_string(),
            asset_revision_id: "rev-3".to_string(),
            mission_id: None,
            mode: AttributionMode::Shadow,
            outcome: AttributionOutcome::Healthy,
            kind: AttributionKind::PortfolioSnapshot,
            strategy_id: Some("strategy-b-v2".to_string()),
            order_id: None,
            account_id: Some("acct-bybit-1".to_string()),
            venue: Some("BYBIT_LINEAR".to_string()),
            symbol: None,
            metrics: BTreeMap::from([("net_pnl_usd".to_string(), 42.5)]),
            reason: None,
            observed_at: fixed_time(),
        },
        "k1",
        &signing_key,
    )
    .expect("sign snap");

    let feedback_path = root.join("feedback.jsonl");
    fs::write(
        &feedback_path,
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
            serde_json::to_string(&ev_fill_1).unwrap(),
            serde_json::to_string(&ev_fill_2).unwrap(),
            serde_json::to_string(&ev_cancel).unwrap(),
            serde_json::to_string(&ev_partial_only).unwrap(),
            serde_json::to_string(&ev_partial_standalone).unwrap(),
            serde_json::to_string(&ev_cancel_after_proj).unwrap(),
            serde_json::to_string(&ev_snap_old).unwrap(),
            serde_json::to_string(&ev_snap).unwrap(),
        ),
    )
    .expect("write feedback");

    // 3. Validated AccountLedgerProjectionV1 directory with TWO sequences across a portfolio
    //    transfer (seq 41 under `old-portfolio` at t_old vs seq 42 under `crypto-perp` at fixed_time)
    //    for the SAME (account_id, venue_id) holding BTCUSDT -> latest seq 42 wins with zero Position PK collisions!
    let ledger_dir = root.join("ledger");
    fs::create_dir(&ledger_dir).expect("mkdir ledger");
    let old_projection = AccountLedgerProjectionV1::new(AccountLedgerProjectionParams {
        projected_at: t_old,
        ledger_sequence: 41,
        strategy_version_id: "src:version:strat-b-v1".to_string(),
        account_id: "acct-bybit-1".to_string(),
        venue_id: "bybit-linear".to_string(),
        portfolio_id: "old-portfolio".to_string(),
        account_mode: AccountModeV1::Shadow,
        positions: vec![LedgerPositionProjectionV1 {
            symbol: "BTCUSDT".to_string(),
            venue_symbol: "BTCUSDT".to_string(),
            exact_decimal_qty: "0.10".to_string(),
            vwap_price: "94000.0".to_string(),
            realized_pnl_usd: "10.0".to_string(),
            unrealized_pnl_usd: "0.0".to_string(),
            updated_at: fixed_time(),
        }],
        open_orders: vec![],
        reconciliation: LedgerReconciliationProjectionV1 {
            exchange_reconciled: true,
            mismatch_count: 0,
            last_reconciled_at: fixed_time(),
        },
        monday_v2_refs: MondayV2RefsV1 {
            execution_venue_ref: "src:venue:bybit-linear".to_string(),
            trading_account_ref: "src:account:bybit-linear:acct-bybit-1".to_string(),
            strategy_version_ref: "src:version:strat-b-v1".to_string(),
            portfolio_ref: "src:portfolio:old-portfolio".to_string(),
            // Intentionally reuse the same `latest_snapshot_ref` as seq 42 to verify each
            // projection emits its own content-addressed PortfolioSnapshot PK without collision.
            latest_snapshot_ref: Some("src:ledger-snap:shared-prior-ref".to_string()),
            latest_receipt_ref: None,
        },
    })
    .expect("valid old projection");
    fs::write(
        ledger_dir.join("seq41.json"),
        serde_json::to_vec_pretty(&old_projection).unwrap(),
    )
    .expect("write old projection");

    let projection = AccountLedgerProjectionV1::new(AccountLedgerProjectionParams {
        projected_at: fixed_time(),
        ledger_sequence: 42,
        strategy_version_id: "src:version:strat-b-v2".to_string(),
        account_id: "acct-bybit-1".to_string(),
        venue_id: "bybit-linear".to_string(),
        portfolio_id: "crypto-perp".to_string(),
        account_mode: AccountModeV1::Shadow,
        positions: vec![LedgerPositionProjectionV1 {
            symbol: "BTCUSDT".to_string(),
            venue_symbol: "BTCUSDT".to_string(),
            exact_decimal_qty: "0.25".to_string(),
            vwap_price: "95000.5".to_string(),
            realized_pnl_usd: "120.25".to_string(),
            unrealized_pnl_usd: "-15.5".to_string(),
            updated_at: fixed_time(),
        }],
        open_orders: vec![
            LedgerOpenOrderProjectionV1 {
                order_id: "open-ord-7".to_string(),
                client_order_id: "cid-7".to_string(),
                symbol: "BTCUSDT".to_string(),
                side: LedgerOrderSideV1::Buy,
                order_type: LedgerOrderTypeV1::Limit,
                tif: LedgerTimeInForceV1::PostOnly,
                reduce_only: false,
                limit_price: Some("94500".to_string()),
                original_qty: "0.1".to_string(),
                filled_qty: "0.02".to_string(),
                remaining_qty: "0.08".to_string(),
                state: LedgerOpenOrderStateV1::PartiallyFilled,
            },
            LedgerOpenOrderProjectionV1 {
                order_id: "open-ord-8".to_string(),
                client_order_id: "cid-8".to_string(),
                symbol: "BTCUSDT".to_string(),
                side: LedgerOrderSideV1::Sell,
                order_type: LedgerOrderTypeV1::Limit,
                tif: LedgerTimeInForceV1::PostOnly,
                reduce_only: false,
                limit_price: Some("96000".to_string()),
                original_qty: "0.1".to_string(),
                filled_qty: "0".to_string(),
                remaining_qty: "0.1".to_string(),
                state: LedgerOpenOrderStateV1::Accepted,
            },
        ],
        reconciliation: LedgerReconciliationProjectionV1 {
            exchange_reconciled: true,
            mismatch_count: 0,
            last_reconciled_at: fixed_time(),
        },
        monday_v2_refs: MondayV2RefsV1 {
            execution_venue_ref: "src:venue:bybit-linear".to_string(),
            trading_account_ref: "src:account:bybit-linear:acct-bybit-1".to_string(),
            strategy_version_ref: "src:version:strat-b-v2".to_string(),
            portfolio_ref: "src:portfolio:crypto-perp".to_string(),
            latest_snapshot_ref: Some("src:ledger-snap:shared-prior-ref".to_string()),
            latest_receipt_ref: None,
        },
    })
    .expect("valid projection");
    fs::write(
        ledger_dir.join("seq42.json"),
        serde_json::to_vec_pretty(&projection).unwrap(),
    )
    .expect("write projection");

    let out_dir = root.join("out");
    let cfg = ExportConfig {
        out_dir: out_dir.clone(),
        system_config: Some(system_yaml_path),
        feedback_log: Some(feedback_path),
        trusted_keys: Some(trusted_keys_path),
        collector_receipts_dir: None,
        host_health_dir: None,
        research_dir: None,
        execution_rollups_dir: None,
        ledger_projections_dir: Some(ledger_dir),
        monday_commit: None,
        scope: "phase0-test".to_string(),
        generated_at: fixed_time(),
    };

    let summary = export_manifests(&cfg).expect("export succeeds");
    verify_manifest_bundle(&out_dir).expect("bundle verifies");
    assert!(summary.index.domains["Trading"].complete, "Trading must stay complete on multi-fill orders");
    assert!(summary.index.domains["Portfolio"].complete, "Portfolio must stay complete across portfolio transfer");
    assert!(summary.index.domains["Risk"].complete, "Risk must stay complete");

    let trading: DomainManifest =
        serde_json::from_str(&fs::read_to_string(out_dir.join("trading.json")).unwrap()).unwrap();
    let orders = trading.records.get("Order").expect("Orders");
    let fills = trading.records.get("Fill").expect("Fills");
    assert_eq!(fills.len(), 4, "all four fills preserved");
    assert_eq!(orders.len(), 4, "open-ord-7 and open-ord-8 unified into one Order each");

    let cancelled_after_proj = orders
        .iter()
        .find(|o| o["orderId"] == "src:order:bybit-linear:acct-bybit-1:open-ord-8")
        .expect("open-ord-8 unified with newer cancel");
    assert_eq!(
        cancelled_after_proj["orderStatus"], "cancelled",
        "newer feedback cancel must not be overwritten by older ledger projection"
    );
    assert_eq!(cancelled_after_proj["knownAt"], t_after.to_rfc3339());
    assert_eq!(cancelled_after_proj["side"], "sell");

    let multi_order = orders
        .iter()
        .find(|o| o["orderId"] == "src:order:bybit-linear:acct-bybit-1:ord-multi-99")
        .expect("aggregated multi-fill order uses configured venue slug");
    assert_eq!(multi_order["orderStatus"], "cancelled");
    assert_eq!(multi_order["accountRef"], "src:account:bybit-linear:acct-bybit-1");
    assert_eq!(multi_order["instrumentRef"], "src:instrument:bybit-linear:BTCUSDT");
    assert!(multi_order["summary"].as_str().unwrap().contains("fills=2"));

    let partial_only = orders
        .iter()
        .find(|o| o["orderId"] == "src:order:bybit-linear:acct-bybit-1:ord-partial-only")
        .expect("standalone partial order present");
    assert_eq!(
        partial_only["orderStatus"], "partially_filled",
        "single fill without remaining_qty=0 must not be marked filled"
    );

    let unified_open = orders
        .iter()
        .find(|o| o["orderId"] == "src:order:bybit-linear:acct-bybit-1:open-ord-7")
        .expect("open-ord-7 unified between feedback and ledger projection");
    assert_eq!(unified_open["orderStatus"], "partially_filled");
    assert!(unified_open["summary"].as_str().unwrap().contains("remaining=0.08"));
    assert!(unified_open["summary"].as_str().unwrap().contains("feedback=("));
    assert!(
        fills.iter().any(|f| f["orderRef"] == "src:order:bybit-linear:acct-bybit-1:open-ord-7"),
        "Fill.orderRef links directly to unified ledger+feedback Order"
    );

    let portfolio: DomainManifest =
        serde_json::from_str(&fs::read_to_string(out_dir.join("portfolio.json")).unwrap()).unwrap();
    let positions = portfolio.records.get("Position").expect("Positions exported");
    assert_eq!(positions.len(), 1, "only latest seq 42 Position emitted");
    assert_eq!(positions[0]["quantity"], 0.25);
    assert_eq!(positions[0]["reconciliationStatus"], "reconciled");
    assert_eq!(portfolio.records["Portfolio"][0]["currency"], "USDT");
    let snaps = portfolio.records.get("PortfolioSnapshot").expect("Snapshots");
    let ledger_snaps: Vec<_> = snaps
        .iter()
        .filter(|s| {
            s["snapshotId"]
                .as_str()
                .is_some_and(|id| id.starts_with("src:ledger-snap:bybit-linear:acct-bybit-1:"))
        })
        .collect();
    assert_eq!(
        ledger_snaps.len(),
        2,
        "seq 41 and seq 42 must emit two distinct content-addressed PortfolioSnapshots despite shared latest_snapshot_ref"
    );
    let feedback_snap_old = snaps
        .iter()
        .find(|s| s["snapshotId"] == "src:psnap:snap-old")
        .expect("pre-transfer historical PortfolioSnapshot present");
    assert_eq!(
        feedback_snap_old["portfolioRef"], "src:portfolio:old-portfolio",
        "historical snapshot at t_old resolves PIT to old-portfolio, not later crypto-perp"
    );
    let feedback_snap = snaps
        .iter()
        .find(|s| s["snapshotId"] == "src:psnap:snap-1")
        .expect("feedback PortfolioSnapshot present");
    assert_eq!(
        feedback_snap["portfolioRef"], "src:portfolio:crypto-perp",
        "mission_id=None feedback snapshot resolves to configured portfolio, not account_id"
    );

    let risk: DomainManifest =
        serde_json::from_str(&fs::read_to_string(out_dir.join("risk.json")).unwrap()).unwrap();
    let limits = risk.records.get("RiskLimit").expect("RiskLimits");
    let max_conc = limits
        .iter()
        .find(|l| l["measure"] == "max_concurrent_positions")
        .expect("max_concurrent_positions present");
    assert_eq!(max_conc["threshold"], 2.0, "enhanced.max_concurrent_positions overrides top-level");
    let max_pending = limits
        .iter()
        .find(|l| l["measure"] == "max_pending_order_notional")
        .expect("max_pending_order_notional present");
    assert_eq!(max_pending["threshold"], 15000.0, "enhanced.max_pending_order_notional overrides top-level");
    assert!(limits.iter().any(|l| l["measure"] == "cb_drawdown_threshold"));
}

#[test]
fn venue_scoped_portfolio_history_and_out_of_order_order_feedback() {
    use hft_governance_contracts::account_ledger_projection::{
        AccountLedgerProjectionParams, AccountLedgerProjectionV1, AccountModeV1,
        LedgerOpenOrderProjectionV1, LedgerOpenOrderStateV1, LedgerOrderSideV1, LedgerOrderTypeV1,
        LedgerReconciliationProjectionV1, LedgerTimeInForceV1, MondayV2RefsV1,
    };

    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    // Two venues sharing the exact same account_id (`acct-shared`) mapped to two distinct portfolios.
    let system_yaml = r#"
schema_version: "2.0"
engine:
  queue_capacity: 1024
  stale_us: 500000
  top_n: 20
venues:
  - name: "bybit-linear"
    account_id: "acct-shared"
    venue_type: "BYBIT_LINEAR"
    symbol_catalog:
      - "BTCUSDT@BYBIT"
    simulate_execution: true
    execution_mode: "Shadow"
  - name: "binance-spot"
    account_id: "acct-shared"
    venue_type: "BINANCE"
    symbol_catalog:
      - "BTCUSDT@BINANCE"
    simulate_execution: true
    execution_mode: "Shadow"
strategies:
  - name: "strat-bybit"
    strategy_type: Formula
    symbols:
      - "BTCUSDT"
  - name: "strat-binance"
    strategy_type: Formula
    symbols:
      - "BTCUSDT"
risk:
  risk_type: "Enhanced"
  global_position_limit: "5"
  global_notional_limit: "10000"
  max_daily_trades: 200
  max_orders_per_second: 10
  staleness_threshold_us: 250000
  max_daily_loss: "250"
  max_drawdown_pct: 3.5
portfolios:
  - name: "crypto-perp"
    strategies:
      - "strat-bybit"
    max_notional: "50000"
  - name: "spot-arb"
    strategies:
      - "strat-binance"
    max_notional: "50000"
"#;
    let system_yaml_path = root.join("system.yaml");
    fs::write(&system_yaml_path, system_yaml).expect("write system yaml");

    let signing_key = SigningKey::from_bytes(&[0x55; 32]);
    let trusted_keys_path = root.join("trusted_keys.json");
    fs::write(
        &trusted_keys_path,
        serde_json::to_vec_pretty(&json!({
            "k1": hex::encode(signing_key.verifying_key().to_bytes())
        }))
        .unwrap(),
    )
    .expect("write keys");

    let t_1200 = fixed_time();
    let t_1201 = fixed_time() + chrono::Duration::minutes(1);
    let t_1202 = fixed_time() + chrono::Duration::minutes(2);
    let t_1203 = fixed_time() + chrono::Duration::minutes(3);

    // Out-of-order fills for `ord-ooo`: 12:02 appended FIRST (line 1), 12:00 appended SECOND (line 2).
    // Ledger projection at 12:01 still reports `Accepted` (`open`).
    let ev_fill_late = sign_runtime_attribution_event(
        RuntimeAttributionEvent {
            event_id: "fill-late-1202".to_string(),
            deployment_id: "dep-bybit".to_string(),
            asset_revision_id: "rev-1".to_string(),
            mission_id: None,
            mode: AttributionMode::Shadow,
            outcome: AttributionOutcome::Healthy,
            kind: AttributionKind::Fill,
            strategy_id: Some("strat-bybit".to_string()),
            order_id: Some("ord-ooo".to_string()),
            account_id: Some("acct-shared".to_string()),
            venue: Some("BYBIT_LINEAR".to_string()),
            symbol: Some("BTCUSDT".to_string()),
            metrics: BTreeMap::new(),
            reason: None,
            observed_at: t_1202,
        },
        "k1",
        &signing_key,
    )
    .expect("sign late fill");
    let ev_fill_early = sign_runtime_attribution_event(
        RuntimeAttributionEvent {
            event_id: "fill-early-1200".to_string(),
            deployment_id: "dep-bybit".to_string(),
            asset_revision_id: "rev-1".to_string(),
            mission_id: None,
            mode: AttributionMode::Paper,
            outcome: AttributionOutcome::Healthy,
            kind: AttributionKind::Fill,
            strategy_id: Some("strat-bybit".to_string()),
            order_id: Some("ord-ooo".to_string()),
            account_id: Some("acct-shared".to_string()),
            venue: Some("BYBIT_LINEAR".to_string()),
            symbol: Some("BTCUSDT".to_string()),
            metrics: BTreeMap::new(),
            reason: None,
            observed_at: t_1200,
        },
        "k1",
        &signing_key,
    )
    .expect("sign early fill");
    // Cancelled feedback-only order (not present in ledger `open_orders`) must still resolve its
    // `accountRef` to the authoritative non-`src:account:` `trading_account_ref` from the ledger projection.
    let ev_closed_feedback = sign_runtime_attribution_event(
        RuntimeAttributionEvent {
            event_id: "cancel-closed-feedback".to_string(),
            deployment_id: "dep-bybit".to_string(),
            asset_revision_id: "rev-1".to_string(),
            mission_id: None,
            mode: AttributionMode::Shadow,
            outcome: AttributionOutcome::Healthy,
            kind: AttributionKind::Cancel,
            strategy_id: Some("strat-bybit".to_string()),
            order_id: Some("ord-closed-feedback".to_string()),
            account_id: Some("acct-shared".to_string()),
            venue: Some("BYBIT_LINEAR".to_string()),
            symbol: Some("BTCUSDT".to_string()),
            metrics: BTreeMap::new(),
            reason: None,
            observed_at: t_1202,
        },
        "k1",
        &signing_key,
    )
    .expect("sign closed feedback cancel");

    // Feedback snapshots on the same `acct-shared` at 12:03 on two different venues (no strategy_id
    // so resolution must come strictly from venue-scoped PIT ledger history).
    let ev_snap_bybit = sign_runtime_attribution_event(
        RuntimeAttributionEvent {
            event_id: "snap-bybit".to_string(),
            deployment_id: "dep-bybit".to_string(),
            asset_revision_id: "rev-1".to_string(),
            mission_id: None,
            mode: AttributionMode::Shadow,
            outcome: AttributionOutcome::Healthy,
            kind: AttributionKind::PortfolioSnapshot,
            strategy_id: Some("unmapped-shared-strat".to_string()),
            order_id: None,
            account_id: Some("acct-shared".to_string()),
            venue: Some("BYBIT_LINEAR".to_string()),
            symbol: None,
            metrics: BTreeMap::from([("net_pnl_usd".to_string(), 11.0)]),
            reason: None,
            observed_at: t_1203,
        },
        "k1",
        &signing_key,
    )
    .expect("sign bybit snap");
    let ev_snap_binance = sign_runtime_attribution_event(
        RuntimeAttributionEvent {
            event_id: "snap-binance".to_string(),
            deployment_id: "dep-binance".to_string(),
            asset_revision_id: "rev-1".to_string(),
            mission_id: None,
            mode: AttributionMode::Shadow,
            outcome: AttributionOutcome::Healthy,
            kind: AttributionKind::PortfolioSnapshot,
            strategy_id: Some("unmapped-shared-strat".to_string()),
            order_id: None,
            account_id: Some("acct-shared".to_string()),
            venue: Some("BINANCE".to_string()),
            symbol: None,
            metrics: BTreeMap::from([("net_pnl_usd".to_string(), 22.0)]),
            reason: None,
            observed_at: t_1203,
        },
        "k1",
        &signing_key,
    )
    .expect("sign binance snap");
    // Explicit non-`src:portfolio:` mission_id matching a projected `pf:...` portfolioRef must be
    // preserved verbatim without re-prefixing `src:portfolio:`.
    let ev_snap_custom_ref = sign_runtime_attribution_event(
        RuntimeAttributionEvent {
            event_id: "snap-custom-pf".to_string(),
            deployment_id: "dep-binance".to_string(),
            asset_revision_id: "rev-1".to_string(),
            mission_id: Some("pf:custom-spot-desk".to_string()),
            mode: AttributionMode::Shadow,
            outcome: AttributionOutcome::Healthy,
            kind: AttributionKind::PortfolioSnapshot,
            strategy_id: Some("unmapped-shared-strat".to_string()),
            order_id: None,
            account_id: Some("acct-shared".to_string()),
            venue: Some("BYBIT_LINEAR".to_string()),
            symbol: None,
            metrics: BTreeMap::from([("net_pnl_usd".to_string(), 33.0)]),
            reason: None,
            observed_at: t_1203,
        },
        "k1",
        &signing_key,
    )
    .expect("sign custom ref snap");

    let feedback_path = root.join("feedback.jsonl");
    fs::write(
        &feedback_path,
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n",
            serde_json::to_string(&ev_fill_late).unwrap(),
            serde_json::to_string(&ev_fill_early).unwrap(),
            serde_json::to_string(&ev_closed_feedback).unwrap(),
            serde_json::to_string(&ev_snap_bybit).unwrap(),
            serde_json::to_string(&ev_snap_binance).unwrap(),
            serde_json::to_string(&ev_snap_custom_ref).unwrap(),
        ),
    )
    .expect("write feedback");

    let ledger_dir = root.join("ledger");
    fs::create_dir(&ledger_dir).expect("mkdir ledger");
    // Bybit projection at 12:01 -> `crypto-perp` (contains `ord-ooo` still `Accepted`).
    let proj_bybit = AccountLedgerProjectionV1::new(AccountLedgerProjectionParams {
        projected_at: t_1201,
        ledger_sequence: 10,
        strategy_version_id: "src:version:strat-bybit-v1".to_string(),
        account_id: "acct-shared".to_string(),
        venue_id: "bybit-linear".to_string(),
        portfolio_id: "crypto-perp".to_string(),
        account_mode: AccountModeV1::Shadow,
        positions: vec![],
        open_orders: vec![LedgerOpenOrderProjectionV1 {
            order_id: "ord-ooo".to_string(),
            client_order_id: "cid-ooo".to_string(),
            symbol: "BTCUSDT".to_string(),
            side: LedgerOrderSideV1::Buy,
            order_type: LedgerOrderTypeV1::Limit,
            tif: LedgerTimeInForceV1::PostOnly,
            reduce_only: false,
            limit_price: Some("95000".to_string()),
            original_qty: "0.2".to_string(),
            filled_qty: "0".to_string(),
            remaining_qty: "0.2".to_string(),
            state: LedgerOpenOrderStateV1::Accepted,
        }],
        reconciliation: LedgerReconciliationProjectionV1 {
            exchange_reconciled: true,
            mismatch_count: 0,
            last_reconciled_at: t_1201,
        },
        monday_v2_refs: MondayV2RefsV1 {
            execution_venue_ref: "src:venue:bybit-linear".to_string(),
            trading_account_ref: "acct:paper-bybit-tokyo-v2".to_string(),
            strategy_version_ref: "src:version:strat-bybit-v1".to_string(),
            portfolio_ref: "src:portfolio:crypto-perp".to_string(),
            latest_snapshot_ref: Some("src:ledger-snap:bybit:10".to_string()),
            latest_receipt_ref: None,
        },
    })
    .expect("valid bybit projection");
    // Binance projection at 12:02 (strictly later than bybit!) -> `spot-arb` on same `acct-shared`.
    let proj_binance = AccountLedgerProjectionV1::new(AccountLedgerProjectionParams {
        projected_at: t_1202,
        ledger_sequence: 20,
        strategy_version_id: "src:version:strat-binance-v1".to_string(),
        account_id: "acct-shared".to_string(),
        venue_id: "binance-spot".to_string(),
        portfolio_id: "spot-arb".to_string(),
        account_mode: AccountModeV1::Shadow,
        positions: vec![],
        open_orders: vec![],
        reconciliation: LedgerReconciliationProjectionV1 {
            exchange_reconciled: true,
            mismatch_count: 0,
            last_reconciled_at: t_1202,
        },
        monday_v2_refs: MondayV2RefsV1 {
            execution_venue_ref: "src:venue:binance-spot".to_string(),
            trading_account_ref: "src:account:binance-spot:acct-shared".to_string(),
            strategy_version_ref: "src:version:strat-binance-v1".to_string(),
            portfolio_ref: "pf:custom-spot-desk".to_string(),
            latest_snapshot_ref: Some("src:ledger-snap:binance:20".to_string()),
            latest_receipt_ref: None,
        },
    })
    .expect("valid binance projection");
    fs::write(
        ledger_dir.join("bybit_10.json"),
        serde_json::to_vec_pretty(&proj_bybit).unwrap(),
    )
    .expect("write bybit proj");
    fs::write(
        ledger_dir.join("binance_20.json"),
        serde_json::to_vec_pretty(&proj_binance).unwrap(),
    )
    .expect("write binance proj");

    let out_dir = root.join("out");
    let cfg = ExportConfig {
        out_dir: out_dir.clone(),
        system_config: Some(system_yaml_path),
        feedback_log: Some(feedback_path),
        trusted_keys: Some(trusted_keys_path),
        collector_receipts_dir: None,
        host_health_dir: None,
        research_dir: None,
        execution_rollups_dir: None,
        ledger_projections_dir: Some(ledger_dir),
        monday_commit: None,
        scope: "ooo-venue-test".to_string(),
        generated_at: t_1203,
    };

    let summary = export_manifests(&cfg).expect("export succeeds");
    verify_manifest_bundle(&out_dir).expect("bundle verifies");
    assert!(summary.index.domains["Trading"].complete);
    assert!(summary.index.domains["Portfolio"].complete);

    let trading: DomainManifest =
        serde_json::from_str(&fs::read_to_string(out_dir.join("trading.json")).unwrap()).unwrap();
    let order = trading.records["Order"]
        .iter()
        .find(|o| o["orderId"] == "src:order:bybit-linear:acct-shared:ord-ooo")
        .expect("out-of-order unified order present");
    assert_eq!(
        order["orderStatus"], "partially_filled",
        "12:02 fill must not be overwritten by 12:01 Accepted projection even when 12:00 fill appeared later in log"
    );
    assert_eq!(order["knownAt"], t_1202.to_rfc3339());
    assert!(
        order["ledgerRef"].as_str().unwrap().ends_with("#line:1"),
        "latest ledgerRef must stay on the 12:02 fill (line 1)"
    );
    let summary_str = order["summary"].as_str().unwrap();
    assert!(summary_str.contains("fills=2"), "both fills accumulated");
    assert!(summary_str.contains("mode=shadow"), "latest mode from 12:02 preserved over earlier 12:00 event");
    assert!(summary_str.contains("#line:2"), "first_ref points to earliest 12:00 fill (line 2)");
    assert_eq!(order["accountRef"], "acct:paper-bybit-tokyo-v2");

    let closed_feedback_order = trading.records["Order"]
        .iter()
        .find(|o| o["orderId"] == "src:order:bybit-linear:acct-shared:ord-closed-feedback")
        .expect("feedback-only cancelled order present");
    assert_eq!(
        closed_feedback_order["accountRef"], "acct:paper-bybit-tokyo-v2",
        "feedback-only order not in ledger open_orders must still link to authoritative trading_account_ref"
    );

    let portfolio: DomainManifest =
        serde_json::from_str(&fs::read_to_string(out_dir.join("portfolio.json")).unwrap()).unwrap();
    let snaps = &portfolio.records["PortfolioSnapshot"];
    let bybit_snap = snaps
        .iter()
        .find(|s| s["snapshotId"] == "src:psnap:snap-bybit")
        .expect("bybit feedback snap");
    let binance_snap = snaps
        .iter()
        .find(|s| s["snapshotId"] == "src:psnap:snap-binance")
        .expect("binance feedback snap");
    let custom_ref_snap = snaps
        .iter()
        .find(|s| s["snapshotId"] == "src:psnap:snap-custom-pf")
        .expect("custom pf ref feedback snap");
    assert_eq!(
        bybit_snap["portfolioRef"], "src:portfolio:crypto-perp",
        "bybit snapshot resolves to bybit portfolio despite later binance projection on same account_id"
    );
    assert_eq!(
        binance_snap["portfolioRef"], "pf:custom-spot-desk",
        "binance snapshot resolves to binance portfolio"
    );
    assert_eq!(
        custom_ref_snap["portfolioRef"], "pf:custom-spot-desk",
        "explicit mission_id matching projected non-src:portfolio ref is preserved verbatim"
    );
}
