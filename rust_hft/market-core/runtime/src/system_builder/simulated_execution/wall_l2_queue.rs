//! Wall-clock Paper mode `L2QueueFillModel` matching helpers for [`super::SimulatedExecutionClient`].

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;

use engine::aggregation::MarketView;
use hft_core::{
    HftResult, OrderId, OrderType, Price, Quantity, Side, Symbol, TimeInForce, Timestamp, VenueId,
    VenueSymbol,
};
use ports::{ExecutionEvent, OrderStatus};
use rust_decimal::Decimal;
use tokio::time::Instant;

use super::burst_and_math::{apply_position_fill, compute_fee_usd, reduce_only_allowed_qty};
use super::l2_queue_model::{L2BookObservation, L2OrderContext, L2OrderQueueState};
use super::types::{L2QueueConfig, L2QueueTelemetryAtomic, TradeThroughPaperConfig};
use super::virtual_l2_queue::effective_min_notional;
use super::{reserve_events, MatchOrderContext, PaperState};

pub(super) fn probe_wall_l2_observation(
    view: &MarketView,
    venue: VenueId,
    symbol: &Symbol,
    side: Side,
    limit_px: Price,
) -> Option<L2BookObservation> {
    let book = view.get_orderbook(&VenueSymbol::new(venue, symbol.clone()))?;
    L2BookObservation::from_top_n_snapshot(book, side, limit_px)
}

pub(super) fn init_wall_l2_queue(
    view: &MarketView,
    venue: VenueId,
    symbol: &Symbol,
    side: Side,
    limit_px: Price,
    l2_cfg: &L2QueueConfig,
    l2_telemetry: &L2QueueTelemetryAtomic,
) -> L2OrderQueueState {
    let obs = probe_wall_l2_observation(view, venue, symbol, side, limit_px);
    L2OrderQueueState::new_at_activation(obs.as_ref(), side, limit_px, l2_cfg, l2_telemetry)
}

pub(super) struct WallL2BookUpdateCtx<'a> {
    pub view: &'a MarketView,
    pub ctx: &'a MatchOrderContext<'a>,
    pub tt_cfg: &'a TradeThroughPaperConfig,
    pub l2_cfg: &'a L2QueueConfig,
    pub now: Timestamp,
}

pub(super) struct WallL2TradeMatch<'a> {
    pub trade: &'a ports::Trade,
    pub view: &'a MarketView,
    pub ctx: &'a MatchOrderContext<'a>,
    pub tt_cfg: &'a TradeThroughPaperConfig,
    pub l2_cfg: &'a L2QueueConfig,
    pub instant: Instant,
    pub now: Timestamp,
}

struct WallL2FillRequest<'a> {
    id: &'a OrderId,
    limit_px: Price,
    desired_qty: Decimal,
    is_passive_book_cross: bool,
    now: Timestamp,
}

pub(super) fn process_wall_l2_book_update(
    state: &mut PaperState,
    req: &WallL2BookUpdateCtx<'_>,
    id: &OrderId,
    exact_lock_claimed: &mut HashMap<(Symbol, bool, Decimal), Decimal>,
) -> HftResult<()> {
    let view = req.view;
    let ctx = req.ctx;
    let tt_cfg = req.tt_cfg;
    let l2_cfg = req.l2_cfg;
    let now = req.now;
    let Some((symbol, side, limit_px, remaining_qty)) = state.orders.get(id).and_then(|p| {
        if !p.activated
            || p.order.order_type != OrderType::Limit
            || !matches!(p.tif, TimeInForce::PostOnly | TimeInForce::GTC)
        {
            return None;
        }
        Some((
            p.order.symbol.clone(),
            p.order.side,
            p.order.price?,
            p.order.remaining_quantity.0,
        ))
    }) else {
        return Ok(());
    };
    let Some(obs) = probe_wall_l2_observation(view, ctx.venue, &symbol, side, limit_px) else {
        return Ok(());
    };
    if !obs.is_usable() {
        return Ok(());
    }
    let qty_step = tt_cfg
        .symbol_qty_steps
        .get(&symbol)
        .copied()
        .filter(|s| *s > Decimal::ZERO);
    let min_notional = effective_min_notional(tt_cfg, l2_cfg);
    let level_key = (
        symbol.clone(),
        matches!(side, Side::Sell),
        limit_px.0.normalize(),
    );
    let prior_claimed = exact_lock_claimed
        .get(&level_key)
        .copied()
        .unwrap_or(Decimal::ZERO);
    let (decision, old_pending, new_pending) = {
        let Some(entry) = state.orders.get_mut(id) else {
            return Ok(());
        };
        let l2_state = entry.l2_queue.get_or_insert_with(|| {
            L2OrderQueueState::new_at_activation(None, side, limit_px, l2_cfg, ctx.l2_telemetry)
        });
        let old_pending = l2_state.pending_fill_qty();
        let order_ctx = L2OrderContext {
            side,
            limit_px,
            remaining_qty,
            qty_step,
            min_notional_usd: min_notional,
            event_ts_us: now,
            cfg: l2_cfg,
            telemetry: ctx.l2_telemetry,
        };
        let decision = l2_state.on_book_update(&obs, prior_claimed, &order_ctx);
        (decision, old_pending, l2_state.pending_fill_qty())
    };
    let actual_filled = if decision.fill_qty > Decimal::ZERO {
        apply_wall_l2_resting_fill(
            state,
            ctx,
            tt_cfg,
            &WallL2FillRequest {
                id,
                limit_px,
                desired_qty: decision.fill_qty,
                is_passive_book_cross: decision.passive_book_cross,
                now,
            },
        )?
    } else {
        Decimal::ZERO
    };
    if decision.exact_lock_consumed {
        let final_pending = if state.orders.contains_key(id) {
            new_pending
        } else {
            Decimal::ZERO
        };
        let claimed_delta = (actual_filled + final_pending - old_pending).max(Decimal::ZERO);
        if claimed_delta > Decimal::ZERO {
            *exact_lock_claimed.entry(level_key).or_insert(Decimal::ZERO) += claimed_delta;
        }
    }
    Ok(())
}

