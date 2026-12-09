//! Domain entities, reservation metadata, journal, reconciliation state,
//! and error types owned exclusively by [`crate::AccountLedger`].

use hft_core::{
    AccountId, AssetClass, InstrumentKey, InstrumentPrecision, LotQty, OrderId, OrderType, Price,
    ProductType, Quantity, Side, Symbol, TimeInForce, Timestamp, VenueId,
};
use ports::{
    AssetInventoryRecord, NotionalFillContract, OrderIntentEnvelope, OrderStatus,
    ReconciliationException, TokenizedSecuritiesRuntimeAttestation,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use thiserror::Error;

/// Bounded FIFO replay capacity for recent accounting event keys.
pub const ACCOUNTING_EVENT_REPLAY_CAPACITY: usize = 200_000;

/// Default maximum number of terminal orders retained before FIFO pruning.
pub const DEFAULT_MAX_RETAINED_TERMINAL_ORDERS: usize = 4_096;

/// Errors emitted by [`crate::AccountLedger::apply`] or configuration checks.
///
/// Every `Err` return guarantees validate-before-mutate atomicity: `ledger_sequence`,
/// balances, positions, and open orders remain untouched.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LedgerError {
    #[error("invalid order intent: {0}")]
    InvalidOrderIntent(&'static str),
    #[error("duplicate client_order_id '{0}'")]
    DuplicateClientOrderId(String),
    #[error("duplicate order_id '{0}'")]
    DuplicateOrderId(String),
    #[error("unknown client_order_id '{0}'")]
    UnknownClientOrderId(String),
    #[error("unknown order_id '{0}'")]
    UnknownOrderId(String),
    #[error(
        "reduce_only rejected for {symbol}: side={side:?}, requested_qty={requested_qty}, position_qty={position_qty}"
    )]
    ReduceOnlyRejected {
        symbol: Symbol,
        side: Side,
        requested_qty: Decimal,
        position_qty: Decimal,
    },
    #[error("ack payload mismatch for client_order_id '{client_order_id}': {reason}")]
    AckPayloadMismatch {
        client_order_id: String,
        reason: &'static str,
    },
    #[error("invalid state transition for order '{order_id}' from {from:?} on {action}")]
    InvalidStateTransition {
        order_id: String,
        from: LedgerOrderState,
        action: &'static str,
    },
    #[error("invalid order modification for '{order_id}': {reason}")]
    InvalidModification {
        order_id: String,
        reason: &'static str,
    },
    #[error("reconciliation required (order={order_id:?}): {reason}")]
    ReconciliationRequired {
        order_id: Option<String>,
        reason: String,
    },
    #[error("invalid reconciliation snapshot: {0}")]
    InvalidReconciliationSnapshot(String),
    #[error("invalid mark price for {symbol}: {price}")]
    InvalidMarkPrice { symbol: Symbol, price: Decimal },
    #[error("arithmetic overflow: {0}")]
    ArithmeticOverflow(&'static str),
    #[error("ledger_sequence overflow")]
    SequenceOverflow,
}

/// Canonical instrument metadata registered on an [`crate::AccountLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerInstrument {
    pub symbol: Symbol,
    pub venue_symbol: String,
    pub venue: VenueId,
    pub asset_class: AssetClass,
    pub product_type: ProductType,
    pub precision: Option<InstrumentPrecision>,
}

/// Account-level cash, PnL, drawdown, inventory, and attestation state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerAccount {
    pub account_id: Option<AccountId>,
    pub venue: Option<VenueId>,
    pub cash_balance: Decimal,
    pub total_fees: Decimal,
    pub realized_pnl: Decimal,
    pub unrealized_pnl: Decimal,
    pub high_water_mark: Decimal,
    pub drawdown_pct: f64,
    pub max_drawdown_pct: f64,
    pub session_start_us: Timestamp,
    pub asset_inventory: HashMap<String, AssetInventoryRecord>,
    pub tokenized_securities_attestations:
        HashMap<InstrumentKey, TokenizedSecuritiesRuntimeAttestation>,
}

