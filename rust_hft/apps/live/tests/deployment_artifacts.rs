use std::{collections::BTreeMap, path::Path};

#[cfg(all(feature = "formula-strategy", feature = "bitget"))]
use chrono::DateTime;
#[cfg(all(feature = "formula-strategy", feature = "bitget"))]
use governance::runtime_bundle::RuntimeBundle;
#[cfg(all(feature = "formula-strategy", feature = "bitget"))]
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

#[cfg(all(feature = "formula-strategy", feature = "bitget"))]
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
    assert_eq!(config.venues[0].account_id.as_deref(), Some("bitget_main"));
    assert!(config.venues[0].simulate_execution);
    assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Paper"));
}

#[test]
#[cfg(all(feature = "formula-strategy", feature = "bitget"))]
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
        .expect("paper target must have market, execution, and strategy implementations");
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
