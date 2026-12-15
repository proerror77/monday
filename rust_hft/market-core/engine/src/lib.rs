//! Single-writer engine loop（骨架）
//! - Ingest bounded rings from I/O
//! - Aggregate L2 TopN and Bars
//! - Publish snapshots via snapshot crate
//! - Route: Strategy -> Risk -> Execution

#![forbid(unsafe_code)]

pub mod adapter_bridge;
pub mod aggregation;
mod canonical_book;
mod canonical_book_query;
pub mod dataflow;
mod engine_decision;
mod engine_dispatch;
mod engine_execution;
mod engine_markouts;
mod engine_order_lifecycle;
mod engine_replay;
mod engine_replay_dispatch;
mod engine_routes;
mod engine_setup;
mod engine_state;
mod engine_submit;
mod engine_telemetry;
mod engine_tick;
pub mod execution_control;
pub mod execution_queues;
pub mod execution_worker;
pub mod feed_validity;
mod feed_validity_types;
pub mod latency_monitor;
pub mod markouts;
mod markouts_history;
mod markouts_microprice;
mod markouts_state;
pub mod rate_budget;
pub mod telemetry;
mod telemetry_markouts;
mod telemetry_ring;
mod top_n_snapshot;

#[cfg(test)]
pub(crate) mod tests;

use aggregation::{AggregationEngine, MarketView, TopNSnapshot};
use dataflow::{EventConsumer, IngestionConfig};
use execution_queues::EngineQueues;
use hft_core::{now_micros, AccountId, Symbol, Timestamp, VenueId};
use latency_monitor::{LatencyMonitor, LatencyMonitorConfig};
use ports::Trade as MarketTrade;
use ports::{AccountView, ExecutionClient, Strategy, VenueSpec};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use snapshot::SnapshotContainer;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::{broadcast, Notify};

// Re-export key engine and canonical ledger types
pub use account_ledger::{
    AccountLedger, LedgerAction, LedgerCheckpoint, LedgerError, LedgerInstrument, LedgerOrder,
    LedgerOrderState, LedgerOrderView, LedgerPosition, LedgerPositionView,
    LedgerReconciliationView, LedgerReservation, LedgerTransition, LedgerTransitionKind,
    LedgerView, RejectionOrigin,
};
pub use adapter_bridge::{AdapterBridge, AdapterBridgeConfig};
pub use canonical_book_query::{CanonicalBboTicks, CanonicalL2Probe, CanonicalTopNTicks};
pub use dataflow::{BackpressurePolicy, BackpressureStatus, FlipPolicy};
pub use engine_replay::DeterministicPacketOutput;
pub use engine_telemetry::EngineReadHandles;
pub use execution_control::{ExecutionControlHandle, RuntimeReconciliationReport};
pub use execution_queues::{
    create_execution_queues, ExecutionQueueConfig, LifecycleIntentSubmitError, WorkerQueues,
};
pub use execution_worker::{
    spawn_execution_worker, ExecutionWorker, ExecutionWorkerBuilder, ExecutionWorkerConfig,
};
pub use feed_validity::{
    FeedTransitionOutcome, FeedValidity, FeedValidityConfig, FeedValidityGate, FeedValiditySummary,
    StaleReason,
};
pub use markouts::{
    compute_own_order_excluded_bbo, compute_own_order_excluded_bbo_from_levels,
    compute_own_order_excluded_microprice, compute_own_order_excluded_microprice_from_levels,
    format_markout_bps, FillMarkoutSnapshot, FillMarkoutTracker, MarkoutBookSample,
    MarkoutFillInput, MarkoutTop16Book, MaturedFillMarkout, MARKOUT_BOOK_HISTORY_CAP,
    MARKOUT_HORIZONS_US, MARKOUT_HORIZON_COUNT, MARKOUT_TOP_LEVELS, MAX_MATURED_MARKOUT_RECORDS,
    MAX_PENDING_MARKOUT_FILLS, STALE_MARKOUT_EXPIRY_US,
};
pub use telemetry::{
    create_telemetry_event_ring, EngineTelemetry, EngineTelemetrySnapshot, HotAtomicCounters,
    HotCountersSnapshot, MarkoutTelemetryAtomic, ReadinessDetail, SelectivityCountersAtomic,
    SelectivityCountersSnapshot, TelemetryEventConsumer, TelemetryEventProducer,
    TelemetryEventRecord, DEFAULT_TELEMETRY_EVENT_RING_CAPACITY,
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

const OMS_MAX_RETAINED_TERMINAL_ORDERS: usize =
    account_ledger::DEFAULT_MAX_RETAINED_TERMINAL_ORDERS;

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
    pub feed_validity: FeedValidityConfig,
}

