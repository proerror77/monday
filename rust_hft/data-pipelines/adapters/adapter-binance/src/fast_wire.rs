//! Zero-DOM single-pass JSON wire decoders for Binance WebSocket combined and direct streams.
//!
//! Eliminates intermediate `serde_json::Value` DOM trees, `.clone()` passes, and per-level
//! `Vec<[String; 2]>` heap allocations while preserving exact `HftError` and event semantics.

use crate::converter::{MessageConverter, ParsedMarketEvent};
use hft_core::{
    now_micros, parse_decimal_fast, ExchangeEventTimestamp, ExchangeTradeTimestamp, HftError,
    HftResult, MarketDataTimestamps, Price, Quantity, Side, Symbol, Timestamp, VenueId,
};
use ports::events::{
    AggregateTradeMetadata, AggregatedBar, BookLevel, BookUpdate, MarketEvent, MarketSnapshot,
    TopOfBook, Trade,
};
use rust_decimal::Decimal;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use std::borrow::Cow;
use std::fmt;
use tracing::warn;

/// Deserializes a JSON `[[price, qty], ...]` array directly into `Vec<BookLevel>` using
/// borrowed strings and `parse_decimal_fast`, avoiding any intermediate `Vec<[String; 2]>`.
struct DirectBookLevels(Result<Vec<BookLevel>, HftError>);

impl<'de> Deserialize<'de> for DirectBookLevels {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LevelsVisitor;

        impl<'de> Visitor<'de> for LevelsVisitor {
            type Value = DirectBookLevels;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a sequence of [price, quantity] string pairs")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(16));
                let mut parse_err: Option<HftError> = None;

                while let Some(pair) = seq.next_element::<BorrowedLevelPair<'de>>()? {
                    if parse_err.is_some() {
                        continue;
                    }
                    if pair.price.is_empty() || pair.qty.is_empty() {
                        continue;
                    }
                    match (
                        parse_decimal_fast(&pair.price),
                        parse_decimal_fast(&pair.qty),
                    ) {
                        (Ok(price_dec), Ok(qty_dec)) => {
                            let price = Price(price_dec);
                            let quantity = Quantity(qty_dec);
                            if price <= Price::zero() || quantity < Quantity::zero() {
                                parse_err = Some(HftError::Parse(format!(
                                    "Binance book level is invalid price={} quantity={}",
                                    price, quantity
                                )));
                            } else {
                                out.push(BookLevel { price, quantity });
                            }
                        }
                        (Err(e), _) => {
                            parse_err = Some(HftError::Parse(format!(
                                "解析價格失敗 '{}': {}",
                                pair.price, e
                            )));
                        }
                        (_, Err(e)) => {
                            parse_err = Some(HftError::Parse(format!(
                                "解析數量失敗 '{}': {}",
                                pair.qty, e
                            )));
                        }
                    }
                }

                match parse_err {
                    Some(err) => Ok(DirectBookLevels(Err(err))),
                    None => Ok(DirectBookLevels(Ok(out))),
                }
            }
        }

        deserializer.deserialize_seq(LevelsVisitor)
    }
}

struct BorrowedLevelPair<'de> {
    price: Cow<'de, str>,
    qty: Cow<'de, str>,
}

impl<'de> Deserialize<'de> for BorrowedLevelPair<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PairVisitor;

        impl<'de> Visitor<'de> for PairVisitor {
            type Value = BorrowedLevelPair<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a [price, quantity] string pair")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let price: Cow<'de, str> = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let qty: Cow<'de, str> = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(BorrowedLevelPair { price, qty })
            }
        }

        deserializer.deserialize_seq(PairVisitor)
    }
}

#[derive(Deserialize)]
struct BookTickerWire<'a> {
    #[serde(rename = "u")]
    update_id: u64,
    #[serde(rename = "s", borrow)]
    symbol: Cow<'a, str>,
    #[serde(rename = "b", borrow)]
    best_bid_price: Cow<'a, str>,
    #[serde(rename = "B", borrow)]
    best_bid_qty: Cow<'a, str>,
    #[serde(rename = "a", borrow)]
    best_ask_price: Cow<'a, str>,
    #[serde(rename = "A", borrow)]
    best_ask_qty: Cow<'a, str>,
    #[serde(rename = "T", default)]
    transaction_time: Option<u64>,
    #[serde(rename = "E", default)]
    event_time: Option<u64>,
}

