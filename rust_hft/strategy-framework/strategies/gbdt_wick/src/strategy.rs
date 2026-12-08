use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use hft_core::{
    AssetClass, ComplianceContext, OrderId, OrderType, Price, ProductType, Quantity, Side, Symbol,
    TimeInForce, Timestamp, VenueId,
};
use hft_model_runtime::gbdt::LightGbmEnsembleV1;
use ports::{
    AccountView, ExecutionEvent, IntentSubmissionResult, MarketEvent, OrderIntent, Strategy,
    VenueScope,
};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use tracing::{error, warn};

use crate::config::GbdtWickConfig;
use crate::engine::{GbdtWickCore, WickAction};
use crate::ring_buffer::OhlcvBar;
use crate::state::StrategyBV2PersistedState;
use crate::GbdtWickError;

pub const DEFAULT_CLOCK_INTERVAL_MICROS: u64 = 500_000;

#[derive(Debug, Clone)]
pub struct GbdtWickStrategyConfig {
    pub name: String,
    pub core_config: GbdtWickConfig,
    pub ensemble: LightGbmEnsembleV1,
    pub target_venue: VenueId,
    pub clock_interval_micros: u64,
    pub state_path: Option<PathBuf>,
    pub init_timestamp_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackedOrderKind {
    EntryBid,
    TpSell,
    IocSell,
}

#[derive(Debug, Clone)]
struct SubmittedOrderMeta {
    client_order_id: String,
    sym_idx: usize,
    kind: TrackedOrderKind,
    reduce_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct IntentLookupKey {
    symbol: String,
    side_tag: u8,
    tif_tag: u8,
    price: Option<Decimal>,
    quantity: Decimal,
}

impl IntentLookupKey {
    fn from_intent(intent: &OrderIntent) -> Self {
        let side_tag = match intent.side {
            Side::Buy => 0,
            Side::Sell => 1,
        };
        let tif_tag = match intent.time_in_force {
            TimeInForce::GTC => 0,
            TimeInForce::IOC => 1,
            TimeInForce::FOK => 2,
            TimeInForce::PostOnly => 3,
        };
        Self {
            symbol: intent.symbol.as_str().to_string(),
            side_tag,
            tif_tag,
            price: intent.price.map(|p| p.0),
            quantity: intent.quantity.0,
        }
    }
}

struct PendingEmittedIntent {
    intent: OrderIntent,
    meta: SubmittedOrderMeta,
}

pub struct GbdtWickStrategy {
    name: String,
    target_venue: VenueId,
    clock_interval_micros: u64,
    core: GbdtWickCore,
    symbol_to_idx: HashMap<String, usize>,
    state_path: Option<PathBuf>,
    buffered_intents: VecDeque<PendingEmittedIntent>,
    current_batch_meta: HashMap<IntentLookupKey, SubmittedOrderMeta>,
    submitted_by_client: HashMap<String, SubmittedOrderMeta>,
    client_to_order_id: HashMap<String, OrderId>,
    order_to_meta: HashMap<OrderId, SubmittedOrderMeta>,
    completed_order_meta: HashMap<OrderId, SubmittedOrderMeta>,
    completed_order_ring: VecDeque<OrderId>,
    pending_cancels_by_client: HashSet<String>,
    pending_cancel_order_ids: Vec<OrderId>,
}

impl GbdtWickStrategy {
    pub fn new(config: GbdtWickStrategyConfig) -> Result<Self, GbdtWickError> {
        if config.name.trim().is_empty() {
            return Err(GbdtWickError::InvalidConfig(
                "strategy name cannot be empty".to_string(),
            ));
        }
        let ensemble = config
            .ensemble
            .prepare()
            .map_err(GbdtWickError::InvalidConfig)?;
        let persisted = match &config.state_path {
            Some(path) => StrategyBV2PersistedState::load_from_path(path)?,
            None => None,
        };
        let symbol_to_idx: HashMap<String, usize> = config
            .core_config
            .symbols
            .iter()
            .enumerate()
            .map(|(idx, sym)| (sym.clone(), idx))
            .collect();
        let core = GbdtWickCore::new(
            config.core_config,
            ensemble,
            config.init_timestamp_ms,
            persisted,
        )?;
        Ok(Self {
            name: config.name,
            target_venue: config.target_venue,
            clock_interval_micros: config
                .clock_interval_micros
                .max(100_000),
            core,
            symbol_to_idx,
            state_path: config.state_path,
            buffered_intents: VecDeque::new(),
            current_batch_meta: HashMap::new(),
            submitted_by_client: HashMap::new(),
            client_to_order_id: HashMap::new(),
            order_to_meta: HashMap::new(),
            completed_order_meta: HashMap::new(),
            completed_order_ring: VecDeque::new(),
            pending_cancels_by_client: HashSet::new(),
            pending_cancel_order_ids: Vec::new(),
        })
    }

