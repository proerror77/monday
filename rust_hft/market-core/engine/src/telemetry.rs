//! Unified lock-free engine telemetry and wait-free SPSC structured event ring.
//!
//! All hot-path counters live in cache-line-aligned atomic structs updated with
//! `Ordering::Relaxed` (single atomic instruction, zero heap allocation, zero locks).
//! Cold consumers (`/health`, `/readiness`, `/metrics.json`, status-bar logging, and
//! cold NDJSON writers) read snapshots without ever acquiring `Mutex<Engine>`.

pub use crate::markouts::FillMarkoutSnapshot;
pub use crate::telemetry_markouts::MarkoutTelemetryAtomic;
pub use crate::telemetry_ring::{
    create_telemetry_event_ring, TelemetryEventConsumer, TelemetryEventProducer,
    TelemetryEventRecord, DEFAULT_TELEMETRY_EVENT_RING_CAPACITY,
};
use crate::{RuntimeTruthStatus, TradingMode};
use hft_core::now_micros;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

const MODE_NORMAL: u8 = 0;
const MODE_DEGRADED: u8 = 1;
const MODE_PAUSED: u8 = 2;
const MODE_EMERGENCY: u8 = 3;

#[inline]
const fn trading_mode_to_u8(mode: TradingMode) -> u8 {
    match mode {
        TradingMode::Normal => MODE_NORMAL,
        TradingMode::Degraded => MODE_DEGRADED,
        TradingMode::Paused => MODE_PAUSED,
        TradingMode::Emergency => MODE_EMERGENCY,
    }
}

#[inline]
const fn u8_to_trading_mode(raw: u8) -> TradingMode {
    match raw {
        MODE_NORMAL => TradingMode::Normal,
        MODE_DEGRADED => TradingMode::Degraded,
        MODE_PAUSED => TradingMode::Paused,
        _ => TradingMode::Emergency,
    }
}

/// Cache-line-aligned hot-path atomic counters (all `Ordering::Relaxed`).
#[repr(align(64))]
#[derive(Debug, Default)]
pub struct HotAtomicCounters {
    pub cycle_count: AtomicU64,
    pub events_received: AtomicU64,
    pub events_dropped: AtomicU64,
    pub events_stale: AtomicU64,
    pub execution_events_processed: AtomicU64,
    pub snapshot_flips: AtomicU64,
    pub snapshot_version: AtomicU64,
    pub snapshot_publish_failed: AtomicU64,
    pub orders_submitted: AtomicU64,
    pub orders_ack: AtomicU64,
    pub orders_filled: AtomicU64,
    pub orders_rejected: AtomicU64,
    pub orders_canceled: AtomicU64,
    pub intents_dropped: AtomicU64,
    pub data_integrity_gaps: AtomicU64,
    pub reconcile_runs: AtomicU64,
    pub reconcile_errors: AtomicU64,
    pub telemetry_events_dropped: AtomicU64,
    pub feed_stale_transitions: AtomicU64,
    pub feed_crossed_transitions: AtomicU64,
    pub feed_gapped_transitions: AtomicU64,
    pub feed_cancel_all_triggers: AtomicU64,
    pub cancel_rejected_count: AtomicU64,
    pub pending_fill_transitions: AtomicU64,
    pub expected_reject_cooldowns: AtomicU64,
    pub fatal_reject_halts: AtomicU64,
}

/// Point-in-time snapshot of [`HotAtomicCounters`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotCountersSnapshot {
    pub cycle_count: u64,
    pub events_received: u64,
    pub events_dropped: u64,
    pub events_stale: u64,
    pub execution_events_processed: u64,
    pub snapshot_flips: u64,
    pub snapshot_version: u64,
    pub snapshot_publish_failed: u64,
    pub orders_submitted: u64,
    pub orders_ack: u64,
    pub orders_filled: u64,
    pub orders_rejected: u64,
    pub orders_canceled: u64,
    pub intents_dropped: u64,
    pub data_integrity_gaps: u64,
    pub reconcile_runs: u64,
    pub reconcile_errors: u64,
    pub telemetry_events_dropped: u64,
    pub feed_stale_transitions: u64,
    pub feed_crossed_transitions: u64,
    pub feed_gapped_transitions: u64,
    pub feed_cancel_all_triggers: u64,
    pub cancel_rejected_count: u64,
    pub pending_fill_transitions: u64,
    pub expected_reject_cooldowns: u64,
    pub fatal_reject_halts: u64,
}

