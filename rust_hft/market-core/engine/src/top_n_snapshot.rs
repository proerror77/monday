//! Immutable SoA Top-N orderbook snapshot view with exact `Price`/`Quantity` precision.

#![forbid(unsafe_code)]

use hft_core::{
    Bps, FixedBps, FixedPrice, LocalReceiveTimestamp, Price, Quantity, Symbol, Timestamp,
};
use ports::{BookLevel, BookUpdate, MarketSnapshot};
use rust_decimal::Decimal;
use smallvec::SmallVec;

pub(crate) const INLINE_BOOK_LEVELS: usize = 20;

#[inline]
pub(crate) fn normalize_decimal(value: Decimal) -> Decimal {
    let mut scale = value.scale();
    if scale == 0 {
        return value;
    }
    let m = value.mantissa();
    if m == 0 {
        return Decimal::ZERO;
    }
    let abs = m.unsigned_abs();
    if abs <= u64::MAX as u128 {
        let mut mag = abs as u64;
        if !mag.is_multiple_of(10) {
            return value;
        }
        while scale >= 4 && mag.is_multiple_of(10_000) {
            mag /= 10_000;
            scale -= 4;
        }
        while scale > 0 && mag.is_multiple_of(10) {
            mag /= 10;
            scale -= 1;
        }
        let signed = if m < 0 { -(mag as i128) } else { mag as i128 };
        return Decimal::from_i128_with_scale(signed, scale);
    }
    value.normalize()
}

/// Exact division by 2 without 128-bit `Decimal::checked_div(Decimal::TWO)`.
#[inline]
pub(crate) fn exact_half_decimal(sum: Decimal) -> Option<Decimal> {
    let m = sum.mantissa();
    if m == 0 {
        return Some(Decimal::ZERO);
    }
    let scale = sum.scale();
    if (m & 1) == 0 {
        return Some(normalize_decimal(Decimal::from_i128_with_scale(
            m >> 1,
            scale,
        )));
    }
    if scale < 28 {
        if let Some(scaled) = m.checked_mul(5) {
            if let Ok(d) = Decimal::try_from_i128_with_scale(scaled, scale + 1) {
                // Odd `m` implies `5 * m` ends in digit `5` (never trailing zero).
                return Some(d);
            }
        }
    }
    sum.checked_div(Decimal::TWO).map(normalize_decimal)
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
    pub(crate) fn matches_layout(&self, symbol: &Symbol, levels: usize) -> bool {
        self.top_n == levels && &self.symbol == symbol
    }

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
        exact_half_decimal(sum).map(Price)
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
        let mid = exact_half_decimal(best_bid.checked_add(best_ask)?)?;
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

#[cfg(test)]
mod tests {
    use super::{exact_half_decimal, normalize_decimal};
    use rust_decimal::Decimal;

    #[test]
    fn fast_normalize_and_half_match_std_bit_for_bit() {
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for scale in 0..=14u32 {
            let zero = Decimal::from_i128_with_scale(0, scale);
            assert_eq!(
                normalize_decimal(zero).serialize(),
                zero.normalize().serialize()
            );
            assert_eq!(
                exact_half_decimal(zero).map(|d| d.serialize()),
                zero.checked_div(Decimal::TWO)
                    .map(|d| d.normalize().serialize())
            );
        }

        for _ in 0..2_000 {
            let mag = (next_u64() % 100_000_000_000_000) as i128;
            let signed = if (next_u64() & 1) == 0 { mag } else { -mag };
            let scale = (next_u64() % 12) as u32;
            let d = Decimal::from_i128_with_scale(signed, scale);
            assert_eq!(
                normalize_decimal(d).serialize(),
                d.normalize().serialize(),
                "normalize mismatch for {d}"
            );
            assert_eq!(
                exact_half_decimal(d).map(|x| x.serialize()),
                d.checked_div(Decimal::TWO)
                    .map(|x| x.normalize().serialize()),
                "half mismatch for {d}"
            );
        }
    }
}