#[derive(Deserialize)]
struct DepthUpdateWire<'a> {
    #[serde(rename = "e")]
    _event_type: IgnoredAny,
    #[serde(rename = "E")]
    event_time: u64,
    #[serde(rename = "T", default)]
    transaction_time: Option<u64>,
    #[serde(rename = "s", borrow)]
    symbol: Cow<'a, str>,
    #[serde(rename = "U")]
    first_update_id: u64,
    #[serde(rename = "u")]
    final_update_id: u64,
    #[serde(rename = "b")]
    bids: DirectBookLevels,
    #[serde(rename = "a")]
    asks: DirectBookLevels,
}

/// Single-pass parser supporting both Binance `DepthUpdate` (`e/E/s/U/u/b/a`)
/// and partial-depth `DepthSnapshot` (`lastUpdateId/bids/asks`) payloads.
enum DepthPayloadWire<'a> {
    Update {
        event_time: u64,
        transaction_time: Option<u64>,
        symbol: Cow<'a, str>,
        first_update_id: u64,
        final_update_id: u64,
        previous_final_update_id: Option<u64>,
        bids: Result<Vec<BookLevel>, HftError>,
        asks: Result<Vec<BookLevel>, HftError>,
    },
    Snapshot {
        last_update_id: u64,
        bids: Result<Vec<BookLevel>, HftError>,
        asks: Result<Vec<BookLevel>, HftError>,
    },
    Unrecognized,
}

impl<'de: 'a, 'a> Deserialize<'de> for DepthPayloadWire<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DepthVisitor<'a>(std::marker::PhantomData<&'a ()>);

        impl<'de: 'a, 'a> Visitor<'de> for DepthVisitor<'a> {
            type Value = DepthPayloadWire<'a>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a Binance depthUpdate or depthSnapshot object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut seen_event_type = false;
                let mut event_time: Option<u64> = None;
                let mut transaction_time: Option<u64> = None;
                let mut symbol: Option<Cow<'a, str>> = None;
                let mut first_update_id: Option<u64> = None;
                let mut final_update_id: Option<u64> = None;
                let mut previous_final_update_id: Option<u64> = None;
                let mut bids: Option<DirectBookLevels> = None;
                let mut asks: Option<DirectBookLevels> = None;
                let mut last_update_id: Option<u64> = None;
                let mut snap_bids: Option<DirectBookLevels> = None;
                let mut snap_asks: Option<DirectBookLevels> = None;

                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "e" => {
                            let _: IgnoredAny = map.next_value()?;
                            seen_event_type = true;
                        }
                        "E" => event_time = Some(map.next_value()?),
                        "T" => transaction_time = map.next_value()?,
                        "s" => symbol = Some(map.next_value()?),
                        "U" => first_update_id = Some(map.next_value()?),
                        "u" => final_update_id = Some(map.next_value()?),
                        "pu" => previous_final_update_id = map.next_value()?,
                        "b" => bids = Some(map.next_value()?),
                        "a" => asks = Some(map.next_value()?),
                        "lastUpdateId" => last_update_id = Some(map.next_value()?),
                        "bids" => snap_bids = Some(map.next_value()?),
                        "asks" => snap_asks = Some(map.next_value()?),
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                if seen_event_type {
                    if let (
                        Some(event_time),
                        Some(symbol),
                        Some(first_update_id),
                        Some(final_update_id),
                        Some(bids),
                        Some(asks),
                    ) = (
                        event_time,
                        symbol,
                        first_update_id,
                        final_update_id,
                        bids,
                        asks,
                    ) {
                        return Ok(DepthPayloadWire::Update {
                            event_time,
                            transaction_time,
                            symbol,
                            first_update_id,
                            final_update_id,
                            previous_final_update_id,
                            bids: bids.0,
                            asks: asks.0,
                        });
                    }
                }

                if let (Some(last_update_id), Some(bids), Some(asks)) =
                    (last_update_id, snap_bids, snap_asks)
                {
                    return Ok(DepthPayloadWire::Snapshot {
                        last_update_id,
                        bids: bids.0,
                        asks: asks.0,
                    });
                }

                Ok(DepthPayloadWire::Unrecognized)
            }
        }

        deserializer.deserialize_map(DepthVisitor(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
struct TradeEventWire<'a> {
    #[serde(rename = "e")]
    _event_type: IgnoredAny,
    #[serde(rename = "E")]
    event_time: u64,
    #[serde(rename = "s", borrow)]
    symbol: Cow<'a, str>,
    #[serde(rename = "t")]
    trade_id: u64,
    #[serde(rename = "p", borrow)]
    price: Cow<'a, str>,
    #[serde(rename = "q", borrow)]
    quantity: Cow<'a, str>,
    #[serde(rename = "T")]
    trade_time: u64,
    #[serde(rename = "m")]
    is_buyer_maker: bool,
}

#[derive(Deserialize)]
struct AggregateTradeWire<'a> {
    #[serde(rename = "e", borrow)]
    event_type: Cow<'a, str>,
    #[serde(rename = "E")]
    event_time: u64,
    #[serde(rename = "s", borrow)]
    symbol: Cow<'a, str>,
    #[serde(rename = "a")]
    aggregate_trade_id: u64,
    #[serde(rename = "p", borrow)]
    price: Cow<'a, str>,
    #[serde(rename = "q", borrow)]
    quantity: Cow<'a, str>,
    #[serde(rename = "f")]
    first_trade_id: u64,
    #[serde(rename = "l")]
    last_trade_id: u64,
    #[serde(rename = "T")]
    trade_time: u64,
    #[serde(rename = "m")]
    is_buyer_maker: bool,
}

