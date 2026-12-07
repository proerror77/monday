#![forbid(unsafe_code)]

use chrono::{DateTime, Utc};
use hft_foundry_seam::bundle_sign::{
    generate_keypair, seal_runtime_bundle, sign_deployment_envelope_file,
    verify_bundle_attestation, verify_deployment_envelope_file, PolicyFileDocument,
    RuntimeBundleAttestation, VerifyEnvelopeRequest,
};
use hft_foundry_seam::exporter::load_trusted_verifying_keys;
use hft_governance_contracts::runtime_bundle::RuntimeBundle;
use hft_governance_contracts::{
    deployment_scope_hash, verify_envelope, AllowedIntentType, ApprovalClass, DeploymentEnvelope,
    RuntimeApprovalEvidence, RuntimeEnvelopePolicy, SignedDeploymentEnvelope,
};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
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
        allowed_intent_types: vec![
            AllowedIntentType::LoadFactor,
            AllowedIntentType::StartPaper,
        ],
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
        allowed_intent_types: vec![
            AllowedIntentType::LoadFactor,
            AllowedIntentType::StartPaper,
        ],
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
        allowed_intent_types: vec![
            AllowedIntentType::LoadFactor,
            AllowedIntentType::StartPaper,
        ],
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
    assert!(bundle_dir.join("infrastructure.json").is_file());

    // 3. monday-executor --help
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_monday-executor"))
        .arg("--help")
        .status()
        .expect("run monday-executor --help");
    assert!(status.success());
}
