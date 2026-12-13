//! Virtual-clock deadline activation and displayed-book matching for
//! [`super::virtual_clock::VirtualSimState`].

#![forbid(unsafe_code)]

use std::sync::atomic::Ordering as AtomicOrdering;

use hft_core::{HftError, HftResult, OrderId, OrderType, Quantity, Side, TimeInForce, Timestamp};
use ports::{ExecutionEvent, OrderStatus};
use rust_decimal::Decimal;

use super::burst_and_math::{apply_position_fill, compute_fee_usd, reduce_only_allowed_qty};
use super::l2_queue_model::L2OrderQueueState;
use super::virtual_clock::{VirtualPendingOrder, VirtualSimState};

impl VirtualSimState {
    pub(super) fn advance_internal_deadlines_up_to(
        &mut self,
        exchange_now_us: Timestamp,
        allow_fill_clock_clamp: bool,
    ) -> HftResult<()> {
        let mut order_ids: Vec<_> = self
            .orders
            .iter()
            .map(|(id, p)| (p.ordinal, id.clone()))
            .collect();
        order_ids.sort_unstable_by_key(|(ordinal, _)| *ordinal);

        for (_, id) in order_ids {
            let Some(pending) = self.orders.get(&id).cloned() else {
                continue;
            };

            if let Some(cancel_at) = pending.cancel_effective_at_us {
                if cancel_at <= exchange_now_us {
                    let touched_unfilled = pending.cum_trade_through_notional_usd > Decimal::ZERO
                        || pending
                            .l2_queue
                            .as_ref()
                            .is_some_and(L2OrderQueueState::touched_while_queued);
                    if touched_unfilled
                        && pending.order.filled_quantity.0 == Decimal::ZERO
                        && !pending.missed_touch_recorded
                    {
                        self.telemetry
                            .missed_touch_queue_count
                            .fetch_add(1, AtomicOrdering::Relaxed);
                    }
                    self.orders.remove(&id);
                    let visible_at = self
                        .ack_visible_at_us(cancel_at)
                        .max(pending.last_fill_visible_at_us);
                    self.schedule_event(
                        visible_at,
                        ExecutionEvent::OrderCanceled {
                            order_id: id,
                            timestamp: visible_at,
                        },
                    );
                    continue;
                }
            }

            if let Some(modify) = pending.pending_modify.clone() {
                if modify.effective_at_us <= exchange_now_us {
                    let visible_at = self
                        .ack_visible_at_us(modify.effective_at_us)
                        .max(pending.last_fill_visible_at_us);
                    let mut reanchor_l2: Option<(hft_core::Symbol, Side, hft_core::Price)> = None;
                    if let Some(entry) = self.orders.get_mut(&id) {
                        let old_qty = entry.order.original_quantity;
                        let old_px = entry.order.price;
                        if let Some(qty) = modify.new_quantity {
                            entry.order.original_quantity = qty;
                            entry.order.remaining_quantity.0 =
                                (qty.0 - entry.order.filled_quantity.0).max(Decimal::ZERO);
                        }
                        if let Some(px) = modify.new_price {
                            entry.order.price = Some(px);
                        }
                        let loses_priority = modify.new_price.is_some_and(|p| Some(p) != old_px)
                            || modify.new_quantity.is_some_and(|q| q.0 > old_qty.0);
                        if loses_priority && entry.activated {
                            if let Some(px) = entry.order.price {
                                reanchor_l2 =
                                    Some((entry.order.symbol.clone(), entry.order.side, px));
                            }
                        }
                        entry.order.updated_at = visible_at;
                        entry.pending_modify = None;
                    }
                    if let (Some((sym, side, px)), Some(l2_cfg)) = (
                        reanchor_l2,
                        self.config
                            .trade_through
                            .as_ref()
                            .and_then(|tt| tt.fill_model.l2_queue_config())
                            .cloned(),
                    ) {
                        let next_l2 = self.init_order_l2_queue(&sym, side, px, &l2_cfg);
                        if let Some(entry) = self.orders.get_mut(&id) {
                            entry.l2_queue = Some(next_l2);
                        }
                    }
                    self.schedule_event(
                        visible_at,
                        ExecutionEvent::OrderModified {
                            order_id: id.clone(),
                            new_quantity: modify.new_quantity,
                            new_price: modify.new_price,
                            timestamp: visible_at,
                        },
                    );
                }
            }

            let Some(pending) = self.orders.get(&id).cloned() else {
                continue;
            };
            if pending.eligible_at_us > exchange_now_us {
                continue;
            }
            if !pending.activated {
                self.activate_order_virtual(
                    &id,
                    &pending,
                    exchange_now_us,
                    allow_fill_clock_clamp,
                )?;
            } else if self.config.trade_through.is_none() {
                self.match_displayed_book_order_virtual(&id, exchange_now_us, false)?;
            }
        }
        Ok(())
    }

