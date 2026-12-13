//! Clean-room depth-adaptive L2 queue-position fill model (`L2QueueFillModel`).
//!
//! Tracks explicit [`QueueVisibility`] (`OutOfView` vs `InView`), nonlinear cancel-ahead
//! deduction `(ahead / prev)^k`, tail-cancel flicker filtering (`RecentJoinsRing`),
//! trades-first and book-leading deduplication, passive book-cross fills, and hard bypass
//! of `is_synthetic == true` books.

#![forbid(unsafe_code)]

use std::sync::atomic::Ordering;

use hft_core::{Price, Quantity, Side, Timestamp};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::{Decimal, RoundingStrategy};

pub(super) use super::book_matching::L2BookObservation;
pub use super::l2_queue_dedup::RecentJoinsRing;
use super::l2_queue_dedup::{quantize_l2_fill_qty, BookLeadDropRing, TradeShownRing};
use super::types::{L2QueueConfig, L2QueueTelemetryAtomic};

/// Explicit queue visibility state for a resting passive limit order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueVisibility {
    /// Order price is deeper than the observed L2 book window (e.g., -200 bps bid beyond OB200 or depth20).
    OutOfView,
    /// Order price is inside or at the observable L2 depth window; queue-ahead is explicitly anchored.
    InView {
        ahead_qty: Decimal,
        last_level_qty: Decimal,
        recent_joins_behind: RecentJoinsRing,
    },
}

/// Bundled immutable parameters for one L2 queue state transition.
pub(super) struct L2OrderContext<'a> {
    pub side: Side,
    pub limit_px: Price,
    pub remaining_qty: Decimal,
    pub qty_step: Option<Decimal>,
    pub min_notional_usd: Decimal,
    pub event_ts_us: Timestamp,
    pub cfg: &'a L2QueueConfig,
    pub telemetry: &'a L2QueueTelemetryAtomic,
}

/// Result of applying a real L2 book update or trade print to an `L2OrderQueueState`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct L2FillDecision {
    pub fill_qty: Decimal,
    pub touched_while_queued: bool,
    pub passive_book_cross: bool,
    pub exact_lock_consumed: bool,
}

/// Per-order clean-room L2 queue state for [`super::types::TradeThroughFillModel::L2Queue`].
#[derive(Debug, Clone)]
pub(super) struct L2OrderQueueState {
    visibility: QueueVisibility,
    trade_shown: TradeShownRing,
    recent_book_drops: BookLeadDropRing,
    last_lock_opp_qty: Decimal,
    pending_fill_qty: Decimal,
    touched_while_queued: bool,
}

impl L2OrderQueueState {
    /// Initialize queue visibility upon order activation (`eligible_at_us`).
    ///
    /// Orders deeper than the observed same-side L2 depth (or with synthetic/absent book)
    /// start explicitly `OutOfView` and NEVER default to `ahead_qty = 0`.
    pub(super) fn new_at_activation(
        obs: Option<&L2BookObservation>,
        side: Side,
        limit_px: Price,
        cfg: &L2QueueConfig,
        telemetry: &L2QueueTelemetryAtomic,
    ) -> Self {
        let visibility = match obs {
            Some(book) if book.is_usable() && book.is_price_in_view(side, limit_px) => {
                let qty = book.same_side_level_qty.0.max(Decimal::ZERO).normalize();
                telemetry
                    .l2_in_view_anchors_count
                    .fetch_add(1, Ordering::Relaxed);
                QueueVisibility::InView {
                    ahead_qty: qty,
                    last_level_qty: qty,
                    recent_joins_behind: RecentJoinsRing::new(cfg.joins_behind_slots),
                }
            }
            _ => QueueVisibility::OutOfView,
        };
        Self {
            visibility,
            trade_shown: TradeShownRing::default(),
            recent_book_drops: BookLeadDropRing::default(),
            last_lock_opp_qty: Decimal::ZERO,
            pending_fill_qty: Decimal::ZERO,
            touched_while_queued: false,
        }
    }

