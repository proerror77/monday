use super::reconcile::WorkerReconcileSnapshot;
use super::types::{ClientSelectionStrategy, TrackedOrder};
use super::ExecutionWorker;
use hft_core::{now_micros, AccountId, HftResult, OrderId, Price, Quantity, Symbol, VenueId};
use ports::{classify_cancel_reject, CancelRejectKind, ExecutionEvent, VenueExecutionCapabilities};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use tokio::sync::oneshot;
use tokio::time::{Duration, Instant};
use tracing::{debug, info, warn};

struct PendingCancelDispatch {
    target: CancelTarget,
    client_idx: usize,
    client_order_id: Option<String>,
}

impl ExecutionWorker {
    async fn record_ack_timeout_cancel_outcome(
        &mut self,
        order_id: &OrderId,
        symbol: &Symbol,
        outcome: HftResult<()>,
    ) {
        if let Err(e) = outcome {
            self.in_flight_cancels.remove(order_id);
            tracing::warn!("Ack timeout cancel failed: {} - {}", order_id.0, e);
            let kind = classify_cancel_reject(&e);
            let client_order_id = self.order_to_client_order_id.get(order_id).cloned();
            self.queues
                .send_event_reliable(ExecutionEvent::CancelRejected {
                    order_id: order_id.clone(),
                    client_order_id,
                    reason: e.to_string(),
                    kind,
                    timestamp: now_micros(),
                })
                .await;
            self.stats.events_sent += 1;
            if let Some(pending) = self.pending_acks.get_mut(order_id) {
                pending.submitted_at = Instant::now();
                pending.cancel_sent = false;
            }
        } else {
            tracing::info!(
                "Ack timeout: cancel sent for {} ({})",
                order_id.0,
                symbol.as_str()
            );
        }
    }

    async fn record_cancel_dispatch_outcome(
        &mut self,
        pending: PendingCancelDispatch,
        outcome: HftResult<()>,
        report: &mut CancelDispatchReport,
    ) {
        match outcome {
            Ok(()) => {
                debug!(
                    "取消訂單已提交: {} (client={})",
                    pending.target.order_id.0, pending.client_idx
                );
                report.submitted.push(pending.target.order_id);
            }
            Err(error) => {
                self.in_flight_cancels.remove(&pending.target.order_id);
                let outcome_unknown = Self::submission_outcome_may_be_unknown(&error);
                if outcome_unknown {
                    self.accepting_intents = false;
                    self.emergency_latched = true;
                }
                let kind = classify_cancel_reject(&error);
                let reason = error.to_string();
                self.queues
                    .send_event_reliable(ExecutionEvent::CancelRejected {
                        order_id: pending.target.order_id.clone(),
                        client_order_id: pending.client_order_id,
                        reason: reason.clone(),
                        kind,
                        timestamp: now_micros(),
                    })
                    .await;
                self.stats.events_sent += 1;
                report.failures.push(CancelFailure {
                    order_id: pending.target.order_id,
                    reason,
                    outcome_unknown,
                });
            }
        }
    }

