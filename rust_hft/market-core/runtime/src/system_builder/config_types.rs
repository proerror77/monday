//! 配置型別模組：逐步將 system_builder.rs 中的配置結構抽離於此
//! 注意：優先重用 shared_config 既有型別，僅保留 runtime 專屬欄位。

use engine::dataflow::FlipPolicy;
use hft_core::{Symbol, VenueId};
use hft_factor_dsl::FactorAst;
use ports::VenueSpec;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Initial trading mode applied after startup reconciliation.
///
/// Intentionally excluded from [`crate::SystemConfig`] so startup mode flags never
/// invalidate `SignedDeploymentEnvelope.runtime_config_hash`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InitialTradingMode {
    /// Resume normal trading after startup reconciliation (default for Paper / Shadow).
    #[default]
    Normal,
    /// Remain in `TradingMode::Paused` with execution intake disabled after connecting feeds
    /// and finishing startup reconciliation until explicit operator `ResumeTrading`.
    Paused,
}

/// 基礎設施配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InfraConfig {
    pub redis: Option<RedisConfig>,
    pub clickhouse: Option<ClickHouseConfig>,
}

/// Redis 配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedisConfig {
    pub url: String,
}

/// ClickHouse 配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClickHouseConfig {
    pub url: String,
    pub database: Option<String>,
}

/// 引擎層配置（從 system_builder.rs 抽離）
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SystemEngineConfig {
    #[serde(default = "default_queue_capacity")]
    pub queue_capacity: usize,
    #[serde(default = "default_stale_us")]
    pub stale_us: u64,
    /// Maximum local quote-to-submission age; do not derive this from public feed cadence.
    #[serde(default = "default_intent_max_latency_us")]
    pub intent_max_latency_us: u64,
    /// Verified deployment ceiling attached to every order intent.
    #[serde(default)]
    pub intent_max_slippage_bps: Option<i32>,
    /// Verified deployment notional ceiling attached to every order intent.
    #[serde(default)]
    pub intent_max_order_notional: Option<Decimal>,
    /// Verified deployment quantity ceiling attached to every order intent.
    #[serde(default)]
    pub intent_max_order_quantity: Option<Decimal>,
    #[serde(default = "default_top_n")]
    pub top_n: usize,
    #[serde(default)]
    pub flip_policy: FlipPolicy,
    #[serde(default)]
    pub cpu_affinity: CpuAffinityConfig,
    /// Ack timeout for execution worker (ms)
    #[serde(default = "default_ack_timeout_ms")]
    pub ack_timeout_ms: u64,
    /// Reconciliation interval (ms)
    #[serde(default = "default_reconcile_interval_ms")]
    pub reconcile_interval_ms: u64,
    /// Maximum absolute USD difference accepted between exchange and local equity.
    #[serde(default = "default_balance_reconcile_tolerance_usd")]
    pub balance_reconcile_tolerance_usd: Decimal,
    /// Deprecated compatibility field. Runtime validation rejects `true`; cancellations require
    /// the OMS-aware runtime control plane.
    #[serde(default)]
    pub auto_cancel_exchange_only: bool,
    /// 執行隊列與 worker 設定
    #[serde(default)]
    pub execution_queue: ExecutionQueueSettings,
}

impl SystemEngineConfig {
    pub(crate) fn validate_intent_execution_limits(&self) -> Result<(), String> {
        if self
            .intent_max_slippage_bps
            .is_some_and(|value| !(1..=10_000).contains(&value))
        {
            return Err("engine.intent_max_slippage_bps must be in 1..=10000".to_string());
        }
        if self
            .intent_max_order_notional
            .is_some_and(|value| value <= Decimal::ZERO)
        {
            return Err("engine.intent_max_order_notional must be positive".to_string());
        }
        if self
            .intent_max_order_quantity
            .is_some_and(|value| value <= Decimal::ZERO)
        {
            return Err("engine.intent_max_order_quantity must be positive".to_string());
        }
        Ok(())
    }
}

fn default_queue_capacity() -> usize {
    32768
}

fn default_stale_us() -> u64 {
    3000
}

fn default_intent_max_latency_us() -> u64 {
    3000
}

