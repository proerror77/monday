use hft_core::{Symbol, VenueId};
use rust_decimal::Decimal;
use serde::de::{self, Deserializer};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_yaml::Value as YamlValue;
use shared_instrument::{InstrumentId, VenueCapabilities};
use std::collections::HashMap;
use thiserror::Error;

/// 系統配置根節點。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SystemConfig {
    #[serde(default)]
    pub schema_version: Option<String>,
    pub engine: EngineConfig,
    #[serde(default)]
    pub venues: Vec<VenueConfig>,
    #[serde(default)]
    pub strategies: Vec<StrategyConfig>,
    pub risk: RiskConfig,
    #[serde(default)]
    pub strategy_accounts: HashMap<String, String>,
    #[serde(default)]
    pub portfolios: Vec<PortfolioSpec>,
    #[serde(default)]
    pub quotes_only: bool,
    #[serde(default)]
    pub router: Option<YamlValue>,
    #[serde(default)]
    pub infra: Option<YamlValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EngineConfig {
    pub queue_capacity: usize,
    pub stale_us: u64,
    pub top_n: usize,
    #[serde(default = "default_ack_timeout_ms")]
    pub ack_timeout_ms: u64,
    #[serde(default = "default_reconcile_interval_ms")]
    pub reconcile_interval_ms: u64,
    #[serde(default = "default_balance_reconcile_tolerance_usd")]
    pub balance_reconcile_tolerance_usd: Decimal,
    /// Deprecated compatibility field. Runtime validation rejects `true`.
    #[serde(default)]
    pub auto_cancel_exchange_only: bool,
}

