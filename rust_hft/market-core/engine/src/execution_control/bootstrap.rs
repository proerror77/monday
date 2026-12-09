use super::reconcile_balances::{
    apply_bybit_spot_admission_backed_inventory, reconcile_balances, reconcile_recent_fills,
    spot_inventory_account_value,
};
use super::reconcile_holdings::{reconcile_asset_inventory, reconcile_positions};
use super::{
    AssetInventoryReconciliationReport, ExecutionControlHandle, RuntimeReconciliationReport,
};
use crate::execution_worker::{ControlCommand, WorkerReconcileSnapshot};
use hft_core::{HftError, HftResult, OrderId, VenueId};
use rust_decimal::Decimal;
use std::collections::HashMap;
use tokio::sync::oneshot;

impl ExecutionControlHandle {
    pub async fn reconcile(
        &self,
        include_balances: bool,
    ) -> HftResult<RuntimeReconciliationReport> {
        if include_balances {
            self.engine
                .lock()
                .await
                .publish_runtime_truth_status(crate::RuntimeTruthStatus {
                    reconciliation_complete: false,
                    reconciliation_healthy: false,
                    observed_at_us: hft_core::now_micros(),
                    account_id: None,
                });
        }
        let worker_tx = self.worker_sender()?;
        let (reply_tx, reply_rx) = oneshot::channel();
        worker_tx
            .send(ControlCommand::Reconcile {
                include_balances,
                include_positions: include_balances,
                include_recent_fills: include_balances,
                reply: reply_tx,
            })
            .map_err(|_| HftError::Execution("execution worker control channel closed".into()))?;
        let worker_snapshot = self.await_reply(reply_rx, "reconciliation").await?;
        // Network I/O is complete. Compare all local owners and release reservations under
        // one guard, so a cancellation cannot appear between comparison and confirmation.
        let mut engine = self.engine.lock().await;
        let order_report = engine.reconcile_open_orders(&worker_snapshot);
        let (balance_report, asset_inventory_report, position_report, fill_report) =
            if include_balances {
                let account_view = engine.get_account_view().as_ref().clone();
                let mut candidate_account_view = account_view.clone();
                let (inventory_candidate_ready, inventory_write_error) =
                    match apply_bybit_spot_admission_backed_inventory(
                        &worker_snapshot,
                        &mut candidate_account_view,
                        hft_core::now_micros(),
                    ) {
                        Ok(true) => (true, None),
                        Ok(false) => (false, None),
                        Err(error) => (false, Some(error)),
                    };
                let portfolio_state = engine.export_portfolio_state();
                let local_account_value =
                    spot_inventory_account_value(&worker_snapshot, &candidate_account_view)
                        .unwrap_or_else(|| candidate_account_view.equity());
                let balance_report = Some(reconcile_balances(
                    &worker_snapshot,
                    local_account_value,
                    self.balance_tolerance_usd,
                ));
                let mut asset_inventory_report =
                    reconcile_asset_inventory(&worker_snapshot, &candidate_account_view);
                if let Some(error) = inventory_write_error {
                    let report = asset_inventory_report.get_or_insert_with(|| {
                        AssetInventoryReconciliationReport {
                            local_only: Vec::new(),
                            exchange_only: Vec::new(),
                            amount_mismatch: Vec::new(),
                            client_errors: Vec::new(),
                            complete: false,
                            healthy: false,
                        }
                    });
                    report.client_errors.push(error);
                    report.complete = false;
                    report.healthy = false;
                }
                if inventory_candidate_ready
                    && asset_inventory_report
                        .as_ref()
                        .is_some_and(|report| report.complete && report.healthy)
                {
                    engine.publish_account_readback(candidate_account_view)?;
                }
                let position_report =
                    reconcile_positions(&worker_snapshot, &account_view.positions);
                let fill_report = Some(reconcile_recent_fills(
                    &worker_snapshot,
                    &portfolio_state.processed_fill_ids,
                ));
                (
                    balance_report,
                    asset_inventory_report,
                    position_report,
                    fill_report,
                )
            } else {
                (None, None, None, None)
            };
        let complete = worker_snapshot.is_complete()
            && (!include_balances
                || (worker_snapshot.account_holdings_complete()
                    && worker_snapshot
                        .clients
                        .iter()
                        .all(|client| client.recent_fills.as_ref().is_some_and(Result::is_ok))))
            && balance_report
                .as_ref()
                .is_none_or(|balances| balances.complete)
            && asset_inventory_report
                .as_ref()
                .is_none_or(|inventory| inventory.complete)
            && position_report
                .as_ref()
                .is_none_or(|positions| positions.complete)
            && fill_report.as_ref().is_none_or(|fills| fills.complete);
        let mut healthy = complete
            && !order_report.has_discrepancies()
            && balance_report
                .as_ref()
                .is_none_or(|balances| balances.healthy)
            && asset_inventory_report
                .as_ref()
                .is_none_or(|inventory| inventory.healthy)
            && position_report
                .as_ref()
                .is_none_or(|positions| positions.healthy)
            && fill_report.as_ref().is_none_or(|fills| fills.healthy);

        if healthy && include_balances {
            if let Err(error) = engine.confirm_risk_readback(&worker_snapshot) {
                tracing::warn!(%error, "authoritative readback cannot release unresolved risk reservations");
                healthy = false;
            }
        }

        let report = RuntimeReconciliationReport {
            worker_snapshot,
            order_report,
            balance_report,
            asset_inventory_report,
            position_report,
            fill_report,
            complete,
            healthy,
        };
        if include_balances {
            engine.publish_runtime_truth_status(crate::RuntimeTruthStatus {
                reconciliation_complete: report.complete,
                reconciliation_healthy: report.healthy,
                observed_at_us: hft_core::now_micros(),
                account_id: report.worker_snapshot.account_id(),
            });
        }
        Ok(report)
    }

