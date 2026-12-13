//! Zero-DOM single-pass JSON wire decoder for Bybit v5 WebSocket frames.
//!
//! Avoids building intermediate `serde_json::Value` trees and `Vec<[String; 2]>` heap
//! allocations on the hot path while preserving exact `HftError`, `u == prev + 1`
//! sequence validation, control-ack, and timestamp semantics.

use crate::{parse_kline_interval_ms, BybitControlAck, BybitL2TopicSequence, ParsedWsFrame};
use hft_core::{
    parse_decimal_fast, ExchangeEventTimestamp, ExchangeTradeTimestamp, HftError, HftResult,
    LocalReceiveTimestamp, MarketDataTimestamps, Price, Quantity, Side, Symbol, Timestamp, VenueId,
};
use ports::{AggregatedBar, BookLevel, BookUpdate, MarketEvent, MarketSnapshot, TopOfBook, Trade};
use rust_decimal::Decimal;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use tracing::warn;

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
                    let price = match Price::from_str(&pair.price) {
                        Ok(p) => p,
                        Err(error) => {
                            parse_err = Some(HftError::Parse(format!(
                                "Bybit price {}: {}",
                                pair.price, error
                            )));
                            continue;
                        }
                    };
                    let qty_val = match parse_decimal_fast(&pair.qty) {
                        Ok(v) => v,
                        Err(error) => {
                            parse_err = Some(HftError::Parse(format!(
                                "Bybit quantity {}: {}",
                                pair.qty, error
                            )));
                            continue;
                        }
                    };
                    if qty_val < Decimal::ZERO {
                        parse_err = Some(HftError::Parse(format!(
                            "Bybit quantity cannot be negative: {}",
                            pair.qty
                        )));
                        continue;
                    }
                    out.push(BookLevel {
                        price,
                        quantity: Quantity(qty_val),
                    });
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

struct BorrowedLevelPair<'a> {
    price: Cow<'a, str>,
    qty: Cow<'a, str>,
}

impl<'de> Deserialize<'de> for BorrowedLevelPair<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PairVisitor;

        impl<'de> Visitor<'de> for PairVisitor {
            type Value = BorrowedLevelPair<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a [price, quantity] 2-element string array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let price: Cow<'de, str> = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let qty: Cow<'de, str> = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                if seq.next_element::<IgnoredAny>()?.is_some() {
                    return Err(de::Error::invalid_length(3, &self));
                }
                Ok(BorrowedLevelPair { price, qty })
            }
        }

        deserializer.deserialize_seq(PairVisitor)
    }
}

#[derive(Deserialize)]
struct FastOrderBookData<'a> {
    #[serde(borrow)]
    s: Cow<'a, str>,
    b: DirectBookLevels,
    a: DirectBookLevels,
    u: u64,
    #[serde(default)]
    seq: Option<u64>,
    #[serde(default)]
    cts: Option<u64>,
}

#[derive(Deserialize)]
struct FastPublicTradeData<'a> {
    #[serde(rename = "T")]
    timestamp: u64,
    #[serde(borrow)]
    s: Cow<'a, str>,
    #[serde(rename = "S", borrow)]
    side: Cow<'a, str>,
    #[serde(borrow)]
    v: Cow<'a, str>,
    #[serde(borrow)]
    p: Cow<'a, str>,
    i: String,
}

#[derive(Deserialize)]
struct FastKlineWsEntry<'a> {
    start: u64,
    #[serde(default)]
    end: Option<u64>,
    #[serde(default, borrow)]
    interval: Option<Cow<'a, str>>,
    #[serde(borrow)]
    open: Cow<'a, str>,
    #[serde(borrow)]
    close: Cow<'a, str>,
    #[serde(borrow)]
    high: Cow<'a, str>,
    #[serde(borrow)]
    low: Cow<'a, str>,
    #[serde(borrow)]
    volume: Cow<'a, str>,
    #[serde(borrow)]
    turnover: Cow<'a, str>,
    #[serde(default)]
    confirm: bool,
    #[serde(default)]
    timestamp: Option<u64>,
}

