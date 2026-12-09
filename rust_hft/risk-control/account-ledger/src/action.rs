//! Exclusive typed atomic transition inputs (`LedgerAction`) and committed outcomes
//! (`LedgerTransition`) for [`crate::AccountLedger::apply`].

use crate::types::LedgerOrderState;
use hft_core::{AccountId, OrderId, Price, Quantity, Side, Symbol, Timestamp, VenueId};
use ports::{AccountView, CancelRejectKind, OpenOrder, OrderIntentEnvelope, Position};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Provenance distinguishing pre-submission local rejections from venue-reported rejections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RejectionOrigin {
    /// Intent was rejected locally before ever reaching the venue adapter.
    /// `RejectOrder::order_id.0` identifies the `client_order_id`.
    UnsubmittedIntent,
    /// Rejection report arrived for a bound venue order (`OrderId`).
    VenueReport,
}

/// Exclusive atomic mutation commands admitted by [`crate::AccountLedger::apply`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LedgerAction {
    /// Admit a new order intent into `PendingNew` state with an embedded reservation.
    SubmitOrder {
        envelope: OrderIntentEnvelope,
        timestamp_us: Timestamp,
    },
    /// Bind `client_order_id -> order_id` (`is_venue_ack == false`) and/or confirm
    /// venue acceptance (`is_venue_ack == true`), validating immutable payload equality.
    AckOrder {
        order_id: OrderId,
        client_order_id: Option<String>,
        account_id: Option<AccountId>,
        venue: Option<VenueId>,
        symbol: Symbol,
        side: Side,
        quantity: Quantity,
        requested_price: Option<Price>,
        strategy_id: String,
        is_venue_ack: bool,
        timestamp_us: Timestamp,
    },
    /// Apply a venue fill idempotently by `(order_id, fill_id)`, updating VWAP,
    /// realized/unrealized PnL, cash balance, drawdown, and remaining reservation.
    ApplyFill {
        order_id: OrderId,
        fill_id: String,
        price: Price,
        quantity: Quantity,
        timestamp_us: Timestamp,
    },
    /// Apply a venue fee idempotently by `(order_id, fee_id)` in a namespace
    /// separate from fills, updating `total_fees`, `cash_balance`, `realized_pnl`, and drawdown.
    ApplyFee {
        order_id: OrderId,
        fee_id: String,
        amount: Decimal,
        timestamp_us: Timestamp,
    },
    /// Transition an active open order to `CancelPending`.
    RequestCancel {
        order_id: OrderId,
        timestamp_us: Timestamp,
    },
    /// Handle a rejected cancel request: `AlreadyFilledOrUnknown` transitions to `PendingFill`
    /// while preserving exposure; `TransientOrRateLimit`/`Other` rolls `CancelPending` back
    /// to `PartiallyFilled` or `Accepted`.
    CancelRejected {
        order_id: OrderId,
        kind: CancelRejectKind,
        reason: String,
        timestamp_us: Timestamp,
    },
    /// Transition an order to `Canceled`, releasing reservation immediately iff
    /// `final_venue_proof == true` (otherwise pinning `awaiting_final_readback = true`).
    CancelOrder {
        order_id: OrderId,
        final_venue_proof: bool,
        timestamp_us: Timestamp,
    },
    /// Transition an order to `Rejected`, handling `UnsubmittedIntent` (by `client_order_id`)
    /// separately from `VenueReport` (by bound `order_id` + `final_venue_proof`).
    RejectOrder {
        order_id: OrderId,
        origin: RejectionOrigin,
        reason: String,
        final_venue_proof: bool,
        timestamp_us: Timestamp,
    },
    /// Amend an active order's quantity and/or price subject to non-increasing notional
    /// and execution price bound before incrementing `revision`.
    ModifyOrder {
        order_id: OrderId,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
        timestamp_us: Timestamp,
    },
    /// Reconcile local ledger state against an authoritative exchange snapshot, releasing
    /// `awaiting_final_readback` orders proven absent from exchange open orders.
    ReconcileSnapshot {
        exchange_orders: Vec<OpenOrder>,
        exchange_positions: Option<Vec<Position>>,
        exchange_cash_balance: Option<Decimal>,
        exchange_account_readback: Option<AccountView>,
        reconciled_at_us: Timestamp,
    },
    /// Update mark prices and recompute unrealized PnL and drawdown atomically.
    MarkPrices {
        prices: HashMap<Symbol, Price>,
        timestamp_us: Timestamp,
    },
    /// Record an externally reported venue order that lacks a prior local `SubmitOrder`
    /// admission, latching `recovery_required = true` while preserving order/fill accounting.
    ObserveExternalOrder {
        order_id: OrderId,
        client_order_id: Option<String>,
        account_id: Option<AccountId>,
        venue: Option<VenueId>,
        symbol: Symbol,
        side: Side,
        quantity: Quantity,
        requested_price: Option<Price>,
        strategy_id: String,
        timestamp_us: Timestamp,
    },
    /// Confirm venue acknowledgement (`PendingNew -> Accepted`) for an already-bound `OrderId`.
    ConfirmVenueAck {
        order_id: OrderId,
        timestamp_us: Timestamp,
    },
    /// Update only the authoritative cash balance and recompute drawdown atomically.
    UpdateCashBalance { cash_balance: Decimal },
    /// Publish an externally validated account readback (cash, positions, inventory, attestations)
    /// without releasing pending order readback holds.
    PublishAccountReadback {
        account_view: AccountView,
        observed_at_us: Timestamp,
    },
}

