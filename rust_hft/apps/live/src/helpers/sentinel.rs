//! Sentinel Worker - Lock-Free 自動化風控監控
//!
//! 定期從無鎖 `EngineTelemetry`、`LatencyMonitor` 與 `SnapshotReader<AccountView>` 讀取
//! 系統延遲、回撤與行情健康狀態（零 `Mutex<Engine>` 穩態鎖定），僅於觸發
//! `Degrade` / `Stop` / `EmergencyExit` 時才透過控制面執行處置動作。

use std::sync::Arc;
use std::time::Duration;

use engine::latency_monitor::LatencyMonitor;
use engine::telemetry::EngineTelemetry;
use engine::ExecutionControlHandle;
use hft_core::now_micros;
use ports::AccountView;
use risk::sentinel::LatencyObservations;
use risk::{Sentinel, SentinelAction, SentinelConfig, SentinelState, SystemStats};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use snapshot::SnapshotReader;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

/// Sentinel 配置參數
pub struct SentinelWorkerConfig {
    /// 檢查間隔（毫秒）
    pub check_interval_ms: u64,
    /// 延遲警告閾值（微秒）
    pub latency_warn_us: u64,
    /// 延遲降頻閾值（微秒）
    pub latency_degrade_us: u64,
    /// 回撤警告閾值（百分比）
    pub drawdown_warn_pct: f64,
    /// 回撤降頻閾值（百分比）
    pub drawdown_degrade_pct: f64,
    /// 回撤停止閾值（百分比）
    pub drawdown_stop_pct: f64,
    /// 回撤緊急停止閾值（百分比）
    pub drawdown_emergency_pct: f64,
}

impl Default for SentinelWorkerConfig {
    fn default() -> Self {
        Self {
            check_interval_ms: 100, // 每 100ms 檢查一次
            latency_warn_us: 15_000,
            latency_degrade_us: 25_000,
            drawdown_warn_pct: 2.0,
            drawdown_degrade_pct: 3.0,
            drawdown_stop_pct: 5.0,
            drawdown_emergency_pct: 7.0,
        }
    }
}

impl From<SentinelWorkerConfig> for SentinelConfig {
    fn from(config: SentinelWorkerConfig) -> Self {
        SentinelConfig {
            latency_warn_us: config.latency_warn_us,
            latency_degrade_us: config.latency_degrade_us,
            drawdown_warn_pct: config.drawdown_warn_pct,
            drawdown_degrade_pct: config.drawdown_degrade_pct,
            drawdown_stop_pct: config.drawdown_stop_pct,
            drawdown_emergency_pct: config.drawdown_emergency_pct,
            ..Default::default()
        }
    }
}

/// Lock-free telemetry handles sampled by Sentinel on every 100ms cycle without acquiring
/// `Mutex<Engine>`.
#[derive(Clone)]
pub struct SentinelTelemetrySources {
    pub telemetry: Arc<EngineTelemetry>,
    pub latency_monitor: Arc<LatencyMonitor>,
    pub account_reader: Arc<dyn SnapshotReader<AccountView>>,
}

/// Samples a complete [`SystemStats`] snapshot and engine running bit without acquiring any
/// `Engine` mutex.
pub fn sample_sentinel_system_stats(
    sources: &SentinelTelemetrySources,
    last_orders_submitted: &mut u64,
    check_interval_ms: u64,
) -> (SystemStats, bool, LatencyObservations) {
    let now_us = now_micros();
    let snap = sources.telemetry.snapshot_at(now_us);
    let [market, orders] = sources.latency_monitor.take_sentinel_latency();
    let observations = LatencyObservations {
        market_us: market.as_ref().map(|s| s.p99_micros),
        orders_us: orders.as_ref().map(|s| s.p99_micros),
    };
    let (latency_p99_us, latency_p50_us) = market
        .into_iter()
        .chain(orders)
        .max_by_key(|s| s.p99_micros)
        .map(|s| (s.p99_micros, s.p50_micros))
        .unwrap_or((0, 0));

    let account = sources.account_reader.load();
    let total_pnl = account.realized_pnl + account.unrealized_pnl;
    let notional: Decimal = account
        .positions
        .values()
        .map(|pos| (pos.avg_price.0 * pos.quantity.0 + pos.unrealized_pnl).abs())
        .sum();
    let pnl = total_pnl.to_f64().unwrap_or(0.0);
    let high_water_mark = account.high_water_mark.to_f64().unwrap_or(0.0);
    let position_count = account.positions.len() as i64;
    let notional_value = notional.to_f64().unwrap_or(0.0);

    let orders_submitted = snap.counters.orders_submitted;
    let order_rate = orders_submitted.saturating_sub(*last_orders_submitted) as f64
        / (check_interval_ms.max(1) as f64 / 1_000.0);
    *last_orders_submitted = orders_submitted;

    let data_gap_count = snap
        .counters
        .events_dropped
        .saturating_add(snap.counters.snapshot_publish_failed)
        .saturating_add(snap.counters.data_integrity_gaps);
    let (active_feed_fault_count, max_feed_fault_duration_us) =
        sources.telemetry.feed_fault_snapshot(now_us);
    let feed_gap_transitions = snap.counters.feed_gapped_transitions;

    let stats = SystemStats {
        latency_p99_us,
        latency_p50_us,
        drawdown_pct: account.drawdown_pct,
        pnl,
        high_water_mark,
        position_count,
        notional_value,
        order_rate,
        data_gap_count,
        active_feed_fault_count,
        max_feed_fault_duration_us,
        feed_gap_transitions,
    };

    (stats, snap.is_running, observations)
}

