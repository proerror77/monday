//! Zero-copy borrowed [`LedgerView`] and cold projection input snapshots.

use crate::ledger::AccountLedger;
use crate::types::{LedgerOrderState, LedgerPosition};
use hft_core::{
    AccountId, LotQty, OrderId, OrderType, Price, Quantity, Side, Symbol, TimeInForce, Timestamp,
    VenueId,
};
use ports::{
    AccountView, LedgerOrderSummary, LedgerReadView, PendingRiskExposure, RestingBookOrder,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// Read-only view of one open position inside [`LedgerView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerPositionView {
    pub symbol: Symbol,
    pub venue_symbol: String,
    pub quantity: Decimal,
    pub lot_qty: Option<LotQty>,
    pub vwap_price: Decimal,
    pub realized_pnl: Decimal,
    pub unrealized_pnl: Decimal,
    pub updated_at_us: Timestamp,
}

impl From<&LedgerPosition> for LedgerPositionView {
    fn from(pos: &LedgerPosition) -> Self {
        Self {
            symbol: pos.symbol.clone(),
            venue_symbol: pos.venue_symbol.clone(),
            quantity: pos.quantity,
            lot_qty: pos.lot_qty,
            vwap_price: pos.vwap_price,
            realized_pnl: pos.realized_pnl,
            unrealized_pnl: pos.unrealized_pnl,
            updated_at_us: pos.updated_at_us,
        }
    }
}

/// Read-only view of one active non-terminal order inside [`LedgerView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerOrderView {
    pub client_order_id: String,
    pub order_id: Option<OrderId>,
    pub venue_order_id: Option<String>,
    pub strategy_id: String,
    pub account_id: Option<AccountId>,
    pub venue: Option<VenueId>,
    pub symbol: Symbol,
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
    pub is_passive_post_only: bool,
    pub awaiting_final_readback: bool,
}

/// Read-only reconciliation summary inside [`LedgerView`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LedgerReconciliationView {
    pub exchange_reconciled: bool,
    pub mismatch_count: u64,
    pub last_reconciled_at_us: Timestamp,
    pub recovery_required: bool,
    pub checkpoint_supplied: bool,
    pub exception_count: usize,
}

/// Canonical zero-copy read view maintained in place by [`crate::AccountLedger`].
///
/// Hot-path consumers borrow `&LedgerView` with zero allocations, zero clones,
/// and zero atomic operations. Cross-thread readers subscribe through
/// `SnapshotContainer<LedgerView>`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LedgerView {
    pub(crate) ledger_sequence: u64,
    pub(crate) account: AccountView,
    pub(crate) total_fees: Decimal,
    pub(crate) positions_by_symbol: HashMap<Symbol, usize>,
    pub(crate) positions: Vec<LedgerPositionView>,
    pub(crate) open_order_by_id: HashMap<OrderId, usize>,
    pub(crate) open_order_by_client: HashMap<String, usize>,
    pub(crate) open_orders: Vec<LedgerOrderView>,
    pub(crate) pending_risk_exposures: Vec<PendingRiskExposure>,
    pub(crate) reconciliation: LedgerReconciliationView,
}

impl LedgerView {
    /// Monotonic committed state sequence number.
    #[inline]
    pub const fn ledger_sequence(&self) -> u64 {
        self.ledger_sequence
    }

    /// Zero-copy compatibility borrow of the canonical [`AccountView`].
    #[inline]
    pub fn account(&self) -> &AccountView {
        &self.account
    }

    /// Cumulative fees charged on this account.
    #[inline]
    pub const fn total_fees(&self) -> Decimal {
        self.total_fees
    }

    /// Total account equity (`cash_balance + sum(vwap * qty + unrealized_pnl)`).
    #[inline]
    pub fn equity(&self) -> Decimal {
        self.account.equity()
    }

    /// Zero-copy lookup of a non-zero open position by normalized symbol.
    #[inline]
    pub fn position(&self, symbol: &Symbol) -> Option<&LedgerPositionView> {
        self.positions_by_symbol
            .get(symbol)
            .and_then(|&idx| self.positions.get(idx))
    }

