#![forbid(unsafe_code)]

use chrono::{DateTime, Duration, Utc};
use ed25519_dalek::{SigningKey, VerifyingKey};
use flate2::read::GzDecoder;
use governance::{
    deployment_scope_hash,
    runtime_bundle::{
        RuntimeArtifact, RuntimeBundle, RuntimeDualDepthRoutingPolicy, RuntimeGbdtWickStrategy,
        RuntimeMicroToxicityGuard, RuntimeRegimeSizingPolicy, RuntimeSymbolPrecision,
    },
    sign_envelope, AllowedIntentType, ApprovalClass, DeploymentEnvelope, GovernanceError,
    RuntimeApprovalEvidence, RuntimeEnvelopePolicy, SignedDeploymentEnvelope,
};
use hft_live::deployment_envelope::{
    resolve_sentinel_drawdown_thresholds, ActivationArtifact, ActivationMode, ActivationRequest,
    DeploymentIntake, IntakeError, RuntimeAuditLog, RuntimeNonceLedger,
    SystemConfigActivationAdapter,
};
use hft_model_runtime::gbdt::LightGbmEnsembleV1;
use hft_model_runtime::micro_transformer::{MicroToxicityMode, MicroTransformer30s2mV1};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use tempfile::tempdir;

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

fn ts(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .expect("valid rfc3339")
        .with_timezone(&Utc)
}

fn load_committed_strategy_b_model() -> LightGbmEnsembleV1 {
    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test");
    let path = Path::new(&manifest_dir)
        .join("../../shared/model-runtime/tests/fixtures/strategy_b_gbdt_v2.json.gz");
    let file = std::fs::File::open(path).expect("open committed strategy_b_gbdt_v2.json.gz");
    let mut decoder = GzDecoder::new(file);
    let mut raw = String::new();
    decoder
        .read_to_string(&mut raw)
        .expect("decompress strategy_b_gbdt_v2.json.gz");
    LightGbmEnsembleV1::from_strategy_b_model_json(&raw).expect("parse committed LightGBM model")
}

fn symbols_36() -> Vec<String> {
    STRATEGY_B_36_SYMBOLS
        .iter()
        .map(|symbol| (*symbol).to_string())
        .collect()
}

fn gbdt_wick_strategy() -> RuntimeGbdtWickStrategy {
    let symbols = symbols_36();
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
    RuntimeGbdtWickStrategy {
        mission_id: "strategy-b-v2-paper-soak".to_string(),
        precommit_id: "bybit-gbdt-wick-precommit:strategy-b-v2-paper-soak".to_string(),
        model: load_committed_strategy_b_model(),
        venue: "bybit".to_string(),
        market: "linear".to_string(),
        symbols,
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
    }
}

fn load_committed_micro_transformer_model() -> MicroTransformer30s2mV1 {
    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test");
    let path = Path::new(&manifest_dir)
        .join("../../shared/model-runtime/tests/fixtures/micro_transformer_r29_s42.json.gz");
    let file = std::fs::File::open(path).expect("open committed micro_transformer_r29_s42.json.gz");
    let mut decoder = GzDecoder::new(file);
    let mut raw = String::new();
    decoder
        .read_to_string(&mut raw)
        .expect("decompress micro_transformer_r29_s42.json.gz");
    MicroTransformer30s2mV1::from_json(&raw).expect("parse committed MicroTransformer30s2m model")
}

fn gbdt_wick_bundle(now: DateTime<Utc>) -> RuntimeBundle {
    RuntimeBundle {
        schema_version: "monday.runtime_bundle.v1".to_string(),
        source_bundle_hash: "a".repeat(64),
        bundle_id: "bundle-strategy-b-v2".to_string(),
        candidate_id: "sv:strategy-b-gbdt-v2".to_string(),
        candidate_content_hash: "b".repeat(64),
        dataset_manifest_id: hft_model_runtime::ManifestId::new("ds-bybit-linear-202612").unwrap(),
        evaluator_version: "sealed-holdout-v5".to_string(),
        evaluation_protocol_hash: "c".repeat(64),
        evaluator_config_hash: "d".repeat(64),
        evaluation_metrics_hash: "e".repeat(64),
        sealed_evaluation_hash: "f".repeat(64),
        artifact: RuntimeArtifact::GbdtWick {
            strategy: Box::new(gbdt_wick_strategy()),
        },
        bundle_hash: String::new(),
        created_at: now,
    }
    .finalize()
    .expect("valid gbdt wick bundle finalizes")
}

fn bybit_linear_runtime_config() -> runtime::SystemConfig {
    let catalog = STRATEGY_B_36_SYMBOLS
        .iter()
        .map(|symbol| format!("{symbol}@BYBIT_LINEAR"))
        .collect::<Vec<_>>();
    let mut config: runtime::SystemConfig = serde_json::from_value(serde_json::json!({
        "engine": {},
        "venues": [{
            "name": "bybit",
            "account_id": "bybit_linear_paper",
            "venue_type": "Bybit",
            "ws_public": "wss://stream.bybit.com/v5/public/linear",
            "ws_private": null,
            "rest": "https://api.bybit.com",
            "api_key": null,
            "secret": null,
            "passphrase": null,
            "execution_mode": "Paper",
            "capabilities": {
                "ws_order_placement": false,
                "snapshot_crc": false,
                "all_in_one_topics": false,
                "private_ws_heartbeat": false
            },
            "inst_type": "linear",
            "simulate_execution": false,
            "symbol_catalog": catalog
        }],
        "strategies": [],
        "risk": {
            "risk_type": "Enhanced",
            "global_position_limit": "100000",
            "global_notional_limit": "2000",
            "max_orders_per_second": 20,
            "staleness_threshold_us": 10000000,
            "max_daily_loss": "500"
        },
        "quotes_only": true,
        "router": null,
        "infra": null
    }))
    .expect("valid bybit linear SystemConfig");
    config.engine.intent_max_latency_us = 1_000_000;
    config
}

fn envelope_for(
    now: DateTime<Utc>,
    bundle: &RuntimeBundle,
    deployment_id: &str,
    nonce: &str,
    mode: AllowedIntentType,
    approval_class: ApprovalClass,
    instruments: Vec<String>,
) -> DeploymentEnvelope {
    DeploymentEnvelope {
        deployment_id: deployment_id.to_string(),
        asset_revision_id: bundle.candidate_id.clone(),
        promotion_id: "promo-strategy-b-v2".to_string(),
        promotion_manifest_hash: "1".repeat(64),
        bundle_id: bundle.bundle_id.clone(),
        bundle_hash: bundle.bundle_hash.clone(),
        runtime_config_hash: "2".repeat(64),
        risk_policy_hash: "3".repeat(64),
        account_id: "bybit_linear_paper".to_string(),
        venue: "bybit".to_string(),
        instruments,
        allowed_intent_types: vec![AllowedIntentType::LoadModel, mode],
        max_notional: 1_000.0,
        max_symbol_exposure: 250.0,
        max_order_size: 100_000.0,
        max_slippage_bps: 250.0,
        valid_from: now - Duration::minutes(1),
        expires_at: now + Duration::minutes(30),
        nonce: nonce.to_string(),
        approval_class,
        approval_signatures: vec!["approval-gbdt-1".to_string()],
        payload_hash: String::new(),
    }
}

fn policy_for(envelope: &DeploymentEnvelope) -> RuntimeEnvelopePolicy {
    RuntimeEnvelopePolicy {
        account_id: envelope.account_id.clone(),
        venue: envelope.venue.clone(),
        allowed_instruments: envelope.instruments.clone(),
        allowed_intent_types: vec![
            AllowedIntentType::LoadModel,
            AllowedIntentType::StartPaper,
            AllowedIntentType::StartShadow,
            AllowedIntentType::StartLiveSmall,
        ],
        runtime_config_hash: envelope.runtime_config_hash.clone(),
        risk_policy_hash: envelope.risk_policy_hash.clone(),
        max_notional: 2_000.0,
        max_symbol_exposure: 500.0,
        max_order_size: 200_000.0,
        max_slippage_bps: 500.0,
        approvals: vec![RuntimeApprovalEvidence {
            approval_id: envelope.approval_signatures[0].clone(),
            approval_class: envelope.approval_class.clone(),
            subject_id: envelope.promotion_id.clone(),
            scope_hash: deployment_scope_hash(envelope).expect("scope hash"),
            signer_id: "risk-officer-1".to_string(),
            valid_from: envelope.valid_from,
            expires_at: envelope.expires_at,
            revoked_at: None,
        }],
    }
}

fn trusted_keys(key: &SigningKey) -> BTreeMap<String, VerifyingKey> {
    BTreeMap::from([("deploy-key-1".to_string(), key.verifying_key())])
}

fn run_intake(
    signed: &SignedDeploymentEnvelope,
    keys: &BTreeMap<String, VerifyingKey>,
    policy: &RuntimeEnvelopePolicy,
    now: DateTime<Utc>,
    dir: &Path,
    config: &mut runtime::SystemConfig,
    bundle: RuntimeBundle,
) -> Result<ActivationRequest, IntakeError> {
    let bundle_path = dir.join("bundle.json");
    let ledger = RuntimeNonceLedger::open(dir.join("nonces.jsonl")).expect("open nonce ledger");
    let audit = RuntimeAuditLog::open(dir.join("audit.jsonl")).expect("open audit log");
    let mut adapter = SystemConfigActivationAdapter::new(config, bundle, &bundle_path);
    let (request, mut reservation) =
        DeploymentIntake::new(keys, policy, false, ledger, audit, &mut adapter)
            .prepare(signed, now)?;
    reservation.commit_configuration(now)?;
    Ok(request)
}

#[test]
fn gbdt_wick_paper_and_shadow_signed_intake_roundtrip_wires_full_runtime_contract() {
    let now = ts("2026-12-08T12:00:00Z");
    let key = SigningKey::from_bytes(&[19_u8; 32]);
    let keys = trusted_keys(&key);
    let state_dir = tempdir().unwrap();
    let mut bundle = gbdt_wick_bundle(now);
    if let RuntimeArtifact::GbdtWick { strategy } = &mut bundle.artifact {
        strategy.state_path = Some(
            state_dir
                .path()
                .join("state.json")
                .to_string_lossy()
                .into_owned(),
        );
    }
    let bundle = bundle.finalize().unwrap();

    for (mode_intent, approval_class, expected_mode, nonce) in [
        (
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            ActivationMode::Paper,
            "nonce-gbdt-paper-1",
        ),
        (
            AllowedIntentType::StartShadow,
            ApprovalClass::Shadow,
            ActivationMode::Shadow,
            "nonce-gbdt-shadow-1",
        ),
    ] {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        let mut reversed_instruments = symbols_36();
        reversed_instruments.reverse();
        let env = envelope_for(
            now,
            &bundle,
            "dep-gbdt-wick",
            nonce,
            mode_intent,
            approval_class,
            reversed_instruments,
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign envelope");

        let request = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .expect("gbdt wick Paper/Shadow intake succeeds");

        assert_eq!(request.mode, expected_mode);
        assert_eq!(request.artifact, ActivationArtifact::GbdtWick);
        assert_eq!(request.market.as_deref(), Some("linear"));
        assert!(!config.quotes_only);
        assert_eq!(config.venues.len(), 1);
        let venue = &config.venues[0];
        assert!(venue.simulate_execution);
        assert_eq!(venue.execution_mode.as_deref(), Some("Paper"));
        assert_eq!(venue.inst_type.as_deref(), Some("linear"));

        let data_map = venue
            .data_config
            .as_ref()
            .and_then(serde_yaml::Value::as_mapping)
            .expect("bybit data_config mapping");
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("subscribe_kline_1m".into()))
                .and_then(serde_yaml::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("warmup_kline_1m_bars".into()))
                .and_then(serde_yaml::Value::as_u64),
            Some(1500)
        );
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("depth_levels".into()))
                .and_then(serde_yaml::Value::as_u64),
            Some(1)
        );

        let exec_map = venue
            .execution_config
            .as_ref()
            .and_then(serde_yaml::Value::as_mapping)
            .expect("bybit execution_config mapping");
        let tt_val = exec_map
            .get(serde_yaml::Value::String("trade_through".into()))
            .expect("trade_through config");
        let tt: runtime::TradeThroughPaperConfig =
            serde_yaml::from_value(tt_val.clone()).expect("deserialize TradeThroughPaperConfig");
        assert_eq!(tt.fill_delay_ms, 250);
        assert_eq!(tt.cancel_delay_ms, 250);
        assert!(tt.post_only_reject_on_cross);
        assert!(tt.strict_trade_through);
        assert_eq!(tt.maker_fee_bps, Decimal::new(20, 1));
        assert_eq!(tt.taker_fee_bps, Decimal::new(55, 1));

        assert_eq!(config.risk.starting_balance, Some(Decimal::from(1_000)));
        assert_eq!(config.risk.max_concurrent_positions, Some(4));
        assert_eq!(
            config.risk.max_pending_order_notional,
            Some(Decimal::from(9_000))
        );
        assert_eq!(config.risk.global_notional_limit, Decimal::from(1_000));
        assert_eq!(config.engine.intent_max_slippage_bps, Some(250));
        assert_eq!(
            config.engine.intent_max_order_notional,
            Some(Decimal::from(250))
        );
        let enhanced = config
            .risk
            .enhanced
            .as_ref()
            .expect("enhanced risk settings");
        assert_eq!(enhanced.starting_balance, Some(Decimal::from(1_000)));
        assert_eq!(enhanced.max_concurrent_positions, Some(4));
        assert_eq!(
            enhanced.max_pending_order_notional,
            Some(Decimal::from(9_000))
        );
        assert_eq!(enhanced.cb_recovery_time_minutes, 60);
        assert_eq!(enhanced.max_daily_loss, Decimal::from(50));
        assert_eq!(enhanced.max_drawdown_pct, 15.0);
        assert!(enhanced.circuit_breaker_enabled);

        let sentinel_dd = resolve_sentinel_drawdown_thresholds(&config, true, None);
        assert_eq!(sentinel_dd.stop_pct, 15.0);
        assert_eq!(sentinel_dd.emergency_pct, 15.0);

        assert_eq!(config.strategies.len(), 1);
        assert_eq!(config.strategies[0].name, "bundle-strategy-b-v2");
        assert_eq!(config.strategies[0].symbols.len(), 36);
        assert!(matches!(
            config.strategies[0].strategy_type,
            runtime::StrategyType::GbdtWick
        ));
        match &config.strategies[0].params {
            runtime::StrategyParams::GbdtWick {
                init_timestamp_ms, ..
            } => {
                assert_eq!(
                    *init_timestamp_ms,
                    now.timestamp_millis(),
                    "P0-6: DeploymentIntake::prepare must propagate startup UTC timestamp, not 0"
                );
            }
            other => panic!("expected StrategyParams::GbdtWick, got {other:?}"),
        }
        assert_eq!(
            config
                .strategy_accounts
                .get("bundle-strategy-b-v2")
                .map(String::as_str),
            Some("bybit_linear_paper")
        );

        #[cfg(all(feature = "bybit-data", feature = "gbdt-wick-strategy"))]
        {
            runtime::SystemBuilder::new(config)
                .auto_register_adapters_strict()
                .expect("strict runtime registration succeeds with bybit-data + gbdt-wick-strategy (zero bybit-execution)");
        }
    }
}

