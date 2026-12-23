//! Bybit v5 市場數據適配器（WS 公共流）

#![forbid(unsafe_code)]

mod fast_wire;
mod precision;
mod wire_decoder;

pub use adapters_common::kline_warmup::{
    filter_dedup_kline_bar, merge_and_dedup_warmup_bars, plan_rest_kline_pagination_end_ms,
    plan_tail_catchup_bars, MINUTE_MS,
};
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use hft_core::{
    parse_decimal_fast, ExchangeEventTimestamp, ExchangeTradeTimestamp, HftError, HftResult,
    LatencyStage, LatencyTracker, MarketDataTimestamps, Price, Quantity, Symbol, Timestamp,
    VenueId,
};
use integration::ws::{WsClient, WsClientConfig};
use ports::{
    AggregatedBar, BookLevel, BookUpdate, BoxStream, ConnectionHealth, MarketEvent, MarketSnapshot,
    MarketStream, TopOfBook, TrackedMarketEvent, Trade, TradeStreamMode,
};
pub use precision::{
    parse_linear_instruments_info_page, parse_linear_instruments_info_precisions,
    BybitLinearInstrumentsPage,
};
use rust_decimal::Decimal;
use serde::{de::DeserializeOwned, Deserialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, watch, Semaphore};
use tracing::{error, info, warn};
pub use wire_decoder::{parse_bybit_ws_message_with_recv_ts, BybitWireDecoder};

const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 4096;
const BYBIT_MAX_SUBSCRIPTION_ARGS: usize = 10;
const BYBIT_REST_KLINE_MAX_LIMIT: usize = 1000;
const BYBIT_WARMUP_CONCURRENCY: usize = 6;
const BYBIT_GAP_UNSUB_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Debug)]
struct QueuedMarketEvent {
    generation: u64,
    event: TrackedMarketEvent,
}

fn stamp_local_receive(event: &mut MarketEvent, received_at_unix_us: Option<u64>) {
    if let Some(timestamps) = event.timestamps_mut() {
        timestamps.local_receive = received_at_unix_us.map(hft_core::LocalReceiveTimestamp::new);
    }
}

/// Per-topic Bybit L2 orderbook sequence tracking state.
///
/// Tracks `data.u` for strict `u == prev + 1` per-topic delta continuity while
/// preserving `data.seq` (cross-depth sequence) so L1 `orderbook.1` quotes and
/// L2 `orderbook.{50,200,500}` snapshots/deltas share one comparable sequence space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BybitL2TopicSequence {
    pub update_id: u64,
    pub cross_sequence: u64,
}

fn convert_received_message(
    message: BybitWsMsg,
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
    fast_bbo_enabled: bool,
    venue_id: VenueId,
    received_at_unix_us: Option<u64>,
) -> HftResult<Vec<MarketEvent>> {
    let mut events = convert_message_with_options_and_fallback(
        message,
        last_update_ids,
        fast_bbo_enabled,
        venue_id,
        received_at_unix_us,
    )?;
    for event in &mut events {
        stamp_local_receive(event, received_at_unix_us);
    }
    Ok(events)
}

use fast_wire::{BybitSymbolCache, ParsedEvents, ParsedWsFrame};

struct BybitControlAck {
    op: Option<String>,
    req_id: Option<String>,
    success: bool,
}

fn parse_received_ws_bytes_with_ack(
    bytes: Bytes,
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
    symbol_cache: &mut BybitSymbolCache,
    fast_bbo_enabled: bool,
    venue_id: VenueId,
    received_at_unix_us: Option<u64>,
) -> HftResult<ParsedWsFrame> {
    if let Some(result) = fast_wire::try_parse_ws_frame_fast(
        bytes.as_ref(),
        last_update_ids,
        symbol_cache,
        fast_bbo_enabled,
        venue_id,
        received_at_unix_us,
    ) {
        return result;
    }
    let mut mutable = match bytes.try_into_mut() {
        Ok(buf) => buf,
        Err(shared) => BytesMut::from(shared.as_ref()),
    };
    parse_received_ws_frame_fallback_with_ack(
        &mut mutable,
        last_update_ids,
        fast_bbo_enabled,
        venue_id,
        received_at_unix_us,
    )
}

fn parse_received_ws_frame_fallback_with_ack(
    bytes: &mut [u8],
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
    fast_bbo_enabled: bool,
    venue_id: VenueId,
    received_at_unix_us: Option<u64>,
) -> HftResult<ParsedWsFrame> {
    let message = parse_bytes::<BybitWsMsg>(bytes)?;
    let control_ack = message.success.map(|success| BybitControlAck {
        op: message.op.clone(),
        req_id: message.req_id.clone(),
        success,
    });
    let events = convert_received_message(
        message,
        last_update_ids,
        fast_bbo_enabled,
        venue_id,
        received_at_unix_us,
    )?;
    Ok(ParsedWsFrame {
        events: ParsedEvents::from_vec(events),
        control_ack,
    })
}

pub(crate) fn parse_received_ws_frame_cached(
    bytes: &mut [u8],
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
    symbol_cache: &mut BybitSymbolCache,
    fast_bbo_enabled: bool,
    venue_id: VenueId,
    received_at_unix_us: Option<u64>,
) -> HftResult<Vec<MarketEvent>> {
    if let Some(result) = fast_wire::try_parse_ws_frame_fast(
        bytes,
        last_update_ids,
        symbol_cache,
        fast_bbo_enabled,
        venue_id,
        received_at_unix_us,
    ) {
        return result.map(|parsed| parsed.events.into_vec());
    }
    parse_received_ws_frame_fallback_with_ack(
        bytes,
        last_update_ids,
        fast_bbo_enabled,
        venue_id,
        received_at_unix_us,
    )
    .map(|parsed| parsed.events.into_vec())
}

/// Parses a raw Bybit WebSocket JSON frame and stamps `local_receive` onto emitted events.
pub fn parse_received_ws_frame(
    bytes: &mut [u8],
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
    fast_bbo_enabled: bool,
    venue_id: VenueId,
    received_at_unix_us: Option<u64>,
) -> HftResult<Vec<MarketEvent>> {
    let mut symbol_cache = BybitSymbolCache::default();
    parse_received_ws_frame_cached(
        bytes,
        last_update_ids,
        &mut symbol_cache,
        fast_bbo_enabled,
        venue_id,
        received_at_unix_us,
    )
}

/// Bounded queue delivery error returned by [`BybitGenerationStream`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamQueueError {
    Full,
    Closed,
}

/// Generation-gated market event multiplexer that emits `MarketEvent::Disconnect` on
/// invalidation and discards queued events belonging to superseded generations.
pub struct BybitGenerationStream {
    data_tx: mpsc::Sender<QueuedMarketEvent>,
    control_tx: watch::Sender<Option<StreamInvalidation>>,
    generation: Arc<AtomicU64>,
}

impl BybitGenerationStream {
    /// Creates a bounded generation-gated channel and its multiplexed output stream.
    pub fn channel(capacity: usize, venue_id: VenueId) -> (Self, BoxStream<TrackedMarketEvent>) {
        let (data_tx, data_rx) = mpsc::channel(capacity.max(1));
        let (control_tx, control_rx) = watch::channel(None);
        let generation = Arc::new(AtomicU64::new(1));
        let stream =
            multiplex_market_events(data_rx, control_rx, Arc::clone(&generation), venue_id);
        (
            Self {
                data_tx,
                control_tx,
                generation,
            },
            stream,
        )
    }

    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn is_closed(&self) -> bool {
        self.control_tx.is_closed()
    }

    pub async fn send(
        &self,
        generation: u64,
        event: TrackedMarketEvent,
    ) -> Result<(), StreamQueueError> {
        self.data_tx
            .send(QueuedMarketEvent { generation, event })
            .await
            .map_err(|_| StreamQueueError::Closed)
    }

    pub fn try_send(
        &self,
        generation: u64,
        event: TrackedMarketEvent,
    ) -> Result<(), StreamQueueError> {
        self.data_tx
            .try_send(QueuedMarketEvent { generation, event })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => StreamQueueError::Full,
                mpsc::error::TrySendError::Closed(_) => StreamQueueError::Closed,
            })
    }

    pub fn invalidate(&self, reason: String, error: Option<HftError>, terminal: bool) -> u64 {
        publish_invalidation(&self.generation, &self.control_tx, reason, error, terminal);
        self.current_generation()
    }
}

enum BybitEventDispatch {
    Mux(BybitGenerationStream),
    Direct {
        sink: Box<dyn ports::TrackedMarketEventSink>,
        generation: u64,
        venue_id: VenueId,
    },
}

impl BybitEventDispatch {
    fn current_generation(&self) -> u64 {
        match self {
            Self::Mux(mux) => mux.current_generation(),
            Self::Direct { generation, .. } => *generation,
        }
    }

    fn is_closed(&self) -> bool {
        match self {
            Self::Mux(mux) => mux.is_closed(),
            Self::Direct { sink, .. } => sink.is_closed(),
        }
    }

