//! Bybit 執行適配器（v5 REST + 私有 WS）
//! - 支援 Live/Testnet/Paper 三種模式
//! - 韌性機制：重試、熔斷器、告警通知

mod ws_order;

use async_trait::async_trait;
use execution::{
    ensure_http_client, validate_cex_envelope_order_id, CircuitState, ExecutionAlert,
    ExecutionAlertType, ExecutorStats, VenueResilienceBridge,
};
// Re-export ExecutionMode for backwards compatibility
pub use execution::ExecutionMode;
use futures::{SinkExt, StreamExt};
use hft_core::{HftError, HftResult, OrderId, Price, ProductType, Quantity};
use integration::{
    http::{HttpClient, HttpClientConfig},
    signing::{BybitCredentials, BybitSigner},
};
use ports::{
    AccountBalance, AccountFill, AssetInventoryCapability, AssetInventoryRecord, BoxStream,
    ExecutionClient, ExecutionEvent, ExecutionSubmissionAttempt, OpenOrder, OrderIntentEnvelope,
};
use rust_decimal::Decimal;
use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};
use ws_order::BybitWsOrderClient;

#[derive(Debug, Clone)]
pub struct BybitExecutionConfig {
    pub credentials: BybitCredentials,
    pub mode: ExecutionMode,
    pub rest_base_url: String,
    pub ws_private_url: String,
    pub timeout_ms: u64,
}

/// How live/testnet Bybit cancellations and amendments resolve pre-mutation order metadata
/// and confirm post-mutation venue state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BybitMutationVerificationMode {
    /// Default fail-closed audit mode: performs REST `GET /v5/order/realtime` before
    /// submission and again after private-stream confirmation.
    #[default]
    StrictRestReadback,
    /// Low-latency OMS mode: uses the generation-fenced, stream-synchronized active-order cache
    /// for pre-mutation lookup (falling back to REST on cache miss or stream reset) and confirms
    /// cancellations and amendments from matching-engine-authoritative private WS `order.spot`
    /// receipts (falling back to REST readback if any required field is omitted).
    AuthoritativePrivateStream,
}

const MAX_TRACKED_ACTIVE_ORDERS: usize = 4096;
const MAX_TRACKED_EXEC_IDS_PER_ORDER: usize = 256;

#[derive(Debug, Clone)]
struct BybitPrivateOrderReceipt {
    stream_generation: u64,
    order_id: Option<String>,
    order_link_id: Option<String>,
    status: String,
    qty: Option<Decimal>,
    price: Option<Decimal>,
    cum_exec_qty: Option<Decimal>,
    reject_reason: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct AmendExpectation {
    qty: Quantity,
    price: Price,
    stream_generation: u64,
}

/// Monotonic, idempotent fill progress combining authoritative `order.spot` `cumExecQty`
/// snapshots with deduplicated `execution.spot` fills so neither channel double-counts
/// the same fill and delayed `New` receipts never erase earlier fills.
#[derive(Debug, Clone, Default)]
struct FillProgress {
    order_cum_exec_qty: Decimal,
    exec_fills: HashMap<String, Decimal>,
    unkeyed_exec_qty: Decimal,
}

impl FillProgress {
    fn effective_filled(&self) -> Decimal {
        let deduped_exec: Decimal =
            self.exec_fills.values().copied().sum::<Decimal>() + self.unkeyed_exec_qty;
        self.order_cum_exec_qty.max(deduped_exec)
    }

    fn merge_order_cum(&mut self, cum: Decimal) {
        if cum > self.order_cum_exec_qty {
            self.order_cum_exec_qty = cum;
        }
    }

    /// Returns `false` if tracking capacity for per-order `execId`s was exceeded (caller should
    /// evict from the local cache and fail closed to REST reconciliation).
    fn record_execution(&mut self, exec_id: Option<&str>, exec_qty: Decimal) -> bool {
        if exec_qty <= Decimal::ZERO {
            return true;
        }
        if let Some(id) = exec_id.filter(|s| !s.is_empty()) {
            if self.exec_fills.contains_key(id) {
                return true;
            }
            if self.exec_fills.len() >= MAX_TRACKED_EXEC_IDS_PER_ORDER {
                return false;
            }
            self.exec_fills.insert(id.to_string(), exec_qty);
        } else {
            self.unkeyed_exec_qty += exec_qty;
        }
        true
    }

    fn merge_from(&mut self, other: &Self) -> bool {
        self.merge_order_cum(other.order_cum_exec_qty);
        if other.unkeyed_exec_qty > self.unkeyed_exec_qty {
            self.unkeyed_exec_qty = other.unkeyed_exec_qty;
        }
        for (id, qty) in &other.exec_fills {
            if !self.exec_fills.contains_key(id) {
                if self.exec_fills.len() >= MAX_TRACKED_EXEC_IDS_PER_ORDER {
                    return false;
                }
                self.exec_fills.insert(id.clone(), *qty);
            }
        }
        true
    }
}

#[derive(Debug, Clone)]
struct TrackedBybitOrder {
    stream_generation: u64,
    order: OpenOrder,
    fills: FillProgress,
}

#[derive(Debug, Clone)]
enum ObservedPrivateState {
    Terminal,
    Active {
        fills: FillProgress,
        qty: Option<Decimal>,
        price: Option<Decimal>,
    },
}

/// Bounded, generation-fenced local OMS shadow table synchronized with Bybit private WS
/// (`order.spot` / `execution.spot`), WS `order.create` receipts, and REST snapshots.
///
/// Any private WS disconnect or reconnect bumps `private_stream_generation` and clears this
/// table atomically so stale pre-disconnect state can never bypass REST reconciliation.
#[derive(Debug)]
struct BybitActiveOrderCache {
    generation: u64,
    /// Monotonic epoch bumped on every disconnect/reset AND every `seen_private` capacity
    /// overflow so in-flight `/v5/trade` create ACKs and REST snapshots can never populate the
    /// active-order cache after their race guard was cleared.
    cache_epoch: u64,
    by_venue_id: HashMap<String, TrackedBybitOrder>,
    client_to_venue: HashMap<String, String>,
    /// Tracks private WS events observed in the current stream generation to prevent a late
    /// `/v5/trade` `order.create` response from overwriting an earlier `/v5/private` fill or
    /// terminal status with `filled_quantity = 0`.
    seen_private_by_venue: HashMap<String, ObservedPrivateState>,
    seen_private_by_client: HashMap<String, ObservedPrivateState>,
}

impl Default for BybitActiveOrderCache {
    fn default() -> Self {
        Self::new(1)
    }
}

impl BybitActiveOrderCache {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            cache_epoch: 1,
            by_venue_id: HashMap::new(),
            client_to_venue: HashMap::new(),
            seen_private_by_venue: HashMap::new(),
            seen_private_by_client: HashMap::new(),
        }
    }

    fn reset_for_generation(&mut self, generation: u64) {
        self.generation = generation;
        self.cache_epoch = self.cache_epoch.saturating_add(1).max(1);
        self.by_venue_id.clear();
        self.client_to_venue.clear();
        self.seen_private_by_venue.clear();
        self.seen_private_by_client.clear();
    }

    fn ensure_generation(&mut self, generation: u64) {
        if self.generation != generation {
            self.reset_for_generation(generation);
        }
    }

    fn get_for_generation(&self, query: &OrderId, generation: u64) -> Option<OpenOrder> {
        if self.generation != generation {
            return None;
        }
        let entry = self.by_venue_id.get(&query.0).or_else(|| {
            self.client_to_venue
                .get(&query.0)
                .and_then(|vid| self.by_venue_id.get(vid))
        })?;
        (entry.stream_generation == generation).then(|| entry.order.clone())
    }

    fn merged_seen_private(
        &self,
        venue_id: Option<&str>,
        client_id: Option<&str>,
    ) -> Option<ObservedPrivateState> {
        let by_venue = venue_id
            .filter(|v| !v.is_empty())
            .and_then(|v| self.seen_private_by_venue.get(v));
        let by_client = client_id
            .filter(|c| !c.is_empty())
            .and_then(|c| self.seen_private_by_client.get(c));
        match (by_venue, by_client) {
            (Some(ObservedPrivateState::Terminal), _)
            | (_, Some(ObservedPrivateState::Terminal)) => Some(ObservedPrivateState::Terminal),
            (
                Some(ObservedPrivateState::Active {
                    fills: vf,
                    qty: vq,
                    price: vp,
                }),
                Some(ObservedPrivateState::Active {
                    fills: cf,
                    qty: cq,
                    price: cp,
                }),
            ) => {
                let mut fills = vf.clone();
                if !fills.merge_from(cf) {
                    return Some(ObservedPrivateState::Terminal);
                }
                Some(ObservedPrivateState::Active {
                    fills,
                    qty: (*vq).or(*cq),
                    price: (*vp).or(*cp),
                })
            }
            (Some(state), None) | (None, Some(state)) => Some(state.clone()),
            (None, None) => None,
        }
    }

    fn insert_placed_order(&mut self, generation: u64, expected_epoch: u64, mut order: OpenOrder) {
        self.ensure_generation(generation);
        if self.cache_epoch != expected_epoch {
            return;
        }
        let venue_id = order.order_id.0.clone();
        let client_id = order.client_order_id.clone();
        let mut fills = FillProgress::default();
        fills.merge_order_cum(order.filled_quantity.0);

        // Reconcile against any `/v5/private` event that raced ahead of `/v5/trade` ACK.
        if let Some(state) = self.merged_seen_private(Some(&venue_id), client_id.as_deref()) {
            match state {
                ObservedPrivateState::Terminal => return,
                ObservedPrivateState::Active {
                    fills: prior_fills,
                    qty,
                    price,
                } => {
                    if let Some(q) = qty {
                        order.original_quantity = Quantity(q);
                    }
                    if let Some(p) = price {
                        order.price = Some(Price(p));
                    }
                    if !fills.merge_from(&prior_fills) {
                        return;
                    }
                    let filled = fills.effective_filled();
                    if filled > order.filled_quantity.0 {
                        order.filled_quantity = Quantity(filled);
                    }
                    order.remaining_quantity = Quantity(
                        (order.original_quantity.0 - order.filled_quantity.0).max(Decimal::ZERO),
                    );
                    if order.remaining_quantity.0 <= Decimal::ZERO {
                        return;
                    }
                }
            }
        }

        if !self.by_venue_id.contains_key(&venue_id)
            && self.by_venue_id.len() >= MAX_TRACKED_ACTIVE_ORDERS
        {
            return;
        }
        if let Some(cid) = client_id.as_ref().filter(|cid| !cid.is_empty()) {
            self.client_to_venue.insert(cid.clone(), venue_id.clone());
        }
        self.by_venue_id.insert(
            venue_id,
            TrackedBybitOrder {
                stream_generation: generation,
                order,
                fills,
            },
        );
    }

    fn upsert_snapshot_order(&mut self, generation: u64, expected_epoch: u64, order: OpenOrder) {
        self.ensure_generation(generation);
        if self.cache_epoch != expected_epoch || self.by_venue_id.contains_key(&order.order_id.0) {
            return;
        }
        // Reuse the same race guard as `insert_placed_order` so an older in-flight REST snapshot
        // can never resurrect an order already marked terminal or filled by `/v5/private`.
        self.insert_placed_order(generation, expected_epoch, order);
    }

    fn remove_by_venue_or_client(&mut self, venue_id: Option<&str>, client_id: Option<&str>) {
        let resolved_venue = venue_id
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                client_id
                    .filter(|c| !c.is_empty())
                    .and_then(|c| self.client_to_venue.get(c).cloned())
            });
        if let Some(vid) = resolved_venue {
            if let Some(removed) = self.by_venue_id.remove(&vid) {
                if let Some(cid) = removed.order.client_order_id {
                    self.client_to_venue.remove(&cid);
                }
            }
        }
        if let Some(cid) = client_id.filter(|c| !c.is_empty()) {
            self.client_to_venue.remove(cid);
        }
    }

    fn record_seen_private(
        &mut self,
        venue_id: Option<&str>,
        client_id: Option<&str>,
        state: ObservedPrivateState,
    ) {
        let needs_new_venue = venue_id
            .filter(|v| !v.is_empty())
            .is_some_and(|v| !self.seen_private_by_venue.contains_key(v));
        let needs_new_client = client_id
            .filter(|c| !c.is_empty())
            .is_some_and(|c| !self.seen_private_by_client.contains_key(c));
        if (needs_new_venue && self.seen_private_by_venue.len() >= MAX_TRACKED_ACTIVE_ORDERS)
            || (needs_new_client && self.seen_private_by_client.len() >= MAX_TRACKED_ACTIVE_ORDERS)
        {
            // Fail closed on race-guard capacity overflow: advance `cache_epoch` so all in-flight
            // `place_order` ACKs and `list_open_orders` snapshots cannot populate stale state, and
            // clear active entries so subsequent mutations fall back to REST reconciliation.
            self.cache_epoch = self.cache_epoch.saturating_add(1).max(1);
            self.by_venue_id.clear();
            self.client_to_venue.clear();
            self.seen_private_by_venue.clear();
            self.seen_private_by_client.clear();
        }
        if let Some(vid) = venue_id.filter(|v| !v.is_empty()) {
            self.seen_private_by_venue
                .insert(vid.to_string(), state.clone());
        }
        if let Some(cid) = client_id.filter(|c| !c.is_empty()) {
            self.seen_private_by_client.insert(cid.to_string(), state);
        }
    }

    fn apply_order_receipt(&mut self, generation: u64, receipt: &BybitPrivateOrderReceipt) {
        self.ensure_generation(generation);
        let venue_id = receipt.order_id.as_deref().filter(|v| !v.is_empty());
        let client_id = receipt.order_link_id.as_deref().filter(|v| !v.is_empty());
        let status = receipt.status.as_str();
        let is_terminal = matches!(
            status,
            "Cancelled" | "PartiallyFilledCanceled" | "Deactivated" | "Filled" | "Rejected"
        );
        // Fail closed: if `PartiallyFilled` omits `cumExecQty` or status is unrecognized, evict
        // from the local cache so subsequent mutations fall back to REST readback.
        let incomplete_or_unknown = (status == "PartiallyFilled" && receipt.cum_exec_qty.is_none())
            || !matches!(status, "New" | "Created" | "PartiallyFilled");
        if is_terminal || incomplete_or_unknown {
            self.remove_by_venue_or_client(venue_id, client_id);
            self.record_seen_private(venue_id, client_id, ObservedPrivateState::Terminal);
            return;
        }

        // Preserve any prior terminal state or earlier fill progress even before `/v5/trade` ACK
        // populates `by_venue_id` (prevents a delayed `New` receipt from erasing an early fill).
        let (mut merged_fills, mut merged_qty, mut merged_price) =
            match self.merged_seen_private(venue_id, client_id) {
                Some(ObservedPrivateState::Terminal) => {
                    self.remove_by_venue_or_client(venue_id, client_id);
                    self.record_seen_private(venue_id, client_id, ObservedPrivateState::Terminal);
                    return;
                }
                Some(ObservedPrivateState::Active { fills, qty, price }) => (fills, qty, price),
                None => (FillProgress::default(), None, None),
            };
        if let Some(q) = receipt.qty {
            merged_qty = Some(q);
        }
        if let Some(p) = receipt.price {
            merged_price = Some(p);
        }
        if let Some(cum) = receipt.cum_exec_qty {
            merged_fills.merge_order_cum(cum);
        }

        let target_vid = venue_id
            .map(str::to_owned)
            .or_else(|| client_id.and_then(|c| self.client_to_venue.get(c).cloned()));
        let mut overflowed = false;
        if let Some(vid) = target_vid.as_deref() {
            if let Some(entry) = self.by_venue_id.get_mut(vid) {
                if let Some(q) = receipt.qty {
                    entry.order.original_quantity = Quantity(q);
                }
                if let Some(p) = receipt.price {
                    entry.order.price = Some(Price(p));
                }
                if !entry.fills.merge_from(&merged_fills) {
                    overflowed = true;
                } else {
                    let effective = entry.fills.effective_filled();
                    entry.order.filled_quantity = Quantity(effective);
                    entry.order.remaining_quantity = Quantity(
                        (entry.order.original_quantity.0 - entry.order.filled_quantity.0)
                            .max(Decimal::ZERO),
                    );
                    if let Ok(parsed_status) = parse_bybit_status(status) {
                        entry.order.status = parsed_status;
                    }
                    merged_fills = entry.fills.clone();
                }
            }
        }
        if overflowed {
            self.remove_by_venue_or_client(venue_id, client_id);
            self.record_seen_private(venue_id, client_id, ObservedPrivateState::Terminal);
            return;
        }
        self.record_seen_private(
            venue_id,
            client_id,
            ObservedPrivateState::Active {
                fills: merged_fills,
                qty: merged_qty,
                price: merged_price,
            },
        );
    }

    fn apply_execution_fill(
        &mut self,
        generation: u64,
        venue_id: Option<&str>,
        client_id: Option<&str>,
        exec_id: Option<&str>,
        exec_qty: Decimal,
    ) {
        self.ensure_generation(generation);
        if exec_qty <= Decimal::ZERO {
            return;
        }
        let (mut merged_fills, merged_qty, merged_price) =
            match self.merged_seen_private(venue_id, client_id) {
                Some(ObservedPrivateState::Terminal) => return,
                Some(ObservedPrivateState::Active { fills, qty, price }) => (fills, qty, price),
                None => (FillProgress::default(), None, None),
            };
        if !merged_fills.record_execution(exec_id, exec_qty) {
            self.remove_by_venue_or_client(venue_id, client_id);
            self.record_seen_private(venue_id, client_id, ObservedPrivateState::Terminal);
            return;
        }

        let target_vid = venue_id
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                client_id
                    .filter(|c| !c.is_empty())
                    .and_then(|c| self.client_to_venue.get(c).cloned())
            });
        let mut became_filled = false;
        let mut overflowed = false;
        if let Some(vid) = target_vid.as_deref() {
            if let Some(entry) = self.by_venue_id.get_mut(vid) {
                if !entry.fills.merge_from(&merged_fills) {
                    overflowed = true;
                } else {
                    let effective = entry.fills.effective_filled();
                    entry.order.filled_quantity = Quantity(effective);
                    entry.order.remaining_quantity = Quantity(
                        (entry.order.original_quantity.0 - entry.order.filled_quantity.0)
                            .max(Decimal::ZERO),
                    );
                    became_filled = entry.order.remaining_quantity.0 <= Decimal::ZERO;
                    merged_fills = entry.fills.clone();
                }
            }
        }
        if overflowed || became_filled {
            self.remove_by_venue_or_client(venue_id, client_id);
            self.record_seen_private(venue_id, client_id, ObservedPrivateState::Terminal);
        } else {
            self.record_seen_private(
                venue_id,
                client_id,
                ObservedPrivateState::Active {
                    fills: merged_fills,
                    qty: merged_qty,
                    price: merged_price,
                },
            );
        }
    }

    fn apply_confirmed_amend(
        &mut self,
        generation: u64,
        venue_id: &str,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
    ) {
        if self.generation != generation {
            return;
        }
        if let Some(entry) = self.by_venue_id.get_mut(venue_id) {
            if let Some(q) = new_quantity {
                entry.order.original_quantity = q;
                entry.order.remaining_quantity =
                    Quantity((q.0 - entry.order.filled_quantity.0).max(Decimal::ZERO));
            }
            if let Some(p) = new_price {
                entry.order.price = Some(p);
            }
        }
    }

    /// Fail-closed invalidation after an ambiguous/failed mutation submission or confirmation.
    /// Evicts the order from the active cache, advances `cache_epoch` so pre-ambiguity in-flight
    /// create ACKs or REST snapshots cannot re-seed stale quantities, and marks the order
    /// `Terminal` in `seen_private` so subsequent mutations must reconcile via REST readback.
    fn invalidate_for_reconciliation(&mut self, venue_id: Option<&str>, client_id: Option<&str>) {
        self.cache_epoch = self.cache_epoch.saturating_add(1).max(1);
        self.remove_by_venue_or_client(venue_id, client_id);
        self.record_seen_private(venue_id, client_id, ObservedPrivateState::Terminal);
    }
}

/// RAII guard armed immediately before submitting a live/testnet order mutation (`cancel` or
/// `amend`). Unless explicitly disarmed after authoritative venue confirmation succeeds, dropping
/// this guard on error, timeout, disconnect, or future cancellation invalidates the cached order
/// and advances `cache_epoch` so subsequent calls fail closed to REST reconciliation.
struct OrderReconciliationGuard {
    active_orders: Arc<std::sync::Mutex<BybitActiveOrderCache>>,
    venue_id: String,
    client_id: Option<String>,
    armed: bool,
}

