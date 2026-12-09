//! In-place zero-copy [`LedgerView`] and lightweight [`AccountView`] builders
//! for [`AccountLedger`].

use crate::ledger::AccountLedger;
use crate::types::{LedgerOrder, LedgerOrderState};
use crate::view::{LedgerOrderView, LedgerPositionView, LedgerReconciliationView, LedgerView};
use hft_core::{Price, Quantity};
use ports::{AccountView, PendingRiskExposure, Position};
use rust_decimal::Decimal;
use std::collections::HashMap;

impl AccountLedger {
    /// Builds a fresh [`AccountView`] from canonical account balances and non-zero positions
    /// without materializing open orders or pending risk exposures.
    pub fn build_account_view(&self) -> AccountView {
        let mut account_positions = HashMap::with_capacity(self.positions.len());
        for pos in self.positions.values() {
            if pos.quantity == Decimal::ZERO {
                continue;
            }
            account_positions.insert(
                pos.symbol.clone(),
                Position {
                    symbol: pos.symbol.clone(),
                    quantity: Quantity(pos.quantity),
                    avg_price: Price(pos.vwap_price),
                    unrealized_pnl: pos.unrealized_pnl,
                    realized_pnl: pos.realized_pnl,
                },
            );
        }
        AccountView {
            account_id: self.account.account_id.clone(),
            tokenized_securities_attestations: self
                .account
                .tokenized_securities_attestations
                .clone(),
            asset_inventory: self.account.asset_inventory.clone(),
            cash_balance: self.account.cash_balance,
            positions: account_positions,
            unrealized_pnl: self.account.unrealized_pnl,
            realized_pnl: self.account.realized_pnl,
            high_water_mark: self.account.high_water_mark,
            drawdown_pct: self.account.drawdown_pct,
            max_drawdown_pct: self.account.max_drawdown_pct,
            session_start_us: self.account.session_start_us,
        }
    }

    /// Builds active pending risk exposures directly from `active_order_clients` without
    /// cloning `AccountView`, `LedgerOrderView`, or order lookup maps.
    pub(crate) fn build_pending_risk_exposures(&self) -> Vec<PendingRiskExposure> {
        let mut exposures = Vec::with_capacity(self.active_order_clients.len());
        for client_id in &self.active_order_clients {
            let Some(order) = self.orders.get(client_id) else {
                continue;
            };
            if order.has_active_reservation() && order.remaining_qty.0 > Decimal::ZERO {
                exposures.push(order_to_pending_exposure(order));
            }
        }
        exposures
    }

