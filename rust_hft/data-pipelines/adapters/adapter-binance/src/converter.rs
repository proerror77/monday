//! Binance 消息格式轉換器
//!
//! 使用統一的 feature-gated JSON 解析接口（adapters_common）
//! - 默認使用 serde_json（穩定、成熟）
//! - 啟用 json-simd feature 時使用 simd-json（2-4x 性能提升）

use crate::fast_wire;
use crate::message_types::*;
use hft_core::{
    now_micros, parse_decimal_fast, ExchangeEventTimestamp, ExchangeTradeTimestamp, HftError,
    HftResult, MarketDataTimestamps, Price, Quantity, Side, Symbol, Timestamp, VenueId,
};
use integration::json::Value;
use ports::events::*;
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use tracing::{debug, warn};

/// Binance 消息轉換器
pub struct MessageConverter;

pub(crate) struct ParsedMarketEvent {
    pub event: MarketEvent,
    pub previous_update_id: Option<u64>,
}

impl MessageConverter {
    /// 使用共用的 feature-gated JSON 解析
    #[inline]
    fn parse_json<T: DeserializeOwned>(text: &str) -> HftResult<T> {
        adapters_common::parse_json(text).map_err(Into::into)
    }

    #[inline]
    fn parse_bytes<T: DeserializeOwned>(bytes: &mut [u8]) -> HftResult<T> {
        adapters_common::parse_bytes(bytes).map_err(Into::into)
    }

    /// 從 Value 反序列化為目標類型
    #[inline]
    fn parse_value<T: DeserializeOwned>(value: Value) -> HftResult<T> {
        integration::json::from_value(value)
            .map_err(|error| HftError::Serialization(error.to_string()))
    }

    fn millis_to_micros(value: u64, field: &str) -> HftResult<u64> {
        value
            .checked_mul(1_000)
            .ok_or_else(|| HftError::Parse(format!("Binance {field} timestamp overflow")))
    }

    /// 轉換深度快照
    pub fn convert_depth_snapshot(
        symbol: Symbol,
        snapshot: DepthSnapshot,
        timestamp: Timestamp,
        source_venue: VenueId,
    ) -> HftResult<MarketSnapshot> {
        let bids = Self::convert_price_levels(&snapshot.bids)?;
        let asks = Self::convert_price_levels(&snapshot.asks)?;

        Ok(MarketSnapshot {
            symbol,
            timestamp,
            bids,
            asks,
            sequence: snapshot.last_update_id,
            source_venue: Some(source_venue),
            timestamps: MarketDataTimestamps::default(),
            provider_identity: None,
            is_synthetic: false,
        })
    }