    fn closed(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>> {
        match self {
            Self::Mux(_) => Box::pin(std::future::pending()),
            Self::Direct { sink, .. } => sink.closed(),
        }
    }

    async fn send(
        &mut self,
        generation: u64,
        event: TrackedMarketEvent,
    ) -> Result<(), StreamQueueError> {
        match self {
            Self::Mux(mux) => mux.send(generation, event).await,
            Self::Direct {
                sink,
                generation: current,
                ..
            } => {
                if generation != *current {
                    return Ok(());
                }
                sink.push_lossless(event)
                    .await
                    .map_err(|_| StreamQueueError::Closed)
            }
        }
    }

    fn try_send(
        &mut self,
        generation: u64,
        event: TrackedMarketEvent,
    ) -> Result<(), StreamQueueError> {
        match self {
            Self::Mux(mux) => mux.try_send(generation, event),
            Self::Direct {
                sink,
                generation: current,
                ..
            } => {
                if generation != *current {
                    return Ok(());
                }
                sink.try_push(event).map_err(|err| match err {
                    ports::MarketSinkError::Full => StreamQueueError::Full,
                    ports::MarketSinkError::Closed => StreamQueueError::Closed,
                })
            }
        }
    }

    async fn invalidate(&mut self, reason: String, error: Option<HftError>, terminal: bool) {
        match self {
            Self::Mux(mux) => {
                mux.invalidate(reason, error, terminal);
            }
            Self::Direct {
                sink,
                generation,
                venue_id,
            } => {
                *generation = generation.saturating_add(1);
                if let Some(error) = error {
                    warn!(venue = %venue_id, %error, reason = %reason, "Bybit direct stream invalidated");
                }
                let _ = sink
                    .push_lossless(TrackedMarketEvent::new(MarketEvent::Disconnect {
                        reason,
                        source_venue: Some(*venue_id),
                        symbol: None,
                        connection_started_at: None,
                    }))
                    .await;
            }
        }
    }
}

#[derive(Debug, Clone)]
struct StreamInvalidation {
    generation: u64,
    reason: String,
    error: Option<HftError>,
    terminal: bool,
}

fn publish_invalidation(
    generation: &AtomicU64,
    control_tx: &watch::Sender<Option<StreamInvalidation>>,
    reason: String,
    error: Option<HftError>,
    terminal: bool,
) {
    let generation = generation.fetch_add(1, Ordering::AcqRel).saturating_add(1);
    control_tx.send_replace(Some(StreamInvalidation {
        generation,
        reason,
        error,
        terminal,
    }));
}

fn multiplex_market_events(
    mut data_rx: mpsc::Receiver<QueuedMarketEvent>,
    mut control_rx: watch::Receiver<Option<StreamInvalidation>>,
    generation: Arc<AtomicU64>,
    venue_id: VenueId,
) -> BoxStream<TrackedMarketEvent> {
    Box::pin(async_stream::stream! {
        let mut control_open = true;
        loop {
            tokio::select! {
                biased;
                changed = control_rx.changed(), if control_open => {
                    if changed.is_err() {
                        control_open = false;
                        continue;
                    }
                    let invalidation = control_rx.borrow_and_update().clone();
                    let Some(invalidation) = invalidation else {
                        continue;
                    };
                    if invalidation.generation != generation.load(Ordering::Acquire) {
                        continue;
                    }
                    yield Ok(TrackedMarketEvent::new(MarketEvent::Disconnect {
                        reason: invalidation.reason,
                        source_venue: Some(venue_id),
                        symbol: None,
                        connection_started_at: None,
                    }));
                    if let Some(error) = invalidation.error {
                        yield Err(error);
                    }
                    if invalidation.terminal {
                        break;
                    }
                }
                queued = data_rx.recv() => {
                    let Some(queued) = queued else {
                        break;
                    };
                    if queued.generation == generation.load(Ordering::Acquire) {
                        yield Ok(queued.event);
                    }
                }
            }
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BybitCategory {
    Spot,
    Linear,
}

#[cfg(test)]
type Category = BybitCategory;

impl BybitCategory {
    pub fn from_env() -> Self {
        match std::env::var("BYBIT_CATEGORY")
            .unwrap_or_else(|_| "spot".to_string())
            .to_lowercase()
            .as_str()
        {
            "linear" | "usdt" | "perp" => Self::Linear,
            _ => Self::Spot,
        }
    }

    pub fn from_inst_type(inst_type: &str) -> HftResult<Self> {
        match inst_type.trim().to_ascii_lowercase().as_str() {
            "spot" => Ok(Self::Spot),
            "linear" | "usdt" | "perp" | "usdt-perp" | "linear_perp" => Ok(Self::Linear),
            other => Err(HftError::Config(format!(
                "unsupported Bybit inst_type '{other}'; expected spot or linear"
            ))),
        }
    }

    pub fn ws_base(&self) -> &'static str {
        match self {
            Self::Spot => "wss://stream.bybit.com/v5/public/spot",
            Self::Linear => "wss://stream.bybit.com/v5/public/linear",
        }
    }

    pub fn rest_base(&self) -> &'static str {
        "https://api.bybit.com"
    }

    pub fn rest_category(&self) -> &'static str {
        match self {
            Self::Spot => "spot",
            Self::Linear => "linear",
        }
    }

    pub fn venue_id(&self) -> VenueId {
        match self {
            Self::Spot => VenueId::BYBIT,
            Self::Linear => VenueId::BYBIT_LINEAR,
        }
    }

    pub fn max_subscription_args(self) -> usize {
        BYBIT_MAX_SUBSCRIPTION_ARGS
    }
}

#[derive(Debug, Deserialize)]
struct BybitWsMsg {
    topic: Option<String>,
    #[serde(rename = "type")]
    ty: Option<String>,
    ts: Option<u64>,
    #[serde(default)]
    cts: Option<u64>,
    data: Option<serde_json::Value>,
    success: Option<bool>,
    ret_msg: Option<String>,
    op: Option<String>,
    #[serde(default)]
    req_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OrderBookData {
    s: String,
    b: Vec<[String; 2]>,
    a: Vec<[String; 2]>,
    u: u64,
    #[serde(default)]
    seq: Option<u64>,
    #[serde(default)]
    cts: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PublicTradeData {
    #[serde(rename = "T")]
    timestamp: u64,
    s: String,
    #[serde(rename = "S")]
    side: String,
    v: String,
    p: String,
    i: String,
}

#[derive(Debug, Deserialize)]
struct KlineWsEntry {
    start: u64,
    #[serde(default)]
    end: Option<u64>,
    #[serde(default)]
    interval: Option<String>,
    open: String,
    close: String,
    high: String,
    low: String,
    volume: String,
    turnover: String,
    #[serde(default)]
    confirm: bool,
    #[serde(default)]
    timestamp: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct BybitRestKlineResponse {
    #[serde(rename = "retCode")]
    ret_code: i32,
    #[serde(rename = "retMsg")]
    ret_msg: String,
    #[serde(default)]
    result: Option<BybitRestKlineResult>,
}

#[derive(Debug, Deserialize)]
struct BybitRestKlineResult {
    #[serde(default)]
    list: Vec<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct AllLiquidationData {
    #[serde(rename = "T", default)]
    timestamp: u64,
    s: String,
    #[serde(rename = "S")]
    side: String,
    v: String,
    p: String,
}

#[derive(Debug, Deserialize)]
struct TickerWsData {
    #[serde(default)]
    symbol: Option<String>,
    #[serde(rename = "openInterestValue", default)]
    open_interest_value: Option<String>,
    #[serde(rename = "markPrice", default)]
    mark_price: Option<String>,
    #[serde(rename = "indexPrice", default)]
    index_price: Option<String>,
    #[serde(rename = "fundingRate", default)]
    funding_rate: Option<String>,
    #[serde(rename = "nextFundingTime", default)]
    next_funding_time: Option<String>,
    #[serde(rename = "fundingIntervalHour", default)]
    funding_interval_hour: Option<String>,
    #[serde(rename = "turnover24h", default)]
    turnover_24h: Option<String>,
}

pub fn build_subscribe_chunks(
    symbols: &[Symbol],
    depth_levels: usize,
    subscribe_kline_1m: bool,
    subscribe_liquidations: bool,
    max_subscription_args: usize,
) -> Vec<Vec<String>> {
    build_subscribe_chunks_with_tickers(
        symbols,
        depth_levels,
        subscribe_kline_1m,
        subscribe_liquidations,
        false,
        max_subscription_args,
    )
}

pub fn build_subscribe_chunks_with_tickers(
    symbols: &[Symbol],
    depth_levels: usize,
    subscribe_kline_1m: bool,
    subscribe_liquidations: bool,
    subscribe_tickers: bool,
    max_subscription_args: usize,
) -> Vec<Vec<String>> {
    let fast_bbo_enabled = depth_levels != 1;
    let args: Vec<String> = symbols
        .iter()
        .flat_map(|s| {
            let mut topics = Vec::with_capacity(6);
            if fast_bbo_enabled {
                topics.push(format!("orderbook.1.{}", s.as_str()));
            }
            topics.push(format!("orderbook.{}.{}", depth_levels, s.as_str()));
            topics.push(format!("publicTrade.{}", s.as_str()));
            if subscribe_kline_1m {
                topics.push(format!("kline.1.{}", s.as_str()));
            }
            if subscribe_liquidations {
                topics.push(format!("allLiquidation.{}", s.as_str()));
            }
            if subscribe_tickers {
                topics.push(format!("tickers.{}", s.as_str()));
            }
            topics
        })
        .collect();
    let chunk_size = max_subscription_args.max(1);
    args.chunks(chunk_size).map(|c| c.to_vec()).collect()
}

fn parse_decimal_field(field: &str, value: &str) -> HftResult<Decimal> {
    parse_decimal_fast(value)
        .map_err(|error| HftError::Parse(format!("Bybit {field} {value}: {error}")))
}

fn parse_kline_interval_ms(interval: Option<&str>) -> u64 {
    match interval {
        Some("1") | None => MINUTE_MS,
        Some(other) => other
            .parse::<u64>()
            .ok()
            .filter(|mins| *mins > 0)
            .map_or(MINUTE_MS, |mins| mins.saturating_mul(MINUTE_MS)),
    }
}

pub fn parse_rest_kline_page(
    symbol: &Symbol,
    venue_id: VenueId,
    body: &str,
    current_minute_open_ms: u64,
) -> HftResult<Vec<AggregatedBar>> {
    let response: BybitRestKlineResponse = serde_json::from_str(body)
        .map_err(|error| HftError::Serialization(format!("Bybit REST kline parse: {error}")))?;
    if response.ret_code != 0 {
        return Err(HftError::Network(format!(
            "Bybit REST kline error {} for {}: {}",
            response.ret_code,
            symbol.as_str(),
            response.ret_msg
        )));
    }
    let rows = response.result.map(|r| r.list).unwrap_or_default();
    let mut bars = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() < 7 {
            return Err(HftError::Parse(format!(
                "Bybit REST kline row for {} has {} columns, expected 7",
                symbol.as_str(),
                row.len()
            )));
        }
        let start_ms: u64 = row[0].parse().map_err(|error| {
            HftError::Parse(format!("Bybit REST kline start {}: {error}", row[0]))
        })?;
        // Skip the currently-forming unconfirmed minute bar.
        if start_ms >= current_minute_open_ms {
            continue;
        }
        let open = Price(parse_decimal_field("kline open", &row[1])?);
        let high = Price(parse_decimal_field("kline high", &row[2])?);
        let low = Price(parse_decimal_field("kline low", &row[3])?);
        let close = Price(parse_decimal_field("kline close", &row[4])?);
        let volume = Quantity(parse_decimal_field("kline volume", &row[5])?);
        let turnover = parse_decimal_field("kline turnover", &row[6])?;
        let close_time_us = start_ms.saturating_add(MINUTE_MS).saturating_mul(1000);
        bars.push(AggregatedBar {
            symbol: symbol.clone(),
            interval_ms: MINUTE_MS,
            open_time: start_ms.saturating_mul(1000),
            close_time: close_time_us,
            open,
            high,
            low,
            close,
            volume,
            quote_volume: Some(turnover),
            trade_count: 0,
            source_venue: Some(venue_id),
            timestamps: MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(close_time_us)),
                exchange_trade: None,
                exchange_publish: None,
                local_receive: None,
            },
        });
    }
    Ok(bars)
}

/// Fetches up to `target_bars` closed 1m warmup bars for one symbol from `rest_base`,
/// paginating backward in chunks of up to `BYBIT_REST_KLINE_MAX_LIMIT` (1000).
pub async fn fetch_rest_kline_warmup_bars(
    rest_base: &str,
    category: BybitCategory,
    symbol: &Symbol,
    target_bars: usize,
    current_minute_open_ms: u64,
) -> HftResult<Vec<AggregatedBar>> {
    if target_bars == 0 {
        return Ok(Vec::new());
    }
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|error| HftError::Network(format!("Bybit REST client build: {error}")))?;
    fetch_symbol_warmup_bars(
        &http,
        rest_base,
        category,
        symbol,
        target_bars,
        current_minute_open_ms,
    )
    .await
}

async fn fetch_symbol_warmup_bars(
    http: &reqwest::Client,
    rest_base: &str,
    category: BybitCategory,
    symbol: &Symbol,
    target_bars: usize,
    current_minute_open_ms: u64,
) -> HftResult<Vec<AggregatedBar>> {
    let base = rest_base.trim_end_matches('/');
    let mut collected = Vec::with_capacity(target_bars);
    let mut end_ms: Option<u64> = Some(current_minute_open_ms.saturating_sub(1));
    let max_pages = (target_bars / BYBIT_REST_KLINE_MAX_LIMIT).saturating_add(3);

    for _ in 0..max_pages {
        if collected.len() >= target_bars {
            break;
        }
        let remaining = target_bars.saturating_sub(collected.len());
        let limit = remaining.min(BYBIT_REST_KLINE_MAX_LIMIT);
        let mut url = format!(
            "{base}/v5/market/kline?category={}&symbol={}&interval=1&limit={limit}",
            category.rest_category(),
            symbol.as_str()
        );
        if let Some(end) = end_ms {
            url.push_str(&format!("&end={end}"));
        }
        let resp = http.get(&url).send().await.map_err(|error| {
            HftError::Network(format!(
                "Bybit REST kline request failed for {}: {error}",
                symbol.as_str()
            ))
        })?;
        let status = resp.status();
        let body = resp.text().await.map_err(|error| {
            HftError::Network(format!(
                "Bybit REST kline body read failed for {}: {error}",
                symbol.as_str()
            ))
        })?;
        if !status.is_success() {
            return Err(HftError::Network(format!(
                "Bybit REST kline HTTP {status} for {}: {body}",
                symbol.as_str()
            )));
        }
        let page =
            parse_rest_kline_page(symbol, category.venue_id(), &body, current_minute_open_ms)?;
        if page.is_empty() {
            break;
        }
        let earliest_ms = page.iter().map(|b| b.open_time / 1000).min();
        collected.extend(page);
        let next_end = plan_rest_kline_pagination_end_ms(earliest_ms);
        if next_end.is_none() || next_end == end_ms {
            break;
        }
        end_ms = next_end;
    }

    Ok(merge_and_dedup_warmup_bars(collected, target_bars))
}

async fn fetch_all_warmup_bars(
    rest_base: String,
    category: BybitCategory,
    symbols: Vec<Symbol>,
    target_bars: usize,
) -> HftResult<Vec<AggregatedBar>> {
    if target_bars == 0 || symbols.is_empty() {
        return Ok(Vec::new());
    }
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|error| HftError::Network(format!("Bybit REST client build: {error}")))?;
    let now_ms = hft_core::now_micros() / 1000;
    let current_minute_open_ms = (now_ms / MINUTE_MS) * MINUTE_MS;
    let semaphore = Arc::new(Semaphore::new(BYBIT_WARMUP_CONCURRENCY));
    let mut handles = Vec::with_capacity(symbols.len());

    for (sym_order, symbol) in symbols.into_iter().enumerate() {
        let permit_sem = Arc::clone(&semaphore);
        let http = http.clone();
        let rest_base = rest_base.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit_sem
                .acquire_owned()
                .await
                .map_err(|error| HftError::Network(format!("warmup semaphore closed: {error}")))?;
            let bars = fetch_symbol_warmup_bars(
                &http,
                &rest_base,
                category,
                &symbol,
                target_bars,
                current_minute_open_ms,
            )
            .await?;
            Ok::<(usize, Vec<AggregatedBar>), HftError>((sym_order, bars))
        }));
    }

    let mut tagged = Vec::new();
    for handle in handles {
        let (sym_order, bars) = handle
            .await
            .map_err(|error| HftError::Network(format!("warmup task join error: {error}")))??;
        for bar in bars {
            tagged.push((bar.open_time, sym_order, bar));
        }
    }
    tagged.sort_by_key(|(open_time, sym_order, _)| (*open_time, *sym_order));
    Ok(tagged.into_iter().map(|(_, _, bar)| bar).collect())
}

/// 使用共用的 JSON 解析函數
#[cfg(test)]
#[inline]
fn parse_json<T: DeserializeOwned>(text: &str) -> hft_core::HftResult<T> {
    adapters_common::parse_json(text).map_err(Into::into)
}

#[inline]
fn parse_bytes<T: DeserializeOwned>(bytes: &mut [u8]) -> hft_core::HftResult<T> {
    adapters_common::parse_bytes(bytes).map_err(Into::into)
}

