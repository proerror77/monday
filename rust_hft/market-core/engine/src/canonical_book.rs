//! Canonical L2 orderbook reconstruction with `TickPrice`/`LotQty` precision
//! and exact non-truncating `Decimal` fallback.
//!
//! Uses exact fixed-point `TickPrice`/`LotQty` storage whenever an
//! `InstrumentPrecision` is registered for `(VenueId, Symbol)`, and exact
//! `Decimal` (`Price`/`Quantity`) fallback otherwise so sub-`$1e-6` altcoin
//! prices never suffer 6-dp truncation.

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

const SMALL_BATCH_STAGING_THRESHOLD: usize = 32;

#[derive(Debug)]
pub(crate) enum BookLevels {
    TickLot {
        precision: InstrumentPrecision,
        bids: BTreeMap<TickPrice, LotQty>,
        asks: BTreeMap<TickPrice, LotQty>,
    },
    ExactDecimal {
        bids: BTreeMap<Price, Quantity>,
        asks: BTreeMap<Price, Quantity>,
    },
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

    fn commit_into(self, side: &mut BTreeMap<P, Q>, is_zero: impl Fn(Q) -> bool) {
        match self {
            Self::Small(entries) => {
                for (price, qty) in entries {
                    if is_zero(qty) {
                        side.remove(&price);
                    } else {
                        side.insert(price, qty);
                    }
                }
            }
            Self::Large(map) => {
                for (price, qty) in map {
                    if is_zero(qty) {
                        side.remove(&price);
                    } else {
                        side.insert(price, qty);
                    }
                }
            }
        }
    }
}

#[inline]
fn is_crossed_map<P: Ord, Q>(bids: &BTreeMap<P, Q>, asks: &BTreeMap<P, Q>) -> bool {
    matches!(
        (bids.keys().next_back(), asks.keys().next()),
        (Some(best_bid), Some(best_ask)) if best_bid >= best_ask
    )
}

#[inline]
fn evict_crossed_opposite_sides<P: Ord + Copy, Q>(
    bids: &mut BTreeMap<P, Q>,
    asks: &mut BTreeMap<P, Q>,
    max_batch_bid: Option<P>,
    min_batch_ask: Option<P>,
) {
    if let Some(max_bid) = max_batch_bid {
        while let Some((&ask_price, _)) = asks.first_key_value() {
            if ask_price <= max_bid {
                asks.pop_first();
            } else {
                break;
            }
        }
    }
    if let Some(min_ask) = min_batch_ask {
        while let Some((&bid_price, _)) = bids.last_key_value() {
            if bid_price >= min_ask {
                bids.pop_last();
            } else {
                break;
            }
        }
    }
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
    let mut bids = BTreeMap::new();
    let mut asks = BTreeMap::new();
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
            bids.insert(price, qty);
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
            asks.insert(price, qty);
        }
    }
    Some(BookLevels::TickLot {
        precision: precision.clone(),
        bids,
        asks,
    })
}

