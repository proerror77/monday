//! Sentinel - 自動化風控哨兵
//!
//! 取代 Python control_ws 的功能，在 Rust 內部實現：
//! - 延遲監控 (Latency Guard)
//! - 回撤監控 (Drawdown Guard)
//! - 自動降頻/停止交易
//! - Kill Switch 機制
//!
//! 設計原則：
//! - 微秒級響應（不依賴 Python/gRPC）
//! - 配置驅動（可熱重載）
//! - 自動恢復機制

use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// Sentinel 配置
#[derive(Debug, Clone)]
pub struct SentinelConfig {
    // === 延遲監控 ===
    /// 延遲警告閾值 (microseconds)
    pub latency_warn_us: u64,
    /// 延遲降頻閾值 (microseconds)
    pub latency_degrade_us: u64,
    /// 延遲停止閾值 (microseconds)
    pub latency_stop_us: u64,

    // === 回撤監控 ===
    /// 回撤警告閾值 (百分比)
    pub drawdown_warn_pct: f64,
    /// 回撤降頻閾值 (百分比)
    pub drawdown_degrade_pct: f64,
    /// 回撤停止閾值 (百分比)
    pub drawdown_stop_pct: f64,
    /// 緊急平倉閾值 (百分比)
    pub drawdown_emergency_pct: f64,

    // === 降頻策略 ===
    /// 降頻時減倉比例
    pub degrade_reduce_position_pct: f64,
    /// 降頻時最大下單頻率 (orders/second)
    pub degrade_max_orders_per_second: f64,

    // === 恢復條件 ===
    /// 延遲恢復閾值 (microseconds)
    pub recovery_latency_below_us: u64,
    /// 恢復冷卻時間 (seconds)
    pub recovery_cooldown_secs: u64,

    // === 連續異常計數 ===
    /// 連續異常次數觸發動作
    pub consecutive_anomaly_threshold: u32,

    /// Extra EmergencyExit cancel attempts after the first latch.
    /// Engine Emergency rejects new intents but does not cancel open venue orders.
    pub emergency_cancel_retries: u32,

    /// Maximum time a symbol may remain in a feed fault before Sentinel stops trading.
    pub max_unrecovered_feed_gap_us: u64,

    /// Maximum recoverable per-symbol feed gap transitions tolerated within `feed_gap_window_secs`.
    pub max_feed_gaps_per_window: u64,

    /// Sliding window length for counting repeated recoverable feed gaps.
    pub feed_gap_window_secs: u64,
}

impl Default for SentinelConfig {
    fn default() -> Self {
        Self {
            // 延遲閾值
            latency_warn_us: 15_000,    // 15ms 警告
            latency_degrade_us: 25_000, // 25ms 降頻
            latency_stop_us: 50_000,    // 50ms 停止

            // 回撤閾值
            drawdown_warn_pct: 2.0,      // 2% 警告
            drawdown_degrade_pct: 3.0,   // 3% 降頻
            drawdown_stop_pct: 5.0,      // 5% 停止
            drawdown_emergency_pct: 7.0, // 7% 緊急平倉

            // 降頻策略
            degrade_reduce_position_pct: 50.0,
            degrade_max_orders_per_second: 1.0,

            // 恢復條件
            recovery_latency_below_us: 10_000,
            recovery_cooldown_secs: 300,

            // 連續異常
            consecutive_anomaly_threshold: 3,

            // First EmergencyExit plus this many follow-up cancel attempts.
            emergency_cancel_retries: 5,

            // Tolerate isolated recoverable WS blips handled by FeedValidityGate while
            // escalating prolonged unrecovered outages or reconnect storms to Stop.
            max_unrecovered_feed_gap_us: 60_000_000,
            max_feed_gaps_per_window: 10,
            feed_gap_window_secs: 60,
        }
    }
}

/// Sentinel 動作
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SentinelAction {
    /// 正常運行
    Continue,
    /// 發出警告
    Warn,
    /// 進入降頻模式
    Degrade,
    /// 停止交易
    Stop,
    /// 緊急平倉
    EmergencyExit,
}

impl SentinelAction {
    /// 獲取動作優先級（數字越大越嚴重）
    pub fn priority(&self) -> u8 {
        match self {
            Self::Continue => 0,
            Self::Warn => 1,
            Self::Degrade => 2,
            Self::Stop => 3,
            Self::EmergencyExit => 4,
        }
    }

