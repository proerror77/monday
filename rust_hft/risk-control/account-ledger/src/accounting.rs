//! Pure deterministic accounting math (VWAP, realized/unrealized PnL, exact drawdown,
//! `reduce_only` validation) and cached [`LedgerView`] rebuild helpers.

use crate::ledger::AccountLedger;
use crate::types::{
    LedgerAccount, LedgerError, LedgerInstrument, LedgerOrder, LedgerOrderState, LedgerPosition,
};
use crate::view::{LedgerOrderView, LedgerPositionView, LedgerReconciliationView, LedgerView};
use hft_core::{Price, Quantity, RoundingMode, Side, Symbol, Timestamp};
use ports::{AccountView, PendingRiskExposure, Position};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use std::collections::HashMap;

/// Validated, precomputed fill mutation ready to commit atomically.
pub(crate) struct PlannedFillUpdate {
    pub new_filled_qty: Decimal,
    pub new_remaining_qty: Decimal,
    pub new_avg_fill_price: Price,
    pub new_cash_balance: Decimal,
    pub realized_pnl_delta: Decimal,
    pub new_account_realized_pnl: Decimal,
    pub new_position: Option<LedgerPosition>,
    pub new_notional_filled: Option<Decimal>,
    pub next_state: LedgerOrderState,
    pub clear_readback: bool,
    pub became_terminal: bool,
}

/// Validates strict `reduce_only` closing preconditions against current non-zero inventory.
pub(crate) fn validate_reduce_only(
    symbol: &Symbol,
    side: Side,
    requested_qty: Decimal,
    positions: &HashMap<Symbol, LedgerPosition>,
) -> Result<(), LedgerError> {
    let position_qty = positions
        .get(symbol)
        .map(|pos| pos.quantity)
        .unwrap_or(Decimal::ZERO);
    let opposes_sign = (position_qty > Decimal::ZERO && side == Side::Sell)
        || (position_qty < Decimal::ZERO && side == Side::Buy);
    if position_qty == Decimal::ZERO
        || !opposes_sign
        || requested_qty <= Decimal::ZERO
        || requested_qty > position_qty.abs()
    {
        return Err(LedgerError::ReduceOnlyRejected {
            symbol: symbol.clone(),
            side,
            requested_qty,
            position_qty,
        });
    }
    Ok(())
}

/// Validated, precomputed drawdown metrics ready to commit infallibly.
pub(crate) struct PlannedDrawdown {
    pub high_water_mark: Decimal,
    pub drawdown_pct: f64,
    pub max_drawdown_pct: f64,
}

/// Validated, precomputed mark-to-market PnL and drawdown ready to commit infallibly.
pub(crate) struct PlannedMarkToMarket {
    pub position_unrealized: Vec<(Symbol, Decimal)>,
    pub total_unrealized: Decimal,
    pub drawdown: PlannedDrawdown,
}

/// Optional pending overrides evaluated without mutating live ledger state.
#[derive(Default)]
pub(crate) struct MarkToMarketOverrides<'a> {
    pub prices: Option<&'a HashMap<Symbol, Price>>,
    pub single_price: Option<(&'a Symbol, Price)>,
    pub single_position: Option<(&'a Symbol, Option<&'a LedgerPosition>)>,
    pub cash_balance: Option<Decimal>,
    pub high_water_mark: Option<Decimal>,
    pub max_drawdown_pct: Option<f64>,
}

