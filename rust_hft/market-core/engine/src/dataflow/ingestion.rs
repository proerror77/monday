//! 事件攝取與有界匯流
//!
//! 實現 Adapter → Engine 的有界匯流管線：
//! - SPSC ring buffer 避免無界隊列堆積
//! - Last-wins 策略處理滿載情況
//! - 時間戳控制 staleness
//! - flip 策略控制快照發佈頻率

use super::ring_buffer::{spsc_ring_buffer, SpscConsumer, SpscProducer};
use crate::telemetry::EngineTelemetry;
use hdrhistogram::Histogram;
use hft_core::{now_micros, HftError, LatencyStage, LatencyTracker};
use ports::{MarketEvent, TrackedMarketEvent, TradeStreamMode};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;
use tracing::{debug, error, trace};

const STALE_WARN_INTERVAL_US: u64 = 500_000; // 0.5 秒
const LATENCY_HISTOGRAM_MAX_US: u64 = 60_000_000; // 60 秒上限，覆蓋慢速環境
const LATENCY_HISTOGRAM_SIGFIGS: u8 = 3;

/// 事件攝取配置
#[derive(Debug, Clone)]
pub struct IngestionConfig {
    /// Ring buffer 容量 (power of 2)
    pub queue_capacity: usize,
    /// 事件陳舊度閾值 (微秒)
    pub stale_threshold_us: u64,
    /// 快照發佈策略
    pub flip_policy: FlipPolicy,
    /// 丟棄策略：滿載時如何處理
    pub backpressure_policy: BackpressurePolicy,
}

impl Default for IngestionConfig {
    fn default() -> Self {
        Self {
            queue_capacity: 32768,    // 32K events
            stale_threshold_us: 3000, // 3ms
            flip_policy: FlipPolicy::OnUpdate,
            // 使用自適應背壓策略作為安全默認值
            backpressure_policy: BackpressurePolicy::Adaptive {
                low_threshold: 0.6,   // 60% 以下使用 LastWins
                high_threshold: 0.85, // 85% 以上使用 DropNew
            },
        }
    }
}

impl IngestionConfig {
    /// 創建保守的生產環境配置
    pub fn production_safe() -> Self {
        Self {
            queue_capacity: 65536,    // 64K events - 更大緩衝區
            stale_threshold_us: 2000, // 2ms - 更嚴格的新鮮度要求
            flip_policy: FlipPolicy::OnUpdate,
            backpressure_policy: BackpressurePolicy::DropNew, // 最保守策略
        }
    }

    /// 創建高性能配置（適用於低延遲場景）
    pub fn high_performance() -> Self {
        Self {
            queue_capacity: 16384,    // 16K events - 較小緩衝區
            stale_threshold_us: 1000, // 1ms - 非常嚴格
            flip_policy: FlipPolicy::OnUpdate,
            backpressure_policy: BackpressurePolicy::Adaptive {
                low_threshold: 0.5,  // 50% 以下使用 LastWins
                high_threshold: 0.8, // 80% 以上使用 DropNew
            },
        }
    }
}

/// 快照發佈策略
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub enum FlipPolicy {
    /// 每次更新都發佈
    #[default]
    OnUpdate,
    /// 定時發佈 (微秒間隔)
    OnTimer(u64),
    /// 利用率閾值觸發 (0.0-1.0)
    OnUtilization(f64),
}

/// 背壓策略
#[derive(Debug, Clone)]
pub enum BackpressurePolicy {
    /// 丟棄新事件，保留已入隊事件（最安全）
    DropNew,
    /// 丟棄舊事件，保留最新事件 (last-wins)
    LastWins,
    /// 阻塞直到有空間 (可能導致死鎖)
    Block,
    /// 自適應策略：根據利用率自動選擇 (推薦用於生產環境)
    Adaptive {
        /// 低利用率閾值，小於此值使用 LastWins
        low_threshold: f64,
        /// 高利用率閾值，大於此值使用 DropNew
        high_threshold: f64,
    },
}

/// 事件攝取統計
#[derive(Debug)]
pub struct IngestionMetrics {
    pub events_received: u64,
    pub events_dropped: u64,
    pub events_stale: u64,
    pub ring_utilization_max: f64,
    pub flip_count: u64,
    /// 攝取階段延遲統計（微秒） - HDR 直方圖
    latency_histogram: Histogram<u64>,
    /// 最近的延遲測量（用於實時監控）
    pub recent_latency_micros: Option<u64>,
    last_stale_warn_ts: Option<u64>,
    suppressed_stale_warnings: u64,
}

impl IngestionMetrics {
    pub fn new() -> Self {
        let latency_histogram =
            Histogram::new_with_bounds(1, LATENCY_HISTOGRAM_MAX_US, LATENCY_HISTOGRAM_SIGFIGS)
                .expect("latency histogram bounds");
        Self {
            events_received: 0,
            events_dropped: 0,
            events_stale: 0,
            ring_utilization_max: 0.0,
            flip_count: 0,
            latency_histogram,
            recent_latency_micros: None,
            last_stale_warn_ts: None,
            suppressed_stale_warnings: 0,
        }
    }

