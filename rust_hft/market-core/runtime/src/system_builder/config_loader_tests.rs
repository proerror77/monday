use super::*;
use serial_test::serial;
use std::fs;
use tempfile::tempdir;

#[allow(dead_code)]
fn init_test_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_test_writer()
        .with_max_level(tracing::Level::WARN)
        .try_init();
}

struct EnvGuard {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

#[test]
#[serial]
fn v1_and_template_configs_are_rejected_without_schema_v2() {
    let missing_version = r#"
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
venues: []
strategies: []
risk:
  risk_type: Default
"#;
    let err = load_config_from_str(missing_version).expect_err("missing schema_version");
    assert!(err.to_string().contains("schema_version: v2"));

    let v1_version = format!("schema_version: v1\n{missing_version}");
    let err = load_config_from_str(&v1_version).expect_err("v1 schema_version");
    assert!(err.to_string().contains("expected 'v2'"));

    let legacy_templates = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
venues: []
strategies:
  templates: []
  bindings: []
risk:
  risk_type: Default
"#;
    assert!(
        load_config_from_str(legacy_templates).is_err(),
        "legacy strategy template blocks must be rejected"
    );
}

#[test]
#[serial]
fn explicit_catalog_errors_stop_config_loading() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("catalog.yaml");
    let _guard = EnvGuard::set("HFT_INSTRUMENT_CATALOG", path.to_str().unwrap());
    let load = || {
        SystemConfig::from_yaml_with_catalog(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config/prod/system.yaml"
        ))
    };
    let error = load().err().expect("missing catalog").to_string();
    assert!(
        error.contains("catalog.yaml") && error.contains("read"),
        "{error}"
    );

    for (tick, lot) in [(0, 1), (1, -1)] {
        fs::write(
            &path,
            format!(
                r#"
venues: []
instruments:
  - symbol: BTCUSDT
    venue: BYBIT_LINEAR
    base: BTC
    quote: USDT
    tick_size: {tick}
    lot_size: {lot}
"#
            ),
        )
        .unwrap();
        let error = load().err().expect("invalid catalog").to_string();
        assert!(
            error.contains("catalog.yaml") && error.contains("must be positive"),
            "{error}"
        );
    }
    fs::write(&path, r#"{"instruments": ["#).unwrap();
    let error = load().err().expect("malformed catalog").to_string();
    assert!(
        error.contains("catalog.yaml") && error.contains("parse"),
        "{error}"
    );

    std::env::remove_var("HFT_INSTRUMENT_CATALOG");
    assert!(load().unwrap().1.is_none());
    for blank in ["", "  "] {
        let _blank = EnvGuard::set("HFT_INSTRUMENT_CATALOG", blank);
        assert!(load().unwrap().1.is_none());
    }
}

#[test]
#[serial]
fn load_v2_config_uses_instrument_catalog() {
    let dir = tempdir().expect("temp dir");
    let catalog_path = dir.path().join("catalog.yaml");
    let catalog_yaml = r#"
venues:
  - venue_id: BINANCE
    name: Binance
    rest_endpoint: https://api.binance.com
    ws_public_endpoint: wss://stream.binance.com:9443/ws
    ws_private_endpoint: wss://stream.binance.com:9443/stream
    capabilities:
      supports_incremental_book: true
      supports_private_ws: true
      allows_post_only: true
instruments:
  - symbol: BTCUSDT
    venue: BINANCE
    base: BTC
    quote: USDT
    tick_size: 0.1
    lot_size: 0.001
"#;
    fs::write(&catalog_path, catalog_yaml).expect("write catalog");
    let _guard = EnvGuard::set(
        "HFT_INSTRUMENT_CATALOG",
        catalog_path.to_str().expect("utf8 path"),
    );

    let system_yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
  ack_timeout_ms: 3000
  reconcile_interval_ms: 5000
  auto_cancel_exchange_only: false

venues:
  - name: binance
    venue_type: BINANCE
    symbol_catalog:
      - BTCUSDT@BINANCE
    capabilities:
      supports_incremental_book: false
      supports_private_ws: false
      allows_post_only: false
    simulate_execution: false

strategies:
  - name: formula_btc
    strategy_type: Formula
    symbols: [BTCUSDT]
    params:
      kind: formula
      ast:
        Terminal:
          Field: book_imbalance
      max_order_notional: 100
      signal_threshold: 0.1

risk:
  risk_type: Default
  global_position_limit: 1000
  global_notional_limit: 100000
  max_daily_trades: 100
  max_orders_per_second: 10
  staleness_threshold_us: 5000
"#;

    let shared =
        shared_config::SystemConfig::from_yaml_str(system_yaml).expect("parse shared config");
    assert_eq!(shared.schema_version.as_deref(), Some("v2"));
    let config = load_config_from_str(system_yaml).expect("load config");
    assert_eq!(config.venues.len(), 1);
    let venue = &config.venues[0];
    assert_eq!(
        venue.ws_public.as_deref(),
        Some("wss://stream.binance.com:9443/ws")
    );
    assert!(venue.capabilities.ws_order_placement);
    assert!(venue.capabilities.use_incremental_books);
    assert_eq!(venue.symbol_catalog.len(), 1);
    assert_eq!(
        venue.symbol_catalog[0]
            .symbol()
            .expect("catalog symbol")
            .as_str(),
        "BTCUSDT"
    );
    assert_eq!(config.strategies.len(), 1);
    assert_eq!(config.strategies[0].symbols[0].as_str(), "BTCUSDT");
}

