use super::control::CancelScope;
use super::types::{IndexedExecutionStreamItem, STREAM_RECOVERY_RETRY_INTERVAL};
use super::ExecutionWorker;
use futures::{FutureExt, StreamExt};
use hft_core::{now_micros, HftError, Quantity};
use ports::ExecutionEvent;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

impl ExecutionWorker {
    /// 连接所有执行客户端
    pub(super) async fn connect_execution_clients(&mut self) -> Result<(), HftError> {
        if self.execution_clients.is_empty() {
            info!("没有执行客户端需要连接");
            return Ok(());
        }

        for (idx, client) in self.execution_clients.iter_mut().enumerate() {
            match client.connect().await {
                Ok(()) => {
                    info!("执行客户端 {} 连接成功", idx);
                }
                Err(e) => {
                    error!("执行客户端 {} 连接失败: {}", idx, e);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// 准备执行回报流
    pub(super) async fn prepare_execution_streams(&mut self) -> Result<(), HftError> {
        self.execution_streams.clear();
        if self.execution_clients.is_empty() {
            info!("没有执行客户端需要准备回报流");
            return Ok(());
        }

        for (idx, client) in self.execution_clients.iter().enumerate() {
            match client.execution_stream().await {
                Ok(stream) => {
                    let indexed = stream
                        .map(move |result| IndexedExecutionStreamItem::Event {
                            client_idx: idx,
                            result,
                        })
                        .chain(futures::stream::once(async move {
                            IndexedExecutionStreamItem::Completed { client_idx: idx }
                        }));
                    self.execution_streams.push(Box::pin(indexed));
                    debug!("执行客户端 {} 回报流准备完成", idx);
                }
                Err(e) => {
                    error!("执行客户端 {} 回报流准备失败: {}", idx, e);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Private reports outrank every new submission, including submissions already coalesced into
    /// the same queue batch. Drain to a momentary boundary before each order so a disconnect or
    /// reconciliation latch arriving during the previous HTTP await closes the remaining batch.
    pub(super) async fn drain_private_events_before_submission(&mut self) {
        loop {
            while let Ok(command) = self.control_rx.try_recv() {
                self.handle_control_command(command).await;
            }
            let received = self.poll_execution_events().await;
            self.poll_applied_execution_streams().await;
            if received < self.execution_event_batch_limit() {
                break;
            }
        }
        self.enforce_private_stream_truth().await;
    }

    pub(super) fn private_stream_health_is_fresh(
        &self,
        health: &ports::ConnectionHealth,
        now: u64,
    ) -> bool {
        health.connected
            && health.last_heartbeat != 0
            && self.config.private_stream_stale_us != 0
            && now
                .checked_sub(health.last_heartbeat)
                .is_some_and(|age| age <= self.config.private_stream_stale_us)
    }

    /// A connected bit is insufficient evidence. Missing, future, or stale private-stream
    /// heartbeats use the same recovery latch as disconnects and lost execution reports.
    pub(super) async fn enforce_private_stream_truth(&mut self) {
        for client_idx in 0..self.execution_clients.len() {
            if self.execution_clients[client_idx].is_simulated_execution() {
                continue;
            }
            let health = self.execution_clients[client_idx].health().await;
            if !self.private_stream_health_is_fresh(&health, now_micros())
                && (!self.stream_recovery_pending || self.client_connected[client_idx])
            {
                warn!(
                    client_idx,
                    "private-stream freshness is unproven; execution intake closed"
                );
                self.latch_on_execution_stream_failure(client_idx).await;
            }
        }
        self.cancel_for_stream_uncertainty().await;
    }

    pub(super) async fn cancel_for_stream_uncertainty(&mut self) {
        if !self.stream_cancellations_pending {
            return;
        }
        self.stream_cancellations_pending = false;
        let targets = self.include_worker_tracked_orders(Vec::new(), &CancelScope::All);
        let report = self.dispatch_cancellations(targets).await;
        if !report.is_complete() {
            warn!(
                ?report,
                "stream-uncertainty cancellation requires authoritative reconciliation"
            );
        }
    }

    /// 轮询执行回报流
    pub(super) async fn poll_execution_events(&mut self) -> u32 {
        let mut events_count = 0;
        let batch_limit = self.execution_event_batch_limit();
        while events_count < batch_limit {
            match self.execution_streams.next().now_or_never() {
                Some(Some(IndexedExecutionStreamItem::Event {
                    client_idx,
                    result: Ok(event),
                })) => {
                    let (captured, timing) = self.capture_private_timing(client_idx, &event);
                    if captured {
                        if let Some(timing) = timing {
                            self.queues.send_event_reliable(timing).await;
                            self.stats.events_sent += 1;
                        }
                        events_count += 1;
                        continue;
                    }
                    if !self.private_order_event_matches_client(client_idx, &event) {
                        events_count += 1;
                        continue;
                    }
                    let requires_reconciliation =
                        self.event_requires_reconciliation(client_idx, &event);
                    self.update_connection_tracking(client_idx, &event);
                    self.update_execution_tracking(&event);
                    // Do not poll the adapter stream again until the downstream SPSC has accepted
                    // this event. For replayable adapter batches, that next poll is the delivery
                    // acknowledgement; cancellation during backpressure therefore replays rather
                    // than losing the in-flight event.
                    self.queues.send_event_reliable(event).await;
                    self.stats.events_sent += 1;
                    events_count += 1;
                    if requires_reconciliation {
                        self.attempt_stream_recovery().await;
                    }
                }
                Some(Some(IndexedExecutionStreamItem::Event {
                    client_idx,
                    result: Err(e),
                })) => {
                    warn!("执行回报流错误: {}", e);
                    self.latch_on_execution_stream_failure(client_idx).await;
                    break;
                }
                Some(Some(IndexedExecutionStreamItem::Completed { client_idx })) => {
                    self.handle_execution_stream_completion(client_idx).await;
                    break;
                }
                Some(None) => {
                    // Every production stream emits an explicit per-client Completed item before
                    // SelectAll removes it. Reaching aggregate exhaustion therefore needs no
                    // additional state transition.
                    break;
                }
                None => break,
            }
        }
        events_count
    }

    pub(super) async fn handle_execution_stream_item(
        &mut self,
        item: Option<IndexedExecutionStreamItem>,
    ) {
        match item {
            Some(IndexedExecutionStreamItem::Event {
                client_idx,
                result: Ok(event),
            }) => {
                let (captured, timing) = self.capture_private_timing(client_idx, &event);
                if captured {
                    if let Some(timing) = timing {
                        self.queues.send_event_reliable(timing).await;
                        self.stats.events_sent += 1;
                    }
                    return;
                }
                if !self.private_order_event_matches_client(client_idx, &event) {
                    return;
                }
                let requires_reconciliation =
                    self.event_requires_reconciliation(client_idx, &event);
                self.update_connection_tracking(client_idx, &event);
                self.update_execution_tracking(&event);
                self.queues.send_event_reliable(event).await;
                self.stats.events_sent += 1;
                if requires_reconciliation {
                    self.attempt_stream_recovery().await;
                }
            }
            Some(IndexedExecutionStreamItem::Event {
                client_idx,
                result: Err(error),
            }) => {
                warn!("执行回报流错误: {}", error);
                self.latch_on_execution_stream_failure(client_idx).await;
            }
            Some(IndexedExecutionStreamItem::Completed { client_idx }) => {
                self.handle_execution_stream_completion(client_idx).await;
            }
            None => {}
        }
    }

    pub(super) async fn handle_execution_stream_completion(&mut self, client_idx: usize) {
        let Some(client) = self.execution_clients.get(client_idx) else {
            warn!(client_idx, "unknown execution report stream completed");
            self.latch_stream_recovery();
            return;
        };
        let explicitly_finite = client.execution_stream_may_complete();
        let client_healthy = client.health().await.connected;
        if explicitly_finite && client_healthy {
            warn!(
                client_idx,
                "explicitly finite execution report stream completed while client remains healthy"
            );
            return;
        }

        warn!(
            client_idx,
            explicitly_finite,
            "execution report stream ended without a healthy finite-stream contract"
        );
        self.latch_stream_recovery();
        if let Some(connected) = self.client_connected.get_mut(client_idx) {
            *connected = false;
        }
        self.queues
            .send_event_reliable(ExecutionEvent::ConnectionStatus {
                connected: false,
                timestamp: now_micros(),
            })
            .await;
    }

    pub(super) fn update_connection_tracking(&mut self, client_idx: usize, event: &ExecutionEvent) {
        match event {
            ExecutionEvent::ConnectionStatus { connected, .. } => {
                let barrier_pending = self
                    .client_stream_barriers
                    .get(client_idx)
                    .is_some_and(Option::is_some);
                if !connected || !barrier_pending {
                    if let Some(state) = self.client_connected.get_mut(client_idx) {
                        *state = *connected;
                    }
                }
                if !connected {
                    self.latch_stream_recovery();
                }
            }
            ExecutionEvent::ExecutionStreamBarrier { stream_id, .. } => {
                let is_newer = self
                    .client_latest_stream_id
                    .get_mut(client_idx)
                    .is_some_and(|latest| {
                        if *stream_id > *latest {
                            *latest = *stream_id;
                            true
                        } else {
                            false
                        }
                    });
                if !is_newer {
                    warn!(
                        client_idx,
                        stream_id, "ignored stale execution-stream barrier"
                    );
                    return;
                }
                if let Some(barrier) = self.client_stream_barriers.get_mut(client_idx) {
                    *barrier = Some(*stream_id);
                }
                if let Some(pending) = self.client_engine_ack_pending.get_mut(client_idx) {
                    *pending = None;
                }
                if let Some(state) = self.client_connected.get_mut(client_idx) {
                    *state = false;
                }
                self.latch_stream_recovery();
            }
            ExecutionEvent::ExecutionStreamSynchronized {
                stream_id,
                connected,
                ..
            } => {
                let matches_current = self
                    .client_stream_barriers
                    .get(client_idx)
                    .is_some_and(|barrier| *barrier == Some(*stream_id));
                if matches_current {
                    if let Some(barrier) = self.client_stream_barriers.get_mut(client_idx) {
                        *barrier = None;
                    }
                    if let Some(pending) = self.client_engine_ack_pending.get_mut(client_idx) {
                        *pending = Some(*stream_id);
                    }
                    if let Some(state) = self.client_connected.get_mut(client_idx) {
                        *state = *connected;
                    }
                    self.latch_stream_recovery();
                } else {
                    warn!(
                        client_idx,
                        stream_id, "ignored stale execution-stream synchronization marker"
                    );
                }
            }
            ExecutionEvent::ReconciliationRequired { reason, .. } => {
                error!(
                    client_idx,
                    %reason,
                    "private execution events were missed; intake remains closed until a newer stream generation is engine-applied, otherwise restart is required"
                );
                if let Some(state) = self.client_connected.get_mut(client_idx) {
                    *state = false;
                }
                self.latch_stream_recovery();
            }
            _ => {}
        }
    }

    pub(super) fn event_requires_reconciliation(
        &self,
        client_idx: usize,
        event: &ExecutionEvent,
    ) -> bool {
        match event {
            ExecutionEvent::ConnectionStatus {
                connected: true, ..
            } => {
                self.client_stream_barriers
                    .get(client_idx)
                    .is_some_and(Option::is_none)
                    && self
                        .client_engine_ack_pending
                        .get(client_idx)
                        .is_some_and(Option::is_none)
            }
            ExecutionEvent::ReconciliationRequired { .. } => true,
            _ => false,
        }
    }

    pub(super) fn private_order_event_matches_client(
        &mut self,
        client_idx: usize,
        event: &ExecutionEvent,
    ) -> bool {
        let order_id = match event {
            ExecutionEvent::OrderAck { order_id, .. }
            | ExecutionEvent::Fill { order_id, .. }
            | ExecutionEvent::FeeCharged { order_id, .. }
            | ExecutionEvent::OrderReject { order_id, .. }
            | ExecutionEvent::OrderCompleted { order_id, .. }
            | ExecutionEvent::OrderCanceled { order_id, .. }
            | ExecutionEvent::CancelRejected { order_id, .. }
            | ExecutionEvent::OrderModified { order_id, .. }
            | ExecutionEvent::PrivateOrderTiming { order_id, .. }
            | ExecutionEvent::OrderLifecycleTiming { order_id, .. } => order_id,
            _ => return true,
        };
        let Some(expected_client_idx) = self.order_to_client.get(order_id).copied() else {
            return true;
        };
        if expected_client_idx == client_idx {
            return true;
        }

        error!(
            order_id = %order_id.0,
            expected_client_idx,
            conflicting_client_idx = client_idx,
            "discarded private order event from the wrong execution client"
        );
        self.emergency_latched = true;
        self.latch_stream_recovery();
        false
    }

    pub(super) fn latch_stream_recovery(&mut self) {
        if !self.stream_recovery_pending {
            self.stream_cancellations_pending = true;
        }
        self.in_flight_cancels.clear();
        self.accepting_intents = false;
        self.stream_recovery_pending = true;
        self.recovery_intent_drain_required = true;
    }

    pub(super) fn execution_event_batch_limit(&self) -> u32 {
        self.config
            .batch_size
            .clamp(1, u32::MAX as usize)
            .try_into()
            .expect("execution event batch limit is clamped to u32")
    }

    pub(super) async fn poll_applied_execution_streams(&mut self) -> u32 {
        let mut applied_count = 0;
        let mut should_reconcile = false;
        while let Some(stream_id) = self.queues.try_receive_applied_execution_stream() {
            applied_count += 1;
            let matched_client = self
                .client_engine_ack_pending
                .iter_mut()
                .enumerate()
                .find_map(|(client_idx, pending)| {
                    (*pending == Some(stream_id)).then(|| {
                        *pending = None;
                        client_idx
                    })
                });
            if let Some(client_idx) = matched_client {
                if let Some(client) = self.execution_clients.get(client_idx) {
                    client.acknowledge_execution_stream_applied(stream_id);
                }
                should_reconcile |= self
                    .client_connected
                    .get(client_idx)
                    .copied()
                    .unwrap_or(false);
            } else {
                warn!(
                    stream_id,
                    "ignored stale engine-applied execution-stream acknowledgement"
                );
            }
        }
        if should_reconcile {
            self.attempt_stream_recovery().await;
        }
        applied_count
    }

    pub(super) fn stream_recovery_ready_for_reconcile(&self) -> bool {
        self.stream_recovery_pending
            && self.client_stream_barriers.iter().all(Option::is_none)
            && self.client_engine_ack_pending.iter().all(Option::is_none)
            && self.client_connected.iter().all(|connected| *connected)
    }

    pub(super) async fn attempt_stream_recovery(&mut self) -> bool {
        self.cancel_for_stream_uncertainty().await;
        if !self.stream_recovery_ready_for_reconcile() {
            return false;
        }
        self.last_stream_recovery_attempt = Instant::now();
        self.reconcile_open_orders().await
    }

    pub(super) async fn retry_stream_recovery_if_due(&mut self) -> bool {
        if !self.stream_recovery_ready_for_reconcile()
            || self.last_stream_recovery_attempt.elapsed() < STREAM_RECOVERY_RETRY_INTERVAL
        {
            return false;
        }
        self.attempt_stream_recovery().await;
        true
    }

    pub(super) fn update_execution_tracking(&mut self, event: &ExecutionEvent) {
        match event {
            ExecutionEvent::OrderAck { order_id, .. } => {
                self.pending_acks.remove(order_id);
            }
            ExecutionEvent::Fill {
                order_id,
                quantity,
                fill_id,
                ..
            } => {
                let mut terminal = false;
                if let Some(order) = self.tracked_orders.get_mut(order_id) {
                    if !fill_id.is_empty() && !order.processed_fill_ids.insert(fill_id.clone()) {
                        return;
                    }
                    if quantity.0 >= order.remaining_quantity.0 {
                        if quantity.0 > order.remaining_quantity.0 {
                            warn!(
                                order_id = %order_id.0,
                                fill_quantity = %quantity.0,
                                remaining_quantity = %order.remaining_quantity.0,
                                "fill exceeds locally tracked remaining quantity; execution intake latched"
                            );
                            self.accepting_intents = false;
                            self.emergency_latched = true;
                        }
                        terminal = true;
                    } else {
                        order.remaining_quantity =
                            Quantity(order.remaining_quantity.0 - quantity.0);
                    }
                }
                if terminal {
                    self.pending_acks.remove(order_id);
                    self.order_to_client.remove(order_id);
                    self.order_to_client_order_id.remove(order_id);
                    self.in_flight_cancels.remove(order_id);
                    self.tracked_orders.remove(order_id);
                    self.execution_timelines.remove(order_id);
                    for reconciled in self.reconciled_open_order_ids.values_mut() {
                        reconciled.remove(order_id);
                    }
                }
            }
            ExecutionEvent::CancelRejected { order_id, .. } => {
                self.in_flight_cancels.remove(order_id);
            }
            ExecutionEvent::OrderCanceled { order_id, .. }
            | ExecutionEvent::OrderReject { order_id, .. }
            | ExecutionEvent::OrderCompleted { order_id, .. } => {
                self.pending_acks.remove(order_id);
                self.order_to_client.remove(order_id);
                self.order_to_client_order_id.remove(order_id);
                self.in_flight_cancels.remove(order_id);
                self.tracked_orders.remove(order_id);
                self.execution_timelines.remove(order_id);
                for reconciled in self.reconciled_open_order_ids.values_mut() {
                    reconciled.remove(order_id);
                }
            }
            _ => {}
        }
    }

    pub(super) async fn latch_on_execution_stream_failure(&mut self, client_idx: usize) {
        self.latch_stream_recovery();
        if let Some(connected) = self.client_connected.get_mut(client_idx) {
            *connected = false;
        }
        self.queues
            .send_event_reliable(ExecutionEvent::ConnectionStatus {
                connected: false,
                timestamp: now_micros(),
            })
            .await;
    }
}