    pub fn record_latency(&mut self, latency: u64) {
        if let Err(_err) = self.latency_histogram.record(latency) {
            // Hot path: histogram overflow is rare and metrics tracking is removed
            // to keep the hot path clean
        }
        self.recent_latency_micros = Some(latency);
    }

    pub fn record_stale_warn(&mut self, now_us: u64, interval_us: u64) -> Option<u64> {
        match self.last_stale_warn_ts {
            Some(last) if now_us.saturating_sub(last) < interval_us => {
                self.suppressed_stale_warnings = self.suppressed_stale_warnings.saturating_add(1);
                None
            }
            _ => {
                let suppressed = self.suppressed_stale_warnings;
                self.suppressed_stale_warnings = 0;
                self.last_stale_warn_ts = Some(now_us);
                Some(suppressed)
            }
        }
    }

    pub fn latency_histogram(&self) -> &Histogram<u64> {
        &self.latency_histogram
    }

    pub fn average_latency(&self) -> Option<f64> {
        if self.latency_histogram.is_empty() {
            return None;
        }
        Some(self.latency_histogram.mean())
    }

    pub fn latency_percentile(&self, percentile: f64) -> Option<u64> {
        if self.latency_histogram.is_empty() {
            return None;
        }
        let pct = percentile.clamp(0.0, 100.0);
        Some(self.latency_histogram.value_at_quantile(pct / 100.0))
    }
}

impl Default for IngestionMetrics {
    fn default() -> Self {
        Self::new()
    }
}

/// 背壓狀態報告
#[derive(Debug, Clone)]
pub struct BackpressureStatus {
    /// 當前隊列利用率 (0.0-1.0)
    pub utilization: f64,
    /// 是否處於背壓狀態
    pub is_under_pressure: bool,
    /// 累計丟棄的事件數量
    pub events_dropped_total: u64,
    /// 建議操作
    pub recommended_action: String,
    /// 隊列容量
    pub queue_capacity: usize,
}

/// 單向事件攝取器 (Producer 端)
pub struct EventIngester {
    producer: SpscProducer<TrackedMarketEvent>,
    config: IngestionConfig,
    metrics: IngestionMetrics,
    /// 引擎喚醒通知器（可選）：成功入隊時喚醒引擎
    engine_notify: Option<Arc<Notify>>,
    /// Lock-free wakeup flag paired with `engine_notify` for zero-futex pinned spin-wait loops.
    wakeup_flag: Option<Arc<AtomicBool>>,
    queue_space_notify: Arc<Notify>,
    telemetry: Option<Arc<EngineTelemetry>>,
}

impl EventIngester {
    pub fn new(config: IngestionConfig) -> (Self, EventConsumer) {
        let (producer, consumer) = spsc_ring_buffer(config.queue_capacity);
        let queue_space_notify = Arc::new(Notify::new());

        let ingester = Self {
            producer,
            config: config.clone(),
            metrics: IngestionMetrics::default(),
            engine_notify: None,
            wakeup_flag: None,
            queue_space_notify: Arc::clone(&queue_space_notify),
            telemetry: None,
        };

        let event_consumer = EventConsumer::new(consumer, config, queue_space_notify);

        (ingester, event_consumer)
    }

    /// 設置引擎喚醒通知器（成功入隊時喚醒）
    pub fn set_engine_notify(&mut self, notify: Arc<Notify>) {
        self.engine_notify = Some(notify);
    }

    /// Attaches the lock-free wakeup flag signaled before `engine_notify`.
    pub fn set_wakeup_flag(&mut self, flag: Arc<AtomicBool>) {
        self.wakeup_flag = Some(flag);
    }

    #[inline]
    fn signal_engine_wakeup(&self) {
        let should_notify = match &self.wakeup_flag {
            Some(flag) => !flag.swap(true, Ordering::AcqRel),
            None => true,
        };
        if should_notify {
            if let Some(notify) = &self.engine_notify {
                notify.notify_one();
            }
        }
    }

    /// Attach lock-free engine telemetry counters for hot-path ingestion increments.
    pub fn set_telemetry(&mut self, telemetry: Arc<EngineTelemetry>) {
        self.telemetry = Some(telemetry);
    }

    /// 攝取單個事件，應用背壓與陳舊度策略
    pub fn ingest(&mut self, event: MarketEvent) -> Result<(), HftError> {
        self.ingest_with_tracker(event, None)
    }