#[test]
fn gbdt_wick_rejects_live_small_same_class_auto_replay_and_invalid_contracts() {
    let now = ts("2026-12-08T12:00:00Z");
    let key = SigningKey::from_bytes(&[23_u8; 32]);
    let keys = trusted_keys(&key);
    let bundle = gbdt_wick_bundle(now);

    // 1. StartLiveSmall + HumanApprovedLiveSmall MUST fail closed.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        let env = envelope_for(
            now,
            &bundle,
            "dep-live-small",
            "nonce-live-small",
            AllowedIntentType::StartLiveSmall,
            ApprovalClass::HumanApprovedLiveSmall,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
        assert!(err
            .to_string()
            .contains("live-small activation is disabled"));
    }

    // 2. SameClassAutoLiveSmall MUST fail closed unconditionally.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        let env = envelope_for(
            now,
            &bundle,
            "dep-auto-live",
            "nonce-auto-live",
            AllowedIntentType::StartLiveSmall,
            ApprovalClass::SameClassAutoLiveSmall,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            IntakeError::Domain(GovernanceError::ApprovalEvidenceMismatch)
        ));
    }

    // 3. Replay nonce MUST fail closed.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        let env = envelope_for(
            now,
            &bundle,
            "dep-replay-1",
            "nonce-replay",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .expect("first intake succeeds");

        let mut config2 = bybit_linear_runtime_config();
        let replay_err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config2,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(
            replay_err,
            IntakeError::Domain(GovernanceError::NonceReplay)
        ));
    }

    // 4. 35 instruments MUST fail closed.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        let mut syms_35 = symbols_36();
        syms_35.pop();
        let env = envelope_for(
            now,
            &bundle,
            "dep-35-syms",
            "nonce-35-syms",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            syms_35,
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
    }

    // 5. 37 instruments MUST fail closed.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        let mut syms_37 = symbols_36();
        syms_37.push("EXTRAUSDT".to_string());
        config.venues[0]
            .symbol_catalog
            .push(serde_json::from_value(serde_json::json!("EXTRAUSDT@BYBIT_LINEAR")).unwrap());
        let env = envelope_for(
            now,
            &bundle,
            "dep-37-syms",
            "nonce-37-syms",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            syms_37,
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
    }

    // 6. Missing BTCUSDT in instruments MUST fail closed.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        let mut syms_no_btc = symbols_36();
        syms_no_btc[0] = "NOTBTCUSDT".to_string();
        config.venues[0]
            .symbol_catalog
            .push(serde_json::from_value(serde_json::json!("NOTBTCUSDT@BYBIT_LINEAR")).unwrap());
        let env = envelope_for(
            now,
            &bundle,
            "dep-no-btc",
            "nonce-no-btc",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            syms_no_btc,
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
    }

    // 7. Venue = binance or market = spot MUST fail closed.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        config.venues[0].name = "binance".to_string();
        config.venues[0].venue_type = runtime::VenueType::Binance;
        let mut env = envelope_for(
            now,
            &bundle,
            "dep-wrong-venue",
            "nonce-wrong-venue",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        env.venue = "binance".to_string();
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
    }
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        config.venues[0].inst_type = Some("spot".to_string());
        let env = envelope_for(
            now,
            &bundle,
            "dep-wrong-market",
            "nonce-wrong-market",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
    }

    // 8. Non-zero funding_bps MUST fail closed.
    {
        let mut bad_strategy = gbdt_wick_strategy();
        bad_strategy.funding_bps = 1.0;
        let bad_bundle = RuntimeBundle {
            artifact: RuntimeArtifact::GbdtWick {
                strategy: Box::new(bad_strategy),
            },
            ..bundle.clone()
        };
        assert!(bad_bundle.finalize().is_err());
    }

    // 9. Tampered bundle hash MUST fail closed.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        let mut tampered_bundle = bundle.clone();
        if let RuntimeArtifact::GbdtWick { strategy } = &mut tampered_bundle.artifact {
            strategy.starting_balance_usd = 9_999.0;
        }
        let env = envelope_for(
            now,
            &bundle,
            "dep-tampered-bundle",
            "nonce-tampered-bundle",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            tampered_bundle,
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
    }
}

#[test]
fn default_deployment_stays_binary_and_opt_in_stress_config_survives_intake_while_live_small_stays_locked(
) {
    let now_ms = (hft_core::now_micros() / 1_000) as i64;
    let now = DateTime::<Utc>::from_timestamp_millis(now_ms).expect("valid utc now");
    let key = SigningKey::from_bytes(&[91u8; 32]);
    let keys = BTreeMap::from([("deploy-key-1".to_string(), key.verifying_key())]);
    let bundle = gbdt_wick_bundle(now);

    // 1. Default deployment without local trade_through stress YAML -> stays Binary, burst=0, depth_levels=1,
    //    and populates all 36 symbol_qty_steps from strategy.symbol_precisions.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        let env = envelope_for(
            now,
            &bundle,
            "dep-gbdt-default-binary",
            "nonce-gbdt-default-binary",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .expect("default intake succeeds");

        let venue = &config.venues[0];
        let data_map = venue
            .data_config
            .as_ref()
            .and_then(serde_yaml::Value::as_mapping)
            .expect("data_config");
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("depth_levels".into()))
                .and_then(serde_yaml::Value::as_u64),
            Some(1)
        );
        let exec_map = venue
            .execution_config
            .as_ref()
            .and_then(serde_yaml::Value::as_mapping)
            .expect("execution_config");
        let tt: runtime::TradeThroughPaperConfig = serde_yaml::from_value(
            exec_map
                .get(serde_yaml::Value::String("trade_through".into()))
                .expect("trade_through")
                .clone(),
        )
        .expect("deserialize TradeThroughPaperConfig");
        assert_eq!(tt.fill_model, runtime::TradeThroughFillModel::Binary);
        assert_eq!(tt.tp_queue_ahead_usd, None);
        assert_eq!(tt.min_partial_fill_notional_usd, Decimal::ZERO);
        assert_eq!(tt.burst_extra_delay_ms, 0);
        assert_eq!(tt.burst_trade_rate_per_sec, 0);
        assert_eq!(tt.burst_feed_lag_threshold_ms, 0);
        assert_eq!(tt.feed_lag_delay_multiplier, 0.0);
        assert_eq!(tt.symbol_qty_steps.len(), 36);
        assert_eq!(
            tt.symbol_qty_steps
                .get(&hft_core::Symbol::new("BTCUSDT"))
                .copied(),
            Some(Decimal::new(1, 3))
        );
    }

    // 2. Opt-in local YAML stress fields survive DeploymentIntake while bundle-governed baseline
    //    parameters (fill_delay_ms, cancel_delay_ms, fees, post_only, strict_trade_through, depth_levels=1)
    //    remain authoritative and immutable.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        config.venues[0].execution_config = Some(
            serde_yaml::from_str(
                r#"
simulation_mode: trade_through
trade_through:
  fill_delay_ms: 1
  cancel_delay_ms: 1
  post_only_reject_on_cross: false
  strict_trade_through: false
  maker_fee_bps: "0"
  taker_fee_bps: "0"
  fill_model:
    kind: power_prob_partial
    queue_ahead_usd: "5000"
    power: 2
  tp_queue_ahead_usd: "8000"
  min_partial_fill_notional_usd: "5"
  burst_extra_delay_ms: 500
  burst_trade_rate_per_sec: 20
  burst_feed_lag_threshold_ms: 120
  feed_lag_delay_multiplier: 1.5
  max_burst_extra_delay_ms: 1500
"#,
            )
            .expect("stress yaml"),
        );

        let env = envelope_for(
            now,
            &bundle,
            "dep-gbdt-optin-stress",
            "nonce-gbdt-optin-stress",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .expect("opt-in stress intake succeeds");

        let venue = &config.venues[0];
        let data_map = venue
            .data_config
            .as_ref()
            .and_then(serde_yaml::Value::as_mapping)
            .expect("data_config");
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("depth_levels".into()))
                .and_then(serde_yaml::Value::as_u64),
            Some(1)
        );
        let exec_map = venue
            .execution_config
            .as_ref()
            .and_then(serde_yaml::Value::as_mapping)
            .expect("execution_config");
        let tt: runtime::TradeThroughPaperConfig = serde_yaml::from_value(
            exec_map
                .get(serde_yaml::Value::String("trade_through".into()))
                .expect("trade_through")
                .clone(),
        )
        .expect("deserialize merged TradeThroughPaperConfig");

        // Bundle-governed authoritative fields cannot be spoofed by local YAML.
        assert_eq!(tt.fill_delay_ms, 250);
        assert_eq!(tt.cancel_delay_ms, 250);
        assert!(tt.post_only_reject_on_cross);
        assert!(tt.strict_trade_through);
        assert_eq!(tt.maker_fee_bps, Decimal::new(20, 1));
        assert_eq!(tt.taker_fee_bps, Decimal::new(55, 1));

        // Opt-in stress parameters survive intake intact and symbol_qty_steps is populated!
        assert_eq!(
            tt.fill_model,
            runtime::TradeThroughFillModel::PowerProbPartial {
                queue_ahead_usd: Decimal::from(5_000),
                power: 2,
            }
        );
        assert_eq!(tt.tp_queue_ahead_usd, Some(Decimal::from(8_000)));
        assert_eq!(tt.min_partial_fill_notional_usd, Decimal::from(5));
        assert_eq!(tt.burst_extra_delay_ms, 500);
        assert_eq!(tt.burst_trade_rate_per_sec, 20);
        assert_eq!(tt.burst_feed_lag_threshold_ms, 120);
        assert!((tt.feed_lag_delay_multiplier - 1.5).abs() < 1e-12);
        assert_eq!(tt.max_burst_extra_delay_ms, 1_500);
        assert_eq!(tt.symbol_qty_steps.len(), 36);
        assert_eq!(
            tt.symbol_qty_steps
                .get(&hft_core::Symbol::new("BTCUSDT"))
                .copied(),
            Some(Decimal::new(1, 3))
        );
    }

    // 3. StartLiveSmall and SameClassAutoLiveSmall remain hard-locked even with stressed Paper config.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        let env = envelope_for(
            now,
            &bundle,
            "dep-gbdt-live-small-locked",
            "nonce-stress-live-small-1",
            AllowedIntentType::StartLiveSmall,
            ApprovalClass::HumanApprovedLiveSmall,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
    }
    {
        let dir = tempdir().expect("tempdir");
        let mut config = bybit_linear_runtime_config();
        let env = envelope_for(
            now,
            &bundle,
            "dep-gbdt-auto-live-small-locked",
            "nonce-stress-live-small-2",
            AllowedIntentType::StartLiveSmall,
            ApprovalClass::SameClassAutoLiveSmall,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            IntakeError::Domain(GovernanceError::ApprovalEvidenceMismatch)
        ));
    }
}

#[cfg(all(feature = "bybit-data", feature = "gbdt-wick-strategy"))]
mod full_stack_boot_e2e {
    use super::*;
    use engine::{
        create_execution_queues,
        dataflow::{EventIngester, IngestionConfig},
        execution_worker::ControlCommand,
        ExecutionQueueConfig,
    };
    use governance::attribution::{
        verify_runtime_attribution_event, AttributionKind, AttributionOutcome,
        SignedRuntimeAttributionEvent,
    };
    use hft_core::{AccountId, Price, Quantity, Side, Symbol, TimeInForce, VenueId};
    use hft_live::deployment_envelope::RuntimeFeedbackLog;
    use hft_live::runtime_attribution::RuntimeAttributionObserver;
    use hft_model_runtime::gbdt::LIGHTGBM_ENSEMBLE_SCHEMA_V1;
    use ports::{
        AggregatedBar, BookLevel, ExecutionClient, ExecutionEvent, MarketEvent, MarketSnapshot,
        Trade, TradeStreamMode,
    };
    use runtime::{SimulatedExecutionClient, SystemBuilder, TradeThroughPaperConfig};
    use std::pin::Pin;
    use std::time::Duration as StdDuration;
    use tokio::sync::oneshot;
    use tokio::time::Instant;

    const MINUTE_MS: i64 = 60_000;
    const WARMUP_BARS_REQUIRED: usize = 1_445;

    fn make_high_score_ensemble(leaf_logit: f64) -> LightGbmEnsembleV1 {
        let feature_names: Vec<String> = super::load_committed_strategy_b_model().feature_names;
        let make_booster = |objective: &str, leaf: f64| {
            format!(
                "tree\nversion=v4\nnum_class=1\nnum_tree_per_iteration=1\nmax_feature_idx=50\nobjective={objective}\n\nTree=0\nnum_leaves=1\nnum_cat=0\nleaf_value={leaf}\nis_linear=0\nshrinkage=1\nend of trees\n"
            )
        };
        LightGbmEnsembleV1 {
            schema_version: LIGHTGBM_ENSEMBLE_SCHEMA_V1.to_string(),
            model_id: "e2e_gbdt_wick_intake_model".to_string(),
            model_sha256: "e".repeat(64),
            feature_names,
            lgbm_clf_std_model: make_booster("binary sigmoid:1", leaf_logit),
            lgbm_clf_et_model: make_booster("binary sigmoid:1", leaf_logit),
            lgbm_reg_huber_model: make_booster("huber", leaf_logit * 100.0),
            rolling_seed_scores: vec![0.50; 25],
            rolling_seed_scores_120: None,
        }
    }