fn convert_levels(levels: Vec<[String; 2]>) -> HftResult<Vec<BookLevel>> {
    levels
        .into_iter()
        .map(|[price, quantity]| {
            Ok(BookLevel {
                price: Price::from_str(&price)
                    .map_err(|error| HftError::Parse(format!("Bybit price {price}: {error}")))?,
                quantity: {
                    let value = parse_decimal_fast(&quantity).map_err(|error| {
                        HftError::Parse(format!("Bybit quantity {quantity}: {error}"))
                    })?;
                    if value < rust_decimal::Decimal::ZERO {
                        return Err(HftError::Parse(format!(
                            "Bybit quantity cannot be negative: {quantity}"
                        )));
                    }
                    Quantity(value)
                },
            })
        })
        .collect()
}

#[cfg(test)]
fn convert_message_with_options(
    message: BybitWsMsg,
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
    fast_bbo_enabled: bool,
    venue_id: VenueId,
) -> HftResult<Vec<MarketEvent>> {
    convert_message_with_options_and_fallback(
        message,
        last_update_ids,
        fast_bbo_enabled,
        venue_id,
        None,
    )
}

fn convert_message_with_options_and_fallback(
    message: BybitWsMsg,
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
    fast_bbo_enabled: bool,
    venue_id: VenueId,
    fallback_ts_us: Option<Timestamp>,
) -> HftResult<Vec<MarketEvent>> {
    if message.success == Some(false) {
        return Err(HftError::Config(format!(
            "Bybit {} failed: {}",
            message.op.as_deref().unwrap_or("request"),
            message.ret_msg.as_deref().unwrap_or("unknown error")
        )));
    }
    let Some(topic) = message.topic else {
        return Ok(Vec::new());
    };
    let Some(data) = message.data else {
        return Ok(Vec::new());
    };

    if topic.starts_with("orderbook.") {
        let data: OrderBookData = serde_json::from_value(data)
            .map_err(|error| HftError::Serialization(error.to_string()))?;
        let symbol = Symbol::from(data.s.clone());
        let raw_exchange_ms = message.cts.or(data.cts).or(message.ts);
        let timestamp = raw_exchange_ms
            .map(|ms| ms.saturating_mul(1000))
            .or(fallback_ts_us)
            .unwrap_or_else(hft_core::now_micros);
        let exchange_event =
            raw_exchange_ms.map(|ms| ExchangeEventTimestamp::new(ms.saturating_mul(1000)));
        let exchange_publish = message
            .ts
            .map(|ms| ExchangeEventTimestamp::new(ms.saturating_mul(1000)));
        let timestamps = MarketDataTimestamps {
            exchange_event,
            exchange_trade: None,
            exchange_publish,
            local_receive: None,
        };
        let cross_sequence = data.seq.unwrap_or(data.u);
        if fast_bbo_enabled && topic.starts_with("orderbook.1.") {
            let bid = convert_levels(data.b)?
                .into_iter()
                .next()
                .ok_or_else(|| HftError::Parse("Bybit L1 quote missing bid".to_string()))?;
            let ask = convert_levels(data.a)?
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
                source_venue: Some(venue_id),
                timestamps,
            })]);
        }
        let is_snapshot = message.ty.as_deref() == Some("snapshot") || data.u == 1;
        let (first_sequence, emitted_sequence) = if !is_snapshot {
            let Some(previous) = last_update_ids.get(&topic).copied() else {
                return Ok(Vec::new());
            };
            if data.u <= previous.update_id {
                return Ok(Vec::new());
            }
            if previous.update_id.checked_add(1) != Some(data.u) {
                let expected = previous.update_id.saturating_add(1);
                last_update_ids.remove(&topic);
                return Ok(vec![MarketEvent::Disconnect {
                    reason: format!(
                        "Bybit L2 sequence gap for {} ({topic}): expected u={expected}, received u={}",
                        symbol.as_str(),
                        data.u
                    ),
                    source_venue: Some(venue_id),
                    symbol: Some(symbol),
                    connection_started_at: None,
                }]);
            }
            let first_seq = previous.cross_sequence.saturating_add(1);
            (Some(first_seq), cross_sequence.max(first_seq))
        } else {
            (None, cross_sequence)
        };
        last_update_ids.insert(
            topic,
            BybitL2TopicSequence {
                update_id: data.u,
                cross_sequence: emitted_sequence,
            },
        );
        let bids = convert_levels(data.b)?;
        let asks = convert_levels(data.a)?;
        if is_snapshot {
            Ok(vec![MarketEvent::Snapshot(MarketSnapshot {
                symbol,
                timestamp,
                bids,
                asks,
                sequence: emitted_sequence,
                source_venue: Some(venue_id),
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
                source_venue: Some(venue_id),
                timestamps,
                is_synthetic: false,
            })])
        }
    } else if topic.starts_with("publicTrade.") {
        let trades: Vec<PublicTradeData> = serde_json::from_value(data)
            .map_err(|error| HftError::Serialization(error.to_string()))?;
        let exchange_publish = message
            .ts
            .map(|ms| ExchangeEventTimestamp::new(ms.saturating_mul(1000)));
        let mut events = Vec::with_capacity(trades.len());
        for trade in trades {
            let price = parse_decimal_field("trade price", &trade.p)?;
            let quantity = parse_decimal_field("trade volume", &trade.v)?;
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
                message.ts
            };
            let trade_event_us = trade_event_ms.map(|ms| ms.saturating_mul(1000));
            let trade_ts_us = (trade.timestamp > 0).then(|| trade.timestamp.saturating_mul(1000));
            events.push(MarketEvent::Trade(Trade {
                symbol: Symbol::from(trade.s),
                timestamp: trade_event_us.or(fallback_ts_us).unwrap_or(0),
                price: Price(price),
                quantity: Quantity(quantity),
                side: if trade.side.eq_ignore_ascii_case("Buy") {
                    hft_core::Side::Buy
                } else {
                    hft_core::Side::Sell
                },
                trade_id: trade.i,
                source_venue: Some(venue_id),
                timestamps: MarketDataTimestamps {
                    exchange_event: trade_event_us.map(ExchangeEventTimestamp::new),
                    exchange_trade: trade_ts_us.map(ExchangeTradeTimestamp::new),
                    exchange_publish,
                    local_receive: None,
                },
                aggregate: None,
            }));
        }
        Ok(events)
    } else if topic.starts_with("allLiquidation.") {
        let items: Vec<AllLiquidationData> = serde_json::from_value(data)
            .map_err(|error| HftError::Serialization(error.to_string()))?;
        let exchange_publish = message
            .ts
            .map(|ms| ExchangeEventTimestamp::new(ms.saturating_mul(1000)));
        let mut events = Vec::with_capacity(items.len());
        for item in items {
            if item.s.trim().is_empty() {
                warn!("dropping Bybit liquidation with empty symbol");
                continue;
            }
            let price = parse_decimal_field("liquidation price", &item.p)?;
            let quantity = parse_decimal_field("liquidation volume", &item.v)?;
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
                hft_core::Side::Buy
            } else if item.side.eq_ignore_ascii_case("Sell") {
                hft_core::Side::Sell
            } else {
                warn!(
                    symbol = %item.s,
                    side = %item.side,
                    "dropping Bybit liquidation with unknown side"
                );
                continue;
            };
            // Bybit V5 `allLiquidation`: `S == "Buy"` indicates a LONG position was liquidated
            // (downward forced-sell cascade pressure).
            let is_long_liquidation = raw_side == hft_core::Side::Buy;
            let event_ms = if item.timestamp > 0 {
                Some(item.timestamp)
            } else {
                message.ts
            };
            let event_us = event_ms.map(|ms| ms.saturating_mul(1000));
            events.push(MarketEvent::Liquidation(ports::LiquidationEvent {
                symbol: Symbol::from(item.s),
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
                    local_receive: None,
                },
            }));
        }
        Ok(events)
    } else if let Some(rest) = topic.strip_prefix("kline.") {
        let symbol_name = rest
            .split_once('.')
            .map(|(_, sym)| sym)
            .filter(|sym| !sym.is_empty())
            .ok_or_else(|| HftError::Parse(format!("invalid Bybit kline topic '{topic}'")))?;
        let entries: Vec<KlineWsEntry> = serde_json::from_value(data)
            .map_err(|error| HftError::Serialization(error.to_string()))?;
        let mut events = Vec::new();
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
                .or(message.ts)
                .map(|ms| ms.saturating_mul(1000))
                .unwrap_or(close_time);
            let open = Price(parse_decimal_field("kline open", &entry.open)?);
            let high = Price(parse_decimal_field("kline high", &entry.high)?);
            let low = Price(parse_decimal_field("kline low", &entry.low)?);
            let close = Price(parse_decimal_field("kline close", &entry.close)?);
            let volume = Quantity(parse_decimal_field("kline volume", &entry.volume)?);
            let turnover = parse_decimal_field("kline turnover", &entry.turnover)?;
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
                    exchange_publish: message
                        .ts
                        .map(|ms| ExchangeEventTimestamp::new(ms.saturating_mul(1000))),
                    local_receive: None,
                },
            }));
        }
        Ok(events)
    } else if let Some(topic_sym) = topic.strip_prefix("tickers.") {
        let item: TickerWsData = serde_json::from_value(data)
            .map_err(|error| HftError::Serialization(error.to_string()))?;
        let symbol_name = item
            .symbol
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(topic_sym);
        if symbol_name.is_empty() {
            return Ok(Vec::new());
        }
        let open_interest_usd = item
            .open_interest_value
            .as_deref()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0);
        let mark_price = item
            .mark_price
            .as_deref()
            .and_then(|s| parse_decimal_field("ticker markPrice", s).ok())
            .filter(|d| *d > Decimal::ZERO)
            .map(Price);
        let index_price = item
            .index_price
            .as_deref()
            .and_then(|s| parse_decimal_field("ticker indexPrice", s).ok())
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
            return Ok(Vec::new());
        }
        let exchange_event_us = message.ts.map(|ms| ms.saturating_mul(1000));
        let exchange_publish = exchange_event_us.map(ExchangeEventTimestamp::new);
        Ok(vec![MarketEvent::TickerMeta(ports::TickerMetaEvent {
            symbol: Symbol::from(symbol_name),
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
                local_receive: None,
            },
        })])
    } else {
        Ok(Vec::new())
    }
}

#[cfg(test)]
fn convert_message_with_fast_bbo(
    message: BybitWsMsg,
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
    fast_bbo_enabled: bool,
) -> HftResult<Vec<MarketEvent>> {
    convert_message_with_options(message, last_update_ids, fast_bbo_enabled, VenueId::BYBIT)
}

#[cfg(test)]
fn convert_message(
    message: BybitWsMsg,
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
) -> HftResult<Vec<MarketEvent>> {
    convert_message_with_fast_bbo(message, last_update_ids, false)
}

pub struct BybitMarketStream {
    category: BybitCategory,
    ws_url: Option<String>,
    rest_url: Option<String>,
    depth_levels: usize,
    subscribe_kline_1m: bool,
    subscribe_liquidations: bool,
    subscribe_tickers: bool,
    warmup_kline_1m_bars: usize,
    connected: Arc<AtomicBool>,
    last_heartbeat: Arc<AtomicU64>,
}

impl Default for BybitMarketStream {
    fn default() -> Self {
        Self::new()
    }
}