    /// 轉換深度更新
    pub fn convert_depth_update(
        update: DepthUpdate,
        source_venue: VenueId,
    ) -> HftResult<BookUpdate> {
        let symbol = Symbol::from(update.symbol);
        let bids = Self::convert_price_levels(&update.bids)?;
        let asks = Self::convert_price_levels(&update.asks)?;
        let exchange_publish_time_us = Self::millis_to_micros(update.event_time, "E")?;
        let exchange_event_time_us = match update.transaction_time {
            Some(tx_ms) => Self::millis_to_micros(tx_ms, "T")?,
            None => exchange_publish_time_us,
        };

        Ok(BookUpdate {
            symbol,
            source_venue: Some(source_venue),
            // Binance 提供毫秒時間戳，統一轉換為微秒
            timestamp: exchange_event_time_us,
            bids,
            asks,
            first_sequence: Some(update.first_update_id),
            sequence: update.final_update_id,
            is_snapshot: false,
            timestamps: MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(exchange_event_time_us)),
                exchange_trade: None,
                exchange_publish: Some(ExchangeEventTimestamp::new(exchange_publish_time_us)),
                local_receive: None,
            },
            is_synthetic: false,
        })
    }

    /// 轉換交易事件
    pub fn convert_trade_event(trade: TradeEvent, source_venue: VenueId) -> HftResult<Trade> {
        let symbol = Symbol::from(trade.symbol);
        let price = Self::parse_price(&trade.price)?;
        let quantity = Self::parse_quantity(&trade.quantity)?;
        if price <= Price::zero() || quantity <= Quantity::zero() {
            return Err(HftError::Parse(
                "Binance trade price and quantity must be positive".to_string(),
            ));
        }
        let exchange_publish_time_us = Self::millis_to_micros(trade.event_time, "E")?;
        let exchange_trade_time_us = Self::millis_to_micros(trade.trade_time, "T")?;

        // Binance 用 is_buyer_maker 判斷方向
        // 如果買方是掛單方(maker)，則這筆交易是賣方吃單，方向為 Sell
        // 如果買方是吃單方(taker)，則方向為 Buy
        let side = if trade.is_buyer_maker {
            Side::Sell
        } else {
            Side::Buy
        };

        Ok(Trade {
            symbol,
            // 交易時間 (ms) → μs
            timestamp: exchange_trade_time_us,
            price,
            quantity,
            side,
            trade_id: trade.trade_id.to_string(),
            source_venue: Some(source_venue),
            timestamps: MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(exchange_trade_time_us)),
                exchange_trade: Some(ExchangeTradeTimestamp::new(exchange_trade_time_us)),
                exchange_publish: Some(ExchangeEventTimestamp::new(exchange_publish_time_us)),
                local_receive: None,
            },
            aggregate: None,
        })
    }

    /// 轉換 K 線事件（僅當 `x == true` 已收盤時輸出完整 bar）
    pub fn convert_kline_event(
        kline_event: KlineEvent,
        source_venue: VenueId,
    ) -> HftResult<Option<AggregatedBar>> {
        let kline = &kline_event.kline;
        if !kline.is_closed {
            return Ok(None);
        }

        let symbol = Symbol::from(kline_event.symbol);
        let exchange_event_time_us = Self::millis_to_micros(kline_event.event_time, "kline event")?;

        let open = Self::parse_price(&kline.open_price)?;
        let high = Self::parse_price(&kline.high_price)?;
        let low = Self::parse_price(&kline.low_price)?;
        let close = Self::parse_price(&kline.close_price)?;
        let volume = Self::parse_quantity(&kline.volume)?;
        let quote_volume = Self::parse_non_negative_decimal("quote_volume", &kline.quote_volume)?;

        // 解析間隔為毫秒
        let interval_ms = Self::parse_interval_ms(&kline.interval)?;
        let open_time = Self::millis_to_micros(kline.start_time, "kline open")?;
        let close_time_ms = kline
            .start_time
            .checked_add(interval_ms)
            .ok_or_else(|| HftError::Parse("Binance kline close timestamp overflow".to_string()))?;
        let close_time = Self::millis_to_micros(close_time_ms, "kline close")?;

        Ok(Some(AggregatedBar {
            symbol,
            interval_ms,
            // K線起訖時間 (ms) → μs（對齊 UTC 分鐘邊界，與 Bybit 適配器一致）
            open_time,
            close_time,
            open,
            high,
            low,
            close,
            volume,
            quote_volume: Some(quote_volume),
            trade_count: kline.trade_count,
            source_venue: Some(source_venue),
            timestamps: MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(exchange_event_time_us)),
                exchange_trade: None,
                exchange_publish: Some(ExchangeEventTimestamp::new(exchange_event_time_us)),
                local_receive: None,
            },
        }))
    }

    /// Convert Binance `@aggTrade` without collapsing its aggregate range into
    /// the ordinary raw trade ID. The caller may attach local receive time to
    /// the returned canonical event at the tracked adapter boundary.
    pub fn convert_aggregate_trade_event(
        trade: AggregateTradeEvent,
        source_venue: VenueId,
    ) -> HftResult<Trade> {
        if !trade._event_type.eq_ignore_ascii_case("aggTrade") {
            return Err(HftError::Parse(
                "Binance aggregate trade has the wrong event type".to_string(),
            ));
        }
        if trade.aggregate_trade_id == 0
            || trade.first_trade_id == 0
            || trade.last_trade_id == 0
            || trade.first_trade_id > trade.last_trade_id
        {
            return Err(HftError::Parse(
                "Binance aggregate trade IDs are invalid".to_string(),
            ));
        }
        let symbol = Symbol::from(trade.symbol);
        let price = Self::parse_price(&trade.price)?;
        let quantity = Self::parse_quantity(&trade.quantity)?;
        if price <= Price::zero() || quantity <= Quantity::zero() {
            return Err(HftError::Parse(
                "Binance aggregate trade price and quantity must be positive".to_string(),
            ));
        }
        let exchange_publish_time_us = Self::millis_to_micros(trade.event_time, "E")?;
        let exchange_trade_time_us = Self::millis_to_micros(trade.trade_time, "T")?;
        let side = if trade.is_buyer_maker {
            Side::Sell
        } else {
            Side::Buy
        };

        Ok(Trade {
            symbol,
            timestamp: exchange_trade_time_us,
            price,
            quantity,
            side,
            // Keep the canonical trade_id stable for generic consumers while
            // exposing the full aggregate identity in typed metadata.
            trade_id: trade.aggregate_trade_id.to_string(),
            source_venue: Some(source_venue),
            timestamps: MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(exchange_trade_time_us)),
                exchange_trade: Some(ExchangeTradeTimestamp::new(exchange_trade_time_us)),
                exchange_publish: Some(ExchangeEventTimestamp::new(exchange_publish_time_us)),
                local_receive: None,
            },
            aggregate: Some(AggregateTradeMetadata {
                aggregate_trade_id: trade.aggregate_trade_id,
                first_trade_id: trade.first_trade_id,
                last_trade_id: trade.last_trade_id,
                is_buyer_maker: trade.is_buyer_maker,
            }),
        })
    }

    /// Convert Binance USD-M `!forceOrder@arr` / `<symbol>@forceOrder` forced liquidation events.
    ///
    /// Returns `Ok(None)` for dirty zero/negative prints or unrecognized sides so shadow
    /// observers never ingest malformed rows. Uses `ap` (average fill price) when positive,
    /// falling back to `p` (limit price).
    pub fn convert_force_order_event_with_fallback(
        event: ForceOrderEvent,
        source_venue: VenueId,
        fallback_ts_us: Option<Timestamp>,
    ) -> HftResult<Option<LiquidationEvent>> {
        if !event.event_type.eq_ignore_ascii_case("forceOrder") {
            return Err(HftError::Parse(
                "Binance forceOrder has the wrong event type".to_string(),
            ));
        }
        if event.order.symbol.trim().is_empty() {
            return Err(HftError::Parse(
                "Binance forceOrder symbol is empty".to_string(),
            ));
        }
        let price = match event
            .order
            .average_price
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(ap_str) => {
                let ap = Self::parse_price(ap_str)?;
                if ap > Price::zero() {
                    ap
                } else {
                    Self::parse_price(&event.order.price)?
                }
            }
            None => Self::parse_price(&event.order.price)?,
        };
        let quantity = Self::parse_quantity(&event.order.quantity)?;
        if price <= Price::zero() || quantity <= Quantity::zero() {
            warn!(
                symbol = %event.order.symbol,
                price = %price,
                quantity = %quantity,
                "dropping dirty Binance forceOrder liquidation print"
            );
            return Ok(None);
        }
        let raw_side = if event.order.side.eq_ignore_ascii_case("SELL") {
            Side::Sell
        } else if event.order.side.eq_ignore_ascii_case("BUY") {
            Side::Buy
        } else {
            warn!(
                symbol = %event.order.symbol,
                side = %event.order.side,
                "dropping Binance forceOrder with unknown side"
            );
            return Ok(None);
        };
        // Binance USD-M `forceOrder`: `S == "SELL"` indicates a LONG position was forcibly
        // liquidated via a forced sell order.
        let is_long_liquidation = raw_side == Side::Sell;
        let exchange_publish = event
            .event_time
            .map(|ms| Self::millis_to_micros(ms, "E"))
            .transpose()?
            .map(ExchangeEventTimestamp::new);
        let exchange_trade = event
            .order
            .trade_time
            .map(|ms| Self::millis_to_micros(ms, "T"))
            .transpose()?
            .map(ExchangeTradeTimestamp::new);
        let exchange_event = exchange_trade
            .map(|t| ExchangeEventTimestamp::new(t.as_micros()))
            .or(exchange_publish);
        let timestamp = exchange_event
            .map(ExchangeEventTimestamp::as_micros)
            .or(fallback_ts_us)
            .unwrap_or_else(now_micros);

        Ok(Some(LiquidationEvent {
            symbol: Symbol::from(event.order.symbol),
            timestamp,
            price,
            quantity,
            raw_side,
            is_long_liquidation,
            source_venue: Some(source_venue),
            timestamps: MarketDataTimestamps {
                exchange_event,
                exchange_trade,
                exchange_publish,
                local_receive: None,
            },
        }))
    }

    /// 轉換價格檔位數組
    fn convert_price_levels(levels: &[[String; 2]]) -> HftResult<Vec<BookLevel>> {
        let mut result = Vec::with_capacity(levels.len());

        for level in levels {
            if level[0].is_empty() || level[1].is_empty() {
                continue; // 跳過空檔位
            }

            let price = Self::parse_price(&level[0])?;
            let quantity = Self::parse_quantity(&level[1])?;
            if price <= Price::zero() || quantity < Quantity::zero() {
                return Err(HftError::Parse(format!(
                    "Binance book level is invalid price={} quantity={}",
                    price, quantity
                )));
            }

            // 如果數量為0，這表示該檔位被移除，我們仍然包含它以便處理
            result.push(BookLevel { price, quantity });
        }

        Ok(result)
    }

    /// 解析價格字符串
    #[inline]
    fn parse_price(price_str: &str) -> HftResult<Price> {
        parse_decimal_fast(price_str)
            .map_err(|e| HftError::Parse(format!("解析價格失敗 '{}': {}", price_str, e)))
            .map(Price)
    }

    /// 解析數量字符串
    #[inline]
    fn parse_quantity(qty_str: &str) -> HftResult<Quantity> {
        parse_decimal_fast(qty_str)
            .map_err(|e| HftError::Parse(format!("解析數量失敗 '{}': {}", qty_str, e)))
            .map(Quantity)
    }

    /// 解析非負十進制數值（如成交額 `q`）
    #[inline]
    pub(crate) fn parse_non_negative_decimal(field: &str, value: &str) -> HftResult<Decimal> {
        let parsed = parse_decimal_fast(value)
            .map_err(|e| HftError::Parse(format!("Binance {field} '{value}': {e}")))?;
        if parsed < Decimal::ZERO {
            return Err(HftError::Parse(format!(
                "Binance {field} cannot be negative: '{value}'"
            )));
        }
        Ok(parsed)
    }

    /// 解析間隔字符串為毫秒
    pub(crate) fn parse_interval_ms(interval: &str) -> HftResult<u64> {
        match interval {
            "1m" => Ok(60 * 1000),
            "3m" => Ok(3 * 60 * 1000),
            "5m" => Ok(5 * 60 * 1000),
            "15m" => Ok(15 * 60 * 1000),
            "30m" => Ok(30 * 60 * 1000),
            "1h" => Ok(60 * 60 * 1000),
            "2h" => Ok(2 * 60 * 60 * 1000),
            "4h" => Ok(4 * 60 * 60 * 1000),
            "6h" => Ok(6 * 60 * 60 * 1000),
            "8h" => Ok(8 * 60 * 60 * 1000),
            "12h" => Ok(12 * 60 * 60 * 1000),
            "1d" => Ok(24 * 60 * 60 * 1000),
            "3d" => Ok(3 * 24 * 60 * 60 * 1000),
            "1w" => Ok(7 * 24 * 60 * 60 * 1000),
            "1M" => Ok(30 * 24 * 60 * 60 * 1000), // 近似值
            _ => Err(HftError::Parse(format!("未知的時間間隔: {}", interval))),
        }
    }

    /// 檢測並解析流消息
    pub fn parse_stream_message(
        text: &str,
        source_venue: VenueId,
    ) -> HftResult<Option<MarketEvent>> {
        let bytes = text.as_bytes();
        if let Some(res) = fast_wire::try_parse_combined_bytes(bytes, source_venue, None) {
            return res.map(|opt| opt.map(|p| p.event));
        }
        if let Some(res) = fast_wire::try_parse_direct_str(text, source_venue) {
            return res;
        }
        // Fallback for unusual/reordered frames
        if let Ok(stream_msg) = Self::parse_json::<StreamMessage>(text) {
            return Self::process_stream_data(&stream_msg.stream, &stream_msg.data, source_venue);
        }
        Self::parse_direct_message(text, source_venue)
    }

    /// Parse the combined-stream envelope directly from the mutable WebSocket frame buffer.
    pub fn parse_stream_message_bytes(
        bytes: &mut [u8],
        source_venue: VenueId,
    ) -> HftResult<Option<MarketEvent>> {
        Self::parse_stream_message_bytes_with_metadata(bytes, source_venue)
            .map(|parsed| parsed.map(|parsed| parsed.event))
    }

    pub(crate) fn parse_stream_message_bytes_with_metadata(
        bytes: &mut [u8],
        source_venue: VenueId,
    ) -> HftResult<Option<ParsedMarketEvent>> {
        Self::parse_stream_message_bytes_with_metadata_and_fallback(bytes, source_venue, None)
    }

    pub(crate) fn parse_stream_message_bytes_with_metadata_and_fallback(
        bytes: &mut [u8],
        source_venue: VenueId,
        fallback_ts_us: Option<Timestamp>,
    ) -> HftResult<Option<ParsedMarketEvent>> {
        if let Some(res) = fast_wire::try_parse_combined_bytes(bytes, source_venue, fallback_ts_us)
        {
            return res;
        }
        let stream_msg = Self::parse_bytes::<StreamMessage>(bytes)?;
        if stream_msg.stream.contains("@depth") {
            if let Ok(update) = Self::parse_value::<DepthUpdate>(stream_msg.data.clone()) {
                let previous_update_id = update.previous_final_update_id;
                return Self::convert_depth_stream_event(&stream_msg.stream, update, source_venue)
                    .map(|event| ParsedMarketEvent {
                        event,
                        previous_update_id,
                    })
                    .map(Some);
            }
        }
        Self::process_stream_data_with_fallback(
            &stream_msg.stream,
            &stream_msg.data,
            source_venue,
            fallback_ts_us,
        )
        .map(|event| {
            event.map(|event| ParsedMarketEvent {
                event,
                previous_update_id: None,
            })
        })
    }

    fn is_dirty_trade_print(price_str: &str, qty_str: &str) -> HftResult<bool> {
        let price = Self::parse_price(price_str)?;
        let quantity = Self::parse_quantity(qty_str)?;
        Ok(price <= Price::zero() || quantity <= Quantity::zero())
    }

    /// 處理流數據
    ///
    /// 使用統一的 Value 類型（根據 json-simd feature 自動切換）
    fn process_stream_data(
        stream: &str,
        data: &Value,
        source_venue: VenueId,
    ) -> HftResult<Option<MarketEvent>> {
        Self::process_stream_data_with_fallback(stream, data, source_venue, None)
    }

    fn process_stream_data_with_fallback(
        stream: &str,
        data: &Value,
        source_venue: VenueId,
        fallback_ts_us: Option<Timestamp>,
    ) -> HftResult<Option<MarketEvent>> {
        if stream == "!serverShutdown" {
            return Err(HftError::Network(
                "Binance announced WebSocket server shutdown; reconnect immediately".to_string(),
            ));
        } else if stream.contains("@depth") {
            if let Ok(update) = Self::parse_value::<DepthUpdate>(data.clone()) {
                return Self::convert_depth_stream_event(stream, update, source_venue).map(Some);
            }
            if let Ok(snapshot) = Self::parse_value::<DepthSnapshot>(data.clone()) {
                let symbol = stream
                    .split('@')
                    .next()
                    .filter(|symbol| !symbol.is_empty())
                    .ok_or_else(|| {
                        HftError::Parse("Binance depth stream has no symbol".to_string())
                    })?
                    .to_ascii_uppercase();
                return Self::convert_depth_snapshot(
                    Symbol::from(symbol),
                    snapshot,
                    fallback_ts_us.unwrap_or_else(now_micros),
                    source_venue,
                )
                .map(MarketEvent::Snapshot)
                .map(Some);
            }
        } else if stream.contains("@aggTrade") {
            if let Ok(trade) = Self::parse_value::<AggregateTradeEvent>(data.clone()) {
                if Self::is_dirty_trade_print(&trade.price, &trade.quantity)? {
                    warn!(
                        symbol = %trade.symbol,
                        price = %trade.price,
                        quantity = %trade.quantity,
                        "dropping dirty Binance aggregate trade print"
                    );
                    return Ok(None);
                }
                let trade_event = Self::convert_aggregate_trade_event(trade, source_venue)?;
                return Ok(Some(MarketEvent::Trade(trade_event)));
            }
        } else if stream.contains("@trade") {
            if let Ok(trade) = Self::parse_value::<TradeEvent>(data.clone()) {
                if Self::is_dirty_trade_print(&trade.price, &trade.quantity)? {
                    warn!(
                        symbol = %trade.symbol,
                        price = %trade.price,
                        quantity = %trade.quantity,
                        "dropping dirty Binance trade print"
                    );
                    return Ok(None);
                }
                let trade_event = Self::convert_trade_event(trade, source_venue)?;
                return Ok(Some(MarketEvent::Trade(trade_event)));
            }
        } else if stream.contains("bookTicker") {
            if let Ok(bt) = Self::parse_value::<BookTickerEvent>(data.clone()) {
                let quote = Self::convert_book_ticker_event_with_fallback(
                    bt,
                    source_venue,
                    fallback_ts_us,
                )?;
                return Ok(Some(MarketEvent::Quote(quote)));
            }
        } else if stream.contains("@kline") {
            let kline = Self::parse_value::<KlineEvent>(data.clone())?;
            return Ok(Self::convert_kline_event(kline, source_venue)?.map(MarketEvent::Bar));
        } else if stream == "!forceOrder@arr" || stream.contains("@forceOrder") {
            let force_order = Self::parse_value::<ForceOrderEvent>(data.clone())?;
            return Self::convert_force_order_event_with_fallback(
                force_order,
                source_venue,
                fallback_ts_us,
            )
            .map(|opt| opt.map(MarketEvent::Liquidation));
        }

        warn!("未知的流類型: {}", stream);
        Ok(None)
    }

    /// 解析直接消息
    fn parse_direct_message(text: &str, source_venue: VenueId) -> HftResult<Option<MarketEvent>> {
        // 嘗試解析為深度更新
        if let Ok(update) = Self::parse_json::<DepthUpdate>(text) {
            let book_update = Self::convert_depth_update(update, source_venue)?;
            return Ok(Some(MarketEvent::Update(book_update)));
        }

        if let Ok(trade) = Self::parse_json::<AggregateTradeEvent>(text) {
            if Self::is_dirty_trade_print(&trade.price, &trade.quantity)? {
                warn!(
                    symbol = %trade.symbol,
                    price = %trade.price,
                    quantity = %trade.quantity,
                    "dropping dirty Binance direct aggregate trade print"
                );
                return Ok(None);
            }
            let trade_event = Self::convert_aggregate_trade_event(trade, source_venue)?;
            return Ok(Some(MarketEvent::Trade(trade_event)));
        }

        // 嘗試解析為交易事件
        if let Ok(trade) = Self::parse_json::<TradeEvent>(text) {
            if Self::is_dirty_trade_print(&trade.price, &trade.quantity)? {
                warn!(
                    symbol = %trade.symbol,
                    price = %trade.price,
                    quantity = %trade.quantity,
                    "dropping dirty Binance direct trade print"
                );
                return Ok(None);
            }
            let trade_event = Self::convert_trade_event(trade, source_venue)?;
            return Ok(Some(MarketEvent::Trade(trade_event)));
        }

        // 嘗試解析為 bookTicker
        if let Ok(bt) = Self::parse_json::<BookTickerEvent>(text) {
            let quote = Self::convert_book_ticker_event(bt, source_venue)?;
            return Ok(Some(MarketEvent::Quote(quote)));
        }

        // 嘗試解析為 K 線事件
        if let Ok(kline) = Self::parse_json::<KlineEvent>(text) {
            return Ok(Self::convert_kline_event(kline, source_venue)?.map(MarketEvent::Bar));
        }

        // 嘗試解析為 USD-M 強平事件
        if let Ok(force_order) = Self::parse_json::<ForceOrderEvent>(text) {
            if force_order.event_type.eq_ignore_ascii_case("forceOrder") {
                return Self::convert_force_order_event_with_fallback(
                    force_order,
                    source_venue,
                    None,
                )
                .map(|opt| opt.map(MarketEvent::Liquidation));
            }
        }

        // 如果都無法解析，返回 None
        debug!("無法解析的消息: {}", text);
        Ok(None)
    }
}

