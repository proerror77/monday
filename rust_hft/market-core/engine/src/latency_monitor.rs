//! 統一延遲監控服務
//!
//! 收集並統計各階段的延遲數據，提供實時監控和告警功能

use hft_core::latency::LatencyStageStats;
use hft_core::{now_micros, LatencyStage};
use smallvec::SmallVec;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{debug, info, warn};

/// 延遲監控配置
#[derive(Debug, Clone)]
pub struct LatencyMonitorConfig {
    /// 各階段延遲告警閾值（微秒）
    pub alert_thresholds: HashMap<LatencyStage, u64>,
    /// 運維健康窗口大小（樣本數；不得作為 benchmark 證據）
    pub window_size: usize,
    /// 統計報告間隔（毫秒）
    pub report_interval_ms: u64,
}

impl Default for LatencyMonitorConfig {
    fn default() -> Self {
        let mut alert_thresholds = HashMap::new();
        // 延遲閾值設定（公網環境建議將 Ingestion 放寬到 30ms）
        alert_thresholds.insert(LatencyStage::WsReceive, 100); // 100μs 內完成
        alert_thresholds.insert(LatencyStage::Parsing, 500); // 0.5ms
        alert_thresholds.insert(LatencyStage::Ingestion, 30_000); // 30ms
        alert_thresholds.insert(LatencyStage::Aggregation, 500); // 0.5ms
        alert_thresholds.insert(LatencyStage::Strategy, 2000); // 2ms
        alert_thresholds.insert(LatencyStage::Risk, 1500); // 1.5ms
        alert_thresholds.insert(LatencyStage::Execution, 5000); // 5ms
        alert_thresholds.insert(LatencyStage::Submission, 10_000); // 10ms
        alert_thresholds.insert(LatencyStage::EndToEnd, 25_000);
        alert_thresholds.insert(LatencyStage::IntentToResponse, 25_000);
        Self {
            alert_thresholds,
            window_size: 200,
            report_interval_ms: 1000, // 每 1 秒報告一次
        }
    }
}

const LATENCY_STAGE_COUNT: usize = LatencyStage::all_stages().len();

#[derive(Debug)]
struct AtomicLatencyWindow {
    cursor: AtomicU64,
    samples: Box<[AtomicU64]>,
}

impl AtomicLatencyWindow {
    fn new(capacity: usize) -> Self {
        let samples = (0..capacity.max(1))
            .map(|_| AtomicU64::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            cursor: AtomicU64::new(0),
            samples,
        }
    }

    #[inline]
    fn record(&self, encoded: u64) -> usize {
        let slot = self.cursor.fetch_add(1, Ordering::Relaxed) as usize % self.samples.len();
        self.samples[slot].store(encoded, Ordering::Release);
        slot
    }

    fn reset(&self) {
        self.cursor.store(0, Ordering::Relaxed);
        for sample in &self.samples {
            sample.store(0, Ordering::Release);
        }
    }
}

#[inline]
const fn stage_index(stage: LatencyStage) -> usize {
    match stage {
        LatencyStage::WsReceive => 0,
        LatencyStage::Parsing => 1,
        LatencyStage::Ingestion => 2,
        LatencyStage::Aggregation => 3,
        LatencyStage::Strategy => 4,
        LatencyStage::Risk => 5,
        LatencyStage::Execution => 6,
        LatencyStage::Submission => 7,
        LatencyStage::EndToEnd => 8,
        LatencyStage::IntentToResponse => 9,
    }
}

/// Keep the default 200-sample read on the stack. Use HDR's nearest-rank
/// semantics without allocating a 120-second histogram for each query.
fn summarize(stage: LatencyStage, encoded: impl Iterator<Item = u64>) -> Option<LatencyStageStats> {
    let mut values: SmallVec<[u64; 256]> = encoded
        .filter(|sample| *sample != 0)
        .map(|sample| (sample - 1).max(1))
        .collect();
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let count = values.len();
    let rank = |per_mille: usize| values[(count * per_mille).div_ceil(1000) - 1];
    Some(LatencyStageStats {
        stage,
        count: count as u64,
        min_micros: values[0],
        max_micros: values[count - 1],
        mean_micros: values.iter().map(|v| u128::from(*v)).sum::<u128>() as f64 / count as f64,
        p50_micros: rank(500),
        p95_micros: rank(950),
        p99_micros: rank(990),
        p999_micros: rank(999),
    })
}