// Kept inline to avoid per-event heap allocation on the engine dispatch hot path.
#[allow(clippy::large_enum_variant)]
enum PendingStrategyInput {
    Market(ports::MarketEvent),
    Clock(Timestamp),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingMarkoutSample {
    pub(crate) ts_us: Timestamp,
    pub(crate) microprice: markouts_state::LazyMicroprice,
    pub(crate) is_synthetic: bool,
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
    /// Event-time own-order-excluded Top-16 microprice captured immediately after Phase 1 apply.
    markout_sample: Option<PendingMarkoutSample>,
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
            feed_validity: FeedValidityConfig::default(),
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
    /// Unified per-`(VenueId, Symbol)` market-feed validity gate.
    feed_validity: FeedValidityGate,
    /// Last synced `(active_fault_count, oldest_fault_since_us)` pushed to `EngineTelemetry`.
    last_synced_feed_fault: (usize, u64),
    /// Reused scratch buffer for silence-timeout evaluations.
    feed_silence_buf: Vec<hft_core::VenueSymbol>,
    /// Last timestamp when `AggregationEngine::cleanup_stale_data` ran.
    last_stale_cleanup_us: Timestamp,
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
    execution_price_protection: FxHashMap<VenueId, ports::ExecutionPriceProtection>,
    /// Single-writer canonical in-process ledger owning orders, positions, cash/PnL,
    /// reservations, fill/fee idempotency, and exchange reconciliation state.
    account_ledger: AccountLedger,
    ledger_configured: bool,
    final_cancel_venues: HashSet<VenueId>,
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
    /// Lock-free wakeup flag paired with `wakeup_notify` for zero-futex pinned spin-wait loops.
    wakeup_flag: Arc<AtomicBool>,
    /// 訂單提交時間（用於 Ack/Fill 延遲計算）
    order_submit_ts: FxHashMap<hft_core::OrderId, u64>,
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
    routes: engine_routes::StrategyRoutes,
    routes_dirty: bool,
    /// 策略實例 ID 列表（與 strategies Vec 順序對應，用於事件過濾）
    strategy_instance_ids: Vec<String>,
    /// 已禁用的策略索引集合（索引對應 strategies Vec）
    disabled_strategy_indices: std::collections::HashSet<usize>,
    /// 策略到帳戶映射（Phase 1：由 runtime 配置）
    strategy_account_mapping: FxHashMap<String, hft_core::AccountId>,
    /// Pre-indexed `strategy_idx -> Option<AccountId>` for O(1) hot-path account resolution.
    strategy_account_by_idx: Vec<Option<hft_core::AccountId>>,
    /// Reusable scratch buffer for feed-fault cancel requests during `tick()`.
    pending_feed_cancels_buf: Vec<engine_order_lifecycle::FeedCancelRequest>,
    /// Reusable scratch buffer for strategy delivery feedback during `run_strategies_sync()`.
    delivery_feedback_buf: Vec<(usize, ports::OrderIntent, String)>,
    /// Reusable scratch buffer for strategy cancel requests during `run_strategies_sync()`.
    strategy_cancels_buf: Vec<(usize, Vec<hft_core::OrderId>)>,
    /// Limits copied from a verified deployment envelope and attached to every generated intent.
    intent_max_slippage_bps: Option<i32>,
    intent_max_order_notional: Option<rust_decimal::Decimal>,
    intent_max_order_quantity: Option<rust_decimal::Decimal>,
    /// Per-engine deterministic sequence counter used by virtual-clock replay.
    replay_intent_seq: u64,
    /// Synchronous cancel sink armed only during deterministic replay steps.
    replay_cancel_sink: Option<(Timestamp, Vec<hft_core::OrderId>)>,
    replay_book_frame_ts_us: Option<Timestamp>,
    /// Deterministic event-time multi-horizon fill markout tracker (zero wall-clock calls).
    markout_tracker: markouts::FillMarkoutTracker,
    /// Reusable scratch buffer for newly matured fill markouts.
    matured_markouts_buf: Vec<markouts::MaturedFillMarkout>,
    /// Reusable scratch buffer for incremental ledger mark-to-market price updates.
    mark_prices_buf: Vec<(Symbol, hft_core::Price)>,
    /// True after `set_account_ledger` until the next snapshot syncs all active book marks.
    mark_prices_full_sync_needed: bool,
    /// Standby `MarketView` recycled from `ArcSwap::swap` for O(dirty) zero-clone publishes.
    standby_market_view: Option<Arc<MarketView>>,
    /// Exact `snapshot_version` held by `standby_market_view` when guaranteed synchronized.
    standby_market_view_version: Option<u64>,
    /// Orderbook keys modified on the most recently published `MarketView` (diff for standby).
    last_published_orderbook_keys: Vec<hft_core::VenueSymbol>,
}

impl Engine {
    pub fn new(config: EngineConfig) -> Self {
        Self::new_with_selectivity(config, Arc::new(SelectivityCountersAtomic::default()))
    }

