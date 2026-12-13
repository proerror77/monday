//! Clean-room bounded deduplication rings and fill quantization helpers
//! for [`super::types::TradeThroughFillModel::L2Queue`].

#![forbid(unsafe_code)]

use std::collections::VecDeque;

use hft_core::{Price, Timestamp};
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};

const MAX_TRADE_SHOWN_ENTRIES: usize = 128;
const MAX_BOOK_LEAD_ENTRIES: usize = 64;

/// Bounded FIFO ring remembering recent quantity additions behind our resting order
/// so flickering maker cancels matching a prior behind-join do not drain `ahead_qty`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentJoinsRing {
    slots: VecDeque<Decimal>,
    capacity: usize,
}

impl RecentJoinsRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            slots: VecDeque::with_capacity(capacity.min(64)),
            capacity,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Record a positive same-level quantity addition behind our order, evicting oldest when full.
    pub fn push(&mut self, delta_qty: Decimal) {
        if self.capacity == 0 || delta_qty <= Decimal::ZERO {
            return;
        }
        if self.slots.len() >= self.capacity {
            self.slots.pop_front();
        }
        self.slots.push_back(delta_qty.normalize());
    }

    /// Search most-recent-first for a remembered join `j` matching `|cancel_qty - j| <= j * rel_tol`.
    /// Removes the matched entry and returns `true` when matched.
    pub fn try_match_and_remove(&mut self, cancel_qty: Decimal, rel_tol: f64) -> bool {
        if self.slots.is_empty() || cancel_qty <= Decimal::ZERO || !rel_tol.is_finite() {
            return false;
        }
        let tol_dec = Decimal::from_f64(rel_tol.clamp(0.0, 1.0)).unwrap_or(Decimal::ZERO);
        let matched_idx = self.slots.iter().rposition(|&join_qty| {
            let diff = (cancel_qty - join_qty).abs();
            let max_diff = join_qty * tol_dec;
            diff <= max_diff
        });
        if let Some(idx) = matched_idx {
            self.slots.remove(idx);
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TradeShownEntry {
    ts_us: Timestamp,
    qty: Decimal,
}

/// Per-order bounded FIFO window of recently processed at-price trades so a subsequent
/// L2 level drop within `trade_shown_window_ms` does not double-deduct `ahead_qty`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct TradeShownRing {
    entries: VecDeque<TradeShownEntry>,
}

impl TradeShownRing {
    pub(super) fn record(&mut self, ts_us: Timestamp, qty: Decimal, window_us: u64) {
        if window_us == 0 || qty <= Decimal::ZERO {
            return;
        }
        self.prune_expired(ts_us, window_us);
        if self.entries.len() >= MAX_TRADE_SHOWN_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(TradeShownEntry {
            ts_us,
            qty: qty.normalize(),
        });
    }

    /// Consume unexpired trade volume against an incoming L2 level drop, returning matched quantity.
    pub(super) fn consume_for_book_drop(
        &mut self,
        ts_us: Timestamp,
        drop_qty: Decimal,
        window_us: u64,
    ) -> Decimal {
        if window_us == 0 || drop_qty <= Decimal::ZERO {
            self.entries.clear();
            return Decimal::ZERO;
        }
        self.prune_expired(ts_us, window_us);
        let mut remaining = drop_qty;
        let mut matched = Decimal::ZERO;
        while remaining > Decimal::ZERO {
            let Some(front) = self.entries.front_mut() else {
                break;
            };
            if front.qty <= remaining {
                matched += front.qty;
                remaining -= front.qty;
                self.entries.pop_front();
            } else {
                front.qty = (front.qty - remaining).normalize();
                matched += remaining;
                remaining = Decimal::ZERO;
            }
        }
        matched.normalize()
    }

    fn prune_expired(&mut self, now_us: Timestamp, window_us: u64) {
        while self
            .entries
            .front()
            .is_some_and(|e| now_us.saturating_sub(e.ts_us) > window_us)
        {
            self.entries.pop_front();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BookLeadDropEntry {
    ts_us: Timestamp,
    remaining_drop: Decimal,
    remaining_ahead_deducted: Decimal,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct BookLeadReconcile {
    pub matched_qty: Decimal,
    pub undo_ahead_qty: Decimal,
}

/// Per-order bounded FIFO window of recent L2 level drops for venues where book updates
/// can lead public trade prints (`book_lead_us > 0`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct BookLeadDropRing {
    entries: VecDeque<BookLeadDropEntry>,
}

impl BookLeadDropRing {
    pub(super) fn record(
        &mut self,
        ts_us: Timestamp,
        drop_qty: Decimal,
        ahead_deducted: Decimal,
        book_lead_us: u64,
    ) {
        if book_lead_us == 0 || drop_qty <= Decimal::ZERO {
            return;
        }
        self.prune_expired(ts_us, book_lead_us);
        if self.entries.len() >= MAX_BOOK_LEAD_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(BookLeadDropEntry {
            ts_us,
            remaining_drop: drop_qty.normalize(),
            remaining_ahead_deducted: ahead_deducted.max(Decimal::ZERO).normalize(),
        });
    }

    /// Reconcile an incoming trade against unexpired leading book drops, returning both the
    /// matched drop volume and the exact prior cancel-ahead deduction to undo.
    pub(super) fn reconcile_trade(
        &mut self,
        ts_us: Timestamp,
        trade_qty: Decimal,
        book_lead_us: u64,
    ) -> BookLeadReconcile {
        if book_lead_us == 0 || trade_qty <= Decimal::ZERO {
            return BookLeadReconcile::default();
        }
        self.prune_expired(ts_us, book_lead_us);
        let mut remaining = trade_qty;
        let mut out = BookLeadReconcile::default();
        while remaining > Decimal::ZERO {
            let Some(front) = self.entries.front_mut() else {
                break;
            };
            if front.remaining_drop <= remaining {
                out.matched_qty += front.remaining_drop;
                out.undo_ahead_qty += front.remaining_ahead_deducted;
                remaining -= front.remaining_drop;
                self.entries.pop_front();
            } else {
                let proportional_undo = (front.remaining_ahead_deducted * remaining
                    / front.remaining_drop)
                    .round_dp_with_strategy(12, RoundingStrategy::ToZero)
                    .min(front.remaining_ahead_deducted);
                out.matched_qty += remaining;
                out.undo_ahead_qty += proportional_undo;
                front.remaining_drop = (front.remaining_drop - remaining).normalize();
                front.remaining_ahead_deducted =
                    (front.remaining_ahead_deducted - proportional_undo).normalize();
                remaining = Decimal::ZERO;
            }
        }
        out.matched_qty = out.matched_qty.normalize();
        out.undo_ahead_qty = out.undo_ahead_qty.normalize();
        out
    }

    fn prune_expired(&mut self, now_us: Timestamp, book_lead_us: u64) {
        while self
            .entries
            .front()
            .is_some_and(|e| now_us.saturating_sub(e.ts_us) > book_lead_us)
        {
            self.entries.pop_front();
        }
    }
}

/// Quantize a positive L2 queue partial fill against `qty_step` and `min_notional_usd`,
/// snapping residual dust to a full fill when the post-fill remainder would be untradeable.
pub(super) fn quantize_l2_fill_qty(
    available_qty: Decimal,
    remaining_qty: Decimal,
    limit_px: Price,
    qty_step: Option<Decimal>,
    min_notional_usd: Decimal,
) -> Decimal {
    if available_qty <= Decimal::ZERO
        || remaining_qty <= Decimal::ZERO
        || limit_px.0 <= Decimal::ZERO
    {
        return Decimal::ZERO;
    }
    let step = qty_step.filter(|s| *s > Decimal::ZERO);
    let mut delta = if available_qty >= remaining_qty {
        remaining_qty
    } else if let Some(s) = step {
        ((available_qty / s).floor() * s).min(remaining_qty)
    } else {
        available_qty
            .round_dp_with_strategy(8, RoundingStrategy::ToZero)
            .min(remaining_qty)
    };
    if delta <= Decimal::ZERO {
        return Decimal::ZERO;
    }

    let min_notional = min_notional_usd.max(Decimal::ZERO);
    let remaining_after = remaining_qty - delta;
    let snap_to_full = remaining_after > Decimal::ZERO
        && (step.is_some_and(|s| remaining_after < s)
            || (min_notional > Decimal::ZERO && remaining_after * limit_px.0 < min_notional));
    if snap_to_full {
        delta = remaining_qty;
    }

    if delta < remaining_qty && min_notional > Decimal::ZERO && delta * limit_px.0 < min_notional {
        return Decimal::ZERO;
    }
    delta.normalize()
}