/// 啟動 Sentinel 監控 Worker
pub fn spawn_sentinel_worker(
    control: ExecutionControlHandle,
    sources: SentinelTelemetrySources,
    config: SentinelWorkerConfig,
) -> JoinHandle<()> {
    info!(
        "啟動無鎖 Sentinel 監控: check_interval={}ms, latency_warn={}us, drawdown_stop={}%, drawdown_emergency={}%",
        config.check_interval_ms,
        config.latency_warn_us,
        config.drawdown_stop_pct,
        config.drawdown_emergency_pct
    );

    let check_interval = config.check_interval_ms;
    let sentinel_config: SentinelConfig = config.into();

    tokio::spawn(async move {
        run_sentinel_loop(control, sources, sentinel_config, check_interval).await;
    })
}

/// Sentinel 主循環（穩態監控全程零 Engine 鎖定）
async fn run_sentinel_loop(
    control: ExecutionControlHandle,
    sources: SentinelTelemetrySources,
    config: SentinelConfig,
    check_interval_ms: u64,
) {
    let engine_arc = control.engine();
    let mut sentinel = Sentinel::new(config);
    let mut interval = tokio::time::interval(Duration::from_millis(check_interval_ms));

    let mut last_state = SentinelState::Normal;
    let mut last_orders_submitted = 0_u64;

    loop {
        interval.tick().await;

        let (stats, is_running, observations) =
            sample_sentinel_system_stats(&sources, &mut last_orders_submitted, check_interval_ms);

        if !is_running {
            info!("引擎已停止，Sentinel 退出");
            break;
        }

        let action = sentinel.check_with_latency(&stats, observations);

        let current_state = sentinel.state();
        if current_state != last_state {
            match current_state {
                SentinelState::Normal => info!("Sentinel 狀態: 正常"),
                SentinelState::Degraded => warn!("Sentinel 狀態: 降頻模式"),
                SentinelState::Stopped => error!("Sentinel 狀態: 已停止"),
                SentinelState::Emergency => error!("Sentinel 狀態: 緊急狀態"),
                SentinelState::Recovering => info!("Sentinel 狀態: 恢復中"),
            }
            last_state = current_state;
        }

        match action {
            SentinelAction::Continue | SentinelAction::Warn => {}
            SentinelAction::Degrade => {
                warn!(
                    "進入降頻模式: latency_p99={}us, drawdown={:.2}%",
                    stats.latency_p99_us, stats.drawdown_pct
                );
                let mut engine = engine_arc.lock().await;
                apply_degrade_mode(&mut engine);
            }
            SentinelAction::Stop => {
                apply_stop_action(&control, &stats).await;
            }
            SentinelAction::EmergencyExit => {
                error!("緊急平倉觸發: drawdown={:.2}%", stats.drawdown_pct);
                match control.emergency_stop(true).await {
                    Ok(report) if report.is_complete() => {
                        error!(submitted = report.submitted.len(), "緊急撤單已提交");
                        sentinel.mark_emergency_cancel_complete();
                    }
                    Ok(report) => {
                        error!(
                            requested = report.requested,
                            submitted = report.submitted.len(),
                            failures = report.failures.len(),
                            "緊急撤單未完整提交"
                        )
                    }
                    Err(error) => {
                        error!(%error, "緊急控制失敗；系統保持 Emergency 模式")
                    }
                }
            }
        }
    }
}