fn default_ack_timeout_ms() -> u64 {
    3000
}
fn default_reconcile_interval_ms() -> u64 {
    5000
}
fn default_balance_reconcile_tolerance_usd() -> Decimal {
    Decimal::ONE
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VenueConfig {
    pub name: String,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(
        deserialize_with = "venue_id_deserialize",
        serialize_with = "venue_id_serialize"
    )]
    pub venue_type: VenueId,
    #[serde(default)]
    pub symbol_catalog: Vec<InstrumentId>,
    #[serde(default)]
    pub capabilities: VenueCapabilities,
    #[serde(default)]
    pub inst_type: Option<String>,
    #[serde(default)]
    pub simulate_execution: bool,
    #[serde(default)]
    pub execution_mode: Option<String>,
    #[serde(default)]
    pub data_config: Option<YamlValue>,
    #[serde(default)]
    pub execution_config: Option<YamlValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyConfig {
    pub name: String,
    pub strategy_type: StrategyType,
    pub symbols: Vec<Symbol>,
    #[serde(default)]
    pub params: StrategyParams,
    #[serde(default)]
    pub risk_limits: Option<StrategyRiskLimits>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PortfolioSpec {
    pub name: String,
    #[serde(default)]
    pub strategies: Vec<String>,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub max_notional: Option<Decimal>,
    #[serde(default)]
    pub max_position: Option<Decimal>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StrategyType {
    Formula,
    FrozenModel,
    ProbabilityReversal,
    GbdtWick,
    XsPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StrategyParams {
    #[default]
    None,
    Formula {
        ast: hft_factor_dsl::FactorAst,
        max_order_notional: Decimal,
        signal_threshold: f64,
    },
    FrozenModel {
        #[serde(flatten)]
        fields: HashMap<String, YamlValue>,
    },
    ProbabilityReversal {
        #[serde(flatten)]
        fields: HashMap<String, YamlValue>,
    },
    GbdtWick {
        #[serde(flatten)]
        fields: HashMap<String, YamlValue>,
    },
    XsPolicy {
        #[serde(flatten)]
        fields: HashMap<String, YamlValue>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StrategyRiskLimits {
    #[serde(default)]
    pub max_notional: Option<Decimal>,
    #[serde(default)]
    pub max_position: Option<Decimal>,
    #[serde(default)]
    pub daily_loss_limit: Option<Decimal>,
    #[serde(default)]
    pub cooldown_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskConfig {
    #[serde(default = "default_risk_type")]
    pub risk_type: String,
    #[serde(default)]
    pub global_position_limit: Decimal,
    #[serde(default)]
    pub global_notional_limit: Decimal,
    #[serde(default)]
    pub max_daily_trades: u32,
    #[serde(default)]
    pub max_orders_per_second: u32,
    #[serde(default)]
    pub staleness_threshold_us: u64,
    #[serde(default = "default_max_daily_loss")]
    pub max_daily_loss: Decimal,
    #[serde(default = "default_max_drawdown_pct")]
    pub max_drawdown_pct: f64,
    #[serde(default)]
    pub starting_balance: Option<Decimal>,
    #[serde(default)]
    pub max_concurrent_positions: Option<usize>,
    #[serde(default)]
    pub max_pending_order_notional: Option<Decimal>,
    #[serde(default)]
    pub enhanced: Option<EnhancedRiskSettings>,
    #[serde(default)]
    pub strategy_overrides: HashMap<String, StrategyRiskOverride>,
    #[serde(default)]
    pub tokenized_securities: TokenizedSecuritiesRiskConfig,
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self {
            risk_type: default_risk_type(),
            global_position_limit: Decimal::ZERO,
            global_notional_limit: Decimal::ZERO,
            max_daily_trades: 0,
            max_orders_per_second: 0,
            staleness_threshold_us: 0,
            max_daily_loss: default_max_daily_loss(),
            max_drawdown_pct: default_max_drawdown_pct(),
            starting_balance: None,
            max_concurrent_positions: None,
            max_pending_order_notional: None,
            enhanced: None,
            strategy_overrides: HashMap::new(),
            tokenized_securities: TokenizedSecuritiesRiskConfig::default(),
        }
    }
}

fn default_risk_type() -> String {
    "Default".to_string()
}

fn default_max_daily_loss() -> Decimal {
    Decimal::from(10000)
}

fn default_max_drawdown_pct() -> f64 {
    5.0
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EnhancedRiskSettings {
    #[serde(default)]
    pub max_position_per_symbol: Decimal,
    #[serde(default)]
    pub max_order_notional: Decimal,
    #[serde(default)]
    pub max_orders_per_minute: u32,
    #[serde(default)]
    pub max_orders_per_hour: u32,
    #[serde(default)]
    pub global_order_cooldown_ms: u64,
    #[serde(default)]
    pub symbol_order_cooldown_ms: u64,
    #[serde(default)]
    pub failed_order_penalty_ms: u64,
    #[serde(default)]
    pub market_data_staleness_us: u64,
    #[serde(default)]
    pub inference_staleness_us: u64,
    #[serde(default)]
    pub execution_report_staleness_us: u64,
    #[serde(default)]
    pub max_daily_loss: Decimal,
    #[serde(default)]
    pub max_drawdown_pct: f64,
    #[serde(default)]
    pub max_consecutive_losses: u32,
    #[serde(default)]
    pub max_position_loss_pct: f64,
    #[serde(default)]
    pub circuit_breaker_enabled: bool,
    #[serde(default)]
    pub cb_daily_loss_threshold: Decimal,
    #[serde(default)]
    pub cb_drawdown_threshold: f64,
    #[serde(default)]
    pub cb_consecutive_losses: u32,
    #[serde(default)]
    pub cb_recovery_time_minutes: u64,
    #[serde(default)]
    pub starting_balance: Option<Decimal>,
    #[serde(default)]
    pub max_concurrent_positions: Option<usize>,
    #[serde(default)]
    pub max_pending_order_notional: Option<Decimal>,
    #[serde(default)]
    pub trading_window: Option<TradingWindowConfig>,
    #[serde(default)]
    pub aggressive_mode: bool,
    #[serde(default)]
    pub dry_run_mode: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradingWindowConfig {
    pub start_hour_utc: u8,
    pub end_hour_utc: u8,
    pub allowed_weekdays: Vec<String>,
    #[serde(default)]
    pub market_holidays: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StrategyRiskOverride {
    #[serde(default)]
    pub max_position: Option<Decimal>,
    #[serde(default)]
    pub max_notional: Option<Decimal>,
    #[serde(default)]
    pub max_orders_per_second: Option<u32>,
    #[serde(default)]
    pub order_cooldown_ms: Option<u64>,
    #[serde(default)]
    pub staleness_threshold_us: Option<u64>,
    #[serde(default)]
    pub max_daily_loss: Option<Decimal>,
    #[serde(default)]
    pub aggressive_mode: Option<bool>,
    #[serde(default)]
    pub enhanced_overrides: Option<StrategyEnhancedRiskOverride>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StrategyEnhancedRiskOverride {
    #[serde(default)]
    pub max_drawdown_pct: Option<f64>,
    #[serde(default)]
    pub max_consecutive_losses: Option<u32>,
    #[serde(default)]
    pub circuit_breaker_enabled: Option<bool>,
    #[serde(default)]
    pub dry_run_mode: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenizedSecuritiesRiskConfig {
    #[serde(default)]
    pub allow_trading: bool,
    #[serde(default)]
    pub evidence_max_age_us: u64,
    #[serde(default)]
    pub max_notional_per_symbol: Decimal,
    #[serde(default)]
    pub max_asset_class_notional: Decimal,
    #[serde(default)]
    pub min_top_depth_usd: Decimal,
    #[serde(default)]
    pub max_spread_bps: Decimal,
    #[serde(default = "default_freeze_on_corporate_action")]
    pub freeze_on_corporate_action: bool,
    #[serde(default)]
    pub restricted_jurisdictions: Vec<String>,
}

impl Default for TokenizedSecuritiesRiskConfig {
    fn default() -> Self {
        Self {
            allow_trading: false,
            evidence_max_age_us: 0,
            max_notional_per_symbol: Decimal::ZERO,
            max_asset_class_notional: Decimal::ZERO,
            min_top_depth_usd: Decimal::ZERO,
            max_spread_bps: Decimal::ZERO,
            freeze_on_corporate_action: default_freeze_on_corporate_action(),
            restricted_jurisdictions: vec!["US".to_string()],
        }
    }
}

fn default_freeze_on_corporate_action() -> bool {
    true
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to parse config: {0}")]
    Parse(String),
}

impl SystemConfig {
    pub fn from_yaml_str(s: &str) -> Result<Self, ConfigError> {
        serde_yaml::from_str(s).map_err(|e| ConfigError::Parse(e.to_string()))
    }
}

#[cfg(test)]
mod tests;

impl SystemConfig {
    pub fn example_config() -> &'static str {
        include_str!("../examples/system_v2.yaml")
    }
}

fn venue_id_deserialize<'de, D>(deserializer: D) -> Result<VenueId, D::Error>
where
    D: Deserializer<'de>,
{
    struct VenueIdVisitor;

    impl<'de> serde::de::Visitor<'de> for VenueIdVisitor {
        type Value = VenueId;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("string (e.g. BINANCE) 或數值 venue id")
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(VenueId(value as u16))
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            VenueId::from_str(value)
                .or_else(|| VenueId::from_str(&camel_to_snake_upper(value)))
                .ok_or_else(|| E::custom(format!("未知的 venue_id: {}", value)))
        }

        fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            self.visit_str(&value)
        }
    }

    deserializer.deserialize_any(VenueIdVisitor)
}

fn camel_to_snake_upper(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 4);
    for (idx, ch) in value.chars().enumerate() {
        if idx > 0 && ch.is_ascii_uppercase() && !out.ends_with('_') {
            out.push('_');
        }
        out.push(ch.to_ascii_uppercase());
    }
    out
}

fn venue_id_serialize<S>(venue: &VenueId, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(venue.as_str())
}
