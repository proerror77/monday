//! Read-only full-depth canonical orderbook queries for L2 queue-position simulation.
//!
//! Operates directly on [`CanonicalDepthBook`]'s full reconstructed depth (e.g., Bybit OB200
//! or Binance depth20) without allocating a `TopNSnapshot` or touching the live engine hot path.

#![forbid(unsafe_code)]

use crate::canonical_book::{BookLevels, CanonicalDepthBook};
use crate::markouts_microprice::{MarkoutBbo, MarkoutTop16Book, MARKOUT_TOP_LEVELS};
use crate::top_n_snapshot::normalize_decimal;
use hft_core::{Price, Quantity, RoundingMode, Side};
use ports::TopOfBook;
use rust_decimal::Decimal;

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
                let (&tp, &lq) = match side {
                    Side::Buy => bids.last_key_value()?,
                    Side::Sell => asks.first_key_value()?,
                };
                let p = precision.price_to_decimal(tp).ok()?;
                let q = precision.qty_to_decimal(lq).ok()?;
                Some((Price(p), Quantity(q)))
            }
            BookLevels::ExactDecimal { bids, asks } => match side {
                Side::Buy => bids.last_key_value().map(|(&p, &q)| (p, q)),
                Side::Sell => asks.first_key_value().map(|(&p, &q)| (p, q)),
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
                let (&tp, _) = match side {
                    Side::Buy => bids.first_key_value()?,
                    Side::Sell => asks.last_key_value()?,
                };
                precision.price_to_decimal(tp).ok().map(Price)
            }
            BookLevels::ExactDecimal { bids, asks } => match side {
                Side::Buy => bids.first_key_value().map(|(&p, _)| p),
                Side::Sell => asks.last_key_value().map(|(&p, _)| p),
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
                let side_map = match side {
                    Side::Buy => bids,
                    Side::Sell => asks,
                };
                side_map
                    .get(&tp)
                    .and_then(|&lq| precision.qty_to_decimal(lq).ok())
                    .map_or_else(Quantity::zero, Quantity)
            }
            BookLevels::ExactDecimal { bids, asks } => {
                let side_map = match side {
                    Side::Buy => bids,
                    Side::Sell => asks,
                };
                side_map
                    .get(&limit_price)
                    .copied()
                    .unwrap_or_else(Quantity::zero)
            }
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
            } => match side {
                Side::Buy => {
                    for (&tp, &lq) in bids.iter().rev() {
                        if count >= max_levels {
                            break;
                        }
                        let (Ok(p), Ok(q)) =
                            (precision.price_to_decimal(tp), precision.qty_to_decimal(lq))
                        else {
                            continue;
                        };
                        if strict_bound.is_some_and(|bound| p >= bound.0) {
                            continue;
                        }
                        total += p * q;
                        count += 1;
                    }
                }
                Side::Sell => {
                    for (&tp, &lq) in asks {
                        if count >= max_levels {
                            break;
                        }
                        let (Ok(p), Ok(q)) =
                            (precision.price_to_decimal(tp), precision.qty_to_decimal(lq))
                        else {
                            continue;
                        };
                        if strict_bound.is_some_and(|bound| p <= bound.0) {
                            continue;
                        }
                        total += p * q;
                        count += 1;
                    }
                }
            },
            BookLevels::ExactDecimal { bids, asks } => match side {
                Side::Buy => {
                    for (&p, &q) in bids.iter().rev() {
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
                    for (&p, &q) in asks {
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
                for (&tp, &lq) in bids.iter().rev() {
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
                for (&tp, &lq) in asks {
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
                for (&price, &qty) in bids.iter().rev() {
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
                for (&price, &qty) in asks {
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
}