pub(super) fn match_wall_l2_trade_print(
    state: &mut PaperState,
    req: &WallL2TradeMatch<'_>,
) -> HftResult<()> {
    let trade = req.trade;
    let view = req.view;
    let ctx = req.ctx;
    let tt_cfg = req.tt_cfg;
    let l2_cfg = req.l2_cfg;
    let instant = req.instant;
    let now = req.now;
    if trade.price.0 <= Decimal::ZERO || trade.quantity.0 <= Decimal::ZERO {
        return Ok(());
    }
    let mut order_ids: Vec<_> = state
        .orders
        .iter()
        .filter(|(_, pending)| {
            pending.activated
                && pending.eligible_at <= instant
                && pending.order.symbol == trade.symbol
                && matches!(pending.tif, TimeInForce::PostOnly | TimeInForce::GTC)
                && pending.order.order_type == OrderType::Limit
                && pending
                    .cancel_effective_at
                    .is_none_or(|cancel_at| instant < cancel_at)
        })
        .map(|(id, pending)| (pending.ordinal, id.clone()))
        .collect();
    if order_ids.is_empty() {
        return Ok(());
    }
    order_ids.sort_unstable_by_key(|(ordinal, _)| *ordinal);

    let qty_step = tt_cfg
        .symbol_qty_steps
        .get(&trade.symbol)
        .copied()
        .filter(|s| *s > Decimal::ZERO);
    let min_notional = effective_min_notional(tt_cfg, l2_cfg);
    let mut claimed_at_price: BTreeMap<(bool, Price), Decimal> = BTreeMap::new();

    for (_, id) in order_ids {
        let Some((side, limit_px, remaining_qty)) = state
            .orders
            .get(&id)
            .and_then(|p| Some((p.order.side, p.order.price?, p.order.remaining_quantity.0)))
        else {
            continue;
        };
        let is_at_price = trade.price.0 == limit_px.0;
        let level_key = (matches!(side, Side::Sell), limit_px);
        let eff_qty = if is_at_price {
            let already_claimed = claimed_at_price
                .get(&level_key)
                .copied()
                .unwrap_or(Decimal::ZERO);
            (trade.quantity.0 - already_claimed).max(Decimal::ZERO)
        } else {
            trade.quantity.0
        };
        if eff_qty <= Decimal::ZERO {
            continue;
        }
        let top10_usd = probe_wall_l2_observation(view, ctx.venue, &trade.symbol, side, limit_px)
            .filter(L2BookObservation::is_usable)
            .map_or(Decimal::ZERO, |obs| obs.same_side_top10_usd);
        let (decision, old_pending, new_pending) = {
            let Some(entry) = state.orders.get_mut(&id) else {
                continue;
            };
            let l2_state = entry.l2_queue.get_or_insert_with(|| {
                L2OrderQueueState::new_at_activation(None, side, limit_px, l2_cfg, ctx.l2_telemetry)
            });
            let old_pending = l2_state.pending_fill_qty();
            let order_ctx = L2OrderContext {
                side,
                limit_px,
                remaining_qty,
                qty_step,
                min_notional_usd: min_notional,
                event_ts_us: now,
                cfg: l2_cfg,
                telemetry: ctx.l2_telemetry,
            };
            let decision = l2_state.on_trade(
                trade.side,
                trade.price,
                Quantity(eff_qty),
                top10_usd,
                &order_ctx,
            );
            (decision, old_pending, l2_state.pending_fill_qty())
        };
        let actual_filled = if decision.fill_qty > Decimal::ZERO {
            apply_wall_l2_resting_fill(
                state,
                ctx,
                tt_cfg,
                &WallL2FillRequest {
                    id: &id,
                    limit_px,
                    desired_qty: decision.fill_qty,
                    is_passive_book_cross: false,
                    now,
                },
            )?
        } else {
            Decimal::ZERO
        };
        if is_at_price {
            let final_pending = if state.orders.contains_key(&id) {
                new_pending
            } else {
                Decimal::ZERO
            };
            let claimed_delta = (actual_filled + final_pending - old_pending)
                .max(Decimal::ZERO)
                .min(eff_qty);
            if claimed_delta > Decimal::ZERO {
                *claimed_at_price.entry(level_key).or_insert(Decimal::ZERO) += claimed_delta;
            }
        }
    }
    Ok(())
}