    /// 檢查等待 Ack 的訂單是否超時，嘗試取消（同步改為 async 直接等待撤單）
    pub(super) async fn check_ack_timeouts(&mut self) -> usize {
        if self.pending_acks.is_empty() || self.config.ack_timeout_ms == 0 {
            return 0;
        }
        let now = Instant::now();
        let timeout = Duration::from_millis(self.config.ack_timeout_ms);
        let mut timed_out: Vec<(OrderId, Symbol)> = Vec::new();
        for (order_id, pending) in &mut self.pending_acks {
            if !pending.cancel_sent && now.duration_since(pending.submitted_at) > timeout {
                pending.cancel_sent = true;
                timed_out.push((order_id.clone(), pending.symbol.clone()));
            }
        }

        if !timed_out.is_empty() {
            self.accepting_intents = false;
            self.emergency_latched = true;
        }

        let mut concurrent_batch: Vec<(OrderId, Symbol, usize)> = Vec::new();
        let mut serial_batch: Vec<(OrderId, Symbol, usize)> = Vec::new();
        for (order_id, symbol) in &timed_out {
            if !self.in_flight_cancels.insert(order_id.clone()) {
                continue;
            }
            let client_idx = match self.order_to_client.get(order_id).copied() {
                Some(i) => i,
                None => self.select_client_by_symbol(symbol),
            };
            let Some(client) = self.execution_clients.get(client_idx) else {
                self.in_flight_cancels.remove(order_id);
                continue;
            };
            if client.supports_concurrent_dispatch() {
                concurrent_batch.push((order_id.clone(), symbol.clone(), client_idx));
            } else {
                serial_batch.push((order_id.clone(), symbol.clone(), client_idx));
            }
        }

        if concurrent_batch.len() >= 2 {
            let clients = &self.execution_clients;
            let outcomes = futures::future::join_all(concurrent_batch.iter().map(
                |(order_id, _, client_idx)| clients[*client_idx].cancel_order_concurrent(order_id),
            ))
            .await;
            for ((order_id, symbol, _), outcome) in concurrent_batch.into_iter().zip(outcomes) {
                self.record_ack_timeout_cancel_outcome(&order_id, &symbol, outcome)
                    .await;
            }
        } else {
            serial_batch.extend(concurrent_batch);
        }

        for (order_id, symbol, client_idx) in serial_batch {
            let outcome = self.execution_clients[client_idx]
                .cancel_order(&order_id)
                .await;
            self.record_ack_timeout_cancel_outcome(&order_id, &symbol, outcome)
                .await;
        }
        timed_out.len()
    }

    /// 處理控制指令（取消訂單等）
    pub(super) async fn handle_control_command(&mut self, cmd: ControlCommand) {
        match cmd {
            ControlCommand::CancelOrders {
                targets,
                scope,
                reply,
            } => {
                let targets = self.include_worker_tracked_orders(targets, &scope);
                let report = self.dispatch_cancellations(targets).await;
                let _ = reply.send(report);
            }
            ControlCommand::EnterEmergency { targets, reply } => {
                self.accepting_intents = false;
                self.emergency_latched = true;
                warn!("execution worker intake disabled by emergency control");
                let targets = self.include_worker_tracked_orders(targets, &CancelScope::All);
                let report = self.dispatch_cancellations(targets).await;
                let _ = reply.send(report);
            }
            ControlCommand::Reconcile {
                include_balances,
                include_positions,
                include_recent_fills,
                reply,
            } => {
                let snapshot = self
                    .collect_reconcile_snapshot(
                        include_balances,
                        include_positions,
                        include_recent_fills,
                    )
                    .await;
                self.update_reconciled_open_orders(&snapshot);
                let _ = reply.send(snapshot);
            }
            ControlCommand::SetIntake { enabled, reply } => {
                let result = if enabled && self.emergency_latched {
                    Err("execution intake is emergency-latched; restart required".to_string())
                } else if enabled && self.stream_recovery_pending {
                    Err("execution intake is waiting for private-stream reconciliation".to_string())
                } else {
                    self.operator_intake_enabled = enabled;
                    self.accepting_intents = enabled;
                    if !enabled {
                        // The acknowledgement is a real quiescence barrier: callers may start an
                        // authoritative snapshot only after every already-queued intent has been
                        // rejected under disabled intake.
                        self.reject_queued_intents_for_disabled_intake().await;
                    }
                    Ok(())
                };
                let _ = reply.send(result);
            }
            ControlCommand::ReplaceOrder {
                order_id,
                symbol,
                new_quantity,
                new_price,
                reply,
            } => {
                info!("控制指令: 替換訂單 {}", order_id.0);
                let replacement =
                    self.validate_replacement(&order_id, &symbol, new_quantity, new_price);
                let result = match replacement {
                    Ok(client_idx) => {
                        let Some(client) = self.execution_clients.get_mut(client_idx) else {
                            let _ = reply
                                .send(Err(format!("no execution client for order {}", order_id.0)));
                            return;
                        };
                        match client
                            .modify_order(&order_id, new_quantity, new_price)
                            .await
                        {
                            Ok(new_venue_order_id) if new_venue_order_id.0.trim().is_empty() => {
                                self.accepting_intents = false;
                                self.emergency_latched = true;
                                self.reject_queued_intents_for_disabled_intake().await;
                                Err(format!(
                                    "order replacement returned an empty venue order id for {}; execution intake latched and reconciliation required",
                                    order_id.0
                                ))
                            }
                            Ok(new_venue_order_id) => {
                                if let Some(order) = self.tracked_orders.get_mut(&order_id) {
                                    if let Some(quantity) = new_quantity {
                                        order.remaining_quantity = quantity;
                                    }
                                    if let Some(price) = new_price {
                                        order.limit_price = Some(price);
                                    }
                                }
                                debug!(
                                    "替換訂單成功: {} (venue_order_id={}, client={})",
                                    order_id.0, new_venue_order_id.0, client_idx
                                );
                                Ok(())
                            }
                            Err(e) => {
                                let outcome_unknown = Self::submission_outcome_may_be_unknown(&e);
                                if outcome_unknown {
                                    self.accepting_intents = false;
                                    self.emergency_latched = true;
                                    self.reject_queued_intents_for_disabled_intake().await;
                                }
                                warn!(
                                    "替換訂單失敗: {} - {} (client={})",
                                    order_id.0, e, client_idx
                                );
                                if outcome_unknown {
                                    Err(format!(
                                        "order replacement outcome is unknown; execution intake latched and reconciliation required: {e}"
                                    ))
                                } else {
                                    Err(e.to_string())
                                }
                            }
                        }
                    }
                    Err(reason) => Err(reason),
                };
                let _ = reply.send(result);
            }
        }
    }

