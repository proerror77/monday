//! Immutable SoA Top-N orderbook snapshot view with exact `Price`/`Quantity` precision.

#![forbid(unsafe_code)]

use hft_core::{
    Bps, FixedBps, FixedPrice, LocalReceiveTimestamp, Price, Quantity, Symbol, Timestamp,
};
use ports::{BookLevel, BookUpdate, MarketSnapshot};
use rust_decimal::Decimal;
use smallvec::SmallVec;

pub(crate) const INLINE_BOOK_LEVELS: usize = 16;

#[inline]
pub(crate) fn normalize_decimal(value: Decimal) -> Decimal {
    if value.scale() == 0 {
        value
    } else {
        value.normalize()
    }
}

#[inline]
pub(crate) fn is_valid_snapshot_level(level: &BookLevel) -> bool {
    level.price.0 > Decimal::ZERO && level.quantity.0 > Decimal::ZERO
}

#[inline]
pub(crate) fn is_valid_update_level(level: &BookLevel) -> bool {
    level.price.0 > Decimal::ZERO && level.quantity.0 >= Decimal::ZERO
}

/// TopN depth snapshot using SoA layout with exact `Price`/`Quantity` precision.
#[derive(Debug, Clone)]
pub struct TopNSnapshot {
    pub symbol: Symbol,
    pub timestamp: Timestamp,
    /// Actual local receipt of the book/BBO used for this snapshot, not publication time.
    pub local_receive: Option<LocalReceiveTimestamp>,
    pub sequence: u64,
    /// Canonical reconstruction identity, stable across ordinary updates and
    /// snapshots. Zero is reserved for standalone, unbound snapshots.
    pub generation: u64,

    pub bid_prices: SmallVec<[Price; INLINE_BOOK_LEVELS]>,
    pub bid_quantities: SmallVec<[Quantity; INLINE_BOOK_LEVELS]>,
    pub ask_prices: SmallVec<[Price; INLINE_BOOK_LEVELS]>,
    pub ask_quantities: SmallVec<[Quantity; INLINE_BOOK_LEVELS]>,
    /// True when produced by a synthetic overlay rather than an authoritative venue feed.
    pub is_synthetic: bool,
    top_n: usize,
}

impl TopNSnapshot {
    pub fn new(symbol: Symbol, top_n: usize) -> Self {
        Self {
            symbol,
            timestamp: 0,
            local_receive: None,
            sequence: 0,
            generation: 0,
            bid_prices: SmallVec::with_capacity(top_n),
            bid_quantities: SmallVec::with_capacity(top_n),
            ask_prices: SmallVec::with_capacity(top_n),
            ask_quantities: SmallVec::with_capacity(top_n),
            is_synthetic: false,
            top_n,
        }
    }

    pub fn update_from_snapshot(&mut self, snapshot: &MarketSnapshot) {
        self.timestamp = snapshot.timestamp;
        self.local_receive = snapshot.timestamps.local_receive;
        self.sequence = snapshot.sequence;
        self.is_synthetic = snapshot.is_synthetic;

        self.bid_prices.clear();
        self.bid_quantities.clear();
        self.ask_prices.clear();
        self.ask_quantities.clear();

        for level in snapshot
            .bids
            .iter()
            .filter(|level| is_valid_snapshot_level(level))
            .take(self.top_n)
        {
            self.bid_prices
                .push(Price(normalize_decimal(level.price.0)));
            self.bid_quantities
                .push(Quantity(normalize_decimal(level.quantity.0)));
        }

        for level in snapshot
            .asks
            .iter()
            .filter(|level| is_valid_snapshot_level(level))
            .take(self.top_n)
        {
            self.ask_prices
                .push(Price(normalize_decimal(level.price.0)));
            self.ask_quantities
                .push(Quantity(normalize_decimal(level.quantity.0)));
        }
    }

