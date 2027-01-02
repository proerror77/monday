use chrono::{DateTime, Utc};
use hft_foundry_seam::bundle_sign::{
    generate_keypair, seal_runtime_bundle, sign_deployment_envelope_file,
    verify_bundle_attestation, verify_deployment_envelope_file, PolicyFileDocument,
    RuntimeBundleAttestation, VerifyEnvelopeRequest,
};
use hft_foundry_seam::exporter::load_trusted_verifying_keys;
use hft_governance_contracts::runtime_bundle::{
    RuntimeArtifact, RuntimeBundle, RuntimeGbdtWickStrategy, RuntimeSymbolPrecision,
    RuntimeXsPolicyStrategy,
};
use hft_governance_contracts::{
    deployment_scope_hash, verify_envelope, AllowedIntentType, ApprovalClass, DeploymentEnvelope,
    RuntimeApprovalEvidence, RuntimeEnvelopePolicy, SignedDeploymentEnvelope,
};
use hft_model_runtime::xs_policy::{
    FrozenXsAllocatorPolicyV1, XsCostAwareOptimizerConfigV1, XsReturnCalibratorV1,
    XS_ALLOCATOR_POLICY_SCHEMA_V1,
};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tempfile::TempDir;

fn ts(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .expect("valid rfc3339")
        .with_timezone(&Utc)
}

#[test]
fn bundle_and_envelope_signing_roundtrip_matches_hft_live_verification_byte_for_byte() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();

    // 1. Keygen (0600 private key + trusted-keys.json)
    let priv_key_path = root.join("deploy-signer.hex");
    let pub_keys_path = root.join("trusted-keys.json");
    let keygen = generate_keypair("deploy-key-1", &priv_key_path, Some(&pub_keys_path))
        .expect("keygen succeeds");
    assert_eq!(keygen.key_id, "deploy-key-1");
    assert_eq!(keygen.verifying_key_hex.len(), 64);
    let priv_mode = fs::metadata(&priv_key_path)
        .expect("meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(priv_mode, 0o600);

    // 2. Finalize monday.runtime_bundle.v1 + detached Ed25519 attestation
    let raw_bundle_path = root.join("raw-bundle.json");
    let sealed_bundle_path = root.join("bundle.json");
    let attestation_path = root.join("bundle.sig.json");
    fs::write(
        &raw_bundle_path,
        serde_json::to_vec_pretty(&json!({
            "schema_version": "monday.runtime_bundle.v1",
            "source_bundle_hash": "a".repeat(64),
            "bundle_id": "bundle:cand-42",
            "candidate_id": "cand-42",
            "candidate_content_hash": "b".repeat(64),
            "dataset_manifest_id": "ds-binance-usdm-202612",
            "evaluator_version": "sealed-holdout-v5",
            "evaluation_protocol_hash": "c".repeat(64),
            "evaluator_config_hash": "d".repeat(64),
            "evaluation_metrics_hash": "e".repeat(64),
            "sealed_evaluation_hash": "f".repeat(64),
            "artifact": {
                "Formula": {
                    "ast": { "Terminal": { "Field": "book_imbalance" } }
                }
            },
            "bundle_hash": "",
            "created_at": "2026-12-07T00:00:00Z"
        }))
        .expect("json"),
    )
    .expect("write raw bundle");

    let sealed_out = seal_runtime_bundle(
        &raw_bundle_path,
        &sealed_bundle_path,
        Some(&priv_key_path),
        Some("deploy-key-1"),
        Some(&attestation_path),
    )
    .expect("seal bundle");

    let bundle: RuntimeBundle =
        serde_json::from_slice(&fs::read(&sealed_bundle_path).expect("read bundle"))
            .expect("hft-governance-contracts parses sealed bundle");
    bundle
        .validate()
        .expect("sealed bundle passes hft-governance-contracts validate()");
    assert_eq!(bundle.bundle_hash, sealed_out.bundle_hash);

    let attestation: RuntimeBundleAttestation =
        serde_json::from_slice(&fs::read(&attestation_path).expect("read attestation"))
            .expect("parse attestation");
    let trusted_keys = load_trusted_verifying_keys(&pub_keys_path).expect("load keys");
    verify_bundle_attestation(&bundle, &attestation, &trusted_keys)
        .expect("detached attestation verifies");

    // 3. Sign DeploymentEnvelope bound to sealed RuntimeBundle
    let runtime_config_hash = "1".repeat(64);
    let risk_policy_hash = "2".repeat(64);
    let envelope = DeploymentEnvelope {
        deployment_id: "dep-paper-42".to_string(),
        asset_revision_id: "cand-42".to_string(),
        promotion_id: "promo-42".to_string(),
        promotion_manifest_hash: "3".repeat(64),
        bundle_id: bundle.bundle_id.clone(),
        bundle_hash: bundle.bundle_hash.clone(),
        runtime_config_hash: runtime_config_hash.clone(),
        risk_policy_hash: risk_policy_hash.clone(),
        account_id: "acct_paper_01".to_string(),
        venue: "binance".to_string(),
        instruments: vec!["BTCUSDT".to_string()],
        allowed_intent_types: vec![AllowedIntentType::LoadFactor, AllowedIntentType::StartPaper],
        max_notional: 1000.0,
        max_symbol_exposure: 1000.0,
        max_order_size: 0.05,
        max_slippage_bps: 10.0,
        valid_from: ts("2026-12-07T00:00:00Z"),
        expires_at: ts("2026-12-08T00:00:00Z"),
        nonce: "nonce-20261207-001".to_string(),
        approval_class: ApprovalClass::Paper,
        approval_signatures: vec!["appr-paper-001".to_string()],
        payload_hash: String::new(),
    };
    let scope_hash = deployment_scope_hash(&envelope).expect("scope hash");

    let unsigned_env_path = root.join("envelope.unsigned.json");
    let signed_env_path = root.join("envelope.json");
    fs::write(
        &unsigned_env_path,
        serde_json::to_vec_pretty(&envelope).expect("json"),
    )
    .expect("write unsigned envelope");

    let sign_out = sign_deployment_envelope_file(
        &unsigned_env_path,
        &priv_key_path,
        "deploy-key-1",
        &signed_env_path,
        Some(&sealed_bundle_path),
    )
    .expect("sign envelope");
    assert_eq!(sign_out.scope_hash, scope_hash);

    // 4. Cross-verify directly with hft_governance_contracts::verify_envelope (hft-live's exact verifier!)
    let approval = RuntimeApprovalEvidence {
        approval_id: "appr-paper-001".to_string(),
        approval_class: ApprovalClass::Paper,
        subject_id: "promo-42".to_string(),
        scope_hash: scope_hash.clone(),
        signer_id: "risk-officer-1".to_string(),
        valid_from: ts("2026-12-07T00:00:00Z"),
        expires_at: ts("2026-12-08T00:00:00Z"),
        revoked_at: None,
    };
    let policy = RuntimeEnvelopePolicy {
        account_id: "acct_paper_01".to_string(),
        venue: "binance".to_string(),
        allowed_instruments: vec!["BTCUSDT".to_string()],
        allowed_intent_types: vec![AllowedIntentType::LoadFactor, AllowedIntentType::StartPaper],
        runtime_config_hash: runtime_config_hash.clone(),
        risk_policy_hash: risk_policy_hash.clone(),
        max_notional: 2000.0,
        max_symbol_exposure: 2000.0,
        max_order_size: 0.1,
        max_slippage_bps: 20.0,
        approvals: vec![approval.clone()],
    };
    let signed_env: SignedDeploymentEnvelope =
        serde_json::from_slice(&fs::read(&signed_env_path).expect("read signed"))
            .expect("parse signed envelope");
    let verified_direct = verify_envelope(
        &signed_env,
        &trusted_keys,
        &policy,
        ts("2026-12-07T12:00:00Z"),
        |_| false,
    )
    .expect("hft-governance-contracts verify_envelope succeeds");
    assert_eq!(verified_direct.0.deployment_id, "dep-paper-42");

    // 5. Verify via monday-bundle-sign verify-envelope with policy + bundle
    let policy_path = root.join("policy.json");
    let policy_doc = PolicyFileDocument {
        account_id: "acct_paper_01".to_string(),
        venue: "binance".to_string(),
        allowed_instruments: vec!["BTCUSDT".to_string()],
        allowed_intent_types: vec![AllowedIntentType::LoadFactor, AllowedIntentType::StartPaper],
        runtime_config_hash: Some(runtime_config_hash),
        risk_policy_hash: Some(risk_policy_hash),
        max_notional: 2000.0,
        max_symbol_exposure: 2000.0,
        max_order_size: 0.1,
        max_slippage_bps: 20.0,
        approvals: vec![approval],
        runtime_paused: false,
    };
    fs::write(
        &policy_path,
        serde_json::to_vec_pretty(&policy_doc).expect("json"),
    )
    .expect("write policy");

    let verify_out = verify_deployment_envelope_file(&VerifyEnvelopeRequest {
        envelope_path: signed_env_path.clone(),
        trusted_keys_path: pub_keys_path.clone(),
        policy_path: Some(policy_path.clone()),
        runtime_config_hash: None,
        risk_policy_hash: None,
        bundle_path: Some(sealed_bundle_path.clone()),
        now: ts("2026-12-07T12:00:00Z"),
    })
    .expect("CLI verifier succeeds");
    assert!(verify_out.verified);
    assert!(verify_out.policy_checked);
    assert!(verify_out.bundle_checked);

    // 6. Tamper rejection: mutate max_notional after signing -> MUST fail closed!
    let mut tampered = signed_env.clone();
    tampered.envelope.max_notional = 999_999.0;
    let tampered_path = root.join("envelope.tampered.json");
    fs::write(
        &tampered_path,
        serde_json::to_vec_pretty(&tampered).expect("json"),
    )
    .expect("write tampered");
    assert!(verify_deployment_envelope_file(&VerifyEnvelopeRequest {
        envelope_path: tampered_path,
        trusted_keys_path: pub_keys_path.clone(),
        policy_path: Some(policy_path.clone()),
        runtime_config_hash: None,
        risk_policy_hash: None,
        bundle_path: Some(sealed_bundle_path.clone()),
        now: ts("2026-12-07T12:00:00Z"),
    })
    .is_err());

    // 7. Expired envelope -> MUST fail closed!
    assert!(verify_deployment_envelope_file(&VerifyEnvelopeRequest {
        envelope_path: signed_env_path,
        trusted_keys_path: pub_keys_path,
        policy_path: Some(policy_path),
        runtime_config_hash: None,
        risk_policy_hash: None,
        bundle_path: Some(sealed_bundle_path),
        now: ts("2026-12-09T00:00:00Z"),
    })
    .is_err());
}