#[derive(Deserialize)]
struct KlineEventWire<'a> {
    #[serde(rename = "e")]
    _event_type: IgnoredAny,
    #[serde(rename = "E")]
    event_time: u64,
    #[serde(rename = "s", borrow)]
    symbol: Cow<'a, str>,
    #[serde(rename = "k", borrow)]
    kline: KlineDataWire<'a>,
}

#[derive(Deserialize)]
struct KlineDataWire<'a> {
    #[serde(rename = "t")]
    start_time: u64,
    #[serde(rename = "T")]
    _close_time: IgnoredAny,
    #[serde(rename = "s")]
    _symbol: IgnoredAny,
    #[serde(rename = "i", borrow)]
    interval: Cow<'a, str>,
    #[serde(rename = "f")]
    _first_trade_id: IgnoredAny,
    #[serde(rename = "L")]
    _last_trade_id: IgnoredAny,
    #[serde(rename = "o", borrow)]
    open_price: Cow<'a, str>,
    #[serde(rename = "c", borrow)]
    close_price: Cow<'a, str>,
    #[serde(rename = "h", borrow)]
    high_price: Cow<'a, str>,
    #[serde(rename = "l", borrow)]
    low_price: Cow<'a, str>,
    #[serde(rename = "v", borrow)]
    volume: Cow<'a, str>,
    #[serde(rename = "n")]
    trade_count: u32,
    #[serde(rename = "x")]
    is_closed: bool,
    #[serde(rename = "q", borrow)]
    quote_volume: Cow<'a, str>,
    #[serde(rename = "V")]
    _taker_buy_volume: IgnoredAny,
    #[serde(rename = "Q")]
    _taker_buy_quote_volume: IgnoredAny,
    #[serde(rename = "B")]
    _ignore: IgnoredAny,
}

#[derive(Deserialize)]
struct BookTickerEnvelopeWire<'a> {
    #[serde(borrow)]
    stream: Cow<'a, str>,
    #[serde(borrow)]
    data: BookTickerWire<'a>,
}

#[derive(Deserialize)]
struct DepthEnvelopeWire<'a> {
    #[serde(borrow)]
    stream: Cow<'a, str>,
    #[serde(borrow)]
    data: DepthPayloadWire<'a>,
}

#[derive(Deserialize)]
struct AggTradeEnvelopeWire<'a> {
    #[serde(borrow)]
    stream: Cow<'a, str>,
    #[serde(borrow)]
    data: AggregateTradeWire<'a>,
}

#[derive(Deserialize)]
struct TradeEnvelopeWire<'a> {
    #[serde(borrow)]
    stream: Cow<'a, str>,
    #[serde(borrow)]
    data: TradeEventWire<'a>,
}

#[derive(Deserialize)]
struct KlineEnvelopeWire<'a> {
    #[serde(borrow)]
    stream: Cow<'a, str>,
    #[serde(borrow)]
    data: KlineEventWire<'a>,
}