    /// 合併兩個動作，取更嚴重的
    pub fn merge(self, other: Self) -> Self {
        if self.priority() >= other.priority() {
            self
        } else {
            other
        }
    }
}

/// Sentinel 狀態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SentinelState {
    /// 正常運行
    Normal,
    /// 降頻模式
    Degraded,
    /// 已停止
    Stopped,
    /// 緊急狀態
    Emergency,
    /// 恢復中
    Recovering,
}

/// 系統統計數據（每個 tick 更新）
#[derive(Debug, Clone, Default)]
pub struct SystemStats {
    /// 當前延遲 p99 (microseconds)
    pub latency_p99_us: u64,
    /// 當前延遲 p50 (microseconds)
    pub latency_p50_us: u64,
    /// 當前回撤 (百分比)
    pub drawdown_pct: f64,
    /// 當前 PnL
    pub pnl: f64,
    /// 高水位 PnL
    pub high_water_mark: f64,
    /// 當前持倉數量
    pub position_count: i64,
    /// 當前名義價值
    pub notional_value: f64,
    /// 訂單提交率 (orders/second)
    pub order_rate: f64,
    /// 數據間隙次數
    pub data_gap_count: u64,
    /// Number of symbols currently in a FeedValidityGate fault state (Stale/Crossed/Gapped).
    pub active_feed_fault_count: usize,
    /// Longest active FeedValidityGate fault duration across symbols (microseconds).
    pub max_feed_fault_duration_us: u64,
    /// Monotonic count of recoverable per-symbol feed gap transitions.
    pub feed_gap_transitions: u64,
}

/// Fresh P99s since the last live poll. An idle cohort has no observation.
#[derive(Clone, Copy, Default)]
pub struct LatencyObservations {
    pub market_us: Option<u64>,
    pub orders_us: Option<u64>,
}

#[derive(Default)]
struct LatencyHistory {
    violations: u32,
    last_us: u64,
}

/// Sentinel 哨兵 - 自動化風控核心
pub struct Sentinel {
    config: SentinelConfig,
    state: SentinelState,

    // 延遲追蹤
    market: LatencyHistory,
    orders: LatencyHistory,

    // 回撤追蹤
    consecutive_drawdown_violations: u32,
    last_data_gap_count: u64,
    last_feed_gap_transitions: u64,
    recent_feed_gaps: VecDeque<Instant>,

    // 恢復追蹤
    last_violation_time: Option<Instant>,
    degraded_since: Option<Instant>,
    emergency_cancel_retries_remaining: u32,

    // 統計
    total_checks: u64,
    total_warnings: u64,
    total_degrades: u64,
    total_stops: u64,
}

impl Sentinel {
    /// 創建新的 Sentinel
    pub fn new(config: SentinelConfig) -> Self {
        Self {
            config,
            state: SentinelState::Normal,
            market: LatencyHistory::default(),
            orders: LatencyHistory::default(),
            consecutive_drawdown_violations: 0,
            last_data_gap_count: 0,
            last_feed_gap_transitions: 0,
            recent_feed_gaps: VecDeque::new(),
            last_violation_time: None,
            degraded_since: None,
            emergency_cancel_retries_remaining: 0,
            total_checks: 0,
            total_warnings: 0,
            total_degrades: 0,
            total_stops: 0,
        }
    }

    /// 使用默認配置創建
    pub fn with_defaults() -> Self {
        Self::new(SentinelConfig::default())
    }

    /// 獲取當前狀態
    pub fn state(&self) -> SentinelState {
        self.state
    }

    /// 獲取配置
    pub fn config(&self) -> &SentinelConfig {
        &self.config
    }

    /// 更新配置（支持熱重載）
    pub fn update_config(&mut self, config: SentinelConfig) {
        info!("Sentinel config updated");
        self.config = config;
    }

    /// 檢查系統狀態並返回建議動作
    ///
    /// 這個函數應該在每個 engine tick 中調用
    pub fn check(&mut self, stats: &SystemStats) -> SentinelAction {
        self.check_with_latency(
            stats,
            LatencyObservations {
                market_us: Some(stats.latency_p99_us),
                orders_us: None,
            },
        )
    }

