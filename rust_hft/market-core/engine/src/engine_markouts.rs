//! Engine wiring for own-order-excluded multi-horizon fill markouts.
//!
//! Connects confirmed `AccountLedger` fills/fees, full Top-16 `CanonicalDepthBook` +
//! `quote_overlays` reads, event-time `h0` microprice history rings, live `Engine::tick`
//! book events, deterministic `Engine::step_wire_packet_deterministic` frames, lock-free
//! `EngineTelemetry`, and wait-free `TelemetryEventProducer` structured logging.

#![forbid(unsafe_code)]

use crate::aggregation::AggregationEngine;
use crate::feed_validity::FeedValidityGate;
use crate::markouts::{
    compute_own_order_excluded_microprice_from_levels, format_markout_bps, FillMarkoutTracker,
    MarkoutFillInput, STALE_MARKOUT_EXPIRY_US,
};
use crate::markouts_state::LazyMicroprice;
use crate::telemetry::TelemetryEventRecord;
use crate::{AccountLedger, Engine, PendingMarkoutSample, PendingStrategyInput};
use hft_core::{OrderId, Price, Quantity, Symbol, Timestamp, VenueId, VenueSymbol};
use ports::MarketEvent;
use rust_decimal::Decimal;

/// Disjoint field borrows for capturing a Phase 1 book microprice sample inside
/// `Engine::tick`'s consumer closure (where `self.event_consumers` is borrowed).
pub(crate) struct MarkoutCaptureInputs<'a> {
    pub(crate) aggregation: &'a AggregationEngine,
    pub(crate) feed_validity: &'a FeedValidityGate,
    pub(crate) ledger: &'a AccountLedger,
    pub(crate) raw_key: Option<&'a VenueSymbol>,
    pub(crate) raw_ts_us: Option<Timestamp>,
}

/// Captures and records the point-in-time Top-16 own-order-excluded microprice during
/// `Engine::tick` Phase 1 immediately after `AggregationEngine` applies a book event.
/// Records invalidation tombstones on `Disconnect` (including sequence-gapped `Update`
/// and crossed `Quote` translated to `Disconnect`) and skips `Bar`/`Trade`.
#[inline]
pub(crate) fn capture_markout_book_sample(
    tracker: &mut FillMarkoutTracker,
    inputs: MarkoutCaptureInputs<'_>,
    event: &MarketEvent,
    key: Option<&VenueSymbol>,
) -> Option<PendingMarkoutSample> {
    if let MarketEvent::Disconnect {
        source_venue,
        symbol,
        ..
    } = event
    {
        if let Some(target_key) = key.or(inputs.raw_key) {
            tracker.invalidate_book_key(target_key, inputs.raw_ts_us);
        } else {
            tracker.invalidate_book_scope(*source_venue, symbol.as_ref(), inputs.raw_ts_us);
        }
        return None;
    }
    if !matches!(
        event,
        MarketEvent::Snapshot(_) | MarketEvent::Update(_) | MarketEvent::Quote(_)
    ) {
        return None;
    }
    let key = key?;
    if inputs.feed_validity.is_faulted(key) || inputs.aggregation.is_canonical_book_crossed(key) {
        let ts_us = inputs
            .aggregation
            .markout_bbo(key)
            .map(|b| b.timestamp)
            .or_else(|| event.ordering_timestamp_us())?;
        tracker.record_book_microprice_lazy(key, ts_us, LazyMicroprice::Unavailable);
        return Some(PendingMarkoutSample {
            ts_us,
            microprice: LazyMicroprice::Unavailable,
            is_synthetic: false,
        });
    }
    if !inputs.ledger.has_resting_book_orders() {
        let bbo_view = inputs.aggregation.markout_bbo(key)?;
        if bbo_view.is_synthetic {
            tracker.record_book_microprice_lazy(
                key,
                bbo_view.timestamp,
                LazyMicroprice::Unavailable,
            );
            return Some(PendingMarkoutSample {
                ts_us: bbo_view.timestamp,
                microprice: LazyMicroprice::Unavailable,
                is_synthetic: true,
            });
        }
        let lazy_micro = LazyMicroprice::from_bbo(bbo_view.bbo);
        tracker.record_book_microprice_lazy(key, bbo_view.timestamp, lazy_micro);
        return Some(PendingMarkoutSample {
            ts_us: bbo_view.timestamp,
            microprice: lazy_micro,
            is_synthetic: false,
        });
    }
    let top16 = inputs.aggregation.markout_top16(key)?;
    if top16.is_synthetic {
        tracker.record_book_microprice_lazy(key, top16.timestamp, LazyMicroprice::Unavailable);
        return Some(PendingMarkoutSample {
            ts_us: top16.timestamp,
            microprice: LazyMicroprice::Unavailable,
            is_synthetic: true,
        });
    }
    let micro = LazyMicroprice::from_option(compute_own_order_excluded_microprice_from_levels(
        key.venue,
        &key.symbol,
        &top16,
        inputs.ledger,
    ));
    tracker.record_book_microprice_lazy(key, top16.timestamp, micro);
    Some(PendingMarkoutSample {
        ts_us: top16.timestamp,
        microprice: micro,
        is_synthetic: false,
    })
}