/// Computes mark-to-market unrealized PnL, total equity, and drawdown using strictly
/// checked `Decimal` arithmetic BEFORE mutating any ledger state.
pub(crate) fn plan_mark_to_market(
    account: &LedgerAccount,
    positions: &HashMap<Symbol, LedgerPosition>,
    base_market_prices: &HashMap<Symbol, Price>,
    overrides: MarkToMarketOverrides<'_>,
) -> Result<PlannedMarkToMarket, LedgerError> {
    let cash_balance = overrides.cash_balance.unwrap_or(account.cash_balance);
    let base_hwm = overrides.high_water_mark.unwrap_or(account.high_water_mark);
    let base_max_dd = overrides
        .max_drawdown_pct
        .unwrap_or(account.max_drawdown_pct);

    let mut position_unrealized = Vec::with_capacity(positions.len() + 1);
    let mut total_unrealized = Decimal::ZERO;
    let mut equity = cash_balance;

    let mut eval_position = |symbol: &Symbol, pos: &LedgerPosition| -> Result<(), LedgerError> {
        let effective_mark = overrides
            .single_price
            .filter(|(s, _)| *s == symbol)
            .map(|(_, p)| p)
            .or_else(|| overrides.prices.and_then(|map| map.get(symbol).copied()))
            .or_else(|| base_market_prices.get(symbol).copied());

        let unrealized = if let Some(mark_price) = effective_mark {
            let price_diff = mark_price
                .0
                .checked_sub(pos.vwap_price)
                .ok_or(LedgerError::ArithmeticOverflow("mark price difference"))?;
            price_diff
                .checked_mul(pos.quantity)
                .ok_or(LedgerError::ArithmeticOverflow("position unrealized pnl"))?
        } else {
            pos.unrealized_pnl
        };

        total_unrealized = total_unrealized
            .checked_add(unrealized)
            .ok_or(LedgerError::ArithmeticOverflow("total unrealized pnl"))?;
        let cost_basis = pos
            .vwap_price
            .checked_mul(pos.quantity)
            .ok_or(LedgerError::ArithmeticOverflow("position cost basis"))?;
        let pos_value = cost_basis
            .checked_add(unrealized)
            .ok_or(LedgerError::ArithmeticOverflow("position equity value"))?;
        equity = equity
            .checked_add(pos_value)
            .ok_or(LedgerError::ArithmeticOverflow("account equity"))?;
        position_unrealized.push((symbol.clone(), unrealized));
        Ok(())
    };

    for (symbol, pos) in positions {
        if let Some((override_sym, _)) = overrides.single_position {
            if symbol == override_sym {
                continue;
            }
        }
        eval_position(symbol, pos)?;
    }
    if let Some((override_sym, Some(override_pos))) = overrides.single_position {
        eval_position(override_sym, override_pos)?;
    }

    let drawdown = compute_checked_drawdown(equity, base_hwm, base_max_dd)?;
    Ok(PlannedMarkToMarket {
        position_unrealized,
        total_unrealized,
        drawdown,
    })
}

fn compute_checked_drawdown(
    equity: Decimal,
    current_hwm: Decimal,
    current_max_dd: f64,
) -> Result<PlannedDrawdown, LedgerError> {
    let high_water_mark = if equity > current_hwm {
        equity
    } else {
        current_hwm
    };
    let (drawdown_pct, max_drawdown_pct) = if high_water_mark > Decimal::ZERO {
        let drawdown = high_water_mark
            .checked_sub(equity)
            .ok_or(LedgerError::ArithmeticOverflow("drawdown magnitude"))?
            .max(Decimal::ZERO);
        let ratio = drawdown
            .checked_div(high_water_mark)
            .ok_or(LedgerError::ArithmeticOverflow("drawdown ratio"))?;
        let pct_dec = ratio
            .checked_mul(Decimal::from(100))
            .ok_or(LedgerError::ArithmeticOverflow("drawdown percentage"))?;
        let dd_pct = pct_dec.to_f64().unwrap_or(0.0).max(0.0);
        let max_dd = if dd_pct > current_max_dd {
            dd_pct
        } else {
            current_max_dd
        };
        (dd_pct, max_dd)
    } else {
        (0.0, current_max_dd)
    };
    Ok(PlannedDrawdown {
        high_water_mark,
        drawdown_pct,
        max_drawdown_pct,
    })
}