#[test]
fn cli_binaries_execute_end_to_end() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();

    // 1. monday-bundle-sign keygen
    let key_path = root.join("k.hex");
    let pub_path = root.join("keys.json");
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "keygen",
            "--key-id",
            "cli-key-1",
            "--private-key-out",
            key_path.to_str().expect("utf8"),
            "--public-key-out",
            pub_path.to_str().expect("utf8"),
        ])
        .status()
        .expect("run monday-bundle-sign");
    assert!(status.success());
    assert!(key_path.is_file());
    assert!(pub_path.is_file());

    // 2. monday-export-manifests
    let bundle_dir = root.join("seam-bundle");
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_monday-export-manifests"))
        .args([
            "--out",
            bundle_dir.to_str().expect("utf8"),
            "--generated-at",
            "2026-12-07T12:00:00Z",
            "--scope",
            "cli-smoke",
        ])
        .status()
        .expect("run monday-export-manifests");
    assert!(status.success());
    assert!(bundle_dir.join("manifest-index.json").is_file());
    assert!(bundle_dir.join("operations.json").is_file());
    assert!(!bundle_dir.join("infrastructure.json").exists());

    // 3. monday-executor --help
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_monday-executor"))
        .arg("--help")
        .status()
        .expect("run monday-executor --help");
    assert!(status.success());
}

const STRATEGY_B_36_SYMBOLS: [&str; 36] = [
    "BTCUSDT",
    "ETHUSDT",
    "SOLUSDT",
    "BNBUSDT",
    "XRPUSDT",
    "DOGEUSDT",
    "ADAUSDT",
    "AVAXUSDT",
    "SUIUSDT",
    "LINKUSDT",
    "LTCUSDT",
    "BCHUSDT",
    "NEARUSDT",
    "UNIUSDT",
    "AAVEUSDT",
    "TAOUSDT",
    "HYPEUSDT",
    "ENAUSDT",
    "WLDUSDT",
    "XMRUSDT",
    "ZECUSDT",
    "1000PEPEUSDT",
    "ARBUSDT",
    "INJUSDT",
    "TRUMPUSDT",
    "FARTCOINUSDT",
    "PENGUUSDT",
    "MEMEUSDT",
    "STRKUSDT",
    "ONDOUSDT",
    "TIAUSDT",
    "ETHFIUSDT",
    "OPUSDT",
    "APTUSDT",
    "JUPUSDT",
    "WIFUSDT",
];

fn load_committed_strategy_b_model() -> hft_model_runtime::gbdt::LightGbmEnsembleV1 {
    use flate2::read::GzDecoder;
    use std::io::Read;

    let path = std::path::PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test"),
    )
    .join("../../shared/model-runtime/tests/fixtures/strategy_b_gbdt_v2.json.gz");
    let file = fs::File::open(path).expect("open strategy_b_gbdt_v2.json.gz");
    let mut decoder = GzDecoder::new(file);
    let mut raw = String::new();
    decoder
        .read_to_string(&mut raw)
        .expect("decompress strategy_b_gbdt_v2.json.gz");
    hft_model_runtime::gbdt::LightGbmEnsembleV1::from_strategy_b_model_json(&raw)
        .expect("valid strategy B LightGBM ensemble")
}

