//! 系統建構器 - 宣告式裝配與註冊
use crate::sharding::ShardConfig;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{error, info, warn};

// strategy_factory 僅在 runtime_management 使用
use crate::portfolio_manager::PortfolioManager;
use engine::{
    create_execution_queues,
    dataflow::{EventConsumer, FlipPolicy},
    rate_budget::RateBudget,
    Engine, EngineConfig, ExecutionQueueConfig, ExecutionWorkerConfig,
};
use hft_core::HftError;
use hft_core::*;
use ports::*;
use std::collections::HashMap;
use tokio::sync::{Mutex, Notify};

mod config_loader;
mod config_types; // 預留：後續逐步搬移配置型別
mod execution_registry;
mod infra_exporters;
mod runtime_management;
mod simulated_execution;
mod strategy_factory;
mod venue_registry; // 預留：後續搬移 Redis/ClickHouse 導出

// 將部分配置型別從子模組對外公開
pub use config_types::{
    ClickHouseConfig, CpuAffinityConfig, EnhancedRiskSettings, ExecutionQueueSettings,
    FormulaExecutionContract, GbdtWickSymbolPrecisionConfig, InfraConfig, PortfolioSpec,
    RedisConfig, RiskConfig, RuntimeStrategyConfig, StrategyEnhancedRiskOverride, StrategyParams,
    StrategyRiskLimits, StrategyRiskOverride, StrategyType, SystemEngineConfig,
    TokenizedSecuritiesRiskConfig, TradingWindowConfig, VenueCapabilities, VenueConfig, VenueType,
};
pub use simulated_execution::{
    SimulatedExecutionClient, SimulatedExecutionTelemetry, SimulatedExecutionTelemetrySnapshot,
    TradeThroughFillModel, TradeThroughPaperConfig,
};

// ClickHouse 行結構已移至 system_builder::infra_exporters（feature = "clickhouse"）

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
        }
    }

    /// 設置分片配置
    pub fn with_sharding(mut self, shard_config: ShardConfig) -> Self {
        info!("設置分片配置: {}", shard_config.get_stats());
        self.shard_config = Some(shard_config);
        self
    }

    /// 從 YAML 文件加載配置
    pub fn from_yaml(yaml_path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let config = config_loader::load_config_from_yaml(yaml_path)?;
        Ok(Self::new(config))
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

    /// Register the in-process paper execution adapter used by bounded Paper/Shadow runs.
    pub fn register_simulated_execution_client(mut self, venue: VenueId) -> Self {
        let client = simulated_execution::SimulatedExecutionClient::new(venue)
            .with_telemetry(Arc::clone(&self.selectivity_telemetry));
        self.simulated_market_bindings.push(client.market_binding());
        self.simulated_execution_telemetries
            .push(client.telemetry());
        self = self.register_execution_client_with_venue(client, venue);
        self
    }

    /// Register an in-process trade-through paper execution adapter (D2) bound to both
    /// canonical L2 quotes and real-time `publicTrade` prints.
    pub fn register_simulated_trade_through_execution_client(
        mut self,
        venue: VenueId,
        config: TradeThroughPaperConfig,
        account: Option<hft_core::AccountId>,
    ) -> Self {
        let client =
            simulated_execution::SimulatedExecutionClient::with_trade_through_paper(venue, config)
                .with_telemetry(Arc::clone(&self.selectivity_telemetry));
        self.simulated_market_bindings.push(client.market_binding());
        self.simulated_trade_bindings.push(client.trade_binding());
        self.simulated_execution_telemetries
            .push(client.telemetry());
        self = self.register_execution_client_with_key(client, venue, account);
        self
    }

    /// 註冊執行客戶端 (不推薦使用 - 無法構建真實的 venue 映射)
    pub fn register_execution_client<E: ExecutionClient + 'static>(mut self, client: E) -> Self {
        warn!("使用不推薦的 register_execution_client 方法: {}。建議使用 register_execution_client_with_venue",
              std::any::type_name::<E>());
        self.execution_clients.push(Box::new(client));
        self.execution_client_is_binance_usdm.push(false);
        self
    }

    /// 註冊執行客戶端並指定對應的交易所
    pub fn register_execution_client_with_venue<E: ExecutionClient + 'static>(
        self,
        client: E,
        venue: VenueId,
    ) -> Self {
        self.register_execution_client_with_key(client, venue, None)
    }

    /// 註冊執行客戶端並指定對應的交易所與可選帳戶
    pub fn register_execution_client_with_key<E: ExecutionClient + 'static>(
        self,
        client: E,
        venue: VenueId,
        account: Option<hft_core::AccountId>,
    ) -> Self {
        self.register_execution_client_with_key_and_kind(client, venue, account, false)
    }

    #[cfg(feature = "adapter-binance-execution")]
    pub(crate) fn register_binance_usdm_execution_client_with_key<E: ExecutionClient + 'static>(
        self,
        client: E,
        account: Option<hft_core::AccountId>,
    ) -> Self {
        self.register_execution_client_with_key_and_kind(
            client,
            VenueId::BINANCE_FUTURES,
            account,
            true,
        )
    }

    fn register_execution_client_with_key_and_kind<E: ExecutionClient + 'static>(
        mut self,
        client: E,
        venue: VenueId,
        account: Option<hft_core::AccountId>,
        is_binance_usdm: bool,
    ) -> Self {
        let client_idx = self.execution_clients.len();
        info!(
            "註冊執行客戶端 {} 到交易所 {:?} (索引: {})",
            std::any::type_name::<E>(),
            venue,
            client_idx
        );
        self.execution_clients.push(Box::new(client));
        self.execution_client_venues.push(venue);
        self.execution_client_accounts.push(account);
        self.execution_client_is_binance_usdm.push(is_binance_usdm);
        self
    }

    /// 註冊策略
    pub fn register_strategy<S: Strategy + 'static>(mut self, strategy: S) -> Self {
        info!("註冊策略: {}", std::any::type_name::<S>());
        self.strategies.push(Box::new(strategy));
        self
    }

    /// 註冊風控管理器
    pub fn register_risk_manager<R: RiskManager + 'static>(mut self, risk_manager: R) -> Self {
        info!("註冊風控管理器: {}", std::any::type_name::<R>());
        self.risk_managers.push(Box::new(risk_manager));
        self
    }

    /// 自動註冊適配器基於配置
    pub fn auto_register_adapters(mut self) -> Self {
        info!("自動註冊適配器...");

        self = self.register_market_streams_from_config();
        if self.market_data_planning_error.is_some() {
            return self;
        }
        if let Err(error) = validate_market_data_plans(&self.market_stream_plans) {
            self.market_data_planning_error = Some(error.to_string());
            return self;
        }
        // Quotes-only 模式：YAML `quotes_only: true` 或環境變量 HFT_QUOTES_ONLY=1
        let quotes_only = quotes_only_enabled(&self.config);
        if quotes_only {
            info!("已啟用 quotes-only（僅行情，不註冊執行客戶端）");
        } else {
            self = self.register_execution_clients_from_config();
        }

        let strategies = self.config.strategies.clone();
        for strategy_config in strategies {
            self = self.register_strategy_from_config(&strategy_config);
        }

        self
    }

    /// Register configured runtime components while treating every strategy build
    /// failure and duplicate instance ID as a startup error.
    pub fn auto_register_adapters_strict(mut self) -> HftResult<Self> {
        info!("strictly auto-registering adapters and strategies");
        self.config
            .engine
            .validate_intent_execution_limits()
            .map_err(HftError::Config)?;
        validate_shared_portfolio_market_scope(&self.config)?;
        for venue in &self.config.venues {
            if venue.venue_type == VenueType::Binance {
                validate_binance_market_config(venue).map_err(HftError::Config)?;
            }
        }
        if self.config.engine.auto_cancel_exchange_only {
            return Err(HftError::Config(
                "engine.auto_cancel_exchange_only is deprecated and unsupported; use the runtime OMS-aware cancellation control plane"
                    .to_string(),
            ));
        }
        self = self.register_market_streams_from_config();
        if let Some(error) = &self.market_data_planning_error {
            return Err(HftError::Config(error.clone()));
        }
        validate_market_data_plans(&self.market_stream_plans)?;
        let quotes_only = quotes_only_enabled(&self.config);
        if quotes_only {
            info!("quotes-only enabled; execution clients remain disabled");
        } else {
            self = self.register_execution_clients_from_config();
            if self.execution_clients.len() != self.config.venues.len() {
                return Err(HftError::Config(format!(
                    "configured {} venues but registered {} execution clients",
                    self.config.venues.len(),
                    self.execution_clients.len()
                )));
            }
        }
        self.try_register_strategies_from_config()
    }

    /// Register only governed strategy configurations, without opening market or venue adapters.
    pub fn register_strategies_from_config_strict(self) -> HftResult<Self> {
        self.try_register_strategies_from_config()
    }

    /// 建構並啟動系統
    pub fn build(self) -> SystemRuntime {
        info!("建構系統運行時...");

        // 從系統配置創建引擎配置
        let engine_config = EngineConfig {
            ingestion: engine::dataflow::IngestionConfig {
                queue_capacity: self.config.engine.queue_capacity,
                stale_threshold_us: self.config.engine.stale_us,
                flip_policy: self.config.engine.flip_policy.clone(),
                backpressure_policy: engine::dataflow::BackpressurePolicy::DropNew, // 默认丢弃新事件，保持稳定性
            },
            intent_max_latency_us: self.config.engine.intent_max_latency_us,
            max_events_per_cycle: 100,
            aggregation_symbols: vec![],
            top_n: self.config.engine.top_n,
            latency_monitor: engine::latency_monitor::LatencyMonitorConfig::default(),
        };

        // 創建引擎（共享統一 selectivity 原子計數器）
        let mut engine =
            Engine::new_with_selectivity(engine_config, Arc::clone(&self.selectivity_telemetry));
        engine.set_execution_rate_budget(self.execution_rate_budget, self.execution_account_egress);
        if self.config.engine.auto_cancel_exchange_only {
            error!("unsupported auto_cancel_exchange_only requested; engine remains paused");
            engine.pause_trading();
        }
        if let Err(error) = engine.set_intent_execution_limits(
            self.config.engine.intent_max_slippage_bps,
            self.config.engine.intent_max_order_notional,
            self.config.engine.intent_max_order_quantity,
        ) {
            error!(%error, "invalid intent execution limits; engine remains paused");
            engine.pause_trading();
        }
        for strategy in &self.config.strategies {
            match &strategy.params {
                StrategyParams::Formula {
                    execution_contract: Some(contract),
                    ..
                }
                | StrategyParams::FrozenModel {
                    execution_contract: contract,
                    ..
                } => {
                    engine.add_venue_spec(contract.venue, contract.venue_spec.clone());
                }
                StrategyParams::GbdtWick {
                    target_venue: VenueId::BINANCE_FUTURES,
                    ..
                } => {
                    engine.add_venue_spec(
                        VenueId::BINANCE_FUTURES,
                        ports::VenueSpec {
                            name: "BINANCE_FUTURES".to_string(),
                            tick_size: Price(rust_decimal::Decimal::ZERO),
                            lot_size: Quantity(rust_decimal::Decimal::ZERO),
                            min_qty: Quantity(rust_decimal::Decimal::ZERO),
                            max_quantity: None,
                            min_notional: rust_decimal::Decimal::ZERO,
                            maker_fee_bps: Some(rust_decimal::Decimal::new(20, 1)),
                            taker_fee_bps: Some(rust_decimal::Decimal::new(50, 1)),
                            rate_limit: Some(1200),
                        },
                    );
                }
                _ => {}
            }
        }

        // 🔥 P0: 依賴注入 - 創建並注入 OMS 與 Portfolio
        {
            use oms_core::OmsCore;
            use portfolio_core::Portfolio;

            // 創建 OMS 核心實例
            let oms = OmsCore::new();
            // 創建 Portfolio 核心實例（若風險配置指定正數 starting_balance，初始化對齊現金餘額，避免首單觸發 100% 回撤熔斷）
            let starting_balance = self
                .config
                .risk
                .starting_balance
                .filter(|bal| *bal > rust_decimal::Decimal::ZERO)
                .or_else(|| {
                    self.config
                        .risk
                        .enhanced
                        .as_ref()
                        .and_then(|e| e.starting_balance)
                        .filter(|bal| *bal > rust_decimal::Decimal::ZERO)
                });
            let portfolio = match starting_balance {
                Some(bal) => Portfolio::with_cash_balance(bal),
                None => Portfolio::new(),
            };

            // 包裝為 trait objects 並注入到引擎
            engine.set_order_manager(Box::new(oms));
            engine.set_portfolio_manager(Box::new(portfolio));

            info!("✅ OMS 與 Portfolio 已通過依賴注入設置到引擎");
        }

        // 提取策略到場所的映射（從 router 配置中）
        if let Some(ref router_config) = self.config.router {
            if let ports::RouterConfig::StrategyMap {
                strategy_venues, ..
            } = router_config
            {
                let mut strategy_venue_mapping = HashMap::new();
                for (strategy_name, venue_str) in strategy_venues {
                    if let Some(venue_id) = hft_core::VenueId::from_str(&venue_str.to_uppercase()) {
                        strategy_venue_mapping.insert(strategy_name.clone(), venue_id);
                    }
                }
                engine.set_strategy_venue_mapping(strategy_venue_mapping);
                info!("設置策略場所映射: {:?}", router_config);
            }
        }

        // 註冊組件到引擎
        for consumer in self.event_consumers {
            engine.register_event_consumer(consumer);
        }

        for binding in self.simulated_market_bindings {
            assert!(
                binding.set(engine.market_reader()).is_ok(),
                "paper market reader is bound once"
            );
        }
        for binding in self.simulated_trade_bindings {
            assert!(
                binding
                    .set(std::sync::Mutex::new(Some(
                        engine.market_trade_sender().subscribe()
                    )))
                    .is_ok(),
                "paper trade receiver is bound once"
            );
        }
        for client in self.execution_clients {
            engine.register_execution_client_boxed(client);
        }

        for strategy in self.strategies {
            engine.register_strategy_boxed(strategy);
        }

        // Create configurable risk manager using factory
        let risk_manager =
            crate::RiskManagerFactory::create_strategy_aware_risk_manager(&self.config.risk);
        let risk_manager: Box<dyn ports::RiskManager> = if self.config.portfolios.is_empty() {
            risk_manager
        } else {
            Box::new(
                crate::RiskManagerFactory::create_portfolio_budget_risk_manager(
                    risk_manager,
                    &self.config.portfolios,
                    &self.config.strategies,
                ),
            )
        };
        engine.register_risk_manager_boxed(risk_manager);
        info!(
            "已注册风控管理器 (类型: {}, 策略覆盖数: {})",
            self.config.risk.risk_type,
            self.config.risk.strategy_overrides.len()
        );

        // Phase 1 多帳戶：設置策略到帳戶映射
        if !self.config.strategy_accounts.is_empty() {
            let mut map: HashMap<String, hft_core::AccountId> = HashMap::new();
            for (k, v) in &self.config.strategy_accounts {
                map.insert(k.clone(), hft_core::AccountId(v.clone()));
            }
            engine.set_strategy_account_mapping(map);
            info!(
                "設置策略到帳戶映射: {} 項",
                self.config.strategy_accounts.len()
            );
        }

        let portfolio_manager = if self.config.portfolios.is_empty() {
            None
        } else {
            let manager =
                PortfolioManager::new(self.config.portfolios.clone(), &self.config.strategies);
            info!(
                portfolio_count = manager.portfolio_specs().len(),
                "已載入投資組合配置"
            );
            Some(manager)
        };

        let telemetry = engine.telemetry();
        let latency_monitor = engine.latency_monitor_arc();
        let account_reader = engine.account_reader();
        let runtime_truth_reader = engine.runtime_truth_reader();

        SystemRuntime {
            engine: Arc::new(Mutex::new(engine)),
            telemetry,
            latency_monitor,
            account_reader,
            runtime_truth_reader,
            simulated_execution_telemetries: self.simulated_execution_telemetries,
            execution_control_gate: Arc::new(Mutex::new(())),
            config: self.config,
            tasks: Vec::new(),
            execution_worker_tasks: Vec::new(),
            exec_control_tx: None,
            market_plans: self.market_stream_plans,
            market_data_planning_error: self.market_data_planning_error,
            execution_client_venues: self.execution_client_venues,
            execution_client_accounts: self.execution_client_accounts,
            execution_client_is_binance_usdm: self.execution_client_is_binance_usdm,
            execution_account_admissions: self.execution_account_admissions,
            portfolio_manager,
            adapter_bridge: None,
        }
    }
}

