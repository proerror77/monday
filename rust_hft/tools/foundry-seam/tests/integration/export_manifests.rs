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
use std::collections::BTreeMap;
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
fn v3_source_catalog_and_cli_roundtrip_all_24_validated_rows() {
    // Synthetic rows validated with Solution's Ontology.objectValidators at 26fbad2.
    let expected = [
        ("Market", "Underlying", "underlyingId"),
        ("Market", "SettlementUnit", "unitId"),
        ("Market", "TransferCorridor", "corridorId"),
        ("Market", "Instrument", "instrumentId"),
        ("Market", "ExecutionVenue", "venueId"),
        ("Market", "Market", "marketId"),
        ("Market", "MarketRegime", "regimeId"),
        ("Opportunity", "Opportunity", "opportunityId"),
        ("Opportunity", "OpportunityLeg", "legId"),
        ("Strategy", "PlaybookProgram", "programId"),
        ("Strategy", "TradingMandate", "mandateId"),
        ("Strategy", "ExecutionReceipt", "receiptId"),
        ("Trading", "Portfolio", "portfolioId"),
        ("Trading", "MarginAccount", "accountId"),
        ("Trading", "Balance", "balanceId"),
        ("Trading", "PositionGroup", "groupId"),
        ("Trading", "Position", "positionId"),
        ("Trading", "ExecutionTelemetry", "telemetryId"),
        ("Risk", "RiskPolicy", "policyId"),
        ("Research", "ValidationSplit", "splitId"),
        ("Research", "EvaluationReport", "reportId"),
        ("Research", "DecisionObservation", "id"),
        ("Operations", "VenueApiSurface", "surfaceId"),
        ("Operations", "VenueApiChangeNotice", "noticeId"),
    ];
    assert_eq!(
        DomainName::ALL.map(DomainName::as_str),
        [
            "Market",
            "Opportunity",
            "Strategy",
            "Trading",
            "Risk",
            "Research",
            "Operations"
        ]
    );
    assert_eq!(MANIFEST_INDEX_SCHEMA_VERSION, "monday-foundry-seam/v3");
    assert_eq!(DOMAIN_SOURCE_SPECS.len(), expected.len());
    let temp = TempDir::new().unwrap();
    let out = temp.path().join("v3");
    let sources = temp.path().join("sources");
    fs::create_dir(&sources).unwrap();
    let fixture = include_str!("v3_sources.json");
    fs::write(sources.join("test.json"), fixture).unwrap();
    let input: serde_json::Value = serde_json::from_str(fixture).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_monday-export-manifests"))
        .arg("--out")
        .arg(&out)
        .arg("--sources-dir")
        .arg(&sources)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let index = verify_manifest_bundle(&out).unwrap();
    assert_eq!(index.domains.len(), 7);
    assert_eq!(
        index
            .domains
            .values()
            .map(|e| e.record_count)
            .sum::<usize>(),
        24
    );
    for ((domain, name, pk), spec) in expected.into_iter().zip(DOMAIN_SOURCE_SPECS) {
        assert_eq!(
            (spec.domain.as_str(), spec.object_type, spec.primary_key),
            (domain, name, pk)
        );
        let manifest: DomainManifest =
            serde_json::from_slice(&fs::read(out.join(spec.domain.filename())).unwrap()).unwrap();
        assert!(manifest.complete, "{domain}: {:?}", manifest.errors);
        let row = &manifest.records[name][0];
        assert_eq!(*row, input["records"][name][0]);
        assert_eq!(row[pk], format!("src:test:{name}"));
        let mut invalid = row.clone();
        invalid.as_object_mut().unwrap().remove(pk);
        assert!(normalize_pipeline_record(spec.domain, name, &invalid).is_err());
    }
}

