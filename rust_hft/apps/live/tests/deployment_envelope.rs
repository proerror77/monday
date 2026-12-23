#![expect(
    clippy::disallowed_methods,
    reason = "deployment envelope integration tests construct wall-clock expiry fixtures and temp dirs"
)]

use chrono::{Duration, Utc};
use ed25519_dalek::{SigningKey, VerifyingKey};
use governance::{
    deployment_scope_hash, runtime_bundle::RuntimeBundle, sign_envelope, AllowedIntentType,
    ApprovalClass, DeploymentEnvelope, RuntimeApprovalEvidence, RuntimeEnvelopePolicy,
    SignedDeploymentEnvelope,
};
use hft_live::deployment_envelope::ActivationMode;
#[cfg(feature = "formula-strategy")]
use hft_live::deployment_envelope::RuntimeFeedbackLog;
use hft_live::deployment_envelope::{
    ActivationRequest, DeploymentIntake, DeploymentReservation, RuntimeActivationAdapter,
    RuntimeAuditLog, RuntimeNonceLedger, SystemConfigActivationAdapter,
};
#[cfg(feature = "formula-strategy")]
use hft_live::runtime_attribution::RuntimeAttributionObserver;
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Default)]
struct RecordingAdapter {
    requests: Vec<ActivationRequest>,
}

impl RuntimeActivationAdapter for RecordingAdapter {
    fn activate(&mut self, request: &mut ActivationRequest) -> Result<(), String> {
        self.requests.push(request.clone());
        Ok(())
    }
}

fn directory(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "hft-live-{name}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn policy(envelope: &DeploymentEnvelope) -> RuntimeEnvelopePolicy {
    RuntimeEnvelopePolicy {
        account_id: envelope.account_id.clone(),
        venue: envelope.venue.clone(),
        allowed_instruments: envelope.instruments.clone(),
        allowed_intent_types: vec![
            AllowedIntentType::LoadFactor,
            AllowedIntentType::LoadModel,
            AllowedIntentType::StartPaper,
            AllowedIntentType::StartShadow,
            AllowedIntentType::StartLiveSmall,
        ],
        runtime_config_hash: "c".repeat(64),
        risk_policy_hash: "d".repeat(64),
        max_notional: 1_000.0,
        max_symbol_exposure: 500.0,
        max_order_size: 100.0,
        max_slippage_bps: 5.0,
        approvals: vec![RuntimeApprovalEvidence {
            approval_id: envelope.approval_signatures[0].clone(),
            approval_class: envelope.approval_class.clone(),
            subject_id: envelope.promotion_id.clone(),
            scope_hash: deployment_scope_hash(envelope).unwrap(),
            signer_id: "risk-officer-1".to_string(),
            valid_from: envelope.valid_from,
            expires_at: envelope.expires_at,
            revoked_at: None,
        }],
    }
}

fn envelope(
    now: chrono::DateTime<Utc>,
    id: &str,
    nonce: &str,
    mode: AllowedIntentType,
    approval: ApprovalClass,
) -> DeploymentEnvelope {
    let bundle = formula_bundle(now);
    DeploymentEnvelope {
        deployment_id: id.to_string(),
        asset_revision_id: bundle.candidate_id.clone(),
        promotion_id: "promotion-1".to_string(),
        promotion_manifest_hash: "a".repeat(64),
        bundle_id: bundle.bundle_id,
        bundle_hash: bundle.bundle_hash,
        runtime_config_hash: "c".repeat(64),
        risk_policy_hash: "d".repeat(64),
        account_id: "account-1".to_string(),
        venue: "binance".to_string(),
        instruments: vec!["BTCUSDT".to_string()],
        allowed_intent_types: vec![AllowedIntentType::LoadFactor, mode],
        max_notional: 1_000.0,
        max_symbol_exposure: 500.0,
        max_order_size: 100.0,
        max_slippage_bps: 5.0,
        valid_from: now - Duration::minutes(1),
        expires_at: now + Duration::minutes(10),
        nonce: nonce.to_string(),
        approval_class: approval,
        approval_signatures: vec!["approval-1".to_string()],
        payload_hash: String::new(),
    }
}

fn formula_bundle(now: chrono::DateTime<Utc>) -> RuntimeBundle {
    serde_json::from_value::<RuntimeBundle>(serde_json::json!({
        "schema_version": "monday.runtime_bundle.v1",
        "source_bundle_hash": "6".repeat(64),
        "bundle_id": "bundle-1",
        "candidate_id": "candidate-1",
        "candidate_content_hash": "1".repeat(64),
        "dataset_manifest_id": "dataset-1",
        "evaluator_version": "sealed-holdout-v5",
        "evaluation_protocol_hash": "5".repeat(64),
        "evaluator_config_hash": "3".repeat(64),
        "evaluation_metrics_hash": "4".repeat(64),
        "sealed_evaluation_hash": "2".repeat(64),
        "artifact": {
            "Formula": {
                "ast": {"Terminal": {"Field": "book_imbalance"}}
            }
        },
        "bundle_hash": "",
        "created_at": now,
    }))
    .unwrap()
    .finalize()
    .unwrap()
}

#[cfg(all(feature = "formula-strategy", feature = "binance"))]
fn cex_four_stage_bundle() -> RuntimeBundle {
    let bundle: RuntimeBundle =
        serde_json::from_str::<RuntimeBundle>(include_str!("fixtures/cex-four-stage-bundle.json"))
            .unwrap()
            .finalize()
            .unwrap();
    bundle
        .validate()
        .expect("handoff fixture must use the current runtime bundle contract");
    bundle
}

#[cfg(all(feature = "formula-strategy", feature = "binance"))]
fn bind_bundle(mut envelope: DeploymentEnvelope, bundle: &RuntimeBundle) -> DeploymentEnvelope {
    envelope.asset_revision_id = bundle.candidate_id.clone();
    envelope.bundle_id = bundle.bundle_id.clone();
    envelope.bundle_hash = bundle.bundle_hash.clone();
    envelope
}

fn onnx_bundle(
    now: chrono::DateTime<Utc>,
    uri: &str,
    byte_len: u64,
    checksum: &str,
    channels: usize,
) -> RuntimeBundle {
    serde_json::from_value::<RuntimeBundle>(serde_json::json!({
        "schema_version": "monday.runtime_bundle.v1",
        "source_bundle_hash": "8".repeat(64),
        "bundle_id": "bundle-onnx",
        "candidate_id": "candidate-onnx",
        "candidate_content_hash": "3".repeat(64),
        "dataset_manifest_id": "dataset-1",
        "evaluator_version": "onnx-fixture-v1",
        "evaluation_protocol_hash": "7".repeat(64),
        "evaluator_config_hash": "5".repeat(64),
        "evaluation_metrics_hash": "6".repeat(64),
        "sealed_evaluation_hash": "4".repeat(64),
        "artifact": {
            "Onnx": {
                "model": {
                    "artifact": {
                        "uri": uri,
                        "content_type": "application/onnx",
                        "checksum": checksum
                    },
                    "byte_len": byte_len,
                    "opset": 17,
                    "preprocessing_version": "lob-relative-price-log-size-v1",
                    "inputs": [{
                        "name": "lob",
                        "element_type": "Float32",
                        "dimensions": [1, channels, 2, 2]
                    }],
                    "output": {
                        "name": "signal",
                        "element_type": "Float32",
                        "dimensions": [1, 1]
                    }
                }
            }
        },
        "bundle_hash": "",
        "created_at": now,
    }))
    .unwrap()
    .finalize()
    .unwrap()
}

