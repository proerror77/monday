use super::{CancelScope, ControlCommand, ExecutionWorker};
use futures::FutureExt;
use hft_core::{now_micros, AccountId, HftError, ProductType, VenueId};
use ports::{
    AccountBalance, AccountExecutionAdmission, AccountExecutionEnvironment,
    AssetInventoryCapability, AssetInventoryRecord, CancellableOrderRef, OpenOrder,
};
use rustc_hash::FxHashMap;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub struct ClientReconcileSnapshot {
    pub client_index: usize,
    pub venue: Option<VenueId>,
    pub account_id: Option<AccountId>,
    /// Runtime account environment bound to this client by the unified admission contract.
    pub account_environment: Option<AccountExecutionEnvironment>,
    /// Opaque, runtime-owned account admission evidence. This is never supplied by an adapter.
    pub account_admission: Option<AccountExecutionAdmission>,
    pub open_orders: Result<Vec<OpenOrder>, HftError>,
    pub cancellable_orders: Result<Vec<CancellableOrderRef>, HftError>,
    pub balances: Option<Result<Vec<AccountBalance>, HftError>>,
    pub positions: Option<Result<Vec<ports::Position>, HftError>>,
    pub recent_fills: Option<Result<Vec<ports::AccountFill>, HftError>>,
    /// Capability and raw asset inventory are carried together so Spot assets cannot be
    /// mistaken for derivatives positions or accepted without an explicit venue declaration.
    pub asset_inventory_capability: Option<AssetInventoryCapability>,
    pub asset_inventory: Option<Result<Vec<AssetInventoryRecord>, HftError>>,
}

