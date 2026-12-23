//! 系統建構器 - 宣告式裝配與註冊
use crate::sharding::ShardConfig;
use engine::{
    dataflow::{EventConsumer, FlipPolicy},
    rate_budget::RateBudget,
};
use hft_core::{AccountId, InstrumentSpec, Symbol, VenueId};
use ports::{AccountExecutionAdmission, ExecutionClient, RiskManager, Strategy};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::info;

mod builder;
mod config_loader;
mod config_types;
mod execution_registry;
mod infra_exporters;
mod runtime_lifecycle;
mod runtime_management;
mod runtime_startup;
mod simulated_execution;
mod startup_exchange_fetch;
mod startup_metadata_gate;
mod startup_precision_provider;
mod strategy_factory;
mod venue_registry;
mod venue_validation;
mod xs_policy_strategy;

#[cfg(test)]
mod tests;

pub use config_types::{
    ClickHouseConfig, CpuAffinityConfig, EnhancedRiskSettings, ExecutionQueueSettings,
    FormulaExecutionContract, GbdtWickDualDepthRoutingConfig, GbdtWickMicroToxicityConfig,
    GbdtWickRegimeSizingConfig, GbdtWickSymbolPrecisionConfig, InfraConfig, InitialTradingMode,
    InstrumentId, PortfolioSpec, RedisConfig, RiskConfig, RuntimeStrategyConfig,
    StrategyEnhancedRiskOverride, StrategyParams, StrategyRiskLimits, StrategyRiskOverride,
    StrategyType, SystemEngineConfig, TokenizedSecuritiesRiskConfig, TradingWindowConfig,
    VenueCapabilities, VenueConfig, VenueType,
};
pub use runtime_lifecycle::SystemRuntime;
pub use xs_policy_strategy::{XsPolicyShadowStrategy, XsPolicyStrategyInit};
pub use simulated_execution::{
    validate_replay_clock_config, ClockMode, L2QueueConfig, L2QueueTelemetryAtomic,
    L2QueueTelemetrySnapshot, QueueVisibility, RecentJoinsRing, ReplayClockSource,
    SimulatedExecutionClient, SimulatedExecutionConfig, SimulatedExecutionTelemetry,
    SimulatedExecutionTelemetrySnapshot, TradeThroughFillModel, TradeThroughPaperConfig,
};
pub use startup_metadata_gate::{
    derive_strategy_execution_requirements, validate_precision_for_canonical_book,
    validate_strategy_execution_capabilities, StartupMetadataGateReport,
    StrategyExecutionRequirements,
};
pub use startup_precision_provider::{
    parse_binance_spot_exchange_info_precisions, BundlePrecisionExpectation,
    LiveExchangeInfoPrecisionProvider, StartupPrecisionProvider,
};

#[cfg(feature = "adapter-binance-execution")]
use venue_validation::binance_execution_market;
#[cfg(any(
    feature = "adapter-binance-data",
    feature = "adapter-binance-execution",
    feature = "adapter-bybit-execution"
))]
use venue_validation::execution_config_value;
#[cfg(any(
    feature = "adapter-binance-data",
    feature = "adapter-binance-execution"
))]
use venue_validation::{
    binance_data_market, validate_binance_market_config, BinanceMarketIdentity,
};
use venue_validation::{
    bybit_is_linear, quotes_only_enabled, venue_config_to_market_venue_id, venue_type_to_venue_id,
};

/// 系統配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemConfig {
    pub engine: SystemEngineConfig,
    pub venues: Vec<VenueConfig>,
    pub strategies: Vec<RuntimeStrategyConfig>,
    pub risk: RiskConfig,
    /// 僅行情模式（不啟動執行端、不下單）
    #[serde(default)]
    pub quotes_only: bool,
    /// 🔥 Phase 1.5: 執行路由器配置（可選）
    pub router: Option<ports::RouterConfig>,
    pub infra: Option<InfraConfig>,
    /// Phase 1 多帳戶：策略 → 帳戶映射（帳戶 ID 字串）
    #[serde(default)]
    pub strategy_accounts: HashMap<String, String>,
    /// 策略組合配置（投資組合層級）
    #[serde(default)]
    pub portfolios: Vec<PortfolioSpec>,
}

impl SystemConfig {
    /// Returns a clone with plaintext `VenueConfig.{api_key, secret, passphrase}` cleared
    /// for deterministic `runtime_config_hash` computation.
    pub fn redacted_for_hash(&self) -> Self {
        let mut copy = self.clone();
        for venue in &mut copy.venues {
            *venue = venue.redacted_for_hash();
        }
        copy
    }
}

