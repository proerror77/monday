//! Zero-DOM single-pass JSON wire decoder for Bybit v5 WebSocket frames.
//!
//! Avoids building intermediate `serde_json::Value` trees, `Vec<[String; 2]>` heap
//! allocations, per-tick `Arc<str>` symbol allocations, and empty-side / single-event `Vec`
//! allocations on the hot path while preserving exact `HftError`, `u == prev + 1` sequence
//! validation, control-ack, and timestamp semantics.

use crate::{parse_kline_interval_ms, BybitControlAck, BybitL2TopicSequence};
use hft_core::{
    parse_decimal_fast, ExchangeEventTimestamp, ExchangeTradeTimestamp, HftError, HftResult,
    LocalReceiveTimestamp, MarketDataTimestamps, Price, Quantity, Side, Symbol, Timestamp, VenueId,
};
use ports::{
    AggregatedBar, BookLevel, BookUpdate, LiquidationEvent, MarketEvent, MarketSnapshot, TopOfBook,
    Trade,
};
use rust_decimal::Decimal;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use tracing::warn;

const MAX_INTERNED_SYMBOLS: usize = 4096;

/// Fast non-cryptographic FNV-1a hasher for bounded exchange symbol interning.
#[derive(Debug, Default, Clone, Copy)]
struct FastStrBuildHasher;

struct Fnv1aHasher(u64);

impl Hasher for Fnv1aHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = h;
    }
}

impl BuildHasher for FastStrBuildHasher {
    type Hasher = Fnv1aHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        Fnv1aHasher(0xcbf2_9ce4_8422_2325)
    }
}

/// Bounded per-stream symbol interner turning repeated `Symbol::from(&str)` heap allocations
/// into O(1) `Arc::clone` refcount bumps.
#[derive(Debug, Default, Clone)]
pub(crate) struct BybitSymbolCache {
    entries: HashMap<Box<str>, Symbol, FastStrBuildHasher>,
}

impl BybitSymbolCache {
    pub(crate) fn with_symbols(symbols: &[Symbol]) -> Self {
        let mut cache = Self {
            entries: HashMap::with_capacity_and_hasher(
                symbols.len().min(MAX_INTERNED_SYMBOLS),
                FastStrBuildHasher,
            ),
        };
        for symbol in symbols {
            if cache.entries.len() < MAX_INTERNED_SYMBOLS
                && !cache.entries.contains_key(symbol.as_str())
            {
                cache.entries.insert(symbol.as_str().into(), symbol.clone());
            }
        }
        cache
    }

    #[inline]
    pub(crate) fn intern(&mut self, raw: &str) -> Symbol {
        if let Some(symbol) = self.entries.get(raw) {
            return symbol.clone();
        }
        let symbol = Symbol::from(raw);
        if self.entries.len() < MAX_INTERNED_SYMBOLS {
            self.entries.insert(raw.into(), symbol.clone());
        }
        symbol
    }
}

/// Zero-allocation container for 0 or 1 decoded `MarketEvent`, spilling to `Vec` only on
/// multi-event frames (e.g., multi-trade or multi-liquidation batches).
pub(crate) struct ParsedEvents {
    first: Option<MarketEvent>,
    rest: Vec<MarketEvent>,
}

impl ParsedEvents {
    #[inline]
    pub(crate) const fn empty() -> Self {
        Self {
            first: None,
            rest: Vec::new(),
        }
    }

    #[inline]
    pub(crate) const fn one(event: MarketEvent) -> Self {
        Self {
            first: Some(event),
            rest: Vec::new(),
        }
    }

    #[inline]
    pub(crate) fn from_vec(events: Vec<MarketEvent>) -> Self {
        let mut iter = events.into_iter();
        let first = iter.next();
        let rest = if first.is_some() {
            iter.collect()
        } else {
            Vec::new()
        };
        Self { first, rest }
    }

    #[inline]
    pub(crate) fn push(&mut self, event: MarketEvent) {
        if self.first.is_none() {
            self.first = Some(event);
        } else {
            self.rest.push(event);
        }
    }

