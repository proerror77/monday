//! Fixed-size per-`(VenueId, Symbol)` lazy microprice history ring and late-fill
//! horizon backfill helpers for [`crate::markouts::FillMarkoutTracker`].
//!
//! Preserves Track C's deferred [`LazyMicroprice`] storage (zero 128-bit `Decimal` division
//! on the hot market-data path) while supporting fail-closed `Disconnect` invalidation
//! tombstones and stack-allocated chronological backfill of already-due horizons.

#![forbid(unsafe_code)]

use crate::markouts_microprice::{
    compute_gross_markout_bps, MARKOUT_HORIZON_COUNT, STALE_MARKOUT_EXPIRY_US,
};
use crate::markouts_state::{
    LazyMicroprice, MarkoutBookSample, PendingMarkoutFill, MARKOUT_BOOK_HISTORY_CAP,
};
use hft_core::{Symbol, Timestamp, VenueId, VenueSymbol};
use rustc_hash::FxHashMap;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LazyBookEntry {
    pub(crate) ts_us: Timestamp,
    pub(crate) microprice: LazyMicroprice,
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

    /// Copies recorded lazy entries into a caller-provided stack buffer sorted chronologically
    /// (`oldest..=newest`), returning the count of valid entries (`<= MARKOUT_BOOK_HISTORY_CAP`).
    #[inline]
    fn copy_sorted(&self, out: &mut [LazyBookEntry; MARKOUT_BOOK_HISTORY_CAP]) -> usize {
        let n = self.len;
        if n == 0 {
            return 0;
        }
        let start = if n < MARKOUT_BOOK_HISTORY_CAP {
            0
        } else {
            self.next_write
        };
        for (i, dst) in out[..n].iter_mut().enumerate() {
            *dst = self.entries[(start + i) % MARKOUT_BOOK_HISTORY_CAP];
        }
        out[..n].sort_unstable_by_key(|s| s.ts_us);
        n
    }

    #[inline]
    fn invalidate(&mut self, ts_us: Option<Timestamp>) {
        match ts_us {
            Some(ts) => self.push(ts, LazyMicroprice::Unavailable),
            None => {
                if self.len > 0 {
                    let last_idx =
                        (self.next_write + MARKOUT_BOOK_HISTORY_CAP - 1) % MARKOUT_BOOK_HISTORY_CAP;
                    let last = self.entries[last_idx];
                    if !matches!(last.microprice, LazyMicroprice::Unavailable) {
                        self.push(last.ts_us.saturating_add(1), LazyMicroprice::Unavailable);
                    }
                }
            }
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

    /// Records an invalidation tombstone for `key` at `ts_us` (or `latest.ts_us + 1`
    /// when a raw WS disconnect carries no exchange timestamp).
    #[inline]
    pub(crate) fn invalidate_key(&mut self, key: &VenueSymbol, ts_us: Option<Timestamp>) {
        if let Some(ts) = ts_us {
            self.record(key, ts, LazyMicroprice::Unavailable);
        } else if let Some(ring) = self.by_symbol.get_mut(key) {
            ring.invalidate(None);
        }
    }

    /// Records an invalidation tombstone across tracked symbols matching `(venue, symbol)`.
    #[inline]
    pub(crate) fn invalidate_scope(
        &mut self,
        venue: Option<VenueId>,
        symbol: Option<&Symbol>,
        ts_us: Option<Timestamp>,
    ) {
        if let (Some(v), Some(sym)) = (venue, symbol) {
            let key = VenueSymbol::new(v, sym.clone());
            self.invalidate_key(&key, ts_us);
            return;
        }
        for (key, ring) in &mut self.by_symbol {
            if venue.is_none_or(|v| key.venue == v) && symbol.is_none_or(|s| &key.symbol == s) {
                ring.invalidate(ts_us);
            }
        }
    }

    #[inline]
    pub(crate) fn copy_sorted(
        &self,
        key: &VenueSymbol,
        out: &mut [LazyBookEntry; MARKOUT_BOOK_HISTORY_CAP],
    ) -> usize {
        self.by_symbol
            .get(key)
            .map_or(0, |ring| ring.copy_sorted(out))
    }
}

/// Result of backfilling already-due horizons on a late-admitted fill from `book_history`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackfillOutcome {
    Pending,
    Matured(Timestamp),
    FailedClosed,
}

/// Backfills already-due horizons (`h1..=h5`) on a late-admitted fill from chronological
/// `book_history` entries strictly before `defer_ts_us`. Fails closed if any already-due
/// horizon falls inside an invalidation tombstone gap (`LazyMicroprice::Unavailable`).
pub(crate) fn backfill_late_fill_horizons(
    fill: &mut PendingMarkoutFill,
    history: &MarkoutMicropriceHistory,
    defer_ts_us: Option<Timestamp>,
) -> BackfillOutcome {
    let key = VenueSymbol::new(fill.venue, fill.symbol.clone());
    let mut buf = [LazyBookEntry::default(); MARKOUT_BOOK_HISTORY_CAP];
    let n = history.copy_sorted(&key, &mut buf);
    let samples = &buf[..n];
    let Some(latest) = samples.last().copied() else {
        return BackfillOutcome::Pending;
    };
    if latest.ts_us <= fill.fill_ts_us {
        return BackfillOutcome::Pending;
    }
    let stale_at = fill.stale_at_ts_us();
    while fill.next_horizon_idx < MARKOUT_HORIZON_COUNT {
        let due_ts = fill.next_due_ts_us();
        if due_ts > latest.ts_us {
            break;
        }
        let Some(sample) = samples.iter().find(|s| s.ts_us >= due_ts).copied() else {
            break;
        };
        if sample.ts_us > stale_at {
            return BackfillOutcome::FailedClosed;
        }
        let state_at_due = samples.iter().rev().find(|s| s.ts_us <= due_ts).copied();
        if state_at_due.is_some_and(|s| {
            matches!(s.microprice, LazyMicroprice::Unavailable)
                && defer_ts_us.is_none_or(|defer_ts| s.ts_us < defer_ts)
        }) {
            return BackfillOutcome::FailedClosed;
        }
        if defer_ts_us.is_some_and(|defer_ts| sample.ts_us >= defer_ts) {
            break;
        }
        let Some(mark_px) = sample.microprice.resolve() else {
            return BackfillOutcome::FailedClosed;
        };
        let Some(gross_bps) = compute_gross_markout_bps(fill.side, fill.fill_price.0, mark_px)
        else {
            return BackfillOutcome::FailedClosed;
        };
        fill.gross_bps[fill.next_horizon_idx] = gross_bps;
        fill.next_horizon_idx += 1;
        if fill.next_horizon_idx >= MARKOUT_HORIZON_COUNT {
            return BackfillOutcome::Matured(sample.ts_us);
        }
    }
    if latest.ts_us > stale_at && fill.next_horizon_idx < MARKOUT_HORIZON_COUNT {
        return BackfillOutcome::FailedClosed;
    }
    BackfillOutcome::Pending
}
