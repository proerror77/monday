use crate::engine_dedup::{AccountingEventDeduper, ACCOUNTING_EVENT_DEDUP_CAPACITY};
use crate::execution_worker;
use crate::risk_reservations::RiskReservationCheckpoint;
use crate::{Engine, TradingMode};
use hft_core::{HftError, HftResult, Price};
use ports::AccountView;
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::{error, info, warn};

impl Engine {
    pub fn export_risk_reservations(&self) -> RiskReservationCheckpoint {
        self.risk_reservations.export()
    }

    /// Restore alongside OMS/Portfolio. A snapshot alone never grants permission to resume.
    pub fn import_risk_reservations(
        &mut self,
        checkpoint: RiskReservationCheckpoint,
    ) -> HftResult<()> {
        self.pause_trading();
        self.risk_reservations.restore(checkpoint)
    }

    pub(crate) fn ensure_risk_resume_ready(&self) -> HftResult<()> {
        if self.reconciliation_halt {
            return Err(HftError::Risk(
                "canonical execution state requires independent reconciliation".into(),
            ));
        }
        if self.risk_reservations.has_queued() {
            return Err(HftError::Risk(
                "queued or unknown submissions must reconcile before resume".into(),
            ));
        }
        self.risk_reservations
            .view(&self.get_account_view(), self.order_manager.as_deref())?;
        Ok(())
    }

    pub(crate) fn confirm_risk_readback(
        &mut self,
        snapshot: &execution_worker::WorkerReconcileSnapshot,
    ) -> HftResult<()> {
        if self.reconciliation_halt {
            return Err(HftError::Risk(
                "unresolved canonical execution exceptions prevent risk confirmation".into(),
            ));
        }
        let account = self.get_account_view();
        let orders = self.export_oms_state();
        let mut exchange_order_ids = HashSet::new();
        let mut exchange_client_ids = HashSet::new();
        for order in snapshot
            .clients
            .iter()
            .filter_map(|client| client.open_orders.as_ref().ok())
            .flatten()
        {
            exchange_order_ids.insert(&order.order_id);
            if let Some(client_id) = order.client_order_id.as_deref() {
                exchange_client_ids.insert(client_id);
            }
        }
        self.risk_reservations.confirm_readback(
            &account,
            &orders,
            &exchange_order_ids,
            &exchange_client_ids,
        )
    }

    pub(crate) fn validate_replacement_risk(
        &self,
        order: &ports::OrderRecord,
        quantity: Option<hft_core::Quantity>,
        price: Option<Price>,
    ) -> HftResult<()> {
        self.risk_reservations
            .validate_replace(order.into(), quantity, price)
    }

    /// 導出 OMS 狀態（供恢復/持久化使用）
    pub fn export_oms_state(&self) -> HashMap<hft_core::OrderId, ports::OrderRecord> {
        self.order_manager
            .as_ref()
            .map(|om| om.export_state())
            .unwrap_or_default()
    }

    pub fn export_oms_checkpoint(&self) -> ports::OmsCheckpoint {
        self.order_manager
            .as_ref()
            .map(|om| om.export_checkpoint())
            .unwrap_or_else(|| ports::OmsCheckpoint {
                orders: HashMap::new(),
                notional_contracts: HashMap::new(),
                reconciliation_exceptions: Vec::new(),
            })
    }