fn venue_type_to_venue_id(venue_type: &VenueType) -> VenueId {
    match venue_type {
        VenueType::Binance => VenueId::BINANCE,
        VenueType::BinancePrediction => VenueId::BINANCE_PREDICTION,
        VenueType::Bitget => VenueId::BITGET,
        VenueType::Bybit => VenueId::BYBIT,
        VenueType::Hyperliquid => VenueId::HYPERLIQUID,
        VenueType::Lighter => VenueId::LIGHTER,
        VenueType::Backpack => VenueId::BACKPACK,
        VenueType::Polymarket => VenueId::POLYMARKET,
        VenueType::Mock => VenueId::MOCK,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinanceMarketIdentity {
    Spot,
    Usdm,
}

#[cfg(any(
    feature = "adapter-binance-data",
    feature = "adapter-binance-execution"
))]
fn execution_config_value<'a>(
    execution_config: Option<&'a serde_yaml::Value>,
    key: &str,
) -> Option<&'a str> {
    execution_config?
        .as_mapping()?
        .get(serde_yaml::Value::String(key.to_string()))?
        .as_str()
}

fn parse_binance_market_selector(
    value: &str,
    field: &str,
) -> Result<BinanceMarketIdentity, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "spot" | "binance" | "binance_spot" | "binance-spot" => Ok(BinanceMarketIdentity::Spot),
        "usdm" | "usd-m" | "usd_m" | "binance_usdm" | "binance-usdm" => {
            Ok(BinanceMarketIdentity::Usdm)
        }
        _ => Err(format!(
            "unsupported Binance {field} '{value}'; expected spot or usdm"
        )),
    }
}

fn binance_execution_market(
    execution_config: Option<&serde_yaml::Value>,
) -> Result<BinanceMarketIdentity, String> {
    let Some(config) = execution_config else {
        return Ok(BinanceMarketIdentity::Spot);
    };
    let Some(mapping) = config.as_mapping() else {
        return Err("Binance execution_config must be a mapping".to_string());
    };

    let mut selected = None;
    for field in ["market", "market_type"] {
        let Some(value) = mapping.get(serde_yaml::Value::String(field.to_string())) else {
            continue;
        };
        let value = value
            .as_str()
            .ok_or_else(|| format!("Binance execution_config.{field} must be a string"))?;
        let market = parse_binance_market_selector(value, field)?;
        if let Some(previous) = selected {
            if previous != market {
                return Err(
                    "Binance execution_config.market and market_type select different markets"
                        .to_string(),
                );
            }
        } else {
            selected = Some(market);
        }
    }
    Ok(selected.unwrap_or(BinanceMarketIdentity::Spot))
}

fn binance_data_market(venue: &VenueConfig) -> Result<BinanceMarketIdentity, String> {
    if venue.venue_type != VenueType::Binance {
        return Ok(BinanceMarketIdentity::Spot);
    }

    let execution_market = binance_execution_market(venue.execution_config.as_ref())?;
    let explicit_execution_market = venue
        .execution_config
        .as_ref()
        .and_then(serde_yaml::Value::as_mapping)
        .is_some_and(|mapping| {
            mapping.contains_key(serde_yaml::Value::String("market".to_string()))
                || mapping.contains_key(serde_yaml::Value::String("market_type".to_string()))
        });
    let Some(inst_type) = venue.inst_type.as_deref() else {
        return Ok(execution_market);
    };
    let data_market = parse_binance_market_selector(inst_type, "inst_type")?;
    if explicit_execution_market && execution_market != data_market {
        return Err(
            "Binance execution_config market and venue inst_type select different markets"
                .to_string(),
        );
    }
    Ok(data_market)
}

fn validate_binance_market_config(venue: &VenueConfig) -> Result<(), String> {
    if venue.venue_type != VenueType::Binance {
        return Ok(());
    }
    let market = binance_data_market(venue)?;
    let expected_venue = match market {
        BinanceMarketIdentity::Spot => VenueId::BINANCE,
        BinanceMarketIdentity::Usdm => VenueId::BINANCE_FUTURES,
    };
    for instrument_id in &venue.symbol_catalog {
        let Some((_, catalog_venue)) = instrument_id.split() else {
            continue;
        };
        if catalog_venue == VenueId::BINANCE_FUTURES && expected_venue != VenueId::BINANCE_FUTURES {
            return Err(format!(
                "Binance catalog instrument {:?} requires USD-M market identity",
                instrument_id
            ));
        }
        if expected_venue == VenueId::BINANCE_FUTURES
            && !matches!(
                catalog_venue,
                VenueId::BINANCE | VenueId::BINANCE_SPOT | VenueId::BINANCE_FUTURES
            )
        {
            return Err(format!(
                "Binance USD-M market cannot subscribe to catalog instrument {:?}",
                instrument_id
            ));
        }
    }
    Ok(())
}

fn validate_shared_portfolio_market_scope(config: &SystemConfig) -> HftResult<()> {
    let mut has_binance_usdm = false;
    let mut has_other_market = false;
    for venue in &config.venues {
        let venue_id = venue_config_to_market_venue_id(venue).map_err(HftError::Config)?;
        if venue_id == VenueId::BINANCE_FUTURES {
            has_binance_usdm = true;
        } else {
            has_other_market = true;
        }
    }
    if has_binance_usdm && has_other_market {
        return Err(HftError::Config(
            "shared portfolio ledger cannot combine Binance USD-M with another market; split the runtime market scope"
                .to_string(),
        ));
    }
    Ok(())
}

fn bybit_is_linear(venue: &VenueConfig) -> Result<bool, String> {
    if venue.venue_type != VenueType::Bybit {
        return Ok(false);
    }
    match venue
        .inst_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("spot") => Ok(false),
        Some("linear" | "usdt" | "perp" | "usdt-perp" | "linear_perp") => Ok(true),
        Some(other) => Err(format!(
            "unsupported Bybit inst_type '{other}'; expected spot or linear"
        )),
    }
}

fn venue_config_to_execution_venue_id(venue: &VenueConfig) -> Result<VenueId, String> {
    if venue.venue_type == VenueType::Binance
        && binance_execution_market(venue.execution_config.as_ref())? == BinanceMarketIdentity::Usdm
    {
        Ok(VenueId::BINANCE_FUTURES)
    } else if venue.venue_type == VenueType::Bybit && bybit_is_linear(venue)? {
        Ok(VenueId::BYBIT_LINEAR)
    } else {
        Ok(venue_type_to_venue_id(&venue.venue_type))
    }
}

fn venue_config_to_market_venue_id(venue: &VenueConfig) -> Result<VenueId, String> {
    if venue.venue_type == VenueType::Binance
        && binance_data_market(venue)? == BinanceMarketIdentity::Usdm
    {
        Ok(VenueId::BINANCE_FUTURES)
    } else if venue.venue_type == VenueType::Bybit && bybit_is_linear(venue)? {
        Ok(VenueId::BYBIT_LINEAR)
    } else {
        Ok(venue_type_to_venue_id(&venue.venue_type))
    }
}

fn bind_execution_account_environments(
    config: &SystemConfig,
    execution_client_accounts: &[Option<hft_core::AccountId>],
    execution_client_venues: &[VenueId],
    account_to_client: &HashMap<hft_core::AccountId, usize>,
) -> HashMap<hft_core::AccountId, AccountExecutionEnvironment> {
    execution_client_accounts
        .iter()
        .enumerate()
        .filter_map(|(client_idx, account)| {
            let account = account.as_ref()?;
            if account_to_client.get(account) != Some(&client_idx) {
                return None;
            }
            let client_venue = *execution_client_venues.get(client_idx)?;
            let mut matching_venues = config.venues.iter().filter(|venue| {
                venue.account_id.as_deref() == Some(account.0.as_str())
                    && venue_config_to_execution_venue_id(venue).ok() == Some(client_venue)
            });
            let venue = matching_venues.next()?;
            if matching_venues.next().is_some() {
                warn!(account_id = %account.0, "duplicate account environment binding rejected");
                return None;
            }
            let environment = match venue.execution_mode.as_deref() {
                Some(mode) if mode.eq_ignore_ascii_case("testnet") => {
                    AccountExecutionEnvironment::Testnet
                }
                Some(mode) if mode.eq_ignore_ascii_case("live") => {
                    AccountExecutionEnvironment::Live
                }
                _ => return None,
            };
            Some((account.clone(), environment))
        })
        .collect()
}

/// 系統運行時
pub struct SystemRuntime {
    pub engine: Arc<Mutex<Engine>>,
    telemetry: Arc<engine::EngineTelemetry>,
    latency_monitor: Arc<engine::latency_monitor::LatencyMonitor>,
    account_reader: Arc<dyn snapshot::SnapshotReader<AccountView>>,
    runtime_truth_reader: Arc<dyn snapshot::SnapshotReader<engine::RuntimeTruthStatus>>,
    simulated_execution_telemetries: Vec<Arc<SimulatedExecutionTelemetry>>,
    execution_control_gate: Arc<Mutex<()>>,
    pub config: SystemConfig,
    // 後台任務控制
    tasks: Vec<tokio::task::JoinHandle<()>>,
    // 执行 worker 任务
    execution_worker_tasks: Vec<tokio::task::JoinHandle<Result<(), HftError>>>,
    // 執行控制通道（撤單等）
    exec_control_tx:
        Option<tokio::sync::mpsc::UnboundedSender<engine::execution_worker::ControlCommand>>,
    // 登記的市場流規劃
    market_plans: Vec<(VenueType, String, Vec<InstrumentSpec>)>,
    market_data_planning_error: Option<String>,
    // 🔥 Phase 1: 執行客戶端到交易所的映射
    execution_client_venues: Vec<VenueId>,
    // 🔥 Phase 1.x: 執行客戶端到帳戶的映射（可選）
    execution_client_accounts: Vec<Option<hft_core::AccountId>>,
    // Registration-time proof for the dedicated Binance USD-M execution adapter.
    execution_client_is_binance_usdm: Vec<bool>,
    // Runtime-owned external account proofs; only this map reaches the worker admission gate.
    execution_account_admissions: HashMap<hft_core::AccountId, AccountExecutionAdmission>,
    portfolio_manager: Option<PortfolioManager>,
    // 🔥 修復資源洩漏：保存 AdapterBridge 以便優雅關閉
    adapter_bridge: Option<engine::AdapterBridge>,
}

fn quotes_only_enabled(config: &SystemConfig) -> bool {
    let quotes_only_env = std::env::var("HFT_QUOTES_ONLY")
        .map(|value| matches!(value.as_str(), "1" | "true" | "TRUE"))
        .unwrap_or(false);
    config.quotes_only || quotes_only_env
}

fn requires_authoritative_balance_reconciliation(config: &SystemConfig) -> bool {
    !quotes_only_enabled(config)
        && config.venues.iter().any(|venue| {
            !venue.simulate_execution
                && venue
                    .execution_mode
                    .as_deref()
                    .is_some_and(|mode| mode.eq_ignore_ascii_case("live"))
        })
}