async fn apply_stop_action(control: &ExecutionControlHandle, stats: &SystemStats) {
    error!(
        latency_p99_us = stats.latency_p99_us,
        drawdown_pct = stats.drawdown_pct,
        active_feed_fault_count = stats.active_feed_fault_count,
        max_feed_fault_duration_us = stats.max_feed_fault_duration_us,
        "Sentinel Stop triggered: pausing trading and canceling all open orders"
    );
    if let Err(error) = control.pause_trading().await {
        error!(%error, "Sentinel failed to disable execution intake");
    }
    match control.cancel_all_orders().await {
        Ok(report) if report.is_complete() => {
            if report.requested > 0 || !report.submitted.is_empty() {
                warn!(
                    requested = report.requested,
                    submitted = report.submitted.len(),
                    "Sentinel Stop submitted cancel-all for resting orders"
                );
            }
        }
        Ok(report) => {
            error!(
                requested = report.requested,
                submitted = report.submitted.len(),
                failures = report.failures.len(),
                "Sentinel Stop cancel-all completed with failures"
            );
        }
        Err(error) => {
            error!(%error, "Sentinel Stop failed to dispatch cancel-all");
        }
    }
}

fn apply_degrade_mode(engine: &mut engine::Engine) {
    if engine.trading_mode() == engine::TradingMode::Emergency {
        warn!("緊急模式已鎖定，忽略降頻請求");
        return;
    }
    engine.enter_degrade_mode();
}

#[cfg(test)]
mod tests {
    use super::{
        apply_degrade_mode, apply_stop_action, run_sentinel_loop, sample_sentinel_system_stats,
        SentinelTelemetrySources,
    };
    use engine::execution_worker::{CancelDispatchReport, CancelScope, ControlCommand};
    use engine::{
        create_execution_queues, Engine, EngineConfig, ExecutionControlHandle,
        ExecutionQueueConfig, TradingMode,
    };
    use hft_core::{
        now_micros, AccountId, LatencyStage, OrderId, Price, Quantity, Side, Symbol, VenueId,
    };
    use ports::ExecutionEvent;
    use risk::{SentinelConfig, SystemStats};
    use rust_decimal::Decimal;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{mpsc, Mutex};

    #[test]
    fn sentinel_degrade_cannot_leave_emergency() {
        let mut engine = Engine::new(EngineConfig::default());
        engine.emergency_exit();

        apply_degrade_mode(&mut engine);

        assert_eq!(engine.trading_mode(), TradingMode::Emergency);
    }

    #[test]
    fn sentinel_degrade_still_enters_degraded_from_normal() {
        let mut engine = Engine::new(EngineConfig::default());

        apply_degrade_mode(&mut engine);

        assert_eq!(engine.trading_mode(), TradingMode::Degraded);
    }

    #[test]
    fn sparse_slow_orders_survive_market_only_and_idle_polls() {
        let engine = Engine::new(EngineConfig::default());
        let sources = SentinelTelemetrySources {
            telemetry: engine.telemetry(),
            latency_monitor: engine.latency_monitor_arc(),
            account_reader: engine.account_reader(),
        };
        let mut sentinel = risk::Sentinel::with_defaults();
        let mut last_orders = 0;
        let mut poll = || {
            let (stats, _, observations) =
                sample_sentinel_system_stats(&sources, &mut last_orders, 100);
            sentinel.check_with_latency(&stats, observations)
        };
        for i in 1..=3 {
            for _ in 0..199 {
                sources
                    .latency_monitor
                    .record_latency(LatencyStage::EndToEnd, 10);
            }
            sources
                .latency_monitor
                .record_latency(LatencyStage::IntentToResponse, 100_000);
            // A gRPC status read must not consume the order sample.
            assert_eq!(engine.get_sentinel_stats().latency_p99_us, 100_000);
            if i == 3 {
                assert_eq!(poll(), risk::SentinelAction::Stop);
                break;
            }
            assert_eq!(poll(), risk::SentinelAction::Continue);
            for _ in 0..200 {
                sources
                    .latency_monitor
                    .record_latency(LatencyStage::EndToEnd, 10);
            }
            assert_eq!(poll(), risk::SentinelAction::Continue);
            assert_eq!(poll(), risk::SentinelAction::Continue);
        }
    }

