use super::types::{arrival_price, ExecutionTimeline, PendingAck, TrackedOrder};
use super::ExecutionWorker;
use hft_core::{now_micros, AccountId, HftError, LatencyStage, OrderId};
use ports::{ExecutionEvent, ExecutionSubmissionAttempt, OrderIntent, OrderIntentEnvelope};
use std::collections::HashSet;
use tokio::time::Instant;
use tracing::{debug, error, warn};

pub(super) struct AdmittedIntent {
    pub(super) envelope: OrderIntentEnvelope,
    pub(super) client_idx: usize,
    account_id: Option<AccountId>,
    pub(super) trace_id: OrderId,
}

impl ExecutionWorker {
    pub(super) async fn reject_intent(&mut self, client_order_id: &str, reason: impl Into<String>) {
        self.queues
            .reject_unsent_intent(client_order_id, reason)
            .await;
        self.stats.orders_failed += 1;
    }

    /// Pure pre-execution routing and admission validation (no rate-budget consumption yet).
    async fn resolve_intent_route(
        &mut self,
        mut envelope: OrderIntentEnvelope,
        now_us: u64,
    ) -> Option<(OrderIntentEnvelope, usize, Option<AccountId>)> {
        if let Err(reason) = envelope.validate_pre_execution(now_us, None) {
            self.reject_intent(
                &envelope.client_order_id,
                format!("execution lifecycle gate rejected intent: {reason:?}"),
            )
            .await;
            return None;
        }
        if !self.accepting_intents {
            self.reject_for_disabled_intake(&envelope).await;
            return None;
        }
        let simulated_client_idx = if envelope.account_id.is_none()
            && self
                .execution_clients
                .iter()
                .all(|client| client.is_simulated_execution())
        {
            match self.select_execution_client(&envelope.intent) {
                Ok(client_idx) => match self.venue_for_client(client_idx) {
                    Some(venue) => {
                        if envelope
                            .intent
                            .target_venue
                            .is_some_and(|target| target != venue)
                        {
                            self.reject_intent(
                                &envelope.client_order_id,
                                "simulated execution target venue does not match selected client",
                            )
                            .await;
                            return None;
                        }
                        envelope.account_id =
                            Some(AccountId(format!("simulated-venue:{}", venue.0)));
                        Some(client_idx)
                    }
                    None => {
                        self.reject_intent(
                            &envelope.client_order_id,
                            "simulated execution client lacks a unique venue identity",
                        )
                        .await;
                        return None;
                    }
                },
                Err(reason) => {
                    self.reject_intent(&envelope.client_order_id, format!("路由失敗: {reason}"))
                        .await;
                    return None;
                }
            }
        } else {
            None
        };
        let intent = &envelope.intent;
        // Simulation bypasses external admission only; it still carries the canonical account
        // identity through the executable envelope and resulting lifecycle records.
        let account_id = match envelope.account_id.clone() {
            Some(account_id) => account_id,
            None => {
                self.reject_intent(
                    &envelope.client_order_id,
                    "missing canonical account identity",
                )
                .await;
                return None;
            }
        };
        if account_id.0.trim().is_empty() {
            self.reject_intent(
                &envelope.client_order_id,
                "canonical account identity is empty",
            )
            .await;
            return None;
        }
        let bound_client_idx = self.account_to_client.get(&account_id).copied();
        let mut admission_validated = false;
        let client_idx = match bound_client_idx {
            Some(bound_client_idx)
                if self
                    .execution_clients
                    .get(bound_client_idx)
                    .is_some_and(|client| !client.is_simulated_execution()) =>
            {
                if let Err(reason) =
                    self.validate_account_admission(&account_id, intent, bound_client_idx, now_us)
                {
                    warn!(
                        account_id = %account_id.0,
                        client_idx = bound_client_idx,
                        reason,
                        "account admission rejected execution intent"
                    );
                    self.reject_intent(&envelope.client_order_id, reason).await;
                    return None;
                }
                admission_validated = true;
                bound_client_idx
            }
            None if self
                .execution_clients
                .iter()
                .any(|client| !client.is_simulated_execution()) =>
            {
                self.reject_intent(
                    &envelope.client_order_id,
                    "account identity is not bound to an execution client",
                )
                .await;
                return None;
            }
            _ => match simulated_client_idx
                .map(Ok)
                .unwrap_or_else(|| self.select_execution_client(intent))
            {
                Ok(idx) => idx,
                Err(reason) => {
                    warn!("客戶端選擇失敗: {}", reason);
                    self.reject_intent(&envelope.client_order_id, format!("路由失敗: {}", reason))
                        .await;
                    return None;
                }
            },
        };
        if let Err(reason) = self.validate_client_product_scope(intent, client_idx) {
            self.reject_intent(&envelope.client_order_id, reason).await;
            return None;
        }
        let account_id = if self.execution_clients[client_idx].is_simulated_execution() {
            Some(account_id)
        } else {
            match bound_client_idx {
                Some(expected_client_idx) if expected_client_idx == client_idx => {}
                Some(expected_client_idx) => {
                    warn!(
                        account_id = %account_id.0,
                        selected_client_idx = client_idx,
                        expected_client_idx,
                        "account identity does not match selected execution client"
                    );
                    self.reject_intent(
                        &envelope.client_order_id,
                        "account identity does not match selected execution client",
                    )
                    .await;
                    return None;
                }
                None => {
                    warn!(
                        account_id = %account_id.0,
                        "account identity is not bound to an execution client"
                    );
                    self.reject_intent(
                        &envelope.client_order_id,
                        "account identity is not bound to an execution client",
                    )
                    .await;
                    return None;
                }
            }
            if !admission_validated {
                if let Err(reason) =
                    self.validate_account_admission(&account_id, intent, client_idx, now_us)
                {
                    warn!(
                        account_id = %account_id.0,
                        client_idx,
                        reason,
                        "account admission rejected execution intent"
                    );
                    self.reject_intent(&envelope.client_order_id, reason).await;
                    return None;
                }
            }
            Some(account_id)
        };
        Some((envelope, client_idx, account_id))
    }

