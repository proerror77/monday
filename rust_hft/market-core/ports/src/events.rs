//! 統一事件模型 - 穩定契約

use hft_core::latency::LatencyTracker;
use hft_core::*;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

static CLIENT_ORDER_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// 訂單簿檔位
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BookLevel {
    pub price: Price,
    pub quantity: Quantity,
}

impl BookLevel {
    pub fn new(price: f64, quantity: f64) -> Result<Self, rust_decimal::Error> {
        Ok(Self {
            price: Price::from_f64(price)?,
            quantity: Quantity::from_f64(quantity)?,
        })
    }

    /// 便利方法 - 實際交易中應該避免 unwrap
    pub fn new_unchecked(price: f64, quantity: f64) -> Self {
        Self {
            price: Price::from_f64(price).expect("Invalid price"),
            quantity: Quantity::from_f64(quantity).expect("Invalid quantity"),
        }
    }
}

/// Provider identity attached to a full orderbook image when the venue exposes
/// one. The fields remain optional on the generic snapshot because many CEX
/// feeds do not provide a provider-level market or book hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderBookIdentity {
    pub market: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub book_hash: Option<String>,
}

/// 市場快照事件
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketSnapshot {
    pub symbol: Symbol,
    /// Legacy ordering/staleness projection; not a latency-evidence timestamp.
    pub timestamp: Timestamp,
    pub bids: Vec<BookLevel>, // 按價格降序
    pub asks: Vec<BookLevel>, // 按價格升序
    pub sequence: u64,        // 序號，檢測缺口用
    /// 來源交易所（Phase 1 重構：顯式 venue 語義）
    #[serde(default)]
    pub source_venue: Option<VenueId>,
    #[serde(default)]
    pub timestamps: MarketDataTimestamps,
    /// Raw provider market/hash identity for this complete book image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_identity: Option<ProviderBookIdentity>,
    /// True when produced by a synthetic overlay rather than an authoritative venue feed.
    #[serde(default)]
    pub is_synthetic: bool,
}

/// 訂單簿增量更新
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookUpdate {
    pub symbol: Symbol,
    /// Legacy ordering/staleness projection; Binance maps exchange event time `E` here.
    pub timestamp: Timestamp,
    pub bids: Vec<BookLevel>, // 變更的檔位
    pub asks: Vec<BookLevel>,
    /// First sequence covered by this delta. Feeds that expose only a monotonic update ID leave
    /// this unset; the engine then rejects stale IDs but does not invent a contiguity guarantee.
    #[serde(default)]
    pub first_sequence: Option<u64>,
    pub sequence: u64,
    pub is_snapshot: bool, // true=快照，false=增量
    /// 來源交易所（Phase 1 重構：顯式 venue 語義）
    #[serde(default)]
    pub source_venue: Option<VenueId>,
    #[serde(default)]
    pub timestamps: MarketDataTimestamps,
    /// True when produced by a synthetic overlay rather than an authoritative venue feed.
    #[serde(default)]
    pub is_synthetic: bool,
}

/// Sequence-tagged best bid/ask update.
///
/// This is intentionally separate from `BookUpdate`: a BBO feed does not describe which
/// deeper levels were removed, so treating it as an L2 delta would corrupt the local book.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopOfBook {
    pub symbol: Symbol,
    /// Legacy ordering/staleness projection; feeds without `E` map local receive time here.
    pub timestamp: Timestamp,
    pub sequence: u64,
    pub bid: BookLevel,
    pub ask: BookLevel,
    #[serde(default)]
    pub source_venue: Option<VenueId>,
    #[serde(default)]
    pub timestamps: MarketDataTimestamps,
}

/// Binance aggregate-trade identity carried alongside the normalized trade.
///
/// A regular `@trade` event leaves this metadata absent. An `@aggTrade` event
/// must preserve all three exchange IDs so consumers do not mistake a raw
/// trade ID for an aggregate range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AggregateTradeMetadata {
    pub aggregate_trade_id: u64,
    pub first_trade_id: u64,
    pub last_trade_id: u64,
    pub is_buyer_maker: bool,
}

/// 交易事件
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Trade {
    pub symbol: Symbol,
    /// Legacy ordering/staleness projection; Binance maps exchange trade time `T` here.
    pub timestamp: Timestamp,
    pub price: Price,
    pub quantity: Quantity,
    pub side: Side, // 市場角度：買/賣
    pub trade_id: String,
    /// 來源交易所（Phase 1 重構：顯式 venue 語義）
    #[serde(default)]
    pub source_venue: Option<VenueId>,
    #[serde(default)]
    pub timestamps: MarketDataTimestamps,
    /// Present only when the source event is Binance `@aggTrade`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregate: Option<AggregateTradeMetadata>,
}

/// 聚合K線
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AggregatedBar {
    pub symbol: Symbol,
    pub interval_ms: u64,
    pub open_time: Timestamp,
    pub close_time: Timestamp,
    pub open: Price,
    pub high: Price,
    pub low: Price,
    pub close: Price,
    pub volume: Quantity,
    /// Quote-asset turnover for the bar (e.g. Bybit `turnover` in USDT), when provided by the venue.
    #[serde(default)]
    pub quote_volume: Option<rust_decimal::Decimal>,
    pub trade_count: u32,
    /// 來源交易所（Phase 1 重構：顯式 venue 語義）
    #[serde(default)]
    pub source_venue: Option<VenueId>,
    #[serde(default)]
    pub timestamps: MarketDataTimestamps,
}

/// Forced liquidation observation normalized across perpetual venues.
///
/// Intentionally separate from `Trade` so forced liquidations never contaminate
/// bar aggregation, trade-through fill models, or order-book state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiquidationEvent {
    pub symbol: Symbol,
    /// Legacy ordering/staleness projection in microseconds (exchange event time when available).
    pub timestamp: Timestamp,
    pub price: Price,
    pub quantity: Quantity,
    /// Raw venue side before direction normalization (`Side::Sell` on Binance `!forceOrder`
    /// and `Side::Buy` on Bybit `allLiquidation` both represent long liquidations).
    pub raw_side: Side,
    /// Normalized direction: `true` = long position liquidated (forced sell),
    /// `false` = short position liquidated (forced buy).
    pub is_long_liquidation: bool,
    #[serde(default)]
    pub source_venue: Option<VenueId>,
    #[serde(default)]
    pub timestamps: MarketDataTimestamps,
}