#[derive(Deserialize)]
struct StreamNameOnlyWire<'a> {
    #[serde(borrow)]
    stream: Cow<'a, str>,
}

#[inline]
fn millis_to_micros(value: u64, field: &str) -> HftResult<u64> {
    value
        .checked_mul(1_000)
        .ok_or_else(|| HftError::Parse(format!("Binance {field} timestamp overflow")))
}

#[inline]
fn parse_price_fast(price_str: &str) -> HftResult<Price> {
    parse_decimal_fast(price_str)
        .map_err(|e| HftError::Parse(format!("解析價格失敗 '{}': {}", price_str, e)))
        .map(Price)
}

#[inline]
fn parse_qty_fast(qty_str: &str) -> HftResult<Quantity> {
    parse_decimal_fast(qty_str)
        .map_err(|e| HftError::Parse(format!("解析數量失敗 '{}': {}", qty_str, e)))
        .map(Quantity)
}

#[inline]
fn parse_non_negative_decimal_fast(field: &str, value: &str) -> HftResult<Decimal> {
    let parsed = parse_decimal_fast(value)
        .map_err(|e| HftError::Parse(format!("Binance {field} '{value}': {e}")))?;
    if parsed < Decimal::ZERO {
        return Err(HftError::Parse(format!(
            "Binance {field} cannot be negative: '{value}'"
        )));
    }
    Ok(parsed)
}

