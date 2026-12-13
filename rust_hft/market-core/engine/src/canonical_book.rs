//! Canonical L2 orderbook reconstruction with `TickPrice`/`LotQty` precision
//! and exact non-truncating `Decimal` fallback.
//!
//! Uses flat contiguous sorted storage (`FlatSide`) with best levels at the tail
//! for O(1) BBO access and cache-local top-of-book updates, plus an incrementally
//! maintained `Arc<TopNSnapshot>` cache that avoids reconverting unchanged levels.

#![forbid(unsafe_code)]

use crate::top_n_snapshot::{
    is_valid_snapshot_level, is_valid_update_level, normalize_decimal, TopNSnapshot,
    INLINE_BOOK_LEVELS,
};
use hft_core::{
    InstrumentPrecision, LocalReceiveTimestamp, LotQty, Price, Quantity, RoundingMode, Symbol,
    TickPrice, Timestamp,
};
use ports::{BookLevel, BookUpdate, MarketSnapshot, TopOfBook};
use rust_decimal::Decimal;
use smallvec::SmallVec;
use std::collections::BTreeMap;
use std::sync::Arc;

const SMALL_BATCH_STAGING_THRESHOLD: usize = 32;
const IN_PLACE_PATCH_MAX_LEVELS: usize = 8;

/// Contiguous sorted book side with the best price always at `.last()`.
///
/// - `ASCENDING = true` (bids): sorted low → high so `.last()` is the highest bid.
/// - `ASCENDING = false` (asks): sorted high → low so `.last()` is the lowest ask.
#[derive(Debug)]
pub(crate) struct FlatSide<P, Q, const ASCENDING: bool> {
    entries: Vec<(P, Q)>,
}

pub(crate) type BidSide<P, Q> = FlatSide<P, Q, true>;
pub(crate) type AskSide<P, Q> = FlatSide<P, Q, false>;

impl<P: Ord + Copy, Q: Copy, const ASCENDING: bool> FlatSide<P, Q, ASCENDING> {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub(crate) fn best(&self) -> Option<(P, Q)> {
        self.entries.last().copied()
    }

    #[inline]
    pub(crate) fn deepest(&self) -> Option<(P, Q)> {
        self.entries.first().copied()
    }

    #[inline]
    pub(crate) fn iter_best_to_worst(&self) -> std::iter::Rev<std::slice::Iter<'_, (P, Q)>> {
        self.entries.iter().rev()
    }

    #[inline]
    fn search_idx(&self, price: P) -> Result<usize, usize> {
        if ASCENDING {
            self.entries.binary_search_by(|(p, _)| p.cmp(&price))
        } else {
            self.entries.binary_search_by(|(p, _)| price.cmp(p))
        }
    }

    #[inline]
    pub(crate) fn get(&self, price: P) -> Option<Q> {
        self.search_idx(price).ok().map(|idx| self.entries[idx].1)
    }

    #[inline]
    pub(crate) fn upsert(&mut self, price: P, qty: Q, is_zero: bool) {
        match self.search_idx(price) {
            Ok(idx) => {
                if is_zero {
                    self.entries.remove(idx);
                } else {
                    self.entries[idx].1 = qty;
                }
            }
            Err(idx) => {
                if !is_zero {
                    self.entries.insert(idx, (price, qty));
                }
            }
        }
    }

    /// Builds a sorted `FlatSide` preserving `BTreeMap::insert` last-write-wins semantics
    /// on duplicate prices, with an O(N) zero-sort fast path for exchange-ordered snapshots.
    pub(crate) fn from_unsorted(mut entries: Vec<(P, Q)>) -> Self {
        if entries.len() <= 1 {
            return Self { entries };
        }
        // Standard exchange snapshots arrive strictly best-to-worst (descending bids, ascending asks),
        // which is the exact reverse of our tail-best storage order.
        let already_reverse_strict = if ASCENDING {
            entries.windows(2).all(|w| w[0].0 > w[1].0)
        } else {
            entries.windows(2).all(|w| w[0].0 < w[1].0)
        };
        if already_reverse_strict {
            entries.reverse();
            return Self { entries };
        }
        let already_forward_strict = if ASCENDING {
            entries.windows(2).all(|w| w[0].0 < w[1].0)
        } else {
            entries.windows(2).all(|w| w[0].0 > w[1].0)
        };
        if already_forward_strict {
            return Self { entries };
        }

        // Stable sort preserves arrival order for duplicate prices so keeping the last
        // occurrence matches `BTreeMap::insert` exactly.
        if ASCENDING {
            entries.sort_by_key(|a| a.0);
        } else {
            entries.sort_by_key(|a| std::cmp::Reverse(a.0));
        }
        let mut write = 0usize;
        for read in 0..entries.len() {
            if write > 0 && entries[write - 1].0 == entries[read].0 {
                entries[write - 1].1 = entries[read].1;
            } else {
                entries[write] = entries[read];
                write += 1;
            }
        }
        entries.truncate(write);
        Self { entries }
    }
}

#[derive(Debug)]
pub(crate) enum BookLevels {
    TickLot {
        precision: InstrumentPrecision,
        bids: BidSide<TickPrice, LotQty>,
        asks: AskSide<TickPrice, LotQty>,
    },
    ExactDecimal {
        bids: BidSide<Price, Quantity>,
        asks: AskSide<Price, Quantity>,
    },
}

#[derive(Debug)]
struct CachedTopN {
    levels: usize,
    snapshot: Arc<TopNSnapshot>,
}

enum StagedSide<P, Q> {
    Small(SmallVec<[(P, Q); INLINE_BOOK_LEVELS]>),
    Large(BTreeMap<P, Q>),
}

impl<P: Ord + Copy, Q: Copy> StagedSide<P, Q> {
    fn new(expected_len: usize) -> Self {
        if expected_len <= SMALL_BATCH_STAGING_THRESHOLD {
            Self::Small(SmallVec::new())
        } else {
            Self::Large(BTreeMap::new())
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Small(entries) => entries.len(),
            Self::Large(map) => map.len(),
        }
    }

