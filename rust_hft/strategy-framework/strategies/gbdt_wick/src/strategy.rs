use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use hft_core::{
    AssetClass, ComplianceContext, OrderId, OrderType, Price, ProductType, Quantity, Side, Symbol,
    TimeInForce, Timestamp, VenueId,
};
use hft_model_runtime::gbdt::LightGbmEnsembleV1;
use ports::{
    AccountView, ExecutionEvent, IntentSubmissionResult, LedgerReadView, MarketEvent, OrderIntent,
    Strategy, StrategyContext, VenueScope,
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

impl TrackedOrderKind {
    #[inline]
    const fn is_reduce_only(self) -> bool {
        !matches!(self, Self::EntryBid)
    }

    #[inline]
    const fn from_order_terms(side: Side, tif: TimeInForce) -> Option<Self> {
        match (side, tif) {
            (Side::Buy, _) => Some(Self::EntryBid),
            (Side::Sell, TimeInForce::PostOnly) => Some(Self::TpSell),
            (Side::Sell, TimeInForce::IOC) => Some(Self::IocSell),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct SubmittedOrderMeta {
    client_order_id: String,
    sym_idx: usize,
    kind: TrackedOrderKind,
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

    #[inline]
    fn symbol_ref(&self, idx: usize) -> &Symbol {
        &self.symbols[idx]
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
    /// Strategy-private order classification `(sym_idx, EntryBid|TpSell|IocSell)` keyed by
    /// `client_order_id` (~36 active orders max). Authoritative order IDs, order metadata,
    /// terminal retention, and exact `Decimal` positions live exclusively in `AccountLedger`.
    strategy_order_kind: HashMap<String, (usize, TrackedOrderKind)>,
    /// Strategy-local pre-ack cancel intents requested before the venue binds an `OrderId`.
    pending_cancels_by_client: HashSet<String>,
    pending_cancel_order_ids: Vec<OrderId>,
    /// Optional non-negative account-vs-strategy equity reserve captured on first non-zero
    /// ledger observation so sub-allocated strategy budgets and persisted drawdown restarts
    /// track canonical ledger PnL deltas without distorting per-slot sizing.
    ledger_equity_reserve: Option<Decimal>,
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
            strategy_order_kind: HashMap::new(),
            pending_cancels_by_client: HashSet::new(),
            pending_cancel_order_ids: Vec::new(),
            ledger_equity_reserve: None,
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

    #[cfg(test)]
    fn tracked_order_kind_len(&self) -> usize {
        self.strategy_order_kind.len()
    }

    #[inline]
    fn capture_ledger_equity_baseline(&mut self, ledger: &dyn LedgerReadView) {
        if self.ledger_equity_reserve.is_none() {
            let eq = ledger.equity();
            if eq > Decimal::ZERO {
                let core_eq = Decimal::from_f64(self.core.equity_usd()).unwrap_or(Decimal::ZERO);
                self.ledger_equity_reserve = Some((eq - core_eq).max(Decimal::ZERO));
            }
        }
    }

    fn sync_equity_from_ledger(
        &mut self,
        ledger: &dyn LedgerReadView,
        now_ms: i64,
        is_reconciliation: bool,
    ) {
        if is_reconciliation {
            let eq = ledger.equity();
            if eq > Decimal::ZERO {
                let reserve = *self.ledger_equity_reserve.get_or_insert(Decimal::ZERO);
                let adjusted = eq - reserve;
                if adjusted > Decimal::ZERO {
                    if let Some(eq_f64) = adjusted.to_f64() {
                        self.core.sync_equity_usd(eq_f64, now_ms);
                    }
                }
            }
            return;
        }
        self.capture_ledger_equity_baseline(ledger);
        if let Some(reserve) = self.ledger_equity_reserve {
            let adjusted = ledger.equity() - reserve;
            if adjusted > Decimal::ZERO {
                if let Some(eq_f64) = adjusted.to_f64() {
                    self.core.sync_equity_usd(eq_f64, now_ms);
                }
            }
        }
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

    fn resolve_exit_qty(
        &self,
        sym_idx: usize,
        core_qty: f64,
        ledger: Option<&dyn LedgerReadView>,
        account: Option<&AccountView>,
    ) -> Option<Quantity> {
        let sym = self.symbol_lookup.symbol_ref(sym_idx);
        let exact = match ledger {
            Some(view) => view.position_qty(sym),
            None => account
                .and_then(|acct| acct.positions.get(sym))
                .map_or(Decimal::ZERO, |pos| pos.quantity.0),
        };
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
        ledger: Option<&dyn LedgerReadView>,
        account: Option<&AccountView>,
    ) {
        if let Some(pos) = self
            .buffered_intents
            .iter()
            .position(|item| item.meta.client_order_id == client_order_id)
        {
            let removed = self.buffered_intents.remove(pos).expect("checked index");
            self.strategy_order_kind
                .remove(&removed.meta.client_order_id);
            self.pending_cancels_by_client
                .remove(&removed.meta.client_order_id);
            let actions = self.core.on_order_canceled(
                removed.meta.sym_idx,
                &removed.meta.client_order_id,
                self.last_known_now_ms,
            );
            self.translate_actions(actions, out, ledger, account);
            return;
        }
        if let Some(pos) = out
            .iter()
            .position(|item| item.meta.client_order_id == client_order_id)
        {
            let removed = out.remove(pos);
            self.strategy_order_kind
                .remove(&removed.meta.client_order_id);
            self.pending_cancels_by_client
                .remove(&removed.meta.client_order_id);
            let actions = self.core.on_order_canceled(
                removed.meta.sym_idx,
                &removed.meta.client_order_id,
                self.last_known_now_ms,
            );
            self.translate_actions(actions, out, ledger, account);
            return;
        }
        if let Some(order_id) = ledger.and_then(|view| view.order_id_for_client(&client_order_id)) {
            let still_open = ledger
                .and_then(|view| view.order_info_by_id(order_id))
                .is_none_or(|info| info.is_open);
            if still_open {
                self.pending_cancel_order_ids.push(order_id.clone());
            }
        } else {
            self.pending_cancels_by_client.insert(client_order_id);
        }
    }

    fn translate_actions(
        &mut self,
        actions: Vec<WickAction>,
        out: &mut Vec<PendingEmittedIntent>,
        ledger: Option<&dyn LedgerReadView>,
        account: Option<&AccountView>,
    ) {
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
                    };
                    self.strategy_order_kind
                        .insert(client_order_id, (sym_idx, TrackedOrderKind::EntryBid));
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
                        self.resolve_exit_qty(sym_idx, qty, ledger, account),
                    ) else {
                        continue;
                    };
                    let meta = SubmittedOrderMeta {
                        client_order_id: client_order_id.clone(),
                        sym_idx,
                        kind: TrackedOrderKind::TpSell,
                    };
                    self.strategy_order_kind
                        .insert(client_order_id, (sym_idx, TrackedOrderKind::TpSell));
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
                        self.resolve_exit_qty(sym_idx, qty, ledger, account),
                    ) else {
                        continue;
                    };
                    let meta = SubmittedOrderMeta {
                        client_order_id: client_order_id.clone(),
                        sym_idx,
                        kind: TrackedOrderKind::IocSell,
                    };
                    self.strategy_order_kind
                        .insert(client_order_id, (sym_idx, TrackedOrderKind::IocSell));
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
                    self.queue_cancel_by_client_id(client_order_id, out, ledger, account);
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
    fn handle_market_event(
        &mut self,
        event: &MarketEvent,
        account: &AccountView,
        ledger: Option<&dyn LedgerReadView>,
    ) -> Vec<OrderIntent> {
        if let Some(view) = ledger {
            self.capture_ledger_equity_baseline(view);
        }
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
                                        Ok(actions) => self.translate_actions(
                                            actions,
                                            &mut emitted,
                                            ledger,
                                            Some(account),
                                        ),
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
                    self.translate_actions(actions, &mut emitted, ledger, Some(account));
                }
            }
            MarketEvent::Arbitrage(_) | MarketEvent::Disconnect { .. } => {}
        }
        self.finalize_batch(emitted)
    }

    fn handle_clock(
        &mut self,
        timestamp: Timestamp,
        account: &AccountView,
        ledger: Option<&dyn LedgerReadView>,
    ) -> Vec<OrderIntent> {
        if let Some(view) = ledger {
            self.capture_ledger_equity_baseline(view);
        }
        let now_ms = (timestamp / 1000) as i64;
        self.advance_clock_ms(now_ms);
        let mut emitted = Vec::new();
        if !self.in_warmup {
            if let Some(committed_close_ms) = self.core.ring_mut().flush_if_grace_elapsed(now_ms) {
                if self.core.ring().is_ready() {
                    match self.core.on_minute_close(committed_close_ms, now_ms) {
                        Ok(actions) => {
                            self.translate_actions(actions, &mut emitted, ledger, Some(account))
                        }
                        Err(err) => {
                            error!(strategy = %self.name, error = %err, "on_minute_close (grace flush) failed");
                        }
                    }
                }
            }
        }
        let clock_actions = self.core.on_clock(now_ms);
        self.translate_actions(clock_actions, &mut emitted, ledger, Some(account));
        self.finalize_batch(emitted)
    }

    fn handle_intent_submission(
        &mut self,
        intent: &OrderIntent,
        result: IntentSubmissionResult<'_>,
        ledger: Option<&dyn LedgerReadView>,
    ) {
        if matches!(result, IntentSubmissionResult::NotSubmitted) {
            if let Some(meta) = self.find_batch_meta(intent).cloned() {
                if self
                    .strategy_order_kind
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
                    self.translate_actions(
                        actions,
                        &mut deferred,
                        ledger,
                        ledger.map(LedgerReadView::account),
                    );
                    for item in deferred {
                        self.buffered_intents.push_back(item);
                    }
                    self.flush_state_if_dirty();
                }
            }
        }
    }

    fn handle_unsent_intent_rejection(
        &mut self,
        client_order_id: &str,
        ledger: Option<&dyn LedgerReadView>,
    ) {
        if let Some((sym_idx, _kind)) = self.strategy_order_kind.remove(client_order_id) {
            self.pending_cancels_by_client.remove(client_order_id);
            let actions =
                self.core
                    .on_order_rejected(sym_idx, client_order_id, self.last_known_now_ms);
            let mut deferred = Vec::new();
            self.translate_actions(
                actions,
                &mut deferred,
                ledger,
                ledger.map(LedgerReadView::account),
            );
            for item in deferred {
                self.buffered_intents.push_back(item);
            }
            self.flush_state_if_dirty();
        }
    }
}

