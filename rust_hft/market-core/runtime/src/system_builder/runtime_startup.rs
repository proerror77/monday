#[cfg(feature = "adapter-bybit-data")]
use super::venue_validation::bybit_is_linear;
#[cfg(feature = "adapter-binance-prediction-data")]
use super::venue_validation::parse_binance_prediction_market_config;
#[cfg(feature = "adapter-binance-data")]
use super::venue_validation::{
    binance_data_market, parse_binance_capabilities, parse_binance_sbe_api_key,
    BinanceMarketIdentity,
};
use super::venue_validation::{
    bind_execution_account_environments, quotes_only_enabled, venue_config_to_execution_venue_id,
};
#[cfg(feature = "adapter-binance-data")]
use super::VenueConfig;
use super::{SystemRuntime, VenueType};
use engine::{create_execution_queues, ExecutionQueueConfig, ExecutionWorkerConfig};
#[cfg(any(feature = "adapter-binance-data", feature = "adapter-bybit-data"))]
use hft_core::ProductType;
use hft_core::{HftError, Symbol, VenueId};
#[cfg(feature = "adapter-binance-data")]
use hft_core::{HftResult, InstrumentSpec};
use std::sync::Arc;
use tracing::{info, warn};

impl SystemRuntime {
    pub(super) async fn start_market_streams(&mut self) -> Result<(), Box<dyn std::error::Error>> {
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
        // 在橋接前取得引擎的 Notify 與無鎖喚醒標誌，讓攝取成功入隊即可喚醒引擎
        let (engine_notify, wakeup_flag) = {
            let eng = self.engine.lock().await;
            (eng.get_wakeup_notify(), eng.get_wakeup_flag())
        };
        bridge.set_engine_notify(engine_notify);
        bridge.set_wakeup_flag(wakeup_flag);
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
                        let stream =
                            configure_binance_market_stream(venue_cfg.as_ref(), &instruments)?;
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
                                if let Some(liquidations) = mapping
                                    .get(serde_yaml::Value::String("subscribe_liquidations".into()))
                                    .and_then(serde_yaml::Value::as_bool)
                                {
                                    stream = stream.with_liquidations(liquidations);
                                }
                                if let Some(tickers) = mapping
                                    .get(serde_yaml::Value::String("subscribe_tickers".into()))
                                    .and_then(serde_yaml::Value::as_bool)
                                {
                                    stream = stream.with_tickers(tickers);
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
        Ok(())
    }

    pub(super) async fn start_execution_worker(
        &mut self,
    ) -> Result<(), Box<dyn std::error::Error>> {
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
            let (
                execution_clients,
                engine_notify,
                wakeup_flag,
                market_reader,
                rate_budget,
                account_egress,
            ) = {
                let mut eng = self.engine.lock().await;
                let notify = eng.get_wakeup_notify();
                let flag = eng.get_wakeup_flag();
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
                    flag,
                    eng.market_reader(),
                    rate_budget,
                    account_egress,
                )
            };

            // 为执行队列设置引擎唤醒通知器与无锁唤醒标志
            worker_queues.set_engine_notify(engine_notify);
            worker_queues.set_wakeup_flag(wakeup_flag);
            worker_queues.set_market_reader(market_reader);

            // 🔥 Phase 1.5: 启动执行 worker - 支持路由器配置
            let execution_spin_wait_us = self
                .config
                .engine
                .cpu_affinity
                .effective_execution_spin_wait_us();
            let execution_core = self.config.engine.cpu_affinity.execution_core;
            let worker_config = ExecutionWorkerConfig {
                name: "main_execution_worker".to_string(),
                batch_size: queue_settings.worker_batch_size,
                idle_sleep_ms: queue_settings.worker_idle_sleep_ms,
                spin_wait_us: execution_spin_wait_us,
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
            let (worker_handle, control_tx) = if let Some(core_index) = execution_core {
                let (worker, control_tx, has_router) = worker_builder.build();
                let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
                self.execution_worker_shutdown_txs.push(shutdown_tx);
                let handle = tokio::runtime::Handle::current();
                let worker_handle = tokio::task::spawn_blocking(move || {
                    super::runtime_lifecycle::set_thread_affinity(core_index, "ExecutionWorker");
                    handle.block_on(async move {
                        if has_router {
                            info!("执行 Worker main_execution_worker 任务启动 (带路由器)");
                        } else {
                            info!("执行 Worker main_execution_worker 任务启动");
                        }
                        tokio::select! {
                            result = worker.run() => result,
                            _ = shutdown_rx => Ok(()),
                        }
                    })
                });
                (worker_handle, control_tx)
            } else {
                worker_builder.spawn()
            };
            self.execution_worker_tasks.push(worker_handle);
            self.engine
                .lock()
                .await
                .set_execution_control_sender(control_tx.clone());
            self.exec_control_tx = Some(control_tx);
            info!("已启动执行 worker (客户端数量: {})", client_count);
        }
        Ok(())
    }

