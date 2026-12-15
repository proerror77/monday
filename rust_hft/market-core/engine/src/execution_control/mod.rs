mod bootstrap;
mod commands;
mod reconcile_balances;
mod reconcile_holdings;

#[cfg(test)]
mod tests;

use crate::engine_telemetry::EngineReadHandles;
use crate::execution_worker::{ControlCommand, WorkerReconcileSnapshot};
use crate::Engine;
use hft_core::{Quantity, Symbol};
use ports::OrderReconciliationReport;
use rust_decimal::Decimal;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex, OnceCell};

#[derive(Debug, Clone)]
pub struct RuntimeReconciliationReport {
    pub worker_snapshot: WorkerReconcileSnapshot,
    pub order_report: OrderReconciliationReport,
    pub balance_report: Option<BalanceReconciliationReport>,
    pub asset_inventory_report: Option<AssetInventoryReconciliationReport>,
    pub position_report: Option<PositionReconciliationReport>,
    pub fill_report: Option<FillReconciliationReport>,
    pub complete: bool,
    pub healthy: bool,
}

#[derive(Debug, Clone)]
pub struct AssetInventoryAmountMismatch {
    pub asset: String,
    pub local_available: Decimal,
    pub exchange_available: Decimal,
    pub local_locked: Decimal,
    pub exchange_locked: Decimal,
    pub local_total: Decimal,
    pub exchange_total: Decimal,
    pub local_usd_value: Option<Decimal>,
    pub exchange_usd_value: Option<Decimal>,
}

#[derive(Debug, Clone)]
pub struct AssetInventoryReconciliationReport {
    pub local_only: Vec<String>,
    pub exchange_only: Vec<String>,
    pub amount_mismatch: Vec<AssetInventoryAmountMismatch>,
    pub client_errors: Vec<String>,
    pub complete: bool,
    pub healthy: bool,
}

#[derive(Debug, Clone)]
pub struct BalanceReconciliationReport {
    pub local_equity_usd: Decimal,
    pub exchange_equity_usd: Option<Decimal>,
    pub difference_usd: Option<Decimal>,
    pub tolerance_usd: Decimal,
    pub missing_valuations: Vec<String>,
    pub client_errors: Vec<String>,
    pub complete: bool,
    pub healthy: bool,
}

#[derive(Debug, Clone)]
pub struct PositionQuantityMismatch {
    pub symbol: Symbol,
    pub local_quantity: Quantity,
    pub exchange_quantity: Quantity,
}

#[derive(Debug, Clone)]
pub struct PositionReconciliationReport {
    pub local_only: Vec<Symbol>,
    pub exchange_only: Vec<Symbol>,
    pub quantity_mismatch: Vec<PositionQuantityMismatch>,
    pub client_errors: Vec<String>,
    pub complete: bool,
    pub healthy: bool,
}

#[derive(Debug, Clone)]
pub struct FillReconciliationReport {
    /// Authoritative venue fills that are absent from the local accounting ledger.
    pub exchange_only_fill_ids: Vec<String>,
    pub client_errors: Vec<String>,
    pub complete: bool,
    pub healthy: bool,
}

/// Shared control plane for Sentinel and gRPC.
///
/// The engine lock covers local state changes and atomic reconciliation comparisons.
/// All exchange I/O remains exclusively owned by the execution worker.
#[derive(Clone)]
pub struct ExecutionControlHandle {
    engine: Arc<Mutex<Engine>>,
    read_handles: Arc<OnceCell<EngineReadHandles>>,
    worker_tx: Option<mpsc::UnboundedSender<ControlCommand>>,
    execution_enabled: bool,
    response_timeout: Duration,
    balance_tolerance_usd: Decimal,
    // Serialize reversible mode changes. Sticky emergency preempts this gate.
    operation_gate: Arc<Mutex<()>>,
}

impl ExecutionControlHandle {
    pub fn new(
        engine: Arc<Mutex<Engine>>,
        worker_tx: Option<mpsc::UnboundedSender<ControlCommand>>,
        execution_enabled: bool,
    ) -> Self {
        let read_handles = Arc::new(OnceCell::new());
        if let Ok(guard) = engine.try_lock() {
            let _ = read_handles.set(guard.read_handles());
        }
        Self {
            engine,
            read_handles,
            worker_tx,
            execution_enabled,
            response_timeout: Duration::from_secs(5),
            balance_tolerance_usd: Decimal::ONE,
            operation_gate: Arc::new(Mutex::new(())),
        }
    }

    pub fn with_balance_tolerance_usd(mut self, tolerance_usd: Decimal) -> Self {
        self.balance_tolerance_usd = if tolerance_usd < Decimal::ZERO {
            Decimal::ZERO
        } else {
            tolerance_usd
        };
        self
    }

    pub fn with_response_timeout(mut self, response_timeout: Duration) -> Self {
        self.response_timeout = response_timeout;
        self
    }

    pub fn with_operation_gate(mut self, operation_gate: Arc<Mutex<()>>) -> Self {
        self.operation_gate = operation_gate;
        self
    }

    pub fn engine(&self) -> Arc<Mutex<Engine>> {
        self.engine.clone()
    }

    /// Returns lock-free read handles without acquiring `Mutex<Engine>` once initialized.
    pub async fn read_handles(&self) -> EngineReadHandles {
        self.read_handles
            .get_or_init(|| async {
                let guard = self.engine.lock().await;
                guard.read_handles()
            })
            .await
            .clone()
    }
}