    /// Each cohort advances its own streak only when new samples arrive.
    pub fn check_with_latency(
        &mut self,
        stats: &SystemStats,
        observations: LatencyObservations,
    ) -> SentinelAction {
        self.total_checks += 1;

        if self.state == SentinelState::Emergency {
            return self.emergency_cancel_retry_action();
        }

        // 檢查延遲
        let latency_action = self.check_latency(observations);

        // 檢查回撤
        let drawdown_action = self.check_drawdown(stats);

        // A newly dropped market event or failed account snapshot invalidates the trading view.
        // Stop immediately and require operator-controlled recovery.
        let data_action = if stats.data_gap_count > self.last_data_gap_count {
            error!(
                "Market-data integrity gap detected: {} -> {}",
                self.last_data_gap_count, stats.data_gap_count
            );
            self.last_data_gap_count = stats.data_gap_count;
            SentinelAction::Stop
        } else {
            SentinelAction::Continue
        };

        let feed_action = self.check_feed_health(stats);

        // 合併動作（取更嚴重的）
        let action = latency_action
            .merge(drawdown_action)
            .merge(data_action)
            .merge(feed_action);

        // 更新狀態
        self.update_state(action);

        // 檢查恢復條件
        if (self.state == SentinelState::Degraded || self.state == SentinelState::Recovering)
            && self.should_recover(stats)
        {
            self.recover();
            return SentinelAction::Continue;
        }

        action
    }

    /// 檢查延遲
    fn check_latency(&mut self, observations: LatencyObservations) -> SentinelAction {
        let mut action = SentinelAction::Continue;
        for (cohort, history, sample) in [
            ("market", &mut self.market, observations.market_us),
            ("orders", &mut self.orders, observations.orders_us),
        ] {
            let Some(latency) = sample else { continue };
            history.last_us = latency;
            let critical = latency >= self.config.latency_stop_us;
            if critical || latency >= self.config.latency_degrade_us {
                history.violations = history.violations.saturating_add(1);
                self.last_violation_time = Some(Instant::now());
                if history.violations < self.config.consecutive_anomaly_threshold {
                    continue;
                }
                let consecutive = history.violations;
                if critical {
                    error!(
                        cohort,
                        latency, consecutive, "Latency stop threshold reached"
                    );
                    action = action.merge(SentinelAction::Stop);
                } else {
                    warn!(
                        cohort,
                        latency, consecutive, "Latency degrade threshold reached"
                    );
                    action = action.merge(SentinelAction::Degrade);
                }
            } else if latency >= self.config.latency_warn_us {
                warn!(cohort, latency, "Latency warning");
                action = action.merge(SentinelAction::Warn);
            } else {
                history.violations = 0;
            }
        }
        match action {
            SentinelAction::Warn => self.total_warnings += 1,
            SentinelAction::Degrade => self.total_degrades += 1,
            SentinelAction::Stop => self.total_stops += 1,
            _ => (),
        }
        action
    }