impl Default for LedgerAccount {
    fn default() -> Self {
        Self {
            account_id: None,
            venue: None,
            cash_balance: Decimal::ZERO,
            total_fees: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
            unrealized_pnl: Decimal::ZERO,
            high_water_mark: Decimal::ZERO,
            drawdown_pct: 0.0,
            max_drawdown_pct: 0.0,
            session_start_us: 0,
            asset_inventory: HashMap::new(),
            tokenized_securities_attestations: HashMap::new(),
        }
    }
}

/// Canonical open position held by [`crate::AccountLedger`].
///
/// Invariant: a `LedgerPosition` is NEVER stored when `quantity == Decimal::ZERO`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerPosition {
    pub symbol: Symbol,
    pub venue_symbol: String,
    pub quantity: Decimal,
    pub lot_qty: Option<LotQty>,
    pub vwap_price: Decimal,
    pub realized_pnl: Decimal,
    pub unrealized_pnl: Decimal,
    pub updated_at_us: Timestamp,
}

/// Unified OMS order lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LedgerOrderState {
    PendingNew,
    Accepted,
    PartiallyFilled,
    CancelPending,
    Filled,
    Canceled,
    Rejected,
    Expired,
    Replaced,
}

impl LedgerOrderState {
    /// Returns `true` for active non-terminal order states.
    #[inline]
    pub const fn is_open(self) -> bool {
        matches!(
            self,
            Self::PendingNew | Self::Accepted | Self::PartiallyFilled | Self::CancelPending
        )
    }

    /// Returns `true` for terminal order states.
    #[inline]
    pub const fn is_terminal(self) -> bool {
        !self.is_open()
    }

    /// Maps into legacy `ports::OrderStatus` for downstream inspection.
    #[inline]
    pub const fn to_order_status(self) -> OrderStatus {
        match self {
            Self::PendingNew => OrderStatus::New,
            Self::Accepted | Self::CancelPending => OrderStatus::Accepted,
            Self::PartiallyFilled => OrderStatus::PartiallyFilled,
            Self::Filled => OrderStatus::Filled,
            Self::Canceled => OrderStatus::Canceled,
            Self::Rejected => OrderStatus::Rejected,
            Self::Expired => OrderStatus::Expired,
            Self::Replaced => OrderStatus::Replaced,
        }
    }
}

/// Embedded admission-time reservation metadata owned by each [`LedgerOrder`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerReservation {
    pub unit_price: Price,
    pub execution_price_bound: Price,
    pub observed_unit_price: Price,
    pub is_passive_post_only: bool,
    pub awaiting_final_readback: bool,
    pub notional_contract: Option<NotionalFillContract>,
}

