//! Clean-room deterministic multi-horizon `[0, 1, 2, 4, 8, 16]s` net-of-fee unbiased
//! fill markout cohort tracker.
//!
//! Strictly deterministic event-time evaluation: never calls `SystemTime::now()` or
//! `Instant::now()`. Own-order-excluded Top-16 microprice calculation lives in
//! `markouts_microprice.rs` and is re-exported here.

#![forbid(unsafe_code)]

use crate::aggregation::TopNSnapshot;
use crate::markouts_microprice::{compute_fee_bps, compute_gross_markout_bps, normalize_nonzero};
use hft_core::{OrderId, Price, Quantity, Side, Symbol, Timestamp, VenueId};
use ports::LedgerReadView;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub use crate::markouts_microprice::{
    compute_own_order_excluded_bbo, compute_own_order_excluded_microprice, format_markout_bps,
    MARKOUT_HORIZONS_US, MARKOUT_HORIZON_COUNT, MARKOUT_TOP_LEVELS, MAX_PENDING_MARKOUT_FILLS,
    STALE_MARKOUT_EXPIRY_US,
};

/// Bounded queue capacity for out-of-order `FeeCharged` events arriving ahead of `Fill`.
const MAX_ORPHAN_MARKOUT_FEES: usize = 256;

/// Confirmed fill input admitted into [`FillMarkoutTracker`].
#[derive(Debug, Clone)]
pub struct MarkoutFillInput {
    pub order_id: OrderId,
    pub fill_id: String,
    pub venue: VenueId,
    pub symbol: Symbol,
    pub side: Side,
    pub fill_price: Price,
    pub fill_qty: Quantity,
    /// Fee in quote currency (positive = fee paid; negative = maker rebate).
    pub fee_quote: Decimal,
    pub fill_ts_us: Timestamp,
}

/// One fully matured fill across all 6 `[0, 1, 2, 4, 8, 16]s` net-of-fee markout horizons.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaturedFillMarkout {
    pub order_id: String,
    pub fill_id: String,
    pub venue: String,
    pub symbol: String,
    pub side: String,
    pub fill_ts_us: Timestamp,
    pub matured_ts_us: Timestamp,
    pub fill_price: String,
    pub fill_qty: String,
    pub fee_bps: String,
    pub net_bps: [Decimal; MARKOUT_HORIZON_COUNT],
}

/// Mean matured fill markout horizon vector matching `#/$defs/fillMarkoutsBps`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillMarkoutSnapshot {
    pub h0s: String,
    pub h1s: String,
    pub h2s: String,
    pub h4s: String,
    pub h8s: String,
    pub h16s: String,
    pub sample_count: u64,
}

impl FillMarkoutSnapshot {
    /// Formats an exact 6-horizon mean array and positive `sample_count` into canonical strings.
    pub fn from_means(means: [Decimal; MARKOUT_HORIZON_COUNT], sample_count: u64) -> Self {
        Self {
            h0s: format_markout_bps(means[0]),
            h1s: format_markout_bps(means[1]),
            h2s: format_markout_bps(means[2]),
            h4s: format_markout_bps(means[3]),
            h8s: format_markout_bps(means[4]),
            h16s: format_markout_bps(means[5]),
            sample_count,
        }
    }
}

#[derive(Debug, Clone)]
struct PendingMarkoutFill {
    order_id: OrderId,
    fill_id: String,
    venue: VenueId,
    symbol: Symbol,
    side: Side,
    fill_price: Price,
    fill_qty: Quantity,
    notional: Decimal,
    fee_quote: Decimal,
    fee_bps: Decimal,
    fill_ts_us: Timestamp,
    gross_bps: [Decimal; MARKOUT_HORIZON_COUNT],
    next_horizon_idx: usize,
}

impl PendingMarkoutFill {
    #[inline]
    fn next_due_ts_us(&self) -> Timestamp {
        if self.next_horizon_idx < MARKOUT_HORIZON_COUNT {
            self.fill_ts_us
                .saturating_add(MARKOUT_HORIZONS_US[self.next_horizon_idx])
        } else {
            Timestamp::MAX
        }
    }

    fn apply_fee_delta(&mut self, fee_delta: Decimal) {
        if let Some(next_fee) = self.fee_quote.checked_add(fee_delta) {
            if let Some(next_bps) = compute_fee_bps(next_fee, self.notional) {
                self.fee_quote = next_fee;
                self.fee_bps = next_bps;
            }
        }
    }

    fn sample_due_horizons(&mut self, mark_px: Decimal, now_us: Timestamp) -> bool {
        let Some(gross_bps) = compute_gross_markout_bps(self.side, self.fill_price.0, mark_px)
        else {
            return false;
        };
        while self.next_horizon_idx < MARKOUT_HORIZON_COUNT
            && now_us
                >= self
                    .fill_ts_us
                    .saturating_add(MARKOUT_HORIZONS_US[self.next_horizon_idx])
        {
            self.gross_bps[self.next_horizon_idx] = gross_bps;
            self.next_horizon_idx += 1;
        }
        self.next_horizon_idx >= MARKOUT_HORIZON_COUNT
    }

