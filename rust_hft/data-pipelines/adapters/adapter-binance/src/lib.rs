//! Binance 行情 adapter（實作 `ports::MarketStream`）
//! - 快照+增量/序號/checksum → 統一 MarketEvent
//! - WebSocket 實時流 + REST 快照初始化

#![forbid(unsafe_code)]

use async_trait::async_trait;
use bytes::BytesMut;
use futures::StreamExt;
pub use hft_core::{
    now_micros, ExchangeEventTimestamp, ExchangeTradeTimestamp, HftError, HftResult,
    InstrumentSpec, LatencyStage, LatencyTracker, LocalReceiveTimestamp, MarketDataTimestamps,
    Price, ProductType, Quantity, Side, Symbol, VenueId,
};
use integration::WsMessageMetrics;
pub use ports::{
    AggregateTradeMetadata, BookLevel, BookUpdate, BoxStream, ConnectionHealth, MarketEvent,
    MarketSnapshot, MarketStream, TrackedMarketEvent, Trade,
};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

mod converter;
mod message_types;
pub mod reference;
mod rest;
mod websocket;

// Re-export for benchmarks and external use
pub use converter::MessageConverter;
pub use message_types::{AggregateTradeEvent, BookTickerEvent, DepthSnapshot};
pub use reference::{
    BinanceReferenceError, HttpReferenceSource, ReferenceResult, ReferenceSource, TimedJson,
    BASIS_ENDPOINT as REFERENCE_BASIS_ENDPOINT,
    EXCHANGE_INFO_ENDPOINT as REFERENCE_EXCHANGE_INFO_ENDPOINT, OFFICIAL_SPOT_SOURCE_ORIGIN,
    OFFICIAL_USDM_SOURCE_ORIGIN, OPEN_INTEREST_ENDPOINT as REFERENCE_OPEN_INTEREST_ENDPOINT,
    PREMIUM_INDEX_ENDPOINT as REFERENCE_PREMIUM_INDEX_ENDPOINT,
    SERVER_TIME_ENDPOINT as REFERENCE_SERVER_TIME_ENDPOINT,
};
pub use rest::{
    filter_dedup_kline_bar, merge_and_dedup_warmup_bars, parse_rest_kline_page,
    parse_usdm_exchange_info_precisions, plan_rest_kline_pagination_end_ms, plan_tail_catchup_bars,
    BinanceRestClient, BinanceSymbolPrecision, BINANCE_SPOT_REST_KLINE_MAX_LIMIT,
    BINANCE_USDM_REST_KLINE_MAX_LIMIT,
};
pub use websocket::BinanceWebSocket;

const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 4096;
const DEFAULT_SYNC_BUFFER_CAPACITY: usize = 16_384;
const REST_SNAPSHOT_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

/// Public Binance market family used by collectors and instrument gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinanceMarketKind {
    Spot,
    UsdM,
}

/// Explicit trade-channel selection for one Binance market subscription.
///
/// Raw and aggregate prints represent overlapping fills. The default is raw
/// only so a generic `MarketStream` cannot silently double-count OHLCV. A
/// consumer that truly needs both channels must opt in and distinguish them
/// through `Trade::aggregate`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BinanceTradeStreams {
    None,
    #[default]
    Raw,
    Aggregate,
    Both,
}

impl BinanceMarketKind {
    #[must_use]
    pub const fn market_type(self) -> &'static str {
        match self {
            Self::Spot => "spot",
            Self::UsdM => "usd_m",
        }
    }

    #[must_use]
    pub const fn venue(self) -> hft_core::VenueId {
        match self {
            Self::Spot => hft_core::VenueId::BINANCE,
            Self::UsdM => hft_core::VenueId::BINANCE_FUTURES,
        }
    }

    #[must_use]
    pub fn stream(self) -> BinanceMarketStream {
        match self {
            Self::Spot => BinanceMarketStream::new(),
            Self::UsdM => BinanceMarketStream::new().with_usdm(),
        }
    }
}

impl std::str::FromStr for BinanceMarketKind {
    type Err = HftError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "spot" => Ok(Self::Spot),
            "usd_m" | "usdm" | "futures" | "perp" => Ok(Self::UsdM),
            other => Err(HftError::Config(format!(
                "unsupported Binance market type {other}; use spot or usd_m"
            ))),
        }
    }
}

#[derive(Debug)]
struct QueuedMarketEvent {
    generation: u64,
    event: TrackedMarketEvent,
}

struct ParsedTrackedMarketEvent {
    event: MarketEvent,
    tracker: LatencyTracker,
    previous_update_id: Option<u64>,
}