enum FastBybitData<'a> {
    OrderBook(FastOrderBookData<'a>),
    PublicTrades(Vec<FastPublicTradeData<'a>>),
    Klines(Vec<FastKlineWsEntry<'a>>),
    Ignored,
    NeedsFallback,
}

struct BybitFastEnvelope<'a> {
    topic: Option<Cow<'a, str>>,
    ty: Option<Cow<'a, str>>,
    ts: Option<u64>,
    cts: Option<u64>,
    data: Option<FastBybitData<'a>>,
    success: Option<bool>,
    ret_msg: Option<Cow<'a, str>>,
    op: Option<Cow<'a, str>>,
    req_id: Option<Cow<'a, str>>,
}

impl<'de> Deserialize<'de> for BybitFastEnvelope<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnvelopeVisitor;

        impl<'de> Visitor<'de> for EnvelopeVisitor {
            type Value = BybitFastEnvelope<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a Bybit v5 WebSocket JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut topic: Option<Cow<'de, str>> = None;
                let mut ty: Option<Cow<'de, str>> = None;
                let mut ts: Option<u64> = None;
                let mut cts: Option<u64> = None;
                let mut data: Option<FastBybitData<'de>> = None;
                let mut success: Option<bool> = None;
                let mut ret_msg: Option<Cow<'de, str>> = None;
                let mut op: Option<Cow<'de, str>> = None;
                let mut req_id: Option<Cow<'de, str>> = None;

                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "topic" => topic = map.next_value()?,
                        "type" => ty = map.next_value()?,
                        "ts" => ts = map.next_value()?,
                        "cts" => cts = map.next_value()?,
                        "success" => success = map.next_value()?,
                        "ret_msg" => ret_msg = map.next_value()?,
                        "op" => op = map.next_value()?,
                        "req_id" => req_id = map.next_value()?,
                        "data" => {
                            let Some(ref topic_str) = topic else {
                                let _: IgnoredAny = map.next_value()?;
                                data = Some(FastBybitData::NeedsFallback);
                                continue;
                            };
                            if topic_str.starts_with("orderbook.") {
                                let parsed: Option<FastOrderBookData<'de>> = map.next_value()?;
                                data = parsed.map(FastBybitData::OrderBook);
                            } else if topic_str.starts_with("publicTrade.") {
                                let parsed: Option<Vec<FastPublicTradeData<'de>>> =
                                    map.next_value()?;
                                data = parsed.map(FastBybitData::PublicTrades);
                            } else if topic_str.starts_with("kline.") {
                                let parsed: Option<Vec<FastKlineWsEntry<'de>>> =
                                    map.next_value()?;
                                data = parsed.map(FastBybitData::Klines);
                            } else if topic_str.starts_with("allLiquidation.") {
                                let _: IgnoredAny = map.next_value()?;
                                data = Some(FastBybitData::NeedsFallback);
                            } else {
                                let _: IgnoredAny = map.next_value()?;
                                data = Some(FastBybitData::Ignored);
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                Ok(BybitFastEnvelope {
                    topic,
                    ty,
                    ts,
                    cts,
                    data,
                    success,
                    ret_msg,
                    op,
                    req_id,
                })
            }
        }

        deserializer.deserialize_map(EnvelopeVisitor)
    }
}

#[inline]
fn parse_decimal_field_fast(field: &str, value: &str) -> HftResult<Decimal> {
    parse_decimal_fast(value)
        .map_err(|error| HftError::Parse(format!("Bybit {field} {value}: {error}")))
}