    pub(super) async fn admit_resolved_intent(
        &mut self,
        envelope: OrderIntentEnvelope,
        client_idx: usize,
        account_id: Option<AccountId>,
        now_us: u64,
    ) -> Option<AdmittedIntent> {
        if let Err(reason) = self.queues.validate_execution_market_reference(
            &envelope,
            now_us,
            self.execution_clients[client_idx].price_protection(),
        ) {
            self.reject_intent(
                &envelope.client_order_id,
                format!("final market price protection rejected intent: {reason:?}"),
            )
            .await;
            return None;
        }
        if let Err(reason) =
            self.admit_new_order_rate_budget(account_id.as_ref(), &envelope.intent, client_idx)
        {
            warn!(account_id = ?account_id, client_idx, reason, "local new-order rate admission rejected");
            self.reject_intent(
                &envelope.client_order_id,
                format!("local rate budget rejected new order: {reason}"),
            )
            .await;
            return None;
        }
        let caps = self.capabilities_for_client(client_idx);
        if !caps.supports_tif(envelope.intent.time_in_force) {
            self.reject_intent(
                &envelope.client_order_id,
                format!(
                    "venue {} does not support time_in_force {:?}",
                    caps.venue, envelope.intent.time_in_force
                ),
            )
            .await;
            return None;
        }
        if let Err(reason) = caps.validate_client_order_id_len(&envelope.client_order_id) {
            self.reject_intent(&envelope.client_order_id, reason).await;
            return None;
        }
        let trace_id = OrderId(envelope.client_order_id.clone());
        self.execution_timelines.insert(
            trace_id.clone(),
            ExecutionTimeline::from_lifecycle(&envelope.lifecycle, client_idx),
        );
        Some(AdmittedIntent {
            envelope,
            client_idx,
            account_id,
            trace_id,
        })
    }

