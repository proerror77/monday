//! Read-only full-depth canonical orderbook queries for L2 queue-position simulation.
//!
//! Operates directly on [`CanonicalDepthBook`]'s full reconstructed depth (e.g., Bybit OB200
//! or Binance depth20) without allocating a `TopNSnapshot` or touching the live engine hot path.

#![forbid(unsafe_code)]

use crate::canonical_book::{BookLevels, CanonicalDepthBook};
use crate::markouts_microprice::{MarkoutBbo, MarkoutTop16Book, MARKOUT_TOP_LEVELS};
use crate::top_n_snapshot::{normalize_decimal, INLINE_BOOK_LEVELS};
use hft_core::{LotQty, Price, Quantity, RoundingMode, Side, TickPrice, Timestamp};
use ports::TopOfBook;
use rust_decimal::Decimal;
use smallvec::SmallVec;

/// Zero-conversion integer BBO view directly from a tick-lot [`CanonicalDepthBook`].
///
/// Every metric (`spread_ticks`, `mid_ticks_x2`, `spread_bps_x100`, `obi_ppm`,
/// `bid_notional_tick_lots`, `ask_notional_tick_lots`) executes purely in 64/128-bit integer
/// arithmetic with zero `Decimal` or `f64` conversions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalBboTicks {
    pub bid_ticks: TickPrice,
    pub bid_lots: LotQty,
    pub ask_ticks: TickPrice,
    pub ask_lots: LotQty,
    pub sequence: u64,
    pub timestamp: Timestamp,
    pub generation: u64,
}

impl CanonicalBboTicks {
    #[inline]
    pub const fn is_crossed(&self) -> bool {
        TickPrice::is_crossed(self.bid_ticks, self.ask_ticks)
    }

    #[inline]
    pub const fn spread_ticks(&self) -> Option<i64> {
        TickPrice::spread_ticks(self.bid_ticks, self.ask_ticks)
    }

    #[inline]
    pub const fn mid_ticks_floor(&self) -> TickPrice {
        TickPrice::mid_floor(self.bid_ticks, self.ask_ticks)
    }

    /// Exact `2 * mid_ticks = bid_ticks + ask_ticks` without division truncation.
    #[inline]
    pub const fn mid_ticks_x2(&self) -> Option<i128> {
        (self.bid_ticks.0 as i128).checked_add(self.ask_ticks.0 as i128)
    }

    /// Exact integer spread in hundredths of a basis point (`0.01 bps`, i.e. `1e-6`):
    /// `floor((ask - bid) * 2_000_000 / (bid + ask))`.
    #[inline]
    pub const fn spread_bps_x100(&self) -> Option<i64> {
        let mid_x2 = match self.mid_ticks_x2() {
            Some(v) if v > 0 => v,
            _ => return None,
        };
        let spread = (self.ask_ticks.0 as i128) - (self.bid_ticks.0 as i128);
        let scaled = match spread.checked_mul(2_000_000) {
            Some(v) => v,
            None => return None,
        };
        let result = scaled / mid_x2;
        if result < i64::MIN as i128 || result > i64::MAX as i128 {
            return None;
        }
        Some(result as i64)
    }

    /// Exact top-of-book order imbalance in parts-per-million (`-1_000_000..=1_000_000`):
    /// `(bid_lots - ask_lots) * 1_000_000 / (bid_lots + ask_lots)`.
    #[inline]
    pub const fn obi_ppm(&self) -> Option<i64> {
        let total = match (self.bid_lots.0 as i128).checked_add(self.ask_lots.0 as i128) {
            Some(v) if v > 0 => v,
            _ => return None,
        };
        let diff = (self.bid_lots.0 as i128) - (self.ask_lots.0 as i128);
        let scaled = match diff.checked_mul(1_000_000) {
            Some(v) => v,
            None => return None,
        };
        Some((scaled / total) as i64)
    }

    #[inline]
    pub const fn bid_notional_tick_lots(&self) -> i128 {
        self.bid_ticks.tick_lot_product_i128(self.bid_lots)
    }

    #[inline]
    pub const fn ask_notional_tick_lots(&self) -> i128 {
        self.ask_ticks.tick_lot_product_i128(self.ask_lots)
    }
}

/// Stack-allocated Top-N integer `(TickPrice, LotQty)` levels read directly from a tick-lot
/// [`CanonicalDepthBook`] without `i64 -> Decimal` conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalTopNTicks {
    pub bids: SmallVec<[(TickPrice, LotQty); INLINE_BOOK_LEVELS]>,
    pub asks: SmallVec<[(TickPrice, LotQty); INLINE_BOOK_LEVELS]>,
    pub sequence: u64,
    pub timestamp: Timestamp,
    pub generation: u64,
}