/// Perpetual ticker auxiliary metadata event (`open_interest_usd`, `mark_price`, `index_price`).
///
/// Separate from `Quote` / `Snapshot` / `Trade` so auxiliary metadata updates never contaminate
/// L2 orderbooks, trade-through fill models, or bar aggregation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TickerMetaEvent {
    pub symbol: Symbol,
    /// Ordering timestamp in microseconds (exchange event time when available).
    pub timestamp: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_interest_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark_price: Option<Price>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_price: Option<Price>,
    /// Live perpetual funding rate as a raw decimal fraction (e.g. `0.0001` = `+1.0 bps`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funding_rate: Option<f64>,
    /// Exchange next funding settlement UTC timestamp in milliseconds, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_funding_time_ms: Option<u64>,
    /// Exchange funding settlement interval in hours (e.g. `4.0` or `8.0`), when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funding_interval_hours: Option<f64>,
    /// Trailing 24h quote turnover in USD, when reported on ticker stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turnover_24h_usd: Option<f64>,
    #[serde(default)]
    pub source_venue: Option<VenueId>,
    #[serde(default)]
    pub timestamps: MarketDataTimestamps,
}

/// 統一市場事件
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MarketEvent {
    Snapshot(MarketSnapshot),
    Update(BookUpdate),
    Quote(TopOfBook),
    Trade(Trade),
    Bar(AggregatedBar),
    Liquidation(LiquidationEvent),
    TickerMeta(TickerMetaEvent),
    Arbitrage(ArbitrageOpportunity),
    Disconnect {
        reason: String,
        #[serde(default)]
        source_venue: Option<VenueId>,
        #[serde(default)]
        symbol: Option<Symbol>,
        /// Wall-clock start of the connection/reconnect attempt associated
        /// with this invalidation, when the adapter can prove it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection_started_at: Option<Timestamp>,
    },
}

impl MarketEvent {
    /// Compatibility timestamp for ordering and staleness only; never use for latency evidence.
    #[inline]
    pub fn ordering_timestamp_us(&self) -> Option<Timestamp> {
        match self {
            Self::Snapshot(snapshot) => Some(snapshot.timestamp),
            Self::Update(update) => Some(update.timestamp),
            Self::Quote(quote) => Some(quote.timestamp),
            Self::Trade(trade) => Some(trade.timestamp),
            Self::Bar(bar) => Some(bar.close_time),
            Self::Liquidation(liq) => Some(liq.timestamp),
            Self::TickerMeta(meta) => Some(meta.timestamp),
            Self::Arbitrage(arbitrage) => Some(arbitrage.timestamp),
            Self::Disconnect { .. } => None,
        }
    }

    pub fn timestamps(&self) -> Option<&MarketDataTimestamps> {
        match self {
            Self::Snapshot(snapshot) => Some(&snapshot.timestamps),
            Self::Update(update) => Some(&update.timestamps),
            Self::Quote(quote) => Some(&quote.timestamps),
            Self::Trade(trade) => Some(&trade.timestamps),
            Self::Bar(bar) => Some(&bar.timestamps),
            Self::Liquidation(liq) => Some(&liq.timestamps),
            Self::TickerMeta(meta) => Some(&meta.timestamps),
            _ => None,
        }
    }

    pub fn timestamps_mut(&mut self) -> Option<&mut MarketDataTimestamps> {
        match self {
            Self::Snapshot(snapshot) => Some(&mut snapshot.timestamps),
            Self::Update(update) => Some(&mut update.timestamps),
            Self::Quote(quote) => Some(&mut quote.timestamps),
            Self::Trade(trade) => Some(&mut trade.timestamps),
            Self::Bar(bar) => Some(&mut bar.timestamps),
            Self::Liquidation(liq) => Some(&mut liq.timestamps),
            Self::TickerMeta(meta) => Some(&mut meta.timestamps),
            _ => None,
        }
    }
}

/// 帶延遲追蹤的市場事件 - 用於端到端延遲測量
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedMarketEvent {
    /// 市場事件本身
    pub event: MarketEvent,
    /// 延遲追蹤器
    pub tracker: LatencyTracker,
    /// Venue sequence predecessor when the source protocol exposes one (Binance `pu`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_sequence: Option<u64>,
}

impl TrackedMarketEvent {
    /// Track an adapter's event-publish boundary. This cohort is not WS receive latency.
    pub fn new(event: MarketEvent) -> Self {
        let mut tracker = LatencyTracker::new();
        tracker.capture_boundary = LatencyCaptureBoundary::AdapterPublish;
        Self {
            event,
            tracker,
            previous_sequence: None,
        }
    }

    /// Track REST snapshot completion separately from userspace WS message delivery.
    pub fn from_snapshot_completion(event: MarketEvent) -> Self {
        let mut tracker = LatencyTracker::new();
        tracker.capture_boundary = LatencyCaptureBoundary::SnapshotCompletion;
        Self {
            event,
            tracker,
            previous_sequence: None,
        }
    }

    /// 從指定時間創建帶追蹤的市場事件
    pub fn from_time(event: MarketEvent, origin_time: u64) -> Self {
        Self {
            event,
            tracker: LatencyTracker::from_time(origin_time),
            previous_sequence: None,
        }
    }

    /// 記錄延遲階段
    pub fn record_stage(&mut self, stage: hft_core::latency::LatencyStage) {
        self.tracker.record_stage(stage);
    }

    /// 獲取事件的 symbol（輔助方法）
    pub fn symbol(&self) -> Option<&Symbol> {
        match &self.event {
            MarketEvent::Snapshot(s) => Some(&s.symbol),
            MarketEvent::Update(u) => Some(&u.symbol),
            MarketEvent::Quote(q) => Some(&q.symbol),
            MarketEvent::Trade(t) => Some(&t.symbol),
            MarketEvent::Bar(b) => Some(&b.symbol),
            MarketEvent::Liquidation(l) => Some(&l.symbol),
            MarketEvent::TickerMeta(t) => Some(&t.symbol),
            MarketEvent::Arbitrage(arb) => Some(&arb.symbol),
            MarketEvent::Disconnect { symbol, .. } => symbol.as_ref(),
        }
    }
}

/// 未結訂單狀態 (用於對賬)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenOrder {
    pub order_id: OrderId,
    #[serde(default)]
    pub client_order_id: Option<String>,
    pub symbol: Symbol,
    pub side: Side,
    pub order_type: OrderType,
    pub original_quantity: Quantity,
    pub remaining_quantity: Quantity,
    pub filled_quantity: Quantity,
    pub price: Option<Price>,
    pub status: OrderStatus,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// A read-only authoritative order identity that can be cancelled by the venue adapter.
///
/// Some venues expose conditional/algo orders through a separate endpoint and they cannot be
/// represented by Monday's standard `OrderType` without misclassifying them.  These references
/// keep the venue-native type and cancellation identity visible to reconciliation/control-plane
/// callers while leaving order submission semantics unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancellableOrderRef {
    pub order_id: OrderId,
    #[serde(default)]
    pub client_order_id: Option<String>,
    pub symbol: Symbol,
    pub order_type: String,
    #[serde(default)]
    pub algo_id: Option<u64>,
}