/// Single-pass zero-DOM Bybit WS frame decoder.
///
/// Returns `None` only when `"data"` precedes `"topic"` or JSON decoding fails,
/// signaling the caller to run the exact legacy `BybitWsMsg` path.
pub(crate) fn try_parse_ws_frame_fast(
    bytes: &[u8],
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
    fast_bbo_enabled: bool,
    venue_id: VenueId,
    received_at_unix_us: Option<Timestamp>,
) -> Option<HftResult<ParsedWsFrame>> {
    let envelope: BybitFastEnvelope<'_> = serde_json::from_slice(bytes).ok()?;
    if matches!(envelope.data, Some(FastBybitData::NeedsFallback)) {
        return None;
    }

    let control_ack = envelope.success.map(|success| BybitControlAck {
        op: envelope.op.as_deref().map(ToOwned::to_owned),
        req_id: envelope.req_id.as_deref().map(ToOwned::to_owned),
        success,
    });

    if envelope.success == Some(false) {
        return Some(Err(HftError::Config(format!(
            "Bybit {} failed: {}",
            envelope.op.as_deref().unwrap_or("request"),
            envelope.ret_msg.as_deref().unwrap_or("unknown error")
        ))));
    }

    let (Some(topic), Some(data)) = (envelope.topic, envelope.data) else {
        return Some(Ok(ParsedWsFrame {
            events: Vec::new(),
            control_ack,
        }));
    };

    let local_receive = received_at_unix_us.map(LocalReceiveTimestamp::new);
    let events_res = match data {
        FastBybitData::OrderBook(ob) => convert_orderbook_fast(
            OrderBookFrameContext {
                topic,
                ty: envelope.ty.as_deref(),
                ts: envelope.ts,
                cts: envelope.cts,
                fast_bbo_enabled,
                venue_id,
                received_at_unix_us,
                local_receive,
            },
            ob,
            last_update_ids,
        ),
        FastBybitData::PublicTrades(trades) => convert_trades_fast(
            envelope.ts,
            trades,
            venue_id,
            received_at_unix_us,
            local_receive,
        ),
        FastBybitData::Klines(entries) => convert_klines_fast(
            topic.as_ref(),
            envelope.ts,
            entries,
            venue_id,
            local_receive,
        ),
        FastBybitData::Ignored => Ok(Vec::new()),
        FastBybitData::NeedsFallback => return None,
    };

    Some(events_res.map(|events| ParsedWsFrame {
        events,
        control_ack,
    }))
}

struct OrderBookFrameContext<'a> {
    topic: Cow<'a, str>,
    ty: Option<&'a str>,
    ts: Option<u64>,
    cts: Option<u64>,
    fast_bbo_enabled: bool,
    venue_id: VenueId,
    received_at_unix_us: Option<Timestamp>,
    local_receive: Option<LocalReceiveTimestamp>,
}

fn convert_orderbook_fast<'a>(
    ctx: OrderBookFrameContext<'a>,
    data: FastOrderBookData<'a>,
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
) -> HftResult<Vec<MarketEvent>> {
    let symbol = Symbol::from(data.s.as_ref());
    let raw_exchange_ms = ctx.cts.or(data.cts).or(ctx.ts);
    let timestamp = raw_exchange_ms
        .map(|ms| ms.saturating_mul(1000))
        .or(ctx.received_at_unix_us)
        .unwrap_or_else(hft_core::now_micros);
    let exchange_event =
        raw_exchange_ms.map(|ms| ExchangeEventTimestamp::new(ms.saturating_mul(1000)));
    let exchange_publish = ctx
        .ts
        .map(|ms| ExchangeEventTimestamp::new(ms.saturating_mul(1000)));
    let timestamps = MarketDataTimestamps {
        exchange_event,
        exchange_trade: None,
        exchange_publish,
        local_receive: ctx.local_receive,
    };
    let cross_sequence = data.seq.unwrap_or(data.u);
    if ctx.fast_bbo_enabled && ctx.topic.starts_with("orderbook.1.") {
        let bid = data
            .b
            .0?
            .into_iter()
            .next()
            .ok_or_else(|| HftError::Parse("Bybit L1 quote missing bid".to_string()))?;
        let ask = data
            .a
            .0?
            .into_iter()
            .next()
            .ok_or_else(|| HftError::Parse("Bybit L1 quote missing ask".to_string()))?;
        if bid.quantity <= Quantity::zero()
            || ask.quantity <= Quantity::zero()
            || bid.price >= ask.price
        {
            return Err(HftError::Parse(format!(
                "invalid Bybit L1 quote for {}",
                symbol.as_str()
            )));
        }
        return Ok(vec![MarketEvent::Quote(TopOfBook {
            symbol,
            timestamp,
            sequence: cross_sequence,
            bid,
            ask,
            source_venue: Some(ctx.venue_id),
            timestamps,
        })]);
    }

    let is_snapshot = ctx.ty == Some("snapshot") || data.u == 1;
    let (first_sequence, emitted_sequence) = if !is_snapshot {
        let Some(previous) = last_update_ids.get(ctx.topic.as_ref()).copied() else {
            return Ok(Vec::new());
        };
        if data.u <= previous.update_id {
            return Ok(Vec::new());
        }
        if previous.update_id.checked_add(1) != Some(data.u) {
            let expected = previous.update_id.saturating_add(1);
            last_update_ids.remove(ctx.topic.as_ref());
            return Ok(vec![MarketEvent::Disconnect {
                reason: format!(
                    "Bybit L2 sequence gap for {} ({}): expected u={}, received u={}",
                    symbol.as_str(),
                    ctx.topic,
                    expected,
                    data.u
                ),
                source_venue: Some(ctx.venue_id),
                symbol: Some(symbol),
                connection_started_at: None,
            }]);
        }
        let first_seq = previous.cross_sequence.saturating_add(1);
        (Some(first_seq), cross_sequence.max(first_seq))
    } else {
        (None, cross_sequence)
    };

    let next_seq = BybitL2TopicSequence {
        update_id: data.u,
        cross_sequence: emitted_sequence,
    };
    if let Some(slot) = last_update_ids.get_mut(ctx.topic.as_ref()) {
        *slot = next_seq;
    } else {
        last_update_ids.insert(ctx.topic.into_owned(), next_seq);
    }

    let bids = data.b.0?;
    let asks = data.a.0?;
    if is_snapshot {
        Ok(vec![MarketEvent::Snapshot(MarketSnapshot {
            symbol,
            timestamp,
            bids,
            asks,
            sequence: emitted_sequence,
            source_venue: Some(ctx.venue_id),
            timestamps,
            provider_identity: None,
            is_synthetic: false,
        })])
    } else {
        Ok(vec![MarketEvent::Update(BookUpdate {
            symbol,
            timestamp,
            bids,
            asks,
            first_sequence,
            sequence: emitted_sequence,
            is_snapshot: false,
            source_venue: Some(ctx.venue_id),
            timestamps,
            is_synthetic: false,
        })])
    }
}

