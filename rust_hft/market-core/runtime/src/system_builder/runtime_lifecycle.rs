use super::simulated_execution::SimulatedExecutionTelemetry;
use super::venue_validation::{
    requires_authoritative_balance_reconciliation, validate_market_data_plans,
    validate_shared_portfolio_market_scope,
};
use super::{
    BundlePrecisionExpectation, InitialTradingMode, StartupMetadataGateReport,
    StartupPrecisionProvider, StrategyExecutionRequirements, SystemConfig, VenueType,
};
use crate::portfolio_manager::PortfolioManager;
use engine::Engine;
use hft_core::{HftError, InstrumentSpec, VenueId};
use ports::{AccountExecutionAdmission, AccountView};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{Mutex, Notify};
use tracing::{error, info, warn};

/// 系統運行時
pub struct SystemRuntime {
    pub engine: Arc<Mutex<Engine>>,
    pub(super) telemetry: Arc<engine::EngineTelemetry>,
    pub(super) latency_monitor: Arc<engine::latency_monitor::LatencyMonitor>,
    pub(super) account_reader: Arc<dyn snapshot::SnapshotReader<AccountView>>,
    pub(super) runtime_truth_reader: Arc<dyn snapshot::SnapshotReader<engine::RuntimeTruthStatus>>,
    pub(super) simulated_execution_telemetries: Vec<Arc<SimulatedExecutionTelemetry>>,
    pub(super) execution_control_gate: Arc<Mutex<()>>,
    pub config: SystemConfig,
    pub(super) initial_trading_mode: InitialTradingMode,
    // 後台任務控制
    pub(super) tasks: Vec<tokio::task::JoinHandle<()>>,
    // 执行 worker 任务
    pub(super) execution_worker_tasks: Vec<tokio::task::JoinHandle<Result<(), HftError>>>,
    // 執行控制通道（撤單等）
    pub(super) exec_control_tx:
        Option<tokio::sync::mpsc::UnboundedSender<engine::execution_worker::ControlCommand>>,
    // 登記的市場流規劃
    pub(super) market_plans: Vec<(VenueType, String, Vec<InstrumentSpec>)>,
    pub(super) market_data_planning_error: Option<String>,
    // 🔥 Phase 1: 執行客戶端到交易所的映射
    pub(super) execution_client_venues: Vec<VenueId>,
    // 🔥 Phase 1.x: 執行客戶端到帳戶的映射（可選）
    pub(super) execution_client_accounts: Vec<Option<hft_core::AccountId>>,
    // Registration-time proof for the dedicated Binance USD-M execution adapter.
    pub(super) execution_client_is_binance_usdm: Vec<bool>,
    // Runtime-owned external account proofs; only this map reaches the worker admission gate.
    pub(super) execution_account_admissions:
        HashMap<hft_core::AccountId, AccountExecutionAdmission>,
    pub(super) instrument_catalog: Option<shared_instrument::InstrumentCatalog>,
    pub(super) startup_precision_provider: Option<Arc<dyn StartupPrecisionProvider>>,
    pub(super) bundle_precision_expectations: Vec<BundlePrecisionExpectation>,
    pub(super) strategy_execution_requirements: Vec<StrategyExecutionRequirements>,
    pub(super) startup_metadata_report: Option<StartupMetadataGateReport>,
    pub(super) portfolio_manager: Option<PortfolioManager>,
    // 🔥 修復資源洩漏：保存 AdapterBridge 以便優雅關閉
    pub(super) adapter_bridge: Option<engine::AdapterBridge>,
}

impl SystemRuntime {
    /// Lock-free engine telemetry counters and readiness surface.
    pub fn telemetry(&self) -> Arc<engine::EngineTelemetry> {
        Arc::clone(&self.telemetry)
    }

    /// Lock-free latency monitor for cold quantile reads.
    pub fn latency_monitor(&self) -> Arc<engine::latency_monitor::LatencyMonitor> {
        Arc::clone(&self.latency_monitor)
    }

    /// Lock-free authoritative account snapshot reader for Sentinel and telemetry observers.
    pub fn account_reader(&self) -> Arc<dyn snapshot::SnapshotReader<AccountView>> {
        Arc::clone(&self.account_reader)
    }

    /// Configured initial trading mode applied post-reconciliation.
    pub const fn initial_trading_mode(&self) -> InitialTradingMode {
        self.initial_trading_mode
    }

    /// Lock-free runtime reconciliation truth reader.
    pub fn runtime_truth_reader(
        &self,
    ) -> Arc<dyn snapshot::SnapshotReader<engine::RuntimeTruthStatus>> {
        Arc::clone(&self.runtime_truth_reader)
    }