fn build_exact_snapshot_levels(snapshot: &MarketSnapshot) -> BookLevels {
    let mut bids = BTreeMap::new();
    let mut asks = BTreeMap::new();
    for level in &snapshot.bids {
        if is_valid_snapshot_level(level) {
            bids.insert(
                Price(normalize_decimal(level.price.0)),
                Quantity(normalize_decimal(level.quantity.0)),
            );
        }
    }
    for level in &snapshot.asks {
        if is_valid_snapshot_level(level) {
            asks.insert(
                Price(normalize_decimal(level.price.0)),
                Quantity(normalize_decimal(level.quantity.0)),
            );
        }
    }
    BookLevels::ExactDecimal { bids, asks }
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
        let mut tick_bids = BTreeMap::new();
        for (&price, &qty) in bids {
            let Ok(tick_price) = precision.quantize_price(price.0, RoundingMode::Exact) else {
                return;
            };
            let Ok(lot_qty) = precision.quantize_qty(qty.0, RoundingMode::Exact) else {
                return;
            };
            if tick_price.ticks() <= 0 || !lot_qty.is_positive() {
                return;
            }
            tick_bids.insert(tick_price, lot_qty);
        }
        let mut tick_asks = BTreeMap::new();
        for (&price, &qty) in asks {
            let Ok(tick_price) = precision.quantize_price(price.0, RoundingMode::Exact) else {
                return;
            };
            let Ok(lot_qty) = precision.quantize_qty(qty.0, RoundingMode::Exact) else {
                return;
            };
            if tick_price.ticks() <= 0 || !lot_qty.is_positive() {
                return;
            }
            tick_asks.insert(tick_price, lot_qty);
        }
        self.levels = BookLevels::TickLot {
            precision,
            bids: tick_bids,
            asks: tick_asks,
        };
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
        let mut exact_bids = BTreeMap::new();
        for (&tick_price, &lot_qty) in bids {
            if let (Ok(price), Ok(qty)) = (
                precision.price_to_decimal(tick_price),
                precision.qty_to_decimal(lot_qty),
            ) {
                exact_bids.insert(Price(price), Quantity(qty));
            }
        }
        let mut exact_asks = BTreeMap::new();
        for (&tick_price, &lot_qty) in asks {
            if let (Ok(price), Ok(qty)) = (
                precision.price_to_decimal(tick_price),
                precision.qty_to_decimal(lot_qty),
            ) {
                exact_asks.insert(Price(price), Quantity(qty));
            }
        }
        self.levels = BookLevels::ExactDecimal {
            bids: exact_bids,
            asks: exact_asks,
        };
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
        self.timestamp = update.timestamp;
        self.local_receive = update.timestamps.local_receive;
        self.sequence = update.sequence;
        self.is_synthetic = update.is_synthetic;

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
                let was_already_crossed = is_crossed_map(bids, asks);
                let batch_self_crossed = matches!(
                    (max_batch_bid, min_batch_ask),
                    (Some(bid), Some(ask)) if bid >= ask
                );
                staged_bids.commit_into(bids, LotQty::is_zero);
                staged_asks.commit_into(asks, LotQty::is_zero);
                if !batch_self_crossed && !was_already_crossed {
                    evict_crossed_opposite_sides(bids, asks, max_batch_bid, min_batch_ask);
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
            let was_already_crossed = is_crossed_map(bids, asks);
            let batch_self_crossed = matches!(
                (max_batch_bid, min_batch_ask),
                (Some(bid), Some(ask)) if bid >= ask
            );
            staged_bids.commit_into(bids, |q| q.0.is_zero());
            staged_asks.commit_into(asks, |q| q.0.is_zero());
            if !batch_self_crossed && !was_already_crossed {
                evict_crossed_opposite_sides(bids, asks, max_batch_bid, min_batch_ask);
            }
        }
    }

    #[inline]
    pub(crate) fn is_crossed(&self) -> bool {
        match &self.levels {
            BookLevels::TickLot { bids, asks, .. } => is_crossed_map(bids, asks),
            BookLevels::ExactDecimal { bids, asks } => is_crossed_map(bids, asks),
        }
    }

    #[inline]
    #[cfg(test)]
    pub(crate) fn is_tick_lot_backed(&self) -> bool {
        matches!(self.levels, BookLevels::TickLot { .. })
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
                for (&price, &quantity) in bids.iter().rev().take(levels) {
                    if let (Ok(price_dec), Ok(qty_dec)) = (
                        precision.price_to_decimal(price),
                        precision.qty_to_decimal(quantity),
                    ) {
                        snapshot.bid_prices.push(Price(price_dec));
                        snapshot.bid_quantities.push(Quantity(qty_dec));
                    }
                }
                for (&price, &quantity) in asks.iter().take(levels) {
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
                for (&price, &quantity) in bids.iter().rev().take(levels) {
                    snapshot.bid_prices.push(price);
                    snapshot.bid_quantities.push(quantity);
                }
                for (&price, &quantity) in asks.iter().take(levels) {
                    snapshot.ask_prices.push(price);
                    snapshot.ask_quantities.push(quantity);
                }
            }
        }
        snapshot
    }

    /// Publish a real-time BBO over a slower depth image without mutating reconstructed L2.
    /// Levels that contradict the newer BBO are filtered until the depth stream catches up.
    pub(crate) fn top_n_with_quote(&self, levels: usize, quote: &TopOfBook) -> TopNSnapshot {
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
        match &self.levels {
            BookLevels::TickLot {
                precision, bids, ..
            } => {
                for (&tick_price, &lot_qty) in bids.iter().rev() {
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
                for (&price, &quantity) in bids.iter().rev() {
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

        if levels > 0 && ask_price.0 > Decimal::ZERO && ask_quantity.0 > Decimal::ZERO {
            snapshot.ask_prices.push(ask_price);
            snapshot.ask_quantities.push(ask_quantity);
        }
        match &self.levels {
            BookLevels::TickLot {
                precision, asks, ..
            } => {
                for (&tick_price, &lot_qty) in asks {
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
                for (&price, &quantity) in asks {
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

        snapshot
    }
}