    /// Deterministic slice of all non-zero open positions, sorted by `(symbol, venue_symbol)`.
    #[inline]
    pub fn positions(&self) -> &[LedgerPositionView] {
        &self.positions
    }

    /// Zero-copy lookup of an active non-terminal open order by bound `OrderId`.
    #[inline]
    pub fn open_order(&self, order_id: &OrderId) -> Option<&LedgerOrderView> {
        self.open_order_by_id
            .get(order_id)
            .and_then(|&idx| self.open_orders.get(idx))
    }

    /// Zero-copy lookup of an active non-terminal open order by `client_order_id`.
    #[inline]
    pub fn open_order_by_client(&self, client_order_id: &str) -> Option<&LedgerOrderView> {
        self.open_order_by_client
            .get(client_order_id)
            .and_then(|&idx| self.open_orders.get(idx))
    }

    /// Deterministic slice of active non-terminal open orders sorted by `(client_order_id, order_id)`.
    #[inline]
    pub fn open_orders(&self) -> &[LedgerOrderView] {
        &self.open_orders
    }

    /// Zero-allocation iterator over active open orders belonging to `strategy_id`.
    pub fn open_orders_for_strategy<'a>(
        &'a self,
        strategy_id: &'a str,
    ) -> impl Iterator<Item = &'a LedgerOrderView> {
        self.open_orders
            .iter()
            .filter(move |order| order.strategy_id == strategy_id)
    }

    /// Zero-allocation iterator over active open orders on `symbol`.
    pub fn open_orders_for_symbol<'a>(
        &'a self,
        symbol: &'a Symbol,
    ) -> impl Iterator<Item = &'a LedgerOrderView> {
        self.open_orders
            .iter()
            .filter(move |order| &order.symbol == symbol)
    }

    /// Returns `true` if at least one active non-terminal order exists for `symbol`.
    #[inline]
    pub fn has_open_order_for_symbol(&self, symbol: &Symbol) -> bool {
        self.open_orders.iter().any(|order| &order.symbol == symbol)
    }

    /// Returns `true` if at least one active non-terminal order exists for `(strategy_id, symbol)`.
    #[inline]
    pub fn has_open_order_for_strategy_symbol(&self, strategy_id: &str, symbol: &Symbol) -> bool {
        self.open_orders
            .iter()
            .any(|order| order.strategy_id == strategy_id && &order.symbol == symbol)
    }

    /// Precomputed pending risk exposures covering all active non-terminal orders
    /// plus terminal orders pinned with `awaiting_final_readback == true`.
    #[inline]
    pub fn pending_risk_exposures(&self) -> &[PendingRiskExposure] {
        &self.pending_risk_exposures
    }

    /// Zero-copy borrow of the current exchange reconciliation summary.
    #[inline]
    pub fn reconciliation(&self) -> &LedgerReconciliationView {
        &self.reconciliation
    }

    /// Builds a deterministic cold projection input snapshot suitable for constructing
    /// `monday.account_ledger_projection.v1` outside the hot path without coupling
    /// `hft-account-ledger` to `hft-governance-contracts`.
    pub fn projection_input(&self) -> AccountLedgerProjectionInput {
        let positions = self
            .positions
            .iter()
            .map(|pos| LedgerPositionProjectionInput {
                symbol: pos.symbol.as_str().to_string(),
                venue_symbol: pos.venue_symbol.clone(),
                exact_decimal_qty: pos.quantity,
                vwap_price: pos.vwap_price,
                realized_pnl_usd: pos.realized_pnl,
                unrealized_pnl_usd: pos.unrealized_pnl,
                updated_at_us: pos.updated_at_us,
            })
            .collect();
        let open_orders = self
            .open_orders
            .iter()
            .map(|order| {
                let effective_order_id = order
                    .order_id
                    .as_ref()
                    .map(|id| id.0.clone())
                    .unwrap_or_else(|| order.client_order_id.clone());
                LedgerOpenOrderProjectionInput {
                    order_id: effective_order_id,
                    client_order_id: order.client_order_id.clone(),
                    symbol: order.symbol.as_str().to_string(),
                    side: order.side,
                    order_type: order.order_type,
                    tif: order.tif,
                    reduce_only: order.reduce_only,
                    limit_price: order.limit_price.map(|p| p.0),
                    original_qty: order.original_qty.0,
                    filled_qty: order.filled_qty.0,
                    remaining_qty: order.remaining_qty.0,
                    state: order.state,
                }
            })
            .collect();
        AccountLedgerProjectionInput {
            ledger_sequence: self.ledger_sequence,
            positions,
            open_orders,
            reconciliation: LedgerReconciliationProjectionInput {
                exchange_reconciled: self.reconciliation.exchange_reconciled,
                mismatch_count: self.reconciliation.mismatch_count,
                last_reconciled_at_us: self.reconciliation.last_reconciled_at_us,
            },
        }
    }

    /// Deterministic lowercase 64-hex SHA-256 digest of the canonical view state.
    pub fn state_digest(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.ledger_sequence.to_le_bytes());
        update_opt_str(
            &mut hasher,
            self.account.account_id.as_ref().map(|id| id.0.as_str()),
        );
        update_decimal(&mut hasher, self.account.cash_balance);
        update_decimal(&mut hasher, self.total_fees);
        update_decimal(&mut hasher, self.account.realized_pnl);
        update_decimal(&mut hasher, self.account.unrealized_pnl);
        update_decimal(&mut hasher, self.account.high_water_mark);
        update_f64(&mut hasher, self.account.drawdown_pct);
        update_f64(&mut hasher, self.account.max_drawdown_pct);
        hasher.update(self.account.session_start_us.to_le_bytes());
        hasher.update((self.positions.len() as u64).to_le_bytes());
        for pos in &self.positions {
            update_str(&mut hasher, pos.symbol.as_str());
            update_str(&mut hasher, &pos.venue_symbol);
            update_decimal(&mut hasher, pos.quantity);
            update_opt_i64(&mut hasher, pos.lot_qty.map(LotQty::lots));
            update_decimal(&mut hasher, pos.vwap_price);
            update_decimal(&mut hasher, pos.realized_pnl);
            update_decimal(&mut hasher, pos.unrealized_pnl);
            hasher.update(pos.updated_at_us.to_le_bytes());
        }
        hasher.update((self.open_orders.len() as u64).to_le_bytes());
        for order in &self.open_orders {
            update_str(&mut hasher, &order.client_order_id);
            update_opt_str(&mut hasher, order.order_id.as_ref().map(|id| id.0.as_str()));
            update_opt_str(&mut hasher, order.venue_order_id.as_deref());
            update_str(&mut hasher, &order.strategy_id);
            update_opt_str(
                &mut hasher,
                order.account_id.as_ref().map(|id| id.0.as_str()),
            );
            update_opt_u16(&mut hasher, order.venue.map(|v| v.0));
            update_str(&mut hasher, order.symbol.as_str());
            hasher.update([
                side_tag(order.side),
                order_type_tag(order.order_type),
                tif_tag(order.tif),
                u8::from(order.reduce_only),
                order.state as u8,
                u8::from(order.is_passive_post_only),
                u8::from(order.awaiting_final_readback),
            ]);
            update_opt_decimal(&mut hasher, order.limit_price.map(|p| p.0));
            update_decimal(&mut hasher, order.original_qty.0);
            update_decimal(&mut hasher, order.filled_qty.0);
            update_decimal(&mut hasher, order.remaining_qty.0);
            update_opt_decimal(&mut hasher, order.avg_fill_price.map(|p| p.0));
            hasher.update(order.revision.to_le_bytes());
            hasher.update(order.state_changed_at_us.to_le_bytes());
        }
        hasher.update((self.pending_risk_exposures.len() as u64).to_le_bytes());
        for exp in &self.pending_risk_exposures {
            update_str(&mut hasher, &exp.strategy_id);
            update_str(&mut hasher, exp.symbol.as_str());
            update_decimal(&mut hasher, exp.quantity.0);
            update_decimal(&mut hasher, exp.notional);
            hasher.update([
                exp.asset_class as u8,
                exp.product_type as u8,
                u8::from(exp.is_passive_post_only),
                u8::from(exp.cancel_requested),
                u8::from(exp.reduce_only),
            ]);
        }
        hasher.update([
            u8::from(self.reconciliation.exchange_reconciled),
            u8::from(self.reconciliation.recovery_required),
            u8::from(self.reconciliation.checkpoint_supplied),
        ]);
        hasher.update(self.reconciliation.mismatch_count.to_le_bytes());
        hasher.update(self.reconciliation.last_reconciled_at_us.to_le_bytes());
        hasher.update((self.reconciliation.exception_count as u64).to_le_bytes());
        hex::encode(hasher.finalize())
    }
}

