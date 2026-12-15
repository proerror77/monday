//! Canonical pure in-process [`AccountLedger`] struct, constructors, read accessors,
//! terminal order pruning, snapshot publication, and [`AccountLedger::apply`] dispatcher.

use crate::action::{LedgerAction, LedgerTransition};
use crate::reconcile::ReconcileInput;
use crate::transitions::{AckOrderParams, ObserveExternalOrderParams};
use crate::types::{
    LedgerAccount, LedgerError, LedgerFillJournal, LedgerInstrument, LedgerOrder, LedgerPosition,
    LedgerReconciliation,
};
use crate::view::LedgerView;
use hft_core::{AccountId, OrderId, Price, Symbol, Timestamp, VenueId};
use ports::{ExecutionEvent, ReconciliationException};
use rust_decimal::Decimal;
use snapshot::{SnapshotContainer, SnapshotReader};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, OnceLock};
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
    pub(crate) active_order_clients: BTreeSet<String>,
    pub(crate) resting_book_clients: HashSet<String>,
    pub(crate) market_prices: HashMap<Symbol, Price>,
    pub(crate) journal: LedgerFillJournal,
    pub(crate) reconciliation: LedgerReconciliation,
    pub(crate) cached_view: OnceLock<LedgerView>,
    pub(crate) cached_account: OnceLock<Arc<ports::AccountView>>,
    pub(crate) cached_pending_exposures: OnceLock<Arc<Vec<ports::PendingRiskExposure>>>,
    pub(crate) validated_reservations: OnceLock<()>,
    pub(crate) snapshot: SnapshotContainer<LedgerView>,
    pub(crate) last_published_sequence: u64,
    pub(crate) dirty: bool,
    pub(crate) account_dirty: bool,
    pub(crate) terminal_order_count: usize,
    pub(crate) pending_fill_count: usize,
}

impl Default for AccountLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountLedger {
    /// Creates an empty ledger initialized at `ledger_sequence = 0`.
    pub fn new() -> Self {
        let snapshot = SnapshotContainer::new(LedgerView::default());
        Self {
            ledger_sequence: 0,
            instruments: HashMap::new(),
            account: LedgerAccount::default(),
            positions: HashMap::new(),
            orders: HashMap::new(),
            order_id_to_client: HashMap::new(),
            active_order_clients: BTreeSet::new(),
            resting_book_clients: HashSet::new(),
            market_prices: HashMap::new(),
            journal: LedgerFillJournal::default(),
            reconciliation: LedgerReconciliation::default(),
            cached_view: OnceLock::new(),
            cached_account: OnceLock::new(),
            cached_pending_exposures: OnceLock::new(),
            validated_reservations: OnceLock::new(),
            snapshot,
            last_published_sequence: 0,
            dirty: false,
            account_dirty: false,
            terminal_order_count: 0,
            pending_fill_count: 0,
        }
    }