#[test]
fn gbdt_wick_bundle_sign_cli_and_verify_roundtrip_paper_and_shadow() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();

    let priv_key_path = root.join("deploy-signer.hex");
    let pub_keys_path = root.join("trusted-keys.json");
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "keygen",
            "--key-id",
            "gbdt-key-1",
            "--private-key-out",
            priv_key_path.to_str().expect("utf8"),
            "--public-key-out",
            pub_keys_path.to_str().expect("utf8"),
        ])
        .status()
        .expect("run keygen");
    assert!(status.success());

    let symbols: Vec<String> = STRATEGY_B_36_SYMBOLS
        .iter()
        .map(|symbol| (*symbol).to_string())
        .collect();
    let symbol_precisions = symbols
        .iter()
        .map(|symbol| RuntimeSymbolPrecision {
            symbol: symbol.clone(),
            tick_size: 0.01,
            qty_step: 0.001,
            min_order_qty: 0.001,
            min_notional_value: 5.0,
        })
        .collect();
    let raw_bundle = RuntimeBundle {
        schema_version: "monday.runtime_bundle.v1".to_string(),
        source_bundle_hash: "a".repeat(64),
        bundle_id: "bundle:strategy-b-v2".to_string(),
        candidate_id: "sv:strategy-b-gbdt-v2".to_string(),
        candidate_content_hash: "b".repeat(64),
        dataset_manifest_id: hft_model_runtime::ManifestId::new("ds-bybit-linear-202612").unwrap(),
        evaluator_version: "sealed-holdout-v5".to_string(),
        evaluation_protocol_hash: "c".repeat(64),
        evaluator_config_hash: "d".repeat(64),
        evaluation_metrics_hash: "e".repeat(64),
        sealed_evaluation_hash: "f".repeat(64),
        artifact: RuntimeArtifact::GbdtWick {
            strategy: Box::new(RuntimeGbdtWickStrategy {
                mission_id: "strategy-b-v2-soak".to_string(),
                precommit_id: "bybit-gbdt-wick-precommit:strategy-b-v2-soak".to_string(),
                model: load_committed_strategy_b_model(),
                venue: "bybit".to_string(),
                market: "linear".to_string(),
                symbols: symbols.clone(),
                symbol_precisions,
                depth_bps: 200.0,
                catastrophic_sl_bps: 800.0,
                max_concurrent: 4,
                max_per_symbol: 1,
                cb_mode: "cb_moderate_60m".to_string(),
                cb_cooldown_minutes: 60,
                ttl_minutes: 60,
                grace_window_ms: 1500,
                ttl_slippage_bps: 100.0,
                sl_slippage_bps: 150.0,
                ioc_retry_max: 3,
                ioc_retry_interval_ms: 500,
                ioc_retry_widen_bps: 50.0,
                ioc_slippage_cap_bps: 250.0,
                tp_post_only_fallback_slippage_bps: 50.0,
                daily_kill_switch_pct: -5.0,
                emergency_max_dd_halt_pct: 15.0,
                under_alloc_warn_ratio: 0.60,
                starting_balance_usd: 1_000.0,
                maker_fee_bps: 2.0,
                taker_fee_bps: 5.5,
                funding_bps: 0.0,
                fill_delay_ms: 250,
                cancel_delay_ms: 250,
                state_path: Some("/app/state/strategy_b_v2_state.json".to_string()),
                micro_toxicity_guard: None,
                regime_sizing: None,
                dual_depth_routing: None,
            }),
        },
        bundle_hash: String::new(),
        created_at: ts("2026-12-08T00:00:00Z"),
    };
    let raw_bundle_path = root.join("raw-gbdt-bundle.json");
    let sealed_bundle_path = root.join("gbdt-bundle.json");
    let attestation_path = root.join("gbdt-bundle.sig.json");
    fs::write(
        &raw_bundle_path,
        serde_json::to_vec(&raw_bundle).expect("serialize raw bundle"),
    )
    .expect("write raw bundle");

    let status = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "sign-bundle",
            "--input",
            raw_bundle_path.to_str().expect("utf8"),
            "--output",
            sealed_bundle_path.to_str().expect("utf8"),
            "--signing-key",
            priv_key_path.to_str().expect("utf8"),
            "--key-id",
            "gbdt-key-1",
            "--attestation-out",
            attestation_path.to_str().expect("utf8"),
        ])
        .status()
        .expect("run sign-bundle");
    assert!(status.success());

    let sealed_bundle: RuntimeBundle =
        serde_json::from_slice(&fs::read(&sealed_bundle_path).expect("read sealed"))
            .expect("parse sealed bundle");
    sealed_bundle
        .validate()
        .expect("sealed gbdt bundle validates");
    let attestation: RuntimeBundleAttestation =
        serde_json::from_slice(&fs::read(&attestation_path).expect("read attestation"))
            .expect("parse attestation");
    let trusted_keys = load_trusted_verifying_keys(&pub_keys_path).expect("load keys");
    verify_bundle_attestation(&sealed_bundle, &attestation, &trusted_keys)
        .expect("detached attestation verifies");

    let runtime_config_hash = "1".repeat(64);
    let risk_policy_hash = "2".repeat(64);

    for (label, mode_intent, approval_class) in [
        ("paper", AllowedIntentType::StartPaper, ApprovalClass::Paper),
        (
            "shadow",
            AllowedIntentType::StartShadow,
            ApprovalClass::Shadow,
        ),
    ] {
        let envelope = DeploymentEnvelope {
            deployment_id: format!("dep-gbdt-{label}"),
            asset_revision_id: sealed_bundle.candidate_id.clone(),
            promotion_id: "promo-gbdt-v2".to_string(),
            promotion_manifest_hash: "3".repeat(64),
            bundle_id: sealed_bundle.bundle_id.clone(),
            bundle_hash: sealed_bundle.bundle_hash.clone(),
            runtime_config_hash: runtime_config_hash.clone(),
            risk_policy_hash: risk_policy_hash.clone(),
            account_id: "bybit_linear_paper".to_string(),
            venue: "bybit".to_string(),
            instruments: symbols.clone(),
            allowed_intent_types: vec![AllowedIntentType::LoadModel, mode_intent.clone()],
            max_notional: 1_000.0,
            max_symbol_exposure: 250.0,
            max_order_size: 100_000.0,
            max_slippage_bps: 250.0,
            valid_from: ts("2026-12-08T00:00:00Z"),
            expires_at: ts("2026-12-09T00:00:00Z"),
            nonce: format!("nonce-gbdt-{label}"),
            approval_class: approval_class.clone(),
            approval_signatures: vec![format!("appr-gbdt-{label}")],
            payload_hash: String::new(),
        };
        let scope_hash = deployment_scope_hash(&envelope).expect("scope hash");
        let unsigned_path = root.join(format!("env-{label}.unsigned.json"));
        let signed_path = root.join(format!("env-{label}.json"));
        let policy_path = root.join(format!("policy-{label}.json"));
        fs::write(
            &unsigned_path,
            serde_json::to_vec_pretty(&envelope).expect("json"),
        )
        .expect("write unsigned");

        let status = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
            .args([
                "sign-envelope",
                "--input",
                unsigned_path.to_str().expect("utf8"),
                "--signing-key",
                priv_key_path.to_str().expect("utf8"),
                "--key-id",
                "gbdt-key-1",
                "--output",
                signed_path.to_str().expect("utf8"),
                "--bundle",
                sealed_bundle_path.to_str().expect("utf8"),
            ])
            .status()
            .expect("run sign-envelope");
        assert!(status.success());

        let policy_doc = PolicyFileDocument {
            account_id: "bybit_linear_paper".to_string(),
            venue: "bybit".to_string(),
            allowed_instruments: symbols.clone(),
            allowed_intent_types: vec![AllowedIntentType::LoadModel, mode_intent],
            runtime_config_hash: Some(runtime_config_hash.clone()),
            risk_policy_hash: Some(risk_policy_hash.clone()),
            max_notional: 2_000.0,
            max_symbol_exposure: 500.0,
            max_order_size: 200_000.0,
            max_slippage_bps: 500.0,
            approvals: vec![RuntimeApprovalEvidence {
                approval_id: format!("appr-gbdt-{label}"),
                approval_class,
                subject_id: "promo-gbdt-v2".to_string(),
                scope_hash,
                signer_id: "risk-officer-1".to_string(),
                valid_from: ts("2026-12-08T00:00:00Z"),
                expires_at: ts("2026-12-09T00:00:00Z"),
                revoked_at: None,
            }],
            runtime_paused: false,
        };
        fs::write(
            &policy_path,
            serde_json::to_vec_pretty(&policy_doc).expect("json"),
        )
        .expect("write policy");

        let status = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
            .args([
                "verify-envelope",
                "--envelope",
                signed_path.to_str().expect("utf8"),
                "--trusted-keys",
                pub_keys_path.to_str().expect("utf8"),
                "--policy",
                policy_path.to_str().expect("utf8"),
                "--bundle",
                sealed_bundle_path.to_str().expect("utf8"),
                "--now",
                "2026-12-08T12:00:00Z",
            ])
            .status()
            .expect("run verify-envelope");
        assert!(status.success());
    }

    // Tampered GBDT bundle MUST fail verify-envelope.
    let mut tampered_bundle = sealed_bundle.clone();
    if let RuntimeArtifact::GbdtWick { strategy } = &mut tampered_bundle.artifact {
        strategy.starting_balance_usd = 5_000.0;
    }
    let tampered_bundle_path = root.join("gbdt-bundle.tampered.json");
    fs::write(
        &tampered_bundle_path,
        serde_json::to_vec(&tampered_bundle).expect("json"),
    )
    .expect("write tampered bundle");
    assert!(verify_deployment_envelope_file(&VerifyEnvelopeRequest {
        envelope_path: root.join("env-paper.json"),
        trusted_keys_path: pub_keys_path,
        policy_path: Some(root.join("policy-paper.json")),
        runtime_config_hash: None,
        risk_policy_hash: None,
        bundle_path: Some(tampered_bundle_path),
        now: ts("2026-12-08T12:00:00Z"),
    })
    .is_err());
}