impl Default for ClientReconcileSnapshot {
    fn default() -> Self {
        Self {
            client_index: 0,
            venue: None,
            account_id: None,
            account_environment: None,
            account_admission: None,
            open_orders: Ok(Vec::new()),
            cancellable_orders: Ok(Vec::new()),
            balances: None,
            positions: None,
            recent_fills: None,
            asset_inventory_capability: None,
            asset_inventory: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkerReconcileSnapshot {
    pub clients: Vec<ClientReconcileSnapshot>,
}

impl WorkerReconcileSnapshot {
    pub(crate) fn account_id(&self) -> Option<AccountId> {
        let mut clients = self.clients.iter();
        let account_id = clients.next()?.account_id.as_ref()?;
        clients
            .all(|client| client.account_id.as_ref() == Some(account_id))
            .then(|| account_id.clone())
    }

    pub fn is_complete(&self) -> bool {
        !self.clients.is_empty()
            && self.clients.iter().all(|client| {
                client.open_orders.is_ok()
                    && client.cancellable_orders.is_ok()
                    && client
                        .balances
                        .as_ref()
                        .is_none_or(|balances| balances.is_ok())
                    && client
                        .positions
                        .as_ref()
                        .is_none_or(|positions| positions.is_ok())
                    && client
                        .recent_fills
                        .as_ref()
                        .is_none_or(|fills| fills.is_ok())
            })
    }

    pub(crate) fn resolved_asset_inventory_capability(
        client: &ClientReconcileSnapshot,
    ) -> AssetInventoryCapability {
        client
            .asset_inventory_capability
            .unwrap_or(AssetInventoryCapability::Unsupported)
    }

    pub fn account_holdings_complete(&self) -> bool {
        !self.clients.is_empty()
            && self.clients.iter().all(|client| {
                match Self::resolved_asset_inventory_capability(client) {
                    AssetInventoryCapability::PositionSnapshotRequired => client
                        .positions
                        .as_ref()
                        .is_some_and(|result| result.is_ok()),
                    AssetInventoryCapability::AuthoritativeAssetInventory {
                        product_type: ProductType::Spot,
                    } => client.asset_inventory.as_ref().is_some_and(|result| {
                        result.as_ref().is_ok_and(|records| {
                            records.iter().all(|record| record.validate().is_ok())
                        })
                    }),
                    AssetInventoryCapability::AuthoritativeAssetInventory { .. }
                    | AssetInventoryCapability::Unsupported => false,
                }
            })
    }
}

impl ExecutionWorker {
    /// Reject one bounded queue batch while recovery stays fail-closed. Recovery must not spin in
    /// an unbounded drain loop because a continuously producing engine could otherwise prevent the
    /// worker from ever polling its private report stream again.
    pub(super) async fn reject_one_queued_intent_batch_for_recovery(&mut self) -> bool {
        let mut queued = Vec::new();
        self.queues.receive_envelopes_into(&mut queued);
        self.stats.intents_processed += queued.len() as u64;
        for envelope in queued.drain(..) {
            self.reject_for_disabled_intake(&envelope).await;
        }
        !self.queues.has_pending_intents()
    }

    /// Periodic worker-side capability check. OMS comparison is performed by
    /// `ExecutionControlHandle`, which owns access to the engine's local truth.
    pub(super) async fn reconcile_open_orders(&mut self) -> bool {
        self.cancel_for_stream_uncertainty().await;
        let Some(snapshot) = self.collect_reconcile_snapshot(false, false, false).await else {
            return false;
        };
        let complete = snapshot.is_complete();
        self.update_reconciled_open_orders(&snapshot);
        if !complete {
            warn!("對帳快照不完整；系統不得將未知狀態視為無未結訂單");
        }
        let clients_currently_healthy =
            !self.stream_recovery_pending || self.execution_clients_currently_healthy().await;
        if self.stream_recovery_pending
            && complete
            && clients_currently_healthy
            && self.client_connected.iter().all(|connected| *connected)
            && self.client_stream_barriers.iter().all(Option::is_none)
            && self.client_engine_ack_pending.iter().all(Option::is_none)
            && self.recovery_snapshot_matches(&snapshot)
        {
            if self.recovery_intent_drain_required {
                // Any intent queued before the engine-applied stream watermark was produced from
                // stale account state. Drain one bounded batch per pass so a continuous producer
                // cannot starve private-report polling; remain closed and retry until FIFO empty.
                if !self.reject_one_queued_intent_batch_for_recovery().await {
                    return complete;
                }
            }
            if self.execution_clients_currently_healthy().await {
                self.recovery_intent_drain_required = false;
                self.stream_recovery_pending = false;
                if self.operator_intake_enabled && !self.emergency_latched {
                    self.accepting_intents = true;
                    info!("private execution streams reconciled; execution intake restored");
                }
            }
        }
        complete
    }

    pub(super) fn update_reconciled_open_orders(&mut self, snapshot: &WorkerReconcileSnapshot) {
        if !snapshot.is_complete() {
            self.reconciled_open_order_ids.clear();
            return;
        }
        let mut reconciled = FxHashMap::default();
        for client in &snapshot.clients {
            let (Some(account_id), Ok(open_orders), Ok(cancellable_orders)) = (
                &client.account_id,
                &client.open_orders,
                &client.cancellable_orders,
            ) else {
                continue;
            };
            let ids = reconciled
                .entry(account_id.clone())
                .or_insert_with(HashSet::new);
            ids.extend(open_orders.iter().map(|order| order.order_id.clone()));
            ids.extend(
                cancellable_orders
                    .iter()
                    .map(|order| order.order_id.clone()),
            );
        }
        self.reconciled_open_order_ids = reconciled;
        self.in_flight_cancels.clear();
    }

    pub(super) async fn execution_clients_currently_healthy(&mut self) -> bool {
        for client in &self.execution_clients {
            let health = client.health().await;
            if client.is_simulated_execution() {
                if !health.connected {
                    return false;
                }
                continue;
            }
            if !self.private_stream_health_is_fresh(&health, now_micros()) {
                return false;
            }
        }
        true
    }

    pub(super) fn recovery_snapshot_matches(&self, snapshot: &WorkerReconcileSnapshot) -> bool {
        for client in &snapshot.clients {
            let Ok(exchange_orders) = &client.open_orders else {
                return false;
            };
            let Ok(cancellable_orders) = &client.cancellable_orders else {
                return false;
            };
            if !cancellable_orders.is_empty() {
                // Conditional/algo orders are intentionally exposed as typed cancellation
                // references.  They must be explicitly cancelled before private-stream recovery
                // can claim a standard OMS snapshot is reconciled.
                return false;
            }
            let local_orders = self
                .tracked_orders
                .iter()
                .filter(|(order_id, _)| {
                    self.order_to_client.get(*order_id).copied() == Some(client.client_index)
                })
                .collect::<Vec<_>>();
            if local_orders.len() != exchange_orders.len() {
                return false;
            }
            for (local_id, local) in local_orders {
                let Some(exchange) = exchange_orders.iter().find(|order| {
                    order.order_id == *local_id
                        || order.client_order_id.as_deref() == Some(local_id.0.as_str())
                }) else {
                    return false;
                };
                if exchange.remaining_quantity != local.remaining_quantity {
                    return false;
                }
            }
        }
        true
    }

    // Older queued read requests cannot prove post-stop state. Preserve FIFO
    // order for other commands and let their original barriers handle replies.
    fn invalidate_pending_snapshots(&mut self) {
        for _ in 0..self.deferred_controls.len() {
            match self.deferred_controls.pop_front() {
                Some(ControlCommand::Reconcile { reply, .. }) => {
                    let _ = reply.send(WorkerReconcileSnapshot::default());
                }
                Some(other) => self.deferred_controls.push_back(other),
                None => break,
            }
        }
    }

    // Only a concurrent adapter can share an outstanding read with dispatch.
    // Finish any issued read, since it can update the adapter's account cache.
    async fn snapshot_rpc<T>(
        &mut self,
        concurrent: bool,
        read: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        if !concurrent {
            return Some(read.await);
        }
        tokio::pin!(read);
        let mut started = false;
        let mut interrupted = false;
        loop {
            tokio::select! {
                biased;
                command = self.control_rx.recv() => match command {
                    Some(ControlCommand::EnterEmergency { targets, reply }) => {
                        self.emergency_latched = true;
                        self.accepting_intents = false;
                        interrupted = true;
                        self.invalidate_pending_snapshots();
                        let targets = self.include_worker_tracked_orders(targets, &CancelScope::All);
                        // Drive both transports. A completed cancel can reply before
                        // the read returns. A late read cannot clear that cancel.
                        let cancel = self.dispatch_cancellations(targets);
                        if !started {
                            let _ = reply.send(cancel.await);
                            return None;
                        }
                        tokio::pin!(cancel);
                        tokio::select! {
                            report = &mut cancel => { let _ = reply.send(report); }
                            _ = &mut read => {
                                let _ = reply.send(cancel.await);
                                return None;
                            }
                        }
                    }
                    Some(command) => {
                        if self.defer_control(command) {
                            // Saturation already closed intake. Even if the read
                            // completes on this poll, do not certify its result.
                            interrupted = true;
                            if !started || read.as_mut().now_or_never().is_some() {
                                return None;
                            }
                        }
                    }
                    None => return (!interrupted).then_some(read.await),
                },
                value = async {
                    started = true;
                    read.as_mut().await
                } => return (!interrupted).then_some(value),
            }
        }
    }

    /// None means a stop superseded this read. Do not apply any partial results.
    pub(super) async fn collect_reconcile_snapshot(
        &mut self,
        include_balances: bool,
        include_positions: bool,
        include_recent_fills: bool,
    ) -> Option<WorkerReconcileSnapshot> {
        let mut clients = Vec::with_capacity(self.execution_clients.len());
        for idx in 0..self.execution_clients.len() {
            let venue = self.venue_for_client(idx);
            let mut bound_accounts =
                self.account_to_client
                    .iter()
                    .filter_map(|(account_id, client_idx)| {
                        (*client_idx == idx).then_some(account_id.clone())
                    });
            let account_id = match (bound_accounts.next(), bound_accounts.next()) {
                (Some(account_id), None) => Some(account_id),
                _ => None,
            };
            let account_environment = account_id
                .as_ref()
                .and_then(|account_id| self.account_environments.get(account_id))
                .copied();
            let account_admission = account_id
                .as_ref()
                .and_then(|account_id| self.account_admissions.get(account_id))
                .cloned();
            let client = self.execution_clients[idx].clone();
            let concurrent = client.supports_concurrent_dispatch();
            let open_orders = self
                .snapshot_rpc(concurrent, client.list_open_orders())
                .await?;
            let cancellable_orders = self
                .snapshot_rpc(concurrent, client.list_cancellable_orders())
                .await?;
            if let Some(telemetry) = &self.telemetry {
                telemetry
                    .counters
                    .reconcile_runs
                    .fetch_add(1, Ordering::Relaxed);
                if open_orders.is_err() {
                    telemetry
                        .counters
                        .reconcile_errors
                        .fetch_add(1, Ordering::Relaxed);
                }
            }

            let inventory_capability = client.asset_inventory_capability();
            let balances = if include_balances {
                Some(self.snapshot_rpc(concurrent, client.get_balance()).await?)
            } else {
                None
            };
            let positions = if include_positions
                && matches!(
                    inventory_capability,
                    AssetInventoryCapability::PositionSnapshotRequired
                ) {
                Some(
                    self.snapshot_rpc(concurrent, client.get_positions())
                        .await?,
                )
            } else {
                None
            };
            let asset_inventory = if include_balances
                && matches!(
                    inventory_capability,
                    AssetInventoryCapability::AuthoritativeAssetInventory {
                        product_type: ProductType::Spot,
                    }
                ) {
                Some(match balances.as_ref() {
                    Some(Ok(balances)) => client.asset_inventory_from_balances(balances),
                    Some(Err(_)) => Err(HftError::Execution(
                        "authoritative asset inventory is unavailable because the balance snapshot failed"
                            .to_string(),
                    )),
                    None => Err(HftError::Execution(
                        "authoritative asset inventory requires a balance snapshot".to_string(),
                    )),
                })
            } else {
                None
            };
            let recent_fills = if include_recent_fills && client.supports_recent_fills_snapshot() {
                Some(
                    self.snapshot_rpc(concurrent, client.list_recent_fills())
                        .await?,
                )
            } else {
                None
            };
            clients.push(ClientReconcileSnapshot {
                client_index: idx,
                venue,
                account_id,
                account_environment,
                account_admission,
                open_orders,
                cancellable_orders,
                balances,
                positions,
                recent_fills,
                asset_inventory_capability: Some(inventory_capability),
                asset_inventory,
            });
        }

        Some(WorkerReconcileSnapshot { clients })
    }
}