    /// Compare the OMS source of truth with an authoritative exchange snapshot.
    pub fn reconcile_open_orders(
        &self,
        snapshot: &execution_worker::WorkerReconcileSnapshot,
    ) -> ports::OrderReconciliationReport {
        let Some(manager) = self.order_manager.as_ref() else {
            return ports::OrderReconciliationReport {
                exchange_only: snapshot
                    .clients
                    .iter()
                    .flat_map(|client| {
                        let standard = client
                            .open_orders
                            .as_ref()
                            .ok()
                            .into_iter()
                            .flatten()
                            .map(|order| order.order_id.clone());
                        let cancellable = client
                            .cancellable_orders
                            .as_ref()
                            .ok()
                            .into_iter()
                            .flatten()
                            .map(|order| order.order_id.clone());
                        standard.chain(cancellable)
                    })
                    .collect(),
                ..Default::default()
            };
        };

        let local_orders = manager.export_state();
        let mut exchange_orders = Vec::new();
        let mut identity_conflicts = Vec::new();
        for client in &snapshot.clients {
            let Some(open_orders) = client.open_orders.as_ref().ok() else {
                continue;
            };
            for exchange_order in open_orders {
                let local_order = local_orders.get(&exchange_order.order_id).or_else(|| {
                    exchange_order
                        .client_order_id
                        .as_ref()
                        .and_then(|client_order_id| {
                            local_orders.values().find(|order| {
                                order.client_order_id.as_ref() == Some(client_order_id)
                            })
                        })
                });
                let identity_matches = local_order.is_none_or(|order| {
                    order.symbol == exchange_order.symbol
                        && order.venue == client.venue
                        && self.order_account_map.get(&order.order_id) == client.account_id.as_ref()
                });
                if identity_matches {
                    exchange_orders.push(exchange_order.clone());
                } else {
                    identity_conflicts.push(exchange_order.order_id.clone());
                }
            }
            if let Ok(cancellable_orders) = &client.cancellable_orders {
                identity_conflicts.extend(
                    cancellable_orders
                        .iter()
                        .map(|order| order.order_id.clone()),
                );
            }
        }

        let mut report = manager.reconcile_with_exchange(&exchange_orders);
        report.exchange_only.extend(identity_conflicts);
        report
    }

    /// 取得指定策略的未結訂單 (order_id, symbol) 配對，供外部控制/撤單使用
    pub fn open_order_pairs_by_strategy(
        &self,
        strategy_id: &str,
    ) -> Vec<(hft_core::OrderId, hft_core::Symbol)> {
        self.order_manager
            .as_ref()
            .map(|om| om.open_order_pairs_by_strategy(strategy_id))
            .unwrap_or_default()
    }

    /// 導入 OMS 狀態（供恢復/持久化使用）
    pub fn import_oms_state(&mut self, state: HashMap<hft_core::OrderId, ports::OrderRecord>) {
        self.risk_reservations.owners_restored();
        self.pause_trading();
        self.order_account_map.clear();
        self.order_account_map
            .extend(state.iter().filter_map(|(order_id, record)| {
                record
                    .account_id
                    .as_ref()
                    .map(|account_id| (order_id.clone(), account_id.clone()))
            }));
        if let Some(om) = &mut self.order_manager {
            om.import_state(state);
        }
    }

    pub fn import_oms_checkpoint(&mut self, checkpoint: ports::OmsCheckpoint) -> HftResult<()> {
        self.risk_reservations.owners_restored();
        self.pause_trading();
        self.order_account_map.clear();
        self.order_account_map
            .extend(checkpoint.orders.iter().filter_map(|(order_id, record)| {
                record
                    .account_id
                    .as_ref()
                    .map(|account_id| (order_id.clone(), account_id.clone()))
            }));
        if !checkpoint.reconciliation_exceptions.is_empty() {
            self.latch_reconciliation_halt();
        }
        if let Some(om) = &mut self.order_manager {
            om.import_checkpoint(checkpoint)
                .map_err(HftError::Execution)?;
        }
        Ok(())
    }

    /// 導出 Portfolio 狀態（供恢復/持久化使用）
    pub fn export_portfolio_state(&self) -> ports::PortfolioState {
        let mut state = self
            .portfolio_manager
            .as_ref()
            .map(|pm| pm.export_state())
            .unwrap_or_else(|| ports::PortfolioState {
                account_view: AccountView::default(),
                total_fees: Decimal::ZERO,
                order_meta: HashMap::new(),
                market_prices: HashMap::new(),
                processed_fill_ids: HashMap::new(),
                processed_fee_ids: HashMap::new(),
                recent_accounting_event_ids: Vec::new(),
                reconciliation_exceptions: Vec::new(),
                canonical_state_digest: None,
            });
        // Canonical Portfolio owns the accounting journal and digest.  A
        // legacy manager without a digest still receives the engine horizon
        // for migration, but a canonical checkpoint must not be rewritten by
        // this outer engine layer.
        if state.canonical_state_digest.is_none() {
            state.recent_accounting_event_ids = self
                .applied_accounting_event_ids
                .fifo
                .iter()
                .cloned()
                .collect();
        }
        state
    }