fn validate_market_data_plans(plans: &[(VenueType, String, Vec<InstrumentSpec>)]) -> HftResult<()> {
    for (venue_type, venue_name, instruments) in plans {
        if instruments.is_empty() {
            continue;
        }
        let (feature, enabled) = match venue_type {
            VenueType::Bitget => ("adapter-bitget-data", cfg!(feature = "adapter-bitget-data")),
            VenueType::Binance => (
                "adapter-binance-data",
                cfg!(feature = "adapter-binance-data"),
            ),
            VenueType::BinancePrediction => (
                "adapter-binance-prediction-data",
                cfg!(feature = "adapter-binance-prediction-data"),
            ),
            VenueType::Bybit => ("adapter-bybit-data", cfg!(feature = "adapter-bybit-data")),
            VenueType::Polymarket => (
                "adapter-polymarket-data",
                cfg!(feature = "adapter-polymarket-data"),
            ),
            VenueType::Mock => ("adapter-mock-data", cfg!(feature = "adapter-mock-data")),
            VenueType::Hyperliquid | VenueType::Lighter | VenueType::Backpack => {
                return Err(HftError::Config(format!(
                    "market data for venue '{venue_name}' ({venue_type:?}) is not implemented"
                )));
            }
        };
        if !enabled {
            return Err(HftError::Config(format!(
                "market data for venue '{venue_name}' ({venue_type:?}) requires feature '{feature}'"
            )));
        }
    }
    Ok(())
}

impl SystemRuntime {
    /// Lock-free engine telemetry counters and readiness surface.
    pub fn telemetry(&self) -> Arc<engine::EngineTelemetry> {
        Arc::clone(&self.telemetry)
    }

    /// Lock-free latency monitor for cold quantile reads.
    pub fn latency_monitor(&self) -> Arc<engine::latency_monitor::LatencyMonitor> {
        Arc::clone(&self.latency_monitor)
    }

    /// Lock-free runtime reconciliation truth reader.
    pub fn runtime_truth_reader(
        &self,
    ) -> Arc<dyn snapshot::SnapshotReader<engine::RuntimeTruthStatus>> {
        Arc::clone(&self.runtime_truth_reader)
    }

    /// Attached simulated execution selectivity telemetry handles.
    pub fn selectivity_telemetry(&self) -> &[Arc<SimulatedExecutionTelemetry>] {
        &self.simulated_execution_telemetries
    }