impl LedgerReadView for AccountLedger {
    #[inline]
    fn account(&self) -> &AccountView {
        self.account_view()
    }

    #[inline]
    fn position_qty(&self, symbol: &Symbol) -> Decimal {
        self.positions
            .get(symbol)
            .map_or(Decimal::ZERO, |pos| pos.quantity)
    }

    #[inline]
    fn order_id_for_client(&self, client_order_id: &str) -> Option<&OrderId> {
        self.order_by_client(client_order_id)
            .and_then(|order| order.order_id.as_ref())
    }

    #[inline]
    fn order_info_by_id(&self, order_id: &OrderId) -> Option<LedgerOrderSummary<'_>> {
        self.order_by_id(order_id).map(|order| LedgerOrderSummary {
            client_order_id: order.client_order_id_opt(),
            order_id: order.order_id.as_ref(),
            strategy_id: order.strategy_id.as_str(),
            symbol: &order.symbol,
            side: order.side,
            tif: order.tif,
            reduce_only: order.reduce_only,
            is_open: order.state.is_open(),
            locally_admitted: order.has_approved_reservation,
        })
    }

    #[inline]
    fn is_client_order_open(&self, client_order_id: &str) -> bool {
        self.order_by_client(client_order_id)
            .is_some_and(|order| order.state.is_open())
    }

    #[inline]
    fn has_open_order_for_symbol(&self, symbol: &Symbol) -> bool {
        self.active_order_clients.iter().any(|cid| {
            self.orders
                .get(cid)
                .is_some_and(|order| order.state.is_open() && &order.symbol == symbol)
        })
    }

    #[inline]
    fn has_open_order_for_strategy_symbol(&self, strategy_id: &str, symbol: &Symbol) -> bool {
        self.active_order_clients.iter().any(|cid| {
            self.orders.get(cid).is_some_and(|order| {
                order.state.is_open() && order.strategy_id == strategy_id && &order.symbol == symbol
            })
        })
    }

    #[inline]
    fn for_each_resting_book_order(
        &self,
        venue: VenueId,
        symbol: &Symbol,
        visitor: &mut dyn FnMut(RestingBookOrder),
    ) {
        if self.active_order_clients.is_empty() {
            return;
        }
        for cid in &self.active_order_clients {
            let Some(order) = self.orders.get(cid) else {
                continue;
            };
            if !matches!(
                order.state,
                LedgerOrderState::Accepted
                    | LedgerOrderState::PartiallyFilled
                    | LedgerOrderState::CancelPending
            ) {
                continue;
            }
            if order.order_type != OrderType::Limit
                || !matches!(order.tif, TimeInForce::GTC | TimeInForce::PostOnly)
            {
                continue;
            }
            if order.venue.or(self.account.venue) != Some(venue) || &order.symbol != symbol {
                continue;
            }
            if order.remaining_qty.0 <= Decimal::ZERO {
                continue;
            }
            let Some(limit_price) = order.limit_price.filter(|p| p.0 > Decimal::ZERO) else {
                continue;
            };
            visitor(RestingBookOrder {
                side: order.side,
                limit_price,
                remaining_qty: order.remaining_qty,
            });
        }
    }

    #[inline]
    fn equity(&self) -> Decimal {
        self.account.cash_balance
            + self
                .positions
                .values()
                .map(|pos| pos.vwap_price * pos.quantity + pos.unrealized_pnl)
                .sum::<Decimal>()
    }
}

