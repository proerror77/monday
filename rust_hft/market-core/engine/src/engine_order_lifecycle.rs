use crate::execution_worker;
use crate::feed_validity::{FeedTransitionOutcome, FeedValidityGate};
use crate::telemetry::{HotAtomicCounters, TelemetryEventRecord};
use crate::{Engine, LedgerAction, LedgerOrderState, OMS_MAX_RETAINED_TERMINAL_ORDERS};
use hft_core::{now_micros, HftError, OrderId, Symbol, Timestamp, VenueId, VenueSymbol};
use ports::{ExecutionEvent, MarketEvent};
use std::sync::atomic::Ordering;
use tracing::{debug, warn};

pub(crate) struct FeedCancelRequest {
    pub venue: Option<VenueId>,
    pub symbol: Option<Symbol>,
    pub reason: &'static str,
}

#[derive(Clone, Copy)]
pub(crate) struct AggregatedEventObservation<'a> {
    pub event: &'a MarketEvent,
    pub key: Option<&'a VenueSymbol>,
    pub crossed_quote_key: Option<&'a VenueSymbol>,
    pub recv_us: Timestamp,
    pub book_is_crossed: bool,
}

pub(crate) fn observe_aggregated_feed_event(
    gate: &mut FeedValidityGate,
    obs: AggregatedEventObservation<'_>,
    counters: &HotAtomicCounters,
    cancels_out: &mut Vec<FeedCancelRequest>,
) -> Option<Timestamp> {
    let AggregatedEventObservation {
        event,
        key,
        crossed_quote_key,
        recv_us: aggregation_start,
        book_is_crossed,
    } = obs;
    let recv_us = match event
        .timestamps()
        .and_then(|ts| ts.local_receive)
        .map(|ts| ts.as_micros())
    {
        Some(ts) if ts > aggregation_start && ts - aggregation_start <= 1_000 => aggregation_start,
        Some(ts) => ts,
        None => aggregation_start,
    };
    let (outcome, cancel_venue, cancel_symbol, reason) =
        if let (Some(cq), MarketEvent::Disconnect { .. }) = (crossed_quote_key, event) {
            (
                gate.on_crossed_quote(cq.clone(), recv_us),
                Some(cq.venue),
                Some(cq.symbol.clone()),
                "crossed top-of-book quote",
            )
        } else {
            let outcome = gate.on_market_event(event, recv_us, book_is_crossed);
            let (venue, sym) = match event {
                MarketEvent::Disconnect {
                    source_venue,
                    symbol,
                    ..
                } => (*source_venue, symbol.clone()),
                _ => key.map_or((None, None), |k| (Some(k.venue), Some(k.symbol.clone()))),
            };
            let reason = if outcome.entered_crossed {
                "crossed orderbook"
            } else if outcome.entered_stale {
                "stale feed arrival lag"
            } else {
                "feed disconnect or sequence gap"
            };
            (outcome, venue, sym, reason)
        };

    if outcome.entered_stale {
        counters
            .feed_stale_transitions
            .fetch_add(1, Ordering::Relaxed);
    }
    if outcome.entered_crossed {
        counters
            .feed_crossed_transitions
            .fetch_add(1, Ordering::Relaxed);
    }
    if outcome.entered_gapped {
        counters
            .feed_gapped_transitions
            .fetch_add(1, Ordering::Relaxed);
    }
    if outcome.should_cancel_open_orders {
        cancels_out.push(FeedCancelRequest {
            venue: cancel_venue,
            symbol: cancel_symbol,
            reason,
        });
    }

    let is_warmup_bar =
        matches!(event, MarketEvent::Bar(bar) if bar.timestamps.local_receive.is_none());
    let valid_for_risk = !is_warmup_bar
        && !book_is_crossed
        && !outcome.entered_stale
        && !outcome.entered_crossed
        && !outcome.entered_gapped
        && !matches!(event, MarketEvent::Disconnect { .. })
        && !key.is_some_and(|k| gate.is_faulted(k));
    valid_for_risk.then_some(recv_us)
}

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
        let mut seen_ids = rustc_hash::FxHashSet::default();
        let targets: Vec<execution_worker::CancelTarget> = order_ids
            .into_iter()
            .filter(|order_id| seen_ids.insert(order_id.clone()))
            .filter(|order_id| {
                self.account_ledger
                    .order_by_id(order_id)
                    .is_none_or(|order| {
                        order.state.is_open()
                            && !matches!(
                                order.state,
                                LedgerOrderState::CancelPending | LedgerOrderState::PendingFill
                            )
                    })
            })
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
        if targets.is_empty() {
            return;
        }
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
                    .is_some_and(|order| {
                        order.state.is_open()
                            && !matches!(
                                order.state,
                                LedgerOrderState::CancelPending | LedgerOrderState::PendingFill
                            )
                    })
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

    pub(crate) fn record_feed_transition_outcome(
        &mut self,
        outcome: FeedTransitionOutcome,
        venue: Option<VenueId>,
        symbol: Option<&Symbol>,
        reason: &str,
    ) {
        if outcome.entered_stale {
            self.telemetry
                .counters
                .feed_stale_transitions
                .fetch_add(1, Ordering::Relaxed);
        }
        if outcome.entered_crossed {
            self.telemetry
                .counters
                .feed_crossed_transitions
                .fetch_add(1, Ordering::Relaxed);
        }
        if outcome.entered_gapped {
            self.telemetry
                .counters
                .feed_gapped_transitions
                .fetch_add(1, Ordering::Relaxed);
        }
        if outcome.should_cancel_open_orders {
            let _ = self.cancel_open_orders_for_feed_fault(venue, symbol, reason);
        }
    }

    /// Synchronously cancel all open orders not already `CancelPending` or `PendingFill` for
    /// `(venue, symbol)` through `ExecutionWorker` and record `LedgerAction::RequestCancel`.
    pub(crate) fn cancel_open_orders_for_feed_fault(
        &mut self,
        venue: Option<VenueId>,
        symbol: Option<&Symbol>,
        reason: &str,
    ) -> usize {
        self.dispatch_protective_cancel_all(venue, symbol, reason, true)
    }

    /// Protective cancel-all triggered by fatal submit-rejection escalation.
    pub(crate) fn cancel_open_orders_for_reject_halt(&mut self, reason: &str) -> usize {
        self.dispatch_protective_cancel_all(None, None, reason, false)
    }

    fn dispatch_protective_cancel_all(
        &mut self,
        venue: Option<VenueId>,
        symbol: Option<&Symbol>,
        reason: &str,
        count_feed_metric: bool,
    ) -> usize {
        let targets: Vec<execution_worker::CancelTarget> = self
            .account_ledger
            .open_bound_orders()
            .into_iter()
            .filter(|order| {
                !matches!(
                    order.state,
                    LedgerOrderState::CancelPending | LedgerOrderState::PendingFill
                )
            })
            .filter(|order| venue.is_none_or(|v| order.venue.is_none_or(|ov| ov == v)))
            .filter(|order| symbol.is_none_or(|s| &order.symbol == s))
            .filter_map(|order| {
                order
                    .order_id
                    .as_ref()
                    .map(|order_id| execution_worker::CancelTarget {
                        order_id: order_id.clone(),
                        symbol: order.symbol.clone(),
                        venue: order.venue.or(venue),
                        account_id: order.account_id.clone(),
                    })
            })
            .collect();
        if targets.is_empty() {
            return 0;
        }
        let canceled_count = targets.len();
        if count_feed_metric {
            self.telemetry
                .counters
                .feed_cancel_all_triggers
                .fetch_add(1, Ordering::Relaxed);
        }
        let cancel_ids: Vec<OrderId> = targets.iter().map(|t| t.order_id.clone()).collect();
        let Some(sender) = &self.execution_control_sender else {
            warn!(
                count = canceled_count,
                ?venue,
                symbol = ?symbol.map(Symbol::as_str),
                reason,
                "protective cancel-all triggered without an execution control sender"
            );
            return canceled_count;
        };
        let scope = match (symbol, venue) {
            (None, None) => execution_worker::CancelScope::All,
            _ => execution_worker::CancelScope::Filter {
                symbol: symbol.cloned(),
                venue,
            },
        };
        let (reply, _) = tokio::sync::oneshot::channel();
        if sender
            .send(execution_worker::ControlCommand::CancelOrders {
                targets,
                scope,
                reply,
            })
            .is_err()
        {
            warn!(
                count = canceled_count,
                reason, "execution worker control queue closed during protective cancel-all"
            );
            return 0;
        }
        let timestamp_us = now_micros();
        for order_id in cancel_ids {
            if self
                .account_ledger
                .order_by_id(&order_id)
                .is_some_and(|order| {
                    order.state.is_open()
                        && !matches!(
                            order.state,
                            LedgerOrderState::CancelPending | LedgerOrderState::PendingFill
                        )
                })
            {
                let _ = self.account_ledger.apply(LedgerAction::RequestCancel {
                    order_id,
                    timestamp_us,
                });
            }
        }
        canceled_count
    }

    /// Racing-ack defense: immediately cancel a newly acknowledged `OrderNew` whose feed is
    /// currently in `Stale | Crossed | Gapped` so racing acks never stay stranded on the book.
    pub(crate) fn cancel_racing_ack_order(
        &mut self,
        order_id: &OrderId,
        symbol: &Symbol,
        venue: Option<VenueId>,
    ) -> bool {
        let Some(order) = self.account_ledger.order_by_id(order_id) else {
            return false;
        };
        if !order.state.is_open()
            || matches!(
                order.state,
                LedgerOrderState::CancelPending | LedgerOrderState::PendingFill
            )
        {
            return false;
        }
        let target = execution_worker::CancelTarget {
            order_id: order_id.clone(),
            symbol: order.symbol.clone(),
            venue: order.venue.or(venue),
            account_id: order.account_id.clone(),
        };
        self.telemetry
            .counters
            .feed_cancel_all_triggers
            .fetch_add(1, Ordering::Relaxed);
        let Some(sender) = &self.execution_control_sender else {
            warn!(
                order_id = %order_id.0,
                symbol = %symbol.as_str(),
                ?venue,
                "FeedValidityGate racing-ack cancel triggered without an execution control sender"
            );
            return true;
        };
        let (reply, _) = tokio::sync::oneshot::channel();
        if sender
            .send(execution_worker::ControlCommand::CancelOrders {
                targets: vec![target],
                scope: execution_worker::CancelScope::Explicit,
                reply,
            })
            .is_err()
        {
            warn!(
                order_id = %order_id.0,
                symbol = %symbol.as_str(),
                "execution worker control queue closed during racing-ack cancel"
            );
            return false;
        }
        let _ = self.account_ledger.apply(LedgerAction::RequestCancel {
            order_id: order_id.clone(),
            timestamp_us: now_micros(),
        });
        true
    }

    pub(crate) fn prune_ledger_terminal_orders(&mut self, now_us: Timestamp) {
        let pruned = self.account_ledger.prune_terminal_orders_at_returning_ids(
            now_us,
            OMS_MAX_RETAINED_TERMINAL_ORDERS,
            account_ledger::DEFAULT_MIN_TERMINAL_RETENTION_US,
        );
        for oid in pruned {
            self.order_submit_ts.remove(&oid);
        }
    }
}