#[test]
#[serial]
fn load_v2_config_uses_venue_catalog_when_instrument_catalog_missing() {
    let dir = tempdir().expect("temp dir");
    let venue_catalog_path = dir.path().join("venues.yaml");
    let venue_yaml = r#"
venues:
  - venue_id: BINANCE
    name: Binance
    rest_endpoint: https://api.binance.com
    ws_public_endpoint: wss://stream.binance.com:9443/ws
    ws_private_endpoint: wss://stream.binance.com:9443/stream
    capabilities:
      supports_incremental_book: true
      supports_private_ws: true
      allows_post_only: true
"#;
    fs::write(&venue_catalog_path, venue_yaml).expect("write venues");
    let _guard = EnvGuard::set(
        "HFT_VENUE_CATALOG",
        venue_catalog_path.to_str().expect("utf8 path"),
    );

    let system_yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10

venues:
  - name: binance
    venue_type: BINANCE
    symbol_catalog:
      - BTCUSDT@BINANCE
    capabilities:
      supports_incremental_book: false
      supports_private_ws: false
      allows_post_only: false
    simulate_execution: false

strategies:
  - name: formula_btc
    strategy_type: Formula
    symbols: [BTCUSDT]
    params:
      kind: formula
      ast:
        Terminal:
          Field: book_imbalance
      max_order_notional: 100
      signal_threshold: 0.1

risk:
  risk_type: Default
  global_position_limit: 1000
  global_notional_limit: 100000
  max_daily_trades: 100
  max_orders_per_second: 10
  staleness_threshold_us: 5000
"#;

    let config = load_config_from_str(system_yaml).expect("load config");
    assert_eq!(config.venues.len(), 1);
    let venue = &config.venues[0];
    assert_eq!(venue.name, "binance");
    assert_eq!(
        venue.ws_public.as_deref(),
        Some("wss://stream.binance.com:9443/ws")
    );
    assert!(venue.capabilities.ws_order_placement);
    assert!(venue.capabilities.use_incremental_books);
}

#[test]
#[serial]
fn load_v2_binance_futures_venue_rejects_mock_downgrade() {
    let system_yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10

venues:
  - name: binance-futures
    venue_type: BINANCE_FUTURES
    symbol_catalog:
      - BTCUSDT@BINANCE_FUTURES
    capabilities:
      supports_incremental_book: true
      supports_private_ws: true
      allows_post_only: true
    execution_mode: Paper

strategies: []

risk:
  risk_type: Default
  global_position_limit: 0
  global_notional_limit: 0
  max_daily_trades: 0
  max_orders_per_second: 0
  staleness_threshold_us: 5000
"#;

    let error = load_config_from_str(system_yaml)
        .expect_err("raw BINANCE_FUTURES v2 venue must fail before conversion");
    let message = error.to_string();
    assert!(message.contains("BINANCE_FUTURES"));
    assert!(message.contains("execution_config.market: usdm"));
}