/// Outcome returned by [`crate::AccountLedger::apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerTransition {
    /// A state-mutating transition committed atomically and advanced `ledger_sequence`.
    Committed {
        sequence: u64,
        kind: LedgerTransitionKind,
    },
    /// A duplicate `(order_id, fill_id)` or `(order_id, fee_id)` was ignored with zero mutation.
    DuplicateIgnored {
        sequence: u64,
        order_id: OrderId,
        event_id: String,
    },
}

impl LedgerTransition {
    /// Returns the ledger sequence number after this transition.
    #[inline]
    pub const fn sequence(&self) -> u64 {
        match self {
            Self::Committed { sequence, .. } | Self::DuplicateIgnored { sequence, .. } => *sequence,
        }
    }

    /// Returns `true` if this transition mutated ledger state and advanced `ledger_sequence`.
    #[inline]
    pub const fn is_committed(&self) -> bool {
        matches!(self, Self::Committed { .. })
    }
}

/// Typed description of a committed ledger mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerTransitionKind {
    OrderSubmitted {
        client_order_id: String,
    },
    OrderAcknowledged {
        client_order_id: String,
        order_id: OrderId,
        state: LedgerOrderState,
    },
    FillApplied {
        order_id: OrderId,
        fill_id: String,
        order_state: LedgerOrderState,
        realized_pnl_delta: Decimal,
        position_closed: bool,
    },
    FeeApplied {
        order_id: OrderId,
        fee_id: String,
        amount: Decimal,
    },
    CancelRequested {
        order_id: OrderId,
    },
    CancelRejected {
        order_id: OrderId,
        state: LedgerOrderState,
        kind: CancelRejectKind,
    },
    OrderCanceled {
        order_id: OrderId,
        awaiting_final_readback: bool,
    },
    OrderRejected {
        order_id: OrderId,
        origin: RejectionOrigin,
        awaiting_final_readback: bool,
    },
    OrderModified {
        order_id: OrderId,
        revision: u32,
        state: LedgerOrderState,
    },
    Reconciled {
        exchange_reconciled: bool,
        mismatch_count: u64,
        released_readback_count: usize,
    },
    PricesMarked {
        updated_symbols: usize,
    },
    ExternalOrderObserved {
        order_id: OrderId,
    },
    VenueAckConfirmed {
        order_id: OrderId,
        state: LedgerOrderState,
    },
    CashBalanceUpdated {
        cash_balance: Decimal,
    },
    AccountReadbackPublished,
}