    pub fn core(&self) -> &GbdtWickCore {
        &self.core
    }

    pub fn core_mut(&mut self) -> &mut GbdtWickCore {
        &mut self.core
    }

    fn flush_state_if_dirty(&mut self) {
        let Some(path) = self.state_path.clone() else {
            return;
        };
        if let Some(state) = self.core.take_state_if_dirty() {
            if let Err(err) = state.save_atomic(&path) {
                error!(
                    strategy = %self.name,
                    path = %path.display(),
                    error = %err,
                    "failed to atomically persist Strategy B v2 state"
                );
            }
        }
    }

    fn f64_to_price(val: f64) -> Option<Price> {
        if !val.is_finite() || val <= 0.0 {
            return None;
        }
        Decimal::from_f64(val)
            .filter(|d| *d > Decimal::ZERO)
            .map(|d| Price(d.normalize()))
    }

    fn f64_to_qty(val: f64) -> Option<Quantity> {
        if !val.is_finite() || val <= 0.0 {
            return None;
        }
        Decimal::from_f64(val)
            .filter(|d| *d > Decimal::ZERO)
            .map(|d| Quantity(d.normalize()))
    }

    fn queue_cancel_by_client_id(&mut self, client_order_id: String) {
        if let Some(order_id) = self.client_to_order_id.get(&client_order_id).cloned() {
            self.pending_cancel_order_ids.push(order_id);
        } else {
            self.pending_cancels_by_client.insert(client_order_id);
        }
    }