#[test]
#[serial]
fn load_v2_config_populates_symbol_catalog_from_instrument_catalog() {
    let dir = tempdir().expect("temp dir");
    let instrument_catalog_path = dir.path().join("inst.yaml");
    let catalog_yaml = r#"
venues:
  - venue_id: BINANCE
    name: Binance
instruments:
  - symbol: BTCUSDT
    venue: BINANCE
    base: BTC
    quote: USDT
    tick_size: 0.1
    lot_size: 0.001
  - symbol: ETHUSDT
    venue: BINANCE
    base: ETH
    quote: USDT
    tick_size: 0.01
    lot_size: 0.001
"#;
    fs::write(&instrument_catalog_path, catalog_yaml).expect("write instrument catalog");
    let _inst_guard = EnvGuard::set(
        "HFT_INSTRUMENT_CATALOG",
        instrument_catalog_path.to_str().expect("utf8"),
    );
    let _autofill_guard = EnvGuard::set("HFT_AUTOFILL_SYMBOLS", "1");

    let system_yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10

venues:
  - name: binance
    venue_type: BINANCE
    capabilities:
      supports_incremental_book: true

strategies:
  - name: formula_btc
    strategy_type: Formula
    symbols: [BTCUSDT]
    params:
      kind: formula
      ast:
        Terminal:
          Field: book_imbalance
      max_order_notional: 100
      signal_threshold: 0.1

risk:
  risk_type: Default
  global_position_limit: 1000
  global_notional_limit: 100000
  max_daily_trades: 100
  max_orders_per_second: 10
  staleness_threshold_us: 5000
"#;

    let config = load_config_from_str(system_yaml).expect("load config");
    assert_eq!(config.venues.len(), 1);
    let venue = &config.venues[0];
    assert_eq!(venue.symbol_catalog.len(), 2);
    let ids: Vec<_> = venue
        .symbol_catalog
        .iter()
        .map(|id| id.symbol().unwrap().as_str().to_string())
        .collect();
    assert!(ids.contains(&"BTCUSDT".to_string()));
    assert!(ids.contains(&"ETHUSDT".to_string()));
}

#[test]
#[serial]
fn strict_mode_reports_unknown_strategy_symbol() {
    let dir = tempdir().expect("temp dir");
    let instrument_catalog_path = dir.path().join("inst.yaml");
    let catalog_yaml = r#"
venues:
  - venue_id: BINANCE
    name: Binance
instruments:
  - symbol: BTCUSDT
    venue: BINANCE
    base: BTC
    quote: USDT
    tick_size: 0.1
    lot_size: 0.001
"#;
    fs::write(&instrument_catalog_path, catalog_yaml).expect("write instrument catalog");
    let _inst_guard = EnvGuard::set(
        "HFT_INSTRUMENT_CATALOG",
        instrument_catalog_path.to_str().expect("utf8"),
    );
    let _strict_guard = EnvGuard::set("HFT_CONFIG_STRICT", "1");

    let system_yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10

venues:
  - name: binance
    venue_type: BINANCE
    symbol_catalog:
      - BTCUSDT@BINANCE

strategies:
  - name: formula_eth
    strategy_type: Formula
    symbols: [ETHUSDT]
    params:
      kind: formula
      ast:
        Terminal:
          Field: book_imbalance
      max_order_notional: 100
      signal_threshold: 0.1

risk:
  risk_type: Default
  global_position_limit: 1000
  global_notional_limit: 100000
  max_daily_trades: 100
  max_orders_per_second: 10
  staleness_threshold_us: 5000
"#;

    let result = load_config_from_str(system_yaml);
    assert!(result.is_err());
}

