//! Single-writer engine loop（骨架）
//! - Ingest bounded rings from I/O
//! - Aggregate L2 TopN and Bars
//! - Publish snapshots via snapshot crate
//! - Route: Strategy -> Risk -> Execution

#![forbid(unsafe_code)]

pub mod adapter_bridge;
pub mod aggregation;
pub mod dataflow;
pub mod execution_control;
pub mod execution_queues;
pub mod execution_worker;
pub mod latency_monitor;
pub mod rate_budget;
mod risk_reservations;
pub mod telemetry;

use aggregation::{AggregationEngine, MarketView, TopNSnapshot};
use dataflow::{EventConsumer, IngestionConfig};
use execution_queues::EngineQueues;
use hft_core::{
    monotonic_micros, now_micros, AccountId, HftError, HftResult, LatencyCaptureBoundary,
    LatencyStage, LatencyTracker, OrderType, Price, Side, Symbol, Timestamp, VenueId, VenueSymbol,
};
use latency_monitor::{LatencyMonitor, LatencyMonitorConfig};
use ports::Trade as MarketTrade;
use ports::{
    AccountView, ExecutionClient, ExecutionEvent, OrderManager, PortfolioManager, Strategy,
    VenueSpec,
};
use rust_decimal::Decimal;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use snapshot::SnapshotContainer;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::sync::Notify;
use tracing::{debug, error, info, trace, warn};

// 重新導出關鍵類型
pub use adapter_bridge::{AdapterBridge, AdapterBridgeConfig};
pub use dataflow::{BackpressurePolicy, BackpressureStatus, FlipPolicy};
pub use execution_control::{ExecutionControlHandle, RuntimeReconciliationReport};
pub use execution_queues::{
    create_execution_queues, ExecutionQueueConfig, LifecycleIntentSubmitError, WorkerQueues,
};
pub use execution_worker::{
    spawn_execution_worker, ExecutionWorker, ExecutionWorkerBuilder, ExecutionWorkerConfig,
};
pub use risk_reservations::RiskReservationCheckpoint;
pub use telemetry::{
    create_telemetry_event_ring, EngineTelemetry, EngineTelemetrySnapshot, HotAtomicCounters,
    HotCountersSnapshot, ReadinessDetail, SelectivityCountersAtomic, SelectivityCountersSnapshot,
    TelemetryEventConsumer, TelemetryEventProducer, TelemetryEventRecord,
    DEFAULT_TELEMETRY_EVENT_RING_CAPACITY,
};

/// 交易狀態模式（由 Sentinel 控制）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TradingMode {
    /// 正常交易
    #[default]
    Normal,
    /// 降頻模式 - 減少交易頻率
    Degraded,
    /// 暫停交易 - 不生成新訂單
    Paused,
    /// 緊急模式 - 準備平倉
    Emergency,
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeTruthStatus {
    pub reconciliation_complete: bool,
    pub reconciliation_healthy: bool,
    pub observed_at_us: u64,
    pub account_id: Option<AccountId>,
}

/// 引擎運行統計（內部狀態）
#[derive(Debug, Default)]
pub struct EngineStats {
    pub cycle_count: u64,
    pub is_running: bool,
    pub execution_events_processed: u64,
    pub orders_submitted: u64,
    pub orders_ack: u64,
    pub orders_filled: u64,
    pub orders_rejected: u64,
    pub orders_canceled: u64,
    // P3: 指標增強
    pub market_events_dropped: u64,
    pub intents_dropped: u64,
    pub snapshot_publish_failed: u64,
    pub data_integrity_gaps: u64,
    // Sentinel 控制
    pub trading_mode: TradingMode,
    /// 引擎啟動時間 (微秒時間戳)
    pub start_time_us: u64,
}

/// 事件廣播器集合
pub struct EventBroadcasters {
    pub exec_event_tx: broadcast::Sender<ports::ExecutionEvent>,
    pub market_trade_tx: broadcast::Sender<MarketTrade>,
    pub market_event_tx: broadcast::Sender<ports::MarketEvent>,
}

const ACCOUNTING_EVENT_DEDUP_CAPACITY: usize = 200_000;

struct AccountingEventDeduper {
    ids: HashSet<(hft_core::OrderId, String)>,
    fifo: VecDeque<(hft_core::OrderId, String)>,
    capacity: usize,
}

impl AccountingEventDeduper {
    fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            ids: HashSet::with_capacity(capacity),
            fifo: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn insert(&mut self, key: (hft_core::OrderId, String)) -> bool {
        if self.ids.contains(&key) {
            return false;
        }
        if self.ids.len() >= self.capacity {
            if let Some(expired) = self.fifo.pop_front() {
                self.ids.remove(&expired);
            }
        }
        self.fifo.push_back(key.clone());
        self.ids.insert(key)
    }

    fn contains(&self, key: &(hft_core::OrderId, String)) -> bool {
        self.ids.contains(key)
    }

    fn from_portfolio_state(state: &ports::PortfolioState, capacity: usize) -> HftResult<Self> {
        let capacity = capacity.max(1);
        let legacy_event_count = state
            .processed_fill_ids
            .values()
            .try_fold(0_usize, |count, ids| count.checked_add(ids.len()))
            .ok_or_else(|| {
                HftError::Execution(
                    "portfolio accounting replay state exceeds addressable capacity".to_string(),
                )
            })?;
        let mut deduper = Self::with_capacity(capacity);

        if !state.recent_accounting_event_ids.is_empty() {
            if legacy_event_count > capacity && state.recent_accounting_event_ids.len() < capacity {
                return Err(HftError::Execution(format!(
                    "portfolio accounting replay journal is incomplete: {} processed IDs but only {} ordered recent keys",
                    legacy_event_count,
                    state.recent_accounting_event_ids.len()
                )));
            }
            for (order_id, event_id) in &state.recent_accounting_event_ids {
                let valid = event_id
                    .strip_prefix("fill:")
                    .or_else(|| event_id.strip_prefix("fee:"))
                    .is_some_and(|fill_id| !fill_id.is_empty());
                if !valid {
                    return Err(HftError::Execution(format!(
                        "portfolio accounting replay journal contains invalid key {event_id:?}"
                    )));
                }
                deduper.insert((order_id.clone(), event_id.clone()));
            }
            return Ok(deduper);
        }

        if legacy_event_count > capacity {
            return Err(HftError::Execution(format!(
                "legacy portfolio state has {legacy_event_count} unordered accounting IDs, exceeding the deterministic replay capacity {capacity}"
            )));
        }

        // Legacy states below capacity retain every key, so deterministic sorting affects only
        // serialization stability and cannot evict a more recent event.
        let mut legacy_keys = Vec::with_capacity(legacy_event_count);
        for (order_id, event_ids) in &state.processed_fill_ids {
            for event_id in event_ids {
                if event_id.is_empty() {
                    continue;
                }
                let key = event_id.strip_prefix("fee:").map_or_else(
                    || format!("fill:{event_id}"),
                    |fill_id| format!("fee:{fill_id}"),
                );
                legacy_keys.push((order_id.clone(), key));
            }
        }
        legacy_keys.sort_by(|left, right| {
            left.0
                 .0
                .cmp(&right.0 .0)
                .then_with(|| left.1.cmp(&right.1))
        });
        for key in legacy_keys {
            deduper.insert(key);
        }
        Ok(deduper)
    }
}

const OMS_MAX_RETAINED_TERMINAL_ORDERS: usize = 1_024;

/// 引擎運行時配置
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub ingestion: IngestionConfig,
    /// Maximum local quote-to-submission age. This is independent from exchange feed cadence.
    pub intent_max_latency_us: u64,
    pub max_events_per_cycle: u32,
    pub aggregation_symbols: Vec<Symbol>,
    pub top_n: usize,
    pub latency_monitor: LatencyMonitorConfig,
}

enum PendingStrategyInput {
    Market(ports::MarketEvent),
    Clock(Timestamp),
}

struct PendingMarketEvent {
    input: PendingStrategyInput,
    /// Local adapter-boundary timestamp used for latency and order lifecycle validation.
    received_at: Timestamp,
    capture_boundary: hft_core::LatencyCaptureBoundary,
    /// Published L2 immediately after this event was applied, including any newer BBO overlay.
    book: Option<(VenueId, Arc<TopNSnapshot>)>,
    /// Canonical L2 before BBO overlays, used only by bucketed research-contract strategies.
    canonical_book: Option<(VenueId, Arc<TopNSnapshot>)>,
}

fn gcd(mut left: u64, mut right: u64) -> u64 {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            ingestion: IngestionConfig::default(),
            intent_max_latency_us: 3_000,
            max_events_per_cycle: 100,
            aggregation_symbols: vec![],
            top_n: 10,
            latency_monitor: LatencyMonitorConfig::default(),
        }
    }
}

/// 單寫入者引擎
pub struct Engine {
    /// 配置
    config: EngineConfig,
    /// 事件消費者 (從 adapters 接收)
    event_consumers: Vec<EventConsumer>,
    /// 聚合引擎
    aggregation_engine: AggregationEngine,
    /// 市場快照發佈容器
    market_snapshots: SnapshotContainer<MarketView>,
    /// 帳戶快照發佈容器
    account_snapshots: SnapshotContainer<AccountView>,
    runtime_truth_snapshots: SnapshotContainer<RuntimeTruthStatus>,
    /// 註冊的策略
    strategies: Vec<Box<dyn Strategy>>,
    /// 風控管理器（可選）
    risk_manager: Option<Box<dyn ports::RiskManager>>,
    /// VenueSpec 映射（用於場所特定的風控）
    venue_specs: HashMap<VenueId, VenueSpec>,
    /// 註冊的執行客戶端
    execution_clients: Vec<Box<dyn ExecutionClient>>,
    /// Runtime-owned state awaiting transfer to the single execution worker.
    pending_execution_rate_budget: (rate_budget::RateBudget, HashMap<AccountId, String>),
    execution_price_protection: HashMap<VenueId, ports::ExecutionPriceProtection>,
    risk_reservations: risk_reservations::RiskReservations,
    final_cancel_venues: HashSet<VenueId>,
    /// OMS 核心 - 訂單生命週期管理（通過 trait 注入）
    order_manager: Option<Box<dyn OrderManager>>,
    /// Portfolio 核心 - 會計與資金管理（通過 trait 注入）
    portfolio_manager: Option<Box<dyn PortfolioManager>>,
    /// 执行队列系统 (SPSC)
    execution_queues: Option<EngineQueues>,
    execution_control_sender:
        Option<tokio::sync::mpsc::UnboundedSender<execution_worker::ControlCommand>>,
    /// 運行統計
    stats: EngineStats,
    /// 暫存的市場事件（從聚合引擎產生）
    pending_market_events: Vec<PendingMarketEvent>,
    /// Smallest shared clock quantum requested by registered time-bucketed strategies.
    strategy_clock_quantum_us: Option<u64>,
    next_strategy_clock_us: Option<u64>,
    /// Reused output buffer for one aggregation input event.
    aggregation_events_buf: Vec<ports::MarketEvent>,
    /// 復用的策略意圖工作緩衝，減少熱路徑 Vec 分配
    intents_work_buf: Vec<ports::OrderIntentEnvelope>,
    /// 復用的執行事件緩衝，避免每 tick 分配
    execution_events_buf: Vec<execution_queues::ExecutionReport>,
    /// 事件驱动唤醒通知器
    wakeup_notify: Arc<Notify>,
    /// 訂單提交時間（用於 Ack/Fill 延遲計算）
    order_submit_ts: FxHashMap<hft_core::OrderId, u64>,
    /// End-to-end accounting idempotency boundary. Adapter recovery may replay an entire Fill/Fee
    /// batch after cancellation, so suppress duplicates before OMS, portfolio, risk, metrics, and
    /// broadcasts rather than relying on only some downstream consumers to deduplicate.
    applied_accounting_event_ids: AccountingEventDeduper,
    /// Fail-closed latch set when a real execution event cannot be applied
    /// atomically. It is cleared only after independent reconciliation readback.
    reconciliation_halt: bool,
    /// 最近處理的市場事件時間戳（用於端到端延遲計算）
    recent_market_event_timestamp: Option<u64>,
    /// 延遲監控器 - 統一收集所有階段延遲
    latency_monitor: Arc<LatencyMonitor>,
    /// Lock-free atomic telemetry surface shared with cold readers.
    telemetry: Arc<EngineTelemetry>,
    /// Optional wait-free SPSC producer for structured cold execution telemetry records.
    telemetry_event_tx: Option<TelemetryEventProducer>,
    /// 事件廣播器
    broadcasters: EventBroadcasters,
    /// 策略到場所的映射（用於單場策略事件過濾）
    strategy_venue_mapping: FxHashMap<String, VenueId>,
    /// 策略實例 ID 列表（與 strategies Vec 順序對應，用於事件過濾）
    strategy_instance_ids: Vec<String>,
    /// 已禁用的策略索引集合（索引對應 strategies Vec）
    disabled_strategy_indices: std::collections::HashSet<usize>,
    /// 订单到帳戶映射（Phase 1）
    order_account_map: FxHashMap<hft_core::OrderId, hft_core::AccountId>,
    /// 策略到帳戶映射（Phase 1：由 runtime 配置）
    strategy_account_mapping: FxHashMap<String, hft_core::AccountId>,
    /// Limits copied from a verified deployment envelope and attached to every generated intent.
    intent_max_slippage_bps: Option<i32>,
    intent_max_order_notional: Option<rust_decimal::Decimal>,
    intent_max_order_quantity: Option<rust_decimal::Decimal>,
}

impl Engine {
    pub fn new(config: EngineConfig) -> Self {
        Self::new_with_selectivity(config, Arc::new(SelectivityCountersAtomic::default()))
    }

    pub fn new_with_selectivity(
        config: EngineConfig,
        selectivity: Arc<SelectivityCountersAtomic>,
    ) -> Self {
        // 創建初始空的市場視圖
        let initial_market_view = MarketView {
            orderbooks: FxHashMap::default(),
            arbitrage_opportunities: Vec::new(),
            timestamp: 0,
            version: 0,
        };

        // 創建初始空的帳戶視圖
        let initial_account_view = AccountView::default();

        let start_time_us = now_micros();
        let latency_monitor = Arc::new(LatencyMonitor::new(config.latency_monitor.clone()));
        let telemetry = Arc::new(EngineTelemetry::with_selectivity(
            start_time_us,
            selectivity,
        ));
        let aggregation_engine = AggregationEngine::with_config(
            config.top_n.max(1),
            config.ingestion.stale_threshold_us,
        );
        let (exec_event_tx, _rx) = broadcast::channel(1024);
        let (market_trade_tx, _rx_trade) = broadcast::channel(4096);
        let (market_event_tx, _rx_mev) = broadcast::channel(4096);
        let broadcasters = EventBroadcasters {
            exec_event_tx,
            market_trade_tx,
            market_event_tx,
        };

        Self {
            config,
            event_consumers: Vec::new(),
            aggregation_engine,
            market_snapshots: SnapshotContainer::new(initial_market_view),
            account_snapshots: SnapshotContainer::new(initial_account_view),
            runtime_truth_snapshots: SnapshotContainer::new(RuntimeTruthStatus::default()),
            strategies: Vec::new(),
            risk_manager: None,
            venue_specs: VenueSpec::build_default_venue_specs(),
            execution_clients: Vec::new(),
            pending_execution_rate_budget: Default::default(),
            execution_price_protection: HashMap::new(),
            risk_reservations: Default::default(),
            final_cancel_venues: HashSet::new(),
            order_manager: None,
            portfolio_manager: None,
            execution_queues: None,
            execution_control_sender: None,
            stats: EngineStats {
                cycle_count: 0,
                is_running: true, // 默認為運行狀態，讓 tick() 可以正常運作
                execution_events_processed: 0,
                orders_submitted: 0,
                orders_ack: 0,
                orders_filled: 0,
                orders_rejected: 0,
                orders_canceled: 0,
                market_events_dropped: 0,
                intents_dropped: 0,
                snapshot_publish_failed: 0,
                data_integrity_gaps: 0,
                trading_mode: TradingMode::Normal,
                start_time_us,
            },
            pending_market_events: Vec::new(),
            strategy_clock_quantum_us: None,
            next_strategy_clock_us: None,
            aggregation_events_buf: Vec::with_capacity(4),
            intents_work_buf: Vec::new(),
            execution_events_buf: Vec::new(),
            wakeup_notify: Arc::new(Notify::new()),
            order_submit_ts: FxHashMap::default(),
            applied_accounting_event_ids: AccountingEventDeduper::with_capacity(
                ACCOUNTING_EVENT_DEDUP_CAPACITY,
            ),
            reconciliation_halt: false,
            recent_market_event_timestamp: None,
            latency_monitor,
            telemetry,
            telemetry_event_tx: None,
            broadcasters,
            strategy_venue_mapping: FxHashMap::default(),
            strategy_instance_ids: Vec::new(),
            disabled_strategy_indices: std::collections::HashSet::new(),
            order_account_map: FxHashMap::default(),
            strategy_account_mapping: FxHashMap::default(),
            intent_max_slippage_bps: None,
            intent_max_order_notional: None,
            intent_max_order_quantity: None,
        }
    }

    /// Return the shared lock-free telemetry surface for cold observers and HTTP endpoints.
    pub fn telemetry(&self) -> Arc<EngineTelemetry> {
        Arc::clone(&self.telemetry)
    }

    /// Return the shared lock-free latency monitor for cold quantile reads.
    pub fn latency_monitor_arc(&self) -> Arc<LatencyMonitor> {
        Arc::clone(&self.latency_monitor)
    }

    /// Zero-allocation running check for the engine event loop.
    #[inline]
    pub fn is_running(&self) -> bool {
        self.stats.is_running
    }

    /// Attach an optional wait-free SPSC producer for structured cold execution telemetry records.
    pub fn set_telemetry_event_producer(&mut self, producer: TelemetryEventProducer) {
        self.telemetry_event_tx = Some(producer);
    }

    /// Attach verified deployment ceilings to every strategy intent at the engine boundary.
    pub fn set_intent_execution_limits(
        &mut self,
        max_slippage_bps: Option<i32>,
        max_order_notional: Option<rust_decimal::Decimal>,
        max_order_quantity: Option<rust_decimal::Decimal>,
    ) -> HftResult<()> {
        if max_slippage_bps.is_some_and(|value| !(1..=10_000).contains(&value)) {
            return Err(HftError::Config(
                "intent max_slippage_bps must be in 1..=10000".to_string(),
            ));
        }
        if max_order_notional.is_some_and(|value| value <= rust_decimal::Decimal::ZERO) {
            return Err(HftError::Config(
                "intent max_order_notional must be positive".to_string(),
            ));
        }
        if max_order_quantity.is_some_and(|value| value <= rust_decimal::Decimal::ZERO) {
            return Err(HftError::Config(
                "intent max_order_quantity must be positive".to_string(),
            ));
        }
        self.intent_max_slippage_bps = max_slippage_bps;
        self.intent_max_order_notional = max_order_notional;
        self.intent_max_order_quantity = max_order_quantity;
        Ok(())
    }

    fn apply_intent_execution_limits(&self, lifecycle: &mut ports::OrderIntentLifecycle) {
        let configured_latency = self.config.intent_max_latency_us.max(1);
        let max_latency = lifecycle
            .max_latency_us
            .map_or(configured_latency, |existing| {
                existing.min(configured_latency)
            });
        lifecycle.max_latency_us = Some(max_latency);
        lifecycle.valid_until = lifecycle
            .valid_until
            .min(lifecycle.created_ts.saturating_add(max_latency));
        if let Some(configured) = self.intent_max_slippage_bps {
            lifecycle.max_slippage_bps = Some(
                lifecycle
                    .max_slippage_bps
                    .map_or(configured, |existing| existing.min(configured)),
            );
        }
        if let Some(configured) = self.intent_max_order_notional {
            lifecycle.max_order_notional = Some(
                lifecycle
                    .max_order_notional
                    .map_or(configured, |existing| existing.min(configured)),
            );
        }
        if let Some(configured) = self.intent_max_order_quantity {
            lifecycle.max_order_quantity = Some(
                lifecycle
                    .max_order_quantity
                    .map_or(configured, |existing| existing.min(configured)),
            );
        }
    }

    /// Runtime supplies this registry from trusted adapter capabilities, not strategy input.
    pub fn set_execution_price_protection(
        &mut self,
        modes: HashMap<VenueId, ports::ExecutionPriceProtection>,
    ) {
        self.execution_price_protection = modes;
    }

    /// Runtime binds only in-process simulated venues whose cancel follows all final fills.
    /// External venue cancellation has no final cumulative quantity and requires readback.
    pub fn set_final_cancellation_venues(&mut self, venues: HashSet<VenueId>) {
        self.final_cancel_venues = venues;
    }

    pub fn export_risk_reservations(&self) -> RiskReservationCheckpoint {
        self.risk_reservations.export()
    }

    /// Restore alongside OMS/Portfolio. A snapshot alone never grants permission to resume.
    pub fn import_risk_reservations(
        &mut self,
        checkpoint: RiskReservationCheckpoint,
    ) -> HftResult<()> {
        self.pause_trading();
        self.risk_reservations.restore(checkpoint)
    }

    pub(crate) fn ensure_risk_resume_ready(&self) -> HftResult<()> {
        if self.reconciliation_halt {
            return Err(HftError::Risk(
                "canonical execution state requires independent reconciliation".into(),
            ));
        }
        if self.risk_reservations.has_queued() {
            return Err(HftError::Risk(
                "queued or unknown submissions must reconcile before resume".into(),
            ));
        }
        self.risk_reservations
            .view(&self.get_account_view(), self.order_manager.as_deref())?;
        Ok(())
    }

    pub(crate) fn confirm_risk_readback(
        &mut self,
        snapshot: &execution_worker::WorkerReconcileSnapshot,
    ) -> HftResult<()> {
        if self.reconciliation_halt {
            return Err(HftError::Risk(
                "unresolved canonical execution exceptions prevent risk confirmation".into(),
            ));
        }
        let account = self.get_account_view();
        let orders = self.export_oms_state();
        let mut exchange_order_ids = HashSet::new();
        let mut exchange_client_ids = HashSet::new();
        for order in snapshot
            .clients
            .iter()
            .filter_map(|client| client.open_orders.as_ref().ok())
            .flatten()
        {
            exchange_order_ids.insert(&order.order_id);
            if let Some(client_id) = order.client_order_id.as_deref() {
                exchange_client_ids.insert(client_id);
            }
        }
        self.risk_reservations.confirm_readback(
            &account,
            &orders,
            &exchange_order_ids,
            &exchange_client_ids,
        )
    }

    pub(crate) fn validate_replacement_risk(
        &self,
        order: &ports::OrderRecord,
        quantity: Option<hft_core::Quantity>,
        price: Option<Price>,
    ) -> HftResult<()> {
        self.risk_reservations
            .validate_replace(order.into(), quantity, price)
    }

    fn price_protection_for(&self, intent: &ports::OrderIntent) -> ports::ExecutionPriceProtection {
        intent
            .target_venue
            .and_then(|venue| self.execution_price_protection.get(&venue).copied())
            .unwrap_or_default()
    }

    /// 设置执行队列系统（Runtime 设置）
    pub fn set_execution_queues(&mut self, queues: EngineQueues) {
        self.execution_queues = Some(queues);
    }

    /// Runtime binds the same single-worker control queue used by operator pause/resume.
    pub fn set_execution_control_sender(
        &mut self,
        sender: tokio::sync::mpsc::UnboundedSender<execution_worker::ControlCommand>,
    ) {
        self.execution_control_sender = Some(sender);
        if matches!(
            self.trading_mode(),
            TradingMode::Paused | TradingMode::Emergency
        ) {
            self.request_worker_intake_pause();
        }
    }

    fn request_worker_intake_pause(&self) {
        if let Some(sender) = &self.execution_control_sender {
            let (reply, _) = tokio::sync::oneshot::channel();
            if sender
                .send(execution_worker::ControlCommand::SetIntake {
                    enabled: false,
                    reply,
                })
                .is_err()
            {
                warn!("execution worker control queue is closed while pausing intake");
            }
        }
    }

    fn dispatch_strategy_cancel_requests(
        &mut self,
        strategy_idx: usize,
        order_ids: Vec<hft_core::OrderId>,
    ) {
        if order_ids.is_empty() {
            return;
        }
        let Some(sender) = &self.execution_control_sender else {
            debug!(
                count = order_ids.len(),
                "strategy requested order cancellations without an execution control sender"
            );
            return;
        };
        let strategy_id = self
            .strategy_instance_ids
            .get(strategy_idx)
            .map(String::as_str)
            .unwrap_or("unknown");
        let default_venue = self.strategy_venue_mapping.get(strategy_id).copied();
        let default_account = self.strategy_account_mapping.get(strategy_id).cloned();
        let targets: Vec<execution_worker::CancelTarget> = order_ids
            .into_iter()
            .map(|order_id| {
                let oms_order = self
                    .order_manager
                    .as_ref()
                    .and_then(|om| om.order_risk_view(&order_id));
                let symbol = oms_order
                    .as_ref()
                    .map(|order| order.symbol.clone())
                    .unwrap_or_else(|| Symbol::new(""));
                let venue = oms_order
                    .as_ref()
                    .and_then(|order| order.venue)
                    .or(default_venue);
                let account_id = oms_order
                    .as_ref()
                    .and_then(|order| order.account_id.cloned())
                    .or_else(|| default_account.clone());
                execution_worker::CancelTarget {
                    order_id,
                    symbol,
                    venue,
                    account_id,
                }
            })
            .collect();
        let cancel_ids: Vec<hft_core::OrderId> =
            targets.iter().map(|t| t.order_id.clone()).collect();
        let (reply, _) = tokio::sync::oneshot::channel();
        if sender
            .send(execution_worker::ControlCommand::CancelOrders {
                targets,
                scope: execution_worker::CancelScope::Explicit,
                reply,
            })
            .is_err()
        {
            warn!("execution worker control queue is closed while dispatching strategy cancels");
        } else {
            self.risk_reservations.mark_cancel_requested(&cancel_ids);
        }
    }

    fn execution_event_timestamp(event: &ExecutionEvent) -> Timestamp {
        match event {
            ExecutionEvent::OrderNew { timestamp, .. }
            | ExecutionEvent::OrderAck { timestamp, .. }
            | ExecutionEvent::Fill { timestamp, .. }
            | ExecutionEvent::FeeCharged { timestamp, .. }
            | ExecutionEvent::OrderReject { timestamp, .. }
            | ExecutionEvent::OrderCompleted { timestamp, .. }
            | ExecutionEvent::OrderCanceled { timestamp, .. }
            | ExecutionEvent::OrderModified { timestamp, .. }
            | ExecutionEvent::BalanceUpdate { timestamp, .. } => *timestamp,
            ExecutionEvent::OrderLifecycleTiming { observed_at, .. } => *observed_at,
            _ => now_micros(),
        }
    }