impl CanonicalTopNTicks {
    #[inline]
    pub fn bbo(&self) -> Option<CanonicalBboTicks> {
        let &(bid_ticks, bid_lots) = self.bids.first()?;
        let &(ask_ticks, ask_lots) = self.asks.first()?;
        Some(CanonicalBboTicks {
            bid_ticks,
            bid_lots,
            ask_ticks,
            ask_lots,
            sequence: self.sequence,
            timestamp: self.timestamp,
            generation: self.generation,
        })
    }
}

/// Point-in-time read-only view of full canonical L2 depth at a target limit price.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalL2Probe {
    pub best_bid: Option<(Price, Quantity)>,
    pub best_ask: Option<(Price, Quantity)>,
    pub deepest_same_side_price: Option<Price>,
    pub same_side_level_qty: Quantity,
    pub same_side_top10_usd: Decimal,
    pub is_synthetic: bool,
    pub is_crossed: bool,
}

impl CanonicalDepthBook {
    /// Query full reconstructed L2 depth for `(side, limit_price)`, incorporating an optional
    /// same-sequence or newer `quote_overlay` consistently with [`Self::top_n_with_quote`].
    pub(crate) fn probe_l2_depth(
        &self,
        side: Side,
        limit_price: Price,
        quote_overlay: Option<&TopOfBook>,
    ) -> CanonicalL2Probe {
        let active_quote = quote_overlay.filter(|q| q.sequence >= self.sequence);
        if self.is_synthetic {
            return CanonicalL2Probe {
                best_bid: None,
                best_ask: None,
                deepest_same_side_price: None,
                same_side_level_qty: Quantity::zero(),
                same_side_top10_usd: Decimal::ZERO,
                is_synthetic: true,
                is_crossed: false,
            };
        }

        let norm_limit = Price(normalize_decimal(limit_price.0));
        if let Some(quote) = active_quote {
            let q_bid_px = Price(normalize_decimal(quote.bid.price.0));
            let q_bid_qty = Quantity(normalize_decimal(quote.bid.quantity.0));
            let q_ask_px = Price(normalize_decimal(quote.ask.price.0));
            let q_ask_qty = Quantity(normalize_decimal(quote.ask.quantity.0));
            let best_bid = (q_bid_px.0 > Decimal::ZERO && q_bid_qty.0 > Decimal::ZERO)
                .then_some((q_bid_px, q_bid_qty));
            let best_ask = (q_ask_px.0 > Decimal::ZERO && q_ask_qty.0 > Decimal::ZERO)
                .then_some((q_ask_px, q_ask_qty));
            let is_crossed = matches!(
                (best_bid, best_ask),
                (Some((bid, _)), Some((ask, _))) if bid >= ask
            );

            let (deepest_same_side_price, same_side_level_qty, same_side_top10_usd) = match side {
                Side::Buy => match best_bid {
                    Some((bp, bq)) => {
                        let lvl_qty = if norm_limit > bp {
                            Quantity::zero()
                        } else if norm_limit == bp {
                            bq
                        } else {
                            self.exact_side_qty(Side::Buy, norm_limit)
                        };
                        let deepest = self
                            .deepest_level_price(Side::Buy)
                            .filter(|p| *p < bp)
                            .or(Some(bp));
                        let top10 =
                            bp.0 * bq.0 + self.top_n_side_notional_usd(Side::Buy, 9, Some(bp));
                        (deepest, lvl_qty, top10)
                    }
                    None => (
                        self.deepest_level_price(Side::Buy),
                        self.exact_side_qty(Side::Buy, norm_limit),
                        self.top_n_side_notional_usd(Side::Buy, 10, None),
                    ),
                },
                Side::Sell => match best_ask {
                    Some((ap, aq)) => {
                        let lvl_qty = if norm_limit < ap {
                            Quantity::zero()
                        } else if norm_limit == ap {
                            aq
                        } else {
                            self.exact_side_qty(Side::Sell, norm_limit)
                        };
                        let deepest = self
                            .deepest_level_price(Side::Sell)
                            .filter(|p| *p > ap)
                            .or(Some(ap));
                        let top10 =
                            ap.0 * aq.0 + self.top_n_side_notional_usd(Side::Sell, 9, Some(ap));
                        (deepest, lvl_qty, top10)
                    }
                    None => (
                        self.deepest_level_price(Side::Sell),
                        self.exact_side_qty(Side::Sell, norm_limit),
                        self.top_n_side_notional_usd(Side::Sell, 10, None),
                    ),
                },
            };

            return CanonicalL2Probe {
                best_bid,
                best_ask,
                deepest_same_side_price,
                same_side_level_qty,
                same_side_top10_usd,
                is_synthetic: false,
                is_crossed,
            };
        }

        CanonicalL2Probe {
            best_bid: self.best_level(Side::Buy),
            best_ask: self.best_level(Side::Sell),
            deepest_same_side_price: self.deepest_level_price(side),
            same_side_level_qty: self.exact_side_qty(side, norm_limit),
            same_side_top10_usd: self.top_n_side_notional_usd(side, 10, None),
            is_synthetic: false,
            is_crossed: self.is_crossed(),
        }
    }

