//! 核心 traits - 適配器實現的穩定契約

use crate::events::*;
use crate::venue_capabilities::{
    RejectEscalationOutcome, SubmitRejectContext, VenueExecutionCapabilities,
};
use async_trait::async_trait;
use futures::{Stream, StreamExt};
use hft_core::*;
use serde::{Deserialize, Serialize};
use std::pin::Pin;
use std::sync::Arc;

/// 裝箱的事件流
pub type BoxStream<T> = Pin<Box<dyn Stream<Item = HftResult<T>> + Send>>;

/// 連線健康狀態
#[derive(Debug, Clone)]
pub struct ConnectionHealth {
    pub connected: bool,
    pub latency_ms: Option<f64>,
    pub last_heartbeat: Timestamp,
}

/// 市場數據流接口 (公有行情)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TradeStreamMode {
    /// Raw `@trade` prints are the authoritative OHLCV source.
    #[default]
    Raw,
    /// Aggregate `@aggTrade` prints are the authoritative OHLCV source.
    Aggregate,
    /// Both channels are subscribed; raw prints remain authoritative.
    Both,
    /// No trade channel is subscribed.
    None,
}

/// Delivery error returned by [`TrackedMarketEventSink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketSinkError {
    /// Engine ring buffer is temporarily full.
    Full,
    /// Downstream engine or bridge has shut down or dropped the consumer.
    Closed,
}

/// Direct lock-free push target for market-data adapters, bypassing intermediate `mpsc` +
/// `async_stream` + `AdapterBridge` relay tasks to write directly into the engine SPSC ring.
pub trait TrackedMarketEventSink: Send + 'static {
    /// Non-blocking fast path into the engine's SPSC ring buffer.
    fn try_push(&mut self, event: TrackedMarketEvent) -> Result<(), MarketSinkError>;

    /// Lossless async push that waits for ring space or exits cleanly on shutdown.
    fn push_lossless<'a>(
        &'a mut self,
        event: TrackedMarketEvent,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), MarketSinkError>> + Send + 'a>>;

    /// Returns `true` once shutdown has been requested or the consumer dropped.
    fn is_closed(&self) -> bool;

    /// Returns a `'static` future that resolves once shutdown is requested.
    /// Callers can pin this once outside the hot WS loop for zero per-frame allocation.
    fn closed(&self) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>;
}

#[async_trait]
pub trait MarketStream: Send + Sync {
    /// Declare which trade channel the stream actually subscribes to so the
    /// downstream bar consumer can select one authoritative OHLCV source.
    fn trade_stream_mode(&self) -> TradeStreamMode {
        TradeStreamMode::Raw
    }

    /// Declares whether this stream supports [`Self::start_direct_ingestion`] directly into the
    /// engine's lock-free SPSC ring buffer without intermediate `mpsc` / `async_stream` hops.
    fn supports_direct_ingestion(&self) -> bool {
        false
    }

    /// Spawns a direct ingestion task pushing tracked events straight into `sink`.
    /// Only called when [`Self::supports_direct_ingestion`] returns `true`.
    async fn start_direct_ingestion(
        &self,
        _symbols: Vec<Symbol>,
        _sink: Box<dyn TrackedMarketEventSink>,
    ) -> HftResult<()> {
        Err(HftError::Config(
            "market stream does not support direct SPSC ingestion".to_string(),
        ))
    }

    /// Product-aware variant of [`Self::start_direct_ingestion`].
    async fn start_direct_ingestion_instruments(
        &self,
        instruments: Vec<InstrumentSpec>,
        sink: Box<dyn TrackedMarketEventSink>,
    ) -> HftResult<()> {
        let symbols = instruments
            .into_iter()
            .map(|instrument| instrument.symbol)
            .collect();
        self.start_direct_ingestion(symbols, sink).await
    }

    /// 訂閱指定品種，返回統一事件流
    async fn subscribe(&self, symbols: Vec<Symbol>) -> HftResult<BoxStream<MarketEvent>>;

    /// Latency-aware stream. Adapters with WS-library complete-message timing override this;
    /// the default is explicitly tagged as adapter publish and excluded from receive cohorts.
    async fn subscribe_tracked(
        &self,
        symbols: Vec<Symbol>,
    ) -> HftResult<BoxStream<TrackedMarketEvent>> {
        let stream = self.subscribe(symbols).await?;
        Ok(Box::pin(
            stream.map(|result| result.map(TrackedMarketEvent::new)),
        ))
    }

    /// 訂閱帶產品語義的品種。默認降級到 symbol-only，具體 adapter 可覆寫。
    async fn subscribe_instruments(
        &self,
        instruments: Vec<InstrumentSpec>,
    ) -> HftResult<BoxStream<MarketEvent>> {
        let symbols = instruments
            .into_iter()
            .map(|instrument| instrument.symbol)
            .collect();
        self.subscribe(symbols).await
    }

    async fn subscribe_tracked_instruments(
        &self,
        instruments: Vec<InstrumentSpec>,
    ) -> HftResult<BoxStream<TrackedMarketEvent>> {
        let symbols = instruments
            .into_iter()
            .map(|instrument| instrument.symbol)
            .collect();
        self.subscribe_tracked(symbols).await
    }

    /// 健康檢查
    async fn health(&self) -> ConnectionHealth;

    /// 開始連線
    async fn connect(&mut self) -> HftResult<()>;

    /// 斷開連線
    async fn disconnect(&mut self) -> HftResult<()>;
}

/// 執行客戶端接口 (私有流 + 下單)
#[async_trait]
pub trait ExecutionClient: Send + Sync {
    fn price_protection(&self) -> ExecutionPriceProtection {
        ExecutionPriceProtection::CanonicalBook
    }

    /// Declares this adapter's authoritative execution capability profile.
    fn execution_capabilities(&self) -> VenueExecutionCapabilities {
        VenueExecutionCapabilities::for_venue(VenueId::MOCK)
    }
    /// 下單 (live/mock 實現不同)
    async fn place_order(&mut self, intent: OrderIntent) -> HftResult<OrderId>;

    /// Idempotent live-order boundary. Adapters should forward `client_order_id` to the venue.
    async fn place_order_envelope(&mut self, envelope: &OrderIntentEnvelope) -> HftResult<OrderId> {
        envelope
            .validate_cex_pre_execution(hft_core::now_micros(), None)
            .map_err(|reason| {
                HftError::Execution(format!("execution envelope rejected: {reason:?}"))
            })?;
        self.place_order(envelope.intent.clone()).await
    }

    /// Placement with adapter-proven userspace boundaries. The default explicitly supplies no
    /// transport evidence instead of timing the outer async call and mislabeling it as a write.
    async fn place_order_envelope_traced(
        &mut self,
        envelope: &OrderIntentEnvelope,
    ) -> ExecutionSubmissionAttempt {
        ExecutionSubmissionAttempt::without_transport_timing(
            self.place_order_envelope(envelope).await,
        )
    }

    /// Declares whether this adapter safely supports concurrent `&self` order placement and
    /// cancellation over a pipelined transport (for example, a multiplexed WebSocket order
    /// channel with request-ID correlation). Adapters that return `true` MUST override
    /// `place_order_envelope_traced_concurrent` and `cancel_order_concurrent` without racing
    /// on shared submission timing or mutable connection state.
    fn supports_concurrent_dispatch(&self) -> bool {
        false
    }