    fn snapshot_event(sym: &str, bid: Decimal, ask: Decimal, seq: u64, ts_us: u64) -> MarketEvent {
        MarketEvent::Snapshot(MarketSnapshot {
            symbol: Symbol::new(sym),
            timestamp: ts_us,
            bids: vec![BookLevel {
                price: Price(bid),
                quantity: Quantity(Decimal::from(100)),
            }],
            asks: vec![BookLevel {
                price: Price(ask),
                quantity: Quantity(Decimal::from(100)),
            }],
            sequence: seq,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(ts_us)),
                exchange_trade: None,
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(ts_us)),
                exchange_publish: None,
            },
            provider_identity: None,
            is_synthetic: false,
        })
    }

    fn bar_event(
        sym: &str,
        open_ms: i64,
        o: Decimal,
        h: Decimal,
        l: Decimal,
        c: Decimal,
        local_recv_us: Option<u64>,
    ) -> MarketEvent {
        let open_us = (open_ms as u64) * 1_000;
        let close_us = ((open_ms + MINUTE_MS) as u64) * 1_000;
        MarketEvent::Bar(AggregatedBar {
            symbol: Symbol::new(sym),
            interval_ms: 60_000,
            open_time: open_us,
            close_time: close_us,
            open: Price(o),
            high: Price(h),
            low: Price(l),
            close: Price(c),
            volume: Quantity(Decimal::from(100)),
            quote_volume: Some(Decimal::from(10_000)),
            trade_count: 0,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(close_us)),
                exchange_trade: None,
                local_receive: local_recv_us.map(hft_core::LocalReceiveTimestamp::new),
                exchange_publish: None,
            },
        })
    }

    fn trade_event(sym: &str, px: Decimal, ts_us: u64, id: &str) -> Trade {
        Trade {
            symbol: Symbol::new(sym),
            timestamp: ts_us,
            price: Price(px),
            quantity: Quantity(Decimal::ONE),
            side: Side::Sell,
            trade_id: id.to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(ts_us)),
                exchange_trade: Some(hft_core::ExchangeTradeTimestamp::new(ts_us)),
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(ts_us)),
                exchange_publish: None,
            },
            aggregate: None,
        }
    }

    fn attach_paper_account(event: ExecutionEvent, account_id: &AccountId) -> ExecutionEvent {
        match event {
            ExecutionEvent::OrderNew {
                order_id,
                client_order_id,
                account_id: None,
                symbol,
                side,
                quantity,
                requested_price,
                arrival_price,
                timestamp,
                venue,
                strategy_id,
            } => ExecutionEvent::OrderNew {
                order_id,
                client_order_id,
                account_id: Some(account_id.clone()),
                symbol,
                side,
                quantity,
                requested_price,
                arrival_price,
                timestamp,
                venue,
                strategy_id,
            },
            other => other,
        }
    }

    async fn drain_sim_events(
        stream: &mut ports::BoxStream<ExecutionEvent>,
    ) -> Vec<ExecutionEvent> {
        let mut out = Vec::new();
        while let Ok(Some(Ok(ev))) = tokio::time::timeout(
            StdDuration::from_millis(5),
            std::future::poll_fn(|cx| Pin::as_mut(stream).poll_next(cx)),
        )
        .await
        {
            out.push(ev);
        }
        out
    }

    fn drain_all_envelopes(
        worker_queues: &mut engine::WorkerQueues,
    ) -> Vec<ports::OrderIntentEnvelope> {
        let mut out = Vec::new();
        loop {
            let batch = worker_queues.receive_envelopes();
            if batch.is_empty() {
                break;
            }
            out.extend(batch);
        }
        out
    }

    fn deliver_exec_event(
        engine: &mut engine::Engine,
        worker_queues: &mut engine::WorkerQueues,
        event: ExecutionEvent,
    ) {
        worker_queues.send_event(event).expect("send exec event");
        engine.tick().expect("engine tick");
    }

    fn intake_bundle_for_test(
        now: DateTime<Utc>,
        state_path: &Path,
        ensemble: LightGbmEnsembleV1,
    ) -> RuntimeBundle {
        let mut strategy = gbdt_wick_strategy();
        strategy.model = ensemble;
        strategy.state_path = Some(state_path.to_string_lossy().to_string());
        for precision in &mut strategy.symbol_precisions {
            precision.qty_step = 0.01;
            precision.min_order_qty = 0.01;
        }
        RuntimeBundle {
            schema_version: "monday.runtime_bundle.v1".to_string(),
            source_bundle_hash: "a".repeat(64),
            bundle_id: "bundle-strategy-b-v2".to_string(),
            candidate_id: "sv:strategy-b-gbdt-v2".to_string(),
            candidate_content_hash: "b".repeat(64),
            dataset_manifest_id: hft_model_runtime::ManifestId::new("ds-bybit-linear-202612")
                .unwrap(),
            evaluator_version: "sealed-holdout-v5".to_string(),
            evaluation_protocol_hash: "c".repeat(64),
            evaluator_config_hash: "d".repeat(64),
            evaluation_metrics_hash: "e".repeat(64),
            sealed_evaluation_hash: "f".repeat(64),
            artifact: RuntimeArtifact::GbdtWick {
                strategy: Box::new(strategy),
            },
            bundle_hash: String::new(),
            created_at: now,
        }
        .finalize()
        .expect("valid test bundle")
    }

    /// Full-stack `DeploymentIntake::prepare() -> SystemBuilder::build()` regression test proving:
    /// 1. Portfolio starts at $1,000 (not $0) -> first order clears CB risk.
    /// 2. Winning $255+ TP SELL (`reduce_only = true`) and SL IOC SELL (`<= 250 bps` cap) clear
    ///    `validate_order_limits` and `validate_slippage_reference` despite $250 opening cap.
    /// 3. All 36 symbols arm passive -200 bps bids across consecutive minutes T and T+1 with ZERO
    ///    4-symbol drop and ZERO alternate-minute blackout, while filled positions stay <= 4.
    /// 4. Same-day DAILY_KILL persisted in `state_path` survives restart (`init_timestamp_ms == now`).
    /// 5. `RuntimeAttributionObserver` records BYBIT_LINEAR fills and healthy PortfolioSnapshots.
    /// 6. Sentinel thresholds sync to signed 15.0% emergency DD (not 5%/7%), and LiveSmall /
    ///    SameClassAutoLiveSmall remain strictly rejected.
    #[tokio::test]
    async fn deployment_intake_to_system_builder_full_stack_boot_e2e() {
        let now_ms = (hft_core::now_micros() / 1_000) as i64;
        let now = DateTime::<Utc>::from_timestamp_millis(now_ms).expect("valid utc now");
        let dir = tempdir().expect("tempdir");
        let state_path = dir.path().join("strategy_b_v2_e2e_state.json");
        let feedback_path = dir.path().join("feedback.jsonl");

        let deploy_key = SigningKey::from_bytes(&[31_u8; 32]);
        let keys = trusted_keys(&deploy_key);
        let ensemble = make_high_score_ensemble(2.0);
        let bundle = intake_bundle_for_test(now, &state_path, ensemble.clone());

        let mut config = bybit_linear_runtime_config();
        config.engine.stale_us = 60_000_000;
        config.engine.intent_max_latency_us = 60_000_000;
        config.risk.staleness_threshold_us = 60_000_000;

        let env = envelope_for(
            now,
            &bundle,
            "dep-gbdt-e2e-1",
            "nonce-gbdt-e2e-1",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &deploy_key).expect("sign");

        let request = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .expect("DeploymentIntake::prepare succeeds");

        // Verify Sentinel threshold synchronization (P1-1: 15.0% emergency DD, no 5%/7% trigger).
        let sentinel_dd = resolve_sentinel_drawdown_thresholds(&config, true, None);
        assert_eq!(sentinel_dd.stop_pct, 15.0);
        assert_eq!(sentinel_dd.emergency_pct, 15.0);
        let mut sentinel = risk::Sentinel::new(risk::SentinelConfig {
            drawdown_warn_pct: sentinel_dd.warn_pct,
            drawdown_degrade_pct: sentinel_dd.degrade_pct,
            drawdown_stop_pct: sentinel_dd.stop_pct,
            drawdown_emergency_pct: sentinel_dd.emergency_pct,
            ..Default::default()
        });
        for dd in [5.0, 7.0] {
            for _ in 0..4 {
                let action = sentinel.check(&risk::SystemStats {
                    drawdown_pct: dd,
                    ..Default::default()
                });
                assert!(!matches!(
                    action,
                    risk::SentinelAction::Stop | risk::SentinelAction::EmergencyExit
                ));
            }
        }
        assert_eq!(
            sentinel.check(&risk::SystemStats {
                drawdown_pct: 15.0,
                ..Default::default()
            }),
            risk::SentinelAction::EmergencyExit
        );

        // Verify init_timestamp_ms propagated from DeploymentIntake::prepare (P0-6).
        match &config.strategies[0].params {
            runtime::StrategyParams::GbdtWick {
                init_timestamp_ms, ..
            } => assert_eq!(*init_timestamp_ms, now.timestamp_millis()),
            other => panic!("expected GbdtWick params, got {other:?}"),
        }

        // Boot the exact SystemConfig produced by DeploymentIntake through REAL SystemBuilder::build()!
        let (mut ingester, mut consumer) = EventIngester::new(IngestionConfig {
            stale_threshold_us: u64::MAX,
            ..Default::default()
        });
        consumer.set_trade_stream_mode(TradeStreamMode::None);
        let runtime = SystemBuilder::new(config)
            .register_event_consumer(consumer)
            .auto_register_adapters_strict()
            .expect("strict adapter + strategy registration")
            .build();

        let (engine_queues, mut worker_queues) = create_execution_queues(ExecutionQueueConfig {
            intent_queue_capacity: 512,
            event_queue_capacity: 512,
            ..Default::default()
        });
        let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();

        let feedback_key = SigningKey::from_bytes(&[41_u8; 32]);
        let feedback_log =
            RuntimeFeedbackLog::open(&feedback_path, "runtime-feedback-1", feedback_key.clone())
                .expect("open feedback log");
        let (execution_rx, market_reader, account_reader) = {
            let mut engine = runtime.engine.lock().await;
            engine.set_execution_queues(engine_queues);
            engine.set_execution_control_sender(control_tx);

            // 1. P0-1: Portfolio MUST start at $1,000, NOT $0.
            let boot_account = engine.account_reader().load();
            assert_eq!(boot_account.cash_balance, Decimal::from(1_000));
            assert_eq!(boot_account.equity(), Decimal::from(1_000));

            (
                engine.subscribe_execution_events(),
                engine.market_reader(),
                engine.account_reader(),
            )
        };

        let runtime_truth_reader = snapshot::SnapshotContainer::new(engine::RuntimeTruthStatus {
            reconciliation_complete: true,
            reconciliation_healthy: true,
            observed_at_us: hft_core::now_micros(),
            account_id: Some(AccountId(request.account_id.clone())),
        })
        .reader();
        let observer = RuntimeAttributionObserver::new(
            execution_rx,
            market_reader,
            account_reader,
            runtime_truth_reader,
            request.clone(),
            feedback_log,
            u64::MAX,
        );
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let observer_handle = tokio::spawn(observer.run(shutdown_rx));

        let account_id = AccountId(request.account_id.clone());
        let mut engine = runtime.engine.lock().await;
        let mut sim = SimulatedExecutionClient::with_trade_through_paper(
            VenueId::BYBIT_LINEAR,
            TradeThroughPaperConfig::default(),
        );
        assert!(sim.bind_market_reader(engine.market_reader()));
        sim.connect().await.expect("sim connect");
        let mut sim_stream = sim.execution_stream().await.expect("sim stream");

        // Seed BBO snapshots + 1444 historical REST warmup bars (`local_receive = None`).
        let base_now_us = hft_core::now_micros();
        let t0_ms: i64 = ((base_now_us / 1_000) as i64 / MINUTE_MS) * MINUTE_MS;
        for (idx, sym) in STRATEGY_B_36_SYMBOLS.iter().enumerate() {
            ingester
                .ingest(snapshot_event(
                    sym,
                    Decimal::new(9995, 2),
                    Decimal::new(10005, 2),
                    1 + idx as u64,
                    base_now_us,
                ))
                .unwrap();
        }
        engine.tick().unwrap();

        let first_open_ms = t0_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
        for step in 0..(WARMUP_BARS_REQUIRED - 1) {
            let open_ms = first_open_ms + (step as i64) * MINUTE_MS;
            for sym in STRATEGY_B_36_SYMBOLS {
                ingester
                    .ingest(bar_event(
                        sym,
                        open_ms,
                        Decimal::from(100),
                        Decimal::new(1005, 1),
                        Decimal::new(995, 1),
                        Decimal::from(100),
                        None,
                    ))
                    .unwrap();
            }
            engine.tick().unwrap();
        }
        assert!(drain_all_envelopes(&mut worker_queues).is_empty());

        // 3a. Minute T live bar: ALL 36 symbols arm passive -200 bps PostOnly bids!
        let req_t_us = hft_core::now_micros();
        for (idx, sym) in STRATEGY_B_36_SYMBOLS.iter().enumerate() {
            ingester
                .ingest(snapshot_event(
                    sym,
                    Decimal::new(9995, 2),
                    Decimal::new(10005, 2),
                    100 + idx as u64,
                    req_t_us,
                ))
                .unwrap();
        }
        engine.tick().unwrap();

        let minute_t_open_ms = first_open_ms + ((WARMUP_BARS_REQUIRED - 1) as i64) * MINUTE_MS;
        for sym in STRATEGY_B_36_SYMBOLS {
            ingester
                .ingest(bar_event(
                    sym,
                    minute_t_open_ms,
                    Decimal::from(100),
                    Decimal::new(1005, 1),
                    Decimal::new(995, 1),
                    Decimal::from(100),
                    Some(req_t_us),
                ))
                .unwrap();
        }
        engine.tick().unwrap();

        let minute_t_envelopes = drain_all_envelopes(&mut worker_queues);
        assert_eq!(
            minute_t_envelopes.len(),
            36,
            "P0-1 + P0-3: all 36 passive bids on minute T must clear risk"
        );
        for env in &minute_t_envelopes {
            assert_eq!(env.intent.time_in_force, TimeInForce::PostOnly);
            sim.place_order_envelope(env)
                .await
                .expect("place minute T bid");
        }
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }

        // 3b. Minute T+1 requote while minute T bids are still canceling: ZERO blackout!
        let req_t1_us = hft_core::now_micros();
        for (idx, sym) in STRATEGY_B_36_SYMBOLS.iter().enumerate() {
            ingester
                .ingest(snapshot_event(
                    sym,
                    Decimal::new(9995, 2),
                    Decimal::new(10005, 2),
                    200 + idx as u64,
                    req_t1_us,
                ))
                .unwrap();
        }
        engine.tick().unwrap();

        let minute_t1_open_ms = minute_t_open_ms + MINUTE_MS;
        for sym in STRATEGY_B_36_SYMBOLS {
            ingester
                .ingest(bar_event(
                    sym,
                    minute_t1_open_ms,
                    Decimal::from(100),
                    Decimal::new(1005, 1),
                    Decimal::new(995, 1),
                    Decimal::from(100),
                    Some(req_t1_us),
                ))
                .unwrap();
        }
        engine.tick().unwrap();

        let mut t_cancels = Vec::new();
        while let Ok(cmd) = control_rx.try_recv() {
            if let ControlCommand::CancelOrders { targets, .. } = cmd {
                t_cancels.extend(targets.into_iter().map(|t| t.order_id));
            }
        }
        assert_eq!(t_cancels.len(), 36);
        let minute_t1_envelopes = drain_all_envelopes(&mut worker_queues);
        assert_eq!(
            minute_t1_envelopes.len(),
            36,
            "P0-3: all 36 replacement bids on minute T+1 must clear without blackout"
        );

        let t_cancel = Instant::now();
        for oid in &t_cancels {
            sim.cancel_order(oid).await.unwrap();
        }
        let view_t1 = engine.market_reader().load();
        sim.tick_at(
            &view_t1,
            t_cancel + StdDuration::from_millis(260),
            req_t1_us + 260_000,
        )
        .await
        .unwrap();
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }

        let t_place_t1 = Instant::now();
        for env in &minute_t1_envelopes {
            sim.place_order_envelope(env)
                .await
                .expect("place minute T+1 bid");
        }
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }

        // 2. P0-2: Fill BTCUSDT entry bid at $98 -> winning >$250 TP SELL clears $250 cap!
        let fill_view = engine.market_reader().load();
        sim.process_trade_at(
            &trade_event(
                "BTCUSDT",
                Decimal::new(9799, 2),
                req_t1_us + 300_000,
                "btc-fill",
            ),
            &fill_view,
            t_place_t1 + StdDuration::from_millis(260),
            req_t1_us + 300_000,
        )
        .await
        .unwrap();
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }

        let tp_now_us = hft_core::now_micros();
        ingester
            .ingest(snapshot_event(
                "BTCUSDT",
                Decimal::new(9950, 2),
                Decimal::new(9960, 2),
                300,
                tp_now_us,
            ))
            .unwrap();
        engine.tick().unwrap();
        let tp_envelopes = drain_all_envelopes(&mut worker_queues);
        assert_eq!(
            tp_envelopes.len(),
            1,
            "P0-2: winning >$250 TP SELL must clear $250 opening notional cap"
        );
        let tp_env = &tp_envelopes[0];
        assert!(tp_env.lifecycle.reduce_only);
        assert!(
            tp_env.intent.quantity.0 * tp_env.intent.price.unwrap().0 > Decimal::from(250),
            "TP SELL notional must exceed $250"
        );
        let tp_oid = sim.place_order_envelope(tp_env).await.expect("place TP");
        let t_tp_place = Instant::now();
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }

        // 3c. Fill 3 more distinct symbols -> 4 concurrent filled positions (cap = 4).
        let view_multi = engine.market_reader().load();
        for (idx, sym) in ["ETHUSDT", "SOLUSDT", "BNBUSDT"].iter().enumerate() {
            sim.process_trade_at(
                &trade_event(
                    sym,
                    Decimal::new(9799, 2),
                    tp_now_us + 300_000 + idx as u64 * 1_000,
                    &format!("fill-{sym}"),
                ),
                &view_multi,
                t_tp_place + StdDuration::from_millis(260),
                tp_now_us + 300_000 + idx as u64 * 1_000,
            )
            .await
            .unwrap();
            for ev in drain_sim_events(&mut sim_stream).await {
                deliver_exec_event(
                    &mut engine,
                    &mut worker_queues,
                    attach_paper_account(ev, &account_id),
                );
            }
        }
        let open_count = engine
            .account_reader()
            .load()
            .positions
            .values()
            .filter(|p| p.quantity.0 != Decimal::ZERO)
            .count();
        assert_eq!(open_count, 4, "filled concurrent positions must cap at 4");

        // Trigger SL on BTCUSDT (cancel TP, wait cancel ack) -> verify reduce_only IOC SELL
        // clears both $250 opening cap and 250 bps slippage ceiling (P0-2 + P1-2)!
        let sl_ts_us = hft_core::now_micros();
        ingester
            .ingest(snapshot_event(
                "BTCUSDT",
                Decimal::new(9000, 2),
                Decimal::new(9020, 2),
                305,
                sl_ts_us,
            ))
            .unwrap();
        ingester
            .ingest(MarketEvent::Trade(trade_event(
                "BTCUSDT",
                Decimal::new(9016, 2),
                sl_ts_us,
                "sl-trigger",
            )))
            .unwrap();
        engine.tick().unwrap();
        let _ = drain_all_envelopes(&mut worker_queues);

        let t_tp_cancel = Instant::now();
        sim.cancel_order(&tp_oid).await.unwrap();
        let view_sl = engine.market_reader().load();
        sim.tick_at(
            &view_sl,
            t_tp_cancel + StdDuration::from_millis(260),
            sl_ts_us + 260_000,
        )
        .await
        .unwrap();
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }
        ingester
            .ingest(snapshot_event(
                "BTCUSDT",
                Decimal::new(9000, 2),
                Decimal::new(9020, 2),
                306,
                hft_core::now_micros(),
            ))
            .unwrap();
        engine.tick().unwrap();
        let sl_envelopes = drain_all_envelopes(&mut worker_queues);
        assert_eq!(
            sl_envelopes.len(),
            1,
            "P1-2: reduce_only SL Limit IOC SELL must clear 250 bps slippage cap"
        );
        assert!(sl_envelopes[0].lifecycle.reduce_only);
        assert_eq!(sl_envelopes[0].intent.time_in_force, TimeInForce::IOC);
        assert_eq!(sl_envelopes[0].lifecycle.max_slippage_bps, Some(250));
        drop(engine);

        // 5. P0-7: Shut down RuntimeAttributionObserver and verify BYBIT_LINEAR fills AND
        //    healthy PortfolioSnapshot events were signed and written to feedback.jsonl!
        shutdown_tx.send(()).unwrap();
        observer_handle
            .await
            .expect("observer task join")
            .expect("observer exits cleanly");
        let trusted_feedback = BTreeMap::from([(
            "runtime-feedback-1".to_string(),
            feedback_key.verifying_key(),
        )]);
        let feedback_events: Vec<governance::attribution::RuntimeAttributionEvent> =
            std::fs::read_to_string(&feedback_path)
                .expect("read feedback.jsonl")
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| {
                    let signed: SignedRuntimeAttributionEvent =
                        serde_json::from_str(line).expect("parse feedback line");
                    verify_runtime_attribution_event(&signed, &trusted_feedback)
                        .expect("verify feedback signature")
                        .into_event()
                })
                .collect();
        let fill_count = feedback_events
            .iter()
            .filter(|ev| {
                ev.kind == AttributionKind::Fill
                    && ev.venue.as_deref() == Some("BYBIT_LINEAR")
                    && ev.strategy_id.as_deref() == Some("bundle-strategy-b-v2")
            })
            .count();
        let snapshot_count = feedback_events
            .iter()
            .filter(|ev| {
                ev.kind == AttributionKind::PortfolioSnapshot
                    && ev.outcome == AttributionOutcome::Healthy
                    && ev.strategy_id.as_deref() == Some("bundle-strategy-b-v2")
            })
            .count();
        assert!(
            fill_count >= 4,
            "P0-7: expected >= 4 BYBIT_LINEAR fill attribution events, got {fill_count}"
        );
        assert!(
            snapshot_count >= 1,
            "P0-7: expected >= 1 healthy PortfolioSnapshot event, got {snapshot_count}"
        );

        sim.disconnect().await.unwrap();

        // 4. P0-6: Same-day DAILY_KILL persisted in state_path MUST survive restart!
        let today_utc = now.format("%Y-%m-%d").to_string();
        let killed_state_path = dir.path().join("daily_kill_restart_state.json");
        let killed_state = serde_json::json!({
            "schema_version": "monday.strategy_b_v2_state.v1",
            "model_sha256": ensemble.model_sha256,
            "rolling_q50": vec![0.50; 25],
            "cb_blocked_until_ms": 0,
            "emergency_max_dd_halted": false,
            "daily_kill_halted": true,
            "day_utc": today_utc,
            "day_start_usd": 1000.0,
            "peak_usd": 1000.0,
            "equity_usd": 940.0
        });
        std::fs::write(
            &killed_state_path,
            serde_json::to_vec_pretty(&killed_state).unwrap(),
        )
        .unwrap();

        let restart_bundle = intake_bundle_for_test(now, &killed_state_path, ensemble);
        let mut restart_config = bybit_linear_runtime_config();
        restart_config.engine.stale_us = 60_000_000;
        restart_config.engine.intent_max_latency_us = 60_000_000;
        restart_config.risk.staleness_threshold_us = 60_000_000;

        let restart_env = envelope_for(
            now,
            &restart_bundle,
            "dep-gbdt-e2e-restart",
            "nonce-gbdt-e2e-restart",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let restart_policy = policy_for(&restart_env);
        let restart_signed = sign_envelope(restart_env, "deploy-key-1", &deploy_key).expect("sign");
        run_intake(
            &restart_signed,
            &keys,
            &restart_policy,
            now,
            dir.path(),
            &mut restart_config,
            restart_bundle,
        )
        .expect("restart intake succeeds");

        let (mut restart_ingester, mut restart_consumer) = EventIngester::new(IngestionConfig {
            stale_threshold_us: u64::MAX,
            ..Default::default()
        });
        restart_consumer.set_trade_stream_mode(TradeStreamMode::None);
        let restart_runtime = SystemBuilder::new(restart_config)
            .register_event_consumer(restart_consumer)
            .auto_register_adapters_strict()
            .expect("restart strict registration")
            .build();
        let (restart_engine_queues, mut restart_worker_queues) =
            create_execution_queues(ExecutionQueueConfig {
                intent_queue_capacity: 512,
                event_queue_capacity: 512,
                ..Default::default()
            });
        let mut restart_engine = restart_runtime.engine.lock().await;
        restart_engine.set_execution_queues(restart_engine_queues);

        let restart_now_us = hft_core::now_micros();
        for (idx, sym) in STRATEGY_B_36_SYMBOLS.iter().enumerate() {
            restart_ingester
                .ingest(snapshot_event(
                    sym,
                    Decimal::new(9995, 2),
                    Decimal::new(10005, 2),
                    1 + idx as u64,
                    restart_now_us,
                ))
                .unwrap();
        }
        restart_engine.tick().unwrap();
        for step in 0..WARMUP_BARS_REQUIRED {
            let open_ms = first_open_ms + (step as i64) * MINUTE_MS;
            let local_recv = (step + 1 == WARMUP_BARS_REQUIRED).then_some(restart_now_us);
            for sym in STRATEGY_B_36_SYMBOLS {
                restart_ingester
                    .ingest(bar_event(
                        sym,
                        open_ms,
                        Decimal::from(100),
                        Decimal::new(1005, 1),
                        Decimal::new(995, 1),
                        Decimal::from(100),
                        local_recv,
                    ))
                    .unwrap();
            }
            restart_engine.tick().unwrap();
        }
        assert!(
            drain_all_envelopes(&mut restart_worker_queues).is_empty(),
            "P0-6: same-day persisted DAILY_KILL must block all new entry bids across restart"
        );
        let persisted_after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&killed_state_path).unwrap()).unwrap();
        assert_eq!(
            persisted_after["day_utc"].as_str(),
            Some(today_utc.as_str())
        );
        assert_eq!(persisted_after["daily_kill_halted"].as_bool(), Some(true));
    }

    #[tokio::test]
    async fn runtime_attribution_observer_tracks_multi_clip_partial_fills_and_burst_sl_close() {
        let now_ms = (hft_core::now_micros() / 1_000) as i64;
        let now = DateTime::<Utc>::from_timestamp_millis(now_ms).expect("valid utc now");
        let dir = tempdir().expect("tempdir");
        let state_path = dir.path().join("strategy_b_v2_partial_state.json");
        let feedback_path = dir.path().join("feedback_partial.jsonl");

        let deploy_key = SigningKey::from_bytes(&[83u8; 32]);
        let keys = BTreeMap::from([("deploy-key-1".to_string(), deploy_key.verifying_key())]);
        let feedback_key = SigningKey::from_bytes(&[84u8; 32]);

        let ensemble = make_high_score_ensemble(2.0);
        let mut bundle = intake_bundle_for_test(now, &state_path, ensemble);
        if let RuntimeArtifact::GbdtWick { strategy } = &mut bundle.artifact {
            for p in &mut strategy.symbol_precisions {
                if p.symbol == "BTCUSDT" {
                    p.qty_step = 0.1;
                    p.min_order_qty = 0.1;
                }
            }
        }
        let bundle = bundle.finalize().expect("finalize partial bundle");

        let mut config = bybit_linear_runtime_config();
        config.engine.stale_us = 60_000_000;
        config.engine.intent_max_latency_us = 60_000_000;
        config.risk.staleness_threshold_us = 60_000_000;
        config.venues[0].execution_config = Some(
            serde_yaml::from_str(
                r#"
simulation_mode: trade_through
trade_through:
  fill_model:
    kind: power_prob_partial
    queue_ahead_usd: "5000"
    power: 2
  min_partial_fill_notional_usd: "5"
  burst_extra_delay_ms: 500
  burst_trade_rate_per_sec: 5
"#,
            )
            .expect("stress yaml"),
        );

        let env = envelope_for(
            now,
            &bundle,
            "dep-gbdt-partial-attr",
            "nonce-gbdt-partial-attr",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &deploy_key).expect("sign");
        let request = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle,
        )
        .expect("intake succeeds");

        let merged_tt: TradeThroughPaperConfig = serde_yaml::from_value(
            config.venues[0]
                .execution_config
                .as_ref()
                .and_then(serde_yaml::Value::as_mapping)
                .and_then(|m| m.get(serde_yaml::Value::String("trade_through".into())))
                .expect("merged trade_through")
                .clone(),
        )
        .expect("deserialize merged trade_through");

        let (mut ingester, mut consumer) = EventIngester::new(IngestionConfig {
            stale_threshold_us: u64::MAX,
            ..Default::default()
        });
        consumer.set_trade_stream_mode(TradeStreamMode::None);
        let runtime = SystemBuilder::new(config)
            .register_event_consumer(consumer)
            .auto_register_adapters_strict()
            .expect("strict registration")
            .build();
        let (engine_queues, mut worker_queues) = create_execution_queues(ExecutionQueueConfig {
            intent_queue_capacity: 512,
            event_queue_capacity: 512,
            ..Default::default()
        });
        let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (execution_rx, market_reader, account_reader) = {
            let mut engine = runtime.engine.lock().await;
            engine.set_execution_queues(engine_queues);
            engine.set_execution_control_sender(control_tx);
            (
                engine.subscribe_execution_events(),
                engine.market_reader(),
                engine.account_reader(),
            )
        };
        let feedback_log =
            RuntimeFeedbackLog::open(&feedback_path, "feedback-key-1", feedback_key.clone())
                .expect("open feedback log");
        let runtime_truth_reader = snapshot::SnapshotContainer::new(engine::RuntimeTruthStatus {
            reconciliation_complete: true,
            reconciliation_healthy: true,
            observed_at_us: hft_core::now_micros(),
            account_id: Some(AccountId(request.account_id.clone())),
        })
        .reader();
        let observer = RuntimeAttributionObserver::new(
            execution_rx,
            market_reader,
            account_reader,
            runtime_truth_reader,
            request.clone(),
            feedback_log,
            u64::MAX,
        );
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let observer_handle = tokio::spawn(observer.run(shutdown_rx));

        let account_id = AccountId(request.account_id.clone());
        let mut engine = runtime.engine.lock().await;
        let mut sim =
            SimulatedExecutionClient::with_trade_through_paper(VenueId::BYBIT_LINEAR, merged_tt);
        assert!(sim.bind_market_reader(engine.market_reader()));
        sim.connect().await.expect("sim connect");
        let mut sim_stream = sim.execution_stream().await.expect("sim stream");

        // Warmup with BTCUSDT @ 250.0 so $250 slot -> qty = 1.0 @ 245.0 (qty_step = 0.1).
        let base_now_us = hft_core::now_micros();
        let t0_ms: i64 = ((base_now_us / 1_000) as i64 / MINUTE_MS) * MINUTE_MS;
        for (idx, sym) in STRATEGY_B_36_SYMBOLS.iter().enumerate() {
            let (bid, ask) = if *sym == "BTCUSDT" {
                (Decimal::new(24995, 2), Decimal::new(25005, 2))
            } else {
                (Decimal::new(9995, 2), Decimal::new(10005, 2))
            };
            ingester
                .ingest(snapshot_event(sym, bid, ask, 1 + idx as u64, base_now_us))
                .unwrap();
        }
        engine.tick().unwrap();

        let first_open_ms = t0_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
        let historical_steps = WARMUP_BARS_REQUIRED - 1;
        for step in 0..historical_steps {
            let open_ms = first_open_ms + (step as i64) * MINUTE_MS;
            for sym in STRATEGY_B_36_SYMBOLS {
                let (o, h, l, c) = if sym == "BTCUSDT" {
                    (
                        Decimal::from(250),
                        Decimal::new(2505, 1),
                        Decimal::new(2495, 1),
                        Decimal::from(250),
                    )
                } else {
                    (
                        Decimal::from(100),
                        Decimal::new(1005, 1),
                        Decimal::new(995, 1),
                        Decimal::from(100),
                    )
                };
                ingester
                    .ingest(bar_event(sym, open_ms, o, h, l, c, None))
                    .unwrap();
            }
            engine.tick().unwrap();
        }

        // Refresh L1 book snapshots after historical warmup so paper execution always sees a fresh book.
        let req_t_us = hft_core::now_micros();
        for (idx, sym) in STRATEGY_B_36_SYMBOLS.iter().enumerate() {
            let (bid, ask) = if *sym == "BTCUSDT" {
                (Decimal::new(24995, 2), Decimal::new(25005, 2))
            } else {
                (Decimal::new(9995, 2), Decimal::new(10005, 2))
            };
            ingester
                .ingest(snapshot_event(sym, bid, ask, 100 + idx as u64, req_t_us))
                .unwrap();
        }
        engine.tick().unwrap();

        let live_open_ms = first_open_ms + (historical_steps as i64) * MINUTE_MS;
        for sym in STRATEGY_B_36_SYMBOLS {
            let (o, h, l, c) = if sym == "BTCUSDT" {
                (
                    Decimal::from(250),
                    Decimal::new(2505, 1),
                    Decimal::new(2495, 1),
                    Decimal::from(250),
                )
            } else {
                (
                    Decimal::from(100),
                    Decimal::new(1005, 1),
                    Decimal::new(995, 1),
                    Decimal::from(100),
                )
            };
            ingester
                .ingest(bar_event(sym, live_open_ms, o, h, l, c, Some(req_t_us)))
                .unwrap();
        }
        engine.tick().unwrap();
        let armed = drain_all_envelopes(&mut worker_queues);
        let btc_env = armed
            .iter()
            .find(|e| e.intent.symbol == Symbol::new("BTCUSDT"))
            .expect("BTC bid");
        assert_eq!(btc_env.intent.quantity.0, Decimal::ONE);
        assert_eq!(btc_env.intent.price, Some(Price(Decimal::from(245))));

        let t_place = Instant::now();
        let btc_bid_oid = sim.place_order_envelope(btc_env).await.expect("place bid");
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }

        // Clip 1 (0.1) + Clip 2 (0.2) -> cumulative 0.3 exact Decimal!
        let view = engine.market_reader().load();
        let make_qty_trade = |px: Decimal, qty: Decimal, ts_us: u64, id: &str| Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: ts_us,
            price: Price(px),
            quantity: Quantity(qty),
            side: Side::Sell,
            trade_id: id.to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(ts_us)),
                exchange_trade: Some(hft_core::ExchangeTradeTimestamp::new(ts_us)),
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(ts_us)),
                exchange_publish: None,
            },
            aggregate: None,
        };
        sim.process_trade_at(
            &make_qty_trade(
                Decimal::from(244),
                Decimal::new(1025, 2),
                req_t_us + 260_000,
                "clip-1",
            ),
            &view,
            t_place + StdDuration::from_millis(260),
            req_t_us + 260_000,
        )
        .await
        .unwrap();
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }
        sim.process_trade_at(
            &make_qty_trade(
                Decimal::from(244),
                Decimal::new(2050, 2),
                req_t_us + 320_000,
                "clip-2",
            ),
            &view,
            t_place + StdDuration::from_millis(320),
            req_t_us + 320_000,
        )
        .await
        .unwrap();
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }

        // Unsent TP1 was dropped locally -> single TP2 for exact 0.3!
        let tp_now_us = hft_core::now_micros();
        ingester
            .ingest(snapshot_event(
                "BTCUSDT",
                Decimal::new(24900, 2),
                Decimal::new(24950, 2),
                200,
                tp_now_us,
            ))
            .unwrap();
        engine.tick().unwrap();
        let tp_envs = drain_all_envelopes(&mut worker_queues);
        assert_eq!(tp_envs.len(), 1);
        assert_eq!(tp_envs[0].intent.quantity.0, Decimal::new(3, 1));
        let tp_oid = sim
            .place_order_envelope(&tp_envs[0])
            .await
            .expect("place tp");
        let t_tp = Instant::now();
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }

        // Partial TP fill (0.1) -> 0.2 remaining -> SL cancels resting entry bid + TP -> SL IOC closes 0.2!
        let tp_view = engine.market_reader().load();
        sim.process_trade_at(
            &make_qty_trade(
                Decimal::from(251),
                Decimal::from(35),
                tp_now_us + 260_000,
                "tp-part",
            ),
            &tp_view,
            t_tp + StdDuration::from_millis(260),
            tp_now_us + 260_000,
        )
        .await
        .unwrap();
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }

        let sl_now_us = hft_core::now_micros();
        ingester
            .ingest(snapshot_event(
                "BTCUSDT",
                Decimal::from(225),
                Decimal::new(2255, 1),
                201,
                sl_now_us,
            ))
            .unwrap();
        ingester
            .ingest(MarketEvent::Trade(make_qty_trade(
                Decimal::from(225),
                Decimal::ONE,
                sl_now_us,
                "sl-crash",
            )))
            .unwrap();
        engine.tick().unwrap();

        let mut canceled = Vec::new();
        while let Ok(cmd) = control_rx.try_recv() {
            if let ControlCommand::CancelOrders { targets, .. } = cmd {
                canceled.extend(targets.into_iter().map(|t| t.order_id));
            }
        }
        assert!(canceled.contains(&btc_bid_oid));
        assert!(canceled.contains(&tp_oid));
        let t_c = Instant::now();
        for oid in &canceled {
            let _ = sim.cancel_order(oid).await;
        }
        let sl_view = engine.market_reader().load();
        sim.tick_at(
            &sl_view,
            t_c + StdDuration::from_millis(800),
            sl_now_us + 800_000,
        )
        .await
        .unwrap();
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }
        ingester
            .ingest(snapshot_event(
                "BTCUSDT",
                Decimal::from(225),
                Decimal::new(2255, 1),
                202,
                hft_core::now_micros(),
            ))
            .unwrap();
        engine.tick().unwrap();
        let ioc_envs = drain_all_envelopes(&mut worker_queues);
        assert_eq!(ioc_envs.len(), 1);
        assert_eq!(ioc_envs[0].intent.quantity.0, Decimal::new(2, 1));
        let t_ioc = Instant::now();
        let _ioc_oid = sim
            .place_order_envelope(&ioc_envs[0])
            .await
            .expect("place sl ioc");
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }
        let ioc_view = engine.market_reader().load();
        sim.tick_at(
            &ioc_view,
            t_ioc + StdDuration::from_millis(800),
            hft_core::now_micros() + 800_000,
        )
        .await
        .unwrap();
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }

        assert_eq!(
            engine
                .account_reader()
                .load()
                .positions
                .get(&Symbol::new("BTCUSDT"))
                .map(|p| p.quantity.0)
                .unwrap_or(Decimal::ZERO),
            Decimal::ZERO
        );
        sim.disconnect().await.unwrap();
        drop(engine);

        let _ = shutdown_tx.send(());
        observer_handle
            .await
            .expect("observer task")
            .expect("observer run");

        let raw = std::fs::read_to_string(&feedback_path).expect("read attribution log");
        let events: Vec<SignedRuntimeAttributionEvent> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).expect("parse attribution event"))
            .collect();
        let fill_events: Vec<_> = events
            .iter()
            .filter(|e| e.event.kind == AttributionKind::Fill)
            .collect();
        assert_eq!(
            fill_events.len(),
            4,
            "RuntimeAttributionObserver must record all 4 fill slices (clip1, clip2, partial TP, SL IOC)"
        );
        let feedback_keys =
            BTreeMap::from([("feedback-key-1".to_string(), feedback_key.verifying_key())]);
        for ev in &events {
            verify_runtime_attribution_event(ev, &feedback_keys)
                .expect("valid attribution signature");
        }
    }
}