    #[inline]
    pub(crate) fn reserve_additional(&mut self, total_expected: usize) {
        if total_expected > 1 {
            self.rest.reserve(total_expected - 1);
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    #[inline]
    pub(crate) fn into_vec(self) -> Vec<MarketEvent> {
        let Some(first) = self.first else {
            return Vec::new();
        };
        if self.rest.is_empty() {
            return vec![first];
        }
        let mut out = Vec::with_capacity(1 + self.rest.len());
        out.push(first);
        out.extend(self.rest);
        out
    }
}

impl IntoIterator for ParsedEvents {
    type Item = MarketEvent;
    type IntoIter =
        std::iter::Chain<std::option::IntoIter<MarketEvent>, std::vec::IntoIter<MarketEvent>>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.first.into_iter().chain(self.rest)
    }
}

pub(crate) struct ParsedWsFrame {
    pub(crate) events: ParsedEvents,
    pub(crate) control_ack: Option<BybitControlAck>,
}

#[inline]
fn parse_level_pair(pair: &BorrowedLevelPair<'_>) -> Result<BookLevel, HftError> {
    let price = Price::from_str(&pair.price)
        .map_err(|error| HftError::Parse(format!("Bybit price {}: {}", pair.price, error)))?;
    let qty_val = parse_decimal_fast(&pair.qty)
        .map_err(|error| HftError::Parse(format!("Bybit quantity {}: {}", pair.qty, error)))?;
    if qty_val < Decimal::ZERO {
        return Err(HftError::Parse(format!(
            "Bybit quantity cannot be negative: {}",
            pair.qty
        )));
    }
    Ok(BookLevel {
        price,
        quantity: Quantity(qty_val),
    })
}

struct DirectBookLevels<const INITIAL_CAP: usize>(Result<Vec<BookLevel>, HftError>);

impl<'de, const INITIAL_CAP: usize> Deserialize<'de> for DirectBookLevels<INITIAL_CAP> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LevelsVisitor<const INITIAL_CAP: usize>;

        impl<'de, const INITIAL_CAP: usize> Visitor<'de> for LevelsVisitor<INITIAL_CAP> {
            type Value = DirectBookLevels<INITIAL_CAP>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a sequence of [price, quantity] string pairs")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                let mut parse_err: Option<HftError> = None;

                while let Some(pair) = seq.next_element::<BorrowedLevelPair<'de>>()? {
                    if parse_err.is_some() {
                        continue;
                    }
                    match parse_level_pair(&pair) {
                        Ok(level) => {
                            if out.is_empty() {
                                out.reserve(seq.size_hint().unwrap_or(INITIAL_CAP));
                            }
                            out.push(level);
                        }
                        Err(error) => {
                            parse_err = Some(error);
                        }
                    }
                }

                match parse_err {
                    Some(err) => Ok(DirectBookLevels(Err(err))),
                    None => Ok(DirectBookLevels(Ok(out))),
                }
            }
        }

        deserializer.deserialize_seq(LevelsVisitor::<INITIAL_CAP>)
    }
}

/// Stack-only top-of-book level deserializer for `orderbook.1.*` fast BBO quotes.
/// Validates every pair in the JSON array (preserving exact error semantics) while allocating
/// zero heap `Vec`s.
struct DirectTopBookLevel(Result<Option<BookLevel>, HftError>);

impl<'de> Deserialize<'de> for DirectTopBookLevel {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TopLevelVisitor;

        impl<'de> Visitor<'de> for TopLevelVisitor {
            type Value = DirectTopBookLevel;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a sequence of [price, quantity] string pairs")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut first: Option<BookLevel> = None;
                let mut parse_err: Option<HftError> = None;

                while let Some(pair) = seq.next_element::<BorrowedLevelPair<'de>>()? {
                    if parse_err.is_some() {
                        continue;
                    }
                    match parse_level_pair(&pair) {
                        Ok(level) => {
                            if first.is_none() {
                                first = Some(level);
                            }
                        }
                        Err(error) => {
                            parse_err = Some(error);
                        }
                    }
                }