    pub(super) fn validate_replacement(
        &self,
        order_id: &OrderId,
        symbol: &Symbol,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
    ) -> Result<usize, String> {
        if !self.accepting_intents || self.emergency_latched || self.stream_recovery_pending {
            return Err(
                "execution intake is disabled; order replacement requires a healthy reviewed state"
                    .to_string(),
            );
        }
        let tracked = self.tracked_orders.get(order_id).ok_or_else(|| {
            format!(
                "order {} is not tracked by the execution worker",
                order_id.0
            )
        })?;
        if &tracked.symbol != symbol {
            return Err(format!(
                "replacement symbol mismatch for {}: expected {}, got {}",
                order_id.0,
                tracked.symbol.as_str(),
                symbol.as_str()
            ));
        }
        if let Some(quantity) = new_quantity {
            if quantity.0 <= rust_decimal::Decimal::ZERO {
                return Err("replacement quantity must be positive".to_string());
            }
            if quantity.0 > tracked.remaining_quantity.0 {
                return Err(format!(
                    "replacement quantity cannot increase from {} to {} without a new risk-reviewed intent",
                    tracked.remaining_quantity.0, quantity.0
                ));
            }
        }
        if let Some(price) = new_price {
            if price.0 <= rust_decimal::Decimal::ZERO {
                return Err("replacement price must be positive".to_string());
            }
            let current = tracked.limit_price.ok_or_else(|| {
                "order replacement cannot change price without a tracked limit price".to_string()
            })?;
            let increases_risk = match tracked.side {
                hft_core::Side::Buy => price.0 > current.0,
                hft_core::Side::Sell => price.0 < current.0,
            };
            if increases_risk {
                return Err(format!(
                    "replacement price {} is more aggressive than {}; cancel and submit a new risk-reviewed intent",
                    price.0, current.0
                ));
            }
        }

        let client_idx = self.select_client_for_cancel(&CancelTarget {
            order_id: order_id.clone(),
            symbol: symbol.clone(),
            venue: tracked.venue,
            account_id: tracked.account_id.clone(),
        })?;
        let caps = self.capabilities_for_client(client_idx);
        if !caps.supports_native_modify {
            return Err(format!(
                "venue {} does not support native order modify; cancel and resubmit instead",
                caps.venue
            ));
        }
        Ok(client_idx)
    }