impl OrderReconciliationGuard {
    fn new(active_orders: Arc<std::sync::Mutex<BybitActiveOrderCache>>, order: &OpenOrder) -> Self {
        Self {
            active_orders,
            venue_id: order.order_id.0.clone(),
            client_id: order.client_order_id.clone(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OrderReconciliationGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Ok(mut cache) = self.active_orders.lock() {
                cache.invalidate_for_reconciliation(
                    Some(self.venue_id.as_str()),
                    self.client_id.as_deref(),
                );
            }
        }
    }
}

pub struct BybitExecutionClient {
    config: BybitExecutionConfig,
    http: Option<HttpClient>,
    signer: BybitSigner,
    event_tx: Option<broadcast::Sender<ExecutionEvent>>,
    receipt_tx: Option<broadcast::Sender<BybitPrivateOrderReceipt>>,
    private_stream_connected: Option<Arc<AtomicBool>>,
    private_stream_generation: Arc<AtomicU64>,
    active_orders: Arc<std::sync::Mutex<BybitActiveOrderCache>>,
    mutation_verification_mode: BybitMutationVerificationMode,
    last_heartbeat: Arc<AtomicU64>,
    connected: bool,
    // 韌性執行器 + 告警橋接
    resilience: VenueResilienceBridge,
    ws_order: Option<BybitWsOrderClient>,
    ws_order_url_override: Option<String>,
    ws_request_seq: AtomicU64,
    last_submission_timing: Option<(Option<u64>, Option<u64>, Option<u64>)>,
    shutdown_tx: Option<watch::Sender<bool>>,
}

#[derive(serde::Deserialize)]
#[allow(non_snake_case)]
struct BybitOpenOrdersItem {
    orderId: String,
    #[serde(default)]
    orderLinkId: String,
    symbol: String,
    side: String,
    orderType: String,
    qty: String,
    cumExecQty: String,
    price: String,
    orderStatus: String,
    createdTime: String,
    updatedTime: String,
}

#[derive(serde::Deserialize)]
struct BybitOpenOrdersData {
    list: Vec<BybitOpenOrdersItem>,
    #[serde(rename = "nextPageCursor")]
    next_page_cursor: Option<String>,
}

#[derive(serde::Deserialize)]
#[allow(non_snake_case)]
struct BybitOpenOrdersResponse {
    retCode: i64,
    retMsg: String,
    result: Option<BybitOpenOrdersData>,
}

#[derive(serde::Deserialize)]
#[allow(non_snake_case)]
struct BybitOrderMutationResult {
    orderId: String,
}

#[derive(serde::Deserialize)]
#[allow(non_snake_case)]
struct BybitOrderMutationResponse {
    retCode: i64,
    retMsg: String,
    result: Option<BybitOrderMutationResult>,
}

#[derive(serde::Deserialize)]
#[allow(non_snake_case)]
struct BybitWalletCoin {
    coin: String,
    walletBalance: String,
    locked: String,
    usdValue: String,
    spotBorrow: String,
}

#[derive(serde::Deserialize)]
#[allow(non_snake_case)]
struct BybitWalletAccount {
    accountType: String,
    coin: Vec<BybitWalletCoin>,
}

#[derive(serde::Deserialize)]
#[allow(non_snake_case)]
struct BybitWalletResponse {
    retCode: i64,
    retMsg: String,
    #[serde(default)]
    result: serde_json::Value,
}

#[derive(serde::Deserialize)]
#[allow(non_snake_case)]
struct BybitRecentFillItem {
    execId: String,
    orderId: String,
    symbol: String,
    side: String,
    execPrice: String,
    execQty: String,
    #[serde(default)]
    execFee: String,
    execTime: String,
}

#[derive(serde::Deserialize)]
struct BybitRecentFillsData {
    list: Vec<BybitRecentFillItem>,
    #[serde(rename = "nextPageCursor")]
    next_page_cursor: Option<String>,
}

#[derive(serde::Deserialize)]
#[allow(non_snake_case)]
struct BybitRecentFillsResponse {
    retCode: i64,
    retMsg: String,
    result: Option<BybitRecentFillsData>,
}

fn parse_bybit_wallet_response(response: BybitWalletResponse) -> HftResult<Vec<AccountBalance>> {
    if response.retCode != 0 {
        return Err(classify_bybit_response_error(
            "wallet balance",
            response.retCode,
            &response.retMsg,
        ));
    }
    let accounts: Vec<BybitWalletAccount> =
        serde_json::from_value(
            response.result.get("list").cloned().ok_or_else(|| {
                HftError::Parse("Bybit wallet response missing result.list".into())
            })?,
        )
        .map_err(|error| HftError::Parse(format!("Bybit wallet response: {error}")))?;
    if accounts.len() != 1 || accounts[0].accountType != "UNIFIED" {
        return Err(HftError::Parse(
            "Bybit wallet response must contain exactly one UNIFIED account".to_string(),
        ));
    }
    let account = accounts.into_iter().next().expect("length checked");
    if account.coin.is_empty() {
        return Err(HftError::Parse(
            "Bybit wallet response contains no assets".to_string(),
        ));
    }
    let mut balances = Vec::with_capacity(account.coin.len());
    let mut seen_assets = HashSet::new();
    for coin in account.coin {
        if coin.coin.is_empty()
            || coin.coin.trim() != coin.coin
            || !seen_assets.insert(coin.coin.clone())
        {
            return Err(HftError::Parse(
                "Bybit wallet response contains an empty or duplicate asset".to_string(),
            ));
        }
        let total = coin.walletBalance.parse::<Decimal>().map_err(|error| {
            HftError::Parse(format!("Bybit {} walletBalance: {error}", coin.coin))
        })?;
        let frozen = coin
            .locked
            .parse::<Decimal>()
            .map_err(|error| HftError::Parse(format!("Bybit {} locked: {error}", coin.coin)))?;
        let usd_value = coin
            .usdValue
            .parse::<Decimal>()
            .map_err(|error| HftError::Parse(format!("Bybit {} usdValue: {error}", coin.coin)))?;
        if usd_value < Decimal::ZERO {
            return Err(HftError::Parse(format!(
                "Bybit {} has negative usdValue",
                coin.coin
            )));
        }
        let spot_borrow = coin
            .spotBorrow
            .parse::<Decimal>()
            .map_err(|error| HftError::Parse(format!("Bybit {} spotBorrow: {error}", coin.coin)))?;
        if spot_borrow != Decimal::ZERO {
            return Err(HftError::Parse(format!(
                "Bybit {} has non-zero spotBorrow, which is not represented by Spot inventory",
                coin.coin
            )));
        }
        let balance = AccountBalance {
            asset: coin.coin,
            // Inventory conservation only; per-symbol Spot order capacity requires a separate gate.
            available: total - frozen,
            frozen,
            total,
            usd_value: Some(usd_value),
        };
        AssetInventoryRecord::try_from(balance.clone())?;
        balances.push(balance);
    }
    Ok(balances)
}

fn parse_bybit_recent_fills_response(
    response: BybitRecentFillsResponse,
) -> HftResult<(Vec<AccountFill>, String)> {
    if response.retCode != 0 {
        return Err(classify_bybit_response_error(
            "recent-fills query",
            response.retCode,
            &response.retMsg,
        ));
    }
    let data = response
        .result
        .ok_or_else(|| HftError::Parse("Bybit recent-fills response missing result".to_string()))?;
    let next_cursor = data.next_page_cursor.ok_or_else(|| {
        HftError::Parse("Bybit recent-fills response missing nextPageCursor".to_string())
    })?;
    let fills = data
        .list
        .into_iter()
        .map(|item| {
            if item.execId.is_empty()
                || item.execId.trim() != item.execId
                || item.orderId.is_empty()
                || item.orderId.trim() != item.orderId
                || item.symbol.is_empty()
                || item.symbol.trim() != item.symbol
            {
                return Err(HftError::Parse(
                    "Bybit recent fill missing execId, orderId, or symbol".to_string(),
                ));
            }
            let price = Price::from_str(&item.execPrice).map_err(|error| {
                HftError::Parse(format!("Bybit execPrice parse failed: {error}"))
            })?;
            if price.0 <= Decimal::ZERO {
                return Err(HftError::Parse(
                    "Bybit execution price must be positive".to_string(),
                ));
            }
            let fee = (!item.execFee.is_empty())
                .then(|| {
                    item.execFee.parse::<Decimal>().map_err(|error| {
                        HftError::Parse(format!("Bybit execFee parse failed: {error}"))
                    })
                })
                .transpose()?;
            Ok(AccountFill {
                fill_id: item.execId,
                order_id: OrderId(item.orderId),
                symbol: hft_core::Symbol::from(item.symbol),
                side: parse_bybit_side(&item.side)?,
                price,
                quantity: parse_bybit_quantity("execQty", &item.execQty, false)?,
                fee,
                timestamp: parse_bybit_timestamp("execTime", &item.execTime)?,
            })
        })
        .collect::<HftResult<Vec<_>>>()?;
    Ok((fills, next_cursor))
}

fn bybit_ambiguous_mutation_error(
    operation: &str,
    expected_order_id: &str,
    detail: &str,
) -> HftError {
    HftError::Execution(format!(
        "Bybit {operation} outcome is ambiguous for {expected_order_id}; reconciliation required before retry: {detail}"
    ))
}

fn classify_bybit_response_error(operation: &str, code: i64, message: &str) -> HftError {
    let detail = format!("Bybit {operation} failed: {code} {message}");
    match code {
        10000 | 10016 | 170007 | 170146 => HftError::Network(format!(
            "ambiguous submission outcome; reconcile by orderLinkId: {detail}"
        )),
        10006 | 10429 | 20003 => HftError::RateLimit(detail),
        10003 | 10004 | 10005 | 10007 => HftError::Authentication(detail),
        _ => HftError::Exchange(detail),
    }
}

fn classify_bybit_http_error(status: reqwest::StatusCode, body: &str) -> HftError {
    let detail = format!("Bybit HTTP {status}: {body}");
    let normalized = body.to_ascii_lowercase();
    match status.as_u16() {
        429 => HftError::RateLimit(detail),
        403 if normalized.contains("too frequent") || normalized.contains("rate") => {
            HftError::RateLimit(detail)
        }
        401 | 403 => HftError::Authentication(detail),
        400..=499 => HftError::Exchange(detail),
        _ => HftError::Network(detail),
    }
}

fn bybit_ws_order_url(private_url: &str) -> String {
    private_url.replace("/v5/private", "/v5/trade")
}

pub(crate) fn push_bybit_json_quoted(out: &mut String, s: &str) {
    out.push('"');
    if s.bytes().all(|b| b >= 0x20 && b != b'"' && b != b'\\') {
        out.push_str(s);
    } else {
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => {
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
    }
    out.push('"');
}

fn build_bybit_ws_order_request_raw(intent: &ports::OrderIntent, client_order_id: &str) -> String {
    let ts = BybitSigner::current_timestamp();
    let side = match intent.side {
        hft_core::Side::Buy => "Buy",
        hft_core::Side::Sell => "Sell",
    };
    let order_type = match intent.order_type {
        hft_core::OrderType::Market => "Market",
        hft_core::OrderType::Limit => "Limit",
    };

    let mut out = String::with_capacity(288);
    out.push_str("{\"reqId\":");
    push_bybit_json_quoted(&mut out, client_order_id);
    let _ = write!(
        out,
        ",\"header\":{{\"X-BAPI-TIMESTAMP\":\"{ts}\",\"X-BAPI-RECV-WINDOW\":\"5000\"}},\"op\":\"order.create\",\"args\":[{{\"category\":\"spot\",\"symbol\":"
    );
    push_bybit_json_quoted(&mut out, intent.symbol.as_str());
    out.push_str(",\"side\":\"");
    out.push_str(side);
    out.push_str("\",\"orderType\":\"");
    out.push_str(order_type);
    let _ = write!(out, "\",\"qty\":\"{}\",\"orderLinkId\":", intent.quantity.0);
    push_bybit_json_quoted(&mut out, client_order_id);
    if matches!(intent.order_type, hft_core::OrderType::Limit) {
        if let Some(price) = intent.price {
            let _ = write!(out, ",\"price\":\"{}\"", price.0);
        }
        let tif = match intent.time_in_force {
            hft_core::TimeInForce::IOC => "IOC",
            hft_core::TimeInForce::FOK => "FOK",
            hft_core::TimeInForce::PostOnly => "PostOnly",
            hft_core::TimeInForce::GTC => "GTC",
        };
        out.push_str(",\"timeInForce\":\"");
        out.push_str(tif);
        out.push('"');
    }
    out.push_str("}]}");
    out
}

#[cfg(test)]
fn build_bybit_ws_order_request(
    intent: &ports::OrderIntent,
    client_order_id: &str,
) -> serde_json::Value {
    let raw = build_bybit_ws_order_request_raw(intent, client_order_id);
    serde_json::from_str(&raw).expect("valid Bybit WS order.create JSON")
}

fn build_bybit_ws_cancel_request_raw(req_id: &str, symbol: &str, order_id: &str) -> String {
    let ts = BybitSigner::current_timestamp();
    let mut out = String::with_capacity(224);
    out.push_str("{\"reqId\":");
    push_bybit_json_quoted(&mut out, req_id);
    let _ = write!(
        out,
        ",\"header\":{{\"X-BAPI-TIMESTAMP\":\"{ts}\",\"X-BAPI-RECV-WINDOW\":\"5000\"}},\"op\":\"order.cancel\",\"args\":[{{\"category\":\"spot\",\"symbol\":"
    );
    push_bybit_json_quoted(&mut out, symbol);
    out.push_str(",\"orderId\":");
    push_bybit_json_quoted(&mut out, order_id);
    out.push_str("}]}");
    out
}

fn build_bybit_ws_amend_request_raw(
    req_id: &str,
    symbol: &str,
    order_id: &str,
    new_quantity: Option<Quantity>,
    new_price: Option<Price>,
) -> String {
    let ts = BybitSigner::current_timestamp();
    let mut out = String::with_capacity(256);
    out.push_str("{\"reqId\":");
    push_bybit_json_quoted(&mut out, req_id);
    let _ = write!(
        out,
        ",\"header\":{{\"X-BAPI-TIMESTAMP\":\"{ts}\",\"X-BAPI-RECV-WINDOW\":\"5000\"}},\"op\":\"order.amend\",\"args\":[{{\"category\":\"spot\",\"symbol\":"
    );
    push_bybit_json_quoted(&mut out, symbol);
    out.push_str(",\"orderId\":");
    push_bybit_json_quoted(&mut out, order_id);
    if let Some(quantity) = new_quantity {
        let _ = write!(out, ",\"qty\":\"{}\"", quantity.0);
    }
    if let Some(price) = new_price {
        let _ = write!(out, ",\"price\":\"{}\"", price.0);
    }
    out.push_str("}]}");
    out
}

#[derive(Deserialize)]
struct BybitWsOrderDataRef<'a> {
    #[serde(rename = "orderId", default, borrow)]
    order_id: Option<Cow<'a, str>>,
    #[serde(rename = "orderLinkId", default, borrow)]
    order_link_id: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct BybitWsOrderResponseRef<'a> {
    #[serde(rename = "retCode", default)]
    ret_code: Option<i64>,
    #[serde(rename = "retMsg", default, borrow)]
    ret_msg: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    data: Option<BybitWsOrderDataRef<'a>>,
}

fn parse_bybit_ws_mutation_response_raw(
    raw: &str,
    operation: &str,
    classify_label: &str,
    expected_order_id: &str,
) -> HftResult<()> {
    let response: BybitWsOrderResponseRef<'_> =
        serde_json::from_str(raw).map_err(|error| HftError::Serialization(error.to_string()))?;
    let code = response.ret_code.unwrap_or(-1);
    if code != 0 {
        let message = response
            .ret_msg
            .as_deref()
            .unwrap_or("unknown WS order mutation error");
        return Err(if matches!(code, 10000 | 10016 | 170007 | 170146) {
            bybit_ambiguous_mutation_error(
                operation,
                expected_order_id,
                &format!("{code} {message}"),
            )
        } else {
            classify_bybit_response_error(classify_label, code, message)
        });
    }
    let returned_order_id = response
        .data
        .as_ref()
        .and_then(|data| data.order_id.as_deref())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            HftError::Parse(format!(
                "Bybit {classify_label} response missing data.orderId"
            ))
        })?;
    if returned_order_id != expected_order_id {
        return Err(HftError::Execution(format!(
            "Bybit {classify_label} response returned mismatched orderId: {returned_order_id}"
        )));
    }
    Ok(())
}

fn parse_bybit_ws_cancel_response_raw(raw: &str, expected_order_id: &str) -> HftResult<()> {
    parse_bybit_ws_mutation_response_raw(raw, "order cancel", "WS order cancel", expected_order_id)
}

fn parse_bybit_ws_amend_response_raw(raw: &str, expected_order_id: &str) -> HftResult<()> {
    parse_bybit_ws_mutation_response_raw(raw, "order amend", "WS order amend", expected_order_id)
}

fn parse_bybit_ws_order_response_with_venue_id_raw(
    raw: &str,
    client_order_id: &str,
) -> HftResult<(OrderId, Option<String>)> {
    let response: BybitWsOrderResponseRef<'_> =
        serde_json::from_str(raw).map_err(|error| HftError::Serialization(error.to_string()))?;
    let code = response.ret_code.unwrap_or(-1);
    if code != 0 {
        let message = response
            .ret_msg
            .as_deref()
            .unwrap_or("unknown WS order error");
        return Err(classify_bybit_response_error(
            "WS order create",
            code,
            message,
        ));
    }
    let returned = response
        .data
        .as_ref()
        .and_then(|data| data.order_link_id.as_deref())
        .unwrap_or_default();
    if !returned.is_empty() && returned != client_order_id {
        return Err(HftError::Execution(format!(
            "Bybit WS order returned mismatched orderLinkId: {returned}"
        )));
    }
    let venue_order_id = response
        .data
        .as_ref()
        .and_then(|data| data.order_id.as_deref())
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    Ok((OrderId(client_order_id.to_string()), venue_order_id))
}

#[cfg(test)]
fn parse_bybit_ws_order_response_raw(raw: &str, client_order_id: &str) -> HftResult<OrderId> {
    parse_bybit_ws_order_response_with_venue_id_raw(raw, client_order_id).map(|(oid, _)| oid)
}

impl BybitExecutionClient {
    pub fn new(config: BybitExecutionConfig) -> Result<Self, HftError> {
        Ok(Self {
            http: None,
            signer: BybitSigner::new(config.credentials.clone()),
            config,
            event_tx: None,
            receipt_tx: None,
            private_stream_connected: None,
            private_stream_generation: Arc::new(AtomicU64::new(1)),
            active_orders: Arc::new(std::sync::Mutex::new(BybitActiveOrderCache::new(1))),
            mutation_verification_mode: BybitMutationVerificationMode::StrictRestReadback,
            last_heartbeat: Arc::new(AtomicU64::new(0)),
            connected: false,
            resilience: VenueResilienceBridge::new("bybit"),
            ws_order: None,
            ws_order_url_override: None,
            ws_request_seq: AtomicU64::new(1),
            last_submission_timing: None,
            shutdown_tx: None,
        })
    }

    /// Selects how cancellations and amendments verify venue order truth.
    pub fn with_mutation_verification_mode(mut self, mode: BybitMutationVerificationMode) -> Self {
        self.mutation_verification_mode = mode;
        self
    }

    pub fn mutation_verification_mode(&self) -> BybitMutationVerificationMode {
        self.mutation_verification_mode
    }

    /// Overrides the Bybit v5 WebSocket Trade (`/v5/trade`) endpoint used for order entry and
    /// cancellation once connected.
    pub fn with_ws_order_url(mut self, url: impl Into<String>) -> Self {
        self.ws_order_url_override = Some(url.into());
        self
    }

    /// 設置告警回調
    pub fn with_alert_callback<F>(mut self, callback: F) -> Self
    where
        F: Fn(ExecutionAlert) + Send + Sync + 'static,
    {
        self.resilience.set_alert_callback(callback);
        self
    }

    /// 獲取韌性執行器統計信息
    pub fn resilience_stats(&self) -> Option<ExecutorStats> {
        self.resilience.stats()
    }

    /// 獲取熔斷器狀態
    pub async fn circuit_state(&self) -> Option<CircuitState> {
        self.resilience.circuit_state().await
    }

    /// 強制重置熔斷器
    pub async fn reset_circuit_breaker(&self) {
        self.resilience.reset_circuit_breaker().await;
    }

    fn ensure_http(&mut self) -> HftResult<()> {
        ensure_http_client(
            &mut self.http,
            &self.config.rest_base_url,
            self.config.timeout_ms,
            "hft-bybit-exec/1.0",
        )
    }

    /// 獲取 HTTP 客戶端引用（呼叫前需先 ensure_http）
    #[inline]
    fn get_http(&self) -> HftResult<&HttpClient> {
        self.http
            .as_ref()
            .ok_or_else(|| HftError::Execution("HTTP client not initialized".to_string()))
    }

    fn require_private_access(&self, operation: &str) -> HftResult<()> {
        if !matches!(
            self.config.mode,
            ExecutionMode::Live | ExecutionMode::Testnet
        ) {
            return Err(HftError::Config(format!(
                "Bybit {operation} is not available in {} mode",
                bybit_mode_label(self.config.mode)
            )));
        }
        if !has_private_credentials(&self.config.credentials) {
            return Err(HftError::Authentication(format!(
                "Bybit {operation} requires API credentials"
            )));
        }
        Ok(())
    }

    fn snapshot_http(&self) -> HftResult<HttpClient> {
        self.http.clone().map_or_else(
            || {
                HttpClient::new(HttpClientConfig {
                    base_url: self.config.rest_base_url.clone(),
                    timeout_ms: self.config.timeout_ms,
                    user_agent: "hft-bybit-exec/1.0".to_string(),
                })
                .map_err(|error| HftError::Network(error.to_string()))
            },
            Ok,
        )
    }

    async fn submit_order_mutation(
        &mut self,
        path: &str,
        operation: &str,
        body: String,
        expected_order_id: &str,
    ) -> HftResult<()> {
        self.ensure_http()?;
        self.submit_order_mutation_shared(path, operation, body, expected_order_id)
            .await
    }

    async fn submit_order_mutation_shared(
        &self,
        path: &str,
        operation: &str,
        body: String,
        expected_order_id: &str,
    ) -> HftResult<()> {
        let http_client = self.get_http()?.clone();
        let signer = self.signer.clone();
        let headers = signer.generate_headers("POST", path, &body, None);
        let response = http_client
            .signed_request(reqwest::Method::POST, path, Some(headers), Some(body))
            .await
            .map_err(|error| {
                let detail = error.to_string();
                bybit_ambiguous_mutation_error(operation, expected_order_id, &detail)
            })?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(
                if status.is_server_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT {
                    bybit_ambiguous_mutation_error(
                        operation,
                        expected_order_id,
                        &format!("HTTP {status}: {body}"),
                    )
                } else {
                    classify_bybit_http_error(status, &body)
                },
            );
        }
        let response: BybitOrderMutationResponse = HttpClient::parse_json(response)
            .await
            .map_err(|error| HftError::Serialization(error.to_string()))?;
        if response.retCode != 0 {
            return Err(
                if matches!(response.retCode, 10000 | 10016 | 170007 | 170146) {
                    bybit_ambiguous_mutation_error(
                        operation,
                        expected_order_id,
                        &format!("{} {}", response.retCode, response.retMsg),
                    )
                } else {
                    classify_bybit_response_error(operation, response.retCode, &response.retMsg)
                },
            );
        }
        let returned = response
            .result
            .ok_or_else(|| HftError::Parse(format!("Bybit {operation} response missing result")))?;
        if returned.orderId != expected_order_id {
            return Err(HftError::Execution(format!(
                "Bybit {operation} response returned mismatched orderId: {}",
                returned.orderId
            )));
        }
        Ok(())
    }

    async fn confirm_order_absent(&self, order: &OpenOrder) -> HftResult<()> {
        if self
            .list_open_orders()
            .await?
            .iter()
            .any(|candidate| candidate.order_id == order.order_id)
        {
            return Err(HftError::Execution(format!(
                "Bybit cancel receipt remains open for {}",
                order.order_id.0
            )));
        }
        Ok(())
    }

    fn mutation_event_receiver(&self) -> HftResult<broadcast::Receiver<ExecutionEvent>> {
        let receiver = self
            .event_tx
            .as_ref()
            .map(|sender| sender.subscribe())
            .ok_or_else(|| {
                HftError::Config(
                    "Bybit private execution stream is not connected for mutation confirmation"
                        .to_string(),
                )
            })?;
        self.require_mutation_stream_connected()?;
        Ok(receiver)
    }

    fn is_private_stream_connected(&self) -> bool {
        self.private_stream_connected
            .as_ref()
            .is_some_and(|connected| connected.load(Ordering::Acquire))
    }

    fn current_private_generation(&self) -> u64 {
        self.private_stream_generation.load(Ordering::Acquire)
    }

    fn current_cache_fence(&self) -> (u64, u64) {
        let generation = self.current_private_generation();
        let epoch = self
            .active_orders
            .lock()
            .map(|cache| cache.cache_epoch)
            .unwrap_or(0);
        (generation, epoch)
    }

    fn receipt_receiver(&self) -> HftResult<broadcast::Receiver<BybitPrivateOrderReceipt>> {
        let receiver = self
            .receipt_tx
            .as_ref()
            .map(|sender| sender.subscribe())
            .ok_or_else(|| {
                HftError::Config(
                    "Bybit private execution receipt stream is not connected for mutation confirmation"
                        .to_string(),
                )
            })?;
        self.require_mutation_stream_connected()?;
        Ok(receiver)
    }

    fn cached_open_order(&self, order_id: &OrderId) -> Option<OpenOrder> {
        if !self.is_private_stream_connected() {
            return None;
        }
        let gen_before = self.current_private_generation();
        let found = self
            .active_orders
            .lock()
            .ok()
            .and_then(|cache| cache.get_for_generation(order_id, gen_before));
        let gen_after = self.current_private_generation();
        if gen_before == gen_after && self.is_private_stream_connected() {
            found
        } else {
            None
        }
    }

    async fn resolve_open_order_for_mutation(&self, order_id: &OrderId) -> HftResult<OpenOrder> {
        if self.mutation_verification_mode
            == BybitMutationVerificationMode::AuthoritativePrivateStream
        {
            if let Some(cached) = self.cached_open_order(order_id) {
                return Ok(cached);
            }
        }
        self.list_open_orders()
            .await?
            .into_iter()
            .find(|order| bybit_order_matches(order, order_id))
            .ok_or_else(|| {
                HftError::OrderNotFound(format!(
                    "Bybit venue snapshot has no open order for {}",
                    order_id.0
                ))
            })
    }

    fn require_mutation_stream_connected(&self) -> HftResult<()> {
        if self.is_private_stream_connected() {
            Ok(())
        } else {
            Err(HftError::Execution(
                "Bybit private stream disconnected before mutation; request not submitted"
                    .to_string(),
            ))
        }
    }

    fn require_continuous_mutation_stream(
        &self,
        events: &mut broadcast::Receiver<ExecutionEvent>,
    ) -> HftResult<()> {
        loop {
            match events.try_recv() {
                Ok(ExecutionEvent::ConnectionStatus {
                    connected: false, ..
                }) => {
                    return Err(HftError::Execution(
                        "Bybit private stream disconnected before mutation; request not submitted"
                            .to_string(),
                    ));
                }
                Ok(_) => {}
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(error) => {
                    return Err(HftError::Execution(format!(
                        "Bybit private stream continuity failed before mutation; request not submitted: {error}"
                    )));
                }
            }
        }
        self.require_mutation_stream_connected()
    }

    async fn wait_for_cancellation(
        &self,
        events: &mut broadcast::Receiver<ExecutionEvent>,
        order: &OpenOrder,
    ) -> HftResult<()> {
        tokio::time::timeout(
            std::time::Duration::from_millis(self.config.timeout_ms),
            async {
                loop {
                    let event = events.recv().await.map_err(|error| {
                        HftError::Execution(format!(
                            "Bybit private mutation confirmation stream failed: {error}"
                        ))
                    })?;
                    let matches_order = |order_id: &OrderId| {
                        order_id == &order.order_id
                            || order.client_order_id.as_deref() == Some(order_id.0.as_str())
                    };
                    match event {
                        ExecutionEvent::OrderCanceled { order_id, .. }
                            if matches_order(&order_id) =>
                        {
                            return Ok(());
                        }
                        ExecutionEvent::OrderReject {
                            order_id, reason, ..
                        } if matches_order(&order_id) => {
                            return Err(HftError::Execution(format!(
                                "Bybit cancellation was rejected for {}: {reason}",
                                order.order_id.0
                            )));
                        }
                        ExecutionEvent::ConnectionStatus {
                            connected: false, ..
                        } => {
                            return Err(HftError::Execution(
                                "Bybit private mutation confirmation stream disconnected"
                                    .to_string(),
                            ));
                        }
                        _ => {}
                    }
                }
            },
        )
        .await
        .map_err(|_| {
            HftError::Timeout(format!(
                "Bybit cancellation confirmation timed out after {}ms",
                self.config.timeout_ms
            ))
        })?
    }

    async fn wait_for_amend(
        &self,
        events: &mut broadcast::Receiver<ExecutionEvent>,
        order: &OpenOrder,
    ) -> HftResult<()> {
        tokio::time::timeout(
            std::time::Duration::from_millis(self.config.timeout_ms),
            async {
                loop {
                    let event = events.recv().await.map_err(|error| {
                        HftError::Execution(format!(
                            "Bybit private amend confirmation stream failed: {error}"
                        ))
                    })?;
                    let matches_order = |order_id: &OrderId| {
                        order_id == &order.order_id
                            || order.client_order_id.as_deref() == Some(order_id.0.as_str())
                    };
                    match event {
                        ExecutionEvent::OrderAck { order_id, .. }
                            if matches_order(&order_id) =>
                        {
                            return Ok(());
                        }
                        ExecutionEvent::OrderReject {
                            order_id, reason, ..
                        } if matches_order(&order_id) => {
                            return Err(HftError::Exchange(format!(
                                "Bybit amend was rejected for {}: {reason}",
                                order.order_id.0
                            )));
                        }
                        ExecutionEvent::OrderCanceled { order_id, .. }
                            if matches_order(&order_id) =>
                        {
                            return Err(HftError::Exchange(format!(
                                "Bybit amend did not leave {} open",
                                order.order_id.0
                            )));
                        }
                        ExecutionEvent::ConnectionStatus {
                            connected: false, ..
                        } => {
                            return Err(HftError::Execution(
                                "Bybit private amend confirmation stream disconnected".to_string(),
                            ));
                        }
                        _ => {}
                    }
                }
            },
        )
        .await
        .map_err(|_| {
            HftError::Timeout(format!(
                "Bybit amend confirmation timed out after {}ms; outcome unknown and reconciliation required",
                self.config.timeout_ms
            ))
        })?
    }

    async fn wait_for_amend_authoritative(
        &self,
        events: &mut broadcast::Receiver<ExecutionEvent>,
        receipts: &mut broadcast::Receiver<BybitPrivateOrderReceipt>,
        order: &OpenOrder,
        expected: AmendExpectation,
    ) -> HftResult<bool> {
        let matches_receipt = |receipt: &BybitPrivateOrderReceipt| {
            receipt.order_id.as_deref() == Some(order.order_id.0.as_str())
                || (order.client_order_id.is_some()
                    && receipt.order_link_id.as_deref() == order.client_order_id.as_deref())
        };
        let verify_continuity = |events: &mut broadcast::Receiver<ExecutionEvent>,
                                 receipt_gen: u64|
         -> HftResult<()> {
            if receipt_gen != expected.stream_generation
                || self.current_private_generation() != expected.stream_generation
            {
                return Err(HftError::Execution(
                    "Bybit private amend confirmation stream generation changed; reconciliation required"
                        .to_string(),
                ));
            }
            self.require_continuous_mutation_stream(events)
                .map_err(|error| {
                    HftError::Execution(format!(
                        "Bybit private amend confirmation stream continuity failed; reconciliation required: {error}"
                    ))
                })?;
            if self.current_private_generation() != expected.stream_generation {
                return Err(HftError::Execution(
                    "Bybit private amend confirmation stream generation changed; reconciliation required"
                        .to_string(),
                ));
            }
            Ok(())
        };
        tokio::time::timeout(
            std::time::Duration::from_millis(self.config.timeout_ms),
            async {
                loop {
                    tokio::select! {
                        biased;
                        event = events.recv() => match event {
                            Ok(ExecutionEvent::ConnectionStatus { connected: false, .. }) => {
                                return Err(HftError::Execution(
                                    "Bybit private amend confirmation stream disconnected; reconciliation required".to_string(),
                                ));
                            }
                            Err(error) => {
                                return Err(HftError::Execution(format!(
                                    "Bybit private amend confirmation stream failed; reconciliation required: {error}"
                                )));
                            }
                            Ok(_) => {}
                        },
                        receipt = receipts.recv() => match receipt {
                            Ok(receipt) if matches_receipt(&receipt) => {
                                verify_continuity(events, receipt.stream_generation)?;
                                match receipt.status.as_str() {
                                    "Rejected" => {
                                        let reason = receipt
                                            .reject_reason
                                            .as_deref()
                                            .unwrap_or("Exchange rejected");
                                        return Err(HftError::Exchange(format!(
                                            "Bybit amend was rejected for {}: {reason}",
                                            order.order_id.0
                                        )));
                                    }
                                    "Cancelled"
                                    | "PartiallyFilledCanceled"
                                    | "Deactivated"
                                    | "Filled" => {
                                        return Err(HftError::Exchange(format!(
                                            "Bybit amend did not leave {} open",
                                            order.order_id.0
                                        )));
                                    }
                                    "PartiallyFilled" => {
                                        return Err(HftError::Execution(format!(
                                            "Bybit amend receipt shows partial fill for {}; reconciliation required",
                                            order.order_id.0
                                        )));
                                    }
                                    "New" => {
                                        let (Some(qty), Some(price), Some(cum_exec_qty)) =
                                            (receipt.qty, receipt.price, receipt.cum_exec_qty)
                                        else {
                                            // Required proof fields omitted; trigger fail-closed REST readback.
                                            return Ok(false);
                                        };
                                        if cum_exec_qty != Decimal::ZERO {
                                            return Err(HftError::Execution(format!(
                                                "Bybit amend receipt has non-zero cumExecQty for {}; reconciliation required",
                                                order.order_id.0
                                            )));
                                        }
                                        if qty == expected.qty.0 && price == expected.price.0 {
                                            return Ok(true);
                                        }
                                        // Ignore stale pre-amend "New" receipts with old price/qty.
                                    }
                                    _ => {}
                                }
                            }
                            Err(error) => {
                                return Err(HftError::Execution(format!(
                                    "Bybit private amend receipt stream failed; reconciliation required: {error}"
                                )));
                            }
                            Ok(_) => {}
                        },
                    }
                }
            },
        )
        .await
        .map_err(|_| {
            HftError::Timeout(format!(
                "Bybit amend confirmation timed out after {}ms; outcome unknown and reconciliation required",
                self.config.timeout_ms
            ))
        })?
    }

    async fn confirm_order_amended(
        &self,
        order: &OpenOrder,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
    ) -> HftResult<()> {
        let confirmed = self
            .list_open_orders()
            .await
            .map_err(|error| {
                HftError::Execution(format!(
                    "Bybit amend readback failed; outcome unknown and reconciliation required: {error}"
                ))
            })?
            .into_iter()
            .find(|candidate| candidate.order_id == order.order_id)
            .ok_or_else(|| {
                HftError::Execution(format!(
                    "Bybit amend receipt has no open order for {}; reconciliation required",
                    order.order_id.0
                ))
            })?;
        if new_quantity.is_some_and(|quantity| confirmed.original_quantity != quantity) {
            return Err(HftError::Execution(format!(
                "Bybit amend receipt has unexpected quantity for {}; reconciliation required",
                order.order_id.0
            )));
        }
        if new_price.is_some_and(|price| confirmed.price != Some(price)) {
            return Err(HftError::Execution(format!(
                "Bybit amend receipt has unexpected price for {}; reconciliation required",
                order.order_id.0
            )));
        }
        Ok(())
    }
}