fn trusted(key: &SigningKey) -> BTreeMap<String, VerifyingKey> {
    BTreeMap::from([("key-1".to_string(), key.verifying_key())])
}

fn intake<A: RuntimeActivationAdapter>(
    signed: &SignedDeploymentEnvelope,
    keys: &BTreeMap<String, VerifyingKey>,
    policy: &RuntimeEnvelopePolicy,
    now: chrono::DateTime<Utc>,
    directory: &std::path::Path,
    adapter: &mut A,
) -> Result<ActivationRequest, hft_live::deployment_envelope::IntakeError> {
    let (request, mut reservation) = prepare_intake(signed, keys, policy, now, directory, adapter)?;
    reservation.commit_configuration(now)?;
    Ok(request)
}

fn prepare_intake<A: RuntimeActivationAdapter>(
    signed: &SignedDeploymentEnvelope,
    keys: &BTreeMap<String, VerifyingKey>,
    policy: &RuntimeEnvelopePolicy,
    now: chrono::DateTime<Utc>,
    directory: &std::path::Path,
    adapter: &mut A,
) -> Result<(ActivationRequest, DeploymentReservation), hft_live::deployment_envelope::IntakeError>
{
    let ledger = RuntimeNonceLedger::open(directory.join("nonces.jsonl")).unwrap();
    let audit = RuntimeAuditLog::open(directory.join("audit.jsonl")).unwrap();
    DeploymentIntake::new(keys, policy, false, ledger, audit, adapter).prepare(signed, now)
}

fn configured_runtime() -> runtime::SystemConfig {
    let path = std::path::PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test"),
    )
    .join("../../config/dev/binance_quotes_only.yaml");
    let builder = runtime::SystemBuilder::from_yaml(path.to_str().unwrap()).unwrap();
    let mut config = builder.config().clone();
    config.venues[0].account_id = Some("account-1".to_string());
    config.risk.global_position_limit = rust_decimal::Decimal::from(10);
    config.risk.global_notional_limit = rust_decimal::Decimal::from(2_000);
    config.risk.max_orders_per_second = 10;
    config.risk.max_daily_loss = rust_decimal::Decimal::from(100);
    config.engine.intent_max_latency_us = 1_000_000;
    config
}

