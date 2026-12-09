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
use crate::ring_buffer::{OhlcvBar, MINUTE_MS};
use crate::state::StrategyBV2PersistedState;
use crate::GbdtWickError;

pub const DEFAULT_CLOCK_INTERVAL_MICROS: u64 = 500_000;
const WARMUP_LAG_THRESHOLD_MS: i64 = 120_000;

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

struct BatchIntentMeta {
    symbol: Symbol,
    side: Side,
    time_in_force: TimeInForce,
    price: Option<Price>,
    quantity: Quantity,
    meta: SubmittedOrderMeta,
}

impl BatchIntentMeta {
    #[inline]
    fn matches_intent(&self, intent: &OrderIntent) -> bool {
        self.side == intent.side
            && self.time_in_force == intent.time_in_force
            && self.price == intent.price
            && self.quantity == intent.quantity
            && self.symbol.as_str() == intent.symbol.as_str()
    }
}

/// 1-cache-line open-addressed symbol lookup table (64 slots for 36 symbols, zero external deps).
struct FastSymbolLookup {
    slots: [u8; 64],
    symbols: Vec<Symbol>,
}

impl FastSymbolLookup {
    #[inline]
    fn hash_str(s: &str) -> usize {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in s.as_bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        ((h ^ (h >> 32)) as usize) & 63
    }

    fn new(symbols: &[String]) -> Self {
        let mut slots = [0_u8; 64];
        let handles: Vec<Symbol> = symbols.iter().map(|s| Symbol::new(s.as_str())).collect();
        for (idx, sym) in handles.iter().enumerate() {
            let mut pos = Self::hash_str(sym.as_str());
            while slots[pos] != 0 {
                pos = (pos + 1) & 63;
            }
            slots[pos] = (idx + 1) as u8;
        }
        Self {
            slots,
            symbols: handles,
        }
    }

    #[inline]
    fn get(&self, key: &str) -> Option<usize> {
        let mut pos = Self::hash_str(key);
        loop {
            let entry = self.slots[pos];
            if entry == 0 {
                return None;
            }
            let idx = usize::from(entry - 1);
            if self.symbols[idx].as_str() == key {
                return Some(idx);
            }
            pos = (pos + 1) & 63;
        }
    }

    #[inline]
    fn symbol(&self, idx: usize) -> Symbol {
        self.symbols[idx].clone()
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
    symbol_lookup: FastSymbolLookup,
    state_path: Option<PathBuf>,
    buffered_intents: VecDeque<PendingEmittedIntent>,
    current_batch_meta: Vec<BatchIntentMeta>,
    submitted_by_client: HashMap<String, SubmittedOrderMeta>,
    client_to_order_id: HashMap<String, OrderId>,
    order_to_meta: HashMap<OrderId, SubmittedOrderMeta>,
    completed_order_meta: HashMap<OrderId, SubmittedOrderMeta>,
    completed_order_ring: VecDeque<OrderId>,
    pending_cancels_by_client: HashSet<String>,
    pending_cancel_order_ids: Vec<OrderId>,
    exact_open_qty: Vec<Decimal>,
    last_known_now_ms: i64,
    in_warmup: bool,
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
        let num_symbols = config.core_config.symbols.len();
        let symbol_lookup = FastSymbolLookup::new(&config.core_config.symbols);
        let core = GbdtWickCore::new(
            config.core_config,
            ensemble,
            config.init_timestamp_ms,
            persisted,
        )?;
        Ok(Self {
            name: config.name,
            target_venue: config.target_venue,
            clock_interval_micros: config.clock_interval_micros.max(100_000),
            core,
            symbol_lookup,
            state_path: config.state_path,
            buffered_intents: VecDeque::new(),
            current_batch_meta: Vec::with_capacity(36),
            submitted_by_client: HashMap::new(),
            client_to_order_id: HashMap::new(),
            order_to_meta: HashMap::new(),
            completed_order_meta: HashMap::new(),
            completed_order_ring: VecDeque::new(),
            pending_cancels_by_client: HashSet::new(),
            pending_cancel_order_ids: Vec::new(),
            exact_open_qty: vec![Decimal::ZERO; num_symbols],
            last_known_now_ms: config.init_timestamp_ms,
            in_warmup: false,
        })
    }

    pub fn is_in_warmup(&self) -> bool {
        self.in_warmup
    }

    fn advance_clock_ms(&mut self, ts_ms: i64) {
        if ts_ms > self.last_known_now_ms {
            self.last_known_now_ms = ts_ms;
        }
    }

    pub fn core(&self) -> &GbdtWickCore {
        &self.core
    }

    pub fn core_mut(&mut self) -> &mut GbdtWickCore {
        &mut self.core
    }