    pub(super) async fn start_infra_exporters(&mut self) -> Result<(), Box<dyn std::error::Error>> {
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

        Ok(())
    }
}

#[cfg(feature = "adapter-binance-data")]
pub(super) fn configure_binance_market_stream(
    venue_cfg: Option<&VenueConfig>,
    instruments: &[InstrumentSpec],
) -> HftResult<adapter_binance_data::BinanceMarketStream> {
    let caps = venue_cfg
        .map(parse_binance_capabilities)
        .unwrap_or_default();
    let mut stream = adapter_binance_data::BinanceMarketStream::with_capabilities(caps);
    let use_usdm = if let Some(cfg) = venue_cfg {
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
    let mut sbe_api_key = None;
    if let Some(cfg) = venue_cfg {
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
            if let Some(liquidations) = mapping
                .get(serde_yaml::Value::String("subscribe_liquidations".into()))
                .and_then(serde_yaml::Value::as_bool)
            {
                stream = stream.with_liquidations(liquidations);
            }
            if let Some(warmup) = mapping
                .get(serde_yaml::Value::String("warmup_kline_1m_bars".into()))
                .and_then(serde_yaml::Value::as_u64)
            {
                stream = stream.with_warmup_kline_1m_bars(warmup as usize);
            }
        }
        sbe_api_key = parse_binance_sbe_api_key(cfg).map_err(HftError::Config)?;
    }
    if use_usdm {
        stream = stream.with_usdm();
    } else if use_tokenized_source {
        stream = stream.with_source_venue(VenueId::BINANCE_TOKENIZED_SECURITIES);
    }
    if let Some(api_key) = sbe_api_key {
        stream = stream.with_sbe(api_key)?;
    }
    Ok(stream)
}

#[cfg(all(test, feature = "adapter-binance-data"))]
mod binance_sbe_runtime_tests {
    use super::*;
    use crate::system_builder::VenueCapabilities;

    fn base_binance_venue() -> VenueConfig {
        VenueConfig {
            name: "binance-spot".to_string(),
            account_id: Some("spot-1".to_string()),
            venue_type: VenueType::Binance,
            ws_public: None,
            ws_private: None,
            rest: None,
            api_key: Some("ed25519-venue-key".to_string()),
            secret: None,
            passphrase: None,
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Paper".to_string()),
            capabilities: VenueCapabilities::default(),
            inst_type: None,
            simulate_execution: true,
            symbol_catalog: Vec::new(),
            data_config: None,
            execution_config: None,
        }
    }

    #[test]
    fn runtime_config_enables_binance_spot_sbe_via_data_config() {
        let mut venue = base_binance_venue();
        venue.data_config = Some(
            serde_yaml::from_str(
                "wire_protocol: sbe\ndepth_levels: 20\nsubscribe_kline_1m: false\n",
            )
            .unwrap(),
        );
        let stream = configure_binance_market_stream(Some(&venue), &[]).unwrap();
        assert_eq!(
            stream.wire_protocol(),
            adapter_binance_data::BinanceWireProtocol::Sbe
        );

        // Explicit sbe_api_key works even when venue.api_key is unset.
        let mut explicit = base_binance_venue();
        explicit.api_key = None;
        explicit.data_config =
            Some(serde_yaml::from_str("wire_protocol: sbe\nsbe_api_key: dedicated-key\n").unwrap());
        let stream2 = configure_binance_market_stream(Some(&explicit), &[]).unwrap();
        assert_eq!(
            stream2.wire_protocol(),
            adapter_binance_data::BinanceWireProtocol::Sbe
        );
    }

    #[test]
    fn runtime_config_rejects_sbe_on_usdm_missing_key_or_unknown_protocol() {
        let mut usdm = base_binance_venue();
        usdm.inst_type = Some("usdm".to_string());
        usdm.data_config = Some(serde_yaml::from_str("wire_protocol: sbe\n").unwrap());
        assert!(configure_binance_market_stream(Some(&usdm), &[]).is_err());

        let mut no_key = base_binance_venue();
        no_key.api_key = None;
        no_key.data_config = Some(serde_yaml::from_str("wire_protocol: sbe\n").unwrap());
        assert!(configure_binance_market_stream(Some(&no_key), &[]).is_err());

        let mut bad_proto = base_binance_venue();
        bad_proto.data_config = Some(serde_yaml::from_str("wire_protocol: fix\n").unwrap());
        assert!(configure_binance_market_stream(Some(&bad_proto), &[]).is_err());
    }
}