fn convert_trades_fast(
    msg_ts: Option<u64>,
    trades: Vec<FastPublicTradeData<'_>>,
    venue_id: VenueId,
    fallback_ts_us: Option<Timestamp>,
    local_receive: Option<LocalReceiveTimestamp>,
) -> HftResult<Vec<MarketEvent>> {
    let exchange_publish = msg_ts.map(|ms| ExchangeEventTimestamp::new(ms.saturating_mul(1000)));
    let mut events = Vec::with_capacity(trades.len());
    for trade in trades {
        let price = parse_decimal_field_fast("trade price", &trade.p)?;
        let quantity = parse_decimal_field_fast("trade volume", &trade.v)?;
        if price <= Decimal::ZERO || quantity <= Decimal::ZERO {
            warn!(
                symbol = %trade.s,
                price = %price,
                quantity = %quantity,
                trade_id = %trade.i,
                "dropping dirty Bybit trade print"
            );
            continue;
        }
        let trade_event_ms = if trade.timestamp > 0 {
            Some(trade.timestamp)
        } else {
            msg_ts
        };
        let trade_event_us = trade_event_ms.map(|ms| ms.saturating_mul(1000));
        let trade_ts_us = (trade.timestamp > 0).then(|| trade.timestamp.saturating_mul(1000));
        events.push(MarketEvent::Trade(Trade {
            symbol: Symbol::from(trade.s.as_ref()),
            timestamp: trade_event_us.or(fallback_ts_us).unwrap_or(0),
            price: Price(price),
            quantity: Quantity(quantity),
            side: if trade.side.eq_ignore_ascii_case("Buy") {
                Side::Buy
            } else {
                Side::Sell
            },
            trade_id: trade.i,
            source_venue: Some(venue_id),
            timestamps: MarketDataTimestamps {
                exchange_event: trade_event_us.map(ExchangeEventTimestamp::new),
                exchange_trade: trade_ts_us.map(ExchangeTradeTimestamp::new),
                exchange_publish,
                local_receive,
            },
            aggregate: None,
        }));
    }
    Ok(events)
}