impl MessageConverter {
    fn convert_book_ticker_level(
        side: &str,
        price: String,
        quantity: String,
    ) -> HftResult<BookLevel> {
        if price.trim().is_empty() || quantity.trim().is_empty() {
            return Err(HftError::Parse(format!(
                "Binance bookTicker {side} is missing price or quantity"
            )));
        }
        let level = BookLevel {
            price: Self::parse_price(&price).map_err(|error| {
                HftError::Parse(format!("Binance bookTicker {side} price: {error}"))
            })?,
            quantity: Self::parse_quantity(&quantity).map_err(|error| {
                HftError::Parse(format!("Binance bookTicker {side} quantity: {error}"))
            })?,
        };
        if level.price <= Price::zero() || level.quantity <= Quantity::zero() {
            return Err(HftError::Parse(format!(
                "Binance bookTicker {side} must be positive"
            )));
        }
        Ok(level)
    }

    pub fn convert_book_ticker_event(
        bt: BookTickerEvent,
        source_venue: VenueId,
    ) -> HftResult<TopOfBook> {
        Self::convert_book_ticker_event_with_fallback(bt, source_venue, None)
    }

    pub(crate) fn convert_book_ticker_event_with_fallback(
        bt: BookTickerEvent,
        source_venue: VenueId,
        fallback_ts_us: Option<Timestamp>,
    ) -> HftResult<TopOfBook> {
        let symbol = Symbol::from(bt.symbol);
        let bid = Self::convert_book_ticker_level("bid", bt.best_bid_price, bt.best_bid_qty)?;
        let ask = Self::convert_book_ticker_level("ask", bt.best_ask_price, bt.best_ask_qty)?;
        if bid.price >= ask.price {
            return Err(HftError::Parse(format!(
                "crossed Binance bookTicker for {}",
                symbol.as_str()
            )));
        }
        let exchange_publish = bt
            .event_time
            .map(|ms| Self::millis_to_micros(ms, "E"))
            .transpose()?
            .map(ExchangeEventTimestamp::new);
        let exchange_event = bt
            .transaction_time
            .or(bt.event_time)
            .map(|ms| Self::millis_to_micros(ms, "T"))
            .transpose()?
            .map(ExchangeEventTimestamp::new);
        let timestamp = exchange_event
            .map(ExchangeEventTimestamp::as_micros)
            .or(fallback_ts_us)
            .unwrap_or_else(now_micros);
        Ok(TopOfBook {
            symbol,
            timestamp,
            sequence: bt.update_id,
            bid,
            ask,
            source_venue: Some(source_venue),
            timestamps: MarketDataTimestamps {
                exchange_event,
                exchange_trade: None,
                exchange_publish,
                local_receive: None,
            },
        })
    }

