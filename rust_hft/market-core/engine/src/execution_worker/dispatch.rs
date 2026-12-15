//! Scoped network futures own no order state. Only the worker applies outcomes.
//! An adapter may be shared only for the lifetime of its opted-in WS requests.
use super::control::PendingCancelDispatch;
use super::submission::AdmittedIntent;
use super::types::{IndexedExecutionStream, IndexedExecutionStreamItem};
use super::{CancelDispatchReport, CancelScope, CancelTarget, ControlCommand, ExecutionWorker};
use futures::{stream::FuturesUnordered, StreamExt};
use hft_core::{HftError, HftResult, OrderId};
use ports::{ExecutionClient, ExecutionSubmissionAttempt};
use rustc_hash::FxHashMap;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const MAX_DEFERRED_CONTROLS: usize = 64;

fn reject_overflow(command: ControlCommand) {
    let reason = "execution control backlog saturated; intake latched";
    match command {
        ControlCommand::SetIntake { reply, .. } | ControlCommand::ReplaceOrder { reply, .. } => {
            let _ = reply.send(Err(reason.into()));
        }
        ControlCommand::Reconcile { reply, .. } => {
            // An empty client set is explicitly incomplete, never a flat account.
            let _ = reply.send(Default::default());
        }
        ControlCommand::CancelOrders { targets, reply, .. }
        | ControlCommand::EnterEmergency { targets, reply } => {
            let _ = reply.send(CancelDispatchReport {
                requested: targets.len().max(1),
                failures: targets
                    .into_iter()
                    .map(|target| super::CancelFailure {
                        order_id: target.order_id,
                        reason: reason.into(),
                        outcome_unknown: false,
                    })
                    .collect(),
                ..Default::default()
            });
        }
    }
}

struct CancelJob {
    pending: PendingCancelDispatch,
    ack_timeout: bool,
}

#[derive(Default)]
pub(super) struct CancelBatch {
    sequence: FxHashMap<OrderId, usize>,
    concurrent: VecDeque<CancelJob>,
    serial: Vec<CancelJob>,
    pub(super) report: CancelDispatchReport,
}

impl CancelBatch {
    pub(super) fn reserve(&mut self, id: &OrderId) -> bool {
        let index = self.sequence.len();
        if self.sequence.contains_key(id) {
            return false;
        }
        self.sequence.insert(id.clone(), index);
        self.report.requested += 1;
        true
    }

    pub(super) fn push(
        &mut self,
        worker: &ExecutionWorker,
        pending: PendingCancelDispatch,
        ack_timeout: bool,
    ) {
        let concurrent =
            worker.execution_clients[pending.client_idx].supports_concurrent_dispatch();
        let job = CancelJob {
            pending,
            ack_timeout,
        };
        if concurrent {
            self.concurrent.push_back(job);
        } else {
            self.serial.push(job);
        }
    }

    fn finish(mut self) -> CancelDispatchReport {
        self.report
            .submitted
            .sort_unstable_by_key(|id| self.sequence[id]);
        self.report
            .failures
            .sort_unstable_by_key(|f| self.sequence[&f.order_id]);
        self.report
    }
}

async fn cancel(
    client: Arc<dyn ExecutionClient>,
    job: CancelJob,
    lane: usize,
) -> (CancelJob, usize, HftResult<()>) {
    let result = client
        .cancel_order_concurrent(&job.pending.target.order_id)
        .await;
    (job, lane, result)
}

impl ExecutionWorker {
    /// Defer an ordinary command until the current operation is quiescent.
    /// At capacity, latch before the next send and signal explicit overload.
    /// A true return asks the caller to poll I/O before reading more control traffic.
    pub(super) fn defer_control(&mut self, command: ControlCommand) -> bool {
        if matches!(command, ControlCommand::SetIntake { enabled: false, .. }) {
            self.operator_intake_enabled = false;
            self.accepting_intents = false;
        }
        let overflow = self.deferred_controls.len() >= MAX_DEFERRED_CONTROLS;
        if overflow {
            reject_overflow(command);
        } else {
            self.deferred_controls.push_back(command);
        }
        if self.deferred_controls.len() == MAX_DEFERRED_CONTROLS {
            self.emergency_latched = true;
            self.operator_intake_enabled = false;
            self.accepting_intents = false;
        }
        overflow
    }