#[test]
fn xs_policy_bundle_sign_cli_roundtrip_and_fail_closed_envelope_binding() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();

    let priv_key_path = root.join("xs-signer.hex");
    let pub_keys_path = root.join("trusted-keys.json");
    generate_keypair("xs-key-1", &priv_key_path, Some(&pub_keys_path)).expect("keygen");

    let symbols = vec!["BTCUSDT".to_string(), "ETHUSDT".to_string()];
    let symbol_precisions = symbols
        .iter()
        .map(|symbol| RuntimeSymbolPrecision {
            symbol: symbol.clone(),
            tick_size: 0.1,
            qty_step: 0.001,
            min_order_qty: 0.001,
            min_notional_value: 5.0,
        })
        .collect();
    let policy = FrozenXsAllocatorPolicyV1 {
        schema_version: XS_ALLOCATOR_POLICY_SCHEMA_V1.to_string(),
        policy_id: "r28-purged-cv-ridge-v1".to_string(),
        policy_sha256: "9".repeat(64),
        feature_names: vec![
            "cs_ret_1h".to_string(),
            "cs_ret_4h".to_string(),
            "ts_ret_24h".to_string(),
        ],
        horizons_hours: vec![4, 12, 24],
        horizon_blend_weights: vec![0.25, 0.50, 0.25],
        linear_weights: vec![
            vec![0.5, 0.25, -0.1],
            vec![0.3, 0.4, 0.2],
            vec![-0.2, 0.1, 0.3],
        ],
        lgbm_models_by_horizon: None,
        lgbm_blend_weight: None,
        calibrator: XsReturnCalibratorV1 {
            effective_slope_step_bps: 12.0,
            residual_mad_bps: 35.0,
            max_abs_mu_bps: 120.0,
            funding_already_deducted_in_target: true,
        },
        optimizer: XsCostAwareOptimizerConfigV1 {
            rebalance_interval_millis: 4 * 3_600_000,
            one_way_cost_bps: 3.0,
            risk_aversion: 0.0025,
            uncertainty_aversion: 0.25,
            turnover_amortization: 0.50,
            max_symbol_weight: 0.50,
            max_gross_leverage: 1.0,
            no_trade_deadband: 0.002,
            btc_beta_risk_multiplier: None,
            spread_cost_multiplier: None,
            impact_bps_at_unit_turnover: None,
        },
    };
    let raw_bundle = RuntimeBundle {
        schema_version: "monday.runtime_bundle.v1".to_string(),
        source_bundle_hash: "a".repeat(64),
        bundle_id: "bundle:r28-xs-policy-v1".to_string(),
        candidate_id: "sv:r28-xs-policy-v1".to_string(),
        candidate_content_hash: "b".repeat(64),
        dataset_manifest_id: hft_model_runtime::ManifestId::new("ds-bybit-183d-xs-202612").unwrap(),
        evaluator_version: "sealed-holdout-v5".to_string(),
        evaluation_protocol_hash: "c".repeat(64),
        evaluator_config_hash: "d".repeat(64),
        evaluation_metrics_hash: "e".repeat(64),
        sealed_evaluation_hash: "f".repeat(64),
        artifact: RuntimeArtifact::XsPolicy {
            strategy: Box::new(RuntimeXsPolicyStrategy {
                study_id: "foundry-r28-xs-dl-4h-v1".to_string(),
                precommit_id: "bybit-xs-policy-precommit:foundry-r28-xs-dl-4h-v1".to_string(),
                venue: "bybit".to_string(),
                market: "linear".to_string(),
                symbols: symbols.clone(),
                symbol_precisions,
                starting_balance_usd: 1_000.0,
                cross_spread: false,
                policy,
            }),
        },
        bundle_hash: String::new(),
        created_at: ts("2026-12-23T00:00:00Z"),
    };

    let raw_bundle_path = root.join("raw-xs-bundle.json");
    let sealed_bundle_path = root.join("xs-bundle.json");
    let attestation_path = root.join("xs-bundle.sig.json");
    fs::write(
        &raw_bundle_path,
        serde_json::to_vec_pretty(&raw_bundle).expect("json"),
    )
    .expect("write raw xs bundle");

    let sealed_out = seal_runtime_bundle(
        &raw_bundle_path,
        &sealed_bundle_path,
        Some(&priv_key_path),
        Some("xs-key-1"),
        Some(&attestation_path),
    )
    .expect("seal xs bundle");
    let sealed_bundle: RuntimeBundle =
        serde_json::from_slice(&fs::read(&sealed_bundle_path).expect("read")).expect("parse");
    assert_eq!(sealed_bundle.bundle_hash, sealed_out.bundle_hash);

    let runtime_config_hash = "1".repeat(64);
    let risk_policy_hash = "2".repeat(64);
    let base_shadow_env = DeploymentEnvelope {
        deployment_id: "dep-xs-shadow-1".to_string(),
        asset_revision_id: sealed_bundle.candidate_id.clone(),
        promotion_id: "promo-xs-1".to_string(),
        promotion_manifest_hash: "3".repeat(64),
        bundle_id: sealed_bundle.bundle_id.clone(),
        bundle_hash: sealed_bundle.bundle_hash.clone(),
        runtime_config_hash: runtime_config_hash.clone(),
        risk_policy_hash: risk_policy_hash.clone(),
        account_id: "bybit_xs_shadow".to_string(),
        venue: "bybit".to_string(),
        instruments: symbols.clone(),
        allowed_intent_types: vec![
            AllowedIntentType::LoadAllocatorPolicy,
            AllowedIntentType::StartShadow,
        ],
        max_notional: 1_000.0,
        max_symbol_exposure: 500.0,
        max_order_size: 10.0,
        max_slippage_bps: 15.0,
        valid_from: ts("2026-12-23T00:00:00Z"),
        expires_at: ts("2026-12-24T00:00:00Z"),
        nonce: "nonce-xs-shadow-1".to_string(),
        approval_class: ApprovalClass::Shadow,
        approval_signatures: vec!["appr-xs-shadow-1".to_string()],
        payload_hash: String::new(),
    };
    let scope_hash = deployment_scope_hash(&base_shadow_env).expect("scope hash");
    let unsigned_path = root.join("xs-shadow.unsigned.json");
    let signed_path = root.join("xs-shadow.signed.json");
    fs::write(
        &unsigned_path,
        serde_json::to_vec_pretty(&base_shadow_env).expect("json"),
    )
    .expect("write unsigned");

    sign_deployment_envelope_file(
        &unsigned_path,
        &priv_key_path,
        "xs-key-1",
        &signed_path,
        Some(&sealed_bundle_path),
    )
    .expect("sign valid XsPolicy shadow envelope");

    let policy_path = root.join("xs-policy.json");
    let policy_doc = PolicyFileDocument {
        account_id: "bybit_xs_shadow".to_string(),
        venue: "bybit".to_string(),
        allowed_instruments: symbols.clone(),
        allowed_intent_types: vec![
            AllowedIntentType::LoadAllocatorPolicy,
            AllowedIntentType::StartShadow,
        ],
        runtime_config_hash: Some(runtime_config_hash),
        risk_policy_hash: Some(risk_policy_hash),
        max_notional: 1_000.0,
        max_symbol_exposure: 500.0,
        max_order_size: 20.0,
        max_slippage_bps: 15.0,
        approvals: vec![RuntimeApprovalEvidence {
            approval_id: "appr-xs-shadow-1".to_string(),
            approval_class: ApprovalClass::Shadow,
            subject_id: "promo-xs-1".to_string(),
            scope_hash,
            signer_id: "risk-officer-1".to_string(),
            valid_from: ts("2026-12-23T00:00:00Z"),
            expires_at: ts("2026-12-24T00:00:00Z"),
            revoked_at: None,
        }],
        runtime_paused: false,
    };
    fs::write(
        &policy_path,
        serde_json::to_vec_pretty(&policy_doc).unwrap(),
    )
    .unwrap();

    let verify_out = verify_deployment_envelope_file(&VerifyEnvelopeRequest {
        envelope_path: signed_path,
        trusted_keys_path: pub_keys_path.clone(),
        policy_path: Some(policy_path),
        runtime_config_hash: None,
        risk_policy_hash: None,
        bundle_path: Some(sealed_bundle_path.clone()),
        now: ts("2026-12-23T12:00:00Z"),
    })
    .expect("verify valid XsPolicy shadow envelope");
    assert!(verify_out.verified && verify_out.policy_checked && verify_out.bundle_checked);

    // Fail-closed 1: LiveSmall approval / StartLiveSmall MUST be rejected for XsPolicy!
    let mut live_env = base_shadow_env.clone();
    live_env.approval_class = ApprovalClass::HumanApprovedLiveSmall;
    live_env.allowed_intent_types = vec![
        AllowedIntentType::LoadAllocatorPolicy,
        AllowedIntentType::StartLiveSmall,
    ];
    let live_unsigned = root.join("xs-live.unsigned.json");
    fs::write(
        &live_unsigned,
        serde_json::to_vec_pretty(&live_env).unwrap(),
    )
    .unwrap();
    assert!(sign_deployment_envelope_file(
        &live_unsigned,
        &priv_key_path,
        "xs-key-1",
        &root.join("xs-live.signed.json"),
        Some(&sealed_bundle_path),
    )
    .is_err());

    // Fail-closed 2: LoadModel instead of LoadAllocatorPolicy MUST be rejected!
    let mut wrong_intent_env = base_shadow_env.clone();
    wrong_intent_env.allowed_intent_types =
        vec![AllowedIntentType::LoadModel, AllowedIntentType::StartShadow];
    let wrong_intent_unsigned = root.join("xs-wrong-intent.unsigned.json");
    fs::write(
        &wrong_intent_unsigned,
        serde_json::to_vec_pretty(&wrong_intent_env).unwrap(),
    )
    .unwrap();
    assert!(sign_deployment_envelope_file(
        &wrong_intent_unsigned,
        &priv_key_path,
        "xs-key-1",
        &root.join("xs-wrong-intent.signed.json"),
        Some(&sealed_bundle_path),
    )
    .is_err());

    // Fail-closed 3: Loosening envelope max_notional above strategy.risk.max_portfolio_notional MUST be rejected!
    let mut loose_risk_env = base_shadow_env;
    loose_risk_env.max_notional = 2_500.0;
    let loose_unsigned = root.join("xs-loose.unsigned.json");
    fs::write(
        &loose_unsigned,
        serde_json::to_vec_pretty(&loose_risk_env).unwrap(),
    )
    .unwrap();
    assert!(sign_deployment_envelope_file(
        &loose_unsigned,
        &priv_key_path,
        "xs-key-1",
        &root.join("xs-loose.signed.json"),
        Some(&sealed_bundle_path),
    )
    .is_err());
}

