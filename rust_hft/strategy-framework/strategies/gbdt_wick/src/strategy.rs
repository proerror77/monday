use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::path::PathBuf;

use hft_core::{
    decimal_to_f64_fast, AssetClass, ComplianceContext, DecimalStep, MarketDataTimestamps, OrderId,
    OrderType, Price, ProductType, Quantity, Side, Symbol, TimeInForce, Timestamp, VenueId,
};
use hft_model_runtime::gbdt::LightGbmEnsembleV1;
use hft_model_runtime::micro_transformer::MicroTransformer30s2mV1;
use ports::{
    AccountView, ExecutionEvent, IntentSubmissionResult, L2BookView, LedgerReadView, MarketEvent,
    OrderIntent, Strategy, StrategyContext, VenueScope,
};
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use tracing::{error, info, warn};

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

#[derive(Clone, Copy)]
struct StrategyFnvHasher(u64);

impl Default for StrategyFnvHasher {
    #[inline]
    fn default() -> Self {
        Self(FNV_OFFSET_BASIS)
    }
}

impl Hasher for StrategyFnvHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(FNV_PRIME);
        }
        self.0 = h;
    }
}

type FastHashMap<K, V> = HashMap<K, V, BuildHasherDefault<StrategyFnvHasher>>;
type FastHashSet<T> = HashSet<T, BuildHasherDefault<StrategyFnvHasher>>;

#[derive(Clone, Copy)]
struct SymbolDecimalSteps {
    tick_step: Option<DecimalStep>,
    tick_f64: f64,
    inv_tick: f64,
    lot_step: Option<DecimalStep>,
    lot_f64: f64,
    inv_lot: f64,
}

impl SymbolDecimalSteps {
    fn from_precision(tick_f64: f64, lot_f64: f64) -> Self {
        let tick_step =
            Decimal::from_f64(tick_f64).and_then(|d| DecimalStep::from_decimal(d.normalize()).ok());
        let lot_step =
            Decimal::from_f64(lot_f64).and_then(|d| DecimalStep::from_decimal(d.normalize()).ok());
        Self {
            tick_step,
            tick_f64,
            inv_tick: if tick_f64 > 0.0 { 1.0 / tick_f64 } else { 0.0 },
            lot_step,
            lot_f64,
            inv_lot: if lot_f64 > 0.0 { 1.0 / lot_f64 } else { 0.0 },
        }
    }

    #[inline]
    fn fast_quantized_decimal(
        step: Option<DecimalStep>,
        step_f64: f64,
        inv_step: f64,
        val: f64,
    ) -> Option<Decimal> {
        let step = step?;
        let steps_f = (val * inv_step).round();
        if steps_f <= 0.0 || steps_f >= (i64::MAX as f64) {
            return None;
        }
        if (steps_f * step_f64 - val).abs() > val.abs() * 1e-11 {
            return None;
        }
        step.steps_to_decimal(steps_f as i64)
            .ok()
            .filter(|d| *d > Decimal::ZERO)
    }
}

use crate::checkpoint::CheckpointWriter;
use crate::config::GbdtWickConfig;
use crate::dual_liq_shadow::{
    is_long_liquidation, DualLiqShadowSnapshot, LiquidationVenue, RawLiquidationSide,
};
use crate::engine::{GbdtWickCore, WickAction};
use crate::features::MarketRegimeSnapshot;
use crate::micro_toxicity::{
    MicroLiqInput, MicroTickerMetaInput, MicroToxicityGuard, MicroToxicityGuardConfig,
    MicroToxicityMode, MicroToxicityTelemetry, MicroTradeInput, PrimaryBboInput,
};
use crate::ring_buffer::{OhlcvBar, MINUTE_MS};
use crate::GbdtWickError;

pub const DEFAULT_CLOCK_INTERVAL_MICROS: u64 = 500_000;
/// Default minimum spacing between two entry bids on the same symbol so dual-depth
/// `{120, 200}bp` submissions clear `DefaultRiskManager`'s 100ms per-symbol cooldown
/// without weakening any risk limit.
pub const DEFAULT_ENTRY_COOLDOWN_STAGGER_MS: i64 = 150;
const WARMUP_LAG_THRESHOLD_MS: i64 = 120_000;

#[derive(Debug, Clone)]
pub struct MicroToxicityStrategyConfig {
    pub guard_config: MicroToxicityGuardConfig,
    pub model: MicroTransformer30s2mV1,
}