    /// Lock-free canonical ledger snapshot reader backed by the engine's `AccountLedger`.
    pub async fn ledger_reader(&self) -> Arc<dyn snapshot::SnapshotReader<engine::LedgerView>> {
        self.engine.lock().await.ledger_reader()
    }

    /// Attached simulated execution selectivity telemetry handles.
    pub fn selectivity_telemetry(&self) -> &[Arc<SimulatedExecutionTelemetry>] {
        &self.simulated_execution_telemetries
    }

    /// Startup metadata/precision/capabilities report captured before feeds opened.
    pub fn startup_metadata_report(&self) -> Option<&StartupMetadataGateReport> {
        self.startup_metadata_report.as_ref()
    }

    /// 啟動系統
    pub async fn start(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        info!("啟動系統運行時...");
        validate_shared_portfolio_market_scope(&self.config)
            .map_err(|error| -> Box<dyn std::error::Error> { Box::new(error) })?;
        if let Some(error) = &self.market_data_planning_error {
            return Err(HftError::Config(error.clone()).into());
        }
        validate_market_data_plans(&self.market_plans)?;
        self.run_startup_metadata_gate()
            .await
            .map_err(|error| -> Box<dyn std::error::Error> { Box::new(error) })?;
        let require_authoritative_balances =
            requires_authoritative_balance_reconciliation(&self.config);
        let operator_control_only = self.config.strategies.is_empty();

        self.start_market_streams().await?;
        self.start_execution_worker().await?;
        if require_authoritative_balances {
            self.run_initial_live_reconciliation(operator_control_only)
                .await?;
        } else if self.initial_trading_mode == InitialTradingMode::Paused {
            self.execution_control_handle().pause_trading().await?;
            info!(
                "initial trading mode is paused; feeds connected and awaiting explicit ResumeTrading"
            );
        }
        self.start_engine_loop(require_authoritative_balances).await;
        self.start_infra_exporters().await?;

        info!("系統運行時已啟動（引擎背景運行）");
        Ok(())
    }

    async fn run_initial_live_reconciliation(
        &mut self,
        operator_control_only: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let control = self
            .execution_control_handle()
            .with_response_timeout(std::time::Duration::from_secs(120));
        let startup_reconciliation = async {
                control.pause_trading().await?;
                let mut report = control.reconcile(true).await?;
                // A no-strategy live runtime is an operator recovery surface, not an authority to
                // adopt venue state into Monday's in-memory portfolio. In particular, an account
                // with exchange-only orders must still reach IPC inspection/cancellation while
                // remaining paused; bootstrap intentionally rejects such orders.
                if !operator_control_only
                    && !report.healthy
                    && control
                        .bootstrap_pristine_account(&report.worker_snapshot)
                        .await?
                {
                    info!("bootstrapped pristine portfolio from authoritative venue account");
                    report = control.reconcile(true).await?;
                }
                if !report.healthy {
                    if operator_control_only {
                        warn!(
                            complete = report.complete,
                            exchange_only = report.order_report.exchange_only.len(),
                            local_only = report.order_report.local_only.len(),
                            quantity_mismatch = report.order_report.qty_mismatch.len(),
                            balance_errors = ?report
                                .balance_report
                                .as_ref()
                                .map(|balances| &balances.client_errors),
                            balance_missing_valuations = ?report
                                .balance_report
                                .as_ref()
                                .map(|balances| &balances.missing_valuations),
                            position_errors = ?report
                                .position_report
                                .as_ref()
                                .map(|positions| &positions.client_errors),
                            fill_errors = ?report
                                .fill_report
                                .as_ref()
                                .map(|fills| &fills.client_errors),
                            exchange_only_fills = report
                                .fill_report
                                .as_ref()
                                .map_or(0, |fills| fills.exchange_only_fill_ids.len()),
                            "authoritative account is not reconciled; starting no-strategy operator control with execution intake paused"
                        );
                        return Ok::<(), HftError>(());
                    }
                    return Err(HftError::Execution(format!(
                        "initial live reconciliation failed: complete={}, exchange_only={}, local_only={}, quantity_mismatch={}, balance_complete={}, balance_difference_usd={:?}, position_complete={}, position_exchange_only={}, position_local_only={}, position_quantity_mismatch={}",
                        report.complete,
                        report.order_report.exchange_only.len(),
                        report.order_report.local_only.len(),
                        report.order_report.qty_mismatch.len(),
                        report
                            .balance_report
                            .as_ref()
                            .is_some_and(|balances| balances.complete),
                        report
                            .balance_report
                            .as_ref()
                            .and_then(|balances| balances.difference_usd),
                        report
                            .position_report
                            .as_ref()
                            .is_none_or(|positions| positions.complete),
                        report
                            .position_report
                            .as_ref()
                            .map_or(0, |positions| positions.exchange_only.len()),
                        report
                            .position_report
                            .as_ref()
                            .map_or(0, |positions| positions.local_only.len()),
                        report
                            .position_report
                            .as_ref()
                            .map_or(0, |positions| positions.quantity_mismatch.len()),
                    )));
                }
                if operator_control_only {
                    info!(
                        "authoritative account is reconciled; no-strategy operator control remains paused"
                    );
                    Ok(())
                } else if self.initial_trading_mode == InitialTradingMode::Paused {
                    info!(
                        "authoritative account is reconciled; initial trading mode is paused and awaiting explicit ResumeTrading"
                    );
                    Ok(())
                } else {
                    control.resume_trading().await
                }
            }
            .await;
        if let Err(error) = startup_reconciliation {
            self.abort_execution_workers().await;
            return Err(Box::new(error));
        }
        Ok(())
    }