fn sign_pb_doc(mut doc: serde_json::Value) -> serde_json::Value {
    let sha = hft_foundry_seam::xs_policy_bundle::compute_canonical_policy_bundle_sha256(
        &serde_json::to_vec(&doc).unwrap(),
    )
    .expect("canonical PolicyBundleV1 sha256");
    doc["policy_bundle_sha256"] = serde_json::Value::String(sha);
    doc
}

/// Return the verified bundle hash and the signed envelope bytes read by hostctl.
pub(super) fn compile_signed_xs_bundle(root: &Path, mandate_id: &str) -> (String, Vec<u8>) {
    let priv_key_path = root.join("xs-signer.hex");
    let pub_keys_path = root.join("trusted-keys.json");
    generate_keypair("xs-key-1", &priv_key_path, Some(&pub_keys_path)).expect("keygen");
    let v3_mandate_path = root.join("v3-compiled-mandate.json");
    let v3_mandate_json = serde_json::json!({
        "schemaVersion": "monday.ontology_compiled_bundle.v3_1",
        "mandateId": mandate_id,
        "programId": "gov:prog:r28-xs",
        "environment": "shadow",
        "rustExecutionArchetype": "TargetExposure",
        "compatible": true,
        "compatibilityIssues": [],
        "configDigest": "7".repeat(64),
        "sealedEvaluationHash": "8".repeat(64),
        "runtimeContract": {
            "schemaVersion": "monday.runtime_bundle.v1",
            "environment": "shadow",
            "allowLiveExecution": false,
            "artifactKind": "XsPolicy"
        },
        "xsPolicyAllocatorSpec": {
            "artifactKind": "XsPolicy",
            "venue": "bybit",
            "market": "linear",
            "symbols": ["BTCUSDT", "ETHUSDT"],
            "symbol_precisions": [
                {"symbol": "BTCUSDT", "tick_size": 0.1, "qty_step": 0.001, "min_order_qty": 0.001, "min_notional_value": 5.0},
                {"symbol": "ETHUSDT", "tick_size": 0.01, "qty_step": 0.01, "min_order_qty": 0.01, "min_notional_value": 5.0}
            ],
            "starting_balance_usd": 1000.0,
            "allowed_intent_types": ["LoadAllocatorPolicy", "StartShadow"],
            "live_execution_permitted": false,
            "risk": {
                "max_gross_leverage": 1.0,
                "max_portfolio_notional": 1000.0,
                "max_symbol_weight": 0.50,
                "max_symbol_exposure_usd": 400.0,
                "max_order_notional": 250.0,
                "max_slippage_bps": 12.0
            }
        }
    });
    fs::write(
        &v3_mandate_path,
        serde_json::to_vec_pretty(&v3_mandate_json).unwrap(),
    )
    .unwrap();

    let alloc_pol_path = root.join("frozen-xs-allocator-policy.json");
    let mut mat_policy = FrozenXsAllocatorPolicyV1 {
        schema_version: XS_ALLOCATOR_POLICY_SCHEMA_V1.to_string(),
        policy_id: "r28-xs-factor-aware-v1".to_string(),
        policy_sha256: "0".repeat(64),
        feature_names: vec![
            "cs_r28_oi_ret_24h".to_string(),
            "cs_xvenue_funding_spread_bps".to_string(),
        ],
        horizons_hours: vec![4, 12, 24],
        horizon_blend_weights: vec![0.25, 0.50, 0.25],
        linear_weights: vec![vec![0.4, 0.6, 0.8], vec![-0.2, -0.3, -0.5]],
        lgbm_models_by_horizon: None,
        lgbm_blend_weight: None,
        calibrator: XsReturnCalibratorV1 {
            effective_slope_step_bps: 10.0,
            residual_mad_bps: 20.0,
            max_abs_mu_bps: 150.0,
            funding_already_deducted_in_target: true,
        },
        optimizer: XsCostAwareOptimizerConfigV1 {
            rebalance_interval_millis: 4 * 3_600_000,
            one_way_cost_bps: 3.0,
            risk_aversion: 0.0025,
            uncertainty_aversion: 0.20,
            turnover_amortization: 0.50,
            max_symbol_weight: 0.50,
            max_gross_leverage: 1.0,
            no_trade_deadband: 0.002,
            btc_beta_risk_multiplier: Some(3.0),
            spread_cost_multiplier: Some(0.5),
            impact_bps_at_unit_turnover: Some(6.0),
        },
    };
    let pre_bytes = serde_json::to_vec(&mat_policy).unwrap();
    let true_pol_sha =
        hft_foundry_seam::xs_policy_bundle::compute_canonical_xs_allocator_policy_sha256(
            &pre_bytes,
        )
        .expect("canonical allocator sha256");
    mat_policy.policy_sha256 = true_pol_sha.clone();
    mat_policy.validate().expect("valid mat_policy");
    fs::write(
        &alloc_pol_path,
        serde_json::to_vec_pretty(&mat_policy).unwrap(),
    )
    .unwrap();

    let pb_path = root.join("policy_bundle_v1.json");
    let pb_json = sign_pb_doc(serde_json::json!({
        "schema_version": "monday.policy_bundle.v1",
        "study_id": "foundry-r28-xs-dl-4h-v1",
        "dataset_snapshot_digest": "5".repeat(64),
        "promotion_status": "PROMOTED_TO_SHADOW_CANDIDATE",
        "promotable": true,
        "winning_arm": "arm0b_purged_cv_xs_ridge",
        "policy_bundle_sha256": "0".repeat(64),
        "winning_allocator_policy_sha256": true_pol_sha,
        "multiple_testing": {
            "gate_passed": true,
            "effective_trial_count": 12,
            "deflated_sharpe_ratio": 0.94,
            "min_dsr_gate": 0.65
        }
    }));
    fs::write(&pb_path, serde_json::to_vec_pretty(&pb_json).unwrap()).unwrap();

    let mat_bundle_out = root.join("mat-xs-bundle.json");
    let mat_env_out = root.join("mat-xs-envelope.signed.json");
    let mat_att_out = root.join("mat-xs-bundle.sig.json");
    let cli_out = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "compile-v3-xs-policy-bundle",
            "--mandate-bundle",
            v3_mandate_path.to_str().unwrap(),
            "--policy-bundle",
            pb_path.to_str().unwrap(),
            "--allocator-policy",
            alloc_pol_path.to_str().unwrap(),
            "--signing-key",
            priv_key_path.to_str().unwrap(),
            "--key-id",
            "xs-key-1",
            "--bundle-out",
            mat_bundle_out.to_str().unwrap(),
            "--envelope-out",
            mat_env_out.to_str().unwrap(),
            "--attestation-out",
            mat_att_out.to_str().unwrap(),
            "--now",
            "2026-12-23T06:00:00Z",
        ])
        .output()
        .expect("run compile-v3-xs-policy-bundle");
    assert!(
        cli_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let bundle: RuntimeBundle =
        serde_json::from_slice(&fs::read(&mat_bundle_out).unwrap()).unwrap();
    let attestation = serde_json::from_slice(&fs::read(mat_att_out).unwrap()).unwrap();
    let trusted = load_trusted_verifying_keys(&pub_keys_path).unwrap();
    verify_bundle_attestation(&bundle, &attestation, &trusted).unwrap();
    let verified_mat = verify_deployment_envelope_file(&VerifyEnvelopeRequest {
        envelope_path: mat_env_out.clone(),
        trusted_keys_path: pub_keys_path,
        policy_path: None,
        runtime_config_hash: None,
        risk_policy_hash: None,
        bundle_path: Some(mat_bundle_out),
        now: ts("2026-12-23T12:00:00Z"),
    })
    .expect("verify materialized V3 XsPolicy bundle + signed envelope");
    assert!(verified_mat.verified && verified_mat.bundle_checked);
    let output: serde_json::Value = serde_json::from_slice(&cli_out.stdout).unwrap();
    assert_eq!(output["bundle_hash"], verified_mat.bundle_hash);
    (bundle.bundle_hash, fs::read(mat_env_out).unwrap())
}