    /// Creates a ledger seeded with an initial cash balance and matching high-water mark.
    pub fn with_cash_balance(cash_balance: Decimal) -> Self {
        let mut ledger = Self::new();
        ledger.account.cash_balance = cash_balance;
        if cash_balance > Decimal::ZERO {
            ledger.account.high_water_mark = cash_balance;
        }
        ledger.invalidate_view(true);
        let initial = ledger.view().clone();
        ledger.snapshot.store(Arc::new(initial));
        ledger.dirty = false;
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
        ledger.invalidate_view(true);
        let initial = ledger.view().clone();
        ledger.snapshot.store(Arc::new(initial));
        ledger.dirty = false;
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

    /// Current monotonic committed state sequence number.
    #[inline]
    pub const fn sequence(&self) -> u64 {
        self.ledger_sequence
    }

    /// Zero-copy, pointer-stable borrow of the canonical read view.
    ///
    /// Lazily materialized on first read after a mutation so high-frequency write
    /// loops pay zero view-rebuild overhead until a consumer actually reads the view.
    #[inline]
    pub fn view(&self) -> &LedgerView {
        self.cached_view.get_or_init(|| self.build_view())
    }

    /// Zero-copy, pointer-stable borrow of the canonical [`ports::AccountView`].
    ///
    /// Preserved across order-only transitions (`SubmitOrder`, `AckOrder`, `CancelOrder`,
    /// `RejectOrder`) so execution lifecycle hot paths never rebuild `LedgerView` or clone
    /// `AccountView` unless balances, positions, or PnL actually changed.
    #[inline]
    pub fn account_view(&self) -> &ports::AccountView {
        self.shared_account()
    }

    #[inline]
    pub(crate) fn shared_account(&self) -> &Arc<ports::AccountView> {
        self.cached_account
            .get_or_init(|| Arc::new(self.build_account_view()))
    }

    /// Borrows the same client-ID-ordered reservations as the full view without building it.
    #[inline]
    pub fn pending_risk_exposures(&self) -> &[ports::PendingRiskExposure] {
        self.shared_pending_exposures()
    }

    #[inline]
    pub(crate) fn shared_pending_exposures(&self) -> &Arc<Vec<ports::PendingRiskExposure>> {
        self.cached_pending_exposures
            .get_or_init(|| Arc::new(self.build_pending_risk_exposures()))
    }

    /// Borrows account balances and pending reservations at one risk-ready ledger state.
    #[inline]
    pub fn risk_review_context(&self) -> Result<ports::RiskReviewContext<'_>, LedgerError> {
        self.validate_risk_readiness()?;
        let account = self.account_view();
        Ok(ports::RiskReviewContext {
            account,
            exposure: account,
            pending_exposure: self.pending_risk_exposures(),
        })
    }

    /// Returns a lock-free cross-thread reader backed by `SnapshotContainer<LedgerView>`.
    pub fn snapshot_reader(&self) -> Arc<dyn SnapshotReader<LedgerView>> {
        self.snapshot.reader()
    }

    /// Synchronizes the backing snapshot container without advancing `last_published_sequence`
    /// when a newly attached cross-thread reader should immediately observe current state.
    pub fn sync_snapshot_for_reader(&self) {
        if self.dirty || self.last_published_sequence != self.ledger_sequence {
            self.snapshot.store(Arc::new(self.view().clone()));
        }
    }

    /// Returns `true` when at least one external `SnapshotReader<LedgerView>` exists.
    #[inline]
    pub fn has_snapshot_readers(&self) -> bool {
        self.snapshot.has_readers()
    }

    /// Publishes a new `Arc<LedgerView>` snapshot only when state changed since the last publish.
    pub fn publish_snapshot_if_dirty(&mut self) -> bool {
        if !self.dirty && self.last_published_sequence == self.ledger_sequence {
            return false;
        }
        let view = self.view().clone();
        self.snapshot.store(Arc::new(view));
        self.last_published_sequence = self.ledger_sequence;
        self.dirty = false;
        true
    }

    /// Publishes a new `Arc<LedgerView>` snapshot only when dirty AND at least one cross-thread
    /// reader observes `snapshot`.
    pub fn publish_snapshot_if_dirty_and_observed(&mut self) -> bool {
        if !self.has_snapshot_readers() {
            return false;
        }
        self.publish_snapshot_if_dirty()
    }

    /// Returns `true` when account balances, positions, PnL, inventory, or attestations changed.
    #[inline]
    pub const fn is_account_dirty(&self) -> bool {
        self.account_dirty
    }

    /// Clears the account-view dirty flag after publishing an updated `AccountView` snapshot.
    #[inline]
    pub fn clear_account_dirty(&mut self) {
        self.account_dirty = false;
    }

    /// Returns a direct borrow of the account record.
    #[inline]
    pub fn account(&self) -> &LedgerAccount {
        &self.account
    }