    /// Concurrent `&self` traced order placement for adapters with
    /// `supports_concurrent_dispatch() == true`.
    async fn place_order_envelope_traced_concurrent(
        &self,
        _envelope: &OrderIntentEnvelope,
    ) -> ExecutionSubmissionAttempt {
        ExecutionSubmissionAttempt::without_transport_timing(Err(HftError::SubmissionNotAttempted(
            "execution client does not support concurrent order placement".to_string(),
        )))
    }

    /// 帶 VenueSpec 校驗的下單
    async fn place_order_with_spec(
        &mut self,
        intent: OrderIntent,
        _venue_spec: Option<&VenueSpec>,
    ) -> HftResult<OrderId> {
        // 默認實現：調用普通下單方法 (向後兼容)
        self.place_order(intent).await
    }

    /// 撤單
    async fn cancel_order(&mut self, order_id: &OrderId) -> HftResult<()>;

    /// Concurrent `&self` cancellation for adapters with `supports_concurrent_dispatch() == true`.
    async fn cancel_order_concurrent(&self, _order_id: &OrderId) -> HftResult<()> {
        Err(HftError::Config(
            "execution client does not support concurrent order cancellation".to_string(),
        ))
    }

    /// 修改訂單並返回修改後目前有效的 venue order id。
    ///
    /// In-place amend implementations return the existing id. Cancel/resubmit
    /// implementations must return the newly created venue id so callers can
    /// update canonical order identity and preserve the previous id in history.
    async fn modify_order(
        &mut self,
        order_id: &OrderId,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
    ) -> HftResult<OrderId>;

    /// 執行回報流 (填充、ACK、拒絕等)
    async fn execution_stream(&self) -> HftResult<BoxStream<ExecutionEvent>>;

    /// Whether normal completion is part of this client's execution-stream contract.
    /// Live venue adapters must keep the default fail-closed behavior.
    fn execution_stream_may_complete(&self) -> bool {
        false
    }

    /// Returns true only for Monday's in-process simulated adapter. Simulated Paper/Shadow runs
    /// do not represent an external account and therefore do not enter real-account admission.
    fn is_simulated_execution(&self) -> bool {
        false
    }

    /// Confirms that the engine has applied a generation-tagged synchronization marker and every
    /// earlier execution report to OMS, portfolio, and risk state. Live adapters may keep their
    /// placement gate closed until this acknowledgement arrives.
    fn acknowledge_execution_stream_applied(&self, _stream_id: u64) {}

    /// 獲取未結訂單列表 (用於對賬)
    async fn list_open_orders(&self) -> HftResult<Vec<OpenOrder>>;

    /// Enumerate venue-native open-order identities that the control plane can cancel.
    ///
    /// Standard orders are normally covered by `list_open_orders`; adapters with a separate
    /// conditional/algo order surface override this method so reconciliation cannot report a
    /// protected order as an empty or complete standard snapshot.
    async fn list_cancellable_orders(&self) -> HftResult<Vec<CancellableOrderRef>> {
        Ok(Vec::new())
    }

    /// 獲取帳戶餘額 (用於餘額同步)
    async fn get_balance(&self) -> HftResult<Vec<AccountBalance>> {
        Err(HftError::Config(
            "execution client does not support authoritative balance snapshots".to_string(),
        ))
    }

    /// Declares how this client represents account holdings. A Spot wallet is an asset inventory,
    /// not a derivatives position; unknown clients remain fail-closed.
    fn asset_inventory_capability(&self) -> AssetInventoryCapability {
        if self.supports_position_snapshot() {
            AssetInventoryCapability::PositionSnapshotRequired
        } else {
            AssetInventoryCapability::Unsupported
        }
    }

    /// Converts one authoritative wallet snapshot into the declared asset-level inventory.
    /// The worker passes the same snapshot used for balance reconciliation so a receipt never
    /// combines two wallet reads.
    fn asset_inventory_from_balances(
        &self,
        balances: &[AccountBalance],
    ) -> HftResult<Vec<AssetInventoryRecord>> {
        balances
            .iter()
            .cloned()
            .map(AssetInventoryRecord::try_from)
            .collect()
    }

    /// Whether this client can return an account-level position snapshot.
    fn supports_position_snapshot(&self) -> bool {
        false
    }

    /// Fetches current venue positions for account inspection and reconciliation.
    async fn get_positions(&self) -> HftResult<Vec<Position>> {
        Err(HftError::Config(
            "execution client does not support authoritative position snapshots".to_string(),
        ))
    }

    /// Whether this client can return a recent authoritative fill snapshot.
    fn supports_recent_fills_snapshot(&self) -> bool {
        false
    }

    /// Fetches recent account fills. Adapters must page until their venue reports completion.
    async fn list_recent_fills(&self) -> HftResult<Vec<AccountFill>> {
        Err(HftError::Config(
            "execution client does not support recent fill snapshots".to_string(),
        ))
    }

    /// 連線管理
    async fn connect(&mut self) -> HftResult<()>;
    async fn disconnect(&mut self) -> HftResult<()>;
    async fn health(&self) -> ConnectionHealth;
}

/// 帳戶餘額信息（從交易所同步）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountBalance {
    /// 資產名稱 (如 USDT, BTC)
    pub asset: String,
    /// 可用餘額
    pub available: rust_decimal::Decimal,
    /// 凍結餘額（掛單佔用）
    pub frozen: rust_decimal::Decimal,
    /// 總餘額
    pub total: rust_decimal::Decimal,
    /// 估值（以報價幣計價，如 USD）
    pub usd_value: Option<rust_decimal::Decimal>,
}

/// Typed asset-level inventory used for Spot reconciliation. This is deliberately not a
/// `Position`: the venue's asset identity and available/locked amounts remain intact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssetInventoryRecord {
    pub asset: String,
    pub available: rust_decimal::Decimal,
    pub locked: rust_decimal::Decimal,
    pub total: rust_decimal::Decimal,
    pub usd_value: Option<rust_decimal::Decimal>,
}

impl AssetInventoryRecord {
    pub fn validate(&self) -> HftResult<()> {
        if self.asset.trim().is_empty() {
            return Err(HftError::Parse(
                "asset inventory has an empty asset".to_string(),
            ));
        }
        if self.available < rust_decimal::Decimal::ZERO
            || self.locked < rust_decimal::Decimal::ZERO
            || self.total < rust_decimal::Decimal::ZERO
        {
            return Err(HftError::Parse(format!(
                "asset inventory {} contains a negative amount",
                self.asset
            )));
        }
        if self.available + self.locked != self.total {
            return Err(HftError::Parse(format!(
                "asset inventory {} does not balance available + locked = total",
                self.asset
            )));
        }
        if self.total != rust_decimal::Decimal::ZERO
            && self
                .usd_value
                .is_none_or(|value| value < rust_decimal::Decimal::ZERO)
        {
            return Err(HftError::Parse(format!(
                "asset inventory {} is missing a non-negative valuation",
                self.asset
            )));
        }
        Ok(())
    }
}

impl TryFrom<AccountBalance> for AssetInventoryRecord {
    type Error = HftError;

    fn try_from(balance: AccountBalance) -> HftResult<Self> {
        let record = Self {
            asset: balance.asset,
            available: balance.available,
            locked: balance.frozen,
            total: balance.total,
            usd_value: balance.usd_value,
        };
        record.validate()?;
        Ok(record)
    }
}

/// Explicit account-holdings capability. Unsupported/unknown is never healthy by inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AssetInventoryCapability {
    PositionSnapshotRequired,
    AuthoritativeAssetInventory { product_type: ProductType },
    Unsupported,
}

/// The only executable environments. Paper is deliberately not an account admission state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountExecutionEnvironment {
    Testnet,
    Live,
}

/// Authoritative account status as observed from the venue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountReadbackState {
    Enabled,
    Restricted,
    Disabled,
}

