//! Lock-step synchronous virtual-event-time simulation state, event min-heap,
//! and market-data ingestion for [`super::SimulatedExecutionClient`].
//!
//! Matching and order-command methods live in `virtual_matching.rs` and `virtual_orders.rs`.

#![forbid(unsafe_code)]

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;

use engine::aggregation::{AggregationEngine, TopNSnapshot};
use hft_core::{
    BookBudget, DisplayedBookLevel, DisplayedBookSnapshot, HftResult, InstrumentPrecision, OrderId,
    Price, Quantity, Symbol, TimeInForce, Timestamp, VenueId, VenueSymbol,
};
use ports::{ExecutionEvent, MarketEvent, OpenOrder};
use rust_decimal::Decimal;

use super::burst_and_math::SymbolBurstState;
use super::types::SimulatedExecutionConfig;
use super::SimulatedExecutionTelemetry;

#[derive(Debug, Clone)]
pub(super) struct ScheduledExecutionEvent {
    pub(super) visible_at_us: Timestamp,
    pub(super) seq: u64,
    pub(super) event: ExecutionEvent,
}

impl PartialEq for ScheduledExecutionEvent {
    fn eq(&self, other: &Self) -> bool {
        self.visible_at_us == other.visible_at_us && self.seq == other.seq
    }
}
impl Eq for ScheduledExecutionEvent {}

impl PartialOrd for ScheduledExecutionEvent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScheduledExecutionEvent {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.visible_at_us, self.seq).cmp(&(other.visible_at_us, other.seq))
    }
}

#[derive(Clone)]
pub(super) struct PendingVirtualModify {
    pub(super) effective_at_us: Timestamp,
    pub(super) new_quantity: Option<Quantity>,
    pub(super) new_price: Option<Price>,
}

#[derive(Clone)]
pub(super) struct VirtualPendingOrder {
    pub(super) order: OpenOrder,
    pub(super) tif: TimeInForce,
    pub(super) reduce_only: bool,
    pub(super) ordinal: u64,
    pub(super) eligible_at_us: Timestamp,
    pub(super) activated: bool,
    pub(super) cancel_effective_at_us: Option<Timestamp>,
    pub(super) pending_modify: Option<PendingVirtualModify>,
    pub(super) filled_notional: Decimal,
    pub(super) cum_trade_through_notional_usd: Decimal,
    pub(super) queue_ahead_usd: Decimal,
    pub(super) missed_touch_recorded: bool,
}

#[derive(Clone, Copy)]
pub(super) struct QuoteFallback {
    pub(super) bid: (Price, Quantity),
    pub(super) ask: (Price, Quantity),
    pub(super) sequence: u64,
    pub(super) observed_at_us: Timestamp,
}

pub(super) struct VirtualSimState {
    pub(super) venue: VenueId,
    pub(super) config: SimulatedExecutionConfig,
    pub(super) orders: HashMap<OrderId, VirtualPendingOrder>,
    pub(super) books: HashMap<Symbol, BookBudget>,
    pub(super) aggregation: AggregationEngine,
    pub(super) quote_fallbacks: HashMap<Symbol, QuoteFallback>,
    pub(super) positions: HashMap<Symbol, Decimal>,
    pub(super) burst: HashMap<Symbol, SymbolBurstState>,
    pub(super) due_events: BinaryHeap<Reverse<ScheduledExecutionEvent>>,
    pub(super) next_event_seq: u64,
    pub(super) next_order_ordinal: u64,
    pub(super) next_fill_ordinal: u64,
    pub(super) telemetry: Arc<SimulatedExecutionTelemetry>,
}

impl VirtualSimState {
    pub(super) fn new(
        venue: VenueId,
        config: SimulatedExecutionConfig,
        telemetry: Arc<SimulatedExecutionTelemetry>,
    ) -> Self {
        Self {
            venue,
            config,
            orders: HashMap::new(),
            books: HashMap::new(),
            aggregation: AggregationEngine::with_config(20, u64::MAX),
            quote_fallbacks: HashMap::new(),
            positions: HashMap::new(),
            burst: HashMap::new(),
            due_events: BinaryHeap::new(),
            next_event_seq: 0,
            next_order_ordinal: 1,
            next_fill_ordinal: 1,
            telemetry,
        }
    }

    pub(super) fn config(&self) -> &SimulatedExecutionConfig {
        &self.config
    }

    pub(super) fn register_instrument_precision(
        &mut self,
        symbol: Symbol,
        precision: InstrumentPrecision,
    ) {
        self.aggregation
            .register_instrument_precision(VenueSymbol::new(self.venue, symbol), precision);
    }