    pub(super) fn capabilities_for_client(&self, client_idx: usize) -> VenueExecutionCapabilities {
        if let Some(client) = self.execution_clients.get(client_idx) {
            let caps = client.execution_capabilities();
            if caps.venue != VenueId::MOCK {
                return caps;
            }
        }
        self.venue_for_client(client_idx)
            .map(VenueExecutionCapabilities::for_venue)
            .unwrap_or_else(|| VenueExecutionCapabilities::for_venue(VenueId::MOCK))
    }

    pub(super) fn include_worker_tracked_orders(
        &self,
        mut targets: Vec<CancelTarget>,
        scope: &CancelScope,
    ) -> Vec<CancelTarget> {
        let mut known = targets
            .iter()
            .map(|target| target.order_id.clone())
            .collect::<HashSet<_>>();
        for (order_id, metadata) in &self.tracked_orders {
            if !scope.matches(metadata) {
                continue;
            }
            if !known.insert(order_id.clone()) {
                continue;
            }
            targets.push(CancelTarget {
                order_id: order_id.clone(),
                symbol: metadata.symbol.clone(),
                venue: metadata.venue,
                account_id: metadata.account_id.clone(),
            });
        }
        targets
    }

    pub(super) async fn dispatch_cancellations(
        &mut self,
        targets: Vec<CancelTarget>,
    ) -> CancelDispatchReport {
        let mut seen_batch = HashSet::with_capacity(targets.len());
        let filtered: Vec<CancelTarget> = targets
            .into_iter()
            .filter(|target| {
                !self.in_flight_cancels.contains(&target.order_id)
                    && seen_batch.insert(target.order_id.clone())
            })
            .collect();
        let mut report = CancelDispatchReport {
            requested: filtered.len(),
            ..Default::default()
        };
        info!("控制指令: 取消 {} 個訂單", report.requested);

        let mut concurrent_batch: Vec<PendingCancelDispatch> = Vec::new();
        let mut serial_batch: Vec<PendingCancelDispatch> = Vec::new();

        for target in filtered {
            let client_order_id = self.order_to_client_order_id.get(&target.order_id).cloned();
            let client_idx = match self.select_client_for_cancel(&target) {
                Ok(client_idx) => client_idx,
                Err(reason) => {
                    self.queues
                        .send_event_reliable(ExecutionEvent::CancelRejected {
                            order_id: target.order_id.clone(),
                            client_order_id,
                            reason: reason.clone(),
                            kind: CancelRejectKind::Other,
                            timestamp: now_micros(),
                        })
                        .await;
                    self.stats.events_sent += 1;
                    report.failures.push(CancelFailure {
                        order_id: target.order_id,
                        reason,
                        outcome_unknown: false,
                    });
                    continue;
                }
            };
            let Some(client) = self.execution_clients.get(client_idx) else {
                let reason = format!("execution client index {client_idx} is unavailable");
                self.queues
                    .send_event_reliable(ExecutionEvent::CancelRejected {
                        order_id: target.order_id.clone(),
                        client_order_id,
                        reason: reason.clone(),
                        kind: CancelRejectKind::Other,
                        timestamp: now_micros(),
                    })
                    .await;
                self.stats.events_sent += 1;
                report.failures.push(CancelFailure {
                    order_id: target.order_id,
                    reason,
                    outcome_unknown: false,
                });
                continue;
            };

            self.in_flight_cancels.insert(target.order_id.clone());
            let pending = PendingCancelDispatch {
                target,
                client_idx,
                client_order_id,
            };
            if client.supports_concurrent_dispatch() {
                concurrent_batch.push(pending);
            } else {
                serial_batch.push(pending);
            }
        }

        if concurrent_batch.len() >= 2 {
            let clients = &self.execution_clients;
            let outcomes = futures::future::join_all(concurrent_batch.iter().map(|pending| {
                clients[pending.client_idx].cancel_order_concurrent(&pending.target.order_id)
            }))
            .await;
            for (pending, outcome) in concurrent_batch.into_iter().zip(outcomes) {
                self.record_cancel_dispatch_outcome(pending, outcome, &mut report)
                    .await;
            }
        } else {
            serial_batch.extend(concurrent_batch);
        }

        for pending in serial_batch {
            let outcome = self.execution_clients[pending.client_idx]
                .cancel_order(&pending.target.order_id)
                .await;
            self.record_cancel_dispatch_outcome(pending, outcome, &mut report)
                .await;
        }

        report
    }