    fn convert_depth_stream_event(
        stream: &str,
        update: DepthUpdate,
        source_venue: VenueId,
    ) -> HftResult<MarketEvent> {
        let update = Self::convert_depth_update(update, source_venue)?;
        if stream
            .split('@')
            .any(|channel| matches!(channel, "depth5" | "depth10" | "depth20"))
        {
            return Ok(MarketEvent::Snapshot(MarketSnapshot {
                symbol: update.symbol,
                timestamp: update.timestamp,
                bids: update.bids,
                asks: update.asks,
                sequence: update.sequence,
                source_venue: update.source_venue,
                timestamps: update.timestamps,
                provider_identity: None,
                is_synthetic: false,
            }));
        }
        Ok(MarketEvent::Update(update))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    const SPOT_VENUE: VenueId = VenueId::BINANCE;

    #[test]
    fn test_parse_price() {
        let price = MessageConverter::parse_price("45123.45").unwrap();
        assert_eq!(price.to_string(), "45123.45");
    }

    #[test]
    fn test_parse_quantity() {
        let qty = MessageConverter::parse_quantity("0.123456").unwrap();
        assert_eq!(qty.to_string(), "0.123456");
    }

    #[test]
    fn test_parse_interval_ms() {
        assert_eq!(MessageConverter::parse_interval_ms("1m").unwrap(), 60000);
        assert_eq!(MessageConverter::parse_interval_ms("1h").unwrap(), 3600000);
        assert_eq!(MessageConverter::parse_interval_ms("1d").unwrap(), 86400000);
    }

    #[test]
    fn test_convert_depth_update() {
        let update = DepthUpdate {
            _event_type: "depthUpdate".to_string(),
            event_time: 123456789,
            transaction_time: None,
            symbol: "BTCUSDT".to_string(),
            first_update_id: 100,
            final_update_id: 101,
            previous_final_update_id: None,
            bids: vec![["45000.00".to_string(), "0.1".to_string()]],
            asks: vec![["45100.00".to_string(), "0.2".to_string()]],
        };

        let book_update = MessageConverter::convert_depth_update(update, SPOT_VENUE).unwrap();
        assert_eq!(book_update.symbol.to_string(), "BTCUSDT");
        assert_eq!(book_update.sequence, 101);
        assert_eq!(book_update.first_sequence, Some(100));
        assert!(!book_update.is_snapshot);
        assert_eq!(book_update.bids.len(), 1);
        assert_eq!(book_update.asks.len(), 1);
        // ms → μs 轉換
        assert_eq!(book_update.timestamp, 123456789 * 1000);
    }

    #[test]
    fn test_convert_trade_event() {
        let trade = TradeEvent {
            _event_type: "trade".to_string(),
            event_time: 123456789,
            symbol: "BTCUSDT".to_string(),
            trade_id: 12345,
            price: "45000.00".to_string(),
            quantity: "0.1".to_string(),
            trade_time: 123456789,
            is_buyer_maker: false,
        };

        let trade_event = MessageConverter::convert_trade_event(trade, SPOT_VENUE).unwrap();
        assert_eq!(trade_event.symbol.to_string(), "BTCUSDT");
        assert_eq!(trade_event.side, Side::Buy); // is_buyer_maker=false 表示買方吃單
        assert_eq!(trade_event.trade_id, "12345");
        // ms → μs 轉換
        assert_eq!(trade_event.timestamp, 123456789 * 1000);
        assert!(trade_event.aggregate.is_none());
    }

    #[test]
    fn aggregate_trade_preserves_exchange_range_and_timestamps() {
        let message = r#"{
            "stream":"btcusdt@aggTrade",
            "data":{
                "e":"aggTrade","E":123456790,"s":"BTCUSDT","a":987,
                "p":"45000.00","q":"0.1","f":12340,"l":12345,
                "T":123456789,"m":true
            }
        }"#;
        let MarketEvent::Trade(trade) = MessageConverter::parse_stream_message(message, SPOT_VENUE)
            .unwrap()
            .expect("aggregate trade event")
        else {
            panic!("expected canonical trade event");
        };
        assert_eq!(trade.side, Side::Sell);
        assert_eq!(trade.trade_id, "987");
        assert_eq!(
            trade.aggregate.as_ref().map(|meta| meta.aggregate_trade_id),
            Some(987)
        );
        assert_eq!(
            trade
                .aggregate
                .as_ref()
                .map(|meta| (meta.first_trade_id, meta.last_trade_id)),
            Some((12340, 12345))
        );
        assert_eq!(
            trade
                .timestamps
                .exchange_event
                .map(|timestamp| timestamp.as_micros()),
            Some(123456789 * 1000)
        );
        assert_eq!(
            trade
                .timestamps
                .exchange_publish
                .map(|timestamp| timestamp.as_micros()),
            Some(123456790 * 1000)
        );
        assert_eq!(
            trade
                .timestamps
                .exchange_trade
                .map(|timestamp| timestamp.as_micros()),
            Some(123456789 * 1000)
        );
    }

