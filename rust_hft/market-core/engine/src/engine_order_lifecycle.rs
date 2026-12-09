use crate::execution_worker;
use crate::telemetry::TelemetryEventRecord;
use crate::{Engine, LedgerAction, OMS_MAX_RETAINED_TERMINAL_ORDERS};
use hft_core::{now_micros, HftError, Symbol, Timestamp};
use ports::ExecutionEvent;
use std::sync::atomic::Ordering;
use tracing::{debug, warn};

impl Engine {
    pub(crate) fn dispatch_strategy_cancel_requests(
        &mut self,
        strategy_idx: usize,
        order_ids: Vec<hft_core::OrderId>,
    ) {
        if order_ids.is_empty() {
            return;
        }
        let Some(sender) = &self.execution_control_sender else {
            debug!(
                count = order_ids.len(),
                "strategy requested order cancellations without an execution control sender"
            );
            return;
        };
        let strategy_id = self
            .strategy_instance_ids
            .get(strategy_idx)
            .map(String::as_str)
            .unwrap_or("unknown");
        let default_venue = self.strategy_venue_mapping.get(strategy_id).copied();
        let default_account = self.strategy_account_mapping.get(strategy_id).cloned();
        let targets: Vec<execution_worker::CancelTarget> = order_ids
            .into_iter()
            .map(|order_id| {
                let ledger_order = self.account_ledger.order_by_id(&order_id);
                let symbol = ledger_order
                    .map(|order| order.symbol.clone())
                    .unwrap_or_else(|| Symbol::new(""));
                let venue = ledger_order.and_then(|order| order.venue).or(default_venue);
                let account_id = ledger_order
                    .and_then(|order| order.account_id.clone())
                    .or_else(|| default_account.clone());
                execution_worker::CancelTarget {
                    order_id,
                    symbol,
                    venue,
                    account_id,
                }
            })
            .collect();
        let cancel_ids: Vec<hft_core::OrderId> =
            targets.iter().map(|t| t.order_id.clone()).collect();
        let (reply, _) = tokio::sync::oneshot::channel();
        if sender
            .send(execution_worker::ControlCommand::CancelOrders {
                targets,
                scope: execution_worker::CancelScope::Explicit,
                reply,
            })
            .is_err()
        {
            warn!("execution worker control queue is closed while dispatching strategy cancels");
        } else {
            let timestamp_us = now_micros();
            for order_id in cancel_ids {
                if self
                    .account_ledger
                    .order_by_id(&order_id)
                    .is_some_and(|order| order.state.is_open())
                {
                    let _ = self.account_ledger.apply(LedgerAction::RequestCancel {
                        order_id,
                        timestamp_us,
                    });
                }
            }
        }
    }

    pub(crate) fn quarantine_execution_event(
        &mut self,
        event: &ExecutionEvent,
        order_id: &hft_core::OrderId,
        reason: String,
    ) -> Result<(), HftError> {
        self.latch_reconciliation_halt();
        self.account_ledger.record_reconciliation_exception(
            Some(order_id.clone()),
            reason,
            Some(event.clone()),
        );
        Ok(())
    }

