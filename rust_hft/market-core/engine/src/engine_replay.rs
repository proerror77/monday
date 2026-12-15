//! Deterministic virtual-clock wire-frame stepping for [`Engine`] (Phases A, B, D).
//!
//! Phase C strategy dispatch and risk/ledger reservation live in `engine_replay_dispatch.rs`.

#![forbid(unsafe_code)]

use crate::aggregation::TopNSnapshot;
use crate::engine_order_lifecycle::FeedCancelRequest;
use crate::execution_queues::ExecutionReportOrigin;
use crate::{Engine, LedgerAction, LedgerOrderState, TradingMode};
use hft_core::{HftResult, OrderId, Timestamp, VenueSymbol};
use ports::{ExecutionEvent, MarketEvent, OrderIntentEnvelope};
use rustc_hash::FxHashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tracing::warn;

/// Result emitted by [`Engine::step_wire_packet_deterministic`].
#[derive(Debug, Default)]
pub struct DeterministicPacketOutput {
    pub events_applied: u32,
    pub execution_events_applied: u32,
    pub submitted_intents: Vec<OrderIntentEnvelope>,
    pub cancel_requests: Vec<OrderId>,
    pub entered_stale: u64,
    pub entered_crossed: u64,
    pub entered_gapped: u64,
    pub packet_end_notified: bool,
}

impl Engine {
    /// Invoke `Strategy::on_packet_end` once on every active strategy.
    #[inline]
    pub(crate) fn notify_strategies_packet_end(&mut self, packet_ts_us: Timestamp) {
        if self.disabled_strategy_indices.is_empty() {
            for strategy in &mut self.strategies {
                strategy.on_packet_end(packet_ts_us);
            }
        } else {
            self.refresh_routes();
            for &idx in self.routes.subscribers(None) {
                self.strategies[idx].on_packet_end(packet_ts_us);
            }
        }
    }

    /// Borrow the latest post-frame per-venue `TopNSnapshot` table.
    #[inline]
    pub fn latest_orderbooks(&self) -> &FxHashMap<VenueSymbol, Arc<TopNSnapshot>> {
        &self.aggregation_engine.orderbooks
    }