    fn translate_actions(
        &mut self,
        actions: Vec<WickAction>,
        out: &mut Vec<PendingEmittedIntent>,
    ) {
        for action in actions {
            match action {
                WickAction::PlacePostOnlyBid {
                    client_order_id,
                    symbol,
                    sym_idx,
                    price,
                    qty,
                    ..
                } => {
                    let (Some(price_dec), Some(qty_dec)) =
                        (Self::f64_to_price(price), Self::f64_to_qty(qty))
                    else {
                        continue;
                    };
                    let meta = SubmittedOrderMeta {
                        client_order_id: client_order_id.clone(),
                        sym_idx,
                        kind: TrackedOrderKind::EntryBid,
                        reduce_only: false,
                    };
                    self.submitted_by_client
                        .insert(client_order_id, meta.clone());
                    out.push(PendingEmittedIntent {
                        intent: OrderIntent {
                            symbol: Symbol::new(symbol),
                            asset_class: AssetClass::Crypto,
                            product_type: ProductType::Perp,
                            compliance_context: ComplianceContext::default(),
                            side: Side::Buy,
                            quantity: qty_dec,
                            order_type: OrderType::Limit,
                            price: Some(price_dec),
                            time_in_force: TimeInForce::PostOnly,
                            strategy_id: self.name.clone(),
                            target_venue: Some(self.target_venue),
                        },
                        meta,
                    });
                }
                WickAction::PlacePostOnlyTpSell {
                    client_order_id,
                    symbol,
                    sym_idx,
                    price,
                    qty,
                } => {
                    let (Some(price_dec), Some(qty_dec)) =
                        (Self::f64_to_price(price), Self::f64_to_qty(qty))
                    else {
                        continue;
                    };
                    let meta = SubmittedOrderMeta {
                        client_order_id: client_order_id.clone(),
                        sym_idx,
                        kind: TrackedOrderKind::TpSell,
                        reduce_only: true,
                    };
                    self.submitted_by_client
                        .insert(client_order_id, meta.clone());
                    out.push(PendingEmittedIntent {
                        intent: OrderIntent {
                            symbol: Symbol::new(symbol),
                            asset_class: AssetClass::Crypto,
                            product_type: ProductType::Perp,
                            compliance_context: ComplianceContext::default(),
                            side: Side::Sell,
                            quantity: qty_dec,
                            order_type: OrderType::Limit,
                            price: Some(price_dec),
                            time_in_force: TimeInForce::PostOnly,
                            strategy_id: self.name.clone(),
                            target_venue: Some(self.target_venue),
                        },
                        meta,
                    });
                }
                WickAction::PlaceLimitIocSell {
                    client_order_id,
                    symbol,
                    sym_idx,
                    price,
                    qty,
                    ..
                } => {
                    let (Some(price_dec), Some(qty_dec)) =
                        (Self::f64_to_price(price), Self::f64_to_qty(qty))
                    else {
                        continue;
                    };
                    let meta = SubmittedOrderMeta {
                        client_order_id: client_order_id.clone(),
                        sym_idx,
                        kind: TrackedOrderKind::IocSell,
                        reduce_only: true,
                    };
                    self.submitted_by_client
                        .insert(client_order_id, meta.clone());
                    out.push(PendingEmittedIntent {
                        intent: OrderIntent {
                            symbol: Symbol::new(symbol),
                            asset_class: AssetClass::Crypto,
                            product_type: ProductType::Perp,
                            compliance_context: ComplianceContext::default(),
                            side: Side::Sell,
                            quantity: qty_dec,
                            order_type: OrderType::Limit,
                            price: Some(price_dec),
                            time_in_force: TimeInForce::IOC,
                            strategy_id: self.name.clone(),
                            target_venue: Some(self.target_venue),
                        },
                        meta,
                    });
                }
                WickAction::CancelOrder {
                    client_order_id, ..
                } => {
                    self.queue_cancel_by_client_id(client_order_id);
                }
                WickAction::EmitExitEscalation {
                    symbol,
                    remaining_qty,
                    reason,
                    attempts,
                    ..
                } => {
                    error!(
                        strategy = %self.name,
                        %symbol,
                        remaining_qty,
                        ?reason,
                        attempts,
                        "Strategy B v2 IOC exit exhausted bounded retries; operator intervention required"
                    );
                }
                WickAction::WarnUnderAllocated {
                    symbol,
                    quantized_notional_usd,
                    slot_notional_usd,
                    ratio,
                    ..
                } => {
                    warn!(
                        strategy = %self.name,
                        %symbol,
                        quantized_notional_usd,
                        slot_notional_usd,
                        ratio,
                        "entry notional under-allocated after qtyStep quantization"
                    );
                }
            }
        }
    }

    fn finalize_batch(&mut self, mut batch: Vec<PendingEmittedIntent>) -> Vec<OrderIntent> {
        self.current_batch_meta.clear();
        let mut combined = Vec::with_capacity(self.buffered_intents.len() + batch.len());
        while let Some(item) = self.buffered_intents.pop_front() {
            combined.push(item);
        }
        combined.append(&mut batch);

        let mut intents = Vec::with_capacity(combined.len());
        for item in combined {
            let key = IntentLookupKey::from_intent(&item.intent);
            self.current_batch_meta.insert(key, item.meta);
            intents.push(item.intent);
        }
        self.flush_state_if_dirty();
        intents
    }
}

impl Strategy for GbdtWickStrategy {
    fn intent_is_reduce_only(&self, intent: &OrderIntent) -> bool {
        self.current_batch_meta
            .get(&IntentLookupKey::from_intent(intent))
            .is_some_and(|meta| meta.reduce_only)
    }