impl HotAtomicCounters {
    #[inline]
    pub fn snapshot(&self) -> HotCountersSnapshot {
        HotCountersSnapshot {
            cycle_count: self.cycle_count.load(Ordering::Relaxed),
            events_received: self.events_received.load(Ordering::Relaxed),
            events_dropped: self.events_dropped.load(Ordering::Relaxed),
            events_stale: self.events_stale.load(Ordering::Relaxed),
            execution_events_processed: self.execution_events_processed.load(Ordering::Relaxed),
            snapshot_flips: self.snapshot_flips.load(Ordering::Relaxed),
            snapshot_version: self.snapshot_version.load(Ordering::Relaxed),
            snapshot_publish_failed: self.snapshot_publish_failed.load(Ordering::Relaxed),
            orders_submitted: self.orders_submitted.load(Ordering::Relaxed),
            orders_ack: self.orders_ack.load(Ordering::Relaxed),
            orders_filled: self.orders_filled.load(Ordering::Relaxed),
            orders_rejected: self.orders_rejected.load(Ordering::Relaxed),
            orders_canceled: self.orders_canceled.load(Ordering::Relaxed),
            intents_dropped: self.intents_dropped.load(Ordering::Relaxed),
            data_integrity_gaps: self.data_integrity_gaps.load(Ordering::Relaxed),
            reconcile_runs: self.reconcile_runs.load(Ordering::Relaxed),
            reconcile_errors: self.reconcile_errors.load(Ordering::Relaxed),
            telemetry_events_dropped: self.telemetry_events_dropped.load(Ordering::Relaxed),
            feed_stale_transitions: self.feed_stale_transitions.load(Ordering::Relaxed),
            feed_crossed_transitions: self.feed_crossed_transitions.load(Ordering::Relaxed),
            feed_gapped_transitions: self.feed_gapped_transitions.load(Ordering::Relaxed),
            feed_cancel_all_triggers: self.feed_cancel_all_triggers.load(Ordering::Relaxed),
            cancel_rejected_count: self.cancel_rejected_count.load(Ordering::Relaxed),
            pending_fill_transitions: self.pending_fill_transitions.load(Ordering::Relaxed),
            expected_reject_cooldowns: self.expected_reject_cooldowns.load(Ordering::Relaxed),
            fatal_reject_halts: self.fatal_reject_halts.load(Ordering::Relaxed),
        }
    }
}

/// Zero-allocation atomic execution-selectivity telemetry counters (exact 5 PR #1493 fields).
#[repr(align(64))]
#[derive(Debug, Default)]
pub struct SelectivityCountersAtomic {
    pub post_only_reject_count: AtomicU64,
    pub cancel_race_fill_count: AtomicU64,
    pub partial_fill_count: AtomicU64,
    pub burst_latency_applied_count: AtomicU64,
    pub missed_touch_queue_count: AtomicU64,
}

/// Point-in-time snapshot of [`SelectivityCountersAtomic`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectivityCountersSnapshot {
    pub post_only_reject_count: u64,
    pub cancel_race_fill_count: u64,
    pub partial_fill_count: u64,
    pub burst_latency_applied_count: u64,
    pub missed_touch_queue_count: u64,
}

impl SelectivityCountersAtomic {
    #[inline]
    pub fn snapshot(&self) -> SelectivityCountersSnapshot {
        SelectivityCountersSnapshot {
            post_only_reject_count: self.post_only_reject_count.load(Ordering::Relaxed),
            cancel_race_fill_count: self.cancel_race_fill_count.load(Ordering::Relaxed),
            partial_fill_count: self.partial_fill_count.load(Ordering::Relaxed),
            burst_latency_applied_count: self.burst_latency_applied_count.load(Ordering::Relaxed),
            missed_touch_queue_count: self.missed_touch_queue_count.load(Ordering::Relaxed),
        }
    }
}