fn default_top_n() -> usize {
    10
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CpuAffinityConfig {
    /// 將引擎主循環綁定到指定 CPU 核心（0-based）
    pub engine_core: Option<usize>,
    /// Optional dedicated CPU core (0-based) for pinning `ExecutionWorker`.
    #[serde(default)]
    pub execution_core: Option<usize>,
    /// Optional adaptive spin-wait budget (microseconds) before parking on `Notify`.
    /// Defaults to 100 us when `engine_core` is pinned and 0 us when unpinned.
    #[serde(default)]
    pub spin_wait_us: Option<u64>,
    /// Optional adaptive spin-wait budget (microseconds) for `ExecutionWorker` before parking on
    /// `intent_notify`. Defaults to `spin_wait_us.unwrap_or(100)` when `execution_core` is pinned
    /// and 0 us when unpinned.
    #[serde(default)]
    pub execution_spin_wait_us: Option<u64>,
}

impl CpuAffinityConfig {
    /// Resolves the effective adaptive spin-wait window in microseconds.
    #[inline]
    pub const fn effective_spin_wait_us(&self) -> u64 {
        match self.spin_wait_us {
            Some(us) => us,
            None if self.engine_core.is_some() => 100,
            None => 0,
        }
    }

    /// Resolves the effective adaptive spin-wait window for `ExecutionWorker` in microseconds.
    #[inline]
    pub const fn effective_execution_spin_wait_us(&self) -> u64 {
        match self.execution_spin_wait_us {
            Some(us) => us,
            None if self.execution_core.is_some() => match self.spin_wait_us {
                Some(us) => us,
                None => 100,
            },
            None => 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionQueueSettings {
    #[serde(default = "default_intent_queue_capacity")]
    pub intent_queue_capacity: usize,
    #[serde(default = "default_event_queue_capacity")]
    pub event_queue_capacity: usize,
    #[serde(default = "default_execution_batch_size")]
    pub batch_size: usize,
    #[serde(default = "default_worker_batch_size")]
    pub worker_batch_size: usize,
    #[serde(default = "default_worker_idle_sleep_ms")]
    pub worker_idle_sleep_ms: u64,
}

impl Default for ExecutionQueueSettings {
    fn default() -> Self {
        Self {
            intent_queue_capacity: default_intent_queue_capacity(),
            event_queue_capacity: default_event_queue_capacity(),
            batch_size: default_execution_batch_size(),
            worker_batch_size: default_worker_batch_size(),
            worker_idle_sleep_ms: default_worker_idle_sleep_ms(),
        }
    }
}

const fn default_intent_queue_capacity() -> usize {
    4096
}

const fn default_event_queue_capacity() -> usize {
    8192
}

const fn default_execution_batch_size() -> usize {
    32
}

const fn default_worker_batch_size() -> usize {
    16
}

const fn default_worker_idle_sleep_ms() -> u64 {
    1
}

/// 策略級風控限制
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StrategyRiskLimits {
    pub max_notional: Decimal,
    pub max_position: Decimal,
    pub daily_loss_limit: Decimal,
    pub cooldown_ms: u64,
}

pub use shared_config::{
    EnhancedRiskSettings, RiskConfig, StrategyEnhancedRiskOverride, StrategyRiskOverride,
    StrategyType, TokenizedSecuritiesRiskConfig, TradingWindowConfig,
};

/// 投資組合設定，用於聚合多策略並套用整體限制
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PortfolioSpec {
    pub name: String,
    #[serde(default)]
    pub strategies: Vec<String>,
    #[serde(default)]
    pub max_notional: Option<Decimal>,
    #[serde(default)]
    pub max_position: Option<Decimal>,
    #[serde(default)]
    pub max_drawdown_pct: Option<f64>,
    #[serde(default)]
    pub notes: Option<String>,
}

// Venue definitions

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VenueConfig {
    pub name: String,
    /// 具名帳戶/實例 ID（同交易所多帳戶時用於路由）
    #[serde(default)]
    pub account_id: Option<String>,
    pub venue_type: VenueType,
    pub ws_public: Option<String>,
    pub ws_private: Option<String>,
    pub rest: Option<String>,
    /// API 密鑰（支援 ${VAR_NAME} 展開，或直接值，向後相容）
    pub api_key: Option<String>,
    /// API 秘密（支援 ${VAR_NAME} 展開，或直接值，向後相容）
    pub secret: Option<String>,
    /// Passphrase（支援 ${VAR_NAME} 展開，或直接值，向後相容）
    pub passphrase: Option<String>, // Bitget 等需要 passphrase 的交易所
    /// 秘密管理器參考鍵（取代 api_key，優先於明文值）
    /// 格式：「venue::field」，例：「bitget::api_key」
    /// 優先級：secret_ref > api_key
    #[serde(default)]
    pub secret_ref_api_key: Option<String>,
    /// 秘密管理器參考鍵（取代 secret，優先於明文值）
    /// 格式：「venue::field」，例：「bitget::secret」
    /// 優先級：secret_ref > secret
    #[serde(default)]
    pub secret_ref_secret: Option<String>,
    /// 秘密管理器參考鍵（取代 passphrase，優先於明文值）
    /// 格式：「venue::field」，例：「bitget::passphrase」
    /// 優先級：secret_ref > passphrase
    #[serde(default)]
    pub secret_ref_passphrase: Option<String>,
    pub execution_mode: Option<String>, // "Paper" | "Live"，預設為 Paper
    pub capabilities: VenueCapabilities,
    /// 產品型別（Bitget：SPOT/USDT-FUTURES/COIN-FUTURES/USDC-FUTURES）
    #[serde(default)]
    pub inst_type: Option<String>,
    #[serde(default)]
    pub simulate_execution: bool,
    #[serde(default)]
    pub symbol_catalog: Vec<shared_instrument::InstrumentId>,
    #[serde(default)]
    pub data_config: Option<serde_yaml::Value>,
    #[serde(default)]
    pub execution_config: Option<serde_yaml::Value>,
}

impl VenueConfig {
    /// Returns a clone with plaintext credentials (`api_key`, `secret`, `passphrase`) cleared
    /// so rotating `${VAR}` credentials never invalidates `runtime_config_hash`.
    pub fn redacted_for_hash(&self) -> Self {
        let mut copy = self.clone();
        copy.api_key = None;
        copy.secret = None;
        copy.passphrase = None;
        copy
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum VenueType {
    Bitget,
    Binance,
    BinancePrediction,
    Bybit,
    Hyperliquid,
    Lighter,
    Backpack,
    Polymarket,
    Mock,
}

pub use shared_instrument::{InstrumentId, VenueCapabilities};

// Strategy definitions

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeStrategyConfig {
    pub name: String,
    pub strategy_type: StrategyType,
    pub symbols: Vec<Symbol>,
    pub params: StrategyParams,
    pub risk_limits: StrategyRiskLimits,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormulaExecutionContract {
    pub venue: VenueId,
    pub venue_spec: VenueSpec,
    pub cross_spread: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GbdtWickSymbolPrecisionConfig {
    pub symbol: String,
    pub tick_size: f64,
    pub qty_step: f64,
    pub min_order_qty: f64,
    pub min_notional_value: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GbdtWickDualDepthRoutingConfig {
    pub secondary_depth_bps: f64,
    pub allow_secondary_in_isolated: bool,
    pub allow_secondary_in_partial_sync: bool,
    pub allow_secondary_in_broad_sync: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GbdtWickRegimeSizingConfig {
    pub isolated_mult: f64,
    pub partial_sync_mult: f64,
    pub broad_sync_mult: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GbdtWickMicroToxicityConfig {
    pub guard: hft_model_runtime::micro_transformer::MicroToxicityGuardConfig,
    pub model: hft_model_runtime::micro_transformer::MicroTransformer30s2mV1,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StrategyParams {
    ProbabilityReversal {
        spec: Box<hft_model_runtime::prediction_probability::ProbabilityReversalSpecV1>,
        max_order_notional: Decimal,
        max_order_quantity: Decimal,
    },
    Formula {
        ast: FactorAst,
        max_order_notional: Decimal,
        signal_threshold: f64,
        #[serde(default)]
        target_position: bool,
        #[serde(default)]
        evaluation_interval_millis: Option<u64>,
        #[serde(default)]
        execution_contract: Option<FormulaExecutionContract>,
    },
    FrozenModel {
        program: Box<hft_factor_dsl::model_program::FrozenFactorModelV1>,
        max_order_notional: Decimal,
        execution_contract: FormulaExecutionContract,
    },
    GbdtWick {
        ensemble: Box<hft_model_runtime::gbdt::LightGbmEnsembleV1>,
        precisions: Vec<GbdtWickSymbolPrecisionConfig>,
        initial_equity_usd: f64,
        target_venue: VenueId,
        #[serde(default)]
        clock_interval_micros: Option<u64>,
        #[serde(default)]
        state_path: Option<String>,
        #[serde(default)]
        init_timestamp_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        micro_toxicity: Option<Box<GbdtWickMicroToxicityConfig>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        regime_sizing: Option<GbdtWickRegimeSizingConfig>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dual_depth_routing: Option<GbdtWickDualDepthRoutingConfig>,
    },
    XsPolicy {
        policy: Box<hft_model_runtime::xs_policy::FrozenXsAllocatorPolicyV1>,
        precisions: Vec<GbdtWickSymbolPrecisionConfig>,
        initial_equity_usd: f64,
        target_venue: VenueId,
        #[serde(default)]
        cross_spread: bool,
        max_symbol_exposure: Decimal,
        max_order_notional: Decimal,
        #[serde(default)]
        max_portfolio_notional: Option<Decimal>,
        #[serde(default)]
        max_order_quantity: Option<Decimal>,
        #[serde(default)]
        max_position_quantity: Option<Decimal>,
    },
}