    #[cfg(test)]
    pub(super) fn visibility(&self) -> &QueueVisibility {
        &self.visibility
    }

    #[inline]
    pub(super) fn pending_fill_qty(&self) -> Decimal {
        self.pending_fill_qty
    }

    #[inline]
    pub(super) fn touched_while_queued(&self) -> bool {
        self.touched_while_queued
    }

    /// Anchor an `OutOfView` order conservatively using `(top10_usd * frac).clamp(min, max) / px`.
    fn anchor_out_of_view_fallback(
        &mut self,
        top10_same_side_usd: Decimal,
        limit_px: Price,
        cfg: &L2QueueConfig,
        telemetry: &L2QueueTelemetryAtomic,
    ) {
        if !matches!(self.visibility, QueueVisibility::OutOfView) {
            return;
        }
        let top10_f = top10_same_side_usd
            .to_f64()
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
            .max(0.0);
        let min_usd = if cfg.out_of_view_fallback_min_usd.is_finite()
            && cfg.out_of_view_fallback_min_usd > 0.0
        {
            cfg.out_of_view_fallback_min_usd
        } else {
            2_000.0
        };
        let max_usd = if cfg.out_of_view_fallback_max_usd.is_finite()
            && cfg.out_of_view_fallback_max_usd >= min_usd
        {
            cfg.out_of_view_fallback_max_usd
        } else {
            min_usd.max(50_000.0)
        };
        let frac = if cfg.out_of_view_fallback_top10_frac.is_finite()
            && cfg.out_of_view_fallback_top10_frac > 0.0
        {
            cfg.out_of_view_fallback_top10_frac
        } else {
            0.5
        };
        let fallback_usd_f = (top10_f * frac).clamp(min_usd, max_usd);
        let fallback_usd = Decimal::from_f64(fallback_usd_f)
            .unwrap_or_else(|| {
                Decimal::from_f64(cfg.out_of_view_fallback_min_usd)
                    .unwrap_or_else(|| Decimal::from(2_000))
            })
            .max(Decimal::ONE);
        let fallback_qty = if limit_px.0 > Decimal::ZERO {
            (fallback_usd / limit_px.0)
                .round_dp_with_strategy(8, RoundingStrategy::MidpointAwayFromZero)
                .max(Decimal::new(1, 8))
                .normalize()
        } else {
            Decimal::ONE
        };
        telemetry
            .l2_out_of_view_fallback_anchors_count
            .fetch_add(1, Ordering::Relaxed);
        self.pending_fill_qty = Decimal::ZERO;
        self.visibility = QueueVisibility::InView {
            ahead_qty: fallback_qty,
            last_level_qty: fallback_qty,
            recent_joins_behind: RecentJoinsRing::new(cfg.joins_behind_slots),
        };
    }

    /// Accumulate front-of-queue fill volume at `ahead_qty == 0` across prints and exact-lock
    /// deltas so sub-`min_notional` or sub-`qty_step` fragments never starve or fabricate fills.
    fn accumulate_and_quantize_fill(
        &mut self,
        available: Decimal,
        ctx: &L2OrderContext<'_>,
    ) -> Decimal {
        let total_avail = (self.pending_fill_qty + available).normalize();
        let fill_qty = quantize_l2_fill_qty(
            total_avail,
            ctx.remaining_qty,
            ctx.limit_px,
            ctx.qty_step,
            ctx.min_notional_usd,
        );
        self.pending_fill_qty = if fill_qty >= ctx.remaining_qty {
            Decimal::ZERO
        } else {
            (total_avail - fill_qty).max(Decimal::ZERO).normalize()
        };
        fill_qty
    }