impl SelectivityCountersSnapshot {
    #[inline]
    pub fn saturating_add(self, other: Self) -> Self {
        Self {
            post_only_reject_count: self
                .post_only_reject_count
                .saturating_add(other.post_only_reject_count),
            cancel_race_fill_count: self
                .cancel_race_fill_count
                .saturating_add(other.cancel_race_fill_count),
            partial_fill_count: self
                .partial_fill_count
                .saturating_add(other.partial_fill_count),
            burst_latency_applied_count: self
                .burst_latency_applied_count
                .saturating_add(other.burst_latency_applied_count),
            missed_touch_queue_count: self
                .missed_touch_queue_count
                .saturating_add(other.missed_touch_queue_count),
        }
    }
}

/// Fail-closed readiness evaluation detail returned by [`EngineTelemetry::assess_readiness`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadinessDetail {
    pub idle_secs: f64,
    pub queue_utilization: f64,
    pub max_idle_secs: u64,
    pub max_utilization: f64,
    pub reconciliation_complete: bool,
    pub reconciliation_healthy: bool,
    pub reconciliation_age_secs: Option<f64>,
    pub risk_halted: bool,
    pub data_integrity_gaps: u64,
}

/// Lock-free point-in-time snapshot of [`EngineTelemetry`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineTelemetrySnapshot {
    pub counters: HotCountersSnapshot,
    pub selectivity: SelectivityCountersSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_markouts_bps: Option<FillMarkoutSnapshot>,
    pub is_running: bool,
    pub risk_halted: bool,
    pub trading_mode: TradingMode,
    pub last_activity_us: u64,
    pub queue_utilization: f64,
    pub start_time_us: u64,
    pub uptime_seconds: u64,
    pub consumers_count: usize,
    pub strategies_count: usize,
    pub execution_clients_count: usize,
}

/// Unified lock-free telemetry surface shared across `Engine`, `ExecutionWorker`,
/// `EventIngester`, `SimulatedExecutionClient`, `SystemRuntime`, and cold HTTP readers.
#[derive(Debug)]
pub struct EngineTelemetry {
    pub counters: HotAtomicCounters,
    pub selectivity: Arc<SelectivityCountersAtomic>,
    pub fill_markouts: MarkoutTelemetryAtomic,
    pub is_running: AtomicBool,
    pub risk_halted: AtomicBool,
    pub trading_mode: AtomicU8,
    pub last_activity_us: AtomicU64,
    pub queue_utilization_ppm: AtomicU64,
    pub start_time_us: AtomicU64,
    pub consumers_count: AtomicU64,
    pub strategies_count: AtomicU64,
    pub execution_clients_count: AtomicU64,
    pub active_feed_fault_count: AtomicU64,
    pub oldest_feed_fault_since_us: AtomicU64,
}

impl EngineTelemetry {
    pub fn new(start_time_us: u64) -> Self {
        Self::with_selectivity(
            start_time_us,
            Arc::new(SelectivityCountersAtomic::default()),
        )
    }