    async fn start_engine_loop(&mut self, require_authoritative_balances: bool) {
        // 3) 啟動引擎主循環（後台，事件驅動）
        let engine_arc = self.engine.clone();

        // 獲取引擎喚醒通知器與無鎖喚醒標誌
        let (notify, wakeup_flag) = {
            let eng = engine_arc.lock().await;
            (eng.get_wakeup_notify(), eng.get_wakeup_flag())
        };

        let affinity_core = self.config.engine.cpu_affinity.engine_core;
        let spin_wait_us = self.config.engine.cpu_affinity.effective_spin_wait_us();
        let engine_handle =
            spawn_engine_loop(engine_arc, notify, wakeup_flag, affinity_core, spin_wait_us);
        self.tasks.push(engine_handle);

        if self.config.engine.reconcile_interval_ms > 0 && self.exec_control_tx.is_some() {
            let interval_ms = self.config.engine.reconcile_interval_ms;
            let include_balances = require_authoritative_balances;
            let control = if include_balances {
                self.execution_control_handle()
                    .with_response_timeout(std::time::Duration::from_secs(120))
            } else {
                self.execution_control_handle()
            };
            let reconcile_telemetry = Arc::clone(&self.telemetry);
            self.tasks.push(tokio::spawn(async move {
                let mut interval =
                    tokio::time::interval(std::time::Duration::from_millis(interval_ms));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                interval.tick().await;
                loop {
                    interval.tick().await;
                    if !reconcile_telemetry.is_running() {
                        break;
                    }
                    match control.reconcile_guarded(include_balances).await {
                        Ok(report) if report.healthy => {
                            tracing::debug!("runtime order reconciliation healthy");
                        }
                        Ok(report) => {
                            tracing::error!(
                                complete = report.complete,
                                exchange_only = report.order_report.exchange_only.len(),
                                local_only = report.order_report.local_only.len(),
                                quantity_mismatch = report.order_report.qty_mismatch.len(),
                                balance_complete = report
                                    .balance_report
                                    .as_ref()
                                    .is_none_or(|balances| balances.complete),
                                balance_difference_usd = ?report
                                    .balance_report
                                    .as_ref()
                                    .and_then(|balances| balances.difference_usd),
                                position_complete = report
                                    .position_report
                                    .as_ref()
                                    .is_none_or(|positions| positions.complete),
                                position_exchange_only = report
                                    .position_report
                                    .as_ref()
                                    .map_or(0, |positions| positions.exchange_only.len()),
                                position_local_only = report
                                    .position_report
                                    .as_ref()
                                    .map_or(0, |positions| positions.local_only.len()),
                                position_quantity_mismatch = report
                                    .position_report
                                    .as_ref()
                                    .map_or(0, |positions| positions.quantity_mismatch.len()),
                                "runtime order reconciliation unhealthy; pausing new intents"
                            );
                        }
                        Err(error) => {
                            tracing::error!(%error, "runtime reconciliation failed; execution remains paused");
                        }
                    }
                }
            }));
        }
    }