    /// Records the post-submission OMS/latency/risk outcome for one dispatched intent.
    /// Returns `true` when the outcome was ambiguous and `cancel_for_stream_uncertainty` must run.
    pub(super) async fn record_submission_attempt(
        &mut self,
        admitted: AdmittedIntent,
        attempt: ExecutionSubmissionAttempt,
    ) -> bool {
        let AdmittedIntent {
            envelope,
            client_idx,
            account_id,
            trace_id,
        } = admitted;
        let timeline = self
            .execution_timelines
            .get_mut(&trace_id)
            .expect("timeline inserted before submission");
        timeline.apply_submission(&attempt);
        let spans = timeline.spans();
        self.stats.recent_execution_latency_micros = spans.write_to_response_us;
        if let Some(sub_us) = spans.write_to_response_us {
            self.latency_monitor
                .record_latency(LatencyStage::Submission, sub_us);
        }
        if let Some(intent_to_response) = envelope
            .lifecycle
            .timing
            .intent_emitted_mono_us
            .zip(attempt.response_received_mono_us)
            .and_then(|(start, end)| end.checked_sub(start))
        {
            self.latency_monitor
                .record_latency(LatencyStage::IntentToResponse, intent_to_response);
        }

        match attempt.outcome {
            Ok(order_id) => {
                self.stats.orders_placed += 1;
                if self.latch_duplicate_order_id(&order_id, client_idx) {
                    self.execution_timelines.remove(&trace_id);
                    self.stats.orders_failed += 1;
                    return false;
                }
                if order_id != trace_id {
                    let timeline = self
                        .execution_timelines
                        .remove(&trace_id)
                        .expect("timeline retained through successful submission");
                    self.execution_timelines.insert(order_id.clone(), timeline);
                }
                self.order_to_client.insert(order_id.clone(), client_idx);
                self.order_to_client_order_id
                    .insert(order_id.clone(), envelope.client_order_id.clone());

                let intent = &envelope.intent;
                let venue_for_client = intent
                    .target_venue
                    .or_else(|| self.venue_for_client(client_idx));
                self.tracked_orders.insert(
                    order_id.clone(),
                    TrackedOrder {
                        symbol: intent.symbol.clone(),
                        strategy_id: intent.strategy_id.clone(),
                        venue: venue_for_client,
                        account_id: account_id.clone(),
                        side: intent.side,
                        limit_price: intent.price,
                        remaining_quantity: intent.quantity,
                        processed_fill_ids: HashSet::new(),
                    },
                );

                let arrival_price = arrival_price(&envelope);
                let OrderIntent {
                    symbol,
                    side,
                    quantity,
                    order_type: _,
                    price,
                    time_in_force: _,
                    strategy_id,
                    ..
                } = envelope.intent;

                let symbol_for_ack = symbol.clone();
                let client_order_id = envelope.client_order_id;

                let new_event = ExecutionEvent::OrderNew {
                    order_id: order_id.clone(),
                    client_order_id: Some(client_order_id),
                    account_id,
                    symbol,
                    side,
                    quantity,
                    requested_price: price,
                    arrival_price,
                    timestamp: now_micros(),
                    venue: venue_for_client,
                    strategy_id,
                };
                self.queues.send_event_reliable(new_event).await;

                debug!(
                    write_to_response_us = ?spans.write_to_response_us,
                    "order submission response received"
                );

                // 標記等待 Ack
                self.pending_acks.insert(
                    order_id,
                    PendingAck {
                        symbol: symbol_for_ack,
                        submitted_at: Instant::now(),
                        cancel_sent: false,
                    },
                );
                false
            }
            Err(e) => {
                self.stats.orders_failed += 1;
                // This typed adapter error explicitly proves the venue boundary was not crossed.
                if matches!(e, HftError::SubmissionNotAttempted(_)) {
                    self.execution_timelines.remove(&trace_id);
                    self.queues
                        .reject_unsent_intent(&envelope.client_order_id, e.to_string())
                        .await;
                    return false;
                }
                let outcome_unknown = Self::submission_outcome_may_be_unknown(&e);
                let order_id = OrderId(envelope.client_order_id.clone());
                let intent = &envelope.intent;
                let venue = intent
                    .target_venue
                    .or_else(|| self.venue_for_client(client_idx));
                if self.latch_duplicate_order_id(&order_id, client_idx) {
                    return false;
                }
                if outcome_unknown {
                    self.accepting_intents = false;
                    self.emergency_latched = true;
                    self.latch_stream_recovery();
                    self.stream_cancellations_pending = true;
                    self.order_to_client.insert(order_id.clone(), client_idx);
                    self.order_to_client_order_id
                        .insert(order_id.clone(), envelope.client_order_id.clone());
                    self.tracked_orders.insert(
                        order_id.clone(),
                        TrackedOrder {
                            symbol: intent.symbol.clone(),
                            strategy_id: intent.strategy_id.clone(),
                            venue,
                            account_id: account_id.clone(),
                            side: intent.side,
                            limit_price: intent.price,
                            remaining_quantity: intent.quantity,
                            processed_fill_ids: HashSet::new(),
                        },
                    );
                    self.pending_acks.insert(
                        order_id.clone(),
                        PendingAck {
                            symbol: intent.symbol.clone(),
                            submitted_at: Instant::now(),
                            cancel_sent: false,
                        },
                    );
                }
                // Once the adapter has been called, a broad error category is not proof of
                // non-submission. Bind risk before forwarding even a definite rejection.
                let reject_now = now_micros();
                self.queues
                    .send_event_reliable(ExecutionEvent::OrderNew {
                        order_id,
                        client_order_id: Some(envelope.client_order_id.clone()),
                        account_id,
                        symbol: intent.symbol.clone(),
                        side: intent.side,
                        quantity: intent.quantity,
                        requested_price: intent.price,
                        arrival_price: arrival_price(&envelope),
                        timestamp: reject_now,
                        venue,
                        strategy_id: intent.strategy_id.clone(),
                    })
                    .await;
                warn!(
                    client_order_id = %envelope.client_order_id,
                    outcome_unknown,
                    "下单失败: {}",
                    e
                );
                if !outcome_unknown {
                    self.execution_timelines.remove(&trace_id);
                    let reject_event = ExecutionEvent::OrderReject {
                        order_id: OrderId(envelope.client_order_id.clone()),
                        reason: format!("Worker 下单失败: {}", e),
                        timestamp: reject_now,
                    };
                    self.queues.send_event_reliable(reject_event).await;
                }
                outcome_unknown
            }
        }
    }

