use crate::aggregation::MarketView;
use crate::dataflow::BackpressureStatus;
use crate::latency_monitor::LatencyMonitor;
use crate::telemetry::{EngineTelemetry, EngineTelemetrySnapshot, TelemetryEventRecord};
use crate::{
    AccountLedger, Engine, EngineLatencyStats, EngineStatistics, LedgerView, RuntimeTruthStatus,
    SentinelStats,
};
use hft_core::{now_micros, HftError, LatencyStage};
use ports::Trade as MarketTrade;
use ports::{AccountView, ExecutionEvent};
use rust_decimal::prelude::ToPrimitive;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::debug;

/// Lock-free read surface cloned once from [`Engine`] so cold observers (gRPC read RPCs,
/// health probes, and periodic exporters) never contend on `Mutex<Engine>`.
#[derive(Clone)]
pub struct EngineReadHandles {
    pub telemetry: Arc<EngineTelemetry>,
    pub latency_monitor: Arc<LatencyMonitor>,
    pub market_reader: Arc<dyn snapshot::SnapshotReader<MarketView>>,
    pub account_reader: Arc<dyn snapshot::SnapshotReader<AccountView>>,
}

impl EngineReadHandles {
    #[inline]
    pub fn telemetry_snapshot(&self) -> EngineTelemetrySnapshot {
        self.telemetry.snapshot()
    }

    #[inline]
    pub fn is_running(&self) -> bool {
        self.telemetry.is_running()
    }

    /// Returns `(p50_us, p99_us, max_us)` across the rolling `EndToEnd` and `IntentToResponse`
    /// windows without draining Sentinel's fresh-breach slots or locking `Engine`.
    pub fn latency_summary_us(&self) -> (u64, u64, u64) {
        [LatencyStage::EndToEnd, LatencyStage::IntentToResponse]
            .into_iter()
            .filter_map(|stage| self.latency_monitor.get_stage_stats(stage))
            .max_by_key(|stats| stats.p99_micros)
            .map(|stats| (stats.p50_micros, stats.p99_micros, stats.max_micros))
            .unwrap_or((0, 0, 0))
    }

    #[inline]
    pub fn load_market(&self) -> Arc<MarketView> {
        self.market_reader.load()
    }

    #[inline]
    pub fn load_account(&self) -> Arc<AccountView> {
        self.account_reader.load()
    }
}

impl Engine {
    /// Return a bundled lock-free read surface for cold gRPC/health/exporter consumers.
    pub fn read_handles(&self) -> EngineReadHandles {
        EngineReadHandles {
            telemetry: Arc::clone(&self.telemetry),
            latency_monitor: Arc::clone(&self.latency_monitor),
            market_reader: self.market_snapshots.reader(),
            account_reader: self.account_snapshots.reader(),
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

    /// Returns a lock-free cross-thread reader backed by the canonical [`AccountLedger`].
    pub fn ledger_reader(&self) -> Arc<dyn snapshot::SnapshotReader<LedgerView>> {
        self.account_ledger.sync_snapshot_for_reader();
        self.account_ledger.snapshot_reader()
    }

    /// Zero-copy borrow of the canonical [`LedgerView`].
    #[inline]
    pub fn ledger_view(&self) -> &LedgerView {
        self.account_ledger.view()
    }

    /// Direct immutable access to the canonical single-writer [`AccountLedger`].
    #[inline]
    pub fn account_ledger(&self) -> &AccountLedger {
        &self.account_ledger
    }

    pub(crate) fn sync_account_snapshot_now(&mut self) {
        self.account_snapshots
            .store(Arc::new(self.account_ledger.account_view().clone()));
        self.account_ledger.clear_account_dirty();
        self.account_ledger.publish_snapshot_if_dirty_and_observed();
    }

    pub(crate) fn sync_account_snapshot_if_dirty(&mut self) {
        if self.account_ledger.is_account_dirty() {
            self.account_snapshots
                .store(Arc::new(self.account_ledger.account_view().clone()));
            self.account_ledger.clear_account_dirty();
        }
        self.account_ledger.publish_snapshot_if_dirty_and_observed();
    }

    pub fn runtime_truth_reader(&self) -> Arc<dyn snapshot::SnapshotReader<RuntimeTruthStatus>> {
        self.runtime_truth_snapshots.reader()
    }

    pub(crate) fn publish_runtime_truth_status(&mut self, status: RuntimeTruthStatus) {
        self.runtime_truth_snapshots.store(Arc::new(status));
    }

    /// 獲取系統統計用於 Sentinel（延遲 + PnL）
    pub fn get_sentinel_stats(&self) -> SentinelStats {
        // 從延遲監控器獲取真實延遲
        // This gRPC snapshot must not drain the live Sentinel's fresh observations.
        let latency_stats = [LatencyStage::EndToEnd, LatencyStage::IntentToResponse]
            .into_iter()
            .filter_map(|stage| self.latency_monitor.get_stage_stats(stage))
            .max_by_key(|stats| stats.p99_micros);
        let (latency_p99_us, latency_p50_us) = latency_stats
            .map(|s| (s.p99_micros, s.p50_micros))
            .unwrap_or((0, 0));

        // Read PnL, drawdown, and gross notional directly from canonical AccountLedger.
        let acct = self.account_ledger.account();
        let total_pnl = acct.realized_pnl + acct.unrealized_pnl;
        let notional = self
            .account_ledger
            .positions()
            .values()
            .map(|pos| (pos.vwap_price * pos.quantity + pos.unrealized_pnl).abs())
            .sum::<rust_decimal::Decimal>();
        let pnl = total_pnl.to_f64().unwrap_or(0.0);
        let unrealized_pnl = acct.unrealized_pnl.to_f64().unwrap_or(0.0);
        let drawdown_pct = acct.drawdown_pct;
        let max_drawdown_pct = acct.max_drawdown_pct;
        let high_water_mark = acct.high_water_mark.to_f64().unwrap_or(0.0);
        let position_count = self.account_ledger.positions().len() as i64;
        let notional_value = notional.to_f64().unwrap_or(0.0);

        let feed_summary = self.feed_validity.summary(now_micros());
        let feed_gap_transitions = self
            .telemetry
            .counters
            .feed_gapped_transitions
            .load(Ordering::Relaxed);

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
            active_feed_fault_count: feed_summary.active_fault_count,
            max_feed_fault_duration_us: feed_summary.max_fault_duration_us,
            feed_gap_transitions,
        }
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
    pub(crate) fn collect_latency_stats(&self) -> EngineLatencyStats {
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
        self.account_ledger
            .order_by_id(order_id)
            .and_then(|order| order.account_id.clone())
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

    pub(crate) fn record_execution_event_telemetry(&mut self, event: &ExecutionEvent) {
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
                let fill_latency_us = self
                    .order_submit_ts
                    .get(order_id)
                    .map(|start_ts| timestamp.saturating_sub(*start_ts));
                let end_to_end_latency_us = self
                    .recent_market_event_timestamp
                    .map(|market_ts| timestamp.saturating_sub(market_ts));
                if let Some(e2e_us) = end_to_end_latency_us {
                    let end_to_end_latency = e2e_us as f64;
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
    }
}