impl BybitMarketStream {
    pub fn new() -> Self {
        Self {
            category: BybitCategory::from_env(),
            ws_url: None,
            rest_url: None,
            depth_levels: std::env::var("BYBIT_DEPTH_LEVELS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(50),
            subscribe_kline_1m: false,
            subscribe_liquidations: false,
            subscribe_tickers: false,
            warmup_kline_1m_bars: 0,
            connected: Arc::new(AtomicBool::new(false)),
            last_heartbeat: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn with_category(mut self, category: BybitCategory) -> Self {
        self.category = category;
        self
    }

    pub fn with_linear(mut self) -> Self {
        self.category = BybitCategory::Linear;
        self
    }

    pub fn with_ws_url(mut self, ws_url: impl Into<String>) -> Self {
        self.ws_url = Some(ws_url.into());
        self
    }

    pub fn with_rest_url(mut self, rest_url: impl Into<String>) -> Self {
        self.rest_url = Some(rest_url.into());
        self
    }

    pub fn with_depth_levels(mut self, depth_levels: usize) -> Self {
        self.depth_levels = depth_levels;
        self
    }

    pub fn with_kline_1m(mut self, enabled: bool) -> Self {
        self.subscribe_kline_1m = enabled;
        self
    }

    pub fn with_liquidations(mut self, enabled: bool) -> Self {
        self.subscribe_liquidations = enabled;
        self
    }

    pub fn with_tickers(mut self, enabled: bool) -> Self {
        self.subscribe_tickers = enabled;
        self
    }

    pub fn with_warmup_kline_1m_bars(mut self, bars: usize) -> Self {
        self.warmup_kline_1m_bars = bars;
        self
    }

    fn spawn_stream_task(
        &self,
        symbols: Vec<Symbol>,
        mut mux: BybitEventDispatch,
    ) -> HftResult<()> {
        if symbols.is_empty() {
            return Err(HftError::new("Bybit symbols cannot be empty"));
        }
        let capacity = std::env::var("BYBIT_EVENT_QUEUE_CAPACITY")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|capacity| *capacity > 1)
            .unwrap_or(DEFAULT_EVENT_QUEUE_CAPACITY);
        let category = self.category;
        let venue_id = category.venue_id();
        let url = self
            .ws_url
            .clone()
            .unwrap_or_else(|| category.ws_base().to_string());
        let rest_url = self
            .rest_url
            .clone()
            .unwrap_or_else(|| category.rest_base().to_string());
        let max_subscription_args = category.max_subscription_args();
        let levels = self.depth_levels;
        let subscribe_kline_1m = self.subscribe_kline_1m;
        if self.subscribe_liquidations && !matches!(category, BybitCategory::Linear) {
            return Err(HftError::Config(
                "Bybit allLiquidation stream requires BybitCategory::Linear".to_string(),
            ));
        }
        if self.subscribe_tickers && !matches!(category, BybitCategory::Linear) {
            return Err(HftError::Config(
                "Bybit tickers metadata stream requires BybitCategory::Linear".to_string(),
            ));
        }
        let subscribe_liquidations = self.subscribe_liquidations;
        let subscribe_tickers = self.subscribe_tickers;
        let warmup_kline_1m_bars = self.warmup_kline_1m_bars;
        if !matches!(levels, 1 | 50 | 200 | 1000) {
            return Err(HftError::Config(format!(
                "unsupported Bybit orderbook depth {levels}; expected 1, 50, 200, or 1000"
            )));
        }
        let connected = Arc::clone(&self.connected);
        let last_heartbeat = Arc::clone(&self.last_heartbeat);

        tokio::spawn(async move {
            let mut last_emitted_kline_open_us: HashMap<Symbol, u64> = HashMap::new();
            let mut warmup_cutoff_minute_open_ms: Option<u64> = None;
            let mut pending_tail_catchup = false;
            if warmup_kline_1m_bars > 0 {
                let cutoff_ms = ((hft_core::now_micros() / 1000) / MINUTE_MS) * MINUTE_MS;
                warmup_cutoff_minute_open_ms = Some(cutoff_ms);
                match fetch_all_warmup_bars(
                    rest_url.clone(),
                    category,
                    symbols.clone(),
                    warmup_kline_1m_bars,
                )
                .await
                {
                    Ok(warmup_bars) => {
                        info!(
                            venue = %venue_id,
                            symbols = symbols.len(),
                            bars = warmup_bars.len(),
                            "Bybit REST 1m kline warmup completed"
                        );
                        let gen = mux.current_generation();
                        for bar in warmup_bars {
                            let Some(bar) =
                                filter_dedup_kline_bar(&mut last_emitted_kline_open_us, bar)
                            else {
                                continue;
                            };
                            if mux
                                .send(
                                    gen,
                                    TrackedMarketEvent::from_snapshot_completion(MarketEvent::Bar(
                                        bar,
                                    )),
                                )
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        pending_tail_catchup = true;
                    }
                    Err(error) => {
                        error!("Bybit REST kline warmup failed: {}", error);
                        mux.invalidate(
                            "Bybit REST kline warmup failed".to_string(),
                            Some(error),
                            true,
                        )
                        .await;
                        return;
                    }
                }
            }

            let shutdown = mux.closed();
            tokio::pin!(shutdown);

            let mut attempts = 0u32;
            loop {
                if mux.is_closed() {
                    return;
                }
                let mut invalidation_error: Option<HftError> = None;
                let mut invalidation_reason =
                    "Bybit public WebSocket disconnected; awaiting fresh snapshot".to_string();
                let config = WsClientConfig {
                    url: url.clone(),
                    ..Default::default()
                };
                let mut ws = WsClient::new(config);

                match ws.connect().await {
                    Ok(()) => {
                        let fast_bbo_enabled = levels != 1;
                        let chunks = build_subscribe_chunks_with_tickers(
                            &symbols,
                            levels,
                            subscribe_kline_1m,
                            subscribe_liquidations,
                            subscribe_tickers,
                            max_subscription_args,
                        );
                        let mut subscribe_error = None;
                        for chunk in chunks {
                            let sub = serde_json::json!({"op":"subscribe","args":chunk});
                            if let Err(error) = ws.send_message(&sub.to_string()).await {
                                subscribe_error = Some(error);
                                break;
                            }
                        }
                        if let Some(error) = subscribe_error {
                            error!("Bybit subscribe failed: {}", error);
                            invalidation_reason = "Bybit subscription write failed".to_string();
                            invalidation_error = Some(HftError::Network(error.to_string()));
                        } else {
                            if pending_tail_catchup {
                                if let Some(cutoff_ms) = warmup_cutoff_minute_open_ms {
                                    let post_subscribe_minute_open_ms =
                                        ((hft_core::now_micros() / 1000) / MINUTE_MS) * MINUTE_MS;
                                    let tail_bars = plan_tail_catchup_bars(
                                        cutoff_ms,
                                        post_subscribe_minute_open_ms,
                                    );
                                    if tail_bars > 0 {
                                        match fetch_all_warmup_bars(
                                            rest_url.clone(),
                                            category,
                                            symbols.clone(),
                                            tail_bars,
                                        )
                                        .await
                                        {
                                            Ok(catchup_bars) => {
                                                let gen = mux.current_generation();
                                                let mut emitted_catchup = 0usize;
                                                for bar in catchup_bars {
                                                    let Some(bar) = filter_dedup_kline_bar(
                                                        &mut last_emitted_kline_open_us,
                                                        bar,
                                                    ) else {
                                                        continue;
                                                    };
                                                    if mux
                                                        .send(
                                                            gen,
                                                            TrackedMarketEvent::from_snapshot_completion(
                                                                MarketEvent::Bar(bar),
                                                            ),
                                                        )
                                                        .await
                                                        .is_err()
                                                    {
                                                        return;
                                                    }
                                                    emitted_catchup += 1;
                                                }
                                                info!(
                                                    venue = %venue_id,
                                                    tail_bars,
                                                    emitted_catchup,
                                                    "Bybit REST tail catch-up bridged UTC minute boundary across warmup/WS handoff"
                                                );
                                            }
                                            Err(error) => {
                                                warn!(
                                                    venue = %venue_id,
                                                    %error,
                                                    "Bybit REST tail catch-up failed after WS subscribe"
                                                );
                                            }
                                        }
                                    }
                                }
                                pending_tail_catchup = false;
                            }
                            connected.store(true, Ordering::Release);
                            last_heartbeat.store(hft_core::now_micros(), Ordering::Release);
                            let live_since = tokio::time::Instant::now();
                            let mut last_update_ids = HashMap::new();
                            let mut symbol_cache = BybitSymbolCache::with_symbols(&symbols);
                            let mut initial_stream_established = false;
                            let mut gap_resubscribe_in_flight = false;
                            let mut next_resub_req_seq: u64 = 1;
                            let mut pending_gap_unsub: VecDeque<(
                                String,
                                String,
                                tokio::time::Instant,
                            )> = VecDeque::new();
                            let mut next_ping =
                                tokio::time::Instant::now() + std::time::Duration::from_secs(20);
                            let mut active_deadline = next_ping;
                            let mut deadline_armed = true;
                            let deadline_sleep = tokio::time::sleep_until(active_deadline);
                            tokio::pin!(deadline_sleep);
                            'socket: loop {
                                let desired_deadline = pending_gap_unsub
                                    .front()
                                    .map_or(next_ping, |(_, _, deadline)| {
                                        (*deadline).min(next_ping)
                                    });
                                if !deadline_armed || desired_deadline != active_deadline {
                                    active_deadline = desired_deadline;
                                    deadline_sleep.as_mut().reset(active_deadline);
                                    deadline_armed = true;
                                }
                                let frame = tokio::select! {
                                    biased;
                                    () = &mut shutdown => return,
                                    () = &mut deadline_sleep => {
                                        deadline_armed = false;
                                        None
                                    }
                                    msg = ws.receive_message_bytes() => Some(msg),
                                };
                                match frame {
                                    None => {
                                        let timed_out_unsub = pending_gap_unsub
                                            .front()
                                            .is_some_and(|(_, _, deadline)| {
                                                tokio::time::Instant::now() >= *deadline
                                            });
                                        if timed_out_unsub {
                                            if let Some((_, topic, _)) =
                                                pending_gap_unsub.pop_front()
                                            {
                                                warn!(
                                                    venue = %venue_id,
                                                    %topic,
                                                    "Bybit L2 gap unsubscribe ack timed out; reconnecting for fresh snapshot"
                                                );
                                                invalidation_reason = format!(
                                                    "Bybit L2 gap unsubscribe ack timed out for {topic}; reconnecting"
                                                );
                                            }
                                            break 'socket;
                                        }
                                        if let Err(error) =
                                            ws.send_message(r#"{"op":"ping"}"#).await
                                        {
                                            error!("Bybit heartbeat failed: {}", error);
                                            invalidation_reason =
                                                "Bybit heartbeat failed".to_string();
                                            invalidation_error =
                                                Some(HftError::Network(error.to_string()));
                                            break;
                                        }
                                        next_ping = tokio::time::Instant::now()
                                            + std::time::Duration::from_secs(20);
                                    }
                                    Some(Ok(Some((bytes, mut metrics)))) => {
                                        last_heartbeat.store(
                                            metrics
                                                .received_at_unix_us
                                                .unwrap_or_else(hft_core::now_micros),
                                            Ordering::Release,
                                        );
                                        match parse_received_ws_bytes_with_ack(
                                            bytes,
                                            &mut last_update_ids,
                                            &mut symbol_cache,
                                            fast_bbo_enabled,
                                            venue_id,
                                            metrics.received_at_unix_us,
                                        ) {
                                            Ok(parsed) => {
                                                metrics.mark_parsed();
                                                if !parsed.events.is_empty()
                                                    || parsed.control_ack.as_ref().is_some_and(
                                                        |ack| {
                                                            ack.success
                                                                && ack.op.as_deref()
                                                                    == Some("subscribe")
                                                        },
                                                    )
                                                {
                                                    initial_stream_established = true;
                                                }
                                                if let Some(ack) = parsed.control_ack {
                                                    if ack.success
                                                        && ack.op.as_deref() == Some("unsubscribe")
                                                    {
                                                        let matched_idx =
                                                            ack.req_id.as_deref().and_then(|rid| {
                                                                pending_gap_unsub.iter().position(
                                                                    |(pending_rid, _, _)| {
                                                                        pending_rid == rid
                                                                    },
                                                                )
                                                            });
                                                        let entry = match matched_idx {
                                                            Some(idx) => {
                                                                pending_gap_unsub.remove(idx)
                                                            }
                                                            None => pending_gap_unsub.pop_front(),
                                                        };
                                                        if let Some((_, resub_topic, _)) = entry {
                                                            let sub_req_id = format!(
                                                                "gap-sub-{next_resub_req_seq}"
                                                            );
                                                            next_resub_req_seq = next_resub_req_seq
                                                                .saturating_add(1);
                                                            let resub = serde_json::json!({
                                                                "op": "subscribe",
                                                                "req_id": sub_req_id,
                                                                "args": [&resub_topic],
                                                            });
                                                            if let Err(error) = ws
                                                                .send_message(&resub.to_string())
                                                                .await
                                                            {
                                                                invalidation_reason = format!(
                                                                    "Bybit L2 gap resubscribe failed for {resub_topic}"
                                                                );
                                                                invalidation_error =
                                                                    Some(HftError::Network(
                                                                        error.to_string(),
                                                                    ));
                                                                break 'socket;
                                                            }
                                                        }
                                                    } else if ack.success
                                                        && ack.op.as_deref() == Some("subscribe")
                                                        && pending_gap_unsub.is_empty()
                                                    {
                                                        gap_resubscribe_in_flight = false;
                                                    }
                                                }
                                                if attempts != 0
                                                    && !parsed.events.is_empty()
                                                    && live_since.elapsed()
                                                        >= std::time::Duration::from_secs(30)
                                                {
                                                    attempts = 0;
                                                }
                                                for event in parsed.events {
                                                    if !pending_gap_unsub.is_empty() {
                                                        if let MarketEvent::Snapshot(snap) = &event
                                                        {
                                                            let snap_topic = format!(
                                                                "orderbook.{levels}.{}",
                                                                snap.symbol.as_str()
                                                            );
                                                            pending_gap_unsub.retain(
                                                                |(_, t, _)| t != &snap_topic,
                                                            );
                                                            if pending_gap_unsub.is_empty() {
                                                                gap_resubscribe_in_flight = false;
                                                            }
                                                        }
                                                    }
                                                    let gap_resubscribe_topic = match &event {
                                                        MarketEvent::Disconnect {
                                                            symbol: Some(sym),
                                                            ..
                                                        } => Some(format!(
                                                            "orderbook.{levels}.{}",
                                                            sym.as_str()
                                                        )),
                                                        _ => None,
                                                    };
                                                    let event = match event {
                                                        MarketEvent::Bar(bar) => {
                                                            let Some(bar) = filter_dedup_kline_bar(
                                                                &mut last_emitted_kline_open_us,
                                                                bar,
                                                            ) else {
                                                                continue;
                                                            };
                                                            MarketEvent::Bar(bar)
                                                        }
                                                        other => other,
                                                    };
                                                    let mut tracker = LatencyTracker::from_userspace_websocket_message_delivery(
                                                        metrics.received_at_us,
                                                    );
                                                    tracker.record_stage_with_offset(
                                                        LatencyStage::WsReceive,
                                                        0,
                                                    );
                                                    tracker.record_stage_with_offset(
                                                        LatencyStage::Parsing,
                                                        metrics
                                                            .parsed_at_us
                                                            .saturating_sub(metrics.received_at_us),
                                                    );
                                                    match mux.try_send(
                                                        mux.current_generation(),
                                                        TrackedMarketEvent {
                                                            event,
                                                            tracker,
                                                            previous_sequence: None,
                                                        },
                                                    ) {
                                                        Ok(()) => {}
                                                        Err(StreamQueueError::Closed) => {
                                                            return;
                                                        }
                                                        Err(StreamQueueError::Full) => {
                                                            invalidation_reason = format!(
                                                                "Bybit event queue exceeded {capacity} events; rebuilding from snapshot"
                                                            );
                                                            invalidation_error =
                                                                Some(HftError::Network(
                                                                    invalidation_reason.clone(),
                                                                ));
                                                            break 'socket;
                                                        }
                                                    }
                                                    if let Some(resub_topic) = gap_resubscribe_topic
                                                    {
                                                        if !pending_gap_unsub
                                                            .iter()
                                                            .any(|(_, t, _)| t == &resub_topic)
                                                        {
                                                            warn!(
                                                                venue = %venue_id,
                                                                topic = %resub_topic,
                                                                "Bybit L2 sequence gap detected; unsubscribing before resubscribe for fresh snapshot"
                                                            );
                                                            let req_id = format!(
                                                                "gap-unsub-{next_resub_req_seq}"
                                                            );
                                                            next_resub_req_seq = next_resub_req_seq
                                                                .saturating_add(1);
                                                            let unsub = serde_json::json!({
                                                                "op": "unsubscribe",
                                                                "req_id": &req_id,
                                                                "args": [&resub_topic],
                                                            });
                                                            if let Err(error) = ws
                                                                .send_message(&unsub.to_string())
                                                                .await
                                                            {
                                                                invalidation_reason = format!(
                                                                    "Bybit L2 gap unsubscribe failed for {resub_topic}"
                                                                );
                                                                invalidation_error =
                                                                    Some(HftError::Network(
                                                                        error.to_string(),
                                                                    ));
                                                                break 'socket;
                                                            }
                                                            pending_gap_unsub.push_back((
                                                                req_id,
                                                                resub_topic,
                                                                tokio::time::Instant::now()
                                                                    + BYBIT_GAP_UNSUB_ACK_TIMEOUT,
                                                            ));
                                                            gap_resubscribe_in_flight = true;
                                                        }
                                                    }
                                                }
                                            }
                                            Err(error) => {
                                                let is_config_rejection =
                                                    matches!(&error, HftError::Config(_));
                                                let terminal = is_config_rejection
                                                    && !initial_stream_established
                                                    && !gap_resubscribe_in_flight;
                                                let reason = if terminal {
                                                    "Bybit subscription rejected"
                                                } else if is_config_rejection {
                                                    "Bybit resubscription rejected; reconnecting for fresh snapshot"
                                                } else {
                                                    "Bybit market frame rejected; rebuilding from snapshot"
                                                }
                                                .to_string();
                                                if terminal {
                                                    mux.invalidate(reason, Some(error), true).await;
                                                    return;
                                                }
                                                warn!(
                                                    venue = %venue_id,
                                                    %error,
                                                    "Recoverable Bybit WS error; reconnecting for fresh snapshot"
                                                );
                                                invalidation_reason = reason;
                                                invalidation_error = Some(error);
                                                break 'socket;
                                            }
                                        }
                                    }
                                    Some(Ok(None)) => {
                                        warn!("Bybit WS disconnected");
                                        break;
                                    }
                                    Some(Err(error)) => {
                                        error!("Bybit WS error: {}", error);
                                        invalidation_error =
                                            Some(HftError::Network(error.to_string()));
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    Err(error) => {
                        error!("Bybit connect error: {}", error);
                        invalidation_reason =
                            "Bybit public WebSocket connection failed".to_string();
                        invalidation_error = Some(HftError::Network(error.to_string()));
                    }
                }
                connected.store(false, Ordering::Release);
                mux.invalidate(invalidation_reason, invalidation_error, false)
                    .await;
                if mux.is_closed() {
                    return;
                }
                attempts = attempts.saturating_add(1);
                let delay = adapters_common::calculate_exponential_backoff(
                    attempts,
                    adapters_common::ws_helpers::constants::DEFAULT_BASE_DELAY_MS,
                );
                tokio::select! {
                    biased;
                    () = &mut shutdown => return,
                    () = tokio::time::sleep(delay) => {}
                }
            }
        });

        Ok(())
    }
}

#[async_trait]
impl MarketStream for BybitMarketStream {
    fn trade_stream_mode(&self) -> TradeStreamMode {
        if self.subscribe_kline_1m {
            TradeStreamMode::None
        } else {
            TradeStreamMode::Raw
        }
    }

    fn supports_direct_ingestion(&self) -> bool {
        true
    }

    async fn start_direct_ingestion(
        &self,
        symbols: Vec<Symbol>,
        sink: Box<dyn ports::TrackedMarketEventSink>,
    ) -> HftResult<()> {
        let venue_id = self.category.venue_id();
        self.spawn_stream_task(
            symbols,
            BybitEventDispatch::Direct {
                sink,
                generation: 1,
                venue_id,
            },
        )
    }

    async fn subscribe(&self, symbols: Vec<Symbol>) -> HftResult<BoxStream<MarketEvent>> {
        let stream = self.subscribe_tracked(symbols).await?;
        Ok(Box::pin(
            stream.map(|result| result.map(|tracked| tracked.event)),
        ))
    }

    async fn subscribe_tracked(
        &self,
        symbols: Vec<Symbol>,
    ) -> HftResult<BoxStream<TrackedMarketEvent>> {
        let capacity = std::env::var("BYBIT_EVENT_QUEUE_CAPACITY")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|capacity| *capacity > 1)
            .unwrap_or(DEFAULT_EVENT_QUEUE_CAPACITY);
        let venue_id = self.category.venue_id();
        let (mux, output_stream) = BybitGenerationStream::channel(capacity, venue_id);
        self.spawn_stream_task(symbols, BybitEventDispatch::Mux(mux))?;
        Ok(output_stream)
    }

    async fn health(&self) -> ConnectionHealth {
        ConnectionHealth {
            connected: self.connected.load(Ordering::Acquire),
            latency_ms: None,
            last_heartbeat: self.last_heartbeat.load(Ordering::Acquire),
        }
    }

    async fn connect(&mut self) -> HftResult<()> {
        self.connected.store(false, Ordering::Release);
        Ok(())
    }
    async fn disconnect(&mut self) -> HftResult<()> {
        self.connected.store(false, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use ports::MarketStream;
    use std::str::FromStr;
    use std::sync::{Mutex, OnceLock};

    static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
    }

    // Category tests
    #[test]
    fn test_category_default_is_spot() {
        let _guard = env_guard();
        // Clear any env var that might affect the test
        std::env::remove_var("BYBIT_CATEGORY");
        let category = Category::from_env();
        assert_eq!(category, Category::Spot);
    }

    #[test]
    fn test_category_linear_from_env() {
        let _guard = env_guard();
        std::env::set_var("BYBIT_CATEGORY", "linear");
        let category = Category::from_env();
        assert_eq!(category, Category::Linear);
        std::env::remove_var("BYBIT_CATEGORY");
    }

    #[test]
    fn test_category_usdt_maps_to_linear() {
        let _guard = env_guard();
        std::env::set_var("BYBIT_CATEGORY", "usdt");
        let category = Category::from_env();
        assert_eq!(category, Category::Linear);
        std::env::remove_var("BYBIT_CATEGORY");
    }

    #[test]
    fn test_category_perp_maps_to_linear() {
        let _guard = env_guard();
        std::env::set_var("BYBIT_CATEGORY", "perp");
        let category = Category::from_env();
        assert_eq!(category, Category::Linear);
        std::env::remove_var("BYBIT_CATEGORY");
    }

    #[test]
    fn test_category_unknown_defaults_to_spot() {
        let _guard = env_guard();
        std::env::set_var("BYBIT_CATEGORY", "unknown_value");
        let category = Category::from_env();
        assert_eq!(category, Category::Spot);
        std::env::remove_var("BYBIT_CATEGORY");
    }

    #[test]
    fn test_category_ws_base_spot() {
        let category = Category::Spot;
        assert_eq!(category.ws_base(), "wss://stream.bybit.com/v5/public/spot");
        assert_eq!(category.max_subscription_args(), 10);
    }

    #[test]
    fn test_category_ws_base_linear() {
        let category = Category::Linear;
        assert_eq!(
            category.ws_base(),
            "wss://stream.bybit.com/v5/public/linear"
        );
        assert_eq!(category.max_subscription_args(), 10);
        assert_eq!(category.venue_id(), VenueId::BYBIT_LINEAR);
    }

    #[test]
    fn test_category_clone() {
        let original = Category::Linear;
        let cloned = original;
        assert_eq!(cloned, Category::Linear);
    }

    #[test]
    fn test_category_debug() {
        let category = Category::Spot;
        let debug_str = format!("{:?}", category);
        assert!(debug_str.contains("Spot"));
    }

    // BybitMarketStream tests
    #[test]
    fn test_bybit_market_stream_new() {
        let stream = BybitMarketStream::new();
        // BybitMarketStream is a unit struct, just verify construction works
        let _ = stream;
    }

    #[test]
    fn test_bybit_market_stream_default() {
        let stream = BybitMarketStream::default();
        let _ = stream;
    }

    #[tokio::test]
    async fn test_health_check() {
        let stream = BybitMarketStream::new();
        let health = stream.health().await;

        assert!(!health.connected);
        assert!(health.latency_ms.is_none());
        assert_eq!(health.last_heartbeat, 0);
    }

    #[tokio::test]
    async fn test_connect() {
        let mut stream = BybitMarketStream::new();
        let result = stream.connect().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_disconnect() {
        let mut stream = BybitMarketStream::new();
        let result = stream.disconnect().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_subscribe_empty_symbols_fails() {
        let stream = BybitMarketStream::new();
        let result = stream.subscribe(vec![]).await;

        assert!(result.is_err());
        if let Err(e) = result {
            let error_msg = format!("{}", e);
            assert!(error_msg.contains("empty"));
        }
    }

    #[tokio::test]
    async fn unsupported_depth_fails_before_opening_a_connection() {
        let mut stream = BybitMarketStream::new();
        stream.depth_levels = 20;

        let result = stream.subscribe(vec![Symbol::new("BTCUSDT")]).await;
        assert!(matches!(result, Err(HftError::Config(message)) if message.contains("depth 20")));
    }

    // BybitWsMsg parsing tests
    #[test]
    fn test_parse_bybit_ws_msg_with_topic() {
        let json = r#"{"topic":"orderbook.50.BTCUSDT","type":"snapshot","data":{}}"#;
        let result: Result<BybitWsMsg, _> = serde_json::from_str(json);
        assert!(result.is_ok());
        let msg = result.unwrap();
        assert_eq!(msg.topic, Some("orderbook.50.BTCUSDT".to_string()));
        assert_eq!(msg.ty, Some("snapshot".to_string()));
    }

    #[test]
    fn test_parse_bybit_ws_msg_without_topic() {
        let json = r#"{"success":true,"ret_msg":"subscribe"}"#;
        let result: Result<BybitWsMsg, _> = serde_json::from_str(json);
        assert!(result.is_ok());
        let msg = result.unwrap();
        assert!(msg.topic.is_none());
    }

    #[test]
    fn failed_subscription_is_a_terminal_configuration_error() {
        let message: BybitWsMsg = serde_json::from_str(
            r#"{"success":false,"ret_msg":"Invalid symbol","op":"subscribe"}"#,
        )
        .unwrap();

        assert!(matches!(
            convert_message(message, &mut HashMap::new()),
            Err(HftError::Config(message)) if message.contains("Invalid symbol")
        ));
    }

    #[test]
    fn test_parse_json_function() {
        let json = r#"{"topic":"test","type":"delta"}"#;
        let result: HftResult<BybitWsMsg> = parse_json(json);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_json_invalid() {
        let json = "not valid json";
        let result: HftResult<BybitWsMsg> = parse_json(json);
        assert!(result.is_err());
    }

    #[tokio::test]
    #[ignore = "requires live Bybit public WebSocket"]
    async fn live_public_ws_delivers_snapshot_and_incremental_depth() {
        let stream = BybitMarketStream::new();
        let mut events = stream
            .subscribe(vec![Symbol::new("BTCUSDT")])
            .await
            .expect("public subscription");

        let (saw_quote, saw_snapshot, saw_update, saw_trade) =
            tokio::time::timeout(std::time::Duration::from_secs(15), async move {
                let mut saw_quote = false;
                let mut saw_snapshot = false;
                let mut saw_update = false;
                let mut saw_trade = false;
                while let Some(event) = events.next().await {
                    match event.expect("valid public event") {
                        MarketEvent::Quote(_) => saw_quote = true,
                        MarketEvent::Snapshot(_) => saw_snapshot = true,
                        MarketEvent::Update(_) => saw_update = true,
                        MarketEvent::Trade(_) => saw_trade = true,
                        _ => {}
                    }
                    if saw_quote && saw_snapshot && saw_update && saw_trade {
                        break;
                    }
                }
                (saw_quote, saw_snapshot, saw_update, saw_trade)
            })
            .await
            .expect("Bybit public feed timeout");

        assert!(saw_quote, "expected 10 ms WebSocket L1 quote");
        assert!(saw_snapshot, "expected WebSocket L50 snapshot");
        assert!(saw_update, "expected incremental L50 update");
        assert!(saw_trade, "expected real-time public trade");
    }

    #[test]
    fn snapshot_then_delta_remain_incremental_events() {
        let mut last_update_ids = HashMap::new();
        let snapshot: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"snapshot","ts":1000,"data":{"s":"BTCUSDT","b":[["100","2"]],"a":[["101","3"]],"u":10,"seq":20,"cts":999}}"#,
        )
        .unwrap();
        let events = convert_message(snapshot, &mut last_update_ids).unwrap();
        assert!(matches!(events.as_slice(), [MarketEvent::Snapshot(_)]));

        let delta: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1001,"data":{"s":"BTCUSDT","b":[["100","0"],["100.5","4"]],"a":[],"u":11,"seq":21,"cts":1000}}"#,
        )
        .unwrap();
        let events = convert_message(delta, &mut last_update_ids).unwrap();
        assert!(matches!(events.as_slice(), [MarketEvent::Update(_)]));
    }

    #[test]
    fn received_frames_preserve_wall_receipt_on_all_normalized_market_events() {
        let frames = [
            r#"{"topic":"orderbook.50.BTCUSDT","type":"snapshot","ts":1000,"data":{"s":"BTCUSDT","b":[["100","2"]],"a":[["101","3"]],"u":10,"seq":20,"cts":999}}"#,
            r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1001,"data":{"s":"BTCUSDT","b":[["100","4"]],"a":[],"u":11,"seq":21,"cts":1000}}"#,
            r#"{"topic":"orderbook.1.BTCUSDT","type":"snapshot","ts":1001,"data":{"s":"BTCUSDT","b":[["100","2"]],"a":[["101","3"]],"u":12,"seq":22,"cts":1000}}"#,
            r#"{"topic":"publicTrade.BTCUSDT","type":"snapshot","ts":1000,"data":[{"T":1000,"s":"BTCUSDT","S":"Buy","v":"0.25","p":"100.5","i":"trade-1"}]}"#,
        ];
        let mut ids = HashMap::new();
        for frame in frames {
            let baseline = convert_message_with_fast_bbo(
                serde_json::from_str(frame).unwrap(),
                &mut ids.clone(),
                true,
            )
            .unwrap();
            let received = convert_received_message(
                serde_json::from_str(frame).unwrap(),
                &mut ids,
                true,
                VenueId::BYBIT,
                Some(1_001_777),
            )
            .unwrap();
            assert_eq!(received.len(), 1);
            assert_eq!(
                received[0].ordering_timestamp_us(),
                baseline[0].ordering_timestamp_us()
            );
            assert_eq!(
                received[0]
                    .timestamps()
                    .unwrap()
                    .local_receive
                    .map(|time| time.as_micros()),
                Some(1_001_777)
            );
        }
        let unavailable = convert_received_message(
            serde_json::from_str(frames[0]).unwrap(),
            &mut HashMap::new(),
            true,
            VenueId::BYBIT,
            None,
        )
        .unwrap();
        assert_eq!(unavailable[0].timestamps().unwrap().local_receive, None);
    }

    #[test]
    fn l2_contiguous_deltas_emit_first_sequence_and_advance() {
        let mut last_update_ids = HashMap::new();
        let snapshot: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"snapshot","ts":1000,"data":{"s":"BTCUSDT","b":[["100","2"]],"a":[["101","3"]],"u":10,"seq":200}}"#,
        )
        .unwrap();
        let events = convert_message(snapshot, &mut last_update_ids).unwrap();
        let [MarketEvent::Snapshot(snap)] = events.as_slice() else {
            panic!("expected snapshot");
        };
        assert_eq!(snap.sequence, 200);

        let delta11: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1001,"data":{"s":"BTCUSDT","b":[["100","4"]],"a":[],"u":11,"seq":205}}"#,
        )
        .unwrap();
        let events = convert_message(delta11, &mut last_update_ids).unwrap();
        let [MarketEvent::Update(u11)] = events.as_slice() else {
            panic!("expected contiguous delta 11");
        };
        assert_eq!(u11.first_sequence, Some(201));
        assert_eq!(u11.sequence, 205);

        let delta12: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1002,"data":{"s":"BTCUSDT","b":[["100","5"]],"a":[],"u":12,"seq":210}}"#,
        )
        .unwrap();
        let events = convert_message(delta12, &mut last_update_ids).unwrap();
        let [MarketEvent::Update(u12)] = events.as_slice() else {
            panic!("expected contiguous delta 12");
        };
        assert_eq!(u12.first_sequence, Some(206));
        assert_eq!(u12.sequence, 210);
        assert_eq!(
            last_update_ids.get("orderbook.50.BTCUSDT"),
            Some(&BybitL2TopicSequence {
                update_id: 12,
                cross_sequence: 210,
            })
        );
    }