    fn best_level(&self, side: Side) -> Option<(Price, Quantity)> {
        match &self.levels {
            BookLevels::TickLot {
                precision,
                bids,
                asks,
            } => {
                let (tp, lq) = match side {
                    Side::Buy => bids.best()?,
                    Side::Sell => asks.best()?,
                };
                let p = precision.price_to_decimal(tp).ok()?;
                let q = precision.qty_to_decimal(lq).ok()?;
                Some((Price(p), Quantity(q)))
            }
            BookLevels::ExactDecimal { bids, asks } => match side {
                Side::Buy => bids.best(),
                Side::Sell => asks.best(),
            },
        }
    }

    fn deepest_level_price(&self, side: Side) -> Option<Price> {
        match &self.levels {
            BookLevels::TickLot {
                precision,
                bids,
                asks,
            } => {
                let (tp, _) = match side {
                    Side::Buy => bids.deepest()?,
                    Side::Sell => asks.deepest()?,
                };
                precision.price_to_decimal(tp).ok().map(Price)
            }
            BookLevels::ExactDecimal { bids, asks } => match side {
                Side::Buy => bids.deepest().map(|(p, _)| p),
                Side::Sell => asks.deepest().map(|(p, _)| p),
            },
        }
    }

    fn exact_side_qty(&self, side: Side, limit_price: Price) -> Quantity {
        match &self.levels {
            BookLevels::TickLot {
                precision,
                bids,
                asks,
            } => {
                let Ok(tp) = precision.quantize_price(limit_price.0, RoundingMode::Exact) else {
                    return Quantity::zero();
                };
                let lq = match side {
                    Side::Buy => bids.get(tp),
                    Side::Sell => asks.get(tp),
                };
                lq.and_then(|lq| precision.qty_to_decimal(lq).ok())
                    .map_or_else(Quantity::zero, Quantity)
            }
            BookLevels::ExactDecimal { bids, asks } => match side {
                Side::Buy => bids.get(limit_price).unwrap_or_else(Quantity::zero),
                Side::Sell => asks.get(limit_price).unwrap_or_else(Quantity::zero),
            },
        }
    }