    #[test]
    fn aggregate_trade_rejects_invalid_id_range() {
        let trade = AggregateTradeEvent {
            _event_type: "aggTrade".to_string(),
            event_time: 1,
            symbol: "BTCUSDT".to_string(),
            aggregate_trade_id: 7,
            price: "100".to_string(),
            quantity: "1".to_string(),
            first_trade_id: 9,
            last_trade_id: 8,
            trade_time: 1,
            is_buyer_maker: false,
        };
        assert!(MessageConverter::convert_aggregate_trade_event(trade, SPOT_VENUE).is_err());
    }

    #[test]
    fn timestamp_conversion_rejects_millisecond_overflow() {
        let update = DepthUpdate {
            _event_type: "depthUpdate".to_string(),
            event_time: u64::MAX,
            transaction_time: None,
            symbol: "BTCUSDT".to_string(),
            first_update_id: 100,
            final_update_id: 101,
            previous_final_update_id: None,
            bids: vec![],
            asks: vec![],
        };

        assert!(MessageConverter::convert_depth_update(update, SPOT_VENUE).is_err());
    }

    #[test]
    fn test_parse_wrapped_stream_message() {
        let message = r#"{
            "stream":"btcusdt@trade",
            "data":{
                "e":"trade","E":123456789,"s":"BTCUSDT","t":12345,
                "p":"45000.00","q":"0.1","b":111,"a":222,
                "T":123456789,"m":false,"M":false
            }
        }"#;