    pub fn apply_update(&mut self, update: &BookUpdate) {
        self.timestamp = update.timestamp;
        self.local_receive = update.timestamps.local_receive;
        self.sequence = update.sequence;
        self.is_synthetic = update.is_synthetic;
        for level in &update.bids {
            Self::apply_level(
                &mut self.bid_prices,
                &mut self.bid_quantities,
                level,
                self.top_n,
                true,
            );
        }
        for level in &update.asks {
            Self::apply_level(
                &mut self.ask_prices,
                &mut self.ask_quantities,
                level,
                self.top_n,
                false,
            );
        }
    }

    #[inline]
    fn apply_level(
        prices: &mut SmallVec<[Price; INLINE_BOOK_LEVELS]>,
        quantities: &mut SmallVec<[Quantity; INLINE_BOOK_LEVELS]>,
        level: &BookLevel,
        top_n: usize,
        descending: bool,
    ) {
        if !is_valid_update_level(level) {
            return;
        }
        let price = Price(normalize_decimal(level.price.0));
        let quantity = Quantity(normalize_decimal(level.quantity.0));
        if let Some(index) = prices.iter().position(|candidate| *candidate == price) {
            if quantity.0.is_zero() {
                prices.remove(index);
                quantities.remove(index);
            } else {
                quantities[index] = quantity;
            }
            return;
        }

        if quantity.0.is_zero() {
            return;
        }

        let index = prices
            .iter()
            .position(|candidate| {
                if descending {
                    *candidate < price
                } else {
                    *candidate > price
                }
            })
            .unwrap_or(prices.len());
        if index >= top_n {
            return;
        }
        prices.insert(index, price);
        quantities.insert(index, quantity);
        if prices.len() > top_n {
            prices.truncate(top_n);
            quantities.truncate(top_n);
        }
    }

    /// Returns `true` when both sides are present and `best_bid >= best_ask`.
    #[inline]
    pub fn is_crossed(&self) -> bool {
        !self.bid_prices.is_empty()
            && !self.ask_prices.is_empty()
            && self.bid_prices[0] >= self.ask_prices[0]
    }

    /// Computes exact midpoint `(best_bid + best_ask) / 2` without 6-dp truncation.
    #[inline]
    pub fn get_mid_price(&self) -> Option<Price> {
        if self.bid_prices.is_empty() || self.ask_prices.is_empty() {
            return None;
        }
        let sum = self.bid_prices[0].0.checked_add(self.ask_prices[0].0)?;
        let mid = sum.checked_div(Decimal::TWO)?;
        Some(Price(normalize_decimal(mid)))
    }

    /// Legacy 6-dp fixed-point midpoint accessor for benchmark compatibility.
    #[inline]
    pub fn get_mid_price_fast(&self) -> Option<FixedPrice> {
        self.get_mid_price().map(FixedPrice::from)
    }

    /// Computes exact spread in basis points `(best_ask - best_bid) / mid * 10_000`.
    #[inline]
    pub fn get_spread_bps(&self) -> Option<Bps> {
        if self.bid_prices.is_empty() || self.ask_prices.is_empty() {
            return None;
        }
        let best_bid = self.bid_prices[0].0;
        let best_ask = self.ask_prices[0].0;
        if best_bid <= Decimal::ZERO {
            return None;
        }
        let mid = best_bid.checked_add(best_ask)?.checked_div(Decimal::TWO)?;
        if mid <= Decimal::ZERO {
            return None;
        }
        let spread = best_ask.checked_sub(best_bid)?;
        let bps = spread
            .checked_mul(Decimal::from(10_000))?
            .checked_div(mid)?;
        Some(Bps(normalize_decimal(bps)))
    }

    /// Legacy 6-dp fixed-point spread accessor.
    #[inline]
    pub fn get_spread_bps_fast(&self) -> Option<FixedBps> {
        self.get_spread_bps().map(FixedBps::from)
    }
}