    pub(crate) fn record_request_cancels_in_ledger(
        &mut self,
        cancel_ids: Vec<OrderId>,
        timestamp_us: Timestamp,
    ) {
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

    pub(crate) fn record_replay_cancels(&mut self, cancel_ids: &[OrderId]) -> bool {
        let Some((replay_ts, ref mut sink)) = self.replay_cancel_sink else {
            return false;
        };
        let mut to_ledger = Vec::with_capacity(cancel_ids.len());
        for order_id in cancel_ids {
            if !sink.contains(order_id) {
                sink.push(order_id.clone());
            }
            to_ledger.push(order_id.clone());
        }
        self.record_request_cancels_in_ledger(to_ledger, replay_ts);
        true
    }

    /// Apply a batch of execution reports at deterministic virtual time `now_us`
    /// without running a market packet (e.g., private fills arriving strictly
    /// before a public MD packet under negative `fill_delta_vs_md_ms`).
    pub fn apply_execution_reports_deterministic(
        &mut self,
        reports: &[ExecutionEvent],
        now_us: Timestamp,
    ) -> HftResult<Vec<OrderId>> {
        self.replay_cancel_sink = Some((now_us, Vec::new()));
        let res = self.apply_execution_reports_inner(reports, now_us);
        let cancels = self
            .replay_cancel_sink
            .take()
            .map(|(_, v)| v)
            .unwrap_or_default();
        res?;
        Ok(cancels)
    }

    /// Apply a confirmed unsubmitted-intent rejection at deterministic virtual time `now_us`.
    pub fn apply_unsubmitted_intent_rejection_deterministic(
        &mut self,
        client_order_id: &str,
        reason: &str,
        now_us: Timestamp,
    ) -> HftResult<Vec<OrderId>> {
        let event = ExecutionEvent::OrderReject {
            order_id: OrderId(client_order_id.to_string()),
            reason: reason.to_string(),
            timestamp: now_us,
        };
        self.replay_cancel_sink = Some((now_us, Vec::new()));
        let res = self.handle_execution_report_at(
            &event,
            ExecutionReportOrigin::UnsubmittedIntent,
            now_us,
        );
        if res.is_ok() {
            self.stats.execution_events_processed += 1;
            self.telemetry
                .counters
                .execution_events_processed
                .fetch_add(1, Ordering::Relaxed);
            self.sync_account_snapshot_if_dirty();
        }
        let cancels = self
            .replay_cancel_sink
            .take()
            .map(|(_, v)| v)
            .unwrap_or_default();
        res?;
        Ok(cancels)
    }

    fn apply_execution_reports_inner(
        &mut self,
        reports: &[ExecutionEvent],
        now_us: Timestamp,
    ) -> HftResult<u32> {
        let mut processed = 0u32;
        let mut first_error = None;
        for report in reports {
            if let Err(error) = self.handle_execution_report_at(
                report,
                ExecutionReportOrigin::PrivateOrUnknown,
                now_us,
            ) {
                self.latch_reconciliation_halt();
                first_error.get_or_insert(error);
                continue;
            }
            processed += 1;
            self.stats.execution_events_processed += 1;
            self.telemetry
                .counters
                .execution_events_processed
                .fetch_add(1, Ordering::Relaxed);
        }
        self.check_pending_fill_timeouts(now_us);
        if processed > 0 {
            self.sync_account_snapshot_if_dirty();
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(processed),
        }
    }

    /// Execute one wire-frame market data packet through the exact 4-phase
    /// deterministic boundary:
    /// 1. Phase A: Apply wire frame into `AggregationEngine` and `FeedValidityGate` at `packet_ts_us`.
    /// 2. Phase B: Drain due execution reports `<= packet_ts_us` into `AccountLedger`, `RiskManager`, and strategies.
    /// 3. Phase C: Mark ledger prices at `packet_ts_us`, publish snapshots, dispatch strategies, validate/risk-check/reserve intents.
    /// 4. Phase D: Call `strategy.on_packet_end(packet_ts_us)` once per active strategy.
    pub fn step_wire_packet_deterministic<F>(
        &mut self,
        packet_ts_us: Timestamp,
        wire_events: Vec<MarketEvent>,
        drain_due_reports: F,
    ) -> HftResult<DeterministicPacketOutput>
    where
        F: FnMut(Timestamp) -> Vec<ExecutionEvent>,
    {
        self.replay_cancel_sink = Some((packet_ts_us, Vec::new()));
        let res = self.step_wire_packet_inner(packet_ts_us, wire_events, drain_due_reports);
        let cancels = self
            .replay_cancel_sink
            .take()
            .map(|(_, v)| v)
            .unwrap_or_default();
        let mut output = res?;
        output.cancel_requests = cancels;
        Ok(output)
    }

    fn step_wire_packet_inner<F>(
        &mut self,
        packet_ts_us: Timestamp,
        wire_events: Vec<MarketEvent>,
        mut drain_due_reports: F,
    ) -> HftResult<DeterministicPacketOutput>
    where
        F: FnMut(Timestamp) -> Vec<ExecutionEvent>,
    {
        self.stats.cycle_count += 1;
        self.telemetry
            .counters
            .cycle_count
            .fetch_add(1, Ordering::Relaxed);

        let mut output = DeterministicPacketOutput::default();
        let mut pending_feed_cancels: Vec<FeedCancelRequest> = Vec::new();
        let mut frame_events: Vec<MarketEvent> = Vec::with_capacity(wire_events.len());
        let mut any_crossed_in_frame = false;
        let mut any_gapped_in_frame = false;
        let mut any_stale_in_frame = false;

        // Phase A: Apply Wire Frame into AggregationEngine + FeedValidityGate
        let mut aggregation_events = std::mem::take(&mut self.aggregation_events_buf);
        for raw_event in wire_events {
            if self
                .feed_validity
                .should_drop_pre_recovery_event(&raw_event, packet_ts_us)
            {
                continue;
            }
            output.events_applied += 1;
            let raw_key = Self::event_venue_symbol(&raw_event);
            let crossed_quote_key = match &raw_event {
                MarketEvent::Quote(quote) if quote.bid.price >= quote.ask.price => quote
                    .source_venue
                    .map(|venue| VenueSymbol::new(venue, quote.symbol.clone())),
                _ => None,
            };
            aggregation_events.clear();
            self.aggregation_engine
                .handle_event_into(raw_event, &mut aggregation_events)?;
            for event in aggregation_events.drain(..) {
                if crossed_quote_key.is_none()
                    && matches!(
                        &event,
                        MarketEvent::Disconnect {
                            source_venue: None,
                            ..
                        }
                    )
                {
                    self.stats.data_integrity_gaps =
                        self.stats.data_integrity_gaps.saturating_add(1);
                    self.telemetry
                        .counters
                        .data_integrity_gaps
                        .fetch_add(1, Ordering::Relaxed);
                }
                let key = Self::event_venue_symbol(&event);
                let book_is_crossed = key.as_ref().is_some_and(|k| {
                    self.aggregation_engine
                        .orderbooks
                        .get(k)
                        .is_some_and(|snap| snap.is_crossed())
                        || self.aggregation_engine.is_canonical_book_crossed(k)
                });
                let outcome = self.observe_feed_event_deterministic(
                    &event,
                    key.as_ref(),
                    crossed_quote_key.as_ref(),
                    packet_ts_us,
                    book_is_crossed,
                    &mut pending_feed_cancels,
                );
                let is_crossed_disconnect = matches!(
                    &event,
                    MarketEvent::Disconnect { reason, .. }
                        if reason.to_ascii_lowercase().contains("crossed")
                );
                if outcome.entered_crossed || book_is_crossed || is_crossed_disconnect {
                    any_crossed_in_frame = true;
                }
                if !is_crossed_disconnect
                    && (outcome.entered_gapped || matches!(&event, MarketEvent::Disconnect { .. }))
                {
                    any_gapped_in_frame = true;
                }
                if outcome.entered_stale {
                    any_stale_in_frame = true;
                }
                self.record_markout_book_sample_at(
                    &event,
                    key.as_ref(),
                    raw_key.as_ref(),
                    packet_ts_us,
                );
                frame_events.push(event);
            }
        }
        self.aggregation_events_buf = aggregation_events;

        output.entered_crossed = u64::from(any_crossed_in_frame);
        output.entered_gapped = u64::from(any_gapped_in_frame);
        output.entered_stale = u64::from(any_stale_in_frame);

        for req in pending_feed_cancels {
            let _ =
                self.cancel_open_orders_for_feed_fault(req.venue, req.symbol.as_ref(), req.reason);
        }
        if self.evaluate_feed_silence(packet_ts_us) > 0 {
            output.entered_stale = 1;
        }
        self.sync_feed_validity_telemetry();
        self.check_pending_fill_timeouts(packet_ts_us);
        if packet_ts_us.saturating_sub(self.last_stale_cleanup_us)
            >= self.config.feed_validity.cleanup_interval_us
        {
            self.aggregation_engine.cleanup_stale_data(packet_ts_us);
            self.prune_ledger_terminal_orders(packet_ts_us);
            self.last_stale_cleanup_us = packet_ts_us;
        }

        // Phase B: Drain Due Execution Reports <= packet_ts_us
        let due_reports = drain_due_reports(packet_ts_us);
        if !due_reports.is_empty() {
            let has_book_event = frame_events.iter().any(|ev| {
                matches!(
                    ev,
                    MarketEvent::Snapshot(_) | MarketEvent::Update(_) | MarketEvent::Quote(_)
                )
            });
            self.replay_book_frame_ts_us = has_book_event.then_some(packet_ts_us);
            let exec_res = self.apply_execution_reports_inner(&due_reports, packet_ts_us);
            self.replay_book_frame_ts_us = None;
            output.execution_events_applied = exec_res?;
        }
        self.advance_markouts_from_frame_events(
            &frame_events,
            packet_ts_us,
            output.execution_events_applied,
        );

        // Phase C: Publish consistent post-frame TopNSnapshot + mark ledger at packet_ts_us
        self.publish_market_snapshot_deterministic(packet_ts_us)?;
        self.sync_account_snapshot_if_dirty();
        self.dispatch_frame_events_deterministic(
            packet_ts_us,
            &frame_events,
            &mut output.submitted_intents,
        )?;

        // Phase D: Packet End Hook
        self.notify_strategies_packet_end(packet_ts_us);
        output.packet_end_notified = true;
        self.telemetry.note_activity(packet_ts_us);

        Ok(output)
    }

    fn observe_feed_event_deterministic(
        &mut self,
        event: &MarketEvent,
        key: Option<&VenueSymbol>,
        crossed_quote_key: Option<&VenueSymbol>,
        packet_ts_us: Timestamp,
        book_is_crossed: bool,
        cancels_out: &mut Vec<FeedCancelRequest>,
    ) -> crate::FeedTransitionOutcome {
        let (outcome, cancel_venue, cancel_symbol, reason) =
            if let (Some(cq), MarketEvent::Disconnect { .. }) = (crossed_quote_key, event) {
                (
                    self.feed_validity
                        .on_crossed_quote(cq.clone(), packet_ts_us),
                    Some(cq.venue),
                    Some(cq.symbol.clone()),
                    "crossed top-of-book quote",
                )
            } else {
                let outcome =
                    self.feed_validity
                        .on_market_event(event, packet_ts_us, book_is_crossed);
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
            && !key.is_some_and(|k| self.feed_validity.is_faulted(k));
        if valid_for_risk {
            if let (Some(risk_manager), Some(sym)) =
                (self.risk_manager.as_mut(), Self::event_symbol(event))
            {
                risk_manager.update_market_data_timestamp(sym, packet_ts_us);
            }
        }
        outcome
    }

    fn publish_market_snapshot_deterministic(&mut self, packet_ts_us: Timestamp) -> HftResult<()> {
        if !self.aggregation_engine.should_publish_snapshot() {
            return Ok(());
        }
        let mut mark_prices = std::mem::take(&mut self.mark_prices_buf);
        mark_prices.clear();
        let should_mark_ledger =
            self.ledger_configured || !self.account_ledger.positions().is_empty();
        if should_mark_ledger {
            if let Err(error) = self.aggregation_engine.collect_changed_mark_prices_into(
                self.mark_prices_full_sync_needed,
                &mut mark_prices,
            ) {
                mark_prices.clear();
                self.mark_prices_buf = mark_prices;
                self.stats.snapshot_publish_failed =
                    self.stats.snapshot_publish_failed.saturating_add(1);
                self.telemetry
                    .counters
                    .snapshot_publish_failed
                    .fetch_add(1, Ordering::Relaxed);
                self.set_trading_mode(TradingMode::Paused);
                return Err(error);
            }
        }
        let (next_view, _) = self.prepare_next_market_view();
        if should_mark_ledger {
            if mark_prices.is_empty() {
                self.mark_prices_full_sync_needed = false;
            } else if let Err(error) = self
                .account_ledger
                .apply_mark_prices_slice(&mark_prices, packet_ts_us)
            {
                self.mark_prices_full_sync_needed = true;
                warn!(%error, "account ledger rejected deterministic mark-to-market price update");
            } else {
                self.mark_prices_full_sync_needed = false;
            }
        }
        mark_prices.clear();
        self.mark_prices_buf = mark_prices;
        self.commit_market_view(next_view);
        self.telemetry
            .counters
            .snapshot_flips
            .fetch_add(1, Ordering::Relaxed);
        self.telemetry
            .counters
            .snapshot_version
            .store(self.aggregation_engine.snapshot_version, Ordering::Relaxed);
        self.aggregation_engine.mark_snapshot_published();
        Ok(())
    }
}