                match parse_err {
                    Some(err) => Ok(DirectTopBookLevel(Err(err))),
                    None => Ok(DirectTopBookLevel(Ok(first))),
                }
            }
        }

        deserializer.deserialize_seq(TopLevelVisitor)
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
struct FastOrderBookData<'a, const INITIAL_CAP: usize = 4> {
    #[serde(borrow)]
    s: Cow<'a, str>,
    b: DirectBookLevels<INITIAL_CAP>,
    a: DirectBookLevels<INITIAL_CAP>,
    u: u64,
    #[serde(default)]
    seq: Option<u64>,
    #[serde(default)]
    cts: Option<u64>,
}

#[derive(Deserialize)]
struct FastL1OrderBookData<'a> {
    #[serde(borrow)]
    s: Cow<'a, str>,
    b: DirectTopBookLevel,
    a: DirectTopBookLevel,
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
struct FastAllLiquidationData<'a> {
    #[serde(rename = "T", default)]
    timestamp: u64,
    #[serde(borrow)]
    s: Cow<'a, str>,
    #[serde(rename = "S", borrow)]
    side: Cow<'a, str>,
    #[serde(borrow)]
    v: Cow<'a, str>,
    #[serde(borrow)]
    p: Cow<'a, str>,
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

#[derive(Deserialize)]
struct FastTickerWsData<'a> {
    #[serde(borrow, default)]
    symbol: Option<Cow<'a, str>>,
    #[serde(rename = "openInterestValue", borrow, default)]
    open_interest_value: Option<Cow<'a, str>>,
    #[serde(rename = "markPrice", borrow, default)]
    mark_price: Option<Cow<'a, str>>,
    #[serde(rename = "indexPrice", borrow, default)]
    index_price: Option<Cow<'a, str>>,
    #[serde(rename = "fundingRate", borrow, default)]
    funding_rate: Option<Cow<'a, str>>,
    #[serde(rename = "nextFundingTime", borrow, default)]
    next_funding_time: Option<Cow<'a, str>>,
    #[serde(rename = "fundingIntervalHour", borrow, default)]
    funding_interval_hour: Option<Cow<'a, str>>,
    #[serde(rename = "turnover24h", borrow, default)]
    turnover_24h: Option<Cow<'a, str>>,
}