#[test]
#[cfg(all(feature = "formula-strategy", feature = "binance"))]
fn accepted_paper_shadow_handoff_reaches_both_runtime_adapters() {
    let now = Utc::now();
    let key = SigningKey::from_bytes(&[7_u8; 32]);
    let trusted = trusted(&key);
    let directory = directory("accepted-handoff");
    let mut config = configured_runtime();
    let bundle = formula_bundle(now);
    let bundle_path = directory.join("bundle.json");
    let mut adapter = SystemConfigActivationAdapter::new(&mut config, bundle.clone(), &bundle_path);

    let paper = sign_envelope(
        envelope(
            now,
            "paper-1",
            "nonce-paper",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
        ),
        "key-1",
        &key,
    )
    .unwrap();
    let shadow = sign_envelope(
        envelope(
            now,
            "shadow-1",
            "nonce-shadow",
            AllowedIntentType::StartShadow,
            ApprovalClass::Shadow,
        ),
        "key-1",
        &key,
    )
    .unwrap();
    assert_eq!(
        intake(
            &paper,
            &trusted,
            &policy(&paper.envelope),
            now,
            &directory,
            &mut adapter,
        )
        .unwrap()
        .mode,
        ActivationMode::Paper
    );
    assert_eq!(
        intake(
            &shadow,
            &trusted,
            &policy(&shadow.envelope),
            now,
            &directory,
            &mut adapter,
        )
        .unwrap()
        .mode,
        ActivationMode::Shadow
    );
    assert_eq!(
        adapter.applied_modes(),
        &[ActivationMode::Paper, ActivationMode::Shadow]
    );
    drop(adapter);
    assert!(!config.quotes_only);
    assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Paper"));
    assert_eq!(config.strategies.len(), 1);
    assert_eq!(config.engine.intent_max_slippage_bps, Some(5));
    assert_eq!(
        config.engine.intent_max_order_notional,
        Some(rust_decimal::Decimal::from(500))
    );
    assert_eq!(
        config.engine.intent_max_order_quantity,
        Some(rust_decimal::Decimal::from(100))
    );
    assert_eq!(config.strategies[0].name, bundle.bundle_id);
    let runtime = runtime::SystemBuilder::new(config.clone())
        .auto_register_adapters_strict()
        .unwrap()
        .build();
    assert_eq!(
        runtime.engine.try_lock().unwrap().strategy_instance_ids(),
        vec!["bundle-1:BTCUSDT".to_string()]
    );
    let mut duplicate = config.clone();
    duplicate.strategies.push(config.strategies[0].clone());
    assert!(runtime::SystemBuilder::new(duplicate)
        .auto_register_adapters_strict()
        .is_err());
    assert_eq!(
        std::fs::read_to_string(directory.join("nonces.jsonl"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    let audit = std::fs::read_to_string(directory.join("audit.jsonl")).unwrap();
    assert_eq!(audit.lines().count(), 4);
    assert!(audit.contains("\"phase\":\"configuration\""));
    assert!(audit.contains("\"result\":\"prepared\""));
    assert!(!audit.contains("\"result\":\"activated\""));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
#[cfg(all(feature = "formula-strategy", feature = "binance"))]
fn signed_frozen_model_bundle_loads_native_parameters_and_preserves_limits() {
    use governance::runtime_bundle::{RuntimeArtifact, RuntimeFrozenStrategy};
    let now = Utc::now();
    let key = SigningKey::from_bytes(&[7_u8; 32]);
    let mut bundle = cex_four_stage_bundle();
    let RuntimeArtifact::CexFourStage { strategy } = &bundle.artifact else {
        unreachable!()
    };
    let mut execution = strategy.execution.clone();
    execution.zero_epsilon = 0.0;
    let one_way_cost_bps = execution.costs.fee_bps.max(0.0) - execution.costs.rebate_bps
        + execution.costs.latency_bps.max(0.0)
        + execution.costs.slippage_bps;
    let program = serde_json::from_value(serde_json::json!({
        "schema_version": "monday.frozen_factor_model.v1",
        "venue": "binance",
        "market": "usdm",
        "symbol": "BTCUSDT",
        "observation_frequency_millis": execution.observation_frequency_millis,
        "label_horizon_buckets": 5,
        "factors": [{"ast": {"Terminal": {"Field": "book_imbalance"}}, "negative": false}],
        "model": {"model_kind": "ridge", "intercept": 0.0, "means": [0.0], "scales": [1.0], "coefficients": [1.0]},
        "decision_policy": {"schema_version": "cex-supervised-decision-policy-v2", "round_trip_cost_multiplier": 0.0, "sizing_rule": "prediction_identity", "max_abs_position": 1.0},
        "base_costs": {"one_way_cost_bps": one_way_cost_bps, "funding_bps": execution.costs.funding_bps},
        "cross_spread": execution.costs.cross_spread
    }))
    .unwrap();
    let frozen = RuntimeFrozenStrategy {
        mission_id: strategy.mission_id.clone(),
        precommit_id: strategy.precommit_id.clone(),
        program,
        execution,
    };
    bundle.artifact = RuntimeArtifact::FrozenModel {
        strategy: Box::new(frozen),
    };
    bundle = bundle.finalize().unwrap();
    bundle.validate().unwrap();
    let directory = directory("frozen-model-handoff");
    let mut config = configured_runtime();
    config.venues[0].inst_type = Some("usdm".into());
    config.venues[0].rest = Some("https://fapi.binance.com".into());
    config.venues[0].ws_public = Some("wss://fstream.binance.com/ws".into());
    let mut grant = bind_bundle(
        envelope(
            now,
            "frozen-model",
            "nonce-frozen-model",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
        ),
        &bundle,
    );
    grant.allowed_intent_types[0] = AllowedIntentType::LoadModel;
    let signed = sign_envelope(grant, "key-1", &key).unwrap();
    let request = {
        let bundle_path = directory.join("bundle.json");
        let mut adapter =
            SystemConfigActivationAdapter::new(&mut config, bundle.clone(), &bundle_path);
        intake(
            &signed,
            &trusted(&key),
            &policy(&signed.envelope),
            now,
            &directory,
            &mut adapter,
        )
        .unwrap()
    };
    assert_eq!(
        request.artifact,
        hft_live::deployment_envelope::ActivationArtifact::FrozenModel
    );
    assert_eq!(request.market.as_deref(), Some("usdm"));
    assert_eq!(request.max_notional, 500.0);
    let runtime::StrategyParams::FrozenModel {
        program,
        max_order_notional,
        execution_contract,
    } = &config.strategies[0].params
    else {
        panic!("native model parameters missing")
    };
    assert_eq!(program.factors.len(), 1);
    assert_eq!(*max_order_notional, rust_decimal::Decimal::from(500));
    assert_eq!(execution_contract.venue, hft_core::VenueId::BINANCE_FUTURES);
    assert!(!execution_contract.cross_spread);
    assert!(config.venues[0].simulate_execution);
    assert_eq!(
        config.engine.intent_max_order_notional,
        Some(rust_decimal::Decimal::from(500))
    );
    let runtime = runtime::SystemBuilder::new(config)
        .auto_register_adapters_strict()
        .unwrap()
        .build();
    assert_eq!(
        runtime.engine.try_lock().unwrap().strategy_instance_ids(),
        vec![format!("{}:BTCUSDT", bundle.bundle_id)]
    );
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
#[cfg(all(feature = "formula-strategy", feature = "binance"))]
fn four_stage_cex_bundle_uses_formula_runtime_only_for_its_signed_scope() {
    let now = Utc::now();
    let key = SigningKey::from_bytes(&[7_u8; 32]);
    let trusted = trusted(&key);
    let directory = directory("four-stage-cex-handoff");
    let bundle = cex_four_stage_bundle();
    let bundle_path = directory.join("bundle.json");
    let mut config = configured_runtime();
    config.venues[0].inst_type = Some("usdm".to_string());
    config.venues[0].rest = Some("https://fapi.binance.com".to_string());
    config.venues[0].ws_public = Some("wss://fstream.binance.com/ws".to_string());

    for (suffix, intent, approval, expected_mode) in [
        (
            "paper",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            ActivationMode::Paper,
        ),
        (
            "shadow",
            AllowedIntentType::StartShadow,
            ApprovalClass::Shadow,
            ActivationMode::Shadow,
        ),
    ] {
        let signed = sign_envelope(
            bind_bundle(
                envelope(
                    now,
                    &format!("cex-{suffix}"),
                    &format!("nonce-cex-{suffix}"),
                    intent,
                    approval,
                ),
                &bundle,
            ),
            "key-1",
            &key,
        )
        .unwrap();
        let request = {
            let mut adapter =
                SystemConfigActivationAdapter::new(&mut config, bundle.clone(), &bundle_path);
            intake(
                &signed,
                &trusted,
                &policy(&signed.envelope),
                now,
                &directory,
                &mut adapter,
            )
            .unwrap()
        };
        assert_eq!(request.mode, expected_mode);
        assert_eq!(request.market.as_deref(), Some("usdm"));
        assert_eq!(request.max_notional, 500.0);
        let costs = request
            .cex_execution_costs
            .as_ref()
            .expect("four-stage activation must preserve sealed costs");
        assert_eq!(costs.fee_bps, 2.0);
        assert_eq!(costs.latency_bps, 0.5);
        assert_eq!(costs.funding_bps, 0.0);
    }

    assert_eq!(config.strategies.len(), 1);
    assert!(config.venues[0].simulate_execution);
    assert!(matches!(
        &config.strategies[0].strategy_type,
        runtime::StrategyType::Formula
    ));
    let runtime::StrategyParams::Formula {
        max_order_notional,
        signal_threshold,
        target_position,
        evaluation_interval_millis,
        execution_contract,
        ..
    } = &config.strategies[0].params
    else {
        panic!("four-stage bundle did not produce Formula params")
    };
    assert!(*target_position);
    assert_eq!(*max_order_notional, rust_decimal::Decimal::from(500));
    assert_eq!(signal_threshold.to_bits(), f64::EPSILON.to_bits());
    assert_eq!(*evaluation_interval_millis, Some(1_000));
    let execution_contract = execution_contract
        .as_ref()
        .expect("four-stage bundle must preserve its sealed execution contract");
    assert_eq!(execution_contract.venue, hft_core::VenueId::BINANCE_FUTURES);
    assert_eq!(
        execution_contract.venue_spec.tick_size.0,
        rust_decimal::Decimal::new(1, 1)
    );
    assert_eq!(
        execution_contract.venue_spec.lot_size.0,
        rust_decimal::Decimal::new(1, 3)
    );
    assert_eq!(
        execution_contract.venue_spec.min_notional,
        rust_decimal::Decimal::from(5)
    );
    assert!(!execution_contract.cross_spread);
    let runtime = runtime::SystemBuilder::new(config.clone())
        .auto_register_adapters_strict()
        .unwrap()
        .build();
    assert_eq!(
        runtime.engine.try_lock().unwrap().strategy_instance_ids(),
        vec![format!("{}:BTCUSDT", bundle.bundle_id)]
    );

    let signed = sign_envelope(
        bind_bundle(
            envelope(
                now,
                "cex-market-drift",
                "nonce-cex-market-drift",
                AllowedIntentType::StartPaper,
                ApprovalClass::Paper,
            ),
            &bundle,
        ),
        "key-1",
        &key,
    )
    .unwrap();
    let mut wrong_market = configured_runtime();
    wrong_market.venues[0].inst_type = Some("spot".to_string());
    let mut adapter =
        SystemConfigActivationAdapter::new(&mut wrong_market, bundle.clone(), &bundle_path);
    assert!(intake(
        &signed,
        &trusted,
        &policy(&signed.envelope),
        now,
        &directory,
        &mut adapter,
    )
    .unwrap_err()
    .to_string()
    .contains("runtime venue, market, or instrument"));
    assert!(wrong_market.strategies.is_empty());

    let signed = sign_envelope(
        bind_bundle(
            envelope(
                now,
                "cex-spot-endpoints",
                "nonce-cex-spot-endpoints",
                AllowedIntentType::StartPaper,
                ApprovalClass::Paper,
            ),
            &bundle,
        ),
        "key-1",
        &key,
    )
    .unwrap();
    let mut spot_endpoints = configured_runtime();
    spot_endpoints.venues[0].inst_type = Some("usdm".to_string());
    let mut adapter =
        SystemConfigActivationAdapter::new(&mut spot_endpoints, bundle.clone(), &bundle_path);
    assert!(intake(
        &signed,
        &trusted,
        &policy(&signed.envelope),
        now,
        &directory,
        &mut adapter,
    )
    .unwrap_err()
    .to_string()
    .contains("canonical fapi and fstream endpoints"));
    assert!(spot_endpoints.strategies.is_empty());

    let signed = sign_envelope(
        bind_bundle(
            envelope(
                now,
                "cex-live-small",
                "nonce-cex-live-small",
                AllowedIntentType::StartLiveSmall,
                ApprovalClass::HumanApprovedLiveSmall,
            ),
            &bundle,
        ),
        "key-1",
        &key,
    )
    .unwrap();
    let mut adapter = SystemConfigActivationAdapter::new(&mut config, bundle.clone(), &bundle_path);
    assert!(intake(
        &signed,
        &trusted,
        &policy(&signed.envelope),
        now,
        &directory,
        &mut adapter,
    )
    .unwrap_err()
    .to_string()
    .contains("live-small activation is disabled"));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn paper_and_shadow_require_their_exact_approval_class() {
    let now = Utc::now();
    let key = SigningKey::from_bytes(&[7_u8; 32]);
    let trusted = trusted(&key);
    let directory = directory("exact-approval-class");

    for (suffix, intent, approval) in [
        (
            "paper-with-shadow",
            AllowedIntentType::StartPaper,
            ApprovalClass::Shadow,
        ),
        (
            "shadow-with-live",
            AllowedIntentType::StartShadow,
            ApprovalClass::HumanApprovedLiveSmall,
        ),
    ] {
        let signed = sign_envelope(
            envelope(now, suffix, &format!("nonce-{suffix}"), intent, approval),
            "key-1",
            &key,
        )
        .unwrap();
        let mut adapter = RecordingAdapter::default();
        assert!(matches!(
            intake(
                &signed,
                &trusted,
                &policy(&signed.envelope),
                now,
                &directory,
                &mut adapter,
            ),
            Err(hft_live::deployment_envelope::IntakeError::ApprovalClassMismatch)
        ));
        assert!(adapter.requests.is_empty());
    }

    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
#[cfg(feature = "formula-strategy")]
async fn shadow_activation_waits_for_market_then_produces_loop_consumable_evidence() {
    use engine::dataflow::{EventIngester, IngestionConfig};
    use governance::attribution::{
        runtime_stage_is_healthy, verify_runtime_attribution_event, AttributionKind,
        AttributionMode, AttributionOutcome, RuntimeAttributionEvent,
        SignedRuntimeAttributionEvent,
    };
    use hft_core::{Symbol, VenueId};
    use ports::{BookLevel, MarketEvent, MarketSnapshot};
    use std::collections::BTreeMap;
    use tokio::sync::oneshot;

    let now = Utc::now();
    let envelope_key = SigningKey::from_bytes(&[7_u8; 32]);
    let signed = sign_envelope(
        envelope(
            now,
            "shadow-runtime-1",
            "nonce-shadow-runtime-1",
            AllowedIntentType::StartShadow,
            ApprovalClass::Shadow,
        ),
        "key-1",
        &envelope_key,
    )
    .unwrap();
    let directory = directory("shadow-runtime-evidence");
    let bundle = formula_bundle(now);
    let bundle_path = directory.join("bundle.json");
    let mut config = configured_runtime();
    let request = {
        let mut adapter =
            SystemConfigActivationAdapter::new(&mut config, bundle.clone(), &bundle_path);
        intake(
            &signed,
            &trusted(&envelope_key),
            &policy(&signed.envelope),
            now,
            &directory,
            &mut adapter,
        )
        .unwrap()
    };
    assert_eq!(request.mode, ActivationMode::Shadow);
    assert!(!config.quotes_only);
    assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Paper"));

    let (mut ingester, consumer) = EventIngester::new(IngestionConfig {
        stale_threshold_us: u64::MAX,
        ..IngestionConfig::default()
    });
    let mut system = runtime::SystemBuilder::new(config)
        .register_event_consumer(consumer)
        .register_simulated_execution_client(VenueId::BINANCE)
        .register_strategies_from_config_strict()
        .unwrap()
        .build();
    let (execution_receiver, mut diagnostic_receiver, market_reader, account_reader, notify) = {
        let engine = system.engine.lock().await;
        (
            engine.subscribe_execution_events(),
            engine.subscribe_execution_events(),
            engine.market_reader(),
            engine.account_reader(),
            engine.get_wakeup_notify(),
        )
    };
    ingester.set_engine_notify(notify);

    let feedback_key = SigningKey::from_bytes(&[13_u8; 32]);
    let feedback_path = directory.join("runtime-feedback.jsonl");
    let mut feedback_log =
        RuntimeFeedbackLog::open(&feedback_path, "runtime-feedback-1", feedback_key.clone())
            .unwrap();
    feedback_log
        .append(&RuntimeAttributionEvent {
            event_id: format!("activation:{}", request.deployment_id),
            deployment_id: request.deployment_id.clone(),
            asset_revision_id: request.asset_revision_id.clone(),
            mission_id: None,
            mode: AttributionMode::Shadow,
            outcome: AttributionOutcome::Activated,
            kind: AttributionKind::Activation,
            strategy_id: None,
            order_id: None,
            account_id: Some(request.account_id.clone()),
            venue: Some(request.venue.clone()),
            symbol: None,
            metrics: BTreeMap::new(),
            reason: None,
            observed_at: now,
        })
        .unwrap();
    let runtime_truth_reader = snapshot::SnapshotContainer::new(engine::RuntimeTruthStatus {
        reconciliation_complete: true,
        reconciliation_healthy: true,
        observed_at_us: hft_core::now_micros(),
        account_id: Some(hft_core::AccountId(request.account_id.clone())),
    })
    .reader();
    let observer = RuntimeAttributionObserver::new(
        execution_receiver,
        market_reader,
        account_reader,
        runtime_truth_reader,
        request.clone(),
        feedback_log,
        u64::MAX,
    );
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let observer_handle = tokio::spawn(observer.run(shutdown_rx));

    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let startup_events = std::fs::read_to_string(&feedback_path).unwrap();
    assert!(!startup_events
        .lines()
        .filter_map(|line| serde_json::from_str::<SignedRuntimeAttributionEvent>(line).ok())
        .any(|signed| signed.event.kind == AttributionKind::PortfolioSnapshot));

    system.start().await.unwrap();
    ingester
        .ingest(MarketEvent::Snapshot(MarketSnapshot {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: hft_core::now_micros(),
            bids: vec![BookLevel::new_unchecked(99.0, 3.0)],
            asks: vec![BookLevel::new_unchecked(100.0, 1.0)],
            sequence: 1,
            source_venue: Some(VenueId::BINANCE),
            timestamps: hft_core::MarketDataTimestamps::local_only(
                hft_core::LocalReceiveTimestamp::new(hft_core::now_micros()),
            ),

            provider_identity: None,
            is_synthetic: false,
        }))
        .unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let has_fill = std::fs::read_to_string(&feedback_path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<SignedRuntimeAttributionEvent>(line).ok())
            .any(|signed| signed.event.kind == AttributionKind::Fill);
        if has_fill {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            let statistics = system.engine.lock().await.get_statistics();
            let mut execution_events = Vec::new();
            while let Ok(event) = diagnostic_receiver.try_recv() {
                execution_events.push(event);
            }
            panic!(
                "shadow paper execution did not emit a fill: {statistics:?}; events={execution_events:?}"
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    shutdown_tx.send(()).unwrap();
    observer_handle.await.unwrap().unwrap();
    system.stop().await.unwrap();

    let trusted_feedback = BTreeMap::from([(
        "runtime-feedback-1".to_string(),
        feedback_key.verifying_key(),
    )]);
    let events = std::fs::read_to_string(&feedback_path)
        .unwrap()
        .lines()
        .map(|line| {
            let signed: SignedRuntimeAttributionEvent = serde_json::from_str(line).unwrap();
            verify_runtime_attribution_event(&signed, &trusted_feedback)
                .unwrap()
                .into_event()
        })
        .collect::<Vec<_>>();
    assert!(events
        .iter()
        .any(|event| event.kind == AttributionKind::Fill));
    assert!(events
        .iter()
        .any(|event| event.kind == AttributionKind::PortfolioSnapshot));
    assert!(runtime_stage_is_healthy(
        &events,
        &request.asset_revision_id,
        AttributionMode::Shadow,
    ));

    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
#[cfg(not(feature = "formula-strategy"))]
fn featureless_runtime_rejects_formula_strategy_startup() {
    let now = Utc::now();
    let mut config = configured_runtime();
    let bundle = formula_bundle(now);
    let bundle_path = directory("featureless").join("bundle.json");
    let mut request = ActivationRequest {
        deployment_id: "deployment-featureless".to_string(),
        asset_revision_id: bundle.candidate_id.clone(),
        promotion_id: "promotion-1".to_string(),
        bundle_id: bundle.bundle_id.clone(),
        bundle_hash: bundle.bundle_hash.clone(),
        account_id: "account-1".to_string(),
        venue: "binance".to_string(),
        market: None,
        cex_execution_costs: None,
        instruments: vec!["BTCUSDT".to_string()],
        artifact: hft_live::deployment_envelope::ActivationArtifact::Formula,
        mode: ActivationMode::Paper,
        max_notional: 1_000.0,
        max_symbol_exposure: 500.0,
        max_order_size: 100.0,
        max_slippage_bps: 5.0,
    };
    SystemConfigActivationAdapter::new(&mut config, bundle.clone(), &bundle_path)
        .activate(&mut request)
        .unwrap();

    assert!(runtime::SystemBuilder::new(config)
        .auto_register_adapters_strict()
        .is_err());
    std::fs::remove_dir_all(bundle_path.parent().unwrap()).unwrap();
}

#[test]
fn runtime_rejects_forgery_time_binding_key_and_limit_failures() {
    let now = Utc::now();
    let key = SigningKey::from_bytes(&[7_u8; 32]);
    let trusted = trusted(&key);
    let directory = directory("rejections");
    let base = envelope(
        now,
        "reject-1",
        "nonce-reject",
        AllowedIntentType::StartPaper,
        ApprovalClass::Paper,
    );
    let mut adapter = RecordingAdapter::default();
    let runtime_policy = policy(&base);

    let mut keyless = sign_envelope(base.clone(), "weak", &key).unwrap();
    let identity = format!("01{}", "00".repeat(31));
    keyless.signature_hex = format!("{identity}{}", "00".repeat(32));
    let identity_bytes: [u8; 32] = hex::decode(identity).unwrap().try_into().unwrap();
    let weak = BTreeMap::from([(
        "weak".to_string(),
        VerifyingKey::from_bytes(&identity_bytes).unwrap(),
    )]);
    assert!(intake(
        &keyless,
        &weak,
        &runtime_policy,
        now,
        &directory,
        &mut adapter
    )
    .is_err());

    let mut forged = sign_envelope(base.clone(), "key-1", &key).unwrap();
    forged.envelope.max_notional += 1.0;
    assert!(intake(
        &forged,
        &trusted,
        &runtime_policy,
        now,
        &directory,
        &mut adapter
    )
    .is_err());

    let mut invalid_signature = sign_envelope(base.clone(), "key-1", &key).unwrap();
    let replacement = if invalid_signature.signature_hex.starts_with('0') {
        "1"
    } else {
        "0"
    };
    invalid_signature
        .signature_hex
        .replace_range(0..1, replacement);
    assert!(intake(
        &invalid_signature,
        &trusted,
        &runtime_policy,
        now,
        &directory,
        &mut adapter
    )
    .is_err());

    let signed = sign_envelope(base.clone(), "key-1", &key).unwrap();
    assert!(intake(
        &signed,
        &BTreeMap::new(),
        &runtime_policy,
        now,
        &directory,
        &mut adapter
    )
    .is_err());

    let mut expired = base.clone();
    expired.valid_from = now - Duration::minutes(2);
    expired.expires_at = now - Duration::minutes(1);
    let signed = sign_envelope(expired, "key-1", &key).unwrap();
    assert!(intake(
        &signed,
        &trusted,
        &runtime_policy,
        now,
        &directory,
        &mut adapter
    )
    .is_err());

    let mut early = base.clone();
    early.valid_from = now + Duration::minutes(1);
    early.expires_at = now + Duration::minutes(2);
    let signed = sign_envelope(early, "key-1", &key).unwrap();
    assert!(intake(
        &signed,
        &trusted,
        &runtime_policy,
        now,
        &directory,
        &mut adapter
    )
    .is_err());

    for mutation in 0..5 {
        let mut changed = base.clone();
        changed.nonce = format!("nonce-binding-{mutation}");
        match mutation {
            0 => changed.account_id = "wrong-account".to_string(),
            1 => changed.venue = "wrong-venue".to_string(),
            2 => changed.runtime_config_hash = "e".repeat(64),
            3 => changed.risk_policy_hash = "f".repeat(64),
            _ => changed.max_order_size = runtime_policy.max_order_size + 1.0,
        }
        let signed = sign_envelope(changed, "key-1", &key).unwrap();
        assert!(intake(
            &signed,
            &trusted,
            &runtime_policy,
            now,
            &directory,
            &mut adapter
        )
        .is_err());
    }
    assert!(adapter.requests.is_empty());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn runtime_rejects_a_valid_envelope_without_exact_operator_approval_evidence() {
    let now = Utc::now();
    let key = SigningKey::from_bytes(&[7_u8; 32]);
    let signed = sign_envelope(
        envelope(
            now,
            "approval-rejection",
            "nonce-approval-rejection",
            AllowedIntentType::StartShadow,
            ApprovalClass::Shadow,
        ),
        "key-1",
        &key,
    )
    .unwrap();
    let trusted = trusted(&key);
    let directory = directory("approval-rejection");

    for mutation in 0..5 {
        let mut runtime_policy = policy(&signed.envelope);
        match mutation {
            0 => runtime_policy.approvals.clear(),
            1 => runtime_policy.approvals[0].approval_class = ApprovalClass::Paper,
            2 => runtime_policy.approvals[0].subject_id = "promotion-forged".to_string(),
            3 => runtime_policy.approvals[0].scope_hash = "f".repeat(64),
            _ => runtime_policy.approvals[0].revoked_at = Some(now),
        }
        let mut adapter = RecordingAdapter::default();
        let error = intake(
            &signed,
            &trusted,
            &runtime_policy,
            now,
            &directory,
            &mut adapter,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("approval evidence"));
        assert!(adapter.requests.is_empty());
    }

    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn nonce_replay_is_rejected_after_ledger_restart() {
    let now = Utc::now();
    let key = SigningKey::from_bytes(&[7_u8; 32]);
    let trusted = trusted(&key);
    let directory = directory("nonce-restart");
    let signed = sign_envelope(
        envelope(
            now,
            "paper-replay",
            "nonce-replay",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
        ),
        "key-1",
        &key,
    )
    .unwrap();
    let mut adapter = RecordingAdapter::default();
    let runtime_policy = policy(&signed.envelope);
    intake(
        &signed,
        &trusted,
        &runtime_policy,
        now,
        &directory,
        &mut adapter,
    )
    .unwrap();
    assert!(intake(
        &signed,
        &trusted,
        &runtime_policy,
        now,
        &directory,
        &mut adapter
    )
    .is_err());
    assert_eq!(adapter.requests.len(), 1);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn concurrent_startups_serialize_nonce_reservation_and_recheck_the_ledger() {
    let now = Utc::now();
    let key = SigningKey::from_bytes(&[7_u8; 32]);
    let trusted = trusted(&key);
    let directory = directory("nonce-concurrent");
    let signed = sign_envelope(
        envelope(
            now,
            "paper-concurrent",
            "nonce-concurrent",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
        ),
        "key-1",
        &key,
    )
    .unwrap();
    let mut first_adapter = RecordingAdapter::default();
    let (_, mut first_reservation) = prepare_intake(
        &signed,
        &trusted,
        &policy(&signed.envelope),
        now,
        &directory,
        &mut first_adapter,
    )
    .unwrap();

    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let second_directory = directory.clone();
    let second_signed = signed.clone();
    let second_trusted = trusted.clone();
    let handle = std::thread::spawn(move || {
        let mut adapter = RecordingAdapter::default();
        started_tx.send(()).unwrap();
        let result = prepare_intake(
            &second_signed,
            &second_trusted,
            &policy(&second_signed.envelope),
            now,
            &second_directory,
            &mut adapter,
        );
        result_tx.send(result.is_err()).unwrap();
    });
    started_rx.recv().unwrap();
    assert!(result_rx
        .recv_timeout(std::time::Duration::from_millis(50))
        .is_err());

    first_reservation.commit_configuration(now).unwrap();
    drop(first_reservation);
    assert!(result_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap());
    handle.join().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn live_small_polymarket_formula_activation_remains_fail_closed() {
    let now = Utc::now();
    let key = SigningKey::from_bytes(&[7_u8; 32]);
    let trusted = trusted(&key);
    let directory = directory("live-small-disabled");
    let mut unsigned = envelope(
        now,
        "live-small-1",
        "nonce-live-small",
        AllowedIntentType::StartLiveSmall,
        ApprovalClass::HumanApprovedLiveSmall,
    );
    unsigned.venue = "polymarket-main".to_string();
    unsigned.instruments = vec!["123456789".to_string()];
    let signed = sign_envelope(unsigned, "key-1", &key).unwrap();
    let mut config = configured_runtime();
    config.venues[0].name = "polymarket-main".to_string();
    config.venues[0].venue_type = runtime::VenueType::Polymarket;
    config.venues[0].symbol_catalog[0].0 = "123456789@POLYMARKET".to_string();
    let bundle = formula_bundle(now);
    let bundle_path = directory.join("bundle.json");
    let mut adapter = SystemConfigActivationAdapter::new(&mut config, bundle.clone(), &bundle_path);
    let error = intake(
        &signed,
        &trusted,
        &policy(&signed.envelope),
        now,
        &directory,
        &mut adapter,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("live-small activation is disabled"));
    drop(adapter);
    assert!(config.quotes_only);
    assert_eq!(config.venues[0].execution_mode, None);
    assert!(config.strategies.is_empty());
    assert!(!RuntimeNonceLedger::open(directory.join("nonces.jsonl"))
        .unwrap()
        .contains("nonce-live-small"));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn deployment_slippage_requires_a_finite_integer_bps() {
    let now = Utc::now();
    let bundle = formula_bundle(now);
    let directory = directory("slippage-bps-validation");
    let bundle_path = directory.join("bundle.json");

    for value in [0.0, 1.5, 10_001.0, f64::INFINITY, f64::NAN] {
        let mut config = configured_runtime();
        let mut request = ActivationRequest {
            deployment_id: "slippage-validation".to_string(),
            asset_revision_id: bundle.candidate_id.clone(),
            promotion_id: "promotion-1".to_string(),
            bundle_id: bundle.bundle_id.clone(),
            bundle_hash: bundle.bundle_hash.clone(),
            account_id: "account-1".to_string(),
            venue: "binance".to_string(),
            market: None,
            cex_execution_costs: None,
            instruments: vec!["BTCUSDT".to_string()],
            artifact: hft_live::deployment_envelope::ActivationArtifact::Formula,
            mode: ActivationMode::Paper,
            max_notional: 1_000.0,
            max_symbol_exposure: 500.0,
            max_order_size: 100.0,
            max_slippage_bps: value,
        };
        let error = SystemConfigActivationAdapter::new(&mut config, bundle.clone(), &bundle_path)
            .activate(&mut request)
            .unwrap_err();
        assert!(error.contains("finite integer in 1..=10000"));
        assert_eq!(config.engine.intent_max_slippage_bps, None);
        assert_eq!(config.engine.intent_max_order_notional, None);
        assert_eq!(config.engine.intent_max_order_quantity, None);
    }

    for value in [1.0, 10_000.0] {
        let mut config = configured_runtime();
        let mut request = ActivationRequest {
            deployment_id: "slippage-boundary".to_string(),
            asset_revision_id: bundle.candidate_id.clone(),
            promotion_id: "promotion-1".to_string(),
            bundle_id: bundle.bundle_id.clone(),
            bundle_hash: bundle.bundle_hash.clone(),
            account_id: "account-1".to_string(),
            venue: "binance".to_string(),
            market: None,
            cex_execution_costs: None,
            instruments: vec!["BTCUSDT".to_string()],
            artifact: hft_live::deployment_envelope::ActivationArtifact::Formula,
            mode: ActivationMode::Paper,
            max_notional: 1_000.0,
            max_symbol_exposure: 500.0,
            max_order_size: 100.0,
            max_slippage_bps: value,
        };
        SystemConfigActivationAdapter::new(&mut config, bundle.clone(), &bundle_path)
            .activate(&mut request)
            .expect("inclusive slippage boundary");
        assert_eq!(config.engine.intent_max_slippage_bps, Some(value as i32));
        assert_eq!(
            config.engine.intent_max_order_notional,
            Some(rust_decimal::Decimal::from(500))
        );
        assert_eq!(
            config.engine.intent_max_order_quantity,
            Some(rust_decimal::Decimal::from(100))
        );
    }

    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn onnx_handoff_is_fail_closed_rejected_before_runtime_build() {
    use sha2::{Digest, Sha256};

    let now = Utc::now();
    let key = SigningKey::from_bytes(&[7_u8; 32]);
    let trusted = trusted(&key);
    let directory = directory("onnx-retired");
    let model_path = directory.join("model.onnx");
    let bytes = b"retired onnx payload";
    std::fs::write(&model_path, bytes).unwrap();
    let checksum = hex::encode(Sha256::digest(bytes));
    let runtime_bundle = onnx_bundle(now, "model.onnx", bytes.len() as u64, &checksum, 4);
    let bundle = &runtime_bundle;
    assert!(matches!(
        runtime_bundle.artifact,
        governance::runtime_bundle::RuntimeArtifact::Onnx { .. }
    ));

    for (suffix, artifact_intent) in [
        ("load-model", AllowedIntentType::LoadModel),
        ("load-factor", AllowedIntentType::LoadFactor),
    ] {
        let mut unsigned = envelope(
            now,
            &format!("onnx-retired-{suffix}"),
            &format!("nonce-onnx-retired-{suffix}"),
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
        );
        unsigned.asset_revision_id = bundle.candidate_id.clone();
        unsigned.bundle_id = bundle.bundle_id.clone();
        unsigned.bundle_hash = runtime_bundle.bundle_hash.clone();
        unsigned.allowed_intent_types = vec![artifact_intent, AllowedIntentType::StartPaper];
        let signed = sign_envelope(unsigned, "key-1", &key).unwrap();
        let mut config = configured_runtime();
        let bundle_path = directory.join(format!("bundle-{suffix}.json"));
        let mut adapter =
            SystemConfigActivationAdapter::new(&mut config, runtime_bundle.clone(), &bundle_path);

        let error = intake(
            &signed,
            &trusted,
            &policy(&signed.envelope),
            now,
            &directory,
            &mut adapter,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("ONNX runtime activation is retired"),
            "unexpected rejection error: {error}"
        );
        drop(adapter);
        assert!(config.strategies.is_empty());
        assert!(!RuntimeNonceLedger::open(directory.join("nonces.jsonl"))
            .unwrap()
            .contains(&format!("nonce-onnx-retired-{suffix}")));
    }

    let audit = std::fs::read_to_string(directory.join("audit.jsonl")).unwrap();
    assert!(audit.contains("\"phase\":\"configuration\""));
    assert!(audit.contains("\"result\":\"failed\""));
    assert!(!audit.contains("\"result\":\"committed\""));

    std::fs::remove_dir_all(directory).unwrap();
}

fn xs_policy_bundle_fixture(now: chrono::DateTime<Utc>, symbols: &[&str]) -> RuntimeBundle {
    let precisions: Vec<serde_json::Value> = symbols
        .iter()
        .map(|s| {
            serde_json::json!({
                "symbol": s,
                "tick_size": 0.01,
                "qty_step": 0.001,
                "min_order_qty": 0.001,
                "min_notional_value": 5.0
            })
        })
        .collect();
    serde_json::from_value::<RuntimeBundle>(serde_json::json!({
        "schema_version": "monday.runtime_bundle.v1",
        "source_bundle_hash": "7".repeat(64),
        "bundle_id": "bundle-xs-policy-r28",
        "candidate_id": "candidate-xs-policy-r28",
        "candidate_content_hash": "8".repeat(64),
        "dataset_manifest_id": "dataset-r28-183d",
        "evaluator_version": "purged-walk-forward-v2",
        "evaluation_protocol_hash": "5".repeat(64),
        "evaluator_config_hash": "3".repeat(64),
        "evaluation_metrics_hash": "4".repeat(64),
        "sealed_evaluation_hash": "2".repeat(64),
        "artifact": {
            "XsPolicy": {
                "strategy": {
                    "study_id": "r28-xs-ridge-cv",
                    "precommit_id": "bybit-xs-policy-precommit:r28-xs-ridge-cv",
                    "venue": "bybit",
                    "market": "linear",
                    "symbols": symbols,
                    "symbol_precisions": precisions,
                    "starting_balance_usd": 1000.0,
                    "cross_spread": false,
                    "policy": {
                        "schema_version": "monday.xs_allocator_policy.v1",
                        "policy_id": "r28-arm0b-purged-cv-ridge",
                        "policy_sha256": "9".repeat(64),
                        "feature_names": ["cs_ret_1h", "cs_ret_4h", "cs_ret_12h", "cs_ret_72h", "spread_bps"],
                        "horizons_hours": [4, 12, 24],
                        "horizon_blend_weights": [0.0, 0.4, 0.6],
                        "linear_weights": [
                            [0.2, 0.5, 0.8],
                            [0.3, 0.7, 1.1],
                            [0.4, 0.9, 1.4],
                            [0.1, 0.4, 0.6],
                            [-0.1, -0.2, -0.3]
                        ],
                        "calibrator": {
                            "effective_slope_step_bps": 1.25,
                            "residual_mad_bps": 14.0,
                            "max_abs_mu_bps": 200.0,
                            "funding_already_deducted_in_target": true
                        },
                        "optimizer": {
                            "rebalance_interval_millis": 28800000,
                            "one_way_cost_bps": 3.0,
                            "risk_aversion": 0.0025,
                            "uncertainty_aversion": 0.25,
                            "turnover_amortization": 0.5,
                            "max_symbol_weight": 0.12,
                            "max_gross_leverage": 1.0,
                            "no_trade_deadband": 0.002
                        }
                    }
                }
            }
        },
        "bundle_hash": "",
        "created_at": now,
    }))
    .unwrap()
    .finalize()
    .unwrap()
}

#[test]
fn xs_allocator_policy_multi_symbol_bybit_shadow_activates_and_blocks_live_small_or_mixed_intents()
{
    let now = Utc::now();
    let key = SigningKey::from_bytes(&[9_u8; 32]);
    let trusted = trusted(&key);
    let directory = directory("xs-allocator-shadow");
    let symbols_36 = [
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
    let bundle = xs_policy_bundle_fixture(now, &symbols_36);

    let mut config = configured_runtime();
    config.venues[0].name = "bybit".to_string();
    config.venues[0].account_id = Some("account-bybit-shadow".to_string());
    config.venues[0].venue_type = runtime::VenueType::Bybit;
    config.venues[0].inst_type = Some("linear".to_string());
    config.venues[0].rest = Some("https://api.bybit.com".to_string());
    config.venues[0].ws_public = Some("wss://stream.bybit.com/v5/public/linear".to_string());
    config.venues[0].symbol_catalog = symbols_36
        .iter()
        .map(|s| serde_json::from_value(serde_json::json!(format!("{s}@BYBIT_LINEAR"))).unwrap())
        .collect();

    let mut unsigned = envelope(
        now,
        "deploy-xs-r28-shadow",
        "nonce-xs-r28-shadow-1",
        AllowedIntentType::StartShadow,
        ApprovalClass::Shadow,
    );
    unsigned.asset_revision_id = bundle.candidate_id.clone();
    unsigned.bundle_id = bundle.bundle_id.clone();
    unsigned.bundle_hash = bundle.bundle_hash.clone();
    unsigned.account_id = "account-bybit-shadow".to_string();
    unsigned.venue = "bybit".to_string();
    unsigned.instruments = symbols_36.iter().map(|s| (*s).to_string()).collect();
    unsigned.allowed_intent_types = vec![
        AllowedIntentType::LoadAllocatorPolicy,
        AllowedIntentType::StartShadow,
    ];
    let mut xs_policy = policy(&unsigned);
    xs_policy.allowed_intent_types = vec![
        AllowedIntentType::LoadAllocatorPolicy,
        AllowedIntentType::LoadModel,
        AllowedIntentType::StartPaper,
        AllowedIntentType::StartShadow,
        AllowedIntentType::StartLiveSmall,
    ];

    let signed = sign_envelope(unsigned.clone(), "key-1", &key).unwrap();
    let bundle_path = directory.join("xs-bundle.json");
    let mut active_config = config.clone();
    let mut adapter =
        SystemConfigActivationAdapter::new(&mut active_config, bundle.clone(), &bundle_path);
    let request = intake(&signed, &trusted, &xs_policy, now, &directory, &mut adapter).unwrap();

    assert_eq!(
        request.artifact,
        hft_live::deployment_envelope::ActivationArtifact::XsPolicy
    );
    assert_eq!(request.mode, ActivationMode::Shadow);
    assert_eq!(request.market.as_deref(), Some("linear"));
    assert_eq!(active_config.strategies.len(), 1);
    assert!(matches!(
        active_config.strategies[0].strategy_type,
        runtime::StrategyType::XsPolicy
    ));
    assert!(matches!(
        &active_config.strategies[0].params,
        runtime::StrategyParams::XsPolicy {
            max_portfolio_notional: Some(cap),
            max_order_quantity: Some(qty_cap),
            ..
        } if *cap == active_config.risk.global_notional_limit
            && *qty_cap > rust_decimal::Decimal::ZERO
    ));
    assert!(active_config.venues[0].simulate_execution);
    let data_map = active_config.venues[0]
        .data_config
        .as_ref()
        .and_then(serde_yaml::Value::as_mapping)
        .expect("bybit data_config mapping");
    assert_eq!(
        data_map
            .get(serde_yaml::Value::String("subscribe_tickers".to_string()))
            .and_then(serde_yaml::Value::as_bool),
        Some(true),
        "Bybit Linear XsPolicy activation must enable subscribe_tickers for live OI/funding/premium TickerMeta"
    );
    assert_eq!(
        data_map
            .get(serde_yaml::Value::String(
                "warmup_kline_1m_bars".to_string()
            ))
            .and_then(serde_yaml::Value::as_u64),
        Some(4325),
        "72h cross-sectional XsPolicy activation defaults to 4325 1m warmup bars"
    );

    // 1b. Policies requesting `ts_r28_*` (168h TS z-score) automatically scale warmup to 14405 bars (or 20165 with 168h return)
    let mut ts_bundle_val = serde_json::to_value(&bundle).unwrap();
    ts_bundle_val["artifact"]["XsPolicy"]["strategy"]["policy"]["feature_names"] =
        serde_json::json!([
            "ts_r28_ret_4h",
            "ts_r28_rv_12h",
            "ts_r28_log_tv24",
            "cs_ret_72h",
            "spread_bps"
        ]);
    ts_bundle_val["bundle_hash"] = serde_json::Value::String(String::new());
    let ts_bundle = serde_json::from_value::<RuntimeBundle>(ts_bundle_val)
        .unwrap()
        .finalize()
        .unwrap();
    let mut ts_unsigned = unsigned.clone();
    ts_unsigned.deployment_id = "deploy-xs-r28-ts-shadow".to_string();
    ts_unsigned.nonce = "nonce-xs-r28-ts-shadow".to_string();
    ts_unsigned.bundle_hash = ts_bundle.bundle_hash.clone();
    let signed_ts = sign_envelope(ts_unsigned, "key-1", &key).unwrap();
    let ts_bundle_path = directory.join("xs-ts-bundle.json");
    let mut ts_cfg = config.clone();
    let mut ts_adapter =
        SystemConfigActivationAdapter::new(&mut ts_cfg, ts_bundle, &ts_bundle_path);
    intake(
        &signed_ts,
        &trusted,
        &xs_policy,
        now,
        &directory,
        &mut ts_adapter,
    )
    .unwrap();
    let ts_warmup = ts_cfg.venues[0]
        .data_config
        .as_ref()
        .and_then(serde_yaml::Value::as_mapping)
        .and_then(|m| {
            m.get(serde_yaml::Value::String(
                "warmup_kline_1m_bars".to_string(),
            ))
        })
        .and_then(serde_yaml::Value::as_u64);
    assert_eq!(
        ts_warmup,
        Some(14_405),
        "ts_r28_* policies must warm up 14405 1m bars (72h raw lookback + 168h hourly factor snapshots)"
    );
    let exec_map = active_config.venues[0]
        .execution_config
        .as_ref()
        .and_then(serde_yaml::Value::as_mapping)
        .expect("trade_through execution_config mapping");
    assert_eq!(
        exec_map
            .get(serde_yaml::Value::String("simulation_mode".to_string()))
            .and_then(serde_yaml::Value::as_str),
        Some("trade_through")
    );
    let tt_cfg = serde_yaml::from_value::<runtime::TradeThroughPaperConfig>(
        exec_map
            .get(serde_yaml::Value::String("trade_through".to_string()))
            .expect("trade_through config")
            .clone(),
    )
    .expect("valid TradeThroughPaperConfig");
    assert!(tt_cfg.post_only_reject_on_cross);
    assert!(tt_cfg.strict_trade_through);
    assert_eq!(tt_cfg.symbol_qty_steps.len(), 36);
    assert_eq!(
        active_config.risk.starting_balance,
        Some(rust_decimal::Decimal::from(1000))
    );

    // 2. Ambiguous mixed artifact intents ([LoadModel, LoadAllocatorPolicy, StartShadow]) fail closed
    let mut mixed = unsigned.clone();
    mixed.deployment_id = "deploy-xs-mixed".to_string();
    mixed.nonce = "nonce-xs-mixed".to_string();
    mixed.allowed_intent_types = vec![
        AllowedIntentType::LoadModel,
        AllowedIntentType::LoadAllocatorPolicy,
        AllowedIntentType::StartShadow,
    ];
    let mut mixed_policy = policy(&mixed);
    mixed_policy.allowed_intent_types = xs_policy.allowed_intent_types.clone();
    let signed_mixed = sign_envelope(mixed, "key-1", &key).unwrap();
    let mut mixed_cfg = config.clone();
    let mut mixed_adapter =
        SystemConfigActivationAdapter::new(&mut mixed_cfg, bundle.clone(), &bundle_path);
    let mixed_err = intake(
        &signed_mixed,
        &trusted,
        &mixed_policy,
        now,
        &directory,
        &mut mixed_adapter,
    )
    .unwrap_err();
    assert!(matches!(
        mixed_err,
        hft_live::deployment_envelope::IntakeError::InvalidArtifactIntent
    ));

    // 3. LiveSmall activation of XsPolicy fails closed
    let mut live_small = unsigned;
    live_small.deployment_id = "deploy-xs-livesmall".to_string();
    live_small.nonce = "nonce-xs-livesmall".to_string();
    live_small.approval_class = ApprovalClass::HumanApprovedLiveSmall;
    live_small.allowed_intent_types = vec![
        AllowedIntentType::LoadAllocatorPolicy,
        AllowedIntentType::StartLiveSmall,
    ];
    let mut live_policy = policy(&live_small);
    live_policy.allowed_intent_types = xs_policy.allowed_intent_types;
    let signed_live = sign_envelope(live_small, "key-1", &key).unwrap();
    let mut live_cfg = config;
    let mut live_adapter = SystemConfigActivationAdapter::new(&mut live_cfg, bundle, &bundle_path);
    let live_err = intake(
        &signed_live,
        &trusted,
        &live_policy,
        now,
        &directory,
        &mut live_adapter,
    )
    .unwrap_err()
    .to_string();
    assert!(
        live_err.contains("live-small activation is disabled"),
        "unexpected LiveSmall rejection: {live_err}"
    );

    std::fs::remove_dir_all(directory).unwrap();
}