    fn check_feed_health(&mut self, stats: &SystemStats) -> SentinelAction {
        let now = Instant::now();
        let delta_gaps = stats
            .feed_gap_transitions
            .saturating_sub(self.last_feed_gap_transitions);
        self.last_feed_gap_transitions = stats.feed_gap_transitions;

        if delta_gaps > 0 {
            let cap = self
                .config
                .max_feed_gaps_per_window
                .saturating_add(1)
                .max(1) as usize;
            let to_record = (delta_gaps as usize).min(cap);
            for _ in 0..to_record {
                self.recent_feed_gaps.push_back(now);
            }
        }

        let window = Duration::from_secs(self.config.feed_gap_window_secs);
        while let Some(&oldest) = self.recent_feed_gaps.front() {
            if now.saturating_duration_since(oldest) >= window {
                self.recent_feed_gaps.pop_front();
            } else {
                break;
            }
        }

        if stats.active_feed_fault_count > 0
            && self.config.max_unrecovered_feed_gap_us > 0
            && stats.max_feed_fault_duration_us >= self.config.max_unrecovered_feed_gap_us
        {
            error!(
                active_feed_fault_count = stats.active_feed_fault_count,
                max_feed_fault_duration_us = stats.max_feed_fault_duration_us,
                limit_us = self.config.max_unrecovered_feed_gap_us,
                "Prolonged unrecovered feed fault detected; stopping trading"
            );
            self.last_violation_time = Some(now);
            self.total_stops += 1;
            return SentinelAction::Stop;
        }

        if self.config.max_feed_gaps_per_window > 0
            && (self.recent_feed_gaps.len() as u64) > self.config.max_feed_gaps_per_window
        {
            error!(
                gaps_in_window = self.recent_feed_gaps.len(),
                limit = self.config.max_feed_gaps_per_window,
                window_secs = self.config.feed_gap_window_secs,
                "Excessive feed gap burst detected; stopping trading"
            );
            self.last_violation_time = Some(now);
            self.total_stops += 1;
            return SentinelAction::Stop;
        }

        if delta_gaps > 0 {
            warn!(
                delta_gaps,
                active_feed_fault_count = stats.active_feed_fault_count,
                "Transient per-symbol feed gap handled by FeedValidityGate"
            );
            self.total_warnings += 1;
            return SentinelAction::Warn;
        }

        SentinelAction::Continue
    }
    fn check_drawdown(&mut self, stats: &SystemStats) -> SentinelAction {
        let dd = stats.drawdown_pct;

        if dd >= self.config.drawdown_emergency_pct {
            error!(
                "EMERGENCY: Drawdown {:.2}% >= {:.2}% - triggering emergency exit!",
                dd, self.config.drawdown_emergency_pct
            );
            return SentinelAction::EmergencyExit;
        }

        if dd >= self.config.drawdown_stop_pct {
            self.consecutive_drawdown_violations += 1;
            self.last_violation_time = Some(Instant::now());

            if self.consecutive_drawdown_violations >= self.config.consecutive_anomaly_threshold {
                error!(
                    "Drawdown critical: {:.2}% >= {:.2}% - stopping trading",
                    dd, self.config.drawdown_stop_pct
                );
                self.total_stops += 1;
                return SentinelAction::Stop;
            }
        } else if dd >= self.config.drawdown_degrade_pct {
            self.consecutive_drawdown_violations += 1;
            self.last_violation_time = Some(Instant::now());

            if self.consecutive_drawdown_violations >= self.config.consecutive_anomaly_threshold {
                warn!(
                    "Drawdown high: {:.2}% >= {:.2}% - entering degrade mode",
                    dd, self.config.drawdown_degrade_pct
                );
                self.total_degrades += 1;
                return SentinelAction::Degrade;
            }
        } else if dd >= self.config.drawdown_warn_pct {
            warn!(
                "Drawdown warning: {:.2}% >= {:.2}%",
                dd, self.config.drawdown_warn_pct
            );
            self.total_warnings += 1;
            return SentinelAction::Warn;
        } else {
            // 回撤正常，重置計數
            self.consecutive_drawdown_violations = 0;
        }

        SentinelAction::Continue
    }

    /// 更新內部狀態
    fn update_state(&mut self, action: SentinelAction) {
        if self.state == SentinelState::Emergency {
            return;
        }
        self.state = match action {
            // Idle observations cannot clear a stop or bypass the recovery checks.
            SentinelAction::Continue | SentinelAction::Warn => self.state,
            SentinelAction::Degrade if self.state == SentinelState::Stopped => self.state,
            SentinelAction::Degrade => {
                if self.degraded_since.is_none() {
                    self.degraded_since = Some(Instant::now());
                }
                SentinelState::Degraded
            }
            SentinelAction::Stop => SentinelState::Stopped,
            SentinelAction::EmergencyExit => {
                self.emergency_cancel_retries_remaining = self.config.emergency_cancel_retries;
                SentinelState::Emergency
            }
        };
    }

    fn emergency_cancel_retry_action(&mut self) -> SentinelAction {
        if self.emergency_cancel_retries_remaining == 0 {
            return SentinelAction::Continue;
        }
        self.emergency_cancel_retries_remaining -= 1;
        SentinelAction::EmergencyExit
    }

    /// Stop further EmergencyExit cancel retries. Emergency state stays latched.
    pub fn mark_emergency_cancel_complete(&mut self) {
        self.emergency_cancel_retries_remaining = 0;
    }

