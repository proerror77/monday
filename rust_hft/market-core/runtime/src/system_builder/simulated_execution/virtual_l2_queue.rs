//! Virtual-clock `L2QueueFillModel` matching hooks for [`super::virtual_clock::VirtualSimState`].

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::atomic::Ordering as AtomicOrdering;

use hft_core::{
    HftResult, OrderId, OrderType, Price, Quantity, Side, Symbol, TimeInForce, Timestamp,
    VenueSymbol,
};
use ports::{ExecutionEvent, OrderStatus};
use rust_decimal::Decimal;

use super::burst_and_math::{apply_position_fill, compute_fee_usd, reduce_only_allowed_qty};
use super::l2_queue_model::{L2BookObservation, L2OrderContext, L2OrderQueueState};
use super::types::{L2QueueConfig, TradeThroughPaperConfig};
use super::virtual_clock::VirtualSimState;

impl VirtualSimState {
    pub(super) fn probe_l2_observation(
        &self,
        symbol: &Symbol,
        side: Side,
        limit_px: Price,
    ) -> Option<L2BookObservation> {
        let key = VenueSymbol::new(self.venue, symbol.clone());
        if let Some(probe) = self.aggregation.probe_l2_depth(&key, side, limit_px) {
            return Some(L2BookObservation::from_canonical_probe(probe));
        }
        let quote = self.quote_fallbacks.get(symbol)?;
        Some(L2BookObservation::from_l1_quote(
            quote.bid, quote.ask, side, limit_px,
        ))
    }

    pub(super) fn init_order_l2_queue(
        &self,
        symbol: &Symbol,
        side: Side,
        limit_px: Price,
        l2_cfg: &L2QueueConfig,
    ) -> L2OrderQueueState {
        let obs = self.probe_l2_observation(symbol, side, limit_px);
        L2OrderQueueState::new_at_activation(
            obs.as_ref(),
            side,
            limit_px,
            l2_cfg,
            &self.l2_telemetry,
        )
    }

    pub(super) fn check_l2_passive_cross_on_activation_virtual(
        &mut self,
        id: &OrderId,
        eligible_at_us: Timestamp,
    ) -> HftResult<()> {
        let Some(tt_cfg) = self.config.trade_through.clone() else {
            return Ok(());
        };
        let Some(l2_cfg) = tt_cfg.fill_model.l2_queue_config().cloned() else {
            return Ok(());
        };
        if !l2_cfg.enable_passive_book_cross {
            return Ok(());
        }
        let Some(pending) = self.orders.get(id).cloned() else {
            return Ok(());
        };
        if !pending.activated
            || pending.order.order_type != OrderType::Limit
            || pending.tif != TimeInForce::GTC
        {
            return Ok(());
        }
        let Some(limit_px) = pending.order.price else {
            return Ok(());
        };
        let Some(obs) =
            self.probe_l2_observation(&pending.order.symbol, pending.order.side, limit_px)
        else {
            return Ok(());
        };
        if !obs.is_usable() {
            return Ok(());
        }
        let qty_step = tt_cfg
            .symbol_qty_steps
            .get(&pending.order.symbol)
            .copied()
            .filter(|s| *s > Decimal::ZERO);
        let min_notional = effective_min_notional(&tt_cfg, &l2_cfg);
        let decision = {
            let Some(entry) = self.orders.get_mut(id) else {
                return Ok(());
            };
            let Some(l2_state) = entry.l2_queue.as_mut() else {
                return Ok(());
            };
            let ctx = L2OrderContext {
                side: entry.order.side,
                limit_px,
                remaining_qty: entry.order.remaining_quantity.0,
                qty_step,
                min_notional_usd: min_notional,
                event_ts_us: eligible_at_us,
                cfg: &l2_cfg,
                telemetry: &self.l2_telemetry,
            };
            l2_state.on_book_update(&obs, Decimal::ZERO, &ctx)
        };
        if decision.fill_qty > Decimal::ZERO {
            let _ = self.apply_l2_resting_fill_virtual(
                id,
                limit_px,
                decision.fill_qty,
                decision.passive_book_cross,
                eligible_at_us,
                &tt_cfg,
            )?;
        }
        Ok(())
    }

