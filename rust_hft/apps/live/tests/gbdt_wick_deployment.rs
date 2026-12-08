#![forbid(unsafe_code)]

use chrono::{DateTime, Duration, Utc};
use ed25519_dalek::{SigningKey, VerifyingKey};
use flate2::read::GzDecoder;
use governance::{
    deployment_scope_hash,
    runtime_bundle::{
        RuntimeArtifact, RuntimeBundle, RuntimeGbdtWickStrategy, RuntimeSymbolPrecision,
    },
    sign_envelope, AllowedIntentType, ApprovalClass, DeploymentEnvelope, GovernanceError,
    RuntimeApprovalEvidence, RuntimeEnvelopePolicy, SignedDeploymentEnvelope,
};
use hft_live::deployment_envelope::{
    ActivationArtifact, ActivationMode, ActivationRequest, DeploymentIntake, IntakeError,
    RuntimeAuditLog, RuntimeNonceLedger, SystemConfigActivationAdapter,
};
use hft_model_runtime::gbdt::LightGbmEnsembleV1;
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
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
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
    }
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
    let bundle = gbdt_wick_bundle(now);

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
        assert_eq!(config.risk.global_notional_limit, Decimal::from(1_000));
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
        assert_eq!(enhanced.cb_recovery_time_minutes, 60);
        assert_eq!(enhanced.max_daily_loss, Decimal::from(50));
        assert_eq!(enhanced.max_drawdown_pct, 15.0);
        assert!(enhanced.circuit_breaker_enabled);

        assert_eq!(config.strategies.len(), 1);
        assert_eq!(config.strategies[0].name, "bundle-strategy-b-v2");
        assert_eq!(config.strategies[0].symbols.len(), 36);
        assert!(matches!(
            config.strategies[0].strategy_type,
            runtime::StrategyType::GbdtWick
        ));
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