    /// 停止系統
    pub async fn stop(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        info!("停止系統運行時...");

        if requires_authoritative_balance_reconciliation(&self.config)
            && self.exec_control_tx.is_some()
        {
            let control = self.execution_control_handle();
            let cancellation = control.emergency_stop(true).await?;
            if !cancellation.is_complete() {
                return Err(HftError::Execution(format!(
                    "live shutdown cancellation incomplete: attempted={}, succeeded={}, failed={}",
                    cancellation.requested,
                    cancellation.submitted.len(),
                    cancellation.failures.len()
                ))
                .into());
            }
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let report = control.reconcile(true).await?;
                if report.healthy {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(HftError::Execution(format!(
                        "live shutdown reconciliation failed: complete={}, exchange_only={}, local_only={}, quantity_mismatch={}",
                        report.complete,
                        report.order_report.exchange_only.len(),
                        report.order_report.local_only.len(),
                        report.order_report.qty_mismatch.len(),
                    ))
                    .into());
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }

        // 🔥 修復資源洩漏：優雅關閉 AdapterBridge（在停止引擎之前）
        if let Some(mut bridge) = self.adapter_bridge.take() {
            bridge.shutdown().await;
        }

        // 停止引擎
        self.engine.lock().await.stop();
        // 等待背景任務退出
        for t in self.tasks.drain(..) {
            let _ = t.await;
        }
        self.abort_execution_workers().await;
        info!("系統運行時已停止");
        Ok(())
    }

    pub(super) async fn abort_execution_workers(&mut self) {
        self.exec_control_tx.take();
        for worker in self.execution_worker_tasks.drain(..) {
            worker.abort();
            let _ = worker.await;
        }
    }

    pub fn portfolio_manager(&self) -> Option<&PortfolioManager> {
        self.portfolio_manager.as_ref()
    }
    // Legacy 方法已移至 runtime_management 模組
}

fn spawn_engine_loop(
    engine_arc: Arc<Mutex<Engine>>,
    notify: Arc<Notify>,
    wakeup_flag: Arc<AtomicBool>,
    cpu_core: Option<usize>,
    spin_wait_us: u64,
) -> tokio::task::JoinHandle<()> {
    if let Some(core_index) = cpu_core {
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            set_thread_affinity(core_index);
            handle.block_on(engine_event_loop_with_spin(
                engine_arc,
                notify,
                wakeup_flag,
                spin_wait_us,
            ));
        })
    } else {
        tokio::spawn(engine_event_loop_with_spin(
            engine_arc,
            notify,
            wakeup_flag,
            spin_wait_us,
        ))
    }
}

/// Race-free hybrid wakeup wait:
/// 1. When `spin_wait_us > 0`, polls `wakeup_flag` with `spin_loop()` for up to `spin_wait_us`
///    microseconds to capture active market bursts with zero futex / scheduler latency.
/// 2. Before parking on `Notify`, registers the `Notified` waiter and re-checks `wakeup_flag`
///    so a producer setting `wakeup_flag` + `notify_one()` can never be lost.
async fn wait_for_engine_wakeup(
    notify: &Notify,
    wakeup_flag: &AtomicBool,
    spin_wait_us: u64,
    backoff_ms: u64,
) -> bool {
    if wakeup_flag.load(Ordering::Acquire) && wakeup_flag.swap(false, Ordering::AcqRel) {
        return true;
    }
    if spin_wait_us > 0 {
        let spin_start = hft_core::monotonic_micros();
        let mut spins = 0u32;
        loop {
            // TTAS: read-only Acquire poll keeps the cache line in Shared state and avoids
            // bus invalidation traffic against producer cores writing `wakeup_flag`.
            if wakeup_flag.load(Ordering::Acquire) && wakeup_flag.swap(false, Ordering::AcqRel) {
                return true;
            }
            spins = spins.wrapping_add(1);
            if (spins & 63) == 0
                && hft_core::monotonic_micros().saturating_sub(spin_start) >= spin_wait_us
            {
                break;
            }
            std::hint::spin_loop();
        }
    }
    let notified = notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if wakeup_flag.swap(false, Ordering::AcqRel) {
        return true;
    }
    tokio::select! {
        () = &mut notified => {
            wakeup_flag.swap(false, Ordering::AcqRel);
            true
        }
        () = tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)) => {
            wakeup_flag.swap(false, Ordering::AcqRel)
        }
    }
}