    pub(super) fn burst_extra_delay_ms_virtual(
        &mut self,
        symbol: &Symbol,
        now_us: Timestamp,
    ) -> u64 {
        let Some(cfg) = &self.config.trade_through else {
            return 0;
        };
        self.burst
            .get_mut(symbol)
            .map_or(0, |s| s.compute_burst_extra_delay_ms(cfg, now_us))
    }

    pub(super) fn simulated_position(&self, symbol: &Symbol) -> Decimal {
        self.positions.get(symbol).copied().unwrap_or(Decimal::ZERO)
    }

    pub(super) fn open_orders(&self) -> Vec<OpenOrder> {
        let mut out: Vec<_> = self
            .orders
            .values()
            .map(|p| (p.ordinal, p.order.clone()))
            .collect();
        out.sort_unstable_by_key(|(ordinal, _)| *ordinal);
        out.into_iter().map(|(_, order)| order).collect()
    }

    pub(super) fn bbo_for(&self, symbol: &Symbol) -> Option<(Price, Price)> {
        let key = VenueSymbol::new(self.venue, symbol.clone());
        if let Some(book) = self.aggregation.orderbooks.get(&key) {
            if !book.is_synthetic {
                if let (Some(&bid), Some(&ask)) = (book.bid_prices.first(), book.ask_prices.first())
                {
                    if bid.0 > Decimal::ZERO && ask.0 > Decimal::ZERO && bid.0 < ask.0 {
                        return Some((bid, ask));
                    }
                }
            }
        }
        self.quote_fallbacks
            .get(symbol)
            .filter(|q| q.bid.0 .0 > Decimal::ZERO && q.ask.0 .0 > q.bid.0 .0)
            .map(|q| (q.bid.0, q.ask.0))
    }

    pub(super) fn response_latency_us(&self) -> u64 {
        self.config.response_latency_ms.saturating_mul(1_000)
    }

    pub(super) fn fill_visible_at_us(&self, match_exchange_ts_us: Timestamp) -> Timestamp {
        let positive_delta_us = if self.config.fill_delta_vs_md_ms > 0 {
            (self.config.fill_delta_vs_md_ms as u64).saturating_mul(1_000)
        } else {
            0
        };
        match_exchange_ts_us
            .saturating_add(positive_delta_us)
            .saturating_add(self.response_latency_us())
    }

    pub(super) fn ack_visible_at_us(&self, effective_ts_us: Timestamp) -> Timestamp {
        effective_ts_us.saturating_add(self.response_latency_us())
    }

    pub(super) fn schedule_event(&mut self, visible_at_us: Timestamp, event: ExecutionEvent) {
        self.next_event_seq = self.next_event_seq.saturating_add(1);
        self.due_events.push(Reverse(ScheduledExecutionEvent {
            visible_at_us,
            seq: self.next_event_seq,
            event,
        }));
    }

    pub(super) fn next_fill_id(&mut self) -> String {
        let id = self.next_fill_ordinal;
        self.next_fill_ordinal = self.next_fill_ordinal.saturating_add(1);
        format!("sim_fill_{}_{}", self.venue.as_str(), id)
    }

    pub(super) fn next_due_event_ts(&self) -> Option<Timestamp> {
        self.due_events.peek().map(|item| item.0.visible_at_us)
    }

    pub(super) fn next_internal_deadline_ts(&self) -> Option<Timestamp> {
        let mut earliest: Option<Timestamp> = None;
        for pending in self.orders.values() {
            if !pending.activated {
                earliest = Some(
                    earliest.map_or(pending.eligible_at_us, |e| e.min(pending.eligible_at_us)),
                );
            }
            if let Some(cancel_at) = pending.cancel_effective_at_us {
                earliest = Some(earliest.map_or(cancel_at, |e| e.min(cancel_at)));
            }
            if let Some(modify) = &pending.pending_modify {
                earliest = Some(
                    earliest.map_or(modify.effective_at_us, |e| e.min(modify.effective_at_us)),
                );
            }
        }
        earliest
    }

    pub(super) fn drain_due_events(&mut self, up_to_ts_us: Timestamp) -> Vec<ExecutionEvent> {
        let mut drained = Vec::new();
        while self
            .due_events
            .peek()
            .is_some_and(|item| item.0.visible_at_us <= up_to_ts_us)
        {
            if let Some(Reverse(scheduled)) = self.due_events.pop() {
                drained.push(scheduled.event);
            }
        }
        drained
    }