    async fn finish_cancel(
        &mut self,
        job: CancelJob,
        result: HftResult<()>,
        report: &mut CancelDispatchReport,
    ) {
        if job.ack_timeout && result.is_err() {
            if let Some(ack) = self.pending_acks.get_mut(&job.pending.target.order_id) {
                ack.submitted_at = tokio::time::Instant::now();
                ack.cancel_sent = false;
            }
        }
        self.record_cancel_dispatch_outcome(job.pending, result, report)
            .await;
    }

    // Never poll a replayable stream past an unacknowledged item. A venue may assign the
    // definitive ID only in the placement response, so an unknown ID waits for binding.
    fn needs_binding(&self, item: &IndexedExecutionStreamItem, pending: &[usize]) -> bool {
        matches!(item, IndexedExecutionStreamItem::Event { result: Ok(event), client_idx }
            if pending.get(*client_idx).is_some_and(|count| *count > 0) && Self::private_order_id(event).is_some_and(|id| !self.order_to_client.contains_key(id)))
    }

    async fn protect_orders(
        &mut self,
        mut targets: Vec<CancelTarget>,
        lanes: &mut [CancelBatch; 2],
    ) {
        // Promote queued overlaps into the reserved capacity. The original request
        // still owns the result, and the protective report also includes that result.
        let [original, protective] = lanes;
        targets.retain(|target| {
            if original.sequence.contains_key(&target.order_id) {
                protective.reserve(&target.order_id);
                false
            } else {
                true
            }
        });
        let waiting = std::mem::take(&mut original.concurrent);
        for job in waiting {
            if protective
                .sequence
                .contains_key(&job.pending.target.order_id)
            {
                protective.concurrent.push_back(job);
            } else {
                original.concurrent.push_back(job);
            }
        }
        self.prepare_cancels(targets, &mut lanes[1]).await;
    }