    /// Process a real (`is_synthetic == false`, non-crossed) L2 snapshot/update/BBO event.
    ///
    /// `exact_lock_claimed` subtracts opposite-side lock volume already claimed by earlier
    /// same-`(symbol, side, price)` simulated orders in FIFO ordinal order.
    pub(super) fn on_book_update(
        &mut self,
        obs: &L2BookObservation,
        exact_lock_claimed: Decimal,
        ctx: &L2OrderContext<'_>,
    ) -> L2FillDecision {
        // Hard is_synthetic == true and crossed-book bypass: never mutate queue or fill.
        if !obs.is_usable() || ctx.remaining_qty <= Decimal::ZERO || ctx.limit_px.0 <= Decimal::ZERO
        {
            return L2FillDecision::default();
        }

        let opp_level = match ctx.side {
            Side::Buy => obs.best_ask,
            Side::Sell => obs.best_bid,
        };
        let strict_cross = opp_level.is_some_and(|(opp_px, _)| match ctx.side {
            Side::Buy => opp_px.0 < ctx.limit_px.0,
            Side::Sell => opp_px.0 > ctx.limit_px.0,
        });
        let exact_lock = opp_level.is_some_and(|(opp_px, _)| opp_px.0 == ctx.limit_px.0);

        if ctx.cfg.enable_passive_book_cross && strict_cross {
            self.anchor_out_of_view_fallback(
                obs.same_side_top10_usd,
                ctx.limit_px,
                ctx.cfg,
                ctx.telemetry,
            );
            if let QueueVisibility::InView {
                ahead_qty,
                last_level_qty,
                ..
            } = &mut self.visibility
            {
                *ahead_qty = Decimal::ZERO;
                *last_level_qty = Decimal::ZERO;
            }
            self.last_lock_opp_qty = Decimal::ZERO;
            self.pending_fill_qty = Decimal::ZERO;
            self.touched_while_queued = true;
            return L2FillDecision {
                fill_qty: ctx.remaining_qty.normalize(),
                touched_while_queued: true,
                passive_book_cross: true,
                exact_lock_consumed: false,
            };
        }

        if ctx.cfg.enable_passive_book_cross && exact_lock {
            self.anchor_out_of_view_fallback(
                obs.same_side_top10_usd,
                ctx.limit_px,
                ctx.cfg,
                ctx.telemetry,
            );
            let opp_qty = opp_level.map_or(Decimal::ZERO, |(_, q)| q.0.max(Decimal::ZERO));
            let raw_delta_opp = (opp_qty - self.last_lock_opp_qty).max(Decimal::ZERO);
            self.last_lock_opp_qty = opp_qty;
            let delta_opp = (raw_delta_opp - exact_lock_claimed.max(Decimal::ZERO))
                .max(Decimal::ZERO)
                .normalize();
            if delta_opp <= Decimal::ZERO {
                return L2FillDecision {
                    fill_qty: Decimal::ZERO,
                    touched_while_queued: self.touched_while_queued,
                    passive_book_cross: false,
                    exact_lock_consumed: false,
                };
            }
            let QueueVisibility::InView { ahead_qty, .. } = &mut self.visibility else {
                return L2FillDecision::default();
            };
            self.touched_while_queued = true;
            if delta_opp <= *ahead_qty {
                *ahead_qty = (*ahead_qty - delta_opp).normalize();
                return L2FillDecision {
                    fill_qty: Decimal::ZERO,
                    touched_while_queued: true,
                    passive_book_cross: false,
                    exact_lock_consumed: false,
                };
            }
            let available = delta_opp - *ahead_qty;
            *ahead_qty = Decimal::ZERO;
            let fill_qty = self.accumulate_and_quantize_fill(available, ctx);
            return L2FillDecision {
                fill_qty,
                touched_while_queued: true,
                passive_book_cross: fill_qty > Decimal::ZERO,
                exact_lock_consumed: true,
            };
        }

        self.last_lock_opp_qty = Decimal::ZERO;
        if !obs.is_price_in_view(ctx.side, ctx.limit_px) {
            return L2FillDecision::default();
        }
        let new_qty = obs.same_side_level_qty.0.max(Decimal::ZERO).normalize();

        match &mut self.visibility {
            QueueVisibility::OutOfView => {
                ctx.telemetry
                    .l2_in_view_anchors_count
                    .fetch_add(1, Ordering::Relaxed);
                self.pending_fill_qty = Decimal::ZERO;
                self.visibility = QueueVisibility::InView {
                    ahead_qty: new_qty,
                    last_level_qty: new_qty,
                    recent_joins_behind: RecentJoinsRing::new(ctx.cfg.joins_behind_slots),
                };
            }
            QueueVisibility::InView {
                ahead_qty,
                last_level_qty,
                recent_joins_behind,
            } => {
                let prev_qty = *last_level_qty;
                if new_qty > prev_qty {
                    recent_joins_behind.push(new_qty - prev_qty);
                    *last_level_qty = new_qty;
                } else if new_qty < prev_qty {
                    let drop_qty = prev_qty - new_qty;
                    let window_us = ctx.cfg.trade_shown_window_ms.saturating_mul(1_000);
                    let matched_trade = self.trade_shown.consume_for_book_drop(
                        ctx.event_ts_us,
                        drop_qty,
                        window_us,
                    );
                    if matched_trade > Decimal::ZERO {
                        ctx.telemetry
                            .l2_trades_first_dedup_count
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    let net_cancel = (drop_qty - matched_trade).max(Decimal::ZERO);
                    if net_cancel > Decimal::ZERO {
                        let prev_ahead = *ahead_qty;
                        if recent_joins_behind
                            .try_match_and_remove(net_cancel, ctx.cfg.joins_behind_rel_tol)
                        {
                            ctx.telemetry
                                .l2_flicker_cancels_filtered_count
                                .fetch_add(1, Ordering::Relaxed);
                            *ahead_qty = (*ahead_qty).min(new_qty).normalize();
                        } else {
                            let eff_prev_qty = (prev_qty - matched_trade).max(prev_ahead);
                            let deducted = compute_nonlinear_cancel_ahead(
                                prev_ahead,
                                eff_prev_qty,
                                net_cancel,
                                ctx.cfg.cancel_exponent,
                            );
                            *ahead_qty = (prev_ahead - deducted)
                                .max(Decimal::ZERO)
                                .min(new_qty)
                                .normalize();
                        }
                        let actual_deducted = (prev_ahead - *ahead_qty).max(Decimal::ZERO);
                        self.recent_book_drops.record(
                            ctx.event_ts_us,
                            net_cancel,
                            actual_deducted,
                            ctx.cfg.book_lead_us,
                        );
                    } else {
                        *ahead_qty = (*ahead_qty).min(new_qty).normalize();
                    }
                    *last_level_qty = new_qty;
                }
            }
        }

        L2FillDecision {
            fill_qty: Decimal::ZERO,
            touched_while_queued: self.touched_while_queued,
            passive_book_cross: false,
            exact_lock_consumed: false,
        }
    }

    /// Process a public trade print against this order's L2 queue position.
    ///
    /// At-price prints (`trade_px == limit_px`) require an opposite-side aggressor
    /// (`trade_side != ctx.side`). Strictly better trade-through clears the queue
    /// regardless of `trade_side`.
    pub(super) fn on_trade(
        &mut self,
        trade_side: Side,
        trade_px: Price,
        trade_qty: Quantity,
        top10_same_side_usd: Decimal,
        ctx: &L2OrderContext<'_>,
    ) -> L2FillDecision {
        // Fail-closed dirty-print guard.
        if trade_px.0 <= Decimal::ZERO
            || trade_qty.0 <= Decimal::ZERO
            || ctx.remaining_qty <= Decimal::ZERO
            || ctx.limit_px.0 <= Decimal::ZERO
        {
            return L2FillDecision::default();
        }

        let strict_better = match ctx.side {
            Side::Buy => trade_px.0 < ctx.limit_px.0,
            Side::Sell => trade_px.0 > ctx.limit_px.0,
        };
        let at_price = trade_px.0 == ctx.limit_px.0;
        if !strict_better && !at_price {
            return L2FillDecision::default();
        }
        if at_price && trade_side == ctx.side {
            return L2FillDecision::default();
        }

        self.anchor_out_of_view_fallback(top10_same_side_usd, ctx.limit_px, ctx.cfg, ctx.telemetry);

        if strict_better {
            if let QueueVisibility::InView { ahead_qty, .. } = &mut self.visibility {
                *ahead_qty = Decimal::ZERO;
            }
            self.pending_fill_qty = Decimal::ZERO;
            self.touched_while_queued = true;
            return L2FillDecision {
                fill_qty: ctx.remaining_qty.normalize(),
                touched_while_queued: true,
                passive_book_cross: false,
                exact_lock_consumed: false,
            };
        }

        let QueueVisibility::InView { ahead_qty, .. } = &mut self.visibility else {
            return L2FillDecision::default();
        };

        let reconciled = self.recent_book_drops.reconcile_trade(
            ctx.event_ts_us,
            trade_qty.0,
            ctx.cfg.book_lead_us,
        );
        if reconciled.matched_qty > Decimal::ZERO {
            ctx.telemetry
                .l2_book_lead_dedup_count
                .fetch_add(1, Ordering::Relaxed);
            *ahead_qty = (*ahead_qty + reconciled.undo_ahead_qty).normalize();
        }

        let unmatched_trade = (trade_qty.0 - reconciled.matched_qty).max(Decimal::ZERO);
        if unmatched_trade > Decimal::ZERO {
            let window_us = ctx.cfg.trade_shown_window_ms.saturating_mul(1_000);
            self.trade_shown
                .record(ctx.event_ts_us, unmatched_trade, window_us);
        }

        self.touched_while_queued = true;
        if trade_qty.0 <= *ahead_qty {
            *ahead_qty = (*ahead_qty - trade_qty.0).normalize();
            return L2FillDecision {
                fill_qty: Decimal::ZERO,
                touched_while_queued: true,
                passive_book_cross: false,
                exact_lock_consumed: false,
            };
        }

        let available = trade_qty.0 - *ahead_qty;
        *ahead_qty = Decimal::ZERO;
        let fill_qty = self.accumulate_and_quantize_fill(available, ctx);
        L2FillDecision {
            fill_qty,
            touched_while_queued: true,
            passive_book_cross: false,
            exact_lock_consumed: false,
        }
    }
}

/// Nonlinear cancel-ahead deduction `(ahead / prev)^k * net_cancel` clamped strictly
/// to physical bounds `[max(0, net_cancel - behind), min(net_cancel, ahead)]`.
pub(super) fn compute_nonlinear_cancel_ahead(
    ahead_qty: Decimal,
    prev_level_qty: Decimal,
    net_cancel: Decimal,
    cancel_exponent: f64,
) -> Decimal {
    if ahead_qty <= Decimal::ZERO || prev_level_qty <= Decimal::ZERO || net_cancel <= Decimal::ZERO
    {
        return Decimal::ZERO;
    }
    let behind_qty = (prev_level_qty - ahead_qty).max(Decimal::ZERO);
    let min_cancel = (net_cancel - behind_qty).max(Decimal::ZERO);
    let max_cancel = net_cancel.min(ahead_qty);

    let ahead_f = ahead_qty.to_f64().unwrap_or(0.0);
    let prev_f = prev_level_qty.to_f64().unwrap_or(0.0);
    let share = if prev_f > 0.0 && ahead_f.is_finite() && prev_f.is_finite() {
        (ahead_f / prev_f).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let factor_f = share.powf(cancel_exponent.max(1.0)).clamp(0.0, 1.0);
    let factor_dec = Decimal::from_f64(factor_f)
        .unwrap_or(Decimal::ZERO)
        .round_dp(12)
        .clamp(Decimal::ZERO, Decimal::ONE);
    let raw = net_cancel * factor_dec;
    raw.clamp(min_cancel, max_cancel).normalize()
}

#[cfg(test)]
#[path = "l2_queue_model_tests.rs"]
mod tests;