// RiskConfig 與相關型別已移至 config_types 模組

/// 系統建構器 - 使用構建者模式
pub struct SystemBuilder {
    config: SystemConfig,
    event_consumers: Vec<EventConsumer>,
    execution_clients: Vec<Box<dyn ExecutionClient>>,
    simulated_market_bindings: Vec<simulated_execution::MarketBinding>,
    simulated_trade_bindings: Vec<simulated_execution::TradeBinding>,
    selectivity_telemetry: Arc<SimulatedExecutionTelemetry>,
    simulated_execution_telemetries: Vec<Arc<SimulatedExecutionTelemetry>>,
    strategies: Vec<Box<dyn Strategy>>,
    risk_managers: Vec<Box<dyn RiskManager>>,
    // 僅登記市場流規劃，實際橋接在 Runtime::start() 內進行
    market_stream_plans: Vec<(VenueType, String, Vec<InstrumentSpec>)>,
    market_data_planning_error: Option<String>,
    // 分片配置
    shard_config: Option<ShardConfig>,
    // 🔥 Phase 1: 跟蹤執行客戶端對應的交易所
    execution_client_venues: Vec<VenueId>,
    // 🔥 Phase 1.x: 跟蹤執行客戶端對應的帳戶（可選）
    execution_client_accounts: Vec<Option<hft_core::AccountId>>,
    // Registration-time proof that a client was built by the dedicated Binance USD-M branch.
    // The execution worker consumes this alongside its venue and holdings capability checks.
    execution_client_is_binance_usdm: Vec<bool>,
    // Runtime-owned external account proofs. Empty is intentionally deny-all at the worker.
    execution_account_admissions: HashMap<hft_core::AccountId, AccountExecutionAdmission>,
    execution_rate_budget: RateBudget,
    execution_account_egress: HashMap<AccountId, String>,
    initial_trading_mode: InitialTradingMode,
    instrument_catalog: Option<shared_instrument::InstrumentCatalog>,
    startup_precision_provider: Option<Arc<dyn StartupPrecisionProvider>>,
    bundle_precision_expectations: Vec<BundlePrecisionExpectation>,
    strategy_execution_requirements: Vec<StrategyExecutionRequirements>,
}

impl SystemBuilder {
    pub fn new(config: SystemConfig) -> Self {
        Self {
            config,
            event_consumers: Vec::new(),
            execution_clients: Vec::new(),
            simulated_market_bindings: Vec::new(),
            simulated_trade_bindings: Vec::new(),
            selectivity_telemetry: Arc::new(SimulatedExecutionTelemetry::default()),
            simulated_execution_telemetries: Vec::new(),
            strategies: Vec::new(),
            risk_managers: Vec::new(),
            market_stream_plans: Vec::new(),
            market_data_planning_error: None,
            shard_config: None,
            execution_client_venues: Vec::new(),
            execution_client_accounts: Vec::new(),
            execution_client_is_binance_usdm: Vec::new(),
            execution_account_admissions: HashMap::new(),
            execution_rate_budget: RateBudget::default(),
            execution_account_egress: HashMap::new(),
            initial_trading_mode: InitialTradingMode::Normal,
            instrument_catalog: None,
            startup_precision_provider: None,
            bundle_precision_expectations: Vec::new(),
            strategy_execution_requirements: Vec::new(),
        }
    }

    /// Attaches an exact `InstrumentCatalog` checked fail-closed during `SystemRuntime::start()`.
    pub fn with_instrument_catalog(
        mut self,
        catalog: shared_instrument::InstrumentCatalog,
    ) -> Self {
        self.instrument_catalog = Some(catalog);
        self
    }

    /// Attaches an authoritative `StartupPrecisionProvider` consulted before feeds open.
    pub fn with_startup_precision_provider(
        mut self,
        provider: Arc<dyn StartupPrecisionProvider>,
    ) -> Self {
        self.startup_precision_provider = Some(provider);
        self
    }

    /// Attaches signed bundle precision expectations cross-checked against exchange/catalog truth.
    pub fn with_bundle_precision_expectations(
        mut self,
        expectations: Vec<BundlePrecisionExpectation>,
    ) -> Self {
        self.bundle_precision_expectations = expectations;
        self
    }

    /// Attaches explicit strategy execution capability requirements checked against
    /// `VenueExecutionCapabilities::for_venue` before feeds open.
    pub fn with_strategy_execution_requirements(
        mut self,
        requirements: Vec<StrategyExecutionRequirements>,
    ) -> Self {
        self.strategy_execution_requirements = requirements;
        self
    }