    fn top_n_side_notional_usd(
        &self,
        side: Side,
        max_levels: usize,
        strict_bound: Option<Price>,
    ) -> Decimal {
        if max_levels == 0 {
            return Decimal::ZERO;
        }
        let mut total = Decimal::ZERO;
        let mut count = 0usize;
        match &self.levels {
            BookLevels::TickLot {
                precision,
                bids,
                asks,
            } => {
                // Fast path: accumulate `sum(ticks * lots)` in `i128` and convert once at the end
                // instead of executing 3x 128-bit `Decimal` multiplications per depth level.
                let mut acc_tick_lots: i128 = 0;
                let mut overflowed = false;
                let bound_tick = strict_bound.and_then(|bound| match side {
                    Side::Buy => precision.quantize_price(bound.0, RoundingMode::Floor).ok(),
                    Side::Sell => precision.quantize_price(bound.0, RoundingMode::Ceil).ok(),
                });
                let exact_bound_matches_tick = match (strict_bound, bound_tick) {
                    (Some(bound), Some(bt)) => {
                        precision.price_to_decimal(bt).is_ok_and(|d| d == bound.0)
                    }
                    _ => false,
                };
                let iter = match side {
                    Side::Buy => bids.iter_best_to_worst(),
                    Side::Sell => asks.iter_best_to_worst(),
                };
                for &(tp, lq) in iter {
                    if count >= max_levels {
                        break;
                    }
                    if let Some(bound) = strict_bound {
                        let skip = match (bound_tick, exact_bound_matches_tick, side) {
                            (Some(bt), true, Side::Buy) => tp >= bt,
                            (Some(bt), true, Side::Sell) => tp <= bt,
                            _ => match precision.price_to_decimal(tp) {
                                Ok(p) => match side {
                                    Side::Buy => p >= bound.0,
                                    Side::Sell => p <= bound.0,
                                },
                                Err(_) => true,
                            },
                        };
                        if skip {
                            continue;
                        }
                    }
                    let prod = tp.tick_lot_product_i128(lq);
                    match acc_tick_lots.checked_add(prod) {
                        Some(next) => acc_tick_lots = next,
                        None => {
                            overflowed = true;
                            break;
                        }
                    }
                    count += 1;
                }
                if !overflowed {
                    if let Some(exact) = precision.tick_lot_sum_to_decimal(acc_tick_lots) {
                        return exact;
                    }
                }
                // Overflow fallback: exact per-level Decimal accumulation.
                count = 0;
                let fallback_iter = match side {
                    Side::Buy => bids.iter_best_to_worst(),
                    Side::Sell => asks.iter_best_to_worst(),
                };
                for &(tp, lq) in fallback_iter {
                    if count >= max_levels {
                        break;
                    }
                    let (Ok(p), Ok(q)) =
                        (precision.price_to_decimal(tp), precision.qty_to_decimal(lq))
                    else {
                        continue;
                    };
                    if strict_bound.is_some_and(|bound| match side {
                        Side::Buy => p >= bound.0,
                        Side::Sell => p <= bound.0,
                    }) {
                        continue;
                    }
                    total += p * q;
                    count += 1;
                }
            }
            BookLevels::ExactDecimal { bids, asks } => match side {
                Side::Buy => {
                    for &(p, q) in bids.iter_best_to_worst() {
                        if count >= max_levels {
                            break;
                        }
                        if strict_bound.is_some_and(|bound| p >= bound) {
                            continue;
                        }
                        total += p.0 * q.0;
                        count += 1;
                    }
                }
                Side::Sell => {
                    for &(p, q) in asks.iter_best_to_worst() {
                        if count >= max_levels {
                            break;
                        }
                        if strict_bound.is_some_and(|bound| p <= bound) {
                            continue;
                        }
                        total += p.0 * q.0;
                        count += 1;
                    }
                }
            },
        }
        total
    }

    /// Fast-path O(1) BBO reader used when `AccountLedger` has zero resting GTC/PostOnly orders,
    /// avoiding 16-level stack array initialization while remaining bit-identical to
    /// [`Self::top16_for_markout`].
    #[inline]
    pub(crate) fn best_bbo_for_markout(&self, quote_overlay: Option<&TopOfBook>) -> MarkoutBbo {
        let active_quote = quote_overlay.filter(|q| q.sequence >= self.sequence);
        let timestamp = active_quote.map_or(self.timestamp, |q| q.timestamp);
        if self.is_synthetic {
            return MarkoutBbo {
                timestamp,
                is_synthetic: true,
                bbo: None,
            };
        }
        let (best_bid, best_ask) = if let Some(quote) = active_quote {
            let q_bid_px = Price(normalize_decimal(quote.bid.price.0));
            let q_bid_qty = Quantity(normalize_decimal(quote.bid.quantity.0));
            let q_ask_px = Price(normalize_decimal(quote.ask.price.0));
            let q_ask_qty = Quantity(normalize_decimal(quote.ask.quantity.0));
            let bid = if q_bid_px.0 > Decimal::ZERO && q_bid_qty.0 > Decimal::ZERO {
                Some((q_bid_px, q_bid_qty))
            } else {
                self.best_level(Side::Buy)
            };
            let ask = if q_ask_px.0 > Decimal::ZERO && q_ask_qty.0 > Decimal::ZERO {
                Some((q_ask_px, q_ask_qty))
            } else {
                self.best_level(Side::Sell)
            };
            (bid, ask)
        } else {
            (self.best_level(Side::Buy), self.best_level(Side::Sell))
        };
        let bbo = match (best_bid, best_ask) {
            (Some((bp, bq)), Some((ap, aq)))
                if bp.0 > Decimal::ZERO
                    && bq.0 > Decimal::ZERO
                    && ap.0 > Decimal::ZERO
                    && aq.0 > Decimal::ZERO
                    && bp < ap =>
            {
                Some((bp, bq, ap, aq))
            }
            _ => None,
        };
        MarkoutBbo {
            timestamp,
            is_synthetic: false,
            bbo,
        }
    }