fn apply_wall_l2_resting_fill(
    state: &mut PaperState,
    ctx: &MatchOrderContext<'_>,
    tt_cfg: &TradeThroughPaperConfig,
    req: &WallL2FillRequest<'_>,
) -> HftResult<Decimal> {
    let id = req.id;
    let limit_px = req.limit_px;
    let desired_qty = req.desired_qty;
    let is_passive_book_cross = req.is_passive_book_cross;
    let now = req.now;
    let Some(pending) = state.orders.get(id).cloned() else {
        return Ok(Decimal::ZERO);
    };
    let (qty, clamped) = if pending.reduce_only {
        let allowed = reduce_only_allowed_qty(
            &state.positions,
            &pending.order.symbol,
            pending.order.side,
            desired_qty,
        );
        if allowed <= Decimal::ZERO {
            let mut permits = reserve_events(ctx.sender, ctx.dropped, 1)?;
            state.orders.remove(id);
            permits.next().unwrap().send(ExecutionEvent::OrderReject {
                order_id: id.clone(),
                reason: "reduce_only resting order rejected: no opposing simulated position"
                    .to_string(),
                timestamp: now,
            });
            return Ok(Decimal::ZERO);
        }
        (Quantity(allowed), allowed < desired_qty)
    } else {
        (Quantity(desired_qty), false)
    };

    let new_filled_qty = (pending.order.filled_quantity.0 + qty.0).normalize();
    let new_remaining_qty = (pending.order.remaining_quantity.0 - qty.0)
        .max(Decimal::ZERO)
        .normalize();
    let completed = !clamped && new_remaining_qty <= Decimal::ZERO;
    let is_partial = !completed && !clamped;

    let notional = limit_px.0 * qty.0;
    let new_filled_notional = pending.filled_notional + notional;
    let fee = compute_fee_usd(notional, tt_cfg.maker_fee_bps);
    let fill_id = format!(
        "sim_fill_{}_{}",
        ctx.venue.as_str(),
        ctx.counter.fetch_add(1, Ordering::Relaxed)
    );
    let has_terminal = completed || clamped;
    let event_count = 1 + usize::from(fee > Decimal::ZERO) + usize::from(has_terminal);
    let permits = reserve_events(ctx.sender, ctx.dropped, event_count)?;
    let mut events = Vec::with_capacity(event_count);
    events.push(ExecutionEvent::Fill {
        order_id: id.clone(),
        price: limit_px,
        quantity: qty,
        timestamp: now,
        fill_id: fill_id.clone(),
    });
    if fee > Decimal::ZERO {
        events.push(ExecutionEvent::FeeCharged {
            order_id: id.clone(),
            amount: fee,
            timestamp: now,
            fill_id,
        });
    }
    if clamped {
        events.push(ExecutionEvent::OrderCanceled {
            order_id: id.clone(),
            timestamp: now,
        });
    } else if completed {
        let final_price = Price(new_filled_notional / new_filled_qty);
        events.push(ExecutionEvent::OrderCompleted {
            order_id: id.clone(),
            final_price,
            total_filled: Quantity(new_filled_qty),
            timestamp: now,
        });
    }
    apply_position_fill(
        &mut state.positions,
        &pending.order.symbol,
        pending.order.side,
        qty.0,
    );
    if is_passive_book_cross {
        ctx.l2_telemetry
            .l2_passive_book_cross_fills_count
            .fetch_add(1, Ordering::Relaxed);
    }
    if pending.cancel_effective_at.is_some() {
        ctx.telemetry
            .cancel_race_fill_count
            .fetch_add(1, Ordering::Relaxed);
    }
    if is_partial {
        ctx.telemetry
            .partial_fill_count
            .fetch_add(1, Ordering::Relaxed);
        if let Some(entry) = state.orders.get_mut(id) {
            entry.order.filled_quantity = Quantity(new_filled_qty);
            entry.order.remaining_quantity = Quantity(new_remaining_qty);
            entry.order.status = OrderStatus::PartiallyFilled;
            entry.order.updated_at = now;
            entry.filled_notional = new_filled_notional;
        }
    } else {
        state.orders.remove(id);
    }
    for (permit, event) in permits.zip(events) {
        permit.send(event);
    }
    Ok(qty.0)
}