    pub fn exact_open_qty(&self, sym_idx: usize) -> Decimal {
        self.exact_open_qty
            .get(sym_idx)
            .copied()
            .unwrap_or(Decimal::ZERO)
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

    fn resolve_exit_qty(&self, sym_idx: usize, core_qty: f64) -> Option<Quantity> {
        let exact = self
            .exact_open_qty
            .get(sym_idx)
            .copied()
            .unwrap_or(Decimal::ZERO);
        if exact > Decimal::ZERO {
            let requested = Self::f64_to_qty(core_qty).map(|q| q.0);
            let snapped = match requested {
                // Keep deliberate partial-exit sizing capped by exact; snap full-position exits
                // (within floating-point noise or slightly above due to f64 drift) directly to exact.
                Some(req) if req < exact && (exact - req) > exact * Decimal::new(1, 9) => req,
                _ => exact,
            };
            Some(Quantity(snapped.normalize()))
        } else {
            Self::f64_to_qty(core_qty)
        }
    }

    fn queue_cancel_by_client_id(
        &mut self,
        client_order_id: String,
        out: &mut Vec<PendingEmittedIntent>,
    ) {
        if let Some(pos) = self
            .buffered_intents
            .iter()
            .position(|item| item.meta.client_order_id == client_order_id)
        {
            let removed = self.buffered_intents.remove(pos).expect("checked index");
            self.submitted_by_client
                .remove(&removed.meta.client_order_id);
            self.pending_cancels_by_client
                .remove(&removed.meta.client_order_id);
            let actions = self.core.on_order_canceled(
                removed.meta.sym_idx,
                &removed.meta.client_order_id,
                self.last_known_now_ms,
            );
            self.translate_actions(actions, out);
            return;
        }
        if let Some(pos) = out
            .iter()
            .position(|item| item.meta.client_order_id == client_order_id)
        {
            let removed = out.remove(pos);
            self.submitted_by_client
                .remove(&removed.meta.client_order_id);
            self.pending_cancels_by_client
                .remove(&removed.meta.client_order_id);
            let actions = self.core.on_order_canceled(
                removed.meta.sym_idx,
                &removed.meta.client_order_id,
                self.last_known_now_ms,
            );
            self.translate_actions(actions, out);
            return;
        }
        if let Some(order_id) = self.client_to_order_id.get(&client_order_id).cloned() {
            self.pending_cancel_order_ids.push(order_id);
        } else {
            self.pending_cancels_by_client.insert(client_order_id);
        }
    }

    fn translate_actions(&mut self, actions: Vec<WickAction>, out: &mut Vec<PendingEmittedIntent>) {
        for action in actions {
            match action {
                WickAction::PlacePostOnlyBid {
                    client_order_id,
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
                            symbol: self.symbol_lookup.symbol(sym_idx),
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
                    sym_idx,
                    price,
                    qty,
                    ..
                } => {
                    let (Some(price_dec), Some(qty_dec)) = (
                        Self::f64_to_price(price),
                        self.resolve_exit_qty(sym_idx, qty),
                    ) else {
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
                            symbol: self.symbol_lookup.symbol(sym_idx),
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
                    sym_idx,
                    price,
                    qty,
                    ..
                } => {
                    let (Some(price_dec), Some(qty_dec)) = (
                        Self::f64_to_price(price),
                        self.resolve_exit_qty(sym_idx, qty),
                    ) else {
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
                            symbol: self.symbol_lookup.symbol(sym_idx),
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
                    self.queue_cancel_by_client_id(client_order_id, out);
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

    #[inline]
    fn find_batch_meta(&self, intent: &OrderIntent) -> Option<&SubmittedOrderMeta> {
        self.current_batch_meta
            .iter()
            .rev()
            .find(|entry| entry.matches_intent(intent))
            .map(|entry| &entry.meta)
    }

    fn finalize_batch(&mut self, batch: Vec<PendingEmittedIntent>) -> Vec<OrderIntent> {
        self.current_batch_meta.clear();
        if self.buffered_intents.is_empty() && batch.is_empty() {
            self.flush_state_if_dirty();
            return Vec::new();
        }
        let total = self.buffered_intents.len() + batch.len();
        let mut intents = Vec::with_capacity(total);
        for item in self.buffered_intents.drain(..).chain(batch) {
            self.current_batch_meta.push(BatchIntentMeta {
                symbol: item.intent.symbol.clone(),
                side: item.intent.side,
                time_in_force: item.intent.time_in_force,
                price: item.intent.price,
                quantity: item.intent.quantity,
                meta: item.meta,
            });
            intents.push(item.intent);
        }
        self.flush_state_if_dirty();
        intents
    }
}

impl Strategy for GbdtWickStrategy {
    fn intent_is_reduce_only(&self, intent: &OrderIntent) -> bool {
        self.find_batch_meta(intent)
            .is_some_and(|meta| meta.reduce_only)
    }

    fn intent_client_order_id(&self, intent: &OrderIntent) -> Option<String> {
        self.find_batch_meta(intent)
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
                    if let Some(sym_idx) = self.symbol_lookup.get(bar.symbol.as_str()) {
                        let open = bar.open.0.to_f64().unwrap_or(f64::NAN);
                        let high = bar.high.0.to_f64().unwrap_or(f64::NAN);
                        let low = bar.low.0.to_f64().unwrap_or(f64::NAN);
                        let close = bar.close.0.to_f64().unwrap_or(f64::NAN);
                        let turnover = bar
                            .quote_volume
                            .and_then(|q| q.to_f64())
                            .unwrap_or_else(|| bar.volume.0.to_f64().unwrap_or(0.0) * close);
                        let bar_open_ms = (bar.open_time / 1000) as i64;
                        let bar_close_ms = (bar.close_time / 1000) as i64;
                        if let Some(recv) = bar.timestamps.local_receive {
                            self.advance_clock_ms((recv.as_micros() / 1_000) as i64);
                        }
                        let ohlcv = OhlcvBar {
                            bar_open_ms,
                            open,
                            high,
                            low,
                            close,
                            turnover,
                        };
                        let is_historical_warmup = bar.timestamps.local_receive.is_none()
                            || (self.last_known_now_ms > 0
                                && bar_close_ms
                                    < self
                                        .last_known_now_ms
                                        .saturating_sub(WARMUP_LAG_THRESHOLD_MS));
                        if is_historical_warmup {
                            let already_committed = self
                                .core
                                .ring()
                                .last_committed_close_ms()
                                .is_some_and(|last_close| bar_close_ms <= last_close);
                            if !already_committed {
                                self.in_warmup = true;
                                if let Err(err) =
                                    self.core.ring_mut().push_warmup_bar(sym_idx, ohlcv)
                                {
                                    warn!(
                                        strategy = %self.name,
                                        symbol = %bar.symbol,
                                        error = %err,
                                        "ignored invalid historical warmup 1m bar"
                                    );
                                }
                            }
                        } else {
                            if self.in_warmup || self.core.ring().warmup_buffered_minutes() > 0 {
                                let prev_open_ms = bar_open_ms - MINUTE_MS;
                                if prev_open_ms >= 0 && prev_open_ms.rem_euclid(MINUTE_MS) == 0 {
                                    if let Err(err) =
                                        self.core.ring_mut().finalize_warmup(prev_open_ms)
                                    {
                                        warn!(
                                            strategy = %self.name,
                                            error = %err,
                                            "failed to finalize warmup ring buffer before live bar"
                                        );
                                    }
                                }
                                self.in_warmup = false;
                            }
                            match self.core.ring_mut().ingest_closed_bar(sym_idx, ohlcv) {
                                Ok(Some(committed_close_ms)) if self.core.ring().is_ready() => {
                                    let now_ms = bar_close_ms
                                        .max(committed_close_ms)
                                        .max(self.last_known_now_ms);
                                    self.advance_clock_ms(now_ms);
                                    match self.core.on_minute_close(committed_close_ms, now_ms) {
                                        Ok(actions) => {
                                            self.translate_actions(actions, &mut emitted)
                                        }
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
            }
            MarketEvent::Quote(quote) => {
                if let Some(sym_idx) = self.symbol_lookup.get(quote.symbol.as_str()) {
                    let bid1 = quote.bid.price.0.to_f64().unwrap_or(f64::NAN);
                    let ask1 = quote.ask.price.0.to_f64().unwrap_or(f64::NAN);
                    self.core.on_quote(sym_idx, bid1, ask1);
                }
            }
            MarketEvent::Snapshot(snap) => {
                if let Some(sym_idx) = self.symbol_lookup.get(snap.symbol.as_str()) {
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
                if let Some(sym_idx) = self.symbol_lookup.get(upd.symbol.as_str()) {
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
                if let Some(sym_idx) = self.symbol_lookup.get(trade.symbol.as_str()) {
                    let px = trade.price.0.to_f64().unwrap_or(f64::NAN);
                    let now_ms = (trade.timestamp / 1000) as i64;
                    self.advance_clock_ms(now_ms);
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
        self.advance_clock_ms(now_ms);
        let mut emitted = Vec::new();
        if !self.in_warmup {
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
            if let Some(meta) = self.find_batch_meta(intent).cloned() {
                if self
                    .submitted_by_client
                    .remove(&meta.client_order_id)
                    .is_some()
                {
                    self.pending_cancels_by_client.remove(&meta.client_order_id);
                    let actions = self.core.on_order_rejected(
                        meta.sym_idx,
                        &meta.client_order_id,
                        self.last_known_now_ms,
                    );
                    let mut deferred = Vec::new();
                    self.translate_actions(actions, &mut deferred);
                    for item in deferred {
                        self.buffered_intents.push_back(item);
                    }
                    self.flush_state_if_dirty();
                }
            }
        }
    }

    fn observe_unsent_intent_rejection(&mut self, client_order_id: &str) {
        if let Some(meta) = self.submitted_by_client.remove(client_order_id) {
            self.pending_cancels_by_client.remove(&meta.client_order_id);
            let actions = self.core.on_order_rejected(
                meta.sym_idx,
                &meta.client_order_id,
                self.last_known_now_ms,
            );
            let mut deferred = Vec::new();
            self.translate_actions(actions, &mut deferred);
            for item in deferred {
                self.buffered_intents.push_back(item);
            }
            self.flush_state_if_dirty();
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
                self.advance_clock_ms(now_ms);
                match meta.kind {
                    TrackedOrderKind::EntryBid => {
                        match self.core.on_entry_fill(
                            meta.sym_idx,
                            &meta.client_order_id,
                            fill_px,
                            fill_qty,
                            now_ms,
                        ) {
                            Ok(actions) => {
                                if let Some(slot) = self.exact_open_qty.get_mut(meta.sym_idx) {
                                    *slot = (*slot + quantity.0).normalize();
                                    if let Some(exact_f64) = slot.to_f64() {
                                        self.core.sync_open_position_remaining_qty(
                                            meta.sym_idx,
                                            exact_f64,
                                        );
                                    }
                                }
                                self.translate_actions(actions, &mut deferred);
                            }
                            Err(err) => {
                                warn!(strategy = %self.name, error = %err, "entry fill handling failed");
                            }
                        }
                    }
                    TrackedOrderKind::TpSell | TrackedOrderKind::IocSell => {
                        let is_maker = matches!(meta.kind, TrackedOrderKind::TpSell);
                        let exact_before = self
                            .exact_open_qty
                            .get(meta.sym_idx)
                            .copied()
                            .unwrap_or(Decimal::ZERO);
                        let effective_fill_qty =
                            if exact_before > Decimal::ZERO && quantity.0 >= exact_before {
                                self.core
                                    .open_position_snapshot(meta.sym_idx)
                                    .map_or(fill_qty, |snap| snap.remaining_qty.max(fill_qty))
                            } else {
                                fill_qty
                            };
                        match self.core.on_exit_fill_with_actions(
                            meta.sym_idx,
                            &meta.client_order_id,
                            fill_px,
                            effective_fill_qty,
                            is_maker,
                            now_ms,
                        ) {
                            Ok((closed, actions)) => {
                                if let Some(slot) = self.exact_open_qty.get_mut(meta.sym_idx) {
                                    if closed.is_some() {
                                        *slot = Decimal::ZERO;
                                    } else {
                                        *slot = (*slot - quantity.0).max(Decimal::ZERO).normalize();
                                        if let Some(exact_f64) = slot.to_f64() {
                                            self.core.sync_open_position_remaining_qty(
                                                meta.sym_idx,
                                                exact_f64,
                                            );
                                        }
                                    }
                                }
                                self.translate_actions(actions, &mut deferred);
                            }
                            Err(err) => {
                                let label = if is_maker { "TP" } else { "IOC" };
                                warn!(strategy = %self.name, error = %err, "{label} exit fill handling failed");
                            }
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
                    self.advance_clock_ms(now_ms);
                    let actions =
                        self.core
                            .on_order_rejected(meta.sym_idx, &meta.client_order_id, now_ms);
                    self.translate_actions(actions, &mut deferred);
                }
            }
            ExecutionEvent::OrderCanceled {
                order_id,
                timestamp,
                ..
            } => {
                if let Some(meta) = self.order_to_meta.remove(order_id) {
                    self.client_to_order_id.remove(&meta.client_order_id);
                    self.submitted_by_client.remove(&meta.client_order_id);
                    self.pending_cancels_by_client.remove(&meta.client_order_id);
                    let now_ms = (*timestamp / 1000) as i64;
                    self.advance_clock_ms(now_ms);
                    let actions =
                        self.core
                            .on_order_canceled(meta.sym_idx, &meta.client_order_id, now_ms);
                    self.translate_actions(actions, &mut deferred);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{SymbolPrecision, ESTABLISHED_ALL_36, FEATURE_COUNT};
    use crate::ring_buffer::WARMUP_BARS_REQUIRED;
    use hft_model_runtime::gbdt::LIGHTGBM_ENSEMBLE_SCHEMA_V1;
    use ports::{AggregatedBar, BookLevel, TopOfBook};

    fn test_ensemble(leaf_logit: f64) -> LightGbmEnsembleV1 {
        let feature_names: Vec<String> = (0..FEATURE_COUNT).map(|i| format!("f{i}")).collect();
        let make_booster = |objective: &str, leaf: f64| {
            format!(
                "tree\nversion=v4\nnum_class=1\nnum_tree_per_iteration=1\nmax_feature_idx=50\nobjective={objective}\n\nTree=0\nnum_leaves=1\nnum_cat=0\nleaf_value={leaf}\nis_linear=0\nshrinkage=1\nend of trees\n"
            )
        };
        LightGbmEnsembleV1 {
            schema_version: LIGHTGBM_ENSEMBLE_SCHEMA_V1.to_string(),
            model_id: "strat_test".to_string(),
            model_sha256: "b".repeat(64),
            feature_names,
            lgbm_clf_std_model: make_booster("binary sigmoid:1", leaf_logit),
            lgbm_clf_et_model: make_booster("binary sigmoid:1", leaf_logit),
            lgbm_reg_huber_model: make_booster("huber", leaf_logit * 100.0),
            rolling_seed_scores: vec![0.50; 25],
        }
    }

    fn make_strategy(init_timestamp_ms: i64) -> GbdtWickStrategy {
        let precisions: Vec<SymbolPrecision> = ESTABLISHED_ALL_36
            .iter()
            .map(|sym| SymbolPrecision {
                symbol: (*sym).to_string(),
                tick_size: 0.01,
                qty_step: 0.01,
                min_order_qty: 0.01,
                min_notional_value: 5.0,
            })
            .collect();
        let core_config = GbdtWickConfig::strategy_b_v2_default(precisions, 1_000.0);
        GbdtWickStrategy::new(GbdtWickStrategyConfig {
            name: "strategy-b-v2".to_string(),
            core_config,
            ensemble: test_ensemble(2.0),
            target_venue: VenueId::BYBIT_LINEAR,
            clock_interval_micros: DEFAULT_CLOCK_INTERVAL_MICROS,
            state_path: None,
            init_timestamp_ms,
        })
        .expect("strategy")
    }

    fn make_bar(sym: &str, open_ms: i64, local_recv_ms: Option<i64>) -> MarketEvent {
        let open_us = (open_ms as u64) * 1000;
        let close_us = ((open_ms + MINUTE_MS) as u64) * 1000;
        MarketEvent::Bar(AggregatedBar {
            symbol: Symbol::new(sym),
            interval_ms: 60_000,
            open_time: open_us,
            close_time: close_us,
            open: Price(Decimal::from(100)),
            high: Price(Decimal::new(1005, 1)),
            low: Price(Decimal::new(995, 1)),
            close: Price(Decimal::from(100)),
            volume: Quantity(Decimal::from(100)),
            quote_volume: Some(Decimal::from(10_000)),
            trade_count: 0,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(close_us)),
                exchange_trade: None,
                local_receive: local_recv_ms
                    .map(|ms| hft_core::LocalReceiveTimestamp::new((ms as u64) * 1000)),
            },
        })
    }

    fn make_quote(sym: &str, bid: Decimal, ask: Decimal, ts_ms: i64) -> MarketEvent {
        let ts_us = (ts_ms as u64) * 1000;
        MarketEvent::Quote(TopOfBook {
            symbol: Symbol::new(sym),
            timestamp: ts_us,
            bid: BookLevel {
                price: Price(bid),
                quantity: Quantity(Decimal::from(100)),
            },
            ask: BookLevel {
                price: Price(ask),
                quantity: Quantity(Decimal::from(100)),
            },
            sequence: 1,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
        })
    }

    #[test]
    fn historical_warmup_bars_survive_500ms_on_clock_without_corruption_or_premature_orders() {
        let wall_now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(wall_now_ms);
        let account = AccountView::default();

        // Feed live quotes up front (as could happen if WS quotes arrive during warmup drain).
        for sym in ESTABLISHED_ALL_36 {
            let intents = strat.on_market_event(
                &make_quote(
                    sym,
                    Decimal::new(9995, 2),
                    Decimal::new(10005, 2),
                    wall_now_ms,
                ),
                &account,
            );
            assert!(intents.is_empty());
        }

        // Stream 1500 historical REST warmup bars (`local_receive = None`, up to 25h old),
        // interleaving 500ms wall-clock `on_clock` ticks mid-minute (simulating 54,000-bar drain).
        let total_warmup = 1500usize;
        let first_open_ms = wall_now_ms - (total_warmup as i64) * MINUTE_MS;
        let mut clock_ms = wall_now_ms;
        for step in 0..total_warmup {
            let open_ms = first_open_ms + (step as i64) * MINUTE_MS;
            for (sym_i, sym) in ESTABLISHED_ALL_36.iter().enumerate() {
                let intents = strat.on_market_event(&make_bar(sym, open_ms, None), &account);
                assert!(
                    intents.is_empty(),
                    "historical warmup bar must never emit premature orders"
                );
                // Interleave 500ms on_clock right in the middle of minute 0, minute 100, minute 1499!
                if sym_i == 17 && (step == 0 || step == 100 || step == 1499) {
                    clock_ms += 500;
                    let clock_intents = strat.on_clock((clock_ms as u64) * 1000, &account);
                    assert!(
                        clock_intents.is_empty(),
                        "on_clock during historical warmup must not flush or emit stale orders"
                    );
                }
            }
        }
        assert!(strat.is_in_warmup());
        assert_eq!(strat.core().ring().min_len(), total_warmup);
        // Verify ZERO bars were forward-filled with turnover == 0.0!
        for s in 0..ESTABLISHED_ALL_36.len() {
            let slice = strat.core().ring().ring_slice(s).unwrap();
            assert!(
                slice.iter().all(|b| b.turnover > 0.0),
                "symbol {s} had corrupted zero-turnover forward-filled bar during warmup"
            );
        }

        // First live WS bar arrives at wall_now_ms -> cleanly exits warmup and arms all 36 bids!
        let live_open_ms = wall_now_ms;
        let live_recv_ms = wall_now_ms + MINUTE_MS + 100;
        let mut emitted = Vec::new();
        for sym in ESTABLISHED_ALL_36 {
            emitted.extend(
                strat.on_market_event(&make_bar(sym, live_open_ms, Some(live_recv_ms)), &account),
            );
        }
        assert!(!strat.is_in_warmup());
        assert_eq!(
            emitted.len(),
            36,
            "first live minute after warmup must arm all 36 bids"
        );
    }

    #[test]
    fn unsent_tp_rejection_rearms_and_tp_cancel_gates_sl_ioc_exit() {
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(now_ms);
        let account = AccountView::default();

        // Seed 1444 warmup bars + quotes + 1445th live bar to arm bids.
        let first_open_ms = now_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
        for step in 0..(WARMUP_BARS_REQUIRED - 1) {
            let open_ms = first_open_ms + (step as i64) * MINUTE_MS;
            for sym in ESTABLISHED_ALL_36 {
                strat.on_market_event(&make_bar(sym, open_ms, None), &account);
            }
        }
        for sym in ESTABLISHED_ALL_36 {
            strat.on_market_event(
                &make_quote(sym, Decimal::new(9995, 2), Decimal::new(10005, 2), now_ms),
                &account,
            );
        }
        let live_open_ms = first_open_ms + ((WARMUP_BARS_REQUIRED - 1) as i64) * MINUTE_MS;
        let mut armed = Vec::new();
        for sym in ESTABLISHED_ALL_36 {
            armed.extend(
                strat.on_market_event(&make_bar(sym, live_open_ms, Some(now_ms + 100)), &account),
            );
        }
        let btc_bid = armed
            .iter()
            .find(|i| i.symbol == Symbol::new("BTCUSDT"))
            .expect("BTC bid")
            .clone();
        let btc_cid = strat.intent_client_order_id(&btc_bid).expect("cid");
        let bid_oid = OrderId("sim-bid-1".to_string());

        // Deliver OrderNew + partial Fill clip 1 (1.0) -> buffers TP #1.
        strat.observe_execution_state(
            &ExecutionEvent::OrderNew {
                order_id: bid_oid.clone(),
                client_order_id: Some(btc_cid),
                account_id: None,
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: btc_bid.quantity,
                requested_price: btc_bid.price,
                arrival_price: btc_bid.price,
                timestamp: ((now_ms + 1_000) as u64) * 1000,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "strategy-b-v2".to_string(),
            },
            &account,
        );
        strat.observe_execution_state(
            &ExecutionEvent::Fill {
                order_id: bid_oid.clone(),
                price: Price(Decimal::from(98)),
                quantity: Quantity(Decimal::ONE),
                timestamp: ((now_ms + 2_000) as u64) * 1000,
                fill_id: "clip-1".to_string(),
            },
            &account,
        );
        let tp1_batch = strat.on_clock(((now_ms + 2_100) as u64) * 1000, &account);
        assert_eq!(tp1_batch.len(), 1);
        assert!(strat.intent_is_reduce_only(&tp1_batch[0]));
        assert_eq!(tp1_batch[0].quantity.0, Decimal::ONE);

        // Simulate NotSubmitted rejection on TP #1 -> observe_intent_submission MUST forward to
        // core.on_order_rejected and re-arm TP #2!
        strat.observe_intent_submission(&tp1_batch[0], IntentSubmissionResult::NotSubmitted);
        let tp2_batch = strat.on_clock(((now_ms + 2_200) as u64) * 1000, &account);
        assert_eq!(
            tp2_batch.len(),
            1,
            "rejected TP must be re-armed via on_order_rejected"
        );
        let tp2_cid = strat
            .intent_client_order_id(&tp2_batch[0])
            .expect("tp2 cid");
        let tp2_oid = OrderId("sim-tp-2".to_string());
        strat.observe_execution_state(
            &ExecutionEvent::OrderNew {
                order_id: tp2_oid.clone(),
                client_order_id: Some(tp2_cid),
                account_id: None,
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Sell,
                quantity: tp2_batch[0].quantity,
                requested_price: tp2_batch[0].price,
                arrival_price: tp2_batch[0].price,
                timestamp: ((now_ms + 2_300) as u64) * 1000,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "strategy-b-v2".to_string(),
            },
            &account,
        );

        // Trigger -800 bps SL via waterfall trade at 90.0: must FIRST cancel TP #2 and NOT emit
        // IOC SELL yet (TP-cancel-gated)!
        let sl_trade = MarketEvent::Trade(ports::Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: ((now_ms + 3_000) as u64) * 1000,
            price: Price(Decimal::from(90)),
            quantity: Quantity(Decimal::ONE),
            side: Side::Sell,
            trade_id: "sl-drop".to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
            aggregate: None,
        });
        let immediate = strat.on_market_event(&sl_trade, &account);
        assert!(
            immediate.is_empty(),
            "SL must gate IOC SELL until resting TP cancel is confirmed"
        );
        let cancels = strat.drain_cancel_requests();
        assert_eq!(cancels, vec![bid_oid.clone(), tp2_oid.clone()]);

        // Confirm OrderCanceled(tp2_oid) -> releases the gated SL Limit IOC SELL!
        strat.observe_execution_state(
            &ExecutionEvent::OrderCanceled {
                order_id: tp2_oid,
                timestamp: ((now_ms + 3_250) as u64) * 1000,
            },
            &account,
        );
        let ioc_batch = strat.on_clock(((now_ms + 3_300) as u64) * 1000, &account);
        assert_eq!(ioc_batch.len(), 1);
        assert_eq!(ioc_batch[0].side, Side::Sell);
        assert_eq!(ioc_batch[0].time_in_force, TimeInForce::IOC);
        assert!(strat.intent_is_reduce_only(&ioc_batch[0]));
    }

    fn arm_btc_bid(strat: &mut GbdtWickStrategy, now_ms: i64) -> (OrderIntent, String, OrderId) {
        let account = AccountView::default();
        let first_open_ms = now_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
        for step in 0..(WARMUP_BARS_REQUIRED - 1) {
            let open_ms = first_open_ms + (step as i64) * MINUTE_MS;
            for sym in ESTABLISHED_ALL_36 {
                strat.on_market_event(&make_bar(sym, open_ms, None), &account);
            }
        }
        for sym in ESTABLISHED_ALL_36 {
            strat.on_market_event(
                &make_quote(sym, Decimal::new(9995, 2), Decimal::new(10005, 2), now_ms),
                &account,
            );
        }
        let live_open_ms = first_open_ms + ((WARMUP_BARS_REQUIRED - 1) as i64) * MINUTE_MS;
        let mut armed = Vec::new();
        for sym in ESTABLISHED_ALL_36 {
            armed.extend(
                strat.on_market_event(&make_bar(sym, live_open_ms, Some(now_ms + 100)), &account),
            );
        }
        let btc_bid = armed
            .iter()
            .find(|i| i.symbol == Symbol::new("BTCUSDT"))
            .expect("BTC bid")
            .clone();
        let btc_cid = strat.intent_client_order_id(&btc_bid).expect("cid");
        let bid_oid = OrderId("sim-btc-bid".to_string());
        strat.observe_execution_state(
            &ExecutionEvent::OrderNew {
                order_id: bid_oid.clone(),
                client_order_id: Some(btc_cid.clone()),
                account_id: None,
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: btc_bid.quantity,
                requested_price: btc_bid.price,
                arrival_price: btc_bid.price,
                timestamp: ((now_ms + 500) as u64) * 1000,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "strategy-b-v2".to_string(),
            },
            &account,
        );
        (btc_bid, btc_cid, bid_oid)
    }

    #[test]
    fn multi_clip_decimal_precision_prevents_ieee754_reduce_only_drift_and_phantom_dust() {
        // Confirm IEEE-754 hazard exists in Decimal -> f64 arithmetic.
        let f_01 = Decimal::new(1, 1).to_f64().unwrap();
        let f_02 = Decimal::new(2, 1).to_f64().unwrap();
        let f_03 = Decimal::new(3, 1).to_f64().unwrap();
        assert!(f_01 + f_02 > f_03);
        assert!(f_03 - f_01 < f_02);

        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(now_ms);
        let account = AccountView::default();
        let (_btc_bid, _btc_cid, bid_oid) = arm_btc_bid(&mut strat, now_ms);

        // Clip 1: 0.1 -> flush TP1
        strat.observe_execution_state(
            &ExecutionEvent::Fill {
                order_id: bid_oid.clone(),
                price: Price(Decimal::from(98)),
                quantity: Quantity(Decimal::new(1, 1)),
                timestamp: ((now_ms + 1_000) as u64) * 1000,
                fill_id: "clip-0.1".to_string(),
            },
            &account,
        );
        assert_eq!(strat.exact_open_qty(0), Decimal::new(1, 1));
        let tp1_batch = strat.on_clock(((now_ms + 1_100) as u64) * 1000, &account);
        assert_eq!(tp1_batch.len(), 1);
        assert_eq!(tp1_batch[0].quantity.0, Decimal::new(1, 1));
        let tp1_cid = strat
            .intent_client_order_id(&tp1_batch[0])
            .expect("tp1 cid");
        let tp1_oid = OrderId("sim-tp-1".to_string());
        strat.observe_execution_state(
            &ExecutionEvent::OrderNew {
                order_id: tp1_oid.clone(),
                client_order_id: Some(tp1_cid),
                account_id: None,
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Sell,
                quantity: tp1_batch[0].quantity,
                requested_price: tp1_batch[0].price,
                arrival_price: tp1_batch[0].price,
                timestamp: ((now_ms + 1_150) as u64) * 1000,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "strategy-b-v2".to_string(),
            },
            &account,
        );

        // Clip 2: 0.2 -> cumulative position is exact Decimal(0.3), cancels TP1 -> TP2 MUST be exact 0.3!
        strat.observe_execution_state(
            &ExecutionEvent::Fill {
                order_id: bid_oid.clone(),
                price: Price(Decimal::from(98)),
                quantity: Quantity(Decimal::new(2, 1)),
                timestamp: ((now_ms + 1_300) as u64) * 1000,
                fill_id: "clip-0.2".to_string(),
            },
            &account,
        );
        assert_eq!(strat.exact_open_qty(0), Decimal::new(3, 1));
        assert_eq!(strat.drain_cancel_requests(), vec![tp1_oid.clone()]);
        strat.observe_execution_state(
            &ExecutionEvent::OrderCanceled {
                order_id: tp1_oid,
                timestamp: ((now_ms + 1_550) as u64) * 1000,
            },
            &account,
        );
        let tp2_batch = strat.on_clock(((now_ms + 1_600) as u64) * 1000, &account);
        assert_eq!(tp2_batch.len(), 1);
        assert_eq!(
            tp2_batch[0].quantity.0,
            Decimal::new(3, 1),
            "TP2 must equal exact Decimal(0.3), never 0.30000000000000004"
        );
        assert!(tp2_batch[0].quantity.0 <= Decimal::new(3, 1));
        let tp2_cid = strat
            .intent_client_order_id(&tp2_batch[0])
            .expect("tp2 cid");
        let tp2_oid = OrderId("sim-tp-2".to_string());
        strat.observe_execution_state(
            &ExecutionEvent::OrderNew {
                order_id: tp2_oid.clone(),
                client_order_id: Some(tp2_cid),
                account_id: None,
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Sell,
                quantity: tp2_batch[0].quantity,
                requested_price: tp2_batch[0].price,
                arrival_price: tp2_batch[0].price,
                timestamp: ((now_ms + 1_650) as u64) * 1000,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "strategy-b-v2".to_string(),
            },
            &account,
        );

        // Partial TP2 fill of 0.1 -> exact remaining position is Decimal(0.2) (never 0.19999999999999998!).
        strat.observe_execution_state(
            &ExecutionEvent::Fill {
                order_id: tp2_oid.clone(),
                price: Price(Decimal::from(100)),
                quantity: Quantity(Decimal::new(1, 1)),
                timestamp: ((now_ms + 2_000) as u64) * 1000,
                fill_id: "tp2-part-0.1".to_string(),
            },
            &account,
        );
        assert_eq!(strat.exact_open_qty(0), Decimal::new(2, 1));

        // Trigger SL -> cancels resting entry bid & TP2 -> SL IOC MUST be exact Decimal(0.2)!
        let sl_trade = MarketEvent::Trade(ports::Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: ((now_ms + 2_500) as u64) * 1000,
            price: Price(Decimal::from(90)),
            quantity: Quantity(Decimal::ONE),
            side: Side::Sell,
            trade_id: "sl-drop".to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
            aggregate: None,
        });
        assert!(strat.on_market_event(&sl_trade, &account).is_empty());
        assert_eq!(
            strat.drain_cancel_requests(),
            vec![bid_oid, tp2_oid.clone()]
        );
        strat.observe_execution_state(
            &ExecutionEvent::OrderCanceled {
                order_id: tp2_oid,
                timestamp: ((now_ms + 2_750) as u64) * 1000,
            },
            &account,
        );
        let ioc_batch = strat.on_clock(((now_ms + 2_800) as u64) * 1000, &account);
        assert_eq!(ioc_batch.len(), 1);
        assert_eq!(ioc_batch[0].time_in_force, TimeInForce::IOC);
        assert_eq!(
            ioc_batch[0].quantity.0,
            Decimal::new(2, 1),
            "SL IOC must equal exact Decimal(0.2) leaving zero phantom residual"
        );
        let ioc_cid = strat
            .intent_client_order_id(&ioc_batch[0])
            .expect("ioc cid");
        let ioc_oid = OrderId("sim-ioc-1".to_string());
        strat.observe_execution_state(
            &ExecutionEvent::OrderNew {
                order_id: ioc_oid.clone(),
                client_order_id: Some(ioc_cid),
                account_id: None,
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Sell,
                quantity: ioc_batch[0].quantity,
                requested_price: ioc_batch[0].price,
                arrival_price: ioc_batch[0].price,
                timestamp: ((now_ms + 2_850) as u64) * 1000,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "strategy-b-v2".to_string(),
            },
            &account,
        );
        strat.observe_execution_state(
            &ExecutionEvent::Fill {
                order_id: ioc_oid,
                price: Price(Decimal::from(90)),
                quantity: Quantity(Decimal::new(2, 1)),
                timestamp: ((now_ms + 3_000) as u64) * 1000,
                fill_id: "ioc-fill-0.2".to_string(),
            },
            &account,
        );
        assert_eq!(strat.exact_open_qty(0), Decimal::ZERO);
        assert_eq!(strat.core().open_position_count(), 0);
    }

    #[test]
    fn rapid_clip1_and_clip2_in_same_drain_batch_drops_unsent_tp1_locally() {
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(now_ms);
        let account = AccountView::default();
        let (_btc_bid, _btc_cid, bid_oid) = arm_btc_bid(&mut strat, now_ms);

        // Clip 1 (0.1) and Clip 2 (0.2) both arrive before any market/clock tick drains buffered_intents.
        strat.observe_execution_state(
            &ExecutionEvent::Fill {
                order_id: bid_oid.clone(),
                price: Price(Decimal::from(98)),
                quantity: Quantity(Decimal::new(1, 1)),
                timestamp: ((now_ms + 1_000) as u64) * 1000,
                fill_id: "rapid-clip-1".to_string(),
            },
            &account,
        );
        strat.observe_execution_state(
            &ExecutionEvent::Fill {
                order_id: bid_oid,
                price: Price(Decimal::from(98)),
                quantity: Quantity(Decimal::new(2, 1)),
                timestamp: ((now_ms + 1_010) as u64) * 1000,
                fill_id: "rapid-clip-2".to_string(),
            },
            &account,
        );

        // Unsent TP1 must be dropped locally with ZERO venue cancel requests queued!
        assert!(strat.drain_cancel_requests().is_empty());

        // Next clock tick emits ONLY replacement TP2 for exact cumulative 0.3!
        let batch = strat.on_clock(((now_ms + 1_100) as u64) * 1000, &account);
        assert_eq!(batch.len(), 1, "stale unsent TP1 must never be submitted");
        assert_eq!(batch[0].side, Side::Sell);
        assert_eq!(batch[0].time_in_force, TimeInForce::PostOnly);
        assert_eq!(batch[0].quantity.0, Decimal::new(3, 1));
    }

    #[test]
    fn tp_close_on_partial_entry_queues_cancel_for_resting_entry_bid() {
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(now_ms);
        let account = AccountView::default();
        let (_btc_bid, _btc_cid, bid_oid) = arm_btc_bid(&mut strat, now_ms);

        // Partial entry fill (0.3 out of ~2.55) -> TP1 for 0.3
        strat.observe_execution_state(
            &ExecutionEvent::Fill {
                order_id: bid_oid.clone(),
                price: Price(Decimal::from(98)),
                quantity: Quantity(Decimal::new(3, 1)),
                timestamp: ((now_ms + 1_000) as u64) * 1000,
                fill_id: "partial-entry-0.3".to_string(),
            },
            &account,
        );
        let tp_batch = strat.on_clock(((now_ms + 1_100) as u64) * 1000, &account);
        assert_eq!(tp_batch.len(), 1);
        let tp_cid = strat.intent_client_order_id(&tp_batch[0]).expect("tp cid");
        let tp_oid = OrderId("sim-tp-close".to_string());
        strat.observe_execution_state(
            &ExecutionEvent::OrderNew {
                order_id: tp_oid.clone(),
                client_order_id: Some(tp_cid),
                account_id: None,
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Sell,
                quantity: tp_batch[0].quantity,
                requested_price: tp_batch[0].price,
                arrival_price: tp_batch[0].price,
                timestamp: ((now_ms + 1_150) as u64) * 1000,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "strategy-b-v2".to_string(),
            },
            &account,
        );

        // Full TP fill closes the 0.3 position -> MUST queue cancel for resting entry bid_oid!
        strat.observe_execution_state(
            &ExecutionEvent::Fill {
                order_id: tp_oid,
                price: Price(Decimal::from(100)),
                quantity: Quantity(Decimal::new(3, 1)),
                timestamp: ((now_ms + 1_500) as u64) * 1000,
                fill_id: "tp-full-0.3".to_string(),
            },
            &account,
        );
        assert_eq!(strat.exact_open_qty(0), Decimal::ZERO);
        assert_eq!(strat.core().open_position_count(), 0);
        assert_eq!(strat.drain_cancel_requests(), vec![bid_oid]);
    }
}