    fn latch_reconciliation_halt(&mut self) {
        self.reconciliation_halt = true;
        self.risk_reservations.require_recovery();
        self.pause_trading();
    }

    fn receive_latency_anchor(
        capture_boundary: LatencyCaptureBoundary,
        received_at: Timestamp,
    ) -> Option<Timestamp> {
        capture_boundary
            .is_receive_latency_cohort()
            .then_some(received_at)
    }

    /// 設置訂單管理器（依賴注入）
    pub fn set_order_manager(&mut self, manager: Box<dyn OrderManager>) {
        if self.order_manager.is_some() || !manager.export_state().is_empty() {
            self.risk_reservations.owners_restored();
            self.pause_trading();
        }
        self.order_manager = Some(manager);
    }

    /// 設置 Portfolio 管理器（依賴注入）
    pub fn set_portfolio_manager(&mut self, manager: Box<dyn PortfolioManager>) {
        if self.portfolio_manager.is_some() {
            self.risk_reservations.owners_restored();
            self.pause_trading();
        }
        // Direct admission can run before the first market tick; bind the actual account now.
        self.account_snapshots.store(manager.reader().load());
        self.portfolio_manager = Some(manager);
    }

    /// 設置策略到場所的映射（用於單場策略事件過濾）
    pub fn set_strategy_venue_mapping(&mut self, mapping: HashMap<String, VenueId>) {
        self.strategy_venue_mapping = mapping.into_iter().collect();
    }

    /// 設置策略到帳戶的映射（Phase 1 多帳戶）
    pub fn set_strategy_account_mapping(&mut self, mapping: HashMap<String, hft_core::AccountId>) {
        self.strategy_account_mapping = mapping.into_iter().collect();
    }

    fn account_for_strategy(&self, strategy_id: &str) -> Option<hft_core::AccountId> {
        self.strategy_account_mapping
            .get(strategy_id)
            .cloned()
            .or_else(|| {
                strategy_id
                    .split_once(':')
                    .and_then(|(base, _)| self.strategy_account_mapping.get(base).cloned())
            })
    }

    /// 處理市場事件給策略（測試用）：依賴策略的 venue_scope 與 runtime 的策略→場館映射
    #[cfg(test)]
    pub fn process_market_event_for_strategies(
        &mut self,
        event: &ports::MarketEvent,
        account: &AccountView,
    ) {
        for (strategy_idx, strategy) in self.strategies.iter_mut().enumerate() {
            let unknown_id = "unknown".to_string();
            let strategy_instance_id = self
                .strategy_instance_ids
                .get(strategy_idx)
                .unwrap_or(&unknown_id);

            // 事件範疇過濾（與 run_strategies_sync 保持一致）：
            let mut should_process = true;
            if matches!(strategy.venue_scope(), ports::VenueScope::Single) {
                // 取得事件來源場域
                let event_venue = match event {
                    ports::MarketEvent::Snapshot(snapshot) => snapshot.source_venue,
                    ports::MarketEvent::Update(update) => update.source_venue,
                    ports::MarketEvent::Quote(quote) => quote.source_venue,
                    ports::MarketEvent::Trade(trade) => trade.source_venue,
                    ports::MarketEvent::Bar(bar) => bar.source_venue,
                    _ => None,
                };
                if let Some(&expected_venue) = self.strategy_venue_mapping.get(strategy_instance_id)
                {
                    if let Some(ev_venue) = event_venue {
                        should_process = expected_venue == ev_venue;
                    }
                }
            }
            if should_process {
                let _ = strategy.on_market_event(event, account);
            }
        }
    }

    /// 移出执行客户端给 worker 使用 (仅调用一次)
    pub fn take_execution_clients(&mut self) -> Vec<Box<dyn ExecutionClient>> {
        std::mem::take(&mut self.execution_clients)
    }

    /// Stage validated budget state and egress bindings before the execution worker starts.
    pub fn set_execution_rate_budget(
        &mut self,
        budget: rate_budget::RateBudget,
        account_egress: HashMap<AccountId, String>,
    ) {
        self.pending_execution_rate_budget = (budget, account_egress);
    }

    /// Move charged state once. Subsequent takes return empty, deny-all bindings.
    pub fn take_execution_rate_budget(
        &mut self,
    ) -> (rate_budget::RateBudget, HashMap<AccountId, String>) {
        std::mem::take(&mut self.pending_execution_rate_budget)
    }

    /// 获取引擎唤醒通知器的克隆，用于外部触发引擎唤醒
    pub fn get_wakeup_notify(&self) -> Arc<Notify> {
        self.wakeup_notify.clone()
    }

    /// 唤醒引擎（触发新的 tick 周期）
    pub fn wake_engine(&self) {
        self.wakeup_notify.notify_one();
    }

    /// 獲取延遲監控器的引用
    pub fn latency_monitor(&self) -> &LatencyMonitor {
        &self.latency_monitor
    }

    /// 設置 VenueSpec 映射
    pub fn set_venue_specs(&mut self, venue_specs: HashMap<VenueId, VenueSpec>) {
        self.venue_specs = venue_specs;
    }

    /// 添加單個 VenueSpec
    pub fn add_venue_spec(&mut self, venue_id: VenueId, spec: VenueSpec) {
        self.venue_specs.insert(venue_id, spec);
    }

    /// 導出 OMS 狀態（供恢復/持久化使用）
    pub fn export_oms_state(&self) -> HashMap<hft_core::OrderId, ports::OrderRecord> {
        self.order_manager
            .as_ref()
            .map(|om| om.export_state())
            .unwrap_or_default()
    }

    pub fn export_oms_checkpoint(&self) -> ports::OmsCheckpoint {
        self.order_manager
            .as_ref()
            .map(|om| om.export_checkpoint())
            .unwrap_or_else(|| ports::OmsCheckpoint {
                orders: HashMap::new(),
                notional_contracts: HashMap::new(),
                reconciliation_exceptions: Vec::new(),
            })
    }

    /// Compare the OMS source of truth with an authoritative exchange snapshot.
    pub fn reconcile_open_orders(
        &self,
        snapshot: &execution_worker::WorkerReconcileSnapshot,
    ) -> ports::OrderReconciliationReport {
        let Some(manager) = self.order_manager.as_ref() else {
            return ports::OrderReconciliationReport {
                exchange_only: snapshot
                    .clients
                    .iter()
                    .flat_map(|client| {
                        let standard = client
                            .open_orders
                            .as_ref()
                            .ok()
                            .into_iter()
                            .flatten()
                            .map(|order| order.order_id.clone());
                        let cancellable = client
                            .cancellable_orders
                            .as_ref()
                            .ok()
                            .into_iter()
                            .flatten()
                            .map(|order| order.order_id.clone());
                        standard.chain(cancellable)
                    })
                    .collect(),
                ..Default::default()
            };
        };

        let local_orders = manager.export_state();
        let mut exchange_orders = Vec::new();
        let mut identity_conflicts = Vec::new();
        for client in &snapshot.clients {
            let Some(open_orders) = client.open_orders.as_ref().ok() else {
                continue;
            };
            for exchange_order in open_orders {
                let local_order = local_orders.get(&exchange_order.order_id).or_else(|| {
                    exchange_order
                        .client_order_id
                        .as_ref()
                        .and_then(|client_order_id| {
                            local_orders.values().find(|order| {
                                order.client_order_id.as_ref() == Some(client_order_id)
                            })
                        })
                });
                let identity_matches = local_order.is_none_or(|order| {
                    order.symbol == exchange_order.symbol
                        && order.venue == client.venue
                        && self.order_account_map.get(&order.order_id) == client.account_id.as_ref()
                });
                if identity_matches {
                    exchange_orders.push(exchange_order.clone());
                } else {
                    identity_conflicts.push(exchange_order.order_id.clone());
                }
            }
            if let Ok(cancellable_orders) = &client.cancellable_orders {
                identity_conflicts.extend(
                    cancellable_orders
                        .iter()
                        .map(|order| order.order_id.clone()),
                );
            }
        }

        let mut report = manager.reconcile_with_exchange(&exchange_orders);
        report.exchange_only.extend(identity_conflicts);
        report
    }

    /// 取得指定策略的未結訂單 (order_id, symbol) 配對，供外部控制/撤單使用
    pub fn open_order_pairs_by_strategy(
        &self,
        strategy_id: &str,
    ) -> Vec<(hft_core::OrderId, hft_core::Symbol)> {
        self.order_manager
            .as_ref()
            .map(|om| om.open_order_pairs_by_strategy(strategy_id))
            .unwrap_or_default()
    }

    /// 導入 OMS 狀態（供恢復/持久化使用）
    pub fn import_oms_state(&mut self, state: HashMap<hft_core::OrderId, ports::OrderRecord>) {
        self.risk_reservations.owners_restored();
        self.pause_trading();
        self.order_account_map.clear();
        self.order_account_map
            .extend(state.iter().filter_map(|(order_id, record)| {
                record
                    .account_id
                    .as_ref()
                    .map(|account_id| (order_id.clone(), account_id.clone()))
            }));
        if let Some(om) = &mut self.order_manager {
            om.import_state(state);
        }
    }

    pub fn import_oms_checkpoint(&mut self, checkpoint: ports::OmsCheckpoint) -> HftResult<()> {
        self.risk_reservations.owners_restored();
        self.pause_trading();
        self.order_account_map.clear();
        self.order_account_map
            .extend(checkpoint.orders.iter().filter_map(|(order_id, record)| {
                record
                    .account_id
                    .as_ref()
                    .map(|account_id| (order_id.clone(), account_id.clone()))
            }));
        if !checkpoint.reconciliation_exceptions.is_empty() {
            self.latch_reconciliation_halt();
        }
        if let Some(om) = &mut self.order_manager {
            om.import_checkpoint(checkpoint)
                .map_err(HftError::Execution)?;
        }
        Ok(())
    }

    /// 導出 Portfolio 狀態（供恢復/持久化使用）
    pub fn export_portfolio_state(&self) -> ports::PortfolioState {
        let mut state = self
            .portfolio_manager
            .as_ref()
            .map(|pm| pm.export_state())
            .unwrap_or_else(|| ports::PortfolioState {
                account_view: AccountView::default(),
                total_fees: Decimal::ZERO,
                order_meta: HashMap::new(),
                market_prices: HashMap::new(),
                processed_fill_ids: HashMap::new(),
                processed_fee_ids: HashMap::new(),
                recent_accounting_event_ids: Vec::new(),
                reconciliation_exceptions: Vec::new(),
                canonical_state_digest: None,
            });
        // Canonical Portfolio owns the accounting journal and digest.  A
        // legacy manager without a digest still receives the engine horizon
        // for migration, but a canonical checkpoint must not be rewritten by
        // this outer engine layer.
        if state.canonical_state_digest.is_none() {
            state.recent_accounting_event_ids = self
                .applied_accounting_event_ids
                .fifo
                .iter()
                .cloned()
                .collect();
        }
        state
    }

    /// 導入 Portfolio 狀態（供恢復/持久化使用）
    pub fn import_portfolio_state(&mut self, state: ports::PortfolioState) -> HftResult<()> {
        self.risk_reservations.owners_restored();
        self.pause_trading();
        let restored_deduper =
            AccountingEventDeduper::from_portfolio_state(&state, ACCOUNTING_EVENT_DEDUP_CAPACITY)?;
        self.applied_accounting_event_ids = restored_deduper;
        if !state.reconciliation_exceptions.is_empty() {
            self.latch_reconciliation_halt();
        }
        if let Some(pm) = &mut self.portfolio_manager {
            pm.try_import_state(state).map_err(HftError::Execution)?;
            self.account_snapshots.store(pm.reader().load());
        }
        Ok(())
    }

    /// Clear the fail-closed execution latch only after the caller supplies
    /// independently read-back, exception-free OMS and Portfolio checkpoints.
    pub fn clear_reconciliation_halt(
        &mut self,
        oms: ports::OmsCheckpoint,
        portfolio: ports::PortfolioState,
    ) -> HftResult<()> {
        if !oms.reconciliation_exceptions.is_empty()
            || !portfolio.reconciliation_exceptions.is_empty()
        {
            return Err(HftError::Execution(
                "cannot clear reconciliation halt with unresolved checkpoint exceptions"
                    .to_string(),
            ));
        }
        self.import_oms_checkpoint(oms)?;
        self.import_portfolio_state(portfolio)?;
        self.reconciliation_halt = false;
        Ok(())
    }

    pub fn reconciliation_halted(&self) -> bool {
        self.reconciliation_halt
    }

    /// Publish an externally read-back account view through the engine's canonical snapshot.
    /// The caller must validate the account scope and evidence before invoking this writer.
    pub(crate) fn publish_account_readback(&mut self, account_view: AccountView) -> HftResult<()> {
        if let Some(portfolio_manager) = &mut self.portfolio_manager {
            portfolio_manager
                .publish_account_readback(account_view.clone())
                .map_err(HftError::Execution)?;
        } else {
            return Err(HftError::Execution(
                "portfolio manager unavailable for account readback".to_string(),
            ));
        }
        self.account_snapshots.store(Arc::new(account_view));
        Ok(())
    }

    /// Update only the authoritative cash balance through the PortfolioManager
    /// boundary. This keeps canonical digest ownership inside Portfolio.
    pub fn update_cash_balance(&mut self, cash_balance: Decimal) -> HftResult<()> {
        let Some(portfolio_manager) = &mut self.portfolio_manager else {
            return Err(HftError::Execution(
                "portfolio manager unavailable for cash readback".to_string(),
            ));
        };
        portfolio_manager
            .update_cash_balance(cash_balance)
            .map_err(HftError::Execution)?;
        self.account_snapshots
            .store(portfolio_manager.reader().load());
        Ok(())
    }

    /// 獲取所有階段的延遲統計數據
    pub fn get_latency_stats(
        &self,
    ) -> std::collections::HashMap<hft_core::LatencyStage, hft_core::latency::LatencyStageStats>
    {
        self.latency_monitor.get_all_stats()
    }

    /// 訂閱執行事件（供外部追蹤取消等回覆）
    pub fn subscribe_execution_events(&self) -> broadcast::Receiver<ports::ExecutionEvent> {
        self.broadcasters.exec_event_tx.subscribe()
    }

    /// 訂閱市場成交事件（供外部導出/監控）
    pub fn subscribe_market_trades(&self) -> broadcast::Receiver<MarketTrade> {
        self.broadcasters.market_trade_tx.subscribe()
    }

    /// Expose the market-trade broadcast sender for in-process paper trade-through simulation.
    pub fn market_trade_sender(&self) -> broadcast::Sender<MarketTrade> {
        self.broadcasters.market_trade_tx.clone()
    }
    /// 訂閱市場事件（供外部導出/監控）
    pub fn subscribe_market_events(&self) -> broadcast::Receiver<ports::MarketEvent> {
        self.broadcasters.market_event_tx.subscribe()
    }

    /// 同步引擎 gauges 到 Prometheus（可選）。
    ///
    /// 延遲 histogram 在各階段產生樣本時直接記錄；rolling summary 不能還原原始分布。
    #[cfg(feature = "metrics")]
    pub fn sync_metrics_to_prometheus(&self) {
        self.sync_metrics_to_registry(infra_metrics::MetricsRegistry::global());
    }

    #[cfg(feature = "metrics")]
    fn sync_metrics_to_registry(&self, metrics: &infra_metrics::MetricsRegistry) {
        let runtime_truth = self.runtime_truth_snapshots.load();
        let export = infra_metrics::EngineStatisticsExport {
            cycle_count: self.stats.cycle_count,
            execution_events_processed: self.stats.execution_events_processed,
            orders_submitted: self.stats.orders_submitted,
            orders_ack: self.stats.orders_ack,
            orders_filled: self.stats.orders_filled,
            orders_rejected: self.stats.orders_rejected,
            orders_canceled: self.stats.orders_canceled,
            runtime_truth_observed_at_us: runtime_truth.observed_at_us,
            reconciliation_complete: runtime_truth.reconciliation_complete,
            reconciliation_healthy: runtime_truth.reconciliation_healthy,
            risk_halted: matches!(
                self.stats.trading_mode,
                TradingMode::Paused | TradingMode::Emergency
            ),
            data_integrity_gaps: self.stats.data_integrity_gaps,
        };
        metrics.update_engine_statistics(&export);
    }

    #[cfg(feature = "metrics")]
    fn record_end_to_end_latency_sample(
        latency_monitor: &LatencyMonitor,
        metrics: &infra_metrics::MetricsRegistry,
        latency_us: u64,
    ) {
        latency_monitor.record_latency(LatencyStage::EndToEnd, latency_us);
        metrics.record_end_to_end_latency(latency_us as f64);
    }

    #[cfg(not(feature = "metrics"))]
    pub fn sync_metrics_to_prometheus(&self) {
        // No-op when metrics disabled
    }

    /// 註冊事件消費者 (對應一個 market adapter)
    pub fn register_event_consumer(&mut self, mut consumer: EventConsumer) {
        // 为消费者设置引擎唤醒通知器
        consumer.set_engine_notify(self.wakeup_notify.clone());
        self.event_consumers.push(consumer);
        self.telemetry
            .consumers_count
            .store(self.event_consumers.len() as u64, Ordering::Relaxed);
    }

    /// 創建配對的 EventIngester 和 EventConsumer (用於零拷貝適配器)
    pub fn create_event_ingester_pair(&mut self) -> Arc<std::sync::Mutex<dataflow::EventIngester>> {
        let config = dataflow::IngestionConfig {
            queue_capacity: self.config.ingestion.queue_capacity,
            stale_threshold_us: self.config.ingestion.stale_threshold_us,
            ..Default::default()
        };

        let (mut ingester, mut consumer) = dataflow::EventIngester::new(config);

        // 將引擎喚醒通知器掛載到攝取器與消費者
        let notify = self.wakeup_notify.clone();
        ingester.set_engine_notify(notify.clone());
        ingester.set_telemetry(Arc::clone(&self.telemetry));
        consumer.set_engine_notify(notify);

        // 註冊消費者到引擎
        self.event_consumers.push(consumer);
        self.telemetry
            .consumers_count
            .store(self.event_consumers.len() as u64, Ordering::Relaxed);

        // 返回攝取器供零拷貝適配器使用
        Arc::new(std::sync::Mutex::new(ingester))
    }

