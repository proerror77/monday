use std::{collections::BTreeMap, path::Path};

#[cfg(any(
    all(feature = "formula-strategy", feature = "bybit-data"),
    all(feature = "formula-strategy", feature = "bitget"),
    all(feature = "bybit-data", feature = "gbdt-wick-strategy"),
))]
use chrono::DateTime;
#[cfg(any(
    all(feature = "formula-strategy", feature = "bybit-data"),
    all(feature = "formula-strategy", feature = "bitget"),
    all(feature = "bybit-data", feature = "gbdt-wick-strategy"),
))]
use governance::runtime_bundle::RuntimeBundle;
#[cfg(any(
    all(feature = "formula-strategy", feature = "bybit-data"),
    all(feature = "formula-strategy", feature = "bitget"),
    all(feature = "bybit-data", feature = "gbdt-wick-strategy"),
))]
use hft_live::deployment_envelope::{
    ActivationArtifact, ActivationMode, ActivationRequest, RuntimeActivationAdapter,
    SystemConfigActivationAdapter,
};
use runtime::SystemBuilder;

const TRADING_DOCKERFILE: &str = include_str!("../../../deployment/docker/Dockerfile.trading");
const TRADING_PROMETHEUS: &str =
    include_str!("../../../deployment/docker/prometheus/prometheus.yml");
const TRADING_COMPOSE: &str = include_str!("../../../deployment/docker/docker-compose.yml");

fn assert_text_contract(label: &str, content: &str, required: &[&str], forbidden: &[&str]) {
    for needle in required {
        assert!(
            content.contains(needle),
            "{label} must contain required deployment contract text {needle:?}"
        );
    }
    for needle in forbidden {
        assert!(
            !content.contains(needle),
            "{label} must not contain forbidden deployment contract text {needle:?}"
        );
    }
}

fn yaml_scalar(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(value) => Some(value.clone()),
        serde_yaml::Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn published_host_binding(port: &serde_yaml::Value) -> Option<String> {
    match port {
        serde_yaml::Value::String(short) => {
            let without_protocol = short.split('/').next().unwrap_or(short);
            let mut segments = without_protocol.rsplitn(3, ':');
            let _target = segments.next()?;
            let published = segments.next()?;
            let host_ip = segments.next().unwrap_or_default();
            Some(format!("{host_ip}:{published}"))
        }
        serde_yaml::Value::Mapping(long) => {
            let published = long
                .get(serde_yaml::Value::String("published".to_string()))
                .and_then(yaml_scalar)?;
            let host_ip = long
                .get(serde_yaml::Value::String("host_ip".to_string()))
                .and_then(yaml_scalar)
                .unwrap_or_default();
            Some(format!("{host_ip}:{published}"))
        }
        _ => None,
    }
}

fn duplicate_published_host_ports(compose: &str) -> Vec<String> {
    let manifest: serde_yaml::Value =
        serde_yaml::from_str(compose).expect("compose file must be valid YAML");
    let services = manifest
        .get("services")
        .and_then(serde_yaml::Value::as_mapping)
        .expect("compose file must define services");
    let mut binding_counts = BTreeMap::<String, usize>::new();

    for service in services.values() {
        let Some(ports) = service
            .get("ports")
            .and_then(serde_yaml::Value::as_sequence)
        else {
            continue;
        };
        for port in ports {
            if let Some(binding) = published_host_binding(port) {
                *binding_counts.entry(binding).or_default() += 1;
            }
        }
    }

    binding_counts
        .into_iter()
        .filter_map(|(binding, count)| (count > 1).then_some(binding))
        .collect()
}

#[cfg(any(
    all(feature = "formula-strategy", feature = "bybit-data"),
    all(feature = "formula-strategy", feature = "bitget"),
))]
fn formula_bundle() -> RuntimeBundle {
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
        "artifact": {"Formula": {"ast": {"Terminal": {"Field": "book_imbalance"}}}},
        "bundle_hash": "",
        "created_at": DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
    }))
    .unwrap()
    .finalize()
    .unwrap()
}

