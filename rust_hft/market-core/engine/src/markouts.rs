//! Clean-room deterministic multi-horizon `[0, 1, 2, 4, 8, 16]s` net-of-fee unbiased
//! fill markout cohort tracker.
//!
//! Strictly deterministic event-time evaluation: never calls `SystemTime::now()` or
//! `Instant::now()`. Own-order-excluded Top-16 microprice calculation lives in
//! `markouts_microprice.rs` and bounded state helpers live in `markouts_state.rs`.

#![forbid(unsafe_code)]

use crate::aggregation::TopNSnapshot;
use crate::markouts_history::{
    backfill_late_fill_horizons, BackfillOutcome, MarkoutMicropriceHistory,
};
use crate::markouts_state::{
    LazyMicroprice, MarkoutAccumulator, MaturedFillFeeRing, PendingMarkoutFill,
};
use hft_core::{OrderId, Symbol, Timestamp, VenueId, VenueSymbol};
use ports::LedgerReadView;
use rust_decimal::Decimal;
use std::collections::VecDeque;

pub use crate::markouts_microprice::{
    compute_own_order_excluded_bbo, compute_own_order_excluded_bbo_from_levels,
    compute_own_order_excluded_microprice, compute_own_order_excluded_microprice_from_levels,
    format_markout_bps, MarkoutTop16Book, MARKOUT_HORIZONS_US, MARKOUT_HORIZON_COUNT,
    MARKOUT_TOP_LEVELS, MAX_PENDING_MARKOUT_FILLS, STALE_MARKOUT_EXPIRY_US,
};
pub use crate::markouts_state::{
    FillMarkoutSnapshot, MarkoutBookSample, MarkoutFillInput, MaturedFillMarkout,
    MARKOUT_BOOK_HISTORY_CAP, MAX_MATURED_MARKOUT_RECORDS,
};

/// Bounded queue capacity for out-of-order `FeeCharged` events arriving ahead of `Fill`.
const MAX_ORPHAN_MARKOUT_FEES: usize = 256;

/// Bounded, deterministic, unbiased multi-horizon fill markout cohort tracker.
///
/// Only fully matured fills (all 6 horizons `[0, 1, 2, 4, 8, 16]s` populated) are
/// committed to the cumulative and rolling-window cohorts so partial cohorts never skew
/// early vs late horizons. Late `FeeCharged` events arriving after 16s maturation amend
/// committed net-of-fee sums via a bounded `1,024`-entry correlation ring.
#[derive(Debug)]
pub struct FillMarkoutTracker {
    pending: VecDeque<PendingMarkoutFill>,
    orphan_fees: VecDeque<(OrderId, String, Decimal)>,
    matured_fees: MaturedFillFeeRing,
    book_history: MarkoutMicropriceHistory,
    earliest_due_ts_us: Timestamp,
    earliest_stale_ts_us: Timestamp,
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
            matured_fees: MaturedFillFeeRing::default(),
            book_history: MarkoutMicropriceHistory::default(),
            earliest_due_ts_us: Timestamp::MAX,
            earliest_stale_ts_us: Timestamp::MAX,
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

    #[cfg(test)]
    pub(crate) fn matured_fee_records_len(&self) -> usize {
        self.matured_fees.len()
    }

    /// Records a timestamped own-order-excluded Top-16 microprice sample for event-time `h0` lookup.
    #[inline]
    pub fn record_book_microprice(
        &mut self,
        key: &VenueSymbol,
        ts_us: Timestamp,
        microprice: Option<Decimal>,
    ) {
        self.book_history
            .record(key, ts_us, LazyMicroprice::from_option(microprice));
    }

    /// Records a deferred BBO sample without running 128-bit `Decimal` division until read.
    #[inline]
    pub(crate) fn record_book_microprice_lazy(
        &mut self,
        key: &VenueSymbol,
        ts_us: Timestamp,
        microprice: LazyMicroprice,
    ) {
        self.book_history.record(key, ts_us, microprice);
    }