fn binance_usdm_gbdt_wick_strategy() -> RuntimeGbdtWickStrategy {
    let mut strategy = gbdt_wick_strategy();
    strategy.mission_id = "strategy-b-v2-binance-usdm-paper".to_string();
    strategy.precommit_id =
        "binance-gbdt-wick-precommit:strategy-b-v2-binance-usdm-paper".to_string();
    strategy.venue = "binance".to_string();
    strategy.market = "usdm".to_string();
    strategy.maker_fee_bps = 2.0;
    strategy.taker_fee_bps = 5.0;
    strategy
}

fn binance_usdm_gbdt_wick_bundle(now: DateTime<Utc>) -> RuntimeBundle {
    RuntimeBundle {
        schema_version: "monday.runtime_bundle.v1".to_string(),
        source_bundle_hash: "a".repeat(64),
        bundle_id: "bundle-strategy-b-v2-binance-usdm".to_string(),
        candidate_id: "sv:strategy-b-gbdt-v2".to_string(),
        candidate_content_hash: "b".repeat(64),
        dataset_manifest_id: hft_model_runtime::ManifestId::new("ds-binance-usdm-202612").unwrap(),
        evaluator_version: "sealed-holdout-v5".to_string(),
        evaluation_protocol_hash: "c".repeat(64),
        evaluator_config_hash: "d".repeat(64),
        evaluation_metrics_hash: "e".repeat(64),
        sealed_evaluation_hash: "f".repeat(64),
        artifact: RuntimeArtifact::GbdtWick {
            strategy: Box::new(binance_usdm_gbdt_wick_strategy()),
        },
        bundle_hash: String::new(),
        created_at: now,
    }
    .finalize()
    .expect("valid binance usdm gbdt wick bundle finalizes")
}

