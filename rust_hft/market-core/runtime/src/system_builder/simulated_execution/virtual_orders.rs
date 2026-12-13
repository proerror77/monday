//! Virtual-clock trade-through matching and synchronous place/cancel/modify
//! operations for [`super::virtual_clock::VirtualSimState`].

#![forbid(unsafe_code)]

use std::sync::atomic::Ordering as AtomicOrdering;

use hft_core::{
    HftError, HftResult, OrderId, OrderType, Price, Quantity, Side, TimeInForce, Timestamp,
};
use ports::{CancelRejectKind, ExecutionEvent, OpenOrder, OrderIntentEnvelope, OrderStatus};
use rust_decimal::Decimal;

use super::burst_and_math::{
    apply_position_fill, compute_fee_usd, compute_partial_fill_delta_from_input,
    reduce_only_allowed_qty, PartialFillInput,
};
use super::types::MAX_OPEN_ORDERS;
use super::virtual_clock::{PendingVirtualModify, VirtualPendingOrder, VirtualSimState};

impl VirtualSimState {
    pub(super) fn match_trade_print_virtual(
        &mut self,
        trade: &ports::Trade,
        exchange_now_us: Timestamp,
    ) -> HftResult<()> {
        let Some(cfg) = self.config.trade_through.clone() else {
            return Ok(());
        };
        if let Some(l2_cfg) = cfg.fill_model.l2_queue_config().cloned() {
            return self.match_trade_print_l2_queue_virtual(trade, exchange_now_us, &cfg, &l2_cfg);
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
        order_ids.sort_unstable_by_key(|(ordinal, _)| *ordinal);

        let trade_notional_usd = (trade.price.0 * trade.quantity.0).max(Decimal::ZERO);
        let raw_fill_visible = self.fill_visible_at_us(exchange_now_us);

        for (_, id) in order_ids {
            let Some(pending) = self.orders.get(&id).cloned() else {
                continue;
            };
            let fill_visible = raw_fill_visible.max(pending.ack_visible_at_us);
            let Some(limit_px) = pending.order.price else {
                continue;
            };
            let traded_through = match (pending.order.side, cfg.strict_trade_through) {
                (Side::Buy, true) => trade.price.0 < limit_px.0,
                (Side::Buy, false) => trade.price.0 <= limit_px.0,
                (Side::Sell, true) => trade.price.0 > limit_px.0,
                (Side::Sell, false) => trade.price.0 >= limit_px.0,
            };
            if !traded_through {
                continue;
            }
            let cum_notional = pending.cum_trade_through_notional_usd + trade_notional_usd;
            let desired_qty = compute_partial_fill_delta_from_input(
                &PartialFillInput {
                    symbol: &pending.order.symbol,
                    original_qty: pending.order.original_quantity.0,
                    filled_qty: pending.order.filled_quantity.0,
                    remaining_qty: pending.order.remaining_quantity.0,
                    queue_ahead_usd: pending.queue_ahead_usd,
                    limit_px,
                    cum_trade_through_notional_usd: cum_notional,
                },
                &cfg,
            );
            if desired_qty <= Decimal::ZERO {
                if let Some(entry) = self.orders.get_mut(&id) {
                    entry.cum_trade_through_notional_usd = cum_notional;
                }
                continue;
            }
            let (qty, clamped) = if pending.reduce_only {
                let allowed = reduce_only_allowed_qty(
                    &self.positions,
                    &pending.order.symbol,
                    pending.order.side,
                    desired_qty,
                );
                if allowed <= Decimal::ZERO {
                    self.orders.remove(&id);
                    let visible = self
                        .ack_visible_at_us(exchange_now_us)
                        .max(pending.last_fill_visible_at_us);
                    self.schedule_event(
                        visible,
                        ExecutionEvent::OrderReject {
                            order_id: id,
                            reason:
                                "reduce_only resting order rejected: no opposing simulated position"
                                    .into(),
                            timestamp: visible,
                        },
                    );
                    continue;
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
            let fee = compute_fee_usd(notional, cfg.maker_fee_bps);
            let fill_id = self.next_fill_id();

            apply_position_fill(
                &mut self.positions,
                &pending.order.symbol,
                pending.order.side,
                qty.0,
            );
            if pending.cancel_effective_at_us.is_some() {
                self.telemetry
                    .cancel_race_fill_count
                    .fetch_add(1, AtomicOrdering::Relaxed);
            }
            if is_partial {
                self.telemetry
                    .partial_fill_count
                    .fetch_add(1, AtomicOrdering::Relaxed);
                if let Some(entry) = self.orders.get_mut(&id) {
                    entry.order.filled_quantity = Quantity(new_filled);
                    entry.order.remaining_quantity = Quantity(new_remaining);
                    entry.order.status = OrderStatus::PartiallyFilled;
                    entry.order.updated_at = fill_visible;
                    entry.last_fill_visible_at_us = entry.last_fill_visible_at_us.max(fill_visible);
                    entry.filled_notional = new_filled_notional;
                    entry.cum_trade_through_notional_usd = cum_notional;
                }
            } else {
                self.orders.remove(&id);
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
                        order_id: id,
                        timestamp: fill_visible,
                    },
                );
            }
        }
        Ok(())
    }

    pub(super) fn place_order_virtual(
        &mut self,
        envelope: &OrderIntentEnvelope,
        submit_ts_us: Timestamp,
    ) -> HftResult<OrderId> {
        let intent = &envelope.intent;
        if intent.target_venue != Some(self.venue)
            || intent.quantity.0 <= Decimal::ZERO
            || (intent.order_type == OrderType::Limit
                && intent.price.is_none_or(|price| price.0 <= Decimal::ZERO))
        {
            return Err(HftError::InvalidOrder(
                "virtual paper order needs matching venue, positive quantity and valid limit price"
                    .into(),
            ));
        }
        let caps = ports::VenueExecutionCapabilities::for_venue(self.venue);
        if !caps.supports_tif(intent.time_in_force) {
            return Err(HftError::InvalidOrder(format!(
                "venue {} does not support time_in_force {:?}",
                self.venue, intent.time_in_force
            )));
        }
        let client_order_id =
            (!envelope.client_order_id.is_empty()).then(|| envelope.client_order_id.clone());
        if let Some(cid) = client_order_id.as_deref() {
            caps.validate_client_order_id_len(cid)
                .map_err(HftError::InvalidOrder)?;
        }
        let (best_bid, best_ask) = self.public_bbo_for(&intent.symbol).ok_or_else(|| {
            HftError::Execution(
                "virtual paper execution requires a non-synthetic observed book".into(),
            )
        })?;
        let arrival_price = Some(match intent.side {
            Side::Buy => best_ask,
            Side::Sell => best_bid,
        });
        let reduce_only = envelope.lifecycle.reduce_only;
        if reduce_only {
            let current_pos = self.simulated_position(&intent.symbol);
            let allowed = reduce_only_allowed_qty(
                &self.positions,
                &intent.symbol,
                intent.side,
                intent.quantity.0,
            );
            if allowed <= Decimal::ZERO || intent.quantity.0 > current_pos.abs() {
                return Err(HftError::InvalidOrder(format!(
                    "reduce_only order rejected for {}: simulated position is {}",
                    intent.symbol.as_str(),
                    current_pos
                )));
            }
        }
        if self.orders.len() >= MAX_OPEN_ORDERS {
            return Err(HftError::Execution(
                "virtual paper open order bound reached".into(),
            ));
        }

        let ordinal = self.next_order_ordinal;
        self.next_order_ordinal = self.next_order_ordinal.saturating_add(1);
        let id = OrderId(format!("sim_{}_{}", self.venue.as_str(), ordinal));

        let extra_burst_ms = self.public_burst_extra_delay_ms(&intent.symbol, submit_ts_us);
        if extra_burst_ms > 0 {
            self.telemetry
                .burst_latency_applied_count
                .fetch_add(1, AtomicOrdering::Relaxed);
        }
        let submit_delay_us = self
            .config
            .submit_latency_ms
            .saturating_add(extra_burst_ms)
            .saturating_mul(1_000);
        let eligible_at_us = submit_ts_us.saturating_add(submit_delay_us);
        let queue_ahead_usd = self
            .config
            .trade_through
            .as_ref()
            .map_or(Decimal::ZERO, |cfg| {
                if reduce_only {
                    cfg.tp_queue_ahead_usd
                        .unwrap_or_else(|| cfg.fill_model.default_queue_ahead_usd())
                        .max(Decimal::ZERO)
                } else {
                    cfg.fill_model.default_queue_ahead_usd()
                }
            });

        self.schedule_event(
            submit_ts_us,
            ExecutionEvent::OrderNew {
                order_id: id.clone(),
                client_order_id: client_order_id.clone(),
                account_id: envelope.account_id.clone(),
                symbol: intent.symbol.clone(),
                side: intent.side,
                quantity: intent.quantity,
                requested_price: intent.price,
                arrival_price,
                timestamp: submit_ts_us,
                venue: Some(self.venue),
                strategy_id: intent.strategy_id.clone(),
            },
        );
        self.orders.insert(
            id.clone(),
            VirtualPendingOrder {
                order: OpenOrder {
                    order_id: id.clone(),
                    client_order_id,
                    symbol: intent.symbol.clone(),
                    side: intent.side,
                    order_type: intent.order_type,
                    original_quantity: intent.quantity,
                    remaining_quantity: intent.quantity,
                    filled_quantity: Quantity(Decimal::ZERO),
                    price: intent.price,
                    status: OrderStatus::New,
                    created_at: submit_ts_us,
                    updated_at: submit_ts_us,
                },
                tif: intent.time_in_force,
                reduce_only,
                ordinal,
                eligible_at_us,
                activated: false,
                ack_visible_at_us: 0,
                last_fill_visible_at_us: 0,
                cancel_effective_at_us: None,
                pending_modify: None,
                filled_notional: Decimal::ZERO,
                cum_trade_through_notional_usd: Decimal::ZERO,
                queue_ahead_usd,
                missed_touch_recorded: false,
                l2_queue: None,
            },
        );
        if submit_delay_us == 0 {
            self.advance_internal_deadlines_up_to(submit_ts_us, false)?;
        }
        Ok(id)
    }

    pub(super) fn cancel_order_virtual(
        &mut self,
        id: &OrderId,
        cancel_ts_us: Timestamp,
    ) -> HftResult<()> {
        let Some(symbol) = self.orders.get(id).map(|p| p.order.symbol.clone()) else {
            let visible = self.ack_visible_at_us(
                cancel_ts_us.saturating_add(self.config.cancel_latency_ms.saturating_mul(1_000)),
            );
            self.schedule_event(
                visible,
                ExecutionEvent::CancelRejected {
                    order_id: id.clone(),
                    client_order_id: None,
                    reason: "virtual order already filled or unknown".to_string(),
                    kind: CancelRejectKind::AlreadyFilledOrUnknown,
                    timestamp: visible,
                },
            );
            return Ok(());
        };
        let extra_burst_ms = self.public_burst_extra_delay_ms(&symbol, cancel_ts_us);
        if extra_burst_ms > 0 {
            self.telemetry
                .burst_latency_applied_count
                .fetch_add(1, AtomicOrdering::Relaxed);
        }
        let total_cancel_us = self
            .config
            .cancel_latency_ms
            .saturating_add(extra_burst_ms)
            .saturating_mul(1_000);
        let effective = cancel_ts_us.saturating_add(total_cancel_us);
        if let Some(entry) = self.orders.get_mut(id) {
            entry.cancel_effective_at_us = Some(
                entry
                    .cancel_effective_at_us
                    .map_or(effective, |prev| prev.min(effective)),
            );
        }
        if total_cancel_us == 0 {
            self.advance_internal_deadlines_up_to(cancel_ts_us, false)?;
        }
        Ok(())
    }

    pub(super) fn modify_order_virtual(
        &mut self,
        id: &OrderId,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
        modify_ts_us: Timestamp,
    ) -> HftResult<OrderId> {
        let caps = ports::VenueExecutionCapabilities::for_venue(self.venue);
        if !caps.supports_native_modify {
            return Err(HftError::InvalidOrder(format!(
                "venue {} does not support native order modify",
                self.venue
            )));
        }
        let (symbol, filled_qty) = self
            .orders
            .get(id)
            .map(|p| (p.order.symbol.clone(), p.order.filled_quantity.0))
            .ok_or_else(|| HftError::OrderNotFound(id.0.clone()))?;
        if new_quantity.is_some_and(|q| q.0 <= filled_qty)
            || new_price.is_some_and(|p| p.0 <= Decimal::ZERO)
        {
            return Err(HftError::InvalidOrder(
                "virtual amendment needs quantity above filled total and positive price".into(),
            ));
        }
        let extra_burst_ms = self.public_burst_extra_delay_ms(&symbol, modify_ts_us);
        if extra_burst_ms > 0 {
            self.telemetry
                .burst_latency_applied_count
                .fetch_add(1, AtomicOrdering::Relaxed);
        }
        let total_modify_us = self
            .config
            .modify_latency_ms
            .saturating_add(extra_burst_ms)
            .saturating_mul(1_000);
        let effective = modify_ts_us.saturating_add(total_modify_us);
        if let Some(entry) = self.orders.get_mut(id) {
            entry.pending_modify = Some(PendingVirtualModify {
                effective_at_us: effective,
                new_quantity,
                new_price,
            });
        }
        if total_modify_us == 0 {
            self.advance_internal_deadlines_up_to(modify_ts_us, false)?;
        }
        Ok(id.clone())
    }
}