/// 延遲監控服務
#[derive(Debug)]
pub struct LatencyMonitor {
    config: LatencyMonitorConfig,
    /// Rolling windows for non-destructive telemetry reads.
    samples: [AtomicLatencyWindow; LATENCY_STAGE_COUNT],
    /// Sentinel alone consumes fresh observations. Reuse the rolling slots' indices.
    fresh_market: Box<[AtomicU64]>,
    fresh_orders: Box<[AtomicU64]>,
    /// 最後報告時間（微秒）
    last_report_time: AtomicU64,
}

impl LatencyMonitor {
    /// 創建新的延遲監控器
    pub fn new(config: LatencyMonitorConfig) -> Self {
        Self::new_at(config, now_micros())
    }

    /// Construct a latency monitor anchored at an explicit timestamp without
    /// querying system wall time.
    pub fn new_at(config: LatencyMonitorConfig, start_time_us: u64) -> Self {
        let window_size = config.window_size.max(1);
        Self {
            config,
            samples: std::array::from_fn(|_| AtomicLatencyWindow::new(window_size)),
            fresh_market: AtomicLatencyWindow::new(window_size).samples,
            fresh_orders: AtomicLatencyWindow::new(window_size).samples,
            last_report_time: AtomicU64::new(start_time_us),
        }
    }

    /// 記錄延遲測量
    #[inline]
    pub fn record_latency(&self, stage: LatencyStage, latency_micros: u64) {
        let encoded = latency_micros.saturating_add(1);
        let slot = self.samples[stage_index(stage)].record(encoded);
        match stage {
            LatencyStage::EndToEnd => self.fresh_market[slot].store(encoded, Ordering::Release),
            LatencyStage::IntentToResponse => {
                self.fresh_orders[slot].store(encoded, Ordering::Release)
            }
            _ => (),
        }
    }

    /// 獲取指定階段的統計信息
    pub fn get_stage_stats(&self, stage: LatencyStage) -> Option<LatencyStageStats> {
        let samples = &self.samples[stage_index(stage)].samples;
        summarize(
            stage,
            samples.iter().map(|slot| slot.load(Ordering::Acquire)),
        )
    }

    /// Only the live Sentinel loop drains these bounded windows. Each atomic swap
    /// either takes a concurrent observation or leaves it for the next tick.
    /// Dashboard and gRPC reads always use the rolling windows instead.
    pub fn take_sentinel_latency(&self) -> [Option<LatencyStageStats>; 2] {
        [
            (LatencyStage::EndToEnd, &self.fresh_market),
            (LatencyStage::IntentToResponse, &self.fresh_orders),
        ]
        .map(|(stage, slots)| {
            summarize(
                stage,
                slots.iter().map(|slot| {
                    if slot.load(Ordering::Acquire) == 0 {
                        0
                    } else {
                        slot.swap(0, Ordering::AcqRel)
                    }
                }),
            )
        })
    }

    /// 獲取所有階段的統計信息
    pub fn get_all_stats(&self) -> HashMap<LatencyStage, LatencyStageStats> {
        let mut all_stats = HashMap::new();

        for stage in LatencyStage::all_stages() {
            if let Some(stats) = self.get_stage_stats(stage) {
                all_stats.insert(stage, stats);
            }
        }

        all_stats
    }

    /// 重置統計數據
    pub fn reset_stats(&self) {
        for samples in &self.samples {
            samples.reset();
        }
        for sample in self.fresh_market.iter().chain(self.fresh_orders.iter()) {
            sample.store(0, Ordering::Release);
        }
        self.last_report_time.store(now_micros(), Ordering::Relaxed);
    }

