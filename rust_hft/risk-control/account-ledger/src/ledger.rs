//! Canonical pure in-process [`AccountLedger`] struct, constructors, read accessors,
//! terminal order pruning, snapshot publication, and [`AccountLedger::apply`] dispatcher.

use crate::action::{LedgerAction, LedgerTransition};
use crate::reconcile::ReconcileInput;
use crate::transitions::AckOrderParams;
use crate::types::{
    LedgerAccount, LedgerError, LedgerFillJournal, LedgerInstrument, LedgerOrder, LedgerPosition,
    LedgerReconciliation,
};
use crate::view::LedgerView;
use hft_core::{AccountId, OrderId, OrderType, Price, Side, Symbol, Timestamp, VenueId};
use ports::{NotionalFillContract, ReconciliationException};
use rust_decimal::Decimal;
use snapshot::{SnapshotContainer, SnapshotReader};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::warn;

/// Single-writer canonical in-process ledger owning instruments, account balances,
/// non-zero positions, open/terminal orders, reservations, fill/fee idempotency,
/// and exchange reconciliation state.
pub struct AccountLedger {
    pub(crate) ledger_sequence: u64,
    pub(crate) instruments: HashMap<Symbol, LedgerInstrument>,
    pub(crate) account: LedgerAccount,
    pub(crate) positions: HashMap<Symbol, LedgerPosition>,
    pub(crate) orders: HashMap<String, LedgerOrder>,
    pub(crate) order_id_to_client: HashMap<OrderId, String>,
    pub(crate) market_prices: HashMap<Symbol, Price>,
    pub(crate) journal: LedgerFillJournal,
    pub(crate) reconciliation: LedgerReconciliation,
    pub(crate) cached_view: LedgerView,
    snapshot: SnapshotContainer<LedgerView>,
    last_published_sequence: u64,
    pub(crate) dirty: bool,
    terminal_order_count: usize,
}

impl Default for AccountLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountLedger {
    /// Creates an empty ledger initialized at `ledger_sequence = 0`.
    pub fn new() -> Self {
        let initial_view = LedgerView::default();
        let snapshot = SnapshotContainer::new(initial_view.clone());
        Self {
            ledger_sequence: 0,
            instruments: HashMap::new(),
            account: LedgerAccount::default(),
            positions: HashMap::new(),
            orders: HashMap::new(),
            order_id_to_client: HashMap::new(),
            market_prices: HashMap::new(),
            journal: LedgerFillJournal::default(),
            reconciliation: LedgerReconciliation::default(),
            cached_view: initial_view,
            snapshot,
            last_published_sequence: 0,
            dirty: false,
            terminal_order_count: 0,
        }
    }

    /// Creates a ledger seeded with an initial cash balance and matching high-water mark.
    pub fn with_cash_balance(cash_balance: Decimal) -> Self {
        let mut ledger = Self::new();
        ledger.account.cash_balance = cash_balance;
        if cash_balance > Decimal::ZERO {
            ledger.account.high_water_mark = cash_balance;
        }
        ledger.rebuild_cached_view();
        ledger.snapshot.store(Arc::new(ledger.cached_view.clone()));
        ledger
    }

    /// Creates a ledger scoped to an explicit account, venue, initial cash balance, and session start.
    pub fn with_account(
        account_id: AccountId,
        venue: VenueId,
        cash_balance: Decimal,
        session_start_us: Timestamp,
    ) -> Self {
        let mut ledger = Self::with_cash_balance(cash_balance);
        ledger.account.account_id = Some(account_id);
        ledger.account.venue = Some(venue);
        ledger.account.session_start_us = session_start_us;
        ledger.rebuild_cached_view();
        ledger.snapshot.store(Arc::new(ledger.cached_view.clone()));
        ledger
    }

    /// Registers canonical instrument metadata (venue symbol and optional exact precision).
    pub fn register_instrument(&mut self, instrument: LedgerInstrument) {
        self.instruments
            .insert(instrument.symbol.clone(), instrument);
    }

    /// Returns registered instrument metadata for `symbol`, if present.
    pub fn instrument(&self, symbol: &Symbol) -> Option<&LedgerInstrument> {
        self.instruments.get(symbol)
    }

    /// Updates the current venue order identity for a bound order, preserving prior IDs in history.
    pub fn replace_venue_order_id(
        &mut self,
        order_id: &OrderId,
        new_venue_order_id: String,
    ) -> Result<(), LedgerError> {
        if new_venue_order_id.trim().is_empty() {
            return Err(LedgerError::InvalidOrderIntent(
                "venue_order_id must not be empty",
            ));
        }
        let client_id = self
            .order_id_to_client
            .get(order_id)
            .cloned()
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        let order = self
            .orders
            .get_mut(&client_id)
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        if order.venue_order_id.as_deref() != Some(new_venue_order_id.as_str()) {
            if let Some(previous) = order.venue_order_id.replace(new_venue_order_id) {
                order.venue_order_history.push(previous);
            }
            self.rebuild_cached_view();
            self.dirty = true;
        }
        Ok(())
    }