/// Opaque, externally read-back account facts. Identifiers link an audit record without carrying
/// credential material or raw exchange responses through the execution path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountExternalReadback {
    pub state: AccountReadbackState,
    pub balances: Vec<AccountBalance>,
    pub capability: AccountCapability,
    pub regional_compliance_attestation_id: String,
    pub receipt_id: String,
    pub evidence_digest: String,
    pub validated_at: Timestamp,
    pub valid_until: Timestamp,
}

/// Runtime-owned admission record required before an intent can reach an execution adapter.
/// `credential_reference` is an opaque secret-manager reference; credential values never belong
/// in this contract.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountExecutionAdmission {
    pub account_id: AccountId,
    pub venue: VenueId,
    pub product_type: ProductType,
    pub environment: AccountExecutionEnvironment,
    pub credential_reference: String,
    pub readback: AccountExternalReadback,
    pub max_order_notional: rust_decimal::Decimal,
    pub max_open_orders: usize,
    pub kill_switch_active: bool,
    pub ready: bool,
}

/// Account-level fill record used by control-plane inspection and REST catch-up.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountFill {
    pub fill_id: String,
    pub order_id: OrderId,
    pub symbol: Symbol,
    pub side: Side,
    pub price: Price,
    pub quantity: Quantity,
    pub fee: Option<rust_decimal::Decimal>,
    pub timestamp: Timestamp,
}

/// 帳戶視圖 (策略決策用)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountView {
    /// Account identity supplied by the runtime's account-snapshot publisher.
    #[serde(default)]
    pub account_id: Option<AccountId>,
    /// Runtime-owned bStocks admission evidence keyed by venue, product, and symbol.
    /// Strategy-supplied `OrderIntent` evidence is never an authorization source.
    #[serde(default)]
    pub tokenized_securities_attestations:
        std::collections::HashMap<InstrumentKey, TokenizedSecuritiesRuntimeAttestation>,
    /// Local asset-level inventory model. Wallet assets are never coerced into `positions`.
    #[serde(default)]
    pub asset_inventory: std::collections::HashMap<String, AssetInventoryRecord>,
    pub cash_balance: rust_decimal::Decimal,
    pub positions: std::collections::HashMap<Symbol, Position>,
    pub unrealized_pnl: rust_decimal::Decimal,
    pub realized_pnl: rust_decimal::Decimal,
    /// 高水位標記 (帳戶權益歷史最高值)
    pub high_water_mark: rust_decimal::Decimal,
    /// 當前回撤百分比 ((high_water_mark - equity) / high_water_mark * 100)
    pub drawdown_pct: f64,
    /// 歷史最大回撤百分比
    pub max_drawdown_pct: f64,
    /// 會話開始時間 (微秒時間戳)
    pub session_start_us: u64,
}

impl Default for AccountView {
    fn default() -> Self {
        Self {
            account_id: None,
            tokenized_securities_attestations: std::collections::HashMap::new(),
            asset_inventory: std::collections::HashMap::new(),
            cash_balance: rust_decimal::Decimal::ZERO,
            positions: std::collections::HashMap::new(),
            unrealized_pnl: rust_decimal::Decimal::ZERO,
            realized_pnl: rust_decimal::Decimal::ZERO,
            high_water_mark: rust_decimal::Decimal::ZERO,
            drawdown_pct: 0.0,
            max_drawdown_pct: 0.0,
            session_start_us: 0,
        }
    }
}

/// Runtime-owned bStocks admission evidence scoped to one account, product, and symbol.
///
/// The runtime account-snapshot publisher owns this record. It is intentionally separate from
/// `OrderIntent::compliance_context`, which strategies can populate and therefore cannot grant
/// trading authority.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenizedSecuritiesRuntimeAttestation {
    pub account_id: AccountId,
    pub venue: VenueId,
    pub product_type: ProductType,
    pub symbol: Symbol,
    pub source_id: String,
    pub observed_at: Timestamp,
    pub jurisdiction: Option<String>,
    pub account_eligible: bool,
    pub account_capability: AccountCapability,
    /// Gross notional for this symbol from the same reconciled account snapshot.
    pub account_symbol_notional: rust_decimal::Decimal,
    /// Gross tokenized-security notional from the same reconciled account snapshot.
    pub account_asset_class_notional: rust_decimal::Decimal,
    pub corporate_action_active: bool,
    pub top_depth_usd: rust_decimal::Decimal,
    pub spread_bps: rust_decimal::Decimal,
}

impl AccountView {
    /// 總 PnL (已實現 + 未實現)
    pub fn total_pnl(&self) -> rust_decimal::Decimal {
        self.realized_pnl + self.unrealized_pnl
    }

    /// 帳戶權益 = 現金 + 持倉成本價值 + 未實現盈虧。
    /// 已實現盈虧已反映在現金中，不應重覆相加。
    pub fn equity(&self) -> rust_decimal::Decimal {
        self.cash_balance
            + self
                .positions
                .values()
                .map(|position| {
                    position.avg_price.0 * position.quantity.0 + position.unrealized_pnl
                })
                .sum::<rust_decimal::Decimal>()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Position {
    pub symbol: Symbol,
    pub quantity: Quantity,
    pub avg_price: Price,
    pub unrealized_pnl: rust_decimal::Decimal,
    /// Realized PnL accumulated while the current position lifecycle is open.
    #[serde(default)]
    pub realized_pnl: rust_decimal::Decimal,
}

/// 策略接口
/// 策略處理的市場範疇
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VenueScope {
    Single,
    Cross,
}

/// Read-only, sequence-validated L2 book exposed to strategies on the hot path.
///
/// The engine owns and rebuilds this view from snapshots and price-keyed deltas.
/// Strategies must not maintain a second interpretation of exchange delta semantics.
#[derive(Debug, Clone, Copy)]
pub struct L2BookView<'a> {
    pub symbol: &'a Symbol,
    pub venue: VenueId,
    pub timestamp: Timestamp,
    pub sequence: u64,
    pub bid_prices: &'a [Price],
    pub bid_quantities: &'a [Quantity],
    pub ask_prices: &'a [Price],
    pub ask_quantities: &'a [Quantity],
    /// True when derived from a synthetic overlay rather than an authoritative venue book.
    pub is_synthetic: bool,
}

/// Zero-copy read-only summary of a canonical ledger order (open or retained terminal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerOrderSummary<'a> {
    pub client_order_id: Option<&'a str>,
    pub order_id: Option<&'a OrderId>,
    pub strategy_id: &'a str,
    pub symbol: &'a Symbol,
    pub side: Side,
    pub tif: TimeInForce,
    pub reduce_only: bool,
    pub is_open: bool,
    /// `true` when the order was locally submitted and risk-admitted (`false` for externally observed orders).
    pub locally_admitted: bool,
}

/// Zero-allocation summary of an own resting limit order sitting on a venue orderbook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestingBookOrder {
    pub side: Side,
    pub limit_price: Price,
    pub remaining_qty: Quantity,
}

/// Zero-copy borrowed read-only view of the canonical account ledger exposed to strategies.
///
/// Implemented canonically by `AccountLedger` (covering both active open orders and
/// retained terminal orders without materializing or cloning `LedgerView` on order-only
/// lifecycle transitions). Open-only `LedgerView` snapshots intentionally do not implement
/// this trait so strategies cannot receive truncated terminal-order or provenance views.
pub trait LedgerReadView {
    /// Zero-copy borrow of the canonical [`AccountView`].
    fn account(&self) -> &AccountView;