    /// Returns the most recently recorded book sample for `key`, if any.
    #[inline]
    pub fn latest_book_sample(&self, key: &VenueSymbol) -> Option<MarkoutBookSample> {
        self.book_history.latest(key)
    }

    /// Returns the timestamp of the most recently recorded book sample without computing microprice.
    #[inline]
    pub(crate) fn latest_book_sample_ts(&self, key: &VenueSymbol) -> Option<Timestamp> {
        self.book_history.latest_ts_us(key)
    }

    /// Looks up the freshest recorded book sample with `ts_us <= fill_ts_us` within 60s.
    #[inline]
    pub fn lookup_historical_microprice(
        &self,
        key: &VenueSymbol,
        fill_ts_us: Timestamp,
    ) -> Option<MarkoutBookSample> {
        self.book_history.lookup_at_or_before(key, fill_ts_us)
    }

    /// Records a `None` invalidation tombstone for `key` on disconnect / gap / crossed quote.
    #[inline]
    pub fn invalidate_book_key(&mut self, key: &VenueSymbol, ts_us: Option<Timestamp>) {
        self.book_history.invalidate_key(key, ts_us);
    }

    /// Records a `None` invalidation tombstone for tracked symbols matching `(venue, symbol)`.
    #[inline]
    pub fn invalidate_book_scope(
        &mut self,
        venue: Option<VenueId>,
        symbol: Option<&Symbol>,
        ts_us: Option<Timestamp>,
    ) {
        self.book_history.invalidate_scope(venue, symbol, ts_us);
    }

    /// Admits a confirmed fill at `input.fill_ts_us` using a precomputed own-order-excluded
    /// Top-16 microprice (`None` fails closed without fabricating `0`).
    pub fn on_fill_with_microprice(
        &mut self,
        input: MarkoutFillInput,
        h0_microprice: Option<Decimal>,
    ) -> bool {
        let mut ignored = Vec::new();
        self.admit_fill_inner(input, h0_microprice, false, None, &mut ignored)
            .0
    }

    /// Like [`Self::on_fill_with_microprice`], also backfilling already-due historical horizons
    /// (`h1..=h5`) from `book_history` strictly before `defer_ts_us` (failing closed on any
    /// invalidated gap). Returns `(admitted, matured_immediately)`.
    pub(crate) fn on_fill_with_backfill(
        &mut self,
        input: MarkoutFillInput,
        h0_microprice: Option<Decimal>,
        defer_ts_us: Option<Timestamp>,
        matured_out: &mut Vec<MaturedFillMarkout>,
    ) -> (bool, bool) {
        self.admit_fill_inner(input, h0_microprice, true, defer_ts_us, matured_out)
    }

    fn admit_fill_inner(
        &mut self,
        input: MarkoutFillInput,
        h0_microprice: Option<Decimal>,
        backfill: bool,
        defer_ts_us: Option<Timestamp>,
        matured_out: &mut Vec<MaturedFillMarkout>,
    ) -> (bool, bool) {
        let Some(mut record) =
            PendingMarkoutFill::from_admitted(input, h0_microprice, &mut self.orphan_fees)
        else {
            self.unmeasurable_h0_count = self.unmeasurable_h0_count.saturating_add(1);
            return (false, false);
        };

        if backfill {
            match backfill_late_fill_horizons(&mut record, &self.book_history, defer_ts_us) {
                BackfillOutcome::Pending => {}
                BackfillOutcome::FailedClosed => {
                    self.unmeasurable_h0_count = self.unmeasurable_h0_count.saturating_add(1);
                    return (false, false);
                }
                BackfillOutcome::Matured(matured_ts_us) => {
                    let matured = record.finalize_matured(matured_ts_us);
                    self.cumulative.record(&matured.net_bps);
                    self.window.record(&matured.net_bps);
                    self.matured_fees.record_matured(
                        record.order_id,
                        record.fill_id,
                        record.notional,
                        record.fee_quote,
                        record.fee_bps,
                    );
                    matured_out.push(matured);
                    return (true, true);
                }
            }
        }

        let due_ts = record.next_due_ts_us();
        let stale_ts = record.stale_at_ts_us();

        let evicted = if self.pending.len() >= MAX_PENDING_MARKOUT_FILLS {
            self.pending.pop_front();
            self.overflow_evicted_count = self.overflow_evicted_count.saturating_add(1);
            true
        } else {
            false
        };
        self.pending.push_back(record);
        if evicted {
            self.recompute_earliest_bounds();
        } else {
            self.earliest_due_ts_us = self.earliest_due_ts_us.min(due_ts);
            self.earliest_stale_ts_us = self.earliest_stale_ts_us.min(stale_ts);
        }
        (true, false)
    }

