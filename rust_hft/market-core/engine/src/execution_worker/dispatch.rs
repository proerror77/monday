//! Scoped network futures own no order state. Only the worker applies outcomes.
//! An adapter may be shared only for the lifetime of its opted-in WS requests.
use super::control::PendingCancelDispatch;
use super::submission::AdmittedIntent;
use super::types::IndexedExecutionStreamItem;
use super::{CancelDispatchReport, CancelScope, CancelTarget, ControlCommand, ExecutionWorker};
use futures::{stream::FuturesUnordered, StreamExt};
use hft_core::{HftError, HftResult, OrderId};
use ports::{ExecutionClient, ExecutionSubmissionAttempt};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

struct CancelJob {
    pending: PendingCancelDispatch,
    ack_timeout: bool,
}

#[derive(Default)]
pub(super) struct CancelBatch {
    sequence: HashMap<OrderId, usize>,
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
    fn needs_binding(&self, item: &IndexedExecutionStreamItem) -> bool {
        matches!(item, IndexedExecutionStreamItem::Event { result: Ok(event), .. }
            if Self::private_order_id(event).is_some_and(|id| !self.order_to_client.contains_key(id)))
    }

    async fn protect_orders(
        &mut self,
        mut targets: Vec<CancelTarget>,
        lanes: &mut [CancelBatch; 2],
    ) {
        // Recovery clears the long-lived cancel guard. The active command still owns its
        // network futures and will contribute any failure to the emergency report.
        targets.retain(|target| !lanes[0].sequence.contains_key(&target.order_id));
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
        let mut placements = FuturesUnordered::new();
        for admitted in batch.drain(..) {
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
        let mut held = None;
        let mut control_open = true;
        loop {
            if let Some(item) = held.take() {
                if placements.is_empty() || !self.needs_binding(&item) {
                    if self.apply_stream_item(Some(item)).await && self.stream_recovery_pending {
                        self.last_stream_recovery_attempt = tokio::time::Instant::now()
                            - super::types::STREAM_RECOVERY_RETRY_INTERVAL;
                    }
                } else {
                    held = Some(item);
                }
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
            tokio::select! {
                biased;
                // Preserve FIFO for non-urgent operations and quiescence acknowledgements.
                // Do not create another unbounded control queue behind a slow adapter.
                command = self.control_rx.recv(), if control_open && self.deferred_controls.len() < 64 => {
                    match command {
                        Some(ControlCommand::EnterEmergency { targets, reply }) if emergency_reply.is_none() => {
                            self.emergency_latched = true;
                            self.accepting_intents = false;
                            protecting = true;
                            emergency_reply = Some(reply);
                            let targets = self.include_worker_tracked_orders(targets, &CancelScope::All);
                            self.protect_orders(targets, &mut lanes).await;
                        }
                        Some(command) => {
                            if matches!(command, ControlCommand::SetIntake {enabled: false, ..}) {
                                self.operator_intake_enabled = false;
                                self.accepting_intents = false;
                            }
                            self.deferred_controls.push_back(command);
                        }
                        None => control_open = false,
                    }
                }
                Some((job, lane, result)) = cancels.next(), if !cancels.is_empty() => {
                    active[lane] -= 1;
                    self.finish_cancel(job, result, &mut lanes[lane].report).await;
                }
                Some((admitted, attempt)) = placements.next(), if !placements.is_empty() => {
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
                item = self.execution_streams.next(), if held.is_none() && !self.execution_streams.is_empty() => {
                    held = item;
                }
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
        let mut protection = protection.finish();
        if let Some(reply) = emergency_reply {
            // Targets already covered by the active command were deduplicated. Its
            // failures must still prevent the emergency caller from claiming success.
            for failure in &initial.failures {
                if !protection.submitted.contains(&failure.order_id)
                    && !protection
                        .failures
                        .iter()
                        .any(|f| f.order_id == failure.order_id)
                {
                    protection.requested += 1;
                    protection.failures.push(failure.clone());
                }
            }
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