/// 訂單狀態
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OrderStatus {
    /// The local state cannot be reconciled with an authoritative venue
    /// report. Unknown is fail-closed and must not be treated as filled.
    Unknown,
    /// 新訂單，等待確認
    New,
    /// 已確認，等待成交（OMS 層使用）
    Acknowledged,
    /// 已確認，等待成交（交易所回報）
    Accepted,
    /// 部分成交
    PartiallyFilled,
    /// Cancel was rejected because the venue reports the order unknown or already filled;
    /// exposure remains open until an authoritative fill, cancel, or reconciliation settles it.
    PendingFill,
    /// 完全成交
    Filled,
    /// 已撤銷
    Canceled,
    /// 已拒絕
    Rejected,
    /// 過期
    Expired,
    /// 已替換
    Replaced,
}

/// 訂單意圖 (下單前)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderIntent {
    pub symbol: Symbol,
    #[serde(default)]
    pub asset_class: AssetClass,
    #[serde(default)]
    pub product_type: ProductType,
    #[serde(default)]
    pub compliance_context: ComplianceContext,
    pub side: Side,
    pub quantity: Quantity,
    pub order_type: OrderType,
    pub price: Option<Price>, // Limit 訂單必填
    pub time_in_force: TimeInForce,
    pub strategy_id: String,
    /// 目標交易所（Phase 1 重構：可插拔路由）
    /// None = 由 Router 決策，Some = 指定交易所
    #[serde(default)]
    pub target_venue: Option<VenueId>,
}

/// Core order specification shared by [`OrderIntent`] constructors.
#[derive(Debug, Clone)]
pub struct OrderIntentSpec {
    pub symbol: Symbol,
    pub side: Side,
    pub quantity: Quantity,
    pub order_type: OrderType,
    pub price: Option<Price>,
    pub time_in_force: TimeInForce,
    pub strategy_id: String,
}

impl OrderIntent {
    pub fn crypto_spot(spec: OrderIntentSpec, target_venue: Option<VenueId>) -> Self {
        Self {
            symbol: spec.symbol,
            asset_class: AssetClass::Crypto,
            product_type: ProductType::Spot,
            compliance_context: ComplianceContext::default(),
            side: spec.side,
            quantity: spec.quantity,
            order_type: spec.order_type,
            price: spec.price,
            time_in_force: spec.time_in_force,
            strategy_id: spec.strategy_id,
            target_venue,
        }
    }

    pub fn tokenized_security_spot(mut self, compliance_context: ComplianceContext) -> Self {
        self.asset_class = AssetClass::TokenizedSecurity;
        self.product_type = ProductType::TokenizedSecuritySpot;
        self.compliance_context = compliance_context;
        self
    }

    pub fn prediction_market(spec: OrderIntentSpec, target_venue: VenueId) -> Self {
        Self {
            symbol: spec.symbol,
            asset_class: AssetClass::PredictionMarket,
            product_type: ProductType::PredictionMarket,
            compliance_context: ComplianceContext::default(),
            side: spec.side,
            quantity: spec.quantity,
            order_type: spec.order_type,
            price: spec.price,
            time_in_force: spec.time_in_force,
            strategy_id: spec.strategy_id,
            target_venue: Some(target_venue),
        }
    }
}

/// Process-local monotonic evidence carried with one execution intent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionTiming {
    #[serde(default)]
    pub intent_emitted_mono_us: Option<u64>,
    #[serde(default)]
    pub risk_completed_mono_us: Option<u64>,
    /// Separate causality provenance; absent unless the source is a receive-latency cohort.
    #[serde(default)]
    pub source_market_receive_wall_us: Option<Timestamp>,
    #[serde(default)]
    pub source_market_capture_boundary: LatencyCaptureBoundary,
}

/// One submission outcome plus proven userspace boundaries. `None` means unavailable evidence.
#[derive(Debug)]
pub struct ExecutionSubmissionAttempt {
    pub outcome: HftResult<OrderId>,
    pub userspace_write_started_mono_us: Option<u64>,
    pub userspace_write_returned_mono_us: Option<u64>,
    pub response_received_mono_us: Option<u64>,
}

impl ExecutionSubmissionAttempt {
    pub fn without_transport_timing(outcome: HftResult<OrderId>) -> Self {
        Self {
            outcome,
            userspace_write_started_mono_us: None,
            userspace_write_returned_mono_us: None,
            response_received_mono_us: None,
        }
    }
}

/// OrderIntent 的生命週期元資料。
///
/// 策略仍可輸出穩定的 `OrderIntent`；live/paper/shadow 路徑在進入風控或
/// 執行隊列前用這層 envelope 判斷過期、來源簿是否已被更新、以及本地等待
/// 是否超過策略允許的最大延遲。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderIntentLifecycle {
    pub created_ts: Timestamp,
    pub valid_until: Timestamp,
    pub source_book_seq: Option<u64>,
    pub source_feature_ts: Option<Timestamp>,
    pub max_latency_us: Option<u64>,
    pub max_slippage_bps: Option<i32>,
    /// Signed deployment ceiling consumed again at the final execution boundary.
    #[serde(default)]
    pub max_order_notional: Option<rust_decimal::Decimal>,
    /// Signed deployment quantity ceiling consumed again at the final execution boundary.
    #[serde(default)]
    pub max_order_quantity: Option<rust_decimal::Decimal>,
    #[serde(default)]
    pub reduce_only: bool,
    #[serde(skip, default)]
    pub timing: ExecutionTiming,
    /// Executable quote captured by the engine immediately before risk review.
    #[serde(skip, default)]
    pub arrival_price: Option<Price>,
}

impl Default for OrderIntentLifecycle {
    fn default() -> Self {
        Self {
            created_ts: 0,
            valid_until: Timestamp::MAX,
            source_book_seq: None,
            source_feature_ts: None,
            max_latency_us: None,
            max_slippage_bps: None,
            max_order_notional: None,
            max_order_quantity: None,
            reduce_only: false,
            timing: ExecutionTiming::default(),
            arrival_price: None,
        }
    }
}

impl OrderIntentLifecycle {
    pub fn new(created_ts: Timestamp, valid_until: Timestamp) -> Self {
        Self {
            created_ts,
            valid_until,
            ..Self::default()
        }
    }

    pub fn is_expired_at(&self, now: Timestamp) -> bool {
        now >= self.valid_until
    }

    pub fn is_stale_for_book_seq(&self, latest_book_seq: u64) -> bool {
        self.source_book_seq
            .is_some_and(|source_seq| latest_book_seq != source_seq)
    }

    pub fn latency_us_at(&self, now: Timestamp) -> u64 {
        now.saturating_sub(self.created_ts)
    }

    pub fn validate_pre_risk(
        &self,
        now: Timestamp,
        latest_book_seq: Option<u64>,
    ) -> Result<(), OrderIntentRejectReason> {
        self.validate(now, latest_book_seq)
    }

    pub fn validate_pre_execution(
        &self,
        now: Timestamp,
        latest_book_seq: Option<u64>,
    ) -> Result<(), OrderIntentRejectReason> {
        self.validate(now, latest_book_seq)
    }