    #[test]
    fn l2_duplicate_and_stale_deltas_drop_cleanly_without_disconnect() {
        let mut last_update_ids = HashMap::new();
        // Unseeded delta before snapshot must be dropped cleanly.
        let unseeded: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":999,"data":{"s":"BTCUSDT","b":[["100","1"]],"a":[],"u":9}}"#,
        )
        .unwrap();
        assert!(convert_message(unseeded, &mut last_update_ids)
            .unwrap()
            .is_empty());

        let snapshot: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"snapshot","ts":1000,"data":{"s":"BTCUSDT","b":[["100","2"]],"a":[["101","3"]],"u":10}}"#,
        )
        .unwrap();
        convert_message(snapshot, &mut last_update_ids).unwrap();

        let delta11: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1001,"data":{"s":"BTCUSDT","b":[["100","3"]],"a":[],"u":11}}"#,
        )
        .unwrap();
        assert_eq!(
            convert_message(delta11, &mut last_update_ids)
                .unwrap()
                .len(),
            1
        );

        for stale_u in [10u64, 11u64] {
            let msg: BybitWsMsg = serde_json::from_str(&format!(
                r#"{{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1002,"data":{{"s":"BTCUSDT","b":[["100","4"]],"a":[],"u":{stale_u}}}}}"#
            ))
            .unwrap();
            assert!(
                convert_message(msg, &mut last_update_ids)
                    .unwrap()
                    .is_empty(),
                "stale/duplicate delta u={stale_u} must drop cleanly"
            );
        }
        assert_eq!(
            last_update_ids
                .get("orderbook.50.BTCUSDT")
                .map(|s| s.update_id),
            Some(11)
        );
    }

    #[test]
    fn l2_sequence_gap_emits_disconnect_and_clears_seeded_state() {
        let mut last_update_ids = HashMap::new();
        let snapshot: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"snapshot","ts":1000,"data":{"s":"BTCUSDT","b":[["100","2"]],"a":[["101","3"]],"u":10}}"#,
        )
        .unwrap();
        convert_message(snapshot, &mut last_update_ids).unwrap();

        let gap: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1001,"data":{"s":"BTCUSDT","b":[["100","4"]],"a":[],"u":12}}"#,
        )
        .unwrap();
        let events = convert_message(gap, &mut last_update_ids).unwrap();
        let [MarketEvent::Disconnect {
            reason,
            source_venue,
            symbol,
            ..
        }] = events.as_slice()
        else {
            panic!("expected MarketEvent::Disconnect on sequence gap, got {events:?}");
        };
        assert_eq!(*source_venue, Some(VenueId::BYBIT));
        assert_eq!(*symbol, Some(Symbol::new("BTCUSDT")));
        assert!(reason.contains("BTCUSDT"), "reason={reason}");
        assert!(reason.contains("expected u=11"), "reason={reason}");
        assert!(reason.contains("received u=12"), "reason={reason}");
        assert!(
            !last_update_ids.contains_key("orderbook.50.BTCUSDT"),
            "seeded state must be cleared on gap"
        );

        // Subsequent deltas must be dropped until a fresh snapshot re-seeds the book.
        let follow_up: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1002,"data":{"s":"BTCUSDT","b":[["100","5"]],"a":[],"u":13}}"#,
        )
        .unwrap();
        assert!(convert_message(follow_up, &mut last_update_ids)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn l2_server_restart_u_eq_1_reseeds_cleanly() {
        let mut last_update_ids = HashMap::new();
        let snapshot10: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"snapshot","ts":1000,"data":{"s":"BTCUSDT","b":[["100","2"]],"a":[["101","3"]],"u":10}}"#,
        )
        .unwrap();
        convert_message(snapshot10, &mut last_update_ids).unwrap();

        // Bybit v5 server restart sends u == 1 snapshot semantics.
        let restart: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1001,"data":{"s":"BTCUSDT","b":[["100","2"]],"a":[["101","3"]],"u":1}}"#,
        )
        .unwrap();
        let events = convert_message(restart, &mut last_update_ids).unwrap();
        let [MarketEvent::Snapshot(snap)] = events.as_slice() else {
            panic!("expected u==1 to re-seed as MarketEvent::Snapshot");
        };
        assert_eq!(snap.sequence, 1);
        assert_eq!(
            last_update_ids
                .get("orderbook.50.BTCUSDT")
                .map(|s| s.update_id),
            Some(1)
        );

        let delta2: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1002,"data":{"s":"BTCUSDT","b":[["100","6"]],"a":[],"u":2}}"#,
        )
        .unwrap();
        let events = convert_message(delta2, &mut last_update_ids).unwrap();
        let [MarketEvent::Update(u2)] = events.as_slice() else {
            panic!("expected contiguous delta u=2 after restart reseed");
        };
        assert_eq!(u2.first_sequence, Some(2));
        assert_eq!(u2.sequence, 2);
    }

    #[test]
    fn l1_snapshot_is_a_realtime_quote_alongside_l50_depth() {
        let mut last_update_ids = HashMap::new();
        let message: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.1.BTCUSDT","type":"snapshot","ts":1000,"data":{"s":"BTCUSDT","b":[["100","2"]],"a":[["101","3"]],"u":10,"seq":20,"cts":999}}"#,
        )
        .unwrap();

        let events = convert_message_with_fast_bbo(message, &mut last_update_ids, true).unwrap();
        let [MarketEvent::Quote(quote)] = events.as_slice() else {
            panic!("expected realtime top-of-book quote");
        };
        assert_eq!(quote.bid.price, Price::from_str("100").unwrap());
        assert_eq!(quote.ask.quantity, Quantity::from_str("3").unwrap());
        assert_eq!(quote.sequence, 20);
        assert!(last_update_ids.is_empty());
    }

    #[tokio::test]
    async fn invalidation_preempts_and_discards_queued_old_generation() {
        let generation = Arc::new(AtomicU64::new(1));
        let (data_tx, data_rx) = mpsc::channel(2);
        let (control_tx, control_rx) = tokio::sync::watch::channel(None);
        let old = MarketEvent::Trade(Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: 1,
            price: Price::from_str("100").unwrap(),
            quantity: Quantity::from_str("1").unwrap(),
            side: hft_core::Side::Buy,
            trade_id: "old".to_string(),
            source_venue: Some(VenueId::BYBIT),
            timestamps: Default::default(),
            aggregate: None,
        });
        data_tx
            .try_send(QueuedMarketEvent {
                generation: 1,
                event: TrackedMarketEvent::new(old),
            })
            .unwrap();
        publish_invalidation(
            &generation,
            &control_tx,
            "bounded queue overflow".to_string(),
            None,
            false,
        );
        let fresh = MarketEvent::Trade(Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: 2,
            price: Price::from_str("101").unwrap(),
            quantity: Quantity::from_str("1").unwrap(),
            side: hft_core::Side::Buy,
            trade_id: "fresh".to_string(),
            source_venue: Some(VenueId::BYBIT),
            timestamps: Default::default(),
            aggregate: None,
        });
        data_tx
            .try_send(QueuedMarketEvent {
                generation: 2,
                event: TrackedMarketEvent::new(fresh),
            })
            .unwrap();
        drop(data_tx);
        drop(control_tx);

        let mut stream = multiplex_market_events(data_rx, control_rx, generation, VenueId::BYBIT);
        assert!(matches!(
            stream.next().await,
            Some(Ok(TrackedMarketEvent {
                event: MarketEvent::Disconnect { .. },
                ..
            }))
        ));
        let Some(Ok(TrackedMarketEvent {
            event: MarketEvent::Trade(trade),
            ..
        })) = stream.next().await
        else {
            panic!("expected fresh generation after invalidation");
        };
        assert_eq!(trade.trade_id, "fresh");
    }

    #[test]
    fn public_trade_uses_v_as_quantity() {
        let mut last_update_ids = HashMap::new();
        let message: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"publicTrade.BTCUSDT","type":"snapshot","ts":1000,"data":[{"T":1000,"s":"BTCUSDT","S":"Buy","v":"0.25","p":"100.5","i":"trade-1"}]}"#,
        )
        .unwrap();
        let events = convert_message(message, &mut last_update_ids).unwrap();
        let MarketEvent::Trade(trade) = &events[0] else {
            panic!("expected trade event");
        };
        assert_eq!(trade.quantity, Quantity::from_str("0.25").unwrap());
    }

    #[test]
    fn subscribe_chunks_36_symbols_3_topics_into_11_frames_of_max_10() {
        let symbols: Vec<Symbol> = (0..36)
            .map(|i| Symbol::new(format!("SYM{i}USDT")))
            .collect();
        let chunks = build_subscribe_chunks(
            &symbols,
            1,
            true,
            false,
            BybitCategory::Linear.max_subscription_args(),
        );
        assert_eq!(chunks.len(), 11);
        for chunk in &chunks[..10] {
            assert_eq!(chunk.len(), 10);
        }
        assert_eq!(chunks[10].len(), 8);
        let total_args: usize = chunks.iter().map(Vec::len).sum();
        assert_eq!(total_args, 108);
        assert!(chunks
            .iter()
            .flatten()
            .all(|arg| !arg.starts_with("orderbook.50.")));
        assert!(chunks.iter().flatten().any(|arg| arg == "kline.1.SYM0USDT"));
        assert!(chunks
            .iter()
            .flatten()
            .any(|arg| arg == "orderbook.1.SYM0USDT"));
        assert!(chunks
            .iter()
            .flatten()
            .any(|arg| arg == "publicTrade.SYM0USDT"));
        assert!(chunks
            .iter()
            .flatten()
            .all(|arg| !arg.starts_with("allLiquidation.")));
    }

    #[test]
    fn all_liquidation_ws_normalizes_bybit_side_inversion_and_chunks() {
        let mut last_update_ids = HashMap::new();
        let mut raw_long = br#"{"topic":"allLiquidation.XPLUSDT","type":"snapshot","ts":1797192274662,"data":[{"T":1797192274549,"s":"XPLUSDT","S":"Buy","v":"181596","p":"0.02627"}]}"#.to_vec();
        let long_events = parse_received_ws_frame(
            &mut raw_long,
            &mut last_update_ids,
            false,
            VenueId::BYBIT_LINEAR,
            Some(1_797_192_274_666_000),
        )
        .unwrap();
        assert_eq!(long_events.len(), 1);
        let MarketEvent::Liquidation(long_liq) = &long_events[0] else {
            panic!("expected MarketEvent::Liquidation");
        };
        assert_eq!(long_liq.symbol.as_str(), "XPLUSDT");
        assert_eq!(long_liq.raw_side, hft_core::Side::Buy);
        assert!(long_liq.is_long_liquidation);
        assert_eq!(long_liq.source_venue, Some(VenueId::BYBIT_LINEAR));
        assert_eq!(long_liq.timestamp, 1_797_192_274_549_000);
        assert_eq!(
            long_liq.timestamps.local_receive.map(|t| t.as_micros()),
            Some(1_797_192_274_666_000)
        );

        let mut raw_short = br#"{"topic":"allLiquidation.XPLUSDT","type":"snapshot","ts":1797192166662,"data":[{"T":1797192166319,"s":"XPLUSDT","S":"Sell","v":"88740","p":"0.02694"}]}"#.to_vec();
        let short_events = parse_received_ws_frame(
            &mut raw_short,
            &mut last_update_ids,
            false,
            VenueId::BYBIT_LINEAR,
            Some(1_797_192_166_666_000),
        )
        .unwrap();
        assert_eq!(short_events.len(), 1);
        let MarketEvent::Liquidation(short_liq) = &short_events[0] else {
            panic!("expected MarketEvent::Liquidation");
        };
        assert_eq!(short_liq.raw_side, hft_core::Side::Sell);
        assert!(!short_liq.is_long_liquidation);

        let chunks = build_subscribe_chunks(&[Symbol::new("BTCUSDT")], 1, true, true, 10);
        assert!(chunks
            .iter()
            .flatten()
            .any(|arg| arg == "allLiquidation.BTCUSDT"));
    }

    #[test]
    fn tickers_ws_emits_open_interest_mark_and_index_on_snapshot_and_partial_delta() {
        let mut last_update_ids = HashMap::new();
        let snap: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"tickers.BTCUSDT","type":"snapshot","ts":1765152030000,"data":{"symbol":"BTCUSDT","openInterestValue":"51234567.89","markPrice":"100005.5","indexPrice":"100000.0"}}"#,
        )
        .unwrap();
        let events =
            convert_message_with_options(snap, &mut last_update_ids, false, VenueId::BYBIT_LINEAR)
                .unwrap();
        assert_eq!(events.len(), 1);
        let MarketEvent::TickerMeta(meta) = &events[0] else {
            panic!("expected MarketEvent::TickerMeta");
        };
        assert_eq!(meta.symbol.as_str(), "BTCUSDT");
        assert_eq!(meta.source_venue, Some(VenueId::BYBIT_LINEAR));
        assert_eq!(meta.timestamp, 1_765_152_030_000_000);
        assert!((meta.open_interest_usd.unwrap() - 51_234_567.89).abs() < 1e-6);
        assert_eq!(meta.mark_price, Some(Price(Decimal::new(1000055, 1))));
        assert_eq!(meta.index_price, Some(Price(Decimal::from(100000))));

        let delta: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"tickers.BTCUSDT","type":"delta","ts":1765152031000,"data":{"symbol":"BTCUSDT","markPrice":"100010.0"}}"#,
        )
        .unwrap();
        let delta_events =
            convert_message_with_options(delta, &mut last_update_ids, false, VenueId::BYBIT_LINEAR)
                .unwrap();
        assert_eq!(delta_events.len(), 1);
        let MarketEvent::TickerMeta(dmeta) = &delta_events[0] else {
            panic!("expected MarketEvent::TickerMeta");
        };
        assert_eq!(dmeta.open_interest_usd, None);
        assert_eq!(dmeta.mark_price, Some(Price(Decimal::from(100010))));
        assert_eq!(dmeta.index_price, None);

        let chunks =
            build_subscribe_chunks_with_tickers(&[Symbol::new("BTCUSDT")], 1, true, true, true, 10);
        assert!(chunks.iter().flatten().any(|arg| arg == "tickers.BTCUSDT"));
    }

    #[test]
    fn kline_1m_ws_ignores_unconfirmed_and_emits_confirmed_with_turnover_and_linear_venue() {
        let mut last_update_ids = HashMap::new();
        let unconfirmed: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"kline.1.BTCUSDT","type":"snapshot","ts":1765152030000,"data":[{"start":1765152000000,"end":1765152059999,"interval":"1","open":"100.0","close":"100.5","high":"101.0","low":"99.5","volume":"12.5","turnover":"1256.25","confirm":false,"timestamp":1765152030000}]}"#,
        )
        .unwrap();
        let ignored = convert_message_with_options(
            unconfirmed,
            &mut last_update_ids,
            false,
            VenueId::BYBIT_LINEAR,
        )
        .unwrap();
        assert!(ignored.is_empty());

        let confirmed: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"kline.1.BTCUSDT","type":"snapshot","ts":1765152060010,"data":[{"start":1765152000000,"end":1765152059999,"interval":"1","open":"100.0","close":"100.5","high":"101.0","low":"99.5","volume":"12.5","turnover":"1256.25","confirm":true,"timestamp":1765152060000}]}"#,
        )
        .unwrap();
        let events = convert_message_with_options(
            confirmed,
            &mut last_update_ids,
            false,
            VenueId::BYBIT_LINEAR,
        )
        .unwrap();
        let [MarketEvent::Bar(bar)] = events.as_slice() else {
            panic!("expected confirmed bar event");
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
        assert_eq!(bar.source_venue, Some(VenueId::BYBIT_LINEAR));
    }

    #[test]
    fn rest_kline_parser_skips_unconfirmed_minute_and_paginates_chronologically() {
        let sym = Symbol::new("ETHUSDT");
        let cur_min_ms: u64 = 1_765_152_120_000;
        let page1 = r#"{
            "retCode": 0,
            "retMsg": "OK",
            "result": {
                "list": [
                    ["1765152120000","202.0","203.0","201.0","202.5","10.0","2025.0"],
                    ["1765152060000","201.0","202.0","200.0","202.0","20.0","4030.0"],
                    ["1765152000000","200.0","201.0","199.0","201.0","30.0","6015.0"]
                ]
            }
        }"#;
        let parsed1 =
            parse_rest_kline_page(&sym, VenueId::BYBIT_LINEAR, page1, cur_min_ms).unwrap();
        assert_eq!(
            parsed1.len(),
            2,
            "unconfirmed current minute must be skipped"
        );

        let earliest_ms = parsed1.iter().map(|b| b.open_time / 1000).min();
        assert_eq!(
            plan_rest_kline_pagination_end_ms(earliest_ms),
            Some(1_765_151_999_999)
        );

        let page2 = r#"{
            "retCode": 0,
            "retMsg": "OK",
            "result": {
                "list": [
                    ["1765152000000","200.0","201.0","199.0","201.0","30.0","6015.0"],
                    ["1765151940000","199.0","200.0","198.0","200.0","40.0","7980.0"]
                ]
            }
        }"#;
        let parsed2 =
            parse_rest_kline_page(&sym, VenueId::BYBIT_LINEAR, page2, cur_min_ms).unwrap();

        let mut combined = parsed1;
        combined.extend(parsed2);
        let merged = merge_and_dedup_warmup_bars(combined, 1500);
        assert_eq!(
            merged.len(),
            3,
            "duplicate boundary bar must be deduplicated"
        );
        assert_eq!(merged[0].open_time, 1_765_151_940_000_000);
        assert_eq!(merged[1].open_time, 1_765_152_000_000_000);
        assert_eq!(merged[2].open_time, 1_765_152_060_000_000);
        assert_eq!(
            merged[0].quote_volume,
            Some(Decimal::from_str("7980.0").unwrap())
        );
        assert_eq!(merged[0].source_venue, Some(VenueId::BYBIT_LINEAR));

        let stream = BybitMarketStream::new().with_linear().with_kline_1m(true);
        assert_eq!(stream.trade_stream_mode(), TradeStreamMode::None);
    }

    #[test]
    fn tail_catchup_bridges_utc_minute_boundary_and_deduplicates_bars() {
        let m0 = 1_765_152_000_000u64;
        assert_eq!(plan_tail_catchup_bars(m0, m0), 0);
        assert_eq!(plan_tail_catchup_bars(m0, m0 + MINUTE_MS), 2);
        assert_eq!(plan_tail_catchup_bars(m0, m0 + 3 * MINUTE_MS), 4);
        assert_eq!(plan_tail_catchup_bars(m0, m0 + 200 * MINUTE_MS), 60);

        let make_bar = |sym: &str, open_ms: u64| AggregatedBar {
            symbol: Symbol::new(sym),
            interval_ms: MINUTE_MS,
            open_time: open_ms * 1000,
            close_time: (open_ms + MINUTE_MS) * 1000,
            open: Price(Decimal::from(100)),
            high: Price(Decimal::from(101)),
            low: Price(Decimal::from(99)),
            close: Price(Decimal::from(100)),
            volume: Quantity(Decimal::from(10)),
            quote_volume: Some(Decimal::from(1000)),
            trade_count: 0,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
        };

        let mut seen = HashMap::new();
        // Warmup emits m0 for BTCUSDT and ETHUSDT.
        assert!(filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0)).is_some());
        assert!(filter_dedup_kline_bar(&mut seen, make_bar("ETHUSDT", m0)).is_some());
        // Tail catch-up overlaps m0 (deduped) and bridges m1 (forwarded!).
        assert!(filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0)).is_none());
        assert!(filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0 + MINUTE_MS)).is_some());
        // Live WS overlaps m1 (deduped) and forwards m2.
        assert!(filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0 + MINUTE_MS)).is_none());
        assert!(
            filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0 + 2 * MINUTE_MS)).is_some()
        );
        // ETHUSDT independent tracking still accepts m1.
        assert!(filter_dedup_kline_bar(&mut seen, make_bar("ETHUSDT", m0 + MINUTE_MS)).is_some());
    }

    #[test]
    fn l2_cross_sequence_aligns_with_l1_quote_while_enforcing_u_contiguity() {
        let mut last_update_ids = HashMap::new();
        let snap: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"snapshot","ts":1000,"data":{"s":"BTCUSDT","b":[["100","2"]],"a":[["101","3"]],"u":10,"seq":500000}}"#,
        )
        .unwrap();
        let snap_events = convert_message_with_fast_bbo(snap, &mut last_update_ids, true).unwrap();
        let [MarketEvent::Snapshot(snap)] = snap_events.as_slice() else {
            panic!("expected L2 snapshot");
        };
        assert_eq!(snap.sequence, 500_000);

        let quote: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.1.BTCUSDT","type":"snapshot","ts":1001,"data":{"s":"BTCUSDT","b":[["100","2"]],"a":[["101","3"]],"u":1,"seq":500000}}"#,
        )
        .unwrap();
        let quote_events =
            convert_message_with_fast_bbo(quote, &mut last_update_ids, true).unwrap();
        let [MarketEvent::Quote(quote)] = quote_events.as_slice() else {
            panic!("expected L1 quote");
        };
        assert_eq!(quote.sequence, 500_000);

        // L2 delta u=11 with seq=500_005 shares cross-sequence domain (> quote.sequence) so
        // quote_overlays evicts cleanly while u == prev + 1 is strictly enforced.
        let delta: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1002,"data":{"s":"BTCUSDT","b":[["105","2"]],"a":[["106","3"]],"u":11,"seq":500005}}"#,
        )
        .unwrap();
        let delta_events =
            convert_message_with_fast_bbo(delta, &mut last_update_ids, true).unwrap();
        let [MarketEvent::Update(upd)] = delta_events.as_slice() else {
            panic!("expected L2 delta");
        };
        assert_eq!(upd.first_sequence, Some(500_001));
        assert_eq!(upd.sequence, 500_005);
        assert!(upd.sequence > quote.sequence);

        // Forward u skip (u=13 after u=11) still trips Disconnect even with contiguous seq.
        let gap: BybitWsMsg = serde_json::from_str(
            r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1003,"data":{"s":"BTCUSDT","b":[["106","2"]],"a":[],"u":13,"seq":500006}}"#,
        )
        .unwrap();
        let events = convert_message_with_fast_bbo(gap, &mut last_update_ids, true).unwrap();
        assert!(matches!(
            events.as_slice(),
            [MarketEvent::Disconnect {
                symbol: Some(sym),
                ..
            }] if sym.as_str() == "BTCUSDT"
        ));
    }

    mod mock_rfc6455 {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        fn sha1_digest(input: &[u8]) -> [u8; 20] {
            let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
            let mut msg = input.to_vec();
            let bit_len = (input.len() as u64).wrapping_mul(8);
            msg.push(0x80);
            while (msg.len() % 64) != 56 {
                msg.push(0);
            }
            msg.extend_from_slice(&bit_len.to_be_bytes());
            for chunk in msg.as_chunks::<64>().0 {
                let mut w = [0u32; 80];
                for i in 0..16 {
                    w[i] = u32::from_be_bytes([
                        chunk[4 * i],
                        chunk[4 * i + 1],
                        chunk[4 * i + 2],
                        chunk[4 * i + 3],
                    ]);
                }
                for i in 16..80 {
                    w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
                }
                let [mut a, mut b, mut c, mut d, mut e] = h;
                for (i, &wi) in w.iter().enumerate() {
                    let (f, k) = match i {
                        0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                        20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                        40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                        _ => (b ^ c ^ d, 0xCA62C1D6u32),
                    };
                    let tmp = a
                        .rotate_left(5)
                        .wrapping_add(f)
                        .wrapping_add(e)
                        .wrapping_add(k)
                        .wrapping_add(wi);
                    e = d;
                    d = c;
                    c = b.rotate_left(30);
                    b = a;
                    a = tmp;
                }
                h[0] = h[0].wrapping_add(a);
                h[1] = h[1].wrapping_add(b);
                h[2] = h[2].wrapping_add(c);
                h[3] = h[3].wrapping_add(d);
                h[4] = h[4].wrapping_add(e);
            }
            let mut out = [0u8; 20];
            for (i, &word) in h.iter().enumerate() {
                out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
            }
            out
        }

        fn base64_encode(bytes: &[u8]) -> String {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for chunk in bytes.chunks(3) {
                let b0 = chunk[0] as u32;
                let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
                let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
                let triple = (b0 << 16) | (b1 << 8) | b2;
                out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
                out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
                out.push(if chunk.len() > 1 {
                    TABLE[((triple >> 6) & 0x3F) as usize] as char
                } else {
                    '='
                });
                out.push(if chunk.len() > 2 {
                    TABLE[(triple & 0x3F) as usize] as char
                } else {
                    '='
                });
            }
            out
        }

        pub(super) fn accept(stream: &mut TcpStream) {
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            while !buf.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).expect("read handshake");
                buf.push(byte[0]);
            }
            let req = String::from_utf8_lossy(&buf);
            let key = req
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_string())
                })
                .expect("Sec-WebSocket-Key");
            let accept_input = format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
            let accept = base64_encode(&sha1_digest(accept_input.as_bytes()));
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            stream.write_all(resp.as_bytes()).expect("write 101");
            stream.flush().expect("flush 101");
        }

        pub(super) fn read_text_frame(stream: &mut TcpStream) -> Option<String> {
            let mut hdr = [0u8; 2];
            if stream.read_exact(&mut hdr).is_err() {
                return None;
            }
            let opcode = hdr[0] & 0x0F;
            if opcode == 8 {
                return None;
            }
            let masked = (hdr[1] & 0x80) != 0;
            let mut len = (hdr[1] & 0x7F) as usize;
            if len == 126 {
                let mut ext = [0u8; 2];
                stream.read_exact(&mut ext).ok()?;
                len = u16::from_be_bytes(ext) as usize;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                stream.read_exact(&mut ext).ok()?;
                len = u64::from_be_bytes(ext) as usize;
            }
            let mut mask = [0u8; 4];
            if masked {
                stream.read_exact(&mut mask).ok()?;
            }
            let mut payload = vec![0u8; len];
            stream.read_exact(&mut payload).ok()?;
            if masked {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            String::from_utf8(payload).ok()
        }

        pub(super) fn write_text_frame(stream: &mut TcpStream, text: &str) {
            let payload = text.as_bytes();
            let mut frame = Vec::with_capacity(payload.len() + 10);
            frame.push(0x81);
            if payload.len() < 126 {
                frame.push(payload.len() as u8);
            } else {
                frame.push(126);
                frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            }
            frame.extend_from_slice(payload);
            stream.write_all(&frame).expect("write ws text");
            stream.flush().expect("flush ws text");
        }
    }

    #[tokio::test]
    async fn probe_1c_gap_resubscribe_awaits_unsub_ack_and_recovers_from_already_subscribed_race() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock ws");
        let addr = listener.local_addr().expect("local addr");

        let server = std::thread::spawn(move || {
            // Connection 1: initial subscribe -> Snap(u=10) -> Gap(u=12) -> verify ONLY unsubscribe
            // is sent first (not pipelined) -> ack unsub -> receive subscribe -> inject
            // {"success":false,"op":"subscribe","ret_msg":"Already subscribed"} race error!
            let (mut s1, _) = listener.accept().expect("accept conn 1");
            s1.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            mock_rfc6455::accept(&mut s1);
            let sub1 = mock_rfc6455::read_text_frame(&mut s1).expect("initial sub");
            assert!(sub1.contains("\"op\":\"subscribe\""), "sub1={sub1}");
            mock_rfc6455::write_text_frame(&mut s1, r#"{"success":true,"op":"subscribe"}"#);
            mock_rfc6455::write_text_frame(
                &mut s1,
                r#"{"topic":"orderbook.50.BTCUSDT","type":"snapshot","ts":1000,"data":{"s":"BTCUSDT","b":[["100","2"]],"a":[["101","3"]],"u":10,"seq":100}}"#,
            );
            mock_rfc6455::write_text_frame(
                &mut s1,
                r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":1001,"data":{"s":"BTCUSDT","b":[["100","4"]],"a":[],"u":12,"seq":105}}"#,
            );

            // Client must send unsubscribe first and wait for ack before sending subscribe.
            let unsub = mock_rfc6455::read_text_frame(&mut s1).expect("gap unsub");
            let unsub_val: serde_json::Value = serde_json::from_str(&unsub).unwrap();
            assert_eq!(unsub_val["op"], "unsubscribe");
            let req_id = unsub_val["req_id"].as_str().unwrap_or("");
            mock_rfc6455::write_text_frame(
                &mut s1,
                &format!(r#"{{"success":true,"op":"unsubscribe","req_id":"{req_id}"}}"#),
            );

            let resub = mock_rfc6455::read_text_frame(&mut s1).expect("gap resub");
            let resub_val: serde_json::Value = serde_json::from_str(&resub).unwrap();
            assert_eq!(resub_val["op"], "subscribe");

            // Simulate Bybit race rejection on post-gap resubscribe.
            mock_rfc6455::write_text_frame(
                &mut s1,
                r#"{"success":false,"op":"subscribe","ret_msg":"handler not found or Already subscribed"}"#,
            );
            drop(s1);

            // Connection 2: stream must reconnect cleanly (NOT terminate fatally!) and receive
            // fresh snapshot u=30 + contiguous delta u=31.
            let (mut s2, _) = listener.accept().expect("accept conn 2 after race");
            s2.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            mock_rfc6455::accept(&mut s2);
            let sub2 = mock_rfc6455::read_text_frame(&mut s2).expect("reconnect sub");
            assert!(sub2.contains("\"op\":\"subscribe\""), "sub2={sub2}");
            mock_rfc6455::write_text_frame(&mut s2, r#"{"success":true,"op":"subscribe"}"#);
            mock_rfc6455::write_text_frame(
                &mut s2,
                r#"{"topic":"orderbook.50.BTCUSDT","type":"snapshot","ts":2000,"data":{"s":"BTCUSDT","b":[["105","2"]],"a":[["106","3"]],"u":30,"seq":300}}"#,
            );
            mock_rfc6455::write_text_frame(
                &mut s2,
                r#"{"topic":"orderbook.50.BTCUSDT","type":"delta","ts":2001,"data":{"s":"BTCUSDT","b":[["105","5"]],"a":[],"u":31,"seq":305}}"#,
            );
            // Keep socket open briefly while test consumes events.
            std::thread::sleep(std::time::Duration::from_millis(300));
        });

        let stream = BybitMarketStream::new()
            .with_linear()
            .with_ws_url(format!("ws://{addr}"))
            .with_depth_levels(50);
        let mut rx = stream
            .subscribe(vec![Symbol::new("BTCUSDT")])
            .await
            .expect("subscribe");

        let mut saw_snap_100 = false;
        let mut saw_gap_disconnect = false;
        let mut saw_recovered_snap_300 = false;
        let mut saw_recovered_delta_305 = false;

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline && !saw_recovered_delta_305 {
            let item = tokio::time::timeout(std::time::Duration::from_secs(5), rx.next())
                .await
                .expect("stream must not stall");
            let Some(item) = item else {
                panic!(
                    "stream terminated fatally instead of reconnecting after Already subscribed"
                );
            };
            match item {
                Ok(MarketEvent::Snapshot(s)) if s.sequence == 100 => saw_snap_100 = true,
                Ok(MarketEvent::Disconnect {
                    symbol: Some(sym), ..
                }) if sym.as_str() == "BTCUSDT" => saw_gap_disconnect = true,
                Ok(MarketEvent::Snapshot(s)) if s.sequence == 300 => {
                    saw_recovered_snap_300 = true;
                }
                Ok(MarketEvent::Update(u)) if u.sequence == 305 => {
                    assert_eq!(u.first_sequence, Some(301));
                    saw_recovered_delta_305 = true;
                }
                Ok(_) | Err(_) => {}
            }
        }
        assert!(saw_snap_100, "must receive initial snapshot");
        assert!(saw_gap_disconnect, "must emit per-symbol gap Disconnect");
        assert!(
            saw_recovered_snap_300 && saw_recovered_delta_305,
            "must recover via reconnect and resume streaming fresh L2 snapshot + delta"
        );
        drop(rx);
        server.join().expect("mock ws server finished cleanly");
    }

    #[test]
    fn dirty_trades_are_filtered_and_dirty_book_levels_fail_closed() {
        let mut last_update_ids = HashMap::new();
        let mixed_trades = r#"{
            "topic": "publicTrade.BTCUSDT",
            "type": "snapshot",
            "ts": 1000,
            "data": [
                {"T": 1000, "s": "BTCUSDT", "S": "Buy", "v": "0.5", "p": "0", "i": "bad-zero-px"},
                {"T": 1001, "s": "BTCUSDT", "S": "Buy", "v": "0.5", "p": "-10.0", "i": "bad-neg-px"},
                {"T": 1002, "s": "BTCUSDT", "S": "Sell", "v": "0", "p": "100.5", "i": "bad-zero-qty"},
                {"T": 1003, "s": "BTCUSDT", "S": "Sell", "v": "-1.0", "p": "100.5", "i": "bad-neg-qty"},
                {"T": 1004, "s": "BTCUSDT", "S": "Buy", "v": "0.25", "p": "100.5", "i": "valid-1"}
            ]
        }"#;
        let msg: BybitWsMsg = parse_json(mixed_trades).unwrap();
        let events =
            convert_message_with_options(msg, &mut last_update_ids, false, VenueId::BYBIT_LINEAR)
                .expect("dirty prints should be filtered without failing the frame");
        assert_eq!(events.len(), 1);
        let MarketEvent::Trade(trade) = &events[0] else {
            panic!("expected valid trade event");
        };
        assert_eq!(trade.trade_id, "valid-1");
        assert_eq!(trade.price, Price::from_str("100.5").unwrap());
        assert_eq!(trade.quantity, Quantity::from_str("0.25").unwrap());

        let zero_price_book = r#"{
            "topic": "orderbook.50.BTCUSDT",
            "type": "snapshot",
            "ts": 1000,
            "data": {"s": "BTCUSDT", "b": [["0", "1.0"]], "a": [["101.0", "1.0"]], "u": 1, "seq": 10}
        }"#;
        let msg: BybitWsMsg = parse_json(zero_price_book).unwrap();
        assert!(
            convert_message_with_options(msg, &mut last_update_ids, false, VenueId::BYBIT_LINEAR)
                .is_err(),
            "zero-price book level must fail closed"
        );

        let neg_qty_book = r#"{
            "topic": "orderbook.50.BTCUSDT",
            "type": "snapshot",
            "ts": 1000,
            "data": {"s": "BTCUSDT", "b": [["100.0", "-1.0"]], "a": [["101.0", "1.0"]], "u": 1, "seq": 10}
        }"#;
        let msg: BybitWsMsg = parse_json(neg_qty_book).unwrap();
        assert!(
            convert_message_with_options(msg, &mut last_update_ids, false, VenueId::BYBIT_LINEAR)
                .is_err(),
            "negative-quantity book level must fail closed"
        );
    }
}