fn binance_usdm_runtime_config() -> runtime::SystemConfig {
    let catalog = STRATEGY_B_36_SYMBOLS
        .iter()
        .map(|symbol| format!("{symbol}@BINANCE_FUTURES"))
        .collect::<Vec<_>>();
    let mut config: runtime::SystemConfig = serde_json::from_value(serde_json::json!({
        "engine": {},
        "venues": [{
            "name": "binance",
            "account_id": "binance_usdm_paper",
            "venue_type": "Binance",
            "ws_public": "wss://fstream.binance.com/ws",
            "ws_private": null,
            "rest": "https://fapi.binance.com",
            "api_key": null,
            "secret": null,
            "passphrase": null,
            "execution_mode": "Paper",
            "capabilities": {
                "ws_order_placement": false,
                "snapshot_crc": false,
                "all_in_one_topics": false,
                "private_ws_heartbeat": false
            },
            "inst_type": "usdm",
            "simulate_execution": false,
            "symbol_catalog": catalog
        }],
        "strategies": [],
        "risk": {
            "risk_type": "Enhanced",
            "global_position_limit": "100000",
            "global_notional_limit": "2000",
            "max_orders_per_second": 20,
            "staleness_threshold_us": 10000000,
            "max_daily_loss": "500"
        },
        "quotes_only": true,
        "router": null,
        "infra": null
    }))
    .expect("valid binance usdm SystemConfig");
    config.engine.intent_max_latency_us = 1_000_000;
    config
}

fn binance_envelope_for(
    now: DateTime<Utc>,
    bundle: &RuntimeBundle,
    deployment_id: &str,
    nonce: &str,
    mode: AllowedIntentType,
    approval_class: ApprovalClass,
    instruments: Vec<String>,
) -> DeploymentEnvelope {
    let mut env = envelope_for(
        now,
        bundle,
        deployment_id,
        nonce,
        mode,
        approval_class,
        instruments,
    );
    env.account_id = "binance_usdm_paper".to_string();
    env.venue = "binance".to_string();
    env
}

