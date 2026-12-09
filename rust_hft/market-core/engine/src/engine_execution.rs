use crate::execution_queues;
use crate::{
    Engine, LedgerAction, LedgerOrderState, LedgerTransition, LedgerTransitionKind, RejectionOrigin,
};
use hft_core::{now_micros, HftError, LatencyCaptureBoundary, Timestamp};
use ports::{ExecutionEvent, SubmitRejectContext};
use rust_decimal::Decimal;
use std::sync::atomic::Ordering;
use tracing::{debug, info, warn};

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
            | ExecutionEvent::CancelRejected { timestamp, .. }
            | ExecutionEvent::OrderModified { timestamp, .. }
            | ExecutionEvent::BalanceUpdate { timestamp, .. } => *timestamp,
            ExecutionEvent::OrderLifecycleTiming { observed_at, .. } => *observed_at,
            _ => now_micros(),
        }
    }

    pub(crate) fn latch_reconciliation_halt(&mut self) {
        self.reconciliation_halt = true;
        self.account_ledger.require_recovery();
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
        let admitted_inflight = matches!(
            event,
            ExecutionEvent::OrderNew {
                client_order_id: Some(client_id),
                ..
            } if self.account_ledger.has_queued_client(client_id)
        );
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

        match event {
            ExecutionEvent::Fill {
                order_id, fill_id, ..
            } if !fill_id.is_empty()
                && self
                    .account_ledger
                    .has_accounting_event(order_id, fill_id, false) =>
            {
                debug!("忽略重放的成交事件: {:?}", event);
                return Ok(());
            }
            ExecutionEvent::FeeCharged {
                order_id, fill_id, ..
            } if !fill_id.is_empty()
                && self
                    .account_ledger
                    .has_accounting_event(order_id, fill_id, true) =>
            {
                debug!("忽略重放的費用事件: {:?}", event);
                return Ok(());
            }
            _ => {}
        }

        let queued_rejection = origin == execution_queues::ExecutionReportOrigin::UnsubmittedIntent
            && matches!(event, ExecutionEvent::OrderReject { .. });

        if let ExecutionEvent::OrderReject {
            order_id,
            reason,
            timestamp,
        } = event
        {
            if queued_rejection {
                let reject_ctx = self
                    .account_ledger
                    .order_by_client(&order_id.0)
                    .map_or_else(
                        || SubmitRejectContext {
                            venue: None,
                            symbol: None,
                            side: None,
                            timestamp_us: *timestamp,
                        },
                        |ord| SubmitRejectContext {
                            venue: ord.venue,
                            symbol: Some(ord.symbol.clone()),
                            side: Some(ord.side),
                            timestamp_us: *timestamp,
                        },
                    );
                if self.account_ledger.has_queued_client(&order_id.0) {
                    self.account_ledger
                        .apply(LedgerAction::RejectOrder {
                            order_id: order_id.clone(),
                            origin: RejectionOrigin::UnsubmittedIntent,
                            reason: reason.clone(),
                            final_venue_proof: false,
                            timestamp_us: *timestamp,
                        })
                        .map_err(|err| HftError::Execution(err.to_string()))?;
                    self.prune_ledger_terminal_orders(*timestamp);
                }
                self.record_execution_event_telemetry(event);
                if let Some(risk_manager) = &mut self.risk_manager {
                    risk_manager.on_unsent_intent_rejection(reason, *timestamp);
                    let outcome =
                        risk_manager.on_order_rejection_with_context(reason, &reject_ctx, true);
                    self.apply_submit_reject_escalation(outcome, reason);
                }
                let ledger: &dyn ports::LedgerReadView = &self.account_ledger;
                for strategy in &mut self.strategies {
                    strategy.observe_unsent_intent_rejection_with_ledger(&order_id.0, ledger);
                }
                return Ok(());
            }
            if self.account_ledger.order_by_id(order_id).is_some()
                && self.account_ledger.has_queued_client(&order_id.0)
            {
                return self.quarantine_execution_event(
                    event,
                    order_id,
                    "rejection identity matches both a queued client and a canonical venue order"
                        .into(),
                );
            }
        }

        let mut completed_event: Option<ExecutionEvent> = None;
        let mut realized_pnl_delta = Decimal::ZERO;
        let mut reject_escalation_input: Option<(SubmitRejectContext, String)> = None;
        let mut accepted_or_filled_key: Option<(
            Option<hft_core::VenueId>,
            hft_core::Symbol,
            hft_core::Side,
            Timestamp,
        )> = None;

        match event {
            ExecutionEvent::OrderNew {
                order_id,
                symbol,
                side,
                venue,
                timestamp,
                ..
            } => {
                if !self.apply_order_new_event(event)? {
                    return Ok(());
                }
                if origin != execution_queues::ExecutionReportOrigin::FailedSubmissionBinding {
                    accepted_or_filled_key = Some((*venue, symbol.clone(), *side, *timestamp));
                }
                if self.feed_validity.is_faulted_for_order(*venue, symbol) {
                    self.cancel_racing_ack_order(order_id, symbol, *venue);
                }
            }
            ExecutionEvent::OrderAck {
                order_id,
                timestamp,
            } => {
                let Some(order) = self.account_ledger.order_by_id(order_id) else {
                    self.quarantine_execution_event(
                        event,
                        order_id,
                        "execution event references an unknown order".into(),
                    )?;
                    return Ok(());
                };
                accepted_or_filled_key =
                    Some((order.venue, order.symbol.clone(), order.side, *timestamp));
                if order.state.is_open() {
                    if let Err(err) = self.account_ledger.apply(LedgerAction::ConfirmVenueAck {
                        order_id: order_id.clone(),
                        timestamp_us: *timestamp,
                    }) {
                        self.quarantine_execution_event(event, order_id, err.to_string())?;
                        return Ok(());
                    }
                }
            }
            ExecutionEvent::Fill {
                order_id,
                price,
                quantity,
                fill_id,
                timestamp,
            } => {
                let (was_open, fill_key) =
                    self.account_ledger
                        .order_by_id(order_id)
                        .map_or((false, None), |ord| {
                            (
                                ord.state.is_open(),
                                Some((ord.venue, ord.symbol.clone(), ord.side, *timestamp)),
                            )
                        });
                match self.account_ledger.apply(LedgerAction::ApplyFill {
                    order_id: order_id.clone(),
                    fill_id: fill_id.clone(),
                    price: *price,
                    quantity: *quantity,
                    timestamp_us: *timestamp,
                }) {
                    Ok(LedgerTransition::DuplicateIgnored { .. }) => return Ok(()),
                    Ok(LedgerTransition::Committed {
                        kind:
                            LedgerTransitionKind::FillApplied {
                                order_state,
                                realized_pnl_delta: delta,
                                ..
                            },
                        ..
                    }) => {
                        realized_pnl_delta = delta;
                        accepted_or_filled_key = fill_key;
                        if was_open && order_state == LedgerOrderState::Filled {
                            if let Some(ord) = self.account_ledger.order_by_id(order_id) {
                                info!(
                                    "生成 OrderCompleted 事件: order_id={}, final_price={:?}, total_filled={}",
                                    order_id.0, ord.avg_fill_price, ord.filled_qty.0
                                );
                                completed_event = Some(ExecutionEvent::OrderCompleted {
                                    order_id: order_id.clone(),
                                    final_price: ord
                                        .avg_fill_price
                                        .unwrap_or(hft_core::Price::zero()),
                                    total_filled: ord.filled_qty,
                                    timestamp: *timestamp,
                                });
                            }
                        }
                    }
                    Ok(LedgerTransition::Committed { .. }) => {}
                    Err(err) => {
                        self.latch_reconciliation_halt();
                        return Err(HftError::Execution(format!(
                            "canonical account ledger retained fill for reconciliation: {err}"
                        )));
                    }
                }
                self.prune_ledger_terminal_orders(*timestamp);
            }
            ExecutionEvent::FeeCharged {
                order_id,
                amount,
                fill_id,
                timestamp,
                ..
            } => {
                match self.account_ledger.apply(LedgerAction::ApplyFee {
                    order_id: order_id.clone(),
                    fee_id: fill_id.clone(),
                    amount: *amount,
                    timestamp_us: *timestamp,
                }) {
                    Ok(LedgerTransition::DuplicateIgnored { .. }) => return Ok(()),
                    Ok(LedgerTransition::Committed { .. }) => {
                        realized_pnl_delta = -*amount;
                    }
                    Err(err) => {
                        self.latch_reconciliation_halt();
                        return Err(HftError::Execution(format!(
                            "canonical account ledger retained fee for reconciliation: {err}"
                        )));
                    }
                }
            }
            ExecutionEvent::OrderCanceled {
                order_id,
                timestamp,
            } => {
                let Some(order) = self.account_ledger.order_by_id(order_id) else {
                    self.quarantine_execution_event(
                        event,
                        order_id,
                        "execution event references an unknown order".into(),
                    )?;
                    return Ok(());
                };
                let final_venue_proof = order
                    .venue
                    .is_some_and(|venue| self.final_cancel_venues.contains(&venue));
                let should_apply = order.state.is_open()
                    || (order.state == LedgerOrderState::Canceled
                        && final_venue_proof
                        && order.reservation.awaiting_final_readback);
                if should_apply {
                    if let Err(err) = self.account_ledger.apply(LedgerAction::CancelOrder {
                        order_id: order_id.clone(),
                        final_venue_proof,
                        timestamp_us: *timestamp,
                    }) {
                        self.quarantine_execution_event(event, order_id, err.to_string())?;
                        return Ok(());
                    }
                }
                self.prune_ledger_terminal_orders(*timestamp);
            }
            ExecutionEvent::CancelRejected {
                order_id,
                reason,
                kind,
                timestamp,
                ..
            } => {
                self.telemetry
                    .counters
                    .cancel_rejected_count
                    .fetch_add(1, Ordering::Relaxed);
                if self.account_ledger.order_by_id(order_id).is_some() {
                    match self.account_ledger.apply(LedgerAction::CancelRejected {
                        order_id: order_id.clone(),
                        kind: *kind,
                        reason: reason.clone(),
                        timestamp_us: *timestamp,
                    }) {
                        Ok(LedgerTransition::Committed {
                            kind:
                                LedgerTransitionKind::CancelRejected {
                                    state: LedgerOrderState::PendingFill,
                                    ..
                                },
                            ..
                        }) => {
                            self.telemetry
                                .counters
                                .pending_fill_transitions
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!(order_id = %order_id.0, %err, "CancelRejected ledger transition ignored");
                        }
                    }
                } else {
                    debug!(order_id = %order_id.0, ?kind, "CancelRejected arrived for unknown/pruned order");
                }
            }
            ExecutionEvent::OrderReject {
                order_id,
                reason,
                timestamp,
            } => {
                let Some(order) = self.account_ledger.order_by_id(order_id) else {
                    self.quarantine_execution_event(
                        event,
                        order_id,
                        "execution event references an unknown order".into(),
                    )?;
                    return Ok(());
                };
                reject_escalation_input = Some((
                    SubmitRejectContext {
                        venue: order.venue,
                        symbol: Some(order.symbol.clone()),
                        side: Some(order.side),
                        timestamp_us: *timestamp,
                    },
                    reason.clone(),
                ));
                let final_venue_proof = order
                    .venue
                    .is_some_and(|venue| self.final_cancel_venues.contains(&venue));
                let should_apply = order.state.is_open()
                    || (order.state == LedgerOrderState::Rejected
                        && final_venue_proof
                        && order.reservation.awaiting_final_readback);
                if should_apply {
                    if let Err(err) = self.account_ledger.apply(LedgerAction::RejectOrder {
                        order_id: order_id.clone(),
                        origin: RejectionOrigin::VenueReport,
                        reason: reason.clone(),
                        final_venue_proof,
                        timestamp_us: *timestamp,
                    }) {
                        self.quarantine_execution_event(event, order_id, err.to_string())?;
                        return Ok(());
                    }
                }
                self.prune_ledger_terminal_orders(*timestamp);
            }
            ExecutionEvent::OrderModified {
                order_id,
                new_quantity,
                new_price,
                timestamp,
            } => {
                let Some(order) = self.account_ledger.order_by_id(order_id) else {
                    self.quarantine_execution_event(
                        event,
                        order_id,
                        "execution event references an unknown order".into(),
                    )?;
                    return Ok(());
                };
                let was_open = order.state.is_open();
                match self.account_ledger.validate_replacement_risk(
                    order_id,
                    *new_quantity,
                    *new_price,
                ) {
                    Ok(()) => {
                        match self.account_ledger.apply(LedgerAction::ModifyOrder {
                            order_id: order_id.clone(),
                            new_quantity: *new_quantity,
                            new_price: *new_price,
                            timestamp_us: *timestamp,
                        }) {
                            Ok(LedgerTransition::Committed {
                                kind:
                                    LedgerTransitionKind::OrderModified {
                                        state: LedgerOrderState::Filled,
                                        ..
                                    },
                                ..
                            }) if was_open => {
                                if let Some(ord) = self.account_ledger.order_by_id(order_id) {
                                    completed_event = Some(ExecutionEvent::OrderCompleted {
                                        order_id: order_id.clone(),
                                        final_price: ord
                                            .avg_fill_price
                                            .unwrap_or(hft_core::Price::zero()),
                                        total_filled: ord.filled_qty,
                                        timestamp: *timestamp,
                                    });
                                }
                            }
                            Ok(_) => {}
                            Err(err) => {
                                warn!(%err, "venue order modification rejected; latching recovery");
                                if !self.apply_unapproved_modification(
                                    event,
                                    order_id,
                                    *new_quantity,
                                    *new_price,
                                    *timestamp,
                                    err.to_string(),
                                )? {
                                    return Ok(());
                                }
                            }
                        }
                    }
                    Err(risk_err) => {
                        warn!(
                            %risk_err,
                            "venue order modification exceeded its admitted risk; reconciliation required"
                        );
                        if !self.apply_unapproved_modification(
                            event,
                            order_id,
                            *new_quantity,
                            *new_price,
                            *timestamp,
                            risk_err.to_string(),
                        )? {
                            return Ok(());
                        }
                    }
                }
            }
            ExecutionEvent::OrderCompleted { order_id, .. }
                if self.account_ledger.order_by_id(order_id).is_none() =>
            {
                self.quarantine_execution_event(
                    event,
                    order_id,
                    "execution event references an unknown order".into(),
                )?;
                return Ok(());
            }
            _ => {}
        }

        if !self.account_ledger.is_risk_ready() {
            self.pause_trading();
        }
        if self.account_ledger.is_account_dirty() {
            self.sync_account_snapshot_if_dirty();
        }

        self.record_execution_event_telemetry(event);
        if self.broadcasters.exec_event_tx.receiver_count() > 0 {
            let _ = self.broadcasters.exec_event_tx.send(event.clone());
        }

        let event_ts = Self::execution_event_timestamp(event);
        let notify_account_update = matches!(
            event,
            ExecutionEvent::Fill { .. }
                | ExecutionEvent::FeeCharged { .. }
                | ExecutionEvent::BalanceUpdate { .. }
        );
        let mut pending_reject_escalation: Option<(ports::RejectEscalationOutcome, String)> = None;
        let mut strategy_cancels: Vec<(usize, Vec<hft_core::OrderId>)> = Vec::new();
        {
            if let Some(risk_manager) = &mut self.risk_manager {
                risk_manager.on_execution_event(event);
                if let Some((venue, symbol, side, ts)) = accepted_or_filled_key {
                    risk_manager.on_order_accepted_or_filled(venue, &symbol, side, ts);
                }
                if let Some((ctx, reason)) = reject_escalation_input {
                    let outcome =
                        risk_manager.on_order_rejection_with_context(&reason, &ctx, false);
                    pending_reject_escalation = Some((outcome, reason));
                }
                if notify_account_update {
                    let account = self.account_ledger.account_view();
                    risk_manager.on_account_update(account, realized_pnl_delta, event_ts);
                }
            }
            if !self.strategies.is_empty() {
                let ledger: &dyn ports::LedgerReadView = &self.account_ledger;
                for (strategy_idx, strategy) in self.strategies.iter_mut().enumerate() {
                    strategy.observe_execution_state_with_ledger(event, ledger);
                    let cancels = strategy.drain_cancel_requests();
                    if !cancels.is_empty() {
                        strategy_cancels.push((strategy_idx, cancels));
                    }
                }
            }
        }
        if let Some((outcome, reason)) = pending_reject_escalation {
            self.apply_submit_reject_escalation(outcome, &reason);
        }
        for (strategy_idx, cancels) in strategy_cancels {
            self.dispatch_strategy_cancel_requests(strategy_idx, cancels);
        }

        if let Some(completed_event) = completed_event {
            self.handle_execution_event(&completed_event)?;
        }

        Ok(())
    }

    pub(crate) fn apply_submit_reject_escalation(
        &mut self,
        outcome: ports::RejectEscalationOutcome,
        reason: &str,
    ) {
        if outcome.activated_expected_cooldown {
            self.telemetry
                .counters
                .expected_reject_cooldowns
                .fetch_add(1, Ordering::Relaxed);
        }
        if outcome.trigger_fatal_halt {
            self.telemetry
                .counters
                .fatal_reject_halts
                .fetch_add(1, Ordering::Relaxed);
            warn!(
                reason,
                "fatal submit-reject escalation triggered protective cancel-all and Paused mode"
            );
            let _ = self.cancel_open_orders_for_reject_halt(reason);
            self.pause_trading();
        }
    }
}
