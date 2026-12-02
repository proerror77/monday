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