impl Engine {
    fn resolve_fill_venue(&self, order_venue: Option<VenueId>, symbol: &Symbol) -> Option<VenueId> {
        if let Some(venue) = order_venue.or(self.account_ledger.account().venue) {
            return Some(venue);
        }
        self.aggregation_engine.unique_venue_for_symbol(symbol)
    }

    /// Computes own-order-excluded Top-16 microprice directly from `canonical_books`
    /// (+ newer `quote_overlays`), returning `None` if faulted, crossed, synthetic, or exhausted.
    #[inline]
    fn live_top16_microprice(&self, key: &VenueSymbol) -> Option<(Timestamp, Option<Decimal>)> {
        if self.feed_validity.is_faulted(key)
            || self.aggregation_engine.is_canonical_book_crossed(key)
        {
            let ts_us = self
                .aggregation_engine
                .markout_top16(key)
                .map(|b| b.timestamp)?;
            return Some((ts_us, None));
        }
        let top16 = self.aggregation_engine.markout_top16(key)?;
        if top16.is_synthetic {
            return Some((top16.timestamp, None));
        }
        let micro = compute_own_order_excluded_microprice_from_levels(
            key.venue,
            &key.symbol,
            &top16,
            &self.account_ledger,
        );
        Some((top16.timestamp, micro))
    }

    /// Captures and records the point-in-time Top-16 own-order-excluded microprice at the
    /// deterministic virtual-clock timestamp `packet_ts_us` during replay Phase A.
    /// Records invalidation tombstones on `Disconnect` (including sequence-gapped `Update`
    /// and crossed `Quote` translated into `Disconnect`).
    #[inline]
    pub(crate) fn record_markout_book_sample_at(
        &mut self,
        event: &MarketEvent,
        key: Option<&VenueSymbol>,
        raw_key: Option<&VenueSymbol>,
        packet_ts_us: Timestamp,
    ) {
        if let MarketEvent::Disconnect {
            source_venue,
            symbol,
            ..
        } = event
        {
            if let Some(target_key) = key.or(raw_key) {
                self.markout_tracker
                    .record_book_microprice(target_key, packet_ts_us, None);
            } else {
                self.markout_tracker.invalidate_book_scope(
                    *source_venue,
                    symbol.as_ref(),
                    Some(packet_ts_us),
                );
            }
            return;
        }
        if !matches!(
            event,
            MarketEvent::Snapshot(_) | MarketEvent::Update(_) | MarketEvent::Quote(_)
        ) {
            return;
        }
        let Some(key) = key else {
            return;
        };
        if self.feed_validity.is_faulted(key)
            || self.aggregation_engine.is_canonical_book_crossed(key)
        {
            self.markout_tracker.record_book_microprice_lazy(
                key,
                packet_ts_us,
                LazyMicroprice::Unavailable,
            );
            return;
        }
        if !self.account_ledger.has_resting_book_orders() {
            let lazy = self
                .aggregation_engine
                .markout_bbo(key)
                .filter(|bbo_view| !bbo_view.is_synthetic)
                .map_or(LazyMicroprice::Unavailable, |bbo_view| {
                    LazyMicroprice::from_bbo(bbo_view.bbo)
                });
            self.markout_tracker
                .record_book_microprice_lazy(key, packet_ts_us, lazy);
            return;
        }
        let micro = self
            .live_top16_microprice(key)
            .and_then(|(_, micro_opt)| micro_opt);
        self.markout_tracker
            .record_book_microprice(key, packet_ts_us, micro);
    }