enum FastBybitData<'a> {
    OrderBookL1(FastL1OrderBookData<'a>),
    OrderBookL1Depth(FastOrderBookData<'a, 1>),
    OrderBook(FastOrderBookData<'a, 4>),
    PublicTrades(Vec<FastPublicTradeData<'a>>),
    Liquidations(Vec<FastAllLiquidationData<'a>>),
    Klines(Vec<FastKlineWsEntry<'a>>),
    Ticker(FastTickerWsData<'a>),
    Ignored,
    NeedsFallback,
}

enum EnvelopeKey {
    Topic,
    Type,
    Ts,
    Cts,
    Data,
    Success,
    RetMsg,
    Op,
    ReqId,
    Ignore,
}

impl<'de> Deserialize<'de> for EnvelopeKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;

        impl Visitor<'_> for KeyVisitor {
            type Value = EnvelopeKey;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a Bybit envelope key")
            }

            #[inline]
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(match v {
                    "topic" => EnvelopeKey::Topic,
                    "type" => EnvelopeKey::Type,
                    "ts" => EnvelopeKey::Ts,
                    "cts" => EnvelopeKey::Cts,
                    "data" => EnvelopeKey::Data,
                    "success" => EnvelopeKey::Success,
                    "ret_msg" => EnvelopeKey::RetMsg,
                    "op" => EnvelopeKey::Op,
                    "req_id" => EnvelopeKey::ReqId,
                    _ => EnvelopeKey::Ignore,
                })
            }
        }

        deserializer.deserialize_identifier(KeyVisitor)
    }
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

struct BybitFastEnvelopeSeed {
    fast_bbo_enabled: bool,
}

impl<'de> DeserializeSeed<'de> for BybitFastEnvelopeSeed {
    type Value = BybitFastEnvelope<'de>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct EnvelopeVisitor {
            fast_bbo_enabled: bool,
        }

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

                while let Some(key) = map.next_key::<EnvelopeKey>()? {
                    match key {
                        EnvelopeKey::Topic => topic = map.next_value()?,
                        EnvelopeKey::Type => ty = map.next_value()?,
                        EnvelopeKey::Ts => ts = map.next_value()?,
                        EnvelopeKey::Cts => cts = map.next_value()?,
                        EnvelopeKey::Success => success = map.next_value()?,
                        EnvelopeKey::RetMsg => ret_msg = map.next_value()?,
                        EnvelopeKey::Op => op = map.next_value()?,
                        EnvelopeKey::ReqId => req_id = map.next_value()?,
                        EnvelopeKey::Data => {
                            let Some(ref topic_str) = topic else {
                                let _: IgnoredAny = map.next_value()?;
                                data = Some(FastBybitData::NeedsFallback);
                                continue;
                            };
                            if topic_str.starts_with("orderbook.") {
                                let is_l1 = topic_str.starts_with("orderbook.1.");
                                if self.fast_bbo_enabled && is_l1 {
                                    let parsed: Option<FastL1OrderBookData<'de>> =
                                        map.next_value()?;
                                    data = parsed.map(FastBybitData::OrderBookL1);
                                } else if is_l1 {
                                    let parsed: Option<FastOrderBookData<'de, 1>> =
                                        map.next_value()?;
                                    data = parsed.map(FastBybitData::OrderBookL1Depth);
                                } else {
                                    let parsed: Option<FastOrderBookData<'de, 4>> =
                                        map.next_value()?;
                                    data = parsed.map(FastBybitData::OrderBook);
                                }
                            } else if topic_str.starts_with("publicTrade.") {
                                let parsed: Option<Vec<FastPublicTradeData<'de>>> =
                                    map.next_value()?;
                                data = parsed.map(FastBybitData::PublicTrades);
                            } else if topic_str.starts_with("allLiquidation.") {
                                let parsed: Option<Vec<FastAllLiquidationData<'de>>> =
                                    map.next_value()?;
                                data = parsed.map(FastBybitData::Liquidations);
                            } else if topic_str.starts_with("kline.") {
                                let parsed: Option<Vec<FastKlineWsEntry<'de>>> =
                                    map.next_value()?;
                                data = parsed.map(FastBybitData::Klines);
                            } else if topic_str.starts_with("tickers.") {
                                let parsed: Option<FastTickerWsData<'de>> = map.next_value()?;
                                data = parsed.map(FastBybitData::Ticker);
                            } else {
                                let _: IgnoredAny = map.next_value()?;
                                data = Some(FastBybitData::Ignored);
                            }
                        }
                        EnvelopeKey::Ignore => {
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

        deserializer.deserialize_map(EnvelopeVisitor {
            fast_bbo_enabled: self.fast_bbo_enabled,
        })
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
    symbol_cache: &mut BybitSymbolCache,
    fast_bbo_enabled: bool,
    venue_id: VenueId,
    received_at_unix_us: Option<Timestamp>,
) -> Option<HftResult<ParsedWsFrame>> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let envelope = BybitFastEnvelopeSeed { fast_bbo_enabled }
        .deserialize(&mut de)
        .ok()?;
    de.end().ok()?;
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
            events: ParsedEvents::empty(),
            control_ack,
        }));
    };

    let local_receive = received_at_unix_us.map(LocalReceiveTimestamp::new);
    let events_res = match data {
        FastBybitData::OrderBookL1(ob) => convert_orderbook_l1_fast(
            OrderBookFrameContext {
                topic,
                ty: envelope.ty.as_deref(),
                ts: envelope.ts,
                cts: envelope.cts,
                venue_id,
                received_at_unix_us,
                local_receive,
            },
            ob,
            symbol_cache,
        ),
        FastBybitData::OrderBookL1Depth(ob) => convert_orderbook_fast(
            OrderBookFrameContext {
                topic,
                ty: envelope.ty.as_deref(),
                ts: envelope.ts,
                cts: envelope.cts,
                venue_id,
                received_at_unix_us,
                local_receive,
            },
            ob,
            last_update_ids,
            symbol_cache,
        ),
        FastBybitData::OrderBook(ob) => convert_orderbook_fast(
            OrderBookFrameContext {
                topic,
                ty: envelope.ty.as_deref(),
                ts: envelope.ts,
                cts: envelope.cts,
                venue_id,
                received_at_unix_us,
                local_receive,
            },
            ob,
            last_update_ids,
            symbol_cache,
        ),
        FastBybitData::PublicTrades(trades) => convert_trades_fast(
            envelope.ts,
            trades,
            symbol_cache,
            venue_id,
            received_at_unix_us,
            local_receive,
        ),
        FastBybitData::Liquidations(items) => convert_liquidations_fast(
            envelope.ts,
            items,
            symbol_cache,
            venue_id,
            received_at_unix_us,
            local_receive,
        ),
        FastBybitData::Klines(entries) => convert_klines_fast(
            topic.as_ref(),
            envelope.ts,
            entries,
            symbol_cache,
            venue_id,
            local_receive,
        ),
        FastBybitData::Ticker(item) => convert_ticker_fast(
            topic.as_ref(),
            envelope.ts,
            item,
            symbol_cache,
            venue_id,
            local_receive,
        ),
        FastBybitData::Ignored => Ok(ParsedEvents::empty()),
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
    venue_id: VenueId,
    received_at_unix_us: Option<Timestamp>,
    local_receive: Option<LocalReceiveTimestamp>,
}