    /// 導入 Portfolio 狀態（供恢復/持久化使用）
    pub fn import_portfolio_state(&mut self, state: ports::PortfolioState) -> HftResult<()> {
        self.risk_reservations.owners_restored();
        self.pause_trading();
        let restored_deduper =
            AccountingEventDeduper::from_portfolio_state(&state, ACCOUNTING_EVENT_DEDUP_CAPACITY)?;
        self.applied_accounting_event_ids = restored_deduper;
        if !state.reconciliation_exceptions.is_empty() {
            self.latch_reconciliation_halt();
        }
        if let Some(pm) = &mut self.portfolio_manager {
            pm.try_import_state(state).map_err(HftError::Execution)?;
            self.account_snapshots.store(pm.reader().load());
        }
        Ok(())
    }

    /// Clear the fail-closed execution latch only after the caller supplies
    /// independently read-back, exception-free OMS and Portfolio checkpoints.
    pub fn clear_reconciliation_halt(
        &mut self,
        oms: ports::OmsCheckpoint,
        portfolio: ports::PortfolioState,
    ) -> HftResult<()> {
        if !oms.reconciliation_exceptions.is_empty()
            || !portfolio.reconciliation_exceptions.is_empty()
        {
            return Err(HftError::Execution(
                "cannot clear reconciliation halt with unresolved checkpoint exceptions"
                    .to_string(),
            ));
        }
        self.import_oms_checkpoint(oms)?;
        self.import_portfolio_state(portfolio)?;
        self.reconciliation_halt = false;
        Ok(())
    }

    pub fn reconciliation_halted(&self) -> bool {
        self.reconciliation_halt
    }

    /// Publish an externally read-back account view through the engine's canonical snapshot.
    /// The caller must validate the account scope and evidence before invoking this writer.
    pub(crate) fn publish_account_readback(&mut self, account_view: AccountView) -> HftResult<()> {
        if let Some(portfolio_manager) = &mut self.portfolio_manager {
            portfolio_manager
                .publish_account_readback(account_view.clone())
                .map_err(HftError::Execution)?;
        } else {
            return Err(HftError::Execution(
                "portfolio manager unavailable for account readback".to_string(),
            ));
        }
        self.account_snapshots.store(Arc::new(account_view));
        Ok(())
    }

    /// Update only the authoritative cash balance through the PortfolioManager
    /// boundary. This keeps canonical digest ownership inside Portfolio.
    pub fn update_cash_balance(&mut self, cash_balance: Decimal) -> HftResult<()> {
        let Some(portfolio_manager) = &mut self.portfolio_manager else {
            return Err(HftError::Execution(
                "portfolio manager unavailable for cash readback".to_string(),
            ));
        };
        portfolio_manager
            .update_cash_balance(cash_balance)
            .map_err(HftError::Execution)?;
        self.account_snapshots
            .store(portfolio_manager.reader().load());
        Ok(())
    }

    // Sentinel 控制方法

    /// 獲取當前交易模式
    pub fn trading_mode(&self) -> TradingMode {
        self.stats.trading_mode
    }

    pub(crate) fn is_valid_reduce_only_close(
        intent: &ports::OrderIntent,
        account: &ports::AccountView,
    ) -> bool {
        let current_qty = account
            .positions
            .get(&intent.symbol)
            .map(|p| p.quantity.0)
            .unwrap_or(Decimal::ZERO);
        if current_qty == Decimal::ZERO || intent.quantity.0 <= Decimal::ZERO {
            return false;
        }
        let opposite_side = (current_qty > Decimal::ZERO && intent.side == hft_core::Side::Sell)
            || (current_qty < Decimal::ZERO && intent.side == hft_core::Side::Buy);
        opposite_side && intent.quantity.0 <= current_qty.abs()
    }

    pub(crate) fn ensure_accepting_new_intents(&self) -> Result<(), HftError> {
        self.ensure_accepting_intent(false)
    }

    pub(crate) fn ensure_accepting_intent(&self, reduce_only: bool) -> Result<(), HftError> {
        if self.reconciliation_halt || !self.risk_reservations.is_ready() {
            return Err(HftError::Risk(
                "canonical execution state is halted pending independent reconciliation"
                    .to_string(),
            ));
        }
        match self.stats.trading_mode {
            TradingMode::Normal | TradingMode::Degraded => Ok(()),
            TradingMode::Paused if reduce_only => Ok(()),
            TradingMode::Paused | TradingMode::Emergency => Err(HftError::Risk(format!(
                "trading mode {:?} rejects new order intents",
                self.stats.trading_mode
            ))),
        }
    }

