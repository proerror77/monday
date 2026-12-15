use super::startup::{deployment_hashes, validate_startup_authority};
use super::*;
use hft_live::deployment_envelope::resolve_initial_trading_mode;
use runtime::SystemBuilder;

// Both config readers must see a consistent catalog environment and working directory.
static STARTUP_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn unsigned_startup_allows_empty_operator_control_but_never_a_strategy() {
    let _lock = STARTUP_ENV.lock().unwrap();
    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test");
    let path = std::path::Path::new(&manifest_dir).join("../../config/prod/system.yaml");
    let mut config = SystemBuilder::from_yaml(path.to_str().unwrap())
        .unwrap()
        .config()
        .clone();
    assert!(validate_startup_authority(&config, false).is_ok());

    config.quotes_only = false;
    assert!(validate_startup_authority(&config, false).is_ok());
    config.strategies.push(runtime::RuntimeStrategyConfig {
        name: "unsigned".to_string(),
        strategy_type: runtime::StrategyType::Formula,
        symbols: vec![hft_core::Symbol::new("BTCUSDT")],
        params: runtime::StrategyParams::Formula {
            ast: runtime::FactorAst::Terminal(runtime::FactorTerminal::Field(
                "book_imbalance".into(),
            )),
            max_order_notional: rust_decimal::Decimal::ONE,
            signal_threshold: 0.1,
            target_position: false,
            evaluation_interval_millis: None,
            execution_contract: None,
        },
        risk_limits: runtime::StrategyRiskLimits {
            max_notional: rust_decimal::Decimal::ONE,
            max_position: rust_decimal::Decimal::ONE,
            daily_loss_limit: rust_decimal::Decimal::ONE,
            cooldown_ms: 1,
        },
    });
    assert!(validate_startup_authority(&config, false).is_err());
    assert!(validate_startup_authority(&config, true).is_ok());

    let pm_path =
        std::path::Path::new(&manifest_dir).join("../../config/dev/polymarket_live.yaml.example");
    let pm_raw = std::fs::read_to_string(pm_path)
        .unwrap()
        .replace("${POLYMARKET_TOKEN_ID}", "123456789")
        .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
        .replace("${POLYMARKET_SIGNATURE_TYPE}", "eoa");
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), pm_raw).unwrap();
    let pm_config = SystemBuilder::from_yaml(tmp.path().to_str().unwrap())
        .unwrap()
        .config()
        .clone();
    assert_eq!(
        validate_startup_authority(&pm_config, false).is_ok(),
        cfg!(feature = "grpc")
    );
}

#[test]
fn signed_strategy_b_v2_activation_syncs_sentinel_drawdown_without_premature_halt() {
    let mut cfg = SystemConfig::default();
    cfg.risk.max_drawdown_pct = 15.0;
    let enhanced = cfg.risk.enhanced.get_or_insert_with(Default::default);
    enhanced.max_drawdown_pct = 15.0;
    enhanced.cb_drawdown_threshold = 15.0;

    // 1. Default CLI (no explicit --sentinel-drawdown-stop-pct) syncs to signed 15.0%.
    let default_args = Args::parse_from(["hft-live"]);
    let worker_cfg = build_sentinel_worker_config(&default_args, &cfg, true);
    let sentinel_cfg: risk::SentinelConfig = worker_cfg.into();
    assert_eq!(sentinel_cfg.drawdown_stop_pct, 15.0);
    assert_eq!(sentinel_cfg.drawdown_emergency_pct, 15.0);
    assert_eq!(sentinel_cfg.drawdown_warn_pct, 6.0);
    assert_eq!(sentinel_cfg.drawdown_degrade_pct, 12.0);

    let mut sentinel = risk::Sentinel::new(sentinel_cfg);
    for dd in [5.0, 7.0, 11.9] {
        for _ in 0..4 {
            let action = sentinel.check(&risk::SystemStats {
                drawdown_pct: dd,
                ..Default::default()
            });
            assert!(
                !matches!(
                    action,
                    risk::SentinelAction::Stop | risk::SentinelAction::EmergencyExit
                ),
                "signed 15% strategy must not Stop/EmergencyExit at {dd}% drawdown"
            );
        }
    }
    assert_eq!(
        sentinel.check(&risk::SystemStats {
            drawdown_pct: 15.0,
            ..Default::default()
        }),
        risk::SentinelAction::EmergencyExit
    );

    // 2. Explicit tighter CLI flag is honored while staying <= signed max_drawdown_pct.
    let tighter_args = Args::parse_from(["hft-live", "--sentinel-drawdown-stop-pct", "4.0"]);
    let tighter_cfg: risk::SentinelConfig =
        build_sentinel_worker_config(&tighter_args, &cfg, true).into();
    assert_eq!(tighter_cfg.drawdown_stop_pct, 4.0);
    assert!((tighter_cfg.drawdown_emergency_pct - 5.6).abs() < 1e-9);

    // 3. Explicit looser CLI flag cannot weaken the signed 15.0% ceiling.
    let looser_args = Args::parse_from(["hft-live", "--sentinel-drawdown-stop-pct", "25.0"]);
    let looser_cfg: risk::SentinelConfig =
        build_sentinel_worker_config(&looser_args, &cfg, true).into();
    assert_eq!(looser_cfg.drawdown_stop_pct, 15.0);
    assert_eq!(looser_cfg.drawdown_emergency_pct, 15.0);

    // 4. Unsigned startup keeps the default 5.0% / 7.0% Sentinel thresholds.
    let unsigned_cfg: risk::SentinelConfig =
        build_sentinel_worker_config(&default_args, &SystemConfig::default(), false).into();
    assert_eq!(unsigned_cfg.drawdown_stop_pct, 5.0);
    assert_eq!(unsigned_cfg.drawdown_emergency_pct, 7.0);
}