    pub(super) fn select_client_for_cancel(&self, target: &CancelTarget) -> Result<usize, String> {
        if let Some(client_idx) = self.order_to_client.get(&target.order_id).copied() {
            return Ok(client_idx);
        }
        if let Some(account_id) = &target.account_id {
            if let Some(client_idx) = self.account_to_client.get(account_id).copied() {
                return Ok(client_idx);
            }
        }
        if let Some(venue) = target.venue {
            if let Some(client_idx) = self.venue_to_client.get(&venue).copied() {
                return Ok(client_idx);
            }
        }
        if self.execution_clients.len() == 1 {
            return Ok(0);
        }
        Err(format!(
            "cannot route cancellation for {} across {} execution clients",
            target.order_id.0,
            self.execution_clients.len()
        ))
    }

    pub(super) fn select_client_by_symbol(&self, symbol: &Symbol) -> usize {
        if self.execution_clients.is_empty() {
            return 0;
        }
        match self.config.client_selection {
            ClientSelectionStrategy::ConsistentHash => {
                let mut hash: u32 = 2166136261;
                for b in symbol.as_str().as_bytes() {
                    hash ^= *b as u32;
                    hash = hash.wrapping_mul(16777619);
                }
                (hash as usize) % self.execution_clients.len()
            }
            ClientSelectionStrategy::RoundRobin => {
                let current = self.round_robin_counter.load(Ordering::Relaxed);
                current % self.execution_clients.len()
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum CancelScope {
    Explicit,
    All,
    Filter {
        symbol: Option<Symbol>,
        venue: Option<VenueId>,
    },
    Strategy(String),
}

impl CancelScope {
    pub(super) fn matches(&self, order: &TrackedOrder) -> bool {
        match self {
            Self::Explicit => false,
            Self::All => true,
            Self::Filter { symbol, venue } => {
                symbol.as_ref().is_none_or(|value| &order.symbol == value)
                    && venue.is_none_or(|value| order.venue == Some(value))
            }
            Self::Strategy(strategy_id) => order.strategy_id == *strategy_id,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CancelTarget {
    pub order_id: OrderId,
    pub symbol: Symbol,
    pub venue: Option<VenueId>,
    pub account_id: Option<AccountId>,
}

#[derive(Debug, Clone)]
pub struct CancelFailure {
    pub order_id: OrderId,
    pub reason: String,
    pub outcome_unknown: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CancelDispatchReport {
    pub requested: usize,
    pub submitted: Vec<OrderId>,
    pub failures: Vec<CancelFailure>,
}

impl CancelDispatchReport {
    pub fn is_complete(&self) -> bool {
        self.failures.is_empty() && self.submitted.len() == self.requested
    }
}

/// 執行控制指令
#[derive(Debug)]
pub enum ControlCommand {
    CancelOrders {
        targets: Vec<CancelTarget>,
        scope: CancelScope,
        reply: oneshot::Sender<CancelDispatchReport>,
    },
    EnterEmergency {
        targets: Vec<CancelTarget>,
        reply: oneshot::Sender<CancelDispatchReport>,
    },
    Reconcile {
        include_balances: bool,
        include_positions: bool,
        include_recent_fills: bool,
        reply: oneshot::Sender<WorkerReconcileSnapshot>,
    },
    SetIntake {
        enabled: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// 替換/修改訂單（優先嘗試 modify，失敗時由上層決策是否 Cancel/Replace）
    ReplaceOrder {
        order_id: hft_core::OrderId,
        symbol: Symbol,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
        reply: oneshot::Sender<Result<(), String>>,
    },
}