    /// 啟動系統
    pub async fn start(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        info!("啟動系統運行時...");
        validate_shared_portfolio_market_scope(&self.config)
            .map_err(|error| -> Box<dyn std::error::Error> { Box::new(error) })?;
        if let Some(error) = &self.market_data_planning_error {
            return Err(HftError::Config(error.clone()).into());
        }
        validate_market_data_plans(&self.market_plans)?;
        let require_authoritative_balances =
            requires_authoritative_balance_reconciliation(&self.config);
        let operator_control_only = self.config.strategies.is_empty();

        // 1) 橋接市場流（依登記規劃）
        let bridge_cfg = engine::AdapterBridgeConfig {
            ingestion: engine::dataflow::IngestionConfig {
                queue_capacity: self.config.engine.queue_capacity,
                stale_threshold_us: self.config.engine.stale_us,
                flip_policy: self.config.engine.flip_policy.clone(),
                backpressure_policy: engine::dataflow::BackpressurePolicy::DropNew,
            },
            max_concurrent_adapters: 8,
        };

        let mut bridge = engine::AdapterBridge::new(bridge_cfg);
        // 在橋接前取得引擎的 Notify，讓攝取成功入隊即可喚醒引擎
        let engine_notify = {
            let eng = self.engine.lock().await;
            eng.get_wakeup_notify()
        };
        bridge.set_engine_notify(engine_notify);
        bridge.set_telemetry(Arc::clone(&self.telemetry));
        // 橋接每個登記的市場數據流
        #[allow(unused_variables)]
        for (venue_type, venue_name, instruments) in self.market_plans.clone() {
            #[allow(unused_variables)]
            let venue_cfg = self
                .config
                .venues
                .iter()
                .find(|v| v.name == venue_name)
                .cloned();
            #[allow(unused_variables)]
            let symbols: Vec<Symbol> = instruments
                .iter()
                .map(|instrument| instrument.symbol.clone())
                .collect();
            #[allow(unused_variables)]
            let plan_symbols = symbols.clone();
            match venue_type {
                VenueType::Bitget => {
                    #[cfg(feature = "adapter-bitget-data")]
                    {
                        let use_inc = venue_cfg
                            .as_ref()
                            .map(|v| v.capabilities.use_incremental_books)
                            .unwrap_or(false);

                        let inst_type = venue_cfg
                            .as_ref()
                            .and_then(|v| v.inst_type.clone())
                            .unwrap_or_else(|| "SPOT".to_string());

                        let mut stream = if use_inc {
                            adapter_bitget_data::BitgetMarketStream::new_with_incremental(true)
                                .with_inst_type(inst_type)
                        } else {
                            adapter_bitget_data::BitgetMarketStream::new().with_inst_type(inst_type)
                        };
                        if let Some(cfg) = &venue_cfg {
                            if let Some(ws_url) = &cfg.ws_public {
                                stream = stream.with_ws_url(ws_url.clone());
                            }
                        }
                        let consumer = bridge.bridge_stream(stream, symbols).await?;
                        self.engine.lock().await.register_event_consumer(consumer);
                        info!("Bitget 行情已橋接至引擎");
                    }
                }
                VenueType::Binance => {
                    #[cfg(feature = "adapter-binance-data")]
                    {
                        let caps = venue_cfg
                            .as_ref()
                            .map(parse_binance_capabilities)
                            .unwrap_or_else(|| {
                                adapter_binance_data::capabilities::BinanceCapabilities::default()
                            });
                        let mut stream =
                            adapter_binance_data::BinanceMarketStream::with_capabilities(caps);
                        let use_usdm = if let Some(cfg) = &venue_cfg {
                            binance_data_market(cfg)
                                .map(|market| market == BinanceMarketIdentity::Usdm)
                                .map_err(HftError::Config)?
                        } else {
                            instruments.iter().any(|instrument| {
                                instrument.venue == VenueId::BINANCE_FUTURES
                                    && instrument.product_type == ProductType::Perp
                            })
                        };
                        let use_tokenized_source = !use_usdm
                            && !instruments.is_empty()
                            && instruments.iter().all(|instrument| {
                                instrument.venue == VenueId::BINANCE_TOKENIZED_SECURITIES
                                    && instrument.product_type == ProductType::TokenizedSecuritySpot
                            });
                        if let Some(cfg) = &venue_cfg {
                            if let Some(ws_url) = &cfg.ws_public {
                                stream = stream.with_ws_base_url(ws_url.clone());
                            }
                            if let Some(rest_url) = &cfg.rest {
                                stream = stream.with_rest_base_url(rest_url.clone());
                            }
                            if let Some(mapping) = cfg
                                .data_config
                                .as_ref()
                                .and_then(serde_yaml::Value::as_mapping)
                            {
                                if let Some(depth) = mapping
                                    .get(serde_yaml::Value::String("depth_levels".into()))
                                    .and_then(serde_yaml::Value::as_u64)
                                {
                                    stream = stream.with_depth_levels(depth as usize)?;
                                }
                                if let Some(kline) = mapping
                                    .get(serde_yaml::Value::String("subscribe_kline_1m".into()))
                                    .and_then(serde_yaml::Value::as_bool)
                                {
                                    stream = stream.with_kline_1m(kline);
                                }
                                if let Some(warmup) = mapping
                                    .get(serde_yaml::Value::String("warmup_kline_1m_bars".into()))
                                    .and_then(serde_yaml::Value::as_u64)
                                {
                                    stream = stream.with_warmup_kline_1m_bars(warmup as usize);
                                }
                            }
                        }
                        if use_usdm {
                            stream = stream.with_usdm();
                        } else if use_tokenized_source {
                            stream =
                                stream.with_source_venue(VenueId::BINANCE_TOKENIZED_SECURITIES);
                        }
                        let consumer = bridge.bridge_instrument_stream(stream, instruments).await?;
                        self.engine.lock().await.register_event_consumer(consumer);
                    }
                }
                VenueType::BinancePrediction => {
                    #[cfg(feature = "adapter-binance-prediction-data")]
                    {
                        let config = parse_binance_prediction_market_config(
                            &venue_type,
                            venue_cfg.as_ref(),
                        )?;
                        let stream =
                            adapter_binance_prediction_data::BinancePredictionMarketStream::new(
                                config,
                            )?;
                        let consumer = bridge.bridge_instrument_stream(stream, instruments).await?;
                        self.engine.lock().await.register_event_consumer(consumer);
                        info!("Binance Prediction REST order books bridged into the engine");
                    }
                }
                VenueType::Bybit => {
                    #[cfg(feature = "adapter-bybit-data")]
                    {
                        let mut stream = adapter_bybit_data::BybitMarketStream::new();
                        let use_linear = instruments.iter().all(|instrument| {
                            instrument.venue == VenueId::BYBIT_LINEAR
                                && instrument.product_type == ProductType::Perp
                        }) || venue_cfg
                            .as_ref()
                            .is_some_and(|cfg| bybit_is_linear(cfg).unwrap_or(false));
                        if use_linear {
                            stream = stream.with_linear();
                        }
                        if let Some(cfg) = &venue_cfg {
                            if let Some(ws_url) = &cfg.ws_public {
                                stream = stream.with_ws_url(ws_url.clone());
                            }
                            if let Some(rest_url) = &cfg.rest {
                                stream = stream.with_rest_url(rest_url.clone());
                            }
                            if let Some(mapping) = cfg
                                .data_config
                                .as_ref()
                                .and_then(serde_yaml::Value::as_mapping)
                            {
                                if let Some(depth) = mapping
                                    .get(serde_yaml::Value::String("depth_levels".into()))
                                    .and_then(serde_yaml::Value::as_u64)
                                {
                                    stream = stream.with_depth_levels(depth as usize);
                                }
                                if let Some(kline) = mapping
                                    .get(serde_yaml::Value::String("subscribe_kline_1m".into()))
                                    .and_then(serde_yaml::Value::as_bool)
                                {
                                    stream = stream.with_kline_1m(kline);
                                }
                                if let Some(warmup) = mapping
                                    .get(serde_yaml::Value::String("warmup_kline_1m_bars".into()))
                                    .and_then(serde_yaml::Value::as_u64)
                                {
                                    stream = stream.with_warmup_kline_1m_bars(warmup as usize);
                                }
                            }
                        }
                        let consumer = bridge.bridge_stream(stream, symbols).await?;
                        self.engine.lock().await.register_event_consumer(consumer);
                        info!(use_linear, "Bybit 行情已橋接至引擎");
                    }
                }
                VenueType::Polymarket => {
                    #[cfg(feature = "adapter-polymarket-data")]
                    {
                        let mut stream = adapter_polymarket_data::PolymarketMarketStream::new();
                        if let Some(cfg) = &venue_cfg {
                            if let Some(ws_url) = &cfg.ws_public {
                                stream = stream.with_ws_url(ws_url.clone());
                            }
                        }
                        let consumer = bridge.bridge_instrument_stream(stream, instruments).await?;
                        self.engine.lock().await.register_event_consumer(consumer);
                        info!("Polymarket public CLOB market data bridged into the engine");
                    }
                }
                VenueType::Mock => {
                    #[cfg(feature = "adapter-mock-data")]
                    {
                        let stream = adapter_mock_data::MockMarketStream::new();
                        let consumer = bridge.bridge_stream(stream, symbols).await?;
                        self.engine.lock().await.register_event_consumer(consumer);
                    }
                }
                _ => {}
            }
        }
        self.adapter_bridge = Some(bridge);

        // 2) (可選) 設置執行队列並啟動执行 worker
        let quotes_only = quotes_only_enabled(&self.config);

        if quotes_only {
            info!("Quotes-only 模式：跳過執行隊列與 ExecutionWorker 啟動");
        } else {
            let queue_settings = &self.config.engine.execution_queue;
            let queue_config = ExecutionQueueConfig {
                intent_queue_capacity: queue_settings.intent_queue_capacity,
                event_queue_capacity: queue_settings.event_queue_capacity,
                batch_size: queue_settings.batch_size,
            };
            let (engine_queues, mut worker_queues) = create_execution_queues(queue_config);

            // 获取执行客户端从引擎移出，设置队列
            let (execution_clients, engine_notify, market_reader, rate_budget, account_egress) = {
                let mut eng = self.engine.lock().await;
                let notify = eng.get_wakeup_notify();
                eng.set_execution_queues(engine_queues);
                let clients = eng.take_execution_clients();
                let mut price_protection = std::collections::HashMap::new();
                let mut final_cancellation = std::collections::HashMap::new();
                for (index, client) in clients.iter().enumerate() {
                    let venue = self
                        .execution_client_venues
                        .get(index)
                        .copied()
                        .or_else(|| {
                            self.config
                                .venues
                                .get(index)
                                .and_then(|venue| hft_core::VenueId::from_str(&venue.name))
                        });
                    if let Some(venue) = venue {
                        final_cancellation
                            .entry(venue)
                            .and_modify(|final_after_delivery| {
                                *final_after_delivery &= client.is_simulated_execution()
                            })
                            .or_insert_with(|| client.is_simulated_execution());
                        if price_protection
                            .insert(venue, client.price_protection())
                            .is_some_and(|previous| previous != client.price_protection())
                        {
                            return Err(HftError::Config(
                                "ambiguous price-protection protocols for one venue".into(),
                            )
                            .into());
                        }
                    }
                }
                eng.set_execution_price_protection(price_protection);
                eng.set_final_cancellation_venues(
                    final_cancellation
                        .into_iter()
                        .filter_map(|(venue, final_after_delivery)| {
                            final_after_delivery.then_some(venue)
                        })
                        .collect(),
                );
                let (rate_budget, account_egress) = eng.take_execution_rate_budget();
                (
                    clients,
                    notify,
                    eng.market_reader(),
                    rate_budget,
                    account_egress,
                )
            };

            // 为执行队列设置引擎唤醒通知器
            worker_queues.set_engine_notify(engine_notify);
            worker_queues.set_market_reader(market_reader);

            // 🔥 Phase 1.5: 启动执行 worker - 支持路由器配置
            let worker_config = ExecutionWorkerConfig {
                name: "main_execution_worker".to_string(),
                batch_size: queue_settings.worker_batch_size,
                idle_sleep_ms: queue_settings.worker_idle_sleep_ms,
                ack_timeout_ms: self.config.engine.ack_timeout_ms,
                // Runtime owns OMS-aware reconciliation; the worker only supplies snapshots.
                reconcile_interval_ms: 0,
                ..Default::default()
            };

            // Capture client count before move
            let client_count = execution_clients.len();
            let mut account_bindings =
                std::collections::HashMap::<hft_core::AccountId, Vec<usize>>::new();
            for (index, account) in self.execution_client_accounts.iter().enumerate() {
                if let Some(account) = account.clone() {
                    account_bindings.entry(account).or_default().push(index);
                }
            }
            let account_to_client = account_bindings
                .into_iter()
                .filter_map(|(account, clients)| {
                    (clients.len() == 1).then_some((account, clients[0]))
                })
                .collect::<std::collections::HashMap<_, _>>();
            let account_environments = bind_execution_account_environments(
                &self.config,
                &self.execution_client_accounts,
                &self.execution_client_venues,
                &account_to_client,
            );
            let account_admissions = self.execution_account_admissions.clone();
            let mut venue_bindings = std::collections::HashMap::<VenueId, Vec<usize>>::new();
            for (client_idx, venue_id) in self.execution_client_venues.iter().enumerate() {
                venue_bindings
                    .entry(*venue_id)
                    .or_default()
                    .push(client_idx);
            }
            let mut venue_to_client = venue_bindings
                .into_iter()
                .filter_map(|(venue, clients)| (clients.len() == 1).then_some((venue, clients[0])))
                .collect::<std::collections::HashMap<_, _>>();
            if self.execution_client_venues.is_empty() {
                for (index, venue_config) in self.config.venues.iter().enumerate() {
                    if index < execution_clients.len() {
                        if let Ok(venue_id) = venue_config_to_execution_venue_id(venue_config) {
                            venue_to_client.insert(venue_id, index);
                        } else {
                            warn!(
                                venue = %venue_config.name,
                                "invalid Binance execution market identity; fallback route omitted"
                            );
                        }
                    }
                }
            }
            for (venue_id, client_idx) in &venue_to_client {
                if *client_idx >= execution_clients.len() {
                    warn!(
                        "無效的客戶端索引: venue={:?}, client_idx={}, 總客戶端數={}",
                        venue_id,
                        client_idx,
                        execution_clients.len()
                    );
                }
            }

            let binance_usdm_client_indices = self
                .execution_client_is_binance_usdm
                .iter()
                .enumerate()
                .filter_map(|(index, is_usdm)| (*is_usdm).then_some(index))
                .collect::<std::collections::HashSet<_>>();

            let strategy_to_client = if !self.config.strategy_accounts.is_empty() {
                let mut map = std::collections::HashMap::new();
                for (strategy_key, account_str) in &self.config.strategy_accounts {
                    let account = hft_core::AccountId(account_str.clone());
                    if let Some((idx, _)) = self
                        .execution_client_accounts
                        .iter()
                        .enumerate()
                        .find(|(_, a)| a.as_ref() == Some(&account))
                    {
                        map.insert(strategy_key.clone(), idx);
                    }
                }
                if map.is_empty() {
                    None
                } else {
                    Some(map)
                }
            } else {
                None
            };

            let mut worker_builder = engine::execution_worker::ExecutionWorkerBuilder::new(
                worker_config,
                worker_queues,
                execution_clients,
            )
            .with_venue_to_client(venue_to_client.clone())
            .with_strategy_to_client(strategy_to_client)
            .with_account_to_client(account_to_client)
            .with_account_admissions(account_admissions)
            .with_account_environments(account_environments)
            .with_binance_usdm_client_indices(binance_usdm_client_indices)
            .with_rate_budget(rate_budget, account_egress)
            .with_telemetry(Arc::clone(&self.telemetry))
            .with_latency_monitor(Arc::clone(&self.latency_monitor));

            if let Some(router_config) = &self.config.router {
                let router = router_config.clone().build();
                info!(
                    "使用路由器: {:?}, venue映射: {:?}, 執行客戶端總數: {}",
                    router.name(),
                    venue_to_client,
                    client_count
                );
                worker_builder = worker_builder.with_router(router);
            } else {
                info!("未配置路由器，使用預設執行客戶端選擇邏輯");
            }
            let (worker_handle, control_tx) = worker_builder.spawn();
            self.execution_worker_tasks.push(worker_handle);
            self.engine
                .lock()
                .await
                .set_execution_control_sender(control_tx.clone());
            self.exec_control_tx = Some(control_tx);
            info!("已启动执行 worker (客户端数量: {})", client_count);
        }

        if require_authoritative_balances {
            let control = self
                .execution_control_handle()
                .with_response_timeout(std::time::Duration::from_secs(120));
            let startup_reconciliation = async {
                control.pause_trading().await?;
                let mut report = control.reconcile(true).await?;
                // A no-strategy live runtime is an operator recovery surface, not an authority to
                // adopt venue state into Monday's in-memory portfolio. In particular, an account
                // with exchange-only orders must still reach IPC inspection/cancellation while
                // remaining paused; bootstrap intentionally rejects such orders.
                if !operator_control_only
                    && !report.healthy
                    && control
                        .bootstrap_pristine_account(&report.worker_snapshot)
                        .await?
                {
                    info!("bootstrapped pristine portfolio from authoritative venue account");
                    report = control.reconcile(true).await?;
                }
                if !report.healthy {
                    if operator_control_only {
                        warn!(
                            complete = report.complete,
                            exchange_only = report.order_report.exchange_only.len(),
                            local_only = report.order_report.local_only.len(),
                            quantity_mismatch = report.order_report.qty_mismatch.len(),
                            balance_errors = ?report
                                .balance_report
                                .as_ref()
                                .map(|balances| &balances.client_errors),
                            balance_missing_valuations = ?report
                                .balance_report
                                .as_ref()
                                .map(|balances| &balances.missing_valuations),
                            position_errors = ?report
                                .position_report
                                .as_ref()
                                .map(|positions| &positions.client_errors),
                            fill_errors = ?report
                                .fill_report
                                .as_ref()
                                .map(|fills| &fills.client_errors),
                            exchange_only_fills = report
                                .fill_report
                                .as_ref()
                                .map_or(0, |fills| fills.exchange_only_fill_ids.len()),
                            "authoritative account is not reconciled; starting no-strategy operator control with execution intake paused"
                        );
                        return Ok::<(), HftError>(());
                    }
                    return Err(HftError::Execution(format!(
                        "initial live reconciliation failed: complete={}, exchange_only={}, local_only={}, quantity_mismatch={}, balance_complete={}, balance_difference_usd={:?}, position_complete={}, position_exchange_only={}, position_local_only={}, position_quantity_mismatch={}",
                        report.complete,
                        report.order_report.exchange_only.len(),
                        report.order_report.local_only.len(),
                        report.order_report.qty_mismatch.len(),
                        report
                            .balance_report
                            .as_ref()
                            .is_some_and(|balances| balances.complete),
                        report
                            .balance_report
                            .as_ref()
                            .and_then(|balances| balances.difference_usd),
                        report
                            .position_report
                            .as_ref()
                            .is_none_or(|positions| positions.complete),
                        report
                            .position_report
                            .as_ref()
                            .map_or(0, |positions| positions.exchange_only.len()),
                        report
                            .position_report
                            .as_ref()
                            .map_or(0, |positions| positions.local_only.len()),
                        report
                            .position_report
                            .as_ref()
                            .map_or(0, |positions| positions.quantity_mismatch.len()),
                    )));
                }
                if operator_control_only {
                    info!(
                        "authoritative account is reconciled; no-strategy operator control remains paused"
                    );
                    Ok(())
                } else {
                    control.resume_trading().await
                }
            }
            .await;
            if let Err(error) = startup_reconciliation {
                self.abort_execution_workers().await;
                return Err(Box::new(error));
            }
        }

        // 3) 啟動引擎主循環（後台，事件驅動）
        let engine_arc = self.engine.clone();

        // 獲取引擎唤醒通知器
        let notify = {
            let eng = engine_arc.lock().await;
            eng.get_wakeup_notify()
        };

        let affinity_core = self.config.engine.cpu_affinity.engine_core;
        let engine_handle = spawn_engine_loop(engine_arc, notify, affinity_core);
        self.tasks.push(engine_handle);

        if self.config.engine.reconcile_interval_ms > 0 && self.exec_control_tx.is_some() {
            let interval_ms = self.config.engine.reconcile_interval_ms;
            let include_balances = require_authoritative_balances;
            let control = if include_balances {
                self.execution_control_handle()
                    .with_response_timeout(std::time::Duration::from_secs(120))
            } else {
                self.execution_control_handle()
            };
            let reconcile_telemetry = Arc::clone(&self.telemetry);
            self.tasks.push(tokio::spawn(async move {
                let mut interval =
                    tokio::time::interval(std::time::Duration::from_millis(interval_ms));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                interval.tick().await;
                loop {
                    interval.tick().await;
                    if !reconcile_telemetry.is_running() {
                        break;
                    }
                    match control.reconcile_guarded(include_balances).await {
                        Ok(report) if report.healthy => {
                            tracing::debug!("runtime order reconciliation healthy");
                        }
                        Ok(report) => {
                            tracing::error!(
                                complete = report.complete,
                                exchange_only = report.order_report.exchange_only.len(),
                                local_only = report.order_report.local_only.len(),
                                quantity_mismatch = report.order_report.qty_mismatch.len(),
                                balance_complete = report
                                    .balance_report
                                    .as_ref()
                                    .is_none_or(|balances| balances.complete),
                                balance_difference_usd = ?report
                                    .balance_report
                                    .as_ref()
                                    .and_then(|balances| balances.difference_usd),
                                position_complete = report
                                    .position_report
                                    .as_ref()
                                    .is_none_or(|positions| positions.complete),
                                position_exchange_only = report
                                    .position_report
                                    .as_ref()
                                    .map_or(0, |positions| positions.exchange_only.len()),
                                position_local_only = report
                                    .position_report
                                    .as_ref()
                                    .map_or(0, |positions| positions.local_only.len()),
                                position_quantity_mismatch = report
                                    .position_report
                                    .as_ref()
                                    .map_or(0, |positions| positions.quantity_mismatch.len()),
                                "runtime order reconciliation unhealthy; pausing new intents"
                            );
                        }
                        Err(error) => {
                            tracing::error!(%error, "runtime reconciliation failed; execution remains paused");
                        }
                    }
                }
            }));
        }

        // 4) 狀態欄：每秒無鎖讀取帳戶快照與原子遙測摘要（絕不搶佔 Mutex<Engine>）
        {
            let account_reader = Arc::clone(&self.account_reader);
            let telemetry = Arc::clone(&self.telemetry);
            let status_handle = tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
                loop {
                    interval.tick().await;
                    let av = account_reader.load();
                    let snap = telemetry.snapshot();
                    // 當引擎停止時，狀態任務退出，避免 Ctrl-C 卡住
                    if !snap.is_running {
                        break;
                    }
                    let cash = av.cash_balance;
                    let pos = av.positions.len();
                    let unr = av.unrealized_pnl;
                    let rlz = av.realized_pnl;
                    let counters = snap.counters;
                    tracing::info!(
                        cash = %cash,
                        pos = pos,
                        unrealized = %unr,
                        realized = %rlz,
                        cycles = counters.cycle_count,
                        exec_events = counters.execution_events_processed,
                        ord_new = counters.orders_submitted,
                        ord_ack = counters.orders_ack,
                        ord_fill = counters.orders_filled,
                        ord_rej = counters.orders_rejected,
                        ord_can = counters.orders_canceled,
                        strategies = snap.strategies_count,
                        consumers = snap.consumers_count,
                        "STATUS | cash=${:.2} pos={} U={:.2} R={:.2} | cycles={} exec_evts={} | new={} ack={} fill={} rej={} can={} | strats={} cons={}",
                        cash, pos, unr, rlz,
                        counters.cycle_count, counters.execution_events_processed,
                        counters.orders_submitted, counters.orders_ack, counters.orders_filled, counters.orders_rejected, counters.orders_canceled,
                        snap.strategies_count, snap.consumers_count
                    );
                }
            });
            self.tasks.push(status_handle);
        }

        // 啟動 Redis 導出任務（如果配置了 Redis）
        #[cfg(feature = "redis")]
        if let Some(infra) = &self.config.infra {
            if let Some(redis_config) = &infra.redis {
                self.spawn_redis_exporter(redis_config.clone()).await?;
            }
        }

        // 啟動 ClickHouse Writer 任務（如果配置了 ClickHouse）
        #[cfg(feature = "clickhouse")]
        if let Some(infra) = &self.config.infra {
            if let Some(clickhouse_config) = &infra.clickhouse {
                self.spawn_clickhouse_writer(clickhouse_config.clone())
                    .await?;
            }
        }

        info!("系統運行時已啟動（引擎背景運行）");
        Ok(())
    }

    /// 停止系統
    pub async fn stop(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        info!("停止系統運行時...");

        if requires_authoritative_balance_reconciliation(&self.config)
            && self.exec_control_tx.is_some()
        {
            let control = self.execution_control_handle();
            let cancellation = control.emergency_stop(true).await?;
            if !cancellation.is_complete() {
                return Err(HftError::Execution(format!(
                    "live shutdown cancellation incomplete: attempted={}, succeeded={}, failed={}",
                    cancellation.requested,
                    cancellation.submitted.len(),
                    cancellation.failures.len()
                ))
                .into());
            }
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let report = control.reconcile(true).await?;
                if report.healthy {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(HftError::Execution(format!(
                        "live shutdown reconciliation failed: complete={}, exchange_only={}, local_only={}, quantity_mismatch={}",
                        report.complete,
                        report.order_report.exchange_only.len(),
                        report.order_report.local_only.len(),
                        report.order_report.qty_mismatch.len(),
                    ))
                    .into());
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }

        // 🔥 修復資源洩漏：優雅關閉 AdapterBridge（在停止引擎之前）
        if let Some(mut bridge) = self.adapter_bridge.take() {
            bridge.shutdown().await;
        }

        // 停止引擎
        self.engine.lock().await.stop();
        // 等待背景任務退出
        for t in self.tasks.drain(..) {
            let _ = t.await;
        }
        self.abort_execution_workers().await;
        info!("系統運行時已停止");
        Ok(())
    }

    async fn abort_execution_workers(&mut self) {
        self.exec_control_tx.take();
        for worker in self.execution_worker_tasks.drain(..) {
            worker.abort();
            let _ = worker.await;
        }
    }

    pub fn portfolio_manager(&self) -> Option<&PortfolioManager> {
        self.portfolio_manager.as_ref()
    }
    // Legacy 方法已移至 runtime_management 模組
}