    #[inline]
    fn upsert(&mut self, price: P, qty: Q) {
        match self {
            Self::Small(entries) => {
                if let Some((_, existing)) = entries.iter_mut().find(|(p, _)| *p == price) {
                    *existing = qty;
                } else {
                    entries.push((price, qty));
                }
            }
            Self::Large(map) => {
                map.insert(price, qty);
            }
        }
    }

    fn extreme_positive(&self, take_max: bool, is_positive: impl Fn(Q) -> bool) -> Option<P> {
        match self {
            Self::Small(entries) => {
                let iter = entries
                    .iter()
                    .filter(|(_, q)| is_positive(*q))
                    .map(|(p, _)| *p);
                if take_max {
                    iter.max()
                } else {
                    iter.min()
                }
            }
            Self::Large(map) => {
                if take_max {
                    map.iter()
                        .rev()
                        .find(|(_, q)| is_positive(**q))
                        .map(|(p, _)| *p)
                } else {
                    map.iter().find(|(_, q)| is_positive(**q)).map(|(p, _)| *p)
                }
            }
        }
    }

    fn commit_into<const ASCENDING: bool>(
        &self,
        side: &mut FlatSide<P, Q, ASCENDING>,
        is_zero: impl Fn(Q) -> bool,
    ) {
        match self {
            Self::Small(entries) => {
                for &(price, qty) in entries {
                    side.upsert(price, qty, is_zero(qty));
                }
            }
            Self::Large(map) => {
                for (&price, &qty) in map {
                    side.upsert(price, qty, is_zero(qty));
                }
            }
        }
    }
}

#[inline]
fn is_crossed_sides<P: Ord + Copy, Q: Copy>(bids: &BidSide<P, Q>, asks: &AskSide<P, Q>) -> bool {
    matches!(
        (bids.best(), asks.best()),
        (Some((best_bid, _)), Some((best_ask, _))) if best_bid >= best_ask
    )
}

/// Evicts resting opposite-side levels crossed by an uncrossed batch.
/// Returns `true` if any level was evicted.
#[inline]
fn evict_crossed_opposite_sides<P: Ord + Copy, Q: Copy>(
    bids: &mut BidSide<P, Q>,
    asks: &mut AskSide<P, Q>,
    max_batch_bid: Option<P>,
    min_batch_ask: Option<P>,
) -> bool {
    let mut evicted = false;
    if let Some(max_bid) = max_batch_bid {
        while let Some(&(ask_price, _)) = asks.entries.last() {
            if ask_price <= max_bid {
                asks.entries.pop();
                evicted = true;
            } else {
                break;
            }
        }
    }
    if let Some(min_ask) = min_batch_ask {
        while let Some(&(bid_price, _)) = bids.entries.last() {
            if bid_price >= min_ask {
                bids.entries.pop();
                evicted = true;
            } else {
                break;
            }
        }
    }
    evicted
}

/// Attempts an O(K) incremental patch of `prices`/`quantities` (sorted best-to-worst,
/// descending for bids when `IS_BID == true`, ascending for asks when `IS_BID == false`).
///
/// Returns `false` whenever a removal touches the cached Top-N window so the caller
/// cleanly invalidates and rebuilds from the flat side without risking missed deep levels.
fn try_patch_top_n_side<const IS_BID: bool>(
    prices: &mut SmallVec<[Price; INLINE_BOOK_LEVELS]>,
    quantities: &mut SmallVec<[Quantity; INLINE_BOOK_LEVELS]>,
    levels: usize,
    updates: &[(Price, Quantity)],
) -> bool {
    if levels == 0 {
        return true;
    }
    for &(price, qty) in updates {
        let search = if IS_BID {
            prices.binary_search_by(|p| price.cmp(p))
        } else {
            prices.binary_search_by(|p| p.cmp(&price))
        };
        if qty.0.is_zero() {
            if search.is_ok() {
                // Removing a level inside the cached Top-N may promote an uncached deep level.
                return false;
            }
            continue;
        }
        match search {
            Ok(pos) => {
                quantities[pos] = qty;
            }
            Err(pos) => {
                if pos >= levels {
                    continue;
                }
                prices.insert(pos, price);
                quantities.insert(pos, qty);
                if prices.len() > levels {
                    prices.truncate(levels);
                    quantities.truncate(levels);
                }
            }
        }
    }
    true
}

fn stage_tick_side(
    levels: &[BookLevel],
    precision: &InstrumentPrecision,
) -> Option<StagedSide<TickPrice, LotQty>> {
    let mut staged = StagedSide::new(levels.len());
    for level in levels {
        if !is_valid_update_level(level) {
            continue;
        }
        let price = precision
            .quantize_price(level.price.0, RoundingMode::Exact)
            .ok()?;
        let qty = precision
            .quantize_qty(level.quantity.0, RoundingMode::Exact)
            .ok()?;
        if price.ticks() <= 0 || qty.lots() < 0 {
            continue;
        }
        staged.upsert(price, qty);
    }
    Some(staged)
}

fn stage_exact_side(levels: &[BookLevel]) -> StagedSide<Price, Quantity> {
    let mut staged = StagedSide::new(levels.len());
    for level in levels {
        if !is_valid_update_level(level) {
            continue;
        }
        let price = Price(normalize_decimal(level.price.0));
        let qty = Quantity(normalize_decimal(level.quantity.0));
        staged.upsert(price, qty);
    }
    staged
}

fn try_build_tick_snapshot_levels(
    snapshot: &MarketSnapshot,
    precision: &InstrumentPrecision,
) -> Option<BookLevels> {
    let mut bids = Vec::with_capacity(snapshot.bids.len());
    let mut asks = Vec::with_capacity(snapshot.asks.len());
    for level in &snapshot.bids {
        if !is_valid_snapshot_level(level) {
            continue;
        }
        let price = precision
            .quantize_price(level.price.0, RoundingMode::Exact)
            .ok()?;
        let qty = precision
            .quantize_qty(level.quantity.0, RoundingMode::Exact)
            .ok()?;
        if price.ticks() > 0 && qty.is_positive() {
            bids.push((price, qty));
        }
    }
    for level in &snapshot.asks {
        if !is_valid_snapshot_level(level) {
            continue;
        }
        let price = precision
            .quantize_price(level.price.0, RoundingMode::Exact)
            .ok()?;
        let qty = precision
            .quantize_qty(level.quantity.0, RoundingMode::Exact)
            .ok()?;
        if price.ticks() > 0 && qty.is_positive() {
            asks.push((price, qty));
        }
    }
    Some(BookLevels::TickLot {
        precision: precision.clone(),
        bids: BidSide::from_unsorted(bids),
        asks: AskSide::from_unsorted(asks),
    })
}

