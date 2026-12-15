//! Canonical single-snapshot checkpoint persistence, tamper-evident SHA-256 sealing,
//! pristine bootstrap, risk readiness validation, and exchange readback confirmation
//! for [`AccountLedger`].

use crate::ledger::AccountLedger;
use crate::types::{
    LedgerAccount, LedgerError, LedgerFillJournal, LedgerInstrument, LedgerOrder, LedgerPosition,
};
use hft_core::{OrderId, Price, Symbol, Timestamp};
use ports::{
    AccountView, LocalOnlyOrder, OpenOrder, OrderReconciliationReport, QuantityMismatch,
    ReconciliationException,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Schema version for [`LedgerCheckpoint`].
pub const LEDGER_CHECKPOINT_SCHEMA_VERSION: u32 = 1;

/// Atomic, SHA-256-sealed persistence snapshot of canonical [`AccountLedger`] state.
///
/// Restoring a checkpoint always pauses trading and latches `recovery_required = true`
/// until independent exchange readback succeeds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerCheckpoint {
    pub schema: u32,
    pub ledger_sequence: u64,
    pub instruments: HashMap<Symbol, LedgerInstrument>,
    pub account: LedgerAccount,
    pub positions: HashMap<Symbol, LedgerPosition>,
    pub orders: HashMap<String, LedgerOrder>,
    pub market_prices: HashMap<Symbol, Price>,
    pub journal: LedgerFillJournal,
    pub reconciliation_exceptions: Vec<ReconciliationException>,
    pub canonical_state_digest: Option<String>,
}

impl Default for LedgerCheckpoint {
    fn default() -> Self {
        AccountLedger::new().export_checkpoint()
    }
}

impl LedgerCheckpoint {
    /// Computes the deterministic lowercase 64-hex SHA-256 digest over all canonical
    /// checkpoint fields (excluding `canonical_state_digest` itself).
    pub fn compute_digest(&self) -> String {
        crate::checkpoint_digest::compute_checkpoint_digest(self)
    }

    /// Recomputes and attaches `canonical_state_digest`.
    pub fn seal(mut self) -> Self {
        self.canonical_state_digest = Some(self.compute_digest());
        self
    }
}

impl AccountLedger {
    /// Exports a SHA-256-sealed [`LedgerCheckpoint`] of the entire canonical ledger state.
    pub fn export_checkpoint(&self) -> LedgerCheckpoint {
        LedgerCheckpoint {
            schema: LEDGER_CHECKPOINT_SCHEMA_VERSION,
            ledger_sequence: self.ledger_sequence,
            instruments: self.instruments.clone(),
            account: self.account.clone(),
            positions: self.positions.clone(),
            orders: self.orders.clone(),
            market_prices: self.market_prices.clone(),
            journal: self.journal.clone(),
            reconciliation_exceptions: self.reconciliation.exceptions.clone(),
            canonical_state_digest: None,
        }
        .seal()
    }

    /// Restores canonical state from a validated [`LedgerCheckpoint`].
    ///
    /// Refuses to discard currently unresolved active/pinned reservations unless the
    /// supplied checkpoint has an identical canonical digest. Always latches
    /// `recovery_required = true` until exchange readback succeeds.
    pub fn import_checkpoint(&mut self, checkpoint: LedgerCheckpoint) -> Result<(), LedgerError> {
        let expected_digest = validate_checkpoint(&checkpoint)?;
        if self.has_active_orders() && self.export_checkpoint().compute_digest() != expected_digest
        {
            return Err(LedgerError::ReconciliationRequired {
                order_id: None,
                reason: "restore cannot discard current unresolved risk reservations".to_string(),
            });
        }
        self.apply_validated_checkpoint(checkpoint);
        Ok(())
    }