/// Infallibly commits precomputed mark-to-market PnL and drawdown values.
pub(crate) fn apply_planned_mark_to_market(
    account: &mut LedgerAccount,
    positions: &mut HashMap<Symbol, LedgerPosition>,
    planned: PlannedMarkToMarket,
) {
    for (symbol, unrealized) in planned.position_unrealized {
        if let Some(pos) = positions.get_mut(&symbol) {
            pos.unrealized_pnl = unrealized;
        }
    }
    account.unrealized_pnl = planned.total_unrealized;
    account.high_water_mark = planned.drawdown.high_water_mark;
    account.drawdown_pct = planned.drawdown.drawdown_pct;
    account.max_drawdown_pct = planned.drawdown.max_drawdown_pct;
}

/// Precomputes and validates every arithmetic step of `ApplyFill` before mutating ledger state.
pub(crate) fn plan_fill_update(
    account: &LedgerAccount,
    order: &LedgerOrder,
    existing_pos: Option<&LedgerPosition>,
    instrument: Option<&LedgerInstrument>,
    price: Price,
    quantity: Quantity,
    timestamp_us: Timestamp,
) -> Result<PlannedFillUpdate, LedgerError> {
    let prev_filled = order.filled_qty.0;
    let fill_qty = quantity.0;
    let new_filled_qty = prev_filled
        .checked_add(fill_qty)
        .ok_or(LedgerError::ArithmeticOverflow("cumulative fill quantity"))?;
    let fill_notional = price
        .0
        .checked_mul(fill_qty)
        .ok_or(LedgerError::ArithmeticOverflow("fill notional"))?;

    let new_notional_filled = if let Some(contract) = &order.reservation.notional_contract {
        let next_notional = contract
            .filled_notional
            .checked_add(fill_notional)
            .ok_or(LedgerError::ArithmeticOverflow("contract filled notional"))?;
        let valid_price = price.0 <= contract.limit_price.0;
        let valid_qty = new_filled_qty <= order.original_qty.0
            || (!contract.reduce_only && price.0 < contract.limit_price.0);
        if !valid_price || !valid_qty || next_notional > contract.requested_notional {
            return Err(LedgerError::ReconciliationRequired {
                order_id: order.order_id.as_ref().map(|id| id.0.clone()),
                reason: "fill exceeds the canonical order quantity/notional contract".to_string(),
            });
        }
        Some(next_notional)
    } else {
        if new_filled_qty > order.original_qty.0 {
            return Err(LedgerError::ReconciliationRequired {
                order_id: order.order_id.as_ref().map(|id| id.0.clone()),
                reason: "fill exceeds the canonical order quantity contract".to_string(),
            });
        }
        None
    };

    let new_remaining_qty = (order.original_qty.0 - new_filled_qty).max(Decimal::ZERO);
    let new_avg_fill_price = match order.avg_fill_price {
        None => price,
        Some(prev_avg) => {
            let weighted_prev = prev_avg
                .0
                .checked_mul(prev_filled)
                .ok_or(LedgerError::ArithmeticOverflow("weighted previous fill"))?;
            let weighted_total = weighted_prev
                .checked_add(fill_notional)
                .ok_or(LedgerError::ArithmeticOverflow("weighted total fill"))?;
            Price(
                weighted_total
                    .checked_div(new_filled_qty)
                    .ok_or(LedgerError::ArithmeticOverflow("average fill price"))?,
            )
        }
    };

    let old_qty = existing_pos.map_or(Decimal::ZERO, |p| p.quantity);
    let old_vwap = existing_pos.map_or(Decimal::ZERO, |p| p.vwap_price);
    let old_pos_realized = existing_pos.map_or(Decimal::ZERO, |p| p.realized_pnl);
    let signed_delta = match order.side {
        Side::Buy => fill_qty,
        Side::Sell => -fill_qty,
    };
    let new_qty = old_qty
        .checked_add(signed_delta)
        .ok_or(LedgerError::ArithmeticOverflow("position quantity"))?;

    let increases_same_side = old_qty == Decimal::ZERO
        || (old_qty > Decimal::ZERO && signed_delta > Decimal::ZERO)
        || (old_qty < Decimal::ZERO && signed_delta < Decimal::ZERO);

    let (new_vwap, realized_pnl_delta) = if increases_same_side {
        let gross_qty = old_qty
            .abs()
            .checked_add(signed_delta.abs())
            .ok_or(LedgerError::ArithmeticOverflow("gross position quantity"))?;
        let old_cost = old_vwap
            .checked_mul(old_qty.abs())
            .ok_or(LedgerError::ArithmeticOverflow("existing position cost"))?;
        let total_cost = old_cost
            .checked_add(fill_notional)
            .ok_or(LedgerError::ArithmeticOverflow("updated position cost"))?;
        let vwap = total_cost
            .checked_div(gross_qty)
            .ok_or(LedgerError::ArithmeticOverflow("position vwap"))?;
        (vwap, Decimal::ZERO)
    } else {
        let closed_qty = old_qty.abs().min(signed_delta.abs());
        let direction = if old_qty > Decimal::ZERO {
            Decimal::ONE
        } else {
            -Decimal::ONE
        };
        let price_diff = price
            .0
            .checked_sub(old_vwap)
            .ok_or(LedgerError::ArithmeticOverflow("realized pnl price diff"))?;
        let realized = price_diff
            .checked_mul(closed_qty)
            .and_then(|v| v.checked_mul(direction))
            .ok_or(LedgerError::ArithmeticOverflow("realized pnl delta"))?;
        let vwap = if new_qty == Decimal::ZERO {
            Decimal::ZERO
        } else if (new_qty > Decimal::ZERO) != (old_qty > Decimal::ZERO) {
            price.0
        } else {
            old_vwap
        };
        (vwap, realized)
    };

    let signed_notional = price
        .0
        .checked_mul(signed_delta)
        .ok_or(LedgerError::ArithmeticOverflow("signed fill cash delta"))?;
    let new_cash_balance = account
        .cash_balance
        .checked_sub(signed_notional)
        .ok_or(LedgerError::ArithmeticOverflow("cash balance"))?;
    let new_account_realized_pnl = account
        .realized_pnl
        .checked_add(realized_pnl_delta)
        .ok_or(LedgerError::ArithmeticOverflow("account realized pnl"))?;

    let new_position = if new_qty == Decimal::ZERO {
        None
    } else {
        let pos_realized = old_pos_realized
            .checked_add(realized_pnl_delta)
            .ok_or(LedgerError::ArithmeticOverflow("position realized pnl"))?;
        let venue_symbol = existing_pos
            .map(|p| p.venue_symbol.clone())
            .or_else(|| instrument.map(|i| i.venue_symbol.clone()))
            .unwrap_or_else(|| order.symbol.as_str().to_string());
        let lot_qty = instrument
            .and_then(|i| i.precision.as_ref())
            .and_then(|prec| prec.quantize_qty(new_qty, RoundingMode::Exact).ok());
        Some(LedgerPosition {
            symbol: order.symbol.clone(),
            venue_symbol,
            quantity: new_qty,
            lot_qty,
            vwap_price: new_vwap,
            realized_pnl: pos_realized,
            unrealized_pnl: Decimal::ZERO,
            updated_at_us: timestamp_us,
        })
    };

    let prev_state = order.state;
    let fully_filled = new_filled_qty >= order.original_qty.0;
    let (next_state, clear_readback, became_terminal) = if prev_state.is_terminal() {
        (prev_state, fully_filled, false)
    } else if fully_filled {
        (LedgerOrderState::Filled, true, true)
    } else if prev_state == LedgerOrderState::CancelPending {
        (LedgerOrderState::CancelPending, false, false)
    } else {
        (LedgerOrderState::PartiallyFilled, false, false)
    };

    Ok(PlannedFillUpdate {
        new_filled_qty,
        new_remaining_qty,
        new_avg_fill_price,
        new_cash_balance,
        realized_pnl_delta,
        new_account_realized_pnl,
        new_position,
        new_notional_filled,
        next_state,
        clear_readback,
        became_terminal,
    })
}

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
                PendingRiskExposure {
                    strategy_id: order.strategy_id.clone(),
                    symbol: order.symbol.clone(),
                    quantity: order.remaining_qty,
                    asset_class: order.asset_class,
                    product_type: order.product_type,
                    notional: order.remaining_qty.0 * risk_price.0,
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