    /// 註冊策略
    pub fn register_strategy<S: Strategy + 'static>(&mut self, s: S) {
        // 在註冊策略時記錄其實例 ID（而不是類型名稱）
        let instance_id = self.extract_strategy_instance_id(&s);
        self.register_strategy_clock(s.clock_interval_micros());
        self.strategy_instance_ids.push(instance_id);
        self.strategies.push(Box::new(s));
        self.telemetry
            .strategies_count
            .store(self.strategies.len() as u64, Ordering::Relaxed);
    }

    pub fn register_strategy_boxed(&mut self, s: Box<dyn Strategy>) {
        // 在註冊策略時記錄其實例 ID（而不是類型名稱）
        let instance_id = self.extract_strategy_instance_id(s.as_ref());
        self.register_strategy_clock(s.clock_interval_micros());
        self.strategy_instance_ids.push(instance_id);
        self.strategies.push(s);
        self.telemetry
            .strategies_count
            .store(self.strategies.len() as u64, Ordering::Relaxed);
    }

    fn register_strategy_clock(&mut self, interval_us: Option<u64>) {
        let Some(interval_us) = interval_us.filter(|interval| *interval > 0) else {
            return;
        };
        self.strategy_clock_quantum_us = Some(
            self.strategy_clock_quantum_us
                .map_or(interval_us, |current| gcd(current, interval_us)),
        );
        self.next_strategy_clock_us = None;
    }

    fn queue_due_strategy_clock(&mut self, now: Timestamp) {
        let Some(quantum) = self.strategy_clock_quantum_us else {
            return;
        };
        let next = *self.next_strategy_clock_us.get_or_insert_with(|| {
            let floor = now - now % quantum;
            if now.is_multiple_of(quantum) {
                now
            } else {
                floor.saturating_add(quantum)
            }
        });
        if now < next {
            return;
        }

        let scheduled_at = now - now % quantum;
        if scheduled_at > next {
            self.stats.data_integrity_gaps = self.stats.data_integrity_gaps.saturating_add(1);
            self.telemetry
                .counters
                .data_integrity_gaps
                .fetch_add(1, Ordering::Relaxed);
            self.pause_trading();
        }
        self.next_strategy_clock_us = Some(scheduled_at.saturating_add(quantum));
        let insert_at = self
            .pending_market_events
            .iter()
            .position(|pending| pending.received_at > scheduled_at)
            .unwrap_or(self.pending_market_events.len());
        self.pending_market_events.insert(
            insert_at,
            PendingMarketEvent {
                input: PendingStrategyInput::Clock(scheduled_at),
                received_at: now,
                capture_boundary: hft_core::LatencyCaptureBoundary::Unspecified,
                book: None,
                canonical_book: None,
            },
        );
    }

    pub fn strategy_instance_ids(&self) -> Vec<String> {
        self.strategy_instance_ids.clone()
    }

    /// 通过策略 ID 获取策略的不可变引用
    #[allow(clippy::borrowed_box)]
    pub fn get_strategy_by_id(&self, strategy_id: &str) -> Option<&Box<dyn Strategy>> {
        let index = self
            .strategy_instance_ids
            .iter()
            .position(|id| id == strategy_id)?;
        self.strategies.get(index)
    }

    /// 通过策略 ID 获取策略的可变引用
    #[allow(clippy::borrowed_box)]
    pub fn get_strategy_mut_by_id(&mut self, strategy_id: &str) -> Option<&mut Box<dyn Strategy>> {
        let index = self
            .strategy_instance_ids
            .iter()
            .position(|id| id == strategy_id)?;
        self.strategies.get_mut(index)
    }

    /// 设置策略启用/禁用状态
    pub fn set_strategy_enabled(&mut self, strategy_id: &str, enabled: bool) -> HftResult<()> {
        let index = self
            .strategy_instance_ids
            .iter()
            .position(|id| id == strategy_id)
            .ok_or_else(|| HftError::Config(format!("策略 {} 不存在", strategy_id)))?;

        if enabled {
            // 从禁用列表中移除
            self.disabled_strategy_indices.remove(&index);
        } else {
            // 添加到禁用列表
            self.disabled_strategy_indices.insert(index);
        }

        Ok(())
    }

    pub fn replace_strategy(
        &mut self,
        index: usize,
        mut strategy: Box<dyn Strategy>,
    ) -> HftResult<()> {
        if index >= self.strategies.len() {
            return Err(HftError::Config(format!(
                "策略索引超出範圍: {} (總數 {})",
                index,
                self.strategies.len()
            )));
        }

        strategy.initialize()?;
        let instance_id = self.extract_strategy_instance_id(strategy.as_ref());

        if let Some(old) = self.strategies.get_mut(index) {
            let _ = old.shutdown();
        }

        self.strategies[index] = strategy;
        self.strategy_instance_ids[index] = instance_id;
        Ok(())
    }

    /// 提取策略實例 ID（用於事件過濾映射）：優先使用 Strategy::id()
    fn extract_strategy_instance_id<S: Strategy + ?Sized>(&self, strategy: &S) -> String {
        strategy.id().to_string()
    }

    /// 註冊風控管理器
    pub fn register_risk_manager<R: ports::RiskManager + 'static>(&mut self, r: R) {
        self.risk_manager = Some(Box::new(r));
    }

    pub fn register_risk_manager_boxed(&mut self, r: Box<dyn ports::RiskManager>) {
        self.risk_manager = Some(r);
    }

    /// 註冊執行客戶端
    pub fn register_execution_client<E: ExecutionClient + 'static>(&mut self, e: E) {
        self.execution_clients.push(Box::new(e));
        self.telemetry
            .execution_clients_count
            .store(self.execution_clients.len() as u64, Ordering::Relaxed);
    }

    pub fn register_execution_client_boxed(&mut self, e: Box<dyn ExecutionClient>) {
        self.execution_clients.push(e);
        self.telemetry
            .execution_clients_count
            .store(self.execution_clients.len() as u64, Ordering::Relaxed);
    }

    /// 獲取當前市場視圖快照
    pub fn get_market_view(&self) -> Arc<MarketView> {
        self.market_snapshots.load()
    }

    /// 獲取當前帳戶視圖快照
    pub fn get_account_view(&self) -> Arc<AccountView> {
        self.account_snapshots.load()
    }

    /// 獲取風控指標
    pub fn get_risk_metrics(&self) -> Option<ports::RiskMetrics> {
        self.risk_manager.as_ref().map(|rm| rm.risk_metrics())
    }

    /// 動態更新風控配置
    pub fn update_risk_config(&mut self, update: ports::RiskConfigUpdate) -> Result<(), HftError> {
        if let Some(rm) = &mut self.risk_manager {
            rm.update_config(update)
        } else {
            Err(HftError::Config("未註冊風控管理器".to_string()))
        }
    }

    /// 獲取當前風控配置快照
    pub fn get_risk_config_snapshot(&self) -> Option<ports::RiskConfigSnapshot> {
        self.risk_manager
            .as_ref()
            .map(|rm| rm.get_config_snapshot())
    }

    /// 獲取市場快照讀取者
    pub fn market_reader(&self) -> Arc<dyn snapshot::SnapshotReader<MarketView>> {
        self.market_snapshots.reader()
    }

    /// 獲取帳戶快照讀取者
    pub fn account_reader(&self) -> Arc<dyn snapshot::SnapshotReader<AccountView>> {
        self.account_snapshots.reader()
    }

    pub fn runtime_truth_reader(&self) -> Arc<dyn snapshot::SnapshotReader<RuntimeTruthStatus>> {
        self.runtime_truth_snapshots.reader()
    }

    pub(crate) fn publish_runtime_truth_status(&mut self, status: RuntimeTruthStatus) {
        self.runtime_truth_snapshots.store(Arc::new(status));
    }

    /// 提交訂單意圖到執行隊列（用於 dry-run 測試）
    pub fn submit_order_intent(&mut self, intent: ports::OrderIntent) -> Result<(), HftError> {
        self.ensure_accepting_new_intents()?;
        let now = now_micros();
        let mut lifecycle = ports::OrderIntentLifecycle::new(now, Timestamp::MAX);
        lifecycle.timing.intent_emitted_mono_us = Some(monotonic_micros());
        self.apply_intent_execution_limits(&mut lifecycle);
        let account_id = self.account_for_strategy(&intent.strategy_id);
        let mut envelope = ports::OrderIntentEnvelope::new(intent, lifecycle);
        envelope.price_reference = self
            .market_snapshots
            .load()
            .execution_price_reference(&envelope.intent);
        if let Some(account_id) = account_id {
            envelope = envelope.with_account_id(account_id);
        }
        self.validate_intent_queue_gate(&envelope, now, None)
            .map_err(|reason| {
                HftError::Risk(format!("intent execution limit rejected order: {reason:?}"))
            })?;
        let envelope = self
            .review_risk_envelopes(vec![envelope])?
            .pop()
            .ok_or_else(|| HftError::Risk("risk review rejected order intent".into()))?;
        self.enqueue_reserved_intent(envelope, now, None)
    }

    /// 提交帶生命週期的訂單意圖到執行隊列。
    ///
    /// 用於 live/paper/shadow 路徑在進入 execution worker 前拒絕過期或過時意圖。
    pub fn submit_order_intent_envelope(
        &mut self,
        mut envelope: ports::OrderIntentEnvelope,
        now: hft_core::Timestamp,
        latest_book_seq: Option<u64>,
    ) -> Result<(), HftError> {
        self.ensure_accepting_intent(envelope.lifecycle.reduce_only)?;
        self.apply_intent_execution_limits(&mut envelope.lifecycle);
        // Supplied reference fields are not runtime authority, including process-local callers.
        envelope.price_reference = self
            .market_snapshots
            .load()
            .execution_price_reference(&envelope.intent);
        let price_protection = self.price_protection_for(&envelope.intent);
        if price_protection == ports::ExecutionPriceProtection::CanonicalBook
            && envelope.source_book_identity.is_none()
            && envelope.lifecycle.source_book_seq.is_some()
        {
            envelope.source_book_identity = envelope
                .intent
                .target_venue
                .map(|venue| VenueSymbol::new(venue, envelope.intent.symbol.clone()));
        }
        self.validate_intent_queue_gate(&envelope, now, latest_book_seq)
            .map_err(|reason| {
                HftError::Execution(format!("intent lifecycle rejected: {reason:?}"))
            })?;
        let envelope = self
            .review_risk_envelopes(vec![envelope])?
            .pop()
            .ok_or_else(|| HftError::Risk("risk review rejected order intent".into()))?;
        self.enqueue_reserved_intent(envelope, now, latest_book_seq)
    }

    fn validate_intent_queue_gate(
        &self,
        envelope: &ports::OrderIntentEnvelope,
        now: Timestamp,
        latest_book_seq: Option<u64>,
    ) -> Result<(), ports::OrderIntentRejectReason> {
        match self.price_protection_for(&envelope.intent) {
            ports::ExecutionPriceProtection::CanonicalBook => {
                envelope.validate_canonical_book_pre_execution(now, latest_book_seq)
            }
            ports::ExecutionPriceProtection::VenueQuote => {
                envelope.validate_pre_execution(now, latest_book_seq)
            }
        }
    }

    fn review_risk_envelopes(
        &mut self,
        envelopes: Vec<ports::OrderIntentEnvelope>,
    ) -> HftResult<Vec<ports::OrderIntentEnvelope>> {
        if self.risk_manager.is_none() {
            return Ok(envelopes);
        }
        if self.order_manager.is_none() || self.portfolio_manager.is_none() {
            return Err(HftError::Risk(
                "risk admission requires canonical OMS and Portfolio owners".into(),
            ));
        }
        let account = self.get_account_view();
        let mut risk_view = match self
            .risk_reservations
            .view(&account, self.order_manager.as_deref())
        {
            Ok(view) => view,
            Err(error) => {
                self.risk_reservations.require_recovery();
                self.pause_trading();
                return Err(error);
            }
        };
        let mut prepared = Vec::with_capacity(envelopes.len());
        let mut market_prices: Option<FxHashMap<String, (Option<Price>, Price)>> = None;
        // Market execution keeps its actual arrival reference; risk reviews the admitted
        // worst-case price instead. Never value a market reservation from a later quote.
        for mut envelope in envelopes {
            let valuation = match risk_reservations::Valuation::from_envelope(&envelope) {
                Ok(valuation) => valuation,
                Err(error) => {
                    warn!(%error, "unpriceable pending order risk rejected");
                    continue;
                }
            };
            if envelope.intent.order_type == OrderType::Market {
                let bound = valuation.risk_price();
                let tick = envelope
                    .intent
                    .target_venue
                    .and_then(|venue| self.venue_specs.get(&venue))
                    .or_else(|| self.venue_specs.values().next())
                    .map(|spec| spec.tick_size.0)
                    .filter(|tick| *tick > Decimal::ZERO);
                let price = match tick {
                    Some(tick) => bound
                        .0
                        .checked_div(tick)
                        .map(|value| value.ceil())
                        .and_then(|value| value.checked_mul(tick)),
                    None => Some(bound.0),
                };
                let Some(price) = price else {
                    continue;
                };
                let original_price = envelope.intent.price;
                envelope.intent.price = Some(Price(price));
                market_prices
                    .get_or_insert_with(FxHashMap::default)
                    .insert(envelope.client_order_id.clone(), (original_price, bound));
            }
            prepared.push(envelope);
        }
        if prepared.is_empty() {
            return Ok(Vec::new());
        }
        let reviewed = self
            .risk_manager
            .as_mut()
            .expect("risk manager checked")
            .review_envelopes_with_venue_specs(
                prepared,
                ports::RiskReviewContext {
                    account: &account,
                    exposure: &risk_view.account,
                    pending_exposure: &risk_view.pending,
                },
                &self.venue_specs,
            );
        let mut accepted = Vec::with_capacity(reviewed.len());
        for mut envelope in reviewed {
            if !ports::intent_has_required_tokenized_compliance(&envelope.intent) {
                continue;
            }
            if let Some((price, bound)) = market_prices
                .as_ref()
                .and_then(|map| map.get(&envelope.client_order_id).copied())
            {
                if envelope
                    .intent
                    .price
                    .is_none_or(|reviewed_price| reviewed_price.0 < bound.0)
                {
                    continue;
                }
                envelope.intent.price = price;
            }
            // Approved opposite orders remain gross risk until execution proves their fills.
            risk_reservations::Valuation::from_envelope(&envelope)?.add_to_view(&mut risk_view)?;
            accepted.push(envelope);
        }
        Ok(accepted)
    }

    fn enqueue_reserved_intent(
        &mut self,
        envelope: ports::OrderIntentEnvelope,
        now: Timestamp,
        latest_book_seq: Option<u64>,
    ) -> HftResult<()> {
        self.ensure_accepting_intent(envelope.lifecycle.reduce_only)?;
        let price_protection = self.price_protection_for(&envelope.intent);
        let valuation = risk_reservations::Valuation::from_envelope(&envelope)?;
        let client_id = envelope.client_order_id.clone();
        let queues = self
            .execution_queues
            .as_mut()
            .ok_or_else(|| HftError::Execution("execution queues are not initialized".into()))?;
        self.risk_reservations.reserve(valuation)?;
        let result = queues.send_lifecycle_intent_with_price_protection(
            envelope,
            now,
            latest_book_seq,
            price_protection,
        );
        if result.is_err() {
            self.risk_reservations.remove_unsent(&client_id);
        }
        result.map_err(|error| match error {
            execution_queues::LifecycleIntentSubmitError::LifecycleRejected { reason, .. } => {
                HftError::Risk(format!("intent lifecycle rejected: {reason:?}"))
            }
            execution_queues::LifecycleIntentSubmitError::QueueFull { .. } => {
                HftError::Execution("execution intent queue is full".into())
            }
        })
    }

    fn current_max_queue_utilization(&self) -> f64 {
        let mut max_util = 0.0_f64;
        for consumer in &self.event_consumers {
            max_util = max_util.max(consumer.utilization());
        }
        if let Some(exec_queues) = &self.execution_queues {
            max_util = max_util
                .max(exec_queues.intent_queue_utilization())
                .max(exec_queues.event_queue_utilization());
        }
        max_util
    }

    /// 單次事件循環
    pub fn tick(&mut self) -> Result<EngineTickResult, HftError> {
        self.stats.cycle_count += 1;
        self.telemetry
            .counters
            .cycle_count
            .fetch_add(1, Ordering::Relaxed);
        let mut result = EngineTickResult::default();

        // 只在前 100 個循環和有事件時記錄
        if self.stats.cycle_count <= 100 || self.stats.cycle_count.is_multiple_of(1000) {
            debug!("引擎 tick #{}", self.stats.cycle_count);
        }

        // 階段 1: 消費市場事件
        let mut total_events = 0;
        let mut should_flip = false;

        for (idx, consumer) in self.event_consumers.iter_mut().enumerate() {
            let mut consumer_events = 0;
            let remaining = self
                .config
                .max_events_per_cycle
                .saturating_sub(total_events);
            self.aggregation_engine
                .set_trade_bar_mode(consumer.trade_stream_mode());
            let consumer_should_flip = consumer.consume_events_up_to(remaining, |event| {
                consumer_events += 1;
                total_events += 1;
                result.events_processed += 1;

                let capture_boundary = event.tracker.capture_boundary;
                if capture_boundary.is_receive_latency_cohort() {
                    let ingestion_latency = now_micros().saturating_sub(event.tracker.origin_time);
                    self.latency_monitor
                        .record_latency(LatencyStage::Ingestion, ingestion_latency);
                }

                // 記錄聚合階段開始（零拷貝：直接使用隊列彈出的事件所有權）
                let mut tracked_event = event;
                tracked_event.record_stage(hft_core::latency::LatencyStage::Aggregation);
                let received_at = tracked_event.tracker.origin_time;
                self.recent_market_event_timestamp =
                    Self::receive_latency_anchor(capture_boundary, received_at);

                // 日誌降噪：逐事件日誌改為 debug 級別
                let (event_kind, symbol) = match &tracked_event.event {
                    ports::MarketEvent::Bar(bar) => ("bar", bar.symbol.as_str()),
                    ports::MarketEvent::Trade(trade) => ("trade", trade.symbol.as_str()),
                    ports::MarketEvent::Snapshot(snap) => ("snapshot", snap.symbol.as_str()),
                    ports::MarketEvent::Quote(quote) => ("quote", quote.symbol.as_str()),
                    _ => ("other", ""),
                };

                debug!(
                    cycle = self.stats.cycle_count,
                    seq = total_events,
                    consumer = idx,
                    event_kind,
                    symbol,
                    "引擎 tick 處理事件"
                );

                // 若為 Trade 事件，廣播一份給外部訂閱方（最佳努力）
                if let ports::MarketEvent::Trade(t) = &tracked_event.event {
                    if self.broadcasters.market_trade_tx.receiver_count() > 0 {
                        let _ = self.broadcasters.market_trade_tx.send(t.clone());
                    }
                }
                // 廣播原始市場事件（含 Snapshot/Update/Trade/Bar），供外部導出或監控
                if self.broadcasters.market_event_tx.receiver_count() > 0 {
                    #[allow(unused_must_use)]
                    {
                        let _ = self
                            .broadcasters
                            .market_event_tx
                            .send(tracked_event.event.clone());
                    }
                }

                // 處理事件 -> 聚合引擎
                let aggregation_start = now_micros();
                let mut aggregation_events = std::mem::take(&mut self.aggregation_events_buf);
                aggregation_events.clear();
                match self
                    .aggregation_engine
                    .handle_event_into(tracked_event.event, &mut aggregation_events)
                {
                    Ok(()) => {
                        let event_count = aggregation_events.len();
                        if event_count > 0 {
                            debug!("聚合引擎生成 {} 個事件", event_count);
                        }

                        for event in aggregation_events.drain(..) {
                            if matches!(event, ports::MarketEvent::Disconnect { .. }) {
                                self.stats.data_integrity_gaps =
                                    self.stats.data_integrity_gaps.saturating_add(1);
                                self.telemetry
                                    .counters
                                    .data_integrity_gaps
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            let canonical_l2 = matches!(
                                &event,
                                ports::MarketEvent::Snapshot(_) | ports::MarketEvent::Update(_)
                            );
                            let key = Self::event_venue_symbol(&event);
                            let book = key.as_ref().and_then(|key| {
                                self.aggregation_engine
                                    .orderbooks
                                    .get(key)
                                    .cloned()
                                    .map(|snapshot| (key.venue, snapshot))
                            });
                            let canonical_book = if canonical_l2 {
                                key.as_ref().and_then(|key| {
                                    self.aggregation_engine
                                        .canonical_top_n(key)
                                        .map(|snapshot| (key.venue, snapshot))
                                })
                            } else {
                                None
                            };
                            self.pending_market_events.push(PendingMarketEvent {
                                input: PendingStrategyInput::Market(event),
                                received_at,
                                capture_boundary,
                                book,
                                canonical_book,
                            });
                        }
                        self.aggregation_events_buf = aggregation_events;

                        // 記錄聚合階段延遲到統一監控器
                        let aggregation_latency = now_micros().saturating_sub(aggregation_start);
                        self.latency_monitor
                            .record_latency(LatencyStage::Aggregation, aggregation_latency);

                        // 記錄聚合延遲到 Prometheus
                        #[cfg(feature = "metrics")]
                        infra_metrics::MetricsRegistry::global()
                            .record_aggregation_latency(aggregation_latency as f64);

                        // 如果此輸入有新事件產生，觸發快照發佈
                        event_count > 0
                    }
                    Err(e) => {
                        self.aggregation_events_buf = aggregation_events;
                        warn!("聚合引擎處理事件失敗: {}", e);
                        false
                    }
                }
            });

            // 日誌降噪：批量統計改為 debug，只有當有事件時才記錄
            if consumer_events > 0 {
                debug!("消費者 {} 處理了 {} 個事件", idx, consumer_events);
            }

            should_flip = should_flip || consumer_should_flip;

            // 批處理限制
            if total_events >= self.config.max_events_per_cycle {
                break;
            }
        }
        if self.event_consumers.len() > 1 {
            self.event_consumers.rotate_left(1);
        }

        result.events_total = total_events;
        let tick_now = now_micros();
        if self.event_consumers.iter().all(EventConsumer::is_empty) {
            self.queue_due_strategy_clock(tick_now);
        }

        // 階段 2: 處理執行事件 (來自执行队列) - 非阻塞批量接收
        let exec_processed = self.drain_execution_reports()?;
        result.execution_events_processed = exec_processed;

        // 階段 3: 檢查是否需要發佈快照
        if should_flip
            || self.aggregation_engine.should_publish_snapshot()
            || result.execution_events_processed > 0
        {
            self.publish_market_snapshot(&mut result)?;
            self.publish_account_snapshot(&mut result)?;
        }

        // 階段 4: 策略決策 (基於最新快照)
        if !self.pending_market_events.is_empty() {
            // Note: run_strategies simplified to sync for tick() compatibility
            self.run_strategies_sync(&mut result)?;
        }

        // 🔥 降低日誌等級：只在每 100 個 tick 或有大量活動時記錄（避免洪流）
        let should_log = self.stats.cycle_count.is_multiple_of(100)
            || total_events > 100
            || result.orders_generated > 10;

        if should_log && (total_events > 0 || exec_processed > 0 || result.orders_generated > 0) {
            debug!(
                "Tick #{}: {} market events, {} exec events, {} orders, snapshot: {}",
                self.stats.cycle_count,
                total_events,
                exec_processed,
                result.orders_generated,
                result.snapshot_published
            );
        } else if total_events > 0 || exec_processed > 0 || result.orders_generated > 0 {
            // 其他活動 tick 使用 debug! 級別
            trace!(
                "Tick #{}: {} market events, {} exec events, {} orders, snapshot: {}",
                self.stats.cycle_count,
                total_events,
                exec_processed,
                result.orders_generated,
                result.snapshot_published
            );
        }

        if self.stats.cycle_count.is_multiple_of(10) || total_events > 0 || exec_processed > 0 {
            self.telemetry
                .set_queue_utilization(self.current_max_queue_utilization());
            self.telemetry.note_activity(tick_now);
        }

        // 定期同步引擎 gauges 到 Prometheus（每 100 個 tick 或有活動時）
        if self.stats.cycle_count.is_multiple_of(100) || total_events > 0 || exec_processed > 0 {
            self.sync_metrics_to_prometheus();
            self.latency_monitor.report_if_due();
        }

        Ok(result)
    }

    /// Apply one bounded batch through the canonical owners without running strategies.
    /// Startup bootstrap uses this same path for connection/synchronization markers.
    pub(crate) fn drain_execution_reports(&mut self) -> HftResult<u32> {
        let limit = self
            .execution_queues
            .as_ref()
            .map_or(0, |queues| queues.report_batch_size());
        self.drain_execution_reports_up_to(limit)
    }

    /// After the worker pause ACK, apply the already-published FIFO prefix before readback.
    /// The Engine guard keeps the consumer exclusive; new producer appends cannot extend work.
    pub(crate) fn drain_pause_readback_prefix(&mut self) -> HftResult<u32> {
        let limit = self
            .execution_queues
            .as_ref()
            .map_or(0, |queues| queues.pending_report_count());
        self.drain_execution_reports_up_to(limit)
    }

    fn drain_execution_reports_up_to(&mut self, limit: usize) -> HftResult<u32> {
        let mut processed = 0u32;
        let mut events = std::mem::take(&mut self.execution_events_buf);
        events.clear();
        if let Some(queues) = &mut self.execution_queues {
            queues.receive_reports_into(&mut events, limit);
        }
        let mut first_error = None;
        for report in &events {
            if let Err(error) = self.handle_execution_report(&report.event, report.origin) {
                self.latch_reconciliation_halt();
                first_error.get_or_insert(error);
                // Later reports may contain already-admitted fills. Apply the entire
                // bounded batch while intake stays closed, retaining the original error.
                continue;
            }
            processed += 1;
            self.stats.execution_events_processed += 1;
            self.telemetry
                .counters
                .execution_events_processed
                .fetch_add(1, Ordering::Relaxed);
        }
        // A marker may precede a failing report in the same batch. Confirm only once
        // every report has been applied, reusing the batch without another allocation.
        if first_error.is_none() && !self.reconciliation_halt {
            for report in &events {
                if let ExecutionEvent::ExecutionStreamSynchronized { stream_id, .. } = &report.event
                {
                    if let Some(queues) = &self.execution_queues {
                        queues.acknowledge_applied_execution_stream(*stream_id);
                    }
                }
            }
        }
        events.clear();
        self.execution_events_buf = events;
        // tick() returns early on an error. Publish successfully applied accounting now
        // so independent reconciliation cannot read a snapshot from before this batch.
        if processed > 0 {
            if let Some(manager) = &self.portfolio_manager {
                self.account_snapshots.store(manager.reader().load());
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(processed),
        }
    }

    // 注意：执行客户端连接和流准备现在由 ExecutionWorker 处理

    /// 發佈市場快照（增量版本）
    fn publish_market_snapshot(&mut self, result: &mut EngineTickResult) -> Result<(), HftError> {
        // 检查是否需要发布快照
        if !self.aggregation_engine.should_publish_snapshot() {
            return Ok(()); // 没有变化，跳过发布
        }

        let market_view = self.aggregation_engine.build_market_view();

        // The portfolio ledger is symbol-only. Refuse to choose one venue's price when the
        // same symbol is simultaneously present on multiple venues; updating the ledger in
        // that state would silently mix Spot and USD-M mark-to-market values.
        let market_prices = if self.portfolio_manager.is_some() {
            match Self::portfolio_market_prices(&market_view) {
                Ok(prices) => prices,
                Err(error) => {
                    self.stats.snapshot_publish_failed =
                        self.stats.snapshot_publish_failed.saturating_add(1);
                    self.telemetry
                        .counters
                        .snapshot_publish_failed
                        .fetch_add(1, Ordering::Relaxed);
                    self.set_trading_mode(TradingMode::Paused);
                    return Err(error);
                }
            }
        } else {
            HashMap::new()
        };
        if !market_prices.is_empty() {
            if let Some(pm) = &mut self.portfolio_manager {
                pm.update_market_prices(&market_prices);
            }
        }

        // 發佈快照
        self.market_snapshots.store(Arc::new(market_view));
        result.snapshot_published = true;
        result.snapshot_sequence += 1;
        self.telemetry
            .counters
            .snapshot_flips
            .fetch_add(1, Ordering::Relaxed);
        self.telemetry
            .counters
            .snapshot_version
            .store(self.aggregation_engine.snapshot_version, Ordering::Relaxed);
        // P3: 指標 - 快照翻轉與版本
        #[cfg(feature = "metrics")]
        {
            infra_metrics::MetricsRegistry::global().inc_snapshot_flips();
            infra_metrics::MetricsRegistry::global()
                .update_snapshot_version(self.aggregation_engine.snapshot_version);
        }

        // 标记快照已发布，清除变更标记
        self.aggregation_engine.mark_snapshot_published();

        debug!(
            "發佈增量市場快照 #{} (版本 {})",
            result.snapshot_sequence, self.aggregation_engine.snapshot_version
        );
        Ok(())
    }

    fn portfolio_market_prices(market_view: &MarketView) -> HftResult<HashMap<Symbol, Price>> {
        let mut venues_by_symbol = HashMap::<Symbol, VenueId>::new();
        let mut market_prices = HashMap::with_capacity(market_view.orderbooks.len());
        for venue_symbol in market_view.orderbooks.keys() {
            if let Some(previous_venue) =
                venues_by_symbol.insert(venue_symbol.symbol.clone(), venue_symbol.venue)
            {
                if previous_venue != venue_symbol.venue {
                    return Err(HftError::Execution(format!(
                        "portfolio mark-to-market collision for {} across venues {} and {}",
                        venue_symbol.symbol, previous_venue, venue_symbol.venue
                    )));
                }
            }
            if let Some(mid_price) = market_view.get_mid_price_for_venue(venue_symbol) {
                market_prices.insert(venue_symbol.symbol.clone(), mid_price);
            }
        }
        Ok(market_prices)
    }

    /// 發佈帳戶快照
    fn publish_account_snapshot(&mut self, result: &mut EngineTickResult) -> Result<(), HftError> {
        // Portfolio 內部已經自動更新快照，我們只需要獲取最新的
        if let Some(pm) = &self.portfolio_manager {
            let account_view = pm.reader().load();
            self.account_snapshots.store(account_view);
        }

        debug!("發佈帳戶快照 #{}", result.snapshot_sequence);
        Ok(())
    }

    fn quarantine_execution_event(
        &mut self,
        event: &ExecutionEvent,
        order_id: &hft_core::OrderId,
        reason: String,
    ) -> Result<(), HftError> {
        self.latch_reconciliation_halt();
        if let Some(manager) = &mut self.order_manager {
            let mut checkpoint = manager.export_checkpoint();
            checkpoint
                .reconciliation_exceptions
                .push(ports::ReconciliationException {
                    order_id: Some(order_id.clone()),
                    reason,
                    event: Some(event.clone()),
                });
            manager
                .import_checkpoint(checkpoint)
                .map_err(HftError::Execution)?;
        }
        Ok(())
    }

    /// 處理單個執行事件
    fn handle_execution_event(&mut self, event: &ExecutionEvent) -> Result<(), HftError> {
        self.handle_execution_report(
            event,
            execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
        )
    }

    fn handle_execution_report(
        &mut self,
        event: &ExecutionEvent,
        origin: execution_queues::ExecutionReportOrigin,
    ) -> Result<(), HftError> {
        let admitted_inflight = matches!(event,
            ExecutionEvent::OrderNew { client_order_id: Some(client_id), .. }
                if self.risk_reservations.has_queued_client(client_id));
        if self.reconciliation_halt
            && matches!(event, ExecutionEvent::OrderNew { .. })
            && !admitted_inflight
        {
            return Err(HftError::Execution(
                "canonical execution state is halted pending independent reconciliation; new orders are blocked"
                    .to_string(),
            ));
        }
        debug!("處理執行事件: {:?}", event);
        let accounting_key = match event {
            ExecutionEvent::Fill {
                order_id, fill_id, ..
            } if !fill_id.is_empty() => Some((order_id.clone(), format!("fill:{fill_id}"))),
            ExecutionEvent::FeeCharged {
                order_id, fill_id, ..
            } if !fill_id.is_empty() => Some((order_id.clone(), format!("fee:{fill_id}"))),
            _ => None,
        };
        if accounting_key
            .as_ref()
            .is_some_and(|key| self.applied_accounting_event_ids.contains(key))
        {
            debug!("忽略重放的成交/費用會計事件: {:?}", event);
            return Ok(());
        }
        if let Err(error) = self.risk_reservations.validate_new(event) {
            self.latch_reconciliation_halt();
            return Err(error);
        }
        let queued_rejection = origin == execution_queues::ExecutionReportOrigin::UnsubmittedIntent
            && matches!(event, ExecutionEvent::OrderReject { .. });
        let has_order = match event {
            ExecutionEvent::OrderReject { order_id, .. } => self
                .order_manager
                .as_ref()
                .is_some_and(|manager| manager.order_risk_view(order_id).is_some()),
            _ => false,
        };
        if let ExecutionEvent::OrderReject { order_id, .. } = event {
            if !queued_rejection
                && has_order
                && self.risk_reservations.has_queued_client(&order_id.0)
            {
                // The legacy reject payload has no namespace discriminator. Preserve both
                // owners until independent evidence identifies which order was rejected.
                return self.quarantine_execution_event(
                    event,
                    order_id,
                    "rejection identity matches both a queued client and a canonical venue order"
                        .into(),
                );
            }
        }
        // 0. 先處理 OrderNew：註冊訂單元資料（供 Portfolio/OMS 使用）
        if let ExecutionEvent::OrderNew {
            order_id,
            client_order_id,
            symbol,
            side,
            quantity,
            timestamp,
            venue,
            strategy_id,
            account_id: event_account_id,
            requested_price,
            ..
        } = event
        {
            let mapped_account_id = self.order_account_map.get(order_id).cloned();
            let account_id = match (event_account_id.clone(), mapped_account_id) {
                (Some(event_account_id), Some(mapped_account_id))
                    if event_account_id != mapped_account_id =>
                {
                    return Err(HftError::Execution(format!(
                        "order {} changed canonical account identity from {} to {}",
                        order_id.0, mapped_account_id.0, event_account_id.0
                    )));
                }
                (Some(account_id), _) | (None, Some(account_id)) => account_id,
                (None, None) => {
                    return self.quarantine_execution_event(
                        event,
                        order_id,
                        "OrderNew lacks a canonical account identity".into(),
                    );
                }
            };
            // 註冊到 OMS 與 Portfolio（供後續 Fill 計算倉位/PnL）
            let oms_targeted_rollback = self
                .order_manager
                .as_ref()
                .is_some_and(|om| om.supports_targeted_rollback());
            let prior_oms_order_limit = if oms_targeted_rollback {
                self.order_manager
                    .as_ref()
                    .and_then(|om| om.order_risk_view(order_id).map(|v| v.limit_price))
            } else {
                None
            };
            let oms_registration_checkpoint = if oms_targeted_rollback {
                None
            } else {
                self.order_manager.as_ref().map(|om| om.export_checkpoint())
            };
            if let Some(om) = &mut self.order_manager {
                let accepted = om.register_order(ports::RegisterOrderParams {
                    order_id: order_id.clone(),
                    client_order_id: client_order_id.clone(),
                    account_id: Some(account_id.clone()),
                    symbol: symbol.clone(),
                    side: *side,
                    qty: *quantity,
                    venue: *venue,
                    strategy_id: Some(strategy_id.clone()),
                });
                if !accepted {
                    return Err(HftError::Execution(format!(
                        "canonical OMS refused OrderNew registration for {}",
                        order_id.0
                    )));
                }
                if let Some(limit_price) = requested_price {
                    if !om.set_limit_price(order_id, *limit_price) {
                        return Err(HftError::Execution(format!(
                            "canonical OMS refused OrderNew limit price for {}",
                            order_id.0
                        )));
                    }
                }
            }
            self.order_account_map.insert(order_id.clone(), account_id);
            if let Some(pm) = &mut self.portfolio_manager {
                if !pm.register_order(order_id.clone(), symbol.clone(), *side) {
                    if let Some(om) = &mut self.order_manager {
                        if oms_targeted_rollback {
                            let existed_before = prior_oms_order_limit.is_some();
                            let prev_limit = prior_oms_order_limit.flatten();
                            let _ = om.rollback_order_registration(
                                order_id,
                                prev_limit,
                                existed_before,
                            );
                        } else if let Some(checkpoint) = oms_registration_checkpoint {
                            let _ = om.import_checkpoint(checkpoint);
                        }
                    }
                    self.order_account_map.remove(order_id);
                    return Err(HftError::Execution(format!(
                        "canonical Portfolio refused OrderNew registration for {}",
                        order_id.0
                    )));
                }
            }
            self.stats.orders_submitted = self.stats.orders_submitted.saturating_add(1);
            self.telemetry
                .counters
                .orders_submitted
                .fetch_add(1, Ordering::Relaxed);
            if let Some(tx) = &mut self.telemetry_event_tx {
                tx.try_push(TelemetryEventRecord::OrderSubmitted {
                    timestamp_us: *timestamp,
                    order_id: order_id.0.clone(),
                    symbol: symbol.as_str().to_string(),
                    venue: venue.map(|v| v.to_string()),
                    strategy_id: strategy_id.clone(),
                    side: format!("{side:?}"),
                    quantity: quantity.0.to_string(),
                    price: requested_price.map(|p| p.0.to_string()),
                });
            }
            #[cfg(feature = "metrics")]
            infra_metrics::MetricsRegistry::global().inc_orders_submitted();
            self.order_submit_ts.insert(order_id.clone(), *timestamp);
            debug!(
                order_id = %order_id.0,
                sym = %symbol.as_str(),
                side = ?side,
                qty = %quantity.0,
                "已註冊新訂單到 OMS/Portfolio"
            );
        }

        // Validate against the canonical quantities before applying the venue's modification.
        // The reported state is still applied to OMS, then any unapproved increase latches intake.
        let modification_risk_error = if let ExecutionEvent::OrderModified {
            order_id,
            new_quantity,
            new_price,
            ..
        } = event
        {
            self.order_manager
                .as_ref()
                .and_then(|manager| manager.order_risk_view(order_id))
                .ok_or_else(|| {
                    HftError::Risk("modified order lacks canonical admission identity".into())
                })
                .and_then(|order| {
                    self.risk_reservations
                        .validate_replace(order, *new_quantity, *new_price)
                })
                .err()
        } else {
            None
        };
        let accounting_order_id = match event {
            ExecutionEvent::Fill { order_id, .. } | ExecutionEvent::FeeCharged { order_id, .. } => {
                Some(order_id)
            }
            _ => None,
        };
        let accounting_event = accounting_order_id.is_some();
        let oms_targeted_rollback = accounting_event
            && self
                .order_manager
                .as_ref()
                .is_some_and(|om| om.supports_targeted_rollback());
        let oms_targeted_snapshot = if oms_targeted_rollback {
            accounting_order_id.and_then(|oid| {
                self.order_manager
                    .as_ref()
                    .and_then(|om| om.snapshot_order_for_rollback(oid))
            })
        } else {
            None
        };
        let oms_checkpoint = if accounting_event && !oms_targeted_rollback {
            self.order_manager.as_ref().map(|om| om.export_checkpoint())
        } else {
            None
        };
        let oms_exception_count = self
            .order_manager
            .as_ref()
            .map(|om| om.reconciliation_exception_count())
            .unwrap_or_default();
        let portfolio_atomic_validation = accounting_event
            && self
                .portfolio_manager
                .as_ref()
                .is_some_and(|pm| pm.supports_atomic_accounting_validation());
        let portfolio_checkpoint = if accounting_event && !portfolio_atomic_validation {
            self.portfolio_manager.as_ref().map(|pm| pm.export_state())
        } else {
            None
        };
        let portfolio_exception_count = if let Some(state) = portfolio_checkpoint.as_ref() {
            state.reconciliation_exceptions.len()
        } else {
            self.portfolio_manager
                .as_ref()
                .map(|pm| pm.reconciliation_exception_count())
                .unwrap_or_default()
        };

        // 1. 更新 OMS 狀態機
        // A rejected queued intent was never submitted. It has no OMS order to mutate.
        let order_update = if queued_rejection {
            None
        } else {
            self.order_manager
                .as_mut()
                .and_then(|om| om.on_execution_event(event))
        };
        if accounting_event
            && self
                .order_manager
                .as_ref()
                .is_some_and(|om| om.reconciliation_exception_count() > oms_exception_count)
        {
            if let Some(om) = &mut self.order_manager {
                if let (Some(oid), Some((rec, contract))) =
                    (accounting_order_id, oms_targeted_snapshot)
                {
                    if !om.restore_order_from_rollback(oid, rec, contract) {
                        error!("canonical OMS targeted rollback failed");
                    }
                } else if let Some(mut checkpoint) = oms_checkpoint {
                    let evidence = om.export_checkpoint().reconciliation_exceptions;
                    checkpoint
                        .reconciliation_exceptions
                        .extend(evidence.into_iter().skip(oms_exception_count));
                    if let Err(reason) = om.import_checkpoint(checkpoint) {
                        error!("canonical OMS rollback failed: {}", reason);
                    }
                }
            }
            self.latch_reconciliation_halt();
            return Err(HftError::Execution(
                "canonical OMS retained an execution event for reconciliation; portfolio was not updated"
                    .to_string(),
            ));
        }
        if !accounting_event
            && self
                .order_manager
                .as_ref()
                .is_some_and(|om| om.reconciliation_exception_count() > oms_exception_count)
        {
            // Quarantined reports are evidence, not accepted lifecycle notifications.
            // Return only from this event; the bounded batch still applies later valid fills.
            self.latch_reconciliation_halt();
            return Ok(());
        }
        // An unsent rejection has no submitted order to mutate in either canonical owner.
        let prev_realized_pnl = self
            .portfolio_manager
            .as_ref()
            .filter(|_| !queued_rejection)
            .map(|pm| pm.reader().load().realized_pnl);
        if let Some(pm) = self
            .portfolio_manager
            .as_mut()
            .filter(|_| !queued_rejection)
        {
            pm.on_execution_event(event);
            let portfolio_had_exception = if !accounting_event {
                false
            } else if portfolio_atomic_validation {
                pm.reconciliation_exception_count() > portfolio_exception_count
            } else {
                pm.export_state().reconciliation_exceptions.len() > portfolio_exception_count
            };
            if portfolio_had_exception {
                if let Some(om) = &mut self.order_manager {
                    if let (Some(oid), Some((rec, contract))) =
                        (accounting_order_id, oms_targeted_snapshot)
                    {
                        if !om.restore_order_from_rollback(oid, rec, contract) {
                            error!("canonical OMS targeted rollback failed");
                        }
                    } else if let Some(mut checkpoint) = oms_checkpoint {
                        let evidence = om.export_checkpoint().reconciliation_exceptions;
                        checkpoint
                            .reconciliation_exceptions
                            .extend(evidence.into_iter().skip(oms_exception_count));
                        if let Err(reason) = om.import_checkpoint(checkpoint) {
                            error!("canonical OMS rollback failed: {}", reason);
                        }
                    }
                }
                if let Some(mut checkpoint) = portfolio_checkpoint {
                    let evidence = pm.export_state().reconciliation_exceptions;
                    checkpoint
                        .reconciliation_exceptions
                        .extend(evidence.into_iter().skip(portfolio_exception_count));
                    // The evidence append changes the trusted checkpoint
                    // material; the canonical Portfolio recomputes its digest
                    // on the next export after this verified restore.
                    checkpoint.canonical_state_digest = None;
                    if let Err(reason) = pm.try_import_state(checkpoint) {
                        error!("canonical Portfolio rollback failed: {}", reason);
                    }
                }
                self.latch_reconciliation_halt();
                return Err(HftError::Execution(
                    "canonical portfolio retained an execution event for reconciliation; OMS was rolled back"
                        .to_string(),
                ));
            }
        }

        if let Some(error) = modification_risk_error {
            warn!(%error, "venue order modification exceeded its admitted risk; reconciliation required");
            if let ExecutionEvent::OrderModified { order_id, .. } = event {
                self.quarantine_execution_event(event, order_id, error.to_string())?;
            }
        } else if self
            .order_manager
            .as_ref()
            .is_some_and(|manager| manager.reconciliation_exception_count() > oms_exception_count)
        {
            self.latch_reconciliation_halt();
        }

        // Downstream lifecycle effects become visible only after Portfolio
        // acceptance. This keeps a rejected/rolled-back fill from emitting a
        // false completion, metric, or broadcast.
        let risk_order_id = match event {
            ExecutionEvent::OrderNew { order_id, .. }
            | ExecutionEvent::Fill { order_id, .. }
            | ExecutionEvent::OrderReject { order_id, .. }
            | ExecutionEvent::OrderCanceled { order_id, .. }
            | ExecutionEvent::OrderModified { order_id, .. } => Some(order_id),
            _ => None,
        };
        let risk_order = risk_order_id.and_then(|id| {
            self.order_manager
                .as_ref()
                .and_then(|manager| manager.order_risk_view(id))
        });
        self.risk_reservations.observe(
            event,
            risk_order,
            &self.final_cancel_venues,
            queued_rejection,
        );
        if !self.risk_reservations.is_ready() {
            self.pause_trading();
        }
        if matches!(
            event,
            ExecutionEvent::OrderCanceled { .. }
                | ExecutionEvent::OrderReject { .. }
                | ExecutionEvent::Fill { .. }
        ) {
            let pruned = self.order_manager.as_mut().map_or_else(Vec::new, |om| {
                if om.terminal_order_count() > OMS_MAX_RETAINED_TERMINAL_ORDERS {
                    let reservations = &self.risk_reservations;
                    om.prune_terminal_orders_excluding(OMS_MAX_RETAINED_TERMINAL_ORDERS, &|id| {
                        reservations.tracks_order(id)
                    })
                } else {
                    Vec::new()
                }
            });
            for oid in pruned {
                self.order_submit_ts.remove(&oid);
                self.order_account_map.remove(&oid);
            }
        }
        let completed_event = order_update.and_then(|order_update| {
            debug!("訂單狀態更新: {:?}", order_update);
            (order_update.status == ports::OrderStatus::Filled
                && order_update.previous_status != ports::OrderStatus::Filled)
                .then(|| {
                    info!(
                        "生成 OrderCompleted 事件: order_id={}, final_price={:?}, total_filled={}",
                        order_update.order_id.0, order_update.avg_price, order_update.cum_qty.0
                    );
                    ExecutionEvent::OrderCompleted {
                        order_id: order_update.order_id,
                        final_price: order_update.avg_price.unwrap_or(hft_core::Price::zero()),
                        total_filled: order_update.cum_qty,
                        #[expect(
                            clippy::disallowed_methods,
                            reason = "engine OrderCompleted event wall-clock boundary"
                        )]
                        timestamp: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_micros() as u64,
                    }
                })
        });

        match event {
            ExecutionEvent::OrderAck {
                order_id,
                timestamp,
            } => {
                self.stats.orders_ack = self.stats.orders_ack.saturating_add(1);
                self.telemetry
                    .counters
                    .orders_ack
                    .fetch_add(1, Ordering::Relaxed);
                let ack_latency_us = self
                    .order_submit_ts
                    .get(order_id)
                    .map(|start_ts| timestamp.saturating_sub(*start_ts));
                #[cfg(feature = "metrics")]
                if let Some(lat_us) = ack_latency_us {
                    infra_metrics::MetricsRegistry::global()
                        .record_order_ack_latency(lat_us as f64);
                }
                if let Some(tx) = &mut self.telemetry_event_tx {
                    tx.try_push(TelemetryEventRecord::OrderAck {
                        timestamp_us: *timestamp,
                        order_id: order_id.0.clone(),
                        ack_latency_us,
                    });
                }
            }
            ExecutionEvent::Fill {
                order_id,
                price,
                quantity,
                timestamp,
                fill_id,
            } => {
                self.stats.orders_filled = self.stats.orders_filled.saturating_add(1);
                self.telemetry
                    .counters
                    .orders_filled
                    .fetch_add(1, Ordering::Relaxed);
                #[cfg(feature = "metrics")]
                infra_metrics::MetricsRegistry::global().inc_orders_filled();
                let fill_latency_us = self
                    .order_submit_ts
                    .get(order_id)
                    .map(|start_ts| timestamp.saturating_sub(*start_ts));
                #[cfg(feature = "metrics")]
                if let Some(lat_us) = fill_latency_us {
                    infra_metrics::MetricsRegistry::global()
                        .record_order_fill_latency(lat_us as f64);
                }
                let end_to_end_latency_us = self
                    .recent_market_event_timestamp
                    .map(|market_ts| timestamp.saturating_sub(market_ts));
                if let Some(e2e_us) = end_to_end_latency_us {
                    let end_to_end_latency = e2e_us as f64;
                    #[cfg(feature = "metrics")]
                    infra_metrics::MetricsRegistry::global()
                        .record_end_to_end_latency(end_to_end_latency);
                    debug!(
                        "訂單 {} 端到端延遲: {:.2}μs",
                        order_id.0, end_to_end_latency
                    );
                }
                if let Some(tx) = &mut self.telemetry_event_tx {
                    tx.try_push(TelemetryEventRecord::OrderFill {
                        timestamp_us: *timestamp,
                        order_id: order_id.0.clone(),
                        fill_id: fill_id.clone(),
                        price: price.0.to_string(),
                        quantity: quantity.0.to_string(),
                        fill_latency_us,
                        end_to_end_latency_us,
                    });
                }
            }
            ExecutionEvent::OrderReject {
                order_id,
                reason,
                timestamp,
            } => {
                self.stats.orders_rejected = self.stats.orders_rejected.saturating_add(1);
                self.telemetry
                    .counters
                    .orders_rejected
                    .fetch_add(1, Ordering::Relaxed);
                #[cfg(feature = "metrics")]
                infra_metrics::MetricsRegistry::global().inc_orders_rejected();
                if let Some(tx) = &mut self.telemetry_event_tx {
                    tx.try_push(TelemetryEventRecord::OrderReject {
                        timestamp_us: *timestamp,
                        order_id: order_id.0.clone(),
                        reason: reason.clone(),
                    });
                }
            }
            ExecutionEvent::OrderCanceled {
                order_id,
                timestamp,
            } => {
                self.stats.orders_canceled = self.stats.orders_canceled.saturating_add(1);
                self.telemetry
                    .counters
                    .orders_canceled
                    .fetch_add(1, Ordering::Relaxed);
                if let Some(tx) = &mut self.telemetry_event_tx {
                    tx.try_push(TelemetryEventRecord::OrderCancel {
                        timestamp_us: *timestamp,
                        order_id: order_id.0.clone(),
                    });
                }
            }
            _ => {}
        }

        if queued_rejection {
            if let ExecutionEvent::OrderReject {
                order_id,
                reason,
                timestamp,
            } = event
            {
                if let Some(risk_manager) = &mut self.risk_manager {
                    risk_manager.on_unsent_intent_rejection(reason, *timestamp);
                }
                for strategy in &mut self.strategies {
                    strategy.observe_unsent_intent_rejection(&order_id.0);
                }
            }
            // The public venue event stream uses OrderId, never an unsent client ID.
            return Ok(());
        }
        let _ = self.broadcasters.exec_event_tx.send(event.clone());

        // Commit the event deduplication key only after OMS and Portfolio have
        // both accepted the event. A retained reconciliation event can then
        // be retried after the authoritative state is repaired.
        if let Some(key) = accounting_key {
            self.applied_accounting_event_ids.insert(key);
        }

        // 4. 通知風控管理器
        let account = self.portfolio_manager.as_ref().map_or_else(
            || self.get_account_view(),
            |portfolio| portfolio.reader().load(),
        );
        if let Some(risk_manager) = &mut self.risk_manager {
            risk_manager.on_execution_event(event);
            if matches!(
                event,
                ExecutionEvent::Fill { .. }
                    | ExecutionEvent::FeeCharged { .. }
                    | ExecutionEvent::BalanceUpdate { .. }
            ) {
                let realized_pnl_delta =
                    prev_realized_pnl.map_or(Decimal::ZERO, |prev| account.realized_pnl - prev);
                let event_ts = Self::execution_event_timestamp(event);
                risk_manager.on_account_update(&account, realized_pnl_delta, event_ts);
            }
        }

        // 5. 讀取並打印最新 AccountView（驗證閉環）
        if let Some(pm) = &self.portfolio_manager {
            let av = pm.reader().load();
            debug!(
                cash = %av.cash_balance,
                pos_count = av.positions.len(),
                unrealized = %av.unrealized_pnl,
                realized = %av.realized_pnl,
                "AccountView 已更新"
            );
        }

        let mut strategy_cancels: Vec<(usize, Vec<hft_core::OrderId>)> = Vec::new();
        for (strategy_idx, strategy) in self.strategies.iter_mut().enumerate() {
            strategy.observe_execution_state(event, &account);
            let cancels = strategy.drain_cancel_requests();
            if !cancels.is_empty() {
                strategy_cancels.push((strategy_idx, cancels));
            }
        }
        for (strategy_idx, cancels) in strategy_cancels {
            self.dispatch_strategy_cancel_requests(strategy_idx, cancels);
        }

        // Emit synthesized OrderCompleted strictly AFTER the triggering Fill has been broadcast
        // and observed by attribution, risk, and strategy consumers.
        if let Some(completed_event) = completed_event {
            self.handle_execution_event(&completed_event)?;
        }

        Ok(())
    }

    // 注意：下单现在通过执行队列 + ExecutionWorker 异步处理

    // 原先的字符串型策略類型判斷過濾已移除；統一使用 Strategy::venue_scope 與策略映射

    /// 運行策略決策 (同步版本，用於 tick())
    fn run_strategies_sync(&mut self, result: &mut EngineTickResult) -> Result<(), HftError> {
        let account_view = self.get_account_view();

        // 處理所有待處理的市場事件（包括真實的 Bar 事件）
        let mut events_to_process = std::mem::take(&mut self.pending_market_events);

        for pending in &events_to_process {
            let (event, clock_timestamp) = match &pending.input {
                PendingStrategyInput::Market(event) => (Some(event), None),
                PendingStrategyInput::Clock(timestamp) => (None, Some(*timestamp)),
            };
            let exchange_timestamp = event
                .and_then(|event| self.extract_event_timestamp(event))
                .or(clock_timestamp);
            let received_at = pending.received_at;
            let capture_boundary = pending.capture_boundary;
            if event.is_some() {
                self.recent_market_event_timestamp =
                    Self::receive_latency_anchor(capture_boundary, received_at);
            }
            let mut event_tracker = LatencyTracker::from_time(received_at);

            // 日誌降噪：逐事件改為 debug 級別
            let (event_kind, symbol) = match event {
                Some(ports::MarketEvent::Bar(bar)) => ("bar", bar.symbol.as_str()),
                Some(ports::MarketEvent::Trade(trade)) => ("trade", trade.symbol.as_str()),
                Some(ports::MarketEvent::Snapshot(snap)) => ("snapshot", snap.symbol.as_str()),
                Some(ports::MarketEvent::Quote(quote)) => ("quote", quote.symbol.as_str()),
                None => ("clock", ""),
                _ => ("other", ""),
            };

            debug!(event_kind, symbol, "處理市場事件給策略");

            // 復用策略意圖工作緩衝，避免熱路徑重分配
            let mut intents_work_buf = std::mem::take(&mut self.intents_work_buf);
            intents_work_buf.clear();
            let expected_capacity = self.strategies.len().saturating_mul(4);
            if intents_work_buf.capacity() < expected_capacity {
                intents_work_buf.reserve(expected_capacity - intents_work_buf.capacity());
            }

            // 收集所有策略的意圖，並自動填充 strategy_id
            let strategy_start = now_micros();

            let l2_book = pending
                .book
                .as_ref()
                .map(|(venue, book)| ports::L2BookView {
                    symbol: &book.symbol,
                    venue: *venue,
                    timestamp: book.timestamp,
                    sequence: book.sequence,
                    bid_prices: &book.bid_prices,
                    bid_quantities: &book.bid_quantities,
                    ask_prices: &book.ask_prices,
                    ask_quantities: &book.ask_quantities,
                });
            let canonical_l2_book =
                pending
                    .canonical_book
                    .as_ref()
                    .map(|(venue, book)| ports::L2BookView {
                        symbol: &book.symbol,
                        venue: *venue,
                        timestamp: book.timestamp,
                        sequence: book.sequence,
                        bid_prices: &book.bid_prices,
                        bid_quantities: &book.bid_quantities,
                        ask_prices: &book.ask_prices,
                        ask_quantities: &book.ask_quantities,
                    });
            // 使用策略實例 ID（而不是類型名稱）進行事件過濾
            // strategy_instance_ids 與 strategies Vec 順序對應
            let strategy_account_mapping = &self.strategy_account_mapping;
            let mut delivery_feedback = Vec::new();
            let mut strategy_cancels: Vec<(usize, Vec<hft_core::OrderId>)> = Vec::new();

            for (strategy_idx, strategy) in self.strategies.iter_mut().enumerate() {
                // 跳過已禁用的策略
                if self.disabled_strategy_indices.contains(&strategy_idx) {
                    continue;
                }

                // 使用策略實例 ID（而非類型名稱）進行事件過濾
                let strategy_instance_id = self
                    .strategy_instance_ids
                    .get(strategy_idx)
                    .map(String::as_str)
                    .unwrap_or("unknown");

                // 事件範疇過濾（使用策略顯式語義）：單場策略僅處理綁定場域事件
                let mut should_process = true;
                if matches!(strategy.venue_scope(), ports::VenueScope::Single) && event.is_some() {
                    // 取得事件來源場域
                    let event_venue = match event {
                        Some(ports::MarketEvent::Snapshot(snapshot)) => snapshot.source_venue,
                        Some(ports::MarketEvent::Update(update)) => update.source_venue,
                        Some(ports::MarketEvent::Quote(quote)) => quote.source_venue,
                        Some(ports::MarketEvent::Trade(trade)) => trade.source_venue,
                        Some(ports::MarketEvent::Bar(bar)) => bar.source_venue,
                        _ => None,
                    };
                    if let Some(&expected_venue) =
                        self.strategy_venue_mapping.get(strategy_instance_id)
                    {
                        if let Some(ev_venue) = event_venue {
                            should_process = expected_venue == ev_venue;
                        }
                    }
                }
                if !should_process {
                    let (event_kind, symbol, source) = match event {
                        Some(ports::MarketEvent::Bar(bar)) => {
                            ("bar", bar.symbol.as_str(), bar.source_venue)
                        }
                        Some(ports::MarketEvent::Trade(trade)) => {
                            ("trade", trade.symbol.as_str(), trade.source_venue)
                        }
                        Some(ports::MarketEvent::Snapshot(snap)) => {
                            ("snapshot", snap.symbol.as_str(), snap.source_venue)
                        }
                        Some(ports::MarketEvent::Quote(quote)) => {
                            ("quote", quote.symbol.as_str(), quote.source_venue)
                        }
                        _ => ("other", "", None),
                    };
                    debug!(
                        strategy = %strategy_instance_id,
                        event_kind,
                        symbol,
                        source_venue = ?source,
                        "策略跳過事件（venue 過濾）"
                    );
                    continue;
                }

                let mut intents = match (event, clock_timestamp) {
                    (Some(event), _) => {
                        let strategy_context = ports::StrategyContext {
                            account: &account_view,
                            book: if strategy
                                .clock_interval_micros()
                                .is_some_and(|interval| interval > 0)
                            {
                                canonical_l2_book
                            } else {
                                l2_book
                            },
                        };
                        strategy.on_market_event_with_context(event, &strategy_context)
                    }
                    (None, Some(timestamp))
                        if strategy
                            .clock_interval_micros()
                            .filter(|interval| *interval > 0)
                            .is_some_and(|interval| timestamp.is_multiple_of(interval)) =>
                    {
                        strategy.on_clock(timestamp, &account_view)
                    }
                    (None, None) => Vec::new(),
                    (None, Some(_)) => Vec::new(),
                };

                // 自動填充 strategy_id（如果是空字串）：使用策略實例 ID 而非索引
                for intent in &mut intents {
                    if intent.strategy_id.is_empty() {
                        let sid = self
                            .strategy_instance_ids
                            .get(strategy_idx)
                            .cloned()
                            .unwrap_or_else(|| format!("strategy_{}", strategy_idx));
                        intent.strategy_id = sid;
                    }
                }

                let emitted_at = monotonic_micros();
                let wants_feedback = strategy.wants_delivery_feedback();
                intents_work_buf.extend(intents.into_iter().map(|intent| {
                    let mut lifecycle = ports::OrderIntentLifecycle::default();
                    if let Some(deadline) = strategy.intent_semantic_deadline(&intent) {
                        lifecycle.valid_until = lifecycle.valid_until.min(deadline);
                    }
                    lifecycle.reduce_only = strategy.intent_is_reduce_only(&intent);
                    lifecycle.timing.intent_emitted_mono_us = Some(emitted_at);
                    let account_id = strategy_account_mapping
                        .get(&intent.strategy_id)
                        .cloned()
                        .or_else(|| {
                            intent
                                .strategy_id
                                .split_once(':')
                                .and_then(|(base, _)| strategy_account_mapping.get(base).cloned())
                        });
                    let custom_client_order_id = strategy.intent_client_order_id(&intent);
                    let mut envelope = ports::OrderIntentEnvelope::new(intent, lifecycle);
                    if let Some(client_order_id) = custom_client_order_id {
                        envelope = envelope.with_client_order_id(client_order_id);
                    }
                    if let Some(account_id) = account_id {
                        envelope = envelope.with_account_id(account_id);
                    }
                    if wants_feedback
                        || (envelope.intent.asset_class == hft_core::AssetClass::PredictionMarket
                            && envelope.intent.product_type
                                == hft_core::ProductType::PredictionMarket)
                    {
                        delivery_feedback.push((
                            strategy_idx,
                            envelope.intent.clone(),
                            envelope.client_order_id.clone(),
                        ));
                    }
                    envelope
                }));

                let cancels = strategy.drain_cancel_requests();
                if !cancels.is_empty() {
                    strategy_cancels.push((strategy_idx, cancels));
                }
            }
            for (strategy_idx, cancels) in strategy_cancels {
                self.dispatch_strategy_cancel_requests(strategy_idx, cancels);
            }

            // 記錄策略階段完成和延遲
            event_tracker.record_stage(LatencyStage::Strategy);
            let strategy_latency = now_micros().saturating_sub(strategy_start);
            self.latency_monitor
                .record_latency(LatencyStage::Strategy, strategy_latency);

            // 記錄策略延遲到 Prometheus
            #[cfg(feature = "metrics")]
            infra_metrics::MetricsRegistry::global()
                .record_strategy_latency(strategy_latency as f64);

            // Risk must see an executable reference price for every market intent. Arrival-cost
            // evidence also covers IOC orders without replacing their protection limit.
            let current_market = self.market_snapshots.load();
            for envelope in &mut intents_work_buf {
                envelope.lifecycle.created_ts = received_at;
                self.apply_intent_execution_limits(&mut envelope.lifecycle);
                if envelope.lifecycle.max_slippage_bps.is_some() {
                    if envelope.intent.target_venue.is_none() {
                        Self::capture_arrival_price(&mut envelope.intent, l2_book);
                    }
                    envelope.price_reference =
                        current_market.execution_price_reference(&envelope.intent);
                }
            }
            if intents_work_buf
                .iter()
                .any(|envelope| Self::requires_arrival_quote(&envelope.intent))
            {
                let before_pricing = intents_work_buf.len();
                intents_work_buf.retain_mut(|envelope| {
                    if !Self::requires_arrival_quote(&envelope.intent) {
                        return true;
                    }
                    let arrival_price = if envelope.intent.asset_class
                        == hft_core::AssetClass::PredictionMarket
                        && envelope.intent.product_type == hft_core::ProductType::PredictionMarket
                        && envelope.intent.time_in_force == hft_core::TimeInForce::IOC
                        && l2_book.is_some_and(|book| book.symbol != &envelope.intent.symbol)
                    {
                        Self::capture_prediction_arrival_price(
                            &envelope.intent,
                            &current_market,
                            now_micros(),
                            self.config.intent_max_latency_us,
                        )
                    } else {
                        Self::capture_arrival_price(&mut envelope.intent, l2_book).or_else(|| {
                            (envelope.intent.order_type == OrderType::Limit
                                && envelope.intent.time_in_force == hft_core::TimeInForce::IOC
                                && envelope.intent.target_venue.is_some())
                            .then(|| {
                                Self::capture_market_view_arrival_price(
                                    &envelope.intent,
                                    &current_market,
                                    now_micros(),
                                    self.config.intent_max_latency_us,
                                    envelope.lifecycle.max_slippage_bps.is_some(),
                                )
                            })
                            .flatten()
                        })
                    };
                    envelope.lifecycle.arrival_price = arrival_price;
                    if matches!(envelope.intent.order_type, OrderType::Market) {
                        envelope.intent.price = arrival_price;
                    }
                    arrival_price.is_some()
                });
                let rejected = before_pricing.saturating_sub(intents_work_buf.len());
                if rejected > 0 {
                    warn!(
                        rejected,
                        "market or IOC intents rejected because no current executable quote was available"
                    );
                }
            }

            // 通過風控審核（如果有配置風控管理器）
            intents_work_buf.retain(|envelope| {
                let now = now_micros();
                let validation = envelope.validate_pre_risk(now, None).and_then(|()| {
                    if self.price_protection_for(&envelope.intent)
                        == ports::ExecutionPriceProtection::CanonicalBook
                    {
                        envelope.validate_slippage_reference(now, envelope.price_reference.as_ref())
                    } else {
                        Ok(())
                    }
                });
                if let Err(reason) = validation {
                    warn!(?reason, "execution envelope rejected before risk review");
                    false
                } else {
                    true
                }
            });
            let intents_total_before_risk = intents_work_buf.len();
            let (mut intents_to_send, risk_completed_mono_us) = if self.risk_manager.is_some() {
                let risk_start = now_micros();
                let reviewed = self.review_risk_envelopes(intents_work_buf)?;
                let risk_latency = now_micros().saturating_sub(risk_start);
                let completed_at = monotonic_micros();
                event_tracker.record_stage(LatencyStage::Risk);
                self.latency_monitor
                    .record_latency(LatencyStage::Risk, risk_latency);
                #[cfg(feature = "metrics")]
                infra_metrics::MetricsRegistry::global().record_risk_latency(risk_latency as f64);
                (reviewed, Some(completed_at))
            } else {
                (intents_work_buf, None) // 沒有風控則全部通過（移動所有權）
            };

            let orders_count = intents_to_send.len() as u32;
            result.orders_generated += orders_count;

            // 日誌降噪：只有在有訂單時才記錄
            if orders_count > 0 {
                debug!(
                    "策略生成 {} 個訂單意圖，風控通過 {} 個",
                    intents_total_before_risk,
                    intents_to_send.len()
                );
            }
            match self.stats.trading_mode {
                TradingMode::Paused => {
                    let before = intents_to_send.len();
                    let account = self.get_account_view();
                    intents_to_send.retain(|envelope| {
                        envelope.lifecycle.reduce_only
                            && Self::is_valid_reduce_only_close(&envelope.intent, &account)
                    });
                    let blocked = before.saturating_sub(intents_to_send.len());
                    if blocked > 0 {
                        warn!(
                            mode = ?self.stats.trading_mode,
                            blocked,
                            retained_reduce_only = intents_to_send.len(),
                            "暂停交易模式禁止开仓意图，仅放行已验证 reduce_only 平仓意图"
                        );
                    }
                }
                TradingMode::Emergency => {
                    if !intents_to_send.is_empty() {
                        warn!(
                            mode = ?self.stats.trading_mode,
                            blocked = intents_to_send.len(),
                            "交易模式禁止提交新策略意圖"
                        );
                    }
                    intents_to_send.clear();
                }
                TradingMode::Normal | TradingMode::Degraded => {}
            }

            // 發送通過風控的意圖到执行队列
            let execution_start = now_micros();
            let latest_book_seq = l2_book.and_then(|book| {
                self.aggregation_engine
                    .orderbooks
                    .get(&VenueSymbol::new(book.venue, book.symbol.clone()))
                    .map(|snapshot| snapshot.sequence)
            });
            // A risk implementation may tighten limits. Preserve that restriction when
            // reapplying the signed runtime ceiling; the hot path must not overwrite it.
            for envelope in &mut intents_to_send {
                self.apply_intent_execution_limits(&mut envelope.lifecycle);
            }
            let mut enqueued_ids = HashSet::new();
            if self.execution_queues.is_some() {
                let mut dropped = 0usize;
                for mut envelope in intents_to_send.drain(..) {
                    envelope.lifecycle.source_feature_ts = exchange_timestamp;
                    envelope.lifecycle.source_book_seq =
                        l2_book.map(|book| book.sequence).or(match event {
                            Some(ports::MarketEvent::Snapshot(snapshot)) => Some(snapshot.sequence),
                            Some(ports::MarketEvent::Update(update)) => Some(update.sequence),
                            Some(ports::MarketEvent::Quote(quote)) => Some(quote.sequence),
                            _ => None,
                        });
                    envelope.source_book_identity = l2_book
                        .map(|book| VenueSymbol::new(book.venue, book.symbol.clone()))
                        .or_else(|| match event {
                            Some(ports::MarketEvent::Snapshot(book)) => book
                                .source_venue
                                .map(|venue| VenueSymbol::new(venue, book.symbol.clone())),
                            Some(ports::MarketEvent::Update(book)) => book
                                .source_venue
                                .map(|venue| VenueSymbol::new(venue, book.symbol.clone())),
                            Some(ports::MarketEvent::Quote(book)) => book
                                .source_venue
                                .map(|venue| VenueSymbol::new(venue, book.symbol.clone())),
                            _ => None,
                        });
                    envelope.lifecycle.timing.risk_completed_mono_us = risk_completed_mono_us;
                    envelope.lifecycle.timing.source_market_receive_wall_us = capture_boundary
                        .is_receive_latency_cohort()
                        .then_some(received_at);
                    envelope.lifecycle.timing.source_market_capture_boundary = capture_boundary;
                    let client_order_id = envelope.client_order_id.clone();
                    if let Err(error) =
                        self.enqueue_reserved_intent(envelope, now_micros(), latest_book_seq)
                    {
                        warn!(%error, "reviewed intent rejected before execution queue admission");
                        dropped += 1;
                    } else {
                        enqueued_ids.insert(client_order_id);
                    }
                }
                if dropped > 0 {
                    warn!("{}个意图因队列满载被丢弃", dropped);
                    // P3: 更新引擎統計與指標
                    self.stats.intents_dropped =
                        self.stats.intents_dropped.saturating_add(dropped as u64);
                    self.telemetry
                        .counters
                        .intents_dropped
                        .fetch_add(dropped as u64, Ordering::Relaxed);
                    #[cfg(feature = "metrics")]
                    infra_metrics::MetricsRegistry::global().add_intents_dropped(dropped as u64);
                }
            } else {
                intents_to_send.clear();
            }
            // Every captured proposal has one actual outcome across pricing,
            // lifecycle, shared Risk, trading mode and queue admission. Only a
            // successful queue send is submission; all other paths are known
            // not submitted. No retry runs inside this notification.
            for (strategy_index, intent, client_order_id) in delivery_feedback {
                let outcome = if enqueued_ids.contains(&client_order_id) {
                    ports::IntentSubmissionResult::Enqueued {
                        client_order_id: &client_order_id,
                    }
                } else {
                    ports::IntentSubmissionResult::NotSubmitted
                };
                self.strategies[strategy_index].observe_intent_submission(&intent, outcome);
            }

            // 將複用緩衝歸還給引擎，保留已擴容容量
            self.intents_work_buf = intents_to_send;

            // 記錄執行階段延遲到統一監控器
            let execution_latency = now_micros().saturating_sub(execution_start);
            event_tracker.record_stage(LatencyStage::Execution);
            self.latency_monitor
                .record_latency(LatencyStage::Execution, execution_latency);

            // 如果有起始時間戳，計算端到端延遲
            event_tracker.record_stage(LatencyStage::EndToEnd);
            if capture_boundary.is_receive_latency_cohort() {
                let end_to_end_latency = now_micros().saturating_sub(received_at);
                #[cfg(feature = "metrics")]
                Self::record_end_to_end_latency_sample(
                    &self.latency_monitor,
                    infra_metrics::MetricsRegistry::global(),
                    end_to_end_latency,
                );
                #[cfg(not(feature = "metrics"))]
                self.latency_monitor
                    .record_latency(LatencyStage::EndToEnd, end_to_end_latency);
            }

            // 記錄執行延遲到 Prometheus
            #[cfg(feature = "metrics")]
            infra_metrics::MetricsRegistry::global()
                .record_execution_latency(execution_latency as f64);
        }

        events_to_process.clear();
        self.pending_market_events = events_to_process;

        Ok(())
    }

    /// 主循環
    pub async fn run(&mut self) -> Result<(), HftError> {
        info!("引擎開始運行");
        self.stats.is_running = true;
        self.telemetry.set_running(true);

        // 採用事件驅動 + 輕量退避：
        // - 正常情況完全事件驅動（Notify 喚醒）
        // - 若上游未傳遞 Notify（某些適配器路徑），小幅超時作為保險
        let mut backoff_us: u64 = 50; // 初始 50us
        let max_backoff_us: u64 = 10_000; // 最大 10ms（極低負載時）

        while self.stats.is_running {
            // 等待事件或超時計時（保證 liveness）
            tokio::select! {
                _ = self.wakeup_notify.notified() => {
                    backoff_us = 50; // 收到事件，重置退避
                }
                _ = tokio::time::sleep(std::time::Duration::from_micros(backoff_us)) => {
                    // 無通知，維持/增加退避
                    backoff_us = (backoff_us.saturating_mul(2)).min(max_backoff_us);
                }
            }

            // 被喚醒/超時後，緊湊處理直到隊列清空
            loop {
                match self.tick() {
                    Ok(tick_result) => {
                        // 無活動則退出內層循環，回到等待狀態
                        if tick_result.events_total == 0
                            && tick_result.execution_events_processed == 0
                        {
                            break;
                        }
                    }
                    Err(e) => {
                        error!("引擎循環錯誤: {}", e);
                        // 輕微等待避免刷屏後返回等待狀態
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        break;
                    }
                }
            }
        }

        info!("引擎停止運行");
        Ok(())
    }

    /// 停止引擎
    pub fn stop(&mut self) {
        info!("正在停止引擎");
        self.stats.is_running = false;
        self.telemetry.set_running(false);
        // 確保喚醒 run() 內的等待者，讓其能夠立即退出
        self.wakeup_notify.notify_waiters();
    }

    // === Sentinel 控制方法 ===

    /// 獲取當前交易模式
    pub fn trading_mode(&self) -> TradingMode {
        self.stats.trading_mode
    }

    fn is_valid_reduce_only_close(
        intent: &ports::OrderIntent,
        account: &ports::AccountView,
    ) -> bool {
        let current_qty = account
            .positions
            .get(&intent.symbol)
            .map(|p| p.quantity.0)
            .unwrap_or(Decimal::ZERO);
        if current_qty == Decimal::ZERO || intent.quantity.0 <= Decimal::ZERO {
            return false;
        }
        let opposite_side = (current_qty > Decimal::ZERO && intent.side == hft_core::Side::Sell)
            || (current_qty < Decimal::ZERO && intent.side == hft_core::Side::Buy);
        opposite_side && intent.quantity.0 <= current_qty.abs()
    }

    fn ensure_accepting_new_intents(&self) -> Result<(), HftError> {
        self.ensure_accepting_intent(false)
    }

    fn ensure_accepting_intent(&self, reduce_only: bool) -> Result<(), HftError> {
        if self.reconciliation_halt || !self.risk_reservations.is_ready() {
            return Err(HftError::Risk(
                "canonical execution state is halted pending independent reconciliation"
                    .to_string(),
            ));
        }
        match self.stats.trading_mode {
            TradingMode::Normal | TradingMode::Degraded => Ok(()),
            TradingMode::Paused if reduce_only => Ok(()),
            TradingMode::Paused | TradingMode::Emergency => Err(HftError::Risk(format!(
                "trading mode {:?} rejects new order intents",
                self.stats.trading_mode
            ))),
        }
    }

    fn refuse_emergency_downgrade(&self, requested: TradingMode) -> bool {
        if self.stats.trading_mode == TradingMode::Emergency && requested != TradingMode::Emergency
        {
            warn!(
                "Sentinel: 緊急模式已鎖定，忽略變更為 {:?} 的請求",
                requested
            );
            return true;
        }
        false
    }

    /// 設置交易模式（由 Sentinel 調用）
    pub fn set_trading_mode(&mut self, mode: TradingMode) {
        if self.refuse_emergency_downgrade(mode) {
            return;
        }
        if matches!(mode, TradingMode::Normal | TradingMode::Degraded)
            && self.ensure_risk_resume_ready().is_err()
        {
            return;
        }
        if self.stats.trading_mode != mode {
            info!("交易模式變更: {:?} -> {:?}", self.stats.trading_mode, mode);
            self.stats.trading_mode = mode;
            self.telemetry.set_trading_mode(mode);
            if matches!(mode, TradingMode::Paused | TradingMode::Emergency) {
                self.request_worker_intake_pause();
            }
        }
    }

    /// 暫停交易（不生成新訂單）
    pub fn pause_trading(&mut self) {
        if self.refuse_emergency_downgrade(TradingMode::Paused) {
            return;
        }
        let changed = self.stats.trading_mode != TradingMode::Paused;
        warn!("Sentinel: 暫停交易");
        self.stats.trading_mode = TradingMode::Paused;
        self.telemetry.set_trading_mode(TradingMode::Paused);
        if changed {
            self.request_worker_intake_pause();
        }
    }

    /// 恢復正常交易
    pub fn resume_trading(&mut self) {
        if self.refuse_emergency_downgrade(TradingMode::Normal) {
            return;
        }
        if let Err(error) = self.ensure_risk_resume_ready() {
            warn!(%error, "risk reservations block runtime resume");
            return;
        }
        info!("Sentinel: 恢復正常交易");
        self.stats.trading_mode = TradingMode::Normal;
        self.telemetry.set_trading_mode(TradingMode::Normal);
    }

    pub(crate) fn ensure_active_degrade_ready(&self) -> HftResult<()> {
        self.ensure_accepting_new_intents()?;
        self.risk_reservations
            .view(&self.get_account_view(), self.order_manager.as_deref())?;
        Ok(())
    }

    /// 進入降頻模式
    pub fn enter_degrade_mode(&mut self) {
        if self.refuse_emergency_downgrade(TradingMode::Degraded) {
            return;
        }
        if self.stats.trading_mode == TradingMode::Paused {
            warn!("degraded mode cannot resume paused execution");
            return;
        }
        if self.ensure_active_degrade_ready().is_err() {
            return;
        }
        warn!("Sentinel: 進入降頻模式");
        self.stats.trading_mode = TradingMode::Degraded;
        self.telemetry.set_trading_mode(TradingMode::Degraded);
    }

    /// 觸發緊急平倉
    pub fn emergency_exit(&mut self) -> Vec<(hft_core::OrderId, hft_core::Symbol)> {
        error!("Sentinel: 緊急平倉觸發！");
        self.stats.trading_mode = TradingMode::Emergency;
        self.telemetry.set_trading_mode(TradingMode::Emergency);
        self.request_worker_intake_pause();

        // Export every OMS-open order, including manually submitted or restored
        // orders that are not attached to a currently registered strategy.
        let all_open_orders = self
            .export_oms_state()
            .into_iter()
            .filter_map(|(order_id, record)| {
                matches!(
                    record.status,
                    ports::OrderStatus::New
                        | ports::OrderStatus::Acknowledged
                        | ports::OrderStatus::Accepted
                        | ports::OrderStatus::PartiallyFilled
                )
                .then_some((order_id, record.symbol))
            })
            .collect::<Vec<_>>();

        info!("緊急平倉: 發現 {} 個待取消訂單", all_open_orders.len());
        all_open_orders
    }

    /// 獲取系統統計用於 Sentinel（延遲 + PnL）
    pub fn get_sentinel_stats(&self) -> SentinelStats {
        // 從延遲監控器獲取真實延遲
        let latency_stats = self
            .latency_monitor
            .get_stage_stats(hft_core::LatencyStage::EndToEnd);
        let (latency_p99_us, latency_p50_us) = latency_stats
            .map(|s| (s.p99_micros, s.p50_micros))
            .unwrap_or((0, 0));

        // 從 Portfolio 獲取 PnL 和回撤（如果有）
        let (
            pnl,
            unrealized_pnl,
            drawdown_pct,
            max_drawdown_pct,
            high_water_mark,
            position_count,
            notional_value,
        ) = if let Some(pm) = &self.portfolio_manager {
            let av = pm.reader().load();
            let total_pnl = av.total_pnl();
            let notional = av
                .positions
                .values()
                .map(|position| {
                    (position.avg_price.0 * position.quantity.0 + position.unrealized_pnl).abs()
                })
                .sum::<rust_decimal::Decimal>();
            (
                total_pnl.to_string().parse::<f64>().unwrap_or(0.0),
                av.unrealized_pnl.to_string().parse::<f64>().unwrap_or(0.0),
                av.drawdown_pct,
                av.max_drawdown_pct,
                av.high_water_mark.to_string().parse::<f64>().unwrap_or(0.0),
                av.positions.len() as i64,
                notional.to_string().parse::<f64>().unwrap_or(0.0),
            )
        } else {
            (0.0, 0.0, 0.0, 0.0, 0.0, 0, 0.0)
        };

        SentinelStats {
            latency_p99_us,
            latency_p50_us,
            pnl,
            unrealized_pnl,
            drawdown_pct,
            max_drawdown_pct,
            high_water_mark,
            position_count,
            notional_value,
        }
    }

    fn event_venue_symbol(event: &ports::MarketEvent) -> Option<hft_core::VenueSymbol> {
        match event {
            ports::MarketEvent::Snapshot(snapshot) => snapshot
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, snapshot.symbol.clone())),
            ports::MarketEvent::Update(update) => update
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, update.symbol.clone())),
            ports::MarketEvent::Quote(quote) => quote
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, quote.symbol.clone())),
            ports::MarketEvent::Trade(trade) => trade
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, trade.symbol.clone())),
            ports::MarketEvent::Bar(bar) => bar
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, bar.symbol.clone())),
            ports::MarketEvent::Arbitrage(_) | ports::MarketEvent::Disconnect { .. } => None,
        }
    }

    fn requires_arrival_quote(intent: &ports::OrderIntent) -> bool {
        matches!(intent.order_type, OrderType::Market)
            || intent.time_in_force == hft_core::TimeInForce::IOC
    }

    fn capture_arrival_price(
        intent: &mut ports::OrderIntent,
        event_book: Option<ports::L2BookView<'_>>,
    ) -> Option<hft_core::Price> {
        event_book.and_then(|book| {
            if book.symbol != &intent.symbol {
                return None;
            }
            let price = match intent.side {
                Side::Buy => book.ask_prices.first().copied().map(hft_core::Price::from),
                Side::Sell => book.bid_prices.first().copied().map(hft_core::Price::from),
            }?;
            match intent.target_venue {
                Some(venue) if venue != book.venue => None,
                Some(_) => Some(price),
                None => {
                    intent.target_venue = Some(book.venue);
                    Some(price)
                }
            }
        })
    }

    fn capture_prediction_arrival_price(
        intent: &ports::OrderIntent,
        market: &MarketView,
        now: Timestamp,
        max_age_us: u64,
    ) -> Option<hft_core::Price> {
        if intent.target_venue != Some(VenueId::POLYMARKET) {
            return None;
        }
        let reference = market.execution_price_reference(intent)?;
        let age = now.checked_sub(reference.received_at.as_micros())?;
        (age <= max_age_us).then_some(reference.price)
    }

    fn capture_market_view_arrival_price(
        intent: &ports::OrderIntent,
        market: &MarketView,
        now: Timestamp,
        max_age_us: u64,
        require_fresh_local_receive: bool,
    ) -> Option<hft_core::Price> {
        if let Some(reference) = market.execution_price_reference(intent) {
            if max_age_us == 0
                || now
                    .checked_sub(reference.received_at.as_micros())
                    .is_some_and(|age| age <= max_age_us)
            {
                return Some(reference.price);
            }
            return None;
        }
        if require_fresh_local_receive {
            return None;
        }
        let venue = intent.target_venue?;
        let key = VenueSymbol::new(venue, intent.symbol.clone());
        match intent.side {
            Side::Buy => market.get_best_ask_for_venue(&key).map(|(p, _)| p),
            Side::Sell => market.get_best_bid_for_venue(&key).map(|(p, _)| p),
        }
    }

    /// 從市場事件中提取時間戳
    fn extract_event_timestamp(&self, event: &ports::MarketEvent) -> Option<u64> {
        event.ordering_timestamp_us()
    }

    /// 獲取引擎統計
    pub fn get_statistics(&self) -> EngineStatistics {
        // 從延遲監控器收集各階段延遲統計
        let latency = self.collect_latency_stats();

        // 計算運行時間
        let uptime_us = now_micros().saturating_sub(self.stats.start_time_us);
        let uptime_seconds = uptime_us / 1_000_000;

        EngineStatistics {
            cycle_count: self.stats.cycle_count,
            consumers_count: self.event_consumers.len(),
            strategies_count: self.strategies.len(),
            execution_clients_count: self.execution_clients.len(),
            execution_events_processed: self.stats.execution_events_processed,
            is_running: self.stats.is_running,
            orders_submitted: self.stats.orders_submitted,
            orders_ack: self.stats.orders_ack,
            orders_filled: self.stats.orders_filled,
            orders_rejected: self.stats.orders_rejected,
            orders_canceled: self.stats.orders_canceled,
            market_events_dropped: self.stats.market_events_dropped.max(
                self.telemetry
                    .counters
                    .events_dropped
                    .load(Ordering::Relaxed),
            ),
            intents_dropped: self.stats.intents_dropped,
            snapshot_publish_failed: self.stats.snapshot_publish_failed,
            data_integrity_gaps: self.stats.data_integrity_gaps,
            latency,
            uptime_seconds,
        }
    }

    /// 收集延遲統計數據
    fn collect_latency_stats(&self) -> EngineLatencyStats {
        use hft_core::LatencyStage;

        let mut stats = EngineLatencyStats::default();

        // 端到端延遲 (最重要的指標)
        if let Some(e2e) = self.latency_monitor.get_stage_stats(LatencyStage::EndToEnd) {
            stats.end_to_end_p50_us = e2e.p50_micros;
            stats.end_to_end_p95_us = e2e.p95_micros;
            stats.end_to_end_p99_us = e2e.p99_micros;
            stats.sample_count = e2e.count;
        }

        // 各階段 p99 延遲
        if let Some(s) = self
            .latency_monitor
            .get_stage_stats(LatencyStage::Ingestion)
        {
            stats.ingestion_p99_us = s.p99_micros;
        }
        if let Some(s) = self
            .latency_monitor
            .get_stage_stats(LatencyStage::Aggregation)
        {
            stats.aggregation_p99_us = s.p99_micros;
        }
        if let Some(s) = self.latency_monitor.get_stage_stats(LatencyStage::Strategy) {
            stats.strategy_p99_us = s.p99_micros;
        }
        if let Some(s) = self.latency_monitor.get_stage_stats(LatencyStage::Risk) {
            stats.risk_p99_us = s.p99_micros;
        }
        if let Some(s) = self
            .latency_monitor
            .get_stage_stats(LatencyStage::Execution)
        {
            stats.execution_p99_us = s.p99_micros;
        }

        stats
    }

    /// 根據訂單查詢帳戶（Phase 1）
    pub fn get_account_for_order(
        &self,
        order_id: &hft_core::OrderId,
    ) -> Option<hft_core::AccountId> {
        self.order_account_map.get(order_id).cloned()
    }

    /// 獲取系統背壓狀態（用於運行時監控）
    pub fn get_backpressure_status(&self) -> Vec<BackpressureStatus> {
        let mut statuses = Vec::new();

        for (idx, consumer) in self.event_consumers.iter().enumerate() {
            let utilization = consumer.utilization();
            let recommended_action = if utilization >= 0.9 {
                format!(
                    "Consumer {} saturated - consider sharding or increasing queue",
                    idx
                )
            } else if utilization >= 0.8 {
                format!("Consumer {} above 80% utilization - monitor closely", idx)
            } else {
                format!("Consumer {} healthy", idx)
            };

            statuses.push(BackpressureStatus {
                utilization,
                is_under_pressure: utilization >= 0.8,
                events_dropped_total: self.stats.market_events_dropped,
                recommended_action,
                queue_capacity: consumer.queue_capacity(),
            });
        }

        if let Some(exec_queues) = &self.execution_queues {
            let queue_stats = *exec_queues.stats();

            let intent_util = exec_queues.intent_queue_utilization();
            statuses.push(BackpressureStatus {
                utilization: intent_util,
                is_under_pressure: intent_util >= 0.8,
                events_dropped_total: queue_stats.intent_queue_full_count
                    + self.stats.intents_dropped,
                recommended_action: if intent_util >= 0.8 {
                    "Execution intent queue saturated - throttle strategy output or enlarge queue"
                        .to_string()
                } else {
                    "Execution intent queue healthy".to_string()
                },
                queue_capacity: exec_queues.intent_queue_capacity(),
            });

            let event_util = exec_queues.event_queue_utilization();
            statuses.push(BackpressureStatus {
                utilization: event_util,
                is_under_pressure: event_util >= 0.8,
                events_dropped_total: queue_stats.event_queue_full_count,
                recommended_action: if event_util >= 0.8 {
                    "Execution event queue saturated - ensure workers drain events promptly"
                        .to_string()
                } else {
                    "Execution event queue healthy".to_string()
                },
                queue_capacity: exec_queues.event_queue_capacity(),
            });
        }

        if statuses.is_empty() {
            statuses.push(BackpressureStatus {
                utilization: 0.0,
                is_under_pressure: false,
                events_dropped_total: self.stats.market_events_dropped + self.stats.intents_dropped,
                recommended_action: "No active event consumers or execution queues".to_string(),
                queue_capacity: self.config.ingestion.queue_capacity,
            });
        }

        statuses
    }
}