    /// Enables the canonical notional-fill exception for a non-reduce BUY order.
    pub fn register_notional_fill_contract(
        &mut self,
        order_id: &OrderId,
        limit_price: Price,
    ) -> Result<(), LedgerError> {
        if limit_price.0 <= Decimal::ZERO {
            return Err(LedgerError::InvalidOrderIntent(
                "notional fill contract requires a strictly positive limit price",
            ));
        }
        let client_id = self
            .order_id_to_client
            .get(order_id)
            .cloned()
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        let order = self
            .orders
            .get_mut(&client_id)
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        if let Some(existing) = &order.reservation.notional_contract {
            if existing.limit_price == limit_price
                && existing.approved_quantity == order.original_qty
                && order.filled_qty.0 == Decimal::ZERO
                && existing.filled_notional == Decimal::ZERO
            {
                return Ok(());
            }
            return Err(LedgerError::InvalidOrderIntent(
                "notional fill contract already registered for this order",
            ));
        }
        if !order.state.is_open() {
            return Err(LedgerError::InvalidStateTransition {
                order_id: order_id.0.clone(),
                from: order.state,
                action: "register_notional_fill_contract",
            });
        }
        if order.filled_qty.0 > Decimal::ZERO {
            return Err(LedgerError::InvalidOrderIntent(
                "cannot register notional fill contract on a partially filled order",
            ));
        }
        if order.order_type != OrderType::Limit {
            return Err(LedgerError::InvalidOrderIntent(
                "notional fill contract is only valid for Limit orders",
            ));
        }
        if order.side != Side::Buy || order.reduce_only {
            return Err(LedgerError::InvalidOrderIntent(
                "notional fill contract is only valid for non-reduce BUY orders",
            ));
        }
        if !order
            .reservation
            .permits_execution_price(order.side, limit_price)
            || limit_price.0 > order.reservation.unit_price.0
        {
            return Err(LedgerError::InvalidOrderIntent(
                "notional fill contract price violates admitted execution_price_bound",
            ));
        }
        if let Some(existing) = order.limit_price {
            if existing != limit_price {
                return Err(LedgerError::InvalidOrderIntent(
                    "notional fill contract price disagrees with order limit price",
                ));
            }
        }
        let requested_notional = order
            .original_qty
            .0
            .checked_mul(limit_price.0)
            .ok_or(LedgerError::ArithmeticOverflow("notional contract"))?;
        let conservative_price = limit_price.0.max(order.reservation.observed_unit_price.0);
        order
            .remaining_qty
            .0
            .checked_mul(conservative_price)
            .ok_or(LedgerError::ArithmeticOverflow(
                "notional contract risk exposure",
            ))?;
        let limit_changed = order.limit_price != Some(limit_price);
        order.limit_price = Some(limit_price);
        order.reservation.notional_contract = Some(NotionalFillContract {
            requested_notional,
            limit_price,
            filled_notional: Decimal::ZERO,
            reduce_only: order.reduce_only,
            approved_quantity: order.original_qty,
            approved_limit_price: limit_price,
            approved_filled_quantity: order.filled_qty,
            approved_filled_notional: Decimal::ZERO,
        });
        if limit_changed {
            self.rebuild_cached_view();
            self.dirty = true;
        }
        Ok(())
    }

    /// Current monotonic committed state sequence number.
    #[inline]
    pub const fn sequence(&self) -> u64 {
        self.ledger_sequence
    }

    /// Zero-copy, zero-allocation borrow of the canonical read view.
    #[inline]
    pub fn view(&self) -> &LedgerView {
        &self.cached_view
    }

    /// Returns a lock-free cross-thread reader backed by `SnapshotContainer<LedgerView>`.
    pub fn snapshot_reader(&self) -> Arc<dyn SnapshotReader<LedgerView>> {
        self.snapshot.reader()
    }

    /// Publishes a new `Arc<LedgerView>` snapshot only when uncommitted state or
    /// reconciliation updates are pending since the last publish.
    pub fn publish_snapshot_if_dirty(&mut self) -> bool {
        if !self.dirty && self.last_published_sequence == self.ledger_sequence {
            return false;
        }
        self.snapshot.store(Arc::new(self.cached_view.clone()));
        self.last_published_sequence = self.ledger_sequence;
        self.dirty = false;
        true
    }

    /// Returns a direct borrow of the account record.
    #[inline]
    pub fn account(&self) -> &LedgerAccount {
        &self.account
    }

    /// Returns a direct borrow of the fill/fee idempotency journal.
    #[inline]
    pub fn journal(&self) -> &LedgerFillJournal {
        &self.journal
    }

    /// Returns all recorded reconciliation exceptions.
    #[inline]
    pub fn reconciliation_exceptions(&self) -> &[ReconciliationException] {
        &self.reconciliation.exceptions
    }

    /// Looks up any retained order (open or terminal) by `client_order_id`.
    #[inline]
    pub fn order_by_client(&self, client_order_id: &str) -> Option<&LedgerOrder> {
        self.orders.get(client_order_id)
    }

    /// Looks up any retained order (open or terminal) by bound `OrderId`.
    #[inline]
    pub fn order_by_id(&self, order_id: &OrderId) -> Option<&LedgerOrder> {
        self.order_id_to_client
            .get(order_id)
            .and_then(|cid| self.orders.get(cid))
    }

