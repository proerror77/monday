//! Engine wiring for own-order-excluded multi-horizon fill markouts.
//!
//! Connects confirmed `AccountLedger` fills/fees, live `Engine::tick` book/clock events,
//! deterministic `Engine::step_wire_packet_deterministic` frames, lock-free
//! `EngineTelemetry`, and wait-free `TelemetryEventProducer` structured logging.

#![forbid(unsafe_code)]

use crate::markouts::{format_markout_bps, FillMarkoutSnapshot, MarkoutFillInput};
use crate::telemetry::TelemetryEventRecord;
use crate::{Engine, PendingStrategyInput};
use hft_core::{OrderId, Price, Quantity, Symbol, Timestamp, VenueId, VenueSymbol};
use ports::MarketEvent;
use rust_decimal::Decimal;

impl Engine {
    fn resolve_fill_venue(&self, order_venue: Option<VenueId>, symbol: &Symbol) -> Option<VenueId> {
        if let Some(venue) = order_venue.or(self.account_ledger.account().venue) {
            return Some(venue);
        }
        let mut unique_venue: Option<VenueId> = None;
        for key in self.aggregation_engine.orderbooks.keys() {
            if &key.symbol == symbol {
                match unique_venue {
                    None => unique_venue = Some(key.venue),
                    Some(prev) if prev != key.venue => return None,
                    Some(_) => {}
                }
            }
        }
        unique_venue
    }

    /// Admits a newly committed fill into [`crate::markouts::FillMarkoutTracker`] using the
    /// current non-synthetic, non-faulted own-order-excluded Top-16 microprice at `fill_ts_us`.
    pub(crate) fn observe_fill_for_markouts(
        &mut self,
        order_id: &OrderId,
        fill_id: &str,
        price: Price,
        quantity: Quantity,
        fill_ts_us: Timestamp,
    ) {
        let Some(order) = self.account_ledger.order_by_id(order_id) else {
            return;
        };
        let symbol = order.symbol.clone();
        let side = order.side;
        let order_venue = order.venue;
        let Some(venue) = self.resolve_fill_venue(order_venue, &symbol) else {
            return;
        };
        let key = VenueSymbol::new(venue, symbol.clone());
        let book = if self.feed_validity.is_faulted(&key)
            || self.aggregation_engine.is_canonical_book_crossed(&key)
        {
            None
        } else {
            self.aggregation_engine
                .orderbooks
                .get(&key)
                .map(|snap| snap.as_ref())
        };
        let input = MarkoutFillInput {
            order_id: order_id.clone(),
            fill_id: fill_id.to_string(),
            venue,
            symbol,
            side,
            fill_price: price,
            fill_qty: quantity,
            fee_quote: Decimal::ZERO,
            fill_ts_us,
        };
        self.markout_tracker
            .on_fill(input, book, &self.account_ledger);
        self.telemetry.fill_markouts.set_diagnostics(
            self.markout_tracker.overflow_evicted_count(),
            self.markout_tracker.dropped_stale_count(),
        );
    }

    /// Attaches a newly committed quote-currency fee to its matching pending fill markout record.
    #[inline]
    pub(crate) fn observe_fee_for_markouts(
        &mut self,
        order_id: &OrderId,
        fill_id: &str,
        amount: Decimal,
    ) {
        self.markout_tracker
            .on_fee_charged(order_id, fill_id, amount);
    }

    /// Advances due fill markout horizons from events collected during `Engine::tick`.
    /// O(1) immediate return when no pending fills exist.
    #[inline]
    pub(crate) fn advance_markouts_from_pending_events(&mut self) {
        if self.markout_tracker.is_empty() || self.pending_market_events.is_empty() {
            return;
        }
        self.matured_markouts_buf.clear();
        let mut matured_any = 0usize;
        let dropped_before = self.markout_tracker.dropped_stale_count();

        for pending in &self.pending_market_events {
            match &pending.input {
                PendingStrategyInput::Market(event) => {
                    let is_book_event = matches!(
                        event,
                        MarketEvent::Snapshot(_) | MarketEvent::Update(_) | MarketEvent::Quote(_)
                    );
                    if !is_book_event {
                        continue;
                    }
                    if let Some((venue, book)) = &pending.book {
                        let event_ts_us = book.timestamp;
                        let key = VenueSymbol::new(*venue, book.symbol.clone());
                        if !self.feed_validity.is_faulted(&key)
                            && !self.aggregation_engine.is_canonical_book_crossed(&key)
                        {
                            matured_any += self.markout_tracker.on_book_update(
                                *venue,
                                book.as_ref(),
                                &self.account_ledger,
                                event_ts_us,
                                &mut self.matured_markouts_buf,
                            );
                        } else {
                            self.markout_tracker.expire_stale_for(
                                *venue,
                                &book.symbol,
                                event_ts_us,
                            );
                        }
                    } else if let (Some(key), Some(event_ts_us)) = (
                        Self::event_venue_symbol(event),
                        event.ordering_timestamp_us(),
                    ) {
                        self.markout_tracker
                            .expire_stale_for(key.venue, &key.symbol, event_ts_us);
                    }
                }
                PendingStrategyInput::Clock(clock_ts_us) => {
                    let orderbooks = &self.aggregation_engine.orderbooks;
                    let feed_validity = &self.feed_validity;
                    let agg = &self.aggregation_engine;
                    matured_any += self.markout_tracker.on_clock_step(
                        *clock_ts_us,
                        |venue, symbol| {
                            let key = VenueSymbol::new(venue, symbol.clone());
                            if feed_validity.is_faulted(&key) || agg.is_canonical_book_crossed(&key)
                            {
                                return None;
                            }
                            orderbooks.get(&key).map(|snap| snap.as_ref())
                        },
                        &self.account_ledger,
                        &mut self.matured_markouts_buf,
                    );
                }
            }
        }

        if matured_any > 0 || self.markout_tracker.dropped_stale_count() != dropped_before {
            self.publish_matured_markouts();
        }
    }

