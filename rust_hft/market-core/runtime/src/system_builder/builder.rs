use super::simulated_execution::{self, TradeThroughPaperConfig};
use super::venue_validation::{
    quotes_only_enabled, validate_binance_market_config, validate_market_data_plans,
    validate_shared_portfolio_market_scope,
};
use super::{StrategyParams, SystemBuilder, SystemRuntime, VenueType};
use crate::portfolio_manager::PortfolioManager;
use engine::{Engine, EngineConfig};
use hft_core::{HftError, HftResult, Price, Quantity, VenueId};
use ports::{ExecutionClient, RiskManager, Strategy};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

impl SystemBuilder {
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

    pub(super) fn register_execution_client_with_key_and_kind<E: ExecutionClient + 'static>(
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