    /// Quiesce both strategy production and worker intake before taking an authoritative
    /// snapshot. Queued intents are rejected by the worker before the pause is acknowledged, and
    /// the previous active mode is restored only after a healthy report. An unhealthy or failed
    /// reconciliation therefore cannot race one more order onto the venue.
    pub async fn reconcile_guarded(
        &self,
        include_balances: bool,
    ) -> HftResult<RuntimeReconciliationReport> {
        let _operation = self.operation_gate.lock().await;
        let previous_mode = self.engine.lock().await.trading_mode();
        let was_active = matches!(
            previous_mode,
            crate::TradingMode::Normal | crate::TradingMode::Degraded
        );
        // A prior Engine pause may still have a worker command in flight. Await its
        // quiescence in every mode; only the eventual restoration depends on was_active.
        self.pause_trading_unlocked().await?;

        // The worker ACK proves its unsent rejections were enqueued, not yet applied.
        // Consume that finite prefix canonically, without running strategies, before I/O.
        self.engine.lock().await.drain_pause_readback_prefix()?;

        let report = match self.reconcile(include_balances).await {
            Ok(report) => report,
            Err(error) => {
                if let Err(pause_error) = self.pause_trading_unlocked().await {
                    return Err(HftError::Execution(format!(
                        "authoritative reconciliation failed ({error}); execution pause also failed ({pause_error})"
                    )));
                }
                return Err(error);
            }
        };

        if report.healthy && was_active {
            self.resume_trading_unlocked(previous_mode).await?;
        } else if !report.healthy {
            self.pause_trading_unlocked().await?;
        }
        Ok(report)
    }

    /// Returns a venue-authoritative account snapshot without mutating local portfolio state.
    /// This is intentionally separate from the periodic hot-path reconciliation because fetching
    /// paginated fill history can be expensive.
    pub async fn inspect_account(&self) -> HftResult<WorkerReconcileSnapshot> {
        let worker_tx = self.worker_sender()?;
        let (reply_tx, reply_rx) = oneshot::channel();
        worker_tx
            .send(ControlCommand::Reconcile {
                include_balances: true,
                include_positions: true,
                include_recent_fills: true,
                reply: reply_tx,
            })
            .map_err(|_| HftError::Execution("execution worker control channel closed".into()))?;
        self.await_reply(reply_rx, "account inspection").await
    }

