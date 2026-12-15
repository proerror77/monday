//! 市場數據聚合：TopN SoA + BarBuilder + 多交易所 Joiner
use crate::canonical_book::CanonicalDepthBook;
pub use crate::top_n_snapshot::TopNSnapshot;
use hft_core::latency::LatencyStage;
use hft_core::*;
use ports::*;
use rust_decimal::Decimal;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;

/// K線建構器 - O(1) 累計
pub use ports::TradeStreamMode as TradeBarMode;

#[derive(Debug, Clone)]
pub struct BarBuilder {
    pub symbol: Symbol,
    pub interval_ms: u64,
    pub open_time: Timestamp,
    pub close_time: Timestamp,
    pub open: Option<Price>,
    pub high: Option<Price>,
    pub low: Option<Price>,
    pub close: Option<Price>,
    pub volume: Quantity,
    pub quote_volume: Decimal,
    pub trade_count: u32,
    pub source_venue: Option<VenueId>,
}

impl BarBuilder {
    pub fn new(symbol: Symbol, interval_ms: u64, start_time: Timestamp) -> Self {
        Self {
            symbol,
            interval_ms,
            open_time: start_time,
            close_time: start_time.saturating_add(interval_ms.saturating_mul(1_000)),
            open: None,
            high: None,
            low: None,
            close: None,
            volume: Quantity::zero(),
            quote_volume: Decimal::ZERO,
            trade_count: 0,
            source_venue: None,
        }
    }

    pub fn add_trade(&mut self, trade: &Trade) {
        if trade.price.0 <= Decimal::ZERO || trade.quantity.0 <= Decimal::ZERO {
            return;
        }
        // 設置來源交易所（Phase 1 重構：顯式 venue 語義）
        if self.source_venue.is_none() {
            self.source_venue = trade.source_venue;
        }

        // 設置 OHLC
        if self.open.is_none() {
            self.open = Some(trade.price);
        }

        self.close = Some(trade.price);

        match self.high {
            None => self.high = Some(trade.price),
            Some(high) if trade.price.0 > high.0 => self.high = Some(trade.price),
            _ => {}
        }

        match self.low {
            None => self.low = Some(trade.price),
            Some(low) if trade.price.0 < low.0 => self.low = Some(trade.price),
            _ => {}
        }

        // 累計成交量
        self.volume = Quantity(self.volume.0 + trade.quantity.0);
        self.quote_volume += trade.price.0 * trade.quantity.0;
        self.trade_count += 1;
    }

    fn add_trade_for_mode(&mut self, trade: &Trade, mode: TradeBarMode) -> bool {
        let include = match mode {
            TradeBarMode::Raw | TradeBarMode::Both => trade.aggregate.is_none(),
            TradeBarMode::Aggregate => trade.aggregate.is_some(),
            TradeBarMode::None => false,
        };
        if include {
            self.add_trade(trade);
        }
        include
    }

    pub fn is_complete(&self, current_time: Timestamp) -> bool {
        current_time >= self.close_time
    }

    pub fn build(&self) -> Option<AggregatedBar> {
        if let (Some(open), Some(high), Some(low), Some(close)) =
            (self.open, self.high, self.low, self.close)
        {
            Some(AggregatedBar {
                symbol: self.symbol.clone(),
                interval_ms: self.interval_ms,
                open_time: self.open_time,
                close_time: self.close_time,
                open,
                high,
                low,
                close,
                volume: self.volume,
                quote_volume: Some(self.quote_volume),
                trade_count: self.trade_count,
                source_venue: self.source_venue,
                timestamps: Default::default(),
            })
        } else {
            None
        }
    }
}

const DEFAULT_ARB_MIN_SPREAD_BPS: Decimal = Decimal::from_parts(5, 0, 0, false, 0);

/// 多交易所深度 Joiner - 合併來自不同交易所的同一品種
#[derive(Debug)]
pub struct CrossExchangeJoiner {
    pub symbol: Symbol,
    pub exchanges: FxHashMap<VenueId, Arc<TopNSnapshot>>,
    pub last_update: Timestamp,
}

impl CrossExchangeJoiner {
    pub fn new(symbol: Symbol) -> Self {
        Self {
            symbol,
            exchanges: FxHashMap::default(),
            last_update: 0,
        }
    }

    #[inline]
    pub fn update_exchange(&mut self, exchange: VenueId, snapshot: Arc<TopNSnapshot>) {
        self.last_update = std::cmp::max(self.last_update, snapshot.timestamp);
        self.exchanges.insert(exchange, snapshot);
    }

    /// 檢查是否有套利機會（精確 Decimal 比較，無 6-dp 截斷）
    pub fn check_arbitrage_opportunity(
        &self,
        min_spread_bps: Decimal,
    ) -> Option<ArbitrageOpportunity> {
        if self.exchanges.len() < 2 {
            return None;
        }

        let mut best_bid: Option<(Price, VenueId)> = None;
        let mut best_ask: Option<(Price, VenueId)> = None;

        for (&exchange, snapshot) in &self.exchanges {
            if let Some(&bid_price) = snapshot.bid_prices.first() {
                if bid_price.0 > Decimal::ZERO
                    && best_bid.is_none_or(|(current, _)| bid_price > current)
                {
                    best_bid = Some((bid_price, exchange));
                }
            }

            if let Some(&ask_price) = snapshot.ask_prices.first() {
                if ask_price.0 > Decimal::ZERO
                    && best_ask.is_none_or(|(current, _)| ask_price < current)
                {
                    best_ask = Some((ask_price, exchange));
                }
            }
        }

        let ((bid_price, bid_venue), (ask_price, ask_venue)) = (best_bid?, best_ask?);
        if bid_venue == ask_venue || bid_price <= ask_price {
            return None;
        }

        let mid = bid_price
            .0
            .checked_add(ask_price.0)?
            .checked_div(Decimal::TWO)?;
        if mid <= Decimal::ZERO {
            return None;
        }
        let spread_bps = bid_price
            .0
            .checked_sub(ask_price.0)?
            .checked_mul(Decimal::from(10_000))?
            .checked_div(mid)?;
        if spread_bps < min_spread_bps {
            return None;
        }

        let bid_qty = self.exchanges[&bid_venue]
            .bid_quantities
            .first()
            .copied()
            .unwrap_or_else(Quantity::zero);
        let ask_qty = self.exchanges[&ask_venue]
            .ask_quantities
            .first()
            .copied()
            .unwrap_or_else(Quantity::zero);
        let max_qty = if bid_qty < ask_qty { bid_qty } else { ask_qty };

        Some(ArbitrageOpportunity {
            symbol: self.symbol.clone(),
            bid_venue,
            ask_venue,
            spread_bps: Bps(spread_bps.normalize()),
            max_quantity: max_qty,
            timestamp: self.last_update,
        })
    }

    /// 高性能套利机会检查 (保留邊界簽名，轉交精確計算)
    #[inline]
    pub fn check_arbitrage_opportunity_fast(
        &self,
        min_spread_bps: FixedBps,
    ) -> Option<ArbitrageOpportunity> {
        self.check_arbitrage_opportunity(min_spread_bps.to_decimal())
    }
}

/// Dense per-instrument state stored inline in [`AggregationEngine::slots`], unifying
/// canonical L2 reconstruction, registered tick/lot precision, BBO quote overlay, and
/// O(1) dirty tracking behind a single [`InstrumentSlot`] lookup.
struct InstrumentBookSlot {
    key: VenueSymbol,
    canonical: Option<CanonicalDepthBook>,
    precision: Option<InstrumentPrecision>,
    quote_overlay: Option<TopOfBook>,
    dirty_orderbook: bool,
}

/// 聚合引擎 - 統一管理所有聚合功能
pub struct AggregationEngine {
    pub top_n: usize,
    /// Maps `(VenueId, Symbol)` to its dense [`InstrumentSlot`] index in `slots`.
    slot_index: FxHashMap<VenueSymbol, InstrumentSlot>,
    /// Unified per-instrument storage for canonical books, precision contracts, quote overlays,
    /// and per-tick dirty flags.
    slots: Vec<InstrumentBookSlot>,
    /// Compact list of dirty slots since the last `mark_snapshot_published()`.
    dirty_slots: smallvec::SmallVec<[InstrumentSlot; 8]>,
    /// 4-byte cache of the most recently updated slot (zero Arc clone on miss, zero hash on hit).
    last_slot: Option<InstrumentSlot>,
    last_book_generation: u64,
    // Keep at most one displaced allocation. Arc::get_mut protects retained readers.
    recycled_book: Option<Arc<TopNSnapshot>>,
    /// Cached max timestamp across active orderbooks (`None` when invalidated by eviction).
    latest_timestamp: Option<Timestamp>,
    /// 不可变共享订单簿（per-venue）：只在有变更时替换 Arc
    pub orderbooks: FxHashMap<VenueSymbol, Arc<TopNSnapshot>>,
    pub bar_builders: FxHashMap<(Symbol, u64), BarBuilder>,
    pub joiners: FxHashMap<Symbol, CrossExchangeJoiner>,
    pub stale_threshold_us: u64,
    /// 变更追踪：记录哪些 symbol 的订单簿发生了变化
    pub changed_symbols: FxHashSet<Symbol>,
    /// Per-venue orderbook keys modified since the last `mark_snapshot_published()`,
    /// stored inline for 1–8 dirty keys per tick without extra hash-set overhead.
    changed_orderbook_keys: smallvec::SmallVec<[VenueSymbol; 8]>,
    /// True only if at least one symbol has ever been joined across >=2 venues.
    has_multi_venue_joiner: bool,
    /// 快照版本号，用于追踪变化
    pub snapshot_version: u64,
    trade_bar_mode: TradeBarMode,
    enable_trade_bar_synthesis: bool,
}