fn build_exact_snapshot_levels(snapshot: &MarketSnapshot) -> BookLevels {
    let mut bids = Vec::with_capacity(snapshot.bids.len());
    let mut asks = Vec::with_capacity(snapshot.asks.len());
    for level in &snapshot.bids {
        if is_valid_snapshot_level(level) {
            bids.push((
                Price(normalize_decimal(level.price.0)),
                Quantity(normalize_decimal(level.quantity.0)),
            ));
        }
    }
    for level in &snapshot.asks {
        if is_valid_snapshot_level(level) {
            asks.push((
                Price(normalize_decimal(level.price.0)),
                Quantity(normalize_decimal(level.quantity.0)),
            ));
        }
    }
    BookLevels::ExactDecimal {
        bids: BidSide::from_unsorted(bids),
        asks: AskSide::from_unsorted(asks),
    }
}

/// Mutable full-depth reconstruction state. Readers never observe this structure directly;
/// each accepted update publishes a compact immutable `TopNSnapshot`.
#[derive(Debug)]
pub(crate) struct CanonicalDepthBook {
    pub(crate) symbol: Symbol,
    pub(crate) timestamp: Timestamp,
    pub(crate) local_receive: Option<LocalReceiveTimestamp>,
    pub(crate) sequence: u64,
    pub(crate) generation: u64,
    pub(crate) is_synthetic: bool,
    pub(crate) levels: BookLevels,
    depth_revision: u64,
    last_overlay_sig: Option<(u64, usize, u64, Price, Price)>,
    cached_top_n: Option<CachedTopN>,
}

impl CanonicalDepthBook {
    pub(crate) fn from_snapshot(
        snapshot: &MarketSnapshot,
        generation: u64,
        precision: Option<&InstrumentPrecision>,
    ) -> Self {
        let levels = precision
            .and_then(|prec| try_build_tick_snapshot_levels(snapshot, prec))
            .unwrap_or_else(|| build_exact_snapshot_levels(snapshot));
        Self {
            symbol: snapshot.symbol.clone(),
            timestamp: snapshot.timestamp,
            local_receive: snapshot.timestamps.local_receive,
            sequence: snapshot.sequence,
            generation,
            is_synthetic: snapshot.is_synthetic,
            levels,
            depth_revision: 1,
            last_overlay_sig: None,
            cached_top_n: None,
        }
    }

    pub(crate) fn try_upgrade_precision(&mut self, precision: InstrumentPrecision) {
        if let BookLevels::TickLot {
            precision: current, ..
        } = &self.levels
        {
            if *current == precision {
                return;
            }
            self.promote_to_exact_decimal();
        }
        let BookLevels::ExactDecimal { bids, asks } = &self.levels else {
            return;
        };
        let mut tick_bids = Vec::with_capacity(bids.len());
        for &(price, qty) in &bids.entries {
            let Ok(tick_price) = precision.quantize_price(price.0, RoundingMode::Exact) else {
                return;
            };
            let Ok(lot_qty) = precision.quantize_qty(qty.0, RoundingMode::Exact) else {
                return;
            };
            if tick_price.ticks() <= 0 || !lot_qty.is_positive() {
                return;
            }
            tick_bids.push((tick_price, lot_qty));
        }
        let mut tick_asks = Vec::with_capacity(asks.len());
        for &(price, qty) in &asks.entries {
            let Ok(tick_price) = precision.quantize_price(price.0, RoundingMode::Exact) else {
                return;
            };
            let Ok(lot_qty) = precision.quantize_qty(qty.0, RoundingMode::Exact) else {
                return;
            };
            if tick_price.ticks() <= 0 || !lot_qty.is_positive() {
                return;
            }
            tick_asks.push((tick_price, lot_qty));
        }
        self.levels = BookLevels::TickLot {
            precision,
            bids: BidSide::from_unsorted(tick_bids),
            asks: AskSide::from_unsorted(tick_asks),
        };
        self.depth_revision = self.depth_revision.wrapping_add(1);
        self.last_overlay_sig = None;
        self.cached_top_n = None;
    }

    fn promote_to_exact_decimal(&mut self) {
        let BookLevels::TickLot {
            precision,
            bids,
            asks,
        } = &self.levels
        else {
            return;
        };
        let mut exact_bids = Vec::with_capacity(bids.len());
        for &(tick_price, lot_qty) in &bids.entries {
            if let (Ok(price), Ok(qty)) = (
                precision.price_to_decimal(tick_price),
                precision.qty_to_decimal(lot_qty),
            ) {
                exact_bids.push((Price(price), Quantity(qty)));
            }
        }
        let mut exact_asks = Vec::with_capacity(asks.len());
        for &(tick_price, lot_qty) in &asks.entries {
            if let (Ok(price), Ok(qty)) = (
                precision.price_to_decimal(tick_price),
                precision.qty_to_decimal(lot_qty),
            ) {
                exact_asks.push((Price(price), Quantity(qty)));
            }
        }
        self.levels = BookLevels::ExactDecimal {
            bids: BidSide::from_unsorted(exact_bids),
            asks: AskSide::from_unsorted(exact_asks),
        };
        self.depth_revision = self.depth_revision.wrapping_add(1);
        self.last_overlay_sig = None;
        self.cached_top_n = None;
    }