    pub fn with_selectivity(
        start_time_us: u64,
        selectivity: Arc<SelectivityCountersAtomic>,
    ) -> Self {
        Self {
            counters: HotAtomicCounters::default(),
            selectivity,
            fill_markouts: MarkoutTelemetryAtomic::default(),
            is_running: AtomicBool::new(true),
            risk_halted: AtomicBool::new(false),
            trading_mode: AtomicU8::new(MODE_NORMAL),
            last_activity_us: AtomicU64::new(start_time_us),
            queue_utilization_ppm: AtomicU64::new(0),
            start_time_us: AtomicU64::new(start_time_us),
            consumers_count: AtomicU64::new(0),
            strategies_count: AtomicU64::new(0),
            execution_clients_count: AtomicU64::new(0),
            active_feed_fault_count: AtomicU64::new(0),
            oldest_feed_fault_since_us: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn set_running(&self, running: bool) {
        self.is_running.store(running, Ordering::Relaxed);
    }

    #[inline]
    pub fn is_running(&self) -> bool {
        self.is_running.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn set_trading_mode(&self, mode: TradingMode) {
        self.trading_mode
            .store(trading_mode_to_u8(mode), Ordering::Relaxed);
        self.risk_halted.store(
            matches!(mode, TradingMode::Paused | TradingMode::Emergency),
            Ordering::Relaxed,
        );
    }

    #[inline]
    pub fn trading_mode_value(&self) -> TradingMode {
        u8_to_trading_mode(self.trading_mode.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn note_activity(&self, now_us: u64) {
        self.last_activity_us.store(now_us, Ordering::Relaxed);
    }

    #[inline]
    pub fn set_queue_utilization(&self, utilization: f64) {
        let clamped = if utilization.is_finite() {
            utilization.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let ppm = (clamped * 1_000_000.0).round() as u64;
        self.queue_utilization_ppm.store(ppm, Ordering::Relaxed);
    }

    #[inline]
    pub fn queue_utilization(&self) -> f64 {
        self.queue_utilization_ppm.load(Ordering::Relaxed) as f64 / 1_000_000.0
    }

    #[inline]
    pub fn set_feed_fault_summary(&self, active_count: usize, oldest_fault_since_us: Option<u64>) {
        self.oldest_feed_fault_since_us
            .store(oldest_fault_since_us.unwrap_or(0), Ordering::Relaxed);
        self.active_feed_fault_count
            .store(active_count as u64, Ordering::Release);
    }

    /// Returns `(active_feed_fault_count, max_feed_fault_duration_us)` without locking `Engine`.
    #[inline]
    pub fn feed_fault_snapshot(&self, now_us: u64) -> (usize, u64) {
        let active = self.active_feed_fault_count.load(Ordering::Acquire) as usize;
        if active == 0 {
            return (0, 0);
        }
        let oldest = self.oldest_feed_fault_since_us.load(Ordering::Relaxed);
        let max_duration_us = if oldest > 0 {
            now_us.saturating_sub(oldest)
        } else {
            0
        };
        (active, max_duration_us)
    }

    /// Capture a lock-free snapshot using `hft_core::now_micros()`.
    pub fn snapshot(&self) -> EngineTelemetrySnapshot {
        self.snapshot_at(now_micros())
    }

    /// Capture a lock-free snapshot at an explicit microsecond timestamp.
    pub fn snapshot_at(&self, now_us: u64) -> EngineTelemetrySnapshot {
        let start_time_us = self.start_time_us.load(Ordering::Relaxed);
        EngineTelemetrySnapshot {
            counters: self.counters.snapshot(),
            selectivity: self.selectivity.snapshot(),
            fill_markouts_bps: self.fill_markouts.snapshot(),
            is_running: self.is_running.load(Ordering::Relaxed),
            risk_halted: self.risk_halted.load(Ordering::Relaxed),
            trading_mode: self.trading_mode_value(),
            last_activity_us: self.last_activity_us.load(Ordering::Relaxed),
            queue_utilization: self.queue_utilization(),
            start_time_us,
            uptime_seconds: now_us.saturating_sub(start_time_us) / 1_000_000,
            consumers_count: self.consumers_count.load(Ordering::Relaxed) as usize,
            strategies_count: self.strategies_count.load(Ordering::Relaxed) as usize,
            execution_clients_count: self.execution_clients_count.load(Ordering::Relaxed) as usize,
        }
    }

    /// Lock-free fail-closed readiness assessment (idle timeout, queue utilization,
    /// reconciliation freshness/health, risk halt, and data integrity gaps).
    pub fn assess_readiness(
        &self,
        runtime_truth: &RuntimeTruthStatus,
        max_utilization: f64,
        max_idle_secs: u64,
        now_us: u64,
    ) -> (bool, ReadinessDetail) {
        let last = self.last_activity_us.load(Ordering::Relaxed);
        let idle_secs = now_us.saturating_sub(last) as f64 / 1_000_000.0;
        let util = self.queue_utilization();
        let truth_observed_at_us = runtime_truth.observed_at_us;
        let truth_age_secs = (truth_observed_at_us > 0)
            .then(|| now_us.saturating_sub(truth_observed_at_us) as f64 / 1_000_000.0);
        let reconciliation_complete = runtime_truth.reconciliation_complete;
        let reconciliation_healthy = runtime_truth.reconciliation_healthy;
        let risk_halted = self.risk_halted.load(Ordering::Relaxed);
        let data_integrity_gaps = self.counters.data_integrity_gaps.load(Ordering::Relaxed);
        let is_running = self.is_running.load(Ordering::Relaxed);
        let reconciliation_ready = match truth_age_secs {
            None => false,
            Some(age) => {
                reconciliation_complete && reconciliation_healthy && age <= max_idle_secs as f64
            }
        };
        let ready = is_running
            && idle_secs <= max_idle_secs as f64
            && util <= max_utilization
            && reconciliation_ready
            && !risk_halted
            && data_integrity_gaps == 0;
        (
            ready,
            ReadinessDetail {
                idle_secs,
                queue_utilization: util,
                max_idle_secs,
                max_utilization,
                reconciliation_complete,
                reconciliation_healthy,
                reconciliation_age_secs: truth_age_secs,
                risk_halted,
                data_integrity_gaps,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_are_cache_line_aligned() {
        assert_eq!(std::mem::align_of::<HotAtomicCounters>(), 64);
        assert_eq!(std::mem::align_of::<SelectivityCountersAtomic>(), 64);
        assert_eq!(std::mem::align_of::<MarkoutTelemetryAtomic>(), 64);
    }

    #[test]
    fn readiness_fails_closed_until_fresh_healthy_truth_is_observed() {
        let now_us = 10_000_000;
        let telemetry = EngineTelemetry::new(now_us);
        let default_truth = RuntimeTruthStatus::default();
        let (ready, detail) = telemetry.assess_readiness(&default_truth, 0.9, 5, now_us);
        assert!(!ready);
        assert_eq!(detail.reconciliation_age_secs, None);
        assert!(!detail.reconciliation_complete);
        assert!(!detail.reconciliation_healthy);

        let healthy_truth = RuntimeTruthStatus {
            reconciliation_complete: true,
            reconciliation_healthy: true,
            observed_at_us: now_us - 1_000_000,
            account_id: None,
        };
        let (ready, detail) = telemetry.assess_readiness(&healthy_truth, 0.9, 5, now_us);
        assert!(ready);
        assert_eq!(detail.reconciliation_age_secs, Some(1.0));
        assert!(!detail.risk_halted);
        assert_eq!(detail.data_integrity_gaps, 0);

        // Stale runtime truth fails closed.
        let (ready, _) = telemetry.assess_readiness(&healthy_truth, 0.9, 5, now_us + 6_000_000);
        assert!(!ready);

        // Risk halt fails closed.
        telemetry.set_trading_mode(TradingMode::Paused);
        let (ready, detail) = telemetry.assess_readiness(&healthy_truth, 0.9, 5, now_us);
        assert!(!ready);
        assert!(detail.risk_halted);

        // Data integrity gap fails closed.
        telemetry.set_trading_mode(TradingMode::Normal);
        telemetry
            .counters
            .data_integrity_gaps
            .fetch_add(1, Ordering::Relaxed);
        let (ready, detail) = telemetry.assess_readiness(&healthy_truth, 0.9, 5, now_us);
        assert!(!ready);
        assert_eq!(detail.data_integrity_gaps, 1);

        // Queue utilization overload fails closed.
        telemetry
            .counters
            .data_integrity_gaps
            .store(0, Ordering::Relaxed);
        telemetry.set_queue_utilization(0.95);
        let (ready, detail) = telemetry.assess_readiness(&healthy_truth, 0.9, 5, now_us);
        assert!(!ready);
        assert!((detail.queue_utilization - 0.95).abs() < 1e-6);

        // Stopped engine fails closed.
        telemetry.set_queue_utilization(0.1);
        telemetry.set_running(false);
        let (ready, _) = telemetry.assess_readiness(&healthy_truth, 0.9, 5, now_us);
        assert!(!ready);
    }

    #[test]
    fn telemetry_ring_drops_without_blocking_when_full() {
        let telemetry = Arc::new(EngineTelemetry::new(1_000_000));
        let (mut tx, mut rx) = create_telemetry_event_ring(2, Arc::clone(&telemetry));

        assert!(tx.try_push(TelemetryEventRecord::OrderCancel {
            timestamp_us: 1,
            order_id: "o1".to_string(),
        }));
        assert!(tx.try_push(TelemetryEventRecord::OrderCancel {
            timestamp_us: 2,
            order_id: "o2".to_string(),
        }));
        assert!(!tx.try_push(TelemetryEventRecord::OrderCancel {
            timestamp_us: 3,
            order_id: "o3".to_string(),
        }));

        assert_eq!(
            telemetry
                .counters
                .telemetry_events_dropped
                .load(Ordering::Relaxed),
            1
        );

        let mut drained = Vec::new();
        assert_eq!(rx.drain_batch(&mut drained, 8), 2);
        assert_eq!(drained.len(), 2);
    }
}