    /// Sets the initial trading mode applied after startup reconciliation.
    pub fn with_initial_trading_mode(mut self, mode: InitialTradingMode) -> Self {
        self.initial_trading_mode = mode;
        self
    }

    /// 設置分片配置
    pub fn with_sharding(mut self, shard_config: ShardConfig) -> Self {
        info!("設置分片配置: {}", shard_config.get_stats());
        self.shard_config = Some(shard_config);
        self
    }

    /// 從 YAML 文件加載配置
    pub fn from_yaml(yaml_path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let (config, catalog) = SystemConfig::from_yaml_with_catalog(yaml_path)?;
        let mut builder = Self::new(config);
        builder.instrument_catalog = catalog;
        Ok(builder)
    }

    /// 獲取系統配置（用於測試）
    pub fn config(&self) -> &SystemConfig {
        &self.config
    }

    /// Supplies externally validated, opaque account evidence to the execution boundary.
    /// This intentionally has no YAML/credential-value path; an empty map denies execution.
    pub fn with_execution_account_admissions(
        mut self,
        admissions: HashMap<hft_core::AccountId, AccountExecutionAdmission>,
    ) -> Self {
        self.execution_account_admissions = admissions;
        self
    }

    /// Bind a validated budget and runtime-owned egress identities to the single execution worker.
    /// Missing policy or identity keeps new-order admission closed.
    pub fn with_execution_rate_budget(
        mut self,
        budget: RateBudget,
        account_egress: HashMap<AccountId, String>,
    ) -> Self {
        self.execution_rate_budget = budget;
        self.execution_account_egress = account_egress;
        self
    }

    /// 註冊事件消費者
    pub fn register_event_consumer(mut self, consumer: EventConsumer) -> Self {
        info!("註冊事件消費者");
        self.event_consumers.push(consumer);
        self
    }

    /// 註冊市場數據流（登記規劃，實際橋接在 Runtime::start() 進行）
    pub fn register_market_stream_plan(
        mut self,
        venue: VenueType,
        venue_name: String,
        symbols: Vec<Symbol>,
    ) -> Self {
        info!("登記市場數據流規劃: {:?} {:?}", venue, symbols);
        let venue_id = venue_type_to_venue_id(&venue);
        let instruments = symbols
            .into_iter()
            .map(|symbol| InstrumentSpec::crypto_spot(symbol, venue_id))
            .collect();
        self.market_stream_plans
            .push((venue, venue_name, instruments));
        self
    }

    pub fn register_market_instrument_plan(
        mut self,
        venue: VenueType,
        venue_name: String,
        instruments: Vec<InstrumentSpec>,
    ) -> Self {
        info!("登記市場商品流規劃: {:?} {:?}", venue, instruments);
        self.market_stream_plans
            .push((venue, venue_name, instruments));
        self
    }
}

impl Default for SystemConfig {
    fn default() -> Self {
        Self {
            engine: SystemEngineConfig {
                queue_capacity: 32768,
                stale_us: 3000,
                intent_max_latency_us: 3000,
                intent_max_slippage_bps: None,
                intent_max_order_notional: None,
                intent_max_order_quantity: None,
                top_n: 10,
                flip_policy: FlipPolicy::OnUpdate,
                cpu_affinity: CpuAffinityConfig::default(),
                ack_timeout_ms: 3000,
                reconcile_interval_ms: 5000,
                balance_reconcile_tolerance_usd: rust_decimal::Decimal::ONE,
                auto_cancel_exchange_only: false,
                execution_queue: ExecutionQueueSettings::default(),
            },
            venues: Vec::new(),
            strategies: Vec::new(),
            risk: RiskConfig {
                risk_type: "Default".to_string(),
                global_position_limit: rust_decimal::Decimal::from(1000000),
                global_notional_limit: rust_decimal::Decimal::from(10000000),
                max_daily_trades: 10000,
                max_orders_per_second: 100,
                staleness_threshold_us: 5000,
                max_daily_loss: rust_decimal::Decimal::from(10000),
                max_drawdown_pct: 5.0,
                starting_balance: None,
                max_concurrent_positions: None,
                max_pending_order_notional: None,
                enhanced: None,
                strategy_overrides: std::collections::HashMap::new(),
                tokenized_securities: TokenizedSecuritiesRiskConfig::default(),
            },
            quotes_only: false,
            router: None,
            infra: None,
            strategy_accounts: std::collections::HashMap::new(),
            portfolios: Vec::new(),
        }
    }
}