#[derive(Debug, Clone)]
pub struct GbdtWickStrategyConfig {
    pub name: String,
    pub core_config: GbdtWickConfig,
    pub ensemble: LightGbmEnsembleV1,
    pub target_venue: VenueId,
    pub clock_interval_micros: u64,
    pub state_path: Option<PathBuf>,
    pub init_timestamp_ms: i64,
    pub micro_toxicity: Option<MicroToxicityStrategyConfig>,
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

struct DeferredEntryBid {
    release_at_ms: i64,
    item: PendingEmittedIntent,
}

pub struct GbdtWickStrategy {
    name: String,
    target_venue: VenueId,
    clock_interval_micros: u64,
    entry_cooldown_stagger_ms: i64,
    core: GbdtWickCore,
    symbol_lookup: FastSymbolLookup,
    symbol_steps: Vec<SymbolDecimalSteps>,
    checkpoint: Option<CheckpointWriter>,
    buffered_intents: VecDeque<PendingEmittedIntent>,
    deferred_entry_bids: VecDeque<DeferredEntryBid>,
    last_entry_emit_ms: Vec<Option<i64>>,
    current_batch_meta: Vec<BatchIntentMeta>,
    /// Strategy-private order classification `(sym_idx, EntryBid|TpSell|IocSell)` keyed by
    /// `client_order_id` (~36 active orders max). Authoritative order IDs, order metadata,
    /// terminal retention, and exact `Decimal` positions live exclusively in `AccountLedger`.
    strategy_order_kind: FastHashMap<String, (usize, TrackedOrderKind)>,
    /// Strategy-local pre-ack cancel intents requested before the venue binds an `OrderId`.
    pending_cancels_by_client: FastHashSet<String>,
    pending_cancel_order_ids: Vec<OrderId>,
    /// Last `LedgerReadView::ledger_sequence()` already swept by `sweep_stale_order_kinds`.
    last_swept_ledger_seq: Option<u64>,
    /// Signed account-vs-strategy realized equity baseline offset (`realized_ledger_eq - core_eq`)
    /// captured on the first non-zero ledger observation (including early `BalanceUpdate`).
    /// Keeping this offset signed preserves both sub-allocated strategy budgets (`ledger > core`)
    /// and persisted-profit restarts (`core > ledger`) without distorting slot sizing or drawdowns.
    ledger_equity_offset: Option<Decimal>,
    last_known_now_ms: i64,
    /// Monotonic local-receive / engine-clock timestamp (ms) aligned with `DefaultRiskManager`'s
    /// cooldown clock domain, never contaminated by exchange-clock skew on trade/bar timestamps.
    entry_cooldown_clock_ms: i64,
    in_warmup: bool,
    /// Observational-only completed-second cursor for sub-minute Hawkes shadow telemetry logging.
    last_shadow_hawkes_sampled_sec: Option<i64>,
    /// Observational-only most recent shadow telemetry snapshot emitted via structured logs.
    last_logged_shadow_telemetry: Option<DualLiqShadowSnapshot>,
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
        let (checkpoint, persisted) = match &config.state_path {
            Some(path) => {
                let (writer, state) = CheckpointWriter::open(path)?;
                (Some(writer), state)
            }
            None => (None, None),
        };
        let symbol_lookup = FastSymbolLookup::new(&config.core_config.symbols);
        let mut symbol_steps = Vec::with_capacity(config.core_config.symbols.len());
        for sym in &config.core_config.symbols {
            let steps = config
                .core_config
                .precisions
                .iter()
                .find(|p| &p.symbol == sym)
                .map_or_else(
                    || SymbolDecimalSteps::from_precision(0.0, 0.0),
                    |p| SymbolDecimalSteps::from_precision(p.tick_size, p.qty_step),
                );
            symbol_steps.push(steps);
        }
        let mut core = GbdtWickCore::new(
            config.core_config,
            ensemble,
            config.init_timestamp_ms,
            persisted,
        )?;
        if let Some(tox_cfg) = config.micro_toxicity {
            let prepared_tox = tox_cfg
                .model
                .prepare()
                .map_err(GbdtWickError::InvalidConfig)?;
            let guard =
                MicroToxicityGuard::new(tox_cfg.guard_config, prepared_tox, core.ring().symbols())?;
            core.attach_micro_toxicity(guard);
        }
        let n_syms = core.config().symbols.len();
        let entry_cooldown_stagger_ms = if core.config().dual_depth_routing.is_some() {
            DEFAULT_ENTRY_COOLDOWN_STAGGER_MS
        } else {
            0
        };
        Ok(Self {
            name: config.name,
            target_venue: config.target_venue,
            clock_interval_micros: config.clock_interval_micros.max(100_000),
            entry_cooldown_stagger_ms,
            core,
            symbol_lookup,
            symbol_steps,
            checkpoint,
            buffered_intents: VecDeque::new(),
            deferred_entry_bids: VecDeque::new(),
            last_entry_emit_ms: vec![None; n_syms],
            current_batch_meta: Vec::with_capacity(36),
            strategy_order_kind: FastHashMap::default(),
            pending_cancels_by_client: FastHashSet::default(),
            pending_cancel_order_ids: Vec::new(),
            last_swept_ledger_seq: None,
            ledger_equity_offset: None,
            last_known_now_ms: config.init_timestamp_ms,
            entry_cooldown_clock_ms: config.init_timestamp_ms,
            in_warmup: false,
            last_shadow_hawkes_sampled_sec: None,
            last_logged_shadow_telemetry: None,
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

    fn advance_cooldown_clock_ms(&mut self, ts_ms: i64) {
        if ts_ms > self.entry_cooldown_clock_ms {
            self.entry_cooldown_clock_ms = ts_ms;
        }
    }

    fn event_local_receive_ms(event: &MarketEvent) -> Option<i64> {
        let ts = match event {
            MarketEvent::Bar(e) => e.timestamps.local_receive,
            MarketEvent::Quote(e) => e.timestamps.local_receive,
            MarketEvent::Snapshot(e) => e.timestamps.local_receive,
            MarketEvent::Update(e) => e.timestamps.local_receive,
            MarketEvent::Trade(e) => e.timestamps.local_receive,
            MarketEvent::TickerMeta(e) => e.timestamps.local_receive,
            MarketEvent::Liquidation(e) => e.timestamps.local_receive,
            MarketEvent::Arbitrage(_) | MarketEvent::Disconnect { .. } => None,
        }?;
        Some((ts.as_micros() / 1_000) as i64)
    }

    pub fn core(&self) -> &GbdtWickCore {
        &self.core
    }

    pub fn core_mut(&mut self) -> &mut GbdtWickCore {
        &mut self.core
    }

    /// Record a raw venue liquidation event into the shadow-only dual-venue long-liquidation
    /// observer. Symbols outside the 36-symbol universe still contribute to the market-wide total.
    pub fn on_liquidation_event(
        &mut self,
        symbol: &str,
        venue: LiquidationVenue,
        raw_side: RawLiquidationSide,
        notional_usd: f64,
        ts_ms: i64,
    ) -> bool {
        let sym_idx = self.symbol_lookup.get(symbol);
        self.core
            .on_liquidation_event(sym_idx, venue, raw_side, notional_usd, ts_ms)
    }

    pub fn last_shadow_dual_liq_snapshot(&self) -> Option<DualLiqShadowSnapshot> {
        self.core.last_shadow_dual_liq_snapshot()
    }

    pub fn last_logged_shadow_telemetry(&self) -> Option<DualLiqShadowSnapshot> {
        self.last_logged_shadow_telemetry
    }

    fn emit_shadow_telemetry_if_active(
        &mut self,
        shadow: DualLiqShadowSnapshot,
        trigger_source: &'static str,
        bar_close_ms: Option<i64>,
    ) {
        if shadow.should_log_shadow_telemetry() {
            self.last_logged_shadow_telemetry = Some(shadow);
            info!(
                strategy = %self.name,
                trigger_source,
                evaluated_at_ms = shadow.evaluated_at_ms,
                bar_close_ms = ?bar_close_ms,
                cond_dual_liq_60s = shadow.cond_dual_liq_60s,
                market_long_liq_60s_usd = shadow.market_long_liq_60s_usd,
                max_symbol_long_liq_60s_usd = shadow.max_symbol_long_liq_60s_usd,
                suppressed_symbol_count = shadow.suppressed_symbol_count,
                native_cb_active = shadow.native_cb_active,
                shadow_led_native_cb = shadow.shadow_led_native_cb,
                shadow_lead_count = shadow.shadow_lead_count,
                market_hawkes_fast_1s_usd = shadow.market_hawkes_fast_1s_usd,
                market_hawkes_usd_15s = shadow.market_hawkes_usd_15s,
                market_hawkes_usd_30s = shadow.market_hawkes_usd_30s,
                market_hawkes_log_15s = shadow.market_hawkes_log_15s,
                max_symbol_hawkes_usd_15s = shadow.max_symbol_hawkes_usd_15s,
                max_symbol_hawkes_idx = ?shadow.max_symbol_hawkes_idx,
                hawkes_onset_ratio = shadow.hawkes_onset_ratio(),
                "shadow dual-venue long-liquidation and Hawkes telemetry active (observational only; zero order impact)"
            );
        }
    }

    /// Strictly observational per-completed-second sampler for fast Hawkes onset bursts that
    /// occur and decay between 1-minute bar closes. Never mutates core trading or risk state.
    fn sample_completed_second_shadow_telemetry(&mut self, now_ms: i64) {
        if self.in_warmup || now_ms < 1_000 {
            return;
        }
        let completed_sec = now_ms.div_euclid(1_000) - 1;
        if self
            .last_shadow_hawkes_sampled_sec
            .is_some_and(|prev| completed_sec <= prev)
        {
            return;
        }
        self.last_shadow_hawkes_sampled_sec = Some(completed_sec);
        let shadow = self.core.shadow_dual_liq_snapshot(now_ms);
        self.emit_shadow_telemetry_if_active(shadow, "completed_second", None);
    }

    pub fn last_regime_snapshot(&self) -> Option<MarketRegimeSnapshot> {
        self.core.last_regime_snapshot()
    }

    /// Configure the minimum per-symbol spacing between consecutive entry bids (used to
    /// stagger secondary `120bp` bids cleanly past any configured per-symbol risk cooldown).
    pub fn set_entry_cooldown_stagger_ms(&mut self, stagger_ms: i64) {
        self.entry_cooldown_stagger_ms = stagger_ms.max(0);
    }

    pub fn micro_toxicity_telemetry(&self) -> Option<MicroToxicityTelemetry> {
        self.core.micro_toxicity_telemetry()
    }

    pub fn micro_toxicity_live_features(&self, symbol: &str) -> Option<[f32; 18]> {
        let sym_idx = self.symbol_lookup.get(symbol)?;
        self.core.micro_toxicity_live_features(sym_idx)
    }

    pub fn on_ticker_meta(
        &mut self,
        symbol: &str,
        input: MicroTickerMetaInput,
        ledger: Option<&dyn LedgerReadView>,
    ) {
        let Some(sym_idx) = self.symbol_lookup.get(symbol) else {
            return;
        };
        let mut adjusted = input;
        adjusted.sym_idx = sym_idx;
        let actions = self.core.on_micro_ticker_meta(adjusted);
        if actions.is_empty() {
            return;
        }
        let mut emitted = Vec::new();
        self.translate_actions(
            actions,
            &mut emitted,
            ledger,
            ledger.map(LedgerReadView::account),
        );
        self.buffered_intents.extend(emitted);
        self.flush_state_if_dirty();
    }

    #[inline]
    fn pit_ts_ms(&self, timestamps: &MarketDataTimestamps, fallback_us: Timestamp) -> i64 {
        let pit_us = timestamps
            .exchange_publish
            .map(|ts| ts.as_micros())
            .or((fallback_us > 0).then_some(fallback_us))
            .or_else(|| timestamps.local_receive.map(|ts| ts.as_micros()))
            .unwrap_or(0);
        if pit_us > 0 {
            (pit_us / 1_000) as i64
        } else {
            self.last_known_now_ms
        }
    }

    #[cfg(test)]
    fn tracked_order_kind_len(&self) -> usize {
        self.strategy_order_kind.len()
    }

    #[inline]
    fn ledger_has_open_positions(ledger: &dyn LedgerReadView) -> bool {
        ledger
            .account()
            .positions
            .values()
            .any(|pos| pos.quantity.0 != Decimal::ZERO)
    }

    #[inline]
    fn ledger_realized_equity(ledger: &dyn LedgerReadView) -> Decimal {
        let acct = ledger.account();
        acct.cash_balance
            + acct
                .positions
                .values()
                .map(|pos| pos.avg_price.0 * pos.quantity.0)
                .sum::<Decimal>()
    }

    #[inline]
    fn capture_ledger_equity_baseline(&mut self, ledger: &dyn LedgerReadView) {
        if self.ledger_equity_offset.is_none() {
            let realized_eq = Self::ledger_realized_equity(ledger);
            if realized_eq > Decimal::ZERO {
                let core_eq = Decimal::from_f64(self.core.equity_usd()).unwrap_or(Decimal::ZERO);
                self.ledger_equity_offset = Some(realized_eq - core_eq);
            }
        }
    }

    /// Reconcile `GbdtWickCore::equity_usd` against canonical ledger realized cash ONLY when
    /// both the ledger and strategy hold zero open positions, ensuring unrealized PnL of
    /// concurrent positions or other strategies never contaminates realized drawdown halts.
    fn sync_equity_from_ledger_when_flat(&mut self, ledger: &dyn LedgerReadView, now_ms: i64) {
        self.capture_ledger_equity_baseline(ledger);
        if Self::ledger_has_open_positions(ledger) || self.core.open_position_count() > 0 {
            return;
        }
        if let Some(offset) = self.ledger_equity_offset {
            let adjusted = ledger.account().cash_balance - offset;
            if adjusted > Decimal::ZERO {
                if let Some(eq_f64) = decimal_to_f64_fast(adjusted) {
                    self.core.sync_equity_usd(eq_f64, now_ms);
                }
            }
        }
    }

    /// Sweep stale `strategy_order_kind` entries that are no longer open in the canonical
    /// ledger (e.g., cleared out-of-band by `ReconcileSnapshot`) while preserving deferred
    /// intents still waiting in `buffered_intents`.
    fn sweep_stale_order_kinds(&mut self, ledger: &dyn LedgerReadView) {
        let seq = ledger.ledger_sequence();
        if self.strategy_order_kind.is_empty() {
            self.last_swept_ledger_seq = seq;
            return;
        }
        if let Some(current_seq) = seq {
            if self.last_swept_ledger_seq == Some(current_seq) {
                return;
            }
            self.last_swept_ledger_seq = Some(current_seq);
        }
        let buffered = &self.buffered_intents;
        let deferred = &self.deferred_entry_bids;
        let pending_cancels = &mut self.pending_cancels_by_client;
        self.strategy_order_kind.retain(|cid, _| {
            let keep = ledger.is_client_order_open(cid)
                || buffered
                    .iter()
                    .any(|item| item.meta.client_order_id == *cid)
                || deferred
                    .iter()
                    .any(|entry| entry.item.meta.client_order_id == *cid);
            if !keep {
                pending_cancels.remove(cid);
            }
            keep
        });
    }

    fn flush_state_if_dirty(&mut self) {
        let Some(writer) = &mut self.checkpoint else {
            return;
        };
        let durable = self.core.requires_durable_checkpoint();
        if let Some(state) = self.core.take_state_if_dirty() {
            writer.submit(state, durable);
        }
    }

    fn f64_to_price_for(&self, sym_idx: usize, val: f64) -> Option<Price> {
        if !val.is_finite() || val <= 0.0 {
            return None;
        }
        if let Some(steps) = self.symbol_steps.get(sym_idx) {
            if let Some(d) = SymbolDecimalSteps::fast_quantized_decimal(
                steps.tick_step,
                steps.tick_f64,
                steps.inv_tick,
                val,
            ) {
                return Some(Price(d));
            }
        }
        Self::f64_to_price(val)
    }

    fn f64_to_qty_for(&self, sym_idx: usize, val: f64) -> Option<Quantity> {
        if !val.is_finite() || val <= 0.0 {
            return None;
        }
        if let Some(steps) = self.symbol_steps.get(sym_idx) {
            if let Some(d) = SymbolDecimalSteps::fast_quantized_decimal(
                steps.lot_step,
                steps.lot_f64,
                steps.inv_lot,
                val,
            ) {
                return Some(Quantity(d));
            }
        }
        Self::f64_to_qty(val)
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
        let snap_to_exact = |exact: Decimal| -> Quantity {
            let requested = self.f64_to_qty_for(sym_idx, core_qty).map(|q| q.0);
            let snapped = match requested {
                // Keep deliberate partial-exit sizing capped by exact; snap full-position exits
                // (within floating-point noise or slightly above due to f64 drift) directly to exact.
                Some(req) if req < exact && (exact - req) > exact * Decimal::new(1, 9) => req,
                _ => exact,
            };
            Quantity(snapped.normalize())
        };
        match ledger {
            Some(view) => {
                let exact = view.position_qty(sym);
                if exact > Decimal::ZERO {
                    Some(snap_to_exact(exact))
                } else {
                    None
                }
            }
            None => {
                let exact = account
                    .and_then(|acct| acct.positions.get(sym))
                    .map_or(Decimal::ZERO, |pos| pos.quantity.0);
                if exact > Decimal::ZERO {
                    Some(snap_to_exact(exact))
                } else {
                    self.f64_to_qty_for(sym_idx, core_qty)
                }
            }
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
            .deferred_entry_bids
            .iter()
            .position(|entry| entry.item.meta.client_order_id == client_order_id)
        {
            let removed = self
                .deferred_entry_bids
                .remove(pos)
                .expect("checked index")
                .item;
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
                    let (Some(price_dec), Some(qty_dec)) = (
                        self.f64_to_price_for(sym_idx, price),
                        self.f64_to_qty_for(sym_idx, qty),
                    ) else {
                        continue;
                    };
                    let meta = SubmittedOrderMeta {
                        client_order_id: client_order_id.clone(),
                        sym_idx,
                        kind: TrackedOrderKind::EntryBid,
                    };
                    self.strategy_order_kind
                        .insert(client_order_id, (sym_idx, TrackedOrderKind::EntryBid));
                    self.last_swept_ledger_seq = None;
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
                        self.f64_to_price_for(sym_idx, price),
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
                    self.last_swept_ledger_seq = None;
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
                        self.f64_to_price_for(sym_idx, price),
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
                    self.last_swept_ledger_seq = None;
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

    fn has_ready_deferred_entry_bids(&self) -> bool {
        self.deferred_entry_bids
            .iter()
            .any(|entry| entry.release_at_ms <= self.entry_cooldown_clock_ms)
    }

    fn finalize_batch(&mut self, batch: Vec<PendingEmittedIntent>) -> Vec<OrderIntent> {
        self.current_batch_meta.clear();
        self.flush_state_if_dirty();
        let has_ready_deferred = self.has_ready_deferred_entry_bids();
        if self.buffered_intents.is_empty() && batch.is_empty() && !has_ready_deferred {
            return Vec::new();
        }
        let mut ready_deferred = Vec::new();
        if has_ready_deferred {
            let mut remaining = VecDeque::with_capacity(self.deferred_entry_bids.len());
            while let Some(entry) = self.deferred_entry_bids.pop_front() {
                if entry.release_at_ms <= self.entry_cooldown_clock_ms {
                    ready_deferred.push(entry.item);
                } else {
                    remaining.push_back(entry);
                }
            }
            self.deferred_entry_bids = remaining;
        }

        let total = ready_deferred.len() + self.buffered_intents.len() + batch.len();
        let mut intents = Vec::with_capacity(total);
        let entry_allowed = self
            .checkpoint
            .as_ref()
            .is_none_or(CheckpointWriter::healthy);
        for item in ready_deferred
            .into_iter()
            .chain(self.buffered_intents.drain(..))
            .chain(batch)
        {
            // A known storage failure suppresses new exposure only. Revoke
            // the local proposal as if the engine had rejected it before send.
            if !entry_allowed && item.meta.kind == TrackedOrderKind::EntryBid {
                let cid = &item.meta.client_order_id;
                self.core
                    .on_entry_post_only_rejected(item.meta.sym_idx, cid);
                self.strategy_order_kind.remove(cid);
                self.pending_cancels_by_client.remove(cid);
                continue;
            }
            if item.meta.kind == TrackedOrderKind::EntryBid && self.entry_cooldown_stagger_ms > 0 {
                let cooldown_now_ms = self.entry_cooldown_clock_ms;
                if let Some(prev_ms) = self
                    .last_entry_emit_ms
                    .get(item.meta.sym_idx)
                    .copied()
                    .flatten()
                {
                    let earliest_ms = prev_ms.saturating_add(self.entry_cooldown_stagger_ms);
                    if cooldown_now_ms < earliest_ms {
                        self.deferred_entry_bids.push_back(DeferredEntryBid {
                            release_at_ms: earliest_ms,
                            item,
                        });
                        continue;
                    }
                }
                if let Some(slot) = self.last_entry_emit_ms.get_mut(item.meta.sym_idx) {
                    *slot = Some(cooldown_now_ms);
                }
            }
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
        intents
    }
    fn run_minute_close(
        &mut self,
        committed_close_ms: i64,
        now_ms: i64,
        trigger_source: &'static str,
        emitted: &mut Vec<PendingEmittedIntent>,
        ledger: Option<&dyn LedgerReadView>,
        account: Option<&AccountView>,
    ) {
        match self.core.on_minute_close(committed_close_ms, now_ms) {
            Ok(actions) => {
                if let Some(shadow) = self.core.last_shadow_dual_liq_snapshot() {
                    self.emit_shadow_telemetry_if_active(
                        shadow,
                        trigger_source,
                        Some(committed_close_ms),
                    );
                }
                self.translate_actions(actions, emitted, ledger, account);
            }
            Err(err) => {
                error!(
                    strategy = %self.name,
                    trigger_source,
                    error = %err,
                    "on_minute_close failed"
                );
            }
        }
    }

    fn handle_market_event(
        &mut self,
        event: &MarketEvent,
        account: &AccountView,
        book: Option<L2BookView<'_>>,
        ledger: Option<&dyn LedgerReadView>,
    ) -> Vec<OrderIntent> {
        if let MarketEvent::Liquidation(liq) = event {
            // Purely observational shadow consumer: return immediately before ledger sweeps,
            // clock advances, `finalize_batch` (preserving deferred `buffered_intents`), or
            // state persistence flushes so liquidation traffic has provably zero trading impact.
            let venue = match liq.source_venue {
                Some(VenueId::BINANCE_FUTURES) => Some(LiquidationVenue::BinanceUsdm),
                Some(VenueId::BYBIT_LINEAR) => Some(LiquidationVenue::BybitLinear),
                _ => None,
            };
            if let Some(venue) = venue {
                let raw_side = match liq.raw_side {
                    Side::Buy => RawLiquidationSide::Buy,
                    Side::Sell => RawLiquidationSide::Sell,
                };
                if is_long_liquidation(venue, raw_side) != liq.is_long_liquidation {
                    warn!(
                        strategy = %self.name,
                        symbol = %liq.symbol,
                        ?venue,
                        raw_side = ?liq.raw_side,
                        is_long_liquidation = liq.is_long_liquidation,
                        "dropping inconsistent LiquidationEvent side metadata"
                    );
                    return Vec::new();
                }
                let notional_usd = decimal_to_f64_fast(liq.price.0)
                    .zip(decimal_to_f64_fast(liq.quantity.0))
                    .map_or(0.0, |(px, qty)| px * qty);
                // PIT availability timestamp: take `max(exchange_publish, timestamp, local_receive)`
                // so neither exchange publish throttle lag (`E > bar_close`) nor network receive
                // delay across the minute close (`local_receive > bar_close` during grace flush)
                // can leak future observations into a closed minute's shadow snapshot.
                let pit_ts_us = liq
                    .timestamps
                    .exchange_publish
                    .map(|ts| ts.as_micros())
                    .max((liq.timestamp > 0).then_some(liq.timestamp))
                    .max(liq.timestamps.local_receive.map(|ts| ts.as_micros()))
                    .unwrap_or(0);
                if pit_ts_us > 0 {
                    let ts_ms = (pit_ts_us / 1_000) as i64;
                    self.on_liquidation_event(
                        liq.symbol.as_str(),
                        venue,
                        raw_side,
                        notional_usd,
                        ts_ms,
                    );
                    self.sample_completed_second_shadow_telemetry(ts_ms);
                    if self.core.has_micro_toxicity()
                        && liq
                            .source_venue
                            .is_none_or(|source| source == self.target_venue)
                    {
                        if let Some(sym_idx) = self.symbol_lookup.get(liq.symbol.as_str()) {
                            let normalized_side = if liq.is_long_liquidation {
                                RawLiquidationSide::Buy
                            } else {
                                RawLiquidationSide::Sell
                            };
                            let actions = self.core.on_micro_liquidation(MicroLiqInput {
                                sym_idx,
                                raw_side: normalized_side,
                                notional_usd,
                                ts_ms,
                            });
                            if self.core.micro_toxicity_mode()
                                == Some(MicroToxicityMode::ActiveBidGuard)
                                && !actions.is_empty()
                            {
                                let mut emitted = Vec::new();
                                self.translate_actions(
                                    actions,
                                    &mut emitted,
                                    ledger,
                                    Some(account),
                                );
                            }
                        }
                    }
                }
            }
            return Vec::new();
        }
        if let Some(recv_ms) = Self::event_local_receive_ms(event) {
            self.advance_cooldown_clock_ms(recv_ms);
        }
        if let Some(view) = ledger {
            self.capture_ledger_equity_baseline(view);
            self.sweep_stale_order_kinds(view);
        }
        let mut emitted = Vec::new();
        match event {
            MarketEvent::Bar(bar) => {
                let is_ref = bar
                    .source_venue
                    .is_some_and(|venue| venue != self.target_venue);
                if !is_ref && bar.interval_ms == 60_000 {
                    if let Some(sym_idx) = self.symbol_lookup.get(bar.symbol.as_str()) {
                        let open = decimal_to_f64_fast(bar.open.0).unwrap_or(f64::NAN);
                        let high = decimal_to_f64_fast(bar.high.0).unwrap_or(f64::NAN);
                        let low = decimal_to_f64_fast(bar.low.0).unwrap_or(f64::NAN);
                        let close = decimal_to_f64_fast(bar.close.0).unwrap_or(f64::NAN);
                        let turnover = bar
                            .quote_volume
                            .and_then(decimal_to_f64_fast)
                            .unwrap_or_else(|| {
                                decimal_to_f64_fast(bar.volume.0).unwrap_or(0.0) * close
                            });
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
                                    if let Some(view) = ledger {
                                        self.sweep_stale_order_kinds(view);
                                    }
                                    let now_ms = bar_close_ms
                                        .max(committed_close_ms)
                                        .max(self.last_known_now_ms);
                                    self.advance_clock_ms(now_ms);
                                    self.run_minute_close(
                                        committed_close_ms,
                                        now_ms,
                                        "bar_close",
                                        &mut emitted,
                                        ledger,
                                        Some(account),
                                    );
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
                    let is_ref = quote
                        .source_venue
                        .is_some_and(|venue| venue != self.target_venue);
                    if !is_ref {
                        let bid1 = decimal_to_f64_fast(quote.bid.price.0).unwrap_or(f64::NAN);
                        let ask1 = decimal_to_f64_fast(quote.ask.price.0).unwrap_or(f64::NAN);
                        self.core.on_quote(sym_idx, bid1, ask1);
                        if self.core.has_micro_toxicity() {
                            let bid1_qty = decimal_to_f64_fast(quote.bid.quantity.0).unwrap_or(0.0);
                            let ask1_qty = decimal_to_f64_fast(quote.ask.quantity.0).unwrap_or(0.0);
                            let ts_ms = self.pit_ts_ms(&quote.timestamps, quote.timestamp);
                            let actions = self.core.on_micro_bbo(PrimaryBboInput {
                                sym_idx,
                                bid1,
                                bid1_qty,
                                ask1,
                                ask1_qty,
                                ts_ms,
                            });
                            self.translate_actions(actions, &mut emitted, ledger, Some(account));
                        }
                    }
                }
            }
            MarketEvent::Snapshot(snap) => {
                if let Some(sym_idx) = self.symbol_lookup.get(snap.symbol.as_str()) {
                    let is_ref = snap
                        .source_venue
                        .is_some_and(|venue| venue != self.target_venue);
                    if !is_ref {
                        let best_bid = snap
                            .bids
                            .iter()
                            .filter(|l| l.quantity.0 > Decimal::ZERO)
                            .max_by_key(|l| l.price.0);
                        let best_ask = snap
                            .asks
                            .iter()
                            .filter(|l| l.quantity.0 > Decimal::ZERO)
                            .min_by_key(|l| l.price.0);
                        let bid1 = best_bid
                            .and_then(|l| decimal_to_f64_fast(l.price.0))
                            .unwrap_or(f64::NAN);
                        let ask1 = best_ask
                            .and_then(|l| decimal_to_f64_fast(l.price.0))
                            .unwrap_or(f64::NAN);
                        self.core.on_quote(sym_idx, bid1, ask1);
                        if self.core.has_micro_toxicity() {
                            let bid1_qty = best_bid
                                .and_then(|l| decimal_to_f64_fast(l.quantity.0))
                                .unwrap_or(0.0);
                            let ask1_qty = best_ask
                                .and_then(|l| decimal_to_f64_fast(l.quantity.0))
                                .unwrap_or(0.0);
                            let ts_ms = self.pit_ts_ms(&snap.timestamps, snap.timestamp);
                            let actions = self.core.on_micro_bbo(PrimaryBboInput {
                                sym_idx,
                                bid1,
                                bid1_qty,
                                ask1,
                                ask1_qty,
                                ts_ms,
                            });
                            self.translate_actions(actions, &mut emitted, ledger, Some(account));
                        }
                    }
                }
            }
            MarketEvent::Update(upd) => {
                if let Some(sym_idx) = self.symbol_lookup.get(upd.symbol.as_str()) {
                    let is_ref = upd
                        .source_venue
                        .is_some_and(|venue| venue != self.target_venue);
                    if !is_ref {
                        let matching_book = book.filter(|b| {
                            b.venue == self.target_venue && b.symbol.as_str() == upd.symbol.as_str()
                        });
                        if let Some(b) = matching_book {
                            let bid1 = b
                                .bid_prices
                                .first()
                                .and_then(|p| decimal_to_f64_fast(p.0))
                                .unwrap_or(f64::NAN);
                            let ask1 = b
                                .ask_prices
                                .first()
                                .and_then(|p| decimal_to_f64_fast(p.0))
                                .unwrap_or(f64::NAN);
                            self.core.on_quote(sym_idx, bid1, ask1);
                            if self.core.has_micro_toxicity() {
                                let bid1_qty = b
                                    .bid_quantities
                                    .first()
                                    .and_then(|q| decimal_to_f64_fast(q.0))
                                    .unwrap_or(0.0);
                                let ask1_qty = b
                                    .ask_quantities
                                    .first()
                                    .and_then(|q| decimal_to_f64_fast(q.0))
                                    .unwrap_or(0.0);
                                let ts_ms = self.pit_ts_ms(&upd.timestamps, upd.timestamp);
                                let actions = self.core.on_micro_bbo(PrimaryBboInput {
                                    sym_idx,
                                    bid1,
                                    bid1_qty,
                                    ask1,
                                    ask1_qty,
                                    ts_ms,
                                });
                                self.translate_actions(
                                    actions,
                                    &mut emitted,
                                    ledger,
                                    Some(account),
                                );
                            }
                        } else {
                            let best_bid = upd
                                .bids
                                .iter()
                                .filter(|l| l.quantity.0 > Decimal::ZERO)
                                .max_by_key(|l| l.price.0);
                            let best_ask = upd
                                .asks
                                .iter()
                                .filter(|l| l.quantity.0 > Decimal::ZERO)
                                .min_by_key(|l| l.price.0);
                            let bid1 = best_bid
                                .and_then(|l| decimal_to_f64_fast(l.price.0))
                                .unwrap_or(f64::NAN);
                            let ask1 = best_ask
                                .and_then(|l| decimal_to_f64_fast(l.price.0))
                                .unwrap_or(f64::NAN);
                            self.core.on_quote(sym_idx, bid1, ask1);
                        }
                    }
                }
            }
            MarketEvent::Trade(trade) => {
                if let Some(sym_idx) = self.symbol_lookup.get(trade.symbol.as_str()) {
                    let is_ref = trade
                        .source_venue
                        .is_some_and(|venue| venue != self.target_venue);
                    let px = decimal_to_f64_fast(trade.price.0).unwrap_or(f64::NAN);
                    let now_ms = (trade.timestamp / 1000) as i64;
                    if !is_ref {
                        self.advance_clock_ms(now_ms);
                        let actions = self.core.on_trade(sym_idx, px, now_ms);
                        self.translate_actions(actions, &mut emitted, ledger, Some(account));
                    }
                    if self.core.has_micro_toxicity() {
                        let qty = decimal_to_f64_fast(trade.quantity.0).unwrap_or(0.0);
                        let is_buy = match &trade.aggregate {
                            Some(agg) => !agg.is_buyer_maker,
                            None => matches!(trade.side, Side::Buy),
                        };
                        let ts_ms = self.pit_ts_ms(&trade.timestamps, trade.timestamp);
                        let actions = self.core.on_micro_trade(MicroTradeInput {
                            sym_idx,
                            price: px,
                            qty,
                            is_buy,
                            is_reference_venue: is_ref,
                            ts_ms,
                        });
                        self.translate_actions(actions, &mut emitted, ledger, Some(account));
                    }
                }
            }
            MarketEvent::TickerMeta(meta) => {
                if self.core.has_micro_toxicity()
                    && meta
                        .source_venue
                        .is_none_or(|venue| venue == self.target_venue)
                {
                    if let Some(sym_idx) = self.symbol_lookup.get(meta.symbol.as_str()) {
                        let ts_ms = self.pit_ts_ms(&meta.timestamps, meta.timestamp);
                        let actions = self.core.on_micro_ticker_meta(MicroTickerMetaInput {
                            sym_idx,
                            open_interest_usd: meta.open_interest_usd,
                            mark_price: meta.mark_price.and_then(|p| decimal_to_f64_fast(p.0)),
                            index_price: meta.index_price.and_then(|p| decimal_to_f64_fast(p.0)),
                            ts_ms,
                        });
                        self.translate_actions(actions, &mut emitted, ledger, Some(account));
                    }
                }
            }
            MarketEvent::Liquidation(_) | MarketEvent::Arbitrage(_) => {}
            MarketEvent::Disconnect {
                source_venue,
                symbol,
                reason,
                ..
            } => {
                self.handle_disconnect(*source_venue, symbol.as_ref(), reason, ledger);
                self.current_batch_meta.clear();
                self.flush_state_if_dirty();
                return Vec::new();
            }
        }
        self.finalize_batch(emitted)
    }

    fn handle_disconnect(
        &mut self,
        source_venue: Option<VenueId>,
        symbol: Option<&Symbol>,
        reason: &str,
        ledger: Option<&dyn LedgerReadView>,
    ) {
        if source_venue.is_some_and(|venue| venue != self.target_venue) {
            let ref_sym_idx = symbol
                .filter(|sym| !sym.as_str().is_empty())
                .and_then(|sym| self.symbol_lookup.get(sym.as_str()));
            if symbol.is_none_or(|sym| sym.as_str().is_empty()) || ref_sym_idx.is_some() {
                self.core.on_micro_disconnect(true, ref_sym_idx);
            }
            return;
        }
        let target_sym_idx = match symbol.filter(|sym| !sym.as_str().is_empty()) {
            Some(sym) => match self.symbol_lookup.get(sym.as_str()) {
                Some(idx) => Some(idx),
                None => return,
            },
            None => None,
        };
        self.core.on_micro_disconnect(false, target_sym_idx);

        let mut dropped_buffered = 0usize;
        let mut retained = VecDeque::with_capacity(self.buffered_intents.len());
        while let Some(item) = self.buffered_intents.pop_front() {
            let matches_scope = target_sym_idx.is_none_or(|idx| idx == item.meta.sym_idx);
            if matches_scope {
                dropped_buffered += 1;
                self.strategy_order_kind.remove(&item.meta.client_order_id);
                self.pending_cancels_by_client
                    .remove(&item.meta.client_order_id);
                if item.meta.kind == TrackedOrderKind::EntryBid {
                    let _ = self.core.on_order_canceled(
                        item.meta.sym_idx,
                        &item.meta.client_order_id,
                        self.last_known_now_ms,
                    );
                }
            } else {
                retained.push_back(item);
            }
        }
        self.buffered_intents = retained;

        let mut retained_deferred = VecDeque::with_capacity(self.deferred_entry_bids.len());
        while let Some(entry) = self.deferred_entry_bids.pop_front() {
            let matches_scope = target_sym_idx.is_none_or(|idx| idx == entry.item.meta.sym_idx);
            if matches_scope {
                dropped_buffered += 1;
                self.strategy_order_kind
                    .remove(&entry.item.meta.client_order_id);
                self.pending_cancels_by_client
                    .remove(&entry.item.meta.client_order_id);
                let _ = self.core.on_order_canceled(
                    entry.item.meta.sym_idx,
                    &entry.item.meta.client_order_id,
                    self.last_known_now_ms,
                );
            } else {
                retained_deferred.push_back(entry);
            }
        }
        self.deferred_entry_bids = retained_deferred;

        let mut queued_cancels = 0usize;
        let mut pending_pre_ack_cancels = 0usize;
        for (client_order_id, &(sym_idx, kind)) in &self.strategy_order_kind {
            if !target_sym_idx.is_none_or(|idx| idx == sym_idx) {
                continue;
            }
            if !matches!(kind, TrackedOrderKind::EntryBid | TrackedOrderKind::TpSell) {
                continue;
            }
            if let Some(order_id) =
                ledger.and_then(|view| view.order_id_for_client(client_order_id))
            {
                let still_open = ledger
                    .and_then(|view| view.order_info_by_id(order_id))
                    .is_none_or(|info| info.is_open);
                if still_open && !self.pending_cancel_order_ids.contains(order_id) {
                    self.pending_cancel_order_ids.push(order_id.clone());
                    queued_cancels += 1;
                }
            } else if self
                .pending_cancels_by_client
                .insert(client_order_id.clone())
            {
                pending_pre_ack_cancels += 1;
            }
        }

        warn!(
            strategy = %self.name,
            ?source_venue,
            symbol = symbol.map(Symbol::as_str).unwrap_or("*"),
            %reason,
            dropped_buffered,
            queued_cancels,
            pending_pre_ack_cancels,
            "GbdtWickStrategy handled MarketEvent::Disconnect by canceling resting orders"
        );
    }

    fn handle_clock(
        &mut self,
        timestamp: Timestamp,
        account: &AccountView,
        ledger: Option<&dyn LedgerReadView>,
    ) -> Vec<OrderIntent> {
        if let Some(view) = ledger {
            self.capture_ledger_equity_baseline(view);
            self.sweep_stale_order_kinds(view);
        }
        let now_ms = (timestamp / 1000) as i64;
        self.advance_clock_ms(now_ms);
        self.advance_cooldown_clock_ms(now_ms);
        self.sample_completed_second_shadow_telemetry(now_ms);
        let mut emitted = Vec::new();
        if !self.in_warmup {
            if let Some(committed_close_ms) = self.core.ring_mut().flush_if_grace_elapsed(now_ms) {
                if self.core.ring().is_ready() {
                    self.run_minute_close(
                        committed_close_ms,
                        now_ms,
                        "grace_flush",
                        &mut emitted,
                        ledger,
                        Some(account),
                    );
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
        self.handle_market_event(event, account, None, None)
    }

    fn on_market_event_with_context(
        &mut self,
        event: &MarketEvent,
        context: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.handle_market_event(event, context.account, context.book, context.ledger)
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
                if info.strategy_id != self.name || !info.locally_admitted {
                    return;
                }
                let Some(cid) = info.client_order_id else {
                    return;
                };
                let Some((sym_idx, kind)) =
                    self.strategy_order_kind.get(cid).copied().or_else(|| {
                        let idx = self.symbol_lookup.get(info.symbol.as_str())?;
                        let derived = TrackedOrderKind::from_order_terms(info.side, info.tif)?;
                        Some((idx, derived))
                    })
                else {
                    return;
                };
                let fill_px = decimal_to_f64_fast(price.0).unwrap_or(f64::NAN);
                let fill_qty = decimal_to_f64_fast(quantity.0).unwrap_or(f64::NAN);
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
                                    if let Some(exact_f64) = decimal_to_f64_fast(exact) {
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
                                    self.sync_equity_from_ledger_when_flat(ledger, now_ms);
                                } else if exact_after > Decimal::ZERO {
                                    if let Some(exact_f64) = decimal_to_f64_fast(exact_after) {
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
                if info.strategy_id != self.name || !info.locally_admitted {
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
                if info.strategy_id != self.name || !info.locally_admitted {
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
            ExecutionEvent::FeeCharged {
                order_id,
                timestamp,
                ..
            } => {
                let Some(info) = ledger.order_info_by_id(order_id) else {
                    return;
                };
                if info.strategy_id != self.name || !info.locally_admitted {
                    return;
                }
                let now_ms = (*timestamp / 1000) as i64;
                self.advance_clock_ms(now_ms);
                self.sync_equity_from_ledger_when_flat(ledger, now_ms);
            }
            ExecutionEvent::OrderCompleted { order_id, .. } => {
                if let Some(info) = ledger.order_info_by_id(order_id) {
                    if info.strategy_id == self.name && info.locally_admitted {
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
                self.sweep_stale_order_kinds(ledger);
                self.sync_equity_from_ledger_when_flat(ledger, now_ms);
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
        if self.core.has_micro_toxicity() {
            VenueScope::Cross
        } else {
            VenueScope::Single
        }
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
    use crate::config::{SymbolPrecision, ESTABLISHED_ALL_36};
    use crate::ring_buffer::WARMUP_BARS_REQUIRED;
    use crate::state::StrategyBV2PersistedState;
    use hft_model_runtime::gbdt::LIGHTGBM_ENSEMBLE_SCHEMA_V1;
    use ports::{AggregatedBar, BookLevel, LedgerOrderSummary, Position, TopOfBook};
    use rust_decimal::prelude::ToPrimitive;

    struct TestOrder {
        client_order_id: String,
        order_id: Option<OrderId>,
        strategy_id: String,
        symbol: Symbol,
        side: Side,
        tif: TimeInForce,
        reduce_only: bool,
        is_open: bool,
        locally_admitted: bool,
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
                    locally_admitted: true,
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
                    locally_admitted: true,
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

        fn mark_price(&mut self, sym: &Symbol, mark_px: Decimal) {
            if let Some(pos) = self.account.positions.get_mut(sym) {
                pos.unrealized_pnl = (mark_px - pos.avg_price.0) * pos.quantity.0;
            }
            self.account.unrealized_pnl = self
                .account
                .positions
                .values()
                .map(|p| p.unrealized_pnl)
                .sum();
        }

        fn deliver_fee(
            &mut self,
            strat: &mut GbdtWickStrategy,
            order_id: &OrderId,
            amount: Decimal,
            ts_ms: i64,
            fill_id: &str,
        ) {
            self.account.cash_balance -= amount;
            self.account.realized_pnl -= amount;
            strat.observe_execution_state_with_ledger(
                &ExecutionEvent::FeeCharged {
                    order_id: order_id.clone(),
                    amount,
                    timestamp: (ts_ms as u64) * 1000,
                    fill_id: fill_id.to_string(),
                },
                self,
            );
        }

        fn clear_orders_reconcile_snapshot(&mut self) {
            self.orders.clear();
            self.order_id_to_client.clear();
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
                locally_admitted: ord.locally_admitted,
            })
        }

        fn is_client_order_open(&self, client_order_id: &str) -> bool {
            self.orders.get(client_order_id).is_some_and(|o| o.is_open)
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
        let feature_names: Vec<String> = crate::features::FEATURE_NAMES.map(str::to_owned).to_vec();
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
            rolling_seed_scores_120: None,
        }
    }

    fn make_strategy(init_timestamp_ms: i64) -> GbdtWickStrategy {
        make_strategy_with_path(init_timestamp_ms, None)
    }

    fn make_strategy_with_path(
        init_timestamp_ms: i64,
        state_path: Option<PathBuf>,
    ) -> GbdtWickStrategy {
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
            state_path,
            init_timestamp_ms,
            micro_toxicity: None,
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
                exchange_publish: None,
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

    fn make_strategy_with_equity(
        init_timestamp_ms: i64,
        initial_equity_usd: f64,
    ) -> GbdtWickStrategy {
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
        let core_config = GbdtWickConfig::strategy_b_v2_default(precisions, initial_equity_usd);
        GbdtWickStrategy::new(GbdtWickStrategyConfig {
            name: "strategy-b-v2".to_string(),
            core_config,
            ensemble: test_ensemble(2.0),
            target_venue: VenueId::BYBIT_LINEAR,
            clock_interval_micros: DEFAULT_CLOCK_INTERVAL_MICROS,
            state_path: None,
            init_timestamp_ms,
            micro_toxicity: None,
        })
        .expect("strategy")
    }

    fn arm_all_36_bids(
        strat: &mut GbdtWickStrategy,
        ledger: &mut TestLedger,
        now_ms: i64,
    ) -> Vec<(OrderIntent, String)> {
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
            let batch = strat.on_market_event_with_context(
                &make_bar(sym, live_open_ms, Some(now_ms + 100)),
                &ledger.context(),
            );
            for intent in batch {
                let cid = strat
                    .intent_client_order_id(&intent)
                    .expect("emitted bid cid");
                ledger.submit(
                    cid.clone(),
                    intent.symbol.clone(),
                    intent.side,
                    intent.time_in_force,
                    false,
                );
                armed.push((intent, cid));
            }
        }
        armed
    }

    #[test]
    fn checkpoint_failure_suppresses_new_entries_and_allows_exits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let now_ms = 1_765_152_000_000_i64;
        let mut strat = make_strategy_with_path(now_ms, Some(path.clone()));
        std::fs::create_dir(&path).unwrap();
        strat.core.sync_equity_usd(999.0, now_ms);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        assert!(arm_all_36_bids(&mut strat, &mut ledger, now_ms).is_empty());
        assert_eq!(strat.core.armed_bid_count(), 0);
        assert!(strat.strategy_order_kind.is_empty());
        assert!(!strat.checkpoint.as_ref().unwrap().healthy());

        let path = dir.path().join("exit");
        let mut strat = make_strategy_with_path(now_ms, Some(path.clone()));
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let (bid, _, oid) = arm_btc_bid(&mut strat, &mut ledger, now_ms);
        std::fs::create_dir(&path).unwrap();
        strat.core.sync_equity_usd(999.0, now_ms);
        ledger.deliver_fill(
            &mut strat,
            &oid,
            bid.price.unwrap().0,
            bid.quantity.0,
            now_ms + 510,
            "entry",
        );
        let tp = strat.on_clock_with_ledger(((now_ms + 520) as u64) * 1000, &ledger);
        assert!(!strat.checkpoint.as_ref().unwrap().healthy());
        assert_eq!(tp.len(), 1);
        assert!(strat.intent_is_reduce_only(&tp[0]));
    }

    #[test]
    fn checkpoint_emergency_halt_is_durable_before_callback_returns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let now_ms = 1_765_152_000_000_i64;
        let mut strat = make_strategy_with_path(now_ms, Some(path.clone()));
        strat.core.sync_equity_usd(100.0, now_ms);
        assert!(strat.finalize_batch(vec![]).is_empty());
        let saved = StrategyBV2PersistedState::load_from_path(&path)
            .unwrap()
            .unwrap();
        assert!(saved.emergency_max_dd_halted && saved.daily_kill_halted);
        drop(strat);
        let restarted = make_strategy_with_path(now_ms, Some(path));
        assert!(restarted.core.is_emergency_max_dd_halted());
        assert!(restarted.core.is_daily_kill_halted());
    }

    /// Run in release mode on the same local filesystem for both revisions.
    #[test]
    #[ignore = "manual checkpoint latency benchmark with filesystem sync"]
    fn checkpoint_entry_latency() {
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let now_ms = 1_765_152_000_000_i64;
        let mut samples = Vec::new();
        let mut drain_ns = 0;
        let mut safety = Vec::new();
        for round in 0..20 {
            let path = dir.path().join(format!("state-{round}.json"));
            let mut strat = make_strategy_with_path(now_ms, Some(path.clone()));
            let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
            let armed = arm_all_36_bids(&mut strat, &mut ledger, now_ms);
            assert_eq!(armed.len(), 36);
            for (bid, cid) in armed {
                let oid = OrderId(format!("bid-{}", bid.symbol.as_str()));
                ledger.bind_order_new(&mut strat, oid.clone(), cid, &bid, now_ms + 500);
                let id = format!("fill-{}", bid.symbol.as_str());
                let start = Instant::now();
                ledger.deliver_fill(
                    &mut strat,
                    &oid,
                    bid.price.unwrap().0,
                    bid.quantity.0,
                    now_ms + 510,
                    &id,
                );
                samples.push(start.elapsed().as_nanos());
            }
            let expected = strat.core.persisted_state();
            assert_eq!(expected.rolling_q50.len(), 25 + 36);
            let start = Instant::now();
            drop(strat);
            drain_ns += start.elapsed().as_nanos();
            let saved = StrategyBV2PersistedState::load_from_path(&path)
                .unwrap()
                .unwrap();
            assert_eq!(saved.rolling_q50.len(), expected.rolling_q50.len());
            assert!(saved
                .rolling_q50
                .iter()
                .zip(&expected.rolling_q50)
                .all(|(a, b)| (a - b).abs() < 1e-12));
            let mut strat = make_strategy_with_path(now_ms, Some(path.clone()));
            for step in 1..=10 {
                strat.core.sync_equity_usd(1000.0 - f64::from(step), now_ms);
                let start = Instant::now();
                strat.flush_state_if_dirty();
                safety.push(start.elapsed().as_nanos());
                let saved = StrategyBV2PersistedState::load_from_path(&path)
                    .unwrap()
                    .unwrap();
                assert_eq!(saved.equity_usd, Some(1000.0 - f64::from(step)));
            }
        }
        samples.sort_unstable();
        safety.sort_unstable();
        let total = samples.iter().sum::<u128>() + drain_ns;
        println!("entry_n={} p50_ns={} p99_ns={} max_ns={} drain_inclusive_fills_per_sec={} safety_n={} safety_p50_ns={} safety_p99_ns={}",
            samples.len(), samples[samples.len()/2], samples[samples.len()*99/100], samples.last().unwrap(),
            samples.len() as u128 * 1_000_000_000 / total,
            safety.len(), safety[safety.len()/2], safety[safety.len()*99/100]);
    }

    fn bind_and_fill_slot(
        strat: &mut GbdtWickStrategy,
        ledger: &mut TestLedger,
        armed: &[(OrderIntent, String)],
        sym_name: &str,
        entry_px: Decimal,
        ts_ms: i64,
    ) -> (OrderId, OrderId, Decimal) {
        let (bid, cid) = armed
            .iter()
            .find(|(i, _)| i.symbol == Symbol::new(sym_name))
            .expect("armed bid");
        let bid_oid = OrderId(format!("bid-{sym_name}"));
        ledger.bind_order_new(strat, bid_oid.clone(), cid.clone(), bid, ts_ms);
        ledger.deliver_fill(
            strat,
            &bid_oid,
            entry_px,
            bid.quantity.0,
            ts_ms + 10,
            &format!("entry-{sym_name}"),
        );
        ledger.deliver_complete(strat, &bid_oid, entry_px, bid.quantity.0, ts_ms + 11);
        let tp_batch = strat.on_clock_with_ledger(((ts_ms + 20) as u64) * 1000, ledger);
        let tp = tp_batch
            .iter()
            .find(|i| i.symbol == Symbol::new(sym_name) && i.side == Side::Sell)
            .expect("tp sell");
        let tp_cid = strat.intent_client_order_id(tp).expect("tp cid");
        let tp_oid = OrderId(format!("tp-{sym_name}"));
        ledger.bind_order_new(strat, tp_oid.clone(), tp_cid, tp, ts_ms + 30);
        (bid_oid, tp_oid, bid.quantity.0)
    }

    #[test]
    fn concurrent_slot_unrealized_drawdown_never_trips_daily_kill_on_winning_tp_close() {
        // P1-1(a): 4 concurrent $250 slots; mark ETH/SOL/BNB down -7.5% while BTC closes at TP (+$5.10).
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy_with_equity(now_ms, 1_000.0);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let armed = arm_all_36_bids(&mut strat, &mut ledger, now_ms);

        let (_, btc_tp, btc_qty) = bind_and_fill_slot(
            &mut strat,
            &mut ledger,
            &armed,
            "BTCUSDT",
            Decimal::from(98),
            now_ms + 1_000,
        );
        let (_, _eth_tp, _) = bind_and_fill_slot(
            &mut strat,
            &mut ledger,
            &armed,
            "ETHUSDT",
            Decimal::from(98),
            now_ms + 1_100,
        );
        let (_, _sol_tp, _) = bind_and_fill_slot(
            &mut strat,
            &mut ledger,
            &armed,
            "SOLUSDT",
            Decimal::from(98),
            now_ms + 1_200,
        );
        let (_, _bnb_tp, _) = bind_and_fill_slot(
            &mut strat,
            &mut ledger,
            &armed,
            "BNBUSDT",
            Decimal::from(98),
            now_ms + 1_300,
        );

        // Mark ETH/SOL/BNB down -7.5% (90.65 vs 98.00) -> whole-account MTM equity drops < $950!
        let down_px = Decimal::new(9065, 2);
        for sym in ["ETHUSDT", "SOLUSDT", "BNBUSDT"] {
            ledger.mark_price(&Symbol::new(sym), down_px);
        }
        assert!(ledger.equity() < Decimal::from(950));

        // Close BTC at TP (100.00 -> +$5.10 gross profit) while other 3 slots remain open.
        ledger.deliver_fill(
            &mut strat,
            &btc_tp,
            Decimal::from(100),
            btc_qty,
            now_ms + 2_000,
            "btc-tp-win",
        );
        ledger.deliver_complete(
            &mut strat,
            &btc_tp,
            Decimal::from(100),
            btc_qty,
            now_ms + 2_001,
        );

        assert!(
            !strat.core().is_daily_kill_halted(),
            "winning BTC TP close must NOT trip daily_kill_halted from other slots' unrealized drawdown (core_eq={})",
            strat.core().equity_usd()
        );
        assert!(strat.core().equity_usd() > 1_000.0);
    }

    #[test]
    fn concurrent_slot_transient_unrealized_spike_never_trips_emergency_dd_on_all_winners() {
        // P1-1(b): 4/4 winning trades where ETH/SOL/BNB transiently mark +28% while BTC closes at TP.
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy_with_equity(now_ms, 1_000.0);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let armed = arm_all_36_bids(&mut strat, &mut ledger, now_ms);

        let (_, btc_tp, btc_qty) = bind_and_fill_slot(
            &mut strat,
            &mut ledger,
            &armed,
            "BTCUSDT",
            Decimal::from(98),
            now_ms + 1_000,
        );
        let (_, eth_tp, eth_qty) = bind_and_fill_slot(
            &mut strat,
            &mut ledger,
            &armed,
            "ETHUSDT",
            Decimal::from(98),
            now_ms + 1_100,
        );
        let (_, sol_tp, sol_qty) = bind_and_fill_slot(
            &mut strat,
            &mut ledger,
            &armed,
            "SOLUSDT",
            Decimal::from(98),
            now_ms + 1_200,
        );
        let (_, bnb_tp, bnb_qty) = bind_and_fill_slot(
            &mut strat,
            &mut ledger,
            &armed,
            "BNBUSDT",
            Decimal::from(98),
            now_ms + 1_300,
        );

        // Transient +28% unrealized mark on ETH/SOL/BNB (125.44 vs 98.00) -> MTM equity > $1,210!
        let spike_px = Decimal::new(12544, 2);
        for sym in ["ETHUSDT", "SOLUSDT", "BNBUSDT"] {
            ledger.mark_price(&Symbol::new(sym), spike_px);
        }
        assert!(ledger.equity() > Decimal::from(1_200));

        // Close all 4 slots profitably at TP (100.00 -> +$20.40 total gross realized profit).
        for (idx, (tp_oid, qty)) in [
            (btc_tp, btc_qty),
            (eth_tp, eth_qty),
            (sol_tp, sol_qty),
            (bnb_tp, bnb_qty),
        ]
        .into_iter()
        .enumerate()
        {
            let ts = now_ms + 2_000 + (idx as i64) * 100;
            ledger.deliver_fill(
                &mut strat,
                &tp_oid,
                Decimal::from(100),
                qty,
                ts,
                &format!("tp-win-{idx}"),
            );
            ledger.deliver_complete(&mut strat, &tp_oid, Decimal::from(100), qty, ts + 1);
        }

        assert_eq!(strat.core().open_position_count(), 0);
        assert!(
            !strat.core().is_emergency_max_dd_halted(),
            "4/4 winning trades must NEVER trip emergency_max_dd_halted (peak={}, eq={})",
            strat.core().peak_usd(),
            strat.core().equity_usd()
        );
        assert!(
            strat.core().peak_usd() < 1_050.0,
            "peak_usd must not be inflated by transient unrealized gains, got {}",
            strat.core().peak_usd()
        );
        assert!((strat.core().equity_usd() - 1_020.4).abs() < 1e-6);
    }

    #[test]
    fn persisted_profit_restart_preserves_signed_offset_without_emergency_halt() {
        // P1-1(c): Persisted-profit restart (core_eq=1200, ledger_eq=1000) closing a winning trade.
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy_with_equity(now_ms, 1_200.0);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let armed = arm_all_36_bids(&mut strat, &mut ledger, now_ms);

        let (_, btc_tp, btc_qty) = bind_and_fill_slot(
            &mut strat,
            &mut ledger,
            &armed,
            "BTCUSDT",
            Decimal::from(98),
            now_ms + 1_000,
        );
        ledger.deliver_fill(
            &mut strat,
            &btc_tp,
            Decimal::from(100),
            btc_qty,
            now_ms + 2_000,
            "persisted-profit-win",
        );
        ledger.deliver_complete(
            &mut strat,
            &btc_tp,
            Decimal::from(100),
            btc_qty,
            now_ms + 2_001,
        );

        let expected_profit = (Decimal::from(2) * btc_qty).to_f64().unwrap();
        assert!(!strat.core().is_emergency_max_dd_halted());
        assert!(!strat.core().is_daily_kill_halted());
        assert!(
            (strat.core().equity_usd() - (1_200.0 + expected_profit)).abs() < 1e-6,
            "core_eq must advance cleanly from 1200.0 by +{expected_profit}, got {}",
            strat.core().equity_usd()
        );
    }

    #[test]
    fn fill_followed_by_fee_charged_reconciles_with_zero_fee_drift() {
        // P1-1(d): [Fill, FeeCharged($0.50)] sequence -> zero fee drift between ledger and core.
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy_with_equity(now_ms, 1_000.0);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let armed = arm_all_36_bids(&mut strat, &mut ledger, now_ms);

        let (_, btc_tp, btc_qty) = bind_and_fill_slot(
            &mut strat,
            &mut ledger,
            &armed,
            "BTCUSDT",
            Decimal::from(98),
            now_ms + 1_000,
        );
        ledger.deliver_fill(
            &mut strat,
            &btc_tp,
            Decimal::from(100),
            btc_qty,
            now_ms + 2_000,
            "tp-fill-before-fee",
        );
        ledger.deliver_complete(
            &mut strat,
            &btc_tp,
            Decimal::from(100),
            btc_qty,
            now_ms + 2_001,
        );
        ledger.deliver_fee(
            &mut strat,
            &btc_tp,
            Decimal::new(50, 2),
            now_ms + 2_002,
            "tp-fill-before-fee",
        );

        let ledger_eq = ledger.equity().to_f64().unwrap();
        assert!(
            (strat.core().equity_usd() - ledger_eq).abs() < 1e-9,
            "expected zero fee drift after [Fill, FeeCharged($0.50)]: ledger={ledger_eq} core={}",
            strat.core().equity_usd()
        );
        assert!(!strat.core().is_daily_kill_halted());
        assert!(!strat.core().is_emergency_max_dd_halted());
    }

    #[test]
    fn early_balance_update_before_first_market_tick_preserves_suballocated_budget() {
        // P1-2(e): Early BalanceUpdate prior to first market/clock tick with initial_equity_usd=1000
        // on a $10,000 ledger must preserve equity_usd=1000, peak_usd=1000, and ~$250 slot sizing.
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy_with_equity(now_ms, 1_000.0);
        let mut ledger = TestLedger::with_cash(Decimal::from(10_000));

        // Deliver BalanceUpdate BEFORE any market bar or clock event (Binance private WS connect).
        strat.observe_execution_state_with_ledger(
            &ExecutionEvent::BalanceUpdate {
                asset: "USDT".to_string(),
                balance: Quantity(Decimal::from(10_000)),
                timestamp: (now_ms as u64) * 1000,
            },
            &ledger,
        );
        assert!((strat.core().equity_usd() - 1_000.0).abs() < 1e-9);
        assert!((strat.core().peak_usd() - 1_000.0).abs() < 1e-9);

        let armed = arm_all_36_bids(&mut strat, &mut ledger, now_ms + 60_000);
        let (btc_bid, _) = armed
            .iter()
            .find(|(i, _)| i.symbol == Symbol::new("BTCUSDT"))
            .expect("BTC bid");
        let notional = (btc_bid.price.unwrap().0 * btc_bid.quantity.0)
            .to_f64()
            .unwrap();
        assert!(
            (240.0..=250.5).contains(&notional),
            "first slot bid notional must stay ~$250 (not $2,500), got {notional}"
        );
    }

    #[test]
    fn resolve_exit_qty_does_not_invent_phantom_qty_when_ledger_is_flat_and_sweep_clears_reconciled_orders(
    ) {
        // P2-2 + P2-4: flat authoritative ledger returns None from resolve_exit_qty;
        // out-of-band ReconcileSnapshot clearing ledger orders sweeps stale strategy_order_kind.
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(now_ms);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let (_btc_bid, _btc_cid, _bid_oid) = arm_btc_bid(&mut strat, &mut ledger, now_ms);

        // Flat ledger (position_qty == 0) must return None, never fall back to core_qty.
        assert!(strat
            .resolve_exit_qty(0, 2.5, Some(&ledger), Some(ledger.account()))
            .is_none());
        // Legacy ledger=None mode still falls back to core_qty.
        assert_eq!(
            strat.resolve_exit_qty(0, 2.5, None, Some(ledger.account())),
            Some(Quantity(Decimal::new(25, 1)))
        );

        // Out-of-band ReconcileSnapshot clears all open orders in ledger -> next clock sweeps all stale entries.
        assert!(strat.tracked_order_kind_len() > 0);
        ledger.clear_orders_reconcile_snapshot();
        let _ = strat.on_clock_with_ledger(((now_ms + 1_000) as u64) * 1000, &ledger);
        assert_eq!(
            strat.tracked_order_kind_len(),
            0,
            "stale strategy_order_kind entries must be swept once no longer open in ledger"
        );
    }

    #[test]
    fn disconnect_cancels_resting_bound_and_pre_ack_orders_without_corrupting_ring() {
        let now_ms: i64 = 1_765_152_000_000;
        let mut strat = make_strategy(now_ms);
        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        let armed = arm_all_36_bids(&mut strat, &mut ledger, now_ms);

        let (btc_intent, btc_cid) = armed
            .iter()
            .find(|(intent, _)| intent.symbol == Symbol::new("BTCUSDT"))
            .expect("BTC bid")
            .clone();
        let (eth_intent, eth_cid) = armed
            .iter()
            .find(|(intent, _)| intent.symbol == Symbol::new("ETHUSDT"))
            .expect("ETH bid")
            .clone();
        let (sol_intent, sol_cid) = armed
            .iter()
            .find(|(intent, _)| intent.symbol == Symbol::new("SOLUSDT"))
            .expect("SOL bid")
            .clone();

        // Bind BTC and ETH orders as open on exchange; keep SOL pre-ack (not yet bound in ledger).
        let btc_oid = OrderId("oid-btc-disconnect".to_string());
        let eth_oid = OrderId("oid-eth-disconnect".to_string());
        ledger.bind_order_new(
            &mut strat,
            btc_oid.clone(),
            btc_cid,
            &btc_intent,
            now_ms + 50,
        );
        ledger.bind_order_new(
            &mut strat,
            eth_oid.clone(),
            eth_cid,
            &eth_intent,
            now_ms + 51,
        );
        let ring_close_before = strat.core().ring().last_committed_close_ms();
        let ring_ready_before = strat.core().ring().is_ready();

        // Unrelated venue disconnect must be ignored.
        let ctx = StrategyContext {
            account: ledger.account(),
            book: None,
            ledger: Some(&ledger),
        };
        let ignored = strat.on_market_event_with_context(
            &MarketEvent::Disconnect {
                reason: "other venue".to_string(),
                source_venue: Some(VenueId::BINANCE_FUTURES),
                symbol: None,
                connection_started_at: None,
            },
            &ctx,
        );
        assert!(ignored.is_empty());
        assert!(strat.drain_cancel_requests().is_empty());

        // Per-symbol BTC disconnect cancels only BTC resting order and emits no new intents.
        let out_btc = strat.on_market_event_with_context(
            &MarketEvent::Disconnect {
                reason: "bybit seq gap".to_string(),
                source_venue: Some(VenueId::BYBIT_LINEAR),
                symbol: Some(Symbol::new("BTCUSDT")),
                connection_started_at: None,
            },
            &ctx,
        );
        assert!(out_btc.is_empty());
        assert_eq!(strat.drain_cancel_requests(), vec![btc_oid]);

        // Whole-venue disconnect (including defensive empty symbol `Some("")`) cancels remaining
        // bound ETH order and marks pre-ack SOL order.
        let out_all = strat.on_market_event_with_context(
            &MarketEvent::Disconnect {
                reason: "ws dropped".to_string(),
                source_venue: Some(VenueId::BYBIT_LINEAR),
                symbol: Some(Symbol::new("")),
                connection_started_at: None,
            },
            &ctx,
        );
        assert!(out_all.is_empty());
        let cancels_all = strat.drain_cancel_requests();
        assert!(cancels_all.contains(&eth_oid));

        // When pre-ack SOL order receives a racing OrderNew, it is immediately queued for cancel.
        let sol_oid = OrderId("oid-sol-racing".to_string());
        ledger.bind_order_new(
            &mut strat,
            sol_oid.clone(),
            sol_cid,
            &sol_intent,
            now_ms + 100,
        );
        assert_eq!(strat.drain_cancel_requests(), vec![sol_oid]);

        // Deterministic bar ring buffer and readiness are untouched.
        assert_eq!(
            strat.core().ring().last_committed_close_ms(),
            ring_close_before
        );
        assert_eq!(strat.core().ring().is_ready(), ring_ready_before);
    }

    #[test]
    fn market_event_liquidation_is_strictly_shadow_only_and_enforces_pit_publish_time() {
        let base_open_ms: i64 = 1_797_000_000_000 - (1_797_000_000_000 % MINUTE_MS);
        let init_ms = base_open_ms + (WARMUP_BARS_REQUIRED as i64 + 1) * MINUTE_MS;
        let mut with_liq = make_strategy(init_ms);
        let mut baseline = make_strategy(init_ms);
        let ledger = TestLedger::with_cash(Decimal::from(1_000));

        // Seed fresh BBOs + 1445 warmup bars into both strategies identically.
        for sym in ESTABLISHED_ALL_36 {
            let q = make_quote(sym, Decimal::new(9995, 2), Decimal::new(10005, 2), init_ms);
            assert!(with_liq
                .on_market_event_with_context(&q, &ledger.context())
                .is_empty());
            assert!(baseline
                .on_market_event_with_context(&q, &ledger.context())
                .is_empty());
        }
        for step in 0..WARMUP_BARS_REQUIRED {
            let open_ms = base_open_ms + (step as i64) * MINUTE_MS;
            for sym in ESTABLISHED_ALL_36 {
                let bar = make_bar(sym, open_ms, None);
                assert!(with_liq
                    .on_market_event_with_context(&bar, &ledger.context())
                    .is_empty());
                assert!(baseline
                    .on_market_event_with_context(&bar, &ledger.context())
                    .is_empty());
            }
        }

        let live_open_ms = base_open_ms + (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
        let live_close_ms = live_open_ms + MINUTE_MS;
        let clock_before = with_liq.last_known_now_ms;

        // 1. Binance USD-M SELL = long liquidated ($2.0M, out-of-universe symbol still counts).
        let binance_long = MarketEvent::Liquidation(ports::LiquidationEvent {
            symbol: Symbol::new("1000000MOGUSDT"),
            timestamp: ((live_close_ms - 10_000) as u64) * 1_000,
            price: Price(Decimal::from(1)),
            quantity: Quantity(Decimal::from(2_000_000)),
            raw_side: Side::Sell,
            is_long_liquidation: true,
            source_venue: Some(VenueId::BINANCE_FUTURES),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(
                    ((live_close_ms - 10_000) as u64) * 1_000,
                )),
                exchange_trade: None,
                exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(
                    ((live_close_ms - 9_500) as u64) * 1_000,
                )),
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(
                    ((live_close_ms - 9_400) as u64) * 1_000,
                )),
            },
        });
        assert!(with_liq
            .on_market_event_with_context(&binance_long, &ledger.context())
            .is_empty());

        // 2. Bybit Linear Buy = long liquidated ($1.5M, in-universe BTCUSDT).
        let bybit_long = MarketEvent::Liquidation(ports::LiquidationEvent {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: ((live_close_ms - 5_000) as u64) * 1_000,
            price: Price(Decimal::from(100_000)),
            quantity: Quantity(Decimal::from(15)),
            raw_side: Side::Buy,
            is_long_liquidation: true,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(
                    ((live_close_ms - 5_000) as u64) * 1_000,
                )),
                exchange_trade: None,
                exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(
                    ((live_close_ms - 4_900) as u64) * 1_000,
                )),
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(
                    ((live_close_ms - 4_800) as u64) * 1_000,
                )),
            },
        });
        assert!(with_liq
            .on_market_event_with_context(&bybit_long, &ledger.context())
            .is_empty());

        // 3. Binance USD-M BUY = short liquidated ($50M) must be ignored.
        let binance_short = MarketEvent::Liquidation(ports::LiquidationEvent {
            symbol: Symbol::new("ETHUSDT"),
            timestamp: ((live_close_ms - 4_000) as u64) * 1_000,
            price: Price(Decimal::from(5_000)),
            quantity: Quantity(Decimal::from(10_000)),
            raw_side: Side::Buy,
            is_long_liquidation: false,
            source_venue: Some(VenueId::BINANCE_FUTURES),
            timestamps: Default::default(),
        });
        assert!(with_liq
            .on_market_event_with_context(&binance_short, &ledger.context())
            .is_empty());

        // 4. Inconsistent `is_long_liquidation` metadata must be rejected defensively.
        let inconsistent = MarketEvent::Liquidation(ports::LiquidationEvent {
            symbol: Symbol::new("SOLUSDT"),
            timestamp: ((live_close_ms - 3_000) as u64) * 1_000,
            price: Price(Decimal::from(100)),
            quantity: Quantity(Decimal::from(100_000)),
            raw_side: Side::Sell,
            is_long_liquidation: false,
            source_venue: Some(VenueId::BINANCE_FUTURES),
            timestamps: Default::default(),
        });
        assert!(with_liq
            .on_market_event_with_context(&inconsistent, &ledger.context())
            .is_empty());

        // 5. PIT publish-time guard: trade time `o.T` is 500ms before `live_close_ms`,
        //    but Binance published `E` 200ms AFTER `live_close_ms` (throttle lag). Must NOT
        //    leak into the `live_close_ms` minute-close shadow evaluation.
        let delayed_publish = MarketEvent::Liquidation(ports::LiquidationEvent {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: ((live_close_ms - 500) as u64) * 1_000,
            price: Price(Decimal::from(100_000)),
            quantity: Quantity(Decimal::from(90)),
            raw_side: Side::Sell,
            is_long_liquidation: true,
            source_venue: Some(VenueId::BINANCE_FUTURES),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(
                    ((live_close_ms - 500) as u64) * 1_000,
                )),
                exchange_trade: None,
                exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(
                    ((live_close_ms + 200) as u64) * 1_000,
                )),
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(
                    ((live_close_ms + 250) as u64) * 1_000,
                )),
            },
        });
        assert!(with_liq
            .on_market_event_with_context(&delayed_publish, &ledger.context())
            .is_empty());

        // 6. PIT receive-time guard: published 100ms BEFORE `live_close_ms`, but received over
        //    the network 250ms AFTER `live_close_ms` (during grace window). Must NOT leak into
        //    the `live_close_ms` shadow snapshot.
        let delayed_receive = MarketEvent::Liquidation(ports::LiquidationEvent {
            symbol: Symbol::new("ETHUSDT"),
            timestamp: ((live_close_ms - 200) as u64) * 1_000,
            price: Price(Decimal::from(5_000)),
            quantity: Quantity(Decimal::from(1_000)),
            raw_side: Side::Buy,
            is_long_liquidation: true,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(
                    ((live_close_ms - 200) as u64) * 1_000,
                )),
                exchange_trade: None,
                exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(
                    ((live_close_ms - 100) as u64) * 1_000,
                )),
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(
                    ((live_close_ms + 250) as u64) * 1_000,
                )),
            },
        });
        assert!(with_liq
            .on_market_event_with_context(&delayed_receive, &ledger.context())
            .is_empty());