#[test]
fn binance_usdm_gbdt_wick_paper_and_shadow_signed_intake_wires_full_runtime_contract_zero_secrets()
{
    let now = ts("2026-12-09T12:00:00Z");
    let key = SigningKey::from_bytes(&[51_u8; 32]);
    let keys = trusted_keys(&key);
    let state_dir = tempdir().unwrap();
    let mut bundle = binance_usdm_gbdt_wick_bundle(now);
    if let RuntimeArtifact::GbdtWick { strategy } = &mut bundle.artifact {
        strategy.state_path = Some(
            state_dir
                .path()
                .join("state.json")
                .to_string_lossy()
                .into_owned(),
        );
    }
    let bundle = bundle.finalize().unwrap();

    for (mode_intent, approval_class, expected_mode, nonce) in [
        (
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            ActivationMode::Paper,
            "nonce-binance-gbdt-paper-1",
        ),
        (
            AllowedIntentType::StartShadow,
            ApprovalClass::Shadow,
            ActivationMode::Shadow,
            "nonce-binance-gbdt-shadow-1",
        ),
    ] {
        let dir = tempdir().expect("tempdir");
        let mut config = binance_usdm_runtime_config();
        let mut reversed_instruments = symbols_36();
        reversed_instruments.reverse();
        let env = binance_envelope_for(
            now,
            &bundle,
            "dep-binance-gbdt-wick",
            nonce,
            mode_intent,
            approval_class,
            reversed_instruments,
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign envelope");

        let request = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .expect("binance usdm gbdt wick Paper/Shadow intake succeeds with zero secrets");

        assert_eq!(request.mode, expected_mode);
        assert_eq!(request.artifact, ActivationArtifact::GbdtWick);
        assert_eq!(request.venue, "binance");
        assert_eq!(request.market.as_deref(), Some("usdm"));
        assert!(!config.quotes_only);
        assert_eq!(config.venues.len(), 1);
        let venue = &config.venues[0];
        assert!(venue.simulate_execution);
        assert_eq!(venue.execution_mode.as_deref(), Some("Paper"));
        assert_eq!(venue.inst_type.as_deref(), Some("usdm"));
        assert!(venue.api_key.is_none());
        assert!(venue.secret.is_none());
        assert!(venue.passphrase.is_none());
        assert!(venue.secret_ref_api_key.is_none());
        assert!(venue.secret_ref_secret.is_none());
        assert!(venue.secret_ref_passphrase.is_none());

        let data_map = venue
            .data_config
            .as_ref()
            .and_then(serde_yaml::Value::as_mapping)
            .expect("binance data_config mapping");
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("subscribe_kline_1m".into()))
                .and_then(serde_yaml::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("warmup_kline_1m_bars".into()))
                .and_then(serde_yaml::Value::as_u64),
            Some(1500)
        );
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("depth_levels".into()))
                .and_then(serde_yaml::Value::as_u64),
            Some(1)
        );

        let exec_map = venue
            .execution_config
            .as_ref()
            .and_then(serde_yaml::Value::as_mapping)
            .expect("binance execution_config mapping");
        assert_eq!(
            exec_map
                .get(serde_yaml::Value::String("market".into()))
                .and_then(serde_yaml::Value::as_str),
            Some("usdm")
        );
        assert_eq!(
            exec_map
                .get(serde_yaml::Value::String("simulation_mode".into()))
                .and_then(serde_yaml::Value::as_str),
            Some("trade_through")
        );
        let tt: runtime::TradeThroughPaperConfig = serde_yaml::from_value(
            exec_map
                .get(serde_yaml::Value::String("trade_through".into()))
                .expect("trade_through config")
                .clone(),
        )
        .expect("deserialize TradeThroughPaperConfig");
        assert_eq!(tt.fill_delay_ms, 250);
        assert_eq!(tt.cancel_delay_ms, 250);
        assert!(tt.post_only_reject_on_cross);
        assert!(tt.strict_trade_through);
        assert_eq!(tt.maker_fee_bps, Decimal::new(20, 1));
        assert_eq!(tt.taker_fee_bps, Decimal::new(50, 1));
        assert_eq!(tt.symbol_qty_steps.len(), 36);

        assert_eq!(config.risk.starting_balance, Some(Decimal::from(1_000)));
        assert_eq!(config.risk.max_concurrent_positions, Some(4));
        assert_eq!(
            config.risk.max_pending_order_notional,
            Some(Decimal::from(9_000))
        );
        assert_eq!(config.risk.global_notional_limit, Decimal::from(1_000));
        let sentinel_dd = resolve_sentinel_drawdown_thresholds(&config, true, None);
        assert_eq!(sentinel_dd.stop_pct, 15.0);
        assert_eq!(sentinel_dd.emergency_pct, 15.0);

        assert_eq!(config.strategies.len(), 1);
        assert_eq!(
            config.strategies[0].name,
            "bundle-strategy-b-v2-binance-usdm"
        );
        match &config.strategies[0].params {
            runtime::StrategyParams::GbdtWick {
                target_venue,
                init_timestamp_ms,
                ..
            } => {
                assert_eq!(*target_venue, hft_core::VenueId::BINANCE_FUTURES);
                assert_eq!(*init_timestamp_ms, now.timestamp_millis());
            }
            other => panic!("expected StrategyParams::GbdtWick, got {other:?}"),
        }
        assert_eq!(
            config
                .strategy_accounts
                .get("bundle-strategy-b-v2-binance-usdm")
                .map(String::as_str),
            Some("binance_usdm_paper")
        );

        #[cfg(all(feature = "binance-data", feature = "gbdt-wick-strategy"))]
        {
            runtime::SystemBuilder::new(config)
                .auto_register_adapters_strict()
                .expect("strict runtime registration succeeds with binance-data + gbdt-wick-strategy (zero binance-execution)");
        }
    }
}

#[test]
fn binance_usdm_preserves_opt_in_stress_config_and_hard_locks_live_small_and_mismatches() {
    let now = ts("2026-12-09T12:00:00Z");
    let key = SigningKey::from_bytes(&[61_u8; 32]);
    let keys = trusted_keys(&key);
    let bundle = binance_usdm_gbdt_wick_bundle(now);

    // 1. Opt-in PR #1493 stress config fields survive intake while Binance VIP0 fees (2.0/5.0)
    //    and baseline parameters remain immutable.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = binance_usdm_runtime_config();
        config.venues[0].execution_config = Some(
            serde_yaml::from_str(
                r#"
market: usdm
simulation_mode: trade_through
trade_through:
  fill_delay_ms: 1
  cancel_delay_ms: 1
  post_only_reject_on_cross: false
  strict_trade_through: false
  maker_fee_bps: "0"
  taker_fee_bps: "0"
  fill_model:
    kind: power_prob_partial
    queue_ahead_usd: "5000"
    power: 2
  tp_queue_ahead_usd: "8000"
  min_partial_fill_notional_usd: "5"
  burst_extra_delay_ms: 500
  burst_trade_rate_per_sec: 20
  burst_feed_lag_threshold_ms: 120
  feed_lag_delay_multiplier: 1.5
  max_burst_extra_delay_ms: 1500
"#,
            )
            .expect("stress yaml"),
        );

        let env = binance_envelope_for(
            now,
            &bundle,
            "dep-binance-stress",
            "nonce-binance-stress",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .expect("opt-in stress intake succeeds");

        let exec_map = config.venues[0]
            .execution_config
            .as_ref()
            .and_then(serde_yaml::Value::as_mapping)
            .expect("execution_config");
        let tt: runtime::TradeThroughPaperConfig = serde_yaml::from_value(
            exec_map
                .get(serde_yaml::Value::String("trade_through".into()))
                .expect("trade_through")
                .clone(),
        )
        .expect("deserialize TradeThroughPaperConfig");
        assert_eq!(tt.fill_delay_ms, 250);
        assert_eq!(tt.cancel_delay_ms, 250);
        assert!(tt.post_only_reject_on_cross);
        assert!(tt.strict_trade_through);
        assert_eq!(tt.maker_fee_bps, Decimal::new(20, 1));
        assert_eq!(tt.taker_fee_bps, Decimal::new(50, 1));
        assert_eq!(
            tt.fill_model,
            runtime::TradeThroughFillModel::PowerProbPartial {
                queue_ahead_usd: Decimal::from(5_000),
                power: 2,
            }
        );
        assert_eq!(tt.tp_queue_ahead_usd, Some(Decimal::from(8_000)));
        assert_eq!(tt.min_partial_fill_notional_usd, Decimal::from(5));
        assert_eq!(tt.burst_extra_delay_ms, 500);
        assert_eq!(tt.burst_trade_rate_per_sec, 20);
        assert_eq!(tt.burst_feed_lag_threshold_ms, 120);
        assert!((tt.feed_lag_delay_multiplier - 1.5).abs() < 1e-12);
        assert_eq!(tt.max_burst_extra_delay_ms, 1_500);
        assert_eq!(tt.symbol_qty_steps.len(), 36);
    }

    // 2. StartLiveSmall + HumanApprovedLiveSmall MUST remain hard-rejected on BINANCE_FUTURES.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = binance_usdm_runtime_config();
        let env = binance_envelope_for(
            now,
            &bundle,
            "dep-binance-live-small",
            "nonce-binance-live-small",
            AllowedIntentType::StartLiveSmall,
            ApprovalClass::HumanApprovedLiveSmall,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
        assert!(err
            .to_string()
            .contains("live-small activation is disabled"));
    }

    // 3. SameClassAutoLiveSmall MUST remain hard-rejected on BINANCE_FUTURES.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = binance_usdm_runtime_config();
        let env = binance_envelope_for(
            now,
            &bundle,
            "dep-binance-auto-live-small",
            "nonce-binance-auto-live-small",
            AllowedIntentType::StartLiveSmall,
            ApprovalClass::SameClassAutoLiveSmall,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            IntakeError::Domain(GovernanceError::ApprovalEvidenceMismatch)
        ));
    }

    // 4. Wrong Binance taker fee (5.5 instead of 5.0) MUST fail closed.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = binance_usdm_runtime_config();
        let mut bad_strategy = binance_usdm_gbdt_wick_strategy();
        bad_strategy.taker_fee_bps = 5.5;
        let bad_bundle = RuntimeBundle {
            artifact: RuntimeArtifact::GbdtWick {
                strategy: Box::new(bad_strategy),
            },
            bundle_hash: String::new(),
            ..bundle.clone()
        }
        .finalize()
        .expect("bundle hash finalizes");
        let env = binance_envelope_for(
            now,
            &bad_bundle,
            "dep-binance-bad-fee",
            "nonce-binance-bad-fee",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bad_bundle,
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
        assert!(err.to_string().contains("taker_fee_bps"));
    }

    // 5. Non-canonical Spot endpoints or conflicting execution_config.market MUST fail closed.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = binance_usdm_runtime_config();
        config.venues[0].rest = Some("https://api.binance.com".to_string());
        let env = binance_envelope_for(
            now,
            &bundle,
            "dep-binance-spot-endpoint",
            "nonce-binance-spot-endpoint",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
    }
    {
        let dir = tempdir().expect("tempdir");
        let mut config = binance_usdm_runtime_config();
        config.venues[0].execution_config = Some(serde_yaml::from_str("market: spot").unwrap());
        let env = binance_envelope_for(
            now,
            &bundle,
            "dep-binance-spot-exec-market",
            "nonce-binance-spot-exec-market",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
    }

    // 6. Cross-venue spoofing (Bybit bundle onto Binance runtime) MUST fail closed.
    {
        let dir = tempdir().expect("tempdir");
        let mut config = binance_usdm_runtime_config();
        let bybit_bundle = gbdt_wick_bundle(now);
        let env = binance_envelope_for(
            now,
            &bybit_bundle,
            "dep-binance-spoof-bybit",
            "nonce-binance-spoof-bybit",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
        let err = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bybit_bundle,
        )
        .unwrap_err();
        assert!(matches!(err, IntakeError::Activation(_)));
    }
}

#[cfg(all(feature = "binance-data", feature = "gbdt-wick-strategy"))]
mod binance_usdm_full_stack_boot_e2e {
    use super::*;
    use engine::{
        create_execution_queues,
        dataflow::{EventIngester, IngestionConfig},
        ExecutionQueueConfig,
    };
    use governance::attribution::{
        verify_runtime_attribution_event, AttributionKind, AttributionOutcome,
        SignedRuntimeAttributionEvent,
    };
    use hft_core::{AccountId, Price, Quantity, Side, Symbol, TimeInForce, VenueId};
    use hft_live::deployment_envelope::RuntimeFeedbackLog;
    use hft_live::runtime_attribution::RuntimeAttributionObserver;
    use hft_model_runtime::gbdt::LIGHTGBM_ENSEMBLE_SCHEMA_V1;
    use ports::{
        AggregatedBar, BookLevel, ExecutionClient, ExecutionEvent, MarketEvent, MarketSnapshot,
        Trade, TradeStreamMode,
    };
    use runtime::{SimulatedExecutionClient, SystemBuilder, TradeThroughPaperConfig};
    use std::pin::Pin;
    use std::time::Duration as StdDuration;
    use tokio::sync::oneshot;
    use tokio::time::Instant;

    const MINUTE_MS: i64 = 60_000;
    const WARMUP_BARS_REQUIRED: usize = 1_445;

    fn make_high_score_ensemble(leaf_logit: f64) -> LightGbmEnsembleV1 {
        let feature_names: Vec<String> = super::load_committed_strategy_b_model().feature_names;
        let make_booster = |objective: &str, leaf: f64| {
            format!(
                "tree\nversion=v4\nnum_class=1\nnum_tree_per_iteration=1\nmax_feature_idx=50\nobjective={objective}\n\nTree=0\nnum_leaves=1\nnum_cat=0\nleaf_value={leaf}\nis_linear=0\nshrinkage=1\nend of trees\n"
            )
        };
        LightGbmEnsembleV1 {
            schema_version: LIGHTGBM_ENSEMBLE_SCHEMA_V1.to_string(),
            model_id: "e2e_binance_gbdt_wick_model".to_string(),
            model_sha256: "f".repeat(64),
            feature_names,
            lgbm_clf_std_model: make_booster("binary sigmoid:1", leaf_logit),
            lgbm_clf_et_model: make_booster("binary sigmoid:1", leaf_logit),
            lgbm_reg_huber_model: make_booster("huber", leaf_logit * 100.0),
            rolling_seed_scores: vec![0.50; 25],
            rolling_seed_scores_120: None,
        }
    }