    /// Replaces canonical state from an independently read-back, exception-free checkpoint
    /// when clearing a reconciliation halt.
    pub fn replace_from_reconciled_checkpoint(
        &mut self,
        checkpoint: LedgerCheckpoint,
    ) -> Result<(), LedgerError> {
        if !checkpoint.reconciliation_exceptions.is_empty() {
            return Err(LedgerError::InvalidReconciliationSnapshot(
                "cannot clear reconciliation halt with unresolved checkpoint exceptions"
                    .to_string(),
            ));
        }
        validate_checkpoint(&checkpoint)?;
        self.apply_validated_checkpoint(checkpoint);
        Ok(())
    }

    /// Seeds a pristine in-memory ledger from an authoritative venue snapshot during
    /// initial migration bootstrap. Leaves `recovery_required = true` with
    /// `checkpoint_supplied = true` so subsequent independent readback can release trading.
    pub fn bootstrap_pristine_account(
        &mut self,
        account_view: AccountView,
        processed_fill_ids: HashMap<OrderId, HashSet<String>>,
        recent_accounting_event_ids: Vec<(OrderId, String)>,
        observed_at_us: Timestamp,
    ) -> Result<(), LedgerError> {
        if !self.is_pristine() {
            return Err(LedgerError::InvalidReconciliationSnapshot(
                "pristine account bootstrap refused on non-pristine ledger".to_string(),
            ));
        }
        self.validate_account_readback_scope(&account_view)?;
        let synced_positions = self.build_readback_positions(&account_view, observed_at_us);
        self.account.account_id = account_view.account_id;
        self.account.cash_balance = account_view.cash_balance;
        self.account.asset_inventory = account_view.asset_inventory;
        self.account.tokenized_securities_attestations =
            account_view.tokenized_securities_attestations;
        self.account.realized_pnl = account_view.realized_pnl;
        self.account.unrealized_pnl = account_view.unrealized_pnl;
        self.account.high_water_mark = account_view.high_water_mark;
        self.account.drawdown_pct = account_view.drawdown_pct;
        self.account.max_drawdown_pct = account_view.max_drawdown_pct;
        self.account.session_start_us = account_view.session_start_us;
        self.positions = synced_positions;
        self.journal.processed_fill_ids = processed_fill_ids;
        self.journal.recent_accounting_event_ids = recent_accounting_event_ids.into();
        self.journal.rebuild_entry_index();
        self.reconciliation.recovery_required = true;
        self.reconciliation.checkpoint_supplied = true;
        self.reconciliation.exchange_reconciled = false;
        self.ledger_sequence = self.ledger_sequence.saturating_add(1);
        self.invalidate_view(true);
        Ok(())
    }

    /// Verifies that the ledger is not awaiting recovery and every active/pinned order
    /// holds an approved, non-saturated, overflow-safe reservation.
    pub fn validate_risk_readiness(&self) -> Result<(), LedgerError> {
        if self.reconciliation.recovery_required {
            return Err(LedgerError::ReconciliationRequired {
                order_id: None,
                reason: "risk reservations require independent reconciliation".to_string(),
            });
        }
        // Reuse only structural validation for the same reservations. Recovery and the
        // risk manager's policy are checked independently at every admission.
        if self.validated_reservations.get().is_none() {
            self.validate_active_orders_for_risk()?;
            let _ = self.validated_reservations.set(());
        }
        Ok(())
    }