    /// Commits an incoming `OrderNew` report into `AccountLedger` (`AckOrder` or
    /// `ObserveExternalOrder`). Returns `Ok(false)` when quarantined for missing account identity.
    pub(crate) fn apply_order_new_event(
        &mut self,
        event: &ExecutionEvent,
    ) -> Result<bool, HftError> {
        let ExecutionEvent::OrderNew {
            order_id,
            client_order_id,
            symbol,
            side,
            quantity,
            timestamp,
            venue,
            strategy_id,
            account_id: event_account_id,
            requested_price,
            ..
        } = event
        else {
            return Ok(true);
        };

        let bound_account = self
            .account_ledger
            .order_by_id(order_id)
            .and_then(|ord| ord.account_id.clone());
        let resolved_account = match (event_account_id.clone(), bound_account) {
            (Some(ev_acct), Some(bound_acct)) if ev_acct != bound_acct => {
                self.latch_reconciliation_halt();
                return Err(HftError::Execution(format!(
                    "order {} changed canonical account identity from {} to {}",
                    order_id.0, bound_acct.0, ev_acct.0
                )));
            }
            (Some(acct), _) | (None, Some(acct)) => acct,
            (None, None) => {
                self.quarantine_execution_event(
                    event,
                    order_id,
                    "OrderNew lacks a canonical account identity".into(),
                )?;
                return Ok(false);
            }
        };

        let existing_by_id = self.account_ledger.order_by_id(order_id);
        let existing_by_client = client_order_id
            .as_deref()
            .and_then(|cid| self.account_ledger.order_by_client(cid));
        if let Some(existing) = existing_by_id.filter(|ord| ord.state.is_terminal()) {
            let same_payload = existing.client_order_id_opt() == client_order_id.as_deref()
                && existing.account_id.as_ref() == Some(&resolved_account)
                && existing.symbol == *symbol
                && existing.side == *side
                && existing.original_qty == *quantity
                && existing.venue == *venue
                && existing.strategy_id == *strategy_id;
            if !same_payload {
                self.latch_reconciliation_halt();
                return Err(HftError::Execution(format!(
                    "conflicting OrderNew for terminal order {}",
                    order_id.0
                )));
            }
        } else if existing_by_id.is_some() || existing_by_client.is_some() {
            if let Err(err) = self.account_ledger.apply(LedgerAction::AckOrder {
                order_id: order_id.clone(),
                client_order_id: client_order_id.clone(),
                account_id: Some(resolved_account),
                venue: *venue,
                symbol: symbol.clone(),
                side: *side,
                quantity: *quantity,
                requested_price: *requested_price,
                strategy_id: strategy_id.clone(),
                is_venue_ack: false,
                timestamp_us: *timestamp,
            }) {
                self.latch_reconciliation_halt();
                return Err(HftError::Risk(err.to_string()));
            }
        } else if let Err(err) = self
            .account_ledger
            .apply(LedgerAction::ObserveExternalOrder {
                order_id: order_id.clone(),
                client_order_id: client_order_id.clone(),
                account_id: Some(resolved_account),
                venue: *venue,
                symbol: symbol.clone(),
                side: *side,
                quantity: *quantity,
                requested_price: *requested_price,
                strategy_id: strategy_id.clone(),
                timestamp_us: *timestamp,
            })
        {
            self.latch_reconciliation_halt();
            return Err(HftError::Execution(err.to_string()));
        }

        self.stats.orders_submitted = self.stats.orders_submitted.saturating_add(1);
        self.telemetry
            .counters
            .orders_submitted
            .fetch_add(1, Ordering::Relaxed);
        if let Some(tx) = &mut self.telemetry_event_tx {
            tx.try_push(TelemetryEventRecord::OrderSubmitted {
                timestamp_us: *timestamp,
                order_id: order_id.0.clone(),
                symbol: symbol.as_str().to_string(),
                venue: venue.map(|v| v.to_string()),
                strategy_id: strategy_id.clone(),
                side: format!("{side:?}"),
                quantity: quantity.0.to_string(),
                price: requested_price.map(|p| p.0.to_string()),
            });
        }
        self.order_submit_ts.insert(order_id.clone(), *timestamp);
        Ok(true)
    }

    /// Records an unapproved venue modification against `AccountLedger`.
    ///
    /// Returns `Ok(true)` when the modification mutated live open order exposure in
    /// `AccountLedger` (caller may forward to risk/strategy consumers), or `Ok(false)` when
    /// the event was structurally invalid (e.g., terminal order, `new_qty < filled_qty`, or
    /// non-positive price/qty) and quarantined without mutation (caller must return early
    /// without broadcasting).
    pub(crate) fn apply_unapproved_modification(
        &mut self,
        event: &ExecutionEvent,
        order_id: &hft_core::OrderId,
        new_quantity: Option<hft_core::Quantity>,
        new_price: Option<hft_core::Price>,
        timestamp: Timestamp,
        reason: String,
    ) -> Result<bool, HftError> {
        if self
            .account_ledger
            .record_unapproved_venue_modification(
                order_id,
                new_quantity,
                new_price,
                timestamp,
                reason.clone(),
                Some(event.clone()),
            )
            .is_err()
        {
            self.quarantine_execution_event(event, order_id, reason)?;
            return Ok(false);
        }
        self.latch_reconciliation_halt();
        Ok(true)
    }

    pub(crate) fn prune_ledger_terminal_orders(&mut self) {
        if self.account_ledger.terminal_order_count() > OMS_MAX_RETAINED_TERMINAL_ORDERS {
            let pruned = self
                .account_ledger
                .prune_terminal_orders_returning_ids(OMS_MAX_RETAINED_TERMINAL_ORDERS);
            for oid in pruned {
                self.order_submit_ts.remove(&oid);
            }
        }
    }
}