    fn intent_client_order_id(&self, intent: &OrderIntent) -> Option<String> {
        self.current_batch_meta
            .get(&IntentLookupKey::from_intent(intent))
            .map(|meta| meta.client_order_id.clone())
    }

    fn wants_delivery_feedback(&self) -> bool {
        true
    }

    fn drain_cancel_requests(&mut self) -> Vec<OrderId> {
        std::mem::take(&mut self.pending_cancel_order_ids)
    }

    fn clock_interval_micros(&self) -> Option<u64> {
        Some(self.clock_interval_micros)
    }

    fn on_market_event(&mut self, event: &MarketEvent, _account: &AccountView) -> Vec<OrderIntent> {
        let mut emitted = Vec::new();
        match event {
            MarketEvent::Bar(bar) => {
                if bar.interval_ms == 60_000 {
                    if let Some(&sym_idx) = self.symbol_to_idx.get(bar.symbol.as_str()) {
                        let open = bar.open.0.to_f64().unwrap_or(f64::NAN);
                        let high = bar.high.0.to_f64().unwrap_or(f64::NAN);
                        let low = bar.low.0.to_f64().unwrap_or(f64::NAN);
                        let close = bar.close.0.to_f64().unwrap_or(f64::NAN);
                        let turnover = bar
                            .quote_volume
                            .and_then(|q| q.to_f64())
                            .unwrap_or_else(|| bar.volume.0.to_f64().unwrap_or(0.0) * close);
                        let ohlcv = OhlcvBar {
                            bar_open_ms: (bar.open_time / 1000) as i64,
                            open,
                            high,
                            low,
                            close,
                            turnover,
                        };
                        match self.core.ring_mut().ingest_closed_bar(sym_idx, ohlcv) {
                            Ok(Some(committed_close_ms)) if self.core.ring().is_ready() => {
                                let now_ms = ((bar.close_time / 1000) as i64).max(committed_close_ms);
                                match self.core.on_minute_close(committed_close_ms, now_ms) {
                                    Ok(actions) => self.translate_actions(actions, &mut emitted),
                                    Err(err) => {
                                        error!(strategy = %self.name, error = %err, "on_minute_close failed");
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(err) => {
                                warn!(
                                    strategy = %self.name,
                                    symbol = %bar.symbol,
                                    error = %err,
                                    "ignored invalid 1m bar"
                                );
                            }
                        }
                    }
                }
            }
            MarketEvent::Quote(quote) => {
                if let Some(&sym_idx) = self.symbol_to_idx.get(quote.symbol.as_str()) {
                    let bid1 = quote.bid.price.0.to_f64().unwrap_or(f64::NAN);
                    let ask1 = quote.ask.price.0.to_f64().unwrap_or(f64::NAN);
                    self.core.on_quote(sym_idx, bid1, ask1);
                }
            }
            MarketEvent::Snapshot(snap) => {
                if let Some(&sym_idx) = self.symbol_to_idx.get(snap.symbol.as_str()) {
                    let bid1 = snap
                        .bids
                        .iter()
                        .filter(|l| l.quantity.0 > Decimal::ZERO)
                        .map(|l| l.price.0)
                        .max()
                        .and_then(|p| p.to_f64())
                        .unwrap_or(f64::NAN);
                    let ask1 = snap
                        .asks
                        .iter()
                        .filter(|l| l.quantity.0 > Decimal::ZERO)
                        .map(|l| l.price.0)
                        .min()
                        .and_then(|p| p.to_f64())
                        .unwrap_or(f64::NAN);
                    self.core.on_quote(sym_idx, bid1, ask1);
                }
            }
            MarketEvent::Update(upd) => {
                if let Some(&sym_idx) = self.symbol_to_idx.get(upd.symbol.as_str()) {
                    let bid1 = upd
                        .bids
                        .iter()
                        .filter(|l| l.quantity.0 > Decimal::ZERO)
                        .map(|l| l.price.0)
                        .max()
                        .and_then(|p| p.to_f64())
                        .unwrap_or(f64::NAN);
                    let ask1 = upd
                        .asks
                        .iter()
                        .filter(|l| l.quantity.0 > Decimal::ZERO)
                        .map(|l| l.price.0)
                        .min()
                        .and_then(|p| p.to_f64())
                        .unwrap_or(f64::NAN);
                    self.core.on_quote(sym_idx, bid1, ask1);
                }
            }
            MarketEvent::Trade(trade) => {
                if let Some(&sym_idx) = self.symbol_to_idx.get(trade.symbol.as_str()) {
                    let px = trade.price.0.to_f64().unwrap_or(f64::NAN);
                    let now_ms = (trade.timestamp / 1000) as i64;
                    let actions = self.core.on_trade(sym_idx, px, now_ms);
                    self.translate_actions(actions, &mut emitted);
                }
            }
            MarketEvent::Arbitrage(_) | MarketEvent::Disconnect { .. } => {}
        }
        self.finalize_batch(emitted)
    }

    fn on_clock(&mut self, timestamp: Timestamp, _account: &AccountView) -> Vec<OrderIntent> {
        let now_ms = (timestamp / 1000) as i64;
        let mut emitted = Vec::new();
        if let Some(committed_close_ms) = self.core.ring_mut().flush_if_grace_elapsed(now_ms) {
            if self.core.ring().is_ready() {
                match self.core.on_minute_close(committed_close_ms, now_ms) {
                    Ok(actions) => self.translate_actions(actions, &mut emitted),
                    Err(err) => {
                        error!(strategy = %self.name, error = %err, "on_minute_close (grace flush) failed");
                    }
                }
            }
        }
        let clock_actions = self.core.on_clock(now_ms);
        self.translate_actions(clock_actions, &mut emitted);
        self.finalize_batch(emitted)
    }

    fn on_execution_event(
        &mut self,
        _event: &ExecutionEvent,
        _account: &AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn observe_intent_submission(
        &mut self,
        intent: &OrderIntent,
        result: IntentSubmissionResult<'_>,
    ) {
        if matches!(result, IntentSubmissionResult::NotSubmitted) {
            if let Some(meta) = self
                .current_batch_meta
                .get(&IntentLookupKey::from_intent(intent))
                .cloned()
            {
                if meta.kind == TrackedOrderKind::EntryBid {
                    self.core
                        .on_entry_post_only_rejected(meta.sym_idx, &meta.client_order_id);
                }
                self.submitted_by_client.remove(&meta.client_order_id);
            }
        }
    }

    fn observe_unsent_intent_rejection(&mut self, client_order_id: &str) {
        if let Some(meta) = self.submitted_by_client.remove(client_order_id) {
            if meta.kind == TrackedOrderKind::EntryBid {
                self.core
                    .on_entry_post_only_rejected(meta.sym_idx, &meta.client_order_id);
            }
        }
    }

    fn observe_execution_state(&mut self, event: &ExecutionEvent, _account: &AccountView) {
        let mut deferred = Vec::new();
        match event {
            ExecutionEvent::OrderNew {
                order_id,
                client_order_id: Some(cid),
                ..
            } => {
                if let Some(meta) = self.submitted_by_client.get(cid).cloned() {
                    self.client_to_order_id
                        .insert(cid.clone(), order_id.clone());
                    self.order_to_meta.insert(order_id.clone(), meta);
                    if self.pending_cancels_by_client.remove(cid) {
                        self.pending_cancel_order_ids.push(order_id.clone());
                    }
                }
            }
            ExecutionEvent::Fill {
                order_id,
                price,
                quantity,
                timestamp,
                ..
            } => {
                // Engine's OMS can synthesize and recursively dispatch OrderCompleted
                // before the outer Fill callback reaches observe_execution_state.
                let Some(meta) = self
                    .order_to_meta
                    .get(order_id)
                    .or_else(|| self.completed_order_meta.get(order_id))
                    .cloned()
                else {
                    return;
                };
                let fill_px = price.0.to_f64().unwrap_or(f64::NAN);
                let fill_qty = quantity.0.to_f64().unwrap_or(f64::NAN);
                let now_ms = (*timestamp / 1000) as i64;
                match meta.kind {
                    TrackedOrderKind::EntryBid => {
                        match self.core.on_entry_fill(
                            meta.sym_idx,
                            &meta.client_order_id,
                            fill_px,
                            fill_qty,
                            now_ms,
                        ) {
                            Ok(actions) => self.translate_actions(actions, &mut deferred),
                            Err(err) => {
                                warn!(strategy = %self.name, error = %err, "entry fill handling failed");
                            }
                        }
                    }
                    TrackedOrderKind::TpSell => {
                        if let Err(err) = self.core.on_exit_fill(
                            meta.sym_idx,
                            &meta.client_order_id,
                            fill_px,
                            fill_qty,
                            true,
                            now_ms,
                        ) {
                            warn!(strategy = %self.name, error = %err, "TP exit fill handling failed");
                        }
                    }
                    TrackedOrderKind::IocSell => {
                        if let Err(err) = self.core.on_exit_fill(
                            meta.sym_idx,
                            &meta.client_order_id,
                            fill_px,
                            fill_qty,
                            false,
                            now_ms,
                        ) {
                            warn!(strategy = %self.name, error = %err, "IOC exit fill handling failed");
                        }
                    }
                }
            }
            ExecutionEvent::OrderReject {
                order_id,
                timestamp,
                ..
            } => {
                if let Some(meta) = self.order_to_meta.remove(order_id) {
                    self.client_to_order_id.remove(&meta.client_order_id);
                    self.submitted_by_client.remove(&meta.client_order_id);
                    self.pending_cancels_by_client.remove(&meta.client_order_id);
                    let now_ms = (*timestamp / 1000) as i64;
                    match meta.kind {
                        TrackedOrderKind::EntryBid => {
                            self.core
                                .on_entry_post_only_rejected(meta.sym_idx, &meta.client_order_id);
                        }
                        TrackedOrderKind::TpSell => {
                            let actions = self.core.on_tp_post_only_rejected(
                                meta.sym_idx,
                                &meta.client_order_id,
                                now_ms,
                            );
                            self.translate_actions(actions, &mut deferred);
                        }
                        TrackedOrderKind::IocSell => {}
                    }
                }
            }
            ExecutionEvent::OrderCanceled { order_id, .. } => {
                if let Some(meta) = self.order_to_meta.remove(order_id) {
                    self.client_to_order_id.remove(&meta.client_order_id);
                    self.submitted_by_client.remove(&meta.client_order_id);
                    self.pending_cancels_by_client.remove(&meta.client_order_id);
                }
            }
            ExecutionEvent::OrderCompleted { order_id, .. } => {
                if let Some(meta) = self.order_to_meta.remove(order_id) {
                    self.client_to_order_id.remove(&meta.client_order_id);
                    self.submitted_by_client.remove(&meta.client_order_id);
                    self.pending_cancels_by_client.remove(&meta.client_order_id);
                    self.completed_order_meta.insert(order_id.clone(), meta);
                    self.completed_order_ring.push_back(order_id.clone());
                    while self.completed_order_ring.len() > 256 {
                        if let Some(evicted) = self.completed_order_ring.pop_front() {
                            self.completed_order_meta.remove(&evicted);
                        }
                    }
                }
            }
            _ => {}
        }
        for item in deferred {
            self.buffered_intents.push_back(item);
        }
        self.flush_state_if_dirty();
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn venue_scope(&self) -> VenueScope {
        VenueScope::Single
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}