    /// 檢查是否應該恢復
    fn should_recover(&self, stats: &SystemStats) -> bool {
        // 檢查延遲是否恢復
        if self.market.last_us.max(self.orders.last_us) > self.config.recovery_latency_below_us {
            return false;
        }

        // 檢查回撤是否恢復
        if stats.drawdown_pct > self.config.drawdown_warn_pct {
            return false;
        }

        if stats.active_feed_fault_count > 0
            && self.config.max_unrecovered_feed_gap_us > 0
            && stats.max_feed_fault_duration_us >= self.config.max_unrecovered_feed_gap_us
        {
            return false;
        }

        // 檢查冷卻時間
        if let Some(violation_time) = self.last_violation_time {
            let elapsed = violation_time.elapsed();
            if elapsed < Duration::from_secs(self.config.recovery_cooldown_secs) {
                return false;
            }
        }

        true
    }

    /// 執行恢復
    fn recover(&mut self) {
        if self.state == SentinelState::Emergency {
            warn!("Emergency is sticky; restart is required");
            return;
        }
        info!("Sentinel recovering to normal state");
        self.state = SentinelState::Normal;
        self.degraded_since = None;
        self.market = LatencyHistory::default();
        self.orders = LatencyHistory::default();
        self.consecutive_drawdown_violations = 0;
    }

    /// 強制停止
    pub fn force_stop(&mut self) {
        if self.state == SentinelState::Emergency {
            warn!("Emergency is sticky; restart is required");
            return;
        }
        warn!("Sentinel force stop triggered");
        self.state = SentinelState::Stopped;
        self.total_stops += 1;
    }

    /// 強制恢復（需要人工確認）
    pub fn force_recover(&mut self) {
        if self.state == SentinelState::Emergency {
            warn!("Emergency is sticky; restart is required");
            return;
        }
        info!("Sentinel force recover (manual override)");
        self.recover();
    }

    /// 獲取統計信息
    pub fn stats(&self) -> SentinelStats {
        SentinelStats {
            state: self.state,
            total_checks: self.total_checks,
            total_warnings: self.total_warnings,
            total_degrades: self.total_degrades,
            total_stops: self.total_stops,
            consecutive_latency_violations: self.market.violations.max(self.orders.violations),
            consecutive_drawdown_violations: self.consecutive_drawdown_violations,
            degraded_duration: self.degraded_since.map(|t| t.elapsed()),
        }
    }
}

/// Sentinel 統計
#[derive(Debug, Clone)]
pub struct SentinelStats {
    pub state: SentinelState,
    pub total_checks: u64,
    pub total_warnings: u64,
    pub total_degrades: u64,
    pub total_stops: u64,
    pub consecutive_latency_violations: u32,
    pub consecutive_drawdown_violations: u32,
    pub degraded_duration: Option<Duration>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_streaks_require_fresh_samples_from_the_same_cohort() {
        let mut sentinel = Sentinel::with_defaults();
        let mut poll = |market_us, orders_us| {
            sentinel.check_with_latency(
                &SystemStats::default(),
                LatencyObservations {
                    market_us,
                    orders_us,
                },
            )
        };
        for _ in 0..2 {
            assert_eq!(poll(Some(100_000), None), SentinelAction::Continue);
            assert_eq!(poll(None, Some(100_000)), SentinelAction::Continue);
        }
        assert_eq!(poll(Some(10), None), SentinelAction::Continue);
        assert_eq!(poll(Some(100_000), None), SentinelAction::Continue);
        assert_eq!(poll(None, Some(100_000)), SentinelAction::Stop);
    }

    #[test]
    fn idle_and_fast_market_polls_cannot_recover_a_slow_order_cohort() {
        let mut sentinel = Sentinel::new(SentinelConfig {
            recovery_cooldown_secs: 0,
            consecutive_anomaly_threshold: 1,
            ..Default::default()
        });
        let stats = SystemStats::default();
        let observed = |market_us, orders_us| LatencyObservations {
            market_us,
            orders_us,
        };
        assert_eq!(
            sentinel.check_with_latency(&stats, observed(None, Some(30_000))),
            SentinelAction::Degrade
        );
        for poll in [observed(None, None), observed(Some(10), None)] {
            sentinel.check_with_latency(&stats, poll);
            assert_eq!(sentinel.state(), SentinelState::Degraded);
        }
        sentinel.check_with_latency(&stats, observed(None, Some(10)));
        assert_eq!(sentinel.state(), SentinelState::Normal);
    }