    /// Construct an engine anchored at an explicit deterministic start timestamp
    /// (zero wall-clock queries during initialization).
    pub fn new_deterministic(config: EngineConfig, start_time_us: Timestamp) -> Self {
        Self::new_internal(
            config,
            Arc::new(SelectivityCountersAtomic::default()),
            start_time_us,
        )
    }

    pub fn new_with_selectivity(
        config: EngineConfig,
        selectivity: Arc<SelectivityCountersAtomic>,
    ) -> Self {
        Self::new_internal(config, selectivity, now_micros())
    }

    fn new_internal(
        config: EngineConfig,
        selectivity: Arc<SelectivityCountersAtomic>,
        start_time_us: Timestamp,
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

        let latency_monitor = Arc::new(LatencyMonitor::new_at(
            config.latency_monitor.clone(),
            start_time_us,
        ));
        let telemetry = Arc::new(EngineTelemetry::with_selectivity(
            start_time_us,
            selectivity,
        ));
        let aggregation_stale_threshold_us = if config.ingestion.stale_threshold_us == u64::MAX {
            u64::MAX
        } else {
            config
                .feed_validity
                .silence_limit_us
                .max(config.ingestion.stale_threshold_us)
        };
        let aggregation_engine =
            AggregationEngine::with_config(config.top_n.max(1), aggregation_stale_threshold_us);
        let feed_validity = FeedValidityGate::new(config.feed_validity);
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
            feed_validity,
            last_synced_feed_fault: (0, 0),
            feed_silence_buf: Vec::new(),
            last_stale_cleanup_us: start_time_us,
            market_snapshots: SnapshotContainer::new(initial_market_view),
            account_snapshots: SnapshotContainer::new(initial_account_view),
            runtime_truth_snapshots: SnapshotContainer::new(RuntimeTruthStatus::default()),
            strategies: Vec::new(),
            risk_manager: None,
            venue_specs: VenueSpec::build_default_venue_specs(),
            execution_clients: Vec::new(),
            pending_execution_rate_budget: Default::default(),
            execution_price_protection: FxHashMap::default(),
            account_ledger: AccountLedger::new(),
            ledger_configured: false,
            final_cancel_venues: HashSet::new(),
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
            wakeup_flag: Arc::new(AtomicBool::new(false)),
            order_submit_ts: FxHashMap::default(),
            reconciliation_halt: false,
            recent_market_event_timestamp: None,
            latency_monitor,
            telemetry,
            telemetry_event_tx: None,
            broadcasters,
            strategy_venue_mapping: FxHashMap::default(),
            routes: engine_routes::StrategyRoutes::default(),
            routes_dirty: false,
            strategy_instance_ids: Vec::new(),
            disabled_strategy_indices: std::collections::HashSet::new(),
            strategy_account_mapping: FxHashMap::default(),
            strategy_account_by_idx: Vec::new(),
            pending_feed_cancels_buf: Vec::new(),
            delivery_feedback_buf: Vec::new(),
            strategy_cancels_buf: Vec::new(),
            intent_max_slippage_bps: None,
            intent_max_order_notional: None,
            intent_max_order_quantity: None,
            replay_intent_seq: 0,
            replay_cancel_sink: None,
            replay_book_frame_ts_us: None,
            markout_tracker: markouts::FillMarkoutTracker::new(),
            matured_markouts_buf: Vec::new(),
            mark_prices_buf: Vec::new(),
            mark_prices_full_sync_needed: true,
            standby_market_view: None,
            standby_market_view_version: None,
            last_published_orderbook_keys: Vec::new(),
        }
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
    /// `true` when `Engine::tick` hit `max_events_per_cycle` or pending market/execution
    /// queues still hold work that should be drained immediately without sleeping.
    pub more_work_pending: bool,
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
    /// Count of symbols currently in a feed fault (`Stale | Crossed | Gapped`).
    pub active_feed_fault_count: usize,
    /// Longest uninterrupted unrecovered feed fault duration across tracked symbols (us).
    pub max_feed_fault_duration_us: u64,
    /// Cumulative recoverable feed gap transitions tracked by `FeedValidityGate`.
    pub feed_gap_transitions: u64,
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