    pub fn ingest_with_tracker(
        &mut self,
        event: MarketEvent,
        provided_tracker: Option<LatencyTracker>,
    ) -> Result<(), HftError> {
        let _ingestion_start = now_micros();
        self.metrics.events_received += 1;
        if let Some(telemetry) = &self.telemetry {
            telemetry
                .counters
                .events_received
                .fetch_add(1, Ordering::Relaxed);
        }

        if let Some(delay) = Self::event_latency_us(&event) {
            self.metrics.record_latency(delay);
        }

        // Compatibility timestamp only controls ordering/staleness; it is not latency evidence.
        let event_ts_opt = self.extract_timestamp(&event);
        if let Some(event_ts) = event_ts_opt {
            let now = current_timestamp_us();
            let delay = now.saturating_sub(event_ts);

            if delay > self.config.stale_threshold_us {
                self.metrics.events_stale += 1;
                if let Some(telemetry) = &self.telemetry {
                    telemetry
                        .counters
                        .events_stale
                        .fetch_add(1, Ordering::Relaxed);
                }
                // Hot path: already throttled via record_stale_warn; trace only for deep diagnostics.
                if let Some(suppressed) =
                    self.metrics.record_stale_warn(now, STALE_WARN_INTERVAL_US)
                {
                    trace!(
                        "丟棄陳舊事件: {}μs 延遲 > {}μs 閾值（過去 {} 筆已合併）",
                        delay,
                        self.config.stale_threshold_us,
                        suppressed
                    );
                }
                return Ok(()); // 靜默丟棄陳舊事件
            }
        }

        // 創建延遲追蹤器（若事件有時間戳，使用其作為起點）
        let mut tracker = if let Some(tracker) = provided_tracker {
            tracker
        } else {
            let origin_time = event
                .timestamps()
                .and_then(|timestamps| timestamps.local_receive)
                .map_or_else(current_timestamp_us, |timestamp| timestamp.as_micros());
            let mut tracker = LatencyTracker::from_time(origin_time);
            tracker.capture_boundary = hft_core::LatencyCaptureBoundary::AdapterPublish;
            tracker.record_stage_with_offset(LatencyStage::WsReceive, 0);
            tracker.record_stage_with_offset(LatencyStage::Parsing, 0);
            tracker
        };
        tracker.record_stage(LatencyStage::Ingestion);

        // 創建帶追蹤的事件（零拷貝：移動事件所有權）
        let tracked_event = TrackedMarketEvent {
            event,
            tracker,
            previous_sequence: None,
        };

        // 嘗試發送，應用背壓策略
        match self.producer.send(tracked_event) {
            Ok(()) => {
                trace!("EventIngester 事件成功入隊到 ring buffer");

                // 更新利用率統計
                let utilization = self.producer.utilization();
                if utilization > self.metrics.ring_utilization_max {
                    self.metrics.ring_utilization_max = utilization;
                }

                // 成功入隊，喚醒引擎處理
                self.signal_engine_wakeup();

                Ok(())
            }
            Err(_tracked_event) => {
                // Ring buffer 滿載，應用背壓策略
                let current_utilization = self.producer.utilization();

                let effective_policy = match &self.config.backpressure_policy {
                    BackpressurePolicy::Adaptive {
                        low_threshold,
                        high_threshold,
                    } => {
                        if current_utilization <= *low_threshold {
                            BackpressurePolicy::LastWins
                        } else if current_utilization >= *high_threshold {
                            BackpressurePolicy::DropNew
                        } else {
                            // 中間區域：根據利用率線性插值決定
                            let ratio = (current_utilization - low_threshold)
                                / (high_threshold - low_threshold);
                            if ratio < 0.5 {
                                BackpressurePolicy::LastWins
                            } else {
                                BackpressurePolicy::DropNew
                            }
                        }
                    }
                    policy => policy.clone(),
                };

                match effective_policy {
                    BackpressurePolicy::DropNew => {
                        self.metrics.events_dropped += 1;
                        if let Some(telemetry) = &self.telemetry {
                            telemetry
                                .counters
                                .events_dropped
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        // Hot path: Backpressure is tracked via metrics, use debug! for diagnostics
                        debug!(
                            "Ring buffer 滿載 ({:.1}% 利用率)，丟棄新事件",
                            current_utilization * 100.0
                        );
                        Ok(())
                    }
                    BackpressurePolicy::LastWins => {
                        // 安全起見：SPSC 實作不支持在 producer 側前移 tail，改為 DropNew
                        self.metrics.events_dropped += 1;
                        if let Some(telemetry) = &self.telemetry {
                            telemetry
                                .counters
                                .events_dropped
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        debug!(
                            "Ring buffer 滿載 ({:.1}% 利用率)，LastWins 回退為 DropNew",
                            current_utilization * 100.0
                        );
                        Ok(())
                    }
                    BackpressurePolicy::Block => {
                        error!("Ring buffer 滿載，阻塞模式暫不支援");
                        Err(HftError::Generic {
                            message: "Ring buffer full, blocking not implemented".to_string(),
                        })
                    }
                    BackpressurePolicy::Adaptive { .. } => {
                        unreachable!("Adaptive policy should have been resolved above")
                    }
                }
            }
        }
    }

    /// Lossless production ingestion. Queue pressure is propagated to the adapter task instead of
    /// dropping a sequence-bearing book delta.
    pub async fn ingest_lossless(&mut self, event: MarketEvent) -> Result<(), HftError> {
        let received_at = current_timestamp_us();
        let mut tracker = LatencyTracker::from_time(received_at);
        tracker.capture_boundary = hft_core::LatencyCaptureBoundary::AdapterPublish;
        tracker.record_stage_with_offset(LatencyStage::WsReceive, 0);
        tracker.record_stage_with_offset(LatencyStage::Parsing, 0);
        self.ingest_tracked_lossless(TrackedMarketEvent {
            event,
            tracker,
            previous_sequence: None,
        })
        .await
    }

    #[inline]
    pub fn is_consumer_dropped(&self) -> bool {
        self.producer.is_abandoned()
    }

    fn prepare_tracked_lossless_event(&mut self, tracked_event: &mut TrackedMarketEvent) {
        self.metrics.events_received += 1;
        if let Some(telemetry) = &self.telemetry {
            telemetry
                .counters
                .events_received
                .fetch_add(1, Ordering::Relaxed);
        }
        let received_at = current_timestamp_us();
        if let Some(delay) = Self::event_latency_us(&tracked_event.event) {
            self.metrics.record_latency(delay);
        }
        let event_ts = self.extract_timestamp(&tracked_event.event);
        if let Some(timestamp) = event_ts {
            let delay = received_at.saturating_sub(timestamp);
            if delay > self.config.stale_threshold_us {
                self.metrics.events_stale += 1;
                if let Some(telemetry) = &self.telemetry {
                    telemetry
                        .counters
                        .events_stale
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        if !tracked_event
            .tracker
            .stage_offsets
            .iter()
            .any(|(stage, _)| *stage == LatencyStage::WsReceive)
        {
            tracked_event
                .tracker
                .record_stage_with_offset(LatencyStage::WsReceive, 0);
        }
        if !tracked_event
            .tracker
            .stage_offsets
            .iter()
            .any(|(stage, _)| *stage == LatencyStage::Parsing)
        {
            let offset = tracked_event
                .tracker
                .stage_offsets
                .last()
                .map_or(0, |(_, offset)| *offset);
            tracked_event
                .tracker
                .record_stage_with_offset(LatencyStage::Parsing, offset);
        }
        let ingestion_offset = received_at.saturating_sub(tracked_event.tracker.origin_time);
        tracked_event
            .tracker
            .record_stage_with_offset(LatencyStage::Ingestion, ingestion_offset);
    }

    /// Non-blocking lossless push into the SPSC ring buffer.
    /// Returns `Err(MarketSinkError::Closed)` if the consumer has dropped, or
    /// `Err(MarketSinkError::Full)` without mutating metrics when the ring is temporarily full.
    pub fn try_ingest_tracked_lossless(
        &mut self,
        mut tracked_event: TrackedMarketEvent,
    ) -> Result<(), ports::MarketSinkError> {
        if self.producer.is_abandoned() {
            return Err(ports::MarketSinkError::Closed);
        }
        if self.producer.is_full() {
            return Err(ports::MarketSinkError::Full);
        }
        self.prepare_tracked_lossless_event(&mut tracked_event);
        match self.producer.send(tracked_event) {
            Ok(()) => {
                let utilization = self.producer.utilization();
                self.metrics.ring_utilization_max =
                    self.metrics.ring_utilization_max.max(utilization);
                self.signal_engine_wakeup();
                Ok(())
            }
            Err(_) => {
                if self.producer.is_abandoned() {
                    Err(ports::MarketSinkError::Closed)
                } else {
                    Err(ports::MarketSinkError::Full)
                }
            }
        }
    }

    /// Lossless ingestion that exits promptly if `shutdown_flag` / `shutdown_notify` triggers
    /// or if the downstream consumer is dropped while waiting for ring space.
    pub async fn ingest_tracked_lossless_until(
        &mut self,
        mut tracked_event: TrackedMarketEvent,
        shutdown_flag: &AtomicBool,
        shutdown_notify: &Notify,
    ) -> Result<(), ports::MarketSinkError> {
        if shutdown_flag.load(Ordering::Acquire) || self.producer.is_abandoned() {
            return Err(ports::MarketSinkError::Closed);
        }
        self.prepare_tracked_lossless_event(&mut tracked_event);
        loop {
            match self.producer.send(tracked_event) {
                Ok(()) => {
                    let utilization = self.producer.utilization();
                    self.metrics.ring_utilization_max =
                        self.metrics.ring_utilization_max.max(utilization);
                    self.signal_engine_wakeup();
                    return Ok(());
                }
                Err(rejected) => {
                    tracked_event = rejected;
                    if shutdown_flag.load(Ordering::Acquire) || self.producer.is_abandoned() {
                        return Err(ports::MarketSinkError::Closed);
                    }
                    let shutdown = shutdown_notify.notified();
                    tokio::pin!(shutdown);
                    shutdown.as_mut().enable();
                    if shutdown_flag.load(Ordering::Acquire) || self.producer.is_abandoned() {
                        return Err(ports::MarketSinkError::Closed);
                    }
                    tokio::select! {
                        biased;
                        () = &mut shutdown => return Err(ports::MarketSinkError::Closed),
                        () = self.queue_space_notify.notified() => {}
                    }
                }
            }
        }
    }

    /// Lossless ingestion for adapters that already measured frame receive and parse boundaries.
    pub async fn ingest_tracked_lossless(
        &mut self,
        mut tracked_event: TrackedMarketEvent,
    ) -> Result<(), HftError> {
        self.prepare_tracked_lossless_event(&mut tracked_event);

        loop {
            match self.producer.send(tracked_event) {
                Ok(()) => {
                    let utilization = self.producer.utilization();
                    self.metrics.ring_utilization_max =
                        self.metrics.ring_utilization_max.max(utilization);
                    self.signal_engine_wakeup();
                    return Ok(());
                }
                Err(rejected) => {
                    tracked_event = rejected;
                    self.queue_space_notify.notified().await;
                }
            }
        }
    }

    /// 提取事件時間戳
    fn extract_timestamp(&self, event: &MarketEvent) -> Option<u64> {
        event
            .ordering_timestamp_us()
            .or_else(|| matches!(event, MarketEvent::Disconnect { .. }).then(current_timestamp_us))
    }

    fn event_latency_us(event: &MarketEvent) -> Option<u64> {
        let timestamps = event.timestamps()?;
        let latency = timestamps
            .local_receive?
            .latency_since_event(timestamps.exchange_event?);
        u64::try_from(latency).ok()
    }

    /// 獲取攝取統計
    pub fn metrics(&self) -> &IngestionMetrics {
        &self.metrics
    }

    /// 重置統計
    pub fn reset_metrics(&mut self) {
        self.metrics = IngestionMetrics::default();
    }

    /// 獲取當前背壓狀態
    pub fn backpressure_status(&self) -> BackpressureStatus {
        let utilization = self.producer.utilization();
        let is_under_pressure = utilization > 0.8; // 80% 以上認為有背壓
        let recommended_action = match &self.config.backpressure_policy {
            BackpressurePolicy::Adaptive {
                low_threshold,
                high_threshold,
            } => {
                if utilization <= *low_threshold {
                    "Normal operation - LastWins active".to_string()
                } else if utilization >= *high_threshold {
                    "High pressure - DropNew active".to_string()
                } else {
                    "Medium pressure - Adaptive switching".to_string()
                }
            }
            BackpressurePolicy::DropNew => "DropNew policy active".to_string(),
            BackpressurePolicy::LastWins => "LastWins policy active".to_string(),
            BackpressurePolicy::Block => "Block policy active".to_string(),
        };

        BackpressureStatus {
            utilization,
            is_under_pressure,
            events_dropped_total: self.metrics.events_dropped,
            recommended_action,
            queue_capacity: self.config.queue_capacity,
        }
    }
}

/// 事件消費者 (Consumer 端，engine 主循環使用)
pub struct EventConsumer {
    consumer: SpscConsumer<TrackedMarketEvent>,
    config: IngestionConfig,
    flip_metrics: FlipMetrics,
    /// 引擎唤醒通知器（可选）
    engine_notify: Option<Arc<Notify>>,
    wakeup_flag: Option<Arc<AtomicBool>>,
    queue_space_notify: Arc<Notify>,
    trade_stream_mode: TradeStreamMode,
}

#[derive(Debug, Default)]
pub struct FlipMetrics {
    pub total_flips: u64,
    pub last_flip_time: u64,
    pub events_processed: u64,
}

impl EventConsumer {
    fn new(
        consumer: SpscConsumer<TrackedMarketEvent>,
        config: IngestionConfig,
        queue_space_notify: Arc<Notify>,
    ) -> Self {
        Self {
            consumer,
            config,
            flip_metrics: FlipMetrics::default(),
            engine_notify: None,
            wakeup_flag: None,
            queue_space_notify,
            trade_stream_mode: TradeStreamMode::Raw,
        }
    }

    pub fn set_trade_stream_mode(&mut self, mode: TradeStreamMode) {
        self.trade_stream_mode = mode;
    }

    #[must_use]
    pub fn trade_stream_mode(&self) -> TradeStreamMode {
        self.trade_stream_mode
    }

    /// 设置引擎唤醒通知器
    pub fn set_engine_notify(&mut self, notify: Arc<Notify>) {
        self.engine_notify = Some(notify);
    }

    /// Attaches the lock-free wakeup flag signaled before `engine_notify`.
    pub fn set_wakeup_flag(&mut self, flag: Arc<AtomicBool>) {
        self.wakeup_flag = Some(flag);
    }

    /// 消費事件，返回是否應該觸發快照發佈
    pub fn consume_events(&mut self, callback: impl FnMut(TrackedMarketEvent) -> bool) -> bool {
        self.consume_events_up_to(u32::MAX, callback)
    }

    pub fn consume_events_up_to(
        &mut self,
        max_events: u32,
        mut callback: impl FnMut(TrackedMarketEvent) -> bool,
    ) -> bool {
        if max_events == 0 {
            return false;
        }
        let mut should_flip = false;
        let mut events_processed: u32 = 0;
        let utilization = self.consumer.utilization();
        let batch_limit: u32 = (if utilization > 0.8 { 256 } else { 64 }).min(max_events);

        // 批量消費事件
        while let Some(tracked_event) = self.consumer.recv() {
            self.flip_metrics.events_processed += 1;
            events_processed += 1;

            // 調用回調處理事件
            let callback_wants_flip = callback(tracked_event);
            should_flip = should_flip || callback_wants_flip;

            // 檢查是否達到批處理限制
            if events_processed >= batch_limit {
                debug!(
                    "批處理達到限制，暫停消費 (limit={}, utilization={:.2})",
                    batch_limit, utilization
                );
                break;
            }
        }

        // 檢查 flip 策略
        if events_processed > 0 {
            should_flip = should_flip || self.should_flip(events_processed);
        }

        if should_flip {
            self.flip_metrics.total_flips += 1;
            self.flip_metrics.last_flip_time = current_timestamp_us();
        }

        // 如果处理了事件，唤醒引擎进行下一轮处理
        if events_processed > 0 {
            self.queue_space_notify.notify_one();
            if let Some(flag) = &self.wakeup_flag {
                flag.store(true, Ordering::Release);
            }
            if let Some(notify) = &self.engine_notify {
                notify.notify_one();
            }
        }

        should_flip
    }

    /// 檢查是否應該觸發快照發佈
    fn should_flip(&self, events_processed: u32) -> bool {
        let now = current_timestamp_us();

        match &self.config.flip_policy {
            FlipPolicy::OnUpdate => {
                // 每次有事件就觸發
                events_processed > 0
            }
            FlipPolicy::OnTimer(interval_us) => {
                // 定時觸發
                now.saturating_sub(self.flip_metrics.last_flip_time) >= *interval_us
            }
            FlipPolicy::OnUtilization(threshold) => {
                // 利用率觸發
                self.consumer.utilization() >= *threshold
            }
        }
    }

    /// 獲取消費統計
    pub fn flip_metrics(&self) -> &FlipMetrics {
        &self.flip_metrics
    }

    /// 取得隊列容量（供監控/報告使用）
    pub fn queue_capacity(&self) -> usize {
        self.config.queue_capacity
    }

    /// 獲取隊列利用率
    pub fn utilization(&self) -> f64 {
        self.consumer.utilization()
    }

    /// 檢查隊列是否為空
    pub fn is_empty(&self) -> bool {
        self.consumer.is_empty()
    }
}

/// 獲取當前時間戳 (微秒)
fn current_timestamp_us() -> u64 {
    now_micros()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hft_core::{
        ExchangeEventTimestamp, ExchangeTradeTimestamp, LocalReceiveTimestamp,
        MarketDataTimestamps, Symbol,
    };
    use ports::{BookLevel, MarketEvent, MarketSnapshot, TrackedMarketEvent};

    #[test]
    fn test_ingestion_basic() {
        let config = IngestionConfig::default();
        let (mut ingester, mut consumer) = EventIngester::new(config);

        // 創建測試事件
        let snapshot = MarketSnapshot {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: current_timestamp_us(),
            bids: vec![BookLevel::new_unchecked(50000.0, 1.0)],
            asks: vec![BookLevel::new_unchecked(50001.0, 1.0)],
            sequence: 1,
            source_venue: None,
            timestamps: Default::default(),

            provider_identity: None,
            is_synthetic: false,
        };

        // 攝取事件
        assert!(ingester.ingest(MarketEvent::Snapshot(snapshot)).is_ok());

        // 消費事件
        let mut received_events: Vec<TrackedMarketEvent> = Vec::new();
        consumer.consume_events(|event| {
            received_events.push(event);
            false // 不觸發 flip
        });

        assert_eq!(received_events.len(), 1);
        assert!(matches!(received_events[0].event, MarketEvent::Snapshot(_)));
    }

    #[test]
    fn test_stale_event_rejection() {
        let config = IngestionConfig {
            stale_threshold_us: 1000, // 1ms
            ..Default::default()
        };

        let (mut ingester, _consumer) = EventIngester::new(config);

        // 創建陳舊事件 (時間戳為 0)
        let stale_snapshot = MarketSnapshot {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: 0,
            bids: vec![],
            asks: vec![],
            sequence: 1,
            source_venue: None,
            timestamps: Default::default(),

            provider_identity: None,
            is_synthetic: false,
        };

        // 應該被拒絕但不返回錯誤
        assert!(ingester
            .ingest(MarketEvent::Snapshot(stale_snapshot))
            .is_ok());
        assert_eq!(ingester.metrics().events_stale, 1);
    }

    #[test]
    fn stale_metrics_do_not_mix_staleness_into_ingestion_latency() {
        let config = IngestionConfig {
            stale_threshold_us: 1_000,
            ..Default::default()
        };
        let (mut ingester, _consumer) = EventIngester::new(config);
        let telemetry = Arc::new(EngineTelemetry::new(current_timestamp_us()));
        ingester.set_telemetry(Arc::clone(&telemetry));

        let stale_snapshot = MarketSnapshot {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: 0,
            bids: vec![],
            asks: vec![],
            sequence: 1,
            source_venue: None,
            timestamps: Default::default(),
            provider_identity: None,
            is_synthetic: false,
        };

        assert!(ingester
            .ingest(MarketEvent::Snapshot(stale_snapshot))
            .is_ok());

        assert_eq!(ingester.metrics().events_stale, 1);
        assert_eq!(telemetry.counters.events_stale.load(Ordering::Relaxed), 1);
        assert_eq!(ingester.metrics().latency_histogram().len(), 0);
        assert_eq!(ingester.metrics().recent_latency_micros, None);
    }

    #[test]
    fn ingestion_metric_exports_each_real_sample_once() {
        let (mut ingester, _consumer) = EventIngester::new(IngestionConfig::default());
        let telemetry = Arc::new(EngineTelemetry::new(current_timestamp_us()));
        ingester.set_telemetry(Arc::clone(&telemetry));

        let snapshot = MarketSnapshot {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: current_timestamp_us(),
            bids: vec![],
            asks: vec![],
            sequence: 1,
            source_venue: None,
            timestamps: MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(900)),
                exchange_trade: None,
                local_receive: Some(LocalReceiveTimestamp::new(1_000)),
                exchange_publish: None,
            },
            provider_identity: None,
            is_synthetic: false,
        };

        assert!(ingester.ingest(MarketEvent::Snapshot(snapshot)).is_ok());

        assert_eq!(
            telemetry.counters.events_received.load(Ordering::Relaxed),
            1
        );
        assert_eq!(telemetry.counters.events_stale.load(Ordering::Relaxed), 0);
        assert_eq!(ingester.metrics().latency_histogram().len(), 1);
        assert_eq!(ingester.metrics().recent_latency_micros, Some(100));
        assert!((ingester.metrics().average_latency().unwrap() - 100.0).abs() < 1.0);
    }

    #[test]
    fn ingestion_latency_uses_event_time_e_and_rejects_trade_time_t() {
        let snapshot = |timestamps| {
            MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: current_timestamp_us(),
                bids: vec![],
                asks: vec![],
                sequence: 1,
                source_venue: None,
                timestamps,

                provider_identity: None,
                is_synthetic: false,
            })
        };
        let (mut ingester, _consumer) = EventIngester::new(IngestionConfig::default());

        ingester
            .ingest(snapshot(MarketDataTimestamps {
                exchange_event: None,
                exchange_trade: Some(ExchangeTradeTimestamp::new(900)),
                local_receive: Some(LocalReceiveTimestamp::new(1_000)),
                exchange_publish: None,
            }))
            .unwrap();
        assert_eq!(ingester.metrics().recent_latency_micros, None);

        ingester
            .ingest(snapshot(MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(900)),
                exchange_trade: None,
                local_receive: Some(LocalReceiveTimestamp::new(1_000)),
                exchange_publish: None,
            }))
            .unwrap();
        assert_eq!(ingester.metrics().recent_latency_micros, Some(100));
        assert_eq!(ingester.metrics().latency_histogram().len(), 1);