    /// Advances due fill markout horizons during `Engine::step_wire_packet_deterministic`.
    /// O(1) immediate return when no pending fills exist.
    #[inline]
    pub(crate) fn advance_markouts_from_frame_events(
        &mut self,
        frame_events: &[MarketEvent],
        packet_ts_us: Timestamp,
    ) {
        if self.markout_tracker.is_empty() {
            return;
        }
        self.matured_markouts_buf.clear();
        let mut matured_any = 0usize;
        let dropped_before = self.markout_tracker.dropped_stale_count();

        for event in frame_events {
            let is_book_event = matches!(
                event,
                MarketEvent::Snapshot(_) | MarketEvent::Update(_) | MarketEvent::Quote(_)
            );
            if !is_book_event {
                continue;
            }
            let Some(key) = Self::event_venue_symbol(event) else {
                continue;
            };
            if !self.feed_validity.is_faulted(&key)
                && !self.aggregation_engine.is_canonical_book_crossed(&key)
            {
                if let Some(book) = self.aggregation_engine.orderbooks.get(&key) {
                    matured_any += self.markout_tracker.on_book_update(
                        key.venue,
                        book.as_ref(),
                        &self.account_ledger,
                        packet_ts_us,
                        &mut self.matured_markouts_buf,
                    );
                }
            } else {
                self.markout_tracker
                    .expire_stale_for(key.venue, &key.symbol, packet_ts_us);
            }
        }
        self.markout_tracker.expire_stale_all(packet_ts_us);

        if matured_any > 0 || self.markout_tracker.dropped_stale_count() != dropped_before {
            self.publish_matured_markouts();
        }
    }

    /// Deterministic event-time heartbeat/clock step for advancing due or stale fill markouts.
    pub fn advance_markout_clock(&mut self, now_us: Timestamp) {
        if self.markout_tracker.is_empty() {
            return;
        }
        self.matured_markouts_buf.clear();
        let dropped_before = self.markout_tracker.dropped_stale_count();
        let orderbooks = &self.aggregation_engine.orderbooks;
        let feed_validity = &self.feed_validity;
        let agg = &self.aggregation_engine;
        let matured = self.markout_tracker.on_clock_step(
            now_us,
            |venue, symbol| {
                let key = VenueSymbol::new(venue, symbol.clone());
                if feed_validity.is_faulted(&key) || agg.is_canonical_book_crossed(&key) {
                    return None;
                }
                orderbooks.get(&key).map(|snap| snap.as_ref())
            },
            &self.account_ledger,
            &mut self.matured_markouts_buf,
        );
        if matured > 0 || self.markout_tracker.dropped_stale_count() != dropped_before {
            self.publish_matured_markouts();
        }
    }

    fn publish_matured_markouts(&mut self) {
        if let Some((means, sample_count)) = self.markout_tracker.cumulative_mean_decimals() {
            self.telemetry.fill_markouts.publish(means, sample_count);
        }
        self.telemetry.fill_markouts.set_diagnostics(
            self.markout_tracker.overflow_evicted_count(),
            self.markout_tracker.dropped_stale_count(),
        );
        if let Some(tx) = &mut self.telemetry_event_tx {
            for matured in self.matured_markouts_buf.drain(..) {
                tx.try_push(TelemetryEventRecord::FillMarkout {
                    timestamp_us: matured.matured_ts_us,
                    fill_ts_us: matured.fill_ts_us,
                    order_id: matured.order_id,
                    fill_id: matured.fill_id,
                    venue: matured.venue,
                    symbol: matured.symbol,
                    side: matured.side,
                    fill_price: matured.fill_price,
                    fill_qty: matured.fill_qty,
                    fee_bps: matured.fee_bps,
                    h0s: format_markout_bps(matured.net_bps[0]),
                    h1s: format_markout_bps(matured.net_bps[1]),
                    h2s: format_markout_bps(matured.net_bps[2]),
                    h4s: format_markout_bps(matured.net_bps[3]),
                    h8s: format_markout_bps(matured.net_bps[4]),
                    h16s: format_markout_bps(matured.net_bps[5]),
                });
            }
        } else {
            self.matured_markouts_buf.clear();
        }
    }

    /// Cumulative session snapshot of fully matured fill markouts (`None` when `sample_count == 0`).
    pub fn fill_markout_snapshot(&self) -> Option<FillMarkoutSnapshot> {
        self.markout_tracker.cumulative_snapshot()
    }

    /// Captures and resets the rolling cold-rollup markout window (`None` when `sample_count == 0`).
    pub fn drain_fill_markout_window(&mut self) -> Option<FillMarkoutSnapshot> {
        self.markout_tracker.drain_window_snapshot()
    }

    /// Count of fills currently awaiting remaining horizons (`1s..16s`).
    #[inline]
    pub fn pending_fill_markout_count(&self) -> usize {
        self.markout_tracker.pending_len()
    }

    /// Count of oldest pending fills evicted due to `MAX_PENDING_MARKOUT_FILLS` overflow.
    #[inline]
    pub fn markout_overflow_evicted_count(&self) -> u64 {
        self.markout_tracker.overflow_evicted_count()
    }

    /// Count of incomplete pending fills expired past the 60s stale grace window.
    #[inline]
    pub fn markout_dropped_stale_count(&self) -> u64 {
        self.markout_tracker.dropped_stale_count()
    }
}