    /// Returns a direct borrow of the open non-zero positions map.
    #[inline]
    pub fn positions(&self) -> &HashMap<Symbol, LedgerPosition> {
        &self.positions
    }

    /// Returns a direct borrow of the tracked market mark prices.
    #[inline]
    pub fn market_prices(&self) -> &HashMap<Symbol, Price> {
        &self.market_prices
    }

    /// Returns a direct borrow of the fill/fee idempotency journal.
    #[inline]
    pub fn journal(&self) -> &LedgerFillJournal {
        &self.journal
    }

    /// Returns `true` when `(order_id, event_id)` was already committed in the fill or fee journal.
    #[inline]
    pub fn has_accounting_event(&self, order_id: &OrderId, event_id: &str, is_fee: bool) -> bool {
        if is_fee {
            self.journal.has_fee(order_id, event_id)
        } else {
            self.journal.has_fill(order_id, event_id)
        }
    }

    /// Returns all recorded reconciliation exceptions.
    #[inline]
    pub fn reconciliation_exceptions(&self) -> &[ReconciliationException] {
        &self.reconciliation.exceptions
    }

    /// Returns `true` when no orders, balances, positions, fills, fees, or recovery latches exist.
    pub fn is_pristine(&self) -> bool {
        self.ledger_sequence == 0
            && !self.reconciliation.recovery_required
            && !self.reconciliation.checkpoint_supplied
            && self.reconciliation.exceptions.is_empty()
            && self.orders.is_empty()
            && self.order_id_to_client.is_empty()
            && self.active_order_clients.is_empty()
            && self.positions.is_empty()
            && self.account.cash_balance == Decimal::ZERO
            && self.account.realized_pnl == Decimal::ZERO
            && self.account.unrealized_pnl == Decimal::ZERO
            && self.account.high_water_mark == Decimal::ZERO
            && self.account.drawdown_pct == 0.0
            && self.account.max_drawdown_pct == 0.0
            && self.account.total_fees == Decimal::ZERO
            && self.journal.processed_fill_ids.is_empty()
            && self.journal.processed_fee_ids.is_empty()
            && self.journal.recent_accounting_event_ids.is_empty()
    }

    /// Returns `true` when independent reconciliation recovery is not currently required.
    #[inline]
    pub const fn is_risk_ready(&self) -> bool {
        !self.reconciliation.recovery_required
    }

    /// Returns `true` if any active or readback-pinned order reservation exists.
    #[inline]
    pub fn has_active_orders(&self) -> bool {
        !self.active_order_clients.is_empty()
    }

    /// Returns `true` if any locally queued intent awaits initial venue binding.
    pub fn has_queued_orders(&self) -> bool {
        self.active_order_clients
            .iter()
            .any(|cid| self.orders.get(cid).is_some_and(LedgerOrder::is_queued))
    }

    /// Returns `true` if `client_order_id` is currently queued locally without a bound `OrderId`.
    #[inline]
    pub fn has_queued_client(&self, client_order_id: &str) -> bool {
        self.orders
            .get(client_order_id)
            .is_some_and(|order| !order.external_client_id_absent && order.is_queued())
    }

    /// Latches `recovery_required = true` without mutating orders, positions, or balances.
    pub fn require_recovery(&mut self) {
        if !self.reconciliation.recovery_required {
            self.reconciliation.recovery_required = true;
            self.invalidate_view(false);
        }
    }

    /// Marks the ledger as replaced without a matching checkpoint, requiring explicit recovery.
    pub fn mark_owners_replaced(&mut self) {
        self.reconciliation.recovery_required = true;
        self.reconciliation.checkpoint_supplied = false;
        self.invalidate_view(false);
    }

    /// Records a reconciliation exception and latches `recovery_required = true`.
    pub fn record_reconciliation_exception(
        &mut self,
        order_id: Option<OrderId>,
        reason: impl Into<String>,
        event: Option<ExecutionEvent>,
    ) {
        self.reconciliation.recovery_required = true;
        self.reconciliation
            .exceptions
            .push(ReconciliationException {
                order_id,
                reason: reason.into(),
                event,
            });
        self.invalidate_view(false);
    }