    /// Monotonic committed ledger sequence number (`None` when unavailable).
    #[inline]
    fn ledger_sequence(&self) -> Option<u64> {
        None
    }

    /// Authoritative signed open position quantity for `symbol` (`Decimal::ZERO` when flat).
    fn position_qty(&self, symbol: &Symbol) -> rust_decimal::Decimal {
        self.account()
            .positions
            .get(symbol)
            .map_or(rust_decimal::Decimal::ZERO, |pos| pos.quantity.0)
    }

    /// Look up the bound venue `OrderId` for `client_order_id` across open and retained terminal orders.
    fn order_id_for_client(&self, client_order_id: &str) -> Option<&OrderId>;

    /// Look up zero-copy order metadata by bound venue `OrderId` across open and retained terminal orders.
    fn order_info_by_id(&self, order_id: &OrderId) -> Option<LedgerOrderSummary<'_>>;

    /// Returns `true` if `client_order_id` currently refers to an active non-terminal order
    /// (including locally queued `PendingNew` orders awaiting venue `OrderId` binding).
    fn is_client_order_open(&self, client_order_id: &str) -> bool {
        self.order_id_for_client(client_order_id)
            .and_then(|id| self.order_info_by_id(id))
            .is_some_and(|info| info.is_open)
    }

    /// Returns `true` if at least one active non-terminal order exists for `symbol`.
    fn has_open_order_for_symbol(&self, symbol: &Symbol) -> bool;

    /// Returns `true` if at least one active non-terminal order exists for `(strategy_id, symbol)`.
    fn has_open_order_for_strategy_symbol(&self, strategy_id: &str, symbol: &Symbol) -> bool;

    /// Visits active resting GTC/PostOnly limit orders sitting on `(venue, symbol)`'s book
    /// (`Accepted | PartiallyFilled | CancelPending` with positive `limit_price` and
    /// `remaining_qty`) without heap allocation.
    fn for_each_resting_book_order(
        &self,
        _venue: VenueId,
        _symbol: &Symbol,
        _visitor: &mut dyn FnMut(RestingBookOrder),
    ) {
    }

    /// Exact account equity (`cash_balance + sum(vwap * qty + unrealized_pnl)`).
    fn equity(&self) -> rust_decimal::Decimal {
        self.account().equity()
    }
}

/// Stable strategy input. Time-bucketed strategies receive canonical L2 for snapshot/update
/// events; event-driven strategies retain the published book, including newer BBO overlays.
#[derive(Clone, Copy)]
pub struct StrategyContext<'a> {
    pub account: &'a AccountView,
    pub book: Option<L2BookView<'a>>,
    pub ledger: Option<&'a dyn LedgerReadView>,
}

impl std::fmt::Debug for StrategyContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StrategyContext")
            .field("account", &self.account)
            .field("book", &self.book)
            .field("has_ledger", &self.ledger.is_some())
            .finish()
    }
}

/// Actual engine delivery result. This state notification grants no order authority.
pub enum IntentSubmissionResult<'a> {
    Enqueued { client_order_id: &'a str },
    NotSubmitted,
}

pub trait Strategy: Send + Sync {
    /// Narrow semantic expiry, such as an episode end. The engine always
    /// takes the minimum with its own latency and deployment limits.
    fn intent_semantic_deadline(&self, _intent: &OrderIntent) -> Option<Timestamp> {
        None
    }

    /// Optional reduce-only classification for closing intents (e.g. SL / TTL exits).
    fn intent_is_reduce_only(&self, _intent: &OrderIntent) -> bool {
        false
    }

    /// Optional strategy-supplied client order ID for correlating intents with execution events.
    fn intent_client_order_id(&self, _intent: &OrderIntent) -> Option<String> {
        None
    }

    /// Whether the strategy wants `observe_intent_submission` delivery feedback for its intents.
    fn wants_delivery_feedback(&self) -> bool {
        false
    }

    /// Drain pending venue order cancellations produced during strategy dispatch.
    /// Consumed by `Engine` immediately after strategy callbacks and routed to `ExecutionWorker`.
    fn drain_cancel_requests(&mut self) -> Vec<OrderId> {
        Vec::new()
    }

    /// 處理市場事件，返回交易意圖
    fn on_market_event(&mut self, event: &MarketEvent, account: &AccountView) -> Vec<OrderIntent>;

    /// Process an event with the point-in-time L2 state selected by the strategy contract.
    ///
    /// Existing non-LOB strategies remain source-compatible through this default implementation.
    fn on_market_event_with_context(
        &mut self,
        event: &MarketEvent,
        context: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.on_market_event(event, context.account)
    }

    /// Invoked once at the end of a wire-frame market data packet (after all events
    /// in the packet have been dispatched) so strategies can clear per-packet impulses.
    fn on_packet_end(&mut self, _packet_ts_us: Timestamp) {}

    /// Optional wall-clock cadence for strategies whose research contract is time-bucketed.
    fn clock_interval_micros(&self) -> Option<u64> {
        None
    }

    /// Process one epoch-aligned clock boundary. Event-driven strategies ignore it by default.
    fn on_clock(&mut self, _timestamp: Timestamp, _account: &AccountView) -> Vec<OrderIntent> {
        Vec::new()
    }

    /// Process one epoch-aligned clock boundary with zero-copy read-only ledger access.
    fn on_clock_with_ledger(
        &mut self,
        timestamp: Timestamp,
        ledger: &dyn LedgerReadView,
    ) -> Vec<OrderIntent> {
        self.on_clock(timestamp, ledger.account())
    }

    /// 處理執行事件 (成交回報等)
    fn on_execution_event(
        &mut self,
        event: &ExecutionEvent,
        account: &AccountView,
    ) -> Vec<OrderIntent>;

    /// Observe execution state after canonical OMS, Portfolio and Risk accept it.
    /// This notification cannot submit intents. A later market/clock decision
    /// uses the normal envelope and shared-risk path.
    fn observe_execution_state(&mut self, _event: &ExecutionEvent, _account: &AccountView) {}

    /// Observe execution state with zero-copy read-only access to the canonical ledger.
    /// Defaults to [`Self::observe_execution_state`] using `ledger.account()`.
    fn observe_execution_state_with_ledger(
        &mut self,
        event: &ExecutionEvent,
        ledger: &dyn LedgerReadView,
    ) {
        self.observe_execution_state(event, ledger.account());
    }

    /// Confirmed unsent queue rejection, correlated only by client intent identity.
    /// This is not a venue OrderId lifecycle event and cannot produce new intents.
    fn observe_unsent_intent_rejection(&mut self, _client_order_id: &str) {}

    /// Confirmed unsent queue rejection with zero-copy read-only ledger access.
    fn observe_unsent_intent_rejection_with_ledger(
        &mut self,
        client_order_id: &str,
        _ledger: &dyn LedgerReadView,
    ) {
        self.observe_unsent_intent_rejection(client_order_id);
    }

    /// Known pre-submission rejection/failure is distinct from an enqueued
    /// order whose outcome is still unknown. This cannot return new intents.
    fn observe_intent_submission(
        &mut self,
        _intent: &OrderIntent,
        _result: IntentSubmissionResult<'_>,
    ) {
    }

    /// Delivery outcome notification with zero-copy read-only ledger access.
    fn observe_intent_submission_with_ledger(
        &mut self,
        intent: &OrderIntent,
        result: IntentSubmissionResult<'_>,
        _ledger: &dyn LedgerReadView,
    ) {
        self.observe_intent_submission(intent, result);
    }