fn convert_klines_fast(
    topic: &str,
    msg_ts: Option<u64>,
    entries: Vec<FastKlineWsEntry<'_>>,
    venue_id: VenueId,
    local_receive: Option<LocalReceiveTimestamp>,
) -> HftResult<Vec<MarketEvent>> {
    let rest = topic
        .strip_prefix("kline.")
        .ok_or_else(|| HftError::Parse(format!("invalid Bybit kline topic '{topic}'")))?;
    let symbol_name = rest
        .split_once('.')
        .map(|(_, sym)| sym)
        .filter(|sym| !sym.is_empty())
        .ok_or_else(|| HftError::Parse(format!("invalid Bybit kline topic '{topic}'")))?;

    let mut events = Vec::new();
    let exchange_publish = msg_ts.map(|ms| ExchangeEventTimestamp::new(ms.saturating_mul(1000)));
    for entry in entries {
        if !entry.confirm {
            continue;
        }
        let interval_ms = parse_kline_interval_ms(entry.interval.as_deref());
        let open_time = entry.start.saturating_mul(1000);
        let close_time = entry.start.saturating_add(interval_ms).saturating_mul(1000);
        let exchange_event_us = entry
            .timestamp
            .or(entry.end)
            .or(msg_ts)
            .map(|ms| ms.saturating_mul(1000))
            .unwrap_or(close_time);
        let open = Price(parse_decimal_field_fast("kline open", &entry.open)?);
        let high = Price(parse_decimal_field_fast("kline high", &entry.high)?);
        let low = Price(parse_decimal_field_fast("kline low", &entry.low)?);
        let close = Price(parse_decimal_field_fast("kline close", &entry.close)?);
        let volume = Quantity(parse_decimal_field_fast("kline volume", &entry.volume)?);
        let turnover = parse_decimal_field_fast("kline turnover", &entry.turnover)?;
        events.push(MarketEvent::Bar(AggregatedBar {
            symbol: Symbol::from(symbol_name),
            interval_ms,
            open_time,
            close_time,
            open,
            high,
            low,
            close,
            volume,
            quote_volume: Some(turnover),
            trade_count: 0,
            source_venue: Some(venue_id),
            timestamps: MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(exchange_event_us)),
                exchange_trade: None,
                exchange_publish,
                local_receive,
            },
        }));
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_received_ws_frame;

    #[test]
    fn fast_wire_handles_reordered_keys_invalid_levels_and_unconfirmed_klines() {
        let mut seqs = HashMap::new();
        // Reordered keys: "data" precedes "topic" -> triggers fallback path cleanly.
        let mut reordered = br#"{"data":{"s":"BTCUSDT","b":[["50000.5","1.2"]],"a":[["50001.0","0.8"]],"u":1,"seq":100},"topic":"orderbook.50.BTCUSDT","type":"snapshot","ts":1700000000100}"#.to_vec();
        let evs = parse_received_ws_frame(
            &mut reordered,
            &mut seqs,
            false,
            VenueId::BYBIT_LINEAR,
            Some(1_700_000_000_200_000),
        )
        .expect("reordered key snapshot should succeed via fallback");
        assert_eq!(evs.len(), 1);
        assert!(matches!(evs[0], MarketEvent::Snapshot(_)));

        // Fast path contiguous delta with invalid negative qty -> returns HftError::Parse.
        let mut bad_delta = br#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1700000000200,"data":{"s":"BTCUSDT","b":[["50000.5","-1.0"]],"a":[],"u":2,"seq":101}}"#.to_vec();
        let err = parse_received_ws_frame(
            &mut bad_delta,
            &mut seqs,
            false,
            VenueId::BYBIT_LINEAR,
            Some(1_700_000_000_200_500),
        )
        .unwrap_err();
        assert!(
            matches!(err, HftError::Parse(_)),
            "expected Parse, got {err:?}"
        );

        // Fast path unconfirmed kline returns empty without error.
        let mut unconfirmed_kline = br#"{"topic":"kline.1.BTCUSDT","ts":1700000000300,"type":"snapshot","data":[{"start":1700000000000,"end":1700000059999,"interval":"1","open":"50000","close":"50010","high":"50020","low":"49990","volume":"12.5","turnover":"625000","confirm":false,"timestamp":1700000000300}]}"#.to_vec();
        let evs = parse_received_ws_frame(
            &mut unconfirmed_kline,
            &mut seqs,
            false,
            VenueId::BYBIT_LINEAR,
            Some(1_700_000_000_300_500),
        )
        .expect("unconfirmed kline should skip cleanly");
        assert!(evs.is_empty());
    }
}