    fn validate(
        &self,
        now: Timestamp,
        latest_book_seq: Option<u64>,
    ) -> Result<(), OrderIntentRejectReason> {
        if self.is_expired_at(now) {
            return Err(OrderIntentRejectReason::Expired {
                now,
                valid_until: self.valid_until,
            });
        }

        if let (Some(source_book_seq), Some(latest_book_seq)) =
            (self.source_book_seq, latest_book_seq)
        {
            if latest_book_seq != source_book_seq {
                return Err(OrderIntentRejectReason::SourceBookStale {
                    source_book_seq,
                    latest_book_seq,
                });
            }
        }

        if let Some(max_latency_us) = self.max_latency_us {
            let elapsed_us = self.latency_us_at(now);
            if elapsed_us > max_latency_us {
                return Err(OrderIntentRejectReason::MaxLatencyExceeded {
                    now,
                    created_ts: self.created_ts,
                    elapsed_us,
                    max_latency_us,
                });
            }
        }

        Ok(())
    }
}

/// Runtime-owned executable-side quote. A serialized intent cannot supply trusted market data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionPriceReference {
    pub venue: VenueId,
    pub symbol: Symbol,
    pub side: Side,
    pub price: Price,
    pub book_sequence: u64,
    pub received_at: LocalReceiveTimestamp,
}

/// Selected by the trusted execution adapter, never by an order or serialized caller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExecutionPriceProtection {
    #[default]
    CanonicalBook,
    /// The adapter obtains and enforces its own authenticated executable-quote protocol.
    VenueQuote,
}

/// 帶生命週期的下單意圖。這是策略輸出和風控/執行邊界之間的兼容 envelope，
/// 不改動既有 Strategy trait。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderIntentEnvelope {
    pub intent: OrderIntent,
    pub lifecycle: OrderIntentLifecycle,
    /// Stable idempotency key generated once before the intent enters execution.
    #[serde(default)]
    pub client_order_id: String,
    /// Canonical runtime account identity. The worker rejects missing, unbound, or mismatched
    /// identities before adapter entry; `None` is retained only for historical decoding.
    #[serde(default)]
    pub account_id: Option<AccountId>,
    /// Rebuilt from the canonical market reader at runtime, never deserialized from a caller.
    #[serde(skip)]
    pub price_reference: Option<ExecutionPriceReference>,
    /// Venue/instrument identity of the decision book; distinct from the execution leg's book.
    #[serde(skip)]
    pub source_book_identity: Option<VenueSymbol>,
}

impl OrderIntentEnvelope {
    pub fn new(intent: OrderIntent, lifecycle: OrderIntentLifecycle) -> Self {
        let sequence = CLIENT_ORDER_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let client_order_id = format!("h{:x}{:x}", lifecycle.created_ts, sequence);
        Self {
            intent,
            lifecycle,
            client_order_id,
            account_id: None,
            price_reference: None,
            source_book_identity: None,
        }
    }

    pub fn with_client_order_id(mut self, client_order_id: impl Into<String>) -> Self {
        self.client_order_id = client_order_id.into();
        self
    }

    pub fn with_account_id(mut self, account_id: AccountId) -> Self {
        self.account_id = Some(account_id);
        self
    }

    pub fn into_inner(self) -> OrderIntent {
        self.intent
    }

    pub fn validate_pre_risk(
        &self,
        now: Timestamp,
        latest_book_seq: Option<u64>,
    ) -> Result<(), OrderIntentRejectReason> {
        self.lifecycle.validate_pre_risk(now, latest_book_seq)?;
        self.validate_order_limits()
    }

    pub fn validate_pre_execution(
        &self,
        now: Timestamp,
        latest_book_seq: Option<u64>,
    ) -> Result<(), OrderIntentRejectReason> {
        self.lifecycle
            .validate_pre_execution(now, latest_book_seq)?;
        self.validate_order_limits()
    }

    /// Prediction venues keep optional ceilings at the shared canonical-book queue.
    /// CEX adapters use the strict gate directly, regardless of the intent's target venue.
    pub fn validate_canonical_book_pre_execution(
        &self,
        now: Timestamp,
        latest_book_seq: Option<u64>,
    ) -> Result<(), OrderIntentRejectReason> {
        if matches!(
            self.intent.target_venue,
            Some(VenueId::POLYMARKET | VenueId::BINANCE_PREDICTION | VenueId::PREDICT_FUN)
        ) {
            self.validate_pre_execution(now, latest_book_seq)?;
            self.validate_slippage_reference(now, self.price_reference.as_ref())
        } else {
            self.validate_cex_pre_execution(now, latest_book_seq)
        }
    }

    pub fn validate_cex_pre_execution(
        &self,
        now: Timestamp,
        latest_book_seq: Option<u64>,
    ) -> Result<(), OrderIntentRejectReason> {
        self.validate_pre_execution(now, latest_book_seq)?;
        if self.lifecycle.max_slippage_bps.is_none() {
            return Err(OrderIntentRejectReason::MissingMaxSlippage);
        }
        if self.lifecycle.max_order_notional.is_none() {
            return Err(OrderIntentRejectReason::MissingMaxOrderNotional);
        }
        if self.lifecycle.max_order_quantity.is_none() {
            return Err(OrderIntentRejectReason::MissingMaxOrderQuantity);
        }
        self.validate_slippage_reference(now, self.price_reference.as_ref())
    }

    /// Bound the venue-enforced limit against a fresh, instrument-bound executable quote.
    /// This is pre-trade price protection, not a claim about fill probability or market impact.
    pub fn validate_slippage_reference(
        &self,
        now: Timestamp,
        reference: Option<&ExecutionPriceReference>,
    ) -> Result<(), OrderIntentRejectReason> {
        let Some(max_slippage_bps) = self.lifecycle.max_slippage_bps else {
            return Ok(());
        };
        if !(1..=10_000).contains(&max_slippage_bps) {
            return Err(OrderIntentRejectReason::InvalidMaxSlippage { max_slippage_bps });
        }
        let reference = reference.ok_or(OrderIntentRejectReason::MissingSlippageReference)?;
        if self.intent.target_venue != Some(reference.venue)
            || self.intent.symbol != reference.symbol
            || self.intent.side != reference.side
            || reference.price.0 <= rust_decimal::Decimal::ZERO
        {
            return Err(OrderIntentRejectReason::SlippageReferenceMismatch);
        }
        let lifetime = self.lifecycle.max_latency_us.or_else(|| {
            (self.lifecycle.valid_until != Timestamp::MAX)
                .then(|| {
                    self.lifecycle
                        .valid_until
                        .checked_sub(self.lifecycle.created_ts)
                })
                .flatten()
        });
        let max_age_us = lifetime
            .filter(|age| *age > 0)
            .ok_or(OrderIntentRejectReason::MissingSlippageReferenceLifetime)?;
        let received_at = reference.received_at.as_micros();
        if received_at == 0
            || now
                .checked_sub(received_at)
                .is_none_or(|age| age > max_age_us)
        {
            return Err(OrderIntentRejectReason::SlippageReferenceExpired {
                now,
                received_at,
                max_age_us,
            });
        }
        // A market order's price field is not an exchange-enforced limit. Never silently
        // convert its type or accept an unprotected order under a signed price ceiling.
        let limit = self
            .intent
            .price
            .filter(|price| {
                self.intent.order_type == OrderType::Limit && price.0 > rust_decimal::Decimal::ZERO
            })
            .ok_or(OrderIntentRejectReason::SlippageUnprotectedOrder)?;
        let adverse = match self.intent.side {
            Side::Buy => limit.0.checked_sub(reference.price.0),
            Side::Sell => reference.price.0.checked_sub(limit.0),
        }
        .and_then(|difference| difference.checked_mul(rust_decimal::Decimal::from(10_000)))
        .ok_or(OrderIntentRejectReason::SlippageUnprotectedOrder)?;
        let allowed = reference
            .price
            .0
            .checked_mul(rust_decimal::Decimal::from(max_slippage_bps))
            .ok_or(OrderIntentRejectReason::SlippageUnprotectedOrder)?;
        if adverse > allowed {
            return Err(OrderIntentRejectReason::MaxSlippageExceeded {
                max_slippage_bps,
                reference_price: reference.price,
                order_price: limit,
            });
        }
        Ok(())
    }