    fn usdm_snapshot_event(
        sym: &str,
        bid: Decimal,
        ask: Decimal,
        seq: u64,
        ts_us: u64,
    ) -> MarketEvent {
        MarketEvent::Snapshot(MarketSnapshot {
            symbol: Symbol::new(sym),
            timestamp: ts_us,
            bids: vec![BookLevel {
                price: Price(bid),
                quantity: Quantity(Decimal::from(100)),
            }],
            asks: vec![BookLevel {
                price: Price(ask),
                quantity: Quantity(Decimal::from(100)),
            }],
            sequence: seq,
            source_venue: Some(VenueId::BINANCE_FUTURES),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(ts_us)),
                exchange_trade: None,
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(ts_us)),
                exchange_publish: None,
            },
            provider_identity: None,
            is_synthetic: false,
        })
    }

    fn usdm_bar_event(sym: &str, open_ms: i64, local_recv_us: Option<u64>) -> MarketEvent {
        let open_us = (open_ms as u64) * 1_000;
        let close_us = ((open_ms + MINUTE_MS) as u64) * 1_000;
        MarketEvent::Bar(AggregatedBar {
            symbol: Symbol::new(sym),
            interval_ms: 60_000,
            open_time: open_us,
            close_time: close_us,
            open: Price(Decimal::from(100)),
            high: Price(Decimal::new(1005, 1)),
            low: Price(Decimal::new(995, 1)),
            close: Price(Decimal::from(100)),
            volume: Quantity(Decimal::from(100)),
            quote_volume: Some(Decimal::from(10_000)),
            trade_count: 100,
            source_venue: Some(VenueId::BINANCE_FUTURES),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(close_us)),
                exchange_trade: None,
                local_receive: local_recv_us.map(hft_core::LocalReceiveTimestamp::new),
                exchange_publish: None,
            },
        })
    }

    #[tokio::test]
    async fn binance_usdm_deployment_intake_to_system_builder_and_attribution_e2e() {
        let now_ms = (hft_core::now_micros() / 1_000) as i64;
        let now = DateTime::<Utc>::from_timestamp_millis(now_ms).expect("valid utc now");
        let dir = tempdir().expect("tempdir");
        let state_path = dir.path().join("binance_strategy_b_v2_state.json");
        let feedback_path = dir.path().join("binance_feedback.jsonl");

        let deploy_key = SigningKey::from_bytes(&[71_u8; 32]);
        let keys = trusted_keys(&deploy_key);
        let mut strategy = binance_usdm_gbdt_wick_strategy();
        strategy.model = make_high_score_ensemble(2.0);
        strategy.state_path = Some(state_path.to_string_lossy().to_string());
        for precision in &mut strategy.symbol_precisions {
            precision.qty_step = 0.01;
            precision.min_order_qty = 0.01;
        }
        let bundle = RuntimeBundle {
            artifact: RuntimeArtifact::GbdtWick {
                strategy: Box::new(strategy),
            },
            bundle_hash: String::new(),
            ..binance_usdm_gbdt_wick_bundle(now)
        }
        .finalize()
        .expect("finalize binance test bundle");

        let mut config = binance_usdm_runtime_config();
        config.engine.stale_us = 60_000_000;
        config.engine.intent_max_latency_us = 60_000_000;
        config.risk.staleness_threshold_us = 60_000_000;

        let env = binance_envelope_for(
            now,
            &bundle,
            "dep-binance-e2e-1",
            "nonce-binance-e2e-1",
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &deploy_key).expect("sign");
        let request = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle,
        )
        .expect("binance usdm DeploymentIntake::prepare succeeds");

        let merged_tt: TradeThroughPaperConfig = serde_yaml::from_value(
            config.venues[0]
                .execution_config
                .as_ref()
                .and_then(serde_yaml::Value::as_mapping)
                .and_then(|m| m.get(serde_yaml::Value::String("trade_through".into())))
                .expect("merged trade_through")
                .clone(),
        )
        .expect("deserialize merged trade_through");
        assert_eq!(merged_tt.maker_fee_bps, Decimal::new(20, 1));
        assert_eq!(merged_tt.taker_fee_bps, Decimal::new(50, 1));

        let (mut ingester, mut consumer) = EventIngester::new(IngestionConfig {
            stale_threshold_us: u64::MAX,
            ..Default::default()
        });
        consumer.set_trade_stream_mode(TradeStreamMode::None);
        let runtime = SystemBuilder::new(config)
            .register_event_consumer(consumer)
            .auto_register_adapters_strict()
            .expect("strict binance-data + gbdt-wick-strategy registration")
            .build();
        let (engine_queues, mut worker_queues) = create_execution_queues(ExecutionQueueConfig {
            intent_queue_capacity: 512,
            event_queue_capacity: 512,
            ..Default::default()
        });
        let (control_tx, _control_rx) = tokio::sync::mpsc::unbounded_channel();
        let feedback_key = SigningKey::from_bytes(&[73_u8; 32]);
        let feedback_log =
            RuntimeFeedbackLog::open(&feedback_path, "binance-feedback-1", feedback_key.clone())
                .expect("open feedback log");
        let (execution_rx, market_reader, account_reader) = {
            let mut engine = runtime.engine.lock().await;
            engine.set_execution_queues(engine_queues);
            engine.set_execution_control_sender(control_tx);
            (
                engine.subscribe_execution_events(),
                engine.market_reader(),
                engine.account_reader(),
            )
        };

        let runtime_truth_reader = snapshot::SnapshotContainer::new(engine::RuntimeTruthStatus {
            reconciliation_complete: true,
            reconciliation_healthy: true,
            observed_at_us: hft_core::now_micros(),
            account_id: Some(AccountId(request.account_id.clone())),
        })
        .reader();
        let observer = RuntimeAttributionObserver::new(
            execution_rx,
            market_reader,
            account_reader,
            runtime_truth_reader,
            request.clone(),
            feedback_log,
            u64::MAX,
        );
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let observer_handle = tokio::spawn(observer.run(shutdown_rx));

        let account_id = AccountId(request.account_id.clone());
        let mut engine = runtime.engine.lock().await;
        let mut sim =
            SimulatedExecutionClient::with_trade_through_paper(VenueId::BINANCE_FUTURES, merged_tt);
        assert!(sim.bind_market_reader(engine.market_reader()));
        sim.connect().await.expect("sim connect");
        let mut sim_stream = sim.execution_stream().await.expect("sim stream");

        let base_now_us = hft_core::now_micros();
        let t0_ms: i64 = ((base_now_us / 1_000) as i64 / MINUTE_MS) * MINUTE_MS;
        for (idx, sym) in STRATEGY_B_36_SYMBOLS.iter().enumerate() {
            ingester
                .ingest(usdm_snapshot_event(
                    sym,
                    Decimal::new(9995, 2),
                    Decimal::new(10005, 2),
                    1 + idx as u64,
                    base_now_us,
                ))
                .unwrap();
        }
        engine.tick().unwrap();

        let first_open_ms = t0_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
        let historical_steps = WARMUP_BARS_REQUIRED - 1;
        for step in 0..historical_steps {
            let open_ms = first_open_ms + (step as i64) * MINUTE_MS;
            for sym in STRATEGY_B_36_SYMBOLS {
                ingester.ingest(usdm_bar_event(sym, open_ms, None)).unwrap();
            }
            engine.tick().unwrap();
        }

        // Refresh L1 book snapshots after historical warmup before emitting the live minute-T bars.
        let req_t_us = hft_core::now_micros();
        for (idx, sym) in STRATEGY_B_36_SYMBOLS.iter().enumerate() {
            ingester
                .ingest(usdm_snapshot_event(
                    sym,
                    Decimal::new(9995, 2),
                    Decimal::new(10005, 2),
                    100 + idx as u64,
                    req_t_us,
                ))
                .unwrap();
        }
        engine.tick().unwrap();

        let live_open_ms = first_open_ms + (historical_steps as i64) * MINUTE_MS;
        for sym in STRATEGY_B_36_SYMBOLS {
            ingester
                .ingest(usdm_bar_event(sym, live_open_ms, Some(req_t_us)))
                .unwrap();
        }
        engine.tick().unwrap();

        let mut envelopes = Vec::new();
        loop {
            let batch = worker_queues.receive_envelopes();
            if batch.is_empty() {
                break;
            }
            envelopes.extend(batch);
        }
        assert_eq!(envelopes.len(), 36);
        assert!(envelopes
            .iter()
            .all(|env| env.intent.target_venue == Some(VenueId::BINANCE_FUTURES)));
        assert!(envelopes
            .iter()
            .all(|env| env.intent.time_in_force == TimeInForce::PostOnly));

        let btc_env = envelopes
            .iter()
            .find(|e| e.intent.symbol == Symbol::new("BTCUSDT"))
            .expect("BTC bid");
        let t_place = Instant::now();
        sim.place_order_envelope(btc_env)
            .await
            .expect("place binance usdm bid");

        let drain = async |sim_stream: &mut ports::BoxStream<ExecutionEvent>| {
            let mut out = Vec::new();
            while let Ok(Some(Ok(ev))) = tokio::time::timeout(
                StdDuration::from_millis(5),
                std::future::poll_fn(|cx| Pin::as_mut(sim_stream).poll_next(cx)),
            )
            .await
            {
                out.push(ev);
            }
            out
        };
        for ev in drain(&mut sim_stream).await {
            let ev = match ev {
                ExecutionEvent::OrderNew {
                    order_id,
                    client_order_id,
                    account_id: None,
                    symbol,
                    side,
                    quantity,
                    requested_price,
                    arrival_price,
                    timestamp,
                    venue,
                    strategy_id,
                } => ExecutionEvent::OrderNew {
                    order_id,
                    client_order_id,
                    account_id: Some(account_id.clone()),
                    symbol,
                    side,
                    quantity,
                    requested_price,
                    arrival_price,
                    timestamp,
                    venue,
                    strategy_id,
                },
                other => other,
            };
            worker_queues.send_event(ev).unwrap();
            engine.tick().unwrap();
        }

        let view = engine.market_reader().load();
        sim.process_trade_at(
            &Trade {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: base_now_us + 260_000,
                price: Price(Decimal::new(9799, 2)),
                quantity: Quantity(Decimal::from(10)),
                side: Side::Sell,
                trade_id: "binance-agg-1".to_string(),
                source_venue: Some(VenueId::BINANCE_FUTURES),
                timestamps: hft_core::MarketDataTimestamps {
                    exchange_event: Some(hft_core::ExchangeEventTimestamp::new(
                        base_now_us + 260_000,
                    )),
                    exchange_trade: Some(hft_core::ExchangeTradeTimestamp::new(
                        base_now_us + 260_000,
                    )),
                    local_receive: Some(hft_core::LocalReceiveTimestamp::new(
                        base_now_us + 260_000,
                    )),
                    exchange_publish: None,
                },
                aggregate: None,
            },
            &view,
            t_place + StdDuration::from_millis(260),
            base_now_us + 260_000,
        )
        .await
        .unwrap();
        for ev in drain(&mut sim_stream).await {
            worker_queues.send_event(ev).unwrap();
            engine.tick().unwrap();
        }
        sim.disconnect().await.unwrap();
        drop(engine);

        shutdown_tx.send(()).unwrap();
        observer_handle
            .await
            .expect("observer join")
            .expect("observer clean exit");

        let trusted_feedback = BTreeMap::from([(
            "binance-feedback-1".to_string(),
            feedback_key.verifying_key(),
        )]);
        let feedback_events: Vec<governance::attribution::RuntimeAttributionEvent> =
            std::fs::read_to_string(&feedback_path)
                .expect("read binance feedback.jsonl")
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| {
                    let signed: SignedRuntimeAttributionEvent =
                        serde_json::from_str(line).expect("parse feedback line");
                    verify_runtime_attribution_event(&signed, &trusted_feedback)
                        .expect("verify signature")
                        .into_event()
                })
                .collect();
        let usdm_fills: Vec<_> = feedback_events
            .iter()
            .filter(|ev| {
                ev.kind == AttributionKind::Fill
                    && ev.venue.as_deref() == Some("BINANCE_FUTURES")
                    && ev.strategy_id.as_deref() == Some("bundle-strategy-b-v2-binance-usdm")
                    && ev.metrics.get("instrument_market_usdm") == Some(&1.0)
            })
            .collect();
        assert_eq!(usdm_fills.len(), 1, "expected 1 BINANCE_FUTURES fill event");
        assert!(
            feedback_events.iter().any(|ev| {
                ev.kind == AttributionKind::PortfolioSnapshot
                    && ev.outcome == AttributionOutcome::Healthy
                    && ev.strategy_id.as_deref() == Some("bundle-strategy-b-v2-binance-usdm")
            }),
            "expected >= 1 healthy BINANCE_FUTURES PortfolioSnapshot event"
        );
    }
}