    fn finalize_matured(&self, matured_ts_us: Timestamp) -> MaturedFillMarkout {
        let mut net_bps = [Decimal::ZERO; MARKOUT_HORIZON_COUNT];
        for (dst, &gross) in net_bps.iter_mut().zip(&self.gross_bps) {
            *dst = gross.checked_sub(self.fee_bps).unwrap_or(gross);
        }
        MaturedFillMarkout {
            order_id: self.order_id.0.clone(),
            fill_id: self.fill_id.clone(),
            venue: self.venue.as_str().to_string(),
            symbol: self.symbol.as_str().to_string(),
            side: match self.side {
                Side::Buy => "Buy".to_string(),
                Side::Sell => "Sell".to_string(),
            },
            fill_ts_us: self.fill_ts_us,
            matured_ts_us,
            fill_price: normalize_nonzero(self.fill_price.0).to_string(),
            fill_qty: normalize_nonzero(self.fill_qty.0).to_string(),
            fee_bps: format_markout_bps(self.fee_bps),
            net_bps,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct MarkoutAccumulator {
    sum_bps: [Decimal; MARKOUT_HORIZON_COUNT],
    sample_count: u64,
}

impl MarkoutAccumulator {
    fn record(&mut self, net_bps: &[Decimal; MARKOUT_HORIZON_COUNT]) {
        for (acc, &val) in self.sum_bps.iter_mut().zip(net_bps) {
            *acc = acc.checked_add(val).unwrap_or(*acc);
        }
        self.sample_count = self.sample_count.saturating_add(1);
    }

    fn mean_decimals(&self) -> Option<([Decimal; MARKOUT_HORIZON_COUNT], u64)> {
        if self.sample_count == 0 {
            return None;
        }
        let denom = Decimal::from(self.sample_count);
        let mut means = [Decimal::ZERO; MARKOUT_HORIZON_COUNT];
        for (dst, &sum) in means.iter_mut().zip(&self.sum_bps) {
            *dst = sum.checked_div(denom)?;
        }
        Some((means, self.sample_count))
    }

    fn snapshot(&self) -> Option<FillMarkoutSnapshot> {
        let (means, sample_count) = self.mean_decimals()?;
        Some(FillMarkoutSnapshot::from_means(means, sample_count))
    }

    fn reset(&mut self) {
        self.sum_bps = [Decimal::ZERO; MARKOUT_HORIZON_COUNT];
        self.sample_count = 0;
    }
}

/// Bounded, deterministic, unbiased multi-horizon fill markout cohort tracker.
///
/// Only fully matured fills (all 6 horizons `[0, 1, 2, 4, 8, 16]s` populated) are
/// committed to the cumulative and rolling-window cohorts so partial cohorts never skew
/// early vs late horizons.
#[derive(Debug)]
pub struct FillMarkoutTracker {
    pending: VecDeque<PendingMarkoutFill>,
    orphan_fees: VecDeque<(OrderId, String, Decimal)>,
    earliest_due_ts_us: Timestamp,
    cumulative: MarkoutAccumulator,
    window: MarkoutAccumulator,
    overflow_evicted_count: u64,
    dropped_stale_count: u64,
    unmeasurable_h0_count: u64,
}

impl Default for FillMarkoutTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FillMarkoutTracker {
    pub fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            orphan_fees: VecDeque::new(),
            earliest_due_ts_us: Timestamp::MAX,
            cumulative: MarkoutAccumulator::default(),
            window: MarkoutAccumulator::default(),
            overflow_evicted_count: 0,
            dropped_stale_count: 0,
            unmeasurable_h0_count: 0,
        }
    }

    /// O(1) check used on the market-event hot path to skip markout work when no fills await horizons.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    #[inline]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    #[inline]
    pub fn sample_count(&self) -> u64 {
        self.cumulative.sample_count
    }

    #[inline]
    pub fn overflow_evicted_count(&self) -> u64 {
        self.overflow_evicted_count
    }

    #[inline]
    pub fn dropped_stale_count(&self) -> u64 {
        self.dropped_stale_count
    }

    #[inline]
    pub fn unmeasurable_h0_count(&self) -> u64 {
        self.unmeasurable_h0_count
    }

    /// Admits a confirmed fill at `input.fill_ts_us`, evaluating `h0s` immediately from
    /// the own-order-excluded Top-16 microprice. Returns `false` if unmeasurable (fail-closed).
    pub fn on_fill(
        &mut self,
        input: MarkoutFillInput,
        snapshot: Option<&TopNSnapshot>,
        ledger: &dyn LedgerReadView,
    ) -> bool {
        let Some(notional) = (input.fill_price.0 > Decimal::ZERO
            && input.fill_qty.0 > Decimal::ZERO)
            .then(|| input.fill_price.0.checked_mul(input.fill_qty.0))
            .flatten()
            .filter(|n| *n > Decimal::ZERO)
        else {
            self.unmeasurable_h0_count = self.unmeasurable_h0_count.saturating_add(1);
            return false;
        };
        let Some(h0_gross) = snapshot
            .and_then(|snap| compute_own_order_excluded_microprice(input.venue, snap, ledger))
            .and_then(|mark_px| compute_gross_markout_bps(input.side, input.fill_price.0, mark_px))
        else {
            self.unmeasurable_h0_count = self.unmeasurable_h0_count.saturating_add(1);
            return false;
        };

        let mut fee_quote = input.fee_quote;
        if !self.orphan_fees.is_empty() && !input.fill_id.is_empty() {
            let mut idx = 0;
            while idx < self.orphan_fees.len() {
                if self.orphan_fees[idx].0 == input.order_id
                    && self.orphan_fees[idx].1 == input.fill_id
                {
                    let (_, _, orphan_fee) = self.orphan_fees.remove(idx).expect("checked index");
                    if let Some(sum) = fee_quote.checked_add(orphan_fee) {
                        fee_quote = sum;
                    }
                } else {
                    idx += 1;
                }
            }
        }

        let Some(fee_bps) = compute_fee_bps(fee_quote, notional) else {
            self.unmeasurable_h0_count = self.unmeasurable_h0_count.saturating_add(1);
            return false;
        };

        let mut gross_bps = [Decimal::ZERO; MARKOUT_HORIZON_COUNT];
        gross_bps[0] = h0_gross;

        let record = PendingMarkoutFill {
            order_id: input.order_id,
            fill_id: input.fill_id,
            venue: input.venue,
            symbol: input.symbol,
            side: input.side,
            fill_price: input.fill_price,
            fill_qty: input.fill_qty,
            notional,
            fee_quote,
            fee_bps,
            fill_ts_us: input.fill_ts_us,
            gross_bps,
            next_horizon_idx: 1,
        };
        let due_ts = record.next_due_ts_us();

        let evicted = if self.pending.len() >= MAX_PENDING_MARKOUT_FILLS {
            self.pending.pop_front();
            self.overflow_evicted_count = self.overflow_evicted_count.saturating_add(1);
            true
        } else {
            false
        };
        self.pending.push_back(record);
        if evicted {
            self.recompute_earliest_due();
        } else {
            self.earliest_due_ts_us = self.earliest_due_ts_us.min(due_ts);
        }
        true
    }

    /// Attaches a confirmed quote-currency fee (or negative maker rebate) to a pending fill.
    pub fn on_fee_charged(
        &mut self,
        order_id: &OrderId,
        fill_id: &str,
        fee_quote: Decimal,
    ) -> bool {
        if fill_id.is_empty() {
            return false;
        }
        for fill in self.pending.iter_mut().rev() {
            if &fill.order_id == order_id && fill.fill_id == fill_id {
                fill.apply_fee_delta(fee_quote);
                return true;
            }
        }
        if self.orphan_fees.len() >= MAX_ORPHAN_MARKOUT_FEES {
            self.orphan_fees.pop_front();
        }
        self.orphan_fees
            .push_back((order_id.clone(), fill_id.to_string(), fee_quote));
        false
    }

    /// Advances due horizons for pending fills matching `(venue, snapshot.symbol)` at `now_us`.
    /// Returns the number of newly matured fills appended to `matured_out`.
    pub fn on_book_update(
        &mut self,
        venue: VenueId,
        snapshot: &TopNSnapshot,
        ledger: &dyn LedgerReadView,
        now_us: Timestamp,
        matured_out: &mut Vec<MaturedFillMarkout>,
    ) -> usize {
        if self.pending.is_empty() || now_us < self.earliest_due_ts_us {
            return 0;
        }
        let mut cached_micro: Option<Option<Decimal>> = None;
        self.advance_pending(
            now_us,
            |fill| fill.venue == venue && fill.symbol == snapshot.symbol,
            |_| {
                *cached_micro.get_or_insert_with(|| {
                    compute_own_order_excluded_microprice(venue, snapshot, ledger)
                })
            },
            matured_out,
        )
    }

    /// Deterministic clock/heartbeat step evaluating due pending fills across all symbols.
    pub fn on_clock_step<'a, F>(
        &mut self,
        now_us: Timestamp,
        mut book_lookup: F,
        ledger: &dyn LedgerReadView,
        matured_out: &mut Vec<MaturedFillMarkout>,
    ) -> usize
    where
        F: FnMut(VenueId, &Symbol) -> Option<&'a TopNSnapshot>,
    {
        if self.pending.is_empty() || now_us < self.earliest_due_ts_us {
            return 0;
        }
        self.advance_pending(
            now_us,
            |_| true,
            |fill| {
                book_lookup(fill.venue, &fill.symbol).and_then(|snap| {
                    compute_own_order_excluded_microprice(fill.venue, snap, ledger)
                })
            },
            matured_out,
        )
    }