/// 單次 tick 的結果
#[derive(Debug, Default)]
pub struct EngineTickResult {
    pub events_processed: u32,
    pub events_total: u32,
    pub execution_events_processed: u32,
    pub snapshot_published: bool,
    pub snapshot_sequence: u64,
    pub orders_generated: u32,
}

/// Sentinel 監控所需的統計數據
#[derive(Debug, Clone, Default)]
pub struct SentinelStats {
    /// 端到端延遲 p99 (微秒)
    pub latency_p99_us: u64,
    /// 端到端延遲 p50 (微秒)
    pub latency_p50_us: u64,
    /// 總 PnL (已實現 + 未實現)
    pub pnl: f64,
    /// 未實現 PnL
    pub unrealized_pnl: f64,
    /// 當前回撤百分比
    pub drawdown_pct: f64,
    /// 歷史最大回撤百分比
    pub max_drawdown_pct: f64,
    /// 高水位標記
    pub high_water_mark: f64,
    /// Number of authoritative open positions.
    pub position_count: i64,
    /// Gross marked notional across authoritative positions.
    pub notional_value: f64,
}

/// 引擎延遲統計信息
#[derive(Debug, Clone, Default)]
pub struct EngineLatencyStats {
    /// 端到端延遲 p50 (微秒)
    pub end_to_end_p50_us: u64,
    /// 端到端延遲 p95 (微秒)
    pub end_to_end_p95_us: u64,
    /// 端到端延遲 p99 (微秒)
    pub end_to_end_p99_us: u64,
    /// 數據攝取延遲 p99 (微秒)
    pub ingestion_p99_us: u64,
    /// 聚合階段延遲 p99 (微秒)
    pub aggregation_p99_us: u64,
    /// 策略階段延遲 p99 (微秒)
    pub strategy_p99_us: u64,
    /// 風控階段延遲 p99 (微秒)
    pub risk_p99_us: u64,
    /// 執行階段延遲 p99 (微秒)
    pub execution_p99_us: u64,
    /// 樣本數量
    pub sample_count: u64,
}