#[test]
fn production_config_is_parseable_and_fail_closed() {
    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test");
    let path = Path::new(&manifest_dir).join("../../config/prod/system.yaml");
    let builder = SystemBuilder::from_yaml(path.to_str().expect("utf-8 config path"))
        .expect("production config must match the current runtime schema");
    let config = builder.config();

    assert!(config.quotes_only);
    assert!(config.strategies.is_empty());
    assert_eq!(config.venues.len(), 1);
    assert_eq!(config.venues[0].venue_type, runtime::VenueType::Bybit);
    assert_eq!(config.venues[0].inst_type.as_deref(), Some("linear"));
    assert_eq!(
        config.venues[0].account_id.as_deref(),
        Some("bybit_linear_paper")
    );
    assert_eq!(
        config.venues[0].ws_public.as_deref(),
        Some("wss://stream.bybit.com/v5/public/linear")
    );
    assert_eq!(
        config.venues[0].rest.as_deref(),
        Some("https://api.bybit.com")
    );
    assert!(!config.venues[0].capabilities.supports_private_ws);
    assert!(config.venues[0].simulate_execution);
    assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Paper"));
}

#[test]
#[cfg(all(feature = "formula-strategy", feature = "bybit-data"))]
fn production_config_accepts_the_governed_paper_target() {
    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test");
    let path = Path::new(&manifest_dir).join("../../config/prod/system.yaml");
    let mut config = SystemBuilder::from_yaml(path.to_str().expect("utf-8 config path"))
        .expect("production config")
        .config()
        .clone();
    let bundle = formula_bundle();
    let mut request = ActivationRequest {
        deployment_id: "deployment-1".to_string(),
        asset_revision_id: bundle.candidate_id.clone(),
        promotion_id: "promotion-1".to_string(),
        bundle_id: bundle.bundle_id.clone(),
        bundle_hash: bundle.bundle_hash.clone(),
        account_id: "bybit_linear_paper".to_string(),
        venue: "bybit".to_string(),
        market: None,
        cex_execution_costs: None,
        instruments: vec!["BTCUSDT".to_string()],
        artifact: ActivationArtifact::Formula,
        mode: ActivationMode::Paper,
        max_notional: 1_000.0,
        max_symbol_exposure: 500.0,
        max_order_size: 100.0,
        max_slippage_bps: 10.0,
    };

    SystemConfigActivationAdapter::new(&mut config, bundle, Path::new("bundle.json"))
        .activate(&mut request)
        .expect("canonical deployment target must resolve");
    assert!(!config.quotes_only);
    assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Paper"));
    assert_eq!(
        config.engine.intent_max_order_quantity,
        Some(rust_decimal::Decimal::from(100))
    );
    assert_eq!(
        config.engine.intent_max_order_notional,
        Some(rust_decimal::Decimal::from(500))
    );
    SystemBuilder::new(config)
        .auto_register_adapters_strict()
        .expect("paper target must have market, simulated execution, and strategy implementations");
}