    /// Zero-allocation stack-only Top-16 L2 depth snapshot for own-order-excluded fill markouts,
    /// incorporating any same-sequence or newer `quote_overlay` consistently with
    /// [`Self::probe_l2_depth`] and [`Self::top_n_with_quote`].
    pub(crate) fn top16_for_markout(&self, quote_overlay: Option<&TopOfBook>) -> MarkoutTop16Book {
        let active_quote = quote_overlay.filter(|q| q.sequence >= self.sequence);
        let timestamp = active_quote.map_or(self.timestamp, |q| q.timestamp);
        if self.is_synthetic {
            return MarkoutTop16Book::empty(timestamp, true);
        }

        let mut out = MarkoutTop16Book::empty(timestamp, false);
        let mut bid_upper_bound: Option<Price> = None;
        let mut ask_lower_bound: Option<Price> = None;

        if let Some(quote) = active_quote {
            let q_bid_px = Price(normalize_decimal(quote.bid.price.0));
            let q_bid_qty = Quantity(normalize_decimal(quote.bid.quantity.0));
            let q_ask_px = Price(normalize_decimal(quote.ask.price.0));
            let q_ask_qty = Quantity(normalize_decimal(quote.ask.quantity.0));
            if q_bid_px.0 > Decimal::ZERO && q_bid_qty.0 > Decimal::ZERO {
                out.push_bid(q_bid_px, q_bid_qty);
                bid_upper_bound = Some(q_bid_px);
            }
            if q_ask_px.0 > Decimal::ZERO && q_ask_qty.0 > Decimal::ZERO {
                out.push_ask(q_ask_px, q_ask_qty);
                ask_lower_bound = Some(q_ask_px);
            }
        }

        match &self.levels {
            BookLevels::TickLot {
                precision,
                bids,
                asks,
            } => {
                for &(tp, lq) in bids.iter_best_to_worst() {
                    if out.bid_len >= MARKOUT_TOP_LEVELS {
                        break;
                    }
                    let (Ok(p), Ok(q)) =
                        (precision.price_to_decimal(tp), precision.qty_to_decimal(lq))
                    else {
                        continue;
                    };
                    let price = Price(p);
                    if bid_upper_bound.is_some_and(|bound| price >= bound) {
                        continue;
                    }
                    if p > Decimal::ZERO && q > Decimal::ZERO {
                        out.push_bid(price, Quantity(q));
                    }
                }
                for &(tp, lq) in asks.iter_best_to_worst() {
                    if out.ask_len >= MARKOUT_TOP_LEVELS {
                        break;
                    }
                    let (Ok(p), Ok(q)) =
                        (precision.price_to_decimal(tp), precision.qty_to_decimal(lq))
                    else {
                        continue;
                    };
                    let price = Price(p);
                    if ask_lower_bound.is_some_and(|bound| price <= bound) {
                        continue;
                    }
                    if p > Decimal::ZERO && q > Decimal::ZERO {
                        out.push_ask(price, Quantity(q));
                    }
                }
            }
            BookLevels::ExactDecimal { bids, asks } => {
                for &(price, qty) in bids.iter_best_to_worst() {
                    if out.bid_len >= MARKOUT_TOP_LEVELS {
                        break;
                    }
                    if bid_upper_bound.is_some_and(|bound| price >= bound) {
                        continue;
                    }
                    if price.0 > Decimal::ZERO && qty.0 > Decimal::ZERO {
                        out.push_bid(price, qty);
                    }
                }
                for &(price, qty) in asks.iter_best_to_worst() {
                    if out.ask_len >= MARKOUT_TOP_LEVELS {
                        break;
                    }
                    if ask_lower_bound.is_some_and(|bound| price <= bound) {
                        continue;
                    }
                    if price.0 > Decimal::ZERO && qty.0 > Decimal::ZERO {
                        out.push_ask(price, qty);
                    }
                }
            }
        }

        out
    }