    /// Looks up any retained order (open or terminal) by `client_order_id`.
    #[inline]
    pub fn order_by_client(&self, client_order_id: &str) -> Option<&LedgerOrder> {
        self.orders
            .get(client_order_id)
            .filter(|order| !order.external_client_id_absent)
    }

    /// Looks up any retained order (open or terminal) by bound `OrderId`.
    #[inline]
    pub fn order_by_id(&self, order_id: &OrderId) -> Option<&LedgerOrder> {
        self.order_id_to_client
            .get(order_id)
            .and_then(|cid| self.orders.get(cid))
    }

    /// Returns all currently open orders that have a bound venue `OrderId`.
    pub fn open_bound_orders(&self) -> Vec<&LedgerOrder> {
        self.active_order_clients
            .iter()
            .filter_map(|cid| self.orders.get(cid))
            .filter(|order| order.state.is_open() && order.order_id.is_some())
            .collect()
    }

    /// Returns `(order_id, symbol)` pairs for all open bound orders belonging to `strategy_id`.
    pub fn open_order_pairs_by_strategy(&self, strategy_id: &str) -> Vec<(OrderId, Symbol)> {
        self.active_order_clients
            .iter()
            .filter_map(|cid| self.orders.get(cid))
            .filter(|order| order.state.is_open() && order.strategy_id == strategy_id)
            .filter_map(|order| {
                order
                    .order_id
                    .as_ref()
                    .map(|oid| (oid.clone(), order.symbol.clone()))
            })
            .collect()
    }