impl ParsedTrackedMarketEvent {
    fn into_tracked(self) -> TrackedMarketEvent {
        TrackedMarketEvent {
            event: self.event,
            tracker: self.tracker,
            previous_sequence: self.previous_update_id,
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

/// Bounded queue delivery error returned by [`BinanceGenerationStream`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamQueueError {
    Full,
    Closed,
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

fn try_queue_market_event(
    tx: &mpsc::Sender<QueuedMarketEvent>,
    generation: &AtomicU64,
    event: TrackedMarketEvent,
) -> Result<(), StreamQueueError> {
    match tx.try_send(QueuedMarketEvent {
        generation: generation.load(Ordering::Acquire),
        event,
    }) {
        Ok(()) => Ok(()),
        Err(mpsc::error::TrySendError::Full(_)) => Err(StreamQueueError::Full),
        Err(mpsc::error::TrySendError::Closed(_)) => Err(StreamQueueError::Closed),
    }
}

fn multiplex_market_events(
    mut data_rx: mpsc::Receiver<QueuedMarketEvent>,
    mut control_rx: watch::Receiver<Option<StreamInvalidation>>,
    generation: Arc<AtomicU64>,
    source_venue: hft_core::VenueId,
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
                        source_venue: Some(source_venue),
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

/// Generation-gated market event multiplexer that emits `MarketEvent::Disconnect` on
/// invalidation and discards queued events belonging to superseded generations.
pub struct BinanceGenerationStream {
    data_tx: mpsc::Sender<QueuedMarketEvent>,
    control_tx: watch::Sender<Option<StreamInvalidation>>,
    generation: Arc<AtomicU64>,
}

impl BinanceGenerationStream {
    /// Creates a bounded generation-gated channel and its multiplexed output stream.
    pub fn channel(
        capacity: usize,
        source_venue: hft_core::VenueId,
    ) -> (Self, BoxStream<TrackedMarketEvent>) {
        let (data_tx, data_rx) = mpsc::channel(capacity.max(1));
        let (control_tx, control_rx) = watch::channel(None);
        let generation = Arc::new(AtomicU64::new(1));
        let stream =
            multiplex_market_events(data_rx, control_rx, Arc::clone(&generation), source_venue);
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

    fn try_queue_current(&self, event: TrackedMarketEvent) -> Result<(), StreamQueueError> {
        try_queue_market_event(&self.data_tx, &self.generation, event)
    }

    pub fn invalidate(&self, reason: String, error: Option<HftError>, terminal: bool) -> u64 {
        publish_invalidation(&self.generation, &self.control_tx, reason, error, terminal);
        self.current_generation()
    }
}

/// Stamps `local_receive` onto a normalized Binance `MarketEvent` and aligns quotes/snapshots
/// without an exchange event timestamp to the adapter receive timestamp.
fn stamp_received_event(event: &mut MarketEvent, received_at_unix_us: Option<u64>) {
    let has_exchange_event = event
        .timestamps()
        .and_then(|timestamps| timestamps.exchange_event)
        .is_some();
    let local_receive = received_at_unix_us.map(LocalReceiveTimestamp::new);
    if let Some(timestamps) = event.timestamps_mut() {
        timestamps.local_receive = local_receive;
    }

    if !has_exchange_event {
        if let Some(local_receive) = local_receive {
            match event {
                MarketEvent::Quote(quote) => {
                    quote.timestamp = local_receive.as_micros();
                }
                MarketEvent::Snapshot(snapshot) => {
                    snapshot.timestamp = local_receive.as_micros();
                }
                _ => {}
            }
        }
    }
}

/// Parses one raw Binance WebSocket combined-stream frame and stamps `local_receive` at the
/// adapter boundary.
pub fn parse_received_stream_frame(
    bytes: &mut [u8],
    source_venue: hft_core::VenueId,
    received_at_unix_us: Option<u64>,
) -> HftResult<Option<MarketEvent>> {
    let parsed = MessageConverter::parse_stream_message_bytes_with_metadata(bytes, source_venue)?;
    Ok(parsed.map(|mut parsed| {
        stamp_received_event(&mut parsed.event, received_at_unix_us);
        parsed.event
    }))
}

#[derive(Debug, Default)]
struct DepthSequenceTracker {
    last_update_ids: HashMap<Symbol, u64>,
    synchronized_usdm_updates: HashSet<Symbol>,
    usdm: bool,
}

impl DepthSequenceTracker {
    fn from_snapshots<'a>(
        snapshots: impl IntoIterator<Item = &'a MarketSnapshot>,
        usdm: bool,
    ) -> Self {
        Self {
            last_update_ids: snapshots
                .into_iter()
                .map(|snapshot| (snapshot.symbol.clone(), snapshot.sequence))
                .collect(),
            synchronized_usdm_updates: HashSet::new(),
            usdm,
        }
    }

    /// Returns `true` when the event must be forwarded and `false` for a stale depth event.
    fn validate_and_advance(
        &mut self,
        event: &MarketEvent,
        previous_update_id: Option<u64>,
    ) -> HftResult<bool> {
        let MarketEvent::Update(BookUpdate {
            symbol,
            first_sequence,
            sequence,
            ..
        }) = event
        else {
            return Ok(true);
        };
        let Some(previous) = self.last_update_ids.get(symbol).copied() else {
            return Err(HftError::Network(format!(
                "Binance depth update arrived before snapshot for {}",
                symbol.as_str()
            )));
        };
        let expected = previous.saturating_add(1);
        if *sequence < expected {
            return Ok(false);
        }
        let first = first_sequence.unwrap_or(*sequence);
        if first > expected {
            return Err(HftError::Network(format!(
                "Binance depth sequence gap for {}: expected {}, received {}-{}",
                symbol.as_str(),
                expected,
                first,
                sequence
            )));
        }
        if self.usdm {
            let previous_update_id = previous_update_id.ok_or_else(|| {
                HftError::Network(format!(
                    "Binance USD-M depth update omitted pu for {}",
                    symbol.as_str()
                ))
            })?;
            if self.synchronized_usdm_updates.contains(symbol) && previous_update_id != previous {
                return Err(HftError::Network(format!(
                    "Binance USD-M depth pu gap for {}: expected {}, received {}",
                    symbol.as_str(),
                    previous,
                    previous_update_id
                )));
            }
            self.synchronized_usdm_updates.insert(symbol.clone());
        }
        self.last_update_ids.insert(symbol.clone(), *sequence);
        Ok(true)
    }
}

/// Canonical cumulative Binance book projection.
///
/// The adapter owns snapshot/delta state so collectors do not reimplement a
/// second parser or book merge. A disconnect or rejected sequence clears the
/// projection; callers must wait for the next snapshot before persisting it.
#[derive(Debug, Clone, Default)]
pub struct BinanceBook {
    symbol: Option<Symbol>,
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
    sequence: u64,
    ready: bool,
}

impl BinanceBook {
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn apply_levels(
        levels: &[ports::BookLevel],
        target: &mut BTreeMap<Decimal, Decimal>,
    ) -> HftResult<()> {
        for level in levels {
            if level.price.0 <= Decimal::ZERO || level.quantity.0 < Decimal::ZERO {
                return Err(HftError::Parse(format!(
                    "Binance book level is invalid price={} quantity={}",
                    level.price, level.quantity
                )));
            }
            if level.quantity.0.is_zero() {
                target.remove(&level.price.0);
            } else {
                target.insert(level.price.0, level.quantity.0);
            }
        }
        Ok(())
    }

    fn validate_not_crossed(
        bids: &BTreeMap<Decimal, Decimal>,
        asks: &BTreeMap<Decimal, Decimal>,
    ) -> HftResult<()> {
        if let Some((best_bid, best_ask)) = bids
            .last_key_value()
            .zip(asks.first_key_value())
            .map(|((bid, _), (ask, _))| (*bid, *ask))
        {
            if best_bid >= best_ask {
                return Err(HftError::Parse(format!(
                    "Binance book is crossed bid={best_bid} ask={best_ask}"
                )));
            }
        }
        Ok(())
    }

    fn snapshot(
        &self,
        timestamp: u64,
        sequence: u64,
        source_venue: Option<hft_core::VenueId>,
        timestamps: hft_core::MarketDataTimestamps,
    ) -> MarketSnapshot {
        MarketSnapshot {
            symbol: self.symbol.clone().expect("ready Binance book has symbol"),
            timestamp,
            bids: self
                .bids
                .iter()
                .rev()
                .map(|(price, quantity)| ports::BookLevel {
                    price: Price(*price),
                    quantity: Quantity(*quantity),
                })
                .collect(),
            asks: self
                .asks
                .iter()
                .map(|(price, quantity)| ports::BookLevel {
                    price: Price(*price),
                    quantity: Quantity(*quantity),
                })
                .collect(),
            sequence,
            source_venue,
            timestamps,
            provider_identity: None,
        }
    }

    /// Apply one canonical snapshot or sequence-checked delta.
    pub fn apply(&mut self, event: &MarketEvent) -> HftResult<Option<MarketSnapshot>> {
        match event {
            MarketEvent::Snapshot(snapshot) => {
                let mut bids = BTreeMap::new();
                let mut asks = BTreeMap::new();
                Self::apply_levels(&snapshot.bids, &mut bids)?;
                Self::apply_levels(&snapshot.asks, &mut asks)?;
                Self::validate_not_crossed(&bids, &asks)?;
                self.symbol = Some(snapshot.symbol.clone());
                self.bids = bids;
                self.asks = asks;
                self.sequence = snapshot.sequence;
                self.ready = true;
                Ok(Some(self.snapshot(
                    snapshot.timestamp,
                    snapshot.sequence,
                    snapshot.source_venue,
                    snapshot.timestamps,
                )))
            }
            MarketEvent::Update(update) => {
                if !self.ready {
                    return Err(HftError::Network(format!(
                        "Binance book delta arrived before snapshot for {}",
                        update.symbol
                    )));
                }
                if self.symbol.as_ref() != Some(&update.symbol) {
                    return Err(HftError::Network(format!(
                        "Binance book symbol changed from {} to {}",
                        self.symbol.as_ref().expect("ready Binance book has symbol"),
                        update.symbol
                    )));
                }
                if update.sequence <= self.sequence {
                    return Err(HftError::Network(format!(
                        "Binance book sequence regressed from {} to {}",
                        self.sequence, update.sequence
                    )));
                }
                let expected = self.sequence.saturating_add(1);
                if update
                    .first_sequence
                    .is_some_and(|first_sequence| first_sequence > expected)
                {
                    return Err(HftError::Network(format!(
                        "Binance book sequence gap for {}: expected {}, received {:?}-{}",
                        update.symbol, expected, update.first_sequence, update.sequence
                    )));
                }
                let mut bids = self.bids.clone();
                let mut asks = self.asks.clone();
                Self::apply_levels(&update.bids, &mut bids)?;
                Self::apply_levels(&update.asks, &mut asks)?;
                Self::validate_not_crossed(&bids, &asks)?;
                self.bids = bids;
                self.asks = asks;
                self.sequence = update.sequence;
                Ok(Some(self.snapshot(
                    update.timestamp,
                    update.sequence,
                    update.source_venue,
                    update.timestamps,
                )))
            }
            MarketEvent::Disconnect { .. } => {
                self.clear();
                Ok(None)
            }
            _ => Ok(None),
        }
    }
}

pub mod capabilities {
    #[derive(Debug, Clone)]
    pub struct BinanceCapabilities {
        pub snapshot_crc: bool,
        pub rest_fallback: bool,
        pub auto_reconnect: bool,
    }

    impl Default for BinanceCapabilities {
        fn default() -> Self {
            Self {
                snapshot_crc: true,
                rest_fallback: true,
                auto_reconnect: true,
            }
        }
    }
}

/// Binance 市場數據流
pub struct BinanceMarketStream {
    caps: capabilities::BinanceCapabilities,
    rest_client: BinanceRestClient,
    is_connected: Arc<AtomicBool>,
    last_heartbeat: Arc<AtomicU64>,
    ws_base_url: String,
    usdm: bool,
    source_venue: hft_core::VenueId,
    trade_streams: Option<BinanceTradeStreams>,
    depth_levels: Option<usize>,
    depth_enabled: bool,
    book_ticker_enabled: bool,
    subscribe_kline_1m: Option<bool>,
    warmup_kline_1m_bars: usize,
}

impl Default for BinanceMarketStream {
    fn default() -> Self {
        Self::new()
    }
}

impl BinanceMarketStream {
    pub fn new() -> Self {
        Self {
            caps: Default::default(),
            rest_client: BinanceRestClient::new(),
            is_connected: Arc::new(AtomicBool::new(false)),
            last_heartbeat: Arc::new(AtomicU64::new(0)),
            ws_base_url: websocket::WS_BASE_URL.to_string(),
            usdm: false,
            source_venue: hft_core::VenueId::BINANCE,
            trade_streams: None,
            depth_levels: None,
            depth_enabled: true,
            book_ticker_enabled: true,
            subscribe_kline_1m: None,
            warmup_kline_1m_bars: 0,
        }
    }

    pub fn with_capabilities(caps: capabilities::BinanceCapabilities) -> Self {
        Self {
            caps,
            rest_client: BinanceRestClient::new(),
            is_connected: Arc::new(AtomicBool::new(false)),
            last_heartbeat: Arc::new(AtomicU64::new(0)),
            ws_base_url: websocket::WS_BASE_URL.to_string(),
            usdm: false,
            source_venue: hft_core::VenueId::BINANCE,
            trade_streams: None,
            depth_levels: None,
            depth_enabled: true,
            book_ticker_enabled: true,
            subscribe_kline_1m: None,
            warmup_kline_1m_bars: 0,
        }
    }

    pub fn with_ws_base_url(mut self, url: impl Into<String>) -> Self {
        let url = url.into();
        self.ws_base_url = url;
        self
    }

    pub fn with_rest_base_url(mut self, url: impl Into<String>) -> Self {
        let rest_client = BinanceRestClient::with_base_url(url);
        self.rest_client = if self.usdm {
            rest_client.with_usdm()
        } else {
            rest_client
        };
        self
    }

    pub fn with_usdm(mut self) -> Self {
        self.rest_client = self.rest_client.with_usdm();
        self.ws_base_url = websocket::usdm_endpoint_for(&self.ws_base_url);
        self.usdm = true;
        self.source_venue = hft_core::VenueId::BINANCE_FUTURES;
        self
    }

    /// Select raw, aggregate, both, or no trade channels for this subscription.
    #[must_use]
    pub const fn with_trade_streams(mut self, trade_streams: BinanceTradeStreams) -> Self {
        self.trade_streams = Some(trade_streams);
        self
    }

    /// Enable or disable depth subscriptions for specialized collectors.
    #[must_use]
    pub const fn with_depth_stream(mut self, enabled: bool) -> Self {
        self.depth_enabled = enabled;
        self
    }

    /// Enable or disable per-symbol book-ticker subscriptions.
    #[must_use]
    pub const fn with_book_ticker(mut self, enabled: bool) -> Self {
        self.book_ticker_enabled = enabled;
        self
    }

    /// Enable or disable config-driven 1m kline subscriptions (suppresses synthetic trade-bar
    /// synthesis in `trade_stream_mode()` when enabled).
    #[must_use]
    pub const fn with_kline_1m(mut self, enabled: bool) -> Self {
        self.subscribe_kline_1m = Some(enabled);
        self
    }

    /// Configure historical REST 1m kline warmup bar count (e.g. 1500 for Strategy B v2).
    #[must_use]
    pub const fn with_warmup_kline_1m_bars(mut self, bars: usize) -> Self {
        self.warmup_kline_1m_bars = bars;
        self
    }

    pub fn with_depth_levels(mut self, depth_levels: usize) -> HftResult<Self> {
        if !matches!(depth_levels, 1 | 5 | 10 | 20) {
            return Err(HftError::Config(format!(
                "unsupported Binance depth {depth_levels}; use 1, 5, 10, or 20"
            )));
        }
        self.depth_levels = Some(depth_levels);
        Ok(self)
    }

    fn effective_trade_streams(&self) -> BinanceTradeStreams {
        self.trade_streams.unwrap_or(if self.usdm {
            BinanceTradeStreams::Aggregate
        } else {
            BinanceTradeStreams::Raw
        })
    }

    /// Select the explicit venue identity for Spot-family streams such as B-Stock.
    /// USD-M must use `with_usdm`, which also selects the futures endpoint/cadence.
    pub fn with_source_venue(mut self, source_venue: hft_core::VenueId) -> Self {
        if source_venue == hft_core::VenueId::BINANCE_FUTURES {
            return self.with_usdm();
        }
        self.source_venue = source_venue;
        self
    }

    fn source_venue(&self) -> hft_core::VenueId {
        self.source_venue
    }

    fn validate_instrument_product(&self, instrument: &InstrumentSpec) -> HftResult<()> {
        if self.source_venue == hft_core::VenueId::BINANCE_FUTURES {
            if instrument.venue != hft_core::VenueId::BINANCE_FUTURES
                || instrument.product_type != ProductType::Perp
            {
                return Err(HftError::Network(format!(
                    "Binance USD-M market data requires a BINANCE_FUTURES perpetual instrument: {}",
                    instrument.symbol
                )));
            }
            return Ok(());
        }

        match (self.source_venue, instrument.venue, instrument.product_type) {
            (hft_core::VenueId::BINANCE, hft_core::VenueId::BINANCE, ProductType::Spot)
            | (
                hft_core::VenueId::BINANCE_TOKENIZED_SECURITIES,
                hft_core::VenueId::BINANCE_TOKENIZED_SECURITIES,
                ProductType::TokenizedSecuritySpot,
            ) => Ok(()),
            (_, _, ProductType::Futures | ProductType::Perp) => Err(HftError::Network(format!(
                "Binance derivatives market data must use the USD-M adapter: {}",
                instrument.symbol
            ))),
            (_, _, ProductType::BrokerageEquity) => Err(HftError::Network(format!(
                "Binance brokerage equities market data must use an equities adapter: {}",
                instrument.symbol
            ))),
            (_, _, ProductType::PredictionMarket) => Err(HftError::Network(format!(
                "Binance prediction markets must use the W3W Prediction REST API: {}",
                instrument.symbol
            ))),
            _ => Err(HftError::Network(format!(
                "Binance spot market data requires a BINANCE spot instrument: {}",
                instrument.symbol
            ))),
        }
    }

    fn event_queue_capacity() -> usize {
        std::env::var("BINANCE_EVENT_QUEUE_CAPACITY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|capacity| *capacity > 0)
            .unwrap_or(DEFAULT_EVENT_QUEUE_CAPACITY)
    }

    fn sync_buffer_capacity() -> usize {
        std::env::var("BINANCE_SYNC_BUFFER_CAPACITY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|capacity| *capacity > 0)
            .unwrap_or(DEFAULT_SYNC_BUFFER_CAPACITY)
    }

    fn snapshot_depth(usdm: bool) -> u16 {
        let configured = std::env::var("BINANCE_SNAPSHOT_DEPTH")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|depth| matches!(*depth, 100 | 500 | 1000 | 5000))
            .unwrap_or(if usdm { 1000 } else { 5000 });
        Self::cap_snapshot_depth(configured, usdm)
    }

    fn cap_snapshot_depth(configured: u16, usdm: bool) -> u16 {
        if usdm {
            configured.min(1000)
        } else {
            configured
        }
    }

    fn uses_ws_snapshot_depth() -> bool {
        websocket::uses_partial_depth_stream()
    }

    fn rest_snapshot_cooldown_remaining(
        last_snapshot_at: Option<tokio::time::Instant>,
    ) -> std::time::Duration {
        last_snapshot_at.map_or(std::time::Duration::ZERO, |previous| {
            REST_SNAPSHOT_COOLDOWN.saturating_sub(previous.elapsed())
        })
    }

    async fn wait_for_rest_snapshot_budget(
        ws_client: &mut BinanceWebSocket,
        last_snapshot_at: Option<tokio::time::Instant>,
        source_venue: hft_core::VenueId,
    ) -> HftResult<()> {
        let remaining = Self::rest_snapshot_cooldown_remaining(last_snapshot_at);
        if remaining.is_zero() {
            return Ok(());
        }

        let wait = tokio::time::sleep(remaining);
        tokio::pin!(wait);
        loop {
            tokio::select! {
                () = &mut wait => return Ok(()),
                message = ws_client.receive_message_bytes_with_metrics() => {
                    let (bytes, metrics) = message?.ok_or_else(|| {
                        HftError::Network(
                            "Binance WebSocket closed while REST snapshot budget cooled down"
                                .to_string(),
                        )
                    })?;
                    // Keep the socket drained, but do not publish an unsynchronized generation.
                    let _ = Self::parse_tracked_socket_event(bytes, metrics, source_venue)?;
                }
            }
        }
    }

    #[cfg(test)]
    fn buffer_during_snapshot_sync(event: MarketEvent) -> Option<MarketEvent> {
        matches!(event, MarketEvent::Update(_)).then_some(event)
    }

    /// 獲取訂單簿快照（用於初始化）
    async fn get_initial_snapshots(
        rest_client: &BinanceRestClient,
        symbols: &[Symbol],
        snapshot_depth: u16,
        source_venue: hft_core::VenueId,
    ) -> HftResult<Vec<(MarketSnapshot, u64)>> {
        let mut snapshots = Vec::new();

        for symbol in symbols {
            info!("獲取 {:?} 的初始快照", symbol);
            let depth = rest_client.get_depth(symbol, Some(snapshot_depth)).await?;
            let timestamp = now_micros();

            let mut snapshot = MessageConverter::convert_depth_snapshot(
                symbol.clone(),
                depth,
                timestamp,
                source_venue,
            )?;
            snapshot.timestamps.local_receive = Some(LocalReceiveTimestamp::new(timestamp));

            snapshots.push((snapshot, timestamp));
        }

        Ok(snapshots)
    }

    fn parse_tracked_socket_event(
        bytes: bytes::Bytes,
        metrics: WsMessageMetrics,
        source_venue: hft_core::VenueId,
    ) -> HftResult<Option<ParsedTrackedMarketEvent>> {
        Self::parse_tracked_socket_event_with_mode(bytes, metrics, source_venue, false)
    }

    fn parse_tracked_socket_event_with_mode(
        bytes: bytes::Bytes,
        mut metrics: WsMessageMetrics,
        source_venue: hft_core::VenueId,
        l1_book_ticker_as_snapshot: bool,
    ) -> HftResult<Option<ParsedTrackedMarketEvent>> {
        let mut bytes = match bytes.try_into_mut() {
            Ok(bytes) => bytes,
            Err(bytes) => BytesMut::from(bytes.as_ref()),
        };
        let parsed =
            MessageConverter::parse_stream_message_bytes_with_metadata(&mut bytes, source_venue)?;
        metrics.mark_parsed();
        Ok(parsed.map(|parsed| {
            let mut event = parsed.event;
            let mut tracker =
                LatencyTracker::from_userspace_websocket_message_delivery(metrics.received_at_us);
            tracker.record_stage_with_offset(LatencyStage::WsReceive, 0);
            tracker.record_stage_with_offset(
                LatencyStage::Parsing,
                metrics.parsed_at_us.saturating_sub(metrics.received_at_us),
            );
            stamp_received_event(&mut event, metrics.received_at_unix_us);

            // In L1-only (`depth_levels = 1`) mode without a depth stream, promote `@bookTicker`
            // into a canonical 1-level `MarketSnapshot` so `AggregationEngine` populates
            // `MarketView.orderbooks` identically to Bybit `orderbook.1`.
            if l1_book_ticker_as_snapshot {
                if let MarketEvent::Quote(quote) = event {
                    event = MarketEvent::Snapshot(MarketSnapshot {
                        symbol: quote.symbol,
                        timestamp: quote.timestamp,
                        bids: vec![quote.bid],
                        asks: vec![quote.ask],
                        sequence: quote.sequence,
                        source_venue: quote.source_venue,
                        timestamps: quote.timestamps,
                        provider_identity: None,
                    });
                }
            }

            ParsedTrackedMarketEvent {
                event,
                tracker,
                previous_update_id: parsed.previous_update_id,
            }
        }))
    }

    async fn synchronize_books(
        ws_client: &mut BinanceWebSocket,
        rest_client: &BinanceRestClient,
        symbols: &[Symbol],
        buffer_capacity: usize,
        snapshot_depth: u16,
        source_venue: hft_core::VenueId,
    ) -> HftResult<(
        Vec<(MarketSnapshot, u64)>,
        VecDeque<ParsedTrackedMarketEvent>,
    )> {
        let snapshot_future =
            Self::get_initial_snapshots(rest_client, symbols, snapshot_depth, source_venue);
        tokio::pin!(snapshot_future);
        let mut buffered_events = VecDeque::with_capacity(buffer_capacity.min(1024));

        loop {
            tokio::select! {
                snapshots = &mut snapshot_future => {
                    return snapshots.map(|snapshots| (snapshots, buffered_events));
                }
                message = ws_client.receive_message_bytes_with_metrics() => {
                    let (bytes, metrics) = message?.ok_or_else(|| {
                        HftError::Network("Binance WebSocket closed during snapshot sync".to_string())
                    })?;
                    if let Some(event) =
                        Self::parse_tracked_socket_event(bytes, metrics, source_venue)?
                    {
                        if !matches!(&event.event, MarketEvent::Update(_)) {
                            continue;
                        }
                        if buffered_events.len() >= buffer_capacity {
                            return Err(HftError::Network(format!(
                                "Binance snapshot sync buffer exceeded {} events",
                                buffer_capacity
                            )));
                        }
                        buffered_events.push_back(event);
                    }
                }
            }
        }
    }
}

#[async_trait]
impl MarketStream for BinanceMarketStream {
    fn trade_stream_mode(&self) -> ports::TradeStreamMode {
        if self.subscribe_kline_1m == Some(true) {
            return ports::TradeStreamMode::None;
        }
        match self.effective_trade_streams() {
            BinanceTradeStreams::None => ports::TradeStreamMode::None,
            BinanceTradeStreams::Raw => ports::TradeStreamMode::Raw,
            BinanceTradeStreams::Aggregate => ports::TradeStreamMode::Aggregate,
            BinanceTradeStreams::Both => ports::TradeStreamMode::Both,
        }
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
        if symbols.is_empty() {
            return Err(HftError::new("品種列表不能為空"));
        }

        info!("訂閱 Binance 市場數據，品種: {:?}", symbols);

        let l1_book_ticker_only = self.depth_enabled && self.depth_levels == Some(1);
        let uses_ws_snapshot_depth =
            self.depth_enabled && !l1_book_ticker_only && Self::uses_ws_snapshot_depth();
        if uses_ws_snapshot_depth {
            websocket::validate_depth_frequency(self.usdm)?;
        }
        if self.depth_enabled
            && !l1_book_ticker_only
            && !uses_ws_snapshot_depth
            && (!self.caps.snapshot_crc || !self.caps.rest_fallback)
        {
            return Err(HftError::Config(
                "Binance diff-depth requires the REST snapshot bridge; use partial20 for a WebSocket-only feed"
                    .to_string(),
            ));
        }

        let event_queue_capacity = Self::event_queue_capacity();
        let source_venue = self.source_venue();
        let (mux, output_stream) =
            BinanceGenerationStream::channel(event_queue_capacity, source_venue);

        // Default mode is a WebSocket-only partial-depth snapshot stream. Full diff-depth mode is
        // opt-in and uses one rate-budgeted REST snapshot while explicitly buffering WS events.
        let mut ws_client = BinanceWebSocket::with_base_url(self.ws_base_url.clone());
        ws_client = ws_client.with_optional_trade_streams(self.trade_streams);
        ws_client = ws_client.with_depth_levels(self.depth_levels);
        ws_client = ws_client.with_depth_stream(self.depth_enabled);
        ws_client = ws_client.with_book_ticker(self.book_ticker_enabled);
        ws_client = ws_client.with_optional_kline_1m(self.subscribe_kline_1m);
        if self.usdm {
            ws_client = ws_client.with_usdm();
        }
        let rest_client = self.rest_client.clone();
        let snapshot_enabled =
            self.depth_enabled && !l1_book_ticker_only && !uses_ws_snapshot_depth;
        let snapshot_depth = Self::snapshot_depth(self.usdm);
        let usdm = self.usdm;
        let sync_buffer_capacity = Self::sync_buffer_capacity();
        let auto_reconnect = self.caps.auto_reconnect;
        let warmup_kline_1m_bars = self.warmup_kline_1m_bars;
        let is_connected = Arc::clone(&self.is_connected);
        let last_heartbeat = Arc::clone(&self.last_heartbeat);

        tokio::spawn(async move {
            use adapters_common::calculate_exponential_backoff;
            use adapters_common::ws_helpers::constants::DEFAULT_BASE_DELAY_MS;

            let mut last_emitted_kline_open_us: HashMap<Symbol, u64> = HashMap::new();
            let mut warmup_cutoff_minute_open_ms: Option<u64> = None;
            let mut pending_tail_catchup = false;

            if warmup_kline_1m_bars > 0 {
                let cutoff_ms = ((now_micros() / 1_000) / rest::MINUTE_MS) * rest::MINUTE_MS;
                warmup_cutoff_minute_open_ms = Some(cutoff_ms);
                match rest_client
                    .fetch_all_warmup_bars(&symbols, warmup_kline_1m_bars, source_venue)
                    .await
                {
                    Ok(warmup_bars) => {
                        info!(
                            venue = %source_venue,
                            symbols = symbols.len(),
                            bars = warmup_bars.len(),
                            "Binance REST 1m kline warmup completed"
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
                        error!("Binance REST kline warmup failed: {}", error);
                        mux.invalidate(
                            "Binance REST kline warmup failed".to_string(),
                            Some(error),
                            true,
                        );
                        return;
                    }
                }
            }

            let mut attempts: u32 = 0;
            let mut last_rest_snapshot_at: Option<tokio::time::Instant> = None;

            loop {
                let mut invalidation_error = None;
                let mut invalidation_reason =
                    "Binance public stream requires a fresh synchronized snapshot".to_string();
                match ws_client.connect_and_subscribe(symbols.clone()).await {
                    Ok(()) => {
                        if pending_tail_catchup {
                            if let Some(cutoff_ms) = warmup_cutoff_minute_open_ms {
                                let post_subscribe_minute_open_ms =
                                    ((now_micros() / 1_000) / rest::MINUTE_MS) * rest::MINUTE_MS;
                                let tail_bars = plan_tail_catchup_bars(
                                    cutoff_ms,
                                    post_subscribe_minute_open_ms,
                                );
                                if tail_bars > 0 {
                                    match rest_client
                                        .fetch_all_warmup_bars(&symbols, tail_bars, source_venue)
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
                                                venue = %source_venue,
                                                tail_bars,
                                                emitted_catchup,
                                                "Binance REST tail catch-up bridged UTC minute boundary across warmup/WS handoff"
                                            );
                                        }
                                        Err(error) => {
                                            warn!(
                                                venue = %source_venue,
                                                %error,
                                                "Binance REST tail catch-up failed after WS subscribe"
                                            );
                                        }
                                    }
                                }
                            }
                            pending_tail_catchup = false;
                        }

                        let (snapshots, mut buffered_events) = if snapshot_enabled {
                            let synchronized = async {
                                BinanceMarketStream::wait_for_rest_snapshot_budget(
                                    &mut ws_client,
                                    last_rest_snapshot_at,
                                    source_venue,
                                )
                                .await?;
                                last_rest_snapshot_at = Some(tokio::time::Instant::now());
                                BinanceMarketStream::synchronize_books(
                                    &mut ws_client,
                                    &rest_client,
                                    &symbols,
                                    sync_buffer_capacity,
                                    snapshot_depth,
                                    source_venue,
                                )
                                .await
                            }
                            .await;
                            match synchronized {
                                Ok(synchronized) => synchronized,
                                Err(error) => {
                                    invalidation_reason =
                                        "Binance REST snapshot bridge failed".to_string();
                                    invalidation_error = Some(error);
                                    (Vec::new(), VecDeque::new())
                                }
                            }
                        } else {
                            (Vec::new(), VecDeque::new())
                        };

                        if snapshot_enabled && snapshots.is_empty() {
                            // Synchronization failed; invalidate the previous venue book below.
                        } else {
                            let mut sequence_tracker = snapshot_enabled.then(|| {
                                DepthSequenceTracker::from_snapshots(
                                    snapshots.iter().map(|(snapshot, _)| snapshot),
                                    usdm,
                                )
                            });
                            'generation: {
                                for (snapshot, completed_at_us) in snapshots {
                                    let mut tracker = LatencyTracker::from_time(completed_at_us);
                                    tracker.capture_boundary =
                                        hft_core::LatencyCaptureBoundary::SnapshotCompletion;
                                    match mux.try_queue_current(TrackedMarketEvent {
                                        event: MarketEvent::Snapshot(snapshot),
                                        tracker,
                                        previous_sequence: None,
                                    }) {
                                        Ok(()) => {}
                                        Err(StreamQueueError::Closed) => return,
                                        Err(StreamQueueError::Full) => {
                                            invalidation_reason = format!(
                                                "Binance event queue exceeded {event_queue_capacity} events; rebuilding from snapshot"
                                            );
                                            invalidation_error = Some(HftError::Network(
                                                invalidation_reason.clone(),
                                            ));
                                            break 'generation;
                                        }
                                    }
                                }

                                while let Some(event) = buffered_events.pop_front() {
                                    let forward = match sequence_tracker.as_mut() {
                                        Some(tracker) => tracker.validate_and_advance(
                                            &event.event,
                                            event.previous_update_id,
                                        ),
                                        None => Ok(true),
                                    };
                                    match forward {
                                        Ok(true) => {
                                            match mux.try_queue_current(event.into_tracked()) {
                                                Ok(()) => {}
                                                Err(StreamQueueError::Closed) => return,
                                                Err(StreamQueueError::Full) => {
                                                    invalidation_reason = format!(
                                                        "Binance event queue exceeded {event_queue_capacity} events; rebuilding from snapshot"
                                                    );
                                                    invalidation_error = Some(HftError::Network(
                                                        invalidation_reason.clone(),
                                                    ));
                                                    break 'generation;
                                                }
                                            }
                                        }
                                        Ok(false) => {}
                                        Err(error) => {
                                            invalidation_reason =
                                                "Binance buffered depth sequence gap".to_string();
                                            invalidation_error = Some(error);
                                            break 'generation;
                                        }
                                    }
                                }

                                is_connected.store(true, Ordering::Release);
                                last_heartbeat.store(now_micros(), Ordering::Release);
                                let live_since = tokio::time::Instant::now();
                                loop {
                                    match ws_client.receive_message_bytes_with_metrics().await {
                                        Ok(Some((bytes, metrics))) => {
                                            if live_since.elapsed()
                                                >= std::time::Duration::from_secs(30)
                                            {
                                                attempts = 0;
                                            }
                                            last_heartbeat.store(now_micros(), Ordering::Release);
                                            match BinanceMarketStream::parse_tracked_socket_event_with_mode(
                                                bytes,
                                                metrics,
                                                source_venue,
                                                l1_book_ticker_only,
                                            ) {
                                                Ok(Some(mut event)) => {
                                                    if let MarketEvent::Bar(bar) = event.event {
                                                        let Some(bar) = filter_dedup_kline_bar(
                                                            &mut last_emitted_kline_open_us,
                                                            bar,
                                                        ) else {
                                                            continue;
                                                        };
                                                        event.event = MarketEvent::Bar(bar);
                                                    }
                                                    let forward = match sequence_tracker.as_mut() {
                                                        Some(tracker) => tracker
                                                            .validate_and_advance(
                                                                &event.event,
                                                                event.previous_update_id,
                                                            ),
                                                        None => Ok(true),
                                                    };
                                                    match forward {
                                                        Ok(true) => {
                                                            match mux.try_queue_current(
                                                                event.into_tracked(),
                                                            ) {
                                                                Ok(()) => {}
                                                                Err(StreamQueueError::Closed) => {
                                                                    return
                                                                }
                                                                Err(StreamQueueError::Full) => {
                                                                    invalidation_reason = format!(
                                                                        "Binance event queue exceeded {event_queue_capacity} events; rebuilding from snapshot"
                                                                    );
                                                                    invalidation_error =
                                                                        Some(HftError::Network(
                                                                            invalidation_reason
                                                                                .clone(),
                                                                        ));
                                                                    break 'generation;
                                                                }
                                                            }
                                                        }
                                                        Ok(false) => {}
                                                        Err(error) => {
                                                            invalidation_reason =
                                                                "Binance live depth sequence gap"
                                                                    .to_string();
                                                            invalidation_error = Some(error);
                                                            break 'generation;
                                                        }
                                                    }
                                                }
                                                Ok(None) => {}
                                                Err(error) => {
                                                    invalidation_reason =
                                                        "Binance market frame rejected".to_string();
                                                    invalidation_error = Some(error);
                                                    break 'generation;
                                                }
                                            }
                                        }
                                        Ok(None) => {
                                            warn!("Binance WS 關閉，準備重連");
                                            break;
                                        }
                                        Err(error) => {
                                            error!("Binance WS 錯誤: {}，準備重連", error);
                                            invalidation_error = Some(error);
                                            break 'generation;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(error) => {
                        error!("Binance WS 連接失敗: {}", error);
                        invalidation_reason =
                            "Binance public WebSocket connection failed".to_string();
                        invalidation_error = Some(error);
                    }
                }

                is_connected.store(false, Ordering::Release);
                if warmup_kline_1m_bars > 0 {
                    if let Some(earliest_open_us) =
                        last_emitted_kline_open_us.values().copied().min()
                    {
                        warmup_cutoff_minute_open_ms =
                            Some((earliest_open_us / 1_000).saturating_add(rest::MINUTE_MS));
                    }
                    pending_tail_catchup = true;
                }
                mux.invalidate(invalidation_reason, invalidation_error, false);
                if mux.is_closed() {
                    return;
                }

                if !auto_reconnect {
                    return;
                }
                attempts += 1;
                let delay = calculate_exponential_backoff(attempts, DEFAULT_BASE_DELAY_MS);
                tokio::time::sleep(delay).await;
            }
        });

        Ok(output_stream)
    }

    async fn subscribe_instruments(
        &self,
        instruments: Vec<InstrumentSpec>,
    ) -> HftResult<BoxStream<MarketEvent>> {
        if instruments.is_empty() {
            return Err(HftError::new("商品列表不能為空"));
        }

        for instrument in &instruments {
            self.validate_instrument_product(instrument)?;
        }

        info!("訂閱 Binance 商品市場數據: {:?}", instruments);
        self.subscribe(
            instruments
                .into_iter()
                .map(|instrument| instrument.symbol)
                .collect(),
        )
        .await
    }

    async fn subscribe_tracked_instruments(
        &self,
        instruments: Vec<InstrumentSpec>,
    ) -> HftResult<BoxStream<TrackedMarketEvent>> {
        if instruments.is_empty() {
            return Err(HftError::new("商品列表不能為空"));
        }
        for instrument in &instruments {
            self.validate_instrument_product(instrument)?;
        }
        self.subscribe_tracked(
            instruments
                .into_iter()
                .map(|instrument| instrument.symbol)
                .collect(),
        )
        .await
    }

    async fn health(&self) -> ConnectionHealth {
        ConnectionHealth {
            connected: self.is_connected.load(Ordering::Acquire),
            latency_ms: None,
            last_heartbeat: self.last_heartbeat.load(Ordering::Acquire),
        }
    }

    async fn connect(&mut self) -> HftResult<()> {
        // `subscribe` owns the WebSocket lifecycle. Do not spend REST request weight merely to
        // probe connectivity; health becomes true only after synchronized market data is live.
        self.is_connected.store(false, Ordering::Release);
        Ok(())
    }

    async fn disconnect(&mut self) -> HftResult<()> {
        self.is_connected.store(false, Ordering::Release);
        info!("Binance 適配器已斷開");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use capabilities::BinanceCapabilities;
    use futures::StreamExt;

    #[test]
    fn test_binance_market_stream_default() {
        let stream = BinanceMarketStream::default();
        assert!(!stream.is_connected.load(Ordering::Acquire));
        assert_eq!(stream.last_heartbeat.load(Ordering::Acquire), 0);
        assert!(stream.caps.snapshot_crc);
        assert!(stream.caps.rest_fallback);
        assert!(stream.caps.auto_reconnect);
    }

    #[test]
    fn test_binance_market_stream_new() {
        let stream = BinanceMarketStream::new();
        assert!(!stream.is_connected.load(Ordering::Acquire));
        assert_eq!(stream.ws_base_url, websocket::WS_BASE_URL);
    }

    #[test]
    fn market_kind_selects_explicit_venue_identity() {
        assert_eq!(BinanceMarketKind::Spot.market_type(), "spot");
        assert_eq!(BinanceMarketKind::Spot.venue(), hft_core::VenueId::BINANCE);
        assert_eq!(
            "usd_m".parse::<BinanceMarketKind>().unwrap(),
            BinanceMarketKind::UsdM
        );
        assert_eq!(
            BinanceMarketKind::UsdM.venue(),
            hft_core::VenueId::BINANCE_FUTURES
        );
        assert!("prediction".parse::<BinanceMarketKind>().is_err());
    }

    #[test]
    fn trade_subscription_mode_is_exposed_to_the_bar_consumer() {
        assert_eq!(
            BinanceMarketStream::new()
                .with_trade_streams(BinanceTradeStreams::Aggregate)
                .trade_stream_mode(),
            ports::TradeStreamMode::Aggregate
        );
        assert_eq!(
            BinanceMarketStream::new()
                .with_trade_streams(BinanceTradeStreams::Both)
                .trade_stream_mode(),
            ports::TradeStreamMode::Both
        );
    }

    #[test]
    fn explicit_depth_level_configuration_rejects_unsupported_values() {
        assert!(BinanceMarketStream::new().with_depth_levels(1).is_ok());
        assert!(BinanceMarketStream::new().with_depth_levels(5).is_ok());
        assert!(BinanceMarketStream::new().with_depth_levels(50).is_err());
    }

    #[test]
    fn usdm_strategy_b_configuration_suppresses_synthetic_trade_bars_and_promotes_l1_book_ticker() {
        let stream = BinanceMarketStream::new()
            .with_usdm()
            .with_depth_levels(1)
            .unwrap()
            .with_kline_1m(true)
            .with_warmup_kline_1m_bars(1500);
        assert_eq!(stream.trade_stream_mode(), ports::TradeStreamMode::None);
        assert_eq!(
            stream.effective_trade_streams(),
            BinanceTradeStreams::Aggregate
        );
        assert_eq!(stream.rest_client.klines_path(), "/fapi/v1/klines");
        assert_eq!(stream.warmup_kline_1m_bars, 1500);

        let received_at_unix_us = 1_765_152_060_123_000;
        let tracked = BinanceMarketStream::parse_tracked_socket_event_with_mode(
            bytes::Bytes::from_static(
                br#"{"stream":"btcusdt@bookTicker","data":{"e":"bookTicker","u":400900217,"E":1765152060100,"T":1765152060099,"s":"BTCUSDT","b":"99.95","B":"31.21","a":"100.05","A":"40.66"}}"#,
            ),
            WsMessageMetrics::new_with_unix(hft_core::monotonic_micros(), received_at_unix_us, 0),
            hft_core::VenueId::BINANCE_FUTURES,
            true,
        )
        .unwrap()
        .expect("L1 bookTicker promoted to MarketSnapshot");
        let MarketEvent::Snapshot(snapshot) = tracked.event else {
            panic!("expected 1-level MarketSnapshot in depth_levels=1 mode");
        };
        assert_eq!(snapshot.symbol, Symbol::new("BTCUSDT"));
        assert_eq!(
            snapshot.source_venue,
            Some(hft_core::VenueId::BINANCE_FUTURES)
        );
        assert_eq!(snapshot.bids.len(), 1);
        assert_eq!(snapshot.asks.len(), 1);
        assert_eq!(snapshot.bids[0].price.to_string(), "99.95");
        assert_eq!(snapshot.asks[0].price.to_string(), "100.05");
        assert_eq!(snapshot.timestamp, received_at_unix_us);
    }

    #[test]
    fn test_binance_capabilities_default() {
        let caps = BinanceCapabilities::default();
        assert!(caps.snapshot_crc);
        assert!(caps.rest_fallback);
        assert!(caps.auto_reconnect);
    }

    #[test]
    fn test_binance_capabilities_custom() {
        let caps = BinanceCapabilities {
            snapshot_crc: false,
            rest_fallback: false,
            auto_reconnect: true,
        };
        assert!(!caps.snapshot_crc);
        assert!(!caps.rest_fallback);
        assert!(caps.auto_reconnect);
    }

    #[test]
    fn test_with_capabilities() {
        let caps = BinanceCapabilities {
            snapshot_crc: false,
            rest_fallback: true,
            auto_reconnect: false,
        };
        let stream = BinanceMarketStream::with_capabilities(caps.clone());
        assert_eq!(stream.caps.snapshot_crc, caps.snapshot_crc);
        assert_eq!(stream.caps.rest_fallback, caps.rest_fallback);
        assert_eq!(stream.caps.auto_reconnect, caps.auto_reconnect);
    }

    #[test]
    fn test_with_ws_base_url() {
        let stream = BinanceMarketStream::new().with_ws_base_url("wss://custom.binance.com/ws");
        assert_eq!(stream.ws_base_url, "wss://custom.binance.com/ws");
    }

    #[test]
    fn test_with_rest_base_url() {
        let stream = BinanceMarketStream::new().with_rest_base_url("https://custom.binance.com");
        // The rest_client is updated internally
        assert!(!stream.is_connected.load(Ordering::Acquire));
    }

    #[test]
    fn usdm_mode_survives_rest_endpoint_override() {
        let stream = BinanceMarketStream::new()
            .with_usdm()
            .with_rest_base_url("https://custom.binance.com");
        assert_eq!(
            stream.rest_client.endpoint_paths(),
            ("/fapi/v1/depth", "/fapi/v1/ping")
        );
    }

    #[test]
    fn usdm_mode_replaces_the_schema_catalog_spot_stream_endpoint() {
        let stream = BinanceMarketStream::new()
            .with_ws_base_url("wss://stream.binance.com:9443/ws")
            .with_usdm();
        assert_eq!(stream.ws_base_url, websocket::WS_USDM_BASE_URL);
    }

    #[tokio::test]
    async fn test_health_check_initial_state() {
        let stream = BinanceMarketStream::new();
        let health = stream.health().await;

        assert!(!health.connected);
        assert!(health.latency_ms.is_none());
        assert_eq!(health.last_heartbeat, 0);
    }

    #[tokio::test]
    async fn test_disconnect() {
        let mut stream = BinanceMarketStream::new();
        stream.is_connected.store(true, Ordering::Release);

        let result = stream.disconnect().await;
        assert!(result.is_ok());
        assert!(!stream.is_connected.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn test_subscribe_empty_symbols_fails() {
        let stream = BinanceMarketStream::new();
        let result = stream.subscribe(vec![]).await;

        assert!(result.is_err());
    }

    #[test]
    fn canonical_book_applies_snapshot_delta_and_disconnect_gate() {
        let symbol = Symbol::new("BTCUSDT");
        let mut book = BinanceBook::default();
        let snapshot = MarketEvent::Snapshot(MarketSnapshot {
            symbol: symbol.clone(),
            timestamp: 1_000,
            bids: vec![BookLevel::new(100.0, 2.0).unwrap()],
            asks: vec![BookLevel::new(101.0, 3.0).unwrap()],
            sequence: 10,
            source_venue: Some(hft_core::VenueId::BINANCE),
            timestamps: Default::default(),
            provider_identity: None,
        });
        let projected = book.apply(&snapshot).unwrap().unwrap();
        assert!(book.is_ready());
        assert_eq!(projected.bids.len(), 1);

        let delta = MarketEvent::Update(BookUpdate {
            symbol: symbol.clone(),
            timestamp: 2_000,
            bids: vec![BookLevel {
                price: Price::from_f64(100.0).unwrap(),
                quantity: Quantity::zero(),
            }],
            asks: vec![BookLevel::new(102.0, 1.0).unwrap()],
            first_sequence: Some(11),
            sequence: 11,
            is_snapshot: false,
            source_venue: Some(hft_core::VenueId::BINANCE),
            timestamps: Default::default(),
        });
        let projected = book.apply(&delta).unwrap().unwrap();
        assert!(projected.bids.is_empty());
        assert_eq!(projected.asks[0].price, Price::from_f64(101.0).unwrap());
        assert_eq!(projected.asks[1].price, Price::from_f64(102.0).unwrap());

        let crossed = MarketEvent::Update(BookUpdate {
            symbol,
            timestamp: 3_000,
            bids: vec![BookLevel::new(103.0, 1.0).unwrap()],
            asks: Vec::new(),
            first_sequence: Some(12),
            sequence: 12,
            is_snapshot: false,
            source_venue: Some(hft_core::VenueId::BINANCE),
            timestamps: Default::default(),
        });
        assert!(book.apply(&crossed).is_err());
        assert!(book.is_ready());
        book.apply(&MarketEvent::Disconnect {
            reason: "sequence gap".to_string(),
            source_venue: Some(hft_core::VenueId::BINANCE),
            symbol: None,
            connection_started_at: None,
        })
        .unwrap();
        assert!(!book.is_ready());
        assert!(book.apply(&delta).is_err());
    }

    #[test]
    fn canonical_book_rejects_a_sequence_gap_without_mutating_state() {
        let symbol = Symbol::new("BTCUSDT");
        let mut book = BinanceBook::default();
        let snapshot = MarketEvent::Snapshot(MarketSnapshot {
            symbol: symbol.clone(),
            timestamp: 1_000,
            bids: vec![BookLevel::new(100.0, 2.0).unwrap()],
            asks: vec![BookLevel::new(101.0, 3.0).unwrap()],
            sequence: 10,
            source_venue: Some(hft_core::VenueId::BINANCE),
            timestamps: Default::default(),
            provider_identity: None,
        });
        book.apply(&snapshot).unwrap();

        let gap = MarketEvent::Update(BookUpdate {
            symbol,
            timestamp: 2_000,
            bids: vec![BookLevel::new(99.0, 4.0).unwrap()],
            asks: Vec::new(),
            first_sequence: Some(12),
            sequence: 12,
            is_snapshot: false,
            source_venue: Some(hft_core::VenueId::BINANCE),
            timestamps: Default::default(),
        });
        assert!(book.apply(&gap).is_err());
        let retained = book
            .apply(&MarketEvent::Update(BookUpdate {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: 2_001,
                bids: Vec::new(),
                asks: Vec::new(),
                first_sequence: Some(11),
                sequence: 11,
                is_snapshot: false,
                source_venue: Some(hft_core::VenueId::BINANCE),
                timestamps: Default::default(),
            }))
            .unwrap()
            .unwrap();
        assert_eq!(retained.bids[0].price, Price::from_f64(100.0).unwrap());
    }

    #[tokio::test]
    #[ignore = "requires live Binance public WebSocket"]
    async fn live_ws_only_mode_delivers_depth_and_realtime_quote() {
        let ws_url = std::env::var("BINANCE_WS_SMOKE_URL")
            .unwrap_or_else(|_| websocket::WS_BASE_URL.to_string());
        let stream = BinanceMarketStream::new().with_ws_base_url(ws_url);
        let mut events = stream
            .subscribe(vec![Symbol::new("BTCUSDT")])
            .await
            .expect("public subscription");

        let (saw_depth, saw_quote, saw_trade) =
            tokio::time::timeout(std::time::Duration::from_secs(15), async move {
                let mut saw_depth = false;
                let mut saw_quote = false;
                let mut saw_trade = false;
                while let Some(event) = events.next().await {
                    match event.expect("valid public event") {
                        MarketEvent::Snapshot(_) => saw_depth = true,
                        MarketEvent::Quote(_) => saw_quote = true,
                        MarketEvent::Trade(_) => saw_trade = true,
                        _ => {}
                    }
                    if saw_depth && saw_quote && saw_trade {
                        break;
                    }
                }
                (saw_depth, saw_quote, saw_trade)
            })
            .await
            .expect("Binance public feed timeout");

        assert!(saw_depth, "expected WebSocket L20 snapshot");
        assert!(saw_quote, "expected real-time bookTicker quote");
        assert!(saw_trade, "expected real-time raw trade");
    }

    #[tokio::test]
    async fn subscribe_instruments_rejects_brokerage_equity_on_spot_adapter() {
        let stream = BinanceMarketStream::new();
        let instrument = InstrumentSpec {
            symbol: Symbol::new("AAPL"),
            venue: hft_core::VenueId::BINANCE_BROKERAGE_EQUITIES,
            asset_class: hft_core::AssetClass::Equity,
            product_type: ProductType::BrokerageEquity,
            regulatory_profile: hft_core::RegulatoryProfile::RestrictedJurisdiction,
            underlying_symbol: Some("AAPL".to_string()),
            issuer: Some("AAPL".to_string()),
            quote_currency: Some("USD".to_string()),
        };

        let result = stream.subscribe_instruments(vec![instrument]).await;
        assert!(matches!(result, Err(err) if err.to_string().contains("equities adapter")));
    }

    #[test]
    fn instrument_product_must_match_spot_or_usdm_mode() {
        let spot = InstrumentSpec::crypto_spot(Symbol::new("BTCUSDT"), hft_core::VenueId::BINANCE);
        let mut perp =
            InstrumentSpec::crypto_spot(Symbol::new("BTCUSDT"), hft_core::VenueId::BINANCE_FUTURES);
        perp.product_type = ProductType::Perp;
        let mut spot_on_futures = spot.clone();
        spot_on_futures.venue = hft_core::VenueId::BINANCE_FUTURES;

        let spot_stream = BinanceMarketStream::new();
        assert!(spot_stream.validate_instrument_product(&spot).is_ok());
        assert!(spot_stream.validate_instrument_product(&perp).is_err());

        let usdm_stream = BinanceMarketStream::new().with_usdm();
        assert!(usdm_stream.validate_instrument_product(&perp).is_ok());
        assert!(usdm_stream.validate_instrument_product(&spot).is_err());
        assert!(usdm_stream
            .validate_instrument_product(&spot_on_futures)
            .is_err());
    }

    #[test]
    fn parser_preserves_explicit_source_venue_for_spot_and_usdm() {
        let futures = hft_core::VenueId::BINANCE_FUTURES;
        let trade = r#"{
            "stream":"btcusdt@trade",
            "data":{"e":"trade","E":123456789,"s":"BTCUSDT","t":12345,
            "p":"45000.00","q":"0.1","T":123456789,"m":false}
        }"#;
        let depth = r#"{
            "stream":"btcusdt@depth",
            "data":{"e":"depthUpdate","E":123456789,"s":"BTCUSDT",
            "U":100,"u":101,"pu":99,"b":[["45000.00","0.1"]],"a":[["45100.00","0.2"]]}
        }"#;
        let kline = r#"{
            "stream":"btcusdt@kline_1m",
            "data":{"e":"kline","E":123456789,"s":"BTCUSDT","k":{
            "t":123456000,"T":123515999,"s":"BTCUSDT","i":"1m","f":1,"L":2,
            "o":"45000.00","c":"45001.00","h":"45002.00","l":"44999.00",
            "v":"1.0","n":2,"x":true,"q":"45000.00","V":"0.5","Q":"22500.00","B":"0"}}
        }"#;
        let quote = br#"{"stream":"btcusdt@bookTicker","data":{"u":7,"s":"BTCUSDT","b":"45000.00","B":"1.0","a":"45001.00","A":"1.0"}}"#;
        let partial = br#"{"stream":"btcusdt@depth20@100ms","data":{"lastUpdateId":101,"bids":[["45000.00","0.1"]],"asks":[["45100.00","0.2"]]}}"#;

        let source_of = |event: MarketEvent| match event {
            MarketEvent::Snapshot(snapshot) => snapshot.source_venue,
            MarketEvent::Update(update) => update.source_venue,
            MarketEvent::Quote(quote) => quote.source_venue,
            MarketEvent::Trade(trade) => trade.source_venue,
            MarketEvent::Bar(bar) => bar.source_venue,
            MarketEvent::Arbitrage(_) | MarketEvent::Disconnect { .. } => None,
        };
        for message in [trade, depth, kline] {
            assert_eq!(
                source_of(
                    MessageConverter::parse_stream_message(message, futures)
                        .unwrap()
                        .expect("parsed Binance event")
                ),
                Some(futures)
            );
        }
        for message in [quote.as_slice(), partial.as_slice()] {
            assert_eq!(
                source_of(
                    MessageConverter::parse_stream_message_bytes(&mut message.to_vec(), futures)
                        .unwrap()
                        .expect("parsed Binance frame")
                ),
                Some(futures)
            );
        }

        let spot_event = MessageConverter::parse_stream_message(trade, hft_core::VenueId::BINANCE)
            .unwrap()
            .expect("parsed Spot event");
        assert_eq!(source_of(spot_event), Some(hft_core::VenueId::BINANCE));
    }

    #[test]
    fn test_capabilities_debug() {
        let caps = BinanceCapabilities::default();
        let debug_str = format!("{:?}", caps);
        assert!(debug_str.contains("BinanceCapabilities"));
        assert!(debug_str.contains("snapshot_crc"));
    }

    #[test]
    fn test_capabilities_clone() {
        let caps = BinanceCapabilities {
            snapshot_crc: false,
            rest_fallback: true,
            auto_reconnect: true,
        };
        let cloned = caps.clone();
        assert_eq!(cloned.snapshot_crc, caps.snapshot_crc);
        assert_eq!(cloned.rest_fallback, caps.rest_fallback);
        assert_eq!(cloned.auto_reconnect, caps.auto_reconnect);
    }

    #[test]
    fn diff_depth_tracker_bridges_snapshot_and_rejects_gap() {
        let symbol = Symbol::new("BTCUSDT");
        let snapshots = vec![MarketSnapshot {
            symbol: symbol.clone(),
            timestamp: 1,
            bids: Vec::new(),
            asks: Vec::new(),
            sequence: 100,
            source_venue: Some(hft_core::VenueId::BINANCE),
            timestamps: Default::default(),

            provider_identity: None,
        }];
        let mut tracker = DepthSequenceTracker::from_snapshots(&snapshots, false);
        let update = |first_sequence, sequence| {
            MarketEvent::Update(BookUpdate {
                symbol: symbol.clone(),
                timestamp: 2,
                bids: Vec::new(),
                asks: Vec::new(),
                first_sequence: Some(first_sequence),
                sequence,
                is_snapshot: false,
                source_venue: Some(hft_core::VenueId::BINANCE),
                timestamps: Default::default(),
            })
        };

        assert!(!tracker
            .validate_and_advance(&update(90, 100), None)
            .unwrap());
        assert!(tracker
            .validate_and_advance(&update(99, 101), None)
            .unwrap());
        assert!(tracker
            .validate_and_advance(&update(103, 103), None)
            .is_err());
    }

    #[test]
    fn usdm_diff_depth_requires_each_pu_to_match_the_previous_u() {
        let symbol = Symbol::new("BTCUSDT");
        let snapshots = vec![MarketSnapshot {
            symbol: symbol.clone(),
            timestamp: 1,
            bids: Vec::new(),
            asks: Vec::new(),
            sequence: 100,
            source_venue: Some(hft_core::VenueId::BINANCE),
            timestamps: Default::default(),

            provider_identity: None,
        }];
        let update = |first_sequence, sequence| {
            MarketEvent::Update(BookUpdate {
                symbol: symbol.clone(),
                timestamp: 2,
                bids: Vec::new(),
                asks: Vec::new(),
                first_sequence: Some(first_sequence),
                sequence,
                is_snapshot: false,
                source_venue: Some(hft_core::VenueId::BINANCE),
                timestamps: Default::default(),
            })
        };
        let mut tracker = DepthSequenceTracker::from_snapshots(&snapshots, true);

        assert!(tracker
            .validate_and_advance(&update(99, 101), Some(98))
            .unwrap());
        assert!(tracker
            .validate_and_advance(&update(102, 103), Some(101))
            .unwrap());
        assert!(tracker
            .validate_and_advance(&update(103, 104), Some(100))
            .is_err());
    }

    #[test]
    fn usdm_rest_snapshot_depth_never_exceeds_one_thousand() {
        assert_eq!(BinanceMarketStream::cap_snapshot_depth(5000, true), 1000);
        assert_eq!(BinanceMarketStream::cap_snapshot_depth(5000, false), 5000);
    }

    #[test]
    fn snapshot_recovery_buffers_depth_only() {
        let update = MarketEvent::Update(BookUpdate {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: 2,
            bids: Vec::new(),
            asks: Vec::new(),
            first_sequence: Some(101),
            sequence: 101,
            is_snapshot: false,
            source_venue: Some(hft_core::VenueId::BINANCE),
            timestamps: Default::default(),
        });
        let quote = MarketEvent::Quote(ports::TopOfBook {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: 2,
            sequence: 101,
            bid: ports::BookLevel::new_unchecked(100.0, 1.0),
            ask: ports::BookLevel::new_unchecked(101.0, 1.0),
            source_venue: Some(hft_core::VenueId::BINANCE),
            timestamps: Default::default(),
        });

        assert!(BinanceMarketStream::buffer_during_snapshot_sync(update).is_some());
        assert!(BinanceMarketStream::buffer_during_snapshot_sync(quote).is_none());
    }

    #[test]
    fn rest_snapshot_cooldown_is_scoped_to_snapshot_fetch() {
        let previous = tokio::time::Instant::now();
        let remaining = BinanceMarketStream::rest_snapshot_cooldown_remaining(Some(previous));

        assert!(remaining > std::time::Duration::ZERO);
        assert!(remaining <= std::time::Duration::from_secs(60));
    }

    #[tokio::test]
    async fn invalidation_discards_queued_old_generation_before_fresh_data() {
        let generation = Arc::new(AtomicU64::new(1));
        let (data_tx, data_rx) = mpsc::channel(2);
        let (control_tx, control_rx) = watch::channel(None);
        let source_venue = hft_core::VenueId::BINANCE_FUTURES;
        let snapshot = |sequence| {
            TrackedMarketEvent::new(MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: sequence,
                bids: Vec::new(),
                asks: Vec::new(),
                sequence,
                source_venue: Some(source_venue),
                timestamps: Default::default(),

                provider_identity: None,
            }))
        };
        data_tx
            .try_send(QueuedMarketEvent {
                generation: 1,
                event: snapshot(1),
            })
            .unwrap();
        publish_invalidation(
            &generation,
            &control_tx,
            "queue overflow".to_string(),
            None,
            false,
        );
        data_tx
            .try_send(QueuedMarketEvent {
                generation: 2,
                event: snapshot(2),
            })
            .unwrap();
        drop(data_tx);
        drop(control_tx);

        let mut stream = multiplex_market_events(data_rx, control_rx, generation, source_venue);
        let Some(Ok(TrackedMarketEvent {
            event:
                MarketEvent::Disconnect {
                    source_venue: disconnect_venue,
                    ..
                },
            ..
        })) = stream.next().await
        else {
            panic!("expected USD-M disconnect after invalidation");
        };
        assert_eq!(disconnect_venue, Some(source_venue));
        let Some(Ok(TrackedMarketEvent {
            event: MarketEvent::Snapshot(snapshot),
            ..
        })) = stream.next().await
        else {
            panic!("expected fresh snapshot after invalidation");
        };
        assert_eq!(snapshot.sequence, 2);
    }

    #[test]
    fn tracked_parser_preserves_receive_to_parse_latency() {
        let received_at = hft_core::monotonic_micros();
        let message = bytes::Bytes::from_static(
            br#"{"stream":"btcusdt@depth20@100ms","data":{"lastUpdateId":101,"bids":[["45000.00","0.1"]],"asks":[["45100.00","0.2"]]}}"#,
        );

        let tracked = BinanceMarketStream::parse_tracked_socket_event(
            message,
            WsMessageMetrics::new(received_at, 0),
            hft_core::VenueId::BINANCE,
        )
        .unwrap()
        .expect("tracked depth event");

        assert!(matches!(tracked.event, MarketEvent::Snapshot(_)));
        assert!(tracked
            .tracker
            .get_measurement(LatencyStage::Parsing)
            .is_some());
    }

    #[test]
    fn tracked_timestamps_keep_depth_e_trade_e_t_and_local_receive_distinct() {
        let received_at_unix_us = 123_456_999_000;
        let parse = |message| {
            BinanceMarketStream::parse_tracked_socket_event(
                bytes::Bytes::from_static(message),
                WsMessageMetrics::new_with_unix(
                    hft_core::monotonic_micros(),
                    received_at_unix_us,
                    0,
                ),
                hft_core::VenueId::BINANCE,
            )
            .unwrap()
            .expect("tracked Binance event")
        };

        let depth = parse(
            br#"{"stream":"btcusdt@depth","data":{"e":"depthUpdate","E":123456789,"s":"BTCUSDT","U":100,"u":101,"pu":99,"b":[["45000.00","0.1"]],"a":[["45100.00","0.2"]]}}"#,
        );
        assert_eq!(depth.previous_update_id, Some(99));
        assert_eq!(
            depth
                .event
                .timestamps()
                .unwrap()
                .exchange_event
                .map(|timestamp| timestamp.as_micros()),
            Some(123456789000)
        );
        assert!(depth.event.timestamps().unwrap().exchange_trade.is_none());
        assert!(depth.event.timestamps().unwrap().local_receive.is_some());
        assert_eq!(depth.into_tracked().previous_sequence, Some(99));

        let partial_depth = parse(
            br#"{"stream":"btcusdt@depth20@100ms","data":{"lastUpdateId":101,"bids":[["45000.00","0.1"]],"asks":[["45100.00","0.2"]]}}"#,
        );
        let MarketEvent::Snapshot(snapshot) = partial_depth.event else {
            panic!("expected partial depth snapshot");
        };
        assert_eq!(snapshot.timestamp, received_at_unix_us);

        let trade = parse(
            br#"{"stream":"btcusdt@trade","data":{"e":"trade","E":123456790,"s":"BTCUSDT","t":12345,"p":"45000.00","q":"0.1","T":123456789,"m":false}}"#,
        );
        assert_eq!(
            trade
                .event
                .timestamps()
                .unwrap()
                .exchange_event
                .map(|timestamp| timestamp.as_micros()),
            Some(123456790000)
        );
        assert_eq!(
            trade
                .event
                .timestamps()
                .unwrap()
                .exchange_trade
                .map(|timestamp| timestamp.as_micros()),
            Some(123456789000)
        );

        let ticker = parse(
            br#"{"stream":"btcusdt@bookTicker","data":{"u":400900217,"s":"BTCUSDT","b":"25.35190000","B":"31.21000000","a":"25.36520000","A":"40.66000000"}}"#,
        );
        assert!(ticker.event.timestamps().unwrap().exchange_event.is_none());
        assert!(ticker.event.timestamps().unwrap().exchange_trade.is_none());
        let local_receive = ticker
            .event
            .timestamps()
            .unwrap()
            .local_receive
            .expect("local receive timestamp");
        let MarketEvent::Quote(quote) = ticker.event else {
            panic!("expected bookTicker quote");
        };
        assert_eq!(quote.timestamp, local_receive.as_micros());

        let kline = parse(
            br#"{"stream":"btcusdt@kline_1m","data":{"e":"kline","E":123456791,"s":"BTCUSDT","k":{"t":123456000,"T":123515999,"s":"BTCUSDT","i":"1m","f":100,"L":200,"o":"45000.00","c":"45001.00","h":"45002.00","l":"44999.00","v":"1.0","n":10,"x":true,"q":"45000.0","V":"0.5","Q":"22500.0","B":"0"}}}"#,
        );
        assert_eq!(
            kline
                .event
                .timestamps()
                .unwrap()
                .exchange_event
                .map(|timestamp| timestamp.as_micros()),
            Some(123456791000)
        );
        assert_eq!(
            kline
                .event
                .timestamps()
                .unwrap()
                .local_receive
                .map(|timestamp| timestamp.as_micros()),
            Some(received_at_unix_us)
        );
    }
}
