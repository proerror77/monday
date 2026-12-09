use super::*;

#[test]
fn test_parse_system_config() {
    let yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10

venues:
  - name: binance
    account_id: binance_paper
    venue_type: BINANCE
    execution_mode: Paper
    symbol_catalog: [ "BTCUSDT@BINANCE" ]

strategies:
  - name: formula_btc
    strategy_type: Formula
    symbols: [ "BTCUSDT" ]
    params:
      kind: formula
      ast:
        Terminal:
          Field: book_imbalance
      max_order_notional: 100
      signal_threshold: 0.1

risk:
  global_position_limit: 1000
  global_notional_limit: 100000
  max_daily_trades: 100
  max_orders_per_second: 10
  staleness_threshold_us: 5000
"#;

    let config = SystemConfig::from_yaml_str(yaml).expect("parse config");
    assert_eq!(config.engine.top_n, 10);
    assert_eq!(config.strategies.len(), 1);
    assert_eq!(config.venues.len(), 1);
    assert_eq!(
        config.venues[0].account_id.as_deref(),
        Some("binance_paper")
    );
    assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Paper"));
    assert_eq!(config.risk.risk_type, "Default");
    assert_eq!(config.risk.max_daily_loss, Decimal::from(10000));
    assert_eq!(config.risk.max_drawdown_pct, 5.0);
}

#[test]
fn prod_system_yaml_round_trips_through_canonical_shared_config() {
    let prod_yaml = include_str!("../../../config/prod/system.yaml");
    let parsed = SystemConfig::from_yaml_str(prod_yaml).expect("parse prod system.yaml");
    assert_eq!(parsed.schema_version.as_deref(), Some("v2"));
    assert_eq!(parsed.venues.len(), 1);
    assert_eq!(parsed.venues[0].venue_type, VenueId::BYBIT);
    assert_eq!(
        parsed.venues[0].account_id.as_deref(),
        Some("bybit_linear_paper")
    );
    assert_eq!(parsed.venues[0].inst_type.as_deref(), Some("linear"));
    assert!(parsed.venues[0].simulate_execution);
    assert_eq!(parsed.venues[0].execution_mode.as_deref(), Some("Paper"));
    assert!(parsed.venues[0].capabilities.supports_incremental_book);
    assert!(!parsed.venues[0].capabilities.supports_private_ws);
    assert!(parsed.venues[0].capabilities.allows_post_only);
    assert_eq!(parsed.risk.risk_type, "Default");
    assert_eq!(parsed.risk.global_position_limit, Decimal::from(100));
    assert_eq!(parsed.risk.global_notional_limit, Decimal::from(50000));
    assert_eq!(parsed.risk.max_daily_loss, Decimal::from(1000));
    assert!(parsed.risk.tokenized_securities.freeze_on_corporate_action);

    let reserialized = serde_yaml::to_string(&parsed).expect("serialize prod system.yaml");
    let reparsed = SystemConfig::from_yaml_str(&reserialized).expect("reparse prod system.yaml");
    assert_eq!(reparsed.venues[0].capabilities, parsed.venues[0].capabilities);
    assert_eq!(reparsed.risk.max_daily_loss, parsed.risk.max_daily_loss);
    assert_eq!(
        reparsed.risk.tokenized_securities.freeze_on_corporate_action,
        parsed.risk.tokenized_securities.freeze_on_corporate_action
    );
}

#[test]
fn enhanced_risk_and_strategy_overrides_round_trip_yaml() {
    let yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
risk:
  risk_type: Enhanced
  global_position_limit: 50
  global_notional_limit: 25000
  enhanced:
    max_position_per_symbol: 25
    max_order_notional: 5000
    max_orders_per_minute: 30
    circuit_breaker_enabled: true
    cb_consecutive_losses: 4
    dry_run_mode: true
  strategy_overrides:
    alpha_1:
      max_position: 10
      max_notional: 2000
      enhanced_overrides:
        max_drawdown_pct: 2.5
        dry_run_mode: true
"#;
    let parsed = SystemConfig::from_yaml_str(yaml).expect("parse enhanced risk yaml");
    let enhanced = parsed.risk.enhanced.as_ref().expect("enhanced present");
    assert_eq!(enhanced.max_position_per_symbol, Decimal::from(25));
    assert_eq!(enhanced.cb_consecutive_losses, 4);
    assert!(enhanced.dry_run_mode);
    let ov = parsed
        .risk
        .strategy_overrides
        .get("alpha_1")
        .expect("override present");
    assert_eq!(ov.max_position, Some(Decimal::from(10)));
    assert_eq!(
        ov.enhanced_overrides.as_ref().and_then(|e| e.max_drawdown_pct),
        Some(2.5)
    );
    let round_tripped =
        SystemConfig::from_yaml_str(&serde_yaml::to_string(&parsed).expect("serialize"))
            .expect("reparse");
    assert_eq!(
        round_tripped.risk.enhanced.as_ref().unwrap().max_order_notional,
        Decimal::from(5000)
    );
}