fn convert_orderbook_l1_fast<'a>(
    ctx: OrderBookFrameContext<'a>,
    data: FastL1OrderBookData<'a>,
    symbol_cache: &mut BybitSymbolCache,
) -> HftResult<ParsedEvents> {
    let symbol = symbol_cache.intern(data.s.as_ref());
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
    let bid = data
        .b
        .0?
        .ok_or_else(|| HftError::Parse("Bybit L1 quote missing bid".to_string()))?;
    let ask = data
        .a
        .0?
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
    Ok(ParsedEvents::one(MarketEvent::Quote(TopOfBook {
        symbol,
        timestamp,
        sequence: cross_sequence,
        bid,
        ask,
        source_venue: Some(ctx.venue_id),
        timestamps,
    })))
}

fn convert_orderbook_fast<'a, const INITIAL_CAP: usize>(
    ctx: OrderBookFrameContext<'a>,
    data: FastOrderBookData<'a, INITIAL_CAP>,
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
    symbol_cache: &mut BybitSymbolCache,
) -> HftResult<ParsedEvents> {
    let symbol = symbol_cache.intern(data.s.as_ref());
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

    let is_snapshot = ctx.ty == Some("snapshot") || data.u == 1;
    let (first_sequence, emitted_sequence) = if !is_snapshot {
        let Some(previous) = last_update_ids.get(ctx.topic.as_ref()).copied() else {
            return Ok(ParsedEvents::empty());
        };
        if data.u <= previous.update_id {
            return Ok(ParsedEvents::empty());
        }
        if previous.update_id.checked_add(1) != Some(data.u) {
            let expected = previous.update_id.saturating_add(1);
            last_update_ids.remove(ctx.topic.as_ref());
            return Ok(ParsedEvents::one(MarketEvent::Disconnect {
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
            }));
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
        Ok(ParsedEvents::one(MarketEvent::Snapshot(MarketSnapshot {
            symbol,
            timestamp,
            bids,
            asks,
            sequence: emitted_sequence,
            source_venue: Some(ctx.venue_id),
            timestamps,
            provider_identity: None,
            is_synthetic: false,
        })))
    } else {
        Ok(ParsedEvents::one(MarketEvent::Update(BookUpdate {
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
        })))
    }
}

fn convert_trades_fast(
    msg_ts: Option<u64>,
    trades: Vec<FastPublicTradeData<'_>>,
    symbol_cache: &mut BybitSymbolCache,
    venue_id: VenueId,
    fallback_ts_us: Option<Timestamp>,
    local_receive: Option<LocalReceiveTimestamp>,
) -> HftResult<ParsedEvents> {
    let exchange_publish = msg_ts.map(|ms| ExchangeEventTimestamp::new(ms.saturating_mul(1000)));
    let mut events = ParsedEvents::empty();
    events.reserve_additional(trades.len());
    let mut last_symbol: Option<Symbol> = None;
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
        let symbol = match &last_symbol {
            Some(prev) if prev.as_str() == trade.s.as_ref() => prev.clone(),
            _ => {
                let sym = symbol_cache.intern(trade.s.as_ref());
                last_symbol = Some(sym.clone());
                sym
            }
        };
        let trade_event_ms = if trade.timestamp > 0 {
            Some(trade.timestamp)
        } else {
            msg_ts
        };
        let trade_event_us = trade_event_ms.map(|ms| ms.saturating_mul(1000));
        let trade_ts_us = (trade.timestamp > 0).then(|| trade.timestamp.saturating_mul(1000));
        events.push(MarketEvent::Trade(Trade {
            symbol,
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

fn convert_liquidations_fast(
    msg_ts: Option<u64>,
    items: Vec<FastAllLiquidationData<'_>>,
    symbol_cache: &mut BybitSymbolCache,
    venue_id: VenueId,
    fallback_ts_us: Option<Timestamp>,
    local_receive: Option<LocalReceiveTimestamp>,
) -> HftResult<ParsedEvents> {
    let exchange_publish = msg_ts.map(|ms| ExchangeEventTimestamp::new(ms.saturating_mul(1000)));
    let mut events = ParsedEvents::empty();
    events.reserve_additional(items.len());
    let mut last_symbol: Option<Symbol> = None;
    for item in items {
        if item.s.trim().is_empty() {
            warn!("dropping Bybit liquidation with empty symbol");
            continue;
        }
        let price = parse_decimal_field_fast("liquidation price", &item.p)?;
        let quantity = parse_decimal_field_fast("liquidation volume", &item.v)?;
        if price <= Decimal::ZERO || quantity <= Decimal::ZERO {
            warn!(
                symbol = %item.s,
                price = %price,
                quantity = %quantity,
                "dropping dirty Bybit liquidation print"
            );
            continue;
        }
        let raw_side = if item.side.eq_ignore_ascii_case("Buy") {
            Side::Buy
        } else if item.side.eq_ignore_ascii_case("Sell") {
            Side::Sell
        } else {
            warn!(
                symbol = %item.s,
                side = %item.side,
                "dropping Bybit liquidation with unknown side"
            );
            continue;
        };
        let symbol = match &last_symbol {
            Some(prev) if prev.as_str() == item.s.as_ref() => prev.clone(),
            _ => {
                let sym = symbol_cache.intern(item.s.as_ref());
                last_symbol = Some(sym.clone());
                sym
            }
        };
        // Bybit V5 `allLiquidation`: `S == "Buy"` indicates a LONG position was liquidated
        // (downward forced-sell cascade pressure).
        let is_long_liquidation = raw_side == Side::Buy;
        let event_ms = if item.timestamp > 0 {
            Some(item.timestamp)
        } else {
            msg_ts
        };
        let event_us = event_ms.map(|ms| ms.saturating_mul(1000));
        events.push(MarketEvent::Liquidation(LiquidationEvent {
            symbol,
            timestamp: event_us.or(fallback_ts_us).unwrap_or(0),
            price: Price(price),
            quantity: Quantity(quantity),
            raw_side,
            is_long_liquidation,
            source_venue: Some(venue_id),
            timestamps: MarketDataTimestamps {
                exchange_event: event_us.map(ExchangeEventTimestamp::new),
                exchange_trade: (item.timestamp > 0)
                    .then(|| ExchangeTradeTimestamp::new(item.timestamp.saturating_mul(1000))),
                exchange_publish,
                local_receive,
            },
        }));
    }
    Ok(events)
}

fn convert_klines_fast(
    topic: &str,
    msg_ts: Option<u64>,
    entries: Vec<FastKlineWsEntry<'_>>,
    symbol_cache: &mut BybitSymbolCache,
    venue_id: VenueId,
    local_receive: Option<LocalReceiveTimestamp>,
) -> HftResult<ParsedEvents> {
    let rest = topic
        .strip_prefix("kline.")
        .ok_or_else(|| HftError::Parse(format!("invalid Bybit kline topic '{topic}'")))?;
    let symbol_name = rest
        .split_once('.')
        .map(|(_, sym)| sym)
        .filter(|sym| !sym.is_empty())
        .ok_or_else(|| HftError::Parse(format!("invalid Bybit kline topic '{topic}'")))?;

    let mut events = ParsedEvents::empty();
    let mut cached_symbol: Option<Symbol> = None;
    let exchange_publish = msg_ts.map(|ms| ExchangeEventTimestamp::new(ms.saturating_mul(1000)));
    for entry in entries {
        if !entry.confirm {
            continue;
        }
        let symbol = match &cached_symbol {
            Some(sym) => sym.clone(),
            None => {
                let sym = symbol_cache.intern(symbol_name);
                cached_symbol = Some(sym.clone());
                sym
            }
        };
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
            symbol,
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

fn convert_ticker_fast(
    topic: &str,
    envelope_ts: Option<u64>,
    item: FastTickerWsData<'_>,
    symbol_cache: &mut BybitSymbolCache,
    venue_id: VenueId,
    local_receive: Option<LocalReceiveTimestamp>,
) -> HftResult<ParsedEvents> {
    let topic_sym = topic.strip_prefix("tickers.").unwrap_or("");
    let sym_str = item
        .symbol
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(topic_sym);
    if sym_str.is_empty() {
        return Ok(ParsedEvents::empty());
    }
    let open_interest_usd = item
        .open_interest_value
        .as_deref()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0);
    let mark_price = item
        .mark_price
        .as_deref()
        .and_then(|s| parse_decimal_field_fast("ticker markPrice", s).ok())
        .filter(|d| *d > Decimal::ZERO)
        .map(Price);
    let index_price = item
        .index_price
        .as_deref()
        .and_then(|s| parse_decimal_field_fast("ticker indexPrice", s).ok())
        .filter(|d| *d > Decimal::ZERO)
        .map(Price);
    let funding_rate = item
        .funding_rate
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite());
    let next_funding_time_ms = item
        .next_funding_time
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|v| *v > 0);
    let funding_interval_hours = item
        .funding_interval_hour
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0 && *v <= 24.0);
    let turnover_24h_usd = item
        .turnover_24h
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0);
    if open_interest_usd.is_none()
        && mark_price.is_none()
        && index_price.is_none()
        && funding_rate.is_none()
        && next_funding_time_ms.is_none()
        && funding_interval_hours.is_none()
        && turnover_24h_usd.is_none()
    {
        return Ok(ParsedEvents::empty());
    }
    let exchange_event_us = envelope_ts.map(|ms| ms.saturating_mul(1000));
    let exchange_publish = exchange_event_us.map(ExchangeEventTimestamp::new);
    let fallback_ts_us = local_receive.map(LocalReceiveTimestamp::as_micros);
    Ok(ParsedEvents::one(MarketEvent::TickerMeta(
        ports::TickerMetaEvent {
            symbol: symbol_cache.intern(sym_str),
            timestamp: exchange_event_us.or(fallback_ts_us).unwrap_or(0),
            open_interest_usd,
            mark_price,
            index_price,
            funding_rate,
            next_funding_time_ms,
            funding_interval_hours,
            turnover_24h_usd,
            source_venue: Some(venue_id),
            timestamps: MarketDataTimestamps {
                exchange_event: exchange_publish,
                exchange_trade: None,
                exchange_publish,
                local_receive,
            },
        },
    )))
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

    #[test]
    fn fast_wire_decodes_all_liquidation_l1_bbo_and_reuses_interned_symbols() {
        let mut seqs = HashMap::new();
        let seeded = Symbol::new("BTCUSDT");
        let mut cache = BybitSymbolCache::with_symbols(std::slice::from_ref(&seeded));

        // 1. L1 fast BBO decodes directly on stack without Vec allocation and reuses Arc<str>.
        let l1 = br#"{"topic":"orderbook.1.BTCUSDT","type":"snapshot","ts":1700000000100,"cts":1700000000095,"data":{"s":"BTCUSDT","b":[["50000.5","1.2"]],"a":[["50001.0","0.8"]],"u":1,"seq":55}}"#;
        let parsed = try_parse_ws_frame_fast(
            l1,
            &mut seqs,
            &mut cache,
            true,
            VenueId::BYBIT_LINEAR,
            Some(1_700_000_000_110_000),
        )
        .expect("L1 fast path must hit")
        .expect("L1 fast path must parse cleanly");
        let evs = parsed.events.into_vec();
        assert_eq!(evs.len(), 1);
        let MarketEvent::Quote(q) = &evs[0] else {
            panic!("expected TopOfBook quote");
        };
        assert!(std::ptr::eq(
            q.symbol.as_str().as_ptr(),
            seeded.as_str().as_ptr()
        ));
        assert_eq!(q.sequence, 55);

        // 2. allLiquidation hits fast path directly (no NeedsFallback) with exact semantics.
        let liq = br#"{"topic":"allLiquidation.BTCUSDT","type":"snapshot","ts":1700000000200,"data":[{"T":1700000000190,"s":"BTCUSDT","S":"Buy","v":"2.5","p":"49800.0"},{"T":1700000000191,"s":"BTCUSDT","S":"Sell","v":"1.0","p":"50200.0"},{"T":1700000000192,"s":"BTCUSDT","S":"Buy","v":"0","p":"50000.0"},{"T":1700000000193,"s":" ","S":"Buy","v":"1.0","p":"50000.0"}]}"#;
        let parsed = try_parse_ws_frame_fast(
            liq,
            &mut seqs,
            &mut cache,
            true,
            VenueId::BYBIT_LINEAR,
            Some(1_700_000_000_210_000),
        )
        .expect("allLiquidation must stay on zero-DOM fast path")
        .expect("allLiquidation must parse cleanly");
        let evs = parsed.events.into_vec();
        assert_eq!(evs.len(), 2);
        let MarketEvent::Liquidation(long_liq) = &evs[0] else {
            panic!("expected first liquidation");
        };
        assert!(long_liq.is_long_liquidation);
        assert_eq!(long_liq.raw_side, Side::Buy);
        assert!(std::ptr::eq(
            long_liq.symbol.as_str().as_ptr(),
            seeded.as_str().as_ptr()
        ));
        assert_eq!(long_liq.timestamp, 1_700_000_000_190_000);
        let MarketEvent::Liquidation(short_liq) = &evs[1] else {
            panic!("expected second liquidation");
        };
        assert!(!short_liq.is_long_liquidation);
        assert_eq!(short_liq.raw_side, Side::Sell);
        assert!(std::ptr::eq(
            short_liq.symbol.as_str().as_ptr(),
            seeded.as_str().as_ptr()
        ));

        // 3. L1 invalid second level still fails closed identically to DirectBookLevels.
        let bad_l1 = br#"{"topic":"orderbook.1.BTCUSDT","type":"snapshot","ts":1700000000100,"data":{"s":"BTCUSDT","b":[["50000.5","1.2"],["50000.0","-0.1"]],"a":[["50001.0","0.8"]],"u":2,"seq":56}}"#;
        let err = try_parse_ws_frame_fast(
            bad_l1,
            &mut seqs,
            &mut cache,
            true,
            VenueId::BYBIT_LINEAR,
            None,
        )
        .expect("fast path must hit")
        .err()
        .expect("negative L1 second level must fail closed");
        assert!(matches!(err, HftError::Parse(_)));

        // 4. tickers.<SYMBOL> hits zero-DOM fast path directly and parses OI/mark/index.
        let ticker = br#"{"topic":"tickers.BTCUSDT","type":"snapshot","ts":1700000000300,"data":{"symbol":"BTCUSDT","openInterestValue":"75000000.5","markPrice":"50010.25","indexPrice":"50000.0"}}"#;
        let parsed_ticker = try_parse_ws_frame_fast(
            ticker,
            &mut seqs,
            &mut cache,
            true,
            VenueId::BYBIT_LINEAR,
            Some(1_700_000_000_305_000),
        )
        .expect("tickers must stay on zero-DOM fast path")
        .expect("tickers must parse cleanly");
        let tevs = parsed_ticker.events.into_vec();
        assert_eq!(tevs.len(), 1);
        let MarketEvent::TickerMeta(meta) = &tevs[0] else {
            panic!("expected TickerMeta");
        };
        assert!(std::ptr::eq(
            meta.symbol.as_str().as_ptr(),
            seeded.as_str().as_ptr()
        ));
        assert!((meta.open_interest_usd.unwrap() - 75_000_000.5).abs() < 1e-6);
        assert_eq!(meta.mark_price, Some(Price(Decimal::new(5001025, 2))));
        assert_eq!(meta.index_price, Some(Price(Decimal::from(50000))));
    }
}