    /// 策略名稱
    fn name(&self) -> &str;
    /// 策略實例ID（預設等同於 name；可被覆寫以回傳穩定實例ID）
    fn id(&self) -> &str {
        self.name()
    }
    /// 策略場域範疇（單場/跨場）；預設單場，可由策略覆寫
    fn venue_scope(&self) -> VenueScope {
        VenueScope::Single
    }

    /// 策略支援的資產類別。舊策略預設只支援 Crypto，避免誤吃證券型 token。
    fn supported_asset_classes(&self) -> &'static [AssetClass] {
        &[AssetClass::Crypto]
    }

    /// 策略初始化
    fn initialize(&mut self) -> HftResult<()> {
        Ok(())
    }

    /// 策略清理
    fn shutdown(&mut self) -> HftResult<()> {
        Ok(())
    }

    /// 向下转型支持（用于运行时类型检查）
    fn as_any(&self) -> &dyn std::any::Any {
        panic!("as_any not implemented for this strategy")
    }

    /// 向下转型支持（可变引用）
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        panic!("as_any_mut not implemented for this strategy")
    }
}

/// 風控決策
#[derive(Debug, Clone)]
pub enum RiskDecision {
    Allow,
    Reject {
        reason: String,
    },
    Modify {
        new_quantity: Quantity,
        reason: String,
    },
}

/// 交易所規格（作為穩定契約的一部分）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VenueSpec {
    pub name: String,
    // 精度/步進
    pub tick_size: Price,
    pub lot_size: Quantity,
    // 數量/名義約束
    pub min_qty: Quantity,
    pub max_quantity: Option<Quantity>,
    pub min_notional: rust_decimal::Decimal,
    // 風險/費率/限流（可選）
    pub maker_fee_bps: Option<rust_decimal::Decimal>,
    pub taker_fee_bps: Option<rust_decimal::Decimal>,
    pub rate_limit: Option<u32>, // 每秒請求限制
}

impl Default for VenueSpec {
    fn default() -> Self {
        Self {
            name: "DEFAULT".to_string(),
            tick_size: Price(rust_decimal::Decimal::new(1, 2)),
            lot_size: Quantity(rust_decimal::Decimal::new(1, 3)),
            min_qty: Quantity(rust_decimal::Decimal::new(1, 3)),
            max_quantity: None,
            min_notional: rust_decimal::Decimal::from(10),
            maker_fee_bps: None,
            taker_fee_bps: None,
            rate_limit: None,
        }
    }
}

impl VenueSpec {
    /// Phase 1 重構：為常見交易所創建預設 VenueSpec
    pub fn binance_spot() -> Self {
        Self {
            name: "BINANCE".to_string(),
            tick_size: Price(rust_decimal::Decimal::new(1, 2)), // 通用價格精度
            lot_size: Quantity(rust_decimal::Decimal::new(1, 5)), // 5位小數
            min_qty: Quantity(rust_decimal::Decimal::new(1, 5)),
            max_quantity: Some(Quantity(rust_decimal::Decimal::new(900_000, 0))),
            min_notional: rust_decimal::Decimal::from(10), // 10 USDT
            maker_fee_bps: Some(rust_decimal::Decimal::new(10, 4)), // 0.1%
            taker_fee_bps: Some(rust_decimal::Decimal::new(10, 4)), // 0.1%
            rate_limit: Some(1200),                        // 1200 requests/minute
        }
    }

    pub fn bitget_spot() -> Self {
        Self {
            name: "BITGET".to_string(),
            tick_size: Price(rust_decimal::Decimal::new(1, 2)),
            lot_size: Quantity(rust_decimal::Decimal::new(1, 4)), // 4位小數
            min_qty: Quantity(rust_decimal::Decimal::new(1, 4)),
            max_quantity: Some(Quantity(rust_decimal::Decimal::new(1_000_000, 0))),
            min_notional: rust_decimal::Decimal::from(5), // 5 USDT
            maker_fee_bps: Some(rust_decimal::Decimal::new(10, 4)), // 0.1%
            taker_fee_bps: Some(rust_decimal::Decimal::new(10, 4)), // 0.1%
            rate_limit: Some(600),                        // 600 requests/minute
        }
    }

    pub fn bybit_spot() -> Self {
        Self {
            name: "BYBIT".to_string(),
            tick_size: Price(rust_decimal::Decimal::new(1, 2)),
            lot_size: Quantity(rust_decimal::Decimal::new(1, 6)), // 6位小數
            min_qty: Quantity(rust_decimal::Decimal::new(1, 6)),
            max_quantity: Some(Quantity(rust_decimal::Decimal::new(500_000, 0))),
            min_notional: rust_decimal::Decimal::from(1), // 1 USDT
            maker_fee_bps: Some(rust_decimal::Decimal::new(10, 4)), // 0.1%
            taker_fee_bps: Some(rust_decimal::Decimal::new(10, 4)), // 0.1%
            rate_limit: Some(120),                        // 120 requests/minute
        }
    }

    /// Bybit linear USDT perpetuals default spec (VIP0 2.0 bps maker / 5.5 bps taker).
    /// Zero precision/minimum values preserve strategy-quantized per-symbol tick/step sizes.
    pub fn bybit_linear() -> Self {
        Self {
            name: "BYBIT_LINEAR".to_string(),
            tick_size: Price(rust_decimal::Decimal::ZERO),
            lot_size: Quantity(rust_decimal::Decimal::ZERO),
            min_qty: Quantity(rust_decimal::Decimal::ZERO),
            max_quantity: None,
            min_notional: rust_decimal::Decimal::ZERO,
            maker_fee_bps: Some(rust_decimal::Decimal::new(20, 1)), // 2.0 bps
            taker_fee_bps: Some(rust_decimal::Decimal::new(55, 1)), // 5.5 bps
            rate_limit: Some(120),
        }
    }

    /// Binance USD-M USDT perpetuals default spec (VIP0 2.0 bps maker / 5.0 bps taker).
    /// Zero precision/minimum values preserve strategy-quantized per-symbol tick/step sizes.
    pub fn binance_futures() -> Self {
        Self {
            name: "BINANCE_FUTURES".to_string(),
            tick_size: Price(rust_decimal::Decimal::ZERO),
            lot_size: Quantity(rust_decimal::Decimal::ZERO),
            min_qty: Quantity(rust_decimal::Decimal::ZERO),
            max_quantity: None,
            min_notional: rust_decimal::Decimal::ZERO,
            maker_fee_bps: Some(rust_decimal::Decimal::new(20, 1)), // 2.0 bps
            taker_fee_bps: Some(rust_decimal::Decimal::new(50, 1)), // 5.0 bps
            rate_limit: Some(1200),
        }
    }

    /// Polymarket tick size and minimum order size are market-specific and fetched by the live
    /// adapter immediately before signing. Zero precision/minimum values deliberately preserve
    /// the risk-reviewed intent here; the venue adapter remains the authoritative precision gate.
    pub fn polymarket_outcome() -> Self {
        Self {
            name: "POLYMARKET".to_string(),
            tick_size: Price(rust_decimal::Decimal::ZERO),
            lot_size: Quantity(rust_decimal::Decimal::ZERO),
            min_qty: Quantity(rust_decimal::Decimal::ZERO),
            max_quantity: None,
            min_notional: rust_decimal::Decimal::ZERO,
            maker_fee_bps: None,
            taker_fee_bps: None,
            rate_limit: None,
        }
    }