    pub(crate) fn refuse_emergency_downgrade(&self, requested: TradingMode) -> bool {
        if self.stats.trading_mode == TradingMode::Emergency && requested != TradingMode::Emergency
        {
            warn!(
                "Sentinel: 緊急模式已鎖定，忽略變更為 {:?} 的請求",
                requested
            );
            return true;
        }
        false
    }

    /// 設置交易模式（由 Sentinel 調用）
    pub fn set_trading_mode(&mut self, mode: TradingMode) {
        if self.refuse_emergency_downgrade(mode) {
            return;
        }
        if matches!(mode, TradingMode::Normal | TradingMode::Degraded)
            && self.ensure_risk_resume_ready().is_err()
        {
            return;
        }
        if self.stats.trading_mode != mode {
            info!("交易模式變更: {:?} -> {:?}", self.stats.trading_mode, mode);
            self.stats.trading_mode = mode;
            self.telemetry.set_trading_mode(mode);
            if matches!(mode, TradingMode::Paused | TradingMode::Emergency) {
                self.request_worker_intake_pause();
            }
        }
    }

    /// 暫停交易（不生成新訂單）
    pub fn pause_trading(&mut self) {
        if self.refuse_emergency_downgrade(TradingMode::Paused) {
            return;
        }
        let changed = self.stats.trading_mode != TradingMode::Paused;
        warn!("Sentinel: 暫停交易");
        self.stats.trading_mode = TradingMode::Paused;
        self.telemetry.set_trading_mode(TradingMode::Paused);
        if changed {
            self.request_worker_intake_pause();
        }
    }

    /// 恢復正常交易
    pub fn resume_trading(&mut self) {
        if self.refuse_emergency_downgrade(TradingMode::Normal) {
            return;
        }
        if let Err(error) = self.ensure_risk_resume_ready() {
            warn!(%error, "risk reservations block runtime resume");
            return;
        }
        info!("Sentinel: 恢復正常交易");
        self.stats.trading_mode = TradingMode::Normal;
        self.telemetry.set_trading_mode(TradingMode::Normal);
    }

    pub(crate) fn ensure_active_degrade_ready(&self) -> HftResult<()> {
        self.ensure_accepting_new_intents()?;
        self.risk_reservations
            .view(&self.get_account_view(), self.order_manager.as_deref())?;
        Ok(())
    }

    /// 進入降頻模式
    pub fn enter_degrade_mode(&mut self) {
        if self.refuse_emergency_downgrade(TradingMode::Degraded) {
            return;
        }
        if self.stats.trading_mode == TradingMode::Paused {
            warn!("degraded mode cannot resume paused execution");
            return;
        }
        if self.ensure_active_degrade_ready().is_err() {
            return;
        }
        warn!("Sentinel: 進入降頻模式");
        self.stats.trading_mode = TradingMode::Degraded;
        self.telemetry.set_trading_mode(TradingMode::Degraded);
    }

    /// 觸發緊急平倉
    pub fn emergency_exit(&mut self) -> Vec<(hft_core::OrderId, hft_core::Symbol)> {
        error!("Sentinel: 緊急平倉觸發！");
        self.stats.trading_mode = TradingMode::Emergency;
        self.telemetry.set_trading_mode(TradingMode::Emergency);
        self.request_worker_intake_pause();

        // Export every OMS-open order, including manually submitted or restored
        // orders that are not attached to a currently registered strategy.
        let all_open_orders = self
            .export_oms_state()
            .into_iter()
            .filter_map(|(order_id, record)| {
                matches!(
                    record.status,
                    ports::OrderStatus::New
                        | ports::OrderStatus::Acknowledged
                        | ports::OrderStatus::Accepted
                        | ports::OrderStatus::PartiallyFilled
                )
                .then_some((order_id, record.symbol))
            })
            .collect::<Vec<_>>();

        info!("緊急平倉: 發現 {} 個待取消訂單", all_open_orders.len());
        all_open_orders
    }
}