    pub(super) fn on_l2_book_update_virtual(
        &mut self,
        symbol: &Symbol,
        exchange_now_us: Timestamp,
    ) -> HftResult<()> {
        let Some(tt_cfg) = self.config.trade_through.clone() else {
            return Ok(());
        };
        let Some(l2_cfg) = tt_cfg.fill_model.l2_queue_config().cloned() else {
            return Ok(());
        };
        let mut order_ids: Vec<_> = self
            .orders
            .iter()
            .filter(|(_, p)| {
                p.activated
                    && &p.order.symbol == symbol
                    && matches!(p.tif, TimeInForce::PostOnly | TimeInForce::GTC)
                    && p.order.order_type == OrderType::Limit
                    && p.cancel_effective_at_us
                        .is_none_or(|cancel_at| exchange_now_us < cancel_at)
            })
            .map(|(id, p)| (p.ordinal, id.clone()))
            .collect();
        if order_ids.is_empty() {
            return Ok(());
        }
        order_ids.sort_unstable_by_key(|(ordinal, _)| *ordinal);

        let qty_step = tt_cfg
            .symbol_qty_steps
            .get(symbol)
            .copied()
            .filter(|s| *s > Decimal::ZERO);
        let min_notional = effective_min_notional(&tt_cfg, &l2_cfg);
        let mut exact_lock_claimed: BTreeMap<(bool, Price), Decimal> = BTreeMap::new();

        for (_, id) in order_ids {
            let Some((side, limit_px, remaining_qty)) = self
                .orders
                .get(&id)
                .and_then(|p| Some((p.order.side, p.order.price?, p.order.remaining_quantity.0)))
            else {
                continue;
            };
            let Some(obs) = self.probe_l2_observation(symbol, side, limit_px) else {
                continue;
            };
            if !obs.is_usable() {
                continue;
            }
            let level_key = (matches!(side, Side::Sell), limit_px);
            let prior_claimed = exact_lock_claimed
                .get(&level_key)
                .copied()
                .unwrap_or(Decimal::ZERO);
            let (decision, old_pending, new_pending) = {
                let Some(entry) = self.orders.get_mut(&id) else {
                    continue;
                };
                let l2_state = entry.l2_queue.get_or_insert_with(|| {
                    L2OrderQueueState::new_at_activation(
                        None,
                        side,
                        limit_px,
                        &l2_cfg,
                        &self.l2_telemetry,
                    )
                });
                let old_pending = l2_state.pending_fill_qty();
                let ctx = L2OrderContext {
                    side,
                    limit_px,
                    remaining_qty,
                    qty_step,
                    min_notional_usd: min_notional,
                    event_ts_us: exchange_now_us,
                    cfg: &l2_cfg,
                    telemetry: &self.l2_telemetry,
                };
                let decision = l2_state.on_book_update(&obs, prior_claimed, &ctx);
                (decision, old_pending, l2_state.pending_fill_qty())
            };
            let actual_filled = if decision.fill_qty > Decimal::ZERO {
                self.apply_l2_resting_fill_virtual(
                    &id,
                    limit_px,
                    decision.fill_qty,
                    decision.passive_book_cross,
                    exchange_now_us,
                    &tt_cfg,
                )?
            } else {
                Decimal::ZERO
            };
            if decision.exact_lock_consumed {
                let final_pending = if self.orders.contains_key(&id) {
                    new_pending
                } else {
                    Decimal::ZERO
                };
                let claimed_delta =
                    (actual_filled + final_pending - old_pending).max(Decimal::ZERO);
                if claimed_delta > Decimal::ZERO {
                    *exact_lock_claimed.entry(level_key).or_insert(Decimal::ZERO) += claimed_delta;
                }
            }
        }
        Ok(())
    }