#[test]
fn runtime_config_hash_excludes_venue_secrets_but_covers_non_secret_venue_params() {
    let mut base = SystemConfig::default();
    base.venues.push(runtime::VenueConfig {
        name: "bybit".to_string(),
        account_id: Some("acct:bybit-live".to_string()),
        venue_type: runtime::VenueType::Bybit,
        ws_public: Some("wss://stream.bybit.com/v5/public/linear".to_string()),
        ws_private: Some("wss://stream.bybit.com/v5/private".to_string()),
        rest: Some("https://api.bybit.com".to_string()),
        api_key: Some("key-alpha-1".to_string()),
        secret: Some("secret-alpha-1".to_string()),
        passphrase: Some("pass-alpha-1".to_string()),
        secret_ref_api_key: None,
        secret_ref_secret: None,
        secret_ref_passphrase: None,
        execution_mode: Some("Live".to_string()),
        capabilities: runtime::VenueCapabilities::default(),
        inst_type: Some("linear".to_string()),
        simulate_execution: false,
        symbol_catalog: vec![runtime::InstrumentId::new("BTCUSDT@bybit")],
        data_config: None,
        execution_config: Some(serde_yaml::Value::String("fee_bps=5".to_string())),
    });
    let (base_hash, base_risk_hash) = deployment_hashes(&base).expect("base hash");

    // Rotating api_key, secret, passphrase MUST produce the exact same runtime_config_hash!
    let mut rotated = base.clone();
    rotated.venues[0].api_key = Some("key-beta-2-rotated".to_string());
    rotated.venues[0].secret = Some("secret-beta-2-rotated".to_string());
    rotated.venues[0].passphrase = Some("pass-beta-2-rotated".to_string());
    let (rotated_hash, rotated_risk_hash) = deployment_hashes(&rotated).expect("rotated hash");
    assert_eq!(rotated_hash, base_hash);
    assert_eq!(rotated_risk_hash, base_risk_hash);

    let mut cleared = base.clone();
    cleared.venues[0].api_key = None;
    cleared.venues[0].secret = None;
    cleared.venues[0].passphrase = None;
    assert_eq!(deployment_hashes(&cleared).unwrap().0, base_hash);

    // Changing ANY non-secret venue param (symbol, fee, endpoint, capabilities) MUST change hash!
    let mut diff_sym = base.clone();
    diff_sym.venues[0]
        .symbol_catalog
        .push(runtime::InstrumentId::new("ETHUSDT@bybit"));
    assert_ne!(deployment_hashes(&diff_sym).unwrap().0, base_hash);

    let mut diff_fee = base.clone();
    diff_fee.venues[0].execution_config = Some(serde_yaml::Value::String("fee_bps=10".to_string()));
    assert_ne!(deployment_hashes(&diff_fee).unwrap().0, base_hash);

    let mut diff_endpoint = base.clone();
    diff_endpoint.venues[0].rest = Some("https://api-testnet.bybit.com".to_string());
    assert_ne!(deployment_hashes(&diff_endpoint).unwrap().0, base_hash);

    let mut diff_caps = base.clone();
    diff_caps.venues[0].capabilities.ws_order_placement =
        !diff_caps.venues[0].capabilities.ws_order_placement;
    assert_ne!(deployment_hashes(&diff_caps).unwrap().0, base_hash);
}