#[test]
fn v3_contract_rejects_stale_fields_reserved_keys_and_nested_raw_data() {
    let input: serde_json::Value = serde_json::from_str(include_str!("v3_sources.json")).unwrap();
    let mut row = input["records"]["Portfolio"][0].clone();
    for prefix in [
        "gov",
        "claim",
        "v1",
        "auto-review",
        "AUTO-RISK",
        "Auto-Recon",
        "dec",
    ] {
        row["portfolioId"] = json!(format!("{prefix}:forged"));
        let err = normalize_pipeline_record(DomainName::Trading, "Portfolio", &row).unwrap_err();
        assert!(err.to_string().contains("single-writer"));
    }
    row["portfolioId"] = json!("auto-infra:unreserved-in-v3");
    assert!(normalize_pipeline_record(DomainName::Trading, "Portfolio", &row).is_ok());
    row["currency"] = json!("USD");
    assert!(normalize_pipeline_record(DomainName::Trading, "Portfolio", &row).is_err());
    let mut position = input["records"]["Position"][0].clone();
    position["quantity"] = json!(0.25);
    assert!(normalize_pipeline_record(DomainName::Trading, "Position", &position).is_err());
    let mut telemetry = input["records"]["ExecutionTelemetry"][0].clone();
    for key in [
        "marketTicks",
        "raw_ticks",
        "holdoutRows",
        "sealedHoldoutData",
        "orderBookSnapshots",
        "featureMatrix",
        "ohlcv",
        "klines",
        "rawPayload",
        "quotes",
        "trades",
    ] {
        telemetry["performance"] = json!({"tradeCount":0, "nested":[{(key):[1,2]}]});
        let err = normalize_pipeline_record(DomainName::Trading, "ExecutionTelemetry", &telemetry)
            .unwrap_err();
        assert!(err.to_string().contains("forbidden raw"));
    }
    let mut program = input["records"]["PlaybookProgram"][0].clone();
    program["strategyConfigJson"] = json!("[{\"holdoutRows\":[1]}]");
    let err =
        normalize_pipeline_record(DomainName::Strategy, "PlaybookProgram", &program).unwrap_err();
    assert!(err.to_string().contains("forbidden raw"));
    program["strategyConfigJson"] = json!(r#"{"params":[{"apiKey":"secret-value"}]}"#);
    let err =
        normalize_pipeline_record(DomainName::Strategy, "PlaybookProgram", &program).unwrap_err();
    assert!(err.to_string().contains("credential field"));
    assert!(normalize_pipeline_record(DomainName::Market, "Position", &position).is_err());
    assert!(normalize_pipeline_record(DomainName::Trading, "Order", &row).is_err());
}

#[test]
fn nested_json_citations_reject_raw_data_and_secrets_at_every_depth() {
    let input: serde_json::Value = serde_json::from_str(include_str!("v3_sources.json")).unwrap();
    let mut row = input["records"]["Opportunity"][0].clone();
    for (citations, expected) in [
        (json!([{"ticks":[1]}]), "forbidden raw"),
        (
            json!([{"context":{"extraJson":json!([{"rawBars":[1]}]).to_string()}}]),
            "forbidden raw",
        ),
        (
            json!([{"extraJson":json!({"apiKey":"sensitive-test-value"}).to_string()}]),
            "credential field",
        ),
    ] {
        row["forecastAssessment"] = json!({"sourceCitationsJson":citations.to_string()});
        let error =
            normalize_pipeline_record(DomainName::Opportunity, "Opportunity", &row).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
    row["forecastAssessment"]["sourceCitationsJson"] = json!("not JSON");
    assert!(normalize_pipeline_record(DomainName::Opportunity, "Opportunity", &row).is_err());
}

#[test]
fn collector_orderbooks_are_forbidden_in_objects_and_encoded_citations() {
    // Wire shapes from collector/src/nba_cross_market/mod.rs.
    let poly = json!({
        "asset_id": "tok-1",
        "bids": [{"price":"0.01","size":"500"}, {"price":"0.62","size":"300"}],
        "asks": [{"price":"0.99","size":"500"}, {"price":"0.63","size":"250"}]
    });
    let kalshi = json!({"orderbook_fp":{
        "yes_dollars":[["0.1000","50.0"],["0.6300","200.0"]],
        "no_dollars":[["0.0500","50.0"],["0.3600","180.0"]]
    }});
    let fixture: serde_json::Value = serde_json::from_str(include_str!("v3_sources.json")).unwrap();
    let mut row = fixture["records"]["Opportunity"][0].clone();
    for book in [
        poly,
        kalshi,
        json!({"bids":[]}),
        json!({"asks":[]}),
        json!({"rawQuote":{}}),
        json!({"raw_tick":{}}),
        json!({"rawOrderBook":{}}),
    ] {
        for assessment in [
            json!({"sourceCitationsJson":book.to_string()}),
            json!({"sourceCitationsJson":json!([{"dataJson":book.to_string()}]).to_string()}),
            json!({"nested":[book]}),
        ] {
            row["forecastAssessment"] = assessment;
            let error = normalize_pipeline_record(DomainName::Opportunity, "Opportunity", &row)
                .unwrap_err();
            assert!(error.to_string().contains("forbidden raw"), "{error}");
        }
    }
}

#[test]
fn performance_metrics_are_closed_and_use_safe_counts_for_both_sources() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!("v3_sources.json")).unwrap();
    let max = 9_007_199_254_740_991_u64;
    for (domain, name, field) in [
        (DomainName::Research, "EvaluationReport", "metrics"),
        (DomainName::Trading, "ExecutionTelemetry", "performance"),
    ] {
        let mut row = fixture["records"][name][0].clone();
        for metrics in [
            json!({"tradeCount":1, "winRate":1.1}),
            json!({"tradeCount":1, "winRate":-0.1}),
            json!({"tradeCount":1, "unreported":true}),
            json!({"tradeCount":max + 1}),
            json!({"tradeCount":0, "effectiveTrialCount":max + 1}),
            json!({"tradeCount":0, "effectiveTrialCount":0}),
            json!({"winRate":0.5}),
        ] {
            row[field] = metrics;
            assert!(
                normalize_pipeline_record(domain, name, &row).is_err(),
                "{name} {}",
                row[field]
            );
        }
        for valid in [
            json!({"tradeCount":0, "winRate":0}),
            json!({"tradeCount":max, "effectiveTrialCount":max, "winRate":1}),
        ] {
            row[field] = valid;
            normalize_pipeline_record(domain, name, &row).unwrap();
        }
    }
}