    #[tokio::test]
    async fn sentinel_loop_polls_and_exits_lock_free_while_engine_mutex_is_held() {
        let engine = Engine::new(EngineConfig::default());
        let sources = SentinelTelemetrySources {
            telemetry: engine.telemetry(),
            latency_monitor: engine.latency_monitor_arc(),
            account_reader: engine.account_reader(),
        };
        let now_us = now_micros();
        sources
            .latency_monitor
            .record_latency(LatencyStage::EndToEnd, 420);
        sources
            .telemetry
            .counters
            .orders_submitted
            .fetch_add(10, Ordering::Relaxed);
        sources
            .telemetry
            .counters
            .data_integrity_gaps
            .fetch_add(2, Ordering::Relaxed);
        sources
            .telemetry
            .set_feed_fault_summary(3, Some(now_us.saturating_sub(500_000)));

        let engine_arc = Arc::new(Mutex::new(engine));
        let control = ExecutionControlHandle::new(Arc::clone(&engine_arc), None, true);

        // Hold Mutex<Engine> across both sampling and multiple Sentinel loop cycles!
        let _guard = engine_arc.lock().await;
        let mut last_orders = 0_u64;
        let (stats, running, _) = sample_sentinel_system_stats(&sources, &mut last_orders, 100);
        assert!(running);
        assert_eq!(stats.latency_p99_us, 420);
        assert_eq!(stats.data_gap_count, 2);
        assert_eq!(stats.active_feed_fault_count, 3);
        assert!(stats.max_feed_fault_duration_us >= 500_000);
        assert_eq!(last_orders, 10);

        // Reset gap/fault so the loop stays in Normal and terminates solely via lock-free is_running=false.
        sources
            .telemetry
            .counters
            .data_integrity_gaps
            .store(0, Ordering::Relaxed);
        sources.telemetry.set_feed_fault_summary(0, None);
        let telemetry_for_stop = Arc::clone(&sources.telemetry);
        let loop_handle = tokio::spawn(run_sentinel_loop(
            control,
            sources,
            SentinelConfig::default(),
            5,
        ));
        tokio::time::sleep(Duration::from_millis(25)).await;
        telemetry_for_stop.set_running(false);

        tokio::time::timeout(Duration::from_millis(200), loop_handle)
            .await
            .expect("lock-free Sentinel must not deadlock on held Engine mutex")
            .expect("sentinel task panicked");
        drop(_guard);
    }

    #[tokio::test]
    async fn sentinel_stop_pauses_trading_and_cancels_all_open_orders() {
        let mut engine = Engine::new(EngineConfig::default());
        let (engine_queues, mut worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(engine_queues);
        worker_queues
            .send_event(ExecutionEvent::OrderNew {
                order_id: OrderId("ord-stop-1".to_string()),
                client_order_id: Some("cid-stop-1".to_string()),
                account_id: Some(AccountId("acct-stop".to_string())),
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(Decimal::ONE),
                requested_price: Some(Price(Decimal::from(50_000))),
                arrival_price: Some(Price(Decimal::from(50_000))),
                timestamp: 1_000_000,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "strat-stop".to_string(),
            })
            .expect("push OrderNew");
        engine.tick().expect("ingest OrderNew");
        assert_eq!(engine.account_ledger().open_bound_orders().len(), 1);

        let engine_arc = Arc::new(Mutex::new(engine));
        let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
        let control = ExecutionControlHandle::new(Arc::clone(&engine_arc), Some(ctrl_tx), true);

        let worker_task = tokio::spawn(async move {
            let mut saw_intake_disabled = false;
            let mut canceled_ids = Vec::new();
            let mut saw_cancel_all_scope = false;
            while let Some(cmd) = ctrl_rx.recv().await {
                match cmd {
                    ControlCommand::SetIntake { enabled, reply } => {
                        if !enabled {
                            saw_intake_disabled = true;
                        }
                        let _ = reply.send(Ok(()));
                    }
                    ControlCommand::CancelOrders {
                        targets,
                        scope,
                        reply,
                    } => {
                        saw_cancel_all_scope = matches!(scope, CancelScope::All);
                        let submitted: Vec<OrderId> =
                            targets.iter().map(|t| t.order_id.clone()).collect();
                        canceled_ids.extend(submitted.clone());
                        let _ = reply.send(CancelDispatchReport {
                            requested: targets.len(),
                            submitted,
                            failures: Vec::new(),
                        });
                        break;
                    }
                    _ => {}
                }
            }
            (saw_intake_disabled, saw_cancel_all_scope, canceled_ids)
        });

        apply_stop_action(&control, &SystemStats::default()).await;

        let (saw_intake_disabled, saw_cancel_all_scope, canceled_ids) =
            worker_task.await.expect("worker task");
        assert_eq!(engine_arc.lock().await.trading_mode(), TradingMode::Paused);
        assert!(saw_intake_disabled, "Stop must disable worker intake");
        assert!(saw_cancel_all_scope, "Stop must dispatch CancelScope::All");
        assert_eq!(canceled_ids, vec![OrderId("ord-stop-1".to_string())]);
    }
}