#[test]
fn v3_xs_policy_compiler_checks_promotion_limits_and_policy_hashes() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    compile_signed_xs_bundle(root, "gov:m:xs-r28-shadow");
    let priv_key_path = root.join("xs-signer.hex");
    let v3_mandate_path = root.join("v3-compiled-mandate.json");
    let alloc_pol_path = root.join("frozen-xs-allocator-policy.json");
    let pb_path = root.join("policy_bundle_v1.json");
    let v3_mandate_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&v3_mandate_path).unwrap()).unwrap();
    let mat_policy: FrozenXsAllocatorPolicyV1 =
        serde_json::from_slice(&fs::read(&alloc_pol_path).unwrap()).unwrap();
    let pb_json: serde_json::Value = serde_json::from_slice(&fs::read(&pb_path).unwrap()).unwrap();

    // Fail-closed: failing Deflated Sharpe Ratio multiple-testing gate MUST reject materialization!
    let pb_dsr_fail_path = root.join("policy_bundle_dsr_fail.json");
    let mut pb_fail_json = pb_json.clone();
    pb_fail_json["multiple_testing"]["gate_passed"] = serde_json::json!(false);
    pb_fail_json["multiple_testing"]["deflated_sharpe_ratio"] = serde_json::json!(0.41);
    let pb_fail_json = sign_pb_doc(pb_fail_json);
    fs::write(
        &pb_dsr_fail_path,
        serde_json::to_vec_pretty(&pb_fail_json).unwrap(),
    )
    .unwrap();
    let dsr_fail_cli = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "compile-v3-xs-policy-bundle",
            "--mandate-bundle",
            v3_mandate_path.to_str().unwrap(),
            "--policy-bundle",
            pb_dsr_fail_path.to_str().unwrap(),
            "--allocator-policy",
            alloc_pol_path.to_str().unwrap(),
            "--signing-key",
            priv_key_path.to_str().unwrap(),
            "--key-id",
            "xs-key-1",
            "--bundle-out",
            root.join("fail-bundle.json").to_str().unwrap(),
            "--envelope-out",
            root.join("fail-env.json").to_str().unwrap(),
            "--now",
            "2026-12-23T06:00:00Z",
        ])
        .output()
        .expect("run failing DSR cli");
    assert!(!dsr_fail_cli.status.success());

    // Fail-closed: omitting/nulling `multiple_testing` MUST ALSO reject materialization!
    let pb_no_mt_path = root.join("policy_bundle_no_mt.json");
    let mut pb_no_mt_json = pb_json.clone();
    pb_no_mt_json
        .as_object_mut()
        .unwrap()
        .remove("multiple_testing");
    let pb_no_mt_json = sign_pb_doc(pb_no_mt_json);
    fs::write(
        &pb_no_mt_path,
        serde_json::to_vec_pretty(&pb_no_mt_json).unwrap(),
    )
    .unwrap();
    let no_mt_cli = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "compile-v3-xs-policy-bundle",
            "--mandate-bundle",
            v3_mandate_path.to_str().unwrap(),
            "--policy-bundle",
            pb_no_mt_path.to_str().unwrap(),
            "--allocator-policy",
            alloc_pol_path.to_str().unwrap(),
            "--signing-key",
            priv_key_path.to_str().unwrap(),
            "--key-id",
            "xs-key-1",
            "--bundle-out",
            root.join("fail-nomt-bundle.json").to_str().unwrap(),
            "--envelope-out",
            root.join("fail-nomt-env.json").to_str().unwrap(),
            "--now",
            "2026-12-23T06:00:00Z",
        ])
        .output()
        .expect("run missing multiple_testing cli");
    assert!(!no_mt_cli.status.success());

    // Fail-closed: mandate risk.max_gross_leverage stricter than allocator_policy MUST reject!
    let strict_mandate_path = root.join("v3-strict-mandate.json");
    let mut strict_mandate_json = v3_mandate_json.clone();
    strict_mandate_json["xsPolicyAllocatorSpec"]["risk"]["max_gross_leverage"] =
        serde_json::json!(0.20);
    fs::write(
        &strict_mandate_path,
        serde_json::to_vec_pretty(&strict_mandate_json).unwrap(),
    )
    .unwrap();
    let strict_lev_cli = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "compile-v3-xs-policy-bundle",
            "--mandate-bundle",
            strict_mandate_path.to_str().unwrap(),
            "--policy-bundle",
            pb_path.to_str().unwrap(),
            "--allocator-policy",
            alloc_pol_path.to_str().unwrap(),
            "--signing-key",
            priv_key_path.to_str().unwrap(),
            "--key-id",
            "xs-key-1",
            "--bundle-out",
            root.join("fail-lev-bundle.json").to_str().unwrap(),
            "--envelope-out",
            root.join("fail-lev-env.json").to_str().unwrap(),
            "--now",
            "2026-12-23T06:00:00Z",
        ])
        .output()
        .expect("run stricter mandate leverage cli");
    assert!(!strict_lev_cli.status.success());

    // Fail-closed: missing or null `winning_allocator_policy_sha256` MUST reject materialization!
    let pb_no_win_sha_path = root.join("policy_bundle_no_win_sha.json");
    let mut pb_no_win_sha = pb_json.clone();
    pb_no_win_sha["winning_allocator_policy_sha256"] = serde_json::Value::Null;
    let pb_no_win_sha = sign_pb_doc(pb_no_win_sha);
    fs::write(
        &pb_no_win_sha_path,
        serde_json::to_vec_pretty(&pb_no_win_sha).unwrap(),
    )
    .unwrap();
    let no_win_sha_cli = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "compile-v3-xs-policy-bundle",
            "--mandate-bundle",
            v3_mandate_path.to_str().unwrap(),
            "--policy-bundle",
            pb_no_win_sha_path.to_str().unwrap(),
            "--allocator-policy",
            alloc_pol_path.to_str().unwrap(),
            "--signing-key",
            priv_key_path.to_str().unwrap(),
            "--key-id",
            "xs-key-1",
            "--bundle-out",
            root.join("fail-nowinsha-bundle.json").to_str().unwrap(),
            "--envelope-out",
            root.join("fail-nowinsha-env.json").to_str().unwrap(),
            "--now",
            "2026-12-23T06:00:00Z",
        ])
        .output()
        .expect("run missing winning_allocator_policy_sha256 cli");
    assert!(!no_win_sha_cli.status.success());

    // Mandate `risk.max_order_notional` tighter than symbol exposure MUST bound the signed envelope
    // so runtime `intent_max_order_notional` and strategy `max_order_notional` cannot exceed it!
    let small_ord_mandate_path = root.join("v3-small-order-mandate.json");
    let mut small_ord_mandate = v3_mandate_json.clone();
    small_ord_mandate["xsPolicyAllocatorSpec"]["risk"]["max_symbol_exposure_usd"] =
        serde_json::json!(250.0);
    small_ord_mandate["xsPolicyAllocatorSpec"]["risk"]["max_order_notional"] =
        serde_json::json!(10.0);
    fs::write(
        &small_ord_mandate_path,
        serde_json::to_vec_pretty(&small_ord_mandate).unwrap(),
    )
    .unwrap();
    let small_ord_env_path = root.join("small-ord-env.signed.json");
    let small_ord_cli = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "compile-v3-xs-policy-bundle",
            "--mandate-bundle",
            small_ord_mandate_path.to_str().unwrap(),
            "--policy-bundle",
            pb_path.to_str().unwrap(),
            "--allocator-policy",
            alloc_pol_path.to_str().unwrap(),
            "--signing-key",
            priv_key_path.to_str().unwrap(),
            "--key-id",
            "xs-key-1",
            "--bundle-out",
            root.join("small-ord-bundle.json").to_str().unwrap(),
            "--envelope-out",
            small_ord_env_path.to_str().unwrap(),
            "--now",
            "2026-12-23T06:00:00Z",
        ])
        .output()
        .expect("run small max_order_notional cli");
    assert!(small_ord_cli.status.success());
    let small_ord_env: hft_governance_contracts::SignedDeploymentEnvelope =
        serde_json::from_slice(&fs::read(&small_ord_env_path).unwrap()).unwrap();
    assert!(
        (small_ord_env.envelope.max_symbol_exposure - 10.0).abs() < 1e-9,
        "envelope max_symbol_exposure must enforce mandate max_order_notional=10.0, got {}",
        small_ord_env.envelope.max_symbol_exposure
    );

    // Fail-closed: mandate `allowed_intent_types` omitting required `StartShadow` / `LoadAllocatorPolicy` MUST reject!
    let unauth_intent_path = root.join("v3-unauth-intent-mandate.json");
    let mut unauth_intent_mandate = v3_mandate_json.clone();
    unauth_intent_mandate["xsPolicyAllocatorSpec"]["allowed_intent_types"] =
        serde_json::json!(["LoadAllocatorPolicy"]);
    fs::write(
        &unauth_intent_path,
        serde_json::to_vec_pretty(&unauth_intent_mandate).unwrap(),
    )
    .unwrap();
    let unauth_intent_cli = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "compile-v3-xs-policy-bundle",
            "--mandate-bundle",
            unauth_intent_path.to_str().unwrap(),
            "--policy-bundle",
            pb_path.to_str().unwrap(),
            "--allocator-policy",
            alloc_pol_path.to_str().unwrap(),
            "--signing-key",
            priv_key_path.to_str().unwrap(),
            "--key-id",
            "xs-key-1",
            "--bundle-out",
            root.join("fail-intent-bundle.json").to_str().unwrap(),
            "--envelope-out",
            root.join("fail-intent-env.json").to_str().unwrap(),
            "--now",
            "2026-12-23T06:00:00Z",
        ])
        .output()
        .expect("run unauthorized allowed_intent_types cli");
    assert!(!unauth_intent_cli.status.success());

    // Security fail-closed: tampering with `linear_weights` while preserving self-declared `policy_sha256`
    // MUST be caught by canonical payload digest recomputation before signing!
    let tampered_pol_path = root.join("tampered-weights-policy.json");
    let mut tampered_pol = mat_policy.clone();
    tampered_pol.linear_weights[0][0] = 999.0;
    fs::write(
        &tampered_pol_path,
        serde_json::to_vec_pretty(&tampered_pol).unwrap(),
    )
    .unwrap();
    let tampered_pol_cli = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "compile-v3-xs-policy-bundle",
            "--mandate-bundle",
            v3_mandate_path.to_str().unwrap(),
            "--policy-bundle",
            pb_path.to_str().unwrap(),
            "--allocator-policy",
            tampered_pol_path.to_str().unwrap(),
            "--signing-key",
            priv_key_path.to_str().unwrap(),
            "--key-id",
            "xs-key-1",
            "--bundle-out",
            root.join("fail-tamper-bundle.json").to_str().unwrap(),
            "--envelope-out",
            root.join("fail-tamper-env.json").to_str().unwrap(),
            "--now",
            "2026-12-23T06:00:00Z",
        ])
        .output()
        .expect("run tampered weights allocator cli");
    assert!(!tampered_pol_cli.status.success());

    // Security fail-closed: tampering with `PolicyBundleV1` fields while preserving self-declared
    // `policy_bundle_sha256` MUST ALSO be rejected before promotion/signing!
    let tampered_pb_path = root.join("tampered-study-pb.json");
    let mut tampered_pb = pb_json.clone();
    tampered_pb["study_id"] = serde_json::json!("forged-study-id");
    fs::write(
        &tampered_pb_path,
        serde_json::to_vec_pretty(&tampered_pb).unwrap(),
    )
    .unwrap();
    let tampered_pb_cli = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "compile-v3-xs-policy-bundle",
            "--mandate-bundle",
            v3_mandate_path.to_str().unwrap(),
            "--policy-bundle",
            tampered_pb_path.to_str().unwrap(),
            "--allocator-policy",
            alloc_pol_path.to_str().unwrap(),
            "--signing-key",
            priv_key_path.to_str().unwrap(),
            "--key-id",
            "xs-key-1",
            "--bundle-out",
            root.join("fail-tamper-pb-bundle.json").to_str().unwrap(),
            "--envelope-out",
            root.join("fail-tamper-pb-env.json").to_str().unwrap(),
            "--now",
            "2026-12-23T06:00:00Z",
        ])
        .output()
        .expect("run tampered PolicyBundleV1 cli");
    assert!(!tampered_pb_cli.status.success());

    // Pinned CPython golden vectors containing `1e-05`, `1e-06`, `-2.5e-06`, `2.5e-05`, and `0.0001`
    // (produced directly by `build_frozen_xs_allocator_policy_v1` and `build_policy_bundle_v1` in
    // `monday-foundry-solution/research-pipeline/lib/weak_signal_optimizer.py`) MUST match byte-for-byte
    // and materialize end-to-end even after `serde_json` re-formatting!
    const PINNED_PY_POL_SHA: &str =
        "0a7f55afd9a5402b474356eef080585f7d687c5dcbb4136a7dfcab8675172edf";
    const PINNED_PY_PB_SHA: &str =
        "91adcfc190cf9ecd4fcd97d4ed928e5965f8256389bcc98155510a92661f7f0e";
    let py_pol_raw = r#"{"calibrator": {"effective_slope_step_bps": 1e-05, "funding_already_deducted_in_target": true, "max_abs_mu_bps": 150.0, "residual_mad_bps": 15.0}, "feature_names": ["cs_r28_oi_ret_24h", "cs_xvenue_funding_spread_bps"], "horizon_blend_weights": [0.25, 0.5, 0.25], "horizons_hours": [4, 12, 24], "linear_weights": [[1e-05, -2.5e-06, 0.8], [-0.2, 0.0001, -0.5]], "optimizer": {"btc_beta_risk_multiplier": 3.0, "impact_bps_at_unit_turnover": 6.0, "max_gross_leverage": 1.0, "max_symbol_weight": 0.5, "no_trade_deadband": 1e-05, "one_way_cost_bps": 3.0, "rebalance_interval_millis": 14400000, "risk_aversion": 1e-06, "spread_cost_multiplier": 0.5, "turnover_amortization": 0.5, "uncertainty_aversion": 2.5e-05}, "policy_id": "r28-py-golden-sci-float", "policy_sha256": "0a7f55afd9a5402b474356eef080585f7d687c5dcbb4136a7dfcab8675172edf", "schema_version": "monday.xs_allocator_policy.v1"}"#;
    let py_pb_raw = r#"{"best_evaluated_arm": "arm_sci", "calibrator": {"effective_slope_step_bps": 1e-05, "funding_already_deducted_in_target": true, "max_abs_mu_bps": 150.0, "residual_mad_bps": 15.0}, "cost_model": {"fee_rt_bps": 6.0, "funding_deducted_in_return_target": true, "market": "linear", "one_way_cost_bps": 3.0, "primary_gate_tier": "vip0_maker_slip_6bp", "venue": "bybit"}, "data_window": ["2026-06-01T00:00:00Z", "2026-12-01T00:00:00Z"], "dataset_snapshot_digest": "5555555555555555555555555555555555555555555555555555555555555555", "feature_spec": {"eps": 1e-06, "n_features": 2}, "independent_evaluation_summary": {"arm_sci": {"blind_oos_net_metrics_6bp": {"max_fold_dd_pct": 2.5e-06, "mean_fold_sharpe": 2.1, "ret_91d_pct": 7.2}, "model_family": "ridge_sci", "val_net_metrics_6bp": {"max_dd_pct": 1e-05, "ret_pct": 4.5, "sharpe": 9.5}}}, "model_family": "ridge_sci", "multiple_testing": {"deflated_sharpe_ratio": 0.968844, "effective_trial_count": 3, "expected_max_null_ann_sharpe": 2.9767, "gate_passed": true, "min_dsr_gate": 0.65, "n_obs": 720, "observed_ann_sharpe": 9.5, "required_ann_sharpe_hurdle": 4.3217}, "optimizer_policy": {"max_gross_leverage": 1.0, "max_weight": 0.5}, "policy_bundle_sha256": "91adcfc190cf9ecd4fcd97d4ed928e5965f8256389bcc98155510a92661f7f0e", "promotable": true, "promotion_status": "PROMOTED_TO_SHADOW_CANDIDATE", "rejection_reasons": [], "risk_constraints": {"dollar_neutral": true, "max_gross_leverage": 1.0, "max_symbol_weight": 0.5, "max_val_dd_pct_gate": 15.0}, "schema_version": "monday.policy_bundle.v1", "sealed_holdout_from": "2026-12-08T00:00:00Z", "selection_basis": "purged_validation_vip0_maker_slip_6bp", "study_id": "foundry-r28-py-golden-v1", "symbols": ["BTCUSDT", "ETHUSDT"], "winning_allocator_policy_sha256": "0a7f55afd9a5402b474356eef080585f7d687c5dcbb4136a7dfcab8675172edf", "winning_arm": "arm_sci", "winning_artifact_files": {"frozen_xs_allocator_policy_v1.json": {"bytes": 512, "sha256": "0a7f55afd9a5402b474356eef080585f7d687c5dcbb4136a7dfcab8675172edf"}}}"#;
    assert_eq!(
        hft_foundry_seam::xs_policy_bundle::compute_canonical_xs_allocator_policy_sha256(
            py_pol_raw.as_bytes()
        )
        .unwrap(),
        PINNED_PY_POL_SHA
    );
    assert_eq!(
        hft_foundry_seam::xs_policy_bundle::compute_canonical_policy_bundle_sha256(
            py_pb_raw.as_bytes()
        )
        .unwrap(),
        PINNED_PY_PB_SHA
    );
    // Re-serialize via `serde_json::to_vec_pretty` (which formats `1e-05` as `0.00001`) and confirm CLI still matches CPython's digest!
    let py_pol_reformatted = root.join("py-golden-pol.json");
    let py_pb_reformatted = root.join("py-golden-pb.json");
    let pol_v: serde_json::Value = serde_json::from_str(py_pol_raw).unwrap();
    let pb_v: serde_json::Value = serde_json::from_str(py_pb_raw).unwrap();
    fs::write(
        &py_pol_reformatted,
        serde_json::to_vec_pretty(&pol_v).unwrap(),
    )
    .unwrap();
    fs::write(
        &py_pb_reformatted,
        serde_json::to_vec_pretty(&pb_v).unwrap(),
    )
    .unwrap();
    let py_golden_cli = std::process::Command::new(env!("CARGO_BIN_EXE_monday-bundle-sign"))
        .args([
            "compile-v3-xs-policy-bundle",
            "--mandate-bundle",
            v3_mandate_path.to_str().unwrap(),
            "--policy-bundle",
            py_pb_reformatted.to_str().unwrap(),
            "--allocator-policy",
            py_pol_reformatted.to_str().unwrap(),
            "--signing-key",
            priv_key_path.to_str().unwrap(),
            "--key-id",
            "xs-key-1",
            "--bundle-out",
            root.join("py-golden-bundle.json").to_str().unwrap(),
            "--envelope-out",
            root.join("py-golden-env.json").to_str().unwrap(),
            "--now",
            "2026-12-23T06:00:00Z",
        ])
        .output()
        .expect("run CPython golden sci-float cli");
    assert!(
        py_golden_cli.status.success(),
        "CPython scientific-float golden vector failed: {}",
        String::from_utf8_lossy(&py_golden_cli.stderr)
    );
}