#[cfg(feature = "adapter-binance-prediction-data")]
fn parse_binance_prediction_market_config(
    venue: &VenueType,
    venue_cfg: Option<&VenueConfig>,
) -> HftResult<adapter_binance_prediction_data::BinancePredictionMarketDataConfig> {
    if *venue != VenueType::BinancePrediction {
        return Err(HftError::Config(
            "Binance Prediction market config was requested for another venue".to_string(),
        ));
    }
    let venue_cfg = venue_cfg.ok_or_else(|| {
        HftError::Config("Binance Prediction market data requires venue config".to_string())
    })?;
    let mut config: adapter_binance_prediction_data::BinancePredictionMarketDataConfig = venue_cfg
        .data_config
        .clone()
        .ok_or_else(|| {
            HftError::Config(
                "Binance Prediction market data requires data_config.outcomes".to_string(),
            )
        })
        .and_then(|value| {
            serde_yaml::from_value(value).map_err(|error| HftError::Config(error.to_string()))
        })?;
    config.api_key = venue_cfg.api_key.clone().unwrap_or_default();
    config.api_secret = venue_cfg.secret.clone().unwrap_or_default();
    if let Some(rest) = &venue_cfg.rest {
        config.rest_base_url = rest.clone();
    }
    Ok(config)
}

#[cfg(feature = "adapter-binance-data")]
fn parse_binance_capabilities(
    venue_cfg: &VenueConfig,
) -> adapter_binance_data::capabilities::BinanceCapabilities {
    let mut caps = adapter_binance_data::capabilities::BinanceCapabilities::default();

    // 從 data_config 讀取配置（如果提供）
    if let Some(value) = venue_cfg.data_config.clone() {
        if let Ok(mapping) = serde_yaml::from_value::<serde_yaml::Mapping>(value) {
            if let Some(v) = mapping
                .get("snapshot_crc")
                .and_then(|v| serde_yaml::from_value(v.clone()).ok())
            {
                caps.snapshot_crc = v;
            }
            if let Some(v) = mapping
                .get("rest_fallback")
                .and_then(|v| serde_yaml::from_value(v.clone()).ok())
            {
                caps.rest_fallback = v;
            }
            if let Some(v) = mapping
                .get("auto_reconnect")
                .and_then(|v| serde_yaml::from_value(v.clone()).ok())
            {
                caps.auto_reconnect = v;
            }
        }
    }

    caps
}

fn spawn_engine_loop(
    engine_arc: Arc<Mutex<Engine>>,
    notify: Arc<Notify>,
    cpu_core: Option<usize>,
) -> tokio::task::JoinHandle<()> {
    if let Some(core_index) = cpu_core {
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            set_thread_affinity(core_index);
            handle.block_on(engine_event_loop(engine_arc, notify));
        })
    } else {
        tokio::spawn(engine_event_loop(engine_arc, notify))
    }
}

async fn engine_event_loop(engine_arc: Arc<Mutex<Engine>>, notify: Arc<Notify>) {
    let mut backoff_ms = 1u64; // 从 1ms 开始
    let max_backoff_ms = 100u64; // 最大 100ms

    loop {
        // 事件驱动：等待唤醒通知或自适应超时
        let was_notified = tokio::select! {
            _ = notify.notified() => {
                backoff_ms = 1;
                true
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)) => {
                false
            }
        };

        let mut guard = match engine_arc.try_lock() {
            Ok(eng) => eng,
            Err(_) => {
                tokio::task::yield_now().await;
                continue;
            }
        };

        let tick_result = guard.tick();
        let had_activity = tick_result.as_ref().is_ok_and(|result| {
            result.events_total > 0
                || result.execution_events_processed > 0
                || result.orders_generated > 0
                || result.snapshot_published
        });
        let running = guard.is_running();
        drop(guard);

        if let Err(e) = tick_result {
            error!("Engine tick error: {}", e);
        }

        if !was_notified {
            if had_activity {
                backoff_ms = (backoff_ms / 2).max(1);
            } else {
                backoff_ms = (backoff_ms * 2).min(max_backoff_ms);
            }
        }

        if !running {
            break;
        }
    }
}

