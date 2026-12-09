//! In-place zero-copy [`LedgerView`] rebuild helpers for [`AccountLedger`].

use crate::ledger::AccountLedger;
use crate::types::{LedgerOrder, LedgerOrderState};
use crate::view::{LedgerOrderView, LedgerPositionView, LedgerReconciliationView, LedgerView};
use hft_core::{Price, Quantity};
use ports::{AccountView, PendingRiskExposure, Position};
use rust_decimal::Decimal;
use std::collections::HashMap;

impl AccountLedger {
    /// Rebuilds the in-place zero-copy [`LedgerView`] deterministically after any state mutation.
    pub(crate) fn rebuild_cached_view(&mut self) {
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

        let mut open_orders: Vec<LedgerOrderView> = self
            .orders
            .values()
            .filter(|order| order.state.is_open())
            .map(order_to_view)
            .collect();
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

        let mut exposure_orders: Vec<&LedgerOrder> = self
            .orders
            .values()
            .filter(|order| order.has_active_reservation() && order.remaining_qty.0 > Decimal::ZERO)
            .collect();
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
            .map(|order| {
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
            })
            .collect();

        let reconciliation = LedgerReconciliationView {
            exchange_reconciled: self.reconciliation.exchange_reconciled,
            mismatch_count: self.reconciliation.mismatch_count,
            last_reconciled_at_us: self.reconciliation.last_reconciled_at_us,
            recovery_required: self.reconciliation.recovery_required,
            checkpoint_supplied: self.reconciliation.checkpoint_supplied,
            exception_count: self.reconciliation.exceptions.len(),
        };

        self.cached_view = LedgerView {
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
        };
    }

    /// Refreshes only the reconciliation summary inside `cached_view` when an error
    /// records a `ReconciliationException` without mutating balances, positions, or orders.
    pub(crate) fn refresh_reconciliation_view_only(&mut self) {
        self.cached_view.reconciliation = LedgerReconciliationView {
            exchange_reconciled: self.reconciliation.exchange_reconciled,
            mismatch_count: self.reconciliation.mismatch_count,
            last_reconciled_at_us: self.reconciliation.last_reconciled_at_us,
            recovery_required: self.reconciliation.recovery_required,
            checkpoint_supplied: self.reconciliation.checkpoint_supplied,
            exception_count: self.reconciliation.exceptions.len(),
        };
        self.dirty = true;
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