    /// Number of retained terminal orders currently tracked in the ledger.
    #[inline]
    pub const fn terminal_order_count(&self) -> usize {
        self.terminal_order_count
    }

    /// Prunes oldest terminal orders above `max_retained_terminal` in FIFO order,
    /// NEVER evicting any order where `awaiting_final_readback == true`.
    /// Returns the evicted `client_order_id`s.
    pub fn prune_terminal_orders(&mut self, max_retained_terminal: usize) -> Vec<String> {
        if self.terminal_order_count <= max_retained_terminal {
            return Vec::new();
        }
        let mut pruned = Vec::new();
        let mut pinned = Vec::new();
        let scan_limit = self.journal.terminal_order_queue.len();
        for _ in 0..scan_limit {
            if self.terminal_order_count <= max_retained_terminal {
                break;
            }
            let Some(client_id) = self.journal.terminal_order_queue.pop_front() else {
                break;
            };
            let Some(order) = self.orders.get(&client_id) else {
                continue;
            };
            if !order.state.is_terminal() {
                continue;
            }
            if order.reservation.awaiting_final_readback {
                pinned.push(client_id);
                continue;
            }
            if let Some(removed) = self.orders.remove(&client_id) {
                if let Some(oid) = removed.order_id {
                    self.order_id_to_client.remove(&oid);
                }
                self.terminal_order_count = self.terminal_order_count.saturating_sub(1);
                pruned.push(client_id);
            }
        }
        for client_id in pinned.into_iter().rev() {
            self.journal.terminal_order_queue.push_front(client_id);
        }
        pruned
    }

    /// Exclusive atomic transition entrypoint for all [`AccountLedger`] mutations.
    pub fn apply(&mut self, action: LedgerAction) -> Result<LedgerTransition, LedgerError> {
        match action {
            LedgerAction::SubmitOrder {
                envelope,
                timestamp_us,
            } => self.apply_submit_order(envelope, timestamp_us),
            LedgerAction::AckOrder {
                order_id,
                client_order_id,
                account_id,
                venue,
                symbol,
                side,
                quantity,
                requested_price,
                strategy_id,
                is_venue_ack,
                timestamp_us,
            } => self.apply_ack_order(AckOrderParams {
                order_id,
                client_order_id,
                account_id,
                venue,
                symbol,
                side,
                quantity,
                requested_price,
                strategy_id,
                is_venue_ack,
                timestamp_us,
            }),
            LedgerAction::ApplyFill {
                order_id,
                fill_id,
                price,
                quantity,
                timestamp_us,
            } => self.apply_fill(order_id, fill_id, price, quantity, timestamp_us),
            LedgerAction::ApplyFee {
                order_id,
                fee_id,
                amount,
                timestamp_us,
            } => self.apply_fee(order_id, fee_id, amount, timestamp_us),
            LedgerAction::RequestCancel {
                order_id,
                timestamp_us,
            } => self.apply_request_cancel(order_id, timestamp_us),
            LedgerAction::CancelOrder {
                order_id,
                final_venue_proof,
                timestamp_us,
            } => self.apply_cancel_order(order_id, final_venue_proof, timestamp_us),
            LedgerAction::RejectOrder {
                order_id,
                origin,
                reason,
                final_venue_proof,
                timestamp_us,
            } => self.apply_reject_order(order_id, origin, reason, final_venue_proof, timestamp_us),
            LedgerAction::ModifyOrder {
                order_id,
                new_quantity,
                new_price,
                timestamp_us,
            } => self.apply_modify_order(order_id, new_quantity, new_price, timestamp_us),
            LedgerAction::ReconcileSnapshot {
                exchange_orders,
                exchange_positions,
                exchange_cash_balance,
                exchange_account_readback,
                reconciled_at_us,
            } => self.apply_reconcile_snapshot(ReconcileInput {
                exchange_orders,
                exchange_positions,
                exchange_cash_balance,
                exchange_account_readback,
                reconciled_at_us,
            }),
            LedgerAction::MarkPrices {
                prices,
                timestamp_us,
            } => self.apply_mark_prices(prices, timestamp_us),
        }
    }

    pub(crate) fn track_terminal(&mut self, client_order_id: String) {
        self.journal.terminal_order_queue.push_back(client_order_id);
        self.terminal_order_count = self.terminal_order_count.saturating_add(1);
    }

    pub(crate) fn fail_reconciliation(
        &mut self,
        order_id: Option<OrderId>,
        reason: impl Into<String>,
    ) -> LedgerError {
        let reason_str = reason.into();
        warn!(
            order_id = ?order_id.as_ref().map(|id| &id.0),
            reason = %reason_str,
            "account ledger latched recovery_required without mutating balances or positions"
        );
        self.reconciliation.recovery_required = true;
        self.reconciliation
            .record_exception(order_id.clone(), reason_str.clone());
        self.refresh_reconciliation_view_only();
        LedgerError::ReconciliationRequired {
            order_id: order_id.map(|id| id.0),
            reason: reason_str,
        }
    }
}