/// 引擎統計信息
#[derive(Debug)]
pub struct EngineStatistics {
    pub cycle_count: u64,
    pub consumers_count: usize,
    pub strategies_count: usize,
    pub execution_clients_count: usize,
    pub execution_events_processed: u64,
    pub is_running: bool,
    pub orders_submitted: u64,
    pub orders_ack: u64,
    pub orders_filled: u64,
    pub orders_rejected: u64,
    pub orders_canceled: u64,
    pub market_events_dropped: u64,
    pub intents_dropped: u64,
    pub snapshot_publish_failed: u64,
    pub data_integrity_gaps: u64,
    /// 延遲統計
    pub latency: EngineLatencyStats,
    /// 引擎運行時間（秒）
    pub uptime_seconds: u64,
}

#[cfg(test)]
mod tests {
    #![allow(unused_imports)]
    use super::*;
    use hft_core::{now_micros, MarketDataTimestamps, Price, Quantity, Side, Symbol, VenueId};
    use ports::{
        AggregateTradeMetadata, AggregatedBar, MarketEvent, OrderIntent, OrderIntentEnvelope,
        OrderIntentLifecycle, Trade, TradeStreamMode,
    };

    #[test]
    fn consumers_keep_independent_trade_bar_modes() {
        let timestamp = now_micros();
        let aggregate = Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp,
            price: Price::from_f64(100.0).unwrap(),
            quantity: Quantity::from_f64(2.0).unwrap(),
            side: Side::Buy,
            trade_id: "20".to_string(),
            source_venue: Some(VenueId::BINANCE),
            timestamps: MarketDataTimestamps::default(),
            aggregate: Some(AggregateTradeMetadata {
                aggregate_trade_id: 20,
                first_trade_id: 10,
                last_trade_id: 11,
                is_buyer_maker: false,
            }),
        };
        let raw = Trade {
            symbol: aggregate.symbol.clone(),
            timestamp,
            price: aggregate.price,
            quantity: Quantity::from_f64(1.0).unwrap(),
            side: aggregate.side,
            trade_id: "10".to_string(),
            source_venue: aggregate.source_venue,
            timestamps: aggregate.timestamps,
            aggregate: None,
        };
        let mut engine = Engine::new(EngineConfig::default());
        let ingestion_config = IngestionConfig {
            stale_threshold_us: u64::MAX,
            ..Default::default()
        };
        let (mut aggregate_ingester, mut aggregate_consumer) =
            dataflow::EventIngester::new(ingestion_config.clone());
        aggregate_consumer.set_trade_stream_mode(TradeStreamMode::Aggregate);
        aggregate_ingester
            .ingest(MarketEvent::Trade(aggregate))
            .unwrap();
        let (mut raw_ingester, mut raw_consumer) = dataflow::EventIngester::new(ingestion_config);
        raw_consumer.set_trade_stream_mode(TradeStreamMode::Raw);
        raw_ingester.ingest(MarketEvent::Trade(raw)).unwrap();
        engine.register_event_consumer(aggregate_consumer);
        engine.register_event_consumer(raw_consumer);