fn update_str(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

fn update_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(s) => {
            hasher.update([1u8]);
            update_str(hasher, s);
        }
        None => hasher.update([0u8]),
    }
}

fn update_opt_u16(hasher: &mut Sha256, value: Option<u16>) {
    match value {
        Some(v) => {
            hasher.update([1u8]);
            hasher.update(v.to_le_bytes());
        }
        None => hasher.update([0u8]),
    }
}

fn update_opt_i64(hasher: &mut Sha256, value: Option<i64>) {
    match value {
        Some(v) => {
            hasher.update([1u8]);
            hasher.update(v.to_le_bytes());
        }
        None => hasher.update([0u8]),
    }
}

fn update_f64(hasher: &mut Sha256, value: f64) {
    let normalized = if value == 0.0 { 0.0 } else { value };
    hasher.update(normalized.to_le_bytes());
}

fn update_decimal(hasher: &mut Sha256, value: Decimal) {
    let normalized = if value.is_zero() {
        Decimal::ZERO
    } else {
        value.normalize()
    };
    hasher.update(normalized.serialize());
}

fn update_opt_decimal(hasher: &mut Sha256, value: Option<Decimal>) {
    match value {
        Some(d) => {
            hasher.update([1u8]);
            update_decimal(hasher, d);
        }
        None => hasher.update([0u8]),
    }
}