#[test]
fn v3_source_values_match_solution_constraints() {
    let input: serde_json::Value = serde_json::from_str(include_str!("v3_sources.json")).unwrap();
    for (domain, name, field, invalid) in [
        (DomainName::Market, "Market", "status", json!("active")),
        (
            DomainName::Research,
            "ValidationSplit",
            "rule",
            json!({"kind":"holdout_claim"}),
        ),
        (
            DomainName::Strategy,
            "TradingMandate",
            "configDigest",
            json!("a".repeat(63)),
        ),
        (
            DomainName::Strategy,
            "TradingMandate",
            "configDigest",
            json!("G".repeat(64)),
        ),
        (
            DomainName::Opportunity,
            "Opportunity",
            "executable",
            json!(true),
        ),
        (
            DomainName::Trading,
            "MarginAccount",
            "marginMode",
            json!("unverified"),
        ),
    ] {
        let mut row = input["records"][name][0].clone();
        row[field] = invalid;
        assert!(
            normalize_pipeline_record(domain, name, &row).is_err(),
            "{name}.{field}"
        );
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
        venue: Some("BINANCE".to_string()),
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

    // 3. V3 research metadata with synthetic secrets and an empty classification array.
    let research_dir = root.join("research");
    fs::create_dir(&research_dir).expect("mkdir research");
    fs::write(
        research_dir.join("run-summary.json"),
        serde_json::to_vec(&json!({
            "records": {
                "ValidationSplit": [{
                    "splitId": "src:split:run-001",
                    "title": "Research split 10.20.30.40",
                    "role": "validation",
                    "frozen": true,
                    "rangeFrom": "2026-12-01T00:00:00Z",
                    "rangeTo": "2026-12-02T00:00:00Z",
                    "rule": "Bearer synthetic-secret-000",
                    "apiKey": "must-be-removed",
                    "markings": []
                }]
            }
        }))
        .expect("json"),
    )
    .expect("write research");

    let ledger_dir = root.join("ledger");
    fs::create_dir(&ledger_dir).unwrap();
    let mut snapshot = ledger_snapshot("BINANCE", 7);
    snapshot.account_id = "acct_paper_01".into();
    snapshot.monday_v2_refs.execution_venue_ref = "src:venue:binance_usdm".into();
    snapshot.monday_v2_refs.portfolio_ref = "src:portfolio:paper_main".into();
    snapshot.positions[0].symbol = "BTCUSDT".into();
    snapshot.positions[0].venue_symbol = "BTCUSDT".into();
    fs::write(
        ledger_dir.join("snapshot.json"),
        serde_json::to_vec(&snapshot.finalize().unwrap()).unwrap(),
    )
    .unwrap();

    let out_dir = root.join("bundle-out");
    let cfg = ExportConfig {
        out_dir: out_dir.clone(),
        system_config: Some(system_yaml_path),
        feedback_log: Some(feedback_path),
        trusted_keys: Some(trusted_keys_path),
        sources_dir: None,
        research_dir: Some(research_dir),
        execution_rollups_dir: None,
        ledger_projections_dir: Some(ledger_dir),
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
        assert!(
            entry.complete,
            "domain {} should be complete",
            domain.as_str()
        );
        let actual_sha = sha256_file(&out_dir.join(&entry.file)).expect("sha256_file");
        assert_eq!(entry.sha256, actual_sha);
    }

    let trading: DomainManifest =
        serde_json::from_slice(&fs::read(out_dir.join("trading.json")).unwrap()).unwrap();
    let telemetry = &trading.records["ExecutionTelemetry"];
    assert_eq!(telemetry.len(), 2);
    let fill = telemetry
        .iter()
        .find(|row| row["evidenceDigest"] == signed_fill.content_hash)
        .unwrap();
    assert_eq!(fill["marketRef"], "src:market:mkt:binance_usdm:BTCUSDT");
    assert_eq!(fill["performance"]["tradeCount"], 1);
    assert_eq!(trading.records["Portfolio"][0]["baseAsset"], "USD");
    let market: DomainManifest =
        serde_json::from_slice(&fs::read(out_dir.join("market.json")).unwrap()).unwrap();
    let m = &market.records["Market"][0];
    assert_eq!(m["marketId"], fill["marketRef"]);
    assert_eq!(m["marketId"], trading.records["Position"][0]["marketRef"]);
    assert!(!trading.records.contains_key("MarginAccount"));
    assert_eq!(
        m["venueRef"],
        market.records["ExecutionVenue"][0]["venueId"]
    );
    assert_eq!(
        m["instrumentRef"],
        market.records["Instrument"][0]["instrumentId"]
    );
    assert_eq!(m["venueSymbol"], "BTCUSDT");
    let research = fs::read_to_string(out_dir.join("research.json")).unwrap();
    assert_no_secrets_str(&research, "research.json").unwrap();
    assert!(!research.contains("10.20.30.40"));
    assert!(!research.contains("synthetic-secret"));
    assert!(!research.contains("must-be-removed"));
    assert!(research.contains("[REDACTED]"));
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
                "EvaluationReport": [{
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
        sources_dir: None,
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
        DomainName::Market,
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
            entry.record_count,
            0,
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
        "PlaybookProgram",
        &json!({
            "programId": "gov:strat-1",
            "title": "Forged governance strategy",
            "owner": "alice"
        }),
    )
    .expect_err("must reject gov: prefix");
    assert!(err.to_string().contains("single-writer"));

    // Reject forged ValidationSplit holdout claim.
    let err = normalize_pipeline_record(
        DomainName::Research,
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
        sources_dir: None,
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
fn feedback_preserves_fills_and_latest_positions_keep_exact_decimals() {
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
    fs::write(
        &trusted_keys_path,
        json!({ "k1": verifying_hex }).to_string(),
    )
    .expect("write keys");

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
        venue_id: "BYBIT_LINEAR".to_string(),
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
        venue_id: "BYBIT_LINEAR".to_string(),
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
        sources_dir: None,
        research_dir: None,
        execution_rollups_dir: None,
        ledger_projections_dir: Some(ledger_dir),
        monday_commit: None,
        scope: "phase0-test".to_string(),
        generated_at: fixed_time(),
    };

    let summary = export_manifests(&cfg).expect("export succeeds");
    verify_manifest_bundle(&out_dir).expect("bundle verifies");
    assert!(summary.index.domains["Trading"].complete);
    let trading: DomainManifest =
        serde_json::from_str(&fs::read_to_string(out_dir.join("trading.json")).unwrap()).unwrap();
    assert_eq!(trading.records["Portfolio"][0]["baseAsset"], "USDT");
    let positions = &trading.records["Position"];
    assert_eq!(positions.len(), 1);
    let position = &positions[0];
    assert_eq!(position["quantity"], "0.25");
    assert_eq!(position["vwapPrice"], "95000.5");
    assert_eq!(position["marketRef"], "src:market:mkt:bybit-linear:BTCUSDT");
    assert_eq!(position["reconciliationStatus"], "reconciled");
    assert_eq!(
        position["unrealizedPnl"],
        json!({"assetId":"USD","amount":"-15.5"})
    );
    assert_eq!(
        position["nativeSource"],
        "account-ledger:acct-bybit-1:seq:42"
    );
    assert_eq!(
        position["accountRef"],
        "src:account:bybit-linear:acct-bybit-1"
    );
    assert!(!trading.records.contains_key("MarginAccount"));
    let market: DomainManifest =
        serde_json::from_slice(&fs::read(out_dir.join("market.json")).unwrap()).unwrap();
    let market_id = &market.records["Market"][0]["marketId"];
    assert_eq!(&position["marketRef"], market_id);
    let rows = &trading.records["ExecutionTelemetry"];
    assert_eq!(rows.len(), 8);
    for fill in rows.iter().filter(|r| r["performance"]["tradeCount"] == 1) {
        assert_eq!(&fill["marketRef"], market_id);
    }
    assert_eq!(
        rows.iter()
            .filter(|r| r["performance"]["tradeCount"] == 1)
            .count(),
        4
    );
    for (event, portfolio) in [
        (&ev_snap_old, "src:portfolio:old-portfolio"),
        (&ev_snap, "src:portfolio:crypto-perp"),
    ] {
        let row = rows
            .iter()
            .find(|r| r["evidenceDigest"] == event.content_hash)
            .unwrap();
        assert_eq!(row["portfolioRef"], portfolio);
    }
    let risk: DomainManifest =
        serde_json::from_str(&fs::read_to_string(out_dir.join("risk.json")).unwrap()).unwrap();
    assert_eq!(risk.records["RiskPolicy"][0]["allowLiveExecution"], false);
    assert!(risk.records["RiskPolicy"][0]
        .get("maxOrderNotionalUsd")
        .is_none());
}

#[test]
fn venue_scoped_portfolio_history_and_out_of_order_feedback() {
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
        sources_dir: None,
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
    let trading: DomainManifest =
        serde_json::from_str(&fs::read_to_string(out_dir.join("trading.json")).unwrap()).unwrap();
    assert!(!trading.records.contains_key("MarginAccount"));
    let rows = &trading.records["ExecutionTelemetry"];
    assert_eq!(rows.len(), 6);
    let row_for = |digest: &str| rows.iter().find(|r| r["evidenceDigest"] == digest).unwrap();
    assert_eq!(
        row_for(&ev_fill_late.content_hash)["knownAt"],
        t_1202.to_rfc3339()
    );
    assert_eq!(
        row_for(&ev_fill_early.content_hash)["knownAt"],
        t_1200.to_rfc3339()
    );
    assert_eq!(row_for(&ev_fill_late.content_hash)["environment"], "shadow");
    assert_eq!(
        row_for(&ev_snap_bybit.content_hash)["portfolioRef"],
        "src:portfolio:crypto-perp"
    );
    assert_eq!(
        row_for(&ev_snap_binance.content_hash)["portfolioRef"],
        "pf:custom-spot-desk"
    );
    assert_eq!(
        row_for(&ev_snap_custom_ref.content_hash)["portfolioRef"],
        "pf:custom-spot-desk"
    );
}

fn ledger_snapshot(
    venue: &str,
    sequence: u64,
) -> hft_governance_contracts::account_ledger_projection::AccountLedgerProjectionV1 {
    use hft_governance_contracts::account_ledger_projection::{
        AccountLedgerProjectionParams, AccountLedgerProjectionV1, AccountModeV1,
        LedgerPositionProjectionV1, LedgerReconciliationProjectionV1, MondayV2RefsV1,
    };
    AccountLedgerProjectionV1::new(AccountLedgerProjectionParams {
        projected_at: fixed_time(),
        ledger_sequence: sequence,
        strategy_version_id: "src:version:one".into(),
        account_id: "same-account".into(),
        venue_id: venue.into(),
        portfolio_id: venue.into(),
        account_mode: AccountModeV1::Shadow,
        positions: vec![LedgerPositionProjectionV1 {
            symbol: "XYZ".into(),
            venue_symbol: "XYZ".into(),
            exact_decimal_qty: "1".into(),
            vwap_price: "10".into(),
            realized_pnl_usd: "0".into(),
            unrealized_pnl_usd: "0".into(),
            updated_at: fixed_time(),
        }],
        open_orders: vec![],
        reconciliation: LedgerReconciliationProjectionV1 {
            exchange_reconciled: true,
            mismatch_count: 0,
            last_reconciled_at: fixed_time(),
        },
        monday_v2_refs: MondayV2RefsV1 {
            execution_venue_ref: format!("src:venue:{venue}"),
            trading_account_ref: format!("src:account:{venue}:shared"),
            strategy_version_ref: "src:version:one".into(),
            portfolio_ref: format!("src:portfolio:{venue}"),
            latest_snapshot_ref: None,
            latest_receipt_ref: None,
        },
    })
    .unwrap()
}

fn margin_account(mode: &str) -> serde_json::Value {
    json!({
        "accountId":"src:account:desk:spot:shared", "title":"Desk account",
        "portfolioRef":"src:portfolio:desk:spot", "venueRef":"src:venue:desk:spot",
        "accountMode":"SHADOW", "marginMode":mode, "status":"restricted",
        "reconciliationStatus":"pending", "mismatchCount":3,
        "asOf":"2026-12-01T00:00:00Z", "nativeSource":"verified-desk",
    })
}

fn export_snapshots(
    snapshots: &[hft_governance_contracts::account_ledger_projection::AccountLedgerProjectionV1],
    account: Option<serde_json::Value>,
    system: Option<&str>,
) -> DomainManifest {
    let temp = TempDir::new().unwrap();
    let ledger = temp.path().join("ledger");
    fs::create_dir(&ledger).unwrap();
    for (index, snapshot) in snapshots.iter().enumerate() {
        fs::write(
            ledger.join(format!("{index}.json")),
            serde_json::to_vec(snapshot).unwrap(),
        )
        .unwrap();
    }
    let sources_dir = account.map(|row| {
        let dir = temp.path().join("sources");
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("account.json"),
            json!({"records":{"MarginAccount":[row]}}).to_string(),
        )
        .unwrap();
        dir
    });
    let system_config = system.map(|yaml| {
        let path = temp.path().join("system.yaml");
        fs::write(&path, yaml).unwrap();
        path
    });
    let cfg = ExportConfig {
        out_dir: temp.path().join("out"),
        ledger_projections_dir: Some(ledger),
        system_config,
        feedback_log: None,
        trusted_keys: None,
        sources_dir,
        research_dir: None,
        execution_rollups_dir: None,
        monday_commit: None,
        scope: "test".into(),
        generated_at: fixed_time(),
    };
    export_manifests(&cfg).unwrap();
    verify_manifest_bundle(&cfg.out_dir).unwrap();
    serde_json::from_slice(&fs::read(cfg.out_dir.join("trading.json")).unwrap()).unwrap()
}

#[test]
fn ledger_identity_keeps_raw_venue_ids_distinct() {
    let domain = export_snapshots(
        &[
            ledger_snapshot("desk:spot", 7),
            ledger_snapshot("desk-spot", 8),
        ],
        None,
        None,
    );
    assert!(domain.complete, "{:?}", domain.errors);
    assert!(!domain.records.contains_key("MarginAccount"));
    let positions = &domain.records["Position"];
    assert_eq!(positions.len(), 2);
    for venue in ["desk:spot", "desk-spot"] {
        assert!(positions.iter().any(|pos| pos["accountRef"]
            == format!("src:account:{venue}:shared")
            && pos["marketRef"] == format!("src:market:mkt:{venue}:XYZ")));
    }
}

#[test]
fn same_sequence_prefers_latest_observation_but_rejects_changed_state() {
    let original = ledger_snapshot("desk:spot", 7);
    let mut newer = original.clone();
    newer.projected_at += chrono::Duration::seconds(20);
    let newer = newer.finalize().unwrap();
    assert_ne!(original.payload_digest, newer.payload_digest);
    for snapshots in [
        [original.clone(), newer.clone()],
        [newer.clone(), original.clone()],
    ] {
        let domain = export_snapshots(&snapshots, Some(margin_account("spot_cash")), None);
        assert!(domain.complete, "{:?}", domain.errors);
        assert_eq!(
            domain.records["MarginAccount"][0]["asOf"],
            json!(newer.projected_at)
        );
        assert_eq!(domain.records["Position"].len(), 1);
    }
    let mut conflicting = newer;
    conflicting.positions[0].exact_decimal_qty = "2".into();
    let conflicting = conflicting.finalize().unwrap();
    let domain = export_snapshots(&[original.clone(), conflicting.clone()], None, None);
    assert!(!domain.complete && domain.records.is_empty());
    assert!(domain.errors[0].contains("conflicting ledger sequence"));
    // A later sequence must not hide a conflict in the PIT history.
    let domain = export_snapshots(
        &[original, ledger_snapshot("desk:spot", 8), conflicting],
        None,
        None,
    );
    assert!(!domain.complete && domain.records.is_empty());
}

#[test]
fn configured_alias_requires_a_unique_venue_for_this_account() {
    let config = sample_system_yaml().replacen(
        "strategies:\n",
        r#"  - name: "binance_spot"
    account_id: "other"
    venue_type: "BINANCE"
    symbol_catalog:
      - "BTCUSDT@BINANCE"
    simulate_execution: true
    execution_mode: "Paper"
strategies:
"#,
        1,
    );
    let mut snapshot = ledger_snapshot("BINANCE", 1);
    snapshot.positions[0].symbol = "BTCUSDT".into();
    snapshot.positions[0].venue_symbol = "BTCUSDT".into();
    let ambiguous = export_snapshots(&[snapshot.clone().finalize().unwrap()], None, Some(&config));
    assert!(
        !ambiguous.complete && ambiguous.records.is_empty(),
        "{ambiguous:?}"
    );
    assert!(
        ambiguous.errors[0].contains("ambiguous"),
        "{:?}",
        ambiguous.errors
    );
    snapshot.account_id = "acct_paper_01".into();
    let scoped = export_snapshots(&[snapshot.finalize().unwrap()], None, Some(&config));
    assert!(scoped.complete, "{:?}", scoped.errors);
    assert_eq!(
        scoped.records["Position"][0]["marketRef"],
        "src:market:mkt:binance_usdm:BTCUSDT"
    );
}

#[test]
fn ledger_reconciles_only_matching_verified_margin_accounts() {
    let mut latest = ledger_snapshot("desk:spot", 8);
    latest.reconciliation.exchange_reconciled = false;
    latest.reconciliation.mismatch_count = 2;
    latest.projected_at += chrono::Duration::seconds(20);
    let latest = latest.finalize().unwrap();
    let snapshots = [latest.clone(), ledger_snapshot("desk:spot", 7)];
    for mode in ["spot_cash", "isolated_margin"] {
        let mut expected = margin_account(mode);
        let domain = export_snapshots(&snapshots, Some(expected.clone()), None);
        assert!(domain.complete, "{:?}", domain.errors);
        expected["asOf"] = json!(latest.projected_at);
        expected["mismatchCount"] = json!(2);
        expected["reconciliationStatus"] = json!("mismatch");
        expected["nativeSource"] = json!("account-ledger:same-account:seq:8");
        assert_eq!(domain.records["MarginAccount"], [expected]);
        assert_eq!(domain.records["Position"].len(), 1);
    }
    let mut unrelated = margin_account("spot_cash");
    unrelated["accountId"] = json!("src:account:another");
    let domain = export_snapshots(&snapshots, Some(unrelated.clone()), None);
    assert!(domain.complete, "{:?}", domain.errors);
    assert_eq!(domain.records["MarginAccount"], [unrelated]);
    assert_eq!(domain.records["Position"].len(), 1);
}

#[test]
fn ledger_rejects_margin_account_identity_conflicts() {
    for (field, value) in [
        ("portfolioRef", "other"),
        ("venueRef", "other"),
        ("accountMode", "LIVE"),
    ] {
        let mut account = margin_account("isolated_margin");
        account[field] = json!(value);
        let domain = export_snapshots(&[ledger_snapshot("desk:spot", 7)], Some(account), None);
        assert!(!domain.complete && domain.records.is_empty());
        assert!(domain.errors[0].contains(field), "{:?}", domain.errors);
    }
}

#[test]
fn ledger_rejects_stale_or_conflicting_account_observations() {
    let snapshot = ledger_snapshot("desk:spot", 7);
    for (as_of, status, count, reason) in [
        ("2026-12-07T12:05:00Z", "mismatch", 2, "stale ledger"),
        ("2026-12-07T20:00:00+08:00", "pending", 0, "same asOf"),
        ("2026-12-07T12:00:00Z", "reconciled", 1, "same asOf"),
        (
            "invalid-time",
            "reconciled",
            0,
            "invalid MarginAccount.asOf",
        ),
    ] {
        let mut source = margin_account("spot_cash");
        source["asOf"] = json!(as_of);
        source["reconciliationStatus"] = json!(status);
        source["mismatchCount"] = json!(count);
        let trading = export_snapshots(std::slice::from_ref(&snapshot), Some(source), None);
        assert!(
            !trading.complete && trading.records.is_empty(),
            "{as_of} {status} {count}"
        );
        assert!(trading.errors[0].contains(reason), "{:?}", trading.errors);
    }

    let mut matching = margin_account("spot_cash");
    matching["asOf"] = json!("2026-12-07T20:00:00+08:00");
    matching["reconciliationStatus"] = json!("reconciled");
    matching["mismatchCount"] = json!(0);
    for omit_count in [false, true] {
        if omit_count {
            matching.as_object_mut().unwrap().remove("mismatchCount");
        }
        let trading = export_snapshots(
            std::slice::from_ref(&snapshot),
            Some(matching.clone()),
            None,
        );
        assert!(trading.complete, "{:?}", trading.errors);
        let account = &trading.records["MarginAccount"][0];
        assert_eq!(account["asOf"], json!(fixed_time()));
        assert_eq!(account["mismatchCount"], 0);
    }
}

#[test]
fn a_trading_account_ref_has_one_raw_ledger_owner() {
    let mut first = ledger_snapshot("desk:spot", 7);
    first.venue_id = "BINANCE".into();
    let first = first.finalize().unwrap();
    for (venue, account) in [
        ("binance_usdm", "same-account"),
        ("BINANCE", "other-account"),
    ] {
        let mut second = first.clone();
        second.venue_id = venue.into();
        second.account_id = account.into();
        second.ledger_sequence += 1;
        let second = second.finalize().unwrap();
        for (snapshots, source) in [
            ([first.clone(), second.clone()], None),
            ([second, first.clone()], Some(margin_account("spot_cash"))),
        ] {
            let trading = export_snapshots(&snapshots, source, Some(sample_system_yaml()));
            assert!(
                !trading.complete && trading.records.is_empty(),
                "{venue} {account}"
            );
            assert!(
                trading.errors[0].contains("multiple ledger owners"),
                "{:?}",
                trading.errors
            );
        }
    }
}

#[test]
fn reconciliation_counts_must_fit_javascript_safe_integers() {
    let max = 9_007_199_254_740_991_u64;
    let mut snapshot = ledger_snapshot("desk:spot", 7);
    snapshot.reconciliation.exchange_reconciled = false;
    snapshot.reconciliation.mismatch_count = max;
    let snapshot = snapshot.finalize().unwrap();
    let source = margin_account("isolated_margin");
    let trading = export_snapshots(std::slice::from_ref(&snapshot), Some(source.clone()), None);
    assert!(trading.complete, "{:?}", trading.errors);
    assert_eq!(trading.records["MarginAccount"][0]["mismatchCount"], max);

    let mut too_many = snapshot.clone();
    too_many.reconciliation.mismatch_count += 1;
    let too_many = too_many.finalize().unwrap();
    let mut invalid_source = source.clone();
    invalid_source["mismatchCount"] = json!(max + 1);
    // Source-only exports must enforce the same bound even without a ledger to reconcile.
    assert!(
        normalize_pipeline_record(DomainName::Trading, "MarginAccount", &invalid_source).is_err()
    );
    for (ledger, source) in [
        (too_many.clone(), Some(source)),
        (too_many, None),
        (snapshot, Some(invalid_source)),
    ] {
        let trading = export_snapshots(&[ledger], source, None);
        assert!(!trading.complete && trading.records.is_empty());
        assert!(
            trading.errors[0].contains("mismatchCount"),
            "{:?}",
            trading.errors
        );
    }
}

#[test]
fn omitted_mismatch_count_is_valid_but_explicit_invalid_counts_are_not() {
    let mut source = margin_account("spot_cash");
    source.as_object_mut().unwrap().remove("mismatchCount");
    let normalize = |row: &serde_json::Value| {
        normalize_pipeline_record(DomainName::Trading, "MarginAccount", row)
    };
    assert!(normalize(&source).unwrap().get("mismatchCount").is_none());
    for count in [
        json!(null),
        json!(""),
        json!([]),
        json!(-1),
        json!(0.5),
        json!("1"),
        json!(9_007_199_254_740_992_u64),
    ] {
        source["mismatchCount"] = count;
        let error = normalize(&source).unwrap_err();
        assert!(error.to_string().contains("mismatchCount"), "{error}");
    }
}