        engine.tick().unwrap();

        let builder = engine
            .aggregation_engine
            .bar_builders
            .get(&(Symbol::new("BTCUSDT"), 60_000))
            .expect("trade consumers initialize the bar");
        assert_eq!(builder.volume, Quantity::from_f64(3.0).unwrap());
        assert_eq!(builder.trade_count, 2);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn production_recording_and_sync_preserve_real_end_to_end_samples() {
        let engine = Engine::new(EngineConfig::default());
        let metrics = infra_metrics::MetricsRegistry::isolated();

        for sample in [1_u64, 1, 1_000] {
            Engine::record_end_to_end_latency_sample(&engine.latency_monitor, &metrics, sample);
        }
        engine.sync_metrics_to_registry(&metrics);

        assert_eq!(metrics.latency_end_to_end.get_sample_count(), 3);
        assert_eq!(metrics.latency_end_to_end.get_sample_sum(), 1_002.0);
        let family = metrics
            .registry
            .gather()
            .into_iter()
            .find(|family| family.name() == "hft_latency_end_to_end_microseconds")
            .unwrap();
        let histogram = family.metric[0].histogram.as_ref().unwrap();
        assert_eq!(
            histogram
                .bucket
                .iter()
                .find(|bucket| bucket.upper_bound() == 2.0)
                .unwrap()
                .cumulative_count(),
            2
        );
        assert_eq!(
            histogram
                .bucket
                .iter()
                .find(|bucket| bucket.upper_bound() == 1_000.0)
                .unwrap()
                .cumulative_count(),
            3
        );
    }

    #[test]
    fn non_receive_boundary_clears_prior_receive_latency_anchor() {
        let mut engine = Engine::new(EngineConfig::default());
        engine.recent_market_event_timestamp = Engine::receive_latency_anchor(
            LatencyCaptureBoundary::UserspaceWebSocketMessageDelivery,
            10,
        );
        assert_eq!(engine.recent_market_event_timestamp, Some(10));

        engine.recent_market_event_timestamp =
            Engine::receive_latency_anchor(LatencyCaptureBoundary::AdapterPublish, 20);
        assert_eq!(engine.recent_market_event_timestamp, None);
    }

    struct ClockCaptureStrategy {
        interval: u64,
        calls: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
    }

    impl ports::Strategy for ClockCaptureStrategy {
        fn on_market_event(
            &mut self,
            _event: &ports::MarketEvent,
            _account: &ports::AccountView,
        ) -> Vec<ports::OrderIntent> {
            Vec::new()
        }

        fn clock_interval_micros(&self) -> Option<u64> {
            Some(self.interval)
        }

        fn on_clock(
            &mut self,
            timestamp: u64,
            _account: &ports::AccountView,
        ) -> Vec<ports::OrderIntent> {
            self.calls.lock().unwrap().push(timestamp);
            Vec::new()
        }

        fn on_execution_event(
            &mut self,
            _event: &ports::ExecutionEvent,
            _account: &ports::AccountView,
        ) -> Vec<ports::OrderIntent> {
            Vec::new()
        }

        fn name(&self) -> &str {
            "clock-capture"
        }
    }

    #[test]
    fn time_bucketed_strategies_receive_clock_boundaries_without_market_events() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let slower_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut engine = Engine::new(EngineConfig::default());
        engine.register_strategy(ClockCaptureStrategy {
            interval: 1_000_000,
            calls: std::sync::Arc::clone(&calls),
        });
        engine.register_strategy(ClockCaptureStrategy {
            interval: 2_000_000,
            calls: std::sync::Arc::clone(&slower_calls),
        });

        engine.queue_due_strategy_clock(100_000);
        assert!(engine.pending_market_events.is_empty());
        engine.queue_due_strategy_clock(1_000_000);
        engine
            .run_strategies_sync(&mut EngineTickResult::default())
            .unwrap();

        assert_eq!(*calls.lock().unwrap(), vec![1_000_000]);
        assert!(slower_calls.lock().unwrap().is_empty());