fn set_thread_affinity(core_index: usize) {
    if let Some(cores) = core_affinity::get_core_ids() {
        if let Some(core) = cores.iter().find(|c| c.id == core_index).cloned() {
            if core_affinity::set_for_current(core) {
                info!("Engine loop pinned to CPU core {}", core_index);
            } else {
                warn!("Failed to set CPU affinity for engine core {}", core_index);
            }
        } else {
            warn!(
                "Requested engine core {} not available (available cores: {})",
                core_index,
                cores.len()
            );
        }
    } else {
        warn!("Unable to retrieve CPU core ids; engine affinity not applied");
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

#[cfg(test)]
#[allow(unused_imports)]
mod tests {
    use async_trait::async_trait;
    use futures::stream;
    use ports::{
        AccountBalance, AccountView, BookLevel, BoxStream, ConnectionHealth, ExecutionEvent,
        MarketEvent, MarketSnapshot, OpenOrder, Strategy,
    };
    use rust_decimal::Decimal;
    use shared_instrument::InstrumentId;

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
            execution_config: Some(
                serde_yaml::from_str("market: usdm\nmarket_type: usdm").unwrap(),
            ),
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

    use super::*;

    struct RateBudgetTestClient {
        attempts: Arc<std::sync::atomic::AtomicUsize>,
        product: ProductType,
    }

    #[async_trait]
    impl ExecutionClient for RateBudgetTestClient {
        async fn place_order(&mut self, _intent: ports::OrderIntent) -> HftResult<OrderId> {
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(HftError::SubmissionNotAttempted(
                "rate-budget test adapter".into(),
            ))
        }

        async fn cancel_order(&mut self, _order_id: &OrderId) -> HftResult<()> {
            Ok(())
        }

        async fn modify_order(
            &mut self,
            _order_id: &OrderId,
            _new_quantity: Option<Quantity>,
            _new_price: Option<Price>,
        ) -> HftResult<OrderId> {
            Err(HftError::SubmissionNotAttempted(
                "rate-budget test adapter".into(),
            ))
        }

        async fn execution_stream(&self) -> HftResult<BoxStream<ExecutionEvent>> {
            Ok(Box::pin(stream::pending()))
        }

        async fn list_open_orders(&self) -> HftResult<Vec<OpenOrder>> {
            Ok(Vec::new())
        }

        fn asset_inventory_capability(&self) -> AssetInventoryCapability {
            if self.product == ProductType::Spot {
                AssetInventoryCapability::Unsupported
            } else {
                AssetInventoryCapability::PositionSnapshotRequired
            }
        }

        async fn connect(&mut self) -> HftResult<()> {
            Ok(())
        }

        async fn disconnect(&mut self) -> HftResult<()> {
            Ok(())
        }

        async fn health(&self) -> ConnectionHealth {
            ConnectionHealth {
                connected: true,
                latency_ms: Some(0.0),
                last_heartbeat: now_micros(),
            }
        }
    }

    struct UnsentRejectionProbe {
        inner: Box<dyn ports::RiskManager>,
        notices: tokio::sync::mpsc::Sender<String>,
    }

    impl ports::RiskManager for UnsentRejectionProbe {
        fn review_envelopes_with_venue_specs(
            &mut self,
            envelopes: Vec<ports::OrderIntentEnvelope>,
            context: ports::RiskReviewContext<'_>,
            specs: &HashMap<VenueId, ports::VenueSpec>,
        ) -> Vec<ports::OrderIntentEnvelope> {
            self.inner
                .review_envelopes_with_venue_specs(envelopes, context, specs)
        }
        fn on_execution_event(&mut self, event: &ExecutionEvent) {
            self.inner.on_execution_event(event);
        }
        fn on_unsent_intent_rejection(&mut self, reason: &str, timestamp: hft_core::Timestamp) {
            self.notices
                .try_send(reason.to_owned())
                .expect("two expected rejections fit the bounded probe");
            self.inner.on_unsent_intent_rejection(reason, timestamp);
        }
        fn emergency_stop(&mut self) -> HftResult<()> {
            self.inner.emergency_stop()
        }
        fn get_risk_metrics(&self) -> HashMap<String, Decimal> {
            self.inner.get_risk_metrics()
        }
        fn should_halt_trading(&self, account: &AccountView) -> bool {
            self.inner.should_halt_trading(account)
        }
        fn risk_metrics(&self) -> ports::RiskMetrics {
            self.inner.risk_metrics()
        }
    }

    async fn check_system_builder_rate_budget(
        product: ProductType,
        routed: bool,
        quotas: Option<(u32, u32)>,
        bind_egress: bool,
    ) {
        use engine::rate_budget::{
            RateBudgetKey, RateBudgetOperation, RateBudgetScope, RateBudgetSpec,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let venue = if product == ProductType::Spot {
            VenueId::BINANCE
        } else {
            VenueId::BINANCE_FUTURES
        };
        let account = AccountId("rate-budget-account".into());
        let egress = "runtime-egress";
        let mut config = SystemConfig::default();
        let mut venue_config = live_venue_config();
        config.risk.global_position_limit = Decimal::from(10);
        config.risk.global_notional_limit = Decimal::from(1_000);
        config.risk.max_orders_per_second = 100;
        venue_config.account_id = Some(account.0.clone());
        venue_config.execution_mode = Some("Testnet".into());
        if product != ProductType::Spot {
            venue_config.inst_type = Some("usdm".into());
            venue_config.execution_config = Some(serde_yaml::from_str("market: usdm").unwrap());
        }
        config.venues.push(venue_config);
        config.engine.ack_timeout_ms = 0;
        config.engine.reconcile_interval_ms = 0;
        config.engine.intent_max_latency_us = 1_000_000;
        // This rate-limit wiring test tolerates scheduler jitter in the quote age.
        config.engine.stale_us = 1_000_000;
        config.engine.intent_max_slippage_bps = Some(25);
        config.engine.intent_max_order_notional = Some(Decimal::from(1000));
        config.engine.intent_max_order_quantity = Some(Decimal::from(10));
        config
            .strategy_accounts
            .insert("rate-budget".into(), account.0.clone());
        if routed {
            config.router = Some(ports::RouterConfig::SameVenue {
                default_venue: "binance".into(),
            });
        }
        let admission = AccountExecutionAdmission {
            account_id: account.clone(),
            venue,
            product_type: product,
            environment: AccountExecutionEnvironment::Testnet,
            credential_reference: "secret-ref:rate-budget-test".into(),
            readback: AccountExternalReadback {
                state: AccountReadbackState::Enabled,
                balances: vec![AccountBalance {
                    asset: "USDT".into(),
                    available: Decimal::from(1000),
                    frozen: Decimal::ZERO,
                    total: Decimal::from(1000),
                    usd_value: Some(Decimal::from(1000)),
                }],
                capability: AccountCapability {
                    can_trade_crypto_spot: true,
                    ..Default::default()
                },
                regional_compliance_attestation_id: "rate-budget-compliance-test".into(),
                receipt_id: "rate-budget-account-test".into(),
                evidence_digest: "sha256:test".into(),
                validated_at: 1,
                valid_until: u64::MAX,
            },
            max_order_notional: Decimal::from(1000),
            max_open_orders: 10,
            kill_switch_active: false,
            ready: true,
        };
        let mut budget = match quotas {
            Some((account_quota, egress_quota)) => RateBudget::new(
                [
                    (RateBudgetScope::Account(account.clone()), account_quota),
                    (RateBudgetScope::Egress(egress.into()), egress_quota),
                ]
                .into_iter()
                .map(|(scope, max_requests)| RateBudgetSpec {
                    key: RateBudgetKey {
                        venue,
                        product,
                        operation: RateBudgetOperation::NewOrder,
                        scope,
                    },
                    max_requests,
                    refill_interval: Duration::from_secs(3600),
                }),
            )
            .unwrap(),
            None => RateBudget::default(),
        };
        if quotas.is_some() {
            budget
                .admit(
                    venue,
                    product,
                    RateBudgetOperation::NewOrder,
                    &account,
                    egress,
                )
                .unwrap();
        }
        let attempts = Arc::new(AtomicUsize::new(0));
        let mut builder = SystemBuilder::new(config)
            .with_execution_account_admissions(HashMap::from([(account.clone(), admission)]))
            .register_execution_client_with_key_and_kind(
                RateBudgetTestClient {
                    attempts: attempts.clone(),
                    product,
                },
                venue,
                Some(account.clone()),
                product != ProductType::Spot,
            );
        if quotas.is_some() || bind_egress {
            builder = builder.with_execution_rate_budget(
                budget,
                if bind_egress {
                    HashMap::from([(account.clone(), egress.into())])
                } else {
                    HashMap::new()
                },
            );
        }
        let mut runtime = builder.build();
        let (notices, mut rejections) = tokio::sync::mpsc::channel(2);
        runtime
            .engine
            .lock()
            .await
            .register_risk_manager_boxed(Box::new(UnsentRejectionProbe {
                inner: crate::RiskManagerFactory::create_strategy_aware_risk_manager(
                    &runtime.config.risk,
                ),
                notices,
            }));
        runtime.start().await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(2), async {
            let (reply, response) = tokio::sync::oneshot::channel();
            runtime
                .exec_control_tx
                .as_ref()
                .unwrap()
                .send(engine::execution_worker::ControlCommand::Reconcile {
                    include_balances: false,
                    include_positions: false,
                    include_recent_fills: false,
                    reply,
                })
                .unwrap();
            response.await.unwrap();
            let mut engine = runtime.engine.lock().await;
            engine.add_venue_spec(
                venue,
                ports::VenueSpec {
                    name: "rate-budget-fixture".into(),
                    ..ports::VenueSpec::default()
                },
            );
            // Pass the CEX price and size gates before testing rate admission.
            let now = now_micros();
            let ingester = engine.create_event_ingester_pair();
            ingester
                .lock()
                .unwrap()
                .ingest(MarketEvent::Snapshot(MarketSnapshot {
                    symbol: Symbol::new("BTCUSDT"),
                    timestamp: now,
                    bids: vec![BookLevel::new_unchecked(99.9, 10.0)],
                    asks: vec![BookLevel::new_unchecked(100.0, 10.0)],
                    sequence: 1,
                    source_venue: Some(venue),
                    timestamps: hft_core::MarketDataTimestamps::local_only(
                        hft_core::LocalReceiveTimestamp::new(now),
                    ),
                    provider_identity: None,
                }))
                .unwrap();
            engine.tick().unwrap();
            for _ in 0..2 {
                let mut intent = ports::OrderIntent::crypto_spot(
                    ports::OrderIntentSpec {
                        symbol: Symbol::new("BTCUSDT"),
                        side: Side::Buy,
                        quantity: Quantity(Decimal::ONE),
                        order_type: OrderType::Limit,
                        price: Some(Price(Decimal::from(100))),
                        time_in_force: TimeInForce::IOC,
                        strategy_id: "rate-budget".into(),
                    },
                    Some(venue),
                );
                intent.product_type = product;
                engine.submit_order_intent(intent).unwrap();
                // This fixture reaches the worker rate budget after the independent risk cooldown.
                tokio::time::sleep(Duration::from_millis(110)).await;
            }
            drop(engine);
            let mut reasons = Vec::new();
            while reasons.len() < 2 {
                reasons.push(rejections.recv().await.unwrap());
            }
            reasons
        })
        .await;
        runtime.stop().await.unwrap();
        let reasons = outcome.expect("spawned worker must return both order rejections");
        if let Some((account_quota, _)) = quotas.filter(|_| bind_egress) {
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                1,
                "first order reaches the non-simulated adapter"
            );
            let dimension = if account_quota == 2 {
                "account"
            } else {
                "egress"
            };
            assert!(
                reasons[0].contains("rate-budget test adapter"),
                "{reasons:?}"
            );
            assert_eq!(reasons[1], format!("local rate budget rejected new order: {dimension} rate budget exhausted for NewOrder"));
        } else {
            assert_eq!(attempts.load(Ordering::SeqCst), 0);
            let expected = if bind_egress {
                "local rate budget rejected new order: unconfigured account rate budget for NewOrder"
            } else {
                "local rate budget rejected new order: missing runtime-bound egress identity for rate budget"
            };
            assert!(
                reasons.iter().all(|reason| reason == expected),
                "{reasons:?}"
            );
        }
    }

    #[tokio::test]
    async fn system_builder_rate_budget_preserves_charged_quota_on_both_spawn_paths() {
        for product in [ProductType::Spot, ProductType::Futures, ProductType::Perp] {
            for routed in [false, true] {
                for quotas in [(2, 3), (3, 2)] {
                    check_system_builder_rate_budget(product, routed, Some(quotas), true).await;
                }
            }
        }
    }

    #[tokio::test]
    async fn system_builder_rate_budget_missing_bindings_fail_closed() {
        for product in [ProductType::Spot, ProductType::Futures, ProductType::Perp] {
            for routed in [false, true] {
                check_system_builder_rate_budget(product, routed, None, false).await;
                check_system_builder_rate_budget(product, routed, None, true).await;
                check_system_builder_rate_budget(product, routed, Some((2, 2)), false).await;
            }
        }
    }

    #[derive(Default)]
    struct AuthoritativeBalanceClient {
        equity_usd: Decimal,
        open_orders: Vec<OpenOrder>,
        recent_fills: Option<Vec<ports::AccountFill>>,
        fill_reads: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl ExecutionClient for AuthoritativeBalanceClient {
        fn supports_position_snapshot(&self) -> bool {
            true
        }

        async fn get_positions(&self) -> HftResult<Vec<ports::Position>> {
            Ok(Vec::new())
        }

        fn supports_recent_fills_snapshot(&self) -> bool {
            true
        }

        async fn list_recent_fills(&self) -> HftResult<Vec<ports::AccountFill>> {
            self.fill_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.recent_fills
                .clone()
                .ok_or_else(|| HftError::Network("recent fill readback unavailable".into()))
        }

        async fn place_order(
            &mut self,
            _intent: ports::OrderIntent,
        ) -> HftResult<hft_core::OrderId> {
            Err(HftError::Execution(
                "test client does not place orders".to_string(),
            ))
        }

        async fn cancel_order(&mut self, _order_id: &hft_core::OrderId) -> HftResult<()> {
            Err(HftError::Execution("test client has no orders".to_string()))
        }

        async fn modify_order(
            &mut self,
            _order_id: &hft_core::OrderId,
            _new_quantity: Option<hft_core::Quantity>,
            _new_price: Option<hft_core::Price>,
        ) -> HftResult<hft_core::OrderId> {
            Err(HftError::Execution("test client has no orders".to_string()))
        }

        async fn execution_stream(&self) -> HftResult<BoxStream<ExecutionEvent>> {
            Ok(Box::pin(stream::pending()))
        }

        async fn list_open_orders(&self) -> HftResult<Vec<OpenOrder>> {
            Ok(self.open_orders.clone())
        }

        async fn get_balance(&self) -> HftResult<Vec<AccountBalance>> {
            Ok(vec![AccountBalance {
                asset: "USDT".to_string(),
                available: self.equity_usd,
                frozen: Decimal::ZERO,
                total: self.equity_usd,
                usd_value: Some(self.equity_usd),
            }])
        }

        async fn connect(&mut self) -> HftResult<()> {
            Ok(())
        }

        async fn disconnect(&mut self) -> HftResult<()> {
            Ok(())
        }

        async fn health(&self) -> ConnectionHealth {
            ConnectionHealth {
                connected: true,
                latency_ms: Some(0.0),
                last_heartbeat: 0,
            }
        }
    }

    fn live_venue_config() -> VenueConfig {
        VenueConfig {
            name: "binance".to_string(),
            account_id: None,
            venue_type: VenueType::Binance,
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
            capabilities: VenueCapabilities::default(),
            inst_type: None,
            simulate_execution: false,
            symbol_catalog: Vec::new(),
            data_config: None,
            execution_config: None,
        }
    }

    fn configured_strategy() -> RuntimeStrategyConfig {
        RuntimeStrategyConfig {
            name: "startup-authority-test".to_string(),
            strategy_type: StrategyType::Formula,
            symbols: vec![Symbol::new("BTCUSDT")],
            params: StrategyParams::Formula {
                ast: hft_factor_dsl::FactorAst::Terminal(hft_factor_dsl::FactorTerminal::Field(
                    "book_imbalance".into(),
                )),
                max_order_notional: Decimal::from(100),
                signal_threshold: 0.1,
                target_position: false,
                evaluation_interval_millis: None,
                execution_contract: None,
            },
            risk_limits: StrategyRiskLimits::default(),
        }
    }

    #[cfg(feature = "strategy-formula")]
    #[test]
    fn frozen_model_factory_uses_the_native_clocked_strategy_actor() {
        let program = serde_json::from_value(serde_json::json!({
            "schema_version": "monday.frozen_factor_model.v1",
            "venue": "bitget", "market": "usdm", "symbol": "BTCUSDT",
            "observation_frequency_millis": 1000, "label_horizon_buckets": 5,
            "factors": [{"ast": hft_factor_dsl::FactorAst::Terminal(
                hft_factor_dsl::FactorTerminal::Field("book_imbalance".into())), "negative": false}],
            "model": {"model_kind": "ridge", "intercept": 0.0, "means": [0.0], "scales": [1.0], "coefficients": [1.0]},
            "decision_policy": {"schema_version": "cex-supervised-decision-policy-v2", "round_trip_cost_multiplier": 0.0,
                "sizing_rule": "prediction_identity", "max_abs_position": 1.0},
            "base_costs": {"one_way_cost_bps": 2.5, "funding_bps": 0.0}, "cross_spread": false,
        })).unwrap();
        let config = RuntimeStrategyConfig {
            name: "frozen-model-test".into(),
            strategy_type: StrategyType::FrozenModel,
            symbols: vec![Symbol::new("BTCUSDT")],
            risk_limits: StrategyRiskLimits::default(),
            params: StrategyParams::FrozenModel {
                program: Box::new(program),
                max_order_notional: Decimal::from(50),
                execution_contract: FormulaExecutionContract {
                    venue: VenueId::BITGET,
                    cross_spread: false,
                    venue_spec: ports::VenueSpec {
                        name: "BITGET".into(),
                        tick_size: Price(Decimal::ONE),
                        lot_size: Quantity(Decimal::new(1, 2)),
                        min_qty: Quantity(Decimal::new(1, 2)),
                        min_notional: Decimal::from(5),
                        max_quantity: None,
                        maker_fee_bps: None,
                        taker_fee_bps: None,
                        rate_limit: None,
                    },
                },
            },
        };
        let mut strategies =
            super::strategy_factory::create_strategy_instances_from_config(&config).unwrap();
        assert_eq!(strategies.len(), 1);
        let account = ports::AccountView::default();
        assert!(strategies[0]
            .on_market_event(
                &MarketEvent::Snapshot(MarketSnapshot {
                    symbol: Symbol::new("BTCUSDT"),
                    timestamp: 1_000_000,
                    bids: vec![BookLevel::new_unchecked(99.0, 3.0)],
                    asks: vec![BookLevel::new_unchecked(101.0, 1.0)],
                    sequence: 1,
                    source_venue: Some(VenueId::BITGET),
                    timestamps: Default::default(),

                    provider_identity: None,
                }),
                &account
            )
            .is_empty());
        assert_eq!(strategies[0].clock_interval_micros(), Some(1_000_000));
        let orders = strategies[0].on_clock(1_000_000, &account);
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].quantity.0, Decimal::new(25, 2));
        assert_eq!(orders[0].product_type, hft_core::ProductType::Perp);
    }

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

    #[tokio::test]
    async fn simulated_execution_reads_the_builders_canonical_book() {
        let mut config = SystemConfig::default();
        // A wiring test tolerates scheduler jitter; production age gates are unchanged.
        config.engine.stale_us = 1_000_000;
        let runtime = SystemBuilder::new(config)
            .register_simulated_execution_client(VenueId::MOCK)
            .build();
        let mut clients = {
            let mut engine = runtime.engine.lock().await;
            let now = hft_core::now_micros();
            // Reproduce scheduling delay before ingestion under the parallel suite.
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            engine
                .create_event_ingester_pair()
                .lock()
                .unwrap()
                .ingest(MarketEvent::Snapshot(MarketSnapshot {
                    symbol: Symbol::new("BTCUSDT"),
                    timestamp: now,
                    bids: vec![BookLevel::new_unchecked(99.0, 10.0)],
                    asks: vec![BookLevel::new_unchecked(101.0, 10.0)],
                    sequence: 1,
                    source_venue: Some(VenueId::MOCK),
                    timestamps: MarketDataTimestamps::local_only(LocalReceiveTimestamp::new(now)),

                    provider_identity: None,
                }))
                .unwrap();
            engine.tick().unwrap();
            engine.take_execution_clients()
        };
        clients[0].connect().await.unwrap();
        let mut stream = clients[0].execution_stream().await.unwrap();
        let order_id = clients[0]
            .place_order(ports::OrderIntent::crypto_spot(
                ports::OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity(Decimal::ONE),
                    order_type: OrderType::Market,
                    price: None,
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "paper-book-test".into(),
                },
                Some(VenueId::MOCK),
            ))
            .await
            .unwrap();
        let fill = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            use futures::StreamExt;
            while let Some(event) = stream.next().await {
                if let ExecutionEvent::Fill {
                    order_id: filled,
                    price,
                    quantity,
                    ..
                } = event.unwrap()
                {
                    assert_eq!(filled, order_id);
                    return (price, quantity);
                }
            }
            panic!("paper event stream ended before a fill");
        })
        .await
        .unwrap();
        assert_eq!(fill, (Price(Decimal::from(101)), Quantity(Decimal::ONE)));
        clients[0].disconnect().await.unwrap();
    }

    #[test]
    fn builder_writes_verified_execution_limits_into_engine() {
        let mut config = SystemConfig::default();
        config.risk.global_position_limit = Decimal::from(10);
        config.risk.global_notional_limit = Decimal::from(1_000);
        config.risk.max_orders_per_second = 100;
        config.engine.queue_capacity = 16;
        config.engine.top_n = 5;
        config.engine.stale_us = 1_000_000;
        config.engine.intent_max_latency_us = 1_000_000;
        config.engine.intent_max_slippage_bps = Some(25);
        config.engine.intent_max_order_notional = Some(Decimal::from(50));
        config.engine.intent_max_order_quantity = Some(Decimal::new(5, 1));
        let runtime = SystemBuilder::new(config).build();
        let (engine_queues, mut worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        let mut engine = runtime.engine.try_lock().expect("engine lock");
        engine.add_venue_spec(VenueId::MOCK, ports::VenueSpec::binance_spot());
        engine.set_execution_queues(engine_queues);

        let mut intent = ports::OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity::from_f64(1.0).unwrap(),
                order_type: OrderType::Limit,
                price: Some(Price::from_f64(100.0).unwrap()),
                time_in_force: TimeInForce::GTC,
                strategy_id: "builder-limits".to_string(),
            },
            Some(VenueId::MOCK),
        );
        assert!(matches!(
            engine.submit_order_intent(intent.clone()),
            Err(HftError::Risk(_))
        ));

        intent.quantity = Quantity::from_f64(0.4).unwrap();
        assert!(
            engine.submit_order_intent(intent.clone()).is_err(),
            "a smaller order still needs a trusted quote"
        );
        let now = hft_core::now_micros();
        let ingester = engine.create_event_ingester_pair();
        ingester
            .lock()
            .unwrap()
            .ingest(MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: now,
                bids: vec![BookLevel::new_unchecked(99.9, 10.0)],
                asks: vec![BookLevel::new_unchecked(100.0, 10.0)],
                sequence: 1,
                source_venue: Some(VenueId::MOCK),
                timestamps: hft_core::MarketDataTimestamps::local_only(
                    hft_core::LocalReceiveTimestamp::new(now),
                ),

                provider_identity: None,
            }))
            .unwrap();
        engine.tick().unwrap();
        engine
            .submit_order_intent(intent)
            .expect("order below configured notional limit");
        let envelopes = worker_queues.receive_envelopes();
        assert_eq!(envelopes.len(), 1);
        assert_eq!(envelopes[0].lifecycle.max_slippage_bps, Some(25));
        assert_eq!(
            envelopes[0].lifecycle.max_order_notional,
            Some(Decimal::from(50))
        );
        assert_eq!(
            envelopes[0].lifecycle.max_order_quantity,
            Some(Decimal::new(5, 1))
        );
    }

    #[tokio::test]
    async fn live_runtime_reconciles_before_starting_engine_loop() {
        let mut config = SystemConfig {
            venues: vec![live_venue_config()],
            strategies: vec![configured_strategy()],
            ..Default::default()
        };
        config.engine.reconcile_interval_ms = 0;
        let mut runtime = SystemBuilder::new(config)
            .register_execution_client_with_venue(
                AuthoritativeBalanceClient {
                    equity_usd: Decimal::from(100),
                    open_orders: Vec::new(),
                    ..Default::default()
                },
                VenueId::MOCK,
            )
            .build();

        let error = runtime
            .start()
            .await
            .expect_err("mismatched live equity must block startup");

        assert!(error
            .to_string()
            .contains("initial live reconciliation failed"));
        assert_eq!(
            runtime.engine.lock().await.trading_mode(),
            engine::TradingMode::Paused
        );
        assert!(runtime.execution_worker_tasks.is_empty());
    }

    #[tokio::test]
    async fn live_shutdown_requires_complete_and_accounted_recent_fills() {
        for case in [0, 1, 2] {
            let mut config = SystemConfig {
                venues: vec![live_venue_config()],
                ..Default::default()
            };
            config.engine.reconcile_interval_ms = 0;
            let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let recent_fills = match case {
                0 => None,
                1 => Some(vec![ports::AccountFill {
                    fill_id: "late-closed-fill".into(),
                    order_id: hft_core::OrderId("closed-venue-order".into()),
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    price: Price(Decimal::from(60)),
                    quantity: Quantity(Decimal::ONE),
                    fee: None,
                    timestamp: now_micros(),
                }]),
                _ => Some(Vec::new()),
            };
            let mut runtime = SystemBuilder::new(config)
                .register_execution_client_with_key(
                    AuthoritativeBalanceClient {
                        equity_usd: Decimal::ZERO,
                        open_orders: Vec::new(),
                        recent_fills,
                        fill_reads: Arc::clone(&reads),
                    },
                    VenueId::MOCK,
                    Some(AccountId("shutdown-test".into())),
                )
                .build();
            runtime.start().await.unwrap();
            let result = runtime.stop().await;
            if case < 2 {
                assert!(result.is_err(), "empty open-orders cannot prove missing or unaccounted recent fills are safe to discard");
                assert!(runtime.engine.lock().await.get_statistics().is_running);
                assert!(!runtime.execution_worker_tasks.is_empty());
                assert!(runtime
                    .execution_worker_tasks
                    .iter()
                    .any(|task| !task.is_finished()));
                runtime.engine.lock().await.stop();
                for task in runtime.tasks.drain(..) {
                    task.abort();
                    let _ = task.await;
                }
                runtime.abort_execution_workers().await;
            } else {
                result.expect("complete consistent readback permits shutdown");
                assert!(!runtime.engine.lock().await.get_statistics().is_running);
                assert!(runtime.execution_worker_tasks.is_empty());
            }
            assert!(
                reads.load(std::sync::atomic::Ordering::SeqCst) > 0,
                "live shutdown must inspect recent closed fills"
            );
        }
    }

    #[tokio::test]
    async fn no_strategy_live_runtime_starts_paused_for_operator_recovery() {
        let mut config = SystemConfig {
            venues: vec![live_venue_config()],
            ..Default::default()
        };
        config.engine.reconcile_interval_ms = 0;
        let mut runtime = SystemBuilder::new(config)
            .register_execution_client_with_venue(
                AuthoritativeBalanceClient {
                    equity_usd: Decimal::ZERO,
                    open_orders: Vec::new(),
                    recent_fills: Some(Vec::new()),
                    ..Default::default()
                },
                VenueId::MOCK,
            )
            .build();

        runtime
            .start()
            .await
            .expect("no-strategy recovery control must start fail-closed");

        assert_eq!(
            runtime.engine.lock().await.trading_mode(),
            engine::TradingMode::Paused
        );
        assert!(!runtime.execution_worker_tasks.is_empty());
        runtime
            .stop()
            .await
            .expect("operator runtime stops cleanly");
    }

    #[tokio::test]
    async fn no_strategy_polymarket_runtime_keeps_exchange_only_orders_in_paused_recovery() {
        let mut config = SystemConfig {
            venues: vec![live_venue_config()],
            ..Default::default()
        };
        config.engine.reconcile_interval_ms = 0;
        let external_order = OpenOrder {
            order_id: hft_core::OrderId("external-venue-order".to_string()),
            client_order_id: None,
            symbol: Symbol::new("123"),
            side: Side::Buy,
            order_type: OrderType::Limit,
            original_quantity: Quantity(Decimal::from(5)),
            remaining_quantity: Quantity(Decimal::from(5)),
            filled_quantity: Quantity(Decimal::ZERO),
            price: Some(Price(Decimal::new(5, 1))),
            status: ports::OrderStatus::Accepted,
            created_at: 1,
            updated_at: 1,
        };
        let mut runtime = SystemBuilder::new(config)
            .register_execution_client_with_venue(
                AuthoritativeBalanceClient {
                    equity_usd: Decimal::from(100),
                    open_orders: vec![external_order],
                    ..Default::default()
                },
                VenueId::POLYMARKET,
            )
            .build();

        runtime
            .start()
            .await
            .expect("exchange-only order must remain available to paused operator recovery");

        assert_eq!(
            runtime.engine.lock().await.trading_mode(),
            engine::TradingMode::Paused
        );
        assert!(!runtime.execution_worker_tasks.is_empty());
        runtime
            .stop()
            .await
            .expect_err("shutdown remains fail-closed until the external order is canceled");
    }

    #[tokio::test]
    async fn quotes_only_config_does_not_start_execution_workers() {
        let config = SystemConfig {
            quotes_only: true,
            ..SystemConfig::default()
        };
        let mut runtime = SystemBuilder::new(config).build();

        runtime.start().await.expect("quotes-only runtime starts");
        assert!(runtime.execution_worker_tasks.is_empty());
        assert!(runtime.exec_control_tx.is_none());
        runtime.stop().await.expect("quotes-only runtime stops");
    }

    #[cfg(not(feature = "adapter-binance-data"))]
    #[test]
    fn missing_market_data_feature_rejects_strict_quotes_registration() {
        let config = SystemConfig {
            quotes_only: true,
            venues: vec![live_venue_config()],
            ..Default::default()
        };
        let Err(error) = SystemBuilder::new(config).auto_register_adapters_strict() else {
            panic!("strict startup accepted a Binance quote plan without its data feature");
        };
        assert!(error.to_string().contains("adapter-binance-data"));
    }

    #[cfg(not(feature = "adapter-binance-data"))]
    #[tokio::test]
    async fn missing_market_data_feature_rejects_manual_plan_before_start() {
        let config = SystemConfig {
            quotes_only: true,
            ..Default::default()
        };
        let mut runtime = SystemBuilder::new(config)
            .register_market_instrument_plan(
                VenueType::Binance,
                "binance-quotes".into(),
                vec![InstrumentSpec::crypto_spot(
                    Symbol::new("BTCUSDT"),
                    VenueId::BINANCE,
                )],
            )
            .build();
        let result = runtime.start().await;
        if result.is_ok() {
            runtime
                .stop()
                .await
                .expect("stop incorrectly started runtime");
        }
        let error = result.expect_err("manual quote plan needs a compiled data adapter");
        assert!(error.to_string().contains("binance-quotes"));
        assert!(error.to_string().contains("adapter-binance-data"));
        assert!(runtime.tasks.is_empty());
        assert!(runtime.adapter_bridge.is_none());
        assert!(runtime.execution_worker_tasks.is_empty());
        assert!(runtime.exec_control_tx.is_none());
    }

    #[test]
    fn unsupported_market_data_rejects_strict_quotes_registration() {
        let mut venue = live_venue_config();
        venue.name = "hyperliquid-quotes".into();
        venue.venue_type = VenueType::Hyperliquid;
        venue.symbol_catalog = vec![InstrumentId::new("BTCUSDT@HYPERLIQUID")];
        let config = SystemConfig {
            quotes_only: true,
            venues: vec![venue],
            ..Default::default()
        };
        let Err(error) = SystemBuilder::new(config).auto_register_adapters_strict() else {
            panic!("strict startup accepted an unimplemented Hyperliquid market stream");
        };
        assert!(error.to_string().contains("hyperliquid-quotes"));
        assert!(error.to_string().contains("not implemented"));
    }

    #[cfg(feature = "adapter-binance-data")]
    #[test]
    fn compiled_market_data_quotes_do_not_require_execution() {
        let config = SystemConfig {
            quotes_only: true,
            venues: vec![live_venue_config()],
            ..Default::default()
        };
        let builder = SystemBuilder::new(config)
            .auto_register_adapters_strict()
            .expect("compiled Binance quote plans are available without execution");
        assert_eq!(builder.market_stream_plans.len(), 1);
        assert!(builder.execution_clients.is_empty());
    }

    #[cfg(all(
        feature = "adapter-binance-execution",
        not(feature = "adapter-binance-data")
    ))]
    #[tokio::test]
    async fn execution_only_account_control_skips_implicit_market_plan() {
        for catalog in [Vec::new(), vec![InstrumentId::new("BTCUSDT@BINANCE")]] {
            let mut venue = live_venue_config();
            venue.execution_mode = Some("Paper".into());
            venue.simulate_execution = true;
            venue.symbol_catalog = catalog;
            let config = SystemConfig {
                venues: vec![venue],
                ..Default::default()
            };
            let builder = SystemBuilder::new(config)
                .auto_register_adapters_strict()
                .expect("account control needs no quote feature or implicit quote plan");
            assert!(builder.market_stream_plans.is_empty());
            assert_eq!(builder.execution_clients.len(), 1);
            let mut runtime = builder.build();
            runtime.start().await.expect("account control starts");
            assert!(runtime.exec_control_tx.is_some());
            runtime.stop().await.expect("account control stops");
        }
    }

    struct MarketPlanTestStrategy;

    impl Strategy for MarketPlanTestStrategy {
        fn on_market_event(&mut self, _: &MarketEvent, _: &AccountView) -> Vec<OrderIntent> {
            Vec::new()
        }

        fn on_execution_event(&mut self, _: &ExecutionEvent, _: &AccountView) -> Vec<OrderIntent> {
            Vec::new()
        }

        fn name(&self) -> &str {
            "manual-market-plan"
        }

        fn id(&self) -> &str {
            "manual-market-plan:BTCUSDT"
        }
    }

    #[test]
    #[serial_test::serial]
    fn market_data_intent_ignores_v2_catalog_endpoints_for_account_control() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = dir.path().join("venues.yaml");
        std::fs::write(
            &catalog,
            "venues:\n  - venue_id: BINANCE\n    name: Binance\n    ws_public_endpoint: wss://stream.binance.com:9443/ws\n",
        )
        .unwrap();
        let previous = std::env::var_os("HFT_VENUE_CATALOG");
        std::env::set_var("HFT_VENUE_CATALOG", &catalog);
        let loaded = super::config_loader::load_config_from_str(
            "schema_version: v2\nengine:\n  queue_capacity: 1024\n  stale_us: 5000\n  top_n: 10\nvenues:\n  - name: binance\n    venue_type: BINANCE\n    execution_mode: Paper\n    simulate_execution: true\n    symbol_catalog: [BTCUSDT@BINANCE]\nstrategies: []\nrisk:\n  risk_type: Default\n  global_position_limit: 0\n  global_notional_limit: 0\n  max_daily_trades: 0\n  max_orders_per_second: 0\n  staleness_threshold_us: 5000\n",
        );
        match previous {
            Some(value) => std::env::set_var("HFT_VENUE_CATALOG", value),
            None => std::env::remove_var("HFT_VENUE_CATALOG"),
        }
        let config = loaded.expect("actual v2 account config loads");
        assert!(config.venues[0].ws_public.is_some());
        let builder = SystemBuilder::new(config).register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_none());
        assert!(builder.market_stream_plans.is_empty());
    }

    #[test]
    fn market_data_intent_includes_manually_registered_strategy_ids() {
        let mut venue = live_venue_config();
        venue.account_id = Some("binance-account".into());
        let config = SystemConfig {
            venues: vec![venue],
            strategy_accounts: HashMap::from([(
                "manual-market-plan:BTCUSDT".into(),
                "binance-account".into(),
            )]),
            ..Default::default()
        };
        let builder = SystemBuilder::new(config)
            .register_strategy(MarketPlanTestStrategy)
            .register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_none());
        assert_eq!(builder.market_stream_plans.len(), 1);
        assert_eq!(builder.market_stream_plans[0].0, VenueType::Binance);
    }

    #[test]
    fn market_data_intent_keeps_unrelated_venue_control_only() {
        let mut binance = live_venue_config();
        binance.account_id = Some("binance-account".into());
        let mut bybit = live_venue_config();
        bybit.name = "bybit-control".into();
        bybit.account_id = Some("bybit-account".into());
        bybit.venue_type = VenueType::Bybit;
        bybit.symbol_catalog.clear();
        let strategy = configured_strategy();
        let config = SystemConfig {
            venues: vec![binance, bybit],
            strategy_accounts: HashMap::from([(
                format!("{}:BTCUSDT", strategy.name),
                "binance-account".into(),
            )]),
            strategies: vec![strategy],
            ..Default::default()
        };
        let builder = SystemBuilder::new(config).register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_none());
        assert_eq!(builder.market_stream_plans.len(), 1);
        assert_eq!(builder.market_stream_plans[0].0, VenueType::Binance);
    }

    #[tokio::test]
    async fn market_data_planning_rejection_survives_runtime_and_ipc_clone() {
        let mut binance = live_venue_config();
        binance.simulate_execution = true;
        let mut bybit = binance.clone();
        bybit.name = "bybit-control".into();
        bybit.venue_type = VenueType::Bybit;
        let config = SystemConfig {
            venues: vec![binance, bybit],
            router: Some(ports::RouterConfig::SameVenue {
                default_venue: "unknown-market-data-venue".into(),
            }),
            ..Default::default()
        };
        let builder = SystemBuilder::new(config)
            .register_strategy(MarketPlanTestStrategy)
            .auto_register_adapters();
        assert!(builder.market_data_planning_error.is_some());
        let mut runtime = builder.build();
        let error = runtime
            .start()
            .await
            .expect_err("invalid data route fails closed");
        assert!(error.to_string().contains("unknown-market-data-venue"));
        assert!(runtime.tasks.is_empty());
        assert!(runtime.execution_worker_tasks.is_empty());
        assert!(runtime.exec_control_tx.is_none());
        assert!(runtime.adapter_bridge.is_none());
    }

    #[test]
    fn market_data_scope_rejects_account_and_actual_instance_route_conflict() {
        let mut binance = live_venue_config();
        binance.account_id = Some("binance-account".into());
        let mut bybit = binance.clone();
        bybit.name = "bybit-control".into();
        bybit.account_id = Some("bybit-account".into());
        bybit.venue_type = VenueType::Bybit;
        let config = SystemConfig {
            venues: vec![binance, bybit],
            strategy_accounts: HashMap::from([(
                "manual-market-plan:BTCUSDT".into(),
                "binance-account".into(),
            )]),
            router: Some(ports::RouterConfig::StrategyMap {
                strategy_venues: HashMap::from([(
                    "manual-market-plan:BTCUSDT".into(),
                    "BYBIT".into(),
                )]),
                default_venue: "BINANCE".into(),
            }),
            ..Default::default()
        };
        let builder = SystemBuilder::new(config)
            .register_strategy(MarketPlanTestStrategy)
            .register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_some());
    }

    #[test]
    fn market_data_scope_rejects_unrelated_manual_plan_for_typed_strategy() {
        let mut first = live_venue_config();
        first.account_id = Some("binance-first".into());
        let mut second = first.clone();
        second.name = "binance-second".into();
        second.account_id = Some("binance-second".into());
        let strategy = RuntimeStrategyConfig {
            name: "typed-binance".into(),
            strategy_type: StrategyType::Formula,
            symbols: vec![Symbol::new("BTCUSDT")],
            params: StrategyParams::Formula {
                ast: hft_factor_dsl::FactorAst::Terminal(hft_factor_dsl::FactorTerminal::Field(
                    "book_imbalance".into(),
                )),
                max_order_notional: Decimal::ONE,
                signal_threshold: 0.0,
                target_position: false,
                evaluation_interval_millis: None,
                execution_contract: Some(FormulaExecutionContract {
                    venue: VenueId::BINANCE,
                    venue_spec: ports::VenueSpec::default(),
                    cross_spread: false,
                }),
            },
            risk_limits: StrategyRiskLimits::default(),
        };
        let config = SystemConfig {
            venues: vec![first, second],
            strategies: vec![strategy],
            ..Default::default()
        };
        let builder = SystemBuilder::new(config)
            .register_market_stream_plan(
                VenueType::Bitget,
                "unrelated-bitget".into(),
                vec![Symbol::new("BTCUSDT")],
            )
            .register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_some());
    }

    #[test]
    fn subscription_followup_keeps_distinct_instance_catalogs() {
        let mut btc = live_venue_config();
        btc.name = "binance-btc".into();
        btc.symbol_catalog = vec![InstrumentId::new("BTCUSDT@BINANCE")];
        let mut eth = btc.clone();
        eth.name = "binance-eth".into();
        eth.symbol_catalog = vec![InstrumentId::new("ETHUSDT@BINANCE")];
        let config = SystemConfig {
            quotes_only: true,
            venues: vec![btc, eth],
            ..Default::default()
        };
        let builder = SystemBuilder::new(config).register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_none());
        assert_eq!(builder.market_stream_plans.len(), 2);
        assert_eq!(
            builder.market_stream_plans[0].2[0].symbol,
            Symbol::new("BTCUSDT")
        );
        assert_eq!(
            builder.market_stream_plans[1].2[0].symbol,
            Symbol::new("ETHUSDT")
        );
    }

    #[test]
    fn subscription_followup_rejects_undeclared_account_name() {
        let mut binance = live_venue_config();
        binance.name = "name-is-not-an-account".into();
        binance.account_id = None;
        let config = SystemConfig {
            venues: vec![binance],
            strategy_accounts: HashMap::from([(
                "manual-market-plan:BTCUSDT".into(),
                "name-is-not-an-account".into(),
            )]),
            ..Default::default()
        };
        let builder = SystemBuilder::new(config)
            .register_strategy(MarketPlanTestStrategy)
            .register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_some());
    }

    #[test]
    fn subscription_followup_plans_every_explicit_round_robin_target() {
        let mut binance = live_venue_config();
        binance.name = "binance".into();
        let mut bitget = binance.clone();
        bitget.name = "bitget".into();
        bitget.venue_type = VenueType::Bitget;
        bitget.symbol_catalog = vec![InstrumentId::new("BTCUSDT@BITGET")];
        let config = SystemConfig {
            venues: vec![binance, bitget],
            router: Some(ports::RouterConfig::RoundRobin {
                venues: vec!["BINANCE".into(), "BITGET".into()],
            }),
            ..Default::default()
        };
        let builder = SystemBuilder::new(config)
            .register_strategy(MarketPlanTestStrategy)
            .register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_none());
        assert_eq!(builder.market_stream_plans.len(), 2);
        assert!(builder
            .market_stream_plans
            .iter()
            .any(|p| p.0 == VenueType::Binance));
        assert!(builder
            .market_stream_plans
            .iter()
            .any(|p| p.0 == VenueType::Bitget));
    }

    #[test]
    fn subscription_followup_clears_error_after_manual_plan_repairs_scope() {
        let mut binance = live_venue_config();
        binance.name = "binance".into();
        let mut bitget = binance.clone();
        bitget.name = "bitget-control".into();
        bitget.venue_type = VenueType::Bitget;
        let config = SystemConfig {
            venues: vec![binance, bitget],
            ..Default::default()
        };
        let builder = SystemBuilder::new(config)
            .register_strategy(MarketPlanTestStrategy)
            .register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_some());
        let builder = builder
            .register_market_stream_plan(
                VenueType::Binance,
                "binance".into(),
                vec![Symbol::new("BTCUSDT")],
            )
            .register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_none());
        assert_eq!(builder.market_stream_plans.len(), 1);
    }

    #[test]
    fn subscription_followup_rejects_requested_prediction_target_without_quote_inputs() {
        let mut binance = live_venue_config();
        binance.name = "binance".into();
        let mut prediction = binance.clone();
        prediction.name = "prediction".into();
        prediction.venue_type = VenueType::BinancePrediction;
        prediction.symbol_catalog.clear();
        prediction.data_config = None;
        let config = SystemConfig {
            venues: vec![binance, prediction],
            router: Some(ports::RouterConfig::RoundRobin {
                venues: vec!["BINANCE".into(), "BINANCE_PREDICTION".into()],
            }),
            ..Default::default()
        };
        let builder = SystemBuilder::new(config)
            .register_strategy(MarketPlanTestStrategy)
            .register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_some());
    }

    #[test]
    fn requested_target_catalog_must_cover_each_strategy_before_sharding() {
        for account_bound in [false, true] {
            let mut binance = live_venue_config();
            binance.name = "binance".into();
            binance.symbol_catalog = vec![InstrumentId::new("BTCUSDT@BINANCE")];
            let mut bitget = binance.clone();
            bitget.name = "bitget".into();
            bitget.venue_type = VenueType::Bitget;
            bitget.account_id = Some("bitget-account".into());
            bitget.symbol_catalog = vec![InstrumentId::new("ETHUSDT@BITGET")];
            let strategy = configured_strategy();
            let mut config = SystemConfig {
                venues: vec![binance, bitget],
                strategies: vec![strategy.clone()],
                router: Some(ports::RouterConfig::RoundRobin {
                    venues: vec!["BINANCE".into(), "BITGET".into()],
                }),
                ..Default::default()
            };
            if account_bound {
                config
                    .strategy_accounts
                    .insert(strategy.name.clone(), "bitget-account".into());
            }
            let builder = SystemBuilder::new(config)
                .register_market_stream_plan(
                    VenueType::Binance,
                    "binance".into(),
                    vec![Symbol::new("BTCUSDT")],
                )
                .with_sharding(crate::ShardConfig::new(
                    0,
                    2,
                    crate::ShardStrategy::SymbolHash,
                ))
                .register_market_streams_from_config();
            assert!(
                builder.market_data_planning_error.is_some(),
                "account_bound={account_bound}"
            );
        }
    }

    #[test]
    fn requested_quote_validation_rejects_foreign_catalog_before_empty_shard() {
        let mut venue = live_venue_config();
        venue.name = "prediction".into();
        venue.venue_type = VenueType::BinancePrediction;
        venue.symbol_catalog = vec![InstrumentId::new("112233@BINANCE")];
        venue.data_config = Some(
            serde_yaml::from_str("outcomes:\n  - token_id: '112233'\n    market_id: 1\n").unwrap(),
        );
        let shard = (0..2)
            .map(|i| crate::ShardConfig::new(i, 2, crate::ShardStrategy::SymbolHash))
            .find(|s| !s.should_handle(&BaseSymbol::from("112233"), &VenueId::BINANCE))
            .unwrap();
        let config = SystemConfig {
            quotes_only: true,
            venues: vec![venue],
            ..Default::default()
        };
        let builder = SystemBuilder::new(config)
            .with_sharding(shard)
            .register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_some());
    }

    #[test]
    fn requested_quote_validation_checks_outcome_coverage_before_empty_shard() {
        for yaml in ["{}", "outcomes:\n  - token_id: 'other'\n    market_id: 1\n"] {
            let mut venue = live_venue_config();
            venue.name = "prediction".into();
            venue.venue_type = VenueType::BinancePrediction;
            venue.symbol_catalog = vec![InstrumentId::new("112233@BINANCE_PREDICTION")];
            venue.data_config = Some(serde_yaml::from_str(yaml).unwrap());
            let shard = (0..2)
                .map(|i| crate::ShardConfig::new(i, 2, crate::ShardStrategy::SymbolHash))
                .find(|s| {
                    !s.should_handle(&BaseSymbol::from("112233"), &VenueId::BINANCE_PREDICTION)
                })
                .unwrap();
            let config = SystemConfig {
                quotes_only: true,
                venues: vec![venue],
                ..Default::default()
            };
            let builder = SystemBuilder::new(config)
                .with_sharding(shard)
                .register_market_streams_from_config();
            assert!(builder.market_data_planning_error.is_some());
        }
    }

    #[test]
    fn simulated_execution_selectivity_telemetry_is_shared_with_engine_telemetry() {
        let runtime = SystemBuilder::new(SystemConfig::default())
            .register_simulated_trade_through_execution_client(
                VenueId::BYBIT_LINEAR,
                TradeThroughPaperConfig::default(),
                Some(AccountId("bybit_linear_paper".to_string())),
            )
            .build();

        assert_eq!(runtime.selectivity_telemetry().len(), 1);
        let sim_telemetry = &runtime.selectivity_telemetry()[0];
        let engine_telemetry = runtime.telemetry();
        assert!(Arc::ptr_eq(sim_telemetry, &engine_telemetry.selectivity));

        sim_telemetry
            .post_only_reject_count
            .fetch_add(4, std::sync::atomic::Ordering::Relaxed);
        sim_telemetry
            .missed_touch_queue_count
            .fetch_add(2, std::sync::atomic::Ordering::Relaxed);

        let snap = engine_telemetry.snapshot();
        assert_eq!(snap.selectivity.post_only_reject_count, 4);
        assert_eq!(snap.selectivity.missed_touch_queue_count, 2);
    }
}