pub(super) async fn engine_event_loop_with_spin(
    engine_arc: Arc<Mutex<Engine>>,
    notify: Arc<Notify>,
    wakeup_flag: Arc<AtomicBool>,
    spin_wait_us: u64,
) {
    const MAX_HOT_STREAK_WITHOUT_YIELD: u32 = 64;
    let mut backoff_ms = 1u64; // 从 1ms 开始
    let max_backoff_ms = 100u64; // 最大 100ms
    let mut continue_immediately = false;
    let mut hot_streak = 0u32;

    loop {
        let was_notified = if continue_immediately {
            continue_immediately = false;
            backoff_ms = 1;
            true
        } else {
            let woken =
                wait_for_engine_wakeup(&notify, &wakeup_flag, spin_wait_us, backoff_ms).await;
            if woken {
                backoff_ms = 1;
            }
            woken
        };

        let mut guard = {
            let mut acquired = None;
            if spin_wait_us > 0 {
                for _ in 0..32 {
                    if let Ok(eng) = engine_arc.try_lock() {
                        acquired = Some(eng);
                        break;
                    }
                    std::hint::spin_loop();
                }
            }
            if acquired.is_none() {
                for _ in 0..2 {
                    match engine_arc.try_lock() {
                        Ok(eng) => {
                            acquired = Some(eng);
                            break;
                        }
                        Err(_) => {
                            tokio::task::yield_now().await;
                        }
                    }
                }
            }
            match acquired {
                Some(eng) => eng,
                None => engine_arc.lock().await,
            }
        };

        let tick_result = guard.tick();
        let (had_activity, more_work_pending) =
            tick_result.as_ref().map_or((false, false), |result| {
                let active = result.events_total > 0
                    || result.execution_events_processed > 0
                    || result.orders_generated > 0
                    || result.snapshot_published;
                (active, result.more_work_pending)
            });
        let running = guard.is_running();
        drop(guard);

        if let Err(e) = tick_result {
            error!("Engine tick error: {}", e);
        }

        if !running {
            break;
        }

        if more_work_pending {
            continue_immediately = true;
            backoff_ms = 1;
            if spin_wait_us > 0 && hot_streak < MAX_HOT_STREAK_WITHOUT_YIELD {
                hot_streak += 1;
            } else {
                hot_streak = 0;
                tokio::task::yield_now().await;
            }
            continue;
        }
        hot_streak = 0;

        if !was_notified {
            if had_activity {
                backoff_ms = (backoff_ms / 2).max(1);
            } else {
                backoff_ms = (backoff_ms * 2).min(max_backoff_ms);
            }
        }
    }
}

fn set_thread_affinity(core_index: usize) {
    if let Some(cores) = core_affinity::get_core_ids() {
        if let Some(core) = cores.iter().find(|c| c.id == core_index).cloned() {
            if core_affinity::set_for_current(core) {
                info!("Engine loop pinned to CPU core {}", core_index);
            } else {
                warn!("Failed to set CPU affinity for engine core {}", core_index);
            }
        } else {
            warn!(
                "Requested engine core {} not available (available cores: {})",
                core_index,
                cores.len()
            );
        }
    } else {
        warn!("Unable to retrieve CPU core ids; engine affinity not applied");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_builder::CpuAffinityConfig;

    #[test]
    fn cpu_affinity_effective_spin_wait_defaults_when_pinned_and_honors_override() {
        assert_eq!(CpuAffinityConfig::default().effective_spin_wait_us(), 0);
        assert_eq!(
            CpuAffinityConfig {
                engine_core: Some(2),
                spin_wait_us: None,
            }
            .effective_spin_wait_us(),
            100
        );
        assert_eq!(
            CpuAffinityConfig {
                engine_core: Some(2),
                spin_wait_us: Some(0),
            }
            .effective_spin_wait_us(),
            0
        );
        assert_eq!(
            CpuAffinityConfig {
                engine_core: None,
                spin_wait_us: Some(250),
            }
            .effective_spin_wait_us(),
            250
        );
    }

    #[tokio::test]
    async fn adaptive_spin_wakeup_never_misses_signals_across_spin_and_park_boundaries() {
        let notify = Arc::new(Notify::new());
        let flag = Arc::new(AtomicBool::new(false));

        // 1. Pre-signaled flag wakes immediately without parking.
        flag.store(true, Ordering::Release);
        assert!(wait_for_engine_wakeup(&notify, &flag, 200, 50).await);
        assert!(!flag.load(Ordering::Acquire));

        // 2. Concurrent signal arriving inside spin window wakes cleanly with zero lost wakeups.
        for delay_us in [0_u64, 20, 50, 500] {
            let n = Arc::clone(&notify);
            let f = Arc::clone(&flag);
            let producer = tokio::spawn(async move {
                if delay_us > 0 {
                    tokio::time::sleep(std::time::Duration::from_micros(delay_us)).await;
                }
                f.store(true, Ordering::Release);
                n.notify_one();
            });
            let woken = tokio::time::timeout(
                std::time::Duration::from_millis(200),
                wait_for_engine_wakeup(&notify, &flag, 150, 50),
            )
            .await
            .expect("wakeup must never hang or drop across spin/park boundary");
            assert!(woken);
            producer.await.unwrap();
        }
    }
}