    /// 構建預設的 VenueSpec 映射
    pub fn build_default_venue_specs() -> std::collections::HashMap<VenueId, VenueSpec> {
        let mut specs = std::collections::HashMap::new();
        specs.insert(VenueId::BINANCE, Self::binance_spot());
        specs.insert(VenueId::BINANCE_FUTURES, Self::binance_futures());
        specs.insert(VenueId::BITGET, Self::bitget_spot());
        specs.insert(VenueId::BYBIT, Self::bybit_spot());
        specs.insert(VenueId::BYBIT_LINEAR, Self::bybit_linear());
        specs.insert(hft_core::VenueId::POLYMARKET, Self::polymarket_outcome());
        specs
    }
}

/// Approval-time classification and conservative remaining value of an unresolved order.
/// This is exposure evidence, never an account balance or a new execution grant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingRiskExposure {
    pub strategy_id: String,
    pub symbol: Symbol,
    pub quantity: Quantity,
    pub asset_class: AssetClass,
    pub product_type: ProductType,
    pub notional: rust_decimal::Decimal,
    pub is_passive_post_only: bool,
    pub cancel_requested: bool,
    #[serde(default)]
    pub reduce_only: bool,
}

/// Admission-only views: account remains the real Portfolio snapshot; exposure includes
/// gross queued and unresolved orders. Exposure must never drive equity/PnL/drawdown checks.
#[derive(Clone, Copy)]
pub struct RiskReviewContext<'a> {
    pub account: &'a AccountView,
    pub exposure: &'a AccountView,
    pub pending_exposure: &'a [PendingRiskExposure],
}

impl<'a> RiskReviewContext<'a> {
    pub fn from_account(account: &'a AccountView) -> Self {
        Self {
            account,
            exposure: account,
            pending_exposure: &[],
        }
    }
}

/// Returns true unless `intent` is a tokenized-security order lacking explicit compliance flags.
pub fn intent_has_required_tokenized_compliance(intent: &OrderIntent) -> bool {
    if matches!(intent.asset_class, AssetClass::TokenizedSecurity)
        || matches!(intent.product_type, ProductType::TokenizedSecuritySpot)
    {
        let ctx = &intent.compliance_context;
        ctx.allow_tokenized_securities && ctx.eligibility_confirmed
    } else {
        true
    }
}

/// 風控管理器接口
pub trait RiskManager: Send + Sync {
    /// Review order envelopes against real account state, gross reserved exposure, and venue specs.
    fn review_envelopes_with_venue_specs(
        &mut self,
        envelopes: Vec<OrderIntentEnvelope>,
        context: RiskReviewContext<'_>,
        venue_specs: &std::collections::HashMap<VenueId, VenueSpec>,
    ) -> Vec<OrderIntentEnvelope>;

    /// 處理執行事件
    fn on_execution_event(&mut self, event: &ExecutionEvent);

    /// Receive canonical account equity and realized PnL delta updates after portfolio acceptance.
    fn on_account_update(
        &mut self,
        _account: &AccountView,
        _realized_pnl_delta: rust_decimal::Decimal,
        _timestamp: Timestamp,
    ) {
    }

    /// Preserve rejection accounting/cooldown without inventing a venue order identity.
    fn on_unsent_intent_rejection(&mut self, _reason: &str, _timestamp: Timestamp) {}

    /// Evaluate a submit rejection with ledger-resolved `(venue, symbol, side)` context,
    /// returning graduated escalation directives (per-key cooldown or fatal halt).
    fn on_order_rejection_with_context(
        &mut self,
        _reason: &str,
        _context: &SubmitRejectContext,
        _is_unsent: bool,
    ) -> RejectEscalationOutcome {
        RejectEscalationOutcome::default()
    }

    /// Notify risk that an order was accepted or filled so consecutive rejection counters reset.
    fn on_order_accepted_or_filled(
        &mut self,
        _venue: Option<VenueId>,
        _symbol: &Symbol,
        _side: Side,
        _timestamp: Timestamp,
    ) {
    }

    /// Record the latest local market-data receipt timestamp for `symbol` so
    /// pre-trade staleness checks evaluate live feed freshness.
    fn update_market_data_timestamp(&mut self, _symbol: &Symbol, _timestamp_us: Timestamp) {}

    /// 緊急停止
    fn emergency_stop(&mut self) -> Result<(), HftError>;

    /// 獲取風控指標
    fn get_risk_metrics(&self) -> std::collections::HashMap<String, rust_decimal::Decimal>;

    /// 是否應該暫停交易 (熔斷)
    fn should_halt_trading(&self, account: &AccountView) -> bool;

    /// 風控指標
    fn risk_metrics(&self) -> RiskMetrics;

    /// 動態更新風控配置
    ///
    /// 只更新提供的參數（Some 值），其他參數保持不變
    fn update_config(&mut self, update: RiskConfigUpdate) -> Result<(), HftError> {
        // 默認實現：不支持動態更新
        let _ = update;
        Err(HftError::Config(
            "此風控管理器不支持動態配置更新".to_string(),
        ))
    }

    /// 獲取當前風控配置（用於調試和狀態查詢）
    fn get_config_snapshot(&self) -> RiskConfigSnapshot {
        RiskConfigSnapshot::default()
    }
}

/// 風控配置更新請求
///
/// 所有字段都是可選的，只更新提供的值
#[derive(Debug, Clone, Default)]
pub struct RiskConfigUpdate {
    /// 最大回撤百分比 (0.0 - 100.0)
    pub max_drawdown_pct: Option<f64>,
    /// 最大持倉價值 (USD)
    pub max_position_usd: Option<f64>,
    /// 最大單筆訂單價值 (USD)
    pub max_order_size_usd: Option<f64>,
    /// 延遲閾值 (微秒)
    pub latency_threshold_us: Option<i64>,
    /// 最大訂單頻率 (每秒)
    pub max_orders_per_second: Option<i32>,
}

/// 風控配置快照（用於狀態查詢）
#[derive(Debug, Clone, Default)]
pub struct RiskConfigSnapshot {
    pub max_drawdown_pct: f64,
    pub max_position_usd: f64,
    pub max_order_size_usd: Option<f64>,
    pub latency_threshold_us: i64,
    pub max_orders_per_second: i32,
}

/// 風控指標
#[derive(Debug, Clone)]
pub struct RiskMetrics {
    pub max_drawdown: rust_decimal::Decimal,
    pub current_drawdown: rust_decimal::Decimal,
    pub var_1d: rust_decimal::Decimal, // 1日風險價值
    pub leverage: rust_decimal::Decimal,
    pub concentration_risk: rust_decimal::Decimal,
    pub order_rate: rust_decimal::Decimal, // 訂單頻率
    pub last_update: Timestamp,
}

// OrderStatus 已在 events 模組定義，此處直接使用 pub use crate::events::OrderStatus;

/// 訂單更新資訊
#[derive(Debug, Clone)]
pub struct OrderUpdate {
    pub order_id: OrderId,
    pub status: OrderStatus,
    pub cum_qty: Quantity,
    pub avg_price: Option<Price>,
    pub previous_status: OrderStatus,
}

/// 註冊訂單參數
#[derive(Debug, Clone)]
pub struct RegisterOrderParams {
    pub order_id: OrderId,
    pub client_order_id: Option<String>,
    pub account_id: Option<hft_core::AccountId>,
    pub symbol: Symbol,
    pub side: Side,
    pub qty: Quantity,
    pub venue: Option<hft_core::VenueId>,
    pub strategy_id: Option<String>,
}