    /// Admits a confirmed fill at `input.fill_ts_us`, evaluating `h0s` immediately from
    /// the own-order-excluded Top-16 microprice. Returns `false` if unmeasurable (fail-closed).
    pub fn on_fill(
        &mut self,
        input: MarkoutFillInput,
        snapshot: Option<&TopNSnapshot>,
        ledger: &dyn LedgerReadView,
    ) -> bool {
        let h0_micro = snapshot
            .and_then(|snap| compute_own_order_excluded_microprice(input.venue, snap, ledger));
        self.on_fill_with_microprice(input, h0_micro)
    }

    /// Attaches a confirmed quote-currency fee (or negative maker rebate) to a pending fill
    /// or an already-matured fill. Returns `true` if attributed immediately.
    pub fn on_fee_charged(
        &mut self,
        order_id: &OrderId,
        fill_id: &str,
        fee_quote: Decimal,
    ) -> bool {
        self.on_fee_charged_detailed(order_id, fill_id, fee_quote).0
    }

    /// Like [`Self::on_fee_charged`], returning `(matched, matured_adjusted)` so callers know
    /// when committed cumulative markout telemetry must be republished.
    pub(crate) fn on_fee_charged_detailed(
        &mut self,
        order_id: &OrderId,
        fill_id: &str,
        fee_quote: Decimal,
    ) -> (bool, bool) {
        if fill_id.is_empty() {
            return (false, false);
        }
        for fill in self.pending.iter_mut().rev() {
            if &fill.order_id == order_id && fill.fill_id == fill_id {
                fill.apply_fee_delta(fee_quote);
                return (true, false);
            }
        }
        if let Some((delta_fee_bps, in_current_window)) = self
            .matured_fees
            .apply_late_fee(order_id, fill_id, fee_quote)
        {
            if !delta_fee_bps.is_zero() {
                let net_delta = -delta_fee_bps;
                self.cumulative.adjust_all_horizons(net_delta);
                if in_current_window {
                    self.window.adjust_all_horizons(net_delta);
                }
                return (true, true);
            }
            return (true, false);
        }
        if self.orphan_fees.len() >= MAX_ORPHAN_MARKOUT_FEES {
            self.orphan_fees.pop_front();
        }
        self.orphan_fees
            .push_back((order_id.clone(), fill_id.to_string(), fee_quote));
        (false, false)
    }

    /// Advances due horizons for pending fills matching `(venue, symbol)` at `now_us` using
    /// a lazy Top-16 microprice resolver.
    pub fn on_book_microprice<M>(
        &mut self,
        venue: VenueId,
        symbol: &Symbol,
        now_us: Timestamp,
        mut resolve_micro: M,
        matured_out: &mut Vec<MaturedFillMarkout>,
    ) -> usize
    where
        M: FnMut() -> Option<Decimal>,
    {
        if self.pending.is_empty() || now_us < self.earliest_due_ts_us {
            return 0;
        }
        let mut cached_micro: Option<Option<Decimal>> = None;
        self.advance_pending(
            now_us,
            |fill| fill.venue == venue && &fill.symbol == symbol,
            |_| *cached_micro.get_or_insert_with(&mut resolve_micro),
            matured_out,
        )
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
        self.on_book_microprice(
            venue,
            &snapshot.symbol,
            now_us,
            || compute_own_order_excluded_microprice(venue, snapshot, ledger),
            matured_out,
        )
    }