    /// Atomically stages and commits one wire-batch delta.
    ///
    /// - Dirty levels (`price <= 0` or `quantity < 0`) are ignored fail-closed.
    /// - If non-zero bid and ask levels within the incoming wire batch cross
    ///   (`max_batch_bid >= min_batch_ask`), opposite-side stale-level eviction is
    ///   refused so the crossed state surfaces to `FeedValidityGate::Crossed`.
    /// - If the incoming batch is not self-crossing (and the book was not already
    ///   crossed), stale opposite-side resting levels crossed by the batch are
    ///   atomically evicted so the canonical book stays uncrossed.
    pub(crate) fn apply_update(&mut self, update: &BookUpdate) {
        self.apply_update_with_in_place_top_n(update, None);
    }

    /// Atomically applies `update` and, if `in_place_top_n` is provided with matching
    /// `(levels, prev_sequence, generation)` and no opposite-side eviction occurred,
    /// patches only the touched levels in place (falling back to a full in-place refill
    /// when a removal hits Top-N or the batch exceeds `IN_PLACE_PATCH_MAX_LEVELS`).
    pub(crate) fn apply_update_with_in_place_top_n(
        &mut self,
        update: &BookUpdate,
        in_place_top_n: Option<(usize, &mut TopNSnapshot)>,
    ) {
        let prev_sequence = self.sequence;
        self.timestamp = update.timestamp;
        self.local_receive = update.timestamps.local_receive;
        self.sequence = update.sequence;
        self.is_synthetic = update.is_synthetic;
        self.depth_revision = self.depth_revision.wrapping_add(1);
        self.last_overlay_sig = None;
        self.cached_top_n = None;

        if let BookLevels::TickLot {
            precision,
            bids,
            asks,
        } = &mut self.levels
        {
            if let (Some(staged_bids), Some(staged_asks)) = (
                stage_tick_side(&update.bids, precision),
                stage_tick_side(&update.asks, precision),
            ) {
                let max_batch_bid = staged_bids.extreme_positive(true, LotQty::is_positive);
                let min_batch_ask = staged_asks.extreme_positive(false, LotQty::is_positive);
                let was_already_crossed = is_crossed_sides(bids, asks);
                let batch_self_crossed = matches!(
                    (max_batch_bid, min_batch_ask),
                    (Some(bid), Some(ask)) if bid >= ask
                );
                staged_bids.commit_into(bids, LotQty::is_zero);
                staged_asks.commit_into(asks, LotQty::is_zero);
                let evicted = if !batch_self_crossed && !was_already_crossed {
                    evict_crossed_opposite_sides(bids, asks, max_batch_bid, min_batch_ask)
                } else {
                    false
                };

                if let Some((levels, out)) = in_place_top_n {
                    let can_patch = !evicted
                        && out.sequence == prev_sequence
                        && out.generation == self.generation
                        && staged_bids.len() + staged_asks.len() <= IN_PLACE_PATCH_MAX_LEVELS;
                    let mut patched = false;
                    if can_patch {
                        if let (StagedSide::Small(sb), StagedSide::Small(sa)) =
                            (&staged_bids, &staged_asks)
                        {
                            let mut bid_dec: SmallVec<
                                [(Price, Quantity); IN_PLACE_PATCH_MAX_LEVELS],
                            > = SmallVec::new();
                            let mut ask_dec: SmallVec<
                                [(Price, Quantity); IN_PLACE_PATCH_MAX_LEVELS],
                            > = SmallVec::new();
                            let mut conv_ok = true;
                            for &(tp, lq) in sb {
                                match (precision.price_to_decimal(tp), precision.qty_to_decimal(lq))
                                {
                                    (Ok(p), Ok(q)) => bid_dec.push((Price(p), Quantity(q))),
                                    _ => {
                                        conv_ok = false;
                                        break;
                                    }
                                }
                            }
                            if conv_ok {
                                for &(tp, lq) in sa {
                                    match (
                                        precision.price_to_decimal(tp),
                                        precision.qty_to_decimal(lq),
                                    ) {
                                        (Ok(p), Ok(q)) => ask_dec.push((Price(p), Quantity(q))),
                                        _ => {
                                            conv_ok = false;
                                            break;
                                        }
                                    }
                                }
                            }
                            if conv_ok {
                                out.timestamp = self.timestamp;
                                out.local_receive = self.local_receive;
                                out.sequence = self.sequence;
                                out.is_synthetic = self.is_synthetic;
                                patched = try_patch_top_n_side::<true>(
                                    &mut out.bid_prices,
                                    &mut out.bid_quantities,
                                    levels,
                                    &bid_dec,
                                ) && try_patch_top_n_side::<false>(
                                    &mut out.ask_prices,
                                    &mut out.ask_quantities,
                                    levels,
                                    &ask_dec,
                                );
                            }
                        }
                    }
                    if !patched {
                        self.fill_top_n_into(levels, out);
                    }
                }
                return;
            }
            self.promote_to_exact_decimal();
        }

        if let BookLevels::ExactDecimal { bids, asks } = &mut self.levels {
            let staged_bids = stage_exact_side(&update.bids);
            let staged_asks = stage_exact_side(&update.asks);
            let max_batch_bid = staged_bids.extreme_positive(true, |q| q.0 > Decimal::ZERO);
            let min_batch_ask = staged_asks.extreme_positive(false, |q| q.0 > Decimal::ZERO);
            let was_already_crossed = is_crossed_sides(bids, asks);
            let batch_self_crossed = matches!(
                (max_batch_bid, min_batch_ask),
                (Some(bid), Some(ask)) if bid >= ask
            );
            staged_bids.commit_into(bids, |q| q.0.is_zero());
            staged_asks.commit_into(asks, |q| q.0.is_zero());
            let evicted = if !batch_self_crossed && !was_already_crossed {
                evict_crossed_opposite_sides(bids, asks, max_batch_bid, min_batch_ask)
            } else {
                false
            };

            if let Some((levels, out)) = in_place_top_n {
                let can_patch = !evicted
                    && out.sequence == prev_sequence
                    && out.generation == self.generation
                    && staged_bids.len() + staged_asks.len() <= IN_PLACE_PATCH_MAX_LEVELS;
                let patched = if can_patch {
                    match (&staged_bids, &staged_asks) {
                        (StagedSide::Small(sb), StagedSide::Small(sa)) => {
                            out.timestamp = self.timestamp;
                            out.local_receive = self.local_receive;
                            out.sequence = self.sequence;
                            out.is_synthetic = self.is_synthetic;
                            try_patch_top_n_side::<true>(
                                &mut out.bid_prices,
                                &mut out.bid_quantities,
                                levels,
                                sb,
                            ) && try_patch_top_n_side::<false>(
                                &mut out.ask_prices,
                                &mut out.ask_quantities,
                                levels,
                                sa,
                            )
                        }
                        _ => false,
                    }
                } else {
                    false
                };
                if !patched {
                    self.fill_top_n_into(levels, out);
                }
            }
        }
    }