#[test]
fn gbdt_wick_signed_intake_propagates_r29_micro_toxicity_guard_and_blocks_tampering_and_live_small()
{
    let now = ts("2026-12-08T12:00:00Z");
    let key = SigningKey::from_bytes(&[29_u8; 32]);
    let keys = trusted_keys(&key);
    let r29_model = load_committed_micro_transformer_model();
    let expected_sha = r29_model.model_sha256.clone();

    for (guard_mode, nonce) in [
        (MicroToxicityMode::Shadow, "nonce-r29-shadow-1"),
        (MicroToxicityMode::ActiveBidGuard, "nonce-r29-active-1"),
    ] {
        let state_dir = tempdir().expect("state tempdir");
        let dir = tempdir().expect("intake tempdir");
        let mut bundle = gbdt_wick_bundle(now);
        if let RuntimeArtifact::GbdtWick { strategy } = &mut bundle.artifact {
            strategy.state_path = Some(
                state_dir
                    .path()
                    .join("state.json")
                    .to_string_lossy()
                    .into_owned(),
            );
            strategy.micro_toxicity_guard = Some(RuntimeMicroToxicityGuard {
                mode: guard_mode,
                bid_pull_threshold_bps: 3.0,
                ask_pull_threshold_bps: 3.0,
                min_eval_interval_ms: 250,
                require_full_warmup: true,
                model: r29_model.clone(),
            });
        }
        let bundle = bundle.finalize().expect("finalize r29 guarded bundle");

        let mut config = bybit_linear_runtime_config();
        let env = envelope_for(
            now,
            &bundle,
            "dep-gbdt-r29",
            nonce,
            AllowedIntentType::StartPaper,
            ApprovalClass::Paper,
            symbols_36(),
        );
        let policy = policy_for(&env);
        let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign envelope");
        let request = run_intake(
            &signed,
            &keys,
            &policy,
            now,
            dir.path(),
            &mut config,
            bundle,
        )
        .expect("signed intake must accept valid R29 micro_toxicity_guard in Paper mode");
        assert_eq!(request.mode, ActivationMode::Paper);
        assert_eq!(request.artifact, ActivationArtifact::GbdtWick);
        let data_map = config.venues[0]
            .data_config
            .as_ref()
            .and_then(serde_yaml::Value::as_mapping)
            .expect("bybit data_config mapping");
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("subscribe_tickers".into()))
                .and_then(serde_yaml::Value::as_bool),
            Some(true),
            "micro_toxicity_guard on Bybit Linear must auto-enable subscribe_tickers for OI/mark/index"
        );
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("subscribe_liquidations".into()))
                .and_then(serde_yaml::Value::as_bool),
            Some(true),
            "micro_toxicity_guard on Bybit Linear must auto-enable subscribe_liquidations"
        );

        match &config.strategies[0].params {
            runtime::StrategyParams::GbdtWick { micro_toxicity, .. } => {
                let tox = micro_toxicity
                    .as_ref()
                    .expect("micro_toxicity propagated into StrategyParams::GbdtWick");
                assert_eq!(tox.guard.mode, guard_mode);
                assert_eq!(tox.guard.bid_pull_threshold_bps, 3.0);
                assert_eq!(tox.guard.min_eval_interval_ms, 250);
                assert!(tox.guard.require_full_warmup);
                assert_eq!(tox.model.model_sha256, expected_sha);
            }
            other => panic!("expected StrategyParams::GbdtWick, got {other:?}"),
        }

        #[cfg(all(feature = "bybit-data", feature = "gbdt-wick-strategy"))]
        {
            runtime::SystemBuilder::new(config)
                .auto_register_adapters_strict()
                .expect("strict runtime registration builds GbdtWickStrategy with R29 MicroToxicityGuard");
        }
    }

    // LiveSmall remains hard-blocked even with a valid R29 micro_toxicity_guard.
    let mut live_small_bundle = gbdt_wick_bundle(now);
    if let RuntimeArtifact::GbdtWick { strategy } = &mut live_small_bundle.artifact {
        strategy.state_path = None;
        strategy.micro_toxicity_guard = Some(RuntimeMicroToxicityGuard {
            mode: MicroToxicityMode::ActiveBidGuard,
            bid_pull_threshold_bps: 3.0,
            ask_pull_threshold_bps: 3.0,
            min_eval_interval_ms: 250,
            require_full_warmup: true,
            model: r29_model.clone(),
        });
    }
    let live_small_bundle = live_small_bundle.finalize().expect("finalize");
    let dir = tempdir().expect("tempdir");
    let mut config = bybit_linear_runtime_config();
    let env = envelope_for(
        now,
        &live_small_bundle,
        "dep-gbdt-r29-live-small",
        "nonce-r29-live-small-denied",
        AllowedIntentType::StartLiveSmall,
        ApprovalClass::HumanApprovedLiveSmall,
        symbols_36(),
    );
    let policy = policy_for(&env);
    let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign");
    let err = run_intake(
        &signed,
        &keys,
        &policy,
        now,
        dir.path(),
        &mut config,
        live_small_bundle,
    )
    .expect_err("LiveSmall must remain rejected");
    assert!(matches!(err, IntakeError::Activation(_)));

    // Tampered R29 model weights inside a finalized bundle must fail closed at intake.
    let mut tampered = gbdt_wick_bundle(now);
    if let RuntimeArtifact::GbdtWick { strategy } = &mut tampered.artifact {
        strategy.state_path = None;
        strategy.micro_toxicity_guard = Some(RuntimeMicroToxicityGuard {
            mode: MicroToxicityMode::Shadow,
            bid_pull_threshold_bps: 3.0,
            ask_pull_threshold_bps: 3.0,
            min_eval_interval_ms: 250,
            require_full_warmup: true,
            model: r29_model,
        });
    }
    let mut tampered = tampered.finalize().expect("finalize before tamper");
    if let RuntimeArtifact::GbdtWick { strategy } = &mut tampered.artifact {
        strategy
            .micro_toxicity_guard
            .as_mut()
            .unwrap()
            .bid_pull_threshold_bps = 9.0;
    }
    let dir_tamper = tempdir().expect("tempdir");
    let mut config_tamper = bybit_linear_runtime_config();
    let env_tamper = envelope_for(
        now,
        &tampered,
        "dep-gbdt-r29-tamper",
        "nonce-r29-tamper-denied",
        AllowedIntentType::StartPaper,
        ApprovalClass::Paper,
        symbols_36(),
    );
    let policy_tamper = policy_for(&env_tamper);
    let signed_tamper = sign_envelope(env_tamper, "deploy-key-1", &key).expect("sign");
    let err_tamper = run_intake(
        &signed_tamper,
        &keys,
        &policy_tamper,
        now,
        dir_tamper.path(),
        &mut config_tamper,
        tampered,
    )
    .expect_err("tampered micro_toxicity_guard must fail closed");
    assert!(matches!(err_tamper, IntakeError::Activation(_)));
}

#[test]
fn gbdt_wick_signed_intake_propagates_r31_regime_sizing_and_blocks_tampering_and_live_small() {
    let now = ts("2026-12-17T12:00:00Z");
    let key = SigningKey::from_bytes(&[31_u8; 32]);
    let keys = trusted_keys(&key);

    let state_dir = tempdir().expect("state tempdir");
    let dir = tempdir().expect("intake tempdir");
    let mut bundle = gbdt_wick_bundle(now);
    if let RuntimeArtifact::GbdtWick { strategy } = &mut bundle.artifact {
        strategy.state_path = Some(
            state_dir
                .path()
                .join("state.json")
                .to_string_lossy()
                .into_owned(),
        );
        strategy.regime_sizing = Some(RuntimeRegimeSizingPolicy {
            isolated_mult: 0.25,
            partial_sync_mult: 0.50,
            broad_sync_mult: 1.00,
        });
    }
    let bundle = bundle
        .finalize()
        .expect("finalize r31 regime sizing bundle");

    let mut config = bybit_linear_runtime_config();
    let env = envelope_for(
        now,
        &bundle,
        "dep-gbdt-r31",
        "nonce-r31-paper-1",
        AllowedIntentType::StartPaper,
        ApprovalClass::Paper,
        symbols_36(),
    );
    let policy = policy_for(&env);
    let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign envelope");
    let request = run_intake(
        &signed,
        &keys,
        &policy,
        now,
        dir.path(),
        &mut config,
        bundle,
    )
    .expect("signed intake must accept valid R31 regime_sizing in Paper mode");
    assert_eq!(request.mode, ActivationMode::Paper);
    assert_eq!(request.artifact, ActivationArtifact::GbdtWick);

    match &config.strategies[0].params {
        runtime::StrategyParams::GbdtWick { regime_sizing, .. } => {
            let rs = regime_sizing
                .as_ref()
                .expect("regime_sizing propagated into StrategyParams::GbdtWick");
            assert!((rs.isolated_mult - 0.25).abs() <= 1e-12);
            assert!((rs.partial_sync_mult - 0.50).abs() <= 1e-12);
            assert!((rs.broad_sync_mult - 1.00).abs() <= 1e-12);
        }
        other => panic!("expected StrategyParams::GbdtWick, got {other:?}"),
    }

    // LiveSmall remains hard-blocked even with a valid R31 regime_sizing policy.
    let mut live_small_bundle = gbdt_wick_bundle(now);
    if let RuntimeArtifact::GbdtWick { strategy } = &mut live_small_bundle.artifact {
        strategy.state_path = None;
        strategy.regime_sizing = Some(RuntimeRegimeSizingPolicy {
            isolated_mult: 0.50,
            partial_sync_mult: 0.50,
            broad_sync_mult: 1.00,
        });
    }
    let live_small_bundle = live_small_bundle.finalize().expect("finalize");
    let dir_ls = tempdir().expect("tempdir");
    let mut config_ls = bybit_linear_runtime_config();
    let env_ls = envelope_for(
        now,
        &live_small_bundle,
        "dep-gbdt-r31-ls",
        "nonce-r31-ls-denied",
        AllowedIntentType::StartLiveSmall,
        ApprovalClass::HumanApprovedLiveSmall,
        symbols_36(),
    );
    let policy_ls = policy_for(&env_ls);
    let signed_ls = sign_envelope(env_ls, "deploy-key-1", &key).expect("sign");
    let err_ls = run_intake(
        &signed_ls,
        &keys,
        &policy_ls,
        now,
        dir_ls.path(),
        &mut config_ls,
        live_small_bundle,
    )
    .expect_err("LiveSmall must remain rejected");
    assert!(matches!(err_ls, IntakeError::Activation(_)));

    // Tampered regime_sizing inside a finalized bundle must fail closed at intake.
    let mut tampered = gbdt_wick_bundle(now);
    if let RuntimeArtifact::GbdtWick { strategy } = &mut tampered.artifact {
        strategy.state_path = None;
        strategy.regime_sizing = Some(RuntimeRegimeSizingPolicy {
            isolated_mult: 0.25,
            partial_sync_mult: 0.50,
            broad_sync_mult: 1.00,
        });
    }
    let mut tampered = tampered.finalize().expect("finalize before tamper");
    if let RuntimeArtifact::GbdtWick { strategy } = &mut tampered.artifact {
        strategy.regime_sizing.as_mut().unwrap().isolated_mult = 0.75;
    }
    let dir_tamper = tempdir().expect("tempdir");
    let mut config_tamper = bybit_linear_runtime_config();
    let env_tamper = envelope_for(
        now,
        &tampered,
        "dep-gbdt-r31-tamper",
        "nonce-r31-tamper-denied",
        AllowedIntentType::StartPaper,
        ApprovalClass::Paper,
        symbols_36(),
    );
    let policy_tamper = policy_for(&env_tamper);
    let signed_tamper = sign_envelope(env_tamper, "deploy-key-1", &key).expect("sign");
    let err_tamper = run_intake(
        &signed_tamper,
        &keys,
        &policy_tamper,
        now,
        dir_tamper.path(),
        &mut config_tamper,
        tampered,
    )
    .expect_err("tampered regime_sizing must fail closed");
    assert!(matches!(err_tamper, IntakeError::Activation(_)));
}

#[test]
fn gbdt_wick_signed_intake_propagates_r31_p6_dual_depth_doubles_passive_budget_and_blocks_live_small(
) {
    let now = ts("2026-12-18T00:00:00Z");
    let key = SigningKey::from_bytes(&[32_u8; 32]);
    let keys = trusted_keys(&key);

    let state_dir = tempdir().expect("state tempdir");
    let dir = tempdir().expect("intake tempdir");
    let mut bundle = gbdt_wick_bundle(now);
    if let RuntimeArtifact::GbdtWick { strategy } = &mut bundle.artifact {
        strategy.state_path = Some(
            state_dir
                .path()
                .join("state.json")
                .to_string_lossy()
                .into_owned(),
        );
        strategy.model.rolling_seed_scores_120 = Some(vec![0.52; 25]);
        strategy.regime_sizing = Some(RuntimeRegimeSizingPolicy {
            isolated_mult: 0.25,
            partial_sync_mult: 0.50,
            broad_sync_mult: 1.00,
        });
        strategy.dual_depth_routing = Some(RuntimeDualDepthRoutingPolicy {
            secondary_depth_bps: 120.0,
            allow_secondary_in_isolated: false,
            allow_secondary_in_partial_sync: false,
            allow_secondary_in_broad_sync: true,
        });
    }
    let bundle = bundle
        .finalize()
        .expect("finalize r31 P6 dual-depth bundle");

    let mut config = bybit_linear_runtime_config();
    let env = envelope_for(
        now,
        &bundle,
        "dep-gbdt-r31-p6",
        "nonce-r31-p6-paper-1",
        AllowedIntentType::StartPaper,
        ApprovalClass::Paper,
        symbols_36(),
    );
    let policy = policy_for(&env);
    let signed = sign_envelope(env, "deploy-key-1", &key).expect("sign envelope");
    let request = run_intake(
        &signed,
        &keys,
        &policy,
        now,
        dir.path(),
        &mut config,
        bundle,
    )
    .expect("signed intake must accept valid R31 P6 dual-depth bundle in Paper mode");
    assert_eq!(request.mode, ActivationMode::Paper);
    assert_eq!(request.artifact, ActivationArtifact::GbdtWick);

    // Passive resting budget doubles to 36 * 2 * $250 = $18,000 while filled exposure cap stays $1,000 & max_concurrent = 4.
    assert_eq!(config.risk.max_concurrent_positions, Some(4));
    assert_eq!(config.risk.global_notional_limit, Decimal::from(1_000));
    assert_eq!(
        config.risk.max_pending_order_notional,
        Some(Decimal::from(18_000))
    );

    match &config.strategies[0].params {
        runtime::StrategyParams::GbdtWick {
            ensemble,
            regime_sizing,
            dual_depth_routing,
            ..
        } => {
            assert_eq!(
                ensemble.rolling_seed_scores_120.as_ref().map(Vec::len),
                Some(25)
            );
            let rs = regime_sizing.expect("regime_sizing propagated");
            assert!((rs.isolated_mult - 0.25).abs() <= 1e-12);
            let dd = dual_depth_routing.expect("dual_depth_routing propagated");
            assert!((dd.secondary_depth_bps - 120.0).abs() <= 1e-12);
            assert!(!dd.allow_secondary_in_isolated);
            assert!(!dd.allow_secondary_in_partial_sync);
            assert!(dd.allow_secondary_in_broad_sync);
        }
        other => panic!("expected StrategyParams::GbdtWick, got {other:?}"),
    }

    // LiveSmall remains hard-blocked even with a valid R31 P6 dual-depth bundle.
    let mut ls_bundle = gbdt_wick_bundle(now);
    if let RuntimeArtifact::GbdtWick { strategy } = &mut ls_bundle.artifact {
        strategy.state_path = None;
        strategy.model.rolling_seed_scores_120 = Some(vec![0.52; 25]);
        strategy.dual_depth_routing = Some(RuntimeDualDepthRoutingPolicy {
            secondary_depth_bps: 120.0,
            allow_secondary_in_isolated: false,
            allow_secondary_in_partial_sync: false,
            allow_secondary_in_broad_sync: true,
        });
    }
    let ls_bundle = ls_bundle.finalize().expect("finalize");
    let dir_ls = tempdir().expect("tempdir");
    let mut config_ls = bybit_linear_runtime_config();
    let env_ls = envelope_for(
        now,
        &ls_bundle,
        "dep-gbdt-r31-p6-ls",
        "nonce-r31-p6-ls-denied",
        AllowedIntentType::StartLiveSmall,
        ApprovalClass::HumanApprovedLiveSmall,
        symbols_36(),
    );
    let policy_ls = policy_for(&env_ls);
    let signed_ls = sign_envelope(env_ls, "deploy-key-1", &key).expect("sign");
    let err_ls = run_intake(
        &signed_ls,
        &keys,
        &policy_ls,
        now,
        dir_ls.path(),
        &mut config_ls,
        ls_bundle,
    )
    .expect_err("LiveSmall must remain rejected");
    assert!(matches!(err_ls, IntakeError::Activation(_)));
}