impl LedgerReservation {
    /// Derives and validates a fail-closed admission reservation from an [`OrderIntentEnvelope`].
    pub fn from_envelope(envelope: &OrderIntentEnvelope) -> Result<Self, LedgerError> {
        let intent = &envelope.intent;
        if envelope.client_order_id.trim().is_empty() {
            return Err(LedgerError::InvalidOrderIntent(
                "client_order_id must not be empty",
            ));
        }
        if intent.strategy_id.trim().is_empty() {
            return Err(LedgerError::InvalidOrderIntent(
                "strategy_id must not be empty",
            ));
        }
        if intent.symbol.as_str().trim().is_empty() {
            return Err(LedgerError::InvalidOrderIntent("symbol must not be empty"));
        }
        if intent.quantity.0 <= Decimal::ZERO {
            return Err(LedgerError::InvalidOrderIntent(
                "order quantity must be strictly positive",
            ));
        }

        let (unit_price, execution_price_bound) =
            match intent.order_type {
                OrderType::Limit => {
                    let price = intent.price.ok_or(LedgerError::InvalidOrderIntent(
                        "limit order requires a positive limit price",
                    ))?;
                    if price.0 <= Decimal::ZERO {
                        return Err(LedgerError::InvalidOrderIntent(
                            "limit order price must be strictly positive",
                        ));
                    }
                    (price, price)
                }
                OrderType::Market => {
                    if intent.price.is_some() {
                        return Err(LedgerError::InvalidOrderIntent(
                            "market order must not specify a limit price",
                        ));
                    }
                    let reference = envelope.price_reference.as_ref().ok_or(
                        LedgerError::InvalidOrderIntent(
                            "market order reservation requires an admitted price_reference",
                        ),
                    )?;
                    let slippage = envelope
                        .lifecycle
                        .max_slippage_bps
                        .filter(|bps| (1..=10_000).contains(bps))
                        .ok_or(LedgerError::InvalidOrderIntent(
                            "market order reservation requires max_slippage_bps in 1..=10000",
                        ))?;
                    if reference.price.0 <= Decimal::ZERO
                        || reference.symbol != intent.symbol
                        || reference.side != intent.side
                        || intent
                            .target_venue
                            .is_some_and(|venue| reference.venue != venue)
                    {
                        return Err(LedgerError::InvalidOrderIntent(
                            "market order price_reference mismatches intent identity or price",
                        ));
                    }
                    let scale = |bps: i32| -> Option<Price> {
                        reference
                            .price
                            .0
                            .checked_mul(Decimal::from(bps))
                            .and_then(|v| v.checked_div(Decimal::from(10_000)))
                            .map(Price)
                    };
                    let gross_price = scale(10_000 + slippage).ok_or(
                        LedgerError::ArithmeticOverflow("market order upper slippage bound"),
                    )?;
                    let bound = match intent.side {
                        Side::Buy => gross_price,
                        Side::Sell => scale(10_000 - slippage).ok_or(
                            LedgerError::ArithmeticOverflow("market order lower slippage bound"),
                        )?,
                    };
                    (gross_price, bound)
                }
            };

        intent
            .quantity
            .0
            .checked_mul(unit_price.0)
            .ok_or(LedgerError::ArithmeticOverflow(
                "order reservation notional",
            ))?;

        let reservation = Self {
            unit_price,
            execution_price_bound,
            observed_unit_price: unit_price,
            is_passive_post_only: intent.time_in_force == TimeInForce::PostOnly
                && !envelope.lifecycle.reduce_only,
            awaiting_final_readback: false,
            notional_contract: None,
        };
        reservation.validate(intent.side, intent.quantity)?;
        Ok(reservation)
    }

    /// Validates internal reservation invariants and notional overflow safety.
    pub fn validate(&self, side: Side, quantity: Quantity) -> Result<(), LedgerError> {
        if quantity.0 <= Decimal::ZERO
            || self.unit_price.0 <= Decimal::ZERO
            || self.execution_price_bound.0 < Decimal::ZERO
            || self.execution_price_bound.0 > self.unit_price.0
            || (side == Side::Buy && self.execution_price_bound != self.unit_price)
            || self.observed_unit_price.0 < self.unit_price.0
        {
            return Err(LedgerError::InvalidOrderIntent(
                "reservation pricing bounds failed invariant check",
            ));
        }
        quantity.0.checked_mul(self.observed_unit_price.0).ok_or(
            LedgerError::ArithmeticOverflow("order reservation notional overflow"),
        )?;
        Ok(())
    }

    /// Returns `true` when `price` satisfies the admitted buy ceiling or sell floor.
    #[inline]
    pub fn permits_execution_price(&self, side: Side, price: Price) -> bool {
        price.0 > Decimal::ZERO
            && match side {
                Side::Buy => price.0 <= self.execution_price_bound.0,
                Side::Sell => price.0 >= self.execution_price_bound.0,
            }
    }
}