    /// Number of retained terminal orders currently tracked in the ledger.
    #[inline]
    pub const fn terminal_order_count(&self) -> usize {
        self.terminal_order_count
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
            LedgerAction::CancelRejected {
                order_id,
                kind,
                reason,
                timestamp_us,
            } => self.apply_cancel_rejected(order_id, kind, reason, timestamp_us),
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
            LedgerAction::ObserveExternalOrder {
                order_id,
                client_order_id,
                account_id,
                venue,
                symbol,
                side,
                quantity,
                requested_price,
                strategy_id,
                timestamp_us,
            } => self.apply_observe_external_order(ObserveExternalOrderParams {
                order_id,
                client_order_id,
                account_id,
                venue,
                symbol,
                side,
                quantity,
                requested_price,
                strategy_id,
                timestamp_us,
            }),
            LedgerAction::ConfirmVenueAck {
                order_id,
                timestamp_us,
            } => self.apply_confirm_venue_ack(order_id, timestamp_us),
            LedgerAction::UpdateCashBalance { cash_balance } => {
                self.apply_update_cash_balance(cash_balance)
            }
            LedgerAction::PublishAccountReadback {
                account_view,
                observed_at_us,
            } => self.apply_publish_account_readback(account_view, observed_at_us),
        }
    }

    #[inline]
    pub(crate) fn invalidate_view(&mut self, account_changed: bool) {
        let _ = self.cached_view.take();
        let _ = self.cached_pending_exposures.take();
        let _ = self.validated_reservations.take();
        self.dirty = true;
        if account_changed {
            let _ = self.cached_account.take();
            self.account_dirty = true;
        }
    }

    #[inline]
    pub(crate) fn insert_submitted_order(&mut self, order: LedgerOrder) -> Result<(), LedgerError> {
        use std::collections::hash_map::Entry;

        let id = &order.client_order_id;
        let Entry::Vacant(slot) = self.orders.entry(id.clone()) else {
            return Err(LedgerError::DuplicateClientOrderId(order.client_order_id));
        };
        // Previously validated orders are unchanged. Check the new order before
        // retaining the proof. A failed check forces full validation on the next read.
        if self.validated_reservations.get().is_some()
            && Self::validate_order_for_risk(&order).is_err()
        {
            let _ = self.validated_reservations.take();
        }
        let _ = self.cached_view.take();
        self.dirty = true;
        Self::update_pending_projection(
            &mut self.cached_pending_exposures,
            &self.active_order_clients,
            id,
            |exposures, index| {
                exposures.insert(
                    index,
                    crate::view_builder::order_to_pending_exposure(&order),
                );
            },
        );
        self.active_order_clients.insert(id.clone());
        slot.insert(order);
        Ok(())
    }

    /// A cancel request or rollback changes the flag, not the approved terms or quantity.
    pub(crate) fn refresh_cancel_flag(&mut self, id: &str) {
        let pending = self.orders[id].state == crate::types::LedgerOrderState::CancelPending;
        let _ = self.cached_view.take();
        self.dirty = true;
        Self::update_pending_projection(
            &mut self.cached_pending_exposures,
            &self.active_order_clients,
            id,
            |exposures, index| {
                exposures[index].cancel_requested = pending;
            },
        );
    }

    fn update_pending_projection(
        cached: &mut OnceLock<Arc<Vec<ports::PendingRiskExposure>>>,
        clients: &BTreeSet<String>,
        id: &str,
        update: impl FnOnce(&mut Vec<ports::PendingRiskExposure>, usize),
    ) {
        use std::ops::Bound::{Excluded, Unbounded};

        // Only an unshared, dense projection can be edited by active-client rank.
        // Pinned snapshots and zero-remaining orders require a fresh projection.
        let Some(exposures) = cached
            .get_mut()
            .and_then(Arc::get_mut)
            .filter(|slice| slice.len() == clients.len())
        else {
            let _ = cached.take();
            return;
        };
        let index = if clients.last().is_none_or(|last| last.as_str() < id) {
            exposures.len()
        } else {
            clients.range::<str, _>((Unbounded, Excluded(id))).count()
        };
        update(exposures, index);
    }

    #[inline]
    pub(crate) fn invalidate_view_after_mark_prices(&mut self, account_changed: bool) {
        let _ = self.cached_view.take();
        // Mark prices never change pending order reservations; preserve `cached_pending_exposures`.
        self.dirty = true;
        if account_changed {
            let _ = self.cached_account.take();
            self.account_dirty = true;
        }
    }

    pub(crate) fn track_terminal(&mut self, client_order_id: String) {
        self.journal.terminal_order_queue.push_back(client_order_id);
        self.terminal_order_count = self.terminal_order_count.saturating_add(1);
    }

    /// O(1) check whether any resting GTC/PostOnly limit orders currently sit on venue books.
    #[inline]
    pub fn has_resting_book_orders(&self) -> bool {
        !self.resting_book_clients.is_empty()
    }

    #[inline]
    pub(crate) fn is_resting_book_order(order: &LedgerOrder) -> bool {
        matches!(
            order.state,
            crate::types::LedgerOrderState::Accepted
                | crate::types::LedgerOrderState::PartiallyFilled
                | crate::types::LedgerOrderState::CancelPending
        ) && order.order_type == hft_core::OrderType::Limit
            && matches!(
                order.tif,
                hft_core::TimeInForce::GTC | hft_core::TimeInForce::PostOnly
            )
            && order.remaining_qty.0 > Decimal::ZERO
            && order.limit_price.is_some_and(|px| px.0 > Decimal::ZERO)
    }

    #[inline]
    pub(crate) fn sync_resting_book_client(&mut self, client_id: &str) {
        if self
            .orders
            .get(client_id)
            .is_some_and(Self::is_resting_book_order)
        {
            self.resting_book_clients.insert(client_id.to_string());
        } else {
            self.resting_book_clients.remove(client_id);
        }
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
        self.invalidate_view(false);
        LedgerError::ReconciliationRequired {
            order_id: order_id.map(|id| id.0),
            reason: reason_str,
        }
    }
}