impl Strategy for GbdtWickStrategy {
    fn intent_is_reduce_only(&self, intent: &OrderIntent) -> bool {
        self.find_batch_meta(intent)
            .is_some_and(|meta| meta.kind.is_reduce_only())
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

    fn on_market_event(&mut self, event: &MarketEvent, account: &AccountView) -> Vec<OrderIntent> {
        self.handle_market_event(event, account, None)
    }

    fn on_market_event_with_context(
        &mut self,
        event: &MarketEvent,
        context: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.handle_market_event(event, context.account, context.ledger)
    }

    fn on_clock(&mut self, timestamp: Timestamp, account: &AccountView) -> Vec<OrderIntent> {
        self.handle_clock(timestamp, account, None)
    }

    fn on_clock_with_ledger(
        &mut self,
        timestamp: Timestamp,
        ledger: &dyn LedgerReadView,
    ) -> Vec<OrderIntent> {
        self.handle_clock(timestamp, ledger.account(), Some(ledger))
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
        self.handle_intent_submission(intent, result, None);
    }

    fn observe_intent_submission_with_ledger(
        &mut self,
        intent: &OrderIntent,
        result: IntentSubmissionResult<'_>,
        ledger: &dyn LedgerReadView,
    ) {
        self.handle_intent_submission(intent, result, Some(ledger));
    }

    fn observe_unsent_intent_rejection(&mut self, client_order_id: &str) {
        self.handle_unsent_intent_rejection(client_order_id, None);
    }

    fn observe_unsent_intent_rejection_with_ledger(
        &mut self,
        client_order_id: &str,
        ledger: &dyn LedgerReadView,
    ) {
        self.handle_unsent_intent_rejection(client_order_id, Some(ledger));
    }

    fn observe_execution_state(&mut self, event: &ExecutionEvent, _account: &AccountView) {
        if let ExecutionEvent::OrderNew {
            order_id,
            client_order_id: Some(cid),
            ..
        } = event
        {
            if self.strategy_order_kind.contains_key(cid)
                && self.pending_cancels_by_client.remove(cid)
            {
                self.pending_cancel_order_ids.push(order_id.clone());
            }
        }
    }

    fn observe_execution_state_with_ledger(
        &mut self,
        event: &ExecutionEvent,
        ledger: &dyn LedgerReadView,
    ) {
        let mut deferred = Vec::new();
        match event {
            ExecutionEvent::OrderNew {
                order_id,
                client_order_id: Some(cid),
                ..
            } => {
                if self.strategy_order_kind.contains_key(cid)
                    && self.pending_cancels_by_client.remove(cid)
                {
                    self.pending_cancel_order_ids.push(order_id.clone());
                }
            }
            ExecutionEvent::Fill {
                order_id,
                price,
                quantity,
                timestamp,
                ..
            } => {
                // Canonical AccountLedger retains both open and recently completed terminal
                // orders, so Fill correlates cleanly even if OrderCompleted arrived first.
                let Some(info) = ledger.order_info_by_id(order_id) else {
                    return;
                };
                if info.strategy_id != self.name {
                    return;
                }
                let Some(cid) = info.client_order_id else {
                    return;
                };
                let Some((sym_idx, kind)) =
                    self.strategy_order_kind.get(cid).copied().or_else(|| {
                        (!info.is_open).then(|| {
                            let idx = self.symbol_lookup.get(info.symbol.as_str())?;
                            let derived = TrackedOrderKind::from_order_terms(info.side, info.tif)?;
                            Some((idx, derived))
                        })?
                    })
                else {
                    return;
                };
                let fill_px = price.0.to_f64().unwrap_or(f64::NAN);
                let fill_qty = quantity.0.to_f64().unwrap_or(f64::NAN);
                let now_ms = (*timestamp / 1000) as i64;
                self.advance_clock_ms(now_ms);
                match kind {
                    TrackedOrderKind::EntryBid => {
                        match self
                            .core
                            .on_entry_fill(sym_idx, cid, fill_px, fill_qty, now_ms)
                        {
                            Ok(actions) => {
                                let exact =
                                    ledger.position_qty(self.symbol_lookup.symbol_ref(sym_idx));
                                if exact > Decimal::ZERO {
                                    if let Some(exact_f64) = exact.to_f64() {
                                        self.core
                                            .sync_open_position_remaining_qty(sym_idx, exact_f64);
                                    }
                                }
                                self.translate_actions(
                                    actions,
                                    &mut deferred,
                                    Some(ledger),
                                    Some(ledger.account()),
                                );
                            }
                            Err(err) => {
                                warn!(strategy = %self.name, error = %err, "entry fill handling failed");
                            }
                        }
                    }
                    TrackedOrderKind::TpSell | TrackedOrderKind::IocSell => {
                        let is_maker = matches!(kind, TrackedOrderKind::TpSell);
                        let exact_after =
                            ledger.position_qty(self.symbol_lookup.symbol_ref(sym_idx));
                        let effective_fill_qty = if exact_after <= Decimal::ZERO {
                            self.core
                                .open_position_snapshot(sym_idx)
                                .map_or(fill_qty, |snap| snap.remaining_qty.max(fill_qty))
                        } else {
                            fill_qty
                        };
                        match self.core.on_exit_fill_with_actions(
                            sym_idx,
                            cid,
                            fill_px,
                            effective_fill_qty,
                            is_maker,
                            now_ms,
                        ) {
                            Ok((closed, actions)) => {
                                if closed.is_some() {
                                    self.sync_equity_from_ledger(ledger, now_ms, false);
                                } else if exact_after > Decimal::ZERO {
                                    if let Some(exact_f64) = exact_after.to_f64() {
                                        self.core
                                            .sync_open_position_remaining_qty(sym_idx, exact_f64);
                                    }
                                }
                                self.translate_actions(
                                    actions,
                                    &mut deferred,
                                    Some(ledger),
                                    Some(ledger.account()),
                                );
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
                let Some(info) = ledger.order_info_by_id(order_id) else {
                    return;
                };
                if info.strategy_id != self.name {
                    return;
                }
                let Some(cid) = info.client_order_id else {
                    return;
                };
                if let Some((sym_idx, _)) = self.strategy_order_kind.remove(cid) {
                    self.pending_cancels_by_client.remove(cid);
                    let now_ms = (*timestamp / 1000) as i64;
                    self.advance_clock_ms(now_ms);
                    let actions = self.core.on_order_rejected(sym_idx, cid, now_ms);
                    self.translate_actions(
                        actions,
                        &mut deferred,
                        Some(ledger),
                        Some(ledger.account()),
                    );
                }
            }
            ExecutionEvent::OrderCanceled {
                order_id,
                timestamp,
                ..
            } => {
                let Some(info) = ledger.order_info_by_id(order_id) else {
                    return;
                };
                if info.strategy_id != self.name {
                    return;
                }
                let Some(cid) = info.client_order_id else {
                    return;
                };
                if let Some((sym_idx, _)) = self.strategy_order_kind.remove(cid) {
                    self.pending_cancels_by_client.remove(cid);
                    let now_ms = (*timestamp / 1000) as i64;
                    self.advance_clock_ms(now_ms);
                    let actions = self.core.on_order_canceled(sym_idx, cid, now_ms);
                    self.translate_actions(
                        actions,
                        &mut deferred,
                        Some(ledger),
                        Some(ledger.account()),
                    );
                }
            }
            ExecutionEvent::OrderCompleted { order_id, .. } => {
                if let Some(info) = ledger.order_info_by_id(order_id) {
                    if info.strategy_id == self.name {
                        if let Some(cid) = info.client_order_id {
                            self.strategy_order_kind.remove(cid);
                            self.pending_cancels_by_client.remove(cid);
                        }
                    }
                }
            }
            ExecutionEvent::BalanceUpdate { timestamp, .. } => {
                let now_ms = (*timestamp / 1000) as i64;
                self.advance_clock_ms(now_ms);
                self.sync_equity_from_ledger(ledger, now_ms, true);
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
    use ports::{AggregatedBar, BookLevel, LedgerOrderSummary, Position, TopOfBook};

    struct TestOrder {
        client_order_id: String,
        order_id: Option<OrderId>,
        strategy_id: String,
        symbol: Symbol,
        side: Side,
        tif: TimeInForce,
        reduce_only: bool,
        is_open: bool,
    }

    struct TestLedger {
        account: AccountView,
        orders: HashMap<String, TestOrder>,
        order_id_to_client: HashMap<OrderId, String>,
    }

    impl TestLedger {
        fn with_cash(cash: Decimal) -> Self {
            let account = AccountView {
                cash_balance: cash,
                high_water_mark: cash,
                ..Default::default()
            };
            Self {
                account,
                orders: HashMap::new(),
                order_id_to_client: HashMap::new(),
            }
        }

        fn submit(
            &mut self,
            cid: impl Into<String>,
            symbol: Symbol,
            side: Side,
            tif: TimeInForce,
            reduce_only: bool,
        ) {
            let cid = cid.into();
            self.orders.insert(
                cid.clone(),
                TestOrder {
                    client_order_id: cid,
                    order_id: None,
                    strategy_id: "strategy-b-v2".to_string(),
                    symbol,
                    side,
                    tif,
                    reduce_only,
                    is_open: true,
                },
            );
        }

        fn bind_order_new(
            &mut self,
            strat: &mut GbdtWickStrategy,
            order_id: OrderId,
            cid: String,
            intent: &OrderIntent,
            ts_ms: i64,
        ) {
            let reduce_only = intent.side == Side::Sell;
            self.orders
                .entry(cid.clone())
                .and_modify(|ord| {
                    ord.order_id = Some(order_id.clone());
                    ord.is_open = true;
                })
                .or_insert_with(|| TestOrder {
                    client_order_id: cid.clone(),
                    order_id: Some(order_id.clone()),
                    strategy_id: intent.strategy_id.clone(),
                    symbol: intent.symbol.clone(),
                    side: intent.side,
                    tif: intent.time_in_force,
                    reduce_only,
                    is_open: true,
                });
            self.order_id_to_client
                .insert(order_id.clone(), cid.clone());
            strat.observe_execution_state_with_ledger(
                &ExecutionEvent::OrderNew {
                    order_id,
                    client_order_id: Some(cid),
                    account_id: None,
                    symbol: intent.symbol.clone(),
                    side: intent.side,
                    quantity: intent.quantity,
                    requested_price: intent.price,
                    arrival_price: intent.price,
                    timestamp: (ts_ms as u64) * 1000,
                    venue: Some(VenueId::BYBIT_LINEAR),
                    strategy_id: intent.strategy_id.clone(),
                },
                self,
            );
        }

        fn apply_fill_only(&mut self, order_id: &OrderId, price: Decimal, qty: Decimal) {
            let cid = self
                .order_id_to_client
                .get(order_id)
                .expect("bound order")
                .clone();
            let order = self.orders.get(&cid).expect("order exists");
            let sym = order.symbol.clone();
            let side = order.side;
            match side {
                Side::Buy => {
                    self.account.cash_balance -= price * qty;
                    let entry = self
                        .account
                        .positions
                        .entry(sym.clone())
                        .or_insert_with(|| Position {
                            symbol: sym,
                            quantity: Quantity(Decimal::ZERO),
                            avg_price: Price(price),
                            unrealized_pnl: Decimal::ZERO,
                            realized_pnl: Decimal::ZERO,
                        });
                    let old_qty = entry.quantity.0;
                    let new_qty = (old_qty + qty).normalize();
                    let new_avg = if new_qty > Decimal::ZERO {
                        (entry.avg_price.0 * old_qty + price * qty) / new_qty
                    } else {
                        price
                    };
                    entry.quantity = Quantity(new_qty);
                    entry.avg_price = Price(new_avg);
                }
                Side::Sell => {
                    self.account.cash_balance += price * qty;
                    if let Some(pos) = self.account.positions.get_mut(&sym) {
                        let realized = (price - pos.avg_price.0) * qty;
                        self.account.realized_pnl += realized;
                        pos.realized_pnl += realized;
                        let next_qty = (pos.quantity.0 - qty).max(Decimal::ZERO).normalize();
                        if next_qty == Decimal::ZERO {
                            self.account.positions.remove(&sym);
                        } else {
                            pos.quantity = Quantity(next_qty);
                        }
                    }
                }
            }
        }

        fn deliver_fill(
            &mut self,
            strat: &mut GbdtWickStrategy,
            order_id: &OrderId,
            price: Decimal,
            qty: Decimal,
            ts_ms: i64,
            fill_id: &str,
        ) {
            self.apply_fill_only(order_id, price, qty);
            strat.observe_execution_state_with_ledger(
                &ExecutionEvent::Fill {
                    order_id: order_id.clone(),
                    price: Price(price),
                    quantity: Quantity(qty),
                    timestamp: (ts_ms as u64) * 1000,
                    fill_id: fill_id.to_string(),
                },
                self,
            );
        }

        fn deliver_cancel(&mut self, strat: &mut GbdtWickStrategy, order_id: &OrderId, ts_ms: i64) {
            if let Some(cid) = self.order_id_to_client.get(order_id) {
                if let Some(ord) = self.orders.get_mut(cid) {
                    ord.is_open = false;
                }
            }
            strat.observe_execution_state_with_ledger(
                &ExecutionEvent::OrderCanceled {
                    order_id: order_id.clone(),
                    timestamp: (ts_ms as u64) * 1000,
                },
                self,
            );
        }

        fn deliver_complete(
            &mut self,
            strat: &mut GbdtWickStrategy,
            order_id: &OrderId,
            final_price: Decimal,
            total_filled: Decimal,
            ts_ms: i64,
        ) {
            if let Some(cid) = self.order_id_to_client.get(order_id) {
                if let Some(ord) = self.orders.get_mut(cid) {
                    ord.is_open = false;
                }
            }
            strat.observe_execution_state_with_ledger(
                &ExecutionEvent::OrderCompleted {
                    order_id: order_id.clone(),
                    final_price: Price(final_price),
                    total_filled: Quantity(total_filled),
                    timestamp: (ts_ms as u64) * 1000,
                },
                self,
            );
        }

        fn context(&self) -> StrategyContext<'_> {
            StrategyContext {
                account: &self.account,
                book: None,
                ledger: Some(self),
            }
        }
    }

    impl LedgerReadView for TestLedger {
        fn account(&self) -> &AccountView {
            &self.account
        }

        fn order_id_for_client(&self, client_order_id: &str) -> Option<&OrderId> {
            self.orders
                .get(client_order_id)
                .and_then(|o| o.order_id.as_ref())
        }

        fn order_info_by_id(&self, order_id: &OrderId) -> Option<LedgerOrderSummary<'_>> {
            let cid = self.order_id_to_client.get(order_id)?;
            let ord = self.orders.get(cid)?;
            Some(LedgerOrderSummary {
                client_order_id: Some(ord.client_order_id.as_str()),
                order_id: ord.order_id.as_ref(),
                strategy_id: ord.strategy_id.as_str(),
                symbol: &ord.symbol,
                side: ord.side,
                tif: ord.tif,
                reduce_only: ord.reduce_only,
                is_open: ord.is_open,
            })
        }

        fn has_open_order_for_symbol(&self, symbol: &Symbol) -> bool {
            self.orders
                .values()
                .any(|o| o.is_open && &o.symbol == symbol)
        }

        fn has_open_order_for_strategy_symbol(&self, strategy_id: &str, symbol: &Symbol) -> bool {
            self.orders
                .values()
                .any(|o| o.is_open && o.strategy_id == strategy_id && &o.symbol == symbol)
        }
    }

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
        let ledger = TestLedger::with_cash(Decimal::from(1_000));

        // Feed live quotes up front (as could happen if WS quotes arrive during warmup drain).
        for sym in ESTABLISHED_ALL_36 {
            let intents = strat.on_market_event_with_context(
                &make_quote(
                    sym,
                    Decimal::new(9995, 2),
                    Decimal::new(10005, 2),
                    wall_now_ms,
                ),
                &ledger.context(),
            );
            assert!(intents.is_empty());
        }

        // Stream 1500 historical REST warmup bars (`local_receive = None`, up to 25h old),
        // interleaving 500ms wall-clock `on_clock_with_ledger` ticks mid-minute.
        let total_warmup = 1500usize;
        let first_open_ms = wall_now_ms - (total_warmup as i64) * MINUTE_MS;
        let mut clock_ms = wall_now_ms;
        for step in 0..total_warmup {
            let open_ms = first_open_ms + (step as i64) * MINUTE_MS;
            for (sym_i, sym) in ESTABLISHED_ALL_36.iter().enumerate() {
                let intents = strat
                    .on_market_event_with_context(&make_bar(sym, open_ms, None), &ledger.context());
                assert!(
                    intents.is_empty(),
                    "historical warmup bar must never emit premature orders"
                );
                if sym_i == 17 && (step == 0 || step == 100 || step == 1499) {
                    clock_ms += 500;
                    let clock_intents =
                        strat.on_clock_with_ledger((clock_ms as u64) * 1000, &ledger);
                    assert!(
                        clock_intents.is_empty(),
                        "on_clock during historical warmup must not flush or emit stale orders"
                    );
                }
            }
        }
        assert!(strat.is_in_warmup());
        assert_eq!(strat.core().ring().min_len(), total_warmup);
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
            emitted.extend(strat.on_market_event_with_context(
                &make_bar(sym, live_open_ms, Some(live_recv_ms)),
                &ledger.context(),
            ));
        }
        assert!(!strat.is_in_warmup());
        assert_eq!(
            emitted.len(),
            36,
            "first live minute after warmup must arm all 36 bids"
        );
    }

    fn arm_btc_bid(
        strat: &mut GbdtWickStrategy,
        ledger: &mut TestLedger,
        now_ms: i64,
    ) -> (OrderIntent, String, OrderId) {
        let first_open_ms = now_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
        for step in 0..(WARMUP_BARS_REQUIRED - 1) {
            let open_ms = first_open_ms + (step as i64) * MINUTE_MS;
            for sym in ESTABLISHED_ALL_36 {
                strat
                    .on_market_event_with_context(&make_bar(sym, open_ms, None), &ledger.context());
            }
        }
        for sym in ESTABLISHED_ALL_36 {
            strat.on_market_event_with_context(
                &make_quote(sym, Decimal::new(9995, 2), Decimal::new(10005, 2), now_ms),
                &ledger.context(),
            );
        }
        let live_open_ms = first_open_ms + ((WARMUP_BARS_REQUIRED - 1) as i64) * MINUTE_MS;
        let mut armed = Vec::new();
        for sym in ESTABLISHED_ALL_36 {
            armed.extend(strat.on_market_event_with_context(
                &make_bar(sym, live_open_ms, Some(now_ms + 100)),
                &ledger.context(),
            ));
        }
        let btc_bid = armed
            .iter()
            .find(|i| i.symbol == Symbol::new("BTCUSDT"))
            .expect("BTC bid")
            .clone();
        let btc_cid = strat.intent_client_order_id(&btc_bid).expect("cid");
        let bid_oid = OrderId("sim-btc-bid".to_string());
        ledger.bind_order_new(
            strat,
            bid_oid.clone(),
            btc_cid.clone(),
            &btc_bid,
            now_ms + 500,
        );
        (btc_bid, btc_cid, bid_oid)
    }

    #[test]
    fn unsent_tp_rejection_rearms_and_tp_cancel_gates_sl_ioc_exit() {
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(now_ms);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let (_btc_bid, _btc_cid, bid_oid) = arm_btc_bid(&mut strat, &mut ledger, now_ms);

        // Partial Fill clip 1 (1.0) -> buffers TP #1 sized directly from LedgerReadView.
        ledger.deliver_fill(
            &mut strat,
            &bid_oid,
            Decimal::from(98),
            Decimal::ONE,
            now_ms + 2_000,
            "clip-1",
        );
        let tp1_batch = strat.on_clock_with_ledger(((now_ms + 2_100) as u64) * 1000, &ledger);
        assert_eq!(tp1_batch.len(), 1);
        assert!(strat.intent_is_reduce_only(&tp1_batch[0]));
        assert_eq!(tp1_batch[0].quantity.0, Decimal::ONE);

        // Simulate NotSubmitted rejection on TP #1 -> re-arms TP #2 using authoritative ledger qty!
        strat.observe_intent_submission_with_ledger(
            &tp1_batch[0],
            IntentSubmissionResult::NotSubmitted,
            &ledger,
        );
        let tp2_batch = strat.on_clock_with_ledger(((now_ms + 2_200) as u64) * 1000, &ledger);
        assert_eq!(
            tp2_batch.len(),
            1,
            "rejected TP must be re-armed via on_order_rejected"
        );
        let tp2_cid = strat
            .intent_client_order_id(&tp2_batch[0])
            .expect("tp2 cid");
        let tp2_oid = OrderId("sim-tp-2".to_string());
        ledger.bind_order_new(
            &mut strat,
            tp2_oid.clone(),
            tp2_cid,
            &tp2_batch[0],
            now_ms + 2_300,
        );

        // Trigger -800 bps SL via waterfall trade at 90.0: must FIRST cancel bid & TP #2!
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
        let immediate = strat.on_market_event_with_context(&sl_trade, &ledger.context());
        assert!(
            immediate.is_empty(),
            "SL must gate IOC SELL until resting TP cancel is confirmed"
        );
        let cancels = strat.drain_cancel_requests();
        assert_eq!(cancels, vec![bid_oid, tp2_oid.clone()]);

        // Confirm OrderCanceled(tp2_oid) -> releases the gated SL Limit IOC SELL!
        ledger.deliver_cancel(&mut strat, &tp2_oid, now_ms + 3_250);
        let ioc_batch = strat.on_clock_with_ledger(((now_ms + 3_300) as u64) * 1000, &ledger);
        assert_eq!(ioc_batch.len(), 1);
        assert_eq!(ioc_batch[0].side, Side::Sell);
        assert_eq!(ioc_batch[0].time_in_force, TimeInForce::IOC);
        assert!(strat.intent_is_reduce_only(&ioc_batch[0]));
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
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let (_btc_bid, _btc_cid, bid_oid) = arm_btc_bid(&mut strat, &mut ledger, now_ms);
        let btc = Symbol::new("BTCUSDT");

        // Clip 1: 0.1 -> flush TP1
        ledger.deliver_fill(
            &mut strat,
            &bid_oid,
            Decimal::from(98),
            Decimal::new(1, 1),
            now_ms + 1_000,
            "clip-0.1",
        );
        assert_eq!(ledger.position_qty(&btc), Decimal::new(1, 1));
        let tp1_batch = strat.on_clock_with_ledger(((now_ms + 1_100) as u64) * 1000, &ledger);
        assert_eq!(tp1_batch.len(), 1);
        assert_eq!(tp1_batch[0].quantity.0, Decimal::new(1, 1));
        let tp1_cid = strat
            .intent_client_order_id(&tp1_batch[0])
            .expect("tp1 cid");
        let tp1_oid = OrderId("sim-tp-1".to_string());
        ledger.bind_order_new(
            &mut strat,
            tp1_oid.clone(),
            tp1_cid,
            &tp1_batch[0],
            now_ms + 1_150,
        );

        // Clip 2: 0.2 -> ledger position is exact Decimal(0.3), cancels TP1 -> TP2 MUST be exact 0.3!
        ledger.deliver_fill(
            &mut strat,
            &bid_oid,
            Decimal::from(98),
            Decimal::new(2, 1),
            now_ms + 1_300,
            "clip-0.2",
        );
        assert_eq!(ledger.position_qty(&btc), Decimal::new(3, 1));
        assert_eq!(strat.drain_cancel_requests(), vec![tp1_oid.clone()]);
        ledger.deliver_cancel(&mut strat, &tp1_oid, now_ms + 1_550);
        let tp2_batch = strat.on_clock_with_ledger(((now_ms + 1_600) as u64) * 1000, &ledger);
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
        ledger.bind_order_new(
            &mut strat,
            tp2_oid.clone(),
            tp2_cid,
            &tp2_batch[0],
            now_ms + 1_650,
        );

        // Partial TP2 fill of 0.1 -> exact remaining position is Decimal(0.2) in LedgerReadView!
        ledger.deliver_fill(
            &mut strat,
            &tp2_oid,
            Decimal::from(100),
            Decimal::new(1, 1),
            now_ms + 2_000,
            "tp2-part-0.1",
        );
        assert_eq!(ledger.position_qty(&btc), Decimal::new(2, 1));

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
        assert!(strat
            .on_market_event_with_context(&sl_trade, &ledger.context())
            .is_empty());
        assert_eq!(
            strat.drain_cancel_requests(),
            vec![bid_oid, tp2_oid.clone()]
        );
        ledger.deliver_cancel(&mut strat, &tp2_oid, now_ms + 2_750);
        let ioc_batch = strat.on_clock_with_ledger(((now_ms + 2_800) as u64) * 1000, &ledger);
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
        ledger.bind_order_new(
            &mut strat,
            ioc_oid.clone(),
            ioc_cid,
            &ioc_batch[0],
            now_ms + 2_850,
        );
        ledger.deliver_fill(
            &mut strat,
            &ioc_oid,
            Decimal::from(90),
            Decimal::new(2, 1),
            now_ms + 3_000,
            "ioc-fill-0.2",
        );
        ledger.deliver_complete(
            &mut strat,
            &ioc_oid,
            Decimal::from(90),
            Decimal::new(2, 1),
            now_ms + 3_000,
        );
        assert_eq!(ledger.position_qty(&btc), Decimal::ZERO);
        assert_eq!(strat.core().open_position_count(), 0);
    }

    #[test]
    fn rapid_clip1_and_clip2_in_same_drain_batch_drops_unsent_tp1_locally() {
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(now_ms);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let (_btc_bid, _btc_cid, bid_oid) = arm_btc_bid(&mut strat, &mut ledger, now_ms);

        // Clip 1 (0.1) and Clip 2 (0.2) both arrive before any market/clock tick drains buffered_intents.
        ledger.deliver_fill(
            &mut strat,
            &bid_oid,
            Decimal::from(98),
            Decimal::new(1, 1),
            now_ms + 1_000,
            "rapid-clip-1",
        );
        ledger.deliver_fill(
            &mut strat,
            &bid_oid,
            Decimal::from(98),
            Decimal::new(2, 1),
            now_ms + 1_010,
            "rapid-clip-2",
        );

        // Unsent TP1 must be dropped locally with ZERO venue cancel requests queued!
        assert!(strat.drain_cancel_requests().is_empty());

        // Next clock tick emits ONLY replacement TP2 for exact cumulative 0.3!
        let batch = strat.on_clock_with_ledger(((now_ms + 1_100) as u64) * 1000, &ledger);
        assert_eq!(batch.len(), 1, "stale unsent TP1 must never be submitted");
        assert_eq!(batch[0].side, Side::Sell);
        assert_eq!(batch[0].time_in_force, TimeInForce::PostOnly);
        assert_eq!(batch[0].quantity.0, Decimal::new(3, 1));
    }

    #[test]
    fn tp_close_on_partial_entry_queues_cancel_for_resting_entry_bid() {
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(now_ms);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let (_btc_bid, _btc_cid, bid_oid) = arm_btc_bid(&mut strat, &mut ledger, now_ms);

        // Partial entry fill (0.3 out of ~2.55) -> TP1 for 0.3
        ledger.deliver_fill(
            &mut strat,
            &bid_oid,
            Decimal::from(98),
            Decimal::new(3, 1),
            now_ms + 1_000,
            "partial-entry-0.3",
        );
        let tp_batch = strat.on_clock_with_ledger(((now_ms + 1_100) as u64) * 1000, &ledger);
        assert_eq!(tp_batch.len(), 1);
        let tp_cid = strat.intent_client_order_id(&tp_batch[0]).expect("tp cid");
        let tp_oid = OrderId("sim-tp-close".to_string());
        ledger.bind_order_new(
            &mut strat,
            tp_oid.clone(),
            tp_cid,
            &tp_batch[0],
            now_ms + 1_150,
        );

        // Full TP fill closes the 0.3 position -> MUST queue cancel for resting entry bid_oid!
        ledger.deliver_fill(
            &mut strat,
            &tp_oid,
            Decimal::from(100),
            Decimal::new(3, 1),
            now_ms + 1_500,
            "tp-full-0.3",
        );
        assert_eq!(ledger.position_qty(&Symbol::new("BTCUSDT")), Decimal::ZERO);
        assert_eq!(strat.core().open_position_count(), 0);
        assert_eq!(strat.drain_cancel_requests(), vec![bid_oid]);
    }

    #[test]
    fn order_completed_before_fill_correlates_via_retained_ledger_summary_without_shadow_ring() {
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(now_ms);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let (btc_bid, _btc_cid, bid_oid) = arm_btc_bid(&mut strat, &mut ledger, now_ms);

        // Simulate canonical ledger dispatching OrderCompleted BEFORE Fill (out-of-order edge):
        // strategy_order_kind removes the client entry on OrderCompleted, then Fill MUST still
        // correlate cleanly via retained LedgerReadView::order_info_by_id without any shadow ring!
        ledger.apply_fill_only(&bid_oid, Decimal::from(98), btc_bid.quantity.0);
        ledger.deliver_complete(
            &mut strat,
            &bid_oid,
            Decimal::from(98),
            btc_bid.quantity.0,
            now_ms + 1_000,
        );
        strat.observe_execution_state_with_ledger(
            &ExecutionEvent::Fill {
                order_id: bid_oid,
                price: Price(Decimal::from(98)),
                quantity: btc_bid.quantity,
                timestamp: ((now_ms + 1_000) as u64) * 1000,
                fill_id: "full-entry-after-completed".to_string(),
            },
            &ledger,
        );
        assert_eq!(strat.core().open_position_count(), 1);
        let tp_batch = strat.on_clock_with_ledger(((now_ms + 1_100) as u64) * 1000, &ledger);
        assert_eq!(tp_batch.len(), 1);
        assert_eq!(tp_batch[0].quantity, btc_bid.quantity);
    }

    #[test]
    fn burst_rtt_ioc_retry_reads_authoritative_ledger_position_and_syncs_equity() {
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(now_ms);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let (_btc_bid, _btc_cid, bid_oid) = arm_btc_bid(&mut strat, &mut ledger, now_ms);
        let btc = Symbol::new("BTCUSDT");

        // Partial entry 0.5 @ 98 -> TP1 -> SL -> cancel bid & TP1 -> IOC attempt #1
        ledger.deliver_fill(
            &mut strat,
            &bid_oid,
            Decimal::from(98),
            Decimal::new(5, 1),
            now_ms + 1_000,
            "entry-0.5",
        );
        let tp_batch = strat.on_clock_with_ledger(((now_ms + 1_100) as u64) * 1000, &ledger);
        let tp_cid = strat.intent_client_order_id(&tp_batch[0]).expect("tp cid");
        let tp_oid = OrderId("sim-tp-burst".to_string());
        ledger.bind_order_new(
            &mut strat,
            tp_oid.clone(),
            tp_cid,
            &tp_batch[0],
            now_ms + 1_150,
        );

        let sl_trade = MarketEvent::Trade(ports::Trade {
            symbol: btc.clone(),
            timestamp: ((now_ms + 2_000) as u64) * 1000,
            price: Price(Decimal::from(90)),
            quantity: Quantity(Decimal::ONE),
            side: Side::Sell,
            trade_id: "sl-burst".to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
            aggregate: None,
        });
        assert!(strat
            .on_market_event_with_context(&sl_trade, &ledger.context())
            .is_empty());
        assert_eq!(
            strat.drain_cancel_requests(),
            vec![bid_oid.clone(), tp_oid.clone()]
        );
        ledger.deliver_cancel(&mut strat, &bid_oid, now_ms + 2_100);
        ledger.deliver_cancel(&mut strat, &tp_oid, now_ms + 2_200);

        let ioc1_batch = strat.on_clock_with_ledger(((now_ms + 2_300) as u64) * 1000, &ledger);
        assert_eq!(ioc1_batch.len(), 1);
        assert_eq!(ioc1_batch[0].quantity.0, Decimal::new(5, 1));
        let ioc1_cid = strat
            .intent_client_order_id(&ioc1_batch[0])
            .expect("ioc1 cid");
        let ioc1_oid = OrderId("sim-ioc-burst-1".to_string());
        ledger.bind_order_new(
            &mut strat,
            ioc1_oid.clone(),
            ioc1_cid,
            &ioc1_batch[0],
            now_ms + 2_350,
        );

        // Simulate burst RTT: retry timer fires (+600ms) while IOC #1 is still in flight -> emits IOC #2!
        let ioc2_batch = strat.on_clock_with_ledger(((now_ms + 3_000) as u64) * 1000, &ledger);
        assert_eq!(ioc2_batch.len(), 1);
        assert_eq!(ioc2_batch[0].quantity.0, Decimal::new(5, 1));
        let ioc2_cid = strat
            .intent_client_order_id(&ioc2_batch[0])
            .expect("ioc2 cid");
        let ioc2_oid = OrderId("sim-ioc-burst-2".to_string());
        ledger.bind_order_new(
            &mut strat,
            ioc2_oid.clone(),
            ioc2_cid,
            &ioc2_batch[0],
            now_ms + 3_050,
        );

        // Partial fill arrives on older in-flight IOC #1 (0.2), then IOC #2 closes exact remaining 0.3!
        ledger.deliver_fill(
            &mut strat,
            &ioc1_oid,
            Decimal::from(90),
            Decimal::new(2, 1),
            now_ms + 3_100,
            "ioc1-part-0.2",
        );
        assert_eq!(ledger.position_qty(&btc), Decimal::new(3, 1));
        ledger.deliver_fill(
            &mut strat,
            &ioc2_oid,
            Decimal::from(90),
            Decimal::new(3, 1),
            now_ms + 3_150,
            "ioc2-close-0.3",
        );
        ledger.deliver_complete(
            &mut strat,
            &ioc1_oid,
            Decimal::from(90),
            Decimal::new(2, 1),
            now_ms + 3_160,
        );
        ledger.deliver_complete(
            &mut strat,
            &ioc2_oid,
            Decimal::from(90),
            Decimal::new(3, 1),
            now_ms + 3_160,
        );
        assert_eq!(ledger.position_qty(&btc), Decimal::ZERO);
        assert_eq!(strat.core().open_position_count(), 0);
        // Ledger equity is 1000 - 0.5*98 + 0.5*90 = 996.0; core equity_usd MUST sync directly to 996.0!
        assert!(
            (strat.core().equity_usd() - 996.0).abs() < 1e-9,
            "expected core equity synced to 996.0 from ledger, got {}",
            strat.core().equity_usd()
        );

        // Explicit BalanceUpdate reconciliation updates equity_usd directly from LedgerReadView.
        ledger.account.cash_balance = Decimal::from(1_250);
        strat.observe_execution_state_with_ledger(
            &ExecutionEvent::BalanceUpdate {
                asset: "USDT".to_string(),
                balance: Quantity(Decimal::from(1_250)),
                timestamp: ((now_ms + 4_000) as u64) * 1000,
            },
            &ledger,
        );
        assert!(
            (strat.core().equity_usd() - 1_250.0).abs() < 1e-9,
            "BalanceUpdate must sync core equity_usd from ledger, got {}",
            strat.core().equity_usd()
        );
    }

    #[test]
    fn pre_ack_cancel_fires_on_order_new_and_terminal_orders_skip_spurious_cancel() {
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(now_ms);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let (_btc_bid, _btc_cid, bid_oid) = arm_btc_bid(&mut strat, &mut ledger, now_ms);

        // Entry fill 0.5 -> TP1 emitted, submitted (PendingNew, unbound OrderId in ledger!).
        ledger.deliver_fill(
            &mut strat,
            &bid_oid,
            Decimal::from(98),
            Decimal::new(5, 1),
            now_ms + 1_000,
            "entry-preack",
        );
        let tp1_batch = strat.on_clock_with_ledger(((now_ms + 1_100) as u64) * 1000, &ledger);
        let tp1_cid = strat
            .intent_client_order_id(&tp1_batch[0])
            .expect("tp1 cid");
        ledger.submit(
            tp1_cid.clone(),
            Symbol::new("BTCUSDT"),
            Side::Sell,
            TimeInForce::PostOnly,
            true,
        );

        // Second entry clip arrives BEFORE TP1 gets OrderNew -> cancel is queued in pending_cancels_by_client!
        ledger.deliver_fill(
            &mut strat,
            &bid_oid,
            Decimal::from(98),
            Decimal::new(2, 1),
            now_ms + 1_200,
            "entry-preack-2",
        );
        assert!(strat.drain_cancel_requests().is_empty());

        // When OrderNew finally arrives for TP1, strategy immediately emits cancel for tp1_oid!
        let tp1_oid = OrderId("sim-tp-preack".to_string());
        ledger.bind_order_new(
            &mut strat,
            tp1_oid.clone(),
            tp1_cid,
            &tp1_batch[0],
            now_ms + 1_250,
        );
        assert_eq!(strat.drain_cancel_requests(), vec![tp1_oid.clone()]);
        ledger.deliver_cancel(&mut strat, &tp1_oid, now_ms + 1_300);

        // Verify tracked_order_kind cleans up terminal orders cleanly (36 initial armed bids remain).
        assert!(strat.tracked_order_kind_len() <= 37);
    }
}