    #[inline]
    pub(crate) fn is_crossed(&self) -> bool {
        match &self.levels {
            BookLevels::TickLot { bids, asks, .. } => is_crossed_sides(bids, asks),
            BookLevels::ExactDecimal { bids, asks } => is_crossed_sides(bids, asks),
        }
    }

    #[inline]
    #[cfg(test)]
    pub(crate) fn is_tick_lot_backed(&self) -> bool {
        matches!(self.levels, BookLevels::TickLot { .. })
    }

    #[inline]
    fn side_lens(&self) -> (usize, usize) {
        match &self.levels {
            BookLevels::TickLot { bids, asks, .. } => (bids.len(), asks.len()),
            BookLevels::ExactDecimal { bids, asks } => (bids.len(), asks.len()),
        }
    }

    /// Returns a cached `Arc<TopNSnapshot>` if already materialized for `levels`.
    #[inline]
    pub(crate) fn cached_top_n_arc(&self, levels: usize) -> Option<Arc<TopNSnapshot>> {
        self.cached_top_n
            .as_ref()
            .filter(|c| c.levels == levels)
            .map(|c| Arc::clone(&c.snapshot))
    }

    /// Returns an `Arc<TopNSnapshot>`, populating or reusing the incremental cache
    /// on `TickLot`-backed books where rebuilding requires `steps_to_decimal` conversions.
    pub(crate) fn top_n_arc(&mut self, levels: usize) -> Arc<TopNSnapshot> {
        if matches!(self.levels, BookLevels::ExactDecimal { .. }) {
            return Arc::new(self.top_n(levels));
        }
        if let Some(cached) = self.cached_top_n.as_ref() {
            if cached.levels == levels {
                return Arc::clone(&cached.snapshot);
            }
        }
        let arc = Arc::new(self.top_n(levels));
        self.cached_top_n = Some(CachedTopN {
            levels,
            snapshot: Arc::clone(&arc),
        });
        arc
    }

    /// Refills an existing `TopNSnapshot` in place (zero heap allocation when the
    /// caller uniquely owns the `Arc<TopNSnapshot>`).
    pub(crate) fn fill_top_n_into(&self, levels: usize, out: &mut TopNSnapshot) {
        out.timestamp = self.timestamp;
        out.local_receive = self.local_receive;
        out.sequence = self.sequence;
        out.generation = self.generation;
        out.is_synthetic = self.is_synthetic;
        out.bid_prices.clear();
        out.bid_quantities.clear();
        out.ask_prices.clear();
        out.ask_quantities.clear();
        match &self.levels {
            BookLevels::TickLot {
                precision,
                bids,
                asks,
            } => {
                for &(price, quantity) in bids.iter_best_to_worst().take(levels) {
                    if let (Ok(price_dec), Ok(qty_dec)) = (
                        precision.price_to_decimal(price),
                        precision.qty_to_decimal(quantity),
                    ) {
                        out.bid_prices.push(Price(price_dec));
                        out.bid_quantities.push(Quantity(qty_dec));
                    }
                }
                for &(price, quantity) in asks.iter_best_to_worst().take(levels) {
                    if let (Ok(price_dec), Ok(qty_dec)) = (
                        precision.price_to_decimal(price),
                        precision.qty_to_decimal(quantity),
                    ) {
                        out.ask_prices.push(Price(price_dec));
                        out.ask_quantities.push(Quantity(qty_dec));
                    }
                }
            }
            BookLevels::ExactDecimal { bids, asks } => {
                for &(price, quantity) in bids.iter_best_to_worst().take(levels) {
                    out.bid_prices.push(price);
                    out.bid_quantities.push(quantity);
                }
                for &(price, quantity) in asks.iter_best_to_worst().take(levels) {
                    out.ask_prices.push(price);
                    out.ask_quantities.push(quantity);
                }
            }
        }
    }

