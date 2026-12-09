use crate::execution_queues;
use crate::{Engine, OMS_MAX_RETAINED_TERMINAL_ORDERS};
use hft_core::{now_micros, HftError, LatencyCaptureBoundary, Timestamp};
use ports::ExecutionEvent;
use rust_decimal::Decimal;
use tracing::{debug, error, info, warn};

impl Engine {
    pub(crate) fn execution_event_timestamp(event: &ExecutionEvent) -> Timestamp {
        match event {
            ExecutionEvent::OrderNew { timestamp, .. }
            | ExecutionEvent::OrderAck { timestamp, .. }
            | ExecutionEvent::Fill { timestamp, .. }
            | ExecutionEvent::FeeCharged { timestamp, .. }
            | ExecutionEvent::OrderReject { timestamp, .. }
            | ExecutionEvent::OrderCompleted { timestamp, .. }
            | ExecutionEvent::OrderCanceled { timestamp, .. }
            | ExecutionEvent::OrderModified { timestamp, .. }
            | ExecutionEvent::BalanceUpdate { timestamp, .. } => *timestamp,
            ExecutionEvent::OrderLifecycleTiming { observed_at, .. } => *observed_at,
            _ => now_micros(),
        }
    }

    pub(crate) fn latch_reconciliation_halt(&mut self) {
        self.reconciliation_halt = true;
        self.risk_reservations.require_recovery();
        self.pause_trading();
    }

    pub(crate) fn receive_latency_anchor(
        capture_boundary: LatencyCaptureBoundary,
        received_at: Timestamp,
    ) -> Option<Timestamp> {
        capture_boundary
            .is_receive_latency_cohort()
            .then_some(received_at)
    }

    /// 處理單個執行事件
    pub(crate) fn handle_execution_event(
        &mut self,
        event: &ExecutionEvent,
    ) -> Result<(), HftError> {
        self.handle_execution_report(
            event,
            execution_queues::ExecutionReportOrigin::PrivateOrUnknown,
        )
    }