const fn side_tag(side: Side) -> u8 {
    match side {
        Side::Buy => 0,
        Side::Sell => 1,
    }
}

const fn order_type_tag(order_type: OrderType) -> u8 {
    match order_type {
        OrderType::Market => 0,
        OrderType::Limit => 1,
    }
}

const fn tif_tag(tif: TimeInForce) -> u8 {
    match tif {
        TimeInForce::GTC => 0,
        TimeInForce::IOC => 1,
        TimeInForce::FOK => 2,
        TimeInForce::PostOnly => 3,
    }
}

/// Pure in-process snapshot of fields needed by cold `AccountLedgerProjectionV1` builders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountLedgerProjectionInput {
    pub ledger_sequence: u64,
    pub positions: Vec<LedgerPositionProjectionInput>,
    pub open_orders: Vec<LedgerOpenOrderProjectionInput>,
    pub reconciliation: LedgerReconciliationProjectionInput,
}

/// Position entry inside [`AccountLedgerProjectionInput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerPositionProjectionInput {
    pub symbol: String,
    pub venue_symbol: String,
    pub exact_decimal_qty: Decimal,
    pub vwap_price: Decimal,
    pub realized_pnl_usd: Decimal,
    pub unrealized_pnl_usd: Decimal,
    pub updated_at_us: Timestamp,
}

/// Non-terminal open order entry inside [`AccountLedgerProjectionInput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerOpenOrderProjectionInput {
    pub order_id: String,
    pub client_order_id: String,
    pub symbol: String,
    pub side: Side,
    pub order_type: OrderType,
    pub tif: TimeInForce,
    pub reduce_only: bool,
    pub limit_price: Option<Decimal>,
    pub original_qty: Decimal,
    pub filled_qty: Decimal,
    pub remaining_qty: Decimal,
    pub state: LedgerOrderState,
}

/// Reconciliation summary inside [`AccountLedgerProjectionInput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerReconciliationProjectionInput {
    pub exchange_reconciled: bool,
    pub mismatch_count: u64,
    pub last_reconciled_at_us: Timestamp,
}