#[test]
fn initial_trading_mode_defaults_normal_for_paper_shadow_and_paused_for_live() {
    use hft_live::deployment_envelope::ActivationMode;

    let paper_cfg = SystemConfig::default();
    assert_eq!(
        resolve_initial_trading_mode(None, Some(ActivationMode::Paper), &paper_cfg),
        InitialTradingMode::Normal
    );
    assert_eq!(
        resolve_initial_trading_mode(None, Some(ActivationMode::Shadow), &paper_cfg),
        InitialTradingMode::Normal
    );
    assert_eq!(
        resolve_initial_trading_mode(None, Some(ActivationMode::LiveSmall), &paper_cfg),
        InitialTradingMode::Paused
    );

    let mut live_cfg = SystemConfig::default();
    live_cfg.venues.push(runtime::VenueConfig {
        name: "bybit".to_string(),
        account_id: None,
        venue_type: runtime::VenueType::Bybit,
        ws_public: None,
        ws_private: None,
        rest: None,
        api_key: None,
        secret: None,
        passphrase: None,
        secret_ref_api_key: None,
        secret_ref_secret: None,
        secret_ref_passphrase: None,
        execution_mode: Some("Live".to_string()),
        capabilities: runtime::VenueCapabilities::default(),
        inst_type: None,
        simulate_execution: false,
        symbol_catalog: vec![],
        data_config: None,
        execution_config: None,
    });
    assert_eq!(
        resolve_initial_trading_mode(None, None, &live_cfg),
        InitialTradingMode::Paused
    );

    // Explicit CLI flags are honored for both paused and normal.
    let paused_args = Args::parse_from(["hft-live", "--initial-trading-mode", "paused"]);
    assert_eq!(
        resolve_initial_trading_mode(
            paused_args.initial_trading_mode.map(Into::into),
            Some(ActivationMode::Paper),
            &paper_cfg
        ),
        InitialTradingMode::Paused
    );
    let normal_args = Args::parse_from(["hft-live", "--initial-trading-mode", "normal"]);
    assert_eq!(
        resolve_initial_trading_mode(
            normal_args.initial_trading_mode.map(Into::into),
            Some(ActivationMode::LiveSmall),
            &live_cfg
        ),
        InitialTradingMode::Normal
    );
}

struct StartupEnv {
    cwd: std::path::PathBuf,
    catalog: Option<std::ffi::OsString>,
    strict: Option<std::ffi::OsString>,
}