    pub(crate) fn handle_execution_report(
        &mut self,
        event: &ExecutionEvent,
        origin: execution_queues::ExecutionReportOrigin,
    ) -> Result<(), HftError> {
        let admitted_inflight = matches!(event,
            ExecutionEvent::OrderNew { client_order_id: Some(client_id), .. }
                if self.risk_reservations.has_queued_client(client_id));
        if self.reconciliation_halt
            && matches!(event, ExecutionEvent::OrderNew { .. })
            && !admitted_inflight
        {
            return Err(HftError::Execution(
                "canonical execution state is halted pending independent reconciliation; new orders are blocked"
                    .to_string(),
            ));
        }
        debug!("處理執行事件: {:?}", event);
        let accounting_key = match event {
            ExecutionEvent::Fill {
                order_id, fill_id, ..
            } if !fill_id.is_empty() => Some((order_id.clone(), format!("fill:{fill_id}"))),
            ExecutionEvent::FeeCharged {
                order_id, fill_id, ..
            } if !fill_id.is_empty() => Some((order_id.clone(), format!("fee:{fill_id}"))),
            _ => None,
        };
        if accounting_key
            .as_ref()
            .is_some_and(|key| self.applied_accounting_event_ids.contains(key))
        {
            debug!("忽略重放的成交/費用會計事件: {:?}", event);
            return Ok(());
        }
        if let Err(error) = self.risk_reservations.validate_new(event) {
            self.latch_reconciliation_halt();
            return Err(error);
        }
        let queued_rejection = origin == execution_queues::ExecutionReportOrigin::UnsubmittedIntent
            && matches!(event, ExecutionEvent::OrderReject { .. });
        let has_order = match event {
            ExecutionEvent::OrderReject { order_id, .. } => self
                .order_manager
                .as_ref()
                .is_some_and(|manager| manager.order_risk_view(order_id).is_some()),
            _ => false,
        };
        if let ExecutionEvent::OrderReject { order_id, .. } = event {
            if !queued_rejection
                && has_order
                && self.risk_reservations.has_queued_client(&order_id.0)
            {
                // The legacy reject payload has no namespace discriminator. Preserve both
                // owners until independent evidence identifies which order was rejected.
                return self.quarantine_execution_event(
                    event,
                    order_id,
                    "rejection identity matches both a queued client and a canonical venue order"
                        .into(),
                );
            }
        }
        // 0. 先處理 OrderNew：註冊訂單元資料（供 Portfolio/OMS 使用）
        if !self.register_order_new_event(event)? {
            return Ok(());
        }

        // Validate against the canonical quantities before applying the venue's modification.
        // The reported state is still applied to OMS, then any unapproved increase latches intake.
        let modification_risk_error = if let ExecutionEvent::OrderModified {
            order_id,
            new_quantity,
            new_price,
            ..
        } = event
        {
            self.order_manager
                .as_ref()
                .and_then(|manager| manager.order_risk_view(order_id))
                .ok_or_else(|| {
                    HftError::Risk("modified order lacks canonical admission identity".into())
                })
                .and_then(|order| {
                    self.risk_reservations
                        .validate_replace(order, *new_quantity, *new_price)
                })
                .err()
        } else {
            None
        };
        let accounting_order_id = match event {
            ExecutionEvent::Fill { order_id, .. } | ExecutionEvent::FeeCharged { order_id, .. } => {
                Some(order_id)
            }
            _ => None,
        };
        let accounting_event = accounting_order_id.is_some();
        let oms_targeted_rollback = accounting_event
            && self
                .order_manager
                .as_ref()
                .is_some_and(|om| om.supports_targeted_rollback());
        let oms_targeted_snapshot = if oms_targeted_rollback {
            accounting_order_id.and_then(|oid| {
                self.order_manager
                    .as_ref()
                    .and_then(|om| om.snapshot_order_for_rollback(oid))
            })
        } else {
            None
        };
        let oms_checkpoint = if accounting_event && !oms_targeted_rollback {
            self.order_manager.as_ref().map(|om| om.export_checkpoint())
        } else {
            None
        };
        let oms_exception_count = self
            .order_manager
            .as_ref()
            .map(|om| om.reconciliation_exception_count())
            .unwrap_or_default();
        let portfolio_atomic_validation = accounting_event
            && self
                .portfolio_manager
                .as_ref()
                .is_some_and(|pm| pm.supports_atomic_accounting_validation());
        let portfolio_checkpoint = if accounting_event && !portfolio_atomic_validation {
            self.portfolio_manager.as_ref().map(|pm| pm.export_state())
        } else {
            None
        };
        let portfolio_exception_count = if let Some(state) = portfolio_checkpoint.as_ref() {
            state.reconciliation_exceptions.len()
        } else {
            self.portfolio_manager
                .as_ref()
                .map(|pm| pm.reconciliation_exception_count())
                .unwrap_or_default()
        };

        // 1. 更新 OMS 狀態機
        // A rejected queued intent was never submitted. It has no OMS order to mutate.
        let order_update = if queued_rejection {
            None
        } else {
            self.order_manager
                .as_mut()
                .and_then(|om| om.on_execution_event(event))
        };
        if accounting_event
            && self
                .order_manager
                .as_ref()
                .is_some_and(|om| om.reconciliation_exception_count() > oms_exception_count)
        {
            if let Some(om) = &mut self.order_manager {
                if let (Some(oid), Some((rec, contract))) =
                    (accounting_order_id, oms_targeted_snapshot)
                {
                    if !om.restore_order_from_rollback(oid, rec, contract) {
                        error!("canonical OMS targeted rollback failed");
                    }
                } else if let Some(mut checkpoint) = oms_checkpoint {
                    let evidence = om.export_checkpoint().reconciliation_exceptions;
                    checkpoint
                        .reconciliation_exceptions
                        .extend(evidence.into_iter().skip(oms_exception_count));
                    if let Err(reason) = om.import_checkpoint(checkpoint) {
                        error!("canonical OMS rollback failed: {}", reason);
                    }
                }
            }
            self.latch_reconciliation_halt();
            return Err(HftError::Execution(
                "canonical OMS retained an execution event for reconciliation; portfolio was not updated"
                    .to_string(),
            ));
        }
        if !accounting_event
            && self
                .order_manager
                .as_ref()
                .is_some_and(|om| om.reconciliation_exception_count() > oms_exception_count)
        {
            // Quarantined reports are evidence, not accepted lifecycle notifications.
            // Return only from this event; the bounded batch still applies later valid fills.
            self.latch_reconciliation_halt();
            return Ok(());
        }
        // An unsent rejection has no submitted order to mutate in either canonical owner.
        let prev_realized_pnl = self
            .portfolio_manager
            .as_ref()
            .filter(|_| !queued_rejection)
            .map(|pm| pm.reader().load().realized_pnl);
        if let Some(pm) = self
            .portfolio_manager
            .as_mut()
            .filter(|_| !queued_rejection)
        {
            pm.on_execution_event(event);
            let portfolio_had_exception = if !accounting_event {
                false
            } else if portfolio_atomic_validation {
                pm.reconciliation_exception_count() > portfolio_exception_count
            } else {
                pm.export_state().reconciliation_exceptions.len() > portfolio_exception_count
            };
            if portfolio_had_exception {
                if let Some(om) = &mut self.order_manager {
                    if let (Some(oid), Some((rec, contract))) =
                        (accounting_order_id, oms_targeted_snapshot)
                    {
                        if !om.restore_order_from_rollback(oid, rec, contract) {
                            error!("canonical OMS targeted rollback failed");
                        }
                    } else if let Some(mut checkpoint) = oms_checkpoint {
                        let evidence = om.export_checkpoint().reconciliation_exceptions;
                        checkpoint
                            .reconciliation_exceptions
                            .extend(evidence.into_iter().skip(oms_exception_count));
                        if let Err(reason) = om.import_checkpoint(checkpoint) {
                            error!("canonical OMS rollback failed: {}", reason);
                        }
                    }
                }
                if let Some(mut checkpoint) = portfolio_checkpoint {
                    let evidence = pm.export_state().reconciliation_exceptions;
                    checkpoint
                        .reconciliation_exceptions
                        .extend(evidence.into_iter().skip(portfolio_exception_count));
                    // The evidence append changes the trusted checkpoint
                    // material; the canonical Portfolio recomputes its digest
                    // on the next export after this verified restore.
                    checkpoint.canonical_state_digest = None;
                    if let Err(reason) = pm.try_import_state(checkpoint) {
                        error!("canonical Portfolio rollback failed: {}", reason);
                    }
                }
                self.latch_reconciliation_halt();
                return Err(HftError::Execution(
                    "canonical portfolio retained an execution event for reconciliation; OMS was rolled back"
                        .to_string(),
                ));
            }
        }

        if let Some(error) = modification_risk_error {
            warn!(%error, "venue order modification exceeded its admitted risk; reconciliation required");
            if let ExecutionEvent::OrderModified { order_id, .. } = event {
                self.quarantine_execution_event(event, order_id, error.to_string())?;
            }
        } else if self
            .order_manager
            .as_ref()
            .is_some_and(|manager| manager.reconciliation_exception_count() > oms_exception_count)
        {
            self.latch_reconciliation_halt();
        }

        // Downstream lifecycle effects become visible only after Portfolio
        // acceptance. This keeps a rejected/rolled-back fill from emitting a
        // false completion, metric, or broadcast.
        let risk_order_id = match event {
            ExecutionEvent::OrderNew { order_id, .. }
            | ExecutionEvent::Fill { order_id, .. }
            | ExecutionEvent::OrderReject { order_id, .. }
            | ExecutionEvent::OrderCanceled { order_id, .. }
            | ExecutionEvent::OrderModified { order_id, .. } => Some(order_id),
            _ => None,
        };
        let risk_order = risk_order_id.and_then(|id| {
            self.order_manager
                .as_ref()
                .and_then(|manager| manager.order_risk_view(id))
        });
        self.risk_reservations.observe(
            event,
            risk_order,
            &self.final_cancel_venues,
            queued_rejection,
        );
        if !self.risk_reservations.is_ready() {
            self.pause_trading();
        }
        if matches!(
            event,
            ExecutionEvent::OrderCanceled { .. }
                | ExecutionEvent::OrderReject { .. }
                | ExecutionEvent::Fill { .. }
        ) {
            let pruned = self.order_manager.as_mut().map_or_else(Vec::new, |om| {
                if om.terminal_order_count() > OMS_MAX_RETAINED_TERMINAL_ORDERS {
                    let reservations = &self.risk_reservations;
                    om.prune_terminal_orders_excluding(OMS_MAX_RETAINED_TERMINAL_ORDERS, &|id| {
                        reservations.tracks_order(id)
                    })
                } else {
                    Vec::new()
                }
            });
            for oid in pruned {
                self.order_submit_ts.remove(&oid);
                self.order_account_map.remove(&oid);
            }
        }
        let completed_event = order_update.and_then(|order_update| {
            debug!("訂單狀態更新: {:?}", order_update);
            (order_update.status == ports::OrderStatus::Filled
                && order_update.previous_status != ports::OrderStatus::Filled)
                .then(|| {
                    info!(
                        "生成 OrderCompleted 事件: order_id={}, final_price={:?}, total_filled={}",
                        order_update.order_id.0, order_update.avg_price, order_update.cum_qty.0
                    );
                    ExecutionEvent::OrderCompleted {
                        order_id: order_update.order_id,
                        final_price: order_update.avg_price.unwrap_or(hft_core::Price::zero()),
                        total_filled: order_update.cum_qty,
                        #[expect(
                            clippy::disallowed_methods,
                            reason = "engine OrderCompleted event wall-clock boundary"
                        )]
                        timestamp: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_micros() as u64,
                    }
                })
        });

        self.record_execution_event_telemetry(event);

        if queued_rejection {
            if let ExecutionEvent::OrderReject {
                order_id,
                reason,
                timestamp,
            } = event
            {
                if let Some(risk_manager) = &mut self.risk_manager {
                    risk_manager.on_unsent_intent_rejection(reason, *timestamp);
                }
                for strategy in &mut self.strategies {
                    strategy.observe_unsent_intent_rejection(&order_id.0);
                }
            }
            // The public venue event stream uses OrderId, never an unsent client ID.
            return Ok(());
        }
        let _ = self.broadcasters.exec_event_tx.send(event.clone());

        // Commit the event deduplication key only after OMS and Portfolio have
        // both accepted the event. A retained reconciliation event can then
        // be retried after the authoritative state is repaired.
        if let Some(key) = accounting_key {
            self.applied_accounting_event_ids.insert(key);
        }

        // 4. 通知風控管理器
        let account = self.portfolio_manager.as_ref().map_or_else(
            || self.get_account_view(),
            |portfolio| portfolio.reader().load(),
        );
        if let Some(risk_manager) = &mut self.risk_manager {
            risk_manager.on_execution_event(event);
            if matches!(
                event,
                ExecutionEvent::Fill { .. }
                    | ExecutionEvent::FeeCharged { .. }
                    | ExecutionEvent::BalanceUpdate { .. }
            ) {
                let realized_pnl_delta =
                    prev_realized_pnl.map_or(Decimal::ZERO, |prev| account.realized_pnl - prev);
                let event_ts = Self::execution_event_timestamp(event);
                risk_manager.on_account_update(&account, realized_pnl_delta, event_ts);
            }
        }

        // 5. 讀取並打印最新 AccountView（驗證閉環）
        if let Some(pm) = &self.portfolio_manager {
            let av = pm.reader().load();
            debug!(
                cash = %av.cash_balance,
                pos_count = av.positions.len(),
                unrealized = %av.unrealized_pnl,
                realized = %av.realized_pnl,
                "AccountView 已更新"
            );
        }

        let mut strategy_cancels: Vec<(usize, Vec<hft_core::OrderId>)> = Vec::new();
        for (strategy_idx, strategy) in self.strategies.iter_mut().enumerate() {
            strategy.observe_execution_state(event, &account);
            let cancels = strategy.drain_cancel_requests();
            if !cancels.is_empty() {
                strategy_cancels.push((strategy_idx, cancels));
            }
        }
        for (strategy_idx, cancels) in strategy_cancels {
            self.dispatch_strategy_cancel_requests(strategy_idx, cancels);
        }

        // Emit synthesized OrderCompleted strictly AFTER the triggering Fill has been broadcast
        // and observed by attribution, risk, and strategy consumers.
        if let Some(completed_event) = completed_event {
            self.handle_execution_event(&completed_event)?;
        }

        Ok(())
    }
}
