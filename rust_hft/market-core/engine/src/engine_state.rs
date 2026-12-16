use crate::execution_worker;
use crate::{Engine, LedgerAction, LedgerCheckpoint, TradingMode};
use hft_core::{now_micros, HftError, HftResult, OrderId, Price};
use ports::AccountView;
use rust_decimal::Decimal;
use std::collections::HashSet;
use tracing::{error, info, warn};

impl Engine {
    pub(crate) fn current_max_queue_utilization(&self) -> f64 {
        let mut max_util = 0.0_f64;
        for consumer in &self.event_consumers {
            max_util = max_util.max(consumer.utilization());
        }
        if let Some(exec_queues) = &self.execution_queues {
            max_util = max_util
                .max(exec_queues.intent_queue_utilization())
                .max(exec_queues.event_queue_utilization());
        }
        max_util
    }

    /// Exports a SHA-256-sealed canonical [`LedgerCheckpoint`] unifying orders, reservations,
    /// positions, balances, fill/fee idempotency journal, and reconciliation exceptions.
    pub fn export_ledger_checkpoint(&self) -> LedgerCheckpoint {
        self.account_ledger.export_checkpoint()
    }

    /// Restores canonical state from a validated [`LedgerCheckpoint`].
    ///
    /// Import always pauses trading and latches recovery until independent readback succeeds.
    pub fn import_ledger_checkpoint(&mut self, checkpoint: LedgerCheckpoint) -> HftResult<()> {
        self.pause_trading();
        let has_exceptions = !checkpoint.reconciliation_exceptions.is_empty();
        if let Err(error) = self.account_ledger.import_checkpoint(checkpoint) {
            self.account_ledger.require_recovery();
            return Err(HftError::Execution(error.to_string()));
        }
        if has_exceptions {
            self.latch_reconciliation_halt();
        }
        self.sync_account_snapshot_now();
        Ok(())
    }

    pub(crate) fn ensure_risk_resume_ready(&self) -> HftResult<()> {
        if self.reconciliation_halt {
            return Err(HftError::Risk(
                "canonical execution state requires independent reconciliation".into(),
            ));
        }
        if self.account_ledger.has_queued_orders() {
            return Err(HftError::Risk(
                "queued or unknown submissions must reconcile before resume".into(),
            ));
        }
        self.account_ledger
            .validate_risk_readiness()
            .map_err(|error| HftError::Risk(error.to_string()))?;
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
        self.account_ledger
            .confirm_exchange_readback(&exchange_order_ids, &exchange_client_ids, now_micros())
            .map_err(|error| HftError::Risk(error.to_string()))?;
        self.sync_account_snapshot_if_dirty();
        Ok(())
    }

    pub(crate) fn validate_replacement_risk(
        &self,
        order_id: &OrderId,
        quantity: Option<hft_core::Quantity>,
        price: Option<Price>,
    ) -> HftResult<()> {
        self.account_ledger
            .validate_replacement_risk(order_id, quantity, price)
            .map_err(|error| HftError::Risk(error.to_string()))
    }