    /// Confirms that an authoritative exchange open-order readback accounts for all
    /// local state and releases all `awaiting_final_readback` holds proven absent.
    pub fn confirm_exchange_readback(
        &mut self,
        exchange_order_ids: &HashSet<&OrderId>,
        exchange_client_ids: &HashSet<&str>,
        reconciled_at_us: Timestamp,
    ) -> Result<usize, LedgerError> {
        if self.reconciliation.recovery_required && !self.reconciliation.checkpoint_supplied {
            return Err(LedgerError::ReconciliationRequired {
                order_id: None,
                reason: "restored owners require an explicit ledger checkpoint".to_string(),
            });
        }
        if self.has_queued_orders() {
            return Err(LedgerError::ReconciliationRequired {
                order_id: None,
                reason: "queued or unknown submission still lacks a venue binding".to_string(),
            });
        }
        self.validate_active_orders_for_risk()?;

        for order in self.orders.values().filter(|ord| ord.state.is_terminal()) {
            let still_open_on_exchange = order
                .order_id
                .as_ref()
                .is_some_and(|oid| exchange_order_ids.contains(oid))
                || order
                    .client_order_id_opt()
                    .is_some_and(|cid| exchange_client_ids.contains(cid));
            if still_open_on_exchange {
                return Err(LedgerError::ReconciliationRequired {
                    order_id: order.order_id.as_ref().map(|id| id.0.clone()),
                    reason: "terminal order is still open in authoritative readback".to_string(),
                });
            }
        }

        let release_clients: Vec<String> = self
            .active_order_clients
            .iter()
            .filter(|cid| {
                self.orders.get(*cid).is_some_and(|ord| {
                    ord.state.is_terminal() && ord.reservation.awaiting_final_readback
                })
            })
            .cloned()
            .collect();
        let state_changed = !release_clients.is_empty()
            || self.reconciliation.recovery_required
            || !self.reconciliation.exchange_reconciled
            || self.reconciliation.mismatch_count != 0
            || self.reconciliation.last_reconciled_at_us != reconciled_at_us;
        let next_seq = if state_changed {
            Some(
                self.ledger_sequence
                    .checked_add(1)
                    .ok_or(LedgerError::SequenceOverflow)?,
            )
        } else {
            None
        };

        let mut released = 0usize;
        for cid in release_clients {
            if let Some(order) = self.orders.get_mut(&cid) {
                order.reservation.awaiting_final_readback = false;
                released = released.saturating_add(1);
            }
            self.active_order_clients.remove(&cid);
        }

        self.reconciliation.recovery_required = false;
        self.reconciliation.exchange_reconciled = true;
        self.reconciliation.mismatch_count = 0;
        self.reconciliation.last_reconciled_at_us = reconciled_at_us;
        if let Some(seq) = next_seq {
            self.ledger_sequence = seq;
            self.invalidate_view(false);
        }
        Ok(released)
    }

    /// Compares local open bound orders against exchange open orders, producing an
    /// [`OrderReconciliationReport`] matching the execution-control contract.
    pub fn reconcile_open_orders_report(
        &self,
        exchange_orders: &[OpenOrder],
    ) -> OrderReconciliationReport {
        let mut report = OrderReconciliationReport::default();
        let mut matched_local_clients: HashSet<&str> = HashSet::new();

        for ex_order in exchange_orders {
            let local = self
                .order_id_to_client
                .get(&ex_order.order_id)
                .and_then(|cid| self.orders.get(cid).map(|ord| (cid.as_str(), ord)))
                .or_else(|| {
                    ex_order.client_order_id.as_deref().and_then(|cid| {
                        self.orders
                            .get(cid)
                            .filter(|ord| {
                                !ord.external_client_id_absent
                                    && ord.order_id.is_some()
                                    && (ord.order_id.as_ref() == Some(&ex_order.order_id)
                                        || ord.venue_order_history.contains(&ex_order.order_id.0))
                            })
                            .map(|ord| (cid, ord))
                    })
                });
            if let Some((local_cid, local_order)) = local {
                if !local_order.state.is_open() || !matched_local_clients.insert(local_cid) {
                    report.exchange_only.push(ex_order.order_id.clone());
                    continue;
                }
                if ex_order.filled_quantity != local_order.filled_qty {
                    report.qty_mismatch.push(QuantityMismatch {
                        order_id: ex_order.order_id.clone(),
                        symbol: ex_order.symbol.clone(),
                        exchange_filled: ex_order.filled_quantity,
                        local_filled: local_order.filled_qty,
                    });
                }
            } else {
                report.exchange_only.push(ex_order.order_id.clone());
            }
        }

        for cid in &self.active_order_clients {
            if matched_local_clients.contains(cid.as_str()) {
                continue;
            }
            let Some(order) = self.orders.get(cid) else {
                continue;
            };
            if order.state.is_open() {
                if let Some(ref oid) = order.order_id {
                    report.local_only.push(LocalOnlyOrder {
                        order_id: oid.clone(),
                        symbol: order.symbol.clone(),
                        status: order.state.to_order_status(),
                    });
                }
            }
        }

        report
    }