#[test]
#[serial]
fn load_bstocks_quotes_only_config_preserves_tokenized_risk_boundary() {
    let bstocks_yaml = r#"
schema_version: v2
quotes_only: true
engine:
  queue_capacity: 16384
  stale_us: 500000
  top_n: 10
  ack_timeout_ms: 3000
  reconcile_interval_ms: 5000
  balance_reconcile_tolerance_usd: 1
  auto_cancel_exchange_only: false

venues:
  - name: binance-bstocks
    venue_type: Binance
    ws_public: "wss://stream.binance.com:9443/ws"
    rest: "https://api.binance.com"
    symbol_catalog:
      - TSLABUSDT@BINANCE_TOKENIZED_SECURITIES
      - NVDABUSDT@BINANCE_TOKENIZED_SECURITIES
    capabilities:
      supports_incremental_book: true
      supports_private_ws: true
      allows_post_only: true
    simulate_execution: false

strategies: []

risk:
  risk_type: Default
  global_position_limit: 0.0
  global_notional_limit: 0.0
  max_daily_trades: 0
  max_orders_per_second: 0
  staleness_threshold_us: 5000
  tokenized_securities:
    allow_trading: false
    max_notional_per_symbol: 0.0
    max_asset_class_notional: 0.0
    min_top_depth_usd: 0.0
    max_spread_bps: 0.0
    freeze_on_corporate_action: true
    restricted_jurisdictions:
      - US
"#;

    let config = load_config_from_str(bstocks_yaml).expect("load bstocks config");

    assert!(config.quotes_only);
    assert_eq!(config.venues.len(), 1);
    let venue = &config.venues[0];
    assert_eq!(venue.name, "binance-bstocks");
    assert_eq!(venue.venue_type, VenueType::Binance);
    assert!(venue
        .symbol_catalog
        .iter()
        .all(|id| id.venue_id() == Some(VenueId::BINANCE_TOKENIZED_SECURITIES)));
    assert!(!config.risk.tokenized_securities.allow_trading);
    assert!(config.strategies.is_empty());
}

#[test]
#[serial]
fn negative_balance_reconciliation_tolerance_is_rejected() {
    let yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
  balance_reconcile_tolerance_usd: -1
venues: []
strategies: []
risk:
  risk_type: Default
"#;

    let error = load_config_from_str(yaml).expect_err("negative tolerance");
    assert!(error
        .to_string()
        .contains("balance_reconcile_tolerance_usd"));
}

#[test]
#[serial]
fn invalid_intent_execution_limits_are_rejected() {
    for (field, expected) in [
        ("intent_max_slippage_bps: 0", "intent_max_slippage_bps"),
        ("intent_max_order_notional: 0", "intent_max_order_notional"),
        ("intent_max_order_quantity: 0", "intent_max_order_quantity"),
    ] {
        let yaml = format!(
            r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
  {field}
venues: []
strategies: []
risk:
  risk_type: Default
"#
        );
        let error = load_config_from_str(&yaml).expect_err("invalid intent execution limit");
        assert!(error.to_string().contains(expected));
    }
}

#[test]
#[serial]
fn unsafe_worker_only_exchange_order_auto_cancel_is_rejected() {
    let yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
  auto_cancel_exchange_only: true
venues: []
strategies: []
risk:
  risk_type: Default
"#;

    let error = load_config_from_str(yaml).expect_err("unsupported auto-cancel");
    assert!(error.to_string().contains("auto_cancel_exchange_only"));
    assert!(error.to_string().contains("deprecated and unsupported"));
}

#[test]
#[serial]
fn loads_binance_prediction_with_an_explicit_execution_boundary() {
    let config = load_config_from_str(
        r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 1000000
  top_n: 20
venues:
  - name: binance-prediction
    venue_type: BINANCE_PREDICTION
    rest: https://api.binance.com
    api_key: test-key
    secret: test-secret
    execution_mode: Paper
    capabilities:
      ws_order_placement: false
      snapshot_crc: false
      all_in_one_topics: false
      private_ws_heartbeat: false
    execution_config:
      wallet_address: "0x1234"
      wallet_id: wallet-1
      account_type: SPOT
      funding_source: CEX
risk:
  risk_type: Default
  global_position_limit: 0
  global_notional_limit: 0
  max_daily_trades: 0
  max_orders_per_second: 0
  staleness_threshold_us: 0
strategies: []
"#,
    )
    .expect("load Binance Prediction config");

    assert_eq!(config.venues[0].venue_type, VenueType::BinancePrediction);
    assert_eq!(
        config.venues[0]
            .execution_config
            .as_ref()
            .and_then(|value| value.get("wallet_id"))
            .and_then(serde_yaml::Value::as_str),
        Some("wallet-1")
    );
}