    fn validate_order_limits(&self) -> Result<(), OrderIntentRejectReason> {
        if let Some(max_order_quantity) = self.lifecycle.max_order_quantity {
            if max_order_quantity <= rust_decimal::Decimal::ZERO {
                return Err(OrderIntentRejectReason::InvalidMaxOrderQuantity {
                    max_order_quantity,
                });
            }
            let order_quantity = self.intent.quantity.0;
            if order_quantity > max_order_quantity {
                return Err(OrderIntentRejectReason::MaxOrderQuantityExceeded {
                    order_quantity,
                    max_order_quantity,
                });
            }
        }

        let Some(max_order_notional) = self.lifecycle.max_order_notional else {
            return Ok(());
        };
        if max_order_notional <= rust_decimal::Decimal::ZERO {
            return Err(OrderIntentRejectReason::InvalidMaxOrderNotional { max_order_notional });
        }
        let Some(price) = self.intent.price else {
            return Err(OrderIntentRejectReason::OrderNotionalUnpriceable { max_order_notional });
        };
        let Some(order_notional) = self.intent.quantity.0.checked_mul(price.0) else {
            return Err(OrderIntentRejectReason::OrderNotionalUnpriceable { max_order_notional });
        };
        if !self.lifecycle.reduce_only && order_notional > max_order_notional {
            return Err(OrderIntentRejectReason::MaxOrderNotionalExceeded {
                order_notional,
                max_order_notional,
            });
        }
        Ok(())
    }
}

/// OrderIntent envelope 被風控或執行前置 gate 拒絕的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderIntentRejectReason {
    InvalidMaxSlippage {
        max_slippage_bps: i32,
    },
    MissingMaxSlippage,
    MissingSlippageReference,
    SourceBookUnavailable,
    SlippageReferenceMismatch,
    MissingSlippageReferenceLifetime,
    SlippageReferenceExpired {
        now: Timestamp,
        received_at: Timestamp,
        max_age_us: u64,
    },
    SlippageUnprotectedOrder,
    MaxSlippageExceeded {
        max_slippage_bps: i32,
        reference_price: Price,
        order_price: Price,
    },
    Expired {
        now: Timestamp,
        valid_until: Timestamp,
    },
    SourceBookStale {
        source_book_seq: u64,
        latest_book_seq: u64,
    },
    MaxLatencyExceeded {
        now: Timestamp,
        created_ts: Timestamp,
        elapsed_us: u64,
        max_latency_us: u64,
    },
    InvalidMaxOrderNotional {
        max_order_notional: rust_decimal::Decimal,
    },
    MissingMaxOrderNotional,
    OrderNotionalUnpriceable {
        max_order_notional: rust_decimal::Decimal,
    },
    MaxOrderNotionalExceeded {
        order_notional: rust_decimal::Decimal,
        max_order_notional: rust_decimal::Decimal,
    },
    InvalidMaxOrderQuantity {
        max_order_quantity: rust_decimal::Decimal,
    },
    MissingMaxOrderQuantity,
    MaxOrderQuantityExceeded {
        order_quantity: rust_decimal::Decimal,
        max_order_quantity: rust_decimal::Decimal,
    },
}

/// 執行事件 (下單後回報)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ExecutionEvent {
    /// 新下單事件（用於在引擎內註冊訂單元資料）
    /// 來源：ExecutionWorker 在下單成功後立即派發（Paper/Live 通用）
    OrderNew {
        order_id: OrderId,
        #[serde(default)]
        client_order_id: Option<String>,
        /// Canonical account identity resolved by the execution worker.
        #[serde(default)]
        account_id: Option<AccountId>,
        symbol: Symbol,
        side: Side,
        quantity: Quantity,
        /// 原始意圖中的價格（Market 單通常為 None，會在引擎層補全）
        requested_price: Option<Price>,
        /// Executable quote captured when a marketable intent entered execution.
        #[serde(default)]
        arrival_price: Option<Price>,
        timestamp: Timestamp,
        /// 目標交易場（若可推斷，由執行路由器或 worker 填充）
        #[serde(default)]
        venue: Option<VenueId>,
        /// 策略實例 ID（便於對帳/追蹤）
        #[serde(default)]
        strategy_id: String,
    },
    /// 訂單確認
    OrderAck {
        order_id: OrderId,
        timestamp: Timestamp,
    },
    /// 成交回報
    Fill {
        order_id: OrderId,
        price: Price,
        quantity: Quantity,
        timestamp: Timestamp,
        fill_id: String,
    },
    /// Venue-confirmed trading fee charged for a fill. `amount` is a positive quote-currency cost.
    FeeCharged {
        order_id: OrderId,
        amount: rust_decimal::Decimal,
        timestamp: Timestamp,
        fill_id: String,
    },
    /// 訂單拒絕
    OrderReject {
        order_id: OrderId,
        reason: String,
        timestamp: Timestamp,
    },
    /// 訂單完成 (完全成交)
    OrderCompleted {
        order_id: OrderId,
        final_price: Price,
        total_filled: Quantity,
        timestamp: Timestamp,
    },
    /// 訂單撤銷確認
    OrderCanceled {
        order_id: OrderId,
        timestamp: Timestamp,
    },
    /// Order cancellation rejected by venue or execution adapter.
    CancelRejected {
        order_id: OrderId,
        #[serde(default)]
        client_order_id: Option<String>,
        reason: String,
        kind: CancelRejectKind,
        timestamp: Timestamp,
    },
    /// 訂單修改確認
    OrderModified {
        order_id: OrderId,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
        timestamp: Timestamp,
    },
    /// 餘額更新 (私有流)
    BalanceUpdate {
        asset: String,
        balance: Quantity,
        timestamp: Timestamp,
    },
    /// Local monotonic evidence captured by the private-stream producer before parsing fan-out.
    /// It is diagnostic side-band data and not an order-state transition.
    PrivateOrderTiming {
        order_id: OrderId,
        kind: PrivateOrderEventKind,
        received_mono_us: u64,
    },
    /// Completed local order-lifecycle spans emitted after private-stream timing is joined to the
    /// original intent and userspace write. Diagnostic only; it is not an order-state transition.
    OrderLifecycleTiming {
        order_id: OrderId,
        observed_at: Timestamp,
        write_to_private_ack_us: Option<u64>,
        write_to_private_report_us: Option<u64>,
        intent_to_private_report_us: Option<u64>,
    },
    /// 連線狀態
    ConnectionStatus {
        connected: bool,
        timestamp: Timestamp,
    },
    /// A newly attached execution-report consumer must stay fail-closed until it reaches the
    /// matching `ExecutionStreamSynchronized` marker. Older ready events already in the adapter
    /// backlog cannot clear this barrier. `stream_id` must be non-zero, unique for the lifetime of
    /// the process, and strictly increase for each later generation (process-global monotonic is
    /// sufficient). The worker uses `0` as its unseen sentinel and this ordering prevents an old
    /// consumer backlog from overwriting a newer replacement-stream barrier.
    ExecutionStreamBarrier {
        stream_id: u64,
        timestamp: Timestamp,
    },
    /// Tail marker appended after the adapter's pre-existing report backlog for one stream attach.
    ExecutionStreamSynchronized {
        stream_id: u64,
        connected: bool,
        timestamp: Timestamp,
    },
    /// The transport may still be connected, but one or more private events were missed. Order
    /// intake becomes fail-closed immediately. An adapter that supports in-process recovery must
    /// follow this with a newer monotonic Barrier/Synchronized generation; otherwise recovery is
    /// explicitly restart-required and the worker remains closed.
    ReconciliationRequired {
        reason: String,
        timestamp: Timestamp,
    },
}