    fn pending_defer_book_ts_for(
        &self,
        key: &VenueSymbol,
        latest_ts_us: Timestamp,
    ) -> Option<Timestamp> {
        if self.replay_book_frame_ts_us == Some(latest_ts_us) {
            return Some(latest_ts_us);
        }
        let in_pending = self.pending_market_events.iter().rev().any(|pending| {
            let PendingStrategyInput::Market(ev) = &pending.input else {
                return false;
            };
            pending
                .markout_sample
                .is_some_and(|s| s.ts_us == latest_ts_us)
                && Self::event_venue_symbol(ev).as_ref() == Some(key)
        });
        in_pending.then_some(latest_ts_us)
    }

    /// Admits a newly committed fill into [`crate::markouts::FillMarkoutTracker`] using an
    /// own-order-excluded Top-16 microprice strictly at or before `fill_ts_us` (never a future
    /// book from a batched `Engine::tick` Phase 1 advance).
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
        let latest_ts = self.markout_tracker.latest_book_sample_ts(&key);

        let h0_microprice = if latest_ts.is_some_and(|ts_us| ts_us > fill_ts_us) {
            // Canonical book already advanced strictly past `fill_ts_us`: recover the freshest
            // historical sample with `ts_us <= fill_ts_us` (within 60s), or fail closed.
            self.markout_tracker
                .lookup_historical_microprice(&key, fill_ts_us)
                .and_then(|sample| sample.microprice)
        } else if self.feed_validity.is_faulted(&key)
            || self.aggregation_engine.is_canonical_book_crossed(&key)
        {
            None
        } else {
            self.aggregation_engine
                .markout_top16(&key)
                .and_then(|top16| {
                    let effective_ts = latest_ts.unwrap_or(top16.timestamp);
                    if top16.is_synthetic
                        || effective_ts > fill_ts_us
                        || fill_ts_us.saturating_sub(effective_ts) > STALE_MARKOUT_EXPIRY_US
                    {
                        return None;
                    }
                    compute_own_order_excluded_microprice_from_levels(
                        venue,
                        &symbol,
                        &top16,
                        &self.account_ledger,
                    )
                })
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
        let defer_ts_us = latest_ts.and_then(|ts_us| self.pending_defer_book_ts_for(&key, ts_us));
        self.matured_markouts_buf.clear();
        let (_, matured_now) = self.markout_tracker.on_fill_with_backfill(
            input,
            h0_microprice,
            defer_ts_us,
            &mut self.matured_markouts_buf,
        );
        if matured_now {
            self.publish_matured_markouts();
        } else {
            self.telemetry.fill_markouts.set_diagnostics(
                self.markout_tracker.overflow_evicted_count(),
                self.markout_tracker.dropped_stale_count(),
            );
        }
    }

    /// Attaches a newly committed quote-currency fee to its matching pending or matured fill
    /// markout record, republishing `MarkoutTelemetryAtomic` immediately on late adjustment.
    #[inline]
    pub(crate) fn observe_fee_for_markouts(
        &mut self,
        order_id: &OrderId,
        fill_id: &str,
        amount: Decimal,
    ) {
        let (_, matured_adjusted) = self
            .markout_tracker
            .on_fee_charged_detailed(order_id, fill_id, amount);
        if matured_adjusted {
            if let Some((means, sample_count)) = self.markout_tracker.cumulative_mean_decimals() {
                self.telemetry.fill_markouts.publish(means, sample_count);
            }
        }
    }