    pub(super) fn match_trade_print_l2_queue_virtual(
        &mut self,
        trade: &ports::Trade,
        exchange_now_us: Timestamp,
        tt_cfg: &TradeThroughPaperConfig,
        l2_cfg: &L2QueueConfig,
    ) -> HftResult<()> {
        if trade.price.0 <= Decimal::ZERO || trade.quantity.0 <= Decimal::ZERO {
            return Ok(());
        }
        let mut order_ids: Vec<_> = self
            .orders
            .iter()
            .filter(|(_, p)| {
                p.activated
                    && p.order.symbol == trade.symbol
                    && matches!(p.tif, TimeInForce::PostOnly | TimeInForce::GTC)
                    && p.order.order_type == OrderType::Limit
                    && p.cancel_effective_at_us
                        .is_none_or(|cancel_at| exchange_now_us < cancel_at)
            })
            .map(|(id, p)| (p.ordinal, id.clone()))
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
            let Some((side, limit_px, remaining_qty)) = self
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
            let top10_usd = self
                .probe_l2_observation(&trade.symbol, side, limit_px)
                .filter(L2BookObservation::is_usable)
                .map_or(Decimal::ZERO, |obs| obs.same_side_top10_usd);
            let (decision, old_pending, new_pending) = {
                let Some(entry) = self.orders.get_mut(&id) else {
                    continue;
                };
                let l2_state = entry.l2_queue.get_or_insert_with(|| {
                    L2OrderQueueState::new_at_activation(
                        None,
                        side,
                        limit_px,
                        l2_cfg,
                        &self.l2_telemetry,
                    )
                });
                let old_pending = l2_state.pending_fill_qty();
                let ctx = L2OrderContext {
                    side,
                    limit_px,
                    remaining_qty,
                    qty_step,
                    min_notional_usd: min_notional,
                    event_ts_us: exchange_now_us,
                    cfg: l2_cfg,
                    telemetry: &self.l2_telemetry,
                };
                let decision =
                    l2_state.on_trade(trade.side, trade.price, Quantity(eff_qty), top10_usd, &ctx);
                (decision, old_pending, l2_state.pending_fill_qty())
            };
            let actual_filled = if decision.fill_qty > Decimal::ZERO {
                self.apply_l2_resting_fill_virtual(
                    &id,
                    limit_px,
                    decision.fill_qty,
                    false,
                    exchange_now_us,
                    tt_cfg,
                )?
            } else {
                Decimal::ZERO
            };
            if is_at_price {
                let final_pending = if self.orders.contains_key(&id) {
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

    fn apply_l2_resting_fill_virtual(
        &mut self,
        id: &OrderId,
        limit_px: Price,
        desired_qty: Decimal,
        is_passive_book_cross: bool,
        exchange_now_us: Timestamp,
        tt_cfg: &TradeThroughPaperConfig,
    ) -> HftResult<Decimal> {
        let Some(pending) = self.orders.get(id).cloned() else {
            return Ok(Decimal::ZERO);
        };
        let fill_visible = self
            .fill_visible_at_us(exchange_now_us)
            .max(pending.ack_visible_at_us);
        let (qty, clamped) = if pending.reduce_only {
            let allowed = reduce_only_allowed_qty(
                &self.positions,
                &pending.order.symbol,
                pending.order.side,
                desired_qty,
            );
            if allowed <= Decimal::ZERO {
                self.orders.remove(id);
                let visible = self
                    .ack_visible_at_us(exchange_now_us)
                    .max(pending.last_fill_visible_at_us);
                self.schedule_event(
                    visible,
                    ExecutionEvent::OrderReject {
                        order_id: id.clone(),
                        reason:
                            "reduce_only resting order rejected: no opposing simulated position"
                                .into(),
                        timestamp: visible,
                    },
                );
                return Ok(Decimal::ZERO);
            }
            (Quantity(allowed), allowed < desired_qty)
        } else {
            (Quantity(desired_qty), false)
        };

        let new_filled = (pending.order.filled_quantity.0 + qty.0).normalize();
        let new_remaining = (pending.order.remaining_quantity.0 - qty.0)
            .max(Decimal::ZERO)
            .normalize();
        let completed = !clamped && new_remaining <= Decimal::ZERO;
        let is_partial = !completed && !clamped;
        let notional = limit_px.0 * qty.0;
        let new_filled_notional = pending.filled_notional + notional;
        let fee = compute_fee_usd(notional, tt_cfg.maker_fee_bps);
        let fill_id = self.next_fill_id();

        apply_position_fill(
            &mut self.positions,
            &pending.order.symbol,
            pending.order.side,
            qty.0,
        );
        if is_passive_book_cross {
            self.l2_telemetry
                .l2_passive_book_cross_fills_count
                .fetch_add(1, AtomicOrdering::Relaxed);
        }
        if pending.cancel_effective_at_us.is_some() {
            self.telemetry
                .cancel_race_fill_count
                .fetch_add(1, AtomicOrdering::Relaxed);
        }
        if is_partial {
            self.telemetry
                .partial_fill_count
                .fetch_add(1, AtomicOrdering::Relaxed);
            if let Some(entry) = self.orders.get_mut(id) {
                entry.order.filled_quantity = Quantity(new_filled);
                entry.order.remaining_quantity = Quantity(new_remaining);
                entry.order.status = OrderStatus::PartiallyFilled;
                entry.order.updated_at = fill_visible;
                entry.last_fill_visible_at_us = entry.last_fill_visible_at_us.max(fill_visible);
                entry.filled_notional = new_filled_notional;
            }
        } else {
            self.orders.remove(id);
        }
        self.schedule_event(
            fill_visible,
            ExecutionEvent::Fill {
                order_id: id.clone(),
                price: limit_px,
                quantity: qty,
                timestamp: fill_visible,
                fill_id: fill_id.clone(),
            },
        );
        if fee > Decimal::ZERO {
            self.schedule_event(
                fill_visible,
                ExecutionEvent::FeeCharged {
                    order_id: id.clone(),
                    amount: fee,
                    timestamp: fill_visible,
                    fill_id,
                },
            );
        }
        if clamped {
            self.schedule_event(
                fill_visible,
                ExecutionEvent::OrderCanceled {
                    order_id: id.clone(),
                    timestamp: fill_visible,
                },
            );
        }
        Ok(qty.0)
    }
}

#[inline]
pub(super) fn effective_min_notional(
    tt_cfg: &TradeThroughPaperConfig,
    l2_cfg: &L2QueueConfig,
) -> Decimal {
    l2_cfg
        .min_partial_notional_usd
        .max(tt_cfg.min_partial_fill_notional_usd)
        .max(Decimal::ZERO)
}