impl Default for AggregationEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AggregationEngine {
    pub fn new() -> Self {
        Self::with_config(10, 3000)
    }

    pub fn with_config(top_n: usize, stale_threshold_us: u64) -> Self {
        Self {
            top_n,
            slot_index: FxHashMap::with_capacity_and_hasher(64, Default::default()),
            slots: Vec::with_capacity(64),
            dirty_slots: smallvec::SmallVec::new(),
            last_slot: None,
            last_book_generation: 0,
            recycled_book: None,
            latest_timestamp: Some(0),
            orderbooks: FxHashMap::with_capacity_and_hasher(64, Default::default()),
            bar_builders: FxHashMap::with_capacity_and_hasher(128, Default::default()),
            joiners: FxHashMap::with_capacity_and_hasher(32, Default::default()),
            stale_threshold_us,
            changed_symbols: FxHashSet::with_capacity_and_hasher(64, Default::default()),
            changed_orderbook_keys: smallvec::SmallVec::new(),
            has_multi_venue_joiner: false,
            snapshot_version: 0,
            trade_bar_mode: TradeBarMode::Raw,
            enable_trade_bar_synthesis: true,
        }
    }

    /// Pre-registers `(VenueId, Symbol)` and returns its dense [`InstrumentSlot`] index.
    #[inline]
    pub fn register_instrument_slot(&mut self, key: VenueSymbol) -> InstrumentSlot {
        self.ensure_slot(&key)
    }

    /// Looks up the dense [`InstrumentSlot`] assigned to `key`, if registered.
    #[inline]
    pub fn instrument_slot(&self, key: &VenueSymbol) -> Option<InstrumentSlot> {
        self.slot_index.get(key).copied()
    }

    #[inline]
    fn lookup_slot_parts(&mut self, venue: VenueId, symbol: &Symbol) -> Option<InstrumentSlot> {
        if let Some(slot_id) = self.last_slot {
            if let Some(slot) = self.slots.get(slot_id.index()) {
                if slot.key.venue == venue && &slot.key.symbol == symbol {
                    return Some(slot_id);
                }
            }
        }
        let key = VenueSymbol::new(venue, symbol.clone());
        let slot_id = *self.slot_index.get(&key)?;
        self.last_slot = Some(slot_id);
        Some(slot_id)
    }

    #[inline]
    fn ensure_slot(&mut self, key: &VenueSymbol) -> InstrumentSlot {
        if let Some(&slot) = self.slot_index.get(key) {
            return slot;
        }
        let slot = InstrumentSlot::new(
            u32::try_from(self.slots.len()).expect("aggregation instrument slot count exceeds u32"),
        );
        let collides_with_other_venue = !self.has_multi_venue_joiner
            && self.slots.iter().any(|existing| {
                existing.key.symbol == key.symbol && existing.key.venue != key.venue
            });
        self.slots.push(InstrumentBookSlot {
            key: key.clone(),
            canonical: None,
            precision: None,
            quote_overlay: None,
            dirty_orderbook: false,
        });
        self.slot_index.insert(key.clone(), slot);
        if collides_with_other_venue {
            self.activate_multi_venue_joiners();
        }
        slot
    }

    /// Lazily populates `self.joiners` from `self.orderbooks` only once a symbol is registered on
    /// two or more venues, keeping single-venue hot paths free of duplicate `Arc` refcount churn
    /// and `joiners` HashMap remove/re-insert overhead.
    fn activate_multi_venue_joiners(&mut self) {
        self.has_multi_venue_joiner = true;
        for (vs, snap) in &self.orderbooks {
            let joiner = self
                .joiners
                .entry(vs.symbol.clone())
                .or_insert_with(|| CrossExchangeJoiner::new(vs.symbol.clone()));
            joiner.update_exchange(vs.venue, Arc::clone(snap));
        }
    }

    #[inline]
    fn mark_slot_dirty(&mut self, slot_id: InstrumentSlot) {
        let slot = &mut self.slots[slot_id.index()];
        if !slot.dirty_orderbook {
            slot.dirty_orderbook = true;
            let key = slot.key.clone();
            self.dirty_slots.push(slot_id);
            self.changed_orderbook_keys.push(key.clone());
            self.changed_symbols.insert(key.symbol);
        }
    }

    #[inline]
    fn update_latest_timestamp(&mut self, prev_ts: Option<Timestamp>, next_ts: Timestamp) {
        if let Some(current) = self.latest_timestamp {
            if next_ts >= current {
                self.latest_timestamp = Some(next_ts);
            } else if prev_ts == Some(current) {
                // The orderbook holding the cached maximum rolled backward in timestamp (for
                // example, a newer-sequence L2 update replaced a quote overlay with a slightly
                // larger timestamp). Invalidate so `get_latest_timestamp` recomputes the exact
                // maximum across active orderbooks.
                self.latest_timestamp = None;
            }
        }
    }

    /// Configure whether trades synthesize OHLCV bars (disable when exchange klines are authoritative).
    #[must_use]
    pub fn with_trade_bar_synthesis(mut self, enabled: bool) -> Self {
        self.enable_trade_bar_synthesis = enabled;
        self
    }

    pub fn set_trade_bar_synthesis(&mut self, enabled: bool) {
        self.enable_trade_bar_synthesis = enabled;
    }

    /// Configure which trade channel contributes to OHLCV bars.
    #[must_use]
    pub fn with_trade_bar_mode(mut self, mode: TradeBarMode) -> Self {
        self.trade_bar_mode = mode;
        self
    }

    pub fn set_trade_bar_mode(&mut self, mode: TradeBarMode) {
        self.trade_bar_mode = mode;
    }

    /// Register per-instrument fixed-point precision for canonical depth book reconstruction.
    pub fn register_instrument_precision(
        &mut self,
        key: VenueSymbol,
        precision: InstrumentPrecision,
    ) {
        let slot_id = self.ensure_slot(&key);
        let slot = &mut self.slots[slot_id.index()];
        if let Some(book) = slot.canonical.as_mut() {
            book.try_upgrade_precision(precision.clone());
        }
        slot.precision = Some(precision);
    }