fn bybit_mode_label(mode: ExecutionMode) -> &'static str {
    match mode {
        ExecutionMode::Paper => "Paper",
        ExecutionMode::Live => "Live",
        ExecutionMode::Testnet => "Testnet",
    }
}

fn require_spot_intent(intent: &ports::OrderIntent) -> HftResult<()> {
    if intent.product_type != ProductType::Spot {
        return Err(HftError::InvalidOrder(
            "Bybit execution adapter is Spot only".to_string(),
        ));
    }
    Ok(())
}

fn parse_bybit_side(value: &str) -> HftResult<hft_core::Side> {
    match value {
        "Buy" | "BUY" | "buy" => Ok(hft_core::Side::Buy),
        "Sell" | "SELL" | "sell" => Ok(hft_core::Side::Sell),
        _ => Err(HftError::Parse(format!("Bybit 未知 side: {}", value))),
    }
}

fn parse_bybit_order_type(value: &str) -> HftResult<hft_core::OrderType> {
    match value {
        "Market" | "MARKET" | "market" => Ok(hft_core::OrderType::Market),
        "Limit" | "LIMIT" | "limit" => Ok(hft_core::OrderType::Limit),
        _ => Err(HftError::Parse(format!("Bybit 未知 orderType: {}", value))),
    }
}

fn parse_bybit_status(value: &str) -> HftResult<ports::OrderStatus> {
    match value {
        "New" | "Created" => Ok(ports::OrderStatus::New),
        "PartiallyFilled" | "PartiallyFilledCanceled" => Ok(ports::OrderStatus::PartiallyFilled),
        "Filled" => Ok(ports::OrderStatus::Filled),
        "Cancelled" => Ok(ports::OrderStatus::Canceled),
        "Rejected" => Ok(ports::OrderStatus::Rejected),
        _ => Err(HftError::Parse(format!(
            "Bybit 未知 orderStatus: {}",
            value
        ))),
    }
}

fn parse_bybit_quantity(field: &str, value: &str, allow_zero: bool) -> HftResult<Quantity> {
    let decimal = value
        .parse::<rust_decimal::Decimal>()
        .map_err(|e| HftError::Parse(format!("Bybit {} 解析失敗: {} ({})", field, value, e)))?;
    if decimal < rust_decimal::Decimal::ZERO || (!allow_zero && decimal.is_zero()) {
        return Err(HftError::Parse(format!(
            "Bybit {} 非法數量: {}",
            field, value
        )));
    }
    Ok(Quantity(decimal))
}

fn parse_bybit_price(value: &str, order_type: hft_core::OrderType) -> HftResult<Option<Price>> {
    if value.is_empty() {
        return if order_type == hft_core::OrderType::Market {
            Ok(None)
        } else {
            Err(HftError::Parse("Bybit limit order 缺少 price".to_string()))
        };
    }
    Price::from_str(value)
        .map(Some)
        .map_err(|e| HftError::Parse(format!("Bybit price 解析失敗: {} ({})", value, e)))
}

fn parse_bybit_timestamp(field: &str, value: &str) -> HftResult<u64> {
    let ts_ms = value
        .parse::<u64>()
        .map_err(|e| HftError::Parse(format!("Bybit {} 解析失敗: {} ({})", field, value, e)))?;
    ts_ms
        .checked_mul(1000)
        .ok_or_else(|| HftError::Parse(format!("Bybit {} timestamp overflows micros", field)))
}

fn parse_bybit_open_orders_response(
    response: BybitOpenOrdersResponse,
) -> HftResult<Vec<OpenOrder>> {
    if response.retCode != 0 {
        return Err(classify_bybit_response_error(
            "open-orders query",
            response.retCode,
            &response.retMsg,
        ));
    }

    let data = response
        .result
        .ok_or_else(|| HftError::Parse("Bybit 未結訂單回應缺少 result".to_string()))?;

    data.list
        .into_iter()
        .map(|it| {
            let side = parse_bybit_side(&it.side)?;
            let order_type = parse_bybit_order_type(&it.orderType)?;
            let qty = parse_bybit_quantity("qty", &it.qty, false)?;
            let filled = parse_bybit_quantity("cumExecQty", &it.cumExecQty, true)?;
            if filled.0 > qty.0 {
                return Err(HftError::Parse(format!(
                    "Bybit cumExecQty 大於 qty: {} > {}",
                    filled, qty
                )));
            }
            let price = parse_bybit_price(&it.price, order_type)?;
            let status = parse_bybit_status(&it.orderStatus)?;
            let created_at = parse_bybit_timestamp("createdTime", &it.createdTime)?;
            let updated_at = parse_bybit_timestamp("updatedTime", &it.updatedTime)?;

            Ok(OpenOrder {
                order_id: OrderId(it.orderId),
                client_order_id: (!it.orderLinkId.is_empty()).then_some(it.orderLinkId),
                symbol: hft_core::Symbol::from(it.symbol),
                side,
                order_type,
                original_quantity: qty,
                remaining_quantity: Quantity(qty.0 - filled.0),
                filled_quantity: filled,
                price,
                status,
                created_at,
                updated_at,
            })
        })
        .collect()
}

fn bybit_order_matches(order: &OpenOrder, requested: &OrderId) -> bool {
    order.order_id == *requested || order.client_order_id.as_deref() == Some(requested.0.as_str())
}

fn has_private_credentials(credentials: &BybitCredentials) -> bool {
    !credentials.api_key.trim().is_empty()
        && !credentials.secret_key.trim().is_empty()
        && !credentials.api_key.contains("${")
        && !credentials.secret_key.contains("${")
}

fn bybit_private_ws_auth_payload(
    credentials: &BybitCredentials,
    expires: u64,
) -> serde_json::Value {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    type HmacSha256 = Hmac<Sha256>;
    let mut mac = HmacSha256::new_from_slice(credentials.secret_key.as_bytes())
        .expect("HMAC accepts any key length");
    mac.update(format!("GET/realtime{expires}").as_bytes());
    let signature = hex::encode(mac.finalize().into_bytes());

    serde_json::json!({
        "op": "auth",
        "args": [credentials.api_key, expires, signature],
    })
}

async fn await_private_ws_control<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    expected_op: &str,
) -> HftResult<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let message = ws
                .next()
                .await
                .ok_or_else(|| HftError::Network("Bybit private WS closed".to_string()))?
                .map_err(|error| HftError::Network(error.to_string()))?;

            match message {
                tokio_tungstenite::tungstenite::Message::Text(text) => {
                    let value: serde_json::Value = serde_json::from_str(&text)
                        .map_err(|error| HftError::Serialization(error.to_string()))?;
                    if value.get("op").and_then(|value| value.as_str()) == Some(expected_op) {
                        return Ok(value);
                    }
                }
                tokio_tungstenite::tungstenite::Message::Ping(payload) => {
                    ws.send(tokio_tungstenite::tungstenite::Message::Pong(payload))
                        .await
                        .map_err(|error| HftError::Network(error.to_string()))?;
                }
                tokio_tungstenite::tungstenite::Message::Close(_) => {
                    return Err(HftError::Network("Bybit private WS closed".to_string()));
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| HftError::Network(format!("Bybit private WS {expected_op} timed out")))??;

    if response.get("success").and_then(|value| value.as_bool()) == Some(true) {
        Ok(())
    } else {
        Err(HftError::Authentication(format!(
            "Bybit private WS {expected_op} rejected: {}",
            response
                .get("ret_msg")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown response")
        )))
    }
}

type BybitPrivateSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_bybit_private_ws(
    url: &str,
    credentials: &BybitCredentials,
) -> HftResult<BybitPrivateSocket> {
    let (mut ws, _) = tokio_tungstenite::connect_async(url)
        .await
        .map_err(|error| HftError::Network(error.to_string()))?;
    integration::ws::set_ws_tcp_nodelay(ws.get_ref(), true)
        .map_err(|error| HftError::Network(error.to_string()))?;
    let expires = BybitSigner::current_timestamp().saturating_add(1_000);
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        bybit_private_ws_auth_payload(credentials, expires)
            .to_string()
            .into(),
    ))
    .await
    .map_err(|error| HftError::Network(error.to_string()))?;
    await_private_ws_control(&mut ws, "auth").await?;
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        r#"{"op":"subscribe","args":["order.spot","execution.spot"]}"#.into(),
    ))
    .await
    .map_err(|error| HftError::Network(error.to_string()))?;
    await_private_ws_control(&mut ws, "subscribe").await?;
    Ok(ws)
}

#[derive(Clone)]
struct PrivateStreamHealth {
    connected: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    active_orders: Arc<std::sync::Mutex<BybitActiveOrderCache>>,
    last_heartbeat: Arc<AtomicU64>,
}

impl PrivateStreamHealth {
    fn mark_connected(&self) -> u64 {
        let next_gen = self
            .generation
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        if let Ok(mut cache) = self.active_orders.lock() {
            cache.reset_for_generation(next_gen);
        }
        self.last_heartbeat
            .store(hft_core::now_micros(), Ordering::Release);
        self.connected.store(true, Ordering::Release);
        next_gen
    }

    fn mark_heartbeat(&self) {
        self.last_heartbeat
            .store(hft_core::now_micros(), Ordering::Release);
    }

    fn mark_disconnected(&self) {
        self.connected.store(false, Ordering::Release);
        let next_gen = self
            .generation
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        if let Ok(mut cache) = self.active_orders.lock() {
            cache.reset_for_generation(next_gen);
        }
    }

    fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

async fn run_bybit_private_ws(
    url: String,
    credentials: BybitCredentials,
    event_tx: broadcast::Sender<ExecutionEvent>,
    receipt_tx: broadcast::Sender<BybitPrivateOrderReceipt>,
    health: PrivateStreamHealth,
    mut shutdown: watch::Receiver<bool>,
    initial: BybitPrivateSocket,
) {
    let mut ws = initial;
    let mut backoff = std::time::Duration::from_millis(100);
    loop {
        let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(15));
        heartbeat.tick().await;
        let disconnected = loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        health.mark_disconnected();
                        return;
                    }
                }
                _ = heartbeat.tick() => {
                    if ws.send(tokio_tungstenite::tungstenite::Message::Text(
                        r#"{"op":"ping"}"#.into(),
                    )).await.is_err() {
                        break true;
                    }
                }
                message = ws.next() => match message {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                        integration::ws::rearm_ws_quickack(ws.get_ref());
                        if publish_private_ws_text_event_with_state(
                            &event_tx,
                            Some(&receipt_tx),
                            Some(&health.active_orders),
                            health.current_generation(),
                            &text,
                        ) {
                            health.mark_heartbeat();
                        }
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Ping(payload))) => {
                        integration::ws::rearm_ws_quickack(ws.get_ref());
                        if ws.send(tokio_tungstenite::tungstenite::Message::Pong(payload)).await.is_err() {
                            break true;
                        }
                        health.mark_heartbeat();
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Pong(_))) => {
                        integration::ws::rearm_ws_quickack(ws.get_ref());
                        health.mark_heartbeat();
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None => break true,
                    Some(Err(error)) => {
                        warn!(%error, "Bybit private WS read failed");
                        break true;
                    }
                    _ => {}
                }
            }
        };
        if disconnected {
            health.mark_disconnected();
            let _ = event_tx.send(ExecutionEvent::ConnectionStatus {
                connected: false,
                timestamp: hft_core::now_micros(),
            });
        }
        loop {
            if *shutdown.borrow() {
                health.mark_disconnected();
                return;
            }
            match connect_bybit_private_ws(&url, &credentials).await {
                Ok(connected) => {
                    ws = connected;
                    backoff = std::time::Duration::from_millis(100);
                    health.mark_connected();
                    let _ = event_tx.send(ExecutionEvent::ConnectionStatus {
                        connected: true,
                        timestamp: hft_core::now_micros(),
                    });
                    break;
                }
                Err(error) => {
                    warn!(%error, "Bybit private WS reconnect failed");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(std::time::Duration::from_secs(5));
                }
            }
        }
    }
}

#[derive(Deserialize)]
struct FastPrivateOrderEntry<'a> {
    #[serde(default, borrow)]
    category: Option<Cow<'a, str>>,
    #[serde(rename = "orderLinkId", default, borrow)]
    order_link_id: Option<Cow<'a, str>>,
    #[serde(rename = "orderId", default, borrow)]
    order_id: Option<Cow<'a, str>>,
    #[serde(rename = "updatedTime", default, borrow)]
    updated_time: Option<Cow<'a, str>>,
    #[serde(rename = "orderStatus", default, borrow)]
    order_status: Option<Cow<'a, str>>,
    #[serde(rename = "rejectReason", default, borrow)]
    reject_reason: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    qty: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    price: Option<Cow<'a, str>>,
    #[serde(rename = "cumExecQty", default, borrow)]
    cum_exec_qty: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct FastPrivateExecEntry<'a> {
    #[serde(default, borrow)]
    category: Option<Cow<'a, str>>,
    #[serde(rename = "orderLinkId", default, borrow)]
    order_link_id: Option<Cow<'a, str>>,
    #[serde(rename = "orderId", default, borrow)]
    order_id: Option<Cow<'a, str>>,
    #[serde(rename = "execPrice", default, borrow)]
    exec_price: Option<Cow<'a, str>>,
    #[serde(rename = "execQty", default, borrow)]
    exec_qty: Option<Cow<'a, str>>,
    #[serde(rename = "execTime", default, borrow)]
    exec_time: Option<Cow<'a, str>>,
    #[serde(rename = "execId", default, borrow)]
    exec_id: Option<Cow<'a, str>>,
}

enum FastPrivateWsData<'a> {
    Orders(Vec<FastPrivateOrderEntry<'a>>),
    Executions(Vec<FastPrivateExecEntry<'a>>),
    Ignored,
    NeedsFallback,
}

struct FastPrivateWsEnvelope<'a> {
    data: FastPrivateWsData<'a>,
}

impl<'de> Deserialize<'de> for FastPrivateWsEnvelope<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PrivateEnvelopeVisitor;

        impl<'de> Visitor<'de> for PrivateEnvelopeVisitor {
            type Value = FastPrivateWsEnvelope<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a Bybit v5 private WebSocket JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut topic: Option<Cow<'de, str>> = None;
                let mut data = FastPrivateWsData::Ignored;

                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "topic" => topic = map.next_value()?,
                        "data" => match topic.as_deref() {
                            Some("order.spot") => {
                                let entries: Option<Vec<FastPrivateOrderEntry<'de>>> =
                                    map.next_value()?;
                                if let Some(entries) = entries {
                                    data = FastPrivateWsData::Orders(entries);
                                }
                            }
                            Some("execution.spot") => {
                                let entries: Option<Vec<FastPrivateExecEntry<'de>>> =
                                    map.next_value()?;
                                if let Some(entries) = entries {
                                    data = FastPrivateWsData::Executions(entries);
                                }
                            }
                            None => {
                                let _: IgnoredAny = map.next_value()?;
                                data = FastPrivateWsData::NeedsFallback;
                            }
                            Some(_) => {
                                let _: IgnoredAny = map.next_value()?;
                            }
                        },
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                Ok(FastPrivateWsEnvelope { data })
            }
        }

        deserializer.deserialize_map(PrivateEnvelopeVisitor)
    }
}

/// Zero-DOM single-pass Bybit private WS parser (`order.spot` / `execution.spot`).
///
/// Updates the optional generation-fenced active-order cache and authoritative receipt channel
/// alongside the public `ExecutionEvent` broadcast. Returns `true` when `text` is valid JSON.
fn publish_private_ws_text_event_with_state(
    tx: &broadcast::Sender<ExecutionEvent>,
    receipt_tx: Option<&broadcast::Sender<BybitPrivateOrderReceipt>>,
    active_orders: Option<&Arc<std::sync::Mutex<BybitActiveOrderCache>>>,
    generation: u64,
    text: &str,
) -> bool {
    match serde_json::from_str::<FastPrivateWsEnvelope<'_>>(text) {
        Ok(FastPrivateWsEnvelope {
            data: FastPrivateWsData::Orders(entries),
        }) => {
            for entry in entries {
                if entry.category.as_deref() != Some("spot") {
                    continue;
                }
                let venue_order_id = entry.order_id.as_deref().filter(|value| !value.is_empty());
                let client_order_id = entry
                    .order_link_id
                    .as_deref()
                    .filter(|value| !value.is_empty());
                let order_id = client_order_id
                    .or(venue_order_id)
                    .map(|value| OrderId(value.to_string()));
                let Some(order_id) = order_id else {
                    continue;
                };
                let status = entry.order_status.as_deref().unwrap_or("");
                let parsed_qty = entry
                    .qty
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .and_then(|s| hft_core::parse_decimal_fast(s).ok());
                let parsed_price = entry
                    .price
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .and_then(|s| hft_core::parse_decimal_fast(s).ok());
                let parsed_cum_exec = entry
                    .cum_exec_qty
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .and_then(|s| hft_core::parse_decimal_fast(s).ok());

                let receipt = BybitPrivateOrderReceipt {
                    stream_generation: generation,
                    order_id: venue_order_id.map(str::to_owned),
                    order_link_id: client_order_id.map(str::to_owned),
                    status: status.to_string(),
                    qty: parsed_qty,
                    price: parsed_price,
                    cum_exec_qty: parsed_cum_exec,
                    reject_reason: entry
                        .reject_reason
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                };
                if let Some(cache_lock) = active_orders {
                    if let Ok(mut cache) = cache_lock.lock() {
                        cache.apply_order_receipt(generation, &receipt);
                    }
                }
                if let Some(rtx) = receipt_tx {
                    let _ = rtx.send(receipt);
                }

                let timestamp = entry
                    .updated_time
                    .as_deref()
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or_else(|| hft_core::now_micros() / 1000)
                    * 1000;
                match status {
                    "New" | "Created" => {
                        let _ = tx.send(ExecutionEvent::OrderAck {
                            order_id,
                            timestamp,
                        });
                    }
                    "Cancelled" | "PartiallyFilledCanceled" | "Deactivated" => {
                        let _ = tx.send(ExecutionEvent::OrderCanceled {
                            order_id,
                            timestamp,
                        });
                    }
                    "Rejected" => {
                        let reason = entry
                            .reject_reason
                            .as_deref()
                            .filter(|value| !value.is_empty())
                            .unwrap_or("Exchange rejected")
                            .to_string();
                        let _ = tx.send(ExecutionEvent::OrderReject {
                            order_id,
                            reason,
                            timestamp,
                        });
                    }
                    _ => {}
                }
            }
            true
        }
        Ok(FastPrivateWsEnvelope {
            data: FastPrivateWsData::Executions(entries),
        }) => {
            for entry in entries {
                if entry.category.as_deref() != Some("spot") {
                    continue;
                }
                let venue_order_id = entry.order_id.as_deref().filter(|value| !value.is_empty());
                let client_order_id = entry
                    .order_link_id
                    .as_deref()
                    .filter(|value| !value.is_empty());
                let order_id = client_order_id
                    .or(venue_order_id)
                    .map(|value| OrderId(value.to_string()));
                let Some(order_id) = order_id else {
                    continue;
                };
                let price = entry
                    .exec_price
                    .as_deref()
                    .and_then(|value| Price::from_str(value).ok());
                let quantity = entry
                    .exec_qty
                    .as_deref()
                    .and_then(|value| Quantity::from_str(value).ok());
                let timestamp = entry
                    .exec_time
                    .as_deref()
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or_else(|| hft_core::now_micros() / 1000)
                    * 1000;
                if let (Some(price), Some(quantity)) = (price, quantity) {
                    let raw_exec_id = entry.exec_id.as_deref().filter(|value| !value.is_empty());
                    if let Some(cache_lock) = active_orders {
                        if let Ok(mut cache) = cache_lock.lock() {
                            cache.apply_execution_fill(
                                generation,
                                venue_order_id,
                                client_order_id,
                                raw_exec_id,
                                quantity.0,
                            );
                        }
                    }
                    let fill_id = raw_exec_id
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| format!("BYBIT-{timestamp}"));
                    let _ = tx.send(ExecutionEvent::Fill {
                        order_id,
                        price,
                        quantity,
                        timestamp,
                        fill_id,
                    });
                }
            }
            true
        }
        Ok(FastPrivateWsEnvelope {
            data: FastPrivateWsData::Ignored,
        }) => true,
        Ok(FastPrivateWsEnvelope {
            data: FastPrivateWsData::NeedsFallback,
        })
        | Err(_) => {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                publish_private_ws_event_with_state(
                    tx,
                    receipt_tx,
                    active_orders,
                    generation,
                    &value,
                );
                true
            } else {
                false
            }
        }
    }
}

#[cfg(test)]
fn publish_private_ws_text_event(tx: &broadcast::Sender<ExecutionEvent>, text: &str) -> bool {
    publish_private_ws_text_event_with_state(tx, None, None, 1, text)
}

#[cfg(test)]
fn publish_private_ws_event(tx: &broadcast::Sender<ExecutionEvent>, value: &serde_json::Value) {
    publish_private_ws_event_with_state(tx, None, None, 1, value);
}