    /// Advances due fill markout horizons from event-domain book updates collected during
    /// `Engine::tick`. Ignores raw local wall-clock `PendingStrategyInput::Clock(now_micros())`
    /// to prevent clock-domain mixing and expires silent symbols via `max_event_ts_us`.
    #[inline]
    pub(crate) fn advance_markouts_from_pending_events(&mut self, exec_processed: u32) {
        let has_pending = !self.markout_tracker.is_empty();
        if self.pending_market_events.is_empty() || (!has_pending && exec_processed == 0) {
            return;
        }
        self.matured_markouts_buf.clear();
        let mut matured_any = 0usize;
        let dropped_before = self.markout_tracker.dropped_stale_count();
        let mut max_event_ts_us: Option<Timestamp> = None;

        for pending in &self.pending_market_events {
            let PendingStrategyInput::Market(event) = &pending.input else {
                // Never advance exchange-timestamped markouts with local wall-clock ticks.
                continue;
            };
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

            if let Some(sample) = pending.markout_sample {
                if sample.is_synthetic {
                    continue;
                }
                max_event_ts_us =
                    Some(max_event_ts_us.map_or(sample.ts_us, |prev| prev.max(sample.ts_us)));

                let is_latest_for_key = exec_processed > 0
                    && self
                        .markout_tracker
                        .latest_book_sample_ts(&key)
                        .is_some_and(|latest_ts| latest_ts == sample.ts_us);
                // A later fill can depend on this sample even when no fill is pending yet.
                let micro_opt = if is_latest_for_key
                    && !self.feed_validity.is_faulted(&key)
                    && !self.aggregation_engine.is_canonical_book_crossed(&key)
                {
                    let refreshed = self
                        .live_top16_microprice(&key)
                        .and_then(|(_, micro)| micro);
                    self.markout_tracker
                        .record_book_microprice(&key, sample.ts_us, refreshed);
                    refreshed
                } else if has_pending {
                    sample.microprice.resolve()
                } else {
                    continue;
                };

                if !has_pending {
                    continue;
                }
                if micro_opt.is_some() {
                    matured_any += self.markout_tracker.on_book_microprice(
                        key.venue,
                        &key.symbol,
                        sample.ts_us,
                        || micro_opt,
                        &mut self.matured_markouts_buf,
                    );
                } else {
                    self.markout_tracker
                        .expire_stale_for(key.venue, &key.symbol, sample.ts_us);
                }
            } else if let Some(event_ts_us) = event.ordering_timestamp_us() {
                max_event_ts_us =
                    Some(max_event_ts_us.map_or(event_ts_us, |prev| prev.max(event_ts_us)));
                self.markout_tracker
                    .expire_stale_for(key.venue, &key.symbol, event_ts_us);
            }
        }

        if let Some(max_ts) = max_event_ts_us {
            self.markout_tracker.expire_stale_all(max_ts);
        }

        if matured_any > 0 || self.markout_tracker.dropped_stale_count() != dropped_before {
            self.publish_matured_markouts();
        }
    }

    /// Refreshes current-frame `book_history` after Phase B execution reports and advances due
    /// fill markout horizons during `Engine::step_wire_packet_deterministic`.
    #[inline]
    pub(crate) fn advance_markouts_from_frame_events(
        &mut self,
        frame_events: &[MarketEvent],
        packet_ts_us: Timestamp,
        exec_applied: u32,
    ) {
        if exec_applied > 0 {
            for event in frame_events {
                if !matches!(
                    event,
                    MarketEvent::Snapshot(_) | MarketEvent::Update(_) | MarketEvent::Quote(_)
                ) {
                    continue;
                }
                let Some(key) = Self::event_venue_symbol(event) else {
                    continue;
                };
                if !self.feed_validity.is_faulted(&key)
                    && !self.aggregation_engine.is_canonical_book_crossed(&key)
                {
                    let refreshed = self
                        .live_top16_microprice(&key)
                        .and_then(|(_, micro)| micro);
                    self.markout_tracker
                        .record_book_microprice(&key, packet_ts_us, refreshed);
                }
            }
        }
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
                let agg = &self.aggregation_engine;
                let ledger = &self.account_ledger;
                matured_any += self.markout_tracker.on_book_microprice(
                    key.venue,
                    &key.symbol,
                    packet_ts_us,
                    || {
                        agg.markout_top16(&key).and_then(|top16| {
                            compute_own_order_excluded_microprice_from_levels(
                                key.venue,
                                &key.symbol,
                                &top16,
                                ledger,
                            )
                        })
                    },
                    &mut self.matured_markouts_buf,
                );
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

    /// Deterministic event-time heartbeat/clock step for advancing due or stale fill markouts
    /// using full Top-16 `CanonicalDepthBook` + `quote_overlays`.
    pub fn advance_markout_clock(&mut self, now_us: Timestamp) {
        if self.markout_tracker.is_empty() {
            return;
        }
        self.matured_markouts_buf.clear();
        let dropped_before = self.markout_tracker.dropped_stale_count();
        let feed_validity = &self.feed_validity;
        let agg = &self.aggregation_engine;
        let ledger = &self.account_ledger;
        let matured = self.markout_tracker.on_clock_step_microprices(
            now_us,
            |venue, symbol| {
                let key = VenueSymbol::new(venue, symbol.clone());
                if feed_validity.is_faulted(&key) || agg.is_canonical_book_crossed(&key) {
                    return None;
                }
                agg.markout_top16(&key).and_then(|top16| {
                    compute_own_order_excluded_microprice_from_levels(venue, symbol, &top16, ledger)
                })
            },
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
}