    #[test]
    fn test_sentinel_normal() {
        let mut sentinel = Sentinel::with_defaults();
        let stats = SystemStats {
            latency_p99_us: 5_000,
            drawdown_pct: 1.0,
            ..Default::default()
        };

        let action = sentinel.check(&stats);
        assert_eq!(action, SentinelAction::Continue);
        assert_eq!(sentinel.state(), SentinelState::Normal);
    }

    #[test]
    fn test_sentinel_latency_warning() {
        let mut sentinel = Sentinel::with_defaults();
        let stats = SystemStats {
            latency_p99_us: 20_000, // > 15ms warn threshold
            drawdown_pct: 0.5,
            ..Default::default()
        };

        let action = sentinel.check(&stats);
        assert_eq!(action, SentinelAction::Warn);
    }

    #[test]
    fn test_sentinel_drawdown_stop() {
        let config = SentinelConfig {
            consecutive_anomaly_threshold: 1, // 立即觸發
            ..Default::default()
        };
        let mut sentinel = Sentinel::new(config);

        let stats = SystemStats {
            latency_p99_us: 5_000,
            drawdown_pct: 6.0, // > 5% stop threshold
            ..Default::default()
        };

        let action = sentinel.check(&stats);
        assert_eq!(action, SentinelAction::Stop);
        assert_eq!(sentinel.state(), SentinelState::Stopped);
    }

    #[test]
    fn test_sentinel_emergency() {
        let mut sentinel = Sentinel::with_defaults();
        let stats = SystemStats {
            latency_p99_us: 5_000,
            drawdown_pct: 8.0, // > 7% emergency threshold
            ..Default::default()
        };

        let action = sentinel.check(&stats);
        assert_eq!(action, SentinelAction::EmergencyExit);
        assert_eq!(sentinel.state(), SentinelState::Emergency);
    }

    #[test]
    fn emergency_state_cannot_be_downgraded_to_degraded() {
        let config = SentinelConfig {
            consecutive_anomaly_threshold: 1,
            recovery_cooldown_secs: 0,
            emergency_cancel_retries: 1,
            ..Default::default()
        };
        let mut sentinel = Sentinel::new(config);
        assert_eq!(
            sentinel.check(&SystemStats {
                latency_p99_us: 5_000,
                drawdown_pct: 8.0,
                ..Default::default()
            }),
            SentinelAction::EmergencyExit
        );
        assert_eq!(sentinel.state(), SentinelState::Emergency);

        let retry = sentinel.check(&SystemStats {
            latency_p99_us: 5_000,
            drawdown_pct: 3.5,
            ..Default::default()
        });
        assert_eq!(retry, SentinelAction::EmergencyExit);
        assert_eq!(sentinel.state(), SentinelState::Emergency);

        sentinel.force_recover();
        sentinel.force_stop();
        assert_eq!(sentinel.state(), SentinelState::Emergency);
        assert_eq!(
            sentinel.check(&SystemStats {
                latency_p99_us: 1_000,
                drawdown_pct: 0.1,
                ..Default::default()
            }),
            SentinelAction::Continue
        );
        assert_eq!(sentinel.state(), SentinelState::Emergency);
    }

    #[test]
    fn emergency_keeps_bounded_cancel_retries_without_degrading() {
        let config = SentinelConfig {
            emergency_cancel_retries: 2,
            ..Default::default()
        };
        let mut sentinel = Sentinel::new(config);
        assert_eq!(
            sentinel.check(&SystemStats {
                drawdown_pct: 8.0,
                ..Default::default()
            }),
            SentinelAction::EmergencyExit
        );

        let degrade_band = SystemStats {
            latency_p99_us: 5_000,
            drawdown_pct: 3.5,
            ..Default::default()
        };
        assert_eq!(sentinel.check(&degrade_band), SentinelAction::EmergencyExit);
        assert_eq!(sentinel.check(&degrade_band), SentinelAction::EmergencyExit);
        assert_eq!(sentinel.check(&degrade_band), SentinelAction::Continue);
        assert_eq!(sentinel.check(&degrade_band), SentinelAction::Continue);
        assert_eq!(sentinel.state(), SentinelState::Emergency);
    }