    /// Deterministic clock/heartbeat step evaluating due pending fills across all symbols
    /// via a custom microprice resolver (e.g. reading full Top-16 `CanonicalDepthBook`).
    pub fn on_clock_step_microprices<M>(
        &mut self,
        now_us: Timestamp,
        mut resolve_micro: M,
        matured_out: &mut Vec<MaturedFillMarkout>,
    ) -> usize
    where
        M: FnMut(VenueId, &Symbol) -> Option<Decimal>,
    {
        if self.pending.is_empty() || now_us < self.earliest_due_ts_us {
            return 0;
        }
        self.advance_pending(
            now_us,
            |_| true,
            |fill| resolve_micro(fill.venue, &fill.symbol),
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
        self.on_clock_step_microprices(
            now_us,
            |venue, symbol| {
                book_lookup(venue, symbol)
                    .and_then(|snap| compute_own_order_excluded_microprice(venue, snap, ledger))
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
        let mut next_stale = Timestamp::MAX;
        let Self {
            pending,
            matured_fees,
            cumulative,
            window,
            dropped_stale_count,
            ..
        } = self;

        pending.retain_mut(|fill| {
            if !matches_scope(fill) {
                next_earliest = next_earliest.min(fill.next_due_ts_us());
                next_stale = next_stale.min(fill.stale_at_ts_us());
                return true;
            }
            if now_us > fill.stale_at_ts_us() {
                *dropped_stale_count = dropped_stale_count.saturating_add(1);
                return false;
            }
            let due_ts = fill.next_due_ts_us();
            if now_us < due_ts {
                next_earliest = next_earliest.min(due_ts);
                next_stale = next_stale.min(fill.stale_at_ts_us());
                return true;
            }
            let Some(mark_px) = resolve_micro(fill) else {
                next_earliest = next_earliest.min(due_ts);
                next_stale = next_stale.min(fill.stale_at_ts_us());
                return true;
            };
            if fill.sample_due_horizons(mark_px, now_us) {
                let matured = fill.finalize_matured(now_us);
                cumulative.record(&matured.net_bps);
                window.record(&matured.net_bps);
                matured_fees.record_matured(
                    fill.order_id.clone(),
                    fill.fill_id.clone(),
                    fill.notional,
                    fill.fee_quote,
                    fill.fee_bps,
                );
                matured_out.push(matured);
                matured_count += 1;
                false
            } else {
                next_earliest = next_earliest.min(fill.next_due_ts_us());
                next_stale = next_stale.min(fill.stale_at_ts_us());
                true
            }
        });

        self.earliest_due_ts_us = next_earliest;
        self.earliest_stale_ts_us = next_stale;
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
        if self.pending.is_empty() || now_us <= self.earliest_stale_ts_us {
            return 0;
        }
        let mut dropped = 0usize;
        let mut next_earliest = Timestamp::MAX;
        let mut next_stale = Timestamp::MAX;
        let Self {
            pending,
            dropped_stale_count,
            ..
        } = self;

        pending.retain(|fill| {
            if predicate(fill) && now_us > fill.stale_at_ts_us() {
                *dropped_stale_count = dropped_stale_count.saturating_add(1);
                dropped += 1;
                false
            } else {
                next_earliest = next_earliest.min(fill.next_due_ts_us());
                next_stale = next_stale.min(fill.stale_at_ts_us());
                true
            }
        });
        self.earliest_due_ts_us = next_earliest;
        self.earliest_stale_ts_us = next_stale;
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
        self.matured_fees.on_window_drained();
        snapshot
    }

    fn recompute_earliest_bounds(&mut self) {
        let mut due = Timestamp::MAX;
        let mut stale = Timestamp::MAX;
        for fill in &self.pending {
            due = due.min(fill.next_due_ts_us());
            stale = stale.min(fill.stale_at_ts_us());
        }
        self.earliest_due_ts_us = due;
        self.earliest_stale_ts_us = stale;
    }
}