    /// Materializes the canonical zero-copy [`LedgerView`] deterministically from
    /// active/pinned orders and non-zero positions (O(active_orders + positions), never
    /// scanning retained terminal orders).
    pub(crate) fn build_view(&self) -> LedgerView {
        let mut positions: Vec<LedgerPositionView> = self
            .positions
            .values()
            .filter(|pos| pos.quantity != Decimal::ZERO)
            .map(LedgerPositionView::from)
            .collect();
        positions.sort_by(|a, b| {
            a.symbol
                .as_str()
                .cmp(b.symbol.as_str())
                .then_with(|| a.venue_symbol.cmp(&b.venue_symbol))
        });

        let mut positions_by_symbol = HashMap::with_capacity(positions.len());
        let mut account_positions = HashMap::with_capacity(positions.len());
        for (idx, pos) in positions.iter().enumerate() {
            positions_by_symbol.insert(pos.symbol.clone(), idx);
            account_positions.insert(
                pos.symbol.clone(),
                Position {
                    symbol: pos.symbol.clone(),
                    quantity: Quantity(pos.quantity),
                    avg_price: Price(pos.vwap_price),
                    unrealized_pnl: pos.unrealized_pnl,
                    realized_pnl: pos.realized_pnl,
                },
            );
        }

        let account = AccountView {
            account_id: self.account.account_id.clone(),
            tokenized_securities_attestations: self
                .account
                .tokenized_securities_attestations
                .clone(),
            asset_inventory: self.account.asset_inventory.clone(),
            cash_balance: self.account.cash_balance,
            positions: account_positions,
            unrealized_pnl: self.account.unrealized_pnl,
            realized_pnl: self.account.realized_pnl,
            high_water_mark: self.account.high_water_mark,
            drawdown_pct: self.account.drawdown_pct,
            max_drawdown_pct: self.account.max_drawdown_pct,
            session_start_us: self.account.session_start_us,
        };

        let mut open_orders: Vec<LedgerOrderView> =
            Vec::with_capacity(self.active_order_clients.len());
        let mut exposure_orders: Vec<&LedgerOrder> =
            Vec::with_capacity(self.active_order_clients.len());
        for client_id in &self.active_order_clients {
            let Some(order) = self.orders.get(client_id) else {
                continue;
            };
            if order.state.is_open() {
                open_orders.push(order_to_view(order));
            }
            if order.has_active_reservation() && order.remaining_qty.0 > Decimal::ZERO {
                exposure_orders.push(order);
            }
        }
        open_orders.sort_by(|a, b| {
            a.client_order_id.cmp(&b.client_order_id).then_with(|| {
                a.order_id
                    .as_ref()
                    .map_or("", |id| id.0.as_str())
                    .cmp(b.order_id.as_ref().map_or("", |id| id.0.as_str()))
            })
        });

        let mut open_order_by_id = HashMap::with_capacity(open_orders.len());
        let mut open_order_by_client = HashMap::with_capacity(open_orders.len());
        for (idx, order) in open_orders.iter().enumerate() {
            open_order_by_client.insert(order.client_order_id.clone(), idx);
            if let Some(ref oid) = order.order_id {
                open_order_by_id.insert(oid.clone(), idx);
            }
        }

        exposure_orders.sort_by(|a, b| {
            a.client_order_id.cmp(&b.client_order_id).then_with(|| {
                a.order_id
                    .as_ref()
                    .map_or("", |id| id.0.as_str())
                    .cmp(b.order_id.as_ref().map_or("", |id| id.0.as_str()))
            })
        });
        let pending_risk_exposures: Vec<PendingRiskExposure> = exposure_orders
            .into_iter()
            .map(order_to_pending_exposure)
            .collect();

        let reconciliation = LedgerReconciliationView {
            exchange_reconciled: self.reconciliation.exchange_reconciled,
            mismatch_count: self.reconciliation.mismatch_count,
            last_reconciled_at_us: self.reconciliation.last_reconciled_at_us,
            recovery_required: self.reconciliation.recovery_required,
            checkpoint_supplied: self.reconciliation.checkpoint_supplied,
            exception_count: self.reconciliation.exceptions.len(),
        };

        LedgerView {
            ledger_sequence: self.ledger_sequence,
            account,
            total_fees: self.account.total_fees,
            positions_by_symbol,
            positions,
            open_order_by_id,
            open_order_by_client,
            open_orders,
            pending_risk_exposures,
            reconciliation,
        }
    }
}

pub(crate) fn order_to_pending_exposure(order: &LedgerOrder) -> PendingRiskExposure {
    let risk_price = order.conservative_risk_price();
    let notional = order
        .remaining_qty
        .0
        .checked_mul(risk_price.0)
        .unwrap_or(Decimal::MAX);
    PendingRiskExposure {
        strategy_id: order.strategy_id.clone(),
        symbol: order.symbol.clone(),
        quantity: order.remaining_qty,
        asset_class: order.asset_class,
        product_type: order.product_type,
        notional,
        is_passive_post_only: order.reservation.is_passive_post_only,
        cancel_requested: order.state == LedgerOrderState::CancelPending,
        reduce_only: order.reduce_only,
    }
}

fn order_to_view(order: &LedgerOrder) -> LedgerOrderView {
    LedgerOrderView {
        client_order_id: order.client_order_id.clone(),
        order_id: order.order_id.clone(),
        venue_order_id: order.venue_order_id.clone(),
        strategy_id: order.strategy_id.clone(),
        account_id: order.account_id.clone(),
        venue: order.venue,
        symbol: order.symbol.clone(),
        side: order.side,
        order_type: order.order_type,
        tif: order.tif,
        reduce_only: order.reduce_only,
        limit_price: order.limit_price,
        original_qty: order.original_qty,
        filled_qty: order.filled_qty,
        remaining_qty: order.remaining_qty,
        avg_fill_price: order.avg_fill_price,
        state: order.state,
        revision: order.revision,
        state_changed_at_us: order.state_changed_at_us,
        is_passive_post_only: order.reservation.is_passive_post_only,
        awaiting_final_readback: order.reservation.awaiting_final_readback,
    }
}