fn convert_book_ticker_wire(
    bt: BookTickerWire<'_>,
    source_venue: VenueId,
    fallback_ts_us: Option<Timestamp>,
) -> HftResult<TopOfBook> {
    let convert_level = |side: &str, price_s: &str, qty_s: &str| -> HftResult<BookLevel> {
        if price_s.trim().is_empty() || qty_s.trim().is_empty() {
            return Err(HftError::Parse(format!(
                "Binance bookTicker {side} is missing price or quantity"
            )));
        }
        let price = parse_price_fast(price_s).map_err(|error| {
            HftError::Parse(format!("Binance bookTicker {side} price: {error}"))
        })?;
        let quantity = parse_qty_fast(qty_s).map_err(|error| {
            HftError::Parse(format!("Binance bookTicker {side} quantity: {error}"))
        })?;
        if price <= Price::zero() || quantity <= Quantity::zero() {
            return Err(HftError::Parse(format!(
                "Binance bookTicker {side} must be positive"
            )));
        }
        Ok(BookLevel { price, quantity })
    };

    let symbol = Symbol::new(bt.symbol.as_ref());
    let bid = convert_level("bid", &bt.best_bid_price, &bt.best_bid_qty)?;
    let ask = convert_level("ask", &bt.best_ask_price, &bt.best_ask_qty)?;
    if bid.price >= ask.price {
        return Err(HftError::Parse(format!(
            "crossed Binance bookTicker for {}",
            symbol.as_str()
        )));
    }
    let exchange_publish = bt
        .event_time
        .map(|ms| millis_to_micros(ms, "E"))
        .transpose()?
        .map(ExchangeEventTimestamp::new);
    let exchange_event = bt
        .transaction_time
        .or(bt.event_time)
        .map(|ms| millis_to_micros(ms, "T"))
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

fn convert_trade_wire(
    trade: TradeEventWire<'_>,
    source_venue: VenueId,
) -> HftResult<Option<Trade>> {
    let price = parse_price_fast(&trade.price)?;
    let quantity = parse_qty_fast(&trade.quantity)?;
    if price <= Price::zero() || quantity <= Quantity::zero() {
        warn!(
            symbol = %trade.symbol,
            price = %trade.price,
            quantity = %trade.quantity,
            "dropping dirty Binance trade print"
        );
        return Ok(None);
    }
    let exchange_publish_time_us = millis_to_micros(trade.event_time, "E")?;
    let exchange_trade_time_us = millis_to_micros(trade.trade_time, "T")?;
    let side = if trade.is_buyer_maker {
        Side::Sell
    } else {
        Side::Buy
    };
    Ok(Some(Trade {
        symbol: Symbol::new(trade.symbol.as_ref()),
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
    }))
}

fn convert_agg_trade_wire(
    trade: AggregateTradeWire<'_>,
    source_venue: VenueId,
) -> HftResult<Option<Trade>> {
    let price = parse_price_fast(&trade.price)?;
    let quantity = parse_qty_fast(&trade.quantity)?;
    if price <= Price::zero() || quantity <= Quantity::zero() {
        warn!(
            symbol = %trade.symbol,
            price = %trade.price,
            quantity = %trade.quantity,
            "dropping dirty Binance aggregate trade print"
        );
        return Ok(None);
    }
    if !trade.event_type.eq_ignore_ascii_case("aggTrade") {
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
    let exchange_publish_time_us = millis_to_micros(trade.event_time, "E")?;
    let exchange_trade_time_us = millis_to_micros(trade.trade_time, "T")?;
    let side = if trade.is_buyer_maker {
        Side::Sell
    } else {
        Side::Buy
    };
    Ok(Some(Trade {
        symbol: Symbol::new(trade.symbol.as_ref()),
        timestamp: exchange_trade_time_us,
        price,
        quantity,
        side,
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
    }))
}

fn convert_kline_wire(
    kline_event: KlineEventWire<'_>,
    source_venue: VenueId,
) -> HftResult<Option<AggregatedBar>> {
    let kline = &kline_event.kline;
    if !kline.is_closed {
        return Ok(None);
    }
    let symbol = Symbol::new(kline_event.symbol.as_ref());
    let exchange_event_time_us = millis_to_micros(kline_event.event_time, "kline event")?;
    let open = parse_price_fast(&kline.open_price)?;
    let high = parse_price_fast(&kline.high_price)?;
    let low = parse_price_fast(&kline.low_price)?;
    let close = parse_price_fast(&kline.close_price)?;
    let volume = parse_qty_fast(&kline.volume)?;
    let quote_volume = parse_non_negative_decimal_fast("quote_volume", &kline.quote_volume)?;
    let interval_ms = MessageConverter::parse_interval_ms(&kline.interval)?;
    let open_time = millis_to_micros(kline.start_time, "kline open")?;
    let close_time_ms = kline
        .start_time
        .checked_add(interval_ms)
        .ok_or_else(|| HftError::Parse("Binance kline close timestamp overflow".to_string()))?;
    let close_time = millis_to_micros(close_time_ms, "kline close")?;
    Ok(Some(AggregatedBar {
        symbol,
        interval_ms,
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

struct DepthUpdateParts<'a> {
    event_time: u64,
    transaction_time: Option<u64>,
    symbol: &'a str,
    first_update_id: u64,
    final_update_id: u64,
    bids: Result<Vec<BookLevel>, HftError>,
    asks: Result<Vec<BookLevel>, HftError>,
}

fn build_depth_update_event(
    stream: Option<&str>,
    parts: DepthUpdateParts<'_>,
    source_venue: VenueId,
) -> HftResult<MarketEvent> {
    let bids = parts.bids?;
    let asks = parts.asks?;
    let symbol = Symbol::new(parts.symbol);
    let exchange_publish_time_us = millis_to_micros(parts.event_time, "E")?;
    let exchange_event_time_us = match parts.transaction_time {
        Some(tx_ms) => millis_to_micros(tx_ms, "T")?,
        None => exchange_publish_time_us,
    };
    let timestamps = MarketDataTimestamps {
        exchange_event: Some(ExchangeEventTimestamp::new(exchange_event_time_us)),
        exchange_trade: None,
        exchange_publish: Some(ExchangeEventTimestamp::new(exchange_publish_time_us)),
        local_receive: None,
    };
    if stream.is_some_and(|s| {
        s.split('@')
            .any(|channel| matches!(channel, "depth5" | "depth10" | "depth20"))
    }) {
        return Ok(MarketEvent::Snapshot(MarketSnapshot {
            symbol,
            timestamp: exchange_event_time_us,
            bids,
            asks,
            sequence: parts.final_update_id,
            source_venue: Some(source_venue),
            timestamps,
            provider_identity: None,
            is_synthetic: false,
        }));
    }
    Ok(MarketEvent::Update(BookUpdate {
        symbol,
        source_venue: Some(source_venue),
        timestamp: exchange_event_time_us,
        bids,
        asks,
        first_sequence: Some(parts.first_update_id),
        sequence: parts.final_update_id,
        is_snapshot: false,
        timestamps,
        is_synthetic: false,
    }))
}

/// Fast single-pass combined-stream parser using direct typed envelope structs
/// (zero `serde_json::Value` DOM, zero giant stack enum, zero `Vec<[String; 2]>` allocs).
///
/// Returns `None` when the frame needs fallback to the legacy `StreamMessage` DOM path.
pub(crate) fn try_parse_combined_bytes(
    bytes: &[u8],
    source_venue: VenueId,
    fallback_ts_us: Option<Timestamp>,
) -> Option<HftResult<Option<ParsedMarketEvent>>> {
    let head = &bytes[..bytes.len().min(96)];
    if !contains_subslice(head, b"\"stream\"") {
        return None;
    }

    if contains_subslice(head, b"bookTicker") {
        let env: BookTickerEnvelopeWire<'_> = serde_json::from_slice(bytes).ok()?;
        if !env.stream.contains("bookTicker") {
            return None;
        }
        return Some(
            convert_book_ticker_wire(env.data, source_venue, fallback_ts_us)
                .map(MarketEvent::Quote)
                .map(|event| {
                    Some(ParsedMarketEvent {
                        event,
                        previous_update_id: None,
                    })
                }),
        );
    }

    if contains_subslice(head, b"@depth") {
        let env: DepthEnvelopeWire<'_> = serde_json::from_slice(bytes).ok()?;
        if !env.stream.contains("@depth") {
            return None;
        }
        return match env.data {
            DepthPayloadWire::Update {
                event_time,
                transaction_time,
                symbol,
                first_update_id,
                final_update_id,
                previous_final_update_id,
                bids,
                asks,
            } => Some(
                build_depth_update_event(
                    Some(&env.stream),
                    DepthUpdateParts {
                        event_time,
                        transaction_time,
                        symbol: &symbol,
                        first_update_id,
                        final_update_id,
                        bids,
                        asks,
                    },
                    source_venue,
                )
                .map(|event| {
                    Some(ParsedMarketEvent {
                        event,
                        previous_update_id: previous_final_update_id,
                    })
                }),
            ),
            DepthPayloadWire::Snapshot {
                last_update_id,
                bids,
                asks,
            } => {
                let sym = match env.stream.split('@').next().filter(|s| !s.is_empty()) {
                    Some(s) => s.to_ascii_uppercase(),
                    None => {
                        return Some(Err(HftError::Parse(
                            "Binance depth stream has no symbol".to_string(),
                        )))
                    }
                };
                let res = (|| -> HftResult<Option<ParsedMarketEvent>> {
                    let bids = bids?;
                    let asks = asks?;
                    Ok(Some(ParsedMarketEvent {
                        event: MarketEvent::Snapshot(MarketSnapshot {
                            symbol: Symbol::from(sym),
                            timestamp: fallback_ts_us.unwrap_or_else(now_micros),
                            bids,
                            asks,
                            sequence: last_update_id,
                            source_venue: Some(source_venue),
                            timestamps: MarketDataTimestamps::default(),
                            provider_identity: None,
                            is_synthetic: false,
                        }),
                        previous_update_id: None,
                    }))
                })();
                Some(res)
            }
            DepthPayloadWire::Unrecognized => None,
        };
    }

    if contains_subslice(head, b"@aggTrade") {
        let env: AggTradeEnvelopeWire<'_> = serde_json::from_slice(bytes).ok()?;
        if !env.stream.contains("@aggTrade") {
            return None;
        }
        return Some(convert_agg_trade_wire(env.data, source_venue).map(|opt| {
            opt.map(|t| ParsedMarketEvent {
                event: MarketEvent::Trade(t),
                previous_update_id: None,
            })
        }));
    }

    if contains_subslice(head, b"@trade") {
        let env: TradeEnvelopeWire<'_> = serde_json::from_slice(bytes).ok()?;
        if !env.stream.contains("@trade") {
            return None;
        }
        return Some(convert_trade_wire(env.data, source_venue).map(|opt| {
            opt.map(|t| ParsedMarketEvent {
                event: MarketEvent::Trade(t),
                previous_update_id: None,
            })
        }));
    }

    if contains_subslice(head, b"@kline") {
        let env: KlineEnvelopeWire<'_> = serde_json::from_slice(bytes).ok()?;
        if !env.stream.contains("@kline") {
            return None;
        }
        return Some(convert_kline_wire(env.data, source_venue).map(|opt| {
            opt.map(|b| ParsedMarketEvent {
                event: MarketEvent::Bar(b),
                previous_update_id: None,
            })
        }));
    }

    if contains_subslice(head, b"!serverShutdown") {
        let env: StreamNameOnlyWire<'_> = serde_json::from_slice(bytes).ok()?;
        if env.stream == "!serverShutdown" {
            return Some(Err(HftError::Network(
                "Binance announced WebSocket server shutdown; reconnect immediately".to_string(),
            )));
        }
    }

    None
}

#[inline]
fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Fast single-pass direct-message parser avoiding 5× cascading failed JSON parses.
pub(crate) fn try_parse_direct_str(
    text: &str,
    source_venue: VenueId,
) -> Option<HftResult<Option<MarketEvent>>> {
    let bytes = text.as_bytes();
    let head = &bytes[..bytes.len().min(64)];
    if contains_subslice(head, b"\"stream\"") {
        return None;
    }
    if contains_subslice(head, b"\"depthUpdate\"") {
        let update: DepthUpdateWire<'_> = serde_json::from_slice(bytes).ok()?;
        return Some(
            build_depth_update_event(
                None,
                DepthUpdateParts {
                    event_time: update.event_time,
                    transaction_time: update.transaction_time,
                    symbol: &update.symbol,
                    first_update_id: update.first_update_id,
                    final_update_id: update.final_update_id,
                    bids: update.bids.0,
                    asks: update.asks.0,
                },
                source_venue,
            )
            .map(Some),
        );
    }
    if contains_subslice(head, b"\"aggTrade\"") {
        let trade: AggregateTradeWire<'_> = serde_json::from_slice(bytes).ok()?;
        return Some(
            convert_agg_trade_wire(trade, source_venue).map(|opt| opt.map(MarketEvent::Trade)),
        );
    }
    if contains_subslice(head, b"\"trade\"") {
        let trade: TradeEventWire<'_> = serde_json::from_slice(bytes).ok()?;
        return Some(
            convert_trade_wire(trade, source_venue).map(|opt| opt.map(MarketEvent::Trade)),
        );
    }
    if contains_subslice(head, b"\"kline\"") {
        let kline: KlineEventWire<'_> = serde_json::from_slice(bytes).ok()?;
        return Some(convert_kline_wire(kline, source_venue).map(|opt| opt.map(MarketEvent::Bar)));
    }
    if contains_subslice(bytes, b"\"B\"") && contains_subslice(bytes, b"\"A\"") {
        let bt: BookTickerWire<'_> = serde_json::from_slice(bytes).ok()?;
        return Some(
            convert_book_ticker_wire(bt, source_venue, None)
                .map(MarketEvent::Quote)
                .map(Some),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::converter::MessageConverter;

    #[test]
    fn fast_wire_handles_reordered_combined_keys_and_invalid_levels() {
        // "data" precedes "stream" -> cleanly falls back to exact legacy parser.
        let mut reordered = br#"{"data":{"e":"depthUpdate","E":1700000000100,"s":"BTCUSDT","U":10,"u":11,"b":[["50000.5","1.5"]],"a":[["50001.0","2.0"]]},"stream":"btcusdt@depth@100ms"}"#.to_vec();
        let parsed = MessageConverter::parse_stream_message_bytes_with_metadata_and_fallback(
            &mut reordered,
            VenueId::BINANCE,
            Some(1_700_000_000_200_000),
        )
        .expect("reordered combined stream frame should parse via fallback")
        .expect("event expected");
        assert!(matches!(parsed.event, MarketEvent::Update(_)));

        // Fast path invalid book level returns HftError::Parse (not Serialization).
        let mut bad_level = br#"{"stream":"btcusdt@depth@100ms","data":{"e":"depthUpdate","E":1700000000100,"s":"BTCUSDT","U":10,"u":11,"b":[["0","1.5"]],"a":[["50001.0","2.0"]]}}"#.to_vec();
        let err = MessageConverter::parse_stream_message_bytes_with_metadata_and_fallback(
            &mut bad_level,
            VenueId::BINANCE,
            Some(1_700_000_000_200_000),
        )
        .err()
        .expect("expected error for zero price");
        assert!(
            matches!(err, HftError::Parse(_)),
            "expected Parse, got {err:?}"
        );
    }
}