    /// 檢查並生成定期報告
    pub fn report_if_due(&self) {
        let now = now_micros();
        let last = self.last_report_time.load(Ordering::Relaxed);
        let elapsed_ms = (now - last) / 1000;

        if elapsed_ms >= self.config.report_interval_ms
            && self
                .last_report_time
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.generate_report();
        }
    }

    /// 生成延遲統計報告
    fn generate_report(&self) {
        let all_stats = self.get_all_stats();

        if all_stats.is_empty() {
            debug!("延遲運維窗口報告: 暫無數據");
            return;
        }

        info!(
            "=== 延遲運維窗口報告（最近最多 {} 個樣本；非 benchmark 證據）===",
            self.config.window_size
        );

        // 按階段順序輸出（含 EndToEnd）
        for stage in LatencyStage::all_stages().iter() {
            if let Some(stats) = all_stats.get(stage) {
                info!(
                    "{}: 樣本={}, 平均={:.1}μs, p50={}μs, p95={}μs, p99={}μs",
                    stats.stage.as_str(),
                    stats.count,
                    stats.mean_micros,
                    stats.p50_micros,
                    stats.p95_micros,
                    stats.p99_micros
                );
            }
        }

        // 檢查端到端延遲是否達標
        if let Some(e2e_stats) = all_stats.get(&LatencyStage::EndToEnd) {
            if e2e_stats.p99_micros <= 25000 {
                info!("端到端運維窗口正常: p99={}μs ≤ 25ms", e2e_stats.p99_micros);
            } else {
                warn!(
                    "端到端運維窗口超閾值: p99={}μs > 25ms",
                    e2e_stats.p99_micros
                );
            }
        }
    }

    /// 檢查特定階段是否存在延遲問題
    pub fn check_latency_health(&self, stage: LatencyStage) -> LatencyHealth {
        if let Some(stats) = self.get_stage_stats(stage) {
            if let Some(&threshold) = self.config.alert_thresholds.get(&stage) {
                if stats.p99_micros > threshold {
                    return LatencyHealth::Critical {
                        current_p99: stats.p99_micros,
                        threshold,
                    };
                } else if stats.p95_micros > threshold / 2 {
                    return LatencyHealth::Warning {
                        current_p95: stats.p95_micros,
                        threshold: threshold / 2,
                    };
                }
            }
            LatencyHealth::Healthy
        } else {
            LatencyHealth::NoData
        }
    }
}

/// 延遲健康狀態
#[derive(Debug, Clone, PartialEq)]
pub enum LatencyHealth {
    /// 健康狀態
    Healthy,
    /// 警告狀態（p95 超過閾值的一半）
    Warning { current_p95: u64, threshold: u64 },
    /// 危險狀態（p99 超過閾值）
    Critical { current_p99: u64, threshold: u64 },
    /// 無數據
    NoData,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn periodic_reporting_does_not_deadlock_recording() {
        let monitor = Arc::new(LatencyMonitor::new(LatencyMonitorConfig {
            report_interval_ms: 0,
            ..Default::default()
        }));
        let (completed_tx, completed_rx) = mpsc::channel();
        let worker_monitor = Arc::clone(&monitor);

        std::thread::spawn(move || {
            worker_monitor.record_latency(LatencyStage::Ingestion, 500);
            completed_tx.send(()).unwrap();
        });

        assert!(
            completed_rx
                .recv_timeout(Duration::from_millis(500))
                .is_ok(),
            "periodic latency reporting deadlocked record_latency"
        );
    }

    #[test]
    fn test_latency_monitor_basic() {
        let config = LatencyMonitorConfig::default();
        let monitor = LatencyMonitor::new(config);

        // 記錄一些延遲樣本
        monitor.record_latency(LatencyStage::Ingestion, 500);
        monitor.record_latency(LatencyStage::Ingestion, 800);
        monitor.record_latency(LatencyStage::Ingestion, 1200); // 超過閾值

        let stats = monitor.get_stage_stats(LatencyStage::Ingestion).unwrap();
        assert_eq!(stats.count, 3);
        assert_eq!(stats.min_micros, 500);
        assert_eq!(stats.max_micros, 1200);
    }