    /// Look up registered per-instrument precision for `(VenueId, Symbol)`.
    #[inline]
    pub fn instrument_precision(&self, key: &VenueSymbol) -> Option<&InstrumentPrecision> {
        let slot_id = *self.slot_index.get(key)?;
        self.slots[slot_id.index()].precision.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn is_canonical_book_tick_lot(&self, key: &VenueSymbol) -> bool {
        self.slot_index
            .get(key)
            .and_then(|slot| self.slots[slot.index()].canonical.as_ref())
            .is_some_and(CanonicalDepthBook::is_tick_lot_backed)
    }

    /// 處理市場事件並生成輸出事件（不含延遲追蹤）
    ///
    /// 此方法用於處理原始 MarketEvent，不記錄延遲。
    /// 如需延遲追蹤，請使用 `process_tracked_event_into`。
    pub fn process_market_event_into(
        &mut self,
        event: MarketEvent,
        output_events: &mut Vec<MarketEvent>,
    ) {
        match event {
            MarketEvent::Snapshot(snapshot) => {
                let symbol = snapshot.symbol.clone();
                let source_venue = snapshot.source_venue;

                // 替换为新的 Arc（需要 source_venue 才能寫入 per-venue 訂單簿）
                let mut arbitrage_opportunity = None;
                if let Some(venue) = source_venue {
                    let key = VenueSymbol::new(venue, symbol.clone());
                    let slot_id = self.ensure_slot(&key);
                    let generation = if let Some(book) = &self.slots[slot_id.index()].canonical {
                        book.generation
                    } else if let Some(next) = self.last_book_generation.checked_add(1) {
                        self.last_book_generation = next;
                        next
                    } else {
                        output_events.push(MarketEvent::Disconnect {
                            reason: "canonical book generation exhausted".into(),
                            source_venue: Some(venue),
                            symbol: Some(symbol),
                            connection_started_at: None,
                        });
                        return;
                    };
                    let top_n_arc = {
                        let slot = &mut self.slots[slot_id.index()];
                        if slot
                            .canonical
                            .as_ref()
                            .is_some_and(|old| snapshot.sequence < old.sequence)
                        {
                            slot.quote_overlay = None;
                        }
                        let mut canonical = CanonicalDepthBook::from_snapshot(
                            &snapshot,
                            generation,
                            slot.precision.as_ref(),
                        );
                        let (top_n_arc, drop_stale_quote) = match slot.quote_overlay.as_ref() {
                            Some(quote) if quote.sequence > canonical.sequence => {
                                (canonical.top_n_with_quote_arc(self.top_n, quote), false)
                            }
                            Some(_) => (canonical.top_n_arc(self.top_n), true),
                            None => {
                                let snapshot = canonical
                                    .top_n_arc_reusing(self.top_n, self.recycled_book.take());
                                (snapshot, false)
                            }
                        };
                        if drop_stale_quote {
                            slot.quote_overlay = None;
                        }
                        slot.canonical = Some(canonical);
                        top_n_arc
                    };
                    let next_ts = top_n_arc.timestamp;
                    let prev_ts = if self.has_multi_venue_joiner {
                        let prev = if let Some(ob_slot) = self.orderbooks.get_mut(&key) {
                            let old = ob_slot.timestamp;
                            *ob_slot = Arc::clone(&top_n_arc);
                            Some(old)
                        } else {
                            self.orderbooks.insert(key, Arc::clone(&top_n_arc));
                            None
                        };
                        let joiner = self
                            .joiners
                            .entry(symbol.clone())
                            .or_insert_with(|| CrossExchangeJoiner::new(symbol.clone()));
                        joiner.update_exchange(venue, top_n_arc);
                        if joiner.exchanges.len() >= 2 {
                            arbitrage_opportunity =
                                joiner.check_arbitrage_opportunity(DEFAULT_ARB_MIN_SPREAD_BPS);
                        }
                        prev
                    } else if let Some(ob_slot) = self.orderbooks.get_mut(&key) {
                        let old = ob_slot.timestamp;
                        *ob_slot = top_n_arc;
                        Some(old)
                    } else {
                        self.orderbooks.insert(key, top_n_arc);
                        None
                    };
                    self.update_latest_timestamp(prev_ts, next_ts);
                    self.mark_slot_dirty(slot_id);
                } else {
                    self.changed_symbols.insert(symbol);
                }

                // 將原始快照事件透傳給策略（允許策略基於 LOB 做決策，如 OBI）。
                // 保留所有權移動，避免克隆整個 L2 snapshot。
                output_events.push(MarketEvent::Snapshot(snapshot));
                if let Some(arb_opp) = arbitrage_opportunity {
                    output_events.push(MarketEvent::Arbitrage(arb_opp));
                }
            }

            MarketEvent::Update(update) => {
                let Some(venue) = update.source_venue else {
                    let symbol = update.symbol;
                    output_events.push(MarketEvent::Disconnect {
                        reason: format!("book update for {} has no source venue", symbol.as_str()),
                        source_venue: None,
                        symbol: Some(symbol),
                        connection_started_at: None,
                    });
                    return;
                };

                if update.is_snapshot {
                    let snapshot = MarketSnapshot {
                        symbol: update.symbol,
                        timestamp: update.timestamp,
                        bids: update.bids,
                        asks: update.asks,
                        sequence: update.sequence,
                        source_venue: Some(venue),
                        timestamps: update.timestamps,
                        provider_identity: None,
                        is_synthetic: update.is_synthetic,
                    };
                    self.process_market_event_into(MarketEvent::Snapshot(snapshot), output_events);
                    return;
                }

                let Some(slot_id) = self.lookup_slot_parts(venue, &update.symbol) else {
                    let symbol = update.symbol;
                    output_events.push(MarketEvent::Disconnect {
                        reason: format!(
                            "delta arrived before snapshot for {}:{}",
                            venue,
                            symbol.as_str()
                        ),
                        source_venue: Some(venue),
                        symbol: Some(symbol),
                        connection_started_at: None,
                    });
                    return;
                };
                let Some(canonical_seq) = self.slots[slot_id.index()]
                    .canonical
                    .as_ref()
                    .map(|b| b.sequence)
                else {
                    let symbol = update.symbol;
                    output_events.push(MarketEvent::Disconnect {
                        reason: format!(
                            "delta arrived before snapshot for {}:{}",
                            venue,
                            symbol.as_str()
                        ),
                        source_venue: Some(venue),
                        symbol: Some(symbol),
                        connection_started_at: None,
                    });
                    return;
                };

                let expected = canonical_seq.saturating_add(1);
                if update.sequence < expected {
                    return;
                }
                if update
                    .first_sequence
                    .is_some_and(|first_sequence| first_sequence > expected)
                {
                    let slot = &mut self.slots[slot_id.index()];
                    let key = slot.key.clone();
                    slot.canonical = None;
                    slot.quote_overlay = None;
                    self.orderbooks.remove(&key);
                    self.latest_timestamp = None;
                    self.mark_slot_dirty(slot_id);
                    if self.has_multi_venue_joiner {
                        if let Some(joiner) = self.joiners.get_mut(&key.symbol) {
                            joiner.exchanges.remove(&venue);
                        }
                    }
                    output_events.push(MarketEvent::Disconnect {
                        reason: format!(
                            "book sequence gap for {}:{} expected {}, received {:?}-{}",
                            venue,
                            key.symbol.as_str(),
                            expected,
                            update.first_sequence,
                            update.sequence
                        ),
                        source_venue: Some(venue),
                        symbol: Some(key.symbol),
                        connection_started_at: None,
                    });
                    return;
                }

                let (prev_ts, updated_ts, arbitrage_opportunity) = if self.has_multi_venue_joiner {
                    let symbol = update.symbol.clone();
                    let joiner = self
                        .joiners
                        .entry(symbol.clone())
                        .or_insert_with(|| CrossExchangeJoiner::new(symbol));
                    joiner.exchanges.remove(&venue);

                    let slot = &mut self.slots[slot_id.index()];
                    let canonical = slot.canonical.as_mut().expect("checked above");
                    let drop_stale_quote;
                    let quote_for_overlay = match slot.quote_overlay.as_ref() {
                        Some(quote) if quote.sequence > update.sequence => {
                            drop_stale_quote = false;
                            Some(quote)
                        }
                        Some(_) => {
                            drop_stale_quote = true;
                            None
                        }
                        None => {
                            drop_stale_quote = false;
                            None
                        }
                    };
                    let (prev_ts, next_arc) = if let Some(ob_slot) =
                        self.orderbooks.get_mut(&slot.key)
                    {
                        let old_ts = ob_slot.timestamp;
                        let arc = if let Some(in_place) = Arc::get_mut(ob_slot) {
                            match quote_for_overlay {
                                Some(quote) => {
                                    canonical.apply_update(&update);
                                    canonical
                                        .fill_top_n_with_quote_into(self.top_n, quote, in_place);
                                }
                                None => {
                                    canonical.apply_update_with_in_place_top_n(
                                        &update,
                                        Some((self.top_n, in_place)),
                                    );
                                }
                            }
                            Arc::clone(ob_slot)
                        } else {
                            canonical.apply_update(&update);
                            let fresh = match quote_for_overlay {
                                Some(quote) => canonical.top_n_with_quote_arc(self.top_n, quote),
                                None => canonical.top_n_arc(self.top_n),
                            };
                            *ob_slot = Arc::clone(&fresh);
                            fresh
                        };
                        (Some(old_ts), arc)
                    } else {
                        canonical.apply_update(&update);
                        let fresh = match quote_for_overlay {
                            Some(quote) => canonical.top_n_with_quote_arc(self.top_n, quote),
                            None => canonical.top_n_arc(self.top_n),
                        };
                        self.orderbooks.insert(slot.key.clone(), Arc::clone(&fresh));
                        (None, fresh)
                    };
                    if drop_stale_quote {
                        slot.quote_overlay = None;
                    }
                    let ts = next_arc.timestamp;
                    joiner.update_exchange(venue, next_arc);
                    let arb = if joiner.exchanges.len() >= 2 {
                        joiner.check_arbitrage_opportunity(DEFAULT_ARB_MIN_SPREAD_BPS)
                    } else {
                        None
                    };
                    (prev_ts, ts, arb)
                } else {
                    // Single-venue fast path: `orderbooks` is the sole Arc owner between
                    // publishes, so `Arc::get_mut` patches `TopNSnapshot` in-place with zero
                    // joiner HashMap lookups and zero atomic Arc refcount churn.
                    let slot = &mut self.slots[slot_id.index()];
                    let canonical = slot.canonical.as_mut().expect("checked above");
                    let drop_stale_quote;
                    let quote_for_overlay = match slot.quote_overlay.as_ref() {
                        Some(quote) if quote.sequence > update.sequence => {
                            drop_stale_quote = false;
                            Some(quote)
                        }
                        Some(_) => {
                            drop_stale_quote = true;
                            None
                        }
                        None => {
                            drop_stale_quote = false;
                            None
                        }
                    };
                    let (prev_ts, ts) = if let Some(ob_slot) = self.orderbooks.get_mut(&slot.key) {
                        let old_ts = ob_slot.timestamp;
                        let next_ts = if let Some(in_place) = Arc::get_mut(ob_slot) {
                            match quote_for_overlay {
                                Some(quote) => {
                                    canonical.apply_update(&update);
                                    canonical
                                        .fill_top_n_with_quote_into(self.top_n, quote, in_place);
                                }
                                None => {
                                    canonical.apply_update_with_in_place_top_n(
                                        &update,
                                        Some((self.top_n, in_place)),
                                    );
                                }
                            }
                            in_place.timestamp
                        } else {
                            canonical.apply_update(&update);
                            let fresh = match quote_for_overlay {
                                Some(quote) => canonical.top_n_with_quote_arc(self.top_n, quote),
                                None => canonical.top_n_arc(self.top_n),
                            };
                            let ts = fresh.timestamp;
                            *ob_slot = fresh;
                            ts
                        };
                        (Some(old_ts), next_ts)
                    } else {
                        canonical.apply_update(&update);
                        let fresh = match quote_for_overlay {
                            Some(quote) => canonical.top_n_with_quote_arc(self.top_n, quote),
                            None => canonical.top_n_arc(self.top_n),
                        };
                        let ts = fresh.timestamp;
                        self.orderbooks.insert(slot.key.clone(), fresh);
                        (None, ts)
                    };
                    if drop_stale_quote {
                        slot.quote_overlay = None;
                    }
                    (prev_ts, ts, None)
                };
                self.update_latest_timestamp(prev_ts, updated_ts);
                self.mark_slot_dirty(slot_id);
                output_events.push(MarketEvent::Update(update));
                if let Some(opportunity) = arbitrage_opportunity {
                    output_events.push(MarketEvent::Arbitrage(opportunity));
                }
            }

            MarketEvent::Quote(quote) => {
                let symbol = quote.symbol.clone();
                let Some(venue) = quote.source_venue else {
                    output_events.push(MarketEvent::Disconnect {
                        reason: format!("BBO update for {} has no source venue", symbol.as_str()),
                        source_venue: None,
                        symbol: Some(symbol),
                        connection_started_at: None,
                    });
                    return;
                };
                let key = VenueSymbol::new(venue, symbol.clone());

                if quote.bid.price <= Price::zero()
                    || quote.ask.price <= Price::zero()
                    || quote.bid.quantity <= Quantity::zero()
                    || quote.ask.quantity <= Quantity::zero()
                    || quote.bid.price >= quote.ask.price
                {
                    if let Some(&slot_id) = self.slot_index.get(&key) {
                        let slot = &mut self.slots[slot_id.index()];
                        slot.canonical = None;
                        slot.quote_overlay = None;
                        self.mark_slot_dirty(slot_id);
                    } else {
                        self.changed_symbols.insert(symbol.clone());
                        if !self.changed_orderbook_keys.contains(&key) {
                            self.changed_orderbook_keys.push(key.clone());
                        }
                    }
                    self.orderbooks.remove(&key);
                    self.latest_timestamp = None;
                    if let Some(joiner) = self.joiners.get_mut(&symbol) {
                        joiner.exchanges.remove(&venue);
                    }
                    output_events.push(MarketEvent::Disconnect {
                        reason: format!("invalid BBO update for {}:{}", venue, symbol.as_str()),
                        source_venue: Some(venue),
                        symbol: Some(symbol),
                        connection_started_at: None,
                    });
                    return;
                }

                let slot_id = self.ensure_slot(&key);
                let has_canonical = {
                    let slot = &mut self.slots[slot_id.index()];
                    if let Some(existing) = slot.quote_overlay.as_mut() {
                        if existing.sequence >= quote.sequence {
                            return;
                        }
                        if slot
                            .canonical
                            .as_ref()
                            .is_some_and(|book| book.sequence > quote.sequence)
                        {
                            return;
                        }
                        *existing = quote.clone();
                    } else {
                        if slot
                            .canonical
                            .as_ref()
                            .is_some_and(|book| book.sequence > quote.sequence)
                        {
                            return;
                        }
                        slot.quote_overlay = Some(quote.clone());
                    }
                    slot.canonical.is_some()
                };
                if !has_canonical {
                    output_events.push(MarketEvent::Quote(quote));
                    return;
                }
                let (prev_ts, updated_ts, arbitrage_opportunity) = if self.has_multi_venue_joiner {
                    let joiner = self
                        .joiners
                        .entry(symbol.clone())
                        .or_insert_with(|| CrossExchangeJoiner::new(symbol.clone()));
                    joiner.exchanges.remove(&venue);
                    let canonical = self.slots[slot_id.index()]
                        .canonical
                        .as_mut()
                        .expect("checked above");
                    let (prev_ts, next_arc) = if let Some(ob_slot) = self.orderbooks.get_mut(&key) {
                        let old_ts = ob_slot.timestamp;
                        let arc = if let Some(in_place) = Arc::get_mut(ob_slot) {
                            canonical.fill_top_n_with_quote_into(self.top_n, &quote, in_place);
                            Arc::clone(ob_slot)
                        } else {
                            let fresh = canonical.top_n_with_quote_arc(self.top_n, &quote);
                            *ob_slot = Arc::clone(&fresh);
                            fresh
                        };
                        (Some(old_ts), arc)
                    } else {
                        let fresh = canonical.top_n_with_quote_arc(self.top_n, &quote);
                        self.orderbooks.insert(key, Arc::clone(&fresh));
                        (None, fresh)
                    };
                    let ts = next_arc.timestamp;
                    joiner.update_exchange(venue, next_arc);
                    let arb = if joiner.exchanges.len() >= 2 {
                        joiner.check_arbitrage_opportunity(DEFAULT_ARB_MIN_SPREAD_BPS)
                    } else {
                        None
                    };
                    (prev_ts, ts, arb)
                } else {
                    let canonical = self.slots[slot_id.index()]
                        .canonical
                        .as_mut()
                        .expect("checked above");
                    let (prev_ts, ts) = if let Some(ob_slot) = self.orderbooks.get_mut(&key) {
                        let old_ts = ob_slot.timestamp;
                        let next_ts = if let Some(in_place) = Arc::get_mut(ob_slot) {
                            canonical.fill_top_n_with_quote_into(self.top_n, &quote, in_place);
                            in_place.timestamp
                        } else {
                            let fresh = canonical.top_n_with_quote_arc(self.top_n, &quote);
                            let ts = fresh.timestamp;
                            *ob_slot = fresh;
                            ts
                        };
                        (Some(old_ts), next_ts)
                    } else {
                        let fresh = canonical.top_n_with_quote_arc(self.top_n, &quote);
                        let ts = fresh.timestamp;
                        self.orderbooks.insert(key, fresh);
                        (None, ts)
                    };
                    (prev_ts, ts, None)
                };
                self.update_latest_timestamp(prev_ts, updated_ts);
                self.mark_slot_dirty(slot_id);
                output_events.push(MarketEvent::Quote(quote));
                if let Some(opportunity) = arbitrage_opportunity {
                    output_events.push(MarketEvent::Arbitrage(opportunity));
                }
            }

            MarketEvent::Trade(trade) => {
                if trade.price.0 <= Decimal::ZERO || trade.quantity.0 <= Decimal::ZERO {
                    return;
                }
                // Skip synthetic trade-bar synthesis when exchange klines are authoritative
                // (TradeBarMode::None) or synthesis is explicitly disabled.
                if self.enable_trade_bar_synthesis && self.trade_bar_mode != TradeBarMode::None {
                    for interval_ms in [60_000u64, 300_000, 900_000] {
                        // 1m, 5m, 15m in microseconds (Timestamp is microseconds).
                        let interval_us = interval_ms.saturating_mul(1_000);
                        let interval_start = (trade.timestamp / interval_us) * interval_us;
                        let key = (trade.symbol.clone(), interval_ms);

                        let builder = self.bar_builders.entry(key).or_insert_with(|| {
                            BarBuilder::new(trade.symbol.clone(), interval_ms, interval_start)
                        });

                        if builder.is_complete(trade.timestamp) {
                            if let Some(bar) = builder.build() {
                                output_events.push(MarketEvent::Bar(bar));
                            }
                            *builder =
                                BarBuilder::new(trade.symbol.clone(), interval_ms, interval_start);
                        }

                        // Raw `@trade` and aggregate `@aggTrade` overlap when both
                        // channels are selected. The adapter bridge carries the
                        // explicit subscription mode; Both uses raw as the sole
                        // OHLCV source while Aggregate admits aggregate-only bars.
                        builder.add_trade_for_mode(&trade, self.trade_bar_mode);
                    }
                }
                output_events.push(MarketEvent::Trade(trade));
            }

            MarketEvent::Disconnect {
                reason,
                source_venue,
                symbol,
                connection_started_at,
            } => {
                let scoped_symbol = symbol.as_ref().filter(|value| !value.as_str().is_empty());
                let matches_disconnect = |key: &VenueSymbol| {
                    source_venue.is_none_or(|venue| key.venue == venue)
                        && scoped_symbol.is_none_or(|value| &key.symbol == value)
                };
                let mut invalidated_slots: smallvec::SmallVec<[InstrumentSlot; 8]> =
                    smallvec::SmallVec::new();
                for (idx, slot) in self.slots.iter_mut().enumerate() {
                    if matches_disconnect(&slot.key) {
                        slot.canonical = None;
                        slot.quote_overlay = None;
                        if self.orderbooks.remove(&slot.key).is_some() {
                            if let Some(joiner) = self.joiners.get_mut(&slot.key.symbol) {
                                joiner.exchanges.remove(&slot.key.venue);
                            }
                            invalidated_slots.push(InstrumentSlot::new(idx as u32));
                        }
                    }
                }
                if !invalidated_slots.is_empty() {
                    self.latest_timestamp = None;
                    for slot_id in invalidated_slots {
                        self.mark_slot_dirty(slot_id);
                    }
                }
                self.joiners
                    .retain(|_, joiner| !joiner.exchanges.is_empty());
                output_events.push(MarketEvent::Disconnect {
                    reason,
                    source_venue,
                    symbol,
                    connection_started_at,
                });
            }

            _ => {
                // 其他事件直接透傳
                output_events.push(event);
            }
        }
    }

    pub fn get_market_view(&self, symbol: &Symbol) -> Option<Arc<TopNSnapshot>> {
        // 返回任一場所該 symbol 的 TopN（若存在）
        for (vs, snap) in &self.orderbooks {
            if &vs.symbol == symbol {
                return Some(snap.clone());
            }
        }
        None
    }

    pub(crate) fn canonical_top_n(&self, key: &VenueSymbol) -> Option<Arc<TopNSnapshot>> {
        let slot_id = *self.slot_index.get(key)?;
        let slot = &self.slots[slot_id.index()];
        let book = slot.canonical.as_ref()?;
        if let Some(cached) = book.cached_top_n_arc(self.top_n) {
            return Some(cached);
        }
        if slot.quote_overlay.is_none() {
            if let Some(snap) = self.orderbooks.get(key) {
                if snap.sequence == book.sequence && snap.generation == book.generation {
                    return Some(Arc::clone(snap));
                }
            }
        }
        Some(Arc::new(book.top_n(self.top_n)))
    }

    /// Validates that no symbol is active across multiple venues simultaneously, then
    /// collects mid-prices strictly for `changed_symbols` (or all active symbols when
    /// `full_sync` is requested) into `out` without map allocations.
    pub(crate) fn collect_changed_mark_prices_into(
        &self,
        full_sync: bool,
        out: &mut Vec<(Symbol, Price)>,
    ) -> HftResult<()> {
        out.clear();
        if self.orderbooks.is_empty() {
            return Ok(());
        }
        if self.has_multi_venue_joiner {
            for (symbol, joiner) in &self.joiners {
                if joiner.exchanges.len() > 1 {
                    let mut venues = joiner.exchanges.keys().copied();
                    let first = venues.next().expect("len > 1");
                    let second = venues.next().expect("len > 1");
                    return Err(HftError::Execution(format!(
                        "portfolio mark-to-market collision for {} across venues {} and {}",
                        symbol, first, second
                    )));
                }
            }
        }
        if full_sync {
            if self.has_multi_venue_joiner {
                for (symbol, joiner) in &self.joiners {
                    if let Some(snap) = joiner.exchanges.values().next() {
                        if let Some(mid_price) = snap.get_mid_price() {
                            out.push((symbol.clone(), mid_price));
                        }
                    }
                }
            } else {
                for (vs, snap) in &self.orderbooks {
                    if let Some(mid_price) = snap.get_mid_price() {
                        out.push((vs.symbol.clone(), mid_price));
                    }
                }
            }
        } else if !self.has_multi_venue_joiner && !self.dirty_slots.is_empty() {
            for &slot_id in &self.dirty_slots {
                let key = &self.slots[slot_id.index()].key;
                if let Some(snap) = self.orderbooks.get(key) {
                    if let Some(mid_price) = snap.get_mid_price() {
                        out.push((key.symbol.clone(), mid_price));
                    }
                }
            }
        } else {
            for symbol in &self.changed_symbols {
                if let Some(joiner) = self.joiners.get(symbol) {
                    if let Some(snap) = joiner.exchanges.values().next() {
                        if let Some(mid_price) = snap.get_mid_price() {
                            out.push((symbol.clone(), mid_price));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn is_canonical_book_crossed(&self, key: &VenueSymbol) -> bool {
        self.slot_index
            .get(key)
            .and_then(|slot| self.slots[slot.index()].canonical.as_ref())
            .is_some_and(CanonicalDepthBook::is_crossed)
    }

    /// Direct O(1) integer BBO view on a tick-lot canonical book by `(VenueId, Symbol)`.
    #[inline]
    pub fn bbo_ticks(&self, key: &VenueSymbol) -> Option<crate::CanonicalBboTicks> {
        let slot_id = *self.slot_index.get(key)?;
        self.bbo_ticks_by_slot(slot_id)
    }

    /// Direct O(1) integer BBO view by pre-registered [`InstrumentSlot`] (zero hash lookup,
    /// zero `i64 -> Decimal` conversion).
    #[inline]
    pub fn bbo_ticks_by_slot(&self, slot: InstrumentSlot) -> Option<crate::CanonicalBboTicks> {
        let entry = self.slots.get(slot.index())?;
        entry
            .canonical
            .as_ref()?
            .bbo_ticks(entry.quote_overlay.as_ref())
    }

    /// Direct stack-allocated Top-N integer `(TickPrice, LotQty)` levels by [`InstrumentSlot`].
    #[inline]
    pub fn top_n_ticks_by_slot(
        &self,
        slot: InstrumentSlot,
        levels: usize,
    ) -> Option<crate::CanonicalTopNTicks> {
        let entry = self.slots.get(slot.index())?;
        entry
            .canonical
            .as_ref()?
            .top_n_ticks(levels, entry.quote_overlay.as_ref())
    }

    /// Read-only full-depth canonical L2 probe incorporating any newer quote overlay.
    pub fn probe_l2_depth(
        &self,
        key: &VenueSymbol,
        side: Side,
        limit_price: Price,
    ) -> Option<crate::CanonicalL2Probe> {
        let slot_id = *self.slot_index.get(key)?;
        let slot = &self.slots[slot_id.index()];
        let book = slot.canonical.as_ref()?;
        Some(book.probe_l2_depth(side, limit_price, slot.quote_overlay.as_ref()))
    }

    /// Fast-path O(1) BBO reader for markout capture when no own resting book orders exist.
    #[inline]
    pub(crate) fn markout_bbo(
        &self,
        key: &VenueSymbol,
    ) -> Option<crate::markouts_microprice::MarkoutBbo> {
        let slot_id = *self.slot_index.get(key)?;
        let slot = &self.slots[slot_id.index()];
        if let Some(book) = slot.canonical.as_ref() {
            return Some(book.best_bbo_for_markout(slot.quote_overlay.as_ref()));
        }
        let quote = slot.quote_overlay.as_ref()?;
        let bp = Price(crate::top_n_snapshot::normalize_decimal(quote.bid.price.0));
        let bq = Quantity(crate::top_n_snapshot::normalize_decimal(
            quote.bid.quantity.0,
        ));
        let ap = Price(crate::top_n_snapshot::normalize_decimal(quote.ask.price.0));
        let aq = Quantity(crate::top_n_snapshot::normalize_decimal(
            quote.ask.quantity.0,
        ));
        let bbo = (bp.0 > Decimal::ZERO
            && bq.0 > Decimal::ZERO
            && ap.0 > Decimal::ZERO
            && aq.0 > Decimal::ZERO
            && bp < ap)
            .then_some((bp, bq, ap, aq));
        Some(crate::markouts_microprice::MarkoutBbo {
            timestamp: quote.timestamp,
            is_synthetic: false,
            bbo,
        })
    }

    /// Zero-allocation stack-only Top-16 depth view for own-order-excluded fill markouts.
    /// Reads directly from `canonical_books` (+ same-sequence or newer `quote_overlays`),
    /// independent of `self.top_n`, with quote-only fallback when no L2 book exists yet.
    pub(crate) fn markout_top16(
        &self,
        key: &VenueSymbol,
    ) -> Option<crate::markouts::MarkoutTop16Book> {
        let slot_id = *self.slot_index.get(key)?;
        let slot = &self.slots[slot_id.index()];
        if let Some(book) = slot.canonical.as_ref() {
            return Some(book.top16_for_markout(slot.quote_overlay.as_ref()));
        }
        let quote = slot.quote_overlay.as_ref()?;
        Some(crate::markouts::MarkoutTop16Book::from_top_of_book(quote))
    }

    /// Resolves a unique active venue for `symbol` across canonical books, quote overlays, and
    /// published orderbooks (returns `None` when zero or multiple venues trade `symbol`).
    pub(crate) fn unique_venue_for_symbol(&self, symbol: &Symbol) -> Option<VenueId> {
        let mut unique_venue: Option<VenueId> = None;
        for slot in &self.slots {
            if &slot.key.symbol == symbol
                && (slot.canonical.is_some()
                    || slot.quote_overlay.is_some()
                    || self.orderbooks.contains_key(&slot.key))
            {
                match unique_venue {
                    None => unique_venue = Some(slot.key.venue),
                    Some(prev) if prev != slot.key.venue => return None,
                    Some(_) => {}
                }
            }
        }
        unique_venue
    }

    #[inline]
    fn is_stale_for_cleanup(
        &self,
        current_time: Timestamp,
        local_receive: Option<LocalReceiveTimestamp>,
        fallback_timestamp: Timestamp,
    ) -> bool {
        // Guard against historical/synthetic replay timestamps (>24h clock skew) while still
        // evicting genuinely stale live views using local receive time when available.
        const MAX_CLEANUP_CLOCK_SKEW_US: u64 = 86_400_000_000;
        let reference = local_receive
            .map(LocalReceiveTimestamp::as_micros)
            .unwrap_or(fallback_timestamp);
        let age = current_time.saturating_sub(reference);
        age >= self.stale_threshold_us && age <= MAX_CLEANUP_CLOCK_SKEW_US
    }

    pub fn cleanup_stale_data(&mut self, current_time: Timestamp) {
        if self.stale_threshold_us == u64::MAX {
            return;
        }
        // Keep sequence-validated `canonical_books` intact across quiet lulls: adapters retain
        // their per-topic L2 sequence seeds without a backchannel from Engine, so evicting
        // `canonical_books` here would turn the next valid contiguous delta (`u == prev + 1`)
        // into a permanent "delta arrived before snapshot" Disconnect loop.
        let mut evicted_keys: Vec<VenueSymbol> = Vec::new();
        for (key, snapshot) in &self.orderbooks {
            if self.is_stale_for_cleanup(current_time, snapshot.local_receive, snapshot.timestamp) {
                evicted_keys.push(key.clone());
            }
        }
        if !evicted_keys.is_empty() {
            self.latest_timestamp = None;
        }
        for key in evicted_keys {
            self.orderbooks.remove(&key);
            if let Some(joiner) = self.joiners.get_mut(&key.symbol) {
                joiner.exchanges.remove(&key.venue);
            }
            if let Some(&slot_id) = self.slot_index.get(&key) {
                self.mark_slot_dirty(slot_id);
            } else {
                self.changed_symbols.insert(key.symbol.clone());
                if !self.changed_orderbook_keys.contains(&key) {
                    self.changed_orderbook_keys.push(key);
                }
            }
        }
        self.joiners
            .retain(|_, joiner| !joiner.exchanges.is_empty());
        let stale_threshold_us = self.stale_threshold_us;
        for slot in &mut self.slots {
            if let Some(ref quote) = slot.quote_overlay {
                let reference = quote
                    .timestamps
                    .local_receive
                    .map(LocalReceiveTimestamp::as_micros)
                    .unwrap_or(quote.timestamp);
                let age = current_time.saturating_sub(reference);
                if age >= stale_threshold_us && age <= 86_400_000_000 {
                    slot.quote_overlay = None;
                }
            }
        }

        // 清理過期的 K線建構器
        self.bar_builders.retain(|_, builder| {
            let age = current_time.saturating_sub(builder.close_time);
            !(age >= stale_threshold_us && age <= 86_400_000_000)
        });
    }

    /// 處理帶延遲追蹤的市場事件（熱路徑優化版本）
    ///
    /// 此方法從 TrackedMarketEvent 中提取 tracker，記錄聚合階段延遲，
    /// 然後處理事件並生成輸出。
    ///
    /// # Performance
    ///
    /// - 零拷貝：直接移動 event 所有權
    /// - 延遲追蹤開銷：~5-10ns (單次 record_stage)
    pub fn process_tracked_event_into(
        &mut self,
        mut tracked_event: TrackedMarketEvent,
        output_events: &mut Vec<MarketEvent>,
    ) {
        // 記錄聚合階段開始
        tracked_event
            .tracker
            .record_stage(LatencyStage::Aggregation);

        // 處理事件（移動所有權）
        self.process_market_event_into(tracked_event.event, output_events);

        // TODO: 如果需要，可以將 tracker 附加到輸出事件
        // 目前 output_events 是 Vec<MarketEvent>，不包含 tracker
        // 未來可以考慮輸出 Vec<TrackedMarketEvent> 以保持延遲鏈
    }

    /// 處理單個事件並返回生成的事件（無延遲追蹤）
    pub fn handle_event(&mut self, event: MarketEvent) -> Result<Vec<MarketEvent>, HftError> {
        let mut events = Vec::with_capacity(4);
        self.handle_event_into(event, &mut events)?;
        Ok(events)
    }

    /// 處理事件並將結果寫入提供的緩衝（無延遲追蹤）
    pub fn handle_event_into(
        &mut self,
        event: MarketEvent,
        output_events: &mut Vec<MarketEvent>,
    ) -> Result<(), HftError> {
        self.process_market_event_into(event, output_events);
        Ok(())
    }

    /// 處理帶追蹤的事件並返回生成的事件（含延遲追蹤）
    pub fn handle_tracked_event(
        &mut self,
        tracked_event: TrackedMarketEvent,
    ) -> Result<Vec<MarketEvent>, HftError> {
        let mut events = Vec::with_capacity(4);
        self.handle_tracked_event_into(tracked_event, &mut events)?;
        Ok(events)
    }

    /// 處理帶追蹤的事件並將結果寫入提供的緩衝（含延遲追蹤）
    pub fn handle_tracked_event_into(
        &mut self,
        tracked_event: TrackedMarketEvent,
        output_events: &mut Vec<MarketEvent>,
    ) -> Result<(), HftError> {
        self.process_tracked_event_into(tracked_event, output_events);
        Ok(())
    }

    /// 检查是否应该发布快照（增量版本）
    pub fn should_publish_snapshot(&self) -> bool {
        // 只有在有变更时才发布
        !self.changed_symbols.is_empty()
    }

    /// 标记快照已发布，清除变更标记并增加版本号
    pub fn mark_snapshot_published(&mut self) {
        for slot_id in self.dirty_slots.drain(..) {
            self.slots[slot_id.index()].dirty_orderbook = false;
        }
        self.changed_symbols.clear();
        self.changed_orderbook_keys.clear();
        if self.latest_timestamp.is_none() {
            self.latest_timestamp = Some(
                self.orderbooks
                    .values()
                    .map(|ob| ob.timestamp)
                    .max()
                    .unwrap_or(0),
            );
        }
        self.snapshot_version += 1;
    }

    /// Copies the currently dirty per-venue orderbook keys into `out`.
    pub(crate) fn copy_changed_orderbook_keys_into(&self, out: &mut Vec<VenueSymbol>) {
        if out.as_slice() != self.changed_orderbook_keys.as_slice() {
            out.clear();
            out.extend(self.changed_orderbook_keys.iter().cloned());
        }
    }

    /// Incrementally updates a recycled `MarketView` in place for `prior_dirty_keys` and
    /// `self.changed_orderbook_keys`, eliminating full `FxHashMap` clones on steady-state ticks.
    pub(crate) fn sync_market_view_into(
        &mut self,
        target: &mut MarketView,
        prior_dirty_keys: &[VenueSymbol],
    ) {
        // Adjacent frames often touch the same instrument set. Both ranges
        // read the current snapshot, so identical ranges need only one pass.
        let prior = if prior_dirty_keys == self.changed_orderbook_keys.as_slice() {
            &[]
        } else {
            prior_dirty_keys
        };
        for key in prior.iter().chain(self.changed_orderbook_keys.iter()) {
            match self.orderbooks.get(key) {
                Some(snap) => {
                    if let Some(previous) = target.orderbooks.get_mut(key) {
                        self.recycled_book = Some(std::mem::replace(previous, Arc::clone(snap)));
                    } else {
                        target.orderbooks.insert(key.clone(), Arc::clone(snap));
                    }
                }
                None => {
                    target.orderbooks.remove(key);
                }
            }
        }
        target.arbitrage_opportunities.clear();
        if self.has_multi_venue_joiner {
            target
                .arbitrage_opportunities
                .extend(self.get_all_arbitrage_opportunities());
        }
        target.timestamp = self.get_latest_timestamp();
        target.version = self.snapshot_version;
    }

    /// 构建市场视图快照 (零拷贝：只拷贝 Arc 指针)
    pub fn build_market_view(&self) -> MarketView {
        MarketView {
            orderbooks: self.orderbooks.clone(), // 浅拷贝：只复制 Arc 指针，不复制数据
            arbitrage_opportunities: self.get_all_arbitrage_opportunities(),
            timestamp: self.get_latest_timestamp(),
            version: self.snapshot_version,
        }
    }

    /// 獲取所有套利機會
    fn get_all_arbitrage_opportunities(&self) -> Vec<ArbitrageOpportunity> {
        if !self.has_multi_venue_joiner {
            return Vec::new();
        }
        let mut opportunities = Vec::new();
        for joiner in self.joiners.values() {
            if joiner.exchanges.len() >= 2 {
                if let Some(opp) = joiner.check_arbitrage_opportunity(DEFAULT_ARB_MIN_SPREAD_BPS) {
                    opportunities.push(opp);
                }
            }
        }
        opportunities
    }

    /// 獲取最新時間戳（O(1) 缓存快路径，仅在逐出后按需重算）
    #[inline]
    fn get_latest_timestamp(&self) -> Timestamp {
        if let Some(ts) = self.latest_timestamp {
            return ts;
        }
        self.orderbooks
            .values()
            .map(|ob| ob.timestamp)
            .max()
            .unwrap_or(0)
    }
}

/// 市場視圖 - 引擎對外發佈的快照（不可变共享）
#[derive(Debug, Clone)]
pub struct MarketView {
    /// 订单簿快照（per-venue）：Arc 实现零拷贝共享
    pub orderbooks: FxHashMap<VenueSymbol, Arc<TopNSnapshot>>,
    pub arbitrage_opportunities: Vec<ArbitrageOpportunity>,
    pub timestamp: Timestamp,
    /// 快照版本号，用于变更检测
    pub version: u64,
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::{AggregationEngine, TradeBarMode};
    use hft_core::{MarketDataTimestamps, Price, Quantity, Side, Symbol, VenueId};
    use ports::{AggregateTradeMetadata, MarketEvent, Trade};

    #[test]
    fn aggregate_trade_does_not_double_count_raw_trade_in_bars() {
        let mut engine = AggregationEngine::new().with_trade_bar_mode(TradeBarMode::Both);
        let raw = Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: 1_000_000,
            price: Price::from_f64(100.0).unwrap(),
            quantity: Quantity::from_f64(2.0).unwrap(),
            side: Side::Buy,
            trade_id: "10".to_string(),
            source_venue: Some(VenueId::BINANCE),
            timestamps: MarketDataTimestamps::default(),
            aggregate: None,
        };
        let aggregate = Trade {
            symbol: raw.symbol.clone(),
            timestamp: raw.timestamp,
            price: raw.price,
            quantity: raw.quantity,
            side: raw.side,
            trade_id: "20".to_string(),
            source_venue: raw.source_venue,
            timestamps: raw.timestamps,
            aggregate: Some(AggregateTradeMetadata {
                aggregate_trade_id: 20,
                first_trade_id: 10,
                last_trade_id: 11,
                is_buyer_maker: false,
            }),
        };
        let mut output = Vec::new();
        engine.process_market_event_into(MarketEvent::Trade(raw), &mut output);
        engine.process_market_event_into(MarketEvent::Trade(aggregate), &mut output);

        let builder = engine
            .bar_builders
            .get(&(Symbol::new("BTCUSDT"), 60_000))
            .expect("raw trade initializes the bar");
        assert_eq!(builder.volume, Quantity::from_f64(2.0).unwrap());
        assert_eq!(builder.trade_count, 1);
    }

    #[test]
    fn raw_only_trade_subscription_skips_aggregate_prints() {
        let mut engine = AggregationEngine::new().with_trade_bar_mode(TradeBarMode::Raw);
        let aggregate = Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: 1_000_000,
            price: Price::from_f64(100.0).unwrap(),
            quantity: Quantity::from_f64(2.0).unwrap(),
            side: Side::Buy,
            trade_id: "20".to_string(),
            source_venue: Some(VenueId::BINANCE),
            timestamps: MarketDataTimestamps::default(),
            aggregate: Some(AggregateTradeMetadata {
                aggregate_trade_id: 20,
                first_trade_id: 10,
                last_trade_id: 11,
                is_buyer_maker: false,
            }),
        };
        let mut output = Vec::new();
        engine.process_market_event_into(MarketEvent::Trade(aggregate), &mut output);

        let builder = engine
            .bar_builders
            .get(&(Symbol::new("BTCUSDT"), 60_000))
            .expect("trade timestamp initializes the bar window");
        assert_eq!(builder.trade_count, 0);
        assert!(builder.build().is_none());
    }

    #[test]
    fn aggregate_only_trade_subscription_builds_bars() {
        let mut engine = AggregationEngine::new().with_trade_bar_mode(TradeBarMode::Aggregate);
        let aggregate = Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: 1_000_000,
            price: Price::from_f64(100.0).unwrap(),
            quantity: Quantity::from_f64(2.0).unwrap(),
            side: Side::Buy,
            trade_id: "20".to_string(),
            source_venue: Some(VenueId::BINANCE),
            timestamps: MarketDataTimestamps::default(),
            aggregate: Some(AggregateTradeMetadata {
                aggregate_trade_id: 20,
                first_trade_id: 10,
                last_trade_id: 11,
                is_buyer_maker: false,
            }),
        };
        let mut output = Vec::new();
        engine.process_market_event_into(MarketEvent::Trade(aggregate), &mut output);

        let builder = engine
            .bar_builders
            .get(&(Symbol::new("BTCUSDT"), 60_000))
            .expect("aggregate trade initializes the bar");
        assert_eq!(builder.volume, Quantity::from_f64(2.0).unwrap());
        assert_eq!(builder.trade_count, 1);
    }

    #[test]
    fn both_trade_channels_use_raw_source_when_aggregate_arrives_first() {
        let mut engine = AggregationEngine::new().with_trade_bar_mode(TradeBarMode::Both);
        let aggregate = Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: 1_000_000,
            price: Price::from_f64(100.0).unwrap(),
            quantity: Quantity::from_f64(2.0).unwrap(),
            side: Side::Buy,
            trade_id: "20".to_string(),
            source_venue: Some(VenueId::BINANCE),
            timestamps: MarketDataTimestamps::default(),
            aggregate: Some(AggregateTradeMetadata {
                aggregate_trade_id: 20,
                first_trade_id: 10,
                last_trade_id: 11,
                is_buyer_maker: false,
            }),
        };
        let raw = Trade {
            symbol: aggregate.symbol.clone(),
            timestamp: aggregate.timestamp,
            price: aggregate.price,
            quantity: Quantity::from_f64(1.0).unwrap(),
            side: aggregate.side,
            trade_id: "10".to_string(),
            source_venue: aggregate.source_venue,
            timestamps: aggregate.timestamps,
            aggregate: None,
        };
        let mut output = Vec::new();
        engine.process_market_event_into(MarketEvent::Trade(aggregate), &mut output);
        engine.process_market_event_into(MarketEvent::Trade(raw), &mut output);

        let builder = engine
            .bar_builders
            .get(&(Symbol::new("BTCUSDT"), 60_000))
            .expect("aggregate trade initializes the bar");
        assert_eq!(builder.volume, Quantity::from_f64(1.0).unwrap());
        assert_eq!(builder.trade_count, 1);
    }

    #[test]
    fn trade_bar_synthesis_uses_microsecond_minute_buckets_and_skips_when_disabled() {
        let mut engine = AggregationEngine::new().with_trade_bar_mode(TradeBarMode::Raw);
        let t0 = 1_765_152_000_000_000u64;
        let t1 = t0 + 30_000_000;
        let t2 = t0 + 60_000_000;
        let mk_trade = |ts: u64, px: f64, id: &str| Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: ts,
            price: Price::from_f64(px).unwrap(),
            quantity: Quantity::from_f64(2.0).unwrap(),
            side: Side::Buy,
            trade_id: id.to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: MarketDataTimestamps::default(),
            aggregate: None,
        };

        let mut out = Vec::new();
        engine.process_market_event_into(MarketEvent::Trade(mk_trade(t0, 100.0, "1")), &mut out);
        engine.process_market_event_into(MarketEvent::Trade(mk_trade(t1, 102.0, "2")), &mut out);
        assert!(
            out.iter().all(|e| !matches!(e, MarketEvent::Bar(_))),
            "trades within the same 60s microsecond bucket must not emit a premature bar"
        );

        out.clear();
        engine.process_market_event_into(MarketEvent::Trade(mk_trade(t2, 105.0, "3")), &mut out);
        let bars_1m: Vec<_> = out
            .iter()
            .filter_map(|e| match e {
                MarketEvent::Bar(bar) if bar.interval_ms == 60_000 => Some(bar),
                _ => None,
            })
            .collect();
        assert_eq!(bars_1m.len(), 1);
        assert_eq!(bars_1m[0].open_time, t0);
        assert_eq!(bars_1m[0].close_time, t2);
        assert_eq!(bars_1m[0].close, Price::from_f64(102.0).unwrap());

        // When TradeBarMode::None (exchange klines authoritative), trades synthesize zero bars.
        let mut no_synth = AggregationEngine::new().with_trade_bar_mode(TradeBarMode::None);
        out.clear();
        no_synth.process_market_event_into(MarketEvent::Trade(mk_trade(t0, 100.0, "1")), &mut out);
        no_synth.process_market_event_into(MarketEvent::Trade(mk_trade(t2, 105.0, "2")), &mut out);
        assert!(out.iter().all(|e| matches!(e, MarketEvent::Trade(_))));
        assert!(no_synth.bar_builders.is_empty());
    }

    #[test]
    fn recycled_views_apply_repeated_keys_and_changes_from_both_frames() {
        use hft_core::VenueSymbol;

        let mut agg = AggregationEngine::new();
        let mut view = agg.build_market_view();
        let mut prior = Vec::new();
        let mut out = Vec::new();
        let key = |venue| VenueSymbol::new(venue, Symbol::new("BTCUSDT"));
        for (venue, sequence) in [
            (VenueId::BINANCE, 1),
            (VenueId::BINANCE, 2),
            (VenueId::BYBIT, 3),
        ] {
            agg.process_market_event_into(
                crate::tests::venue_snapshot(venue, sequence, 100.0, 101.0),
                &mut out,
            );
            agg.sync_market_view_into(&mut view, &prior);
            assert_eq!(view.orderbooks[&key(venue)].sequence, sequence);
            agg.copy_changed_orderbook_keys_into(&mut prior);
            assert_eq!(prior, [key(venue)]);
            agg.mark_snapshot_published();
        }
        // A two-frame-old standby still needs a removal from the previous frame.
        agg.orderbooks.remove(&key(VenueId::BYBIT));
        agg.changed_orderbook_keys.push(key(VenueId::BINANCE));
        agg.sync_market_view_into(&mut view, &prior);
        assert!(!view.orderbooks.contains_key(&key(VenueId::BYBIT)));
        assert_eq!(view.orderbooks[&key(VenueId::BINANCE)].sequence, 2);
    }

    #[test]
    fn book_recycling_preserves_readers_and_replaces_all_quote_fields() {
        use hft_core::{LocalReceiveTimestamp, VenueSymbol};
        use std::sync::Arc;

        let mut agg = AggregationEngine::new();
        let key = VenueSymbol::new(VenueId::BINANCE, Symbol::new("BTCUSDT"));
        let mut out = Vec::new();
        let mut old = super::TopNSnapshot::new(key.symbol.clone(), agg.top_n);
        old.is_synthetic = true;
        old.sequence = 50;
        old.timestamp = 500;
        old.local_receive = Some(LocalReceiveTimestamp::new(501));
        old.generation = 5;
        old.ask_prices
            .push(hft_core::Price::from_f64(10.0).unwrap());
        let retained = Arc::new(old);
        agg.recycled_book = Some(retained.clone());
        let snapshot = |seq| crate::tests::venue_snapshot(VenueId::BINANCE, seq, 100.0, 101.0);
        agg.process_market_event_into(snapshot(1), &mut out);
        assert_eq!(retained.sequence, 50);
        assert!(retained.is_synthetic);
        assert!(!Arc::ptr_eq(&retained, &agg.orderbooks[&key]));

        let address = Arc::as_ptr(&retained);
        agg.recycled_book = Some(retained);
        let mut incoming = snapshot(2);
        if let MarketEvent::Snapshot(s) = &mut incoming {
            s.timestamp = 200;
        }
        agg.process_market_event_into(incoming, &mut out);
        let book = &agg.orderbooks[&key];
        assert_eq!(Arc::as_ptr(book), address);
        assert_eq!(book.sequence, 2);
        assert_eq!(book.timestamp, 200);
        assert_eq!(book.local_receive, None);
        assert_eq!(book.generation, 1);
        assert!(!book.is_synthetic);
        assert_eq!(book.ask_prices.len(), 1);
        assert_eq!(
            book.ask_prices[0],
            hft_core::Price::from_f64(101.0).unwrap()
        );
        assert_eq!(book.symbol, key.symbol);

        agg.process_market_event_into(
            MarketEvent::Quote(ports::TopOfBook {
                symbol: key.symbol.clone(),
                timestamp: 400,
                bid: ports::BookLevel::new_unchecked(100.1, 2.0),
                ask: ports::BookLevel::new_unchecked(100.9, 2.0),
                sequence: 4,
                source_venue: Some(key.venue),
                timestamps: MarketDataTimestamps::default(),
            }),
            &mut out,
        );
        agg.recycled_book = Some(Arc::new(super::TopNSnapshot::new(
            key.symbol.clone(),
            agg.top_n,
        )));
        agg.process_market_event_into(snapshot(3), &mut out);
        assert_eq!(agg.orderbooks[&key].sequence, 4);
        assert_eq!(
            agg.orderbooks[&key].ask_prices[0],
            hft_core::Price::from_f64(100.9).unwrap()
        );

        let mut eth = snapshot(5);
        if let MarketEvent::Snapshot(s) = &mut eth {
            s.symbol = Symbol::new("ETHUSDT");
        }
        agg.process_market_event_into(eth, &mut out);
        let eth_key = VenueSymbol::new(key.venue, Symbol::new("ETHUSDT"));
        assert_eq!(agg.orderbooks[&eth_key].symbol, eth_key.symbol);
    }

    #[test]
    fn latest_timestamp_cache_invalidates_when_max_book_timestamp_rolls_back() {
        let mut agg = AggregationEngine::with_config(5, u64::MAX);
        let btc = Symbol::new("BTCUSDT");
        let eth = Symbol::new("ETHUSDT");
        let mut out = Vec::new();

        // 1. BTC snapshot at ts=1000, seq=10; ETH snapshot at ts=1150, seq=10.
        agg.process_market_event_into(
            MarketEvent::Snapshot(ports::MarketSnapshot {
                symbol: btc.clone(),
                timestamp: 1_000,
                bids: vec![ports::BookLevel::new_unchecked(100.0, 1.0)],
                asks: vec![ports::BookLevel::new_unchecked(101.0, 1.0)],
                sequence: 10,
                source_venue: Some(VenueId::BINANCE),
                timestamps: MarketDataTimestamps::default(),
                provider_identity: None,
                is_synthetic: false,
            }),
            &mut out,
        );
        agg.process_market_event_into(
            MarketEvent::Snapshot(ports::MarketSnapshot {
                symbol: eth.clone(),
                timestamp: 1_150,
                bids: vec![ports::BookLevel::new_unchecked(200.0, 1.0)],
                asks: vec![ports::BookLevel::new_unchecked(201.0, 1.0)],
                sequence: 10,
                source_venue: Some(VenueId::BINANCE),
                timestamps: MarketDataTimestamps::default(),
                provider_identity: None,
                is_synthetic: false,
            }),
            &mut out,
        );
        assert_eq!(agg.build_market_view().timestamp, 1_150);

        // 2. BTC quote overlay pushes max timestamp to 1200 at seq=11.
        agg.process_market_event_into(
            MarketEvent::Quote(ports::TopOfBook {
                symbol: btc.clone(),
                timestamp: 1_200,
                bid: ports::BookLevel::new_unchecked(100.1, 2.0),
                ask: ports::BookLevel::new_unchecked(100.9, 2.0),
                sequence: 11,
                source_venue: Some(VenueId::BINANCE),
                timestamps: MarketDataTimestamps::default(),
            }),
            &mut out,
        );
        assert_eq!(agg.build_market_view().timestamp, 1_200);

        // 3. Newer-sequence BTC depth update (seq=11, ts=1100) supersedes quote overlay.
        // Cached max (1200) must invalidate and fall back to ETH's live ts=1150 (never stale 1200).
        agg.process_market_event_into(
            MarketEvent::Update(ports::BookUpdate {
                symbol: btc.clone(),
                timestamp: 1_100,
                bids: vec![ports::BookLevel::new_unchecked(100.0, 3.0)],
                asks: vec![ports::BookLevel::new_unchecked(101.0, 3.0)],
                first_sequence: Some(11),
                sequence: 11,
                is_snapshot: false,
                source_venue: Some(VenueId::BINANCE),
                timestamps: MarketDataTimestamps::default(),
                is_synthetic: false,
            }),
            &mut out,
        );
        assert_eq!(agg.build_market_view().timestamp, 1_150);

        // 4. ETH also rolls back to ts=1050 at seq=11 -> live max across books is now BTC 1100.
        agg.process_market_event_into(
            MarketEvent::Update(ports::BookUpdate {
                symbol: eth,
                timestamp: 1_050,
                bids: vec![ports::BookLevel::new_unchecked(200.0, 2.0)],
                asks: vec![ports::BookLevel::new_unchecked(201.0, 2.0)],
                first_sequence: Some(11),
                sequence: 11,
                is_snapshot: false,
                source_venue: Some(VenueId::BINANCE),
                timestamps: MarketDataTimestamps::default(),
                is_synthetic: false,
            }),
            &mut out,
        );
        assert_eq!(agg.build_market_view().timestamp, 1_100);
    }
}

impl MarketView {
    pub fn execution_price_reference(
        &self,
        intent: &OrderIntent,
    ) -> Option<ExecutionPriceReference> {
        let venue = intent.target_venue?;
        let book = self.get_orderbook(&VenueSymbol::new(venue, intent.symbol.clone()))?;
        let bid = book.bid_prices.first().copied()?;
        let ask = book.ask_prices.first().copied()?;
        if bid.0 <= Decimal::ZERO
            || ask.0 <= Decimal::ZERO
            || bid.0 >= ask.0
            || book
                .bid_quantities
                .first()
                .is_none_or(|quantity| quantity.0 <= Decimal::ZERO)
            || book
                .ask_quantities
                .first()
                .is_none_or(|quantity| quantity.0 <= Decimal::ZERO)
        {
            return None;
        }
        Some(ExecutionPriceReference {
            venue,
            symbol: intent.symbol.clone(),
            side: intent.side,
            price: match intent.side {
                Side::Buy => ask,
                Side::Sell => bid,
            },
            book_sequence: book.sequence,
            received_at: book.local_receive?,
        })
    }

    /// 獲取指定交易對的訂單簿
    pub fn get_orderbook(&self, key: &VenueSymbol) -> Option<&TopNSnapshot> {
        self.orderbooks.get(key).map(|arc| arc.as_ref())
    }

    /// 獲取最佳買價 (精確 Decimal，無 6-dp 截斷)
    pub fn get_best_bid_for_venue(&self, key: &VenueSymbol) -> Option<(Price, Quantity)> {
        let orderbook = self.get_orderbook(key)?;
        let price = *orderbook.bid_prices.first()?;
        let qty = *orderbook.bid_quantities.first()?;
        Some((price, qty))
    }

    /// 獲取最佳賣價 (精確 Decimal，無 6-dp 截斷)
    pub fn get_best_ask_for_venue(&self, key: &VenueSymbol) -> Option<(Price, Quantity)> {
        let orderbook = self.get_orderbook(key)?;
        let price = *orderbook.ask_prices.first()?;
        let qty = *orderbook.ask_quantities.first()?;
        Some((price, qty))
    }

    /// 獲取中間價 (精確 Decimal，無 6-dp 截斷)
    pub fn get_mid_price_for_venue(&self, key: &VenueSymbol) -> Option<Price> {
        self.get_orderbook(key)?.get_mid_price()
    }

    /// 高性能中间价获取 (热路径优化)
    #[inline]
    pub fn get_mid_price_fast_for_venue(&self, key: &VenueSymbol) -> Option<FixedPrice> {
        let orderbook = self.get_orderbook(key)?;
        orderbook.get_mid_price_fast()
    }

    /// 獲取價差 (基點) - 精確 Decimal，無 6-dp 截斷
    pub fn get_spread_bps_for_venue(&self, key: &VenueSymbol) -> Option<Bps> {
        self.get_orderbook(key)?.get_spread_bps()
    }

    /// 高性能价差获取 (热路径优化)
    #[inline]
    pub fn get_spread_bps_fast_for_venue(&self, key: &VenueSymbol) -> Option<FixedBps> {
        let orderbook = self.get_orderbook(key)?;
        orderbook.get_spread_bps_fast()
    }

    /// 便利方法：取得任一場所的最佳賣價（僅供兼容舊接口使用）
    pub fn get_best_ask_any(&self, symbol: &Symbol) -> Option<(Price, Quantity)> {
        for k in self.orderbooks.keys() {
            if &k.symbol == symbol {
                return self.get_best_ask_for_venue(k);
            }
        }
        None
    }
    /// 便利方法：取得任一場所的最佳買價（僅供兼容舊接口使用）
    pub fn get_best_bid_any(&self, symbol: &Symbol) -> Option<(Price, Quantity)> {
        for k in self.orderbooks.keys() {
            if &k.symbol == symbol {
                return self.get_best_bid_for_venue(k);
            }
        }
        None
    }
    /// 便利方法：任一場所中間價
    pub fn get_mid_price_any(&self, symbol: &Symbol) -> Option<Price> {
        for k in self.orderbooks.keys() {
            if &k.symbol == symbol {
                return self.get_mid_price_for_venue(k);
            }
        }
        None
    }

    /// 檢查數據是否陳舊
    pub fn is_stale(&self, threshold_us: u64) -> bool {
        let now = now_micros();
        now.saturating_sub(self.timestamp) > threshold_us
    }
}