        // Cross-venue liquidations must never advance strategy clock.
        assert_eq!(with_liq.last_known_now_ms, clock_before);

        // Close the live minute across all 36 symbols in both strategies and compare intents.
        let mut liq_intents = Vec::new();
        let mut base_intents = Vec::new();
        for sym in ESTABLISHED_ALL_36 {
            let bar = make_bar(sym, live_open_ms, Some(live_close_ms + 500));
            liq_intents.extend(with_liq.on_market_event_with_context(&bar, &ledger.context()));
            base_intents.extend(baseline.on_market_event_with_context(&bar, &ledger.context()));
        }

        assert!(
            !liq_intents.is_empty(),
            "warmed strategy should emit quotes"
        );
        assert_eq!(
            liq_intents.len(),
            base_intents.len(),
            "shadow liquidations must produce identical order count"
        );
        for (a, b) in liq_intents.iter().zip(base_intents.iter()) {
            assert_eq!(a.symbol, b.symbol);
            assert_eq!(a.side, b.side);
            assert_eq!(a.price, b.price);
            assert_eq!(a.quantity, b.quantity);
            assert_eq!(a.time_in_force, b.time_in_force);
        }

        let snap = with_liq
            .last_shadow_dual_liq_snapshot()
            .expect("shadow snapshot should be populated on minute close");
        assert!((snap.market_long_liq_60s_usd - 3_500_000.0).abs() < 1e-6);
        assert!((snap.max_symbol_long_liq_60s_usd - 1_500_000.0).abs() < 1e-6);
        assert!(snap.cond_dual_liq_60s);
        assert!(!snap.native_cb_active);
        assert!(snap.shadow_led_native_cb);
        assert_eq!(snap.shadow_lead_count, 1);