    #[test]
    fn test_latency_health_check() {
        let mut config = LatencyMonitorConfig::default();
        // 測試使用更嚴格的 Ingestion 閾值，便於快速觸發 Critical
        config
            .alert_thresholds
            .insert(LatencyStage::Ingestion, 1_000);
        let monitor = LatencyMonitor::new(config);

        // 添加一些正常的延遲樣本
        for _ in 0..100 {
            monitor.record_latency(LatencyStage::Ingestion, 300);
        }

        let health = monitor.check_latency_health(LatencyStage::Ingestion);
        assert_eq!(health, LatencyHealth::Healthy);

        // 添加一些高延遲樣本（超過 1ms 的閾值）
        for _ in 0..10 {
            monitor.record_latency(LatencyStage::Ingestion, 2000);
        }

        let health = monitor.check_latency_health(LatencyStage::Ingestion);
        assert!(matches!(health, LatencyHealth::Critical { .. }));
    }

    #[test]
    fn independent_windows_keep_sparse_order_tails_and_drain_once() {
        let monitor = LatencyMonitor::new_at(Default::default(), 0);
        for _ in 0..199 {
            monitor.record_latency(LatencyStage::EndToEnd, 10);
        }
        monitor.record_latency(LatencyStage::IntentToResponse, 100_000);
        for _ in 0..200 {
            monitor.record_latency(LatencyStage::EndToEnd, 10);
        }
        let stats = monitor.get_all_stats();
        assert_eq!(stats[&LatencyStage::EndToEnd].count, 200);
        assert_eq!(stats[&LatencyStage::EndToEnd].p99_micros, 10);
        assert_eq!(stats[&LatencyStage::IntentToResponse].count, 1);
        let [market, orders] = monitor.take_sentinel_latency();
        assert_eq!(market.unwrap().p99_micros, 10);
        assert_eq!(orders.unwrap().p99_micros, 100_000);
        assert!(monitor.take_sentinel_latency().iter().all(Option::is_none));
        assert_eq!(
            monitor.get_all_stats()[&LatencyStage::IntentToResponse].p99_micros,
            100_000
        );
    }

    #[test]
    fn sentinel_consumer_cannot_lose_or_replay_concurrent_writes_within_capacity() {
        let monitor = Arc::new(LatencyMonitor::new_at(Default::default(), 0));
        let writer = Arc::clone(&monitor);
        let handle = std::thread::spawn(move || {
            for value in 1..=200 {
                writer.record_latency(LatencyStage::IntentToResponse, value);
                std::thread::yield_now();
            }
        });
        let mut count = 0;
        while !handle.is_finished() {
            let [_, orders] = monitor.take_sentinel_latency();
            count += orders.map_or(0, |orders| orders.count);
            std::thread::yield_now();
        }
        handle.join().unwrap();
        let [_, orders] = monitor.take_sentinel_latency();
        count += orders.map_or(0, |orders| orders.count);
        assert_eq!(count, 200);
    }

    #[test]
    fn exact_nearest_rank_includes_large_samples_and_avoids_mean_overflow() {
        let monitor = LatencyMonitor::new_at(Default::default(), 0);
        let stage = LatencyStage::IntentToResponse;
        for i in 1..=198 {
            monitor.record_latency(stage, i);
        }
        for _ in 0..2 {
            monitor.record_latency(stage, u64::MAX - 1);
        }
        let stats = monitor.get_stage_stats(stage).unwrap();
        assert_eq!(stats.p50_micros, 100);
        assert_eq!(stats.p95_micros, 190);
        assert_eq!(stats.p99_micros, 198);
        assert_eq!(stats.p999_micros, u64::MAX - 1);
        assert_eq!(stats.max_micros, u64::MAX - 1);
        assert!(stats.mean_micros.is_finite());
        monitor.reset_stats();
        assert!(monitor.get_stage_stats(stage).is_none());
        assert!(monitor.take_sentinel_latency().iter().all(Option::is_none));
    }

    #[test]
    fn test_rolling_window() {
        let config = LatencyMonitorConfig {
            window_size: 5,
            ..Default::default()
        };
        let monitor = LatencyMonitor::new(config);

        // 添加超過窗口大小的樣本
        for i in 1..=10 {
            monitor.record_latency(LatencyStage::Ingestion, i * 100);
        }

        let stats = monitor.get_stage_stats(LatencyStage::Ingestion).unwrap();
        assert_eq!(stats.count, 5); // 應該只保留最後 5 個樣本
        assert_eq!(stats.min_micros, 600); // 最小值應該是第 6 個樣本
        assert_eq!(stats.max_micros, 1000); // 最大值應該是第 10 個樣本
    }
}
