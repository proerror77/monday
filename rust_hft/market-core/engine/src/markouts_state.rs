//! Bounded state types and helpers for [`crate::markouts::FillMarkoutTracker`]:
//! - Public input/output markout record types (`MarkoutFillInput`, `MaturedFillMarkout`,
//!   `FillMarkoutSnapshot`).
//! - Fixed-size per-`(VenueId, Symbol)` microprice history ring for event-time `h0` selection.
//! - Bounded matured-fill fee correlation ring for late `ExecutionEvent::FeeCharged` adjustments.
//! - Exact `Decimal` horizon accumulator and pending fill state machine.

#![forbid(unsafe_code)]

use crate::markouts_microprice::{
    compute_fee_bps, compute_gross_markout_bps, format_markout_bps, microprice_from_bbo,
    normalize_nonzero, MARKOUT_HORIZONS_US, MARKOUT_HORIZON_COUNT, STALE_MARKOUT_EXPIRY_US,
};
use hft_core::{OrderId, Price, Quantity, Side, Symbol, Timestamp, VenueId, VenueSymbol};
use rust_decimal::Decimal;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Fixed capacity of the per-`(VenueId, Symbol)` event-time microprice history ring.
pub const MARKOUT_BOOK_HISTORY_CAP: usize = 16;

/// Bounded retention capacity for matured fill fee correlation after 16s maturation.
pub const MAX_MATURED_MARKOUT_RECORDS: usize = 1_024;

/// Confirmed fill input admitted into [`crate::markouts::FillMarkoutTracker`].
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
pub(crate) struct PendingMarkoutFill {
    pub(crate) order_id: OrderId,
    pub(crate) fill_id: String,
    pub(crate) venue: VenueId,
    pub(crate) symbol: Symbol,
    pub(crate) side: Side,
    pub(crate) fill_price: Price,
    pub(crate) fill_qty: Quantity,
    pub(crate) notional: Decimal,
    pub(crate) fee_quote: Decimal,
    pub(crate) fee_bps: Decimal,
    pub(crate) fill_ts_us: Timestamp,
    pub(crate) gross_bps: [Decimal; MARKOUT_HORIZON_COUNT],
    pub(crate) next_horizon_idx: usize,
}

impl PendingMarkoutFill {
    #[inline]
    pub(crate) fn next_due_ts_us(&self) -> Timestamp {
        if self.next_horizon_idx < MARKOUT_HORIZON_COUNT {
            self.fill_ts_us
                .saturating_add(MARKOUT_HORIZONS_US[self.next_horizon_idx])
        } else {
            Timestamp::MAX
        }
    }

    #[inline]
    pub(crate) fn stale_at_ts_us(&self) -> Timestamp {
        self.fill_ts_us.saturating_add(STALE_MARKOUT_EXPIRY_US)
    }

    pub(crate) fn apply_fee_delta(&mut self, fee_delta: Decimal) {
        if let Some(next_fee) = self.fee_quote.checked_add(fee_delta) {
            if let Some(next_bps) = compute_fee_bps(next_fee, self.notional) {
                self.fee_quote = next_fee;
                self.fee_bps = next_bps;
            }
        }
    }