#[test]
#[cfg(all(feature = "bybit-data", feature = "gbdt-wick-strategy"))]
fn stressed_paper_config_accepts_the_governed_gbdt_wick_paper_target() {
    use flate2::read::GzDecoder;
    use governance::runtime_bundle::{
        RuntimeArtifact, RuntimeGbdtWickStrategy, RuntimeSymbolPrecision,
    };
    use hft_model_runtime::gbdt::LightGbmEnsembleV1;
    use std::io::Read;

    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test");
    let config_path =
        Path::new(&manifest_dir).join("../../config/prod/bybit_strategy_b_v2_stressed_paper.yaml");
    let mut config = SystemBuilder::from_yaml(config_path.to_str().expect("utf-8 config path"))
        .expect("stressed paper config")
        .config()
        .clone();
    assert!(config.quotes_only);
    assert!(config.strategies.is_empty());
    assert_eq!(config.venues.len(), 1);
    assert_eq!(config.venues[0].venue_type, runtime::VenueType::Bybit);
    assert_eq!(config.venues[0].inst_type.as_deref(), Some("linear"));
    assert!(!config.venues[0].capabilities.supports_private_ws);

    let symbols: Vec<String> = config.venues[0]
        .symbol_catalog
        .iter()
        .map(|entry| {
            entry
                .symbol()
                .expect("valid catalog symbol")
                .as_str()
                .to_string()
        })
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
    let model_path = Path::new(&manifest_dir)
        .join("../../shared/model-runtime/tests/fixtures/strategy_b_gbdt_v2.json.gz");
    let mut raw_model = String::new();
    GzDecoder::new(std::fs::File::open(model_path).expect("open strategy_b_gbdt_v2.json.gz"))
        .read_to_string(&mut raw_model)
        .expect("decompress strategy_b_gbdt_v2.json.gz");
    let model = LightGbmEnsembleV1::from_strategy_b_model_json(&raw_model)
        .expect("parse committed LightGBM model");
    let now = DateTime::from_timestamp(1_700_000_000, 0).expect("valid timestamp");
    let bundle = RuntimeBundle {
        schema_version: "monday.runtime_bundle.v1".to_string(),
        source_bundle_hash: "a".repeat(64),
        bundle_id: "bundle-strategy-b-v2".to_string(),
        candidate_id: "sv:strategy-b-gbdt-v2".to_string(),
        candidate_content_hash: "b".repeat(64),
        dataset_manifest_id: hft_model_runtime::ManifestId::new("ds-bybit-linear-202612")
            .expect("valid manifest id"),
        evaluator_version: "sealed-holdout-v5".to_string(),
        evaluation_protocol_hash: "c".repeat(64),
        evaluator_config_hash: "d".repeat(64),
        evaluation_metrics_hash: "e".repeat(64),
        sealed_evaluation_hash: "f".repeat(64),
        artifact: RuntimeArtifact::GbdtWick {
            strategy: Box::new(RuntimeGbdtWickStrategy {
                mission_id: "strategy-b-v2-paper-soak".to_string(),
                precommit_id: "bybit-gbdt-wick-precommit:strategy-b-v2-paper-soak".to_string(),
                model,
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
                state_path: None,
            }),
        },
        bundle_hash: String::new(),
        created_at: now,
    }
    .finalize()
    .expect("valid gbdt wick bundle");
    let mut request = ActivationRequest {
        deployment_id: "deployment-gbdt-1".to_string(),
        asset_revision_id: bundle.candidate_id.clone(),
        promotion_id: "promotion-gbdt-1".to_string(),
        bundle_id: bundle.bundle_id.clone(),
        bundle_hash: bundle.bundle_hash.clone(),
        account_id: "bybit_linear_paper".to_string(),
        venue: "bybit".to_string(),
        market: Some("linear".to_string()),
        cex_execution_costs: None,
        instruments: symbols,
        artifact: ActivationArtifact::GbdtWick,
        mode: ActivationMode::Paper,
        max_notional: 1_000.0,
        max_symbol_exposure: 250.0,
        max_order_size: 10_000.0,
        max_slippage_bps: 250.0,
    };

    SystemConfigActivationAdapter::new(&mut config, bundle, Path::new("bundle.json"))
        .activate_at(&mut request, now)
        .expect("default Bybit Linear stressed paper target must resolve");
    assert!(!config.quotes_only);
    assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Paper"));
    assert!(config.venues[0].simulate_execution);
    SystemBuilder::new(config)
        .auto_register_adapters_strict()
        .expect("default Bybit Linear paper target must register without bybit-execution");
}