        engine.queue_due_strategy_clock(2_000_000);
        engine
            .run_strategies_sync(&mut EngineTickResult::default())
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![1_000_000, 2_000_000]);
        assert_eq!(*slower_calls.lock().unwrap(), vec![2_000_000]);

        engine.queue_due_strategy_clock(4_100_000);
        assert_eq!(engine.trading_mode(), TradingMode::Paused);
        assert_eq!(engine.stats.data_integrity_gaps, 1);
    }

    #[test]
    fn strategy_clock_waits_until_market_input_is_drained() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = EngineConfig {
            max_events_per_cycle: 1,
            ..EngineConfig::default()
        };
        let mut engine = Engine::new(config);
        engine.register_strategy(ClockCaptureStrategy {
            interval: 1,
            calls: std::sync::Arc::clone(&calls),
        });
        let ingester = engine.create_event_ingester_pair();
        let now = now_micros();
        for sequence in 0..2 {
            ingester
                .lock()
                .unwrap()
                .ingest(MarketEvent::Bar(AggregatedBar {
                    symbol: Symbol::new("BTCUSDT"),
                    interval_ms: 1,
                    open_time: now.saturating_sub(1),
                    close_time: now,
                    open: Price::from_f64(100.0).unwrap(),
                    high: Price::from_f64(100.0).unwrap(),
                    low: Price::from_f64(100.0).unwrap(),
                    close: Price::from_f64(100.0).unwrap(),
                    volume: Quantity::from_f64(1.0).unwrap(),
                    quote_volume: None,
                    trade_count: sequence,
                    source_venue: Some(VenueId::BINANCE),
                    timestamps: Default::default(),
                }))
                .unwrap();
        }

        engine.tick().unwrap();
        assert!(calls.lock().unwrap().is_empty());
        engine.tick().unwrap();
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    struct SingleVenueStub {
        id: String,
        calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl SingleVenueStub {
        fn new(id: &str, calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Self {
            Self {
                id: id.to_string(),
                calls,
            }
        }
    }

    impl ports::Strategy for SingleVenueStub {
        fn on_market_event(
            &mut self,
            _event: &ports::MarketEvent,
            _account: &ports::AccountView,
        ) -> Vec<ports::OrderIntent> {
            self.calls.lock().unwrap().push(self.id.clone());
            Vec::new()
        }
        fn on_execution_event(
            &mut self,
            _event: &ports::ExecutionEvent,
            _account: &ports::AccountView,
        ) -> Vec<ports::OrderIntent> {
            Vec::new()
        }
        fn name(&self) -> &str {
            &self.id
        }
        fn venue_scope(&self) -> ports::VenueScope {
            ports::VenueScope::Single
        }
    }

    struct CrossVenueStub {
        id: String,
        calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl CrossVenueStub {
        fn new(id: &str, calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Self {
            Self {
                id: id.to_string(),
                calls,
            }
        }
    }

    impl ports::Strategy for CrossVenueStub {
        fn on_market_event(
            &mut self,
            _event: &ports::MarketEvent,
            _account: &ports::AccountView,
        ) -> Vec<ports::OrderIntent> {
            self.calls.lock().unwrap().push(self.id.clone());
            Vec::new()
        }
        fn on_execution_event(
            &mut self,
            _event: &ports::ExecutionEvent,
            _account: &ports::AccountView,
        ) -> Vec<ports::OrderIntent> {
            Vec::new()
        }
        fn name(&self) -> &str {
            &self.id
        }
        fn venue_scope(&self) -> ports::VenueScope {
            ports::VenueScope::Cross
        }
    }

    fn test_intent() -> OrderIntent {
        OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Spot,
            compliance_context: hft_core::ComplianceContext::default(),
            side: hft_core::Side::Buy,
            quantity: Quantity::from_f64(1.0).unwrap(),
            order_type: hft_core::OrderType::Limit,
            price: Some(Price::from_f64(100.0).unwrap()),
            time_in_force: hft_core::TimeInForce::GTC,
            strategy_id: "test".to_string(),
            target_venue: Some(VenueId::MOCK),
        }
    }

    fn execution_test_market_for_venue(received_at: u64, ask: f64, venue: VenueId) -> MarketView {
        let symbol = Symbol::new("BTCUSDT");
        let mut book = aggregation::TopNSnapshot::new(symbol.clone(), 5);
        book.update_from_snapshot(&ports::MarketSnapshot {
            symbol: symbol.clone(),
            timestamp: received_at,
            bids: vec![ports::BookLevel::new_unchecked(ask - 0.01, 10.0)],
            asks: vec![ports::BookLevel::new_unchecked(ask, 10.0)],
            sequence: 7,
            source_venue: Some(venue),
            timestamps: hft_core::MarketDataTimestamps::local_only(
                hft_core::LocalReceiveTimestamp::new(received_at),
            ),

            provider_identity: None,
        });
        MarketView {
            orderbooks: [(VenueSymbol::new(venue, symbol), Arc::new(book))]
                .into_iter()
                .collect(),
            arbitrage_opportunities: Vec::new(),
            timestamp: received_at,
            version: 1,
        }
    }

    pub(crate) fn execution_test_market(received_at: u64, ask: f64) -> MarketView {
        execution_test_market_for_venue(received_at, ask, VenueId::MOCK)
    }

    struct RecordingPortfolio {
        account_snapshot: SnapshotContainer<AccountView>,
        updates: std::sync::Arc<std::sync::Mutex<Vec<HashMap<Symbol, Price>>>>,
    }

    impl RecordingPortfolio {
        fn new(updates: std::sync::Arc<std::sync::Mutex<Vec<HashMap<Symbol, Price>>>>) -> Self {
            Self {
                account_snapshot: SnapshotContainer::new(AccountView::default()),
                updates,
            }
        }
    }

    impl ports::PortfolioManager for RecordingPortfolio {
        fn register_order(
            &mut self,
            _order_id: hft_core::OrderId,
            _symbol: Symbol,
            _side: hft_core::Side,
        ) -> bool {
            true
        }

        fn on_execution_event(&mut self, _event: &ports::ExecutionEvent) {}

        fn reader(&self) -> Arc<dyn snapshot::SnapshotReader<AccountView>> {
            self.account_snapshot.reader()
        }

        fn update_market_prices(&mut self, prices: &HashMap<Symbol, Price>) {
            self.updates.lock().unwrap().push(prices.clone());
        }

        fn export_state(&self) -> ports::PortfolioState {
            ports::PortfolioState {
                account_view: AccountView::default(),
                total_fees: Decimal::ZERO,
                order_meta: HashMap::new(),
                market_prices: HashMap::new(),
                processed_fill_ids: HashMap::new(),
                processed_fee_ids: HashMap::new(),
                recent_accounting_event_ids: Vec::new(),
                reconciliation_exceptions: Vec::new(),
                canonical_state_digest: None,
            }
        }

        fn import_state(&mut self, _state: ports::PortfolioState) {}
    }

    fn venue_snapshot(venue: VenueId, sequence: u64, bid: f64, ask: f64) -> MarketEvent {
        MarketEvent::Snapshot(ports::MarketSnapshot {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: now_micros(),
            bids: vec![ports::BookLevel::new_unchecked(bid, 10.0)],
            asks: vec![ports::BookLevel::new_unchecked(ask, 10.0)],
            sequence,
            source_venue: Some(venue),
            timestamps: Default::default(),

            provider_identity: None,
        })
    }

    #[test]
    fn dual_market_execution_references_remain_venue_keyed() {
        let received_at = now_micros();
        let spot = execution_test_market_for_venue(received_at, 100.0, VenueId::BINANCE);
        let futures = execution_test_market_for_venue(received_at, 200.0, VenueId::BINANCE_FUTURES);
        let market = MarketView {
            orderbooks: spot
                .orderbooks
                .into_iter()
                .chain(futures.orderbooks)
                .collect(),
            arbitrage_opportunities: Vec::new(),
            timestamp: received_at,
            version: 1,
        };

        let mut spot_intent = test_intent();
        spot_intent.target_venue = Some(VenueId::BINANCE);
        let mut futures_intent = spot_intent.clone();
        futures_intent.target_venue = Some(VenueId::BINANCE_FUTURES);

        assert_eq!(
            market
                .execution_price_reference(&spot_intent)
                .expect("Spot reference")
                .price,
            Price::from_f64(100.0).unwrap()
        );
        assert_eq!(
            market
                .execution_price_reference(&futures_intent)
                .expect("USD-M reference")
                .price,
            Price::from_f64(200.0).unwrap()
        );
    }

    #[test]
    fn portfolio_mtm_collision_fails_before_update_and_disconnect_keeps_spot() {
        let updates = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut engine = Engine::new(EngineConfig::default());
        engine.set_portfolio_manager(Box::new(RecordingPortfolio::new(updates.clone())));
        let ingester = engine.create_event_ingester_pair();

        ingester
            .lock()
            .unwrap()
            .ingest(venue_snapshot(VenueId::BINANCE, 1, 99.0, 101.0))
            .unwrap();
        engine.tick().expect("Spot snapshot publishes");
        assert_eq!(updates.lock().unwrap().len(), 1);

        ingester
            .lock()
            .unwrap()
            .ingest(venue_snapshot(VenueId::BINANCE_FUTURES, 1, 199.0, 201.0))
            .unwrap();
        let error = engine
            .tick()
            .expect_err("same-symbol Spot/USD-M collision must fail closed");
        assert!(error.to_string().contains("mark-to-market collision"));
        assert_eq!(engine.trading_mode(), TradingMode::Paused);
        assert_eq!(updates.lock().unwrap().len(), 1);

        ingester
            .lock()
            .unwrap()
            .ingest(MarketEvent::Disconnect {
                reason: "USD-M stream reset".to_string(),
                source_venue: Some(VenueId::BINANCE_FUTURES),
                symbol: Some(Symbol::new("BTCUSDT")),
                connection_started_at: None,
            })
            .unwrap();
        engine
            .tick()
            .expect("Spot book remains usable after USD-M disconnect");
        let market = engine.get_market_view();
        assert!(market
            .orderbooks
            .contains_key(&VenueSymbol::new(VenueId::BINANCE, Symbol::new("BTCUSDT"))));
        assert!(!market.orderbooks.contains_key(&VenueSymbol::new(
            VenueId::BINANCE_FUTURES,
            Symbol::new("BTCUSDT")
        )));
        assert_eq!(updates.lock().unwrap().len(), 2);
    }

    #[test]
    fn arrival_quote_binds_ioc_to_the_sequenced_venue_without_replacing_its_limit() {
        let mut intent = test_intent();
        intent.time_in_force = hft_core::TimeInForce::IOC;
        intent.target_venue = None;
        let protection_limit = intent.price;
        let symbol = intent.symbol.clone();
        let bid_prices = [hft_core::FixedPrice::from_f64(100.0)];
        let ask_prices = [hft_core::FixedPrice::from_f64(101.0)];
        let book = ports::L2BookView {
            symbol: &symbol,
            venue: VenueId::BINANCE,
            timestamp: 1,
            sequence: 1,
            bid_prices: &bid_prices,
            bid_quantities: &[],
            ask_prices: &ask_prices,
            ask_quantities: &[],
        };
        let arrival = Engine::capture_arrival_price(&mut intent, Some(book));

        assert_eq!(arrival, Some(Price::from_f64(101.0).unwrap()));
        assert_eq!(intent.target_venue, Some(VenueId::BINANCE));
        assert_eq!(intent.price, protection_limit);

        let mut without_book = test_intent();
        without_book.time_in_force = hft_core::TimeInForce::IOC;
        assert_eq!(Engine::capture_arrival_price(&mut without_book, None), None);
    }

    #[test]
    fn prediction_arrival_requires_exact_target_and_fresh_local_receipt() {
        let mut intent = ports::OrderIntent::prediction_market(
            ports::OrderIntentSpec {
                symbol: Symbol::new("456"),
                side: Side::Buy,
                quantity: hft_core::Quantity(Decimal::from(50)),
                order_type: OrderType::Limit,
                price: Some(Price(Decimal::new(20, 2))),
                time_in_force: hft_core::TimeInForce::IOC,
                strategy_id: "probability".into(),
            },
            VenueId::POLYMARKET,
        );
        let mut market = MarketView {
            orderbooks: FxHashMap::default(),
            arbitrage_opportunities: Vec::new(),
            timestamp: 100,
            version: 1,
        };
        assert_eq!(
            Engine::capture_prediction_arrival_price(&intent, &market, 100, 10),
            None
        );
        let mut book = TopNSnapshot::new(intent.symbol.clone(), 1);
        book.bid_prices
            .push(hft_core::FixedPrice::from(Price(Decimal::new(18, 2))));
        book.ask_prices
            .push(hft_core::FixedPrice::from(Price(Decimal::new(20, 2))));
        book.bid_quantities
            .push(hft_core::FixedQuantity::from(hft_core::Quantity(
                Decimal::ONE,
            )));
        book.ask_quantities
            .push(hft_core::FixedQuantity::from(hft_core::Quantity(
                Decimal::ONE,
            )));
        book.local_receive = Some(hft_core::LocalReceiveTimestamp::new(90));
        market.orderbooks.insert(
            VenueSymbol::new(VenueId::BYBIT, intent.symbol.clone()),
            Arc::new(book.clone()),
        );
        assert_eq!(
            Engine::capture_prediction_arrival_price(&intent, &market, 100, 10),
            None,
            "a foreign venue cannot fill the target book gap"
        );
        let key = VenueSymbol::new(VenueId::POLYMARKET, intent.symbol.clone());
        market
            .orderbooks
            .insert(key.clone(), Arc::new(book.clone()));
        assert_eq!(
            Engine::capture_prediction_arrival_price(&intent, &market, 100, 10),
            intent.price
        );
        intent.side = Side::Sell;
        assert_eq!(
            Engine::capture_prediction_arrival_price(&intent, &market, 100, 10),
            Some(Price(Decimal::new(18, 2)))
        );
        intent.target_venue = Some(VenueId::BYBIT);
        assert_eq!(
            Engine::capture_prediction_arrival_price(&intent, &market, 100, 10),
            None
        );
        intent.target_venue = Some(VenueId::POLYMARKET);
        for received in [None, Some(89), Some(101)] {
            book.local_receive = received.map(hft_core::LocalReceiveTimestamp::new);
            market
                .orderbooks
                .insert(key.clone(), Arc::new(book.clone()));
            assert_eq!(
                Engine::capture_prediction_arrival_price(&intent, &market, 100, 10),
                None
            );
        }
    }

    struct EmittingStrategy {
        id: String,
        emitted_strategy_id: Option<String>,
        delay: std::time::Duration,
    }

    impl ports::Strategy for EmittingStrategy {
        fn on_market_event(
            &mut self,
            _event: &ports::MarketEvent,
            _account: &ports::AccountView,
        ) -> Vec<ports::OrderIntent> {
            std::thread::sleep(self.delay);
            let mut intent = test_intent();
            intent.strategy_id = self
                .emitted_strategy_id
                .clone()
                .unwrap_or_else(|| self.id.clone());
            vec![intent]
        }

        fn on_execution_event(
            &mut self,
            _event: &ports::ExecutionEvent,
            _account: &ports::AccountView,
        ) -> Vec<ports::OrderIntent> {
            Vec::new()
        }

        fn name(&self) -> &str {
            &self.id
        }
    }

    #[test]
    fn strategy_handoffs_are_distinct_but_quote_age_stays_at_market_receive() {
        let config = EngineConfig {
            intent_max_latency_us: 100_000,
            ..EngineConfig::default()
        };
        let mut engine = Engine::new(config);
        engine.set_execution_price_protection(HashMap::from([(
            VenueId::MOCK,
            ports::ExecutionPriceProtection::VenueQuote,
        )]));
        let (engine_queues, mut worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(engine_queues);
        engine.register_strategy(EmittingStrategy {
            id: "first".to_string(),
            emitted_strategy_id: None,
            delay: std::time::Duration::ZERO,
        });
        engine.register_strategy(EmittingStrategy {
            id: "second".to_string(),
            emitted_strategy_id: None,
            delay: std::time::Duration::from_millis(2),
        });

        let received_at = now_micros();
        engine.pending_market_events.push(PendingMarketEvent {
            input: PendingStrategyInput::Market(MarketEvent::Bar(AggregatedBar {
                symbol: Symbol::new("BTCUSDT"),
                interval_ms: 60_000,
                open_time: received_at,
                close_time: received_at,
                open: Price::from_f64(100.0).unwrap(),
                high: Price::from_f64(100.0).unwrap(),
                low: Price::from_f64(100.0).unwrap(),
                close: Price::from_f64(100.0).unwrap(),
                volume: Quantity::from_f64(1.0).unwrap(),
                quote_volume: None,
                trade_count: 1,
                source_venue: Some(VenueId::MOCK),
                timestamps: Default::default(),
            })),
            received_at,
            capture_boundary: LatencyCaptureBoundary::AdapterPublish,
            book: None,
            canonical_book: None,
        });

        engine
            .run_strategies_sync(&mut EngineTickResult::default())
            .unwrap();
        let envelopes = worker_queues.receive_envelopes();
        assert_eq!(envelopes.len(), 2);
        let first = &envelopes[0].lifecycle;
        let second = &envelopes[1].lifecycle;
        assert_eq!(first.created_ts, received_at);
        assert_eq!(second.created_ts, received_at);
        assert_eq!(first.valid_until, received_at + 100_000);
        assert_eq!(first.timing.risk_completed_mono_us, None);
        assert_eq!(second.timing.risk_completed_mono_us, None);
        assert!(
            first.timing.intent_emitted_mono_us.unwrap()
                < second.timing.intent_emitted_mono_us.unwrap()
        );
    }

    #[test]
    fn duplicate_strategy_ids_keep_each_intent_emission_boundary() {
        let mut engine = Engine::new(EngineConfig {
            intent_max_latency_us: 100_000,
            ..EngineConfig::default()
        });
        engine.set_execution_price_protection(HashMap::from([(
            VenueId::MOCK,
            ports::ExecutionPriceProtection::VenueQuote,
        )]));
        let (engine_queues, mut worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(engine_queues);
        for (id, delay) in [
            ("first", std::time::Duration::ZERO),
            ("second", std::time::Duration::from_millis(2)),
        ] {
            engine.register_strategy(EmittingStrategy {
                id: id.to_string(),
                emitted_strategy_id: Some("shared".to_string()),
                delay,
            });
        }

        let received_at = now_micros();
        engine.pending_market_events.push(PendingMarketEvent {
            input: PendingStrategyInput::Market(MarketEvent::Bar(AggregatedBar {
                symbol: Symbol::new("BTCUSDT"),
                interval_ms: 60_000,
                open_time: received_at,
                close_time: received_at,
                open: Price::from_f64(100.0).unwrap(),
                high: Price::from_f64(100.0).unwrap(),
                low: Price::from_f64(100.0).unwrap(),
                close: Price::from_f64(100.0).unwrap(),
                volume: Quantity::from_f64(1.0).unwrap(),
                quote_volume: None,
                trade_count: 1,
                source_venue: Some(VenueId::MOCK),
                timestamps: Default::default(),
            })),
            received_at,
            capture_boundary: LatencyCaptureBoundary::AdapterPublish,
            book: None,
            canonical_book: None,
        });

        engine
            .run_strategies_sync(&mut EngineTickResult::default())
            .unwrap();
        let envelopes = worker_queues.receive_envelopes();
        assert_eq!(envelopes.len(), 2);
        assert!(
            envelopes[0]
                .lifecycle
                .timing
                .intent_emitted_mono_us
                .unwrap()
                < envelopes[1]
                    .lifecycle
                    .timing
                    .intent_emitted_mono_us
                    .unwrap()
        );
    }

    #[test]
    fn test_engine_creation() {
        let config = EngineConfig::default();
        let engine = Engine::new(config);

        assert_eq!(engine.strategies.len(), 0);
        assert_eq!(engine.event_consumers.len(), 0);
    }

    #[test]
    fn execution_stream_ack_is_emitted_only_after_engine_applies_the_marker() {
        let mut engine = Engine::new(EngineConfig::default());
        let (engine_queues, mut worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(engine_queues);
        worker_queues
            .send_event(ExecutionEvent::ExecutionStreamSynchronized {
                stream_id: 42,
                connected: true,
                timestamp: 1,
            })
            .expect("queue synchronization marker");

        assert_eq!(worker_queues.try_receive_applied_execution_stream(), None);
        engine.tick().expect("apply execution marker");
        assert_eq!(
            worker_queues.try_receive_applied_execution_stream(),
            Some(42)
        );
    }

    struct AccountingEventCounter(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    struct TighteningRisk;

    impl ports::RiskManager for TighteningRisk {
        fn review_envelopes_with_venue_specs(
            &mut self,
            mut envelopes: Vec<OrderIntentEnvelope>,
            _: ports::RiskReviewContext<'_>,
            _: &HashMap<VenueId, VenueSpec>,
        ) -> Vec<OrderIntentEnvelope> {
            for envelope in &mut envelopes {
                envelope.lifecycle.max_order_quantity = Some(rust_decimal::Decimal::new(5, 1));
            }
            envelopes
        }
        fn on_execution_event(&mut self, _: &ExecutionEvent) {}
        fn emergency_stop(&mut self) -> Result<(), HftError> {
            Ok(())
        }
        fn get_risk_metrics(&self) -> HashMap<String, rust_decimal::Decimal> {
            HashMap::new()
        }
        fn should_halt_trading(&self, _: &AccountView) -> bool {
            false
        }
        fn risk_metrics(&self) -> ports::RiskMetrics {
            ports::RiskManager::risk_metrics(&AccountingEventCounter(Default::default()))
        }
    }

    #[test]
    fn strategy_hot_path_preserves_risk_tightened_quantity_limit() {
        let mut engine = Engine::new(EngineConfig::default());
        engine.set_order_manager(Box::new(oms_core::OmsCore::new()));
        engine.set_portfolio_manager(Box::new(portfolio_core::Portfolio::new()));
        let (engine_queues, mut worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(engine_queues);
        engine
            .set_intent_execution_limits(None, None, Some(rust_decimal::Decimal::from(2)))
            .unwrap();
        engine.register_risk_manager(TighteningRisk);
        engine.register_strategy(EmittingStrategy {
            id: "bounded".to_string(),
            emitted_strategy_id: None,
            delay: std::time::Duration::ZERO,
        });
        let received_at = now_micros();
        engine.pending_market_events.push(PendingMarketEvent {
            input: PendingStrategyInput::Market(MarketEvent::Bar(AggregatedBar {
                symbol: Symbol::new("BTCUSDT"),
                interval_ms: 60_000,
                open_time: received_at,
                close_time: received_at,
                open: Price::from_f64(100.0).unwrap(),
                high: Price::from_f64(100.0).unwrap(),
                low: Price::from_f64(100.0).unwrap(),
                close: Price::from_f64(100.0).unwrap(),
                volume: Quantity::from_f64(1.0).unwrap(),
                quote_volume: None,
                trade_count: 1,
                source_venue: Some(VenueId::MOCK),
                timestamps: Default::default(),
            })),
            received_at,
            capture_boundary: LatencyCaptureBoundary::AdapterPublish,
            book: None,
            canonical_book: None,
        });
        engine
            .run_strategies_sync(&mut EngineTickResult::default())
            .unwrap();
        assert!(worker_queues.receive_envelopes().is_empty());
        assert_eq!(
            engine
                .execution_queues
                .as_ref()
                .unwrap()
                .stats()
                .intent_order_quantity_count,
            1
        );
    }

    impl ports::RiskManager for AccountingEventCounter {
        fn review_envelopes_with_venue_specs(
            &mut self,
            envelopes: Vec<OrderIntentEnvelope>,
            _context: ports::RiskReviewContext<'_>,
            _venue_specs: &HashMap<VenueId, VenueSpec>,
        ) -> Vec<OrderIntentEnvelope> {
            envelopes
        }

        fn on_execution_event(&mut self, event: &ExecutionEvent) {
            if matches!(
                event,
                ExecutionEvent::Fill { .. } | ExecutionEvent::FeeCharged { .. }
            ) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
        }

        fn emergency_stop(&mut self) -> Result<(), HftError> {
            Ok(())
        }

        fn get_risk_metrics(&self) -> HashMap<String, rust_decimal::Decimal> {
            HashMap::new()
        }

        fn should_halt_trading(&self, _account: &AccountView) -> bool {
            false
        }

        fn risk_metrics(&self) -> ports::RiskMetrics {
            ports::RiskMetrics {
                max_drawdown: rust_decimal::Decimal::ZERO,
                current_drawdown: rust_decimal::Decimal::ZERO,
                var_1d: rust_decimal::Decimal::ZERO,
                leverage: rust_decimal::Decimal::ZERO,
                concentration_risk: rust_decimal::Decimal::ZERO,
                order_rate: rust_decimal::Decimal::ZERO,
                last_update: 0,
            }
        }
    }

    #[test]
    fn replayed_fill_fee_batch_is_idempotent_before_risk_metrics_and_broadcasts() {
        let mut engine = Engine::new(EngineConfig::default());
        let accounting_events = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        engine.register_risk_manager(AccountingEventCounter(std::sync::Arc::clone(
            &accounting_events,
        )));
        let mut broadcasts = engine.subscribe_execution_events();
        let order_id = hft_core::OrderId("logical-1".to_string());
        let fill = ExecutionEvent::Fill {
            order_id: order_id.clone(),
            price: Price(rust_decimal::Decimal::new(5, 1)),
            quantity: Quantity(rust_decimal::Decimal::ONE),
            timestamp: 1,
            fill_id: "fill-1".to_string(),
        };
        let fee = ExecutionEvent::FeeCharged {
            order_id,
            amount: rust_decimal::Decimal::new(1, 2),
            timestamp: 1,
            fill_id: "fill-1".to_string(),
        };

        engine.handle_execution_event(&fill).expect("first fill");
        engine.handle_execution_event(&fee).expect("first fee");
        engine.handle_execution_event(&fill).expect("replayed fill");
        engine.handle_execution_event(&fee).expect("replayed fee");

        assert_eq!(engine.stats.orders_filled, 1);
        assert_eq!(
            accounting_events.load(std::sync::atomic::Ordering::Acquire),
            2,
            "risk sees one Fill and one FeeCharged"
        );
        assert!(broadcasts.try_recv().is_ok());
        assert!(broadcasts.try_recv().is_ok());
        assert!(broadcasts.try_recv().is_err());
    }

    #[test]
    fn order_new_cannot_rebind_canonical_account_identity() {
        let mut engine = Engine::new(EngineConfig::default());
        let mut broadcasts = engine.subscribe_execution_events();
        let order_id = hft_core::OrderId("account-bound-order".to_string());
        let canonical = hft_core::AccountId("canonical-account".to_string());
        engine
            .order_account_map
            .insert(order_id.clone(), canonical.clone());

        let error = engine
            .handle_execution_event(&ExecutionEvent::OrderNew {
                order_id: order_id.clone(),
                client_order_id: Some("client-1".to_string()),
                account_id: Some(hft_core::AccountId("wrong-account".to_string())),
                symbol: Symbol::new("BTCUSDT"),
                side: hft_core::Side::Buy,
                quantity: Quantity::from_f64(1.0).expect("valid quantity"),
                requested_price: Some(Price::from_f64(100.0).expect("valid price")),
                arrival_price: None,
                timestamp: 1,
                venue: Some(VenueId::BYBIT),
                strategy_id: "strategy-1".to_string(),
            })
            .expect_err("account identity changes must fail closed");

        assert!(error
            .to_string()
            .contains("changed canonical account identity"));
        assert_eq!(engine.order_account_map.get(&order_id), Some(&canonical));
        assert!(broadcasts.try_recv().is_err());
    }

    #[test]
    fn full_fill_broadcasts_fill_before_synthesized_order_completed() {
        let mut engine = Engine::new(EngineConfig::default());
        engine.set_order_manager(Box::new(oms_core::OmsCore::new()));
        engine.set_portfolio_manager(Box::new(portfolio_core::Portfolio::with_cash_balance(
            rust_decimal::Decimal::from(1_000),
        )));
        let mut broadcasts = engine.subscribe_execution_events();
        let order_id = hft_core::OrderId("full-fill-order".to_string());
        engine
            .handle_execution_event(&ExecutionEvent::OrderNew {
                order_id: order_id.clone(),
                client_order_id: Some("client-full-fill".to_string()),
                account_id: Some(hft_core::AccountId("paper-account".to_string())),
                symbol: Symbol::new("BTCUSDT"),
                side: hft_core::Side::Buy,
                quantity: Quantity::from_f64(2.5).unwrap(),
                requested_price: Some(Price::from_f64(98.0).unwrap()),
                arrival_price: None,
                timestamp: 1,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "bundle-strategy-b-v2".to_string(),
            })
            .expect("order registration");
        assert!(matches!(
            broadcasts.try_recv().expect("OrderNew broadcast"),
            ExecutionEvent::OrderNew { .. }
        ));

        engine
            .handle_execution_event(&ExecutionEvent::Fill {
                order_id: order_id.clone(),
                price: Price::from_f64(98.0).unwrap(),
                quantity: Quantity::from_f64(2.5).unwrap(),
                timestamp: 2,
                fill_id: "full-fill-1".to_string(),
            })
            .expect("full fill");

        assert!(
            matches!(
                broadcasts.try_recv().expect("Fill broadcast first"),
                ExecutionEvent::Fill { order_id: id, .. } if id == order_id
            ),
            "Fill must be broadcast BEFORE synthesized OrderCompleted"
        );
        assert!(
            matches!(
                broadcasts.try_recv().expect("OrderCompleted broadcast second"),
                ExecutionEvent::OrderCompleted { order_id: id, .. } if id == order_id
            ),
            "synthesized OrderCompleted must follow Fill"
        );
        assert!(broadcasts.try_recv().is_err());
    }

    #[test]
    fn confirmed_overfill_is_atomic_across_canonical_oms_and_portfolio() {
        let mut engine = Engine::new(EngineConfig::default());
        engine.set_order_manager(Box::new(oms_core::OmsCore::new()));
        engine.set_portfolio_manager(Box::new(portfolio_core::Portfolio::new()));
        let order_id = hft_core::OrderId("atomic-overfill".to_string());
        let account_id = hft_core::AccountId("canonical-account".to_string());
        engine
            .handle_execution_event(&ExecutionEvent::OrderNew {
                order_id: order_id.clone(),
                client_order_id: Some("atomic-client".to_string()),
                account_id: Some(account_id),
                symbol: Symbol::new("TOKEN-UP"),
                side: hft_core::Side::Buy,
                quantity: Quantity::from_f64(1.0).unwrap(),
                requested_price: Some(Price::from_f64(0.50).unwrap()),
                arrival_price: None,
                timestamp: 1,
                venue: Some(VenueId::POLYMARKET),
                strategy_id: "prediction".to_string(),
            })
            .expect("order registration");

        let error = engine
            .handle_execution_event(&ExecutionEvent::Fill {
                order_id: order_id.clone(),
                price: Price::from_f64(0.50).unwrap(),
                quantity: Quantity::from_f64(2.0).unwrap(),
                timestamp: 2,
                fill_id: "confirmed-overfill".to_string(),
            })
            .expect_err("overfill must halt for reconciliation");
        assert!(error.to_string().contains("reconciliation"));
        let oms = engine.export_oms_state();
        assert_eq!(oms[&order_id].cum_qty, Quantity::zero());
        let account = engine.account_reader().load();
        assert!(account.positions.is_empty());
        assert!(engine.reconciliation_halted());
        assert_eq!(
            engine
                .export_oms_checkpoint()
                .reconciliation_exceptions
                .len(),
            1
        );
        let blocked = engine
            .handle_execution_event(&ExecutionEvent::OrderNew {
                order_id,
                client_order_id: Some("retry-after-halt".to_string()),
                account_id: Some(hft_core::AccountId("canonical-account".to_string())),
                symbol: Symbol::new("TOKEN-UP"),
                side: hft_core::Side::Buy,
                quantity: Quantity::from_f64(0.5).unwrap(),
                requested_price: Some(Price::from_f64(0.50).unwrap()),
                arrival_price: None,
                timestamp: 3,
                venue: Some(VenueId::POLYMARKET),
                strategy_id: "prediction".to_string(),
            })
            .expect_err("halt must block retry before independent reconciliation");
        assert!(blocked.to_string().contains("halted"));
    }

    #[test]
    fn strategy_account_mapping_falls_back_to_base_strategy_id() {
        let mut engine = Engine::new(EngineConfig::default());
        let account_id = hft_core::AccountId("base-account".to_string());
        engine.set_strategy_account_mapping(HashMap::from([(
            "base".to_string(),
            account_id.clone(),
        )]));

        assert_eq!(
            engine.account_for_strategy("base:BTCUSDT"),
            Some(account_id)
        );
    }

    #[test]
    fn accounting_event_deduper_has_a_bounded_replay_horizon() {
        let mut deduper = AccountingEventDeduper::with_capacity(2);
        let key = |id: &str| (hft_core::OrderId("logical-1".to_string()), id.to_string());

        assert!(deduper.insert(key("fill:1")));
        assert!(deduper.insert(key("fill:2")));
        assert!(!deduper.insert(key("fill:1")));
        assert!(deduper.insert(key("fill:3")));
        assert_eq!(deduper.ids.len(), 2);
        assert_eq!(deduper.fifo.len(), 2);
        assert!(deduper.insert(key("fill:1")), "oldest ID was evicted");
        assert_eq!(deduper.ids.len(), 2);
    }

    #[test]
    fn accounting_event_deduper_restores_the_ordered_recent_horizon() {
        let order_id = hft_core::OrderId("logical-1".to_string());
        let state = ports::PortfolioState {
            account_view: ports::AccountView::default(),
            total_fees: Decimal::ZERO,
            order_meta: HashMap::new(),
            market_prices: HashMap::new(),
            processed_fill_ids: HashMap::from([(
                order_id.clone(),
                HashSet::from([
                    "old".to_string(),
                    "recent-1".to_string(),
                    "recent-2".to_string(),
                ]),
            )]),
            processed_fee_ids: HashMap::new(),
            recent_accounting_event_ids: vec![
                (order_id.clone(), "fill:recent-1".to_string()),
                (order_id.clone(), "fill:recent-2".to_string()),
            ],
            reconciliation_exceptions: Vec::new(),
            canonical_state_digest: None,
        };

        let mut restored =
            AccountingEventDeduper::from_portfolio_state(&state, 2).expect("ordered replay state");

        assert!(!restored.insert((order_id.clone(), "fill:recent-1".to_string())));
        assert!(!restored.insert((order_id.clone(), "fill:recent-2".to_string())));
        assert!(restored.insert((order_id, "fill:old".to_string())));
    }

    #[test]
    fn accounting_event_deduper_rejects_oversized_unordered_legacy_state() {
        let state = ports::PortfolioState {
            account_view: ports::AccountView::default(),
            total_fees: Decimal::ZERO,
            order_meta: HashMap::new(),
            market_prices: HashMap::new(),
            processed_fill_ids: HashMap::from([(
                hft_core::OrderId("logical-1".to_string()),
                HashSet::from(["one".to_string(), "two".to_string(), "three".to_string()]),
            )]),
            processed_fee_ids: HashMap::new(),
            recent_accounting_event_ids: Vec::new(),
            reconciliation_exceptions: Vec::new(),
            canonical_state_digest: None,
        };

        let error = match AccountingEventDeduper::from_portfolio_state(&state, 2) {
            Ok(_) => panic!("unordered state beyond the bounded horizon must fail closed"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("unordered accounting IDs"));
    }

    #[test]
    fn test_strategy_event_filtering_trait_based() {
        // 構造引擎
        let config = EngineConfig::default();
        let mut engine = Engine::new(config);

        // 建立共享記錄容器
        let calls: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();

        // 註冊策略：單場與跨場
        engine.register_strategy(SingleVenueStub::new("single1", calls.clone()));
        engine.register_strategy(CrossVenueStub::new("cross1", calls.clone()));

        // 配置策略到場館映射：單場策略綁定 BITGET
        let mut mapping = HashMap::new();
        mapping.insert("single1".to_string(), VenueId::BITGET);
        engine.set_strategy_venue_mapping(mapping);

        // 事件：Bar 來自 BINANCE（應該只命中 cross1）
        let bar_event = MarketEvent::Bar(AggregatedBar {
            symbol: Symbol::new("BTCUSDT"),
            interval_ms: 60000,
            open_time: 1000000,
            close_time: 1060000,
            open: Price::from_f64(50000.0).unwrap(),
            high: Price::from_f64(51000.0).unwrap(),
            low: Price::from_f64(49000.0).unwrap(),
            close: Price::from_f64(50500.0).unwrap(),
            volume: Quantity::from_f64(10.0).unwrap(),
            quote_volume: None,
            trade_count: 100,
            source_venue: Some(VenueId::BINANCE),
            timestamps: Default::default(),
        });

        let account = AccountView::default();
        engine.process_market_event_for_strategies(&bar_event, &account);

        let got = calls.lock().unwrap().clone();
        assert!(got.contains(&"cross1".to_string()));
        assert!(!got.contains(&"single1".to_string()));
    }

    #[test]
    fn paused_and_emergency_modes_reject_direct_intents() {
        let mut engine = Engine::new(EngineConfig::default());
        let (engine_queues, _worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(engine_queues);

        engine.pause_trading();
        assert!(matches!(
            engine.submit_order_intent(test_intent()),
            Err(HftError::Risk(_))
        ));
        assert!(matches!(
            engine.submit_order_intent_envelope(
                OrderIntentEnvelope::new(test_intent(), OrderIntentLifecycle::new(1, 2)),
                1,
                None
            ),
            Err(HftError::Risk(_))
        ));

        engine.emergency_exit();
        assert!(matches!(
            engine.submit_order_intent(test_intent()),
            Err(HftError::Risk(_))
        ));
    }

    #[test]
    fn configured_execution_limits_cannot_be_bypassed_by_direct_or_custom_envelopes() {
        let mut engine = Engine::new(EngineConfig::default());
        let (engine_queues, mut worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(engine_queues);
        engine
            .set_intent_execution_limits(
                Some(25),
                Some(rust_decimal::Decimal::from(50)),
                Some(rust_decimal::Decimal::new(5, 1)),
            )
            .expect("valid execution limits");

        let error = engine
            .submit_order_intent(test_intent())
            .expect_err("100 notional order exceeds configured ceiling");
        assert!(matches!(error, HftError::Risk(_)));
        assert!(worker_queues.receive_intents().is_empty());

        let mut permissive = OrderIntentLifecycle::new(1, 10);
        permissive.max_slippage_bps = Some(100);
        permissive.max_order_notional = Some(rust_decimal::Decimal::from(500));
        permissive.max_order_quantity = Some(rust_decimal::Decimal::from(5));
        let error = engine
            .submit_order_intent_envelope(
                OrderIntentEnvelope::new(test_intent(), permissive),
                1,
                None,
            )
            .expect_err("custom envelope cannot loosen configured ceiling");
        assert!(matches!(error, HftError::Execution(_)));
        assert!(worker_queues.receive_intents().is_empty());

        let mut allowed = test_intent();
        allowed.quantity = Quantity(rust_decimal::Decimal::new(4, 1));
        engine
            .market_snapshots
            .store(Arc::new(execution_test_market(now_micros(), 100.0)));
        engine
            .submit_order_intent(allowed)
            .expect("40 notional order stays within configured ceiling");
        let intents = worker_queues.receive_envelopes();
        assert_eq!(intents.len(), 1);
        assert!(intents[0].lifecycle.timing.intent_emitted_mono_us.is_some());
        assert_eq!(
            intents[0].lifecycle.timing.risk_completed_mono_us, None,
            "direct dry-run submission has no risk-stage evidence"
        );
        assert_eq!(intents[0].lifecycle.max_slippage_bps, Some(25));
        assert_eq!(
            intents[0].lifecycle.max_order_notional,
            Some(rust_decimal::Decimal::from(50))
        );
        assert_eq!(
            intents[0].lifecycle.max_order_quantity,
            Some(rust_decimal::Decimal::new(5, 1))
        );
    }

    #[test]
    fn custom_envelope_cannot_override_runtime_market_reference() {
        let mut engine = Engine::new(EngineConfig::default());
        let (engine_queues, mut worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(engine_queues);
        engine
            .set_intent_execution_limits(
                Some(25),
                Some(rust_decimal::Decimal::from(10_000)),
                Some(rust_decimal::Decimal::from(10)),
            )
            .unwrap();
        let now = now_micros();
        let mut envelope =
            OrderIntentEnvelope::new(test_intent(), OrderIntentLifecycle::new(now, now + 100_000));
        envelope.price_reference =
            execution_test_market(now, 100.0).execution_price_reference(&envelope.intent);
        engine
            .market_snapshots
            .store(Arc::new(execution_test_market(now, 99.0)));
        assert!(engine
            .submit_order_intent_envelope(envelope, now, None)
            .is_err());
        assert!(worker_queues.receive_envelopes().is_empty());
    }

    #[test]
    fn adapter_owned_quote_protocol_retains_lifecycle_limits_without_cex_reference() {
        let mut engine = Engine::new(EngineConfig::default());
        let (engine_queues, mut worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(engine_queues);
        engine
            .set_intent_execution_limits(
                Some(25),
                Some(rust_decimal::Decimal::from(10_000)),
                Some(rust_decimal::Decimal::from(10)),
            )
            .unwrap();
        let intent = ports::OrderIntent::prediction_market(
            ports::OrderIntentSpec {
                symbol: Symbol::new("prediction-token"),
                side: Side::Buy,
                quantity: Quantity::from_f64(1.0).unwrap(),
                order_type: OrderType::Limit,
                price: Some(Price::from_f64(0.5).unwrap()),
                time_in_force: hft_core::TimeInForce::IOC,
                strategy_id: "prediction".into(),
            },
            VenueId::POLYMARKET,
        );
        assert!(
            engine.submit_order_intent(intent.clone()).is_err(),
            "unknown protocols default to canonical price protection"
        );
        engine.set_execution_price_protection(HashMap::from([(
            VenueId::POLYMARKET,
            ports::ExecutionPriceProtection::VenueQuote,
        )]));
        engine.submit_order_intent(intent).unwrap();
        let envelope = worker_queues.receive_envelopes().pop().unwrap();
        assert!(envelope.price_reference.is_none());
        assert_eq!(
            worker_queues.validate_execution_market_reference(
                &envelope,
                envelope.lifecycle.created_ts,
                ports::ExecutionPriceProtection::VenueQuote
            ),
            Ok(())
        );
        assert!(matches!(
            worker_queues.validate_execution_market_reference(
                &envelope,
                envelope.lifecycle.valid_until,
                ports::ExecutionPriceProtection::VenueQuote
            ),
            Err(ports::OrderIntentRejectReason::Expired { .. })
        ));
        assert_eq!(
            worker_queues
                .validate_current_market_reference(&envelope, envelope.lifecycle.created_ts),
            Err(ports::OrderIntentRejectReason::MissingSlippageReference)
        );
    }

    #[test]
    fn emergency_mode_cannot_be_downgraded_to_pause() {
        let mut engine = Engine::new(EngineConfig::default());
        engine.emergency_exit();

        engine.pause_trading();

        assert_eq!(engine.trading_mode(), TradingMode::Emergency);
    }

    #[test]
    fn emergency_mode_cannot_be_downgraded_to_degraded() {
        let mut engine = Engine::new(EngineConfig::default());
        let (engine_queues, _worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(engine_queues);
        engine.emergency_exit();

        engine.enter_degrade_mode();
        engine.resume_trading();
        engine.set_trading_mode(TradingMode::Degraded);
        engine.set_trading_mode(TradingMode::Normal);

        assert_eq!(engine.trading_mode(), TradingMode::Emergency);
        assert!(matches!(
            engine.submit_order_intent(test_intent()),
            Err(HftError::Risk(_))
        ));
    }

    #[test]
    fn paused_mode_cannot_be_changed_to_degraded_locally() {
        let mut engine = Engine::new(EngineConfig::default());
        engine.pause_trading();

        engine.enter_degrade_mode();

        assert_eq!(engine.trading_mode(), TradingMode::Paused);
    }

    #[test]
    fn strategy_cancel_requests_route_to_execution_control_worker() {
        use hft_core::OrderId;

        struct CancelEmittingStrategy {
            cancels: Vec<OrderId>,
        }
        impl Strategy for CancelEmittingStrategy {
            fn on_market_event(
                &mut self,
                _event: &MarketEvent,
                _account: &AccountView,
            ) -> Vec<ports::OrderIntent> {
                self.cancels.push(OrderId("ord-from-market".to_string()));
                Vec::new()
            }
            fn on_execution_event(
                &mut self,
                _event: &ExecutionEvent,
                _account: &AccountView,
            ) -> Vec<ports::OrderIntent> {
                Vec::new()
            }
            fn observe_execution_state(&mut self, _event: &ExecutionEvent, _account: &AccountView) {
                self.cancels.push(OrderId("ord-from-exec".to_string()));
            }
            fn drain_cancel_requests(&mut self) -> Vec<OrderId> {
                std::mem::take(&mut self.cancels)
            }
            fn name(&self) -> &str {
                "cancel-emitter"
            }
        }

        let mut engine = Engine::new(EngineConfig::default());
        let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
        engine.set_execution_control_sender(control_tx);
        engine.register_strategy(CancelEmittingStrategy { cancels: vec![] });
        engine.set_strategy_venue_mapping(HashMap::from([(
            "cancel-emitter".to_string(),
            VenueId::BYBIT_LINEAR,
        )]));

        let now = now_micros();
        engine.pending_market_events.push(PendingMarketEvent {
            input: PendingStrategyInput::Market(MarketEvent::Bar(AggregatedBar {
                symbol: Symbol::new("BTCUSDT"),
                interval_ms: 60_000,
                open_time: now,
                close_time: now,
                open: Price::from_f64(100.0).unwrap(),
                high: Price::from_f64(100.0).unwrap(),
                low: Price::from_f64(100.0).unwrap(),
                close: Price::from_f64(100.0).unwrap(),
                volume: Quantity::from_f64(1.0).unwrap(),
                quote_volume: Some(Decimal::from(100)),
                trade_count: 1,
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: Default::default(),
            })),
            received_at: now,
            capture_boundary: LatencyCaptureBoundary::AdapterPublish,
            book: None,
            canonical_book: None,
        });
        engine
            .run_strategies_sync(&mut EngineTickResult::default())
            .unwrap();

        let cmd1 = control_rx.try_recv().expect("cancel command from market");
        match cmd1 {
            execution_worker::ControlCommand::CancelOrders { targets, scope, .. } => {
                assert!(matches!(scope, execution_worker::CancelScope::Explicit));
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].order_id, OrderId("ord-from-market".to_string()));
                assert_eq!(targets[0].venue, Some(VenueId::BYBIT_LINEAR));
            }
            other => panic!("expected CancelOrders, got {other:?}"),
        }

        // Also verify drain_cancel_requests after observe_execution_state
        engine
            .handle_execution_event(&ExecutionEvent::OrderAck {
                order_id: OrderId("ord-from-market".to_string()),
                timestamp: now,
            })
            .unwrap();
        let cmd2 = control_rx.try_recv().expect("cancel command from exec");
        match cmd2 {
            execution_worker::ControlCommand::CancelOrders { targets, scope, .. } => {
                assert!(matches!(scope, execution_worker::CancelScope::Explicit));
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].order_id, OrderId("ord-from-exec".to_string()));
            }
            other => panic!("expected CancelOrders, got {other:?}"),
        }
    }

    #[test]
    fn fill_realized_pnl_delta_updates_risk_manager_on_account_update() {
        use hft_core::OrderId;

        struct AccountUpdateRecorder {
            updates: std::sync::Arc<std::sync::Mutex<Vec<(Decimal, Decimal, Timestamp)>>>,
        }
        impl ports::RiskManager for AccountUpdateRecorder {
            fn review_envelopes_with_venue_specs(
                &mut self,
                envelopes: Vec<OrderIntentEnvelope>,
                _context: ports::RiskReviewContext<'_>,
                _venue_specs: &HashMap<VenueId, ports::VenueSpec>,
            ) -> Vec<OrderIntentEnvelope> {
                envelopes
            }
            fn on_execution_event(&mut self, _event: &ExecutionEvent) {}
            fn on_account_update(
                &mut self,
                account: &AccountView,
                realized_pnl_delta: Decimal,
                timestamp: Timestamp,
            ) {
                self.updates.lock().unwrap().push((
                    account.equity(),
                    realized_pnl_delta,
                    timestamp,
                ));
            }
            fn emergency_stop(&mut self) -> Result<(), HftError> {
                Ok(())
            }
            fn get_risk_metrics(&self) -> HashMap<String, Decimal> {
                HashMap::new()
            }
            fn should_halt_trading(&self, _account: &AccountView) -> bool {
                false
            }
            fn risk_metrics(&self) -> ports::RiskMetrics {
                ports::RiskMetrics {
                    max_drawdown: Decimal::ZERO,
                    current_drawdown: Decimal::ZERO,
                    var_1d: Decimal::ZERO,
                    leverage: Decimal::ZERO,
                    concentration_risk: Decimal::ZERO,
                    order_rate: Decimal::ZERO,
                    last_update: 0,
                }
            }
        }

        let updates = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut engine = Engine::new(EngineConfig::default());
        engine.set_portfolio_manager(Box::new(portfolio_core::Portfolio::with_cash_balance(
            Decimal::from(1_000),
        )));
        engine.set_order_manager(Box::new(oms_core::OmsCore::new()));
        engine.register_risk_manager(AccountUpdateRecorder {
            updates: std::sync::Arc::clone(&updates),
        });

        let sym = Symbol::new("BTCUSDT");
        let buy_id = OrderId("buy-1".to_string());
        let sell_id = OrderId("sell-1".to_string());
        let account_id = Some(hft_core::AccountId("paper-acct".to_string()));
        engine
            .handle_execution_event(&ExecutionEvent::OrderNew {
                order_id: buy_id.clone(),
                client_order_id: Some("cid-buy-1".to_string()),
                account_id: account_id.clone(),
                symbol: sym.clone(),
                side: Side::Buy,
                quantity: Quantity(Decimal::from(2)),
                requested_price: Some(Price(Decimal::from(100))),
                arrival_price: None,
                timestamp: 1000,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "s1".to_string(),
            })
            .unwrap();
        engine
            .handle_execution_event(&ExecutionEvent::Fill {
                order_id: buy_id,
                price: Price(Decimal::from(100)),
                quantity: Quantity(Decimal::from(2)),
                timestamp: 2000,
                fill_id: "f-buy".to_string(),
            })
            .unwrap();
        engine
            .handle_execution_event(&ExecutionEvent::OrderNew {
                order_id: sell_id.clone(),
                client_order_id: Some("cid-sell-1".to_string()),
                account_id,
                symbol: sym,
                side: Side::Sell,
                quantity: Quantity(Decimal::from(2)),
                requested_price: Some(Price(Decimal::from(90))),
                arrival_price: None,
                timestamp: 3000,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "s1".to_string(),
            })
            .unwrap();
        engine
            .handle_execution_event(&ExecutionEvent::Fill {
                order_id: sell_id,
                price: Price(Decimal::from(90)),
                quantity: Quantity(Decimal::from(2)),
                timestamp: 4000,
                fill_id: "f-sell".to_string(),
            })
            .unwrap();

        let recorded = updates.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0], (Decimal::from(1_000), Decimal::ZERO, 2000));
        assert_eq!(recorded[1], (Decimal::from(980), Decimal::from(-20), 4000));
    }

    #[test]
    fn confirmed_exchange_bars_pass_through_without_synthetic_trade_bar_collision() {
        struct BarRecorder {
            bars: std::sync::Arc<std::sync::Mutex<Vec<AggregatedBar>>>,
        }
        impl Strategy for BarRecorder {
            fn on_market_event(
                &mut self,
                event: &MarketEvent,
                _account: &AccountView,
            ) -> Vec<ports::OrderIntent> {
                if let MarketEvent::Bar(bar) = event {
                    self.bars.lock().unwrap().push(bar.clone());
                }
                Vec::new()
            }
            fn on_execution_event(
                &mut self,
                _event: &ExecutionEvent,
                _account: &AccountView,
            ) -> Vec<ports::OrderIntent> {
                Vec::new()
            }
            fn name(&self) -> &str {
                "bar-recorder"
            }
        }

        let bars = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut engine = Engine::new(EngineConfig::default());
        engine.register_strategy(BarRecorder {
            bars: std::sync::Arc::clone(&bars),
        });
        let ingestion_config = IngestionConfig {
            stale_threshold_us: u64::MAX,
            ..Default::default()
        };
        let (mut ingester, mut consumer) = dataflow::EventIngester::new(ingestion_config);
        consumer.set_trade_stream_mode(TradeStreamMode::None);
        engine.register_event_consumer(consumer);

        let t0 = 1_765_152_000_000_000u64;
        let t1 = t0 + 60_000_000;
        ingester
            .ingest(MarketEvent::Trade(Trade {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: t0 + 10_000_000,
                price: Price::from_f64(100.0).unwrap(),
                quantity: Quantity::from_f64(1.0).unwrap(),
                side: Side::Buy,
                trade_id: "t1".to_string(),
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: Default::default(),
                aggregate: None,
            }))
            .unwrap();
        ingester
            .ingest(MarketEvent::Trade(Trade {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: t1 + 5_000_000,
                price: Price::from_f64(101.0).unwrap(),
                quantity: Quantity::from_f64(1.0).unwrap(),
                side: Side::Buy,
                trade_id: "t2".to_string(),
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: Default::default(),
                aggregate: None,
            }))
            .unwrap();
        ingester
            .ingest(MarketEvent::Bar(AggregatedBar {
                symbol: Symbol::new("BTCUSDT"),
                interval_ms: 60_000,
                open_time: t0,
                close_time: t1,
                open: Price::from_f64(100.0).unwrap(),
                high: Price::from_f64(102.0).unwrap(),
                low: Price::from_f64(99.0).unwrap(),
                close: Price::from_f64(101.0).unwrap(),
                volume: Quantity::from_f64(50.0).unwrap(),
                quote_volume: Some(Decimal::from(5050)),
                trade_count: 0,
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: Default::default(),
            }))
            .unwrap();

        engine.tick().unwrap();
        let seen = bars.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "only the confirmed exchange bar must arrive");
        assert_eq!(seen[0].quote_volume, Some(Decimal::from(5050)));
        assert_eq!(seen[0].open_time, t0);
        assert_eq!(seen[0].close_time, t1);
    }

    #[test]
    fn paused_trading_mode_blocks_opening_entries_but_allows_verified_reduce_only_exits() {
        use hft_core::{OrderId, TimeInForce};
        use ports::{BookLevel, MarketSnapshot};

        struct DualIntentStrategy {
            emit_open: bool,
            emit_valid_close: bool,
            emit_invalid_close: bool,
        }

        impl Strategy for DualIntentStrategy {
            fn intent_is_reduce_only(&self, intent: &ports::OrderIntent) -> bool {
                intent.side == Side::Sell
            }

            fn on_market_event(
                &mut self,
                _event: &MarketEvent,
                _account: &AccountView,
            ) -> Vec<ports::OrderIntent> {
                let mut intents = Vec::new();
                if self.emit_open {
                    intents.push(ports::OrderIntent {
                        symbol: Symbol::new("ETHUSDT"),
                        asset_class: hft_core::AssetClass::Crypto,
                        product_type: hft_core::ProductType::Perp,
                        compliance_context: Default::default(),
                        side: Side::Buy,
                        quantity: Quantity(Decimal::ONE),
                        order_type: OrderType::Limit,
                        price: Some(Price(Decimal::from(100))),
                        time_in_force: TimeInForce::PostOnly,
                        strategy_id: "dual-strat".to_string(),
                        target_venue: Some(VenueId::BYBIT_LINEAR),
                    });
                }
                if self.emit_valid_close {
                    intents.push(ports::OrderIntent {
                        symbol: Symbol::new("BTCUSDT"),
                        asset_class: hft_core::AssetClass::Crypto,
                        product_type: hft_core::ProductType::Perp,
                        compliance_context: Default::default(),
                        side: Side::Sell,
                        quantity: Quantity(Decimal::from(2)),
                        order_type: OrderType::Limit,
                        price: Some(Price(Decimal::from(90))),
                        time_in_force: TimeInForce::IOC,
                        strategy_id: "dual-strat".to_string(),
                        target_venue: Some(VenueId::BYBIT_LINEAR),
                    });
                }
                if self.emit_invalid_close {
                    // Flat symbol reduce_only close must still be rejected in Paused mode!
                    intents.push(ports::OrderIntent {
                        symbol: Symbol::new("SOLUSDT"),
                        asset_class: hft_core::AssetClass::Crypto,
                        product_type: hft_core::ProductType::Perp,
                        compliance_context: Default::default(),
                        side: Side::Sell,
                        quantity: Quantity(Decimal::ONE),
                        order_type: OrderType::Limit,
                        price: Some(Price(Decimal::from(90))),
                        time_in_force: TimeInForce::IOC,
                        strategy_id: "dual-strat".to_string(),
                        target_venue: Some(VenueId::BYBIT_LINEAR),
                    });
                }
                intents
            }

            fn on_execution_event(
                &mut self,
                _event: &ExecutionEvent,
                _account: &AccountView,
            ) -> Vec<ports::OrderIntent> {
                Vec::new()
            }

            fn name(&self) -> &str {
                "dual-strat"
            }
        }

        let mut engine = Engine::new(EngineConfig {
            intent_max_latency_us: 60_000_000,
            aggregation_symbols: vec![
                Symbol::new("BTCUSDT"),
                Symbol::new("ETHUSDT"),
                Symbol::new("SOLUSDT"),
            ],
            ..Default::default()
        });
        engine
            .set_intent_execution_limits(
                Some(250),
                Some(Decimal::from(250)),
                Some(Decimal::from(1_000)),
            )
            .unwrap();
        let (engine_queues, mut worker_queues) =
            execution_queues::create_execution_queues(execution_queues::ExecutionQueueConfig {
                intent_queue_capacity: 64,
                event_queue_capacity: 64,
                ..Default::default()
            });
        engine.set_execution_queues(engine_queues);
        let now_us = now_micros();
        let mut portfolio = portfolio_core::Portfolio::with_cash_balance(Decimal::from(1_000));
        portfolio.register_order(
            OrderId("seed-open-1".to_string()),
            Symbol::new("BTCUSDT"),
            Side::Buy,
        );
        portfolio.on_execution_event(&ExecutionEvent::Fill {
            order_id: OrderId("seed-open-1".to_string()),
            price: Price(Decimal::from(100)),
            quantity: Quantity(Decimal::from(2)),
            timestamp: now_us + 1,
            fill_id: "seed-fill-1".to_string(),
        });
        engine.set_order_manager(Box::new(oms_core::OmsCore::new()));
        engine.set_portfolio_manager(Box::new(portfolio));
        engine.register_strategy(DualIntentStrategy {
            emit_open: true,
            emit_valid_close: true,
            emit_invalid_close: true,
        });

        let (mut ingester, consumer) = dataflow::EventIngester::new(IngestionConfig {
            stale_threshold_us: u64::MAX,
            ..Default::default()
        });
        engine.register_event_consumer(consumer);

        // Enter TradingMode::Paused (Sentinel pause).
        engine.pause_trading();
        assert_eq!(engine.trading_mode(), TradingMode::Paused);

        assert_eq!(
            engine
                .get_account_view()
                .positions
                .get(&Symbol::new("BTCUSDT"))
                .map(|p| p.quantity.0),
            Some(Decimal::from(2)),
            "seeded portfolio must hold BTCUSDT=2"
        );

        // Provide fresh BBO for BTCUSDT and SOLUSDT so IOC arrival quotes are available.
        let snap_now_us = now_micros();
        for sym in ["BTCUSDT", "ETHUSDT", "SOLUSDT"] {
            ingester
                .ingest(MarketEvent::Snapshot(MarketSnapshot {
                    symbol: Symbol::new(sym),
                    timestamp: snap_now_us,
                    bids: vec![BookLevel {
                        price: Price(Decimal::from(91)),
                        quantity: Quantity(Decimal::from(100)),
                    }],
                    asks: vec![BookLevel {
                        price: Price(Decimal::from(92)),
                        quantity: Quantity(Decimal::from(100)),
                    }],
                    sequence: 1,
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: hft_core::MarketDataTimestamps {
                        exchange_event: Some(hft_core::ExchangeEventTimestamp::new(snap_now_us)),
                        exchange_trade: None,
                        local_receive: Some(hft_core::LocalReceiveTimestamp::new(snap_now_us)),
                    },
                    provider_identity: None,
                }))
                .unwrap();
        }
        let tick = engine.tick().unwrap();
        let envelopes = worker_queues.receive_envelopes();
        assert!(
            !envelopes.is_empty(),
            "Paused mode must retain verified reduce_only closing intents; tick={tick:?}, stats={:?}",
            engine.get_statistics()
        );
        assert!(
            envelopes.iter().all(|e| e.lifecycle.reduce_only && e.intent.symbol == Symbol::new("BTCUSDT")),
            "Paused mode must block opening ETHUSDT and invalid flat SOLUSDT reduce_only, allowing only verified BTCUSDT close"
        );

        // TradingMode::Emergency must still block ALL intents (including reduce_only).
        engine.set_trading_mode(TradingMode::Emergency);
        assert_eq!(engine.trading_mode(), TradingMode::Emergency);
        ingester
            .ingest(MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: now_us + 2_000,
                bids: vec![BookLevel {
                    price: Price(Decimal::from(91)),
                    quantity: Quantity(Decimal::from(100)),
                }],
                asks: vec![BookLevel {
                    price: Price(Decimal::from(92)),
                    quantity: Quantity(Decimal::from(100)),
                }],
                sequence: 2,
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: Default::default(),
                provider_identity: None,
            }))
            .unwrap();
        engine.tick().unwrap();
        assert!(
            worker_queues.receive_envelopes().is_empty(),
            "Emergency mode must block all intents"
        );
    }

    #[test]
    fn oms_and_portfolio_lifecycle_scales_o1_with_bounded_terminal_pruning() {
        use hft_core::OrderId;
        let mut engine = Engine::new(EngineConfig::default());
        engine.set_order_manager(Box::new(oms_core::OmsCore::new()));
        engine.set_portfolio_manager(Box::new(portfolio_core::Portfolio::with_cash_balance(
            Decimal::from(100_000),
        )));
        engine.set_final_cancellation_venues(HashSet::from([VenueId::BYBIT_LINEAR]));

        let account_id = AccountId("acc-o1".to_string());
        let symbol = Symbol::new("BTCUSDT");

        let run_batch = |eng: &mut Engine, start_idx: usize, count: usize| {
            for i in start_idx..(start_idx + count) {
                let oid = OrderId(format!("ord-{i}"));
                let new_ev = ExecutionEvent::OrderNew {
                    order_id: oid.clone(),
                    client_order_id: None,
                    symbol: symbol.clone(),
                    side: Side::Buy,
                    quantity: Quantity(Decimal::ONE),
                    requested_price: Some(Price(Decimal::from(100))),
                    arrival_price: Some(Price(Decimal::from(100))),
                    timestamp: 1_000 + i as u64,
                    venue: Some(VenueId::BYBIT_LINEAR),
                    strategy_id: "strat-o1".to_string(),
                    account_id: Some(account_id.clone()),
                };
                eng.handle_execution_report(
                    &new_ev,
                    execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
                )
                .unwrap();

                if i % 10 == 0 {
                    let fill_ev = ExecutionEvent::Fill {
                        order_id: oid.clone(),
                        price: Price(Decimal::from(100)),
                        quantity: Quantity(Decimal::ONE),
                        timestamp: 1_001 + i as u64,
                        fill_id: format!("fill-{i}"),
                    };
                    eng.handle_execution_report(
                        &fill_ev,
                        execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
                    )
                    .unwrap();
                } else {
                    let cancel_ev = ExecutionEvent::OrderCanceled {
                        order_id: oid.clone(),
                        timestamp: 1_001 + i as u64,
                    };
                    eng.handle_execution_report(
                        &cancel_ev,
                        execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
                    )
                    .unwrap();
                }
            }
        };

        // Warm 50 terminal orders, then grow to 5,050 terminal orders.
        run_batch(&mut engine, 0, 50);
        let after_50 = engine.order_manager.as_ref().unwrap().export_state().len();
        assert_eq!(after_50, 50);

        run_batch(&mut engine, 50, 5_000);
        let retained_orders = engine.order_manager.as_ref().unwrap().export_state().len();
        assert!(
            retained_orders <= OMS_MAX_RETAINED_TERMINAL_ORDERS,
            "OMS retained orders {retained_orders} must stay bounded <= {OMS_MAX_RETAINED_TERMINAL_ORDERS}"
        );
        assert!(
            engine.order_account_map.len() <= OMS_MAX_RETAINED_TERMINAL_ORDERS,
            "order_account_map len {} must stay bounded",
            engine.order_account_map.len()
        );
        assert!(
            engine.order_submit_ts.len() <= OMS_MAX_RETAINED_TERMINAL_ORDERS,
            "order_submit_ts len {} must stay bounded",
            engine.order_submit_ts.len()
        );
        // Most recent terminal order is still retained for late-event idempotency.
        assert!(engine
            .order_manager
            .as_ref()
            .unwrap()
            .order_risk_view(&OrderId("ord-5049".to_string()))
            .is_some());
        // Oldest terminal order was pruned.
        assert!(engine
            .order_manager
            .as_ref()
            .unwrap()
            .order_risk_view(&OrderId("ord-0".to_string()))
            .is_none());

        // Verify targeted rollback still restores OMS when Portfolio rejects a conflicting fill.
        let bad_oid = OrderId("ord-rollback-check".to_string());
        let reg_ev = ExecutionEvent::OrderNew {
            order_id: bad_oid.clone(),
            client_order_id: None,
            symbol: symbol.clone(),
            side: Side::Buy,
            quantity: Quantity(Decimal::ONE),
            requested_price: Some(Price(Decimal::from(100))),
            arrival_price: Some(Price(Decimal::from(100))),
            timestamp: 99_999,
            venue: Some(VenueId::BYBIT_LINEAR),
            strategy_id: "strat-o1".to_string(),
            account_id: Some(account_id),
        };
        engine
            .handle_execution_report(
                &reg_ev,
                execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
            )
            .unwrap();
        // Conflicting OrderNew with different side on same order_id fails OMS registration cleanly.
        let conflict_ev = ExecutionEvent::OrderNew {
            order_id: bad_oid.clone(),
            client_order_id: None,
            symbol,
            side: Side::Sell,
            quantity: Quantity(Decimal::ONE),
            requested_price: Some(Price(Decimal::from(100))),
            arrival_price: Some(Price(Decimal::from(100))),
            timestamp: 100_000,
            venue: Some(VenueId::BYBIT_LINEAR),
            strategy_id: "strat-o1".to_string(),
            account_id: None,
        };
        assert!(engine
            .handle_execution_report(
                &conflict_ev,
                execution_queues::ExecutionReportOrigin::PrivateOrUnknown
            )
            .is_err());
        assert_eq!(
            engine
                .order_manager
                .as_ref()
                .unwrap()
                .order_risk_view(&bad_oid)
                .unwrap()
                .status,
            ports::OrderStatus::New
        );
    }

    #[test]
    fn engine_updates_lockfree_telemetry_and_streams_spsc_records() {
        let mut engine = Engine::new(EngineConfig::default());
        let telemetry = engine.telemetry();
        let (producer, mut consumer) = create_telemetry_event_ring(16, Arc::clone(&telemetry));
        engine.set_telemetry_event_producer(producer);

        engine.tick().unwrap();
        assert_eq!(telemetry.counters.cycle_count.load(Ordering::Relaxed), 1);

        let account = AccountId("paper-1".to_string());
        let order_id = hft_core::OrderId("ord-telemetry-1".to_string());
        let symbol = Symbol::new("BTCUSDT");
        engine
            .handle_execution_report(
                &ExecutionEvent::OrderNew {
                    order_id: order_id.clone(),
                    client_order_id: None,
                    symbol: symbol.clone(),
                    side: Side::Buy,
                    quantity: Quantity(Decimal::ONE),
                    requested_price: Some(Price(Decimal::from(50_000))),
                    arrival_price: None,
                    timestamp: 10_000,
                    venue: Some(VenueId::BYBIT_LINEAR),
                    strategy_id: "strat-1".to_string(),
                    account_id: Some(account),
                },
                execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
            )
            .unwrap();
        engine
            .handle_execution_report(
                &ExecutionEvent::OrderAck {
                    order_id: order_id.clone(),
                    timestamp: 10_250,
                },
                execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
            )
            .unwrap();
        engine
            .handle_execution_report(
                &ExecutionEvent::OrderCanceled {
                    order_id: order_id.clone(),
                    timestamp: 10_500,
                },
                execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
            )
            .unwrap();

        let snap = telemetry.snapshot();
        assert_eq!(snap.counters.orders_submitted, 1);
        assert_eq!(snap.counters.orders_ack, 1);
        assert_eq!(snap.counters.orders_canceled, 1);

        let mut drained = Vec::new();
        assert_eq!(consumer.drain_batch(&mut drained, 16), 3);
        assert!(matches!(
            &drained[0],
            TelemetryEventRecord::OrderSubmitted { order_id: id, .. } if id == "ord-telemetry-1"
        ));
        assert!(matches!(
            &drained[1],
            TelemetryEventRecord::OrderAck {
                order_id: id,
                ack_latency_us: Some(250),
                ..
            } if id == "ord-telemetry-1"
        ));
        assert!(matches!(
            &drained[2],
            TelemetryEventRecord::OrderCancel { order_id: id, .. } if id == "ord-telemetry-1"
        ));
    }
}