    /// Compares canonical [`AccountLedger`] open orders against an authoritative exchange snapshot.
    pub fn reconcile_open_orders(
        &self,
        snapshot: &execution_worker::WorkerReconcileSnapshot,
    ) -> ports::OrderReconciliationReport {
        let mut exchange_orders = Vec::new();
        let mut identity_conflicts = Vec::new();
        for client in &snapshot.clients {
            let Some(open_orders) = client.open_orders.as_ref().ok() else {
                continue;
            };
            for exchange_order in open_orders {
                let local_order = self
                    .account_ledger
                    .order_by_id(&exchange_order.order_id)
                    .or_else(|| {
                        exchange_order
                            .client_order_id
                            .as_deref()
                            .and_then(|cid| self.account_ledger.order_by_client(cid))
                            .filter(|ord| !ord.external_client_id_absent && ord.order_id.is_some())
                    });
                let identity_matches = local_order.is_none_or(|order| {
                    order.symbol == exchange_order.symbol
                        && order.venue == client.venue
                        && order.account_id == client.account_id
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

        let mut report = self
            .account_ledger
            .reconcile_open_orders_report(&exchange_orders);
        report.exchange_only.extend(identity_conflicts);
        report
    }

    /// 取得指定策略的未結訂單 (order_id, symbol) 配對，供外部控制/撤單使用
    pub fn open_order_pairs_by_strategy(
        &self,
        strategy_id: &str,
    ) -> Vec<(hft_core::OrderId, hft_core::Symbol)> {
        self.account_ledger
            .open_order_pairs_by_strategy(strategy_id)
    }

    /// Clears the fail-closed execution latch only after the caller supplies an
    /// independently read-back, exception-free [`LedgerCheckpoint`].
    pub fn clear_reconciliation_halt(&mut self, checkpoint: LedgerCheckpoint) -> HftResult<()> {
        self.pause_trading();
        self.account_ledger
            .replace_from_reconciled_checkpoint(checkpoint)
            .map_err(|error| HftError::Execution(error.to_string()))?;
        self.reconciliation_halt = false;
        self.sync_account_snapshot_now();
        Ok(())
    }

    pub fn reconciliation_halted(&self) -> bool {
        self.reconciliation_halt
    }

    /// Publishes an externally read-back account view through the canonical [`AccountLedger`].
    pub(crate) fn publish_account_readback(&mut self, account_view: AccountView) -> HftResult<()> {
        self.account_ledger
            .apply(LedgerAction::PublishAccountReadback {
                account_view,
                observed_at_us: now_micros(),
            })
            .map_err(|error| HftError::Execution(error.to_string()))?;
        self.sync_account_snapshot_now();
        Ok(())
    }

    /// Updates only the authoritative cash balance through the canonical [`AccountLedger`].
    pub fn update_cash_balance(&mut self, cash_balance: Decimal) -> HftResult<()> {
        self.account_ledger
            .apply(LedgerAction::UpdateCashBalance { cash_balance })
            .map_err(|error| HftError::Execution(error.to_string()))?;
        self.sync_account_snapshot_now();
        Ok(())
    }

    // Sentinel control methods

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
        if self.reconciliation_halt || !self.account_ledger.is_risk_ready() {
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
            warn!(%error, "ledger readiness checks block runtime resume");
            return;
        }
        info!("Sentinel: 恢復正常交易");
        self.stats.trading_mode = TradingMode::Normal;
        self.telemetry.set_trading_mode(TradingMode::Normal);
    }

    pub(crate) fn ensure_active_degrade_ready(&self) -> HftResult<()> {
        self.ensure_accepting_new_intents()?;
        self.account_ledger
            .validate_risk_readiness()
            .map_err(|error| HftError::Risk(error.to_string()))?;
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

        let all_open_orders = self
            .account_ledger
            .open_bound_orders()
            .into_iter()
            .filter_map(|order| {
                order
                    .order_id
                    .as_ref()
                    .map(|oid| (oid.clone(), order.symbol.clone()))
            })
            .collect::<Vec<_>>();

        info!("緊急平倉: 發現 {} 個待取消訂單", all_open_orders.len());
        all_open_orders
    }

    /// Synchronizes active feed-fault summary into lock-free `EngineTelemetry` only when
    /// changed so healthy steady-state ticks pay zero extra atomic writes.
    #[inline]
    pub(crate) fn sync_feed_validity_telemetry(&mut self) {
        let (count, oldest) = self.feed_validity.active_fault_snapshot();
        let next = (count, oldest.unwrap_or(0));
        if next != self.last_synced_feed_fault {
            self.last_synced_feed_fault = next;
            self.telemetry.set_feed_fault_summary(count, oldest);
        }
    }

    /// Flags `PendingFill` orders exceeding the bounded timeout for reconciliation and pauses
    /// trading if any timed out. O(1) no-op when no orders are in `PendingFill`.
    #[inline]
    pub(crate) fn check_pending_fill_timeouts(&mut self, now_us: hft_core::Timestamp) {
        if !self.account_ledger.has_pending_fill_orders() {
            return;
        }
        let expired = self
            .account_ledger
            .expire_stale_pending_fills(now_us, account_ledger::DEFAULT_PENDING_FILL_TIMEOUT_US);
        if !expired.is_empty() {
            self.latch_reconciliation_halt();
        }
    }

    pub(crate) fn event_symbol(event: &ports::MarketEvent) -> Option<&hft_core::Symbol> {
        match event {
            ports::MarketEvent::Snapshot(snapshot) => Some(&snapshot.symbol),
            ports::MarketEvent::Update(update) => Some(&update.symbol),
            ports::MarketEvent::Quote(quote) => Some(&quote.symbol),
            ports::MarketEvent::Trade(trade) => Some(&trade.symbol),
            ports::MarketEvent::Bar(bar) => Some(&bar.symbol),
            ports::MarketEvent::Liquidation(_)
            | ports::MarketEvent::TickerMeta(_)
            | ports::MarketEvent::Arbitrage(_)
            | ports::MarketEvent::Disconnect { .. } => None,
        }
    }

    pub(crate) fn event_venue_symbol(event: &ports::MarketEvent) -> Option<hft_core::VenueSymbol> {
        match event {
            ports::MarketEvent::Snapshot(snapshot) => snapshot
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, snapshot.symbol.clone())),
            ports::MarketEvent::Update(update) => update
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, update.symbol.clone())),
            ports::MarketEvent::Quote(quote) => quote
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, quote.symbol.clone())),
            ports::MarketEvent::Trade(trade) => trade
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, trade.symbol.clone())),
            ports::MarketEvent::Bar(bar) => bar
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, bar.symbol.clone())),
            ports::MarketEvent::Liquidation(_)
            | ports::MarketEvent::TickerMeta(_)
            | ports::MarketEvent::Arbitrage(_)
            | ports::MarketEvent::Disconnect { .. } => None,
        }
    }

    /// Cumulative session snapshot of fully matured fill markouts (`None` when `sample_count == 0`).
    pub fn fill_markout_snapshot(&self) -> Option<crate::markouts::FillMarkoutSnapshot> {
        self.markout_tracker.cumulative_snapshot()
    }

    /// Captures and resets the rolling cold-rollup markout window (`None` when `sample_count == 0`).
    pub fn drain_fill_markout_window(&mut self) -> Option<crate::markouts::FillMarkoutSnapshot> {
        self.markout_tracker.drain_window_snapshot()
    }

    /// Count of fills currently awaiting remaining horizons (`1s..16s`).
    #[inline]
    pub fn pending_fill_markout_count(&self) -> usize {
        self.markout_tracker.pending_len()
    }

    /// Count of oldest pending fills evicted due to `MAX_PENDING_MARKOUT_FILLS` overflow.
    #[inline]
    pub fn markout_overflow_evicted_count(&self) -> u64 {
        self.markout_tracker.overflow_evicted_count()
    }

    /// Count of incomplete pending fills expired past the 60s stale grace window.
    #[inline]
    pub fn markout_dropped_stale_count(&self) -> u64 {
        self.markout_tracker.dropped_stale_count()
    }

    /// Count of fills rejected at `h0` due to missing, future-only, crossed, or exhausted books.
    #[inline]
    pub fn markout_unmeasurable_h0_count(&self) -> u64 {
        self.markout_tracker.unmeasurable_h0_count()
    }
}