        let event = MessageConverter::parse_stream_message(message, SPOT_VENUE)
            .unwrap()
            .expect("trade event");
        assert!(matches!(event, MarketEvent::Trade(_)));
    }

    #[test]
    fn usdm_partial_depth_is_a_snapshot() {
        let message = r#"{
            "stream":"btcusdt@depth20@100ms",
            "data":{
                "e":"depthUpdate","E":123456789,"s":"BTCUSDT",
                "U":100,"u":101,"pu":99,
                "b":[["45000.00","0.1"]],"a":[["45100.00","0.2"]]
            }
        }"#;

        let mut bytes = message.as_bytes().to_vec();
        let parsed =
            MessageConverter::parse_stream_message_bytes_with_metadata(&mut bytes, SPOT_VENUE)
                .unwrap()
                .expect("partial depth event");
        assert_eq!(parsed.previous_update_id, Some(99));
        assert!(matches!(parsed.event, MarketEvent::Snapshot(_)));
    }

    #[test]
    fn current_trade_payload_does_not_require_legacy_order_ids() {
        let message = r#"{
            "stream":"btcusdt@trade",
            "data":{
                "e":"trade","E":123456789,"s":"BTCUSDT","t":12345,
                "p":"45000.00","q":"0.1","T":123456789,"m":false
            }
        }"#;

        let event = MessageConverter::parse_stream_message(message, SPOT_VENUE)
            .unwrap()
            .expect("trade event");
        assert!(matches!(event, MarketEvent::Trade(_)));
    }

    #[test]
    fn test_parse_wrapped_stream_message_from_mutable_bytes() {
        let mut message = br#"{"stream":"btcusdt@depth","data":{"e":"depthUpdate","E":123456789,"s":"BTCUSDT","U":100,"u":101,"b":[["45000.00","0.1"]],"a":[["45100.00","0.2"]]}}"#.to_vec();

        let event = MessageConverter::parse_stream_message_bytes(&mut message, SPOT_VENUE)
            .unwrap()
            .expect("depth event");
        assert!(matches!(event, MarketEvent::Update(_)));
    }

    #[test]
    fn partial_depth_stream_is_a_ws_only_snapshot() {
        let mut message = br#"{"stream":"btcusdt@depth20@100ms","data":{"lastUpdateId":101,"bids":[["45000.00","0.1"]],"asks":[["45100.00","0.2"]]}}"#.to_vec();

        let event = MessageConverter::parse_stream_message_bytes(&mut message, SPOT_VENUE)
            .unwrap()
            .expect("depth snapshot");
        let MarketEvent::Snapshot(snapshot) = event else {
            panic!("expected websocket depth snapshot");
        };
        assert_eq!(snapshot.symbol, Symbol::new("BTCUSDT"));
        assert_eq!(snapshot.sequence, 101);
        assert_eq!(snapshot.bids.len(), 1);
    }

    #[test]
    fn book_ticker_is_a_sequence_tagged_quote_not_an_l2_delta() {
        let mut message = br#"{"stream":"btcusdt@bookTicker","data":{"u":400900217,"s":"BTCUSDT","b":"25.35190000","B":"31.21000000","a":"25.36520000","A":"40.66000000"}}"#.to_vec();

        let event = MessageConverter::parse_stream_message_bytes(&mut message, SPOT_VENUE)
            .unwrap()
            .expect("book ticker quote");
        let MarketEvent::Quote(quote) = event else {
            panic!("expected top-of-book quote");
        };
        assert_eq!(quote.symbol, Symbol::new("BTCUSDT"));
        assert_eq!(quote.sequence, 400900217);
        assert_eq!(quote.bid.price.to_string(), "25.35190000");
        assert_eq!(quote.ask.quantity.to_string(), "40.66000000");
    }

    #[test]
    fn malformed_book_ticker_fails_closed_instead_of_panicking() {
        let ticker = BookTickerEvent {
            update_id: 400900217,
            symbol: "BTCUSDT".to_string(),
            best_bid_price: String::new(),
            best_bid_qty: "31.21".to_string(),
            best_ask_price: "25.3652".to_string(),
            best_ask_qty: "40.66".to_string(),
            transaction_time: None,
            event_time: None,
        };

        assert!(matches!(
            MessageConverter::convert_book_ticker_event(ticker, SPOT_VENUE),
            Err(HftError::Parse(message)) if message.contains("bookTicker bid")
        ));
    }

    #[test]
    fn server_shutdown_event_forces_immediate_reconnect() {
        let mut message =
            br#"{"stream":"!serverShutdown","data":{"e":"serverShutdown","E":1770123456789}}"#
                .to_vec();

        let error =
            MessageConverter::parse_stream_message_bytes(&mut message, SPOT_VENUE).unwrap_err();
        assert!(matches!(error, HftError::Network(message) if message.contains("server shutdown")));
    }

    #[test]
    fn kline_1m_drops_unclosed_and_emits_closed_with_exact_quote_volume() {
        let unclosed = r#"{
            "stream":"btcusdt@kline_1m",
            "data":{
                "e":"kline","E":1765152030000,"s":"BTCUSDT",
                "k":{
                    "t":1765152000000,"T":1765152059999,"s":"BTCUSDT","i":"1m",
                    "f":100,"L":200,"o":"100.0","c":"100.5","h":"101.0","l":"99.5",
                    "v":"12.5","n":101,"x":false,"q":"1256.25","V":"6.0","Q":"603.0","B":"0"
                }
            }
        }"#;
        assert!(
            MessageConverter::parse_stream_message(unclosed, VenueId::BINANCE_FUTURES)
                .unwrap()
                .is_none(),
            "unclosed kline tick (x=false) must be dropped"
        );
        let mut unclosed_bytes = unclosed.as_bytes().to_vec();
        assert!(
            MessageConverter::parse_stream_message_bytes(
                &mut unclosed_bytes,
                VenueId::BINANCE_FUTURES
            )
            .unwrap()
            .is_none(),
            "unclosed kline frame bytes (x=false) must be dropped"
        );

        let closed = r#"{
            "stream":"btcusdt@kline_1m",
            "data":{
                "e":"kline","E":1765152060010,"s":"BTCUSDT",
                "k":{
                    "t":1765152000000,"T":1765152059999,"s":"BTCUSDT","i":"1m",
                    "f":100,"L":250,"o":"100.0","c":"100.5","h":"101.0","l":"99.5",
                    "v":"12.5","n":151,"x":true,"q":"1256.25","V":"6.0","Q":"603.0","B":"0"
                }
            }
        }"#;
        let MarketEvent::Bar(bar) =
            MessageConverter::parse_stream_message(closed, VenueId::BINANCE_FUTURES)
                .unwrap()
                .expect("closed kline must emit MarketEvent::Bar")
        else {
            panic!("expected MarketEvent::Bar");
        };
        assert_eq!(bar.symbol, Symbol::new("BTCUSDT"));
        assert_eq!(bar.interval_ms, 60_000);
        assert_eq!(bar.open_time, 1_765_152_000_000_000);
        assert_eq!(bar.close_time, 1_765_152_060_000_000);
        assert_eq!(bar.open, Price::from_str("100.0").unwrap());
        assert_eq!(bar.high, Price::from_str("101.0").unwrap());
        assert_eq!(bar.low, Price::from_str("99.5").unwrap());
        assert_eq!(bar.close, Price::from_str("100.5").unwrap());
        assert_eq!(bar.volume, Quantity::from_str("12.5").unwrap());
        assert_eq!(
            bar.quote_volume,
            Some(Decimal::from_str("1256.25").unwrap())
        );
        assert_eq!(bar.trade_count, 151);
        assert_eq!(bar.source_venue, Some(VenueId::BINANCE_FUTURES));
        assert_eq!(
            bar.timestamps
                .exchange_event
                .map(|timestamp| timestamp.as_micros()),
            Some(1_765_152_060_010_000)
        );
    }

    #[test]
    fn closed_kline_rejects_invalid_or_negative_quote_volume() {
        for bad_q in ["not-a-number", "-12.5"] {
            let msg = format!(
                r#"{{
                    "stream":"btcusdt@kline_1m",
                    "data":{{
                        "e":"kline","E":1765152060010,"s":"BTCUSDT",
                        "k":{{
                            "t":1765152000000,"T":1765152059999,"s":"BTCUSDT","i":"1m",
                            "f":100,"L":250,"o":"100.0","c":"100.5","h":"101.0","l":"99.5",
                            "v":"12.5","n":151,"x":true,"q":"{bad_q}","V":"6.0","Q":"603.0","B":"0"
                        }}
                    }}
                }}"#
            );
            assert!(
                matches!(
                    MessageConverter::parse_stream_message(&msg, VenueId::BINANCE_FUTURES),
                    Err(HftError::Parse(message)) if message.contains("quote_volume")
                ),
                "invalid quote_volume '{bad_q}' must fail closed"
            );
        }
    }

    #[test]
    fn dirty_trade_prints_are_filtered_in_stream_and_rejected_by_direct_converter() {
        for (p, q) in [
            ("0", "1.0"),
            ("-100.0", "1.0"),
            ("100.0", "0"),
            ("100.0", "-0.5"),
        ] {
            let raw_msg = format!(
                r#"{{"stream":"btcusdt@trade","data":{{"e":"trade","E":123456789,"s":"BTCUSDT","t":12345,"p":"{p}","q":"{q}","T":123456789,"m":false}}}}"#
            );
            assert!(
                MessageConverter::parse_stream_message(&raw_msg, SPOT_VENUE)
                    .expect("dirty raw trade drops cleanly")
                    .is_none(),
                "dirty raw trade p={p} q={q} must be dropped"
            );
            let mut raw_bytes = raw_msg.as_bytes().to_vec();
            assert!(
                MessageConverter::parse_stream_message_bytes(&mut raw_bytes, SPOT_VENUE)
                    .expect("dirty raw trade bytes drop cleanly")
                    .is_none()
            );

            let agg_msg = format!(
                r#"{{"stream":"btcusdt@aggTrade","data":{{"e":"aggTrade","E":123456790,"s":"BTCUSDT","a":987,"p":"{p}","q":"{q}","f":12340,"l":12345,"T":123456789,"m":true}}}}"#
            );
            assert!(
                MessageConverter::parse_stream_message(&agg_msg, VenueId::BINANCE_FUTURES)
                    .expect("dirty aggTrade drops cleanly")
                    .is_none(),
                "dirty aggTrade p={p} q={q} must be dropped"
            );

            let raw_struct = TradeEvent {
                _event_type: "trade".to_string(),
                event_time: 123456789,
                symbol: "BTCUSDT".to_string(),
                trade_id: 1,
                price: p.to_string(),
                quantity: q.to_string(),
                trade_time: 123456789,
                is_buyer_maker: false,
            };
            assert!(MessageConverter::convert_trade_event(raw_struct, SPOT_VENUE).is_err());
        }
    }

    #[test]
    fn dirty_book_levels_fail_closed_in_converter() {
        let zero_price = DepthUpdate {
            _event_type: "depthUpdate".to_string(),
            event_time: 123456789,
            transaction_time: None,
            symbol: "BTCUSDT".to_string(),
            first_update_id: 100,
            final_update_id: 101,
            previous_final_update_id: None,
            bids: vec![["0".to_string(), "1.0".to_string()]],
            asks: vec![],
        };
        assert!(MessageConverter::convert_depth_update(zero_price, SPOT_VENUE).is_err());

        let neg_qty = DepthUpdate {
            _event_type: "depthUpdate".to_string(),
            event_time: 123456789,
            transaction_time: None,
            symbol: "BTCUSDT".to_string(),
            first_update_id: 100,
            final_update_id: 101,
            previous_final_update_id: None,
            bids: vec![],
            asks: vec![["100.0".to_string(), "-0.5".to_string()]],
        };
        assert!(MessageConverter::convert_depth_update(neg_qty, SPOT_VENUE).is_err());
    }

    #[test]
    fn force_order_ws_normalizes_long_and_short_liquidations_with_ap_fallback() {
        // Real GCS `!forceOrder@arr` schema: BUY = short liquidated; SELL = long liquidated.
        let short_msg = r#"{"stream":"!forceOrder@arr","data":{"e":"forceOrder","E":1797192003759,"o":{"s":"1000000MOGUSDT","S":"BUY","o":"LIMIT","f":"IOC","q":"414.0","p":"0.0617100","ap":"0.0610477","X":"FILLED","l":"321.3","z":"414.0","T":1797192002205,"ps":"1000000MOGUSDT","st":1}}}"#;
        let parsed_short =
            MessageConverter::parse_stream_message(short_msg, VenueId::BINANCE_FUTURES)
                .expect("short forceOrder should parse")
                .expect("liquidation event expected");
        let MarketEvent::Liquidation(short_liq) = parsed_short else {
            panic!("expected MarketEvent::Liquidation");
        };
        assert_eq!(short_liq.symbol.as_str(), "1000000MOGUSDT");
        assert_eq!(short_liq.raw_side, Side::Buy);
        assert!(!short_liq.is_long_liquidation);
        assert_eq!(short_liq.price.0, Decimal::from_str("0.0610477").unwrap());
        assert_eq!(short_liq.quantity.0, Decimal::from_str("414.0").unwrap());
        assert_eq!(short_liq.timestamp, 1_797_192_002_205_000);
        assert_eq!(
            short_liq.timestamps.exchange_publish.map(|t| t.as_micros()),
            Some(1_797_192_003_759_000)
        );
        assert_eq!(short_liq.source_venue, Some(VenueId::BINANCE_FUTURES));

        // SELL = long liquidated; zero `ap` falls back cleanly to `p`.
        let mut long_bytes = br#"{"stream":"!forceOrder@arr","data":{"e":"forceOrder","E":1797192010500,"o":{"s":"BTCUSDT","S":"SELL","o":"LIMIT","f":"IOC","q":"10.5","p":"95000.0","ap":"0","X":"FILLED","l":"10.5","z":"10.5","T":1797192010100}}}"#.to_vec();
        let parsed_long =
            MessageConverter::parse_stream_message_bytes(&mut long_bytes, VenueId::BINANCE_FUTURES)
                .expect("long forceOrder bytes should parse")
                .expect("liquidation event expected");
        let MarketEvent::Liquidation(long_liq) = parsed_long else {
            panic!("expected MarketEvent::Liquidation");
        };
        assert_eq!(long_liq.symbol.as_str(), "BTCUSDT");
        assert_eq!(long_liq.raw_side, Side::Sell);
        assert!(long_liq.is_long_liquidation);
        assert_eq!(long_liq.price.0, Decimal::from_str("95000.0").unwrap());
        assert_eq!(long_liq.quantity.0, Decimal::from_str("10.5").unwrap());

        // Dirty zero-qty liquidation drops cleanly as Ok(None).
        let dirty_msg = r#"{"stream":"!forceOrder@arr","data":{"e":"forceOrder","E":1797192010500,"o":{"s":"BTCUSDT","S":"SELL","q":"0","p":"95000.0","ap":"95000.0","T":1797192010100}}}"#;
        assert!(
            MessageConverter::parse_stream_message(dirty_msg, VenueId::BINANCE_FUTURES)
                .expect("dirty forceOrder drops cleanly")
                .is_none()
        );
    }
}