fn publish_private_ws_event_with_state(
    tx: &broadcast::Sender<ExecutionEvent>,
    receipt_tx: Option<&broadcast::Sender<BybitPrivateOrderReceipt>>,
    active_orders: Option<&Arc<std::sync::Mutex<BybitActiveOrderCache>>>,
    generation: u64,
    value: &serde_json::Value,
) {
    let topic = value
        .get("topic")
        .and_then(|entry| entry.as_str())
        .unwrap_or("");
    let Some(entries) = value.get("data").and_then(|entry| entry.as_array()) else {
        return;
    };
    if !matches!(topic, "order.spot" | "execution.spot") {
        return;
    }

    for entry in entries {
        if entry.get("category").and_then(|value| value.as_str()) != Some("spot") {
            continue;
        }
        let venue_order_id = entry
            .get("orderId")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty());
        let client_order_id = entry
            .get("orderLinkId")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty());
        let order_id = client_order_id
            .or(venue_order_id)
            .map(|value| OrderId(value.to_string()));
        let Some(order_id) = order_id else {
            continue;
        };

        if topic.starts_with("order") {
            let status = entry
                .get("orderStatus")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            let parsed_qty = entry
                .get("qty")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .and_then(|s| hft_core::parse_decimal_fast(s).ok());
            let parsed_price = entry
                .get("price")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .and_then(|s| hft_core::parse_decimal_fast(s).ok());
            let parsed_cum_exec = entry
                .get("cumExecQty")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .and_then(|s| hft_core::parse_decimal_fast(s).ok());
            let receipt = BybitPrivateOrderReceipt {
                stream_generation: generation,
                order_id: venue_order_id.map(str::to_owned),
                order_link_id: client_order_id.map(str::to_owned),
                status: status.to_string(),
                qty: parsed_qty,
                price: parsed_price,
                cum_exec_qty: parsed_cum_exec,
                reject_reason: entry
                    .get("rejectReason")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            };
            if let Some(cache_lock) = active_orders {
                if let Ok(mut cache) = cache_lock.lock() {
                    cache.apply_order_receipt(generation, &receipt);
                }
            }
            if let Some(rtx) = receipt_tx {
                let _ = rtx.send(receipt);
            }
            let timestamp = entry
                .get("updatedTime")
                .and_then(|value| value.as_str())
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or_else(|| hft_core::now_micros() / 1000)
                * 1000;
            match status {
                "New" | "Created" => {
                    let _ = tx.send(ExecutionEvent::OrderAck {
                        order_id,
                        timestamp,
                    });
                }
                "Cancelled" | "PartiallyFilledCanceled" | "Deactivated" => {
                    let _ = tx.send(ExecutionEvent::OrderCanceled {
                        order_id,
                        timestamp,
                    });
                }
                "Rejected" => {
                    let reason = entry
                        .get("rejectReason")
                        .and_then(|value| value.as_str())
                        .filter(|value| !value.is_empty())
                        .unwrap_or("Exchange rejected")
                        .to_string();
                    let _ = tx.send(ExecutionEvent::OrderReject {
                        order_id,
                        reason,
                        timestamp,
                    });
                }
                _ => {}
            }
        } else if topic.starts_with("execution") {
            let price = entry
                .get("execPrice")
                .and_then(|value| value.as_str())
                .and_then(|value| Price::from_str(value).ok());
            let quantity = entry
                .get("execQty")
                .and_then(|value| value.as_str())
                .and_then(|value| Quantity::from_str(value).ok());
            let timestamp = entry
                .get("execTime")
                .and_then(|value| value.as_str())
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or_else(|| hft_core::now_micros() / 1000)
                * 1000;
            if let (Some(price), Some(quantity)) = (price, quantity) {
                let raw_exec_id = entry
                    .get("execId")
                    .and_then(|value| value.as_str())
                    .filter(|value| !value.is_empty());
                if let Some(cache_lock) = active_orders {
                    if let Ok(mut cache) = cache_lock.lock() {
                        cache.apply_execution_fill(
                            generation,
                            venue_order_id,
                            client_order_id,
                            raw_exec_id,
                            quantity.0,
                        );
                    }
                }
                let fill_id = raw_exec_id
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| format!("BYBIT-{timestamp}"));
                let _ = tx.send(ExecutionEvent::Fill {
                    order_id,
                    price,
                    quantity,
                    timestamp,
                    fill_id,
                });
            }
        }
    }
}