    /// Refills an existing `TopNSnapshot` in place with a newer real-time BBO overlay.
    ///
    /// When the underlying canonical depth has not changed since the previous in-place
    /// overlay and BBO prices are unchanged, updates only level-0 quantities and metadata
    /// in O(1) without touching levels `1..N`.
    pub(crate) fn fill_top_n_with_quote_into(
        &mut self,
        levels: usize,
        quote: &TopOfBook,
        out: &mut TopNSnapshot,
    ) {
        let bid_price = Price(normalize_decimal(quote.bid.price.0));
        let bid_quantity = Quantity(normalize_decimal(quote.bid.quantity.0));
        let ask_price = Price(normalize_decimal(quote.ask.price.0));
        let ask_quantity = Quantity(normalize_decimal(quote.ask.quantity.0));

        if levels > 0
            && bid_price.0 > Decimal::ZERO
            && bid_quantity.0 > Decimal::ZERO
            && ask_price.0 > Decimal::ZERO
            && ask_quantity.0 > Decimal::ZERO
            && self.last_overlay_sig
                == Some((
                    self.depth_revision,
                    levels,
                    out.sequence,
                    bid_price,
                    ask_price,
                ))
            && out.generation == 0
            && out.bid_prices.first() == Some(&bid_price)
            && out.ask_prices.first() == Some(&ask_price)
        {
            out.timestamp = quote.timestamp;
            out.local_receive = quote.timestamps.local_receive;
            out.sequence = quote.sequence;
            out.is_synthetic = self.is_synthetic;
            out.bid_quantities[0] = bid_quantity;
            out.ask_quantities[0] = ask_quantity;
            self.last_overlay_sig = Some((
                self.depth_revision,
                levels,
                quote.sequence,
                bid_price,
                ask_price,
            ));
            return;
        }

        out.timestamp = quote.timestamp;
        out.local_receive = quote.timestamps.local_receive;
        out.sequence = quote.sequence;
        out.generation = 0;
        out.is_synthetic = self.is_synthetic;
        out.bid_prices.clear();
        out.bid_quantities.clear();
        out.ask_prices.clear();
        out.ask_quantities.clear();

        if let BookLevels::ExactDecimal { bids, asks } = &self.levels {
            if levels > 0 && bid_price.0 > Decimal::ZERO && bid_quantity.0 > Decimal::ZERO {
                out.bid_prices.push(bid_price);
                out.bid_quantities.push(bid_quantity);
            }
            for &(price, quantity) in bids.iter_best_to_worst() {
                if out.bid_prices.len() >= levels {
                    break;
                }
                if price >= bid_price {
                    continue;
                }
                out.bid_prices.push(price);
                out.bid_quantities.push(quantity);
            }
            if levels > 0 && ask_price.0 > Decimal::ZERO && ask_quantity.0 > Decimal::ZERO {
                out.ask_prices.push(ask_price);
                out.ask_quantities.push(ask_quantity);
            }
            for &(price, quantity) in asks.iter_best_to_worst() {
                if out.ask_prices.len() >= levels {
                    break;
                }
                if price <= ask_price {
                    continue;
                }
                out.ask_prices.push(price);
                out.ask_quantities.push(quantity);
            }
        } else {
            let base = self.top_n_arc(levels);
            *out = self.build_quote_overlay_from_base(&base, levels, quote);
        }

        if levels > 0
            && bid_price.0 > Decimal::ZERO
            && bid_quantity.0 > Decimal::ZERO
            && ask_price.0 > Decimal::ZERO
            && ask_quantity.0 > Decimal::ZERO
        {
            self.last_overlay_sig = Some((
                self.depth_revision,
                levels,
                quote.sequence,
                bid_price,
                ask_price,
            ));
        } else {
            self.last_overlay_sig = None;
        }
    }

    pub(crate) fn top_n(&self, levels: usize) -> TopNSnapshot {
        let mut snapshot = TopNSnapshot::new(self.symbol.clone(), levels);
        snapshot.timestamp = self.timestamp;
        snapshot.local_receive = self.local_receive;
        snapshot.sequence = self.sequence;
        snapshot.generation = self.generation;
        snapshot.is_synthetic = self.is_synthetic;

        match &self.levels {
            BookLevels::TickLot {
                precision,
                bids,
                asks,
            } => {
                for &(price, quantity) in bids.iter_best_to_worst().take(levels) {
                    if let (Ok(price_dec), Ok(qty_dec)) = (
                        precision.price_to_decimal(price),
                        precision.qty_to_decimal(quantity),
                    ) {
                        snapshot.bid_prices.push(Price(price_dec));
                        snapshot.bid_quantities.push(Quantity(qty_dec));
                    }
                }
                for &(price, quantity) in asks.iter_best_to_worst().take(levels) {
                    if let (Ok(price_dec), Ok(qty_dec)) = (
                        precision.price_to_decimal(price),
                        precision.qty_to_decimal(quantity),
                    ) {
                        snapshot.ask_prices.push(Price(price_dec));
                        snapshot.ask_quantities.push(Quantity(qty_dec));
                    }
                }
            }
            BookLevels::ExactDecimal { bids, asks } => {
                for &(price, quantity) in bids.iter_best_to_worst().take(levels) {
                    snapshot.bid_prices.push(price);
                    snapshot.bid_quantities.push(quantity);
                }
                for &(price, quantity) in asks.iter_best_to_worst().take(levels) {
                    snapshot.ask_prices.push(price);
                    snapshot.ask_quantities.push(quantity);
                }
            }
        }
        snapshot
    }

    /// Publish a real-time BBO over a slower depth image without mutating reconstructed L2,
    /// reusing the cached base `TopNSnapshot` on `TickLot` books so unchanged deeper levels
    /// require zero `TickPrice`/`LotQty` → `Decimal` conversions.
    pub(crate) fn top_n_with_quote_arc(
        &mut self,
        levels: usize,
        quote: &TopOfBook,
    ) -> Arc<TopNSnapshot> {
        if let BookLevels::ExactDecimal { bids, asks } = &self.levels {
            let mut snapshot = TopNSnapshot::new(self.symbol.clone(), levels);
            snapshot.timestamp = quote.timestamp;
            snapshot.local_receive = quote.timestamps.local_receive;
            snapshot.sequence = quote.sequence;
            snapshot.is_synthetic = self.is_synthetic;

            let bid_price = Price(normalize_decimal(quote.bid.price.0));
            let bid_quantity = Quantity(normalize_decimal(quote.bid.quantity.0));
            let ask_price = Price(normalize_decimal(quote.ask.price.0));
            let ask_quantity = Quantity(normalize_decimal(quote.ask.quantity.0));

            if levels > 0 && bid_price.0 > Decimal::ZERO && bid_quantity.0 > Decimal::ZERO {
                snapshot.bid_prices.push(bid_price);
                snapshot.bid_quantities.push(bid_quantity);
            }
            for &(price, quantity) in bids.iter_best_to_worst() {
                if snapshot.bid_prices.len() >= levels {
                    break;
                }
                if price >= bid_price {
                    continue;
                }
                snapshot.bid_prices.push(price);
                snapshot.bid_quantities.push(quantity);
            }

            if levels > 0 && ask_price.0 > Decimal::ZERO && ask_quantity.0 > Decimal::ZERO {
                snapshot.ask_prices.push(ask_price);
                snapshot.ask_quantities.push(ask_quantity);
            }
            for &(price, quantity) in asks.iter_best_to_worst() {
                if snapshot.ask_prices.len() >= levels {
                    break;
                }
                if price <= ask_price {
                    continue;
                }
                snapshot.ask_prices.push(price);
                snapshot.ask_quantities.push(quantity);
            }
            return Arc::new(snapshot);
        }
        let base = self.top_n_arc(levels);
        Arc::new(self.build_quote_overlay_from_base(&base, levels, quote))
    }