        let (mut ingester, _consumer) = EventIngester::new(IngestionConfig::default());
        ingester
            .ingest(snapshot(MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(1_100)),
                exchange_trade: None,
                local_receive: Some(LocalReceiveTimestamp::new(1_000)),
                exchange_publish: None,
            }))
            .unwrap();
        assert_eq!(ingester.metrics().recent_latency_micros, None);
    }

    #[test]
    fn stale_typed_event_records_one_valid_ingestion_sample() {
        let (mut ingester, _consumer) = EventIngester::new(IngestionConfig {
            stale_threshold_us: 1,
            ..IngestionConfig::default()
        });
        let event = MarketEvent::Snapshot(MarketSnapshot {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: 0,
            bids: vec![],
            asks: vec![],
            sequence: 1,
            source_venue: None,
            timestamps: MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(900)),
                exchange_trade: None,
                local_receive: Some(LocalReceiveTimestamp::new(1_000)),
                exchange_publish: None,
            },

            provider_identity: None,
            is_synthetic: false,
        });

        ingester.ingest(event).unwrap();

        assert_eq!(ingester.metrics().events_stale, 1);
        assert_eq!(ingester.metrics().latency_histogram().len(), 1);
        assert_eq!(ingester.metrics().recent_latency_micros, Some(100));
    }

    #[tokio::test]
    async fn lossless_ingestion_waits_for_consumer_capacity() {
        let config = IngestionConfig {
            queue_capacity: 4,
            stale_threshold_us: u64::MAX,
            ..Default::default()
        };
        let (mut ingester, mut consumer) = EventIngester::new(config);
        let event = |sequence| {
            MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: current_timestamp_us(),
                bids: vec![],
                asks: vec![],
                sequence,
                source_venue: None,
                timestamps: Default::default(),

                provider_identity: None,
                is_synthetic: false,
            })
        };
        for sequence in 1..=3 {
            ingester.ingest_lossless(event(sequence)).await.unwrap();
        }

        let sender = tokio::spawn(async move {
            ingester.ingest_lossless(event(4)).await.unwrap();
            ingester
        });
        tokio::task::yield_now().await;
        assert!(!sender.is_finished());

        let mut received = Vec::new();
        consumer.consume_events(|tracked| {
            received.push(tracked.event);
            false
        });
        let _ingester = tokio::time::timeout(std::time::Duration::from_secs(1), sender)
            .await
            .expect("producer wakes after consumer drain")
            .expect("producer task succeeds");
        consumer.consume_events(|tracked| {
            received.push(tracked.event);
            false
        });
        let sequences: Vec<u64> = received
            .into_iter()
            .filter_map(|event| match event {
                MarketEvent::Snapshot(snapshot) => Some(snapshot.sequence),
                _ => None,
            })
            .collect();
        assert_eq!(sequences, vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn lossless_live_ingestion_preserves_exchange_time_but_tracks_local_receive_time() {
        let (mut ingester, mut consumer) = EventIngester::new(IngestionConfig::default());
        let received_after = current_timestamp_us();
        ingester
            .ingest_lossless(MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: 1,
                bids: vec![],
                asks: vec![],
                sequence: 1,
                source_venue: None,
                timestamps: Default::default(),

                provider_identity: None,
                is_synthetic: false,
            }))
            .await
            .unwrap();

        let mut received = Vec::new();
        consumer.consume_events(|tracked| {
            received.push(tracked);
            false
        });
        assert_eq!(received.len(), 1);
        assert!(received[0].tracker.origin_time >= received_after);
        let MarketEvent::Snapshot(snapshot) = &received[0].event else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.timestamp, 1);
    }

    #[tokio::test]
    async fn tracked_lossless_ingestion_preserves_adapter_receive_and_parse_stages() {
        let (mut ingester, mut consumer) = EventIngester::new(IngestionConfig::default());
        let origin = hft_core::monotonic_micros();
        let mut tracker = LatencyTracker::from_monotonic(origin);
        tracker.record_stage_with_offset(LatencyStage::WsReceive, 0);
        tracker.record_stage_with_offset(LatencyStage::Parsing, 7);
        let tracked = TrackedMarketEvent {
            event: MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: current_timestamp_us(),
                bids: vec![],
                asks: vec![],
                sequence: 1,
                source_venue: None,
                timestamps: Default::default(),

                provider_identity: None,
                is_synthetic: false,
            }),
            tracker,
            previous_sequence: None,
        };

        ingester.ingest_tracked_lossless(tracked).await.unwrap();

        let mut received = Vec::new();
        consumer.consume_events(|tracked| {
            received.push(tracked);
            false
        });
        let tracked = &received[0];
        assert_eq!(
            tracked
                .tracker
                .get_measurement(LatencyStage::Parsing)
                .unwrap()
                .duration_micros,
            7
        );
        assert!(tracked
            .tracker
            .get_measurement(LatencyStage::Ingestion)
            .is_some());
    }

    #[test]
    fn ingester_updates_lockfree_engine_telemetry_counters() {
        let telemetry = Arc::new(EngineTelemetry::new(current_timestamp_us()));
        let config = IngestionConfig {
            queue_capacity: 2,
            stale_threshold_us: 1_000,
            backpressure_policy: BackpressurePolicy::DropNew,
            ..Default::default()
        };
        let (mut ingester, _consumer) = EventIngester::new(config);
        ingester.set_telemetry(Arc::clone(&telemetry));

        let make_snapshot = |ts: u64, seq: u64| {
            MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: ts,
                bids: vec![],
                asks: vec![],
                sequence: seq,
                source_venue: None,
                timestamps: Default::default(),
                provider_identity: None,
                is_synthetic: false,
            })
        };

        let now = current_timestamp_us();
        // `spsc_ring_buffer(2)` reserves one sentinel slot (usable capacity = 1):
        // seq 1 enqueues, seq 2 & seq 3 drop, seq 4 is rejected as stale.
        ingester.ingest(make_snapshot(now, 1)).unwrap();
        ingester.ingest(make_snapshot(now, 2)).unwrap();
        ingester.ingest(make_snapshot(now, 3)).unwrap();
        ingester.ingest(make_snapshot(0, 4)).unwrap();

        let snap = telemetry.counters.snapshot();
        assert_eq!(snap.events_received, 4);
        assert_eq!(snap.events_dropped, 2);
        assert_eq!(snap.events_dropped, ingester.metrics().events_dropped);
        assert_eq!(snap.events_stale, 1);
    }
}