#[test]
#[serial]
fn binance_prediction_quotes_example_keeps_execution_disabled() {
    let content =
        include_str!("../../../../config/dev/binance_prediction_quotes_only.yaml.example")
            .replace("${BINANCE_PREDICTION_API_KEY}", "test-key")
            .replace("${BINANCE_PREDICTION_API_SECRET}", "test-secret")
            .replace("REPLACE_WITH_OUTCOME_TOKEN_ID", "112233");
    let config = load_config_from_str(&content).expect("load Binance Prediction quotes example");

    assert!(config.quotes_only);
    assert_eq!(config.venues[0].venue_type, VenueType::BinancePrediction);
    assert_eq!(
        config.venues[0].symbol_catalog[0].venue_id(),
        Some(VenueId::BINANCE_PREDICTION)
    );
    assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Paper"));
    assert!(config.strategies.is_empty());
}

#[test]
#[serial]
fn binance_prediction_live_example_stays_loadable() {
    let content = include_str!("../../../../config/dev/binance_prediction_live.yaml.example")
        .replace("${BINANCE_PREDICTION_API_KEY}", "test-key")
        .replace("${BINANCE_PREDICTION_API_SECRET}", "test-secret")
        .replace("${BINANCE_PREDICTION_WALLET_ADDRESS}", "0x1234")
        .replace("${BINANCE_PREDICTION_WALLET_ID}", "wallet-1");

    let config = load_config_from_str(&content).expect("load Binance Prediction live example");

    assert_eq!(config.venues[0].venue_type, VenueType::BinancePrediction);
    assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Live"));
    assert!(config.strategies.is_empty());
    assert_eq!(config.risk.global_notional_limit, Decimal::ZERO);
}

#[test]
#[serial]
fn polymarket_examples_keep_token_identity_and_live_fail_closed() {
    let quotes = include_str!("../../../../config/dev/polymarket_quotes_only.yaml.example")
        .replace("${POLYMARKET_TOKEN_ID}", "123456789");
    let quotes = load_config_from_str(&quotes).expect("load Polymarket quotes example");
    assert!(quotes.quotes_only);
    assert_eq!(quotes.venues[0].venue_type, VenueType::Polymarket);
    assert_eq!(
        quotes.venues[0].symbol_catalog[0].venue_id(),
        Some(VenueId::POLYMARKET)
    );

    let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
        .replace("${POLYMARKET_TOKEN_ID}", "123456789")
        .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
        .replace("${POLYMARKET_SIGNATURE_TYPE}", "eoa");
    let live = load_config_from_str(&live).expect("load Polymarket live example");
    assert!(!live.quotes_only);
    assert_eq!(live.venues[0].venue_type, VenueType::Polymarket);
    assert_eq!(live.venues[0].execution_mode.as_deref(), Some("Live"));
    assert_eq!(
        live.venues[0].secret.as_deref(),
        Some("not-a-real-private-key")
    );
    assert_eq!(live.engine.intent_max_latency_us, 1_000_000);
    assert!(live.strategies.is_empty());
    assert_eq!(live.risk.global_notional_limit, Decimal::ZERO);
}

#[test]
#[serial]
fn polymarket_live_requires_explicit_signature_type() {
    let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
        .replace("${POLYMARKET_TOKEN_ID}", "123456789")
        .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
        .replace(
            "      signature_type: \"${POLYMARKET_SIGNATURE_TYPE}\"\n",
            "",
        );

    let error = load_config_from_str(&live).expect_err("missing signature_type");

    assert!(error.to_string().contains("signature_type"));
}

#[test]
#[serial]
fn retired_runtime_venues_are_rejected() {
    let base = include_str!("../../../../config/dev/polymarket_quotes_only.yaml.example")
        .replace("${POLYMARKET_TOKEN_ID}", "123456789");

    for venue in ["Hyperliquid", "Lighter", "Backpack"] {
        let content = base.replace("venue_type: Polymarket", &format!("venue_type: {venue}"));
        let error = load_config_from_str(&content).expect_err("retired runtime venue");
        assert!(error.to_string().contains("retired runtime adapter"));
    }
}

#[test]
#[serial]
fn unknown_execution_mode_is_rejected() {
    let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
        .replace("${POLYMARKET_TOKEN_ID}", "123456789")
        .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
        .replace("${POLYMARKET_SIGNATURE_TYPE}", "eoa")
        .replace("execution_mode: Live", "execution_mode: Lvie");

    let error = load_config_from_str(&live).expect_err("unknown execution_mode");

    assert!(error.to_string().contains("execution_mode"));
    assert!(error.to_string().contains("Lvie"));
}