    /// O(1) direct integer BBO reader on tick-lot books (zero `i64 -> Decimal` conversion).
    /// Returns `None` for synthetic, empty, or `ExactDecimal`-fallback books, or if an active
    /// `quote_overlay` is off-grid for the registered `InstrumentPrecision`.
    #[inline]
    pub(crate) fn bbo_ticks(&self, quote_overlay: Option<&TopOfBook>) -> Option<CanonicalBboTicks> {
        if self.is_synthetic {
            return None;
        }
        let BookLevels::TickLot {
            precision,
            bids,
            asks,
        } = &self.levels
        else {
            return None;
        };
        let active_quote = quote_overlay.filter(|q| q.sequence >= self.sequence);
        let (sequence, timestamp, (bid_ticks, bid_lots), (ask_ticks, ask_lots)) =
            if let Some(quote) = active_quote {
                let bid =
                    if quote.bid.price.0 > Decimal::ZERO && quote.bid.quantity.0 > Decimal::ZERO {
                        let bp = precision
                            .quantize_price(quote.bid.price.0, RoundingMode::Exact)
                            .ok()?;
                        let bq = precision
                            .quantize_qty(quote.bid.quantity.0, RoundingMode::Exact)
                            .ok()?;
                        (bp, bq)
                    } else {
                        bids.best()?
                    };
                let ask =
                    if quote.ask.price.0 > Decimal::ZERO && quote.ask.quantity.0 > Decimal::ZERO {
                        let ap = precision
                            .quantize_price(quote.ask.price.0, RoundingMode::Exact)
                            .ok()?;
                        let aq = precision
                            .quantize_qty(quote.ask.quantity.0, RoundingMode::Exact)
                            .ok()?;
                        (ap, aq)
                    } else {
                        asks.best()?
                    };
                (quote.sequence, quote.timestamp, bid, ask)
            } else {
                (self.sequence, self.timestamp, bids.best()?, asks.best()?)
            };
        Some(CanonicalBboTicks {
            bid_ticks,
            bid_lots,
            ask_ticks,
            ask_lots,
            sequence,
            timestamp,
            generation: self.generation,
        })
    }

