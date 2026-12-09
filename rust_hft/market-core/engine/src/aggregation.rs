//! 市場數據聚合：TopN SoA + BarBuilder + 多交易所 Joiner
use hft_core::latency::LatencyStage;
use hft_core::*;
use ports::*;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use std::collections::BTreeMap;
use std::sync::Arc;

const INLINE_BOOK_LEVELS: usize = 16;

/// TopN 深度快照 - 使用 SoA (Structure of Arrays) 提升性能
/// 内部使用定点存储，边缘转换 Decimal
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

    // SoA 定点存储: 提升 SIMD/缓存性能，避免 Decimal 开销
    pub bid_prices: SmallVec<[FixedPrice; INLINE_BOOK_LEVELS]>,
    pub bid_quantities: SmallVec<[FixedQuantity; INLINE_BOOK_LEVELS]>,
    pub ask_prices: SmallVec<[FixedPrice; INLINE_BOOK_LEVELS]>,
    pub ask_quantities: SmallVec<[FixedQuantity; INLINE_BOOK_LEVELS]>,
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
            top_n,
        }
    }

    pub fn update_from_snapshot(&mut self, snapshot: &MarketSnapshot) {
        self.timestamp = snapshot.timestamp;
        self.local_receive = snapshot.timestamps.local_receive;
        self.sequence = snapshot.sequence;

        // 清空並重新填充
        self.bid_prices.clear();
        self.bid_quantities.clear();
        self.ask_prices.clear();
        self.ask_quantities.clear();

        // 填充 bids (已按價格降序排列) - 边界转换 Decimal -> FixedPoint
        for level in snapshot.bids.iter().take(self.top_n) {
            self.bid_prices.push(level.price.into());
            self.bid_quantities.push(level.quantity.into());
        }

        // 填充 asks (已按價格升序排列) - 边界转换 Decimal -> FixedPoint
        for level in snapshot.asks.iter().take(self.top_n) {
            self.ask_prices.push(level.price.into());
            self.ask_quantities.push(level.quantity.into());
        }
    }

    pub fn apply_update(&mut self, update: &BookUpdate) {
        self.timestamp = update.timestamp;
        self.local_receive = update.timestamps.local_receive;
        self.sequence = update.sequence;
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
        prices: &mut SmallVec<[FixedPrice; INLINE_BOOK_LEVELS]>,
        quantities: &mut SmallVec<[FixedQuantity; INLINE_BOOK_LEVELS]>,
        level: &BookLevel,
        top_n: usize,
        descending: bool,
    ) {
        let price = FixedPrice::from(level.price);
        let quantity = FixedQuantity::from(level.quantity);
        if let Some(index) = prices.iter().position(|candidate| *candidate == price) {
            if quantity <= FixedQuantity::ZERO {
                prices.remove(index);
                quantities.remove(index);
            } else {
                quantities[index] = quantity;
            }
            return;
        }

        if quantity <= FixedQuantity::ZERO {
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

    /// Returns `true` when both sides are present and `best_bid > best_ask`.
    #[inline]
    pub fn is_crossed(&self) -> bool {
        !self.bid_prices.is_empty()
            && !self.ask_prices.is_empty()
            && self.bid_prices[0] > self.ask_prices[0]
    }

    /// 获取中间价 (边界方法：转换回 Decimal 供系统边界使用)
    pub fn get_mid_price(&self) -> Option<Price> {
        // 使用定点快速计算后转换
        let fixed_mid = self.get_mid_price_fast()?;
        Some(fixed_mid.into())
    }

    /// 高性能中间价计算 (热路径优化版本) - 直接使用定点数据
    #[inline]
    pub fn get_mid_price_fast(&self) -> Option<FixedPrice> {
        if self.bid_prices.is_empty() || self.ask_prices.is_empty() {
            return None;
        }

        let best_bid = self.bid_prices[0];
        let best_ask = self.ask_prices[0];

        Some(FixedPrice::mid(best_bid, best_ask))
    }

    /// 获取价差基点 (边界方法：转换回 Decimal 供系统边界使用)
    pub fn get_spread_bps(&self) -> Option<Bps> {
        // 使用定点快速计算后转换
        let fixed_bps = self.get_spread_bps_fast()?;
        Some(fixed_bps.into())
    }

    /// 高性能价差计算 (热路径优化版本) - 直接使用定点数据
    #[inline]
    pub fn get_spread_bps_fast(&self) -> Option<FixedBps> {
        if self.bid_prices.is_empty() || self.ask_prices.is_empty() {
            return None;
        }

        let best_bid = self.bid_prices[0];
        let best_ask = self.ask_prices[0];

        if best_bid == FixedPrice::ZERO {
            return None;
        }

        Some(FixedPrice::spread_bps(best_bid, best_ask))
    }
}

/// Mutable full-depth reconstruction state. Readers never observe this structure directly;
/// each accepted update publishes a compact immutable `TopNSnapshot`.
#[derive(Debug)]
struct CanonicalDepthBook {
    symbol: Symbol,
    timestamp: Timestamp,
    local_receive: Option<LocalReceiveTimestamp>,
    sequence: u64,
    generation: u64,
    bids: BTreeMap<FixedPrice, FixedQuantity>,
    asks: BTreeMap<FixedPrice, FixedQuantity>,
}

impl CanonicalDepthBook {
    fn from_snapshot(snapshot: &MarketSnapshot, generation: u64) -> Self {
        let mut book = Self {
            symbol: snapshot.symbol.clone(),
            timestamp: snapshot.timestamp,
            local_receive: snapshot.timestamps.local_receive,
            sequence: snapshot.sequence,
            generation,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
        };
        for level in &snapshot.bids {
            Self::apply_level(&mut book.bids, level);
        }
        for level in &snapshot.asks {
            Self::apply_level(&mut book.asks, level);
        }
        book
    }

    fn apply_update(&mut self, update: &BookUpdate) {
        self.timestamp = update.timestamp;
        self.local_receive = update.timestamps.local_receive;
        self.sequence = update.sequence;
        for level in &update.bids {
            Self::apply_level(&mut self.bids, level);
        }
        for level in &update.asks {
            Self::apply_level(&mut self.asks, level);
        }
    }

    #[inline]
    fn apply_level(side: &mut BTreeMap<FixedPrice, FixedQuantity>, level: &BookLevel) {
        let price = FixedPrice::from(level.price);
        let quantity = FixedQuantity::from(level.quantity);
        if quantity <= FixedQuantity::ZERO {
            side.remove(&price);
        } else {
            side.insert(price, quantity);
        }
    }

    #[inline]
    fn is_crossed(&self) -> bool {
        matches!(
            (self.bids.keys().next_back(), self.asks.keys().next()),
            (Some(best_bid), Some(best_ask)) if best_bid > best_ask
        )
    }

    fn top_n(&self, levels: usize) -> TopNSnapshot {
        let mut snapshot = TopNSnapshot::new(self.symbol.clone(), levels);
        snapshot.timestamp = self.timestamp;
        snapshot.local_receive = self.local_receive;
        snapshot.sequence = self.sequence;
        snapshot.generation = self.generation;
        for (&price, &quantity) in self.bids.iter().rev().take(levels) {
            snapshot.bid_prices.push(price);
            snapshot.bid_quantities.push(quantity);
        }
        for (&price, &quantity) in self.asks.iter().take(levels) {
            snapshot.ask_prices.push(price);
            snapshot.ask_quantities.push(quantity);
        }
        snapshot
    }

    /// Publish a real-time BBO over a slower depth image without mutating reconstructed L2.
    /// Levels that contradict the newer BBO are filtered until the depth stream catches up.
    fn top_n_with_quote(&self, levels: usize, quote: &TopOfBook) -> TopNSnapshot {
        let mut snapshot = TopNSnapshot::new(self.symbol.clone(), levels);
        snapshot.timestamp = quote.timestamp;
        snapshot.local_receive = quote.timestamps.local_receive;
        snapshot.sequence = quote.sequence;

        let bid_price = FixedPrice::from(quote.bid.price);
        let bid_quantity = FixedQuantity::from(quote.bid.quantity);
        let ask_price = FixedPrice::from(quote.ask.price);
        let ask_quantity = FixedQuantity::from(quote.ask.quantity);

        if levels > 0 && bid_quantity > FixedQuantity::ZERO {
            snapshot.bid_prices.push(bid_price);
            snapshot.bid_quantities.push(bid_quantity);
        }
        for (&price, &quantity) in self.bids.iter().rev() {
            if snapshot.bid_prices.len() >= levels {
                break;
            }
            if price >= bid_price {
                continue;
            }
            snapshot.bid_prices.push(price);
            snapshot.bid_quantities.push(quantity);
        }

        if levels > 0 && ask_quantity > FixedQuantity::ZERO {
            snapshot.ask_prices.push(ask_price);
            snapshot.ask_quantities.push(ask_quantity);
        }
        for (&price, &quantity) in &self.asks {
            if snapshot.ask_prices.len() >= levels {
                break;
            }
            if price <= ask_price {
                continue;
            }
            snapshot.ask_prices.push(price);
            snapshot.ask_quantities.push(quantity);
        }

        snapshot
    }
}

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

/// 多交易所深度 Joiner - 合併來自不同交易所的同一品種
#[derive(Debug)]
pub struct CrossExchangeJoiner {
    pub symbol: Symbol,
    pub exchanges: FxHashMap<VenueId, TopNSnapshot>,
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

    pub fn update_exchange(&mut self, exchange: VenueId, snapshot: TopNSnapshot) {
        self.last_update = std::cmp::max(self.last_update, snapshot.timestamp);
        self.exchanges.insert(exchange, snapshot);
    }

    /// 檢查是否有套利機會（簡單版本：最佳買價 vs 最佳賣價）
    pub fn check_arbitrage_opportunity(
        &self,
        min_spread_bps: Decimal,
    ) -> Option<ArbitrageOpportunity> {
        if self.exchanges.len() < 2 {
            return None;
        }

        let mut best_bid = (FixedPrice::ZERO.raw(), VenueId::BINANCE); // 默認值，實際會被覆蓋
        let mut best_ask = (FixedPrice::from_f64(f64::MAX).raw(), VenueId::BINANCE); // 默認值，實際會被覆蓋

        for (&exchange, snapshot) in &self.exchanges {
            if !snapshot.bid_prices.is_empty() && snapshot.bid_prices[0].raw() > best_bid.0 {
                best_bid = (snapshot.bid_prices[0].raw(), exchange);
            }

            if !snapshot.ask_prices.is_empty() && snapshot.ask_prices[0].raw() < best_ask.0 {
                best_ask = (snapshot.ask_prices[0].raw(), exchange);
            }
        }

        if best_bid.1 != best_ask.1 && best_bid.0 > best_ask.0 {
            let best_bid_fixed = FixedPrice::from_f64(best_bid.0 as f64 / 1_000_000.0);
            let best_ask_fixed = FixedPrice::from_f64(best_ask.0 as f64 / 1_000_000.0);
            let spread_bps_fixed = FixedPrice::spread_bps(best_bid_fixed, best_ask_fixed);

            let min_spread_bps_fixed = FixedBps::from_f64(min_spread_bps.to_f64().unwrap_or(0.0));
            if spread_bps_fixed.raw() >= min_spread_bps_fixed.raw() {
                // 計算最大可交易數量 (取兩邊最小值) - 转换为 Decimal 供边界使用
                let bid_qty = self.exchanges[&best_bid.1]
                    .bid_quantities
                    .first()
                    .copied()
                    .unwrap_or(FixedQuantity::ZERO);
                let ask_qty = self.exchanges[&best_ask.1]
                    .ask_quantities
                    .first()
                    .copied()
                    .unwrap_or(FixedQuantity::ZERO);
                let max_qty = if bid_qty.raw() < ask_qty.raw() {
                    bid_qty
                } else {
                    ask_qty
                };

                return Some(ArbitrageOpportunity {
                    symbol: self.symbol.clone(),
                    bid_venue: best_bid.1,
                    ask_venue: best_ask.1,
                    spread_bps: spread_bps_fixed.into(),
                    max_quantity: max_qty.into(),
                    timestamp: self.last_update,
                });
            }
        }

        None
    }

    /// 高性能套利机会检查 (热路径优化版本)
    #[inline]
    pub fn check_arbitrage_opportunity_fast(
        &self,
        min_spread_bps: FixedBps,
    ) -> Option<ArbitrageOpportunity> {
        if self.exchanges.len() < 2 {
            return None;
        }

        let mut best_bid = (FixedPrice::ZERO, VenueId::BINANCE);
        let mut best_ask = (FixedPrice::from_f64(f64::MAX), VenueId::BINANCE);

        for (&exchange, snapshot) in &self.exchanges {
            if !snapshot.bid_prices.is_empty() {
                let bid_price = snapshot.bid_prices[0]; // 已经是 FixedPrice
                if bid_price.raw() > best_bid.0.raw() {
                    best_bid = (bid_price, exchange);
                }
            }

            if !snapshot.ask_prices.is_empty() {
                let ask_price = snapshot.ask_prices[0]; // 已经是 FixedPrice
                if ask_price.raw() < best_ask.0.raw() {
                    best_ask = (ask_price, exchange);
                }
            }
        }

        if best_bid.1 != best_ask.1 && best_bid.0.raw() > best_ask.0.raw() {
            let spread_bps = FixedPrice::spread_bps(best_ask.0, best_bid.0); // Note: ask-bid for positive spread

            if spread_bps.raw() >= min_spread_bps.raw() {
                // 计算最大可交易数量
                let bid_qty = self.exchanges[&best_bid.1]
                    .bid_quantities
                    .first()
                    .copied()
                    .unwrap_or(FixedQuantity::ZERO);
                let ask_qty = self.exchanges[&best_ask.1]
                    .ask_quantities
                    .first()
                    .copied()
                    .unwrap_or(FixedQuantity::ZERO);
                let max_qty = if bid_qty.raw() < ask_qty.raw() {
                    bid_qty
                } else {
                    ask_qty
                };

                return Some(ArbitrageOpportunity {
                    symbol: self.symbol.clone(),
                    bid_venue: best_bid.1,
                    ask_venue: best_ask.1,
                    spread_bps: spread_bps.into(), // 转回 Decimal 用于边界输出
                    max_quantity: max_qty.into(),
                    timestamp: self.last_update,
                });
            }
        }

        None
    }
}

/// 聚合引擎 - 統一管理所有聚合功能
pub struct AggregationEngine {
    pub top_n: usize,
    /// Full sequence-validated books used to reconstruct published Top-N after level deletion.
    canonical_books: FxHashMap<VenueSymbol, CanonicalDepthBook>,
    last_book_generation: u64,
    /// Faster BBO feed overlaid on the latest depth image. It never mutates canonical L2.
    quote_overlays: FxHashMap<VenueSymbol, TopOfBook>,
    /// 不可变共享订单簿（per-venue）：只在有变更时替换 Arc
    pub orderbooks: FxHashMap<VenueSymbol, Arc<TopNSnapshot>>,
    pub bar_builders: FxHashMap<(Symbol, u64), BarBuilder>,
    pub joiners: FxHashMap<Symbol, CrossExchangeJoiner>,
    pub stale_threshold_us: u64,
    /// 变更追踪：记录哪些 symbol 的订单簿发生了变化
    pub changed_symbols: FxHashSet<Symbol>,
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
        Self {
            top_n: 10, // 預設 Top-10
            canonical_books: FxHashMap::with_capacity_and_hasher(64, Default::default()),
            last_book_generation: 0,
            quote_overlays: FxHashMap::with_capacity_and_hasher(64, Default::default()),
            orderbooks: FxHashMap::with_capacity_and_hasher(64, Default::default()),
            bar_builders: FxHashMap::with_capacity_and_hasher(128, Default::default()),
            joiners: FxHashMap::with_capacity_and_hasher(32, Default::default()),
            stale_threshold_us: 3000, // 預設 3ms
            changed_symbols: FxHashSet::with_capacity_and_hasher(64, Default::default()),
            snapshot_version: 0,
            trade_bar_mode: TradeBarMode::Raw,
            enable_trade_bar_synthesis: true,
        }
    }

    pub fn with_config(top_n: usize, stale_threshold_us: u64) -> Self {
        Self {
            top_n,
            canonical_books: FxHashMap::with_capacity_and_hasher(64, Default::default()),
            last_book_generation: 0,
            quote_overlays: FxHashMap::with_capacity_and_hasher(64, Default::default()),
            orderbooks: FxHashMap::with_capacity_and_hasher(64, Default::default()),
            bar_builders: FxHashMap::with_capacity_and_hasher(128, Default::default()),
            joiners: FxHashMap::with_capacity_and_hasher(32, Default::default()),
            stale_threshold_us,
            changed_symbols: FxHashSet::with_capacity_and_hasher(64, Default::default()),
            snapshot_version: 0,
            trade_bar_mode: TradeBarMode::Raw,
            enable_trade_bar_synthesis: true,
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
                if let Some(venue) = source_venue {
                    let key = VenueSymbol::new(venue, symbol.clone());
                    let generation = if let Some(book) = self.canonical_books.get(&key) {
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
                    let sequence_reset = self
                        .canonical_books
                        .get(&key)
                        .is_some_and(|old| snapshot.sequence < old.sequence);
                    if sequence_reset {
                        self.quote_overlays.remove(&key);
                    }
                    let canonical = CanonicalDepthBook::from_snapshot(&snapshot, generation);
                    let quote = self.quote_overlays.get(&key).cloned();
                    let top_n = quote.as_ref().map_or_else(
                        || canonical.top_n(self.top_n),
                        |quote| {
                            if quote.sequence > canonical.sequence {
                                canonical.top_n_with_quote(self.top_n, quote)
                            } else {
                                canonical.top_n(self.top_n)
                            }
                        },
                    );
                    if quote.is_some_and(|quote| quote.sequence <= canonical.sequence) {
                        self.quote_overlays.remove(&key);
                    }
                    self.canonical_books.insert(key.clone(), canonical);
                    self.orderbooks.insert(key, Arc::new(top_n));
                }

                // 标记该 symbol 已变更
                self.changed_symbols.insert(symbol.clone());

                // 更新 Joiner：改用 source_venue（不再依賴 symbol 前綴）
                let mut arbitrage_opportunity = None;
                if let Some(venue_id) = source_venue {
                    let base_symbol = symbol.clone(); // 當前事件使用純 base symbol
                    let joiner = self
                        .joiners
                        .entry(base_symbol.clone())
                        .or_insert_with(|| CrossExchangeJoiner::new(base_symbol));
                    if let Some(topn_arc) = self
                        .orderbooks
                        .get(&VenueSymbol::new(venue_id, symbol.clone()))
                    {
                        joiner.update_exchange(venue_id, (**topn_arc).clone());
                        arbitrage_opportunity =
                            joiner.check_arbitrage_opportunity_fast(FixedBps::from_f64(5.0));
                    }
                }

                // 將原始快照事件透傳給策略（允許策略基於 LOB 做決策，如 OBI）。
                // 保留所有權移動，避免克隆整個 L2 snapshot。
                output_events.push(MarketEvent::Snapshot(snapshot));
                if let Some(arb_opp) = arbitrage_opportunity {
                    output_events.push(MarketEvent::Arbitrage(arb_opp));
                }
            }

            MarketEvent::Update(update) => {
                let symbol = update.symbol.clone();
                let Some(venue) = update.source_venue else {
                    output_events.push(MarketEvent::Disconnect {
                        reason: format!("book update for {} has no source venue", symbol.as_str()),
                        source_venue: None,
                        symbol: Some(symbol.clone()),
                        connection_started_at: None,
                    });
                    return;
                };
                let key = VenueSymbol::new(venue, symbol.clone());

                if update.is_snapshot {
                    let snapshot = MarketSnapshot {
                        symbol,
                        timestamp: update.timestamp,
                        bids: update.bids,
                        asks: update.asks,
                        sequence: update.sequence,
                        source_venue: Some(venue),
                        timestamps: update.timestamps,
                        provider_identity: None,
                    };
                    self.process_market_event_into(MarketEvent::Snapshot(snapshot), output_events);
                    return;
                }

                let Some(existing) = self.canonical_books.get(&key) else {
                    output_events.push(MarketEvent::Disconnect {
                        reason: format!(
                            "delta arrived before snapshot for {}:{}",
                            venue,
                            symbol.as_str()
                        ),
                        source_venue: Some(venue),
                        symbol: Some(symbol.clone()),
                        connection_started_at: None,
                    });
                    return;
                };

                let expected = existing.sequence.saturating_add(1);
                if update.sequence < expected {
                    return;
                }
                if update
                    .first_sequence
                    .is_some_and(|first_sequence| first_sequence > expected)
                {
                    self.canonical_books.remove(&key);
                    self.quote_overlays.remove(&key);
                    self.orderbooks.remove(&key);
                    if let Some(joiner) = self.joiners.get_mut(&symbol) {
                        joiner.exchanges.remove(&venue);
                    }
                    self.changed_symbols.insert(symbol.clone());
                    output_events.push(MarketEvent::Disconnect {
                        reason: format!(
                            "book sequence gap for {}:{} expected {}, received {:?}-{}",
                            venue,
                            symbol.as_str(),
                            expected,
                            update.first_sequence,
                            update.sequence
                        ),
                        source_venue: Some(venue),
                        symbol: Some(symbol.clone()),
                        connection_started_at: None,
                    });
                    return;
                }

                let quote = self.quote_overlays.get(&key).cloned();
                let next = {
                    let canonical = self
                        .canonical_books
                        .get_mut(&key)
                        .expect("canonical book was checked above");
                    canonical.apply_update(&update);
                    quote.as_ref().map_or_else(
                        || canonical.top_n(self.top_n),
                        |quote| {
                            if quote.sequence > canonical.sequence {
                                canonical.top_n_with_quote(self.top_n, quote)
                            } else {
                                canonical.top_n(self.top_n)
                            }
                        },
                    )
                };
                if quote.is_some_and(|quote| quote.sequence <= update.sequence) {
                    self.quote_overlays.remove(&key);
                }
                self.orderbooks.insert(key, Arc::new(next.clone()));
                self.changed_symbols.insert(symbol.clone());

                let joiner = self
                    .joiners
                    .entry(symbol.clone())
                    .or_insert_with(|| CrossExchangeJoiner::new(symbol));
                joiner.update_exchange(venue, next);
                let arbitrage_opportunity =
                    joiner.check_arbitrage_opportunity_fast(FixedBps::from_f64(5.0));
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

                if quote.bid.quantity <= Quantity::zero()
                    || quote.ask.quantity <= Quantity::zero()
                    || quote.bid.price >= quote.ask.price
                {
                    self.canonical_books.remove(&key);
                    self.quote_overlays.remove(&key);
                    self.orderbooks.remove(&key);
                    if let Some(joiner) = self.joiners.get_mut(&symbol) {
                        joiner.exchanges.remove(&venue);
                    }
                    self.changed_symbols.insert(symbol.clone());
                    output_events.push(MarketEvent::Disconnect {
                        reason: format!("invalid BBO update for {}:{}", venue, symbol.as_str()),
                        source_venue: Some(venue),
                        symbol: Some(symbol),
                        connection_started_at: None,
                    });
                    return;
                }

                if self
                    .quote_overlays
                    .get(&key)
                    .is_some_and(|existing| existing.sequence >= quote.sequence)
                    || self
                        .canonical_books
                        .get(&key)
                        .is_some_and(|book| book.sequence > quote.sequence)
                {
                    return;
                }

                self.quote_overlays.insert(key.clone(), quote.clone());
                let Some(canonical) = self.canonical_books.get(&key) else {
                    output_events.push(MarketEvent::Quote(quote));
                    return;
                };
                let next = canonical.top_n_with_quote(self.top_n, &quote);
                self.orderbooks.insert(key, Arc::new(next.clone()));
                self.changed_symbols.insert(symbol.clone());

                let joiner = self
                    .joiners
                    .entry(symbol.clone())
                    .or_insert_with(|| CrossExchangeJoiner::new(symbol));
                joiner.update_exchange(venue, next);
                let arbitrage_opportunity =
                    joiner.check_arbitrage_opportunity_fast(FixedBps::from_f64(5.0));
                output_events.push(MarketEvent::Quote(quote));
                if let Some(opportunity) = arbitrage_opportunity {
                    output_events.push(MarketEvent::Arbitrage(opportunity));
                }
            }

            MarketEvent::Trade(trade) => {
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
                let invalidated: Vec<VenueSymbol> = self
                    .orderbooks
                    .keys()
                    .filter(|key| matches_disconnect(key))
                    .cloned()
                    .collect();
                for key in invalidated {
                    self.canonical_books.remove(&key);
                    self.quote_overlays.remove(&key);
                    self.orderbooks.remove(&key);
                    if let Some(joiner) = self.joiners.get_mut(&key.symbol) {
                        joiner.exchanges.remove(&key.venue);
                    }
                    self.changed_symbols.insert(key.symbol);
                }
                self.canonical_books
                    .retain(|key, _| !matches_disconnect(key));
                self.joiners
                    .retain(|_, joiner| !joiner.exchanges.is_empty());
                self.quote_overlays
                    .retain(|key, _| !matches_disconnect(key));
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
        // ponytail: rebuild only for L2 strategy events; cache a second Top-N map if profiling
        // shows this one-symbol Paper/Shadow copy matters.
        self.canonical_books
            .get(key)
            .map(|book| Arc::new(book.top_n(self.top_n)))
    }

    #[inline]
    pub(crate) fn is_canonical_book_crossed(&self, key: &VenueSymbol) -> bool {
        self.canonical_books
            .get(key)
            .is_some_and(CanonicalDepthBook::is_crossed)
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
        for key in evicted_keys {
            self.orderbooks.remove(&key);
            if let Some(joiner) = self.joiners.get_mut(&key.symbol) {
                joiner.exchanges.remove(&key.venue);
            }
            self.changed_symbols.insert(key.symbol);
        }
        self.joiners
            .retain(|_, joiner| !joiner.exchanges.is_empty());
        let stale_threshold_us = self.stale_threshold_us;
        self.quote_overlays.retain(|_, quote| {
            let reference = quote
                .timestamps
                .local_receive
                .map(LocalReceiveTimestamp::as_micros)
                .unwrap_or(quote.timestamp);
            let age = current_time.saturating_sub(reference);
            !(age >= stale_threshold_us && age <= 86_400_000_000)
        });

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
        self.changed_symbols.clear();
        self.snapshot_version += 1;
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
        let mut opportunities = Vec::with_capacity(self.joiners.len());
        let min_spread_bps = FixedBps::from_f64(5.0);
        for joiner in self.joiners.values() {
            if let Some(opp) = joiner.check_arbitrage_opportunity_fast(min_spread_bps) {
                opportunities.push(opp);
            }
        }
        opportunities
    }

    /// 獲取最新時間戳
    fn get_latest_timestamp(&self) -> Timestamp {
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
}

impl MarketView {
    pub fn execution_price_reference(
        &self,
        intent: &OrderIntent,
    ) -> Option<ExecutionPriceReference> {
        let venue = intent.target_venue?;
        let book = self.get_orderbook(&VenueSymbol::new(venue, intent.symbol.clone()))?;
        let bid = book.bid_prices.first().copied().map(Price::from)?;
        let ask = book.ask_prices.first().copied().map(Price::from)?;
        if bid.0 <= Decimal::ZERO
            || ask.0 <= Decimal::ZERO
            || bid.0 > ask.0
            || book
                .bid_quantities
                .first()
                .is_none_or(|quantity| *quantity <= FixedQuantity::ZERO)
            || book
                .ask_quantities
                .first()
                .is_none_or(|quantity| *quantity <= FixedQuantity::ZERO)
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

    /// 獲取最佳買價 (边界方法：转换为 Decimal)
    pub fn get_best_bid_for_venue(&self, key: &VenueSymbol) -> Option<(Price, Quantity)> {
        let orderbook = self.get_orderbook(key)?;
        let fixed_price = orderbook.bid_prices.first()?;
        let fixed_qty = orderbook.bid_quantities.first()?;
        Some(((*fixed_price).into(), (*fixed_qty).into()))
    }

    /// 獲取最佳賣價 (边界方法：转换为 Decimal)
    pub fn get_best_ask_for_venue(&self, key: &VenueSymbol) -> Option<(Price, Quantity)> {
        let orderbook = self.get_orderbook(key)?;
        let fixed_price = orderbook.ask_prices.first()?;
        let fixed_qty = orderbook.ask_quantities.first()?;
        Some(((*fixed_price).into(), (*fixed_qty).into()))
    }

    /// 獲取中間價 (边界方法：使用快速定点计算后转换)
    pub fn get_mid_price_for_venue(&self, key: &VenueSymbol) -> Option<Price> {
        let fixed_mid = self.get_mid_price_fast_for_venue(key)?;
        Some(fixed_mid.into())
    }

    /// 高性能中间价获取 (热路径优化)
    #[inline]
    pub fn get_mid_price_fast_for_venue(&self, key: &VenueSymbol) -> Option<FixedPrice> {
        let orderbook = self.get_orderbook(key)?;
        orderbook.get_mid_price_fast()
    }

    /// 獲取價差 (基點) - 边界方法：使用快速定点计算后转换
    pub fn get_spread_bps_for_venue(&self, key: &VenueSymbol) -> Option<Bps> {
        let fixed_bps = self.get_spread_bps_fast_for_venue(key)?;
        Some(fixed_bps.into())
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