    pub(super) async fn drive_dispatch(
        &mut self,
        batch: &mut Vec<AdmittedIntent>,
        initial: CancelBatch,
    ) -> CancelDispatchReport {
        let limit = self.config.batch_size.max(1);
        // A ready future can win before another one is polled for the first time.
        // Suppress only unstarted sends. Once polled, always drain the venue future.
        let sending = AtomicBool::new(self.accepting_intents);
        let mut pending = smallvec::SmallVec::<[usize; 8]>::new();
        pending.resize(self.execution_clients.len(), 0);
        let mut placements = FuturesUnordered::new();
        for admitted in batch.drain(..) {
            pending[admitted.client_idx] += 1;
            let client = Arc::clone(&self.execution_clients[admitted.client_idx]);
            let sending = &sending;
            placements.push(async move {
                if !sending.load(Ordering::Relaxed) {
                    let attempt = ExecutionSubmissionAttempt::without_transport_timing(Err(
                        HftError::SubmissionNotAttempted("intake closed before WS dispatch".into()),
                    ));
                    return (admitted, attempt);
                }
                let attempt = client
                    .place_order_envelope_traced_concurrent(&admitted.envelope)
                    .await;
                (admitted, attempt)
            });
        }

        // Separate report ownership. A priority stop cannot change the result of the
        // original command. New protective cancels get the next available dispatch slot.
        let mut lanes = [initial, CancelBatch::default()];
        let mut cancels = FuturesUnordered::new();
        let mut active = [0usize; 2];
        let mut emergency_reply = None;
        let mut protecting = false;
        let mut held: Vec<(IndexedExecutionStreamItem, IndexedExecutionStream)> = Vec::new();
        let mut control_open = true;
        let mut poll_io = false;
        loop {
            let mut index = 0;
            while index < held.len() {
                if self.needs_binding(&held[index].0, &pending) {
                    index += 1;
                    continue;
                }
                let (item, source) = held.swap_remove(index);
                if self.apply_stream_item(Some(item)).await && self.stream_recovery_pending {
                    self.last_stream_recovery_attempt =
                        tokio::time::Instant::now() - super::types::STREAM_RECOVERY_RETRY_INTERVAL;
                }
                self.execution_streams.push(source);
            }
            if self.stream_cancellations_pending {
                self.stream_cancellations_pending = false;
                protecting = true;
                let targets = self.include_worker_tracked_orders(Vec::new(), &CancelScope::All);
                self.protect_orders(targets, &mut lanes).await;
            }
            // Reserve independent capacity for a stop even if every ordinary slot is busy.
            for lane in [1, 0] {
                while active[lane] < limit {
                    let Some(job) = lanes[lane].concurrent.pop_front() else {
                        break;
                    };
                    let client = Arc::clone(&self.execution_clients[job.pending.client_idx]);
                    cancels.push(cancel(client, job, lane));
                    active[lane] += 1;
                }
            }
            if placements.is_empty() && cancels.is_empty() {
                break;
            }

            sending.store(self.accepting_intents, Ordering::Relaxed);
            let read_control = control_open && !poll_io;
            poll_io = false;
            tokio::select! {
                biased;
                // Preserve FIFO for non-urgent operations and quiescence acknowledgements.
                // Do not create another unbounded control queue behind a slow adapter.
                command = async {
                    // A cooperative budget yield must not let an unstarted send bypass
                    // a control already in the channel.
                    match self.control_rx.try_recv() {
                        Ok(command) => Some(command),
                        Err(_) => self.control_rx.recv().await,
                    }
                }, if read_control => {
                    match command {
                        Some(ControlCommand::EnterEmergency { targets, reply }) if emergency_reply.is_none() => {
                            self.emergency_latched = true;
                            self.accepting_intents = false;
                            protecting = true;
                            emergency_reply = Some(reply);
                            let targets = self.include_worker_tracked_orders(targets, &CancelScope::All);
                            self.protect_orders(targets, &mut lanes).await;
                        }
                        Some(command) => poll_io = self.defer_control(command),
                        None => control_open = false,
                    }
                }
                Some((job, lane, result)) = cancels.next(), if !cancels.is_empty() => {
                    active[lane] -= 1;
                    let owner = if lanes[0].sequence.contains_key(&job.pending.target.order_id) {0} else {lane};
                    self.finish_cancel(job, result, &mut lanes[owner].report).await;
                }
                Some((admitted, attempt)) = placements.next(), if !placements.is_empty() => {
                    pending[admitted.client_idx] -= 1;
                    let late_id = protecting.then(|| attempt.outcome.as_ref().unwrap_or(&admitted.trace_id).clone());
                    self.record_submission_attempt(admitted, attempt).await;
                    if let Some(order_id) = late_id {
                        if let Some(order) = self.tracked_orders.get(&order_id) {
                            let target = CancelTarget {
                                order_id, symbol: order.symbol.clone(), venue: order.venue, account_id: order.account_id.clone(),
                            };
                            self.prepare_cancels(vec![target], &mut lanes[1]).await;
                        }
                    }
                }
                Some(item) = self.execution_streams.next_with_source(), if !self.execution_streams.is_empty() => {
                    held.push(item);
                }
                _ = std::future::ready(()), if !read_control && control_open => {}
            }
        }

        for lane in lanes.iter_mut().rev() {
            for job in std::mem::take(&mut lane.serial) {
                let result = self
                    .exclusive_client(job.pending.client_idx)
                    .cancel_order(&job.pending.target.order_id)
                    .await;
                self.finish_cancel(job, result, &mut lane.report).await;
            }
        }
        let [initial, protection] = lanes;
        let initial = initial.finish();
        let mut protection = protection;
        for id in &initial.submitted {
            if protection.sequence.contains_key(id) {
                protection.report.submitted.push(id.clone());
            }
        }
        for failure in &initial.failures {
            if protection.sequence.contains_key(&failure.order_id) || emergency_reply.is_some() {
                protection.reserve(&failure.order_id);
                protection.report.failures.push(failure.clone());
            }
        }
        let protection = protection.finish();
        if let Some(reply) = emergency_reply {
            let _ = reply.send(protection);
        } else if !protection.is_complete() {
            tracing::warn!(
                ?protection,
                "protective cancellation requires reconciliation"
            );
        }
        initial
    }
}