    fn validate_active_orders_for_risk(&self) -> Result<(), LedgerError> {
        for cid in &self.active_order_clients {
            let Some(order) = self.orders.get(cid) else {
                continue;
            };
            if !order.has_active_reservation() {
                continue;
            }
            Self::validate_order_for_risk(order)?;
        }
        Ok(())
    }

    pub(crate) fn validate_order_for_risk(order: &LedgerOrder) -> Result<(), LedgerError> {
        if !order.has_approved_reservation {
            return Err(LedgerError::ReconciliationRequired {
                order_id: order.order_id.as_ref().map(|id| id.0.clone()),
                reason: "open order lacks approval-time risk valuation".to_string(),
            });
        }
        if order.revision == u32::MAX {
            return Err(LedgerError::ReconciliationRequired {
                order_id: order.order_id.as_ref().map(|id| id.0.clone()),
                reason: "order revision counter is saturated; reconciliation required".to_string(),
            });
        }
        order.reservation.validate(order.side, order.original_qty)?;
        order
            .remaining_qty
            .0
            .checked_mul(order.conservative_risk_price().0)
            .ok_or(LedgerError::ArithmeticOverflow(
                "active order risk exposure",
            ))?;
        Ok(())
    }

    fn apply_validated_checkpoint(&mut self, checkpoint: LedgerCheckpoint) {
        let mut order_id_to_client = HashMap::with_capacity(checkpoint.orders.len());
        let mut active_order_clients = BTreeSet::new();
        let mut resting_book_clients = HashSet::new();
        let mut terminal_order_count = 0usize;
        let mut pending_fill_count = 0usize;
        for (cid, order) in &checkpoint.orders {
            if let Some(ref oid) = order.order_id {
                order_id_to_client.insert(oid.clone(), cid.clone());
            }
            if order.has_active_reservation() {
                active_order_clients.insert(cid.clone());
            }
            if Self::is_resting_book_order(order) {
                resting_book_clients.insert(cid.clone());
            }
            if order.state == crate::types::LedgerOrderState::PendingFill {
                pending_fill_count = pending_fill_count.saturating_add(1);
            }
            if order.state.is_terminal() {
                terminal_order_count = terminal_order_count.saturating_add(1);
            }
        }
        self.ledger_sequence = checkpoint.ledger_sequence;
        self.instruments = checkpoint.instruments;
        self.account = checkpoint.account;
        self.positions = checkpoint.positions;
        self.orders = checkpoint.orders;
        self.order_id_to_client = order_id_to_client;
        self.active_order_clients = active_order_clients;
        self.resting_book_clients = resting_book_clients;
        self.market_prices = checkpoint.market_prices;
        self.journal = checkpoint.journal;
        self.journal.rebuild_entry_index();
        self.reconciliation.exceptions = checkpoint.reconciliation_exceptions;
        self.reconciliation.recovery_required = true;
        self.reconciliation.checkpoint_supplied = true;
        self.reconciliation.exchange_reconciled = false;
        self.terminal_order_count = terminal_order_count;
        self.pending_fill_count = pending_fill_count;
        self.invalidate_view(true);
    }
}

