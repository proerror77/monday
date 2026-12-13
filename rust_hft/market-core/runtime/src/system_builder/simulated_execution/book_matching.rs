//! Runtime boundary for the shared displayed-liquidity matcher and L2 queue observations.
//!
//! The matching state and consumption rules live in `hft-core`; this module
//! converts engine-owned snapshots and canonical probes into simulator views.

#![forbid(unsafe_code)]

use std::collections::HashMap;

use engine::aggregation::{AggregationEngine, TopNSnapshot};
use engine::CanonicalL2Probe;
use hft_core::{
    BookBudget, DisplayedBookLevel, DisplayedBookSnapshot, Price, Quantity, Side, Symbol,
    Timestamp, VenueId, VenueSymbol,
};
use ports::MarketEvent;
use rust_decimal::Decimal;

use super::virtual_clock::QuoteFallback;

pub(super) fn displayed_snapshot(book: &TopNSnapshot) -> Option<DisplayedBookSnapshot> {
    if book.is_synthetic
        || book.bid_prices.len() != book.bid_quantities.len()
        || book.ask_prices.len() != book.ask_quantities.len()
    {
        return None;
    }
    Some(
        DisplayedBookSnapshot::new(
            book.sequence,
            book.generation,
            book.local_receive
                .map(|timestamp| timestamp.as_micros())
                .unwrap_or_default(),
            book.bid_prices
                .iter()
                .zip(&book.bid_quantities)
                .map(|(price, quantity)| DisplayedBookLevel::new(*price, *quantity))
                .collect(),
            book.ask_prices
                .iter()
                .zip(&book.ask_quantities)
                .map(|(price, quantity)| DisplayedBookLevel::new(*price, *quantity))
                .collect(),
        )
        .with_synthetic(book.is_synthetic),
    )
}

pub(super) fn valid_book(book: &TopNSnapshot, now_us: u64) -> bool {
    displayed_snapshot(book).is_some_and(|snapshot| BookBudget::valid_snapshot(&snapshot, now_us))
}

pub(super) fn is_synthetic_book_event(event: &MarketEvent) -> bool {
    matches!(event, MarketEvent::Snapshot(s) if s.is_synthetic)
        || matches!(event, MarketEvent::Update(u) if u.is_synthetic)
}

pub(super) fn event_source_venue(event: &MarketEvent) -> Option<VenueId> {
    match event {
        MarketEvent::Snapshot(s) => s.source_venue,
        MarketEvent::Update(u) => u.source_venue,
        MarketEvent::Quote(q) => q.source_venue,
        MarketEvent::Trade(t) => t.source_venue,
        MarketEvent::Disconnect { source_venue, .. } => *source_venue,
        _ => None,
    }
}

pub(super) fn bbo_from_state(
    venue: VenueId,
    aggregation: &AggregationEngine,
    quote_fallbacks: &HashMap<Symbol, QuoteFallback>,
    symbol: &Symbol,
) -> Option<(Price, Price)> {
    let key = VenueSymbol::new(venue, symbol.clone());
    if let Some(book) = aggregation.orderbooks.get(&key) {
        if !book.is_synthetic {
            if let (Some(&bid), Some(&ask)) = (book.bid_prices.first(), book.ask_prices.first()) {
                if bid.0 > Decimal::ZERO && ask.0 > Decimal::ZERO && bid.0 < ask.0 {
                    return Some((bid, ask));
                }
            }
        }
    }
    quote_fallbacks
        .get(symbol)
        .filter(|q| q.bid.0 .0 > Decimal::ZERO && q.ask.0 .0 > q.bid.0 .0)
        .map(|q| (q.bid.0, q.ask.0))
}

pub(super) fn snapshot_to_displayed(
    book: &TopNSnapshot,
    observed_at_us: Timestamp,
) -> Option<DisplayedBookSnapshot> {
    if book.is_synthetic
        || book.bid_prices.len() != book.bid_quantities.len()
        || book.ask_prices.len() != book.ask_quantities.len()
    {
        return None;
    }
    Some(
        DisplayedBookSnapshot::new(
            book.sequence,
            book.generation,
            observed_at_us,
            book.bid_prices
                .iter()
                .zip(&book.bid_quantities)
                .map(|(p, q)| DisplayedBookLevel::new(*p, *q))
                .collect(),
            book.ask_prices
                .iter()
                .zip(&book.ask_quantities)
                .map(|(p, q)| DisplayedBookLevel::new(*p, *q))
                .collect(),
        )
        .with_synthetic(book.is_synthetic),
    )
}