    fn build_quote_overlay_from_base(
        &self,
        base: &TopNSnapshot,
        levels: usize,
        quote: &TopOfBook,
    ) -> TopNSnapshot {
        let mut snapshot = TopNSnapshot::new(self.symbol.clone(), levels);
        snapshot.timestamp = quote.timestamp;
        snapshot.local_receive = quote.timestamps.local_receive;
        snapshot.sequence = quote.sequence;
        snapshot.is_synthetic = self.is_synthetic;

        let bid_price = Price(normalize_decimal(quote.bid.price.0));
        let bid_quantity = Quantity(normalize_decimal(quote.bid.quantity.0));
        let ask_price = Price(normalize_decimal(quote.ask.price.0));
        let ask_quantity = Quantity(normalize_decimal(quote.ask.quantity.0));
        let (total_bids, total_asks) = self.side_lens();

        if levels > 0 && bid_price.0 > Decimal::ZERO && bid_quantity.0 > Decimal::ZERO {
            snapshot.bid_prices.push(bid_price);
            snapshot.bid_quantities.push(bid_quantity);
        }
        for (&price, &qty) in base.bid_prices.iter().zip(base.bid_quantities.iter()) {
            if snapshot.bid_prices.len() >= levels {
                break;
            }
            if price >= bid_price {
                continue;
            }
            snapshot.bid_prices.push(price);
            snapshot.bid_quantities.push(qty);
        }
        // Only if filtering levels >= bid_price left fewer than `levels` and deeper L2 exists:
        if snapshot.bid_prices.len() < levels && total_bids > base.bid_prices.len() {
            let skip = base.bid_prices.len();
            match &self.levels {
                BookLevels::TickLot {
                    precision, bids, ..
                } => {
                    for &(tick_price, lot_qty) in bids.iter_best_to_worst().skip(skip) {
                        if snapshot.bid_prices.len() >= levels {
                            break;
                        }
                        let (Ok(price_dec), Ok(qty_dec)) = (
                            precision.price_to_decimal(tick_price),
                            precision.qty_to_decimal(lot_qty),
                        ) else {
                            continue;
                        };
                        let price = Price(price_dec);
                        if price >= bid_price {
                            continue;
                        }
                        snapshot.bid_prices.push(price);
                        snapshot.bid_quantities.push(Quantity(qty_dec));
                    }
                }
                BookLevels::ExactDecimal { bids, .. } => {
                    for &(price, quantity) in bids.iter_best_to_worst().skip(skip) {
                        if snapshot.bid_prices.len() >= levels {
                            break;
                        }
                        if price >= bid_price {
                            continue;
                        }
                        snapshot.bid_prices.push(price);
                        snapshot.bid_quantities.push(quantity);
                    }
                }
            }
        }

        if levels > 0 && ask_price.0 > Decimal::ZERO && ask_quantity.0 > Decimal::ZERO {
            snapshot.ask_prices.push(ask_price);
            snapshot.ask_quantities.push(ask_quantity);
        }
        for (&price, &qty) in base.ask_prices.iter().zip(base.ask_quantities.iter()) {
            if snapshot.ask_prices.len() >= levels {
                break;
            }
            if price <= ask_price {
                continue;
            }
            snapshot.ask_prices.push(price);
            snapshot.ask_quantities.push(qty);
        }
        if snapshot.ask_prices.len() < levels && total_asks > base.ask_prices.len() {
            let skip = base.ask_prices.len();
            match &self.levels {
                BookLevels::TickLot {
                    precision, asks, ..
                } => {
                    for &(tick_price, lot_qty) in asks.iter_best_to_worst().skip(skip) {
                        if snapshot.ask_prices.len() >= levels {
                            break;
                        }
                        let (Ok(price_dec), Ok(qty_dec)) = (
                            precision.price_to_decimal(tick_price),
                            precision.qty_to_decimal(lot_qty),
                        ) else {
                            continue;
                        };
                        let price = Price(price_dec);
                        if price <= ask_price {
                            continue;
                        }
                        snapshot.ask_prices.push(price);
                        snapshot.ask_quantities.push(Quantity(qty_dec));
                    }
                }
                BookLevels::ExactDecimal { asks, .. } => {
                    for &(price, quantity) in asks.iter_best_to_worst().skip(skip) {
                        if snapshot.ask_prices.len() >= levels {
                            break;
                        }
                        if price <= ask_price {
                            continue;
                        }
                        snapshot.ask_prices.push(price);
                        snapshot.ask_quantities.push(quantity);
                    }
                }
            }
        }

        snapshot
    }