    /// Initialize a pristine in-memory portfolio from a complete venue snapshot.
    ///
    /// This is only valid before live intake starts. Existing local state or exchange-open orders
    /// are never overwritten, so recovery still requires an explicit persisted OMS/portfolio state.
    pub async fn bootstrap_pristine_account(
        &self,
        snapshot: &WorkerReconcileSnapshot,
    ) -> HftResult<bool> {
        // This bootstrap exists for the Polymarket migration only. Applying an exchange
        // snapshot as a generic source of truth can hide a missing persisted Monday ledger on
        // venues whose balances/positions have different accounting semantics.
        let [client] = snapshot.clients.as_slice() else {
            return Ok(false);
        };
        if client.venue != Some(VenueId::POLYMARKET) {
            return Ok(false);
        }
        if !snapshot.is_complete() {
            return Err(HftError::Execution(
                "authoritative account bootstrap requires a complete venue snapshot".to_string(),
            ));
        }
        if snapshot.clients.iter().any(|client| {
            client
                .open_orders
                .as_ref()
                .is_ok_and(|orders| !orders.is_empty())
        }) {
            return Err(HftError::Execution(
                "authoritative account bootstrap refuses exchange-open orders; restore Monday OMS state or cancel them explicitly"
                    .to_string(),
            ));
        }

        let mut cash_balance = Decimal::ZERO;
        let mut positions = std::collections::HashMap::new();
        let mut baseline_processed_fill_ids =
            std::collections::HashMap::<OrderId, std::collections::HashSet<String>>::new();
        let mut baseline_recent_accounting_event_ids = Vec::new();
        let mut baseline_order_meta = HashMap::new();
        let mut saw_balances = false;
        for client in &snapshot.clients {
            let balances = client.balances.as_ref().ok_or_else(|| {
                HftError::Execution(format!(
                    "execution client {} did not provide balances for account bootstrap",
                    client.client_index
                ))
            })?;
            let balances = balances.as_ref().map_err(|error| {
                HftError::Execution(format!(
                    "execution client {} balance bootstrap failed: {error}",
                    client.client_index
                ))
            })?;
            saw_balances = true;
            cash_balance += balances
                .iter()
                .filter(|balance| {
                    matches!(
                        balance.asset.to_ascii_uppercase().as_str(),
                        "USD" | "USDC" | "USDC.E" | "USDT" | "PUSD"
                    )
                })
                .map(|balance| balance.total)
                .sum::<Decimal>();

            let client_positions = client.positions.as_ref().ok_or_else(|| {
                HftError::Execution(format!(
                    "execution client {} did not provide positions for Polymarket account bootstrap",
                    client.client_index
                ))
            })?;
            for position in client_positions.as_ref().map_err(|error| {
                HftError::Execution(format!(
                    "execution client {} position bootstrap failed: {error}",
                    client.client_index
                ))
            })? {
                if positions
                    .insert(position.symbol.clone(), position.clone())
                    .is_some()
                {
                    return Err(HftError::Execution(format!(
                        "account bootstrap found duplicate position identity {} across execution clients",
                        position.symbol.as_str()
                    )));
                }
            }

            let recent_fills = client.recent_fills.as_ref().ok_or_else(|| {
                HftError::Execution(format!(
                    "execution client {} did not provide recent fills for account bootstrap",
                    client.client_index
                ))
            })?;
            for fill in recent_fills.as_ref().map_err(|error| {
                HftError::Execution(format!(
                    "execution client {} recent-fill bootstrap failed: {error}",
                    client.client_index
                ))
            })? {
                if fill.fill_id.is_empty() {
                    return Err(HftError::Execution(format!(
                        "execution client {} returned a recent fill without fill_id",
                        client.client_index
                    )));
                }
                let metadata = (fill.symbol.clone(), fill.side);
                if baseline_order_meta
                    .insert(fill.order_id.clone(), metadata.clone())
                    .is_some_and(|previous| previous != metadata)
                {
                    return Err(HftError::Execution(
                        "account bootstrap found conflicting historical order identity".into(),
                    ));
                }
                let inserted = baseline_processed_fill_ids
                    .entry(fill.order_id.clone())
                    .or_default()
                    .insert(fill.fill_id.clone());
                if !inserted {
                    return Err(HftError::Execution(format!(
                        "account bootstrap found duplicate recent fill {}:{}",
                        fill.order_id.0, fill.fill_id
                    )));
                }
                baseline_recent_accounting_event_ids
                    .push((fill.order_id.clone(), format!("fill:{}", fill.fill_id)));
            }
        }
        if !saw_balances {
            return Err(HftError::Execution(
                "account bootstrap received no balance snapshots".to_string(),
            ));
        }

        let mut engine = self.engine.lock().await;
        // A fresh private stream can already contain connection/synchronization markers.
        // Apply reports canonically before checking for execution history; never drop them.
        let limit = engine
            .execution_queues
            .as_ref()
            .map_or(0, |queues| queues.pristine_bootstrap_report_limit());
        let mut processed = 0;
        while engine
            .execution_queues
            .as_ref()
            .is_some_and(|queues| queues.has_pending_events())
        {
            if processed >= limit {
                return Ok(false);
            }
            let batch = engine.drain_execution_reports()? as usize;
            if batch == 0 {
                return Ok(false);
            }
            processed = processed.saturating_add(batch);
        }
        let current = engine.export_portfolio_state();
        let oms = engine.export_oms_checkpoint();
        let pristine = engine.risk_reservations.is_pristine()
            && !engine.reconciliation_halted()
            && engine.trading_mode() != crate::TradingMode::Emergency
            && engine.order_submit_ts.is_empty()
            && engine.order_account_map.is_empty()
            && engine
                .execution_queues
                .as_ref()
                .is_none_or(|queues| !queues.has_sent_intents())
            && current.account_view.cash_balance == Decimal::ZERO
            && current.account_view.positions.is_empty()
            && current.account_view.realized_pnl == Decimal::ZERO
            && current.account_view.unrealized_pnl == Decimal::ZERO
            && current.account_view.high_water_mark == Decimal::ZERO
            && current.account_view.drawdown_pct == 0.0
            && current.account_view.max_drawdown_pct == 0.0
            && current.total_fees == Decimal::ZERO
            && current.order_meta.is_empty()
            && current.processed_fill_ids.is_empty()
            && current.processed_fee_ids.is_empty()
            && current.recent_accounting_event_ids.is_empty()
            && current.reconciliation_exceptions.is_empty()
            && oms.orders.is_empty()
            && oms.notional_contracts.is_empty()
            && oms.reconciliation_exceptions.is_empty();
        if !pristine {
            return Ok(false);
        }

        let unrealized_pnl = positions
            .values()
            .map(|position| position.unrealized_pnl)
            .sum::<Decimal>();
        let mut account_view = ports::AccountView {
            account_id: None,
            tokenized_securities_attestations: Default::default(),
            asset_inventory: Default::default(),
            cash_balance,
            positions,
            unrealized_pnl,
            realized_pnl: Decimal::ZERO,
            high_water_mark: Decimal::ZERO,
            drawdown_pct: 0.0,
            max_drawdown_pct: 0.0,
            session_start_us: hft_core::now_micros(),
        };
        account_view.high_water_mark = account_view.equity();
        engine.import_portfolio_state(ports::PortfolioState {
            account_view,
            total_fees: Decimal::ZERO,
            order_meta: baseline_order_meta,
            market_prices: current.market_prices,
            processed_fill_ids: baseline_processed_fill_ids,
            processed_fee_ids: HashMap::new(),
            recent_accounting_event_ids: baseline_recent_accounting_event_ids,
            reconciliation_exceptions: Vec::new(),
            canonical_state_digest: None,
        })?;
        // The same guarded pristine check proves there was no queued or submitted risk to lose.
        // Import remains paused until the subsequent complete independent readback succeeds.
        engine.import_risk_reservations(crate::RiskReservationCheckpoint::default())?;
        Ok(true)
    }
}