/// Normalized read-only L2 snapshot slice used identically by `VirtualEventTime` and `WallClock` modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct L2BookObservation {
    pub best_bid: Option<(Price, Quantity)>,
    pub best_ask: Option<(Price, Quantity)>,
    pub deepest_same_side_price: Option<Price>,
    pub same_side_level_qty: Quantity,
    pub same_side_top10_usd: Decimal,
    pub is_synthetic: bool,
    pub is_crossed: bool,
}

impl L2BookObservation {
    pub(super) fn from_canonical_probe(probe: CanonicalL2Probe) -> Self {
        Self {
            best_bid: probe.best_bid,
            best_ask: probe.best_ask,
            deepest_same_side_price: probe.deepest_same_side_price,
            same_side_level_qty: probe.same_side_level_qty,
            same_side_top10_usd: probe.same_side_top10_usd,
            is_synthetic: probe.is_synthetic,
            is_crossed: probe.is_crossed,
        }
    }

    pub(super) fn from_l1_quote(
        bid: (Price, Quantity),
        ask: (Price, Quantity),
        side: Side,
        limit_px: Price,
    ) -> Self {
        let is_crossed = bid.0 .0 <= Decimal::ZERO
            || ask.0 .0 <= Decimal::ZERO
            || bid.1 .0 <= Decimal::ZERO
            || ask.1 .0 <= Decimal::ZERO
            || bid.0 .0 >= ask.0 .0;
        let (deepest, lvl_qty, top10_usd) = match side {
            Side::Buy => {
                let q = if limit_px.0 == bid.0 .0 {
                    bid.1
                } else {
                    Quantity::zero()
                };
                (Some(bid.0), q, bid.0 .0 * bid.1 .0)
            }
            Side::Sell => {
                let q = if limit_px.0 == ask.0 .0 {
                    ask.1
                } else {
                    Quantity::zero()
                };
                (Some(ask.0), q, ask.0 .0 * ask.1 .0)
            }
        };
        Self {
            best_bid: Some(bid),
            best_ask: Some(ask),
            deepest_same_side_price: deepest,
            same_side_level_qty: lvl_qty,
            same_side_top10_usd: top10_usd,
            is_synthetic: false,
            is_crossed,
        }
    }

    pub(super) fn from_top_n_snapshot(
        book: &TopNSnapshot,
        side: Side,
        limit_px: Price,
    ) -> Option<Self> {
        if book.is_synthetic {
            return Some(Self {
                best_bid: None,
                best_ask: None,
                deepest_same_side_price: None,
                same_side_level_qty: Quantity::zero(),
                same_side_top10_usd: Decimal::ZERO,
                is_synthetic: true,
                is_crossed: false,
            });
        }
        if book.bid_prices.len() != book.bid_quantities.len()
            || book.ask_prices.len() != book.ask_quantities.len()
        {
            return None;
        }
        let best_bid = book
            .bid_prices
            .first()
            .copied()
            .zip(book.bid_quantities.first().copied());
        let best_ask = book
            .ask_prices
            .first()
            .copied()
            .zip(book.ask_quantities.first().copied());
        let (prices, qtys) = match side {
            Side::Buy => (&book.bid_prices, &book.bid_quantities),
            Side::Sell => (&book.ask_prices, &book.ask_quantities),
        };
        let deepest = prices.last().copied();
        let lvl_qty = prices
            .iter()
            .zip(qtys.iter())
            .find(|(p, _)| p.0 == limit_px.0)
            .map_or_else(Quantity::zero, |(_, q)| *q);
        let top10_usd = prices
            .iter()
            .zip(qtys.iter())
            .take(10)
            .fold(Decimal::ZERO, |acc, (p, q)| acc + p.0 * q.0);
        Some(Self {
            best_bid,
            best_ask,
            deepest_same_side_price: deepest,
            same_side_level_qty: lvl_qty,
            same_side_top10_usd: top10_usd,
            is_synthetic: false,
            is_crossed: book.is_crossed(),
        })
    }

    #[inline]
    pub(super) fn is_usable(&self) -> bool {
        !self.is_synthetic && !self.is_crossed
    }

    #[inline]
    pub(super) fn is_price_in_view(&self, side: Side, limit_px: Price) -> bool {
        let Some(deepest) = self.deepest_same_side_price else {
            return false;
        };
        match side {
            Side::Buy => limit_px.0 >= deepest.0,
            Side::Sell => limit_px.0 <= deepest.0,
        }
    }
}
