//! 执行 Worker - 独立任务处理订单意图，避免引擎锁定
//!
//! 架构:
//! - 从意图队列批量接收 OrderIntent
//! - 调用 ExecutionClient (带 await)
//! - 将 ExecutionEvent 发送到回报队列
//! - 所有网络 await 不会阻塞引擎主循环

use crate::execution_queues::WorkerQueues;
use crate::latency_monitor::{LatencyMonitor, LatencyMonitorConfig};
use crate::rate_budget::RateBudget;
use crate::telemetry::EngineTelemetry;
use hft_core::{AccountId, HftError, OrderId, VenueId};
use ports::{
    AccountExecutionAdmission, AccountExecutionEnvironment, ExecutionClient, ExecutionRouter,
    OrderIntentEnvelope,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::time::{sleep, Duration, Instant};
use tracing::{debug, info};

mod admission;
mod builder;
mod control;
mod dispatch;
mod reconcile;
mod streams;
mod submission;
mod types;

#[cfg(test)]
mod tests;

pub use builder::{spawn_execution_worker, ExecutionWorkerBuilder};
pub use control::{CancelDispatchReport, CancelFailure, CancelScope, CancelTarget, ControlCommand};
pub use reconcile::{ClientReconcileSnapshot, WorkerReconcileSnapshot};
pub use types::ClientSelectionStrategy;

use types::{ExecutionTimeline, PendingAck, PrivateStreams, TrackedOrder};

/// 执行 Worker 配置
#[derive(Debug, Clone)]
pub struct ExecutionWorkerConfig {
    /// Worker 名称
    pub name: String,
    /// 批处理大小
    pub batch_size: usize,
    /// 空闲时的睡眠时间 (ms)
    pub idle_sleep_ms: u64,
    /// Optional TTAS spin-wait budget (microseconds) before parking on `Notify`/`select!`.
    /// Defaults to 0 us unless pinned or explicitly configured.
    pub spin_wait_us: u64,
    /// 客户端选择策略
    pub client_selection: ClientSelectionStrategy,
    /// 延遲監控配置
    pub latency_monitor: LatencyMonitorConfig,
    /// Ack 超時（毫秒），0 表示不啟用
    pub ack_timeout_ms: u64,
    /// 對帳間隔（毫秒），0 表示不啟用
    pub reconcile_interval_ms: u64,
    /// Maximum age of a proven private-stream heartbeat. Zero fails closed.
    pub private_stream_stale_us: u64,
}

impl Default for ExecutionWorkerConfig {
    fn default() -> Self {
        Self {
            name: "execution_worker".to_string(),
            batch_size: 16,
            idle_sleep_ms: 1, // 1ms 空闲睡眠
            spin_wait_us: 0,
            client_selection: ClientSelectionStrategy::default(),
            latency_monitor: LatencyMonitorConfig::default(),
            ack_timeout_ms: 3000,
            reconcile_interval_ms: 5000,
            private_stream_stale_us: 30_000_000,
        }
    }
}

impl ExecutionWorkerConfig {
    /// 高性能預設：降低批量系統調用開銷與空閒睡眠延遲
    pub fn high_performance() -> Self {
        Self {
            batch_size: 64,
            idle_sleep_ms: 0,
            spin_wait_us: 100,
            ack_timeout_ms: 2000,
            ..Default::default()
        }
    }
}

/// 执行 Worker 统计
#[derive(Debug, Default)]
pub struct ExecutionWorkerStats {
    pub intents_processed: u64,
    pub orders_placed: u64,
    pub orders_failed: u64,
    pub events_sent: u64,
    pub queue_full_events: u64,
    /// Most recent proven userspace write-return to synchronous-response span.
    pub recent_execution_latency_micros: Option<u64>,
}

/// 执行 Worker - 在独立 Tokio 任务中运行
pub struct ExecutionWorker {
    config: ExecutionWorkerConfig,
    queues: WorkerQueues,
    execution_clients: Vec<Arc<dyn ExecutionClient>>,
    deferred_controls: std::collections::VecDeque<ControlCommand>,
    execution_streams: PrivateStreams,
    stats: ExecutionWorkerStats,
    /// 订单 ID 到客户端索引的映射
    order_to_client: FxHashMap<OrderId, usize>,
    /// Optional client_order_id lookup for bound venue orders (used in `CancelRejected` reports).
    order_to_client_order_id: FxHashMap<OrderId, String>,
    /// Single in-flight cancel guard: orders with an active cancel request awaiting outcome.
    in_flight_cancels: FxHashSet<OrderId>,
    tracked_orders: FxHashMap<OrderId, TrackedOrder>,
    /// Authoritative open orders returned by the latest complete reconciliation, scoped by account.
    reconciled_open_order_ids: FxHashMap<AccountId, HashSet<OrderId>>,
    /// 轮询计数器（用于 RoundRobin 策略）
    round_robin_counter: AtomicUsize,
    /// 延遲監控器 - 追蹤 Worker 執行延遲
    latency_monitor: Arc<LatencyMonitor>,
    /// Lock-free engine telemetry counters (optional).
    telemetry: Option<Arc<EngineTelemetry>>,
    /// 控制通道（取消等指令）
    control_rx: mpsc::UnboundedReceiver<ControlCommand>,
    /// Phase 1 重構：可插拔執行路由器
    router: Option<Box<dyn ExecutionRouter>>,
    /// Venue 到客戶端索引的映射（用於新路由系統）
    venue_to_client: HashMap<VenueId, usize>,
    /// Registration-time proof for clients constructed by the dedicated Binance USD-M adapter.
    /// It is checked together with the futures venue identity and position-snapshot capability.
    binance_usdm_client_indices: HashSet<usize>,
    /// 等待 Ack 的訂單。超時後保持追蹤，直到收到交易所終態。
    pending_acks: FxHashMap<OrderId, PendingAck>,
    execution_timelines: FxHashMap<OrderId, ExecutionTimeline>,
    /// 上次對帳時間
    last_reconcile: Instant,
    /// 策略到客戶端索引的映射（同交易所多帳戶路由）
    strategy_to_client: Option<rustc_hash::FxHashMap<String, usize>>,
    /// 帳戶到客戶端索引的映射（恢復訂單與控制面路由）
    account_to_client: FxHashMap<AccountId, usize>,
    /// Runtime-owned, externally read-back admission facts. Empty is a deliberate deny-all.
    account_admissions: FxHashMap<AccountId, AccountExecutionAdmission>,
    /// Environment independently bound to the selected runtime client.
    account_environments: FxHashMap<AccountId, AccountExecutionEnvironment>,
    /// Local admission is deny-all until runtime configuration binds both dimensions.
    rate_budget: RateBudget,
    account_egress: FxHashMap<AccountId, String>,
    /// Emergency is sticky for the worker lifetime; restart is required to re-arm execution.
    accepting_intents: bool,
    /// Operator authorization is independent from transient stream recovery. Automatic recovery
    /// may clear only its own latch and must never override an explicit SetIntake(false).
    operator_intake_enabled: bool,
    emergency_latched: bool,
    stream_recovery_pending: bool,
    stream_cancellations_pending: bool,
    client_connected: Vec<bool>,
    /// Per-client stream attach generation that must reach its matching tail marker before the
    /// client can be considered connected again. This prevents stale ready events already in the
    /// adapter backlog from reopening intake.
    client_stream_barriers: Vec<Option<u64>>,
    /// Highest globally unique stream generation observed for each client. A replacement stream
    /// announces its barrier out-of-band before reading the old consumer backlog, so older queued
    /// barriers must never supersede that newer generation.
    client_latest_stream_id: Vec<u64>,
    /// Matching synchronized markers remain fail-closed until the engine confirms that OMS,
    /// portfolio, and risk state have applied every preceding execution report.
    client_engine_ack_pending: Vec<Option<u64>>,
    recovery_intent_drain_required: bool,
    last_stream_recovery_attempt: Instant,
    intents_buf: Vec<OrderIntentEnvelope>,
    concurrent_batch_buf: Vec<submission::AdmittedIntent>,
    batch_client_order_ids_buf: FxHashSet<String>,
}

impl ExecutionWorker {
    /// 创建新的执行 Worker（舊版，保持向後兼容性）
    pub fn new(
        config: ExecutionWorkerConfig,
        queues: WorkerQueues,
        execution_clients: Vec<Box<dyn ExecutionClient>>,
        control_rx: mpsc::UnboundedReceiver<ControlCommand>,
    ) -> Self {
        let latency_monitor = Arc::new(LatencyMonitor::new(config.latency_monitor.clone()));
        let batch_size = config.batch_size;
        let client_count = execution_clients.len();

        Self {
            config,
            queues,
            execution_clients: execution_clients.into_iter().map(Arc::from).collect(),
            deferred_controls: Default::default(),
            execution_streams: PrivateStreams::default(),
            stats: ExecutionWorkerStats::default(),
            order_to_client: FxHashMap::default(),
            order_to_client_order_id: FxHashMap::default(),
            in_flight_cancels: FxHashSet::default(),
            tracked_orders: FxHashMap::default(),
            reconciled_open_order_ids: FxHashMap::default(),
            round_robin_counter: AtomicUsize::new(0),
            latency_monitor,
            telemetry: None,
            control_rx,
            router: None, // 使用舊的硬編碼邏輯
            venue_to_client: HashMap::new(),
            binance_usdm_client_indices: HashSet::new(),
            pending_acks: FxHashMap::default(),
            execution_timelines: FxHashMap::default(),
            last_reconcile: Instant::now(),
            strategy_to_client: None,
            account_to_client: FxHashMap::default(),
            account_admissions: FxHashMap::default(),
            account_environments: FxHashMap::default(),
            rate_budget: RateBudget::default(),
            account_egress: FxHashMap::default(),
            accepting_intents: true,
            operator_intake_enabled: true,
            emergency_latched: false,
            stream_recovery_pending: false,
            stream_cancellations_pending: false,
            client_connected: vec![true; client_count],
            client_stream_barriers: vec![None; client_count],
            client_latest_stream_id: vec![0; client_count],
            client_engine_ack_pending: vec![None; client_count],
            recovery_intent_drain_required: false,
            last_stream_recovery_attempt: Instant::now(),
            intents_buf: Vec::with_capacity(batch_size),
            concurrent_batch_buf: Vec::with_capacity(batch_size),
            batch_client_order_ids_buf: FxHashSet::default(),
        }
    }

    /// Phase 1 重構：創建帶路由器的执行 Worker
    pub fn new_with_router(
        config: ExecutionWorkerConfig,
        queues: WorkerQueues,
        execution_clients: Vec<Box<dyn ExecutionClient>>,
        control_rx: mpsc::UnboundedReceiver<ControlCommand>,
        router: Box<dyn ExecutionRouter>,
        venue_to_client: HashMap<VenueId, usize>,
    ) -> Self {
        let latency_monitor = Arc::new(LatencyMonitor::new(config.latency_monitor.clone()));
        let batch_size = config.batch_size;
        let client_count = execution_clients.len();

        Self {
            config,
            queues,
            execution_clients: execution_clients.into_iter().map(Arc::from).collect(),
            deferred_controls: Default::default(),
            execution_streams: PrivateStreams::default(),
            stats: ExecutionWorkerStats::default(),
            order_to_client: FxHashMap::default(),
            order_to_client_order_id: FxHashMap::default(),
            in_flight_cancels: FxHashSet::default(),
            tracked_orders: FxHashMap::default(),
            reconciled_open_order_ids: FxHashMap::default(),
            round_robin_counter: AtomicUsize::new(0),
            latency_monitor,
            telemetry: None,
            control_rx,
            router: Some(router),
            venue_to_client,
            binance_usdm_client_indices: HashSet::new(),
            pending_acks: FxHashMap::default(),
            execution_timelines: FxHashMap::default(),
            last_reconcile: Instant::now(),
            strategy_to_client: None,
            account_to_client: FxHashMap::default(),
            account_admissions: FxHashMap::default(),
            account_environments: FxHashMap::default(),
            rate_budget: RateBudget::default(),
            account_egress: FxHashMap::default(),
            accepting_intents: true,
            operator_intake_enabled: true,
            emergency_latched: false,
            stream_recovery_pending: false,
            stream_cancellations_pending: false,
            client_connected: vec![true; client_count],
            client_stream_barriers: vec![None; client_count],
            client_latest_stream_id: vec![0; client_count],
            client_engine_ack_pending: vec![None; client_count],
            recovery_intent_drain_required: false,
            last_stream_recovery_attempt: Instant::now(),
            intents_buf: Vec::with_capacity(batch_size),
            concurrent_batch_buf: Vec::with_capacity(batch_size),
            batch_client_order_ids_buf: FxHashSet::default(),
        }
    }

    /// 獲取延遲監控器的引用
    pub fn latency_monitor(&self) -> Arc<LatencyMonitor> {
        self.latency_monitor.clone()
    }

    /// Bind local budgets and independently configured egress identities before starting the worker.
    pub fn with_rate_budget(
        mut self,
        budget: RateBudget,
        account_egress: HashMap<AccountId, String>,
    ) -> Self {
        self.rate_budget = budget;
        self.account_egress = account_egress.into_iter().collect();
        self
    }

    fn next_control(&mut self) -> Option<ControlCommand> {
        self.deferred_controls
            .pop_front()
            .or_else(|| self.control_rx.try_recv().ok())
    }

    // Only scoped, fully drained dispatch futures share clients. Exclusive adapters never
    // enter those futures, and modify/connect are only called outside the dispatch pump.
    fn exclusive_client(&mut self, index: usize) -> &mut dyn ExecutionClient {
        Arc::get_mut(&mut self.execution_clients[index]).expect("network dispatch already drained")
    }

    /// 启动 Worker 主循环
    pub async fn run(mut self) -> Result<(), HftError> {
        info!("启动执行 Worker: {}", self.config.name);

        // 连接所有执行客户端
        self.connect_execution_clients().await?;

        // 准备执行回报流
        self.prepare_execution_streams().await?;

        let mut last_activity = Instant::now();

        loop {
            let tick_start = Instant::now();
            let mut had_activity = false;

            // 0. 非阻塞處理控制指令
            while let Some(cmd) = self.next_control() {
                self.handle_control_command(cmd).await;
                had_activity = true;
            }

            // 1. Prioritize private execution events so a queued disconnect is observed before
            // accepting another order intent.
            let events_received = self.poll_execution_events().await;
            if events_received > 0 {
                had_activity = true;
            }
            let applied_streams = self.poll_applied_execution_streams().await;
            if applied_streams > 0 {
                had_activity = true;
            }
            self.enforce_private_stream_truth().await;
            if self.retry_stream_recovery_if_due().await {
                had_activity = true;
            }

            // Hitting the event batch limit does not prove that the private-event backlog is
            // drained. Defer new intents for one more tick so a queued disconnect/fill behind the
            // current item is observed before an order can be submitted.
            if events_received < self.execution_event_batch_limit() {
                // 2. 处理意图队列中的新订单
                let mut intents = std::mem::take(&mut self.intents_buf);
                intents.clear();
                self.queues.receive_envelopes_into(&mut intents);
                if !intents.is_empty() {
                    self.process_order_intents(&mut intents).await;
                    had_activity = true;
                }
                intents.clear();
                self.intents_buf = intents;
            }

            // 檢查 Ack 超時並嘗試取消
            if self.config.ack_timeout_ms > 0 {
                let timeouts = self.check_ack_timeouts().await;
                if timeouts > 0 {
                    had_activity = true;
                }
            }

            // 3. 週期性對帳：比對交易所未結訂單
            if self.config.reconcile_interval_ms > 0
                && self.last_reconcile.elapsed()
                    > Duration::from_millis(self.config.reconcile_interval_ms)
            {
                let reconciled = self.reconcile_open_orders().await;
                if reconciled {
                    had_activity = true;
                }
                self.last_reconcile = Instant::now();
            }

            // 3. 统计和调试
            if had_activity {
                last_activity = tick_start;
                debug!(
                    "Worker {} 处理活动，意图队列利用率: {:.2}%",
                    self.config.name,
                    self.queues.intent_queue_utilization() * 100.0
                );
            }

            // 4. 空闲控制（可选无锁 TTAS 自旋 + 竞态安全 Notify 注册）
            if !had_activity {
                let intent_notify = self.queues.intent_notify();
                let intent_wakeup_flag = self.queues.intent_wakeup_flag();
                let applied_stream_notify = self.queues.applied_stream_notify();
                let has_execution_stream = !self.execution_streams.is_empty();

                if self.spin_wait_for_intent_or_control(&intent_wakeup_flag) {
                    last_activity = Instant::now();
                    continue;
                }

                let intent_notified = intent_notify.notified();
                tokio::pin!(intent_notified);
                intent_notified.as_mut().enable();
                if intent_wakeup_flag.swap(false, std::sync::atomic::Ordering::AcqRel)
                    || self.queues.has_pending_intents()
                    || !self.control_rx.is_empty()
                {
                    last_activity = Instant::now();
                    continue;
                }

                let maintenance_wait = Duration::from_millis(self.config.idle_sleep_ms.max(10));
                tokio::select! {
                    biased;
                    command = self.control_rx.recv() => {
                        if let Some(command) = command {
                            self.handle_control_command(command).await;
                            last_activity = Instant::now();
                        }
                    }
                    item = self.execution_streams.next(), if has_execution_stream => {
                        self.handle_execution_stream_item(item).await;
                        last_activity = Instant::now();
                    }
                    _ = applied_stream_notify.notified() => {
                        last_activity = Instant::now();
                    }
                    _ = &mut intent_notified => {
                        intent_wakeup_flag.swap(false, std::sync::atomic::Ordering::AcqRel);
                        last_activity = Instant::now();
                    }
                    _ = sleep(maintenance_wait) => {
                        intent_wakeup_flag.swap(false, std::sync::atomic::Ordering::AcqRel);
                    }
                }
            }

            // 5. 周期性状态日志
            if last_activity.elapsed().as_secs() > 30 {
                self.latency_monitor.report_if_due();
                info!(
                    "Worker {} 状态: 意图处理 {}, 订单下达 {}, 事件发送 {}",
                    self.config.name,
                    self.stats.intents_processed,
                    self.stats.orders_placed,
                    self.stats.events_sent
                );
                last_activity = tick_start; // 重置避免频繁日志
            }
        }
    }

    /// Race-free TTAS spin-wait for queued intents or control commands before parking.
    /// Keeps the wakeup flag cache line in Shared state during reads to avoid MESI bounce.
    fn spin_wait_for_intent_or_control(&self, wakeup_flag: &std::sync::atomic::AtomicBool) -> bool {
        use std::sync::atomic::Ordering;

        if wakeup_flag.load(Ordering::Acquire) && wakeup_flag.swap(false, Ordering::AcqRel) {
            return true;
        }
        if self.queues.has_pending_intents() || !self.control_rx.is_empty() {
            wakeup_flag.swap(false, Ordering::AcqRel);
            return true;
        }
        let budget_us = self.config.spin_wait_us;
        if budget_us == 0 {
            return false;
        }
        let spin_start = hft_core::monotonic_micros();
        let mut spins = 0u32;
        loop {
            if wakeup_flag.load(Ordering::Acquire) && wakeup_flag.swap(false, Ordering::AcqRel) {
                return true;
            }
            if !self.control_rx.is_empty() {
                return true;
            }
            spins = spins.wrapping_add(1);
            if (spins & 63) == 0
                && hft_core::monotonic_micros().saturating_sub(spin_start) >= budget_us
            {
                return false;
            }
            std::hint::spin_loop();
        }
    }

    /// 获取统计信息
    pub fn stats(&self) -> &ExecutionWorkerStats {
        &self.stats
    }
}