impl BybitExecutionClient {
    async fn place_order_envelope_traced_shared(
        &self,
        envelope: &OrderIntentEnvelope,
    ) -> ExecutionSubmissionAttempt {
        let intent = &envelope.intent;
        let caps = self.execution_capabilities();
        if !caps.supports_tif(intent.time_in_force) {
            return ExecutionSubmissionAttempt::without_transport_timing(Err(
                HftError::InvalidOrder(format!(
                    "Bybit does not support time_in_force {:?}",
                    intent.time_in_force
                )),
            ));
        }
        if let Err(err) = require_spot_intent(intent) {
            return ExecutionSubmissionAttempt::without_transport_timing(Err(err));
        }
        let client_order_id = match validate_cex_envelope_order_id(
            envelope,
            b"-_",
            "Bybit orderLinkId must be 1-36 ASCII characters [A-Za-z0-9-_]",
        ) {
            Ok(id) => id,
            Err(err) => return ExecutionSubmissionAttempt::without_transport_timing(Err(err)),
        };
        if matches!(
            self.config.mode,
            ExecutionMode::Live | ExecutionMode::Testnet
        ) {
            if let Err(err) = self.require_private_access("place_order") {
                return ExecutionSubmissionAttempt::without_transport_timing(Err(err));
            }
            let (gen_before, epoch_before) = self.current_cache_fence();
            let was_connected = self.is_private_stream_connected();
            let payload = build_bybit_ws_order_request_raw(intent, &client_order_id);
            let Some(ws_order) = self.ws_order.as_ref() else {
                return ExecutionSubmissionAttempt::without_transport_timing(Err(
                    HftError::Network("Bybit WS order channel is not connected".to_string()),
                ));
            };
            let attempt = match ws_order
                .submit_raw_traced(client_order_id.clone(), payload)
                .await
            {
                Ok(attempt) => attempt,
                Err(err) => return ExecutionSubmissionAttempt::without_transport_timing(Err(err)),
            };
            let write_started = attempt.write_started_mono_us;
            let write_returned = attempt.write_returned_mono_us;
            let response_received = attempt.decoded_response_mono_us;
            let raw = match attempt.outcome {
                Ok(raw) => raw,
                Err(err) => {
                    return ExecutionSubmissionAttempt {
                        outcome: Err(err),
                        userspace_write_started_mono_us: write_started,
                        userspace_write_returned_mono_us: write_returned,
                        response_received_mono_us: response_received,
                    };
                }
            };
            let parsed = parse_bybit_ws_order_response_with_venue_id_raw(&raw, &client_order_id);
            let outcome = match parsed {
                Ok((oid, venue_order_id)) => {
                    if was_connected && self.is_private_stream_connected() {
                        let gen_after = self.current_private_generation();
                        if gen_before == gen_after {
                            if let Some(vid) = venue_order_id {
                                let now = hft_core::now_micros();
                                let open_order = OpenOrder {
                                    order_id: OrderId(vid),
                                    client_order_id: Some(client_order_id),
                                    symbol: intent.symbol.clone(),
                                    side: intent.side,
                                    order_type: intent.order_type,
                                    original_quantity: intent.quantity,
                                    remaining_quantity: intent.quantity,
                                    filled_quantity: Quantity(Decimal::ZERO),
                                    price: intent.price,
                                    status: ports::OrderStatus::New,
                                    created_at: now,
                                    updated_at: now,
                                };
                                if let Ok(mut cache) = self.active_orders.lock() {
                                    cache.insert_placed_order(gen_after, epoch_before, open_order);
                                }
                            }
                        }
                    }
                    Ok(oid)
                }
                Err(err) => Err(err),
            };
            return ExecutionSubmissionAttempt {
                outcome,
                userspace_write_started_mono_us: write_started,
                userspace_write_returned_mono_us: write_returned,
                response_received_mono_us: response_received,
            };
        }
        // Paper
        let oid = OrderId(client_order_id);
        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(ExecutionEvent::OrderAck {
                order_id: oid.clone(),
                timestamp: hft_core::now_micros(),
            });
            if let Some(p) = intent.price {
                let _ = tx.send(ExecutionEvent::Fill {
                    order_id: oid.clone(),
                    price: p,
                    quantity: intent.quantity,
                    timestamp: hft_core::now_micros(),
                    fill_id: format!("BBFILL-{}", hft_core::now_micros()),
                });
            }
        }
        ExecutionSubmissionAttempt::without_transport_timing(Ok(oid))
    }

    async fn cancel_order_shared(&self, order_id: &OrderId) -> HftResult<()> {
        if matches!(
            self.config.mode,
            ExecutionMode::Live | ExecutionMode::Testnet
        ) {
            self.require_private_access("cancel_order")?;
            let mut mutation_events = self.mutation_event_receiver()?;
            let remote_order = self.resolve_open_order_for_mutation(order_id).await?;
            self.require_continuous_mutation_stream(&mut mutation_events)?;
            let gen_before_submit = self.current_private_generation();
            let mut reconciliation_guard =
                OrderReconciliationGuard::new(Arc::clone(&self.active_orders), &remote_order);
            // Bybit WS `order.cancel` retCode=0 only acknowledges request submission, just like
            // `POST /v5/order/cancel`. Keep private-stream terminal confirmation on both
            // transports, and enforce post-cancel REST absence readback in StrictRestReadback.
            let submit_result = if let Some(ws_order) = self.ws_order.clone() {
                let seq = self.ws_request_seq.fetch_add(1, Ordering::Relaxed);
                let req_id = format!("bb-cancel-{seq}");
                let payload = build_bybit_ws_cancel_request_raw(
                    &req_id,
                    remote_order.symbol.as_str(),
                    &remote_order.order_id.0,
                );
                match ws_order.submit_raw_traced(req_id, payload).await {
                    Ok(attempt) => match attempt.outcome {
                        Ok(raw) => {
                            parse_bybit_ws_cancel_response_raw(&raw, &remote_order.order_id.0)
                        }
                        Err(error) => Err(bybit_ambiguous_mutation_error(
                            "order cancel",
                            &remote_order.order_id.0,
                            &error.to_string(),
                        )),
                    },
                    Err(error) => Err(bybit_ambiguous_mutation_error(
                        "order cancel",
                        &remote_order.order_id.0,
                        &error.to_string(),
                    )),
                }
            } else {
                let body = serde_json::json!({
                    "category": "spot",
                    "symbol": remote_order.symbol.as_str(),
                    "orderId": remote_order.order_id.0.clone(),
                })
                .to_string();
                self.submit_order_mutation_shared(
                    "/v5/order/cancel",
                    "order cancel",
                    body,
                    &remote_order.order_id.0,
                )
                .await
            };
            let result = match submit_result {
                Ok(()) => {
                    self.wait_for_cancellation(&mut mutation_events, &remote_order)
                        .await?;
                    if let Ok(mut cache) = self.active_orders.lock() {
                        cache.remove_by_venue_or_client(
                            Some(remote_order.order_id.0.as_str()),
                            remote_order.client_order_id.as_deref(),
                        );
                    }
                    match self.mutation_verification_mode {
                        BybitMutationVerificationMode::StrictRestReadback => {
                            self.confirm_order_absent(&remote_order).await
                        }
                        BybitMutationVerificationMode::AuthoritativePrivateStream => {
                            if self.current_private_generation() != gen_before_submit
                                || self
                                    .require_continuous_mutation_stream(&mut mutation_events)
                                    .is_err()
                            {
                                return Err(HftError::Execution(format!(
                                    "Bybit cancel stream continuity failed for {}; reconciliation required",
                                    remote_order.order_id.0
                                )));
                            }
                            Ok(())
                        }
                    }
                }
                Err(error) => Err(error),
            };
            if result.is_ok() {
                reconciliation_guard.disarm();
            }
            drop(reconciliation_guard);

            // 如果熔斷器開啟，發送告警
            if let Err(ref e) = result {
                self.resilience
                    .alert_if_circuit_open(
                        ExecutionAlertType::CircuitOpen,
                        "cancel_order",
                        format!("撤單失敗且熔斷器已開啟 (order_id={}): {}", order_id.0, e),
                        e,
                    )
                    .await;
            }

            return result;
        }
        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(ExecutionEvent::OrderCanceled {
                order_id: order_id.clone(),
                timestamp: hft_core::now_micros(),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl ExecutionClient for BybitExecutionClient {
    fn execution_capabilities(&self) -> ports::VenueExecutionCapabilities {
        ports::VenueExecutionCapabilities::for_venue(hft_core::VenueId::BYBIT_LINEAR)
    }

    async fn place_order(&mut self, intent: ports::OrderIntent) -> HftResult<OrderId> {
        self.place_order_envelope(&OrderIntentEnvelope::new(intent, Default::default()))
            .await
    }

    async fn place_order_envelope(&mut self, envelope: &OrderIntentEnvelope) -> HftResult<OrderId> {
        self.last_submission_timing = None;
        let attempt = self.place_order_envelope_traced_shared(envelope).await;
        if attempt.userspace_write_started_mono_us.is_some()
            || attempt.userspace_write_returned_mono_us.is_some()
            || attempt.response_received_mono_us.is_some()
        {
            self.last_submission_timing = Some((
                attempt.userspace_write_started_mono_us,
                attempt.userspace_write_returned_mono_us,
                attempt.response_received_mono_us,
            ));
        }
        attempt.outcome
    }

    async fn place_order_envelope_traced(
        &mut self,
        envelope: &OrderIntentEnvelope,
    ) -> ExecutionSubmissionAttempt {
        self.last_submission_timing = None;
        self.place_order_envelope_traced_shared(envelope).await
    }

    fn supports_concurrent_dispatch(&self) -> bool {
        matches!(
            self.config.mode,
            ExecutionMode::Live | ExecutionMode::Testnet
        ) && self.ws_order.is_some()
    }

    async fn place_order_envelope_traced_concurrent(
        &self,
        envelope: &OrderIntentEnvelope,
    ) -> ExecutionSubmissionAttempt {
        self.place_order_envelope_traced_shared(envelope).await
    }

    async fn cancel_order(&mut self, order_id: &OrderId) -> HftResult<()> {
        if matches!(
            self.config.mode,
            ExecutionMode::Live | ExecutionMode::Testnet
        ) && self.ws_order.is_none()
        {
            self.ensure_http()?;
        }
        self.cancel_order_shared(order_id).await
    }

    async fn cancel_order_concurrent(&self, order_id: &OrderId) -> HftResult<()> {
        self.cancel_order_shared(order_id).await
    }

    async fn modify_order(
        &mut self,
        order_id: &OrderId,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
    ) -> HftResult<OrderId> {
        if matches!(
            self.config.mode,
            ExecutionMode::Live | ExecutionMode::Testnet
        ) {
            self.require_private_access("modify_order")?;
            let mut mutation_events = self.mutation_event_receiver()?;
            if new_quantity.is_none() && new_price.is_none() {
                return Err(HftError::InvalidOrder(
                    "Bybit amend requires a new quantity or price".to_string(),
                ));
            }
            let remote_order = self.resolve_open_order_for_mutation(order_id).await?;
            if remote_order.order_type != hft_core::OrderType::Limit {
                return Err(HftError::InvalidOrder(format!(
                    "Bybit amend requires an existing Spot limit order; cancel and submit a reviewed intent for {}",
                    order_id.0
                )));
            }
            if remote_order.filled_quantity.0 != Decimal::ZERO {
                return Err(HftError::InvalidOrder(format!(
                    "Bybit amend requires an unfilled order; cancel and submit a reviewed intent for {}",
                    order_id.0
                )));
            }
            if new_quantity.is_some_and(|quantity| quantity.0 <= Decimal::ZERO) {
                return Err(HftError::InvalidOrder(
                    "Bybit amend quantity must be positive".to_string(),
                ));
            }
            if new_quantity.is_some_and(|quantity| quantity > remote_order.remaining_quantity) {
                return Err(HftError::Risk(format!(
                    "Bybit amend cannot increase quantity for {} without a new risk-reviewed intent",
                    order_id.0
                )));
            }
            if new_price.is_some_and(|price| price.0 <= Decimal::ZERO) {
                return Err(HftError::InvalidOrder(
                    "Bybit amend price must be positive".to_string(),
                ));
            }
            self.require_continuous_mutation_stream(&mut mutation_events)?;
            if self.mutation_verification_mode
                == BybitMutationVerificationMode::AuthoritativePrivateStream
            {
                if let Some(fresh) = self.cached_open_order(order_id) {
                    if fresh.filled_quantity.0 != Decimal::ZERO {
                        return Err(HftError::InvalidOrder(format!(
                            "Bybit amend requires an unfilled order; cancel and submit a reviewed intent for {}",
                            order_id.0
                        )));
                    }
                    if new_quantity.is_some_and(|quantity| quantity > fresh.remaining_quantity) {
                        return Err(HftError::Risk(format!(
                            "Bybit amend cannot increase quantity for {} without a new risk-reviewed intent",
                            order_id.0
                        )));
                    }
                }
            }
            let mut receipt_events = (self.mutation_verification_mode
                == BybitMutationVerificationMode::AuthoritativePrivateStream)
                .then(|| self.receipt_receiver())
                .transpose()?;
            let gen_before_submit = self.current_private_generation();
            self.require_continuous_mutation_stream(&mut mutation_events)?;
            if self.current_private_generation() != gen_before_submit {
                return Err(HftError::Execution(
                    "Bybit private stream generation changed before amend; request not submitted"
                        .to_string(),
                ));
            }
            let expected_qty = new_quantity.unwrap_or(remote_order.original_quantity);
            let expected_price = new_price.or(remote_order.price);
            let mut reconciliation_guard =
                OrderReconciliationGuard::new(Arc::clone(&self.active_orders), &remote_order);
            // Bybit WS `order.amend` retCode=0 only acknowledges submission, just like
            // `POST /v5/order/amend`. Confirm matching-engine state from private-stream receipts
            // (AuthoritativePrivateStream) or REST readback (StrictRestReadback).
            if let Some(ws_order) = self.ws_order.clone() {
                let seq = self.ws_request_seq.fetch_add(1, Ordering::Relaxed);
                let req_id = format!("bb-amend-{seq}");
                let payload = build_bybit_ws_amend_request_raw(
                    &req_id,
                    remote_order.symbol.as_str(),
                    &remote_order.order_id.0,
                    new_quantity,
                    new_price,
                );
                match ws_order.submit_raw_traced(req_id, payload).await {
                    Ok(attempt) => match attempt.outcome {
                        Ok(raw) => {
                            parse_bybit_ws_amend_response_raw(&raw, &remote_order.order_id.0)?
                        }
                        Err(error) => {
                            return Err(bybit_ambiguous_mutation_error(
                                "order amend",
                                &remote_order.order_id.0,
                                &error.to_string(),
                            ));
                        }
                    },
                    Err(error) => {
                        return Err(bybit_ambiguous_mutation_error(
                            "order amend",
                            &remote_order.order_id.0,
                            &error.to_string(),
                        ));
                    }
                }
            } else {
                let mut request = serde_json::json!({
                    "category": "spot",
                    "symbol": remote_order.symbol.as_str(),
                    "orderId": remote_order.order_id.0.clone(),
                });
                if let Some(quantity) = new_quantity {
                    request["qty"] = serde_json::Value::String(quantity.0.to_string());
                }
                if let Some(price) = new_price {
                    request["price"] = serde_json::Value::String(price.0.to_string());
                }
                self.submit_order_mutation(
                    "/v5/order/amend",
                    "order amend",
                    request.to_string(),
                    &remote_order.order_id.0,
                )
                .await?;
            }
            match self.mutation_verification_mode {
                BybitMutationVerificationMode::StrictRestReadback => {
                    self.wait_for_amend(&mut mutation_events, &remote_order)
                        .await?;
                    self.confirm_order_amended(&remote_order, new_quantity, new_price)
                        .await?;
                }
                BybitMutationVerificationMode::AuthoritativePrivateStream => {
                    let confirmed_via_stream = match (receipt_events.as_mut(), expected_price) {
                        (Some(receipts), Some(exp_price)) => {
                            self.wait_for_amend_authoritative(
                                &mut mutation_events,
                                receipts,
                                &remote_order,
                                AmendExpectation {
                                    qty: expected_qty,
                                    price: exp_price,
                                    stream_generation: gen_before_submit,
                                },
                            )
                            .await?
                        }
                        _ => {
                            self.wait_for_amend(&mut mutation_events, &remote_order)
                                .await?;
                            false
                        }
                    };
                    if !confirmed_via_stream {
                        self.confirm_order_amended(&remote_order, new_quantity, new_price)
                            .await?;
                    }
                }
            }
            reconciliation_guard.disarm();
            drop(reconciliation_guard);
            if self.is_private_stream_connected()
                && self.current_private_generation() == gen_before_submit
            {
                if let Ok(mut cache) = self.active_orders.lock() {
                    cache.apply_confirmed_amend(
                        gen_before_submit,
                        &remote_order.order_id.0,
                        new_quantity,
                        new_price,
                    );
                }
            }
            if let Some(tx) = &self.event_tx {
                let _ = tx.send(ExecutionEvent::OrderModified {
                    order_id: order_id.clone(),
                    new_quantity,
                    new_price,
                    timestamp: hft_core::now_micros(),
                });
            }
            return Ok(order_id.clone());
        }
        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(ExecutionEvent::OrderModified {
                order_id: order_id.clone(),
                new_quantity,
                new_price,
                timestamp: hft_core::now_micros(),
            });
        }
        Ok(order_id.clone())
    }

    async fn execution_stream(&self) -> HftResult<BoxStream<ExecutionEvent>> {
        if let Some(ref tx) = self.event_tx {
            let rx = tx.subscribe();
            let s = tokio_stream::wrappers::BroadcastStream::new(rx).map(|result| match result {
                Ok(event) => Ok(event),
                Err(error) => Ok(ExecutionEvent::ReconciliationRequired {
                    reason: format!(
                        "Bybit private execution stream lagged and has no in-process watermark recovery; restart is required: {error}"
                    ),
                    timestamp: hft_core::now_micros(),
                }),
            });
            return Ok(Box::pin(s));
        }
        Ok(Box::pin(futures::stream::empty()))
    }

    fn asset_inventory_capability(&self) -> AssetInventoryCapability {
        AssetInventoryCapability::AuthoritativeAssetInventory {
            product_type: ProductType::Spot,
        }
    }

    async fn get_balance(&self) -> HftResult<Vec<AccountBalance>> {
        self.require_private_access("get_balance")?;
        let http = self.snapshot_http()?;
        let query = "accountType=UNIFIED";
        let path = format!("/v5/account/wallet-balance?{query}");
        let headers =
            self.signer
                .generate_headers("GET", "/v5/account/wallet-balance", query, None);
        let response = http
            .get(&path, Some(headers))
            .await
            .map_err(|error| HftError::Network(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(classify_bybit_http_error(status, &body));
        }
        let response: BybitWalletResponse = HttpClient::parse_json(response)
            .await
            .map_err(|error| HftError::Parse(format!("Bybit wallet response: {error}")))?;
        parse_bybit_wallet_response(response)
    }

    fn supports_position_snapshot(&self) -> bool {
        false
    }

    async fn get_positions(&self) -> HftResult<Vec<ports::Position>> {
        Err(HftError::Config(
            "Bybit Spot inventory is represented by wallet-balance snapshots, not derivatives positions"
                .to_string(),
        ))
    }

    fn supports_recent_fills_snapshot(&self) -> bool {
        true
    }

    async fn list_recent_fills(&self) -> HftResult<Vec<AccountFill>> {
        self.require_private_access("list_recent_fills")?;
        let http = self.snapshot_http()?;
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        let mut seen_fills = HashMap::<String, AccountFill>::new();
        let mut fills = Vec::new();
        for _ in 0..100 {
            let query = {
                let mut query = "category=spot&limit=100".to_string();
                if let Some(cursor) = &cursor {
                    if !cursor.is_ascii()
                        || cursor
                            .bytes()
                            .any(|byte| byte.is_ascii_whitespace() || matches!(byte, b'&' | b'#'))
                    {
                        return Err(HftError::Parse(
                            "Bybit recent-fill cursor contains unsafe query characters".to_string(),
                        ));
                    }
                    query.push_str("&cursor=");
                    query.push_str(cursor);
                }
                query
            };
            let path = format!("/v5/execution/list?{query}");
            let headers = self
                .signer
                .generate_headers("GET", "/v5/execution/list", &query, None);
            let response = http
                .get(&path, Some(headers))
                .await
                .map_err(|error| HftError::Network(error.to_string()))?;
            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(classify_bybit_http_error(status, &body));
            }
            let response: BybitRecentFillsResponse = HttpClient::parse_json(response)
                .await
                .map_err(|error| HftError::Parse(format!("Bybit recent fills: {error}")))?;
            let (page, next_cursor) = parse_bybit_recent_fills_response(response)?;
            for fill in page {
                if let Some(existing) = seen_fills.get(&fill.fill_id) {
                    if existing.order_id != fill.order_id
                        || existing.symbol != fill.symbol
                        || existing.side != fill.side
                        || existing.price != fill.price
                        || existing.quantity != fill.quantity
                        || existing.fee != fill.fee
                        || existing.timestamp != fill.timestamp
                    {
                        return Err(HftError::Parse(format!(
                            "Bybit recent fills contain conflicting execId {}",
                            fill.fill_id
                        )));
                    }
                } else {
                    seen_fills.insert(fill.fill_id.clone(), fill.clone());
                    fills.push(fill);
                }
            }
            if next_cursor.is_empty() {
                return Ok(fills);
            }
            if !seen_cursors.insert(next_cursor.clone()) {
                return Err(HftError::Exchange(
                    "Bybit recent-fill pagination cursor is cyclic".to_string(),
                ));
            }
            cursor = Some(next_cursor);
        }
        Err(HftError::Exchange(
            "Bybit recent-fill pagination exceeded 100 pages".to_string(),
        ))
    }

    async fn connect(&mut self) -> HftResult<()> {
        self.resilience.init_default_executor(true);

        self.ensure_http()?;

        let (tx, _) = broadcast::channel(1000);

        if matches!(
            self.config.mode,
            ExecutionMode::Live | ExecutionMode::Testnet
        ) {
            if !has_private_credentials(&self.config.credentials) {
                return Err(HftError::Authentication(
                    "Bybit live/testnet connection requires API credentials".to_string(),
                ));
            }

            let ws_order_url = self
                .ws_order_url_override
                .clone()
                .unwrap_or_else(|| bybit_ws_order_url(&self.config.ws_private_url));
            let (ws_order, ws) = tokio::try_join!(
                BybitWsOrderClient::connect(
                    ws_order_url,
                    self.config.credentials.clone(),
                    std::time::Duration::from_millis(self.config.timeout_ms),
                ),
                connect_bybit_private_ws(&self.config.ws_private_url, &self.config.credentials),
            )?;
            self.ws_order = Some(ws_order);
            let (receipt_tx, _) = broadcast::channel(1000);
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let private_stream_connected = Arc::new(AtomicBool::new(true));
            let stream_health = PrivateStreamHealth {
                connected: Arc::clone(&private_stream_connected),
                generation: Arc::clone(&self.private_stream_generation),
                active_orders: Arc::clone(&self.active_orders),
                last_heartbeat: Arc::clone(&self.last_heartbeat),
            };
            stream_health.mark_connected();
            self.shutdown_tx = Some(shutdown_tx);
            self.private_stream_connected = Some(private_stream_connected);
            self.receipt_tx = Some(receipt_tx.clone());
            tokio::spawn(run_bybit_private_ws(
                self.config.ws_private_url.clone(),
                self.config.credentials.clone(),
                tx.clone(),
                receipt_tx,
                stream_health,
                shutdown_rx,
                ws,
            ));
        } else {
            self.receipt_tx = None;
            self.last_heartbeat
                .store(hft_core::now_micros(), Ordering::Release);
        }

        self.event_tx = Some(tx);
        self.connected = true;
        info!("[Bybit] 執行客戶端連接成功");
        Ok(())
    }

    async fn disconnect(&mut self) -> HftResult<()> {
        if let Some(shutdown) = self.shutdown_tx.take() {
            let _ = shutdown.send(true);
        }
        self.ws_order = None;
        self.event_tx = None;
        self.receipt_tx = None;
        self.private_stream_connected = None;
        let next_gen = self
            .private_stream_generation
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        if let Ok(mut cache) = self.active_orders.lock() {
            cache.reset_for_generation(next_gen);
        }
        self.last_heartbeat.store(0, Ordering::Release);
        self.connected = false;
        Ok(())
    }
    async fn health(&self) -> ports::ConnectionHealth {
        let uses_private_stream = matches!(
            self.config.mode,
            ExecutionMode::Live | ExecutionMode::Testnet
        );
        let private_connected = self
            .private_stream_connected
            .as_ref()
            .map(|flag| flag.load(Ordering::Acquire))
            .unwrap_or(!uses_private_stream);
        ports::ConnectionHealth {
            connected: self.connected && private_connected,
            latency_ms: Some(1.0),
            last_heartbeat: self.last_heartbeat.load(Ordering::Acquire),
        }
    }

    async fn list_open_orders(&self) -> HftResult<Vec<OpenOrder>> {
        self.require_private_access("list_open_orders")?;
        let http = self.snapshot_http()?;
        let (gen_before, epoch_before) = self.current_cache_fence();
        let was_connected = self.is_private_stream_connected();

        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        let mut seen_order_ids = HashSet::new();
        let mut orders = Vec::new();
        for _ in 0..100 {
            let query = {
                let mut serializer = url::form_urlencoded::Serializer::new(String::new());
                serializer
                    .append_pair("category", "spot")
                    .append_pair("limit", "50");
                if let Some(cursor) = &cursor {
                    serializer.append_pair("cursor", cursor);
                }
                serializer.finish()
            };
            let path = format!("/v5/order/realtime?{query}");
            let headers = self
                .signer
                .generate_headers("GET", "/v5/order/realtime", &query, None);
            let response = http
                .get(&path, Some(headers))
                .await
                .map_err(|error| HftError::Network(error.to_string()))?;
            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(classify_bybit_http_error(status, &body));
            }
            let response: BybitOpenOrdersResponse = HttpClient::parse_json(response)
                .await
                .map_err(|error| HftError::Parse(format!("Bybit open orders: {error}")))?;
            let next_cursor = response
                .result
                .as_ref()
                .ok_or_else(|| {
                    HftError::Parse("Bybit open-orders response missing result".to_string())
                })?
                .next_page_cursor
                .clone()
                .ok_or_else(|| {
                    HftError::Parse("Bybit open-orders response missing nextPageCursor".to_string())
                })?;
            for order in parse_bybit_open_orders_response(response)? {
                if seen_order_ids.insert(order.order_id.0.clone()) {
                    orders.push(order);
                }
            }
            if next_cursor.is_empty() {
                if was_connected && self.is_private_stream_connected() {
                    let gen_after = self.current_private_generation();
                    if gen_before == gen_after {
                        if let Ok(mut cache) = self.active_orders.lock() {
                            for order in &orders {
                                cache.upsert_snapshot_order(gen_after, epoch_before, order.clone());
                            }
                        }
                    }
                }
                return Ok(orders);
            }
            if !seen_cursors.insert(next_cursor.clone()) {
                return Err(HftError::Exchange(
                    "Bybit open-order pagination cursor is cyclic".to_string(),
                ));
            }
            cursor = Some(next_cursor);
        }
        Err(HftError::Exchange(
            "Bybit open-order pagination exceeded 100 pages".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use hft_core::{OrderType, ProductType, Side, Symbol, TimeInForce};
    use integration::signing::BybitCredentials;
    use ports::{ExecutionClient, OrderIntent, OrderIntentLifecycle};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn make_test_config(mode: ExecutionMode) -> BybitExecutionConfig {
        BybitExecutionConfig {
            credentials: BybitCredentials {
                api_key: "test_key".to_string(),
                secret_key: "test_secret".to_string(),
            },
            mode,
            rest_base_url: "https://api.bybit.com".to_string(),
            ws_private_url: "wss://stream.bybit.com/v5/private".to_string(),
            timeout_ms: 5000,
        }
    }

    async fn bybit_rest_server(
        responses: Vec<String>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for body in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0_u8; 16 * 1024];
                let size = socket.read(&mut request).await.unwrap();
                requests.push(String::from_utf8_lossy(&request[..size]).to_string());
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        (format!("http://{address}"), task)
    }

    async fn bybit_rest_server_with_request_signal(
        responses: Vec<String>,
    ) -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<usize>,
        tokio::task::JoinHandle<Vec<String>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (signal_tx, signal_rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (index, body) in responses.into_iter().enumerate() {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0_u8; 16 * 1024];
                let size = socket.read(&mut request).await.unwrap();
                requests.push(String::from_utf8_lossy(&request[..size]).to_string());
                let _ = signal_tx.send(index);
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        (format!("http://{address}"), signal_rx, task)
    }

    fn attach_mutation_events(
        client: &mut BybitExecutionClient,
    ) -> broadcast::Sender<ExecutionEvent> {
        let (tx, _) = broadcast::channel(4);
        client.event_tx = Some(tx.clone());
        client.private_stream_connected = Some(Arc::new(AtomicBool::new(true)));
        tx
    }

    fn spot_open_orders_response(order_id: &str, client_order_id: &str) -> String {
        spot_open_orders_response_with_values(order_id, client_order_id, "1", "100")
    }

    fn spot_open_orders_response_with_values(
        order_id: &str,
        client_order_id: &str,
        quantity: &str,
        price: &str,
    ) -> String {
        spot_open_orders_response_with_order_type(
            order_id,
            client_order_id,
            quantity,
            price,
            "Limit",
        )
    }

    fn spot_open_orders_response_with_order_type(
        order_id: &str,
        client_order_id: &str,
        quantity: &str,
        price: &str,
        order_type: &str,
    ) -> String {
        format!(
            r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"orderId":"{order_id}","orderLinkId":"{client_order_id}","symbol":"BTCUSDT","side":"Buy","orderType":"{order_type}","qty":"{quantity}","cumExecQty":"0","price":"{price}","orderStatus":"New","createdTime":"1","updatedTime":"2"}}],"nextPageCursor":""}}}}"#
        )
    }

    #[test]
    fn exchange_rate_limits_are_classified_without_retrying_order_submission() {
        assert!(matches!(
            classify_bybit_response_error("order create", 10006, "Too many visits"),
            HftError::RateLimit(_)
        ));
        assert!(matches!(
            classify_bybit_http_error(reqwest::StatusCode::FORBIDDEN, "access too frequent"),
            HftError::RateLimit(_)
        ));
        assert!(matches!(
            classify_bybit_response_error("order create", 110007, "insufficient balance"),
            HftError::Exchange(_)
        ));
    }

    #[test]
    fn test_config_creation() {
        let config = make_test_config(ExecutionMode::Paper);
        assert_eq!(config.rest_base_url, "https://api.bybit.com");
        assert_eq!(config.ws_private_url, "wss://stream.bybit.com/v5/private");
        assert_eq!(config.timeout_ms, 5000);
        assert_eq!(config.mode, ExecutionMode::Paper);
    }

    #[test]
    fn test_config_clone() {
        let config = make_test_config(ExecutionMode::Live);
        let cloned = config.clone();
        assert_eq!(cloned.rest_base_url, config.rest_base_url);
        assert_eq!(cloned.mode, config.mode);
    }

    #[test]
    fn test_config_debug() {
        let config = make_test_config(ExecutionMode::Paper);
        let debug_str = format!("{:?}", config);
        assert!(debug_str.contains("BybitExecutionConfig"));
    }

    #[test]
    fn private_ws_auth_uses_bybit_v5_get_realtime_signature() {
        let credentials = BybitCredentials {
            api_key: "test_key".to_string(),
            secret_key: "test_secret".to_string(),
        };

        let payload = bybit_private_ws_auth_payload(&credentials, 123_456);

        assert_eq!(payload["op"], "auth");
        assert_eq!(payload["args"][0], "test_key");
        assert_eq!(payload["args"][1], 123_456);
        assert_eq!(
            payload["args"][2],
            "c78e068710f8dfc40c7c66173ff9bbce29560787724e255b5cdd76b81f05ede9"
        );
    }

    #[test]
    fn test_client_creation() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BybitExecutionClient::new(config).unwrap();
        assert!(!client.connected);
        assert!(client.event_tx.is_none());
        assert!(client.http.is_none());
    }

    #[test]
    fn test_execution_mode_reexport() {
        // Verify ExecutionMode is properly re-exported
        let paper = ExecutionMode::Paper;
        let live = ExecutionMode::Live;
        let testnet = ExecutionMode::Testnet;
        assert_eq!(paper, ExecutionMode::Paper);
        assert_eq!(live, ExecutionMode::Live);
        assert_eq!(testnet, ExecutionMode::Testnet);
    }

    #[test]
    fn test_resilience_stats_none_before_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BybitExecutionClient::new(config).unwrap();
        assert!(client.resilience_stats().is_none());
    }

    #[test]
    fn test_with_alert_callback() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let config = make_test_config(ExecutionMode::Paper);
        let called = Arc::new(AtomicBool::new(false));
        let called_clone = Arc::clone(&called);

        let client = BybitExecutionClient::new(config)
            .unwrap()
            .with_alert_callback(move |_alert| {
                called_clone.store(true, Ordering::SeqCst);
            });

        // Alert callback should be set
        assert!(client.resilience.has_alert_callback());
    }

    #[tokio::test]
    async fn test_health_check_initial() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BybitExecutionClient::new(config).unwrap();
        let health = client.health().await;

        assert!(!health.connected);
        assert!(health.latency_ms.is_some());
        assert_eq!(health.last_heartbeat, 0);
    }

    #[tokio::test]
    async fn test_connect_paper_mode() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BybitExecutionClient::new(config).unwrap();

        let result = client.connect().await;
        assert!(result.is_ok());
        assert!(client.connected);
        assert!(client.event_tx.is_some());
        assert!(client.resilience.has_executor());
    }

    #[tokio::test]
    async fn live_connect_without_credentials_is_rejected_before_network_io() {
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.credentials = BybitCredentials {
            api_key: String::new(),
            secret_key: String::new(),
        };
        let mut client = BybitExecutionClient::new(config).unwrap();

        let error = client.connect().await.unwrap_err();

        assert!(error.to_string().contains("requires API credentials"));
        assert!(!client.connected);
    }

    #[tokio::test]
    async fn wallet_snapshot_uses_private_unified_scope_without_connecting() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"accountType":"UNIFIED","coin":[{"coin":"USDT","walletBalance":"12.5","locked":"2.5","usdValue":"12.5","spotBorrow":"0"}]}]}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let balances = client.get_balance().await.unwrap();
        let requests = server.await.unwrap();

        assert_eq!(balances.len(), 1);
        assert_eq!(balances[0].asset, "USDT");
        assert_eq!(balances[0].total, Decimal::new(125, 1));
        assert_eq!(balances[0].frozen, Decimal::new(25, 1));
        assert_eq!(balances[0].available, Decimal::new(100, 1));
        assert_eq!(balances[0].usd_value, Some(Decimal::new(125, 1)));
        assert_eq!(
            client.asset_inventory_capability(),
            AssetInventoryCapability::AuthoritativeAssetInventory {
                product_type: ProductType::Spot,
            }
        );
        assert_eq!(
            client.asset_inventory_from_balances(&balances).unwrap()[0],
            AssetInventoryRecord {
                asset: "USDT".to_string(),
                available: Decimal::new(100, 1),
                locked: Decimal::new(25, 1),
                total: Decimal::new(125, 1),
                usd_value: Some(Decimal::new(125, 1)),
            }
        );
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET /v5/account/wallet-balance?accountType=UNIFIED"));
    }

    #[tokio::test]
    async fn wallet_snapshot_without_credentials_fails_before_network_io() {
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.credentials = BybitCredentials {
            api_key: String::new(),
            secret_key: String::new(),
        };
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.get_balance().await.unwrap_err();

        assert!(matches!(
            error,
            HftError::Authentication(message) if message.contains("API credentials")
        ));
    }

    #[tokio::test]
    async fn wallet_snapshot_rejects_malformed_balances() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"accountType":"UNIFIED","coin":[{"coin":"USDT","walletBalance":"12.5","locked":"bad","usdValue":"12.5","spotBorrow":"0"}]}]}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.get_balance().await.unwrap_err();
        let _ = server.await.unwrap();

        assert!(matches!(error, HftError::Parse(message) if message.contains("locked")));
    }

    #[tokio::test]
    async fn wallet_snapshot_rejects_inconsistent_balances() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"accountType":"UNIFIED","coin":[{"coin":"USDT","walletBalance":"1","locked":"2","usdValue":"1","spotBorrow":"0"}]}]}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.get_balance().await.unwrap_err();
        let _ = server.await.unwrap();

        assert!(matches!(error, HftError::Parse(message) if message.contains("negative amount")));
    }

    #[tokio::test]
    async fn wallet_snapshot_rejects_unrepresented_spot_borrow() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"accountType":"UNIFIED","coin":[{"coin":"USDT","walletBalance":"12.5","locked":"0","usdValue":"12.5","spotBorrow":"1"}]}]}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.get_balance().await.unwrap_err();
        let _ = server.await.unwrap();

        assert!(matches!(error, HftError::Parse(message) if message.contains("spotBorrow")));
    }

    #[tokio::test]
    async fn wallet_snapshot_rejects_negative_valuation() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"accountType":"UNIFIED","coin":[{"coin":"USDT","walletBalance":"0","locked":"0","usdValue":"-1","spotBorrow":"0"}]}]}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.get_balance().await.unwrap_err();
        let _ = server.await.unwrap();

        assert!(matches!(error, HftError::Parse(message) if message.contains("usdValue")));
    }

    #[tokio::test]
    async fn wallet_snapshot_rejects_empty_inventory() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[]}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.get_balance().await.unwrap_err();
        let _ = server.await.unwrap();

        assert!(matches!(error, HftError::Parse(message) if message.contains("one UNIFIED")));
    }

    #[tokio::test]
    async fn wallet_snapshot_rejects_padded_asset_identity() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"accountType":"UNIFIED","coin":[{"coin":" USDT","walletBalance":"1","locked":"0","usdValue":"1","spotBorrow":"0"}]}]}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.get_balance().await.unwrap_err();
        let _ = server.await.unwrap();

        assert!(matches!(error, HftError::Parse(message) if message.contains("asset")));
    }

    #[tokio::test]
    async fn recent_fills_page_through_deduplicates_and_keeps_spot_category() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"execId":"exec-1","orderId":"venue-1","symbol":"BTCUSDT","side":"Buy","execPrice":"100","execQty":"0.1","execFee":"0.01","execTime":"1"},{"execId":"exec-2","orderId":"venue-2","symbol":"ETHUSDT","side":"Sell","execPrice":"200","execQty":"0.2","execFee":"","execTime":"2"}],"nextPageCursor":"132766%3A2%2C132766%3A2"}}"#.to_string(),
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"execId":"exec-2","orderId":"venue-2","symbol":"ETHUSDT","side":"Sell","execPrice":"200","execQty":"0.2","execFee":"","execTime":"2"},{"execId":"exec-3","orderId":"venue-3","symbol":"SOLUSDT","side":"Buy","execPrice":"50","execQty":"1","execFee":"0.02","execTime":"3"}],"nextPageCursor":""}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let fills = client.list_recent_fills().await.unwrap();
        let requests = server.await.unwrap();

        assert_eq!(
            fills
                .iter()
                .map(|fill| fill.fill_id.as_str())
                .collect::<Vec<_>>(),
            vec!["exec-1", "exec-2", "exec-3"]
        );
        assert_eq!(fills[0].order_id, OrderId("venue-1".to_string()));
        assert_eq!(fills[0].price, Price::from_f64(100.0).unwrap());
        assert_eq!(fills[0].quantity, Quantity::from_f64(0.1).unwrap());
        assert_eq!(fills[0].fee, Some(Decimal::new(1, 2)));
        assert_eq!(fills[0].timestamp, 1_000);
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("GET /v5/execution/list?category=spot&limit=100"));
        assert!(requests[1].contains("cursor=132766%3A2%2C132766%3A2"));
        assert!(!requests[1].contains("%253A"));
    }

    #[tokio::test]
    async fn recent_fills_without_credentials_fail_before_network_io() {
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.credentials = BybitCredentials {
            api_key: String::new(),
            secret_key: String::new(),
        };
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.list_recent_fills().await.unwrap_err();

        assert!(matches!(
            error,
            HftError::Authentication(message) if message.contains("API credentials")
        ));
    }

    #[tokio::test]
    async fn recent_fills_reject_missing_cursor() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[]}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.list_recent_fills().await.unwrap_err();
        let _ = server.await.unwrap();

        assert!(matches!(error, HftError::Parse(message) if message.contains("nextPageCursor")));
    }

    #[tokio::test]
    async fn recent_fills_reject_missing_venue_identity() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"execId":" ","orderId":"venue-1","symbol":"BTCUSDT","side":"Buy","execPrice":"100","execQty":"0.1","execTime":"1"}],"nextPageCursor":""}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.list_recent_fills().await.unwrap_err();
        let _ = server.await.unwrap();

        assert!(matches!(error, HftError::Parse(message) if message.contains("execId")));
    }

    #[tokio::test]
    async fn recent_fills_reject_cyclic_cursor() {
        let page =
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":"cursor-1"}}"#
                .to_string();
        let (base_url, server) = bybit_rest_server(vec![page.clone(), page]).await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.list_recent_fills().await.unwrap_err();
        let requests = server.await.unwrap();

        assert!(matches!(error, HftError::Exchange(message) if message.contains("cyclic")));
        assert_eq!(requests.len(), 2);
    }

    #[tokio::test]
    async fn recent_fills_reject_conflicting_duplicate_exec_id() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"execId":"exec-1","orderId":"venue-1","symbol":"BTCUSDT","side":"Buy","execPrice":"100","execQty":"0.1","execFee":"0.01","execTime":"1"}],"nextPageCursor":"cursor-2"}}"#.to_string(),
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"execId":"exec-1","orderId":"venue-2","symbol":"BTCUSDT","side":"Buy","execPrice":"100","execQty":"0.1","execFee":"0.01","execTime":"1"}],"nextPageCursor":""}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.list_recent_fills().await.unwrap_err();
        let _ = server.await.unwrap();

        assert!(
            matches!(error, HftError::Parse(message) if message.contains("conflicting execId"))
        );
    }

    #[tokio::test]
    async fn recent_fills_reject_timestamp_overflow() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"execId":"exec-1","orderId":"venue-1","symbol":"BTCUSDT","side":"Buy","execPrice":"100","execQty":"0.1","execTime":"18446744073709551615"}],"nextPageCursor":""}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.list_recent_fills().await.unwrap_err();
        let _ = server.await.unwrap();

        assert!(matches!(error, HftError::Parse(message) if message.contains("overflows")));
    }

    #[tokio::test]
    async fn recent_fills_reject_cursor_query_injection() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":"cursor&category=linear"}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let error = client.list_recent_fills().await.unwrap_err();
        let requests = server.await.unwrap();

        assert!(matches!(error, HftError::Parse(message) if message.contains("unsafe")));
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn spot_positions_are_explicitly_unsupported() {
        let client = BybitExecutionClient::new(make_test_config(ExecutionMode::Testnet)).unwrap();

        assert!(!client.supports_position_snapshot());
        let error = client.get_positions().await.unwrap_err();

        assert!(matches!(error, HftError::Config(message) if message.contains("wallet-balance")));
    }

    #[tokio::test]
    async fn test_disconnect() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BybitExecutionClient::new(config).unwrap();

        // Connect first
        client.connect().await.unwrap();
        assert!(client.connected);

        // Disconnect
        let result = client.disconnect().await;
        assert!(result.is_ok());
        assert!(!client.connected);
        assert!(client.event_tx.is_none());
    }

    #[tokio::test]
    async fn test_health_check_after_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BybitExecutionClient::new(config).unwrap();

        client.connect().await.unwrap();
        let health = client.health().await;

        assert!(health.connected);
    }

    #[tokio::test]
    async fn test_paper_mode_place_order_envelope() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BybitExecutionClient::new(config).unwrap();
        client.connect().await.unwrap();

        let intent = OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Spot,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from_f64(0.001).unwrap(),
            price: Some(Price::from_f64(50000.0).unwrap()),
            time_in_force: TimeInForce::GTC,
            strategy_id: "test_strategy".to_string(),
            target_venue: None,
        };

        let envelope = cex_bounded_envelope(intent);
        let result = client.place_order_envelope(&envelope).await;
        assert!(result.is_ok());

        let order_id = result.unwrap();
        assert_eq!(order_id.0, envelope.client_order_id);
    }

    fn cex_bounded_envelope(mut intent: OrderIntent) -> OrderIntentEnvelope {
        let now = hft_core::now_micros();
        let venue = *intent.target_venue.get_or_insert(hft_core::VenueId::BYBIT);
        let mut envelope = OrderIntentEnvelope::new(
            intent.clone(),
            OrderIntentLifecycle {
                created_ts: now,
                max_slippage_bps: Some(25),
                max_order_notional: Some(Decimal::from(1_000_000)),
                max_order_quantity: Some(Decimal::from(10)),
                max_latency_us: Some(60_000_000),
                ..Default::default()
            },
        );
        envelope.price_reference = Some(ports::ExecutionPriceReference {
            venue,
            symbol: intent.symbol,
            side: intent.side,
            price: intent.price.expect("bounded test intent has a price"),
            book_sequence: 1,
            received_at: hft_core::LocalReceiveTimestamp::new(now),
        });
        envelope
    }

    #[tokio::test]
    async fn cex_envelope_limits_reject_bare_and_unbounded_orders_before_submission() {
        let intent = OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity::from_f64(0.001).unwrap(),
                order_type: OrderType::Limit,
                price: Some(Price::from_f64(50_000.0).unwrap()),
                time_in_force: TimeInForce::GTC,
                strategy_id: "envelope-limits".to_string(),
            },
            Some(hft_core::VenueId::BYBIT),
        );
        for mode in [
            ExecutionMode::Paper,
            ExecutionMode::Live,
            ExecutionMode::Testnet,
        ] {
            let mut client = BybitExecutionClient::new(make_test_config(mode)).unwrap();
            let (tx, mut rx) = broadcast::channel(8);
            client.event_tx = Some(tx);
            let error = client.place_order(intent.clone()).await.unwrap_err();
            assert!(
                matches!(error, HftError::Execution(message) if message.contains("MissingMaxSlippage"))
            );
            for missing in [
                "MissingMaxSlippage",
                "MissingMaxOrderNotional",
                "MissingMaxOrderQuantity",
            ] {
                let mut envelope = cex_bounded_envelope(intent.clone());
                match missing {
                    "MissingMaxSlippage" => envelope.lifecycle.max_slippage_bps = None,
                    "MissingMaxOrderNotional" => envelope.lifecycle.max_order_notional = None,
                    _ => envelope.lifecycle.max_order_quantity = None,
                }
                let error = client.place_order_envelope(&envelope).await.unwrap_err();
                assert!(matches!(error, HftError::Execution(message) if message.contains(missing)));
                let attempt = client.place_order_envelope_traced(&envelope).await;
                assert!(
                    matches!(attempt.outcome, Err(HftError::Execution(message)) if message.contains(missing))
                );
                assert!(attempt.userspace_write_started_mono_us.is_none());
                assert!(attempt.userspace_write_returned_mono_us.is_none());
                assert!(attempt.response_received_mono_us.is_none());
            }
            assert!(matches!(
                rx.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
        }
    }

    #[tokio::test]
    async fn cex_envelope_limits_reject_prediction_venue_spoofing_before_submission() {
        let mut client = BybitExecutionClient::new(make_test_config(ExecutionMode::Paper)).unwrap();
        let (tx, mut rx) = broadcast::channel(8);
        client.event_tx = Some(tx);
        for venue in [
            hft_core::VenueId::POLYMARKET,
            hft_core::VenueId::BINANCE_PREDICTION,
            hft_core::VenueId::PREDICT_FUN,
        ] {
            let intent = OrderIntent::crypto_spot(
                ports::OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity::from_f64(0.001).unwrap(),
                    order_type: OrderType::Limit,
                    price: Some(Price::from_f64(50_000.0).unwrap()),
                    time_in_force: TimeInForce::GTC,
                    strategy_id: "prediction-venue-spoof".to_string(),
                },
                Some(venue),
            );
            for missing in [
                "MissingMaxSlippage",
                "MissingMaxOrderNotional",
                "MissingMaxOrderQuantity",
            ] {
                let mut envelope = cex_bounded_envelope(intent.clone());
                match missing {
                    "MissingMaxSlippage" => envelope.lifecycle.max_slippage_bps = None,
                    "MissingMaxOrderNotional" => envelope.lifecycle.max_order_notional = None,
                    _ => envelope.lifecycle.max_order_quantity = None,
                }
                let error = client.place_order_envelope(&envelope).await.unwrap_err();
                assert!(matches!(error, HftError::Execution(message) if message.contains(missing)));
                let attempt = client.place_order_envelope_traced(&envelope).await;
                assert!(
                    matches!(attempt.outcome, Err(HftError::Execution(message)) if message.contains(missing))
                );
                assert!(attempt.userspace_write_started_mono_us.is_none());
                assert!(attempt.userspace_write_returned_mono_us.is_none());
                assert!(attempt.response_received_mono_us.is_none());
            }
        }
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn non_spot_intent_is_rejected_before_private_transport() {
        let mut client =
            BybitExecutionClient::new(make_test_config(ExecutionMode::Testnet)).unwrap();
        let intent = OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: ProductType::Perp,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from_f64(0.001).unwrap(),
            price: Some(Price::from_f64(50_000.0).unwrap()),
            time_in_force: TimeInForce::GTC,
            strategy_id: "test_strategy".to_string(),
            target_venue: None,
        };

        let error = client.place_order(intent).await.unwrap_err();

        assert!(matches!(error, HftError::InvalidOrder(message) if message.contains("Spot only")));
    }

    #[tokio::test]
    async fn order_envelope_preserves_the_venue_link_id() {
        let mut client = BybitExecutionClient::new(make_test_config(ExecutionMode::Paper)).unwrap();
        let intent = OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity::from_f64(0.001).unwrap(),
                order_type: OrderType::Limit,
                price: Some(Price::from_f64(50_000.0).unwrap()),
                time_in_force: TimeInForce::GTC,
                strategy_id: "test_strategy".to_string(),
            },
            Some(hft_core::VenueId::BYBIT),
        );
        let now = hft_core::now_micros();
        let mut envelope = OrderIntentEnvelope::new(
            intent.clone(),
            OrderIntentLifecycle {
                created_ts: now,
                max_slippage_bps: Some(25),
                max_order_notional: Some(Decimal::from(1_000_000)),
                max_order_quantity: Some(Decimal::from(10)),
                max_latency_us: Some(60_000_000),
                ..Default::default()
            },
        )
        .with_client_order_id("bybit-link-42");
        envelope.price_reference = Some(ports::ExecutionPriceReference {
            venue: hft_core::VenueId::BYBIT,
            symbol: intent.symbol.clone(),
            side: intent.side,
            price: intent.price.unwrap(),
            book_sequence: 1,
            received_at: hft_core::LocalReceiveTimestamp::new(now),
        });

        assert_eq!(
            client.place_order_envelope(&envelope).await.unwrap(),
            OrderId("bybit-link-42".to_string())
        );
    }

    #[tokio::test]
    async fn signed_slippage_rejects_missing_reference_before_adapter_entry() {
        let mut client = BybitExecutionClient::new(make_test_config(ExecutionMode::Paper)).unwrap();
        let lifecycle = OrderIntentLifecycle {
            max_slippage_bps: Some(25),
            max_order_notional: Some(Decimal::from(10_000)),
            max_order_quantity: Some(Decimal::from(10)),
            ..Default::default()
        };
        let envelope = OrderIntentEnvelope::new(
            OrderIntent::crypto_spot(
                ports::OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity::from_f64(0.001).unwrap(),
                    order_type: OrderType::Limit,
                    price: Some(Price::from_f64(100.0).unwrap()),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "bounded".to_string(),
                },
                Some(hft_core::VenueId::BYBIT),
            ),
            lifecycle,
        );
        assert!(client
            .place_order_envelope(&envelope)
            .await
            .unwrap_err()
            .to_string()
            .contains("MissingSlippageReference"));
    }

    #[tokio::test]
    async fn test_paper_mode_cancel_order() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BybitExecutionClient::new(config).unwrap();
        client.connect().await.unwrap();

        let order_id = OrderId("test_order_123".to_string());
        let result = client.cancel_order(&order_id).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_paper_mode_modify_order() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BybitExecutionClient::new(config).unwrap();
        client.connect().await.unwrap();

        let order_id = OrderId("test_order_123".to_string());
        let result = client
            .modify_order(
                &order_id,
                Some(Quantity::from_f64(0.002).unwrap()),
                Some(Price::from_f64(51000.0).unwrap()),
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn private_amend_without_credentials_fails_before_network_io() {
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.credentials = BybitCredentials {
            api_key: String::new(),
            secret_key: String::new(),
        };
        let mut client = BybitExecutionClient::new(config).unwrap();

        let error = client
            .modify_order(
                &OrderId("exchange-order".to_string()),
                Some(Quantity::from_f64(0.002).unwrap()),
                None,
            )
            .await
            .unwrap_err();

        assert!(
            matches!(error, HftError::Authentication(message) if message.contains("API credentials"))
        );
    }

    #[tokio::test]
    async fn live_amend_without_credentials_fails_before_network_io() {
        let mut config = make_test_config(ExecutionMode::Live);
        config.credentials = BybitCredentials {
            api_key: String::new(),
            secret_key: String::new(),
        };
        let mut client = BybitExecutionClient::new(config).unwrap();

        let error = client
            .modify_order(
                &OrderId("exchange-order".to_string()),
                Some(Quantity::from_f64(0.002).unwrap()),
                None,
            )
            .await
            .unwrap_err();

        assert!(
            matches!(error, HftError::Authentication(message) if message.contains("API credentials"))
        );
    }

    #[tokio::test]
    async fn test_execution_stream_before_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BybitExecutionClient::new(config).unwrap();

        let result = client.execution_stream().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_execution_stream_after_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BybitExecutionClient::new(config).unwrap();
        client.connect().await.unwrap();

        let result = client.execution_stream().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_circuit_state_before_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BybitExecutionClient::new(config).unwrap();
        let state = client.circuit_state().await;
        assert!(state.is_none());
    }

    #[tokio::test]
    async fn test_circuit_state_after_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BybitExecutionClient::new(config).unwrap();
        client.connect().await.unwrap();

        let state = client.circuit_state().await;
        assert!(state.is_some());
        assert_eq!(state.unwrap(), CircuitState::Closed);
    }

    #[tokio::test]
    async fn test_reset_circuit_breaker() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BybitExecutionClient::new(config).unwrap();
        client.connect().await.unwrap();

        // Should not panic
        client.reset_circuit_breaker().await;

        // State should still be closed
        let state = client.circuit_state().await;
        assert_eq!(state.unwrap(), CircuitState::Closed);
    }

    #[tokio::test]
    async fn test_resilience_stats_after_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BybitExecutionClient::new(config).unwrap();
        client.connect().await.unwrap();

        let stats = client.resilience_stats();
        assert!(stats.is_some());
        let stats = stats.unwrap();
        assert_eq!(stats.total_calls, 0);
        assert_eq!(stats.failed_calls, 0);
    }

    #[tokio::test]
    async fn test_list_open_orders_paper_mode() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BybitExecutionClient::new(config).unwrap();

        let result = client.list_open_orders().await;
        assert!(matches!(result, Err(HftError::Config(_))));
    }

    #[tokio::test]
    async fn open_orders_page_through_deduplicates_and_keeps_spot_category() {
        let (base_url, server) = bybit_rest_server(vec![
            spot_open_orders_response_with_values("venue-1", "client-1", "1", "100")
                .replace("\"nextPageCursor\":\"\"", "\"nextPageCursor\":\"cursor-2\""),
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"venue-1","orderLinkId":"client-1","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","qty":"1","cumExecQty":"0","price":"100","orderStatus":"New","createdTime":"1","updatedTime":"2"},{"orderId":"venue-2","orderLinkId":"client-2","symbol":"ETHUSDT","side":"Sell","orderType":"Limit","qty":"2","cumExecQty":"0","price":"200","orderStatus":"New","createdTime":"3","updatedTime":"4"}],"nextPageCursor":""}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let client = BybitExecutionClient::new(config).unwrap();

        let orders = client.list_open_orders().await.unwrap();
        let requests = server.await.unwrap();

        assert_eq!(orders.len(), 2);
        assert_eq!(orders[0].order_id, OrderId("venue-1".to_string()));
        assert_eq!(orders[1].order_id, OrderId("venue-2".to_string()));
        assert!(requests[0].starts_with("GET /v5/order/realtime?category=spot&limit=50"));
        assert!(requests[1].contains("category=spot&limit=50&cursor=cursor-2"));
    }

    #[tokio::test]
    async fn open_orders_reject_missing_or_cyclic_cursors() {
        let (missing_base_url, missing_server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[]}}"#.to_string(),
        ])
        .await;
        let mut missing_config = make_test_config(ExecutionMode::Testnet);
        missing_config.rest_base_url = missing_base_url;
        let missing_client = BybitExecutionClient::new(missing_config).unwrap();
        assert!(matches!(
            missing_client.list_open_orders().await,
            Err(HftError::Parse(message)) if message.contains("nextPageCursor")
        ));
        let _ = missing_server.await.unwrap();

        let (cyclic_base_url, cyclic_server) = bybit_rest_server(vec![
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":"cursor-a"}}"#
                .to_string(),
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":"cursor-a"}}"#
                .to_string(),
        ])
        .await;
        let mut cyclic_config = make_test_config(ExecutionMode::Testnet);
        cyclic_config.rest_base_url = cyclic_base_url;
        let cyclic_client = BybitExecutionClient::new(cyclic_config).unwrap();
        assert!(matches!(
            cyclic_client.list_open_orders().await,
            Err(HftError::Exchange(message)) if message.contains("cursor")
        ));
        let _ = cyclic_server.await.unwrap();
    }

    #[tokio::test]
    async fn ambiguous_mutation_response_is_not_retried() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":10000,"retMsg":"timeout","result":null}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let mut client = BybitExecutionClient::new(config).unwrap();
        client
            .resilience
            .set_executor(Arc::new(execution::ResilientExecutor::new(
                "bybit-test",
                execution::RetryConfig {
                    max_retries: 2,
                    initial_delay_ms: 1,
                    max_delay_ms: 1,
                    backoff_multiplier: 1.0,
                    retry_on_init_error: true,
                },
                execution::CircuitBreakerConfig::default(),
            )));

        let error = client
            .submit_order_mutation(
                "/v5/order/cancel",
                "order cancel",
                r#"{"category":"spot","symbol":"BTCUSDT","orderId":"venue-1"}"#.to_string(),
                "venue-1",
            )
            .await
            .unwrap_err();
        let requests = server.await.unwrap();

        assert!(
            matches!(error, HftError::Execution(message) if message.contains("reconciliation required"))
        );
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn amend_uses_venue_order_id_and_emits_oms_update_after_readback() {
        let (base_url, mut request_signal, server) = bybit_rest_server_with_request_signal(vec![
            spot_open_orders_response("venue-1", "client-1"),
            r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"venue-1"}}"#.to_string(),
            spot_open_orders_response_with_values("venue-1", "client-1", "0.5", "90"),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let mut client = BybitExecutionClient::new(config).unwrap();
        let events = attach_mutation_events(&mut client);
        let mut stream = client.execution_stream().await.unwrap();
        let confirmation = tokio::spawn(async move {
            loop {
                match request_signal.recv().await {
                    Some(1) => break,
                    Some(_) => {}
                    None => panic!("amend request was not observed"),
                }
            }
            publish_private_ws_event(
                &events,
                &serde_json::json!({
                    "topic": "order.spot",
                    "data": [{
                        "category": "spot",
                        "orderId": "venue-1",
                        "orderLinkId": "client-1",
                        "updatedTime": "2",
                        "orderStatus": "New"
                    }]
                }),
            );
        });

        client
            .modify_order(
                &OrderId("client-1".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                Some(Price::from_f64(90.0).unwrap()),
            )
            .await
            .unwrap();
        confirmation.await.unwrap();
        let requests = server.await.unwrap();

        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            ExecutionEvent::OrderAck { order_id, .. }
                if order_id == OrderId("client-1".to_string())
        ));
        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            ExecutionEvent::OrderModified {
                order_id,
                new_quantity: Some(quantity),
                new_price: Some(price),
                ..
            } if order_id == OrderId("client-1".to_string())
                && quantity == Quantity::from_f64(0.5).unwrap()
                && price == Price::from_f64(90.0).unwrap()
        ));
        assert!(requests[0].starts_with("GET /v5/order/realtime?category=spot&limit=50"));
        assert!(requests[1].starts_with("POST /v5/order/amend"));
        assert!(requests[1].contains(r#""category":"spot""#));
        assert!(requests[1].contains(r#""orderId":"venue-1""#));
        assert!(requests[1].contains(r#""qty":"0.5""#));
        assert!(requests[1].contains(r#""price":"90""#));
        assert!(requests[2].starts_with("GET /v5/order/realtime?category=spot&limit=50"));
    }

    #[tokio::test]
    async fn amend_readback_failure_requires_reconciliation() {
        let (base_url, mut request_signal, server) = bybit_rest_server_with_request_signal(vec![
            spot_open_orders_response("venue-1", "client-1"),
            r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"venue-1"}}"#.to_string(),
            r#"{"retCode":10006,"retMsg":"Too many visits","result":{"list":[],"nextPageCursor":""}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let mut client = BybitExecutionClient::new(config).unwrap();
        let events = attach_mutation_events(&mut client);
        let confirmation = tokio::spawn(async move {
            loop {
                match request_signal.recv().await {
                    Some(1) => break,
                    Some(_) => {}
                    None => panic!("amend request was not observed"),
                }
            }
            publish_private_ws_event(
                &events,
                &serde_json::json!({
                    "topic": "order.spot",
                    "data": [{
                        "category": "spot",
                        "orderId": "venue-1",
                        "orderLinkId": "client-1",
                        "updatedTime": "2",
                        "orderStatus": "New"
                    }]
                }),
            );
        });

        let error = client
            .modify_order(
                &OrderId("client-1".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                None,
            )
            .await
            .unwrap_err();
        confirmation.await.unwrap();
        let requests = server.await.unwrap();

        assert!(matches!(
            error,
            HftError::Execution(message) if message.contains("reconciliation required")
        ));
        assert_eq!(requests.len(), 3);
    }

    #[tokio::test]
    async fn explicit_amend_rejection_is_not_ambiguous() {
        let (base_url, mut request_signal, server) = bybit_rest_server_with_request_signal(vec![
            spot_open_orders_response("venue-1", "client-1"),
            r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"venue-1"}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let mut client = BybitExecutionClient::new(config).unwrap();
        let events = attach_mutation_events(&mut client);
        let rejection = tokio::spawn(async move {
            loop {
                match request_signal.recv().await {
                    Some(1) => break,
                    Some(_) => {}
                    None => panic!("amend request was not observed"),
                }
            }
            publish_private_ws_event(
                &events,
                &serde_json::json!({
                    "topic": "order.spot",
                    "data": [{
                        "category": "spot",
                        "orderId": "venue-1",
                        "orderLinkId": "client-1",
                        "updatedTime": "2",
                        "orderStatus": "Rejected",
                        "rejectReason": "EC_OrigClOrdIDDoesNotExist"
                    }]
                }),
            );
        });

        let error = client
            .modify_order(
                &OrderId("client-1".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                None,
            )
            .await
            .unwrap_err();
        rejection.await.unwrap();
        let requests = server.await.unwrap();

        assert!(matches!(
            error,
            HftError::Exchange(message) if message.contains("EC_OrigClOrdIDDoesNotExist")
        ));
        assert_eq!(requests.len(), 2);
    }

    #[tokio::test]
    async fn amend_confirmation_timeout_requires_reconciliation() {
        let (base_url, server) = bybit_rest_server(vec![
            spot_open_orders_response("venue-1", "client-1"),
            r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"venue-1"}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        config.timeout_ms = 100;
        let mut client = BybitExecutionClient::new(config).unwrap();
        let _events = attach_mutation_events(&mut client);

        let error = client
            .modify_order(
                &OrderId("client-1".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                None,
            )
            .await
            .unwrap_err();
        let requests = server.await.unwrap();

        assert!(matches!(
            error,
            HftError::Timeout(message) if message.contains("reconciliation required")
        ));
        assert_eq!(requests.len(), 2);
    }

    #[tokio::test]
    async fn disconnected_private_stream_blocks_amend_before_submission() {
        let (base_url, mut request_signal, server) =
            bybit_rest_server_with_request_signal(vec![spot_open_orders_response(
                "venue-1", "client-1",
            )])
            .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let mut client = BybitExecutionClient::new(config).unwrap();
        let events = attach_mutation_events(&mut client);
        let private_stream_connected =
            Arc::clone(client.private_stream_connected.as_ref().unwrap());
        let disconnect = tokio::spawn(async move {
            assert_eq!(request_signal.recv().await, Some(0));
            private_stream_connected.store(false, Ordering::Release);
            let _ = events.send(ExecutionEvent::ConnectionStatus {
                connected: false,
                timestamp: hft_core::now_micros(),
            });
        });

        let error = client
            .modify_order(
                &OrderId("client-1".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                None,
            )
            .await
            .unwrap_err();
        disconnect.await.unwrap();
        let requests = server.await.unwrap();

        assert!(matches!(
            error,
            HftError::Execution(message) if message.contains("before mutation")
        ));
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn ambiguous_amend_response_is_not_retried() {
        let (base_url, server) = bybit_rest_server(vec![
            r#"{"retCode":10000,"retMsg":"timeout","result":null}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let mut client = BybitExecutionClient::new(config).unwrap();
        client
            .resilience
            .set_executor(Arc::new(execution::ResilientExecutor::new(
                "bybit-test",
                execution::RetryConfig {
                    max_retries: 2,
                    initial_delay_ms: 1,
                    max_delay_ms: 1,
                    backoff_multiplier: 1.0,
                    retry_on_init_error: true,
                },
                execution::CircuitBreakerConfig::default(),
            )));

        let error = client
            .submit_order_mutation(
                "/v5/order/amend",
                "order amend",
                r#"{"category":"spot","symbol":"BTCUSDT","orderId":"venue-1","qty":"0.5"}"#
                    .to_string(),
                "venue-1",
            )
            .await
            .unwrap_err();
        let requests = server.await.unwrap();

        assert!(
            matches!(error, HftError::Execution(message) if message.contains("reconciliation required"))
        );
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn quantity_only_amend_rejects_existing_non_limit_spot_order() {
        let (base_url, server) =
            bybit_rest_server(vec![spot_open_orders_response_with_order_type(
                "venue-1", "client-1", "1", "100", "Market",
            )])
            .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let mut client = BybitExecutionClient::new(config).unwrap();
        let _events = attach_mutation_events(&mut client);

        let error = client
            .modify_order(
                &OrderId("client-1".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                None,
            )
            .await
            .unwrap_err();
        let requests = server.await.unwrap();

        assert!(matches!(
            error,
            HftError::InvalidOrder(message) if message.contains("limit order")
        ));
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET /v5/order/realtime?category=spot&limit=50"));
    }

    #[tokio::test]
    async fn restart_discovered_order_cancels_by_venue_order_id_and_requires_terminal_readback() {
        let (base_url, mut request_signal, server) = bybit_rest_server_with_request_signal(vec![
            spot_open_orders_response("venue-1", "client-1"),
            r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"venue-1","orderLinkId":"client-1"}}"#.to_string(),
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#.to_string(),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let mut client = BybitExecutionClient::new(config).unwrap();
        let events = attach_mutation_events(&mut client);
        let event = tokio::spawn(async move {
            loop {
                match request_signal.recv().await {
                    Some(1) => break,
                    Some(_) => {}
                    None => panic!("cancel request was not observed"),
                }
            }
            publish_private_ws_event(
                &events,
                &serde_json::json!({
                    "topic": "order.spot",
                    "data": [{
                        "category": "spot",
                        "orderId": "venue-1",
                        "orderLinkId": "client-1",
                        "updatedTime": "2",
                        "orderStatus": "Cancelled"
                    }]
                }),
            );
        });

        client
            .cancel_order(&OrderId("client-1".to_string()))
            .await
            .unwrap();
        event.await.unwrap();
        let requests = server.await.unwrap();

        assert!(requests[0].starts_with("GET /v5/order/realtime?category=spot&limit=50"));
        assert!(requests[1].starts_with("POST /v5/order/cancel"));
        assert!(requests[1].contains(r#""category":"spot""#));
        assert!(requests[1].contains(r#""orderId":"venue-1""#));
        assert!(requests[2].starts_with("GET /v5/order/realtime?category=spot&limit=50"));
    }

    #[tokio::test]
    async fn cancel_receipt_is_incomplete_when_the_venue_still_reports_the_order_open() {
        let (base_url, mut request_signal, server) = bybit_rest_server_with_request_signal(vec![
            spot_open_orders_response("venue-1", "client-1"),
            r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"venue-1","orderLinkId":"client-1"}}"#.to_string(),
            spot_open_orders_response("venue-1", "client-1"),
        ])
        .await;
        let mut config = make_test_config(ExecutionMode::Testnet);
        config.rest_base_url = base_url;
        let mut client = BybitExecutionClient::new(config).unwrap();
        let events = attach_mutation_events(&mut client);
        let event = tokio::spawn(async move {
            loop {
                match request_signal.recv().await {
                    Some(1) => break,
                    Some(_) => {}
                    None => panic!("cancel request was not observed"),
                }
            }
            publish_private_ws_event(
                &events,
                &serde_json::json!({
                    "topic": "order.spot",
                    "data": [{
                        "category": "spot",
                        "orderId": "venue-1",
                        "orderLinkId": "client-1",
                        "updatedTime": "2",
                        "orderStatus": "Cancelled"
                    }]
                }),
            );
        });

        let error = client
            .cancel_order(&OrderId("client-1".to_string()))
            .await
            .unwrap_err();
        event.await.unwrap();
        let _ = server.await.unwrap();

        assert!(matches!(error, HftError::Execution(message) if message.contains("remains open")));
    }

    #[test]
    fn test_parse_bybit_open_orders_missing_data_fails() {
        let response = BybitOpenOrdersResponse {
            retCode: 0,
            retMsg: "OK".to_string(),
            result: None,
        };

        let result = parse_bybit_open_orders_response(response);
        assert!(matches!(result, Err(HftError::Parse(message)) if message.contains("缺少 result")));
    }

    #[test]
    fn open_orders_parser_accepts_v5_result_envelope() {
        let response: BybitOpenOrdersResponse =
            serde_json::from_str(r#"{"retCode":0,"retMsg":"OK","result":{"list":[]}}"#).unwrap();

        assert!(parse_bybit_open_orders_response(response)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn test_parse_bybit_open_orders_unknown_side_fails() {
        let response = BybitOpenOrdersResponse {
            retCode: 0,
            retMsg: "OK".to_string(),
            result: Some(BybitOpenOrdersData {
                list: vec![BybitOpenOrdersItem {
                    orderId: "1".to_string(),
                    orderLinkId: "client-1".to_string(),
                    symbol: "BTCUSDT".to_string(),
                    side: "Hold".to_string(),
                    orderType: "Limit".to_string(),
                    qty: "1".to_string(),
                    cumExecQty: "0".to_string(),
                    price: "100".to_string(),
                    orderStatus: "New".to_string(),
                    createdTime: "1".to_string(),
                    updatedTime: "2".to_string(),
                }],
                next_page_cursor: Some(String::new()),
            }),
        };

        let result = parse_bybit_open_orders_response(response);
        assert!(matches!(result, Err(HftError::Parse(message)) if message.contains("未知 side")));
    }

    #[test]
    fn private_order_rejection_is_not_reported_as_cancellation() {
        let (tx, mut rx) = broadcast::channel(4);
        publish_private_ws_event(
            &tx,
            &serde_json::json!({
                "topic": "order.spot",
                "data": [{
                    "category": "spot",
                    "orderId": "rejected-order",
                    "orderLinkId": "client-rejected-order",
                    "updatedTime": "123",
                    "orderStatus": "Rejected",
                    "rejectReason": "EC_OrderCheckFailed"
                }]
            }),
        );

        match rx.try_recv().expect("rejection event") {
            ExecutionEvent::OrderReject {
                order_id, reason, ..
            } => {
                assert_eq!(order_id, OrderId("client-rejected-order".to_string()));
                assert!(reason.contains("EC_OrderCheckFailed"));
            }
            event => panic!("expected rejection, got {event:?}"),
        }
    }

    #[test]
    fn private_stream_ignores_non_spot_frames() {
        let (tx, mut rx) = broadcast::channel(1);
        publish_private_ws_event(
            &tx,
            &serde_json::json!({
                "topic": "order.linear",
                "data": [{
                    "category": "linear",
                    "orderId": "linear-order",
                    "updatedTime": "123",
                    "orderStatus": "Cancelled"
                }]
            }),
        );

        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn private_spot_terminal_cancel_statuses_close_the_order() {
        for status in ["PartiallyFilledCanceled", "Deactivated"] {
            let (tx, mut rx) = broadcast::channel(2);
            publish_private_ws_event(
                &tx,
                &serde_json::json!({
                    "topic": "order.spot",
                    "data": [{
                        "category": "spot",
                        "orderId": "terminal-order",
                        "updatedTime": "123",
                        "orderStatus": status
                    }]
                }),
            );

            assert!(matches!(
                rx.try_recv().expect("terminal cancellation event"),
                ExecutionEvent::OrderCanceled { order_id, .. }
                    if order_id == OrderId("terminal-order".to_string())
            ));
        }
    }

    #[test]
    fn websocket_order_request_uses_trade_protocol_and_stable_link_id() {
        let mut intent = OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Spot,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from_f64(0.01).unwrap(),
            price: Some(Price::from_f64(100.0).unwrap()),
            time_in_force: TimeInForce::GTC,
            strategy_id: "test".to_string(),
            target_venue: None,
        };
        let request = build_bybit_ws_order_request(&intent, "client-42");

        assert_eq!(request["op"], "order.create");
        assert_eq!(request["reqId"], "client-42");
        assert_eq!(request["args"][0]["orderLinkId"], "client-42");
        assert_eq!(request["args"][0]["category"], "spot");
        assert_eq!(request["args"][0]["price"], "100");
        assert_eq!(request["args"][0]["timeInForce"], "GTC");

        intent.order_type = OrderType::Market;
        intent.price = None;
        let market_request = build_bybit_ws_order_request(&intent, "client-market");
        assert!(market_request["args"][0].get("price").is_none());
        assert!(market_request["args"][0].get("timeInForce").is_none());
        assert_eq!(
            parse_bybit_ws_order_response_raw(
                r#"{"retCode":0,"retMsg":"OK","data":{"orderId":"7","orderLinkId":"client-42"}}"#,
                "client-42"
            )
            .unwrap(),
            OrderId("client-42".to_string())
        );
    }

    #[tokio::test]
    async fn health_tracks_real_private_ws_heartbeat_without_fabricating() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"op":"pong","ret_msg":"pong"}"#.into(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        });

        let (ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let (event_tx, _) = broadcast::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let mut client =
            BybitExecutionClient::new(make_test_config(ExecutionMode::Testnet)).unwrap();
        let private_connected = Arc::new(AtomicBool::new(true));
        client.connected = true;
        client.private_stream_connected = Some(Arc::clone(&private_connected));
        client.last_heartbeat.store(300, Ordering::Release);

        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        assert_eq!(client.health().await.last_heartbeat, 300);

        let (receipt_tx, _) = broadcast::channel(16);
        let task = tokio::spawn(run_bybit_private_ws(
            format!("ws://{addr}"),
            BybitCredentials::new("k".to_string(), "s".to_string()),
            event_tx,
            receipt_tx,
            PrivateStreamHealth {
                connected: Arc::clone(&private_connected),
                generation: Arc::clone(&client.private_stream_generation),
                active_orders: Arc::clone(&client.active_orders),
                last_heartbeat: Arc::clone(&client.last_heartbeat),
            },
            shutdown_rx,
            ws_stream,
        ));

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while client.health().await.last_heartbeat == 300 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("private WS pong text frame must advance last_heartbeat");

        let updated = client.health().await;
        assert!(updated.connected);
        assert!(updated.last_heartbeat > 300);

        let _ = shutdown_tx.send(true);
        let _ = task.await;
        server.await.unwrap();
        assert!(!client.health().await.connected);
    }

    #[tokio::test]
    async fn bybit_ws_order_place_and_ws_cancel_requires_private_stream_and_absent_readback() {
        let (base_url, _request_signal, rest_server) = bybit_rest_server_with_request_signal(vec![
            // Cancel 1: open snapshot -> absent snapshot after private-stream confirmation.
            spot_open_orders_response("8801", "bb-cid-1"),
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#.to_string(),
            // Cancel 2: open snapshot -> still open after WS ACK + private event -> fail closed.
            spot_open_orders_response("8802", "bb-cid-2"),
            spot_open_orders_response("8802", "bb-cid-2"),
            // Cancel 3: open snapshot -> WS returns ambiguous 10000 -> fail closed without readback.
            spot_open_orders_response("8803", "bb-cid-3"),
        ])
        .await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let mut cfg = make_test_config(ExecutionMode::Testnet);
        cfg.rest_base_url = base_url;
        let mut client = BybitExecutionClient::new(cfg)
            .unwrap()
            .with_ws_order_url(format!("ws://{addr}"));
        let events = attach_mutation_events(&mut client);
        let events_for_server = events.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut seen = Vec::new();

            // 1. auth
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected auth frame");
            };
            let auth: serde_json::Value = serde_json::from_str(&t).unwrap();
            assert_eq!(auth["op"], "auth");
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"op":"auth","retCode":0,"retMsg":"OK"}"#.into(),
            ))
            .await
            .unwrap();

            // 2. order.create
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.create");
            };
            let create: serde_json::Value = serde_json::from_str(&t).unwrap();
            seen.push(create.clone());
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": create["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "8801", "orderLinkId": "bb-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 3. order.cancel #1 over WS -> ACK + private-stream terminal Cancelled
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.cancel #1");
            };
            let cancel1: serde_json::Value = serde_json::from_str(&t).unwrap();
            seen.push(cancel1.clone());
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": cancel1["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "8801", "orderLinkId": "bb-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            publish_private_ws_event(
                &events_for_server,
                &serde_json::json!({
                    "topic": "order.spot",
                    "data": [{
                        "category": "spot",
                        "orderId": "8801",
                        "orderLinkId": "bb-cid-1",
                        "updatedTime": "2",
                        "orderStatus": "Cancelled"
                    }]
                }),
            );

            // 4. order.cancel #2 over WS -> ACK + private-stream Cancelled, but REST still open
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.cancel #2");
            };
            let cancel2: serde_json::Value = serde_json::from_str(&t).unwrap();
            seen.push(cancel2.clone());
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": cancel2["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "8802", "orderLinkId": "bb-cid-2"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            publish_private_ws_event(
                &events_for_server,
                &serde_json::json!({
                    "topic": "order.spot",
                    "data": [{
                        "category": "spot",
                        "orderId": "8802",
                        "orderLinkId": "bb-cid-2",
                        "updatedTime": "3",
                        "orderStatus": "Cancelled"
                    }]
                }),
            );

            // 5. order.cancel #3 -> ambiguous 10000 fails closed without REST cancel fallback
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected failing order.cancel #3");
            };
            let cancel_err: serde_json::Value = serde_json::from_str(&t).unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": cancel_err["reqId"],
                    "retCode": 10000,
                    "retMsg": "Server Timeout"
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            seen
        });

        client.ws_order = Some(
            BybitWsOrderClient::connect(
                format!("ws://{addr}"),
                client.config.credentials.clone(),
                std::time::Duration::from_millis(500),
            )
            .await
            .unwrap(),
        );

        let intent = ports::OrderIntent {
            symbol: hft_core::Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: ProductType::Spot,
            compliance_context: Default::default(),
            side: hft_core::Side::Buy,
            order_type: hft_core::OrderType::Limit,
            quantity: Quantity::from_f64(0.01).unwrap(),
            price: Some(Price::from_f64(50_000.0).unwrap()),
            time_in_force: hft_core::TimeInForce::PostOnly,
            strategy_id: "test".to_string(),
            target_venue: Some(hft_core::VenueId::BYBIT),
        };
        let now = hft_core::now_micros();
        let mut envelope = OrderIntentEnvelope::new(
            intent.clone(),
            ports::OrderIntentLifecycle {
                created_ts: now,
                max_slippage_bps: Some(25),
                max_order_notional: Some(Decimal::from(1_000_000)),
                max_order_quantity: Some(Decimal::from(10)),
                max_latency_us: Some(60_000_000),
                ..Default::default()
            },
        )
        .with_client_order_id("bb-cid-1");
        envelope.price_reference = Some(ports::ExecutionPriceReference {
            venue: hft_core::VenueId::BYBIT,
            symbol: intent.symbol.clone(),
            side: intent.side,
            price: intent.price.unwrap(),
            book_sequence: 1,
            received_at: hft_core::LocalReceiveTimestamp::new(now),
        });

        let oid = client.place_order_envelope(&envelope).await.unwrap();
        assert_eq!(oid, OrderId("bb-cid-1".to_string()));

        // Cancel 1: WS cancel + private stream terminal confirmation + absent REST readback.
        let mut rx = events.subscribe();
        client.cancel_order(&oid).await.unwrap();
        assert!(matches!(
            rx.recv().await.unwrap(),
            ExecutionEvent::OrderCanceled { order_id, .. } if order_id == oid
        ));

        // Cancel 2: venue still reports order open -> fail closed.
        let still_open_err = client
            .cancel_order(&OrderId("bb-cid-2".to_string()))
            .await
            .unwrap_err();
        assert!(matches!(
            still_open_err,
            HftError::Execution(ref message) if message.contains("remains open")
        ));

        // Cancel 3: WS returns 10000 (Server Timeout) -> ambiguous fail-closed error.
        let err = client
            .cancel_order(&OrderId("bb-cid-3".to_string()))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            HftError::Execution(ref message) if message.contains("ambiguous")
        ));

        let seen = server.await.unwrap();
        let rest_requests = rest_server.await.unwrap();
        assert!(
            rest_requests
                .iter()
                .all(|req| req.starts_with("GET /v5/order/realtime")),
            "WS place & cancel must never issue REST POST /v5/order/cancel: {rest_requests:?}"
        );
        assert_eq!(seen[0]["op"], "order.create");
        assert_eq!(seen[0]["args"][0]["timeInForce"], "PostOnly");
        assert_eq!(seen[1]["op"], "order.cancel");
        assert_eq!(seen[1]["args"][0]["symbol"], "BTCUSDT");
        assert_eq!(seen[1]["args"][0]["orderId"], "8801");
    }

    #[tokio::test]
    async fn bybit_ws_order_amend_and_traced_timing_preserve_confirmation_and_readback() {
        let (base_url, _request_signal, rest_server) = bybit_rest_server_with_request_signal(vec![
            // Amend 1: open snapshot -> amended snapshot after private-stream confirmation.
            spot_open_orders_response("9901", "bb-amend-cid-1"),
            spot_open_orders_response_with_values("9901", "bb-amend-cid-1", "0.5", "49500"),
            // Amend 2: open snapshot -> WS returns ambiguous 10000 -> fail closed without readback.
            spot_open_orders_response("9902", "bb-amend-cid-2"),
            // Amend 3: open snapshot -> WS returns explicit rejection 110001 -> non-ambiguous Exchange error.
            spot_open_orders_response("9903", "bb-amend-cid-3"),
        ])
        .await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let mut cfg = make_test_config(ExecutionMode::Testnet);
        cfg.rest_base_url = base_url;
        let mut client = BybitExecutionClient::new(cfg)
            .unwrap()
            .with_ws_order_url(format!("ws://{addr}"));
        let events = attach_mutation_events(&mut client);
        let events_for_server = events.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut seen = Vec::new();

            // 1. auth
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected auth");
            };
            let auth: serde_json::Value = serde_json::from_str(&t).unwrap();
            assert_eq!(auth["op"], "auth");
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"op":"auth","retCode":0,"retMsg":"OK"}"#.into(),
            ))
            .await
            .unwrap();

            // 2. traced order.create
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.create");
            };
            let create: serde_json::Value = serde_json::from_str(&t).unwrap();
            seen.push(create.clone());
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": create["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "9901", "orderLinkId": "bb-amend-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 3. order.amend #1 -> WS ACK + zero-DOM private stream OrderAck
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.amend #1");
            };
            let amend1: serde_json::Value = serde_json::from_str(&t).unwrap();
            seen.push(amend1.clone());
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": amend1["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "9901", "orderLinkId": "bb-amend-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            assert!(publish_private_ws_text_event(
                &events_for_server,
                r#"{"topic":"order.spot","data":[{"category":"spot","orderId":"9901","orderLinkId":"bb-amend-cid-1","updatedTime":"5","orderStatus":"New"}]}"#,
            ));

            // 4. order.amend #2 -> ambiguous 10000
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.amend #2");
            };
            let amend2: serde_json::Value = serde_json::from_str(&t).unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": amend2["reqId"],
                    "retCode": 10000,
                    "retMsg": "Server Timeout"
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 5. order.amend #3 -> explicit exchange rejection
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.amend #3");
            };
            let amend3: serde_json::Value = serde_json::from_str(&t).unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": amend3["reqId"],
                    "retCode": 110001,
                    "retMsg": "order not exists"
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            seen
        });

        client.ws_order = Some(
            BybitWsOrderClient::connect(
                format!("ws://{addr}"),
                client.config.credentials.clone(),
                std::time::Duration::from_millis(500),
            )
            .await
            .unwrap(),
        );

        let intent = ports::OrderIntent {
            symbol: hft_core::Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: ProductType::Spot,
            compliance_context: Default::default(),
            side: hft_core::Side::Buy,
            order_type: hft_core::OrderType::Limit,
            quantity: Quantity::from_f64(1.0).unwrap(),
            price: Some(Price::from_f64(50_000.0).unwrap()),
            time_in_force: hft_core::TimeInForce::PostOnly,
            strategy_id: "test".to_string(),
            target_venue: Some(hft_core::VenueId::BYBIT),
        };
        let now = hft_core::now_micros();
        let mut envelope = OrderIntentEnvelope::new(
            intent.clone(),
            ports::OrderIntentLifecycle {
                created_ts: now,
                max_slippage_bps: Some(25),
                max_order_notional: Some(Decimal::from(1_000_000)),
                max_order_quantity: Some(Decimal::from(10)),
                max_latency_us: Some(60_000_000),
                ..Default::default()
            },
        )
        .with_client_order_id("bb-amend-cid-1");
        envelope.price_reference = Some(ports::ExecutionPriceReference {
            venue: hft_core::VenueId::BYBIT,
            symbol: intent.symbol.clone(),
            side: intent.side,
            price: intent.price.unwrap(),
            book_sequence: 1,
            received_at: hft_core::LocalReceiveTimestamp::new(now),
        });

        let traced = client.place_order_envelope_traced(&envelope).await;
        assert_eq!(
            traced.outcome.unwrap(),
            OrderId("bb-amend-cid-1".to_string())
        );
        assert!(traced.userspace_write_started_mono_us.is_some());
        assert!(traced.userspace_write_returned_mono_us.is_some());
        assert!(traced.response_received_mono_us.is_some());
        assert!(
            traced.userspace_write_started_mono_us.unwrap()
                <= traced.userspace_write_returned_mono_us.unwrap()
        );
        assert!(
            traced.userspace_write_returned_mono_us.unwrap()
                <= traced.response_received_mono_us.unwrap()
        );

        let mut rx = events.subscribe();
        let amended_id = client
            .modify_order(
                &OrderId("bb-amend-cid-1".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                Some(Price::from_f64(49_500.0).unwrap()),
            )
            .await
            .unwrap();
        assert_eq!(amended_id, OrderId("bb-amend-cid-1".to_string()));
        assert!(matches!(
            rx.recv().await.unwrap(),
            ExecutionEvent::OrderAck { order_id, .. } if order_id == OrderId("bb-amend-cid-1".to_string())
        ));
        assert!(matches!(
            rx.recv().await.unwrap(),
            ExecutionEvent::OrderModified {
                order_id,
                new_quantity: Some(qty),
                new_price: Some(px),
                ..
            } if order_id == OrderId("bb-amend-cid-1".to_string())
                && qty == Quantity::from_f64(0.5).unwrap()
                && px == Price::from_f64(49_500.0).unwrap()
        ));

        let ambiguous = client
            .modify_order(
                &OrderId("bb-amend-cid-2".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            ambiguous,
            HftError::Execution(ref message) if message.contains("ambiguous")
        ));

        let rejected = client
            .modify_order(
                &OrderId("bb-amend-cid-3".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            rejected,
            HftError::Exchange(ref message) if message.contains("110001")
        ));

        let seen = server.await.unwrap();
        let rest_requests = rest_server.await.unwrap();
        assert!(
            rest_requests
                .iter()
                .all(|req| req.starts_with("GET /v5/order/realtime")),
            "WS place & amend must never issue REST POST /v5/order/amend: {rest_requests:?}"
        );
        assert_eq!(seen[1]["op"], "order.amend");
        assert_eq!(seen[1]["args"][0]["orderId"], "9901");
        assert_eq!(seen[1]["args"][0]["qty"], "0.5");
        assert_eq!(seen[1]["args"][0]["price"], "49500");
    }

    #[test]
    fn zero_dom_private_ws_parser_handles_orders_fills_pongs_and_reordered_keys() {
        let (tx, mut rx) = broadcast::channel(16);

        // Heartbeat pong: valid JSON, zero events emitted.
        assert!(publish_private_ws_text_event(
            &tx,
            r#"{"success":true,"ret_msg":"pong","op":"pong"}"#
        ));
        assert!(rx.try_recv().is_err());

        // Malformed JSON: returns false.
        assert!(!publish_private_ws_text_event(
            &tx,
            r#"{"topic":"order.spot""#
        ));

        // Execution fill (fast path):
        assert!(publish_private_ws_text_event(
            &tx,
            r#"{"topic":"execution.spot","data":[{"category":"spot","orderId":"v1","orderLinkId":"c1","execPrice":"50123.5","execQty":"0.25","execTime":"1700000000123","execId":"fill-1"}]}"#,
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Fill {
                order_id,
                price,
                quantity,
                timestamp: 1_700_000_000_123_000,
                fill_id,
            } if order_id == OrderId("c1".to_string())
                && price == Price::from_str("50123.5").unwrap()
                && quantity == Quantity::from_str("0.25").unwrap()
                && fill_id == "fill-1"
        ));

        // Reordered keys ("data" precedes "topic") -> fallback still emits cleanly:
        assert!(publish_private_ws_text_event(
            &tx,
            r#"{"data":[{"category":"spot","orderId":"v2","orderLinkId":"c2","updatedTime":"42","orderStatus":"Cancelled"}],"topic":"order.spot"}"#,
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::OrderCanceled {
                order_id,
                timestamp: 42_000,
            } if order_id == OrderId("c2".to_string())
        ));
    }

    fn attach_authoritative_stream(
        client: &mut BybitExecutionClient,
    ) -> (
        broadcast::Sender<ExecutionEvent>,
        broadcast::Sender<BybitPrivateOrderReceipt>,
        PrivateStreamHealth,
    ) {
        let (tx, _) = broadcast::channel(32);
        let (receipt_tx, _) = broadcast::channel(32);
        let connected = Arc::new(AtomicBool::new(true));
        let health = PrivateStreamHealth {
            connected: Arc::clone(&connected),
            generation: Arc::clone(&client.private_stream_generation),
            active_orders: Arc::clone(&client.active_orders),
            last_heartbeat: Arc::clone(&client.last_heartbeat),
        };
        health.mark_connected();
        client.event_tx = Some(tx.clone());
        client.receipt_tx = Some(receipt_tx.clone());
        client.private_stream_connected = Some(connected);
        (tx, receipt_tx, health)
    }

    #[tokio::test]
    async fn authoritative_private_stream_place_amend_cancel_uses_zero_rest_calls() {
        // Bind a REST listener that panics if any HTTP request arrives on the fast path.
        let rest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rest_addr = rest_listener.local_addr().unwrap();
        let rest_hits = Arc::new(AtomicU64::new(0));
        let rest_hits_bg = Arc::clone(&rest_hits);
        let rest_guard = tokio::spawn(async move {
            while let Ok((mut sock, _)) = rest_listener.accept().await {
                rest_hits_bg.fetch_add(1, Ordering::SeqCst);
                let _ = sock
                    .write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n")
                    .await;
            }
        });

        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let mut cfg = make_test_config(ExecutionMode::Testnet);
        cfg.rest_base_url = format!("http://{rest_addr}");
        cfg.timeout_ms = 2000;
        let mut client = BybitExecutionClient::new(cfg)
            .unwrap()
            .with_mutation_verification_mode(
                BybitMutationVerificationMode::AuthoritativePrivateStream,
            )
            .with_ws_order_url(format!("ws://{ws_addr}"));
        let (events, receipts, health) = attach_authoritative_stream(&mut client);
        let events_srv = events.clone();
        let receipts_srv = receipts.clone();
        let health_srv = health.clone();

        let ws_server = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

            // 1. auth
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected auth");
            };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&t).unwrap()["op"],
                "auth"
            );
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"op":"auth","retCode":0,"retMsg":"OK"}"#.into(),
            ))
            .await
            .unwrap();

            // 2. order.create
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.create");
            };
            let create: serde_json::Value = serde_json::from_str(&t).unwrap();
            assert_eq!(create["op"], "order.create");
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": create["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "7701", "orderLinkId": "fast-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 3. order.amend -> emit STALE pre-amend "New" (old qty/price) first, then AMENDED "New"
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.amend");
            };
            let amend: serde_json::Value = serde_json::from_str(&t).unwrap();
            assert_eq!(amend["op"], "order.amend");
            assert_eq!(amend["args"][0]["orderId"], "7701");
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": amend["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "7701", "orderLinkId": "fast-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let gen = health_srv.current_generation();
            // Stale pre-amend receipt (old price 50000, old qty 1) MUST be ignored!
            assert!(publish_private_ws_text_event_with_state(
                &events_srv,
                Some(&receipts_srv),
                Some(&health_srv.active_orders),
                gen,
                r#"{"topic":"order.spot","data":[{"category":"spot","orderId":"7701","orderLinkId":"fast-cid-1","orderStatus":"New","qty":"1","price":"50000","cumExecQty":"0","updatedTime":"10"}]}"#,
            ));
            // Authoritative post-amend receipt (new qty 0.5, new price 49500, cumExecQty 0) confirms!
            assert!(publish_private_ws_text_event_with_state(
                &events_srv,
                Some(&receipts_srv),
                Some(&health_srv.active_orders),
                gen,
                r#"{"topic":"order.spot","data":[{"category":"spot","orderId":"7701","orderLinkId":"fast-cid-1","orderStatus":"New","qty":"0.5","price":"49500","cumExecQty":"0","updatedTime":"11"}]}"#,
            ));

            // 4. order.cancel -> ACK + private Cancelled (0 REST!)
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.cancel");
            };
            let cancel: serde_json::Value = serde_json::from_str(&t).unwrap();
            assert_eq!(cancel["op"], "order.cancel");
            assert_eq!(cancel["args"][0]["orderId"], "7701");
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": cancel["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "7701", "orderLinkId": "fast-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            assert!(publish_private_ws_text_event_with_state(
                &events_srv,
                Some(&receipts_srv),
                Some(&health_srv.active_orders),
                gen,
                r#"{"topic":"order.spot","data":[{"category":"spot","orderId":"7701","orderLinkId":"fast-cid-1","orderStatus":"Cancelled","qty":"0.5","price":"49500","cumExecQty":"0","updatedTime":"12"}]}"#,
            ));
        });

        client.ws_order = Some(
            BybitWsOrderClient::connect(
                format!("ws://{ws_addr}"),
                client.config.credentials.clone(),
                std::time::Duration::from_millis(500),
            )
            .await
            .unwrap(),
        );

        let intent = ports::OrderIntent {
            symbol: hft_core::Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: ProductType::Spot,
            compliance_context: Default::default(),
            side: hft_core::Side::Buy,
            order_type: hft_core::OrderType::Limit,
            quantity: Quantity::from_f64(1.0).unwrap(),
            price: Some(Price::from_f64(50_000.0).unwrap()),
            time_in_force: hft_core::TimeInForce::PostOnly,
            strategy_id: "test".to_string(),
            target_venue: Some(hft_core::VenueId::BYBIT),
        };
        let now = hft_core::now_micros();
        let mut envelope = OrderIntentEnvelope::new(
            intent.clone(),
            ports::OrderIntentLifecycle {
                created_ts: now,
                max_slippage_bps: Some(25),
                max_order_notional: Some(Decimal::from(1_000_000)),
                max_order_quantity: Some(Decimal::from(10)),
                max_latency_us: Some(60_000_000),
                ..Default::default()
            },
        )
        .with_client_order_id("fast-cid-1");
        envelope.price_reference = Some(ports::ExecutionPriceReference {
            venue: hft_core::VenueId::BYBIT,
            symbol: intent.symbol.clone(),
            side: intent.side,
            price: intent.price.unwrap(),
            book_sequence: 1,
            received_at: hft_core::LocalReceiveTimestamp::new(now),
        });

        let placed = client.place_order_envelope(&envelope).await.unwrap();
        assert_eq!(placed, OrderId("fast-cid-1".to_string()));

        // Amend should hit active-order cache (0 pre-REST) and verify authoritative private receipt (0 post-REST).
        client
            .modify_order(
                &placed,
                Some(Quantity::from_f64(0.5).unwrap()),
                Some(Price::from_f64(49_500.0).unwrap()),
            )
            .await
            .unwrap();

        // Cancel should hit active-order cache (0 pre-REST) and confirm terminal Cancelled (0 post-REST).
        client.cancel_order(&placed).await.unwrap();

        ws_server.await.unwrap();
        rest_guard.abort();
        assert_eq!(
            rest_hits.load(Ordering::SeqCst),
            0,
            "AuthoritativePrivateStream place -> amend -> cancel must make ZERO REST requests"
        );
        assert!(
            client.cached_open_order(&placed).is_none(),
            "Cancelled order must be evicted from active-order cache"
        );
    }

    #[tokio::test]
    async fn authoritative_private_stream_amend_omitted_receipt_fields_falls_back_to_rest_readback()
    {
        let (rest_url, rest_server) =
            bybit_rest_server(vec![spot_open_orders_response_with_values(
                "7801",
                "fallback-cid-1",
                "0.5",
                "49500",
            )])
            .await;
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let mut cfg = make_test_config(ExecutionMode::Testnet);
        cfg.rest_base_url = rest_url;
        cfg.timeout_ms = 2000;
        let mut client = BybitExecutionClient::new(cfg)
            .unwrap()
            .with_mutation_verification_mode(
                BybitMutationVerificationMode::AuthoritativePrivateStream,
            )
            .with_ws_order_url(format!("ws://{ws_addr}"));
        let (events, receipts, health) = attach_authoritative_stream(&mut client);
        let (gen, epoch) = client.current_cache_fence();
        client.active_orders.lock().unwrap().insert_placed_order(
            gen,
            epoch,
            OpenOrder {
                order_id: OrderId("7801".to_string()),
                client_order_id: Some("fallback-cid-1".to_string()),
                symbol: hft_core::Symbol::new("BTCUSDT"),
                side: hft_core::Side::Buy,
                order_type: hft_core::OrderType::Limit,
                original_quantity: Quantity::from_f64(1.0).unwrap(),
                remaining_quantity: Quantity::from_f64(1.0).unwrap(),
                filled_quantity: Quantity(Decimal::ZERO),
                price: Some(Price::from_f64(50_000.0).unwrap()),
                status: ports::OrderStatus::New,
                created_at: 1,
                updated_at: 1,
            },
        );

        let events_srv = events.clone();
        let receipts_srv = receipts.clone();
        let health_srv = health.clone();
        let ws_server = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await; // auth
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"op":"auth","retCode":0,"retMsg":"OK"}"#.into(),
            ))
            .await
            .unwrap();
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.amend");
            };
            let amend: serde_json::Value = serde_json::from_str(&t).unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": amend["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "7801", "orderLinkId": "fallback-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            // Emit "New" receipt WITHOUT qty/price/cumExecQty -> must fail closed to REST confirm!
            assert!(publish_private_ws_text_event_with_state(
                &events_srv,
                Some(&receipts_srv),
                Some(&health_srv.active_orders),
                health_srv.current_generation(),
                r#"{"topic":"order.spot","data":[{"category":"spot","orderId":"7801","orderLinkId":"fallback-cid-1","orderStatus":"New","updatedTime":"11"}]}"#,
            ));
        });

        client.ws_order = Some(
            BybitWsOrderClient::connect(
                format!("ws://{ws_addr}"),
                client.config.credentials.clone(),
                std::time::Duration::from_millis(500),
            )
            .await
            .unwrap(),
        );

        client
            .modify_order(
                &OrderId("fallback-cid-1".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                Some(Price::from_f64(49_500.0).unwrap()),
            )
            .await
            .unwrap();
        ws_server.await.unwrap();
        let rest_requests = rest_server.await.unwrap();
        assert_eq!(
            rest_requests.len(),
            1,
            "Omitted amend receipt fields must trigger exactly one fail-closed REST readback"
        );
        assert!(rest_requests[0].starts_with("GET /v5/order/realtime"));
    }

    #[tokio::test]
    async fn authoritative_private_stream_fill_updates_cache_and_blocks_amend_before_network_io() {
        let mut cfg = make_test_config(ExecutionMode::Testnet);
        cfg.rest_base_url = "http://127.0.0.1:9".to_string();
        let mut client = BybitExecutionClient::new(cfg)
            .unwrap()
            .with_mutation_verification_mode(
                BybitMutationVerificationMode::AuthoritativePrivateStream,
            );
        let (events, receipts, health) = attach_authoritative_stream(&mut client);
        let (gen, epoch) = client.current_cache_fence();
        client.active_orders.lock().unwrap().insert_placed_order(
            gen,
            epoch,
            OpenOrder {
                order_id: OrderId("7901".to_string()),
                client_order_id: Some("fill-cid-1".to_string()),
                symbol: hft_core::Symbol::new("BTCUSDT"),
                side: hft_core::Side::Buy,
                order_type: hft_core::OrderType::Limit,
                original_quantity: Quantity::from_f64(1.0).unwrap(),
                remaining_quantity: Quantity::from_f64(1.0).unwrap(),
                filled_quantity: Quantity(Decimal::ZERO),
                price: Some(Price::from_f64(50_000.0).unwrap()),
                status: ports::OrderStatus::New,
                created_at: 1,
                updated_at: 1,
            },
        );

        // Partial fill arrives on execution.spot:
        assert!(publish_private_ws_text_event_with_state(
            &events,
            Some(&receipts),
            Some(&health.active_orders),
            gen,
            r#"{"topic":"execution.spot","data":[{"category":"spot","orderId":"7901","orderLinkId":"fill-cid-1","execPrice":"50000","execQty":"0.25","execTime":"1700000000123","execId":"fill-7901"}]}"#,
        ));

        let err = client
            .modify_order(
                &OrderId("fill-cid-1".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            HftError::InvalidOrder(ref msg) if msg.contains("unfilled order")
        ));
    }

    #[test]
    fn active_order_cache_race_guard_protects_against_early_private_events_and_stale_snapshots() {
        let mut cache = BybitActiveOrderCache::new(7);
        let epoch = cache.cache_epoch;
        let make_order = |vid: &str, cid: &str| OpenOrder {
            order_id: OrderId(vid.to_string()),
            client_order_id: Some(cid.to_string()),
            symbol: hft_core::Symbol::new("BTCUSDT"),
            side: hft_core::Side::Buy,
            order_type: hft_core::OrderType::Limit,
            original_quantity: Quantity::from_f64(1.0).unwrap(),
            remaining_quantity: Quantity::from_f64(1.0).unwrap(),
            filled_quantity: Quantity(Decimal::ZERO),
            price: Some(Price::from_f64(50_000.0).unwrap()),
            status: ports::OrderStatus::New,
            created_at: 1,
            updated_at: 1,
        };

        // 1. Early partial fill on `/v5/private` followed by delayed `New` (cumExecQty=0) BEFORE
        // `/v5/trade` ACK MUST preserve the early fill proof and never downgrade filled_quantity:
        cache.apply_execution_fill(
            7,
            Some("v-fill"),
            Some("c-fill"),
            Some("exec-1"),
            Decimal::new(25, 2),
        );
        cache.apply_order_receipt(
            7,
            &BybitPrivateOrderReceipt {
                stream_generation: 7,
                order_id: Some("v-fill".to_string()),
                order_link_id: Some("c-fill".to_string()),
                status: "New".to_string(),
                qty: Some(Decimal::ONE),
                price: Some(Decimal::from(50_000)),
                cum_exec_qty: Some(Decimal::ZERO),
                reject_reason: None,
            },
        );
        cache.insert_placed_order(7, epoch, make_order("v-fill", "c-fill"));
        let tracked = cache
            .get_for_generation(&OrderId("c-fill".to_string()), 7)
            .expect("partially filled order remains tracked with non-zero filled_quantity");
        assert_eq!(tracked.filled_quantity.0, Decimal::new(25, 2));
        assert_eq!(tracked.remaining_quantity.0, Decimal::new(75, 2));

        // 2. Early terminal Cancelled followed by delayed `New` receipt BEFORE `/v5/trade` ACK or
        // REST snapshot MUST keep Terminal and never resurrect the dead order:
        cache.apply_order_receipt(
            7,
            &BybitPrivateOrderReceipt {
                stream_generation: 7,
                order_id: Some("v-dead".to_string()),
                order_link_id: Some("c-dead".to_string()),
                status: "Cancelled".to_string(),
                qty: Some(Decimal::ONE),
                price: Some(Decimal::from(50_000)),
                cum_exec_qty: Some(Decimal::ZERO),
                reject_reason: None,
            },
        );
        cache.apply_order_receipt(
            7,
            &BybitPrivateOrderReceipt {
                stream_generation: 7,
                order_id: Some("v-dead".to_string()),
                order_link_id: Some("c-dead".to_string()),
                status: "New".to_string(),
                qty: Some(Decimal::ONE),
                price: Some(Decimal::from(50_000)),
                cum_exec_qty: Some(Decimal::ZERO),
                reject_reason: None,
            },
        );
        cache.insert_placed_order(7, epoch, make_order("v-dead", "c-dead"));
        cache.upsert_snapshot_order(7, epoch, make_order("v-dead", "c-dead"));
        assert!(
            cache
                .get_for_generation(&OrderId("v-dead".to_string()), 7)
                .is_none(),
            "Dead order must never be resurrected by delayed New, late create ACK, or stale REST snapshot"
        );

        // 3. `PartiallyFilled` with omitted `cumExecQty` fails closed (evicts & blocks caching):
        cache.apply_order_receipt(
            7,
            &BybitPrivateOrderReceipt {
                stream_generation: 7,
                order_id: Some("v-inc".to_string()),
                order_link_id: Some("c-inc".to_string()),
                status: "PartiallyFilled".to_string(),
                qty: Some(Decimal::ONE),
                price: Some(Decimal::from(50_000)),
                cum_exec_qty: None,
                reject_reason: None,
            },
        );
        cache.insert_placed_order(7, epoch, make_order("v-inc", "c-inc"));
        assert!(cache
            .get_for_generation(&OrderId("v-inc".to_string()), 7)
            .is_none());

        // 4. `order.spot` cumExecQty=0.6 followed by `execution.spot` for the same 0.6 fill MUST
        // NOT double-count to 1.2 or falsely evict the partially filled order as Terminal:
        cache.insert_placed_order(7, epoch, make_order("v-partial", "c-partial"));
        cache.apply_order_receipt(
            7,
            &BybitPrivateOrderReceipt {
                stream_generation: 7,
                order_id: Some("v-partial".to_string()),
                order_link_id: Some("c-partial".to_string()),
                status: "PartiallyFilled".to_string(),
                qty: Some(Decimal::ONE),
                price: Some(Decimal::from(50_000)),
                cum_exec_qty: Some(Decimal::new(6, 1)),
                reject_reason: None,
            },
        );
        cache.apply_execution_fill(
            7,
            Some("v-partial"),
            Some("c-partial"),
            Some("exec-60"),
            Decimal::new(6, 1),
        );
        // Duplicate delivery of the same execId is also ignored:
        cache.apply_execution_fill(
            7,
            Some("v-partial"),
            Some("c-partial"),
            Some("exec-60"),
            Decimal::new(6, 1),
        );
        let partial = cache
            .get_for_generation(&OrderId("c-partial".to_string()), 7)
            .expect("order with 0.4 remaining must stay active in cache");
        assert_eq!(partial.filled_quantity.0, Decimal::new(6, 1));
        assert_eq!(partial.remaining_quantity.0, Decimal::new(4, 1));

        // A second distinct fill of 0.2 advances filled_quantity to 0.8 (remaining 0.2):
        cache.apply_execution_fill(
            7,
            Some("v-partial"),
            Some("c-partial"),
            Some("exec-20"),
            Decimal::new(2, 1),
        );
        let partial2 = cache
            .get_for_generation(&OrderId("c-partial".to_string()), 7)
            .expect("order with 0.2 remaining must stay active in cache");
        assert_eq!(partial2.filled_quantity.0, Decimal::new(8, 1));
        assert_eq!(partial2.remaining_quantity.0, Decimal::new(2, 1));

        // 5. Generation bump invalidates all entries atomically:
        assert!(cache
            .get_for_generation(&OrderId("c-fill".to_string()), 8)
            .is_none());

        // 6. `seen_private` capacity overflow (4096 distinct orders) advances `cache_epoch` so
        // in-flight `/v5/trade` create ACKs and REST snapshots started before overflow cannot
        // populate stale zero-fill state after the race guard was cleared:
        let mut overflow_cache = BybitActiveOrderCache::new(9);
        let epoch_before_overflow = overflow_cache.cache_epoch;
        for i in 0..(MAX_TRACKED_ACTIVE_ORDERS - 1) {
            let vid = format!("hist-v-{i}");
            let cid = format!("hist-c-{i}");
            overflow_cache.apply_order_receipt(
                9,
                &BybitPrivateOrderReceipt {
                    stream_generation: 9,
                    order_id: Some(vid),
                    order_link_id: Some(cid),
                    status: "Cancelled".to_string(),
                    qty: Some(Decimal::ONE),
                    price: Some(Decimal::from(50_000)),
                    cum_exec_qty: Some(Decimal::ZERO),
                    reject_reason: None,
                },
            );
        }
        // Order A's early partial fill is the 4096th entry:
        overflow_cache.apply_execution_fill(
            9,
            Some("v-race-a"),
            Some("c-race-a"),
            Some("exec-race-a"),
            Decimal::new(25, 2),
        );
        assert_eq!(overflow_cache.cache_epoch, epoch_before_overflow);
        // 4097th distinct order triggers overflow -> clears maps and advances `cache_epoch`:
        overflow_cache.apply_order_receipt(
            9,
            &BybitPrivateOrderReceipt {
                stream_generation: 9,
                order_id: Some("v-trigger".to_string()),
                order_link_id: Some("c-trigger".to_string()),
                status: "New".to_string(),
                qty: Some(Decimal::ONE),
                price: Some(Decimal::from(50_000)),
                cum_exec_qty: Some(Decimal::ZERO),
                reject_reason: None,
            },
        );
        assert!(overflow_cache.cache_epoch > epoch_before_overflow);
        // Late in-flight create ACK and REST snapshot captured at `epoch_before_overflow` MUST be
        // rejected so subsequent mutations fall back fail-closed to REST reconciliation:
        overflow_cache.insert_placed_order(
            9,
            epoch_before_overflow,
            make_order("v-race-a", "c-race-a"),
        );
        overflow_cache.upsert_snapshot_order(
            9,
            epoch_before_overflow,
            make_order("v-race-a", "c-race-a"),
        );
        assert!(overflow_cache
            .get_for_generation(&OrderId("c-race-a".to_string()), 9)
            .is_none());
        // Fresh post-overflow snapshot captured at the new epoch succeeds cleanly:
        let post_overflow_epoch = overflow_cache.cache_epoch;
        overflow_cache.upsert_snapshot_order(
            9,
            post_overflow_epoch,
            make_order("v-fresh", "c-fresh"),
        );
        assert!(overflow_cache
            .get_for_generation(&OrderId("c-fresh".to_string()), 9)
            .is_some());
    }

    #[tokio::test]
    async fn wait_for_amend_authoritative_deterministically_rejects_queued_disconnect_and_generation_change(
    ) {
        let mut cfg = make_test_config(ExecutionMode::Testnet);
        cfg.timeout_ms = 500;
        let order = OpenOrder {
            order_id: OrderId("9301".to_string()),
            client_order_id: Some("race-amend-cid".to_string()),
            symbol: hft_core::Symbol::new("BTCUSDT"),
            side: hft_core::Side::Buy,
            order_type: hft_core::OrderType::Limit,
            original_quantity: Quantity::from_f64(1.0).unwrap(),
            remaining_quantity: Quantity::from_f64(1.0).unwrap(),
            filled_quantity: Quantity(Decimal::ZERO),
            price: Some(Price::from_f64(50_000.0).unwrap()),
            status: ports::OrderStatus::New,
            created_at: 1,
            updated_at: 1,
        };

        // Run 100 iterations with BOTH a queued disconnect event AND a matching receipt ready
        // simultaneously: continuity verification must reject 100/100 times deterministically.
        for iter in 0..100u32 {
            let mut client = BybitExecutionClient::new(cfg.clone())
                .unwrap()
                .with_mutation_verification_mode(
                    BybitMutationVerificationMode::AuthoritativePrivateStream,
                );
            let (events_tx, receipts_tx, health) = attach_authoritative_stream(&mut client);
            let gen_before = health.current_generation();
            let mut events_rx = events_tx.subscribe();
            let mut receipts_rx = receipts_tx.subscribe();

            // Queue disconnect + reconnect + post-reconnect matching receipt simultaneously:
            health.mark_disconnected();
            let _ = events_tx.send(ExecutionEvent::ConnectionStatus {
                connected: false,
                timestamp: 1,
            });
            let new_gen = if iter % 2 == 0 {
                let g = health.mark_connected();
                let _ = events_tx.send(ExecutionEvent::ConnectionStatus {
                    connected: true,
                    timestamp: 2,
                });
                g
            } else {
                // Even if generation weren't bumped yet, queued ConnectionStatus(false) MUST reject!
                gen_before
            };
            let _ = receipts_tx.send(BybitPrivateOrderReceipt {
                stream_generation: new_gen,
                order_id: Some("9301".to_string()),
                order_link_id: Some("race-amend-cid".to_string()),
                status: "New".to_string(),
                qty: Some(Decimal::new(5, 1)),
                price: Some(Decimal::from(49_500)),
                cum_exec_qty: Some(Decimal::ZERO),
                reject_reason: None,
            });

            let outcome = client
                .wait_for_amend_authoritative(
                    &mut events_rx,
                    &mut receipts_rx,
                    &order,
                    AmendExpectation {
                        qty: Quantity(Decimal::new(5, 1)),
                        price: Price(Decimal::from(49_500)),
                        stream_generation: gen_before,
                    },
                )
                .await;
            assert!(
                outcome.is_err(),
                "iteration {iter}: queued disconnect or generation bump must never accept amend receipt"
            );
        }
    }

    #[tokio::test]
    async fn authoritative_private_stream_disconnect_invalidates_cache_and_forces_rest_fallback() {
        let (rest_url, rest_server) =
            bybit_rest_server(vec![spot_open_orders_response("8101", "disc-cid-1")]).await;
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let mut cfg = make_test_config(ExecutionMode::Testnet);
        cfg.rest_base_url = rest_url;
        cfg.timeout_ms = 2000;
        let mut client = BybitExecutionClient::new(cfg)
            .unwrap()
            .with_mutation_verification_mode(
                BybitMutationVerificationMode::AuthoritativePrivateStream,
            )
            .with_ws_order_url(format!("ws://{ws_addr}"));
        let (events, receipts, health) = attach_authoritative_stream(&mut client);
        let (gen1, epoch1) = client.current_cache_fence();
        client.active_orders.lock().unwrap().insert_placed_order(
            gen1,
            epoch1,
            OpenOrder {
                order_id: OrderId("8101".to_string()),
                client_order_id: Some("disc-cid-1".to_string()),
                symbol: hft_core::Symbol::new("BTCUSDT"),
                side: hft_core::Side::Buy,
                order_type: hft_core::OrderType::Limit,
                original_quantity: Quantity::from_f64(1.0).unwrap(),
                remaining_quantity: Quantity::from_f64(1.0).unwrap(),
                filled_quantity: Quantity(Decimal::ZERO),
                price: Some(Price::from_f64(100.0).unwrap()),
                status: ports::OrderStatus::New,
                created_at: 1,
                updated_at: 1,
            },
        );
        assert!(client
            .cached_open_order(&OrderId("disc-cid-1".to_string()))
            .is_some());

        // Simulate private WS drop + reconnect -> generation bumps and cache clears!
        health.mark_disconnected();
        assert!(client
            .cached_open_order(&OrderId("disc-cid-1".to_string()))
            .is_none());
        let gen2 = health.mark_connected();
        assert!(gen2 > gen1);
        assert!(client
            .cached_open_order(&OrderId("disc-cid-1".to_string()))
            .is_none());

        let events_srv = events.clone();
        let receipts_srv = receipts.clone();
        let health_srv = health.clone();
        let ws_server = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await; // auth
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"op":"auth","retCode":0,"retMsg":"OK"}"#.into(),
            ))
            .await
            .unwrap();
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.cancel");
            };
            let cancel: serde_json::Value = serde_json::from_str(&t).unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": cancel["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "8101", "orderLinkId": "disc-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            assert!(publish_private_ws_text_event_with_state(
                &events_srv,
                Some(&receipts_srv),
                Some(&health_srv.active_orders),
                health_srv.current_generation(),
                r#"{"topic":"order.spot","data":[{"category":"spot","orderId":"8101","orderLinkId":"disc-cid-1","orderStatus":"Cancelled","updatedTime":"20"}]}"#,
            ));
        });

        client.ws_order = Some(
            BybitWsOrderClient::connect(
                format!("ws://{ws_addr}"),
                client.config.credentials.clone(),
                std::time::Duration::from_millis(500),
            )
            .await
            .unwrap(),
        );

        client
            .cancel_order(&OrderId("disc-cid-1".to_string()))
            .await
            .unwrap();
        ws_server.await.unwrap();
        let rest_requests = rest_server.await.unwrap();
        assert_eq!(
            rest_requests.len(),
            1,
            "Post-reconnect cache miss must fall back to REST GET /v5/order/realtime once"
        );
        assert!(rest_requests[0].starts_with("GET /v5/order/realtime"));
    }

    #[tokio::test]
    async fn authoritative_private_stream_restart_cache_miss_re_seeds_cache_for_subsequent_cancel()
    {
        // Only ONE REST response is served: first modify_order misses cache and calls REST once,
        // re-seeding the cache so the subsequent cancel_order makes ZERO REST calls!
        let (rest_url, rest_server) =
            bybit_rest_server(vec![spot_open_orders_response_with_values(
                "8201",
                "restart-cid-1",
                "1",
                "50000",
            )])
            .await;
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let mut cfg = make_test_config(ExecutionMode::Testnet);
        cfg.rest_base_url = rest_url;
        cfg.timeout_ms = 2000;
        let mut client = BybitExecutionClient::new(cfg)
            .unwrap()
            .with_mutation_verification_mode(
                BybitMutationVerificationMode::AuthoritativePrivateStream,
            )
            .with_ws_order_url(format!("ws://{ws_addr}"));
        let (events, receipts, health) = attach_authoritative_stream(&mut client);

        let events_srv = events.clone();
        let receipts_srv = receipts.clone();
        let health_srv = health.clone();
        let ws_server = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await; // auth
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"op":"auth","retCode":0,"retMsg":"OK"}"#.into(),
            ))
            .await
            .unwrap();

            // 1. order.amend
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.amend");
            };
            let amend: serde_json::Value = serde_json::from_str(&t).unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": amend["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "8201", "orderLinkId": "restart-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let gen = health_srv.current_generation();
            assert!(publish_private_ws_text_event_with_state(
                &events_srv,
                Some(&receipts_srv),
                Some(&health_srv.active_orders),
                gen,
                r#"{"topic":"order.spot","data":[{"category":"spot","orderId":"8201","orderLinkId":"restart-cid-1","orderStatus":"New","qty":"0.5","price":"49000","cumExecQty":"0","updatedTime":"30"}]}"#,
            ));

            // 2. order.cancel
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.cancel");
            };
            let cancel: serde_json::Value = serde_json::from_str(&t).unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": cancel["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "8201", "orderLinkId": "restart-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            assert!(publish_private_ws_text_event_with_state(
                &events_srv,
                Some(&receipts_srv),
                Some(&health_srv.active_orders),
                gen,
                r#"{"topic":"order.spot","data":[{"category":"spot","orderId":"8201","orderLinkId":"restart-cid-1","orderStatus":"Cancelled","updatedTime":"31"}]}"#,
            ));
        });

        client.ws_order = Some(
            BybitWsOrderClient::connect(
                format!("ws://{ws_addr}"),
                client.config.credentials.clone(),
                std::time::Duration::from_millis(500),
            )
            .await
            .unwrap(),
        );

        // First modify_order misses cache (restart) -> 1 REST snapshot seeds cache, private stream confirms.
        client
            .modify_order(
                &OrderId("restart-cid-1".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                Some(Price::from_f64(49_000.0).unwrap()),
            )
            .await
            .unwrap();
        // Second operation (cancel_order) hits re-seeded cache -> 0 REST calls!
        client
            .cancel_order(&OrderId("restart-cid-1".to_string()))
            .await
            .unwrap();

        ws_server.await.unwrap();
        let rest_requests = rest_server.await.unwrap();
        assert_eq!(rest_requests.len(), 1);
    }

    #[tokio::test]
    async fn authoritative_private_stream_amend_timeout_invalidates_cache_and_blocks_subsequent_qty_increase(
    ) {
        // After an ambiguous/timed-out amend (1 -> 0.5), the venue actually reduced qty to 0.5.
        // The next modify_order(0.75) MUST hit REST readback (cache invalidated + epoch bumped),
        // observe qty=0.5, and fail closed with Risk("cannot increase quantity").
        let (rest_url, rest_server) =
            bybit_rest_server(vec![spot_open_orders_response_with_values(
                "8301",
                "timeout-cid-1",
                "0.5",
                "50000",
            )])
            .await;
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let mut cfg = make_test_config(ExecutionMode::Testnet);
        cfg.rest_base_url = rest_url;
        cfg.timeout_ms = 120;
        let mut client = BybitExecutionClient::new(cfg)
            .unwrap()
            .with_mutation_verification_mode(
                BybitMutationVerificationMode::AuthoritativePrivateStream,
            )
            .with_ws_order_url(format!("ws://{ws_addr}"));
        let (_events, _receipts, _health) = attach_authoritative_stream(&mut client);
        let (gen, epoch_before) = client.current_cache_fence();
        let initial_order = OpenOrder {
            order_id: OrderId("8301".to_string()),
            client_order_id: Some("timeout-cid-1".to_string()),
            symbol: hft_core::Symbol::new("BTCUSDT"),
            side: hft_core::Side::Buy,
            order_type: hft_core::OrderType::Limit,
            original_quantity: Quantity::from_f64(1.0).unwrap(),
            remaining_quantity: Quantity::from_f64(1.0).unwrap(),
            filled_quantity: Quantity(Decimal::ZERO),
            price: Some(Price::from_f64(50_000.0).unwrap()),
            status: ports::OrderStatus::New,
            created_at: 1,
            updated_at: 1,
        };
        client.active_orders.lock().unwrap().insert_placed_order(
            gen,
            epoch_before,
            initial_order.clone(),
        );

        let ws_server = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await; // auth
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"op":"auth","retCode":0,"retMsg":"OK"}"#.into(),
            ))
            .await
            .unwrap();

            // Accept order.amend (1 -> 0.5) but omit private receipt so confirmation times out.
            let tokio_tungstenite::tungstenite::Message::Text(t) =
                ws.next().await.unwrap().unwrap()
            else {
                panic!("expected order.amend");
            };
            let amend: serde_json::Value = serde_json::from_str(&t).unwrap();
            assert_eq!(amend["op"], "order.amend");
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "reqId": amend["reqId"],
                    "retCode": 0,
                    "retMsg": "OK",
                    "data": {"orderId": "8301", "orderLinkId": "timeout-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            // Keep socket open briefly so client hits amend confirmation timeout cleanly.
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        });

        client.ws_order = Some(
            BybitWsOrderClient::connect(
                format!("ws://{ws_addr}"),
                client.config.credentials.clone(),
                std::time::Duration::from_millis(500),
            )
            .await
            .unwrap(),
        );

        let err = client
            .modify_order(
                &OrderId("timeout-cid-1".to_string()),
                Some(Quantity::from_f64(0.5).unwrap()),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, HftError::Timeout(_)));

        // Cache entry MUST be invalidated, cache_epoch advanced, and pre-timeout snapshot blocked:
        let (_, epoch_after) = client.current_cache_fence();
        assert!(epoch_after > epoch_before);
        assert!(client
            .cached_open_order(&OrderId("timeout-cid-1".to_string()))
            .is_none());
        client.active_orders.lock().unwrap().upsert_snapshot_order(
            gen,
            epoch_before,
            initial_order,
        );
        assert!(client
            .cached_open_order(&OrderId("timeout-cid-1".to_string()))
            .is_none());

        // Subsequent modify_order(0.75) MUST query REST (seeing qty=0.5) and reject qty increase!
        let rejected = client
            .modify_order(
                &OrderId("timeout-cid-1".to_string()),
                Some(Quantity::from_f64(0.75).unwrap()),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            rejected,
            HftError::Risk(ref msg) if msg.contains("cannot increase quantity")
        ));

        ws_server.await.unwrap();
        let rest_requests = rest_server.await.unwrap();
        assert_eq!(rest_requests.len(), 1);
        assert!(rest_requests[0].starts_with("GET /v5/order/realtime"));
    }
}
#[test]
fn order_creation_timeouts_are_ambiguous_not_exchange_rejections() {
    for code in [10000, 10016, 170007, 170146] {
        assert!(matches!(
            classify_bybit_response_error("order create", code, "timeout"),
            HftError::Network(_)
        ));
    }
}