fn validate_checkpoint(checkpoint: &LedgerCheckpoint) -> Result<String, LedgerError> {
    if checkpoint.schema != LEDGER_CHECKPOINT_SCHEMA_VERSION {
        return Err(LedgerError::InvalidReconciliationSnapshot(format!(
            "unsupported ledger checkpoint schema {}",
            checkpoint.schema
        )));
    }
    let computed = checkpoint.compute_digest();
    match checkpoint.canonical_state_digest.as_deref() {
        Some(supplied) if supplied == computed => {}
        Some(_) => {
            return Err(LedgerError::InvalidReconciliationSnapshot(
                "ledger checkpoint canonical_state_digest mismatch".to_string(),
            ));
        }
        None => {
            return Err(LedgerError::InvalidReconciliationSnapshot(
                "ledger checkpoint is missing canonical_state_digest".to_string(),
            ));
        }
    }
    if !checkpoint.account.drawdown_pct.is_finite()
        || checkpoint.account.drawdown_pct < 0.0
        || !checkpoint.account.max_drawdown_pct.is_finite()
        || checkpoint.account.max_drawdown_pct < 0.0
    {
        return Err(LedgerError::InvalidReconciliationSnapshot(
            "checkpoint drawdown metrics must be finite and non-negative".to_string(),
        ));
    }
    for (symbol, pos) in &checkpoint.positions {
        if symbol != &pos.symbol || pos.quantity == Decimal::ZERO || pos.vwap_price < Decimal::ZERO
        {
            return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                "invalid checkpoint position for {symbol}"
            )));
        }
    }
    let mut seen_order_ids: HashSet<&OrderId> = HashSet::with_capacity(checkpoint.orders.len());
    for (key, order) in &checkpoint.orders {
        if key != &order.client_order_id || key.trim().is_empty() {
            return Err(LedgerError::InvalidReconciliationSnapshot(
                "checkpoint order key disagrees with client_order_id".to_string(),
            ));
        }
        if order.original_qty.0 <= Decimal::ZERO
            || order.filled_qty.0 < Decimal::ZERO
            || order.remaining_qty.0 < Decimal::ZERO
        {
            return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                "checkpoint order '{key}' has invalid quantities"
            )));
        }
        let expected_remaining = (order.original_qty.0 - order.filled_qty.0).max(Decimal::ZERO);
        if order.remaining_qty.0 != expected_remaining {
            return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                "checkpoint order '{key}' remaining_qty {} disagrees with original-filled {}",
                order.remaining_qty.0, expected_remaining
            )));
        }
        if order.reservation.notional_contract.is_none()
            && order.filled_qty.0 > order.original_qty.0
        {
            return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                "checkpoint order '{key}' filled_qty {} exceeds original_qty {}",
                order.filled_qty.0, order.original_qty.0
            )));
        }
        if order.external_client_id_absent && order.order_id.is_none() {
            return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                "checkpoint external order '{key}' must carry a bound order_id"
            )));
        }
        if let Some(ref oid) = order.order_id {
            if oid.0.trim().is_empty() || !seen_order_ids.insert(oid) {
                return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                    "checkpoint order '{key}' has empty or duplicate order_id"
                )));
            }
        } else if order.state != crate::types::LedgerOrderState::PendingNew
            && order.state != crate::types::LedgerOrderState::Rejected
        {
            return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                "checkpoint order '{key}' lacks bound order_id for state {:?}",
                order.state
            )));
        }
        if order.reservation.awaiting_final_readback && order.state.is_open() {
            return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                "checkpoint open order '{key}' cannot set awaiting_final_readback"
            )));
        }
        if order.has_approved_reservation {
            order.reservation.validate(order.side, order.original_qty)?;
        }
    }
    for (asset, inventory) in &checkpoint.account.asset_inventory {
        if asset != &inventory.asset {
            return Err(LedgerError::InvalidReconciliationSnapshot(
                "checkpoint asset inventory key mismatch".to_string(),
            ));
        }
        inventory.validate().map_err(|err| {
            LedgerError::InvalidReconciliationSnapshot(format!(
                "invalid checkpoint asset inventory: {err}"
            ))
        })?;
    }
    for (key, attestation) in &checkpoint.account.tokenized_securities_attestations {
        let Some(ref account_id) = checkpoint.account.account_id else {
            return Err(LedgerError::InvalidReconciliationSnapshot(
                "checkpoint tokenized attestation lacks account_id".to_string(),
            ));
        };
        if &attestation.account_id != account_id
            || key.venue != attestation.venue
            || key.product_type != attestation.product_type
            || key.symbol != attestation.symbol
        {
            return Err(LedgerError::InvalidReconciliationSnapshot(
                "checkpoint tokenized attestation disagrees with its map key".to_string(),
            ));
        }
    }
    Ok(computed)
}