/// Classification of a venue or adapter cancel rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CancelRejectKind {
    /// Venue reported the order unknown or already filled/closed (e.g., Binance `-2011`, Bybit `110001`).
    AlreadyFilledOrUnknown,
    /// Transient transport, timeout, or rate-limit failure; the order likely remains open.
    TransientOrRateLimit,
    /// Any other explicit cancel rejection; retain open state for retry or reconciliation.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrivateOrderEventKind {
    Ack,
    Report,
}

/// 套利機會事件
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArbitrageOpportunity {
    /// 基礎交易品種（不包含交易所前綴）
    pub symbol: Symbol,
    /// 提供最佳買價的交易所
    pub bid_venue: VenueId,
    /// 提供最佳賣價的交易所
    pub ask_venue: VenueId,
    pub spread_bps: Bps,
    pub max_quantity: Quantity,
    pub timestamp: Timestamp,
}

/// 風控告警事件
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskAlert {
    pub alert_type: RiskAlertType,
    pub description: String,
    pub severity: AlertSeverity,
    pub timestamp: Timestamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RiskAlertType {
    PositionLimit,
    Drawdown,
    Latency,
    OrderRate,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AlertSeverity {
    Info,
    Warning,
    Critical,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lifecycle(created_ts: Timestamp, valid_until: Timestamp) -> OrderIntentLifecycle {
        OrderIntentLifecycle::new(created_ts, valid_until)
    }

    #[test]
    fn lifecycle_rejects_expired_intent() {
        let lifecycle = lifecycle(1_000, 1_100);

        assert_eq!(
            lifecycle.validate_pre_risk(1_100, None),
            Err(OrderIntentRejectReason::Expired {
                now: 1_100,
                valid_until: 1_100,
            })
        );
    }

    #[test]
    fn lifecycle_rejects_stale_book_source() {
        let mut lifecycle = lifecycle(1_000, 2_000);
        lifecycle.source_book_seq = Some(42);

        assert_eq!(
            lifecycle.validate_pre_execution(1_100, Some(43)),
            Err(OrderIntentRejectReason::SourceBookStale {
                source_book_seq: 42,
                latest_book_seq: 43,
            })
        );
        assert_eq!(
            lifecycle.validate_pre_execution(1_100, Some(1)),
            Err(OrderIntentRejectReason::SourceBookStale {
                source_book_seq: 42,
                latest_book_seq: 1,
            }),
            "a reset or regressed book sequence is not the original decision book"
        );
    }

    #[test]
    fn lifecycle_rejects_max_latency_exceeded() {
        let mut lifecycle = lifecycle(1_000, 2_000);
        lifecycle.max_latency_us = Some(25);

        assert_eq!(
            lifecycle.validate_pre_execution(1_026, None),
            Err(OrderIntentRejectReason::MaxLatencyExceeded {
                now: 1_026,
                created_ts: 1_000,
                elapsed_us: 26,
                max_latency_us: 25,
            })
        );
    }

    #[test]
    fn lifecycle_accepts_current_intent() {
        let mut lifecycle = lifecycle(1_000, 1_100);
        lifecycle.source_book_seq = Some(42);
        lifecycle.max_latency_us = Some(25);

        assert_eq!(lifecycle.validate_pre_risk(1_025, Some(42)), Ok(()));
    }

    #[test]
    fn envelope_rejects_order_above_signed_notional_ceiling() {
        let mut lifecycle = lifecycle(1_000, 2_000);
        lifecycle.max_order_notional = Some(rust_decimal::Decimal::from(100));
        let account_id = AccountId("binance-testnet".to_string());
        let envelope = OrderIntentEnvelope::new(
            OrderIntent::crypto_spot(
                OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity(rust_decimal::Decimal::from(11)),
                    order_type: OrderType::Limit,
                    price: Some(Price(rust_decimal::Decimal::from(10))),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "bounded".to_string(),
                },
                Some(VenueId::BINANCE_SPOT),
            ),
            lifecycle,
        )
        .with_account_id(account_id.clone());

        assert_eq!(envelope.account_id, Some(account_id));

        assert_eq!(
            envelope.validate_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::MaxOrderNotionalExceeded {
                order_notional: rust_decimal::Decimal::from(110),
                max_order_notional: rust_decimal::Decimal::from(100),
            })
        );
    }

    #[test]
    fn envelope_rejects_order_above_signed_quantity_ceiling() {
        let mut lifecycle = lifecycle(1_000, 2_000);
        lifecycle.max_order_quantity = Some(rust_decimal::Decimal::from(10));
        let envelope = OrderIntentEnvelope::new(
            OrderIntent::crypto_spot(
                OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity(rust_decimal::Decimal::from(11)),
                    order_type: OrderType::Limit,
                    price: Some(Price(rust_decimal::Decimal::from(5))),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "quantity-bounded".to_string(),
                },
                Some(VenueId::BINANCE_SPOT),
            ),
            lifecycle,
        );

        assert_eq!(
            envelope.validate_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::MaxOrderQuantityExceeded {
                order_quantity: rust_decimal::Decimal::from(11),
                max_order_quantity: rust_decimal::Decimal::from(10),
            })
        );
    }

    #[test]
    fn signed_notional_ceiling_fails_closed_without_an_executable_price() {
        let mut lifecycle = lifecycle(1_000, 2_000);
        lifecycle.max_order_notional = Some(rust_decimal::Decimal::from(100));
        let envelope = OrderIntentEnvelope::new(
            OrderIntent::crypto_spot(
                OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity(rust_decimal::Decimal::ONE),
                    order_type: OrderType::Market,
                    price: None,
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "bounded".to_string(),
                },
                Some(VenueId::BINANCE_SPOT),
            ),
            lifecycle,
        );

        assert_eq!(
            envelope.validate_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::OrderNotionalUnpriceable {
                max_order_notional: rust_decimal::Decimal::from(100),
            })
        );
    }

    #[test]
    fn signed_slippage_ceiling_rejects_missing_reference_before_execution() {
        let mut lifecycle = lifecycle(1_000, 2_000);
        lifecycle.max_slippage_bps = Some(25);
        lifecycle.max_order_notional = Some(rust_decimal::Decimal::from(10_000));
        lifecycle.max_order_quantity = Some(rust_decimal::Decimal::from(10));
        let envelope = OrderIntentEnvelope::new(
            OrderIntent::crypto_spot(
                OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity(rust_decimal::Decimal::ONE),
                    order_type: OrderType::Limit,
                    price: Some(Price(rust_decimal::Decimal::from(100))),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "slippage-bounded".to_string(),
                },
                Some(VenueId::BINANCE_SPOT),
            ),
            lifecycle,
        );

        assert_eq!(
            envelope.validate_cex_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::MissingSlippageReference)
        );
    }

    #[test]
    fn cex_envelope_does_not_treat_missing_size_or_slippage_as_allow() {
        let mut lifecycle = lifecycle(1_000, 2_000);
        let envelope = OrderIntentEnvelope::new(
            OrderIntent::crypto_spot(
                OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity(rust_decimal::Decimal::ONE),
                    order_type: OrderType::Limit,
                    price: Some(Price(rust_decimal::Decimal::from(100))),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "unbounded".to_string(),
                },
                Some(VenueId::BINANCE_SPOT),
            ),
            lifecycle,
        );
        assert_eq!(
            envelope.validate_cex_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::MissingMaxSlippage)
        );

        lifecycle.max_slippage_bps = Some(25);
        lifecycle.max_order_quantity = Some(rust_decimal::Decimal::from(10));
        let quantity_only = OrderIntentEnvelope::new(
            OrderIntent::crypto_spot(
                OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity(rust_decimal::Decimal::ONE),
                    order_type: OrderType::Limit,
                    price: Some(Price(rust_decimal::Decimal::from(100))),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "quantity-only".to_string(),
                },
                Some(VenueId::BINANCE_SPOT),
            ),
            lifecycle,
        );
        assert_eq!(
            quantity_only.validate_cex_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::MissingMaxOrderNotional)
        );

        lifecycle.max_order_notional = Some(rust_decimal::Decimal::from(10_000));
        lifecycle.max_order_quantity = None;
        let notional_only = OrderIntentEnvelope::new(
            OrderIntent::crypto_spot(
                OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity(rust_decimal::Decimal::ONE),
                    order_type: OrderType::Limit,
                    price: Some(Price(rust_decimal::Decimal::from(100))),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "notional-only".to_string(),
                },
                Some(VenueId::BINANCE_SPOT),
            ),
            lifecycle,
        );
        assert_eq!(
            notional_only.validate_cex_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::MissingMaxOrderQuantity)
        );
    }

    #[test]
    fn prediction_envelope_does_not_inherit_cex_ceiling_fail_closed() {
        let lifecycle = lifecycle(1_000, 2_000);
        let envelope = OrderIntentEnvelope::new(
            OrderIntent::crypto_spot(
                OrderIntentSpec {
                    symbol: Symbol::new("123"),
                    side: Side::Buy,
                    quantity: Quantity(rust_decimal::Decimal::ONE),
                    order_type: OrderType::Limit,
                    price: Some(Price(rust_decimal::Decimal::from(65))),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "prediction".to_string(),
                },
                Some(VenueId::POLYMARKET),
            ),
            lifecycle,
        );
        assert_eq!(
            envelope.validate_canonical_book_pre_execution(1_100, None),
            Ok(())
        );
        assert_eq!(
            envelope.validate_cex_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::MissingMaxSlippage)
        );
    }

    #[test]
    fn canonical_book_keeps_cex_missing_ceiling_rejections() {
        for venue in [
            None,
            Some(VenueId::BINANCE),
            Some(VenueId::BINANCE_SPOT),
            Some(VenueId::BINANCE_FUTURES),
            Some(VenueId::BYBIT),
            Some(VenueId::HYPERLIQUID),
            Some(VenueId::LIGHTER),
            Some(VenueId::MOCK),
            Some(VenueId(u16::MAX)),
        ] {
            for missing in [
                OrderIntentRejectReason::MissingMaxSlippage,
                OrderIntentRejectReason::MissingMaxOrderNotional,
                OrderIntentRejectReason::MissingMaxOrderQuantity,
            ] {
                let mut envelope = slippage_envelope(Side::Buy, rust_decimal::Decimal::from(100));
                envelope.intent.target_venue = venue;
                match missing {
                    OrderIntentRejectReason::MissingMaxSlippage => {
                        envelope.lifecycle.max_slippage_bps = None;
                    }
                    OrderIntentRejectReason::MissingMaxOrderNotional => {
                        envelope.lifecycle.max_order_notional = None;
                    }
                    _ => envelope.lifecycle.max_order_quantity = None,
                }
                assert_eq!(
                    envelope.validate_canonical_book_pre_execution(1_100, None),
                    Err(missing),
                    "canonical-book gate for {venue:?}"
                );
            }
        }
    }

    #[test]
    fn prediction_canonical_book_enforces_configured_ceilings() {
        for venue in [
            VenueId::POLYMARKET,
            VenueId::BINANCE_PREDICTION,
            VenueId::PREDICT_FUN,
        ] {
            let mut envelope = slippage_envelope(Side::Buy, rust_decimal::Decimal::from(100));
            envelope.intent.target_venue = Some(venue);
            envelope.lifecycle.max_order_notional = None;
            envelope.lifecycle.max_order_quantity = None;
            let mut reference = envelope.price_reference.take().unwrap();
            reference.venue = venue;
            assert_eq!(
                envelope.validate_canonical_book_pre_execution(1_100, None),
                Err(OrderIntentRejectReason::MissingSlippageReference)
            );
            envelope.price_reference = Some(reference);
            assert_eq!(
                envelope.validate_canonical_book_pre_execution(1_100, None),
                Ok(())
            );

            envelope.lifecycle.max_order_notional = Some(rust_decimal::Decimal::from(99));
            assert!(matches!(
                envelope.validate_canonical_book_pre_execution(1_100, None),
                Err(OrderIntentRejectReason::MaxOrderNotionalExceeded { .. })
            ));
            envelope.lifecycle.max_order_notional = None;
            envelope.lifecycle.max_order_quantity = Some(rust_decimal::Decimal::new(9, 1));
            assert!(matches!(
                envelope.validate_canonical_book_pre_execution(1_100, None),
                Err(OrderIntentRejectReason::MaxOrderQuantityExceeded { .. })
            ));
            envelope.lifecycle.max_order_quantity = None;
            envelope.intent.price = Some(Price(rust_decimal::Decimal::new(10_026, 2)));
            assert!(matches!(
                envelope.validate_canonical_book_pre_execution(1_100, None),
                Err(OrderIntentRejectReason::MaxSlippageExceeded { .. })
            ));
        }
    }

    fn slippage_envelope(side: Side, price: rust_decimal::Decimal) -> OrderIntentEnvelope {
        let mut lifecycle = lifecycle(1_000, 2_000);
        lifecycle.max_slippage_bps = Some(25);
        lifecycle.max_order_notional = Some(rust_decimal::Decimal::from(10_000));
        lifecycle.max_order_quantity = Some(rust_decimal::Decimal::from(10));
        let mut envelope = OrderIntentEnvelope::new(
            OrderIntent::crypto_spot(
                OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side,
                    quantity: Quantity(rust_decimal::Decimal::ONE),
                    order_type: OrderType::Limit,
                    price: Some(Price(price)),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "bounded".to_string(),
                },
                Some(VenueId::BINANCE_SPOT),
            ),
            lifecycle,
        );
        envelope.price_reference = Some(ExecutionPriceReference {
            venue: VenueId::BINANCE_SPOT,
            symbol: Symbol::new("BTCUSDT"),
            side,
            price: Price(rust_decimal::Decimal::from(100)),
            book_sequence: 7,
            received_at: LocalReceiveTimestamp::new(1_000),
        });
        envelope
    }

    #[test]
    fn signed_slippage_ceiling_is_directional_and_includes_exact_boundary() {
        use rust_decimal::Decimal;
        for (side, allowed, rejected, favourable) in [
            (
                Side::Buy,
                Decimal::new(10_025, 2),
                Decimal::new(100_251, 3),
                Decimal::from(99),
            ),
            (
                Side::Sell,
                Decimal::new(9_975, 2),
                Decimal::new(99_749, 3),
                Decimal::from(101),
            ),
        ] {
            assert_eq!(
                slippage_envelope(side, allowed).validate_cex_pre_execution(1_100, None),
                Ok(())
            );
            assert_eq!(
                slippage_envelope(side, favourable).validate_cex_pre_execution(1_100, None),
                Ok(())
            );
            assert!(matches!(
                slippage_envelope(side, rejected).validate_cex_pre_execution(1_100, None),
                Err(OrderIntentRejectReason::MaxSlippageExceeded { .. })
            ));
        }
    }

    #[test]
    fn signed_slippage_rejects_stale_future_and_mismatched_quotes() {
        let valid = slippage_envelope(Side::Buy, rust_decimal::Decimal::from(100));
        for received_at in [1, 1_101] {
            let mut envelope = valid.clone();
            envelope.price_reference.as_mut().unwrap().received_at =
                LocalReceiveTimestamp::new(received_at);
            assert!(matches!(
                envelope.validate_cex_pre_execution(1_100, None),
                Err(OrderIntentRejectReason::SlippageReferenceExpired { .. })
            ));
        }
        let mut wrong_symbol = valid.clone();
        wrong_symbol.price_reference.as_mut().unwrap().symbol = Symbol::new("ETHUSDT");
        let mut wrong_side = valid.clone();
        wrong_side.price_reference.as_mut().unwrap().side = Side::Sell;
        let mut wrong_venue = valid.clone();
        wrong_venue.intent.target_venue = Some(VenueId::MOCK);
        for envelope in [wrong_symbol, wrong_side, wrong_venue] {
            assert_eq!(
                envelope.validate_cex_pre_execution(1_100, None),
                Err(OrderIntentRejectReason::SlippageReferenceMismatch)
            );
        }
    }

    #[test]
    fn signed_slippage_does_not_treat_market_price_field_as_price_protection() {
        let mut envelope = slippage_envelope(Side::Buy, rust_decimal::Decimal::from(100));
        envelope.intent.order_type = OrderType::Market;
        assert_eq!(
            envelope.validate_cex_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::SlippageUnprotectedOrder)
        );
        envelope.intent.order_type = OrderType::Limit;
        envelope.lifecycle.valid_until = Timestamp::MAX;
        assert_eq!(
            envelope.validate_cex_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::MissingSlippageReferenceLifetime)
        );
        envelope.lifecycle.max_latency_us = Some(200);
        assert_eq!(envelope.validate_cex_pre_execution(1_100, None), Ok(()));
    }

    #[test]
    fn reduce_only_close_exempt_from_max_order_notional_while_keeping_slippage_and_opening_cap() {
        let mut opening = slippage_envelope(Side::Buy, rust_decimal::Decimal::from(100));
        opening.intent.quantity = Quantity(rust_decimal::Decimal::new(2551, 3)); // 2.551 * 100 = $255.10
        opening.lifecycle.max_order_notional = Some(rust_decimal::Decimal::from(250));
        opening.lifecycle.reduce_only = false;
        assert!(matches!(
            opening.validate_cex_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::MaxOrderNotionalExceeded { .. })
        ));

        // Winning $255.10 TP SELL (`reduce_only = true`) must NOT be blocked by $250 entry notional cap!
        let mut winning_tp = slippage_envelope(Side::Sell, rust_decimal::Decimal::from(100));
        winning_tp.intent.quantity = Quantity(rust_decimal::Decimal::new(2551, 3));
        winning_tp.lifecycle.max_order_notional = Some(rust_decimal::Decimal::from(250));
        winning_tp.lifecycle.reduce_only = true;
        assert_eq!(winning_tp.validate_cex_pre_execution(1_100, None), Ok(()));

        // Slippage protection and invalid/unpriceable checks remain enforced on reduce_only closes!
        let mut bad_slippage_close = winning_tp.clone();
        bad_slippage_close.intent.price = Some(Price(rust_decimal::Decimal::from(90)));
        assert!(matches!(
            bad_slippage_close.validate_cex_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::MaxSlippageExceeded { .. })
        ));

        let mut invalid_cap_close = winning_tp.clone();
        invalid_cap_close.lifecycle.max_order_notional = Some(rust_decimal::Decimal::ZERO);
        assert!(matches!(
            invalid_cap_close.validate_cex_pre_execution(1_100, None),
            Err(OrderIntentRejectReason::InvalidMaxOrderNotional { .. })
        ));
    }
}