    async fn flush_concurrent_intent_batch(&mut self, batch: &mut Vec<AdmittedIntent>) {
        if batch.is_empty() {
            return;
        }
        self.drive_dispatch(batch, Default::default()).await;
    }

    /// Process lifecycle-qualified intents. A placement is submitted once; ambiguous failures latch
    /// intake until reconciliation/restart instead of risking a duplicate live order.
    pub(super) async fn process_order_intents(&mut self, intents: &mut Vec<OrderIntentEnvelope>) {
        self.stats.intents_processed += intents.len() as u64;

        if self.execution_clients.is_empty() {
            for envelope in intents.drain(..) {
                self.reject_intent(&envelope.client_order_id, "没有可用的执行客户端")
                    .await;
            }
            return;
        }

        let any_concurrent = self
            .execution_clients
            .iter()
            .any(|client| client.supports_concurrent_dispatch());

        if !any_concurrent {
            for envelope in intents.drain(..) {
                self.drain_private_events_before_submission().await;
                let now_us = now_micros();
                let Some((envelope, client_idx, account_id)) =
                    self.resolve_intent_route(envelope, now_us).await
                else {
                    continue;
                };
                let Some(admitted) = self
                    .admit_resolved_intent(envelope, client_idx, account_id, now_us)
                    .await
                else {
                    continue;
                };
                let attempt = self
                    .exclusive_client(admitted.client_idx)
                    .place_order_envelope_traced(&admitted.envelope)
                    .await;
                if self.record_submission_attempt(admitted, attempt).await {
                    self.cancel_for_stream_uncertainty().await;
                }
            }
            return;
        }

        let track_batch_duplicates = intents.len() > 1;
        let mut concurrent_batch = std::mem::take(&mut self.concurrent_batch_buf);
        concurrent_batch.clear();
        let mut batch_client_order_ids = std::mem::take(&mut self.batch_client_order_ids_buf);
        batch_client_order_ids.clear();
        let mut now_us = 0u64;

        for envelope in intents.drain(..) {
            if concurrent_batch.is_empty() {
                self.drain_private_events_before_submission().await;
                now_us = now_micros();
            }
            let Some((envelope, client_idx, account_id)) =
                self.resolve_intent_route(envelope, now_us).await
            else {
                continue;
            };
            let duplicate_in_batch = track_batch_duplicates
                && batch_client_order_ids.contains(&envelope.client_order_id);
            if self.execution_clients[client_idx].supports_concurrent_dispatch()
                && !duplicate_in_batch
            {
                let Some(admitted) = self
                    .admit_resolved_intent(envelope, client_idx, account_id, now_us)
                    .await
                else {
                    continue;
                };
                if track_batch_duplicates {
                    batch_client_order_ids.insert(admitted.envelope.client_order_id.clone());
                }
                concurrent_batch.push(admitted);
                if concurrent_batch.len() >= self.config.batch_size.max(1) {
                    self.flush_concurrent_intent_batch(&mut concurrent_batch)
                        .await;
                    if track_batch_duplicates {
                        batch_client_order_ids.clear();
                    }
                }
                continue;
            }

            if !concurrent_batch.is_empty() {
                self.flush_concurrent_intent_batch(&mut concurrent_batch)
                    .await;
                if track_batch_duplicates {
                    batch_client_order_ids.clear();
                }
                self.drain_private_events_before_submission().await;
                if !self.accepting_intents {
                    self.reject_for_disabled_intake(&envelope).await;
                    continue;
                }
                now_us = now_micros();
            }
            let Some(admitted) = self
                .admit_resolved_intent(envelope, client_idx, account_id, now_us)
                .await
            else {
                continue;
            };
            if self.execution_clients[client_idx].supports_concurrent_dispatch() {
                concurrent_batch.push(admitted);
                self.flush_concurrent_intent_batch(&mut concurrent_batch)
                    .await;
                continue;
            }
            let attempt = self
                .exclusive_client(admitted.client_idx)
                .place_order_envelope_traced(&admitted.envelope)
                .await;
            if self.record_submission_attempt(admitted, attempt).await {
                self.cancel_for_stream_uncertainty().await;
            }
        }

        self.flush_concurrent_intent_batch(&mut concurrent_batch)
            .await;
        batch_client_order_ids.clear();
        self.concurrent_batch_buf = concurrent_batch;
        self.batch_client_order_ids_buf = batch_client_order_ids;
    }