impl Drop for StartupEnv {
    fn drop(&mut self) {
        for (key, value) in [
            ("HFT_INSTRUMENT_CATALOG", &self.catalog),
            ("HFT_CONFIG_STRICT", &self.strict),
        ] {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        std::env::set_current_dir(&self.cwd).unwrap();
    }
}

fn prepare_catalog_startup(
    dir: &std::path::Path,
    catalog: Option<&str>,
) -> anyhow::Result<SystemBuilder> {
    let _lock = STARTUP_ENV.lock().unwrap();
    let _restore = StartupEnv {
        cwd: std::env::current_dir().unwrap(),
        catalog: std::env::var_os("HFT_INSTRUMENT_CATALOG"),
        strict: std::env::var_os("HFT_CONFIG_STRICT"),
    };
    std::env::set_current_dir(dir).unwrap();
    std::env::remove_var("HFT_CONFIG_STRICT");
    match catalog {
        Some(path) => std::env::set_var("HFT_INSTRUMENT_CATALOG", path),
        None => std::env::remove_var("HFT_INSTRUMENT_CATALOG"),
    }
    let args = Args::parse_from(["hft-live", "--config", "system.yaml"]);
    let (builder, activation) = prepare_startup(&args)?.unwrap();
    assert!(activation.is_none());
    Ok(builder)
}

fn write_startup_catalog(path: &std::path::Path, tick: &str, lot: &str) {
    std::fs::write(
        path,
        format!(
            r#"
venues: []
instruments:
  - symbol: BTCUSDT
    venue: BYBIT_LINEAR
    base: BTC
    quote: USDT
    tick_size: "{tick}"
    lot_size: "{lot}"
"#
        ),
    )
    .unwrap();
}

#[test]
fn explicit_catalog_errors_stop_standard_startup() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("system.yaml"),
        include_str!("../../../config/prod/system.yaml"),
    )
    .unwrap();
    let failure = || {
        prepare_catalog_startup(dir.path(), Some("catalog.yaml"))
            .err()
            .expect("explicit catalog must stop startup")
            .to_string()
    };
    let error = failure();
    assert!(
        error.contains("catalog.yaml") && error.contains("read"),
        "{error}"
    );
    for (tick, lot) in [("0", "0.001"), ("0.1", "-0.001")] {
        write_startup_catalog(&dir.path().join("catalog.yaml"), tick, lot);
        let error = failure();
        assert!(
            error.contains("catalog.yaml") && error.contains("must be positive"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn standard_startup_catalog_precision() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("config")).unwrap();
    let config = dir.path().join("system.yaml");
    std::fs::write(&config, include_str!("../../../config/prod/system.yaml")).unwrap();
    const CATALOG: &str = "instruments.yaml";
    // The implicit file may resolve symbols but must not enforce its mismatched precision.
    for (catalog, tick, lot, mismatch) in [
        (Some(CATALOG), "0.2", "0.001", Some("tick_size")),
        (Some(CATALOG), "0.1", "0.002", Some("lot_size")),
        (Some(CATALOG), "0.1", "0.001", None),
        (None, "0.2", "0.001", None),
        (Some(""), "0.2", "0.001", None),
        (Some("   "), "0.2", "0.001", None),
    ] {
        write_startup_catalog(&dir.path().join(CATALOG), tick, lot);
        if catalog != Some(CATALOG) {
            std::fs::copy(
                dir.path().join(CATALOG),
                dir.path().join("config/instruments.yaml"),
            )
            .unwrap();
        }
        let builder = prepare_catalog_startup(dir.path(), catalog).unwrap();
        check_startup_catalog(builder, mismatch).await;
    }
}

async fn check_startup_catalog(builder: SystemBuilder, mismatch: Option<&str>) {
    // Supply configured precision without opening network adapters.
    let expected = runtime::BundlePrecisionExpectation {
        venue: hft_core::VenueId::BYBIT_LINEAR,
        symbol: hft_core::Symbol::new("BTCUSDT"),
        tick_size: rust_decimal::Decimal::new(1, 1),
        lot_size: rust_decimal::Decimal::new(1, 3),
        min_order_qty: None,
        min_notional: None,
    };
    let mut system = builder
        .with_bundle_precision_expectations(vec![expected])
        .build();
    let result = system.start().await;
    if let Some(field) = mismatch {
        let error = result
            .expect_err("mismatched catalog must stop startup")
            .to_string();
        assert!(
            error.contains("startup precision mismatch")
                && error.contains(&format!("instrument_catalog {field}"))
                && error.contains(&format!("runtime_bundle {field}")),
            "{error}"
        );
        assert!(system.startup_metadata_report().is_none());
    } else {
        result.expect("startup succeeds");
        let report = system.startup_metadata_report().unwrap();
        assert_eq!(report.registered_precisions.len(), 1);
        assert_eq!(report.registered_precisions[0].1.as_str(), "BTCUSDT");
        system.stop().await.unwrap();
    }
}

#[cfg(feature = "tls-aws-lc")]
#[test]
fn install_default_tls_provider_is_idempotent_and_registers_provider() {
    install_default_tls_provider();
    install_default_tls_provider();
    assert!(
        rustls::crypto::CryptoProvider::get_default().is_some(),
        "default rustls crypto provider must be installed at startup"
    );
}

#[tokio::test]
async fn cold_control_runtime_isolates_threads_and_shuts_down_cleanly() {
    let cold_rt = build_cold_control_runtime().expect("cold control runtime");
    let thread_name = cold_rt
        .spawn(async {
            std::thread::current()
                .name()
                .unwrap_or_default()
                .to_string()
        })
        .await
        .expect("task on cold control runtime");
    assert_eq!(thread_name, "hft-control");
    shutdown_cold_control_runtime(cold_rt).await;
}
