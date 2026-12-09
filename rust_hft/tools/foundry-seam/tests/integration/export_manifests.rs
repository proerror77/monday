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