    pub(super) async fn reject_for_disabled_intake(&mut self, envelope: &OrderIntentEnvelope) {
        self.queues
            .reject_unsent_intent(
                &envelope.client_order_id,
                format!(
                    "execution intake disabled by control for {}",
                    envelope.intent.symbol.as_str()
                ),
            )
            .await;
        self.stats.orders_failed += 1;
    }

    pub(super) async fn reject_queued_intents_for_disabled_intake(&mut self) {
        let mut queued = Vec::new();
        loop {
            queued.clear();
            self.queues.receive_envelopes_into(&mut queued);
            if queued.is_empty() {
                break;
            }
            self.stats.intents_processed += queued.len() as u64;
            for envelope in queued.drain(..) {
                self.reject_for_disabled_intake(&envelope).await;
            }
        }
    }

    pub(super) fn submission_outcome_may_be_unknown(error: &HftError) -> bool {
        !matches!(
            error,
            HftError::InvalidOrder(_)
                | HftError::SubmissionNotAttempted(_)
                | HftError::InsufficientBalance(_)
                | HftError::Risk(_)
                | HftError::Config(_)
                | HftError::Authentication(_)
                | HftError::RateLimit(_)
                | HftError::Exchange(_)
                | HftError::OrderNotFound(_)
        )
    }

    pub(super) fn capture_private_timing(
        &mut self,
        client_idx: usize,
        event: &ExecutionEvent,
    ) -> (bool, Option<ExecutionEvent>) {
        if let ExecutionEvent::OrderLifecycleTiming { order_id, .. } = event {
            error!(
                order_id = %order_id.0,
                client_idx,
                "discarded worker-owned lifecycle timing from an execution adapter"
            );
            self.emergency_latched = true;
            self.latch_stream_recovery();
            return (true, None);
        }
        let ExecutionEvent::PrivateOrderTiming {
            order_id,
            kind,
            received_mono_us,
        } = event
        else {
            return (false, None);
        };
        if let Some(timeline) = self.execution_timelines.get_mut(order_id) {
            if timeline.client_idx != client_idx {
                error!(
                    order_id = %order_id.0,
                    expected_client_idx = timeline.client_idx,
                    conflicting_client_idx = client_idx,
                    "discarded private timing from the wrong execution client"
                );
                self.emergency_latched = true;
                self.latch_stream_recovery();
                return (true, None);
            }
            timeline.apply_private(*kind, *received_mono_us);
            let spans = timeline.spans();
            return (
                true,
                Some(ExecutionEvent::OrderLifecycleTiming {
                    order_id: order_id.clone(),
                    observed_at: now_micros(),
                    write_to_private_ack_us: spans.write_to_private_ack_us,
                    write_to_private_report_us: spans.write_to_private_report_us,
                    intent_to_private_report_us: spans.intent_to_private_report_us,
                }),
            );
        }
        (true, None)
    }

    pub(super) fn latch_duplicate_order_id(
        &mut self,
        order_id: &OrderId,
        client_idx: usize,
    ) -> bool {
        if !self.order_to_client.contains_key(order_id)
            && !self.tracked_orders.contains_key(order_id)
            && !self.pending_acks.contains_key(order_id)
        {
            return false;
        }

        error!(
            order_id = %order_id.0,
            existing_client_idx = ?self.order_to_client.get(order_id),
            duplicate_client_idx = client_idx,
            "duplicate execution order id; preserving the first lifecycle and latching intake"
        );
        self.accepting_intents = false;
        self.emergency_latched = true;
        true
    }
}