/// An observed accounting event which the canonical portfolio deliberately
/// refused to apply.  It is persisted so a caller can halt and reconcile the
/// authoritative venue event instead of silently dropping it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ReconciliationException {
    pub order_id: Option<OrderId>,
    pub reason: String,
    pub event: Option<ExecutionEvent>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NotionalFillContract {
    pub requested_notional: rust_decimal::Decimal,
    pub limit_price: Price,
    pub filled_notional: rust_decimal::Decimal,
    pub reduce_only: bool,
    pub approved_quantity: Quantity,
    pub approved_limit_price: Price,
    pub approved_filled_quantity: Quantity,
    #[serde(default)]
    pub approved_filled_notional: rust_decimal::Decimal,
}

/// 訂單記錄
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OrderRecord {
    pub order_id: OrderId,
    pub client_order_id: Option<String>,
    #[serde(default)]
    pub account_id: Option<hft_core::AccountId>,
    pub symbol: Symbol,
    pub side: Side,
    pub qty: Quantity,
    #[serde(default)]
    pub limit_price: Option<Price>,
    pub cum_qty: Quantity,
    pub avg_price: Option<Price>,
    pub status: OrderStatus,
    pub venue: Option<hft_core::VenueId>,
    pub strategy_id: Option<String>,
    #[serde(default)]
    pub revision: u32,
    #[serde(default)]
    pub venue_order_id: Option<String>,
    #[serde(default)]
    pub venue_order_history: Vec<String>,
    #[serde(default)]
    pub rejection_reason: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub state_changed_at: Option<Timestamp>,
    #[serde(default)]
    pub processed_fill_ids: std::collections::HashSet<String>,
}

/// Borrowed canonical OMS quantities for risk admission. No lifecycle or accounting write authority.
#[derive(Debug, Clone, Copy)]
pub struct OrderRiskView<'a> {
    pub revision: u32,
    pub order_id: &'a OrderId,
    pub strategy_id: Option<&'a str>,
    pub client_order_id: Option<&'a str>,
    pub account_id: Option<&'a AccountId>,
    pub venue: Option<VenueId>,
    pub symbol: &'a Symbol,
    pub side: Side,
    pub qty: Quantity,
    pub cum_qty: Quantity,
    pub limit_price: Option<Price>,
    pub status: OrderStatus,
}

impl<'a> From<&'a OrderRecord> for OrderRiskView<'a> {
    fn from(order: &'a OrderRecord) -> Self {
        Self {
            revision: order.revision,
            order_id: &order.order_id,
            strategy_id: order.strategy_id.as_deref(),
            client_order_id: order.client_order_id.as_deref(),
            account_id: order.account_id.as_ref(),
            venue: order.venue,
            symbol: &order.symbol,
            side: order.side,
            qty: order.qty,
            cum_qty: order.cum_qty,
            limit_price: order.limit_price,
            status: order.status,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OmsCheckpoint {
    pub orders: std::collections::HashMap<OrderId, OrderRecord>,
    #[serde(default)]
    pub notional_contracts: std::collections::HashMap<OrderId, NotionalFillContract>,
    #[serde(default)]
    pub reconciliation_exceptions: Vec<ReconciliationException>,
}

/// Local OMS versus authoritative exchange open-order reconciliation.
#[derive(Debug, Clone, Default)]
pub struct OrderReconciliationReport {
    pub exchange_only: Vec<OrderId>,
    pub local_only: Vec<LocalOnlyOrder>,
    pub qty_mismatch: Vec<QuantityMismatch>,
}

impl OrderReconciliationReport {
    pub fn has_discrepancies(&self) -> bool {
        !self.exchange_only.is_empty()
            || !self.local_only.is_empty()
            || !self.qty_mismatch.is_empty()
    }

    pub fn total_discrepancies(&self) -> usize {
        self.exchange_only.len() + self.local_only.len() + self.qty_mismatch.len()
    }
}

#[derive(Debug, Clone)]
pub struct LocalOnlyOrder {
    pub order_id: OrderId,
    pub symbol: Symbol,
    pub status: OrderStatus,
}

#[derive(Debug, Clone)]
pub struct QuantityMismatch {
    pub order_id: OrderId,
    pub symbol: Symbol,
    pub exchange_filled: Quantity,
    pub local_filled: Quantity,
}

/// 訂單管理器 trait - 提供訂單生命週期管理能力
pub trait OrderManager: Send + Sync {
    /// 註冊新訂單
    fn register_order(&mut self, params: RegisterOrderParams) -> bool;

    /// Bind the canonical current limit after registration when the order
    /// event carries an optional executable price.
    fn set_limit_price(&mut self, order_id: &OrderId, price: Price) -> bool {
        let _ = (order_id, price);
        false
    }

    /// 處理執行事件，返回訂單狀態更新
    fn on_execution_event(&mut self, event: &ExecutionEvent) -> Option<OrderUpdate>;

    /// 導出 OMS 狀態（供恢復/持久化使用）
    fn export_state(&self) -> std::collections::HashMap<OrderId, OrderRecord>;

    /// A hot-path lookup must not export historical orders and fill-deduplication sets.
    /// Unknown implementations fail closed once a submitted order needs valuation.
    fn order_risk_view(&self, _order_id: &OrderId) -> Option<OrderRiskView<'_>> {
        None
    }

    /// 導入 OMS 狀態（供恢復/持久化使用）
    fn import_state(&mut self, state: std::collections::HashMap<OrderId, OrderRecord>);

    /// Concrete canonical implementations preserve deduplication, notional
    /// contracts, and reconciliation evidence through this checkpoint seam.
    fn export_checkpoint(&self) -> OmsCheckpoint {
        OmsCheckpoint {
            orders: self.export_state(),
            notional_contracts: std::collections::HashMap::new(),
            reconciliation_exceptions: Vec::new(),
        }
    }

    fn reconciliation_exception_count(&self) -> usize {
        0
    }

    /// Whether this implementation supports O(1) targeted single-order rollback
    /// without cloning the entire order map on every `OrderNew` / `Fill` / `FeeCharged`.
    fn supports_targeted_rollback(&self) -> bool {
        false
    }

    /// Roll back a registration (`register_order` + optional `set_limit_price`) in O(1).
    /// Returns `true` if handled; `false` instructs caller to fall back to checkpoint import.
    fn rollback_order_registration(
        &mut self,
        _order_id: &OrderId,
        _previous_limit_price: Option<Price>,
        _existed_before: bool,
    ) -> bool {
        false
    }

    /// Capture O(1) per-order rollback state before applying an accounting event.
    fn snapshot_order_for_rollback(
        &self,
        _order_id: &OrderId,
    ) -> Option<(Option<OrderRecord>, Option<NotionalFillContract>)> {
        None
    }

    /// Restore O(1) per-order state after a failed/rolled-back accounting event,
    /// preserving any newly recorded reconciliation exceptions.
    fn restore_order_from_rollback(
        &mut self,
        _order_id: &OrderId,
        _record: Option<OrderRecord>,
        _contract: Option<NotionalFillContract>,
    ) -> bool {
        false
    }

    /// Current count of terminal orders tracked in the OMS.
    fn terminal_order_count(&self) -> usize {
        0
    }

    /// Prune oldest terminal orders above `max_retained_terminal`, skipping any
    /// order currently pinned by `is_pinned` (e.g. still tracked in risk reservations).
    /// Returns the pruned `OrderId`s so the engine can release auxiliary maps.
    fn prune_terminal_orders_excluding(
        &mut self,
        _max_retained_terminal: usize,
        _is_pinned: &dyn Fn(&OrderId) -> bool,
    ) -> Vec<OrderId> {
        Vec::new()
    }

    fn import_checkpoint(&mut self, checkpoint: OmsCheckpoint) -> Result<(), String> {
        self.import_state(checkpoint.orders);
        Ok(())
    }

    /// 取得指定策略的未結訂單
    fn open_order_pairs_by_strategy(&self, strategy_id: &str) -> Vec<(OrderId, Symbol)>;

    /// Compare OMS truth with an authoritative exchange snapshot.
    fn reconcile_with_exchange(&self, exchange_orders: &[OpenOrder]) -> OrderReconciliationReport;
}

/// Portfolio 狀態（供持久化使用）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PortfolioState {
    pub account_view: AccountView,
    /// Canonical venue fees applied to the account.  Kept separate from fill
    /// projections so a fee report arriving after a duplicate fill is not
    /// silently lost.
    #[serde(default)]
    pub total_fees: rust_decimal::Decimal,
    pub order_meta: std::collections::HashMap<OrderId, (Symbol, Side)>,
    pub market_prices: std::collections::HashMap<Symbol, Price>,
    /// 已處理的成交ID（去重），恢復後避免重覆累計
    pub processed_fill_ids: std::collections::HashMap<OrderId, std::collections::HashSet<String>>,
    /// Fee identities use a separate namespace from fill identities.
    #[serde(default)]
    pub processed_fee_ids: std::collections::HashMap<OrderId, std::collections::HashSet<String>>,
    /// Engine accounting replay horizon, ordered oldest to newest. Hash-based portfolio fill sets
    /// cannot reconstruct recency once the bounded engine deduper reaches capacity.
    pub recent_accounting_event_ids: Vec<(OrderId, String)>,
    #[serde(default)]
    pub reconciliation_exceptions: Vec<ReconciliationException>,
    /// Digest of the canonical account/metadata/dedup checkpoint.  A present
    /// digest must match before restore; absent is accepted only for older
    /// snapshots and remains visible to the caller as legacy state.
    #[serde(default)]
    pub canonical_state_digest: Option<String>,
}