    fn advance_pending<P, M>(
        &mut self,
        now_us: Timestamp,
        mut matches_scope: P,
        mut resolve_micro: M,
        matured_out: &mut Vec<MaturedFillMarkout>,
    ) -> usize
    where
        P: FnMut(&PendingMarkoutFill) -> bool,
        M: FnMut(&PendingMarkoutFill) -> Option<Decimal>,
    {
        let mut matured_count = 0usize;
        let mut next_earliest = Timestamp::MAX;
        let Self {
            pending,
            cumulative,
            window,
            dropped_stale_count,
            ..
        } = self;

        pending.retain_mut(|fill| {
            if !matches_scope(fill) {
                next_earliest = next_earliest.min(fill.next_due_ts_us());
                return true;
            }
            if now_us > fill.fill_ts_us.saturating_add(STALE_MARKOUT_EXPIRY_US) {
                *dropped_stale_count = dropped_stale_count.saturating_add(1);
                return false;
            }
            let due_ts = fill.next_due_ts_us();
            if now_us < due_ts {
                next_earliest = next_earliest.min(due_ts);
                return true;
            }
            let Some(mark_px) = resolve_micro(fill) else {
                next_earliest = next_earliest.min(due_ts);
                return true;
            };
            if fill.sample_due_horizons(mark_px, now_us) {
                let matured = fill.finalize_matured(now_us);
                cumulative.record(&matured.net_bps);
                window.record(&matured.net_bps);
                matured_out.push(matured);
                matured_count += 1;
                false
            } else {
                next_earliest = next_earliest.min(fill.next_due_ts_us());
                true
            }
        });

        self.earliest_due_ts_us = next_earliest;
        matured_count
    }

