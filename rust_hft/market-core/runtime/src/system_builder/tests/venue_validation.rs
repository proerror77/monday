#![allow(unused_imports)]
use super::super::venue_validation::*;
use super::super::*;
use super::*;
use async_trait::async_trait;
use engine::{create_execution_queues, rate_budget::RateBudget, ExecutionQueueConfig};
use futures::stream;
use hft_core::*;
use ports::*;
use rust_decimal::Decimal;
use shared_instrument::InstrumentId;
use std::collections::HashMap;
use std::sync::Arc;

#[test]
fn explicit_usdm_venue_uses_futures_identity_for_account_binding() {
    let venue = VenueConfig {
        name: "binance-usdm".to_string(),
        account_id: Some("usdm-account".to_string()),
        venue_type: VenueType::Binance,
        ws_public: None,
        ws_private: None,
        rest: None,
        api_key: None,
        secret: None,
        passphrase: None,
        execution_mode: Some("Testnet".to_string()),
        capabilities: VenueCapabilities::default(),
        inst_type: Some("usdm".to_string()),
        simulate_execution: false,
        symbol_catalog: vec![InstrumentId::new("BTCUSDT@BINANCE")],
        data_config: None,
        execution_config: Some(serde_yaml::from_str("market: usdm").unwrap()),
        secret_ref_api_key: None,
        secret_ref_secret: None,
        secret_ref_passphrase: None,
    };

    assert_eq!(
        venue_config_to_execution_venue_id(&venue).unwrap(),
        VenueId::BINANCE_FUTURES
    );
}

#[test]
fn conflicting_binance_market_selectors_fail_closed() {
    let venue = VenueConfig {
        name: "binance-conflicting-market".to_string(),
        account_id: None,
        venue_type: VenueType::Binance,
        ws_public: None,
        ws_private: None,
        rest: None,
        api_key: None,
        secret: None,
        passphrase: None,
        execution_mode: Some("Paper".to_string()),
        capabilities: VenueCapabilities::default(),
        inst_type: Some("spot".to_string()),
        simulate_execution: true,
        symbol_catalog: vec![InstrumentId::new("BTCUSDT@BINANCE")],
        data_config: None,
        execution_config: Some(serde_yaml::from_str("market: usdm\nmarket_type: usdm").unwrap()),
        secret_ref_api_key: None,
        secret_ref_secret: None,
        secret_ref_passphrase: None,
    };
    assert!(validate_binance_market_config(&venue)
        .expect_err("execution and data market selectors must agree")
        .contains("different markets"));

    let Err(error) = SystemBuilder::new(SystemConfig {
        quotes_only: true,
        venues: vec![venue],
        ..Default::default()
    })
    .auto_register_adapters_strict() else {
        panic!("strict registration must reject conflicting market selectors");
    };
    assert!(error.to_string().contains("different markets"));
}

#[test]
fn conflicting_binance_market_and_market_type_fail_closed() {
    let execution_config: serde_yaml::Value =
        serde_yaml::from_str("market: spot\nmarket_type: usdm").unwrap();
    let error = binance_execution_market(Some(&execution_config))
        .expect_err("conflicting execution selectors must be rejected");
    assert!(error.contains("market and market_type"));
}

#[test]
fn usdm_account_environment_binding_matches_the_futures_client_identity() {
    let account_id = hft_core::AccountId("usdm-account".to_string());
    let venue = VenueConfig {
        name: "binance-usdm".to_string(),
        account_id: Some(account_id.0.clone()),
        venue_type: VenueType::Binance,
        ws_public: None,
        ws_private: None,
        rest: None,
        api_key: None,
        secret: None,
        passphrase: None,
        execution_mode: Some("Testnet".to_string()),
        capabilities: VenueCapabilities::default(),
        inst_type: Some("usdm".to_string()),
        simulate_execution: false,
        symbol_catalog: vec![InstrumentId::new("BTCUSDT@BINANCE")],
        data_config: None,
        execution_config: Some(serde_yaml::from_str("market: usdm").unwrap()),
        secret_ref_api_key: None,
        secret_ref_secret: None,
        secret_ref_passphrase: None,
    };
    let config = SystemConfig {
        venues: vec![venue],
        ..Default::default()
    };
    let environments = bind_execution_account_environments(
        &config,
        &[Some(account_id.clone())],
        &[VenueId::BINANCE_FUTURES],
        &std::collections::HashMap::from([(account_id.clone(), 0)]),
    );

    assert_eq!(
        environments.get(&account_id),
        Some(&AccountExecutionEnvironment::Testnet)
    );
}
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn only_real_live_execution_requires_authoritative_balance_reconciliation() {
    let mut config = SystemConfig {
        venues: vec![live_venue_config()],
        ..Default::default()
    };
    assert!(requires_authoritative_balance_reconciliation(&config));

    config.venues[0].simulate_execution = true;
    assert!(!requires_authoritative_balance_reconciliation(&config));

    config.venues[0].simulate_execution = false;
    config.venues[0].execution_mode = Some("Paper".to_string());
    assert!(!requires_authoritative_balance_reconciliation(&config));

    config.venues[0].execution_mode = Some("Live".to_string());
    config.quotes_only = true;
    assert!(!requires_authoritative_balance_reconciliation(&config));
}

#[test]
fn invalid_intent_execution_limits_fail_closed_before_runtime_start() {
    let mut config = SystemConfig::default();
    config.engine.intent_max_slippage_bps = Some(10_001);

    let Err(error) = SystemBuilder::new(config.clone()).auto_register_adapters_strict() else {
        panic!("strict registration accepted invalid intent limits");
    };
    assert!(error.to_string().contains("intent_max_slippage_bps"));

    let runtime = SystemBuilder::new(config).build();
    assert_eq!(
        runtime.engine.try_lock().unwrap().trading_mode(),
        engine::TradingMode::Paused
    );
}

#[test]
fn deprecated_exchange_only_auto_cancel_fails_closed_before_runtime_start() {
    let mut config = SystemConfig::default();
    config.engine.auto_cancel_exchange_only = true;

    let Err(error) = SystemBuilder::new(config.clone()).auto_register_adapters_strict() else {
        panic!("strict registration accepted unsupported exchange-only auto-cancel");
    };
    assert!(error.to_string().contains("auto_cancel_exchange_only"));

    let runtime = SystemBuilder::new(config).build();
    assert_eq!(
        runtime.engine.try_lock().unwrap().trading_mode(),
        engine::TradingMode::Paused
    );
}

#[test]
fn shared_portfolio_rejects_usdm_with_another_market() {
    let mut usdm = live_venue_config();
    usdm.name = "binance-usdm".to_string();
    usdm.inst_type = Some("usdm".to_string());
    usdm.execution_config = Some(serde_yaml::from_str("market: usdm").unwrap());
    let config = SystemConfig {
        venues: vec![live_venue_config(), usdm],
        ..Default::default()
    };

    let Err(error) = SystemBuilder::new(config).auto_register_adapters_strict() else {
        panic!("shared symbol-only portfolio must reject mixed USD-M and other markets");
    };
    assert!(error.to_string().contains("shared portfolio ledger"));
}