    #[test]
    fn complete_emergency_cancel_stops_further_retries() {
        let mut sentinel = Sentinel::new(SentinelConfig {
            emergency_cancel_retries: 5,
            ..Default::default()
        });
        assert_eq!(
            sentinel.check(&SystemStats {
                drawdown_pct: 8.0,
                ..Default::default()
            }),
            SentinelAction::EmergencyExit
        );
        sentinel.mark_emergency_cancel_complete();
        assert_eq!(
            sentinel.check(&SystemStats {
                drawdown_pct: 3.5,
                ..Default::default()
            }),
            SentinelAction::Continue
        );
        assert_eq!(sentinel.state(), SentinelState::Emergency);
    }

    #[test]
    fn test_sentinel_stops_on_new_data_gap() {
        let mut sentinel = Sentinel::with_defaults();
        let action = sentinel.check(&SystemStats {
            data_gap_count: 1,
            ..Default::default()
        });

        assert_eq!(action, SentinelAction::Stop);
        assert_eq!(sentinel.state(), SentinelState::Stopped);
    }

    #[test]
    fn transient_feed_gap_does_not_latch_stopped_while_prolonged_and_storm_do() {
        let mut sentinel = Sentinel::new(SentinelConfig {
            max_unrecovered_feed_gap_us: 30_000_000,
            max_feed_gaps_per_window: 3,
            feed_gap_window_secs: 60,
            ..Default::default()
        });

        let blip = sentinel.check(&SystemStats {
            active_feed_fault_count: 1,
            max_feed_fault_duration_us: 2_000_000,
            feed_gap_transitions: 1,
            ..Default::default()
        });
        assert_eq!(blip, SentinelAction::Warn);
        assert_eq!(sentinel.state(), SentinelState::Normal);

        let recovered = sentinel.check(&SystemStats {
            active_feed_fault_count: 0,
            max_feed_fault_duration_us: 0,
            feed_gap_transitions: 1,
            ..Default::default()
        });
        assert_eq!(recovered, SentinelAction::Continue);
        assert_eq!(sentinel.state(), SentinelState::Normal);

        let prolonged = sentinel.check(&SystemStats {
            active_feed_fault_count: 1,
            max_feed_fault_duration_us: 30_000_000,
            feed_gap_transitions: 1,
            ..Default::default()
        });
        assert_eq!(prolonged, SentinelAction::Stop);
        assert_eq!(sentinel.state(), SentinelState::Stopped);

        let mut burst_sentinel = Sentinel::new(SentinelConfig {
            max_unrecovered_feed_gap_us: 60_000_000,
            max_feed_gaps_per_window: 3,
            feed_gap_window_secs: 60,
            ..Default::default()
        });
        assert_eq!(
            burst_sentinel.check(&SystemStats {
                feed_gap_transitions: 1,
                ..Default::default()
            }),
            SentinelAction::Warn
        );
        assert_eq!(
            burst_sentinel.check(&SystemStats {
                feed_gap_transitions: 2,
                ..Default::default()
            }),
            SentinelAction::Warn
        );
        assert_eq!(
            burst_sentinel.check(&SystemStats {
                feed_gap_transitions: 3,
                ..Default::default()
            }),
            SentinelAction::Warn
        );
        assert_eq!(burst_sentinel.state(), SentinelState::Normal);
        assert_eq!(
            burst_sentinel.check(&SystemStats {
                feed_gap_transitions: 4,
                ..Default::default()
            }),
            SentinelAction::Stop
        );
        assert_eq!(burst_sentinel.state(), SentinelState::Stopped);
    }

    #[test]
    fn test_action_merge() {
        assert_eq!(
            SentinelAction::Warn.merge(SentinelAction::Continue),
            SentinelAction::Warn
        );
        assert_eq!(
            SentinelAction::Continue.merge(SentinelAction::Stop),
            SentinelAction::Stop
        );
        assert_eq!(
            SentinelAction::Degrade.merge(SentinelAction::EmergencyExit),
            SentinelAction::EmergencyExit
        );
    }
}