#[test]
#[cfg(all(feature = "formula-strategy", feature = "bitget"))]
fn optional_bitget_config_accepts_the_governed_paper_target() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("bitget_paper.yaml");
    std::fs::write(
        &path,
        r#"schema_version: v2
quotes_only: true
engine:
  queue_capacity: 16384
  stale_us: 500000
  top_n: 10
venues:
  - name: bitget
    account_id: bitget_main
    venue_type: BITGET
    ws_public: "wss://ws.bitget.com/v2/ws/public"
    rest: "https://api.bitget.com"
    execution_mode: "Paper"
    symbol_catalog:
      - BTCUSDT@BITGET
    capabilities:
      supports_incremental_book: true
      supports_private_ws: true
      allows_post_only: true
    simulate_execution: true
strategies: []
risk:
  risk_type: Default
  global_position_limit: 100
  global_notional_limit: 50000
  max_daily_trades: 2000
  max_orders_per_second: 50
  staleness_threshold_us: 300000
  max_daily_loss: 1000
  max_drawdown_pct: 5.0
"#,
    )
    .expect("write optional bitget config");
    let mut config = SystemBuilder::from_yaml(path.to_str().expect("utf-8 config path"))
        .expect("optional bitget config")
        .config()
        .clone();
    let bundle = formula_bundle();
    let mut request = ActivationRequest {
        deployment_id: "deployment-bitget-1".to_string(),
        asset_revision_id: bundle.candidate_id.clone(),
        promotion_id: "promotion-bitget-1".to_string(),
        bundle_id: bundle.bundle_id.clone(),
        bundle_hash: bundle.bundle_hash.clone(),
        account_id: "bitget_main".to_string(),
        venue: "bitget".to_string(),
        market: None,
        cex_execution_costs: None,
        instruments: vec!["BTCUSDT".to_string()],
        artifact: ActivationArtifact::Formula,
        mode: ActivationMode::Paper,
        max_notional: 1_000.0,
        max_symbol_exposure: 500.0,
        max_order_size: 100.0,
        max_slippage_bps: 10.0,
    };

    SystemConfigActivationAdapter::new(&mut config, bundle, Path::new("bundle.json"))
        .activate(&mut request)
        .expect("optional bitget paper target must resolve");
    assert!(!config.quotes_only);
    assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Paper"));
    SystemBuilder::new(config)
        .auto_register_adapters_strict()
        .expect("optional bitget paper target must register when bitget feature is enabled");
}

#[test]
fn docker_artifacts_enforce_the_live_runtime_contract() {
    let runtime_image_required = [
        "-p hft-live",
        "target/release/hft-live",
        "curl",
        "protobuf-compiler",
        "--mount=type=cache,target=/usr/local/cargo/registry",
        "/health",
        "ENTRYPOINT [\"/usr/local/bin/hft-live\"]",
        "EXPOSE 9090 9092",
        "USER hft",
        "--features \"grpc,polymarket,bybit-data,gbdt-wick-strategy\"",
    ];
    let runtime_image_forbidden = [
        "hft-collector",
        "bybit-execution",
        "clickhouse",
        "redis",
        "EXPOSE 9090 9091 9092",
        "|| true",
        "/readiness",
    ];

    assert_text_contract(
        "rust_hft/deployment/docker/Dockerfile.trading",
        TRADING_DOCKERFILE,
        &runtime_image_required,
        &runtime_image_forbidden,
    );
    assert_text_contract(
        "rust_hft/deployment/docker/docker-compose.yml",
        TRADING_COMPOSE,
        &["19090:9090"],
        &["command: [\"hft-live\"", "command: [\"hft-paper\""],
    );
    assert_text_contract(
        "rust_hft/deployment/docker/prometheus/prometheus.yml",
        TRADING_PROMETHEUS,
        &["trader:9090"],
        &["trader:8080"],
    );

    let compose_required = [
        "--strategy-bundle",
        "--deployment-feedback-signing-key",
        "--deployment-feedback-key-id",
        "/run/secrets/hft/feedback-signing-key.hex",
    ];
    assert_text_contract(
        "rust_hft/deployment/docker/docker-compose.yml",
        TRADING_COMPOSE,
        &compose_required,
        &[],
    );
}

#[test]
fn compose_files_have_unique_published_host_ports() {
    let duplicates = duplicate_published_host_ports(TRADING_COMPOSE);
    assert!(
        duplicates.is_empty(),
        "rust_hft/deployment/docker/docker-compose.yml publishes duplicate host ports: {}",
        duplicates.join(", ")
    );
}

#[test]
fn duplicate_compose_published_host_ports_are_detected() {
    let compose = r#"
services:
  trader:
    ports:
      - "19090:9090"
  metrics:
    ports:
      - target: 9090
        published: 19090
"#;

    assert_eq!(duplicate_published_host_ports(compose), [":19090"]);
}