    pub(crate) fn sample_due_horizons(&mut self, mark_px: Decimal, now_us: Timestamp) -> bool {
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

    pub(crate) fn finalize_matured(&self, matured_ts_us: Timestamp) -> MaturedFillMarkout {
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
pub(crate) struct MarkoutAccumulator {
    sum_bps: [Decimal; MARKOUT_HORIZON_COUNT],
    pub(crate) sample_count: u64,
}

impl MarkoutAccumulator {
    pub(crate) fn record(&mut self, net_bps: &[Decimal; MARKOUT_HORIZON_COUNT]) {
        for (acc, &val) in self.sum_bps.iter_mut().zip(net_bps) {
            *acc = acc.checked_add(val).unwrap_or(*acc);
        }
        self.sample_count = self.sample_count.saturating_add(1);
    }

    pub(crate) fn adjust_all_horizons(&mut self, net_delta_bps: Decimal) {
        if self.sample_count == 0 || net_delta_bps.is_zero() {
            return;
        }
        for acc in &mut self.sum_bps {
            *acc = acc.checked_add(net_delta_bps).unwrap_or(*acc);
        }
    }

    pub(crate) fn mean_decimals(&self) -> Option<([Decimal; MARKOUT_HORIZON_COUNT], u64)> {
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

    pub(crate) fn snapshot(&self) -> Option<FillMarkoutSnapshot> {
        let (means, sample_count) = self.mean_decimals()?;
        Some(FillMarkoutSnapshot::from_means(means, sample_count))
    }

    pub(crate) fn reset(&mut self) {
        self.sum_bps = [Decimal::ZERO; MARKOUT_HORIZON_COUNT];
        self.sample_count = 0;
    }
}

/// Deferred microprice representation so the hot market-data path avoids 128-bit
/// `Decimal` division until a confirmed fill or due markout horizon actually reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LazyMicroprice {
    #[default]
    Unavailable,
    Bbo {
        bid_price: Price,
        bid_qty: Quantity,
        ask_price: Price,
        ask_qty: Quantity,
    },
    Resolved(Decimal),
}

impl LazyMicroprice {
    #[inline]
    pub(crate) fn from_option(value: Option<Decimal>) -> Self {
        match value {
            Some(v) => Self::Resolved(v),
            None => Self::Unavailable,
        }
    }

    #[inline]
    pub(crate) fn from_bbo(bbo: Option<(Price, Quantity, Price, Quantity)>) -> Self {
        match bbo {
            Some((bid_price, bid_qty, ask_price, ask_qty)) => Self::Bbo {
                bid_price,
                bid_qty,
                ask_price,
                ask_qty,
            },
            None => Self::Unavailable,
        }
    }

    #[inline]
    pub(crate) fn resolve(self) -> Option<Decimal> {
        match self {
            Self::Unavailable => None,
            Self::Bbo {
                bid_price,
                bid_qty,
                ask_price,
                ask_qty,
            } => microprice_from_bbo(bid_price, bid_qty, ask_price, ask_qty),
            Self::Resolved(val) => Some(val),
        }
    }
}

/// One timestamped own-order-excluded Top-16 microprice sample recorded on a real book event.
/// `microprice == None` records an invalid/crossed/synthetic/exhausted state at `ts_us`
/// so historical lookups fail closed rather than falling back to an older pre-fault sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MarkoutBookSample {
    pub ts_us: Timestamp,
    pub microprice: Option<Decimal>,
}

#[derive(Debug, Clone, Copy, Default)]
struct LazyBookEntry {
    ts_us: Timestamp,
    microprice: LazyMicroprice,
}

impl LazyBookEntry {
    #[inline]
    fn to_sample(self) -> MarkoutBookSample {
        MarkoutBookSample {
            ts_us: self.ts_us,
            microprice: self.microprice.resolve(),
        }
    }
}

#[derive(Debug, Clone)]
struct SymbolBookHistory {
    entries: [LazyBookEntry; MARKOUT_BOOK_HISTORY_CAP],
    len: usize,
    next_write: usize,
}

impl Default for SymbolBookHistory {
    fn default() -> Self {
        Self {
            entries: [LazyBookEntry::default(); MARKOUT_BOOK_HISTORY_CAP],
            len: 0,
            next_write: 0,
        }
    }
}

impl SymbolBookHistory {
    #[inline]
    fn latest(&self) -> Option<MarkoutBookSample> {
        if self.len == 0 {
            return None;
        }
        let idx = (self.next_write + MARKOUT_BOOK_HISTORY_CAP - 1) % MARKOUT_BOOK_HISTORY_CAP;
        Some(self.entries[idx].to_sample())
    }

    #[inline]
    fn latest_ts_us(&self) -> Option<Timestamp> {
        if self.len == 0 {
            return None;
        }
        let idx = (self.next_write + MARKOUT_BOOK_HISTORY_CAP - 1) % MARKOUT_BOOK_HISTORY_CAP;
        Some(self.entries[idx].ts_us)
    }

    #[inline]
    fn push(&mut self, ts_us: Timestamp, microprice: LazyMicroprice) {
        if self.len > 0 {
            let last_idx =
                (self.next_write + MARKOUT_BOOK_HISTORY_CAP - 1) % MARKOUT_BOOK_HISTORY_CAP;
            if self.entries[last_idx].ts_us == ts_us {
                self.entries[last_idx].microprice = microprice;
                return;
            }
        }
        self.entries[self.next_write] = LazyBookEntry { ts_us, microprice };
        self.next_write = (self.next_write + 1) % MARKOUT_BOOK_HISTORY_CAP;
        if self.len < MARKOUT_BOOK_HISTORY_CAP {
            self.len += 1;
        }
    }

    /// Finds the freshest recorded sample with `sample.ts_us <= fill_ts_us` within the
    /// 60s staleness window (`STALE_MARKOUT_EXPIRY_US`). Never returns a future sample.
    #[inline]
    fn lookup_at_or_before(&self, fill_ts_us: Timestamp) -> Option<MarkoutBookSample> {
        if self.len == 0 {
            return None;
        }
        let mut best: Option<LazyBookEntry> = None;
        let mut idx = (self.next_write + MARKOUT_BOOK_HISTORY_CAP - 1) % MARKOUT_BOOK_HISTORY_CAP;
        for _ in 0..self.len {
            let entry = self.entries[idx];
            if entry.ts_us <= fill_ts_us {
                let replace = match best {
                    None => true,
                    Some(prev) => entry.ts_us > prev.ts_us,
                };
                if replace {
                    best = Some(entry);
                }
            }
            idx = (idx + MARKOUT_BOOK_HISTORY_CAP - 1) % MARKOUT_BOOK_HISTORY_CAP;
        }
        best.filter(|sample| fill_ts_us.saturating_sub(sample.ts_us) <= STALE_MARKOUT_EXPIRY_US)
            .map(LazyBookEntry::to_sample)
    }
}

/// Zero-allocation-after-warmup per-symbol event-time microprice ring table.
#[derive(Debug, Default)]
pub(crate) struct MarkoutMicropriceHistory {
    by_symbol: FxHashMap<VenueSymbol, SymbolBookHistory>,
}

impl MarkoutMicropriceHistory {
    #[inline]
    pub(crate) fn record(
        &mut self,
        key: &VenueSymbol,
        ts_us: Timestamp,
        microprice: LazyMicroprice,
    ) {
        if let Some(ring) = self.by_symbol.get_mut(key) {
            ring.push(ts_us, microprice);
            return;
        }
        let mut ring = SymbolBookHistory::default();
        ring.push(ts_us, microprice);
        self.by_symbol.insert(key.clone(), ring);
    }

    #[inline]
    pub(crate) fn latest(&self, key: &VenueSymbol) -> Option<MarkoutBookSample> {
        self.by_symbol.get(key).and_then(SymbolBookHistory::latest)
    }

    #[inline]
    pub(crate) fn latest_ts_us(&self, key: &VenueSymbol) -> Option<Timestamp> {
        self.by_symbol
            .get(key)
            .and_then(SymbolBookHistory::latest_ts_us)
    }

    #[inline]
    pub(crate) fn lookup_at_or_before(
        &self,
        key: &VenueSymbol,
        fill_ts_us: Timestamp,
    ) -> Option<MarkoutBookSample> {
        self.by_symbol
            .get(key)
            .and_then(|ring| ring.lookup_at_or_before(fill_ts_us))
    }
}

/// Correlation record retained for an already-matured fill so late `FeeCharged` events
/// arriving past 16s cleanly update all 6 net-of-fee horizons.
#[derive(Debug, Clone)]
struct MaturedFillFeeState {
    order_id: OrderId,
    fill_id: String,
    notional: Decimal,
    applied_fee_quote: Decimal,
    applied_fee_bps: Decimal,
    in_current_window: bool,
}

/// Bounded ring retaining recent matured fills for late fee attribution.
#[derive(Debug, Default)]
pub(crate) struct MaturedFillFeeRing {
    records: VecDeque<MaturedFillFeeState>,
}

impl MaturedFillFeeRing {
    pub(crate) fn record_matured(
        &mut self,
        order_id: OrderId,
        fill_id: String,
        notional: Decimal,
        applied_fee_quote: Decimal,
        applied_fee_bps: Decimal,
    ) {
        if fill_id.is_empty() || notional <= Decimal::ZERO {
            return;
        }
        if self.records.len() >= MAX_MATURED_MARKOUT_RECORDS {
            self.records.pop_front();
        }
        self.records.push_back(MaturedFillFeeState {
            order_id,
            fill_id,
            notional,
            applied_fee_quote,
            applied_fee_bps,
            in_current_window: true,
        });
    }

    /// Applies a late quote-currency fee delta to a matching matured fill.
    /// Returns `Some((delta_fee_bps, in_current_window))` where `delta_fee_bps` is the
    /// exact difference `new_fee_bps - prev_fee_bps` to subtract from all 6 net-of-fee horizons.
    pub(crate) fn apply_late_fee(
        &mut self,
        order_id: &OrderId,
        fill_id: &str,
        fee_delta_quote: Decimal,
    ) -> Option<(Decimal, bool)> {
        if fill_id.is_empty() {
            return None;
        }
        for rec in self.records.iter_mut().rev() {
            if &rec.order_id == order_id && rec.fill_id == fill_id {
                let next_fee_quote = rec.applied_fee_quote.checked_add(fee_delta_quote)?;
                let next_fee_bps = compute_fee_bps(next_fee_quote, rec.notional)?;
                let delta_fee_bps = next_fee_bps.checked_sub(rec.applied_fee_bps)?;
                rec.applied_fee_quote = next_fee_quote;
                rec.applied_fee_bps = next_fee_bps;
                return Some((delta_fee_bps, rec.in_current_window));
            }
        }
        None
    }

    /// Clears rolling-window membership flags when `drain_window_snapshot()` rotates windows.
    pub(crate) fn on_window_drained(&mut self) {
        for rec in &mut self.records {
            rec.in_current_window = false;
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.records.len()
    }
}