    /// Direct stack-allocated Top-N integer `(TickPrice, LotQty)` levels on tick-lot books.
    /// Returns `None` for synthetic or `ExactDecimal`-fallback books, or if an active
    /// `quote_overlay` is off-grid for the registered `InstrumentPrecision`.
    pub(crate) fn top_n_ticks(
        &self,
        max_levels: usize,
        quote_overlay: Option<&TopOfBook>,
    ) -> Option<CanonicalTopNTicks> {
        if self.is_synthetic {
            return None;
        }
        let BookLevels::TickLot {
            precision,
            bids,
            asks,
        } = &self.levels
        else {
            return None;
        };
        let active_quote = quote_overlay.filter(|q| q.sequence >= self.sequence);
        let mut out_bids = SmallVec::with_capacity(max_levels.min(INLINE_BOOK_LEVELS));
        let mut out_asks = SmallVec::with_capacity(max_levels.min(INLINE_BOOK_LEVELS));
        let mut bid_upper_bound: Option<TickPrice> = None;
        let mut ask_lower_bound: Option<TickPrice> = None;
        let (sequence, timestamp) = if let Some(quote) = active_quote {
            if max_levels > 0
                && quote.bid.price.0 > Decimal::ZERO
                && quote.bid.quantity.0 > Decimal::ZERO
            {
                let bp = precision
                    .quantize_price(quote.bid.price.0, RoundingMode::Exact)
                    .ok()?;
                let bq = precision
                    .quantize_qty(quote.bid.quantity.0, RoundingMode::Exact)
                    .ok()?;
                out_bids.push((bp, bq));
                bid_upper_bound = Some(bp);
            }
            if max_levels > 0
                && quote.ask.price.0 > Decimal::ZERO
                && quote.ask.quantity.0 > Decimal::ZERO
            {
                let ap = precision
                    .quantize_price(quote.ask.price.0, RoundingMode::Exact)
                    .ok()?;
                let aq = precision
                    .quantize_qty(quote.ask.quantity.0, RoundingMode::Exact)
                    .ok()?;
                out_asks.push((ap, aq));
                ask_lower_bound = Some(ap);
            }
            (quote.sequence, quote.timestamp)
        } else {
            (self.sequence, self.timestamp)
        };
        for &(tp, lq) in bids.iter_best_to_worst() {
            if out_bids.len() >= max_levels {
                break;
            }
            if bid_upper_bound.is_some_and(|bound| tp >= bound) {
                continue;
            }
            out_bids.push((tp, lq));
        }
        for &(tp, lq) in asks.iter_best_to_worst() {
            if out_asks.len() >= max_levels {
                break;
            }
            if ask_lower_bound.is_some_and(|bound| tp <= bound) {
                continue;
            }
            out_asks.push((tp, lq));
        }
        Some(CanonicalTopNTicks {
            bids: out_bids,
            asks: out_asks,
            sequence,
            timestamp,
            generation: self.generation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hft_core::{DecimalStep, InstrumentPrecision, LotQty, Symbol, VenueId};
    use ports::{BookLevel, MarketSnapshot, TopOfBook};
    use std::str::FromStr;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).expect("dec")
    }

    fn snap(
        bids: &[(&str, &str)],
        asks: &[(&str, &str)],
        seq: u64,
        synthetic: bool,
    ) -> MarketSnapshot {
        MarketSnapshot {
            symbol: Symbol::new("SOLUSDT"),
            timestamp: 1_000,
            bids: bids
                .iter()
                .map(|(p, q)| BookLevel {
                    price: Price(dec(p)),
                    quantity: Quantity(dec(q)),
                })
                .collect(),
            asks: asks
                .iter()
                .map(|(p, q)| BookLevel {
                    price: Price(dec(p)),
                    quantity: Quantity(dec(q)),
                })
                .collect(),
            sequence: seq,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
            provider_identity: None,
            is_synthetic: synthetic,
        }
    }

    #[test]
    fn canonical_probe_covers_tick_lot_exact_decimal_quote_overlay_and_synthetic() {
        let prec = InstrumentPrecision::new(
            DecimalStep::from_str_exact("0.01").unwrap(),
            DecimalStep::from_str_exact("0.1").unwrap(),
            LotQty(1),
            None,
            Decimal::ZERO,
            None,
        )
        .unwrap();
        let s = snap(
            &[("100.00", "10.0"), ("99.90", "25.0"), ("98.00", "40.0")],
            &[("100.10", "12.0"), ("101.00", "30.0")],
            10,
            false,
        );
        for maybe_prec in [Some(&prec), None] {
            let book = CanonicalDepthBook::from_snapshot(&s, 1, maybe_prec);
            let p_deep = book.probe_l2_depth(Side::Buy, Price(dec("98.00")), None);
            assert!(!p_deep.is_synthetic && !p_deep.is_crossed);
            assert_eq!(p_deep.deepest_same_side_price, Some(Price(dec("98.00"))));
            assert_eq!(p_deep.same_side_level_qty, Quantity(dec("40.0")));
            assert_eq!(
                p_deep.same_side_top10_usd,
                dec("100.00") * dec("10.0")
                    + dec("99.90") * dec("25.0")
                    + dec("98.00") * dec("40.0")
            );

            // Newer quote overlay overrides BBO and filters canonical bids >= quote.bid.
            let quote = TopOfBook {
                symbol: Symbol::new("SOLUSDT"),
                timestamp: 1_100,
                bid: BookLevel {
                    price: Price(dec("99.95")),
                    quantity: Quantity(dec("5.0")),
                },
                ask: BookLevel {
                    price: Price(dec("100.05")),
                    quantity: Quantity(dec("8.0")),
                },
                sequence: 11,
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: Default::default(),
            };
            let p_old_top = book.probe_l2_depth(Side::Buy, Price(dec("100.00")), Some(&quote));
            assert_eq!(p_old_top.same_side_level_qty, Quantity::zero());
            assert_eq!(
                p_old_top.best_bid,
                Some((Price(dec("99.95")), Quantity(dec("5.0"))))
            );
            let p_new_top = book.probe_l2_depth(Side::Buy, Price(dec("99.95")), Some(&quote));
            assert_eq!(p_new_top.same_side_level_qty, Quantity(dec("5.0")));
            let p_below = book.probe_l2_depth(Side::Buy, Price(dec("99.90")), Some(&quote));
            assert_eq!(p_below.same_side_level_qty, Quantity(dec("25.0")));

            // P2-2: Same-sequence quote overlay (sequence == book.sequence) must also apply
            // consistently with AggregationEngine / top_n_with_quote, while strictly older
            // quotes (sequence < book.sequence) remain ignored.
            let mut same_seq_quote = quote.clone();
            same_seq_quote.sequence = 10;
            let p_same_seq =
                book.probe_l2_depth(Side::Buy, Price(dec("99.95")), Some(&same_seq_quote));
            assert_eq!(
                p_same_seq.best_bid,
                Some((Price(dec("99.95")), Quantity(dec("5.0"))))
            );
            assert_eq!(p_same_seq.same_side_level_qty, Quantity(dec("5.0")));

            let mut stale_quote = quote;
            stale_quote.sequence = 9;
            let p_stale = book.probe_l2_depth(Side::Buy, Price(dec("100.00")), Some(&stale_quote));
            assert_eq!(
                p_stale.best_bid,
                Some((Price(dec("100.00")), Quantity(dec("10.0"))))
            );
            assert_eq!(p_stale.same_side_level_qty, Quantity(dec("10.0")));
        }

        let synth = CanonicalDepthBook::from_snapshot(
            &snap(&[("100", "1")], &[("101", "1")], 1, true),
            1,
            None,
        );
        assert!(
            synth
                .probe_l2_depth(Side::Buy, Price(dec("100")), None)
                .is_synthetic
        );
    }

    #[test]
    fn direct_tick_lot_bbo_and_top_n_views_match_exact_decimal_with_zero_conversions() {
        let prec = InstrumentPrecision::new(
            DecimalStep::from_str_exact("0.01").unwrap(),
            DecimalStep::from_str_exact("0.1").unwrap(),
            LotQty::from_lots(1),
            None,
            Decimal::ZERO,
            None,
        )
        .unwrap();
        let s = snap(
            &[("100.00", "12.0"), ("99.90", "25.0"), ("98.00", "40.0")],
            &[("100.10", "4.0"), ("101.00", "30.0")],
            10,
            false,
        );
        let tick_book = CanonicalDepthBook::from_snapshot(&s, 7, Some(&prec));
        let dec_book = CanonicalDepthBook::from_snapshot(&s, 7, None);

        // ExactDecimal fallback returns None for direct integer tick views.
        assert!(dec_book.bbo_ticks(None).is_none());
        assert!(dec_book.top_n_ticks(5, None).is_none());

        let bbo = tick_book.bbo_ticks(None).expect("tick-lot bbo");
        assert!(!bbo.is_crossed());
        assert_eq!(bbo.bid_ticks, TickPrice::from_ticks(10_000));
        assert_eq!(bbo.bid_lots, LotQty::from_lots(120));
        assert_eq!(bbo.ask_ticks, TickPrice::from_ticks(10_010));
        assert_eq!(bbo.ask_lots, LotQty::from_lots(40));
        assert_eq!(bbo.spread_ticks(), Some(10));
        assert_eq!(bbo.mid_ticks_x2(), Some(20_010));
        assert_eq!(bbo.mid_ticks_floor(), TickPrice::from_ticks(10_005));
        // (100.10 - 100.00) / 100.05 * 10_000 = 9.995002... bps -> 999 in 0.01-bps units.
        assert_eq!(bbo.spread_bps_x100(), Some(999));
        // (120 - 40) / (120 + 40) = +0.5 -> +500_000 ppm.
        assert_eq!(bbo.obi_ppm(), Some(500_000));
        assert_eq!(bbo.bid_notional_tick_lots(), 1_200_000);
        assert_eq!(bbo.ask_notional_tick_lots(), 400_400);

        let top = tick_book.top_n_ticks(2, None).expect("top 2 ticks");
        assert_eq!(top.bids.len(), 2);
        assert_eq!(top.asks.len(), 2);
        assert_eq!(top.bbo(), Some(bbo));
        assert_eq!(
            top.bids[1],
            (TickPrice::from_ticks(9_990), LotQty::from_lots(250))
        );

        // Newer quote overlay overrides BBO and filters levels >= bid / <= ask.
        let quote = TopOfBook {
            symbol: Symbol::new("SOLUSDT"),
            timestamp: 1_200,
            bid: BookLevel {
                price: Price(dec("99.95")),
                quantity: Quantity(dec("5.0")),
            },
            ask: BookLevel {
                price: Price(dec("100.05")),
                quantity: Quantity(dec("5.0")),
            },
            sequence: 11,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
        };
        let overlaid_bbo = tick_book.bbo_ticks(Some(&quote)).expect("overlaid bbo");
        assert_eq!(overlaid_bbo.bid_ticks, TickPrice::from_ticks(9_995));
        assert_eq!(overlaid_bbo.ask_ticks, TickPrice::from_ticks(10_005));
        assert_eq!(overlaid_bbo.obi_ppm(), Some(0));
        let overlaid_top = tick_book
            .top_n_ticks(3, Some(&quote))
            .expect("overlaid top");
        assert_eq!(overlaid_top.bids[0].0, TickPrice::from_ticks(9_995));
        assert_eq!(overlaid_top.bids[1].0, TickPrice::from_ticks(9_990));
        assert_eq!(overlaid_top.bids[2].0, TickPrice::from_ticks(9_800));

        // Integer-accumulated `top_n_side_notional_usd` must match ExactDecimal bit-for-bit.
        for side in [Side::Buy, Side::Sell] {
            let p_tick = tick_book.probe_l2_depth(side, Price(dec("100.00")), Some(&quote));
            let p_dec = dec_book.probe_l2_depth(side, Price(dec("100.00")), Some(&quote));
            assert_eq!(p_tick.same_side_top10_usd, p_dec.same_side_top10_usd);
        }
    }
}