/// Canonical order record unifying OMS lifecycle and risk reservation state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerOrder {
    pub client_order_id: String,
    pub order_id: Option<OrderId>,
    pub venue_order_id: Option<String>,
    pub venue_order_history: Vec<String>,
    pub strategy_id: String,
    pub account_id: Option<AccountId>,
    pub venue: Option<VenueId>,
    pub symbol: Symbol,
    pub asset_class: AssetClass,
    pub product_type: ProductType,
    pub side: Side,
    pub order_type: OrderType,
    pub tif: TimeInForce,
    pub reduce_only: bool,
    pub limit_price: Option<Price>,
    pub original_qty: Quantity,
    pub filled_qty: Quantity,
    pub remaining_qty: Quantity,
    pub avg_fill_price: Option<Price>,
    pub state: LedgerOrderState,
    pub revision: u32,
    pub state_changed_at_us: Timestamp,
    pub rejection_reason: Option<String>,
    pub reservation: LedgerReservation,
    /// `true` when admitted through [`crate::LedgerAction::SubmitOrder`] with an approved
    /// reservation; `false` for externally observed or unapproved venue-modified orders.
    #[serde(default = "default_true")]
    pub has_approved_reservation: bool,
    /// `true` when an externally observed venue order lacked a `client_order_id` and uses
    /// an internal synthetic key rather than an exchange client identity.
    #[serde(default)]
    pub external_client_id_absent: bool,
}

const fn default_true() -> bool {
    true
}

impl LedgerOrder {
    /// Returns the venue-visible `client_order_id`, or `None` for external orders observed
    /// without a client identity.
    #[inline]
    pub fn client_order_id_opt(&self) -> Option<&str> {
        (!self.external_client_id_absent).then_some(self.client_order_id.as_str())
    }

    /// Returns `true` while this order is queued locally and not yet bound to a venue `OrderId`.
    #[inline]
    pub fn is_queued(&self) -> bool {
        self.state == LedgerOrderState::PendingNew && self.order_id.is_none()
    }

    /// Returns `true` while this order holds an active or readback-pinned risk reservation.
    #[inline]
    pub fn has_active_reservation(&self) -> bool {
        self.state.is_open() || self.reservation.awaiting_final_readback
    }

    /// Conservative valuation unit price for pending risk exposure.
    #[inline]
    pub fn conservative_risk_price(&self) -> Price {
        Price(
            self.limit_price
                .map_or(self.reservation.observed_unit_price.0, |limit| {
                    limit.0.max(self.reservation.observed_unit_price.0)
                }),
        )
    }
}

/// Separate fill and fee idempotency namespaces plus bounded replay and terminal queues.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LedgerFillJournal {
    pub processed_fill_ids: HashMap<OrderId, HashSet<String>>,
    pub processed_fee_ids: HashMap<OrderId, HashSet<String>>,
    pub recent_accounting_event_ids: VecDeque<(OrderId, String)>,
    pub terminal_order_queue: VecDeque<String>,
}

impl LedgerFillJournal {
    pub(crate) fn record_accounting_event(&mut self, order_id: OrderId, event_key: String) {
        if self.recent_accounting_event_ids.len() >= ACCOUNTING_EVENT_REPLAY_CAPACITY {
            self.recent_accounting_event_ids.pop_front();
        }
        self.recent_accounting_event_ids
            .push_back((order_id, event_key));
    }

    pub(crate) fn has_fill(&self, order_id: &OrderId, fill_id: &str) -> bool {
        self.processed_fill_ids
            .get(order_id)
            .is_some_and(|ids| ids.contains(fill_id))
    }

    pub(crate) fn has_fee(&self, order_id: &OrderId, fee_id: &str) -> bool {
        self.processed_fee_ids
            .get(order_id)
            .is_some_and(|ids| ids.contains(fee_id))
    }
}

/// Exchange reconciliation state and exception log owned by [`crate::AccountLedger`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LedgerReconciliation {
    pub exchange_reconciled: bool,
    pub mismatch_count: u64,
    pub last_reconciled_at_us: Timestamp,
    pub recovery_required: bool,
    pub checkpoint_supplied: bool,
    pub exceptions: Vec<ReconciliationException>,
}

impl LedgerReconciliation {
    pub(crate) fn record_exception(
        &mut self,
        order_id: Option<OrderId>,
        reason: impl Into<String>,
    ) {
        self.exceptions.push(ReconciliationException {
            order_id,
            reason: reason.into(),
            event: None,
        });
    }
}