    /// Drops incomplete pending fills for `(venue, symbol)` past the 60s grace window.
    pub fn expire_stale_for(
        &mut self,
        venue: VenueId,
        symbol: &Symbol,
        now_us: Timestamp,
    ) -> usize {
        self.expire_matching(now_us, |fill| fill.venue == venue && &fill.symbol == symbol)
    }

    /// Drops any incomplete pending fills across all symbols past the 60s grace window.
    pub fn expire_stale_all(&mut self, now_us: Timestamp) -> usize {
        self.expire_matching(now_us, |_| true)
    }

    fn expire_matching<P>(&mut self, now_us: Timestamp, mut predicate: P) -> usize
    where
        P: FnMut(&PendingMarkoutFill) -> bool,
    {
        if self.pending.is_empty() || now_us < self.earliest_due_ts_us {
            return 0;
        }
        let mut dropped = 0usize;
        let mut next_earliest = Timestamp::MAX;
        let Self {
            pending,
            dropped_stale_count,
            ..
        } = self;

        pending.retain(|fill| {
            if predicate(fill) && now_us > fill.fill_ts_us.saturating_add(STALE_MARKOUT_EXPIRY_US) {
                *dropped_stale_count = dropped_stale_count.saturating_add(1);
                dropped += 1;
                false
            } else {
                next_earliest = next_earliest.min(fill.next_due_ts_us());
                true
            }
        });
        self.earliest_due_ts_us = next_earliest;
        dropped
    }

    /// Cumulative session snapshot (`None` when zero fully matured fills exist).
    pub fn cumulative_snapshot(&self) -> Option<FillMarkoutSnapshot> {
        self.cumulative.snapshot()
    }

    /// Exact cumulative mean decimals and `sample_count` for atomic telemetry publication.
    pub fn cumulative_mean_decimals(&self) -> Option<([Decimal; MARKOUT_HORIZON_COUNT], u64)> {
        self.cumulative.mean_decimals()
    }

    /// Read-only snapshot of the current rollup window (`None` when `sample_count == 0`).
    pub fn window_snapshot(&self) -> Option<FillMarkoutSnapshot> {
        self.window.snapshot()
    }

    /// Captures and resets the current rollup window for periodic `ColdTelemetrySink` emission.
    pub fn drain_window_snapshot(&mut self) -> Option<FillMarkoutSnapshot> {
        let snapshot = self.window.snapshot();
        self.window.reset();
        snapshot
    }

    fn recompute_earliest_due(&mut self) {
        self.earliest_due_ts_us = self
            .pending
            .iter()
            .map(PendingMarkoutFill::next_due_ts_us)
            .min()
            .unwrap_or(Timestamp::MAX);
    }
}