    /// Publish a real-time BBO over a slower depth image without mutating reconstructed L2.
    /// Levels that contradict the newer BBO are filtered until the depth stream catches up.
    #[cfg(test)]
    pub(crate) fn top_n_with_quote(&self, levels: usize, quote: &TopOfBook) -> TopNSnapshot {
        let base = self.top_n(levels);
        self.build_quote_overlay_from_base(&base, levels, quote)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hft_core::{DecimalStep, VenueId};
    use std::str::FromStr;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).expect("dec")
    }

    #[test]
    fn flat_book_incremental_cache_matches_full_rebuild_across_2000_steps() {
        let prec = InstrumentPrecision::new(
            DecimalStep::from_str_exact("0.1").unwrap(),
            DecimalStep::from_str_exact("0.01").unwrap(),
            LotQty(1),
            None,
            Decimal::ZERO,
            None,
        )
        .unwrap();

        let init_bids: Vec<BookLevel> = (0..30)
            .map(|i| BookLevel {
                price: Price(Decimal::from(10_000 - i) * dec("0.1")),
                quantity: Quantity(Decimal::from(100 + i) * dec("0.01")),
            })
            .collect();
        let init_asks: Vec<BookLevel> = (0..30)
            .map(|i| BookLevel {
                price: Price(Decimal::from(10_001 + i) * dec("0.1")),
                quantity: Quantity(Decimal::from(100 + i) * dec("0.01")),
            })
            .collect();

        let snapshot = MarketSnapshot {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: 1_000,
            bids: init_bids,
            asks: init_asks,
            sequence: 1,
            source_venue: Some(VenueId::BINANCE_FUTURES),
            timestamps: Default::default(),
            provider_identity: None,
            is_synthetic: false,
        };

        let mut book_tick = CanonicalDepthBook::from_snapshot(&snapshot, 1, Some(&prec));
        let mut book_exact = CanonicalDepthBook::from_snapshot(&snapshot, 1, None);
        let mut in_place_tick = book_tick.top_n(20);
        let mut in_place_exact = book_exact.top_n(20);
        let mut in_place_quote = book_exact.top_n(20);

        let mut rng: u64 = 0x517c_c1b7_2722_0a95;
        let mut next_u64 = || {
            rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            rng
        };

        for step in 2..=2_000u64 {
            let n_bids = (next_u64() % 4) as usize;
            let n_asks = (next_u64() % 4) as usize;
            let mut bids = Vec::with_capacity(n_bids);
            let mut asks = Vec::with_capacity(n_asks);
            for _ in 0..n_bids {
                let tick = 9_965 + (next_u64() % 40) as i64;
                let qty_lots = if next_u64() % 5 == 0 {
                    0
                } else {
                    1 + (next_u64() % 500) as i64
                };
                bids.push(BookLevel {
                    price: Price(Decimal::from(tick) * dec("0.1")),
                    quantity: Quantity(Decimal::from(qty_lots) * dec("0.01")),
                });
            }
            for _ in 0..n_asks {
                let tick = 10_000 + (next_u64() % 40) as i64;
                let qty_lots = if next_u64() % 5 == 0 {
                    0
                } else {
                    1 + (next_u64() % 500) as i64
                };
                asks.push(BookLevel {
                    price: Price(Decimal::from(tick) * dec("0.1")),
                    quantity: Quantity(Decimal::from(qty_lots) * dec("0.01")),
                });
            }
            let upd = BookUpdate {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: step * 1_000,
                bids,
                asks,
                first_sequence: Some(step),
                sequence: step,
                is_snapshot: false,
                source_venue: Some(VenueId::BINANCE_FUTURES),
                timestamps: Default::default(),
                is_synthetic: false,
            };

            book_tick.apply_update_with_in_place_top_n(&upd, Some((20, &mut in_place_tick)));
            book_exact.apply_update_with_in_place_top_n(&upd, Some((20, &mut in_place_exact)));

            let fresh_tick = book_tick.top_n(20);
            assert_eq!(
                in_place_tick.bid_prices, fresh_tick.bid_prices,
                "step {step}"
            );
            assert_eq!(
                in_place_tick.bid_quantities, fresh_tick.bid_quantities,
                "step {step}"
            );
            assert_eq!(
                in_place_tick.ask_prices, fresh_tick.ask_prices,
                "step {step}"
            );
            assert_eq!(
                in_place_tick.ask_quantities, fresh_tick.ask_quantities,
                "step {step}"
            );
            assert_eq!(in_place_tick.sequence, fresh_tick.sequence);

            let fresh_exact = book_exact.top_n(20);
            assert_eq!(in_place_exact.bid_prices, fresh_exact.bid_prices);
            assert_eq!(in_place_exact.bid_quantities, fresh_exact.bid_quantities);
            assert_eq!(in_place_exact.ask_prices, fresh_exact.ask_prices);
            assert_eq!(in_place_exact.ask_quantities, fresh_exact.ask_quantities);
            assert_eq!(in_place_tick.bid_prices, in_place_exact.bid_prices);
            assert_eq!(in_place_tick.ask_prices, in_place_exact.ask_prices);

            // Also verify cached + in-place quote overlay (including consecutive same-price BBO qty updates).
            if step % 10 == 0 {
                let q_bid_tick = 9_985 + (next_u64() % 20) as i64;
                let q_ask_tick = q_bid_tick + 1 + (next_u64() % 10) as i64;
                let quote = TopOfBook {
                    symbol: Symbol::new("BTCUSDT"),
                    timestamp: step * 1_000 + 50,
                    sequence: step + 1,
                    bid: BookLevel {
                        price: Price(Decimal::from(q_bid_tick) * dec("0.1")),
                        quantity: Quantity(dec("1.23")),
                    },
                    ask: BookLevel {
                        price: Price(Decimal::from(q_ask_tick) * dec("0.1")),
                        quantity: Quantity(dec("4.56")),
                    },
                    source_venue: Some(VenueId::BINANCE_FUTURES),
                    timestamps: Default::default(),
                };
                let fast_q = book_tick.top_n_with_quote_arc(20, &quote);
                let ref_q = book_tick.top_n_with_quote(20, &quote);
                assert_eq!(fast_q.bid_prices, ref_q.bid_prices);
                assert_eq!(fast_q.bid_quantities, ref_q.bid_quantities);
                assert_eq!(fast_q.ask_prices, ref_q.ask_prices);
                assert_eq!(fast_q.ask_quantities, ref_q.ask_quantities);

                book_exact.fill_top_n_with_quote_into(20, &quote, &mut in_place_quote);
                assert_eq!(in_place_quote.bid_prices, ref_q.bid_prices);
                assert_eq!(in_place_quote.bid_quantities, ref_q.bid_quantities);
                assert_eq!(in_place_quote.ask_prices, ref_q.ask_prices);
                assert_eq!(in_place_quote.ask_quantities, ref_q.ask_quantities);

                // Second quote at same price exercises the O(1) level-0 qty fast path.
                let mut quote2 = quote;
                quote2.sequence += 1;
                quote2.timestamp += 10;
                quote2.bid.quantity = Quantity(dec("7.89"));
                quote2.ask.quantity = Quantity(dec("9.01"));
                let ref_q2 = book_exact.top_n_with_quote(20, &quote2);
                book_exact.fill_top_n_with_quote_into(20, &quote2, &mut in_place_quote);
                assert_eq!(in_place_quote.bid_prices, ref_q2.bid_prices);
                assert_eq!(in_place_quote.bid_quantities, ref_q2.bid_quantities);
                assert_eq!(in_place_quote.ask_prices, ref_q2.ask_prices);
                assert_eq!(in_place_quote.ask_quantities, ref_q2.ask_quantities);
            }
        }
    }
}