/// Portfolio 管理器 trait - 提供帳戶會計能力
pub trait PortfolioManager: Send + Sync {
    /// 註冊訂單元資訊（供 fill 時查找 symbol/side）
    fn register_order(&mut self, order_id: OrderId, symbol: Symbol, side: Side) -> bool;

    /// 處理執行事件
    fn on_execution_event(&mut self, event: &ExecutionEvent);

    /// Receive canonical account equity and realized PnL delta updates after portfolio acceptance.
    fn on_account_update(
        &mut self,
        _account: &AccountView,
        _realized_pnl_delta: rust_decimal::Decimal,
        _timestamp: Timestamp,
    ) {
    }

    /// 獲取帳戶視圖讀取器
    fn reader(&self) -> Arc<dyn hft_snapshot::SnapshotReader<AccountView>>;

    /// 更新市場價格並重新計算未實現盈虧
    fn update_market_prices(&mut self, prices: &std::collections::HashMap<Symbol, Price>);

    /// Controlled account-cash update for canonical portfolio implementations.
    /// Non-canonical implementations must fail closed rather than mutate through
    /// export/edit/import with a stale state digest.
    fn update_cash_balance(&mut self, _cash_balance: rust_decimal::Decimal) -> Result<(), String> {
        Err("controlled account cash updates are unsupported".to_string())
    }

    /// Publish an authoritative account readback through the portfolio's digest-aware
    /// update path. Non-canonical implementations remain fail-closed by default.
    fn publish_account_readback(&mut self, _account_view: AccountView) -> Result<(), String> {
        Err("controlled account readback updates are unsupported".to_string())
    }

    /// 導出 Portfolio 狀態（供恢復/持久化使用）
    fn export_state(&self) -> PortfolioState;

    /// 導入 Portfolio 狀態（供恢復/持久化使用）
    fn import_state(&mut self, state: PortfolioState);

    fn try_import_state(&mut self, state: PortfolioState) -> Result<(), String> {
        self.import_state(state);
        Ok(())
    }

    fn reconciliation_exception_count(&self) -> usize {
        0
    }

    /// Whether `on_execution_event` validates all accounting preconditions before
    /// mutating any state, so a newly recorded reconciliation exception guarantees
    /// zero accounting state drift without requiring a full pre-event state clone.
    fn supports_atomic_accounting_validation(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod venue_spec_tests {
    use super::*;

    #[test]
    fn polymarket_uses_dynamic_venue_precision_without_skipping_risk_routing() {
        let specs = VenueSpec::build_default_venue_specs();
        let spec = specs
            .get(&VenueId::POLYMARKET)
            .expect("Polymarket must have a risk-routing VenueSpec");

        assert_eq!(spec.name, "POLYMARKET");
        assert_eq!(spec.tick_size.0, rust_decimal::Decimal::ZERO);
        assert_eq!(spec.lot_size.0, rust_decimal::Decimal::ZERO);
        assert_eq!(spec.min_notional, rust_decimal::Decimal::ZERO);
    }

    #[test]
    fn venue_spec_constants_are_exact_decimals() {
        let default = VenueSpec::default();
        assert_eq!(default.tick_size.0.to_string(), "0.01");
        assert_eq!(default.lot_size.0.to_string(), "0.001");
        assert_eq!(default.min_qty.0.to_string(), "0.001");

        let binance = VenueSpec::binance_spot();
        assert_eq!(binance.tick_size.0.to_string(), "0.01");
        assert_eq!(binance.lot_size.0.to_string(), "0.00001");
        assert_eq!(binance.min_qty.0.to_string(), "0.00001");
        assert_eq!(binance.max_quantity.unwrap().0.to_string(), "900000");

        let bitget = VenueSpec::bitget_spot();
        assert_eq!(bitget.tick_size.0.to_string(), "0.01");
        assert_eq!(bitget.lot_size.0.to_string(), "0.0001");
        assert_eq!(bitget.min_qty.0.to_string(), "0.0001");
        assert_eq!(bitget.max_quantity.unwrap().0.to_string(), "1000000");

        let bybit = VenueSpec::bybit_spot();
        assert_eq!(bybit.tick_size.0.to_string(), "0.01");
        assert_eq!(bybit.lot_size.0.to_string(), "0.000001");
        assert_eq!(bybit.min_qty.0.to_string(), "0.000001");
        assert_eq!(bybit.max_quantity.unwrap().0.to_string(), "500000");

        let binance_futures = VenueSpec::binance_futures();
        assert_eq!(binance_futures.name, "BINANCE_FUTURES");
        assert_eq!(binance_futures.tick_size.0, rust_decimal::Decimal::ZERO);
        assert_eq!(binance_futures.lot_size.0, rust_decimal::Decimal::ZERO);
        assert_eq!(binance_futures.min_qty.0, rust_decimal::Decimal::ZERO);
        assert_eq!(binance_futures.max_quantity, None);
        assert_eq!(binance_futures.min_notional, rust_decimal::Decimal::ZERO);
        assert_eq!(
            binance_futures.maker_fee_bps,
            Some(rust_decimal::Decimal::new(20, 1))
        );
        assert_eq!(
            binance_futures.taker_fee_bps,
            Some(rust_decimal::Decimal::new(50, 1))
        );
        assert_eq!(binance_futures.rate_limit, Some(1200));
    }

    #[test]
    fn default_venue_specs_include_binance_futures_alongside_binance_and_bybit_linear() {
        let specs = VenueSpec::build_default_venue_specs();
        assert!(specs.contains_key(&VenueId::BINANCE));
        assert!(specs.contains_key(&VenueId::BYBIT_LINEAR));
        let futures = specs
            .get(&VenueId::BINANCE_FUTURES)
            .expect("BINANCE_FUTURES must be present in default venue specs");
        assert_eq!(futures, &VenueSpec::binance_futures());
    }
}