#[test]
#[serial]
fn execution_mode_is_case_insensitive() {
    let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
        .replace("${POLYMARKET_TOKEN_ID}", "123456789")
        .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
        .replace("${POLYMARKET_SIGNATURE_TYPE}", "eoa")
        .replace("execution_mode: Live", "execution_mode: lIvE");

    let config = load_config_from_str(&live).expect("case-insensitive execution_mode");

    assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Live"));
}

#[test]
#[serial]
fn testnet_execution_mode_remains_available_for_supported_venues() {
    let config = load_config_from_str(
        r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
venues:
  - name: binance-test
    venue_type: BINANCE
    execution_mode: tEsTnEt
    capabilities:
      ws_order_placement: false
      snapshot_crc: false
      all_in_one_topics: false
      private_ws_heartbeat: false
  - name: binance-prediction-test
    venue_type: BINANCE_PREDICTION
    execution_mode: tEsTnEt
    capabilities:
      ws_order_placement: false
      snapshot_crc: false
      all_in_one_topics: false
      private_ws_heartbeat: false
  - name: bybit-test
    venue_type: BYBIT
    execution_mode: tEsTnEt
    capabilities:
      ws_order_placement: false
      snapshot_crc: false
      all_in_one_topics: false
      private_ws_heartbeat: false
risk:
  risk_type: Default
  global_position_limit: 0
  global_notional_limit: 0
  max_daily_trades: 0
  max_orders_per_second: 0
  staleness_threshold_us: 0
strategies: []
"#,
    )
    .expect("supported Testnet mode");

    assert_eq!(config.venues.len(), 3);
    assert!(config
        .venues
        .iter()
        .all(|venue| venue.execution_mode.as_deref() == Some("Testnet")));
}

#[test]
#[serial]
fn polymarket_testnet_execution_mode_is_rejected() {
    let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
        .replace("${POLYMARKET_TOKEN_ID}", "123456789")
        .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
        .replace("${POLYMARKET_SIGNATURE_TYPE}", "eoa")
        .replace("execution_mode: Live", "execution_mode: Testnet");

    let error = load_config_from_str(&live).expect_err("Polymarket Testnet");

    assert!(error
        .to_string()
        .contains("Polymarket does not support Testnet"));
}

#[test]
#[serial]
fn polymarket_live_cannot_skip_reconciliation_via_simulation_flag() {
    let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
        .replace("${POLYMARKET_TOKEN_ID}", "123456789")
        .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
        .replace("${POLYMARKET_SIGNATURE_TYPE}", "eoa")
        .replace("simulate_execution: false", "simulate_execution: true");

    let error = load_config_from_str(&live).expect_err("ambiguous Live simulation flag");

    assert!(error.to_string().contains("simulate_execution=true"));
}

#[test]
#[serial]
fn polymarket_live_rejects_unexpanded_signature_type() {
    let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
        .replace("${POLYMARKET_TOKEN_ID}", "123456789")
        .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
        .replace(
            "${POLYMARKET_SIGNATURE_TYPE}",
            "${secret:polymarket::signature_type}",
        );

    let error = load_config_from_str(&live).expect_err("unexpanded signature_type");

    assert!(error.to_string().contains("signature_type"));
}

#[test]
#[serial]
fn retired_secret_ref_credential_indirection_is_rejected() {
    for field in [
        "secret_ref_api_key: BITGET_API_KEY",
        "secret_ref_secret: BITGET_SECRET",
        "secret_ref_passphrase: BITGET_PASSPHRASE",
    ] {
        let content = format!(
            r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
venues:
  - name: bitget-paper
    venue_type: BITGET
    execution_mode: Paper
    {field}
    capabilities:
      ws_order_placement: false
      snapshot_crc: false
      all_in_one_topics: false
      private_ws_heartbeat: false
risk:
  risk_type: Default
  global_position_limit: 0
  global_notional_limit: 0
  max_daily_trades: 0
  max_orders_per_second: 0
  staleness_threshold_us: 0
strategies: []
"#
        );

        let error =
            load_config_from_str(&content).expect_err("retired secret_ref_* must fail closed");
        assert!(error.to_string().contains("secret_ref_*"));
    }
}