    fn activate_order_virtual(
        &mut self,
        id: &OrderId,
        pending: &VirtualPendingOrder,
        exchange_now_us: Timestamp,
        allow_fill_clock_clamp: bool,
    ) -> HftResult<()> {
        let _ = (exchange_now_us, allow_fill_clock_clamp);
        let ack_visible = self.ack_visible_at_us(pending.eligible_at_us);

        let Some(cfg) = self.config.trade_through.clone() else {
            if let Some(entry) = self.orders.get_mut(id) {
                entry.activated = true;
                entry.ack_visible_at_us = ack_visible;
                entry.order.status = OrderStatus::Accepted;
                entry.order.updated_at = ack_visible;
            }
            self.schedule_event(
                ack_visible,
                ExecutionEvent::OrderAck {
                    order_id: id.clone(),
                    timestamp: ack_visible,
                },
            );
            return self.match_displayed_book_order_virtual(id, pending.eligible_at_us, true);
        };

        let bbo = self.bbo_for(&pending.order.symbol);
        match (pending.order.order_type, pending.tif) {
            (OrderType::Limit, TimeInForce::PostOnly) => {
                let Some(limit_px) = pending.order.price else {
                    self.orders.remove(id);
                    self.schedule_event(
                        ack_visible,
                        ExecutionEvent::OrderReject {
                            order_id: id.clone(),
                            reason: "PostOnly order missing limit price".to_string(),
                            timestamp: ack_visible,
                        },
                    );
                    return Ok(());
                };
                let crosses_bbo = cfg.post_only_reject_on_cross
                    && bbo.is_some_and(|(bid1, ask1)| match pending.order.side {
                        Side::Buy => limit_px.0 >= ask1.0,
                        Side::Sell => limit_px.0 <= bid1.0,
                    });
                if crosses_bbo {
                    self.orders.remove(id);
                    self.telemetry
                        .post_only_reject_count
                        .fetch_add(1, AtomicOrdering::Relaxed);
                    self.schedule_event(
                        ack_visible,
                        ExecutionEvent::OrderReject {
                            order_id: id.clone(),
                            reason: "PostOnly order would cross BBO and take liquidity".to_string(),
                            timestamp: ack_visible,
                        },
                    );
                } else {
                    let initial_l2 = cfg.fill_model.l2_queue_config().map(|l2_cfg| {
                        self.init_order_l2_queue(
                            &pending.order.symbol,
                            pending.order.side,
                            limit_px,
                            l2_cfg,
                        )
                    });
                    if let Some(entry) = self.orders.get_mut(id) {
                        entry.activated = true;
                        entry.ack_visible_at_us = ack_visible;
                        entry.order.status = OrderStatus::Accepted;
                        entry.order.updated_at = ack_visible;
                        entry.l2_queue = initial_l2;
                    }
                    self.schedule_event(
                        ack_visible,
                        ExecutionEvent::OrderAck {
                            order_id: id.clone(),
                            timestamp: ack_visible,
                        },
                    );
                }
            }
            (OrderType::Limit, TimeInForce::IOC) | (OrderType::Market, _) => {
                let fill_px = bbo.and_then(|(bid1, ask1)| match pending.order.side {
                    Side::Buy => {
                        let marketable = pending.order.order_type == OrderType::Market
                            || pending.order.price.is_some_and(|p| p.0 >= ask1.0);
                        marketable.then_some(ask1)
                    }
                    Side::Sell => {
                        let marketable = pending.order.order_type == OrderType::Market
                            || pending.order.price.is_some_and(|p| p.0 <= bid1.0);
                        marketable.then_some(bid1)
                    }
                });
                let fill_visible = self.activation_fill_visible_at_us(pending.eligible_at_us);
                if let Some(exec_px) = fill_px {
                    let requested = pending.order.remaining_quantity;
                    let (qty, clamped) = if pending.reduce_only {
                        let allowed = reduce_only_allowed_qty(
                            &self.positions,
                            &pending.order.symbol,
                            pending.order.side,
                            requested.0,
                        );
                        if allowed <= Decimal::ZERO {
                            self.orders.remove(id);
                            self.schedule_event(
                                ack_visible,
                                ExecutionEvent::OrderReject {
                                    order_id: id.clone(),
                                    reason: "reduce_only IOC order rejected: no opposing simulated position".to_string(),
                                    timestamp: ack_visible,
                                },
                            );
                            return Ok(());
                        }
                        (Quantity(allowed), allowed < requested.0)
                    } else {
                        (requested, false)
                    };
                    let fee = compute_fee_usd(exec_px.0 * qty.0, cfg.taker_fee_bps);
                    let fill_id = self.next_fill_id();
                    apply_position_fill(
                        &mut self.positions,
                        &pending.order.symbol,
                        pending.order.side,
                        qty.0,
                    );
                    self.orders.remove(id);
                    self.schedule_event(
                        fill_visible,
                        ExecutionEvent::Fill {
                            order_id: id.clone(),
                            price: exec_px,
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
                } else {
                    self.orders.remove(id);
                    self.schedule_event(
                        ack_visible,
                        ExecutionEvent::OrderCanceled {
                            order_id: id.clone(),
                            timestamp: ack_visible,
                        },
                    );
                }
            }
            _ => {
                let initial_l2 = cfg.fill_model.l2_queue_config().and_then(|l2_cfg| {
                    let limit_px = pending.order.price?;
                    Some(self.init_order_l2_queue(
                        &pending.order.symbol,
                        pending.order.side,
                        limit_px,
                        l2_cfg,
                    ))
                });
                if let Some(entry) = self.orders.get_mut(id) {
                    entry.activated = true;
                    entry.ack_visible_at_us = ack_visible;
                    entry.order.status = OrderStatus::Accepted;
                    entry.order.updated_at = ack_visible;
                    entry.l2_queue = initial_l2;
                }
                self.schedule_event(
                    ack_visible,
                    ExecutionEvent::OrderAck {
                        order_id: id.clone(),
                        timestamp: ack_visible,
                    },
                );
                if cfg.fill_model.l2_queue_config().is_some() {
                    self.check_l2_passive_cross_on_activation_virtual(id, pending.eligible_at_us)?;
                }
            }
        }
        Ok(())
    }

    fn match_displayed_book_order_virtual(
        &mut self,
        id: &OrderId,
        exchange_now_us: Timestamp,
        is_activation: bool,
    ) -> HftResult<()> {
        let Some(pending) = self.orders.get(id).cloned() else {
            return Ok(());
        };
        let symbol = pending.order.symbol.clone();
        let effective_remaining = if pending.reduce_only {
            let allowed = reduce_only_allowed_qty(
                &self.positions,
                &symbol,
                pending.order.side,
                pending.order.remaining_quantity.0,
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
                        reason: "reduce_only order rejected: no opposing simulated position".into(),
                        timestamp: visible,
                    },
                );
                return Ok(());
            }
            Quantity(allowed)
        } else {
            pending.order.remaining_quantity
        };
        let reduce_only_clamped =
            pending.reduce_only && effective_remaining.0 < pending.order.remaining_quantity.0;
        let mut budget = self.books.get(&symbol).cloned().unwrap_or_default();
        let observed = self
            .displayed_snapshot_at(&symbol, exchange_now_us)
            .is_some_and(|snapshot| budget.observe(&snapshot, exchange_now_us));
        let original_budget = budget.clone();
        let mut fills = if observed || budget.is_fresh(exchange_now_us) {
            budget
                .fills(
                    pending.order.side,
                    pending.order.order_type,
                    pending.order.price,
                    effective_remaining,
                )
                .into_iter()
                .map(|fill| (fill.price, fill.quantity))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let total: Decimal = fills.iter().map(|(_, q)| q.0).sum();
        if pending.tif == TimeInForce::FOK && total < pending.order.remaining_quantity.0 {
            fills.clear();
            budget = original_budget;
        }
        let had_fills = !fills.is_empty();
        let total: Decimal = fills.iter().map(|(_, q)| q.0).sum();
        let completed = total == pending.order.remaining_quantity.0;
        let canceled = !completed
            && (pending.tif != TimeInForce::GTC
                || pending.order.order_type == OrderType::Market
                || (reduce_only_clamped && total == effective_remaining.0));
        if observed || had_fills {
            self.books.insert(symbol.clone(), budget);
        }
        if !had_fills && !completed && !canceled {
            return Ok(());
        }
        let fill_visible = if is_activation {
            self.activation_fill_visible_at_us(exchange_now_us)
        } else {
            self.fill_visible_at_us(exchange_now_us)
                .max(pending.ack_visible_at_us)
        };
        let mut updated = pending;
        for (price, quantity) in fills {
            apply_position_fill(&mut self.positions, &symbol, updated.order.side, quantity.0);
            updated.order.filled_quantity.0 += quantity.0;
            updated.order.remaining_quantity.0 -= quantity.0;
            updated.filled_notional = price
                .0
                .checked_mul(quantity.0)
                .and_then(|n| updated.filled_notional.checked_add(n))
                .ok_or_else(|| HftError::Execution("virtual fill notional overflow".into()))?;
            updated.order.updated_at = fill_visible;
            updated.order.status = OrderStatus::PartiallyFilled;
            updated.last_fill_visible_at_us = updated.last_fill_visible_at_us.max(fill_visible);
            let fill_id = self.next_fill_id();
            self.schedule_event(
                fill_visible,
                ExecutionEvent::Fill {
                    order_id: id.clone(),
                    price,
                    quantity,
                    timestamp: fill_visible,
                    fill_id,
                },
            );
        }
        if completed {
            self.orders.remove(id);
        } else if canceled {
            self.orders.remove(id);
            let cancel_visible = if had_fills {
                fill_visible
            } else {
                self.ack_visible_at_us(exchange_now_us)
                    .max(updated.last_fill_visible_at_us)
            };
            self.schedule_event(
                cancel_visible,
                ExecutionEvent::OrderCanceled {
                    order_id: id.clone(),
                    timestamp: cancel_visible,
                },
            );
        } else {
            self.orders.insert(id.clone(), updated);
        }
        Ok(())
    }
}