        // Both cross-close delayed events (`$9.0M` publish-lag + `$5.0M` receive-lag) belong to
        // the following minute's 60s window and must appear cleanly on the next minute close.
        let next_open_ms = live_open_ms + MINUTE_MS;
        let next_close_ms = next_open_ms + MINUTE_MS;
        for sym in ESTABLISHED_ALL_36 {
            let bar = make_bar(sym, next_open_ms, Some(next_close_ms + 500));
            let _ = with_liq.on_market_event_with_context(&bar, &ledger.context());
        }
        let next_snap = with_liq
            .last_shadow_dual_liq_snapshot()
            .expect("next minute shadow snapshot should be populated");
        assert!((next_snap.market_long_liq_60s_usd - 14_000_000.0).abs() < 1e-6);
        assert!((next_snap.max_symbol_long_liq_60s_usd - 9_000_000.0).abs() < 1e-6);
        assert!(next_snap.cond_dual_liq_60s);
    }

    #[test]
    fn dual_depth_deferred_bids_release_on_clock_and_cancel_locally_on_sibling_fill_or_disconnect()
    {
        let base_open_ms: i64 = 1_797_000_000_000 - (1_797_000_000_000 % MINUTE_MS);
        let init_ms = base_open_ms + (WARMUP_BARS_REQUIRED as i64 + 1) * MINUTE_MS;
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
        let mut core_cfg = GbdtWickConfig::strategy_b_v2_default(precisions, 1_000.0);
        core_cfg.dual_depth_routing = Some(crate::config::DualDepthRoutingPolicy::p2_all_regimes());
        let mut ensemble = test_ensemble(2.0);
        ensemble.rolling_seed_scores_120 = Some(vec![0.52; 25]);
        let mut strat = GbdtWickStrategy::new(GbdtWickStrategyConfig {
            name: "strategy-b-v2-dual-stagger".to_string(),
            core_config: core_cfg,
            ensemble,
            target_venue: VenueId::BYBIT_LINEAR,
            clock_interval_micros: DEFAULT_CLOCK_INTERVAL_MICROS,
            state_path: None,
            init_timestamp_ms: init_ms,
            micro_toxicity: None,
        })
        .expect("dual-depth strategy");
        strat.set_entry_cooldown_stagger_ms(150);

        let mut ledger = TestLedger::with_cash(Decimal::from(1_000));
        for sym in ESTABLISHED_ALL_36 {
            let q = make_quote(sym, Decimal::new(9995, 2), Decimal::new(10005, 2), init_ms);
            assert!(strat
                .on_market_event_with_context(&q, &ledger.context())
                .is_empty());
        }
        for step in 0..WARMUP_BARS_REQUIRED {
            let open_ms = base_open_ms + (step as i64) * MINUTE_MS;
            for sym in ESTABLISHED_ALL_36 {
                let bar = make_bar(sym, open_ms, None);
                assert!(strat
                    .on_market_event_with_context(&bar, &ledger.context())
                    .is_empty());
            }
        }

        // 1. Live bar close emits 36 primary 200bp bids immediately and defers 36 secondary 120bp bids.
        let live_open_ms = base_open_ms + (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
        let live_close_ms = live_open_ms + MINUTE_MS;
        let recv_ms = live_close_ms + 500;
        let mut emitted = Vec::new();
        for sym in ESTABLISHED_ALL_36 {
            let bar = make_bar(sym, live_open_ms, Some(recv_ms));
            emitted.extend(strat.on_market_event_with_context(&bar, &ledger.context()));
        }
        assert_eq!(emitted.len(), ESTABLISHED_ALL_36.len());
        assert!(emitted
            .iter()
            .all(|intent| intent.price == Some(Price(Decimal::from(98)))));
        assert_eq!(strat.deferred_entry_bids.len(), ESTABLISHED_ALL_36.len());

        // Bind BTC primary 200bp bid and fill it BEFORE the 150ms stagger elapses:
        // BTC's deferred 120bp sibling must be dropped locally (never emitted on clock!).
        let btc_idx = emitted
            .iter()
            .position(|intent| intent.symbol.as_str() == "BTCUSDT")
            .expect("BTC primary 200bp bid");
        let btc_primary = emitted[btc_idx].clone();
        let btc_cid = strat.current_batch_meta[btc_idx]
            .meta
            .client_order_id
            .clone();
        let btc_oid = OrderId("oid-btc-200".to_string());
        ledger.bind_order_new(
            &mut strat,
            btc_oid.clone(),
            btc_cid,
            &btc_primary,
            recv_ms + 10,
        );
        ledger.deliver_fill(
            &mut strat,
            &btc_oid,
            Decimal::from(98),
            btc_primary.quantity.0,
            recv_ms + 20,
            "fill-btc-200",
        );
        assert_eq!(
            strat.deferred_entry_bids.len(),
            ESTABLISHED_ALL_36.len() - 1,
            "BTC deferred 120bp sibling must be canceled locally on primary fill"
        );

        // 2. Symbol-scoped Disconnect on ETH drops ETH's deferred 120bp bid locally too.
        let disc_eth = MarketEvent::Disconnect {
            reason: "eth feed gap".to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Some(Symbol::new("ETHUSDT")),
            connection_started_at: None,
        };
        assert!(strat
            .on_market_event_with_context(&disc_eth, &ledger.context())
            .is_empty());
        assert_eq!(
            strat.deferred_entry_bids.len(),
            ESTABLISHED_ALL_36.len() - 2
        );

        // 3. Premature clock (+100ms < 150ms stagger) releases only BTC's TP sell (0 deferred 120bp bids).
        let early_clock = strat.on_clock_with_ledger(((recv_ms + 100) as u64) * 1_000, &ledger);
        assert!(
            early_clock.iter().all(|intent| intent.side == Side::Sell),
            "no deferred 120bp entry bids may release before stagger elapses"
        );
        assert!(
            early_clock
                .iter()
                .any(|intent| intent.symbol.as_str() == "BTCUSDT" && intent.side == Side::Sell),
            "filling BTC primary 200bp bid must emit TP sell"
        );

        // 4. Staggered clock (+200ms >= 150ms) releases ONLY the 34 remaining 120bp bids
        //    (neither BTC nor ETH is emitted).
        let released = strat.on_clock_with_ledger(((recv_ms + 200) as u64) * 1_000, &ledger);
        assert_eq!(released.len(), ESTABLISHED_ALL_36.len() - 2);
        assert!(released
            .iter()
            .all(|intent| intent.price == Some(Price(Decimal::new(9880, 2)))));
        assert!(released.iter().all(
            |intent| intent.symbol.as_str() != "BTCUSDT" && intent.symbol.as_str() != "ETHUSDT"
        ));
        assert!(strat.deferred_entry_bids.is_empty());
    }

    #[test]
    fn completed_second_clock_sampler_captures_intraminute_hawkes_onset_without_order_impact() {
        let base_open_ms: i64 = 1_797_000_000_000 - (1_797_000_000_000 % MINUTE_MS);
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
        let mut strat = GbdtWickStrategy::new(GbdtWickStrategyConfig {
            name: "hawkes-intraminute-sampler".to_string(),
            core_config: GbdtWickConfig::strategy_b_v2_default(precisions, 1_000.0),
            ensemble: test_ensemble(2.0),
            target_venue: VenueId::BYBIT_LINEAR,
            clock_interval_micros: DEFAULT_CLOCK_INTERVAL_MICROS,
            state_path: None,
            init_timestamp_ms: base_open_ms,
            micro_toxicity: None,
        })
        .expect("strategy");
        let ledger = TestLedger::with_cash(Decimal::from(1_000));

        // Single intra-minute $25k forced LONG liquidation burst at +10.2s (well below $3M 60s boxcar).
        let burst_ms = base_open_ms + 10_200;
        let liq_ev = MarketEvent::Liquidation(ports::LiquidationEvent {
            symbol: Symbol::new("BTCUSDT"),
            raw_side: Side::Sell,
            is_long_liquidation: true,
            price: Price(Decimal::new(50_000, 0)),
            quantity: Quantity(Decimal::new(5, 1)), // $25,000
            timestamp: (burst_ms as u64) * 1_000,
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(
                    (burst_ms as u64) * 1_000,
                )),
                exchange_trade: None,
                exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(
                    (burst_ms as u64) * 1_000,
                )),
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(
                    (burst_ms as u64) * 1_000,
                )),
            },
            source_venue: Some(VenueId::BINANCE_FUTURES),
        });
        assert!(strat
            .on_market_event_with_context(&liq_ev, &ledger.context())
            .is_empty());
        // In-progress second (+10.2s) has not completed yet -> zero lookahead, not logged yet.
        assert!(strat.last_logged_shadow_telemetry().is_none());

        // Clock advances to +11.1s (completed_sec = +10s) with NO further liquidations:
        // completed-second sampler captures the fast onset spike while emitting zero orders.
        let intents = strat.on_clock_with_ledger(((base_open_ms + 11_100) as u64) * 1_000, &ledger);
        assert!(intents.is_empty());
        let logged = strat
            .last_logged_shadow_telemetry()
            .expect("completed-second sampler must capture intra-minute Hawkes onset");
        assert!(!logged.cond_dual_liq_60s);
        assert!(!logged.native_cb_active);
        assert!(logged.market_hawkes_fast_1s_usd >= crate::HAWKES_TELEMETRY_LOG_USD_FLOOR);
        assert!(logged.hawkes_onset_ratio() > 1.25);

        // Contrast with minute-close (+60s): fast 0.8s intensity has already decayed near zero.
        let at_minute_end = strat
            .core()
            .shadow_dual_liq_snapshot(base_open_ms + MINUTE_MS);
        assert!(!at_minute_end.should_log_shadow_telemetry());

        // When native CB cooldown is active, per-second shadow telemetry must report
        // `native_cb_active == true` (matching `core.is_cb_active(now_ms)`).
        let mut persisted_cb = strat.core().persisted_state();
        persisted_cb.cb_blocked_until_ms = base_open_ms + 300_000;
        let tmp_state = std::env::temp_dir().join(format!(
            "gbdt_wick_hawkes_cb_state_{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp_state);
        persisted_cb
            .save_atomic(&tmp_state)
            .expect("persist cb state");
        let precisions_cb: Vec<SymbolPrecision> = ESTABLISHED_ALL_36
            .iter()
            .map(|sym| SymbolPrecision {
                symbol: (*sym).to_string(),
                tick_size: 0.01,
                qty_step: 0.01,
                min_order_qty: 0.01,
                min_notional_value: 5.0,
            })
            .collect();
        let mut strat_cb = GbdtWickStrategy::new(GbdtWickStrategyConfig {
            name: "hawkes-intraminute-cb-sampler".to_string(),
            core_config: GbdtWickConfig::strategy_b_v2_default(precisions_cb, 1_000.0),
            ensemble: test_ensemble(2.0),
            target_venue: VenueId::BYBIT_LINEAR,
            clock_interval_micros: DEFAULT_CLOCK_INTERVAL_MICROS,
            state_path: Some(tmp_state.clone()),
            init_timestamp_ms: base_open_ms,
            micro_toxicity: None,
        })
        .expect("cb strategy");
        let _ = std::fs::remove_file(&tmp_state);
        assert!(strat_cb
            .on_market_event_with_context(&liq_ev, &ledger.context())
            .is_empty());
        assert!(strat_cb
            .on_clock_with_ledger(((base_open_ms + 11_100) as u64) * 1_000, &ledger)
            .is_empty());
        let logged_cb = strat_cb
            .last_logged_shadow_telemetry()
            .expect("cb-active per-second telemetry must be captured");
        assert!(logged_cb.native_cb_active);
        assert!(
            !strat_cb
                .core()
                .shadow_dual_liq_snapshot(base_open_ms + 300_000)
                .native_cb_active
        );
    }
}
