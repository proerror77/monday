use crate::execution_worker;
use crate::telemetry::TelemetryEventRecord;
use crate::Engine;
use hft_core::{HftError, Symbol};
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
                let oms_order = self
                    .order_manager
                    .as_ref()
                    .and_then(|om| om.order_risk_view(&order_id));
                let symbol = oms_order
                    .as_ref()
                    .map(|order| order.symbol.clone())
                    .unwrap_or_else(|| Symbol::new(""));
                let venue = oms_order
                    .as_ref()
                    .and_then(|order| order.venue)
                    .or(default_venue);
                let account_id = oms_order
                    .as_ref()
                    .and_then(|order| order.account_id.cloned())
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
            self.risk_reservations.mark_cancel_requested(&cancel_ids);
        }
    }

    pub(crate) fn quarantine_execution_event(
        &mut self,
        event: &ExecutionEvent,
        order_id: &hft_core::OrderId,
        reason: String,
    ) -> Result<(), HftError> {
        self.latch_reconciliation_halt();
        if let Some(manager) = &mut self.order_manager {
            let mut checkpoint = manager.export_checkpoint();
            checkpoint
                .reconciliation_exceptions
                .push(ports::ReconciliationException {
                    order_id: Some(order_id.clone()),
                    reason,
                    event: Some(event.clone()),
                });
            manager
                .import_checkpoint(checkpoint)
                .map_err(HftError::Execution)?;
        }
        Ok(())
    }

    pub(crate) fn register_order_new_event(
        &mut self,
        event: &ExecutionEvent,
    ) -> Result<bool, HftError> {
        if let ExecutionEvent::OrderNew {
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
        {
            let mapped_account_id = self.order_account_map.get(order_id).cloned();
            let account_id = match (event_account_id.clone(), mapped_account_id) {
                (Some(event_account_id), Some(mapped_account_id))
                    if event_account_id != mapped_account_id =>
                {
                    return Err(HftError::Execution(format!(
                        "order {} changed canonical account identity from {} to {}",
                        order_id.0, mapped_account_id.0, event_account_id.0
                    )));
                }
                (Some(account_id), _) | (None, Some(account_id)) => account_id,
                (None, None) => {
                    self.quarantine_execution_event(
                        event,
                        order_id,
                        "OrderNew lacks a canonical account identity".into(),
                    )?;
                    return Ok(false);
                }
            };
            // 註冊到 OMS 與 Portfolio（供後續 Fill 計算倉位/PnL）
            let oms_targeted_rollback = self
                .order_manager
                .as_ref()
                .is_some_and(|om| om.supports_targeted_rollback());
            let prior_oms_order_limit = if oms_targeted_rollback {
                self.order_manager
                    .as_ref()
                    .and_then(|om| om.order_risk_view(order_id).map(|v| v.limit_price))
            } else {
                None
            };
            let oms_registration_checkpoint = if oms_targeted_rollback {
                None
            } else {
                self.order_manager.as_ref().map(|om| om.export_checkpoint())
            };
            if let Some(om) = &mut self.order_manager {
                let accepted = om.register_order(ports::RegisterOrderParams {
                    order_id: order_id.clone(),
                    client_order_id: client_order_id.clone(),
                    account_id: Some(account_id.clone()),
                    symbol: symbol.clone(),
                    side: *side,
                    qty: *quantity,
                    venue: *venue,
                    strategy_id: Some(strategy_id.clone()),
                });
                if !accepted {
                    return Err(HftError::Execution(format!(
                        "canonical OMS refused OrderNew registration for {}",
                        order_id.0
                    )));
                }
                if let Some(limit_price) = requested_price {
                    if !om.set_limit_price(order_id, *limit_price) {
                        return Err(HftError::Execution(format!(
                            "canonical OMS refused OrderNew limit price for {}",
                            order_id.0
                        )));
                    }
                }
            }
            self.order_account_map.insert(order_id.clone(), account_id);
            if let Some(pm) = &mut self.portfolio_manager {
                if !pm.register_order(order_id.clone(), symbol.clone(), *side) {
                    if let Some(om) = &mut self.order_manager {
                        if oms_targeted_rollback {
                            let existed_before = prior_oms_order_limit.is_some();
                            let prev_limit = prior_oms_order_limit.flatten();
                            let _ = om.rollback_order_registration(
                                order_id,
                                prev_limit,
                                existed_before,
                            );
                        } else if let Some(checkpoint) = oms_registration_checkpoint {
                            let _ = om.import_checkpoint(checkpoint);
                        }
                    }
                    self.order_account_map.remove(order_id);
                    return Err(HftError::Execution(format!(
                        "canonical Portfolio refused OrderNew registration for {}",
                        order_id.0
                    )));
                }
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
            debug!(
                order_id = %order_id.0,
                sym = %symbol.as_str(),
                side = ?side,
                qty = %quantity.0,
                "已註冊新訂單到 OMS/Portfolio"
            );
        }
        Ok(true)
    }
}