    pub(super) fn displayed_snapshot_at(
        &self,
        symbol: &Symbol,
        exchange_now_us: Timestamp,
    ) -> Option<DisplayedBookSnapshot> {
        let key = VenueSymbol::new(self.venue, symbol.clone());
        if let Some(book) = self.aggregation.orderbooks.get(&key) {
            return snapshot_to_displayed(book, exchange_now_us);
        }
        let quote = self.quote_fallbacks.get(symbol)?;
        Some(DisplayedBookSnapshot::new(
            quote.sequence,
            1,
            quote.observed_at_us.min(exchange_now_us),
            vec![DisplayedBookLevel::new(quote.bid.0, quote.bid.1)],
            vec![DisplayedBookLevel::new(quote.ask.0, quote.ask.1)],
        ))
    }

    pub(super) fn on_market_event_virtual(
        &mut self,
        event: &MarketEvent,
        exchange_now_us: Timestamp,
    ) -> HftResult<()> {
        // Hard-bypass synthetic book overlays so they never mutate simulator books or queue state.
        match event {
            MarketEvent::Snapshot(s) if s.is_synthetic => return Ok(()),
            MarketEvent::Update(u) if u.is_synthetic => return Ok(()),
            _ => {}
        }

        let event_venue = match event {
            MarketEvent::Snapshot(s) => s.source_venue,
            MarketEvent::Update(u) => u.source_venue,
            MarketEvent::Quote(q) => q.source_venue,
            MarketEvent::Trade(t) => t.source_venue,
            MarketEvent::Disconnect { source_venue, .. } => *source_venue,
            _ => None,
        };
        if event_venue.is_some_and(|v| v != self.venue) {
            return Ok(());
        }

        match event {
            MarketEvent::Snapshot(_) | MarketEvent::Update(_) => {
                let mut agg_out = Vec::with_capacity(2);
                self.aggregation
                    .process_market_event_into(event.clone(), &mut agg_out);
                let sym = match event {
                    MarketEvent::Snapshot(s) => &s.symbol,
                    MarketEvent::Update(u) => &u.symbol,
                    _ => unreachable!(),
                };
                self.refresh_book_budget(sym, exchange_now_us);
                self.advance_internal_deadlines_up_to(exchange_now_us, true)?;
            }
            MarketEvent::Quote(quote) => {
                if quote.bid.price > Price::zero()
                    && quote.ask.price > quote.bid.price
                    && quote.bid.quantity > Quantity::zero()
                    && quote.ask.quantity > Quantity::zero()
                {
                    self.quote_fallbacks.insert(
                        quote.symbol.clone(),
                        QuoteFallback {
                            bid: (quote.bid.price, quote.bid.quantity),
                            ask: (quote.ask.price, quote.ask.quantity),
                            sequence: quote.sequence,
                            observed_at_us: exchange_now_us,
                        },
                    );
                }
                let mut agg_out = Vec::with_capacity(2);
                self.aggregation
                    .process_market_event_into(event.clone(), &mut agg_out);
                self.refresh_book_budget(&quote.symbol, exchange_now_us);
                self.advance_internal_deadlines_up_to(exchange_now_us, true)?;
            }
            MarketEvent::Trade(trade) => {
                if self.config.trade_through.is_some() {
                    self.burst
                        .entry(trade.symbol.clone())
                        .or_default()
                        .observe_trade(trade, exchange_now_us, exchange_now_us);
                    self.advance_internal_deadlines_up_to(exchange_now_us, true)?;
                    self.match_trade_print_virtual(trade, exchange_now_us)?;
                } else {
                    self.advance_internal_deadlines_up_to(exchange_now_us, false)?;
                }
            }
            MarketEvent::Disconnect { symbol, .. } => {
                let mut agg_out = Vec::with_capacity(2);
                self.aggregation
                    .process_market_event_into(event.clone(), &mut agg_out);
                if let Some(sym) = symbol {
                    self.quote_fallbacks.remove(sym);
                    if let Some(budget) = self.books.get_mut(sym) {
                        budget.clear_levels();
                    }
                } else {
                    self.quote_fallbacks.clear();
                    for budget in self.books.values_mut() {
                        budget.clear_levels();
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn refresh_book_budget(&mut self, symbol: &Symbol, exchange_now_us: Timestamp) {
        if let Some(snapshot) = self.displayed_snapshot_at(symbol, exchange_now_us) {
            self.books
                .entry(symbol.clone())
                .or_default()
                .observe(&snapshot, exchange_now_us);
        }
    }
}

fn snapshot_to_displayed(
    book: &TopNSnapshot,
    exchange_now_us: Timestamp,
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
            exchange_now_us,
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
