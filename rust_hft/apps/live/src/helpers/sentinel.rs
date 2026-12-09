//! Sentinel Worker - 自動化風控監控
//!
//! 定期檢查系統狀態，根據延遲和回撤自動調整交易行為

use std::time::Duration;

use engine::ExecutionControlHandle;
use risk::{Sentinel, SentinelAction, SentinelConfig, SentinelState, SystemStats};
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

/// 啟動 Sentinel 監控 Worker
pub fn spawn_sentinel_worker(
    control: ExecutionControlHandle,
    config: SentinelWorkerConfig,
) -> JoinHandle<()> {
    info!(
        "啟動 Sentinel 監控: check_interval={}ms, latency_warn={}us, drawdown_stop={}%, drawdown_emergency={}%",
        config.check_interval_ms,
        config.latency_warn_us,
        config.drawdown_stop_pct,
        config.drawdown_emergency_pct
    );

    let check_interval = config.check_interval_ms;
    let sentinel_config: SentinelConfig = config.into();

    tokio::spawn(async move {
        run_sentinel_loop(control, sentinel_config, check_interval).await;
    })
}

/// Sentinel 主循環
async fn run_sentinel_loop(
    control: ExecutionControlHandle,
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

        // 獲取引擎統計
        let (stats, is_running) = {
            let engine = engine_arc.lock().await;
            let engine_stats = engine.get_statistics();

            // 從引擎獲取真實 PnL、延遲和回撤統計 (drawdown 現在由 Portfolio 計算)
            let sentinel_stats = engine.get_sentinel_stats();

            let stats = SystemStats {
                latency_p99_us: sentinel_stats.latency_p99_us,
                latency_p50_us: sentinel_stats.latency_p50_us,
                drawdown_pct: sentinel_stats.drawdown_pct,
                pnl: sentinel_stats.pnl,
                high_water_mark: sentinel_stats.high_water_mark,
                position_count: sentinel_stats.position_count,
                notional_value: sentinel_stats.notional_value,
                order_rate: engine_stats
                    .orders_submitted
                    .saturating_sub(last_orders_submitted) as f64
                    / (check_interval_ms.max(1) as f64 / 1_000.0),
                data_gap_count: engine_stats
                    .market_events_dropped
                    .saturating_add(engine_stats.snapshot_publish_failed)
                    .saturating_add(engine_stats.data_integrity_gaps),
                active_feed_fault_count: sentinel_stats.active_feed_fault_count,
                max_feed_fault_duration_us: sentinel_stats.max_feed_fault_duration_us,
                feed_gap_transitions: sentinel_stats.feed_gap_transitions,
            };
            last_orders_submitted = engine_stats.orders_submitted;

            (stats, engine_stats.is_running)
        };

        if !is_running {
            info!("引擎已停止，Sentinel 退出");
            break;
        }

        // 檢查並獲取動作
        let action = sentinel.check(&stats);

        // 狀態變化時記錄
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

        // 根據動作執行操作
        match action {
            SentinelAction::Continue => {}
            SentinelAction::Warn => {
                // 警告已在 Sentinel 內部記錄
            }
            SentinelAction::Degrade => {
                // 降頻模式 - 減少交易頻率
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
    use super::{apply_degrade_mode, apply_stop_action};
    use engine::execution_worker::{CancelDispatchReport, CancelScope, ControlCommand};
    use engine::{
        create_execution_queues, Engine, EngineConfig, ExecutionControlHandle,
        ExecutionQueueConfig, TradingMode,
    };
    use hft_core::{AccountId, OrderId, Price, Quantity, Side, Symbol, VenueId};
    use ports::ExecutionEvent;
    use risk::SystemStats;
    use rust_decimal::Decimal;
    use std::sync::Arc;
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