#[test]
#[serial]
fn prod_bybit_strategy_b_v2_stressed_paper_yaml_deserializes_with_expected_stress_profile() {
    let yaml = include_str!("../../../../config/prod/bybit_strategy_b_v2_stressed_paper.yaml");
    let shared_cfg = shared_config::SystemConfig::from_yaml_str(yaml)
        .expect("parse shared SystemConfig from stressed paper template");
    assert_eq!(shared_cfg.schema_version.as_deref(), Some("v2"));

    let cfg =
        load_config_from_str(yaml).expect("load runtime SystemConfig from stressed paper yaml");
    assert!(
        cfg.quotes_only,
        "template must start quotes_only until signed activation"
    );
    assert!(cfg.strategies.is_empty());
    assert_eq!(cfg.venues.len(), 1);

    let venue = &cfg.venues[0];
    assert_eq!(venue.name, "bybit");
    assert_eq!(venue.account_id.as_deref(), Some("bybit_linear_paper"));
    assert_eq!(venue.venue_type, VenueType::Bybit);
    assert_eq!(venue.inst_type.as_deref(), Some("linear"));
    assert_eq!(
        venue.ws_public.as_deref(),
        Some("wss://stream.bybit.com/v5/public/linear")
    );
    assert_eq!(venue.rest.as_deref(), Some("https://api.bybit.com"));
    assert!(venue.ws_private.is_none());
    assert!(venue.api_key.is_none());
    assert!(venue.secret.is_none());
    assert!(venue.passphrase.is_none());
    assert_eq!(venue.execution_mode.as_deref(), Some("Paper"));
    assert!(venue.simulate_execution);
    assert!(!venue.capabilities.supports_private_ws);
    assert_eq!(venue.symbol_catalog.len(), 36);
    assert!(venue
        .symbol_catalog
        .iter()
        .any(|id| id.0 == "BTCUSDT@BYBIT_LINEAR"));

    let data_map = venue
        .data_config
        .as_ref()
        .and_then(serde_yaml::Value::as_mapping)
        .expect("data_config mapping");
    assert_eq!(
        data_map
            .get(serde_yaml::Value::String("depth_levels".into()))
            .and_then(serde_yaml::Value::as_u64),
        Some(1)
    );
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

    let tt = super::super::execution_registry::parse_trade_through_paper_config(
        venue.execution_config.as_ref(),
    )
    .expect("valid trade_through YAML config")
    .expect("TradeThroughPaperConfig parsed from execution_config");
    assert_eq!(tt.fill_delay_ms, 250);
    assert_eq!(tt.cancel_delay_ms, 250);
    assert!(tt.post_only_reject_on_cross);
    assert!(tt.strict_trade_through);
    assert_eq!(tt.maker_fee_bps, Decimal::new(20, 1));
    assert_eq!(tt.taker_fee_bps, Decimal::new(55, 1));
    assert_eq!(
        tt.fill_model,
        super::super::TradeThroughFillModel::PowerProbPartial {
            queue_ahead_usd: Decimal::from(5_000),
            power: 2,
        }
    );
    assert_eq!(tt.min_partial_fill_notional_usd, Decimal::from(5));
    assert_eq!(tt.burst_extra_delay_ms, 500);
    assert_eq!(tt.burst_trade_rate_per_sec, 20);
    assert_eq!(tt.burst_feed_lag_threshold_ms, 120);
    assert!((tt.feed_lag_delay_multiplier - 1.5).abs() < 1e-12);
    assert_eq!(tt.max_burst_extra_delay_ms, 1_500);

    assert_eq!(cfg.risk.risk_type, "Enhanced");
    assert_eq!(cfg.risk.global_notional_limit, Decimal::from(1_000));
    assert_eq!(cfg.risk.starting_balance, Some(Decimal::from(1_000)));
    assert_eq!(cfg.risk.max_concurrent_positions, Some(4));
    assert_eq!(
        cfg.risk.max_pending_order_notional,
        Some(Decimal::from(9_000))
    );
    let enhanced = cfg.risk.enhanced.as_ref().expect("enhanced risk settings");
    assert!(enhanced.circuit_breaker_enabled);
    assert_eq!(enhanced.cb_consecutive_losses, 0);
}
