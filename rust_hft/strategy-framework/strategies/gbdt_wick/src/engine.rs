use hft_model_runtime::batch::FrozenBatch;
use hft_model_runtime::gbdt::PreparedLightGbmEnsemble;

use crate::config::{GbdtWickConfig, SymbolPrecision, EXPECTED_SYMBOL_COUNT, FEATURE_COUNT};
use crate::dual_liq_shadow::{
    DualLiqShadowSnapshot, DualLiqShadowTracker, LiquidationVenue, RawLiquidationSide,
};
use crate::features::{
    compute_features_breaker_and_regime, CircuitBreakerSnapshot, MarketRegimeSnapshot,
};
use crate::micro_toxicity::{
    MicroLiqInput, MicroTickerMetaInput, MicroToxicityGuard, MicroToxicityMode,
    MicroToxicityTelemetry, MicroTradeInput, PrimaryBboInput,
};
use crate::quantize::{ceil_to_tick, quantize_entry_bid, quantize_ioc_sell_limit_px};
use crate::ring_buffer::MultiSymbolBarRing;
use crate::rolling_quantile::RollingQuantileGate;
use crate::state::{
    utc_day_index, utc_day_index_from_str, utc_day_string, StrategyBV2PersistedState,
    STATE_SCHEMA_VERSION_V1,
};
use crate::GbdtWickError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    Requote,
    CircuitBreaker,
    RiskHalt,
    CatastrophicSl,
    TtlTimeout,
    MaxConcurrentReached,
    ToxicFlow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    TpPassive,
    TpPostOnlyFallback,
    CatastrophicSl,
    TtlTimeout,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WickAction {
    PlacePostOnlyBid {
        client_order_id: String,
        symbol: String,
        sym_idx: usize,
        price: f64,
        qty: f64,
        notional_usd: f64,
        anchor_mid: f64,
        score: f64,
        threshold: f64,
    },
    PlacePostOnlyTpSell {
        client_order_id: String,
        symbol: String,
        sym_idx: usize,
        price: f64,
        qty: f64,
    },
    PlaceLimitIocSell {
        client_order_id: String,
        symbol: String,
        sym_idx: usize,
        price: f64,
        qty: f64,
        reason: ExitReason,
        attempt: u32,
        slippage_bps: f64,
    },
    CancelOrder {
        client_order_id: String,
        symbol: String,
        sym_idx: usize,
        reason: CancelReason,
    },
    EmitExitEscalation {
        symbol: String,
        sym_idx: usize,
        remaining_qty: f64,
        reason: ExitReason,
        attempts: u32,
    },
    WarnUnderAllocated {
        symbol: String,
        sym_idx: usize,
        quantized_notional_usd: f64,
        slot_notional_usd: f64,
        ratio: f64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClosedTradeSummary {
    pub symbol: String,
    pub sym_idx: usize,
    pub entry_px: f64,
    pub avg_exit_px: f64,
    pub filled_qty: f64,
    pub gross_pnl_usd: f64,
    pub fee_usd: f64,
    pub net_pnl_usd: f64,
    pub equity_after_usd: f64,
    pub reason: ExitReason,
}

pub const TP_CANCEL_ACK_TIMEOUT_MS: i64 = 5_000;
pub const TP_CANCEL_MAX_RETRIES: u32 = 3;
pub const TP_REARM_MAX_RETRIES: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OpenPositionSnapshot {
    pub fill_px: f64,
    pub initial_qty: f64,
    pub remaining_qty: f64,
    pub tp_px: f64,
    pub sl_px: f64,
    pub entry_ms: i64,
}

#[derive(Debug, Clone)]
struct ArmedBid {
    client_order_id: String,
    price: f64,
    qty: f64,
    cum_filled_qty: f64,
    anchor_mid: f64,
    score: f64,
}

#[derive(Debug, Clone)]
struct ActiveTpOrder {
    client_order_id: String,
    remaining_qty: f64,
}

#[derive(Debug, Clone)]
struct CancelingTpOrder {
    client_order_id: String,
    remaining_qty: f64,
    cancel_sent_ms: i64,
    cancel_reason: CancelReason,
    cancel_attempts: u32,
    escalated: bool,
}

#[derive(Debug, Clone)]
struct GatedIocExit {
    reason: ExitReason,
    base_slippage_bps: f64,
    fallback_px: f64,
}

#[derive(Debug, Clone)]
struct PendingIocExit {
    client_order_id: String,
    in_flight_order_ids: Vec<String>,
    reason: ExitReason,
    base_slippage_bps: f64,
    attempt: u32,
    next_retry_ms: i64,
    escalated: bool,
}

#[derive(Debug, Clone)]
struct OpenPosition {
    entry_order_id: String,
    fill_px: f64,
    total_entry_notional_usd: f64,
    initial_qty: f64,
    remaining_qty: f64,
    tp_px: f64,
    sl_px: f64,
    entry_ms: i64,
    tp_order: Option<ActiveTpOrder>,
    canceling_tp: Option<CancelingTpOrder>,
    tp_replace_pending: bool,
    tp_rearm_attempts: u32,
    pending_ioc_gate: Option<GatedIocExit>,
    pending_ioc: Option<PendingIocExit>,
    realized_exit_notional_usd: f64,
    realized_gross_pnl_usd: f64,
    realized_fee_usd: f64,
}

#[derive(Debug, Clone, Copy)]
struct QuoteState {
    bid1: f64,
    ask1: f64,
    last_px: f64,
}

impl Default for QuoteState {
    fn default() -> Self {
        Self {
            bid1: f64::NAN,
            ask1: f64::NAN,
            last_px: f64::NAN,
        }
    }
}

pub struct GbdtWickCore {
    config: GbdtWickConfig,
    precisions: Vec<SymbolPrecision>,
    model: Box<dyn FrozenBatch<FEATURE_COUNT, Input = f32> + Send + Sync>,
    model_sha256: String,
    ring: MultiSymbolBarRing,
    rolling_q50: RollingQuantileGate,
    quotes: Vec<QuoteState>,
    armed_bids: Vec<Option<ArmedBid>>,
    canceling_bids: Vec<Vec<ArmedBid>>,
    open_positions: Vec<Option<OpenPosition>>,
    equity_usd: f64,
    peak_usd: f64,
    day_utc: String,
    day_utc_index: i64,
    day_start_usd: f64,
    cb_blocked_until_ms: i64,
    daily_kill_halted: bool,
    emergency_max_dd_halted: bool,
    last_cb_snapshot: Option<CircuitBreakerSnapshot>,
    last_regime_snapshot: Option<MarketRegimeSnapshot>,
    dual_liq_shadow: DualLiqShadowTracker,
    last_shadow_dual_liq: Option<DualLiqShadowSnapshot>,
    micro_toxicity: Option<MicroToxicityGuard>,
    next_order_seq: u64,
    risk_dirty: bool,
    rolling_dirty: bool,
}

impl GbdtWickCore {
    pub fn new(
        config: GbdtWickConfig,
        ensemble: PreparedLightGbmEnsemble,
        now_ms: i64,
        persisted: Option<StrategyBV2PersistedState>,
    ) -> Result<Self, GbdtWickError> {
        config.validate()?;
        if ensemble.feature_names() != crate::features::FEATURE_NAMES {
            return Err(GbdtWickError::InvalidConfig(format!(
                "ensemble feature names or order differ from {}",
                crate::features::FEATURE_SCHEMA
            )));
        }

        let precisions = config.precision_by_symbol_index()?;
        let ring = MultiSymbolBarRing::new(config.symbols.clone(), config.grace_window_ms)?;

        let state = match persisted {
            Some(mut loaded) => {
                loaded.validate()?;
                let effective_equity = loaded.equity_usd.unwrap_or(config.initial_equity_usd);
                loaded.reconcile_on_load(
                    ensemble.model_sha256(),
                    ensemble.rolling_seed_scores(),
                    now_ms,
                    effective_equity,
                )?;
                loaded
            }
            None => StrategyBV2PersistedState::initial(
                ensemble.model_sha256(),
                ensemble.rolling_seed_scores(),
                now_ms,
                config.initial_equity_usd,
            )?,
        };
        state.validate()?;
        let rolling_q50 = RollingQuantileGate::new(&state.rolling_q50)?;
        let restored_equity = state.equity_usd.unwrap_or(config.initial_equity_usd);
        let n = config.symbols.len();

        let day_utc_index =
            utc_day_index_from_str(&state.day_utc).unwrap_or_else(|| utc_day_index(now_ms));

        Ok(Self {
            equity_usd: restored_equity,
            peak_usd: state.peak_usd.max(restored_equity),
            day_utc: state.day_utc,
            day_utc_index,
            day_start_usd: state.day_start_usd,
            cb_blocked_until_ms: state.cb_blocked_until_ms,
            daily_kill_halted: state.daily_kill_halted,
            emergency_max_dd_halted: state.emergency_max_dd_halted,
            config,
            precisions,
            model: Box::new(ensemble),
            model_sha256: state.model_sha256,
            ring,
            rolling_q50,
            quotes: vec![QuoteState::default(); n],
            armed_bids: vec![None; n],
            canceling_bids: vec![Vec::new(); n],
            open_positions: vec![None; n],
            last_cb_snapshot: None,
            last_regime_snapshot: None,
            dual_liq_shadow: DualLiqShadowTracker::default(),
            last_shadow_dual_liq: None,
            micro_toxicity: None,
            next_order_seq: 1,
            risk_dirty: false,
            rolling_dirty: false,
        })
    }

    pub fn config(&self) -> &GbdtWickConfig {
        &self.config
    }

    pub fn ring(&self) -> &MultiSymbolBarRing {
        &self.ring
    }

    pub fn ring_mut(&mut self) -> &mut MultiSymbolBarRing {
        &mut self.ring
    }

    pub fn rolling_q50(&self) -> &RollingQuantileGate {
        &self.rolling_q50
    }

    pub fn equity_usd(&self) -> f64 {
        self.equity_usd
    }

    pub fn peak_usd(&self) -> f64 {
        self.peak_usd
    }

    pub fn cb_blocked_until_ms(&self) -> i64 {
        self.cb_blocked_until_ms
    }

    pub fn is_cb_active(&self, now_ms: i64) -> bool {
        now_ms < self.cb_blocked_until_ms
    }

    pub fn is_daily_kill_halted(&self) -> bool {
        self.daily_kill_halted
    }

    pub fn is_emergency_max_dd_halted(&self) -> bool {
        self.emergency_max_dd_halted
    }

    pub fn last_cb_snapshot(&self) -> Option<CircuitBreakerSnapshot> {
        self.last_cb_snapshot
    }

    pub fn last_regime_snapshot(&self) -> Option<MarketRegimeSnapshot> {
        self.last_regime_snapshot
    }

    pub fn last_shadow_dual_liq_snapshot(&self) -> Option<DualLiqShadowSnapshot> {
        self.last_shadow_dual_liq
    }

    pub fn shadow_dual_liq_snapshot(&self, now_ms: i64) -> DualLiqShadowSnapshot {
        self.dual_liq_shadow.snapshot(now_ms)
    }

    pub fn shadow_symbol_would_suppress(&self, sym_idx: usize, now_ms: i64) -> bool {
        self.dual_liq_shadow.symbol_would_suppress(sym_idx, now_ms)
    }

    pub fn attach_micro_toxicity(&mut self, guard: MicroToxicityGuard) {
        self.micro_toxicity = Some(guard);
    }

    pub fn has_micro_toxicity(&self) -> bool {
        self.micro_toxicity.is_some()
    }

    pub fn micro_toxicity_mode(&self) -> Option<MicroToxicityMode> {
        self.micro_toxicity.as_ref().map(MicroToxicityGuard::mode)
    }

    pub fn micro_toxicity_telemetry(&self) -> Option<MicroToxicityTelemetry> {
        self.micro_toxicity
            .as_ref()
            .map(MicroToxicityGuard::telemetry)
    }

    pub fn micro_toxicity_live_features(&self, sym_idx: usize) -> Option<[f32; 18]> {
        self.micro_toxicity
            .as_ref()
            .and_then(|g| g.live_feature_snapshot(sym_idx))
    }

    pub fn on_micro_bbo(&mut self, input: PrimaryBboInput) -> Vec<WickAction> {
        let mut actions = Vec::new();
        let Some(guard) = self.micro_toxicity.as_mut() else {
            return actions;
        };
        if guard.on_primary_bbo(input) {
            self.check_armed_bid_toxicity_for(input.sym_idx, input.ts_ms, &mut actions);
        }
        actions
    }

    pub fn on_micro_trade(&mut self, input: MicroTradeInput) -> Vec<WickAction> {
        let mut actions = Vec::new();
        let Some(guard) = self.micro_toxicity.as_mut() else {
            return actions;
        };
        if guard.on_trade(input) {
            self.check_armed_bid_toxicity_for(input.sym_idx, input.ts_ms, &mut actions);
        }
        actions
    }

    pub fn on_micro_liquidation(&mut self, input: MicroLiqInput) -> Vec<WickAction> {
        let mut actions = Vec::new();
        let Some(guard) = self.micro_toxicity.as_mut() else {
            return actions;
        };
        if guard.on_liquidation(input) {
            self.check_armed_bid_toxicity_for(input.sym_idx, input.ts_ms, &mut actions);
        }
        actions
    }

    pub fn on_micro_ticker_meta(&mut self, input: MicroTickerMetaInput) -> Vec<WickAction> {
        let mut actions = Vec::new();
        let Some(guard) = self.micro_toxicity.as_mut() else {
            return actions;
        };
        if guard.on_ticker_meta(input) {
            self.check_armed_bid_toxicity_for(input.sym_idx, input.ts_ms, &mut actions);
        }
        actions
    }

    pub fn on_micro_disconnect(&mut self, is_reference_venue: bool, sym_idx: Option<usize>) {
        if let Some(guard) = self.micro_toxicity.as_mut() {
            guard.on_disconnect(is_reference_venue, sym_idx);
        }
    }

    fn check_armed_bid_toxicity_for(
        &mut self,
        trigger_sym_idx: usize,
        now_ms: i64,
        actions: &mut Vec<WickAction>,
    ) {
        let Some(btc_idx) = self
            .micro_toxicity
            .as_ref()
            .map(MicroToxicityGuard::btc_idx)
        else {
            return;
        };
        if trigger_sym_idx == btc_idx {
            for s in 0..self.armed_bids.len() {
                if self.armed_bids[s].is_none() {
                    continue;
                }
                let cancel = self
                    .micro_toxicity
                    .as_mut()
                    .is_some_and(|g| g.should_cancel_armed_bid(s, now_ms));
                if cancel {
                    self.cancel_armed_bid(s, CancelReason::ToxicFlow, actions);
                }
            }
        } else if self
            .armed_bids
            .get(trigger_sym_idx)
            .is_some_and(Option::is_some)
        {
            let cancel = self
                .micro_toxicity
                .as_mut()
                .is_some_and(|g| g.should_cancel_armed_bid(trigger_sym_idx, now_ms));
            if cancel {
                self.cancel_armed_bid(trigger_sym_idx, CancelReason::ToxicFlow, actions);
            }
        }
    }

    /// Record a raw venue liquidation event into the shadow-only dual-venue long-liquidation
    /// observer. Strictly observational: never alters quotes, orders, CB cooldowns, or persisted state.
    pub fn on_liquidation_event(
        &mut self,
        sym_idx: Option<usize>,
        venue: LiquidationVenue,
        raw_side: RawLiquidationSide,
        notional_usd: f64,
        ts_ms: i64,
    ) -> bool {
        self.dual_liq_shadow
            .record_liquidation(sym_idx, venue, raw_side, notional_usd, ts_ms)
    }

    pub fn open_position_count(&self) -> usize {
        self.open_positions.iter().filter(|p| p.is_some()).count()
    }

    pub fn armed_bid_count(&self) -> usize {
        self.armed_bids.iter().filter(|b| b.is_some()).count()
    }

    pub fn canceling_bid_count(&self) -> usize {
        self.canceling_bids.iter().map(Vec::len).sum()
    }

    pub fn day_utc(&self) -> &str {
        &self.day_utc
    }

    pub fn day_start_usd(&self) -> f64 {
        self.day_start_usd
    }

    pub fn open_position_snapshot(&self, sym_idx: usize) -> Option<OpenPositionSnapshot> {
        self.open_positions
            .get(sym_idx)?
            .as_ref()
            .map(|pos| OpenPositionSnapshot {
                fill_px: pos.fill_px,
                initial_qty: pos.initial_qty,
                remaining_qty: pos.remaining_qty,
                tp_px: pos.tp_px,
                sl_px: pos.sl_px,
                entry_ms: pos.entry_ms,
            })
    }

    pub fn state_dirty(&self) -> bool {
        self.risk_dirty || self.rolling_dirty
    }

    pub(crate) fn requires_durable_checkpoint(&self) -> bool {
        self.risk_dirty
    }

    pub fn take_state_if_dirty(&mut self) -> Option<StrategyBV2PersistedState> {
        if !self.state_dirty() {
            return None;
        }
        self.risk_dirty = false;
        self.rolling_dirty = false;
        Some(self.persisted_state())
    }

    pub fn persisted_state(&self) -> StrategyBV2PersistedState {
        StrategyBV2PersistedState {
            schema_version: STATE_SCHEMA_VERSION_V1.to_string(),
            model_sha256: self.model_sha256.clone(),
            rolling_q50: self.rolling_q50.as_vec(),
            cb_blocked_until_ms: self.cb_blocked_until_ms,
            emergency_max_dd_halted: self.emergency_max_dd_halted,
            daily_kill_halted: self.daily_kill_halted,
            day_utc: self.day_utc.clone(),
            day_start_usd: self.day_start_usd,
            peak_usd: self.peak_usd,
            equity_usd: Some(self.equity_usd),
        }
    }

    pub fn on_quote(&mut self, sym_idx: usize, bid1: f64, ask1: f64) {
        if let Some(q) = self.quotes.get_mut(sym_idx) {
            if bid1.is_finite() && bid1 > 0.0 {
                q.bid1 = bid1;
            }
            if ask1.is_finite() && ask1 > 0.0 {
                q.ask1 = ask1;
            }
        }
    }

    pub fn on_minute_close(
        &mut self,
        bar_close_ms: i64,
        now_ms: i64,
    ) -> Result<Vec<WickAction>, GbdtWickError> {
        self.check_utc_rollover_and_halts(now_ms);
        let mut actions = Vec::new();

        let Some((mut features, cb_snap, regime_snap)) =
            compute_features_breaker_and_regime(&self.ring, self.config.depth_bps, bar_close_ms)
        else {
            if self.daily_kill_halted || self.emergency_max_dd_halted {
                self.cancel_all_armed_bids(CancelReason::RiskHalt, &mut actions);
            }
            return Ok(actions);
        };

        self.last_cb_snapshot = Some(cb_snap);
        self.last_regime_snapshot = Some(regime_snap);
        if cb_snap.triggered {
            let next_until = bar_close_ms + self.config.cb_cooldown_ms;
            if next_until > self.cb_blocked_until_ms {
                self.cb_blocked_until_ms = next_until;
                self.risk_dirty = true;
            }
        }
        let native_cb_active = cb_snap.triggered
            || bar_close_ms < self.cb_blocked_until_ms
            || now_ms < self.cb_blocked_until_ms;
        let shadow_snap = self.dual_liq_shadow.evaluate_minute_close(
            bar_close_ms,
            self.config.cb_cooldown_ms,
            native_cb_active,
        );
        self.last_shadow_dual_liq = Some(shadow_snap);

        if self.daily_kill_halted || self.emergency_max_dd_halted {
            self.cancel_all_armed_bids(CancelReason::RiskHalt, &mut actions);
            return Ok(actions);
        }

        if cb_snap.triggered
            || bar_close_ms < self.cb_blocked_until_ms
            || now_ms < self.cb_blocked_until_ms
        {
            self.cancel_all_armed_bids(CancelReason::CircuitBreaker, &mut actions);
            return Ok(actions);
        }

        self.cancel_all_armed_bids(CancelReason::Requote, &mut actions);

        if self.open_position_count() >= self.config.max_concurrent {
            return Ok(actions);
        }

        let threshold = self.rolling_q50.threshold();
        let depth_frac = self.config.depth_bps * 1e-4;
        let regime_mult = self
            .config
            .regime_sizing
            .map_or(1.0, |policy| policy.multiplier_for(regime_snap.regime));
        let slot_notional_usd =
            (self.equity_usd / (self.config.max_concurrent as f64)) * regime_mult;

        // The feature frame is owned. Compact eligible rows in place, preserving
        // registration order and skipping every copy when all symbols are eligible.
        let mut active_syms = [0_usize; EXPECTED_SYMBOL_COUNT];
        let mut active_len = 0_usize;
        for (s, position) in self.open_positions.iter().enumerate() {
            if position.is_some() {
                continue;
            }
            if s != active_len {
                features[active_len] = features[s];
            }
            active_syms[active_len] = s;
            active_len += 1;
        }
        let mut active_scores = [0.0; EXPECTED_SYMBOL_COUNT];
        self.model
            .score_into(&features[..active_len], &mut active_scores[..active_len])
            .map_err(GbdtWickError::ModelInference)?;

        for i in 0..active_len {
            let s = active_syms[i];
            let scored = active_scores[i];
            if scored < threshold {
                continue;
            }

            let q = self.quotes[s];
            if !(q.bid1.is_finite() && q.ask1.is_finite() && q.bid1 > 0.0 && q.ask1 >= q.bid1) {
                continue;
            }
            if let Some(guard) = self.micro_toxicity.as_mut() {
                if guard.should_suppress_entry_bid(s, now_ms) {
                    continue;
                }
            }
            let anchor_mid = 0.5 * (q.bid1 + q.ask1);
            let raw_bid_px = anchor_mid * (1.0 - depth_frac);
            let quantized = match quantize_entry_bid(
                raw_bid_px,
                slot_notional_usd,
                &self.precisions[s],
                self.config.under_alloc_warn_ratio,
            ) {
                Ok(q_entry) => q_entry,
                Err(_) => continue,
            };

            if quantized.under_allocated {
                actions.push(WickAction::WarnUnderAllocated {
                    symbol: self.config.symbols[s].clone(),
                    sym_idx: s,
                    quantized_notional_usd: quantized.notional_usd,
                    slot_notional_usd,
                    ratio: quantized.allocation_ratio,
                });
            }

            let client_order_id = self.alloc_order_id("entry", s);
            self.armed_bids[s] = Some(ArmedBid {
                client_order_id: client_order_id.clone(),
                price: quantized.price,
                qty: quantized.qty,
                cum_filled_qty: 0.0,
                anchor_mid,
                score: scored,
            });
            actions.push(WickAction::PlacePostOnlyBid {
                client_order_id,
                symbol: self.config.symbols[s].clone(),
                sym_idx: s,
                price: quantized.price,
                qty: quantized.qty,
                notional_usd: quantized.notional_usd,
                anchor_mid,
                score: scored,
                threshold,
            });
        }

        Ok(actions)
    }

    pub fn on_trade(&mut self, sym_idx: usize, px: f64, now_ms: i64) -> Vec<WickAction> {
        let mut actions = Vec::new();
        if sym_idx >= self.quotes.len() || !px.is_finite() || px <= 0.0 {
            return actions;
        }
        self.quotes[sym_idx].last_px = px;

        let sl_action = match &mut self.open_positions[sym_idx] {
            Some(pos) if pos.pending_ioc.is_none() && px <= pos.sl_px => {
                if let Some(gated) = pos.pending_ioc_gate.as_mut() {
                    if gated.reason != ExitReason::CatastrophicSl {
                        gated.reason = ExitReason::CatastrophicSl;
                        gated.base_slippage_bps = self.config.sl_slippage_bps;
                        gated.fallback_px = px;
                    }
                    false
                } else {
                    true
                }
            }
            _ => false,
        };
        if !sl_action {
            return actions;
        }

        self.start_ioc_exit(
            IocExitRequest {
                sym_idx,
                reason: ExitReason::CatastrophicSl,
                tp_cancel_reason: CancelReason::CatastrophicSl,
                slippage_bps: self.config.sl_slippage_bps,
                fallback_px: px,
                now_ms,
            },
            &mut actions,
        );
        if self.micro_toxicity.is_some() {
            if let Some(guard) = self.micro_toxicity.as_mut() {
                guard.advance_to_ts(now_ms);
            }
            for s in 0..self.armed_bids.len() {
                if self.armed_bids[s].is_none() {
                    continue;
                }
                let cancel = self
                    .micro_toxicity
                    .as_mut()
                    .is_some_and(|g| g.should_cancel_armed_bid(s, now_ms));
                if cancel {
                    self.cancel_armed_bid(s, CancelReason::ToxicFlow, &mut actions);
                }
            }
        }

        actions
    }

    pub fn on_clock(&mut self, now_ms: i64) -> Vec<WickAction> {
        self.check_utc_rollover_and_halts(now_ms);
        let mut actions = Vec::new();

        for sym_idx in 0..self.open_positions.len() {
            let should_start_ttl = match &self.open_positions[sym_idx] {
                Some(pos) => {
                    pos.pending_ioc.is_none()
                        && pos.pending_ioc_gate.is_none()
                        && now_ms >= pos.entry_ms + self.config.ttl_ms
                }
                None => false,
            };
            if should_start_ttl {
                let fallback = self.open_positions[sym_idx]
                    .as_ref()
                    .map_or(0.0, |p| p.fill_px);
                self.start_ioc_exit(
                    IocExitRequest {
                        sym_idx,
                        reason: ExitReason::TtlTimeout,
                        tp_cancel_reason: CancelReason::TtlTimeout,
                        slippage_bps: self.config.ttl_slippage_bps,
                        fallback_px: fallback,
                        now_ms,
                    },
                    &mut actions,
                );
                continue;
            }

            let action_kind = match &self.open_positions[sym_idx] {
                None => continue,
                Some(pos) => {
                    if let Some(pending) = &pos.pending_ioc {
                        if pending.escalated || now_ms < pending.next_retry_ms {
                            None
                        } else if pending.attempt >= self.config.ioc_retry_max {
                            Some(ClockExitStep::EscalateIoc)
                        } else {
                            Some(ClockExitStep::RetryIoc)
                        }
                    } else if let Some(canceling) = &pos.canceling_tp {
                        if !canceling.escalated
                            && now_ms >= canceling.cancel_sent_ms + TP_CANCEL_ACK_TIMEOUT_MS
                        {
                            if canceling.cancel_attempts < TP_CANCEL_MAX_RETRIES {
                                Some(ClockExitStep::RetryTpCancel)
                            } else {
                                Some(ClockExitStep::EscalateTpCancel)
                            }
                        } else {
                            None
                        }
                    } else if pos.pending_ioc_gate.is_some() {
                        Some(ClockExitStep::ReleaseGatedIoc)
                    } else if pos.tp_replace_pending && pos.tp_order.is_none() {
                        Some(ClockExitStep::PlaceReplacementTp)
                    } else {
                        None
                    }
                }
            };

            match action_kind {
                None => {}
                Some(ClockExitStep::ReleaseGatedIoc) => {
                    self.release_gated_ioc_if_ready(sym_idx, now_ms, &mut actions);
                }
                Some(ClockExitStep::PlaceReplacementTp) => {
                    self.place_replacement_tp_if_ready(sym_idx, &mut actions);
                }
                Some(ClockExitStep::RetryTpCancel) => {
                    if let Some(pos) = self.open_positions[sym_idx].as_mut() {
                        if let Some(canceling) = pos.canceling_tp.as_mut() {
                            canceling.cancel_attempts += 1;
                            canceling.cancel_sent_ms = now_ms;
                            actions.push(WickAction::CancelOrder {
                                client_order_id: canceling.client_order_id.clone(),
                                symbol: self.config.symbols[sym_idx].clone(),
                                sym_idx,
                                reason: canceling.cancel_reason,
                            });
                        }
                    }
                }
                Some(ClockExitStep::EscalateTpCancel) => {
                    if let Some(pos) = self.open_positions[sym_idx].as_mut() {
                        let reason = pos
                            .pending_ioc_gate
                            .as_ref()
                            .map_or(ExitReason::TpPassive, |g| g.reason);
                        if let Some(canceling) = pos.canceling_tp.as_mut() {
                            canceling.escalated = true;
                            actions.push(WickAction::EmitExitEscalation {
                                symbol: self.config.symbols[sym_idx].clone(),
                                sym_idx,
                                remaining_qty: pos.remaining_qty,
                                reason,
                                attempts: canceling.cancel_attempts,
                            });
                        }
                    }
                }
                Some(ClockExitStep::RetryIoc) => {
                    let next_order_id = self.alloc_order_id("ioc_retry", sym_idx);
                    let ref_px = self.ioc_reference_price(
                        sym_idx,
                        self.open_positions[sym_idx]
                            .as_ref()
                            .map_or(0.0, |p| p.fill_px),
                    );
                    let tick = self.precisions[sym_idx].tick_size;
                    let cap_bps = self.config.ioc_slippage_cap_bps;
                    if let Some(pos) = self.open_positions[sym_idx].as_mut() {
                        if let Some(pending) = pos.pending_ioc.as_mut() {
                            pending.attempt += 1;
                            let slippage_bps = (pending.base_slippage_bps
                                + f64::from(pending.attempt) * self.config.ioc_retry_widen_bps)
                                .min(cap_bps);
                            let limit_px =
                                quantize_ioc_sell_limit_px(ref_px, slippage_bps, cap_bps, tick);
                            pending.client_order_id = next_order_id.clone();
                            pending.in_flight_order_ids.push(next_order_id.clone());
                            pending.next_retry_ms = now_ms + self.config.ioc_retry_interval_ms;
                            actions.push(WickAction::PlaceLimitIocSell {
                                client_order_id: next_order_id,
                                symbol: self.config.symbols[sym_idx].clone(),
                                sym_idx,
                                price: limit_px,
                                qty: pos.remaining_qty,
                                reason: pending.reason,
                                attempt: pending.attempt,
                                slippage_bps,
                            });
                        }
                    }
                }
                Some(ClockExitStep::EscalateIoc) => {
                    if let Some(pos) = self.open_positions[sym_idx].as_mut() {
                        if let Some(pending) = pos.pending_ioc.as_mut() {
                            pending.escalated = true;
                            actions.push(WickAction::EmitExitEscalation {
                                symbol: self.config.symbols[sym_idx].clone(),
                                sym_idx,
                                remaining_qty: pos.remaining_qty,
                                reason: pending.reason,
                                attempts: pending.attempt,
                            });
                        }
                    }
                }
            }
        }

        if self.micro_toxicity.is_some() {
            if let Some(guard) = self.micro_toxicity.as_mut() {
                guard.advance_to_ts(now_ms);
            }
            for s in 0..self.armed_bids.len() {
                if self.armed_bids[s].is_none() {
                    continue;
                }
                let cancel = self
                    .micro_toxicity
                    .as_mut()
                    .is_some_and(|g| g.should_cancel_armed_bid(s, now_ms));
                if cancel {
                    self.cancel_armed_bid(s, CancelReason::ToxicFlow, &mut actions);
                }
            }
        }

        actions
    }

    pub fn on_entry_fill(
        &mut self,
        sym_idx: usize,
        client_order_id: &str,
        fill_px: f64,
        filled_qty: f64,
        now_ms: i64,
    ) -> Result<Vec<WickAction>, GbdtWickError> {
        if sym_idx >= self.armed_bids.len() {
            return Err(GbdtWickError::InvalidExecutionEvent(format!(
                "sym_idx {sym_idx} out of range"
            )));
        }
        if !fill_px.is_finite() || fill_px <= 0.0 || !filled_qty.is_finite() || filled_qty <= 0.0 {
            return Err(GbdtWickError::InvalidExecutionEvent(format!(
                "invalid entry fill fill_px={fill_px} filled_qty={filled_qty}"
            )));
        }

        // Subsequent partial-fill clip on the SAME entry order: accumulate VWAP & qty cleanly,
        // never duplicate rolling_q50, and cancel/replace resting TP SELL for updated cumulative qty.
        if let Some(existing_entry_id) = self.open_positions[sym_idx]
            .as_ref()
            .map(|p| p.entry_order_id.as_str())
        {
            if existing_entry_id != client_order_id {
                return Err(GbdtWickError::InvalidExecutionEvent(format!(
                    "symbol {} already has an open position from '{existing_entry_id}' (got '{client_order_id}')",
                    self.config.symbols[sym_idx]
                )));
            }

            let mut actions = Vec::new();
            let mut need_immediate_tp = false;
            let total_filled_qty = {
                let pos = self.open_positions[sym_idx]
                    .as_mut()
                    .expect("checked open pos");
                pos.total_entry_notional_usd += fill_px * filled_qty;
                pos.initial_qty += filled_qty;
                pos.remaining_qty += filled_qty;
                pos.fill_px = pos.total_entry_notional_usd / pos.initial_qty;
                pos.sl_px = pos.fill_px * (1.0 - self.config.catastrophic_sl_bps * 1e-4);

                if pos.pending_ioc.is_none() && pos.pending_ioc_gate.is_none() {
                    if let Some(old_tp) = pos.tp_order.take() {
                        actions.push(WickAction::CancelOrder {
                            client_order_id: old_tp.client_order_id.clone(),
                            symbol: self.config.symbols[sym_idx].clone(),
                            sym_idx,
                            reason: CancelReason::Requote,
                        });
                        pos.canceling_tp = Some(CancelingTpOrder {
                            client_order_id: old_tp.client_order_id,
                            remaining_qty: old_tp.remaining_qty,
                            cancel_sent_ms: now_ms,
                            cancel_reason: CancelReason::Requote,
                            cancel_attempts: 1,
                            escalated: false,
                        });
                        pos.tp_replace_pending = true;
                    } else if pos.canceling_tp.is_some() {
                        pos.tp_replace_pending = true;
                    } else {
                        need_immediate_tp = true;
                    }
                }
                pos.initial_qty
            };

            if let Some(bid) = self.armed_bids[sym_idx].as_mut() {
                if bid.client_order_id == client_order_id {
                    bid.cum_filled_qty += filled_qty;
                    if bid.cum_filled_qty + 1e-12 >= bid.qty || total_filled_qty + 1e-12 >= bid.qty
                    {
                        self.armed_bids[sym_idx] = None;
                    }
                }
            }
            for bid in &mut self.canceling_bids[sym_idx] {
                if bid.client_order_id == client_order_id {
                    bid.cum_filled_qty += filled_qty;
                }
            }
            self.canceling_bids[sym_idx].retain(|b| {
                !(b.client_order_id == client_order_id
                    && (b.cum_filled_qty + 1e-12 >= b.qty || total_filled_qty + 1e-12 >= b.qty))
            });

            if need_immediate_tp {
                self.place_tp_order_for_open_position(sym_idx, &mut actions);
            }

            return Ok(actions);
        }

        // First clip for this symbol: match active armed_bids OR in-flight canceling_bids (cancel-race!).
        let (armed, from_canceling, first_fill_of_order) = if self.armed_bids[sym_idx]
            .as_ref()
            .is_some_and(|b| b.client_order_id == client_order_id)
        {
            let (bid, first_fill) = {
                let bid = self.armed_bids[sym_idx].as_mut().expect("checked");
                let first_fill = bid.cum_filled_qty <= 1e-12;
                bid.cum_filled_qty += filled_qty;
                (bid.clone(), first_fill)
            };
            if bid.cum_filled_qty + 1e-12 >= bid.qty {
                self.armed_bids[sym_idx] = None;
            }
            (bid, false, first_fill)
        } else if let Some(idx) = self.canceling_bids[sym_idx]
            .iter()
            .position(|b| b.client_order_id == client_order_id)
        {
            let (bid, first_fill) = {
                let bid = &mut self.canceling_bids[sym_idx][idx];
                let first_fill = bid.cum_filled_qty <= 1e-12;
                bid.cum_filled_qty += filled_qty;
                (bid.clone(), first_fill)
            };
            if bid.cum_filled_qty + 1e-12 >= bid.qty {
                self.canceling_bids[sym_idx].remove(idx);
            }
            (bid, true, first_fill)
        } else {
            return Err(GbdtWickError::InvalidExecutionEvent(format!(
                "no armed or canceling bid for symbol {} matching '{client_order_id}'",
                self.config.symbols[sym_idx]
            )));
        };

        if armed.price <= 0.0 || armed.qty <= 0.0 {
            return Err(GbdtWickError::InvalidExecutionEvent(
                "corrupt armed bid".to_string(),
            ));
        }

        if first_fill_of_order {
            self.rolling_q50.record_entry_fill(armed.score)?;
            self.rolling_dirty = true;
        }

        let tp_px = ceil_to_tick(armed.anchor_mid, self.precisions[sym_idx].tick_size);
        let sl_px = fill_px * (1.0 - self.config.catastrophic_sl_bps * 1e-4);
        let tp_order_id = self.alloc_order_id("tp", sym_idx);

        self.open_positions[sym_idx] = Some(OpenPosition {
            entry_order_id: client_order_id.to_string(),
            fill_px,
            total_entry_notional_usd: fill_px * filled_qty,
            initial_qty: filled_qty,
            remaining_qty: filled_qty,
            tp_px,
            sl_px,
            entry_ms: now_ms,
            tp_order: Some(ActiveTpOrder {
                client_order_id: tp_order_id.clone(),
                remaining_qty: filled_qty,
            }),
            canceling_tp: None,
            tp_replace_pending: false,
            tp_rearm_attempts: 0,
            pending_ioc_gate: None,
            pending_ioc: None,
            realized_exit_notional_usd: 0.0,
            realized_gross_pnl_usd: 0.0,
            realized_fee_usd: 0.0,
        });

        let mut actions = vec![WickAction::PlacePostOnlyTpSell {
            client_order_id: tp_order_id,
            symbol: self.config.symbols[sym_idx].clone(),
            sym_idx,
            price: tp_px,
            qty: filled_qty,
        }];

        // If a cancel-race fill arrived on a canceling bid, immediately cancel any replacement armed bid!
        if from_canceling {
            self.cancel_armed_bid(sym_idx, CancelReason::Requote, &mut actions);
        }

        if self.open_position_count() >= self.config.max_concurrent {
            self.cancel_all_armed_bids_except(
                Some(sym_idx),
                CancelReason::MaxConcurrentReached,
                &mut actions,
            );
        }

        Ok(actions)
    }

    pub fn on_entry_post_only_rejected(&mut self, sym_idx: usize, client_order_id: &str) {
        if let Some(slot) = self.armed_bids.get_mut(sym_idx) {
            if slot
                .as_ref()
                .is_some_and(|armed| armed.client_order_id == client_order_id)
            {
                *slot = None;
            }
        }
        if let Some(canceling) = self.canceling_bids.get_mut(sym_idx) {
            canceling.retain(|b| b.client_order_id != client_order_id);
        }
    }

    pub fn on_order_canceled(
        &mut self,
        sym_idx: usize,
        client_order_id: &str,
        now_ms: i64,
    ) -> Vec<WickAction> {
        let mut actions = Vec::new();
        if sym_idx >= self.config.symbols.len() {
            return actions;
        }

        self.canceling_bids[sym_idx].retain(|b| b.client_order_id != client_order_id);
        if self.armed_bids[sym_idx]
            .as_ref()
            .is_some_and(|b| b.client_order_id == client_order_id)
        {
            self.armed_bids[sym_idx] = None;
        }

        let matched_canceling_tp = self.open_positions[sym_idx]
            .as_ref()
            .and_then(|p| p.canceling_tp.as_ref())
            .is_some_and(|c| c.client_order_id == client_order_id);
        if matched_canceling_tp {
            if let Some(pos) = self.open_positions[sym_idx].as_mut() {
                pos.canceling_tp = None;
            }
            if !self.release_gated_ioc_if_ready(sym_idx, now_ms, &mut actions) {
                self.place_replacement_tp_if_ready(sym_idx, &mut actions);
            }
            return actions;
        }

        let matched_active_tp = self.open_positions[sym_idx]
            .as_ref()
            .and_then(|p| p.tp_order.as_ref())
            .is_some_and(|t| t.client_order_id == client_order_id);
        if matched_active_tp {
            return self.on_tp_post_only_rejected(sym_idx, client_order_id, now_ms);
        }

        // Unfilled IOC cancel ack: prune terminal order ID and keep pending_ioc active so on_clock retries on schedule.
        if let Some(pos) = self.open_positions[sym_idx].as_mut() {
            if let Some(pending) = pos.pending_ioc.as_mut() {
                pending
                    .in_flight_order_ids
                    .retain(|id| id != client_order_id);
            }
        }
        if self.micro_toxicity.is_some() {
            if let Some(guard) = self.micro_toxicity.as_mut() {
                guard.advance_to_ts(now_ms);
            }
            for s in 0..self.armed_bids.len() {
                if self.armed_bids[s].is_none() {
                    continue;
                }
                let cancel = self
                    .micro_toxicity
                    .as_mut()
                    .is_some_and(|g| g.should_cancel_armed_bid(s, now_ms));
                if cancel {
                    self.cancel_armed_bid(s, CancelReason::ToxicFlow, &mut actions);
                }
            }
        }

        actions
    }

    pub fn on_order_rejected(
        &mut self,
        sym_idx: usize,
        client_order_id: &str,
        now_ms: i64,
    ) -> Vec<WickAction> {
        let mut actions = Vec::new();
        if sym_idx >= self.config.symbols.len() {
            return actions;
        }

        self.on_entry_post_only_rejected(sym_idx, client_order_id);

        let matched_canceling_tp = self.open_positions[sym_idx]
            .as_ref()
            .and_then(|p| p.canceling_tp.as_ref())
            .is_some_and(|c| c.client_order_id == client_order_id);
        if matched_canceling_tp {
            if let Some(pos) = self.open_positions[sym_idx].as_mut() {
                pos.canceling_tp = None;
            }
            if !self.release_gated_ioc_if_ready(sym_idx, now_ms, &mut actions) {
                self.place_replacement_tp_if_ready(sym_idx, &mut actions);
            }
            return actions;
        }

        let matched_active_tp = self.open_positions[sym_idx]
            .as_ref()
            .and_then(|p| p.tp_order.as_ref())
            .is_some_and(|t| t.client_order_id == client_order_id);
        if matched_active_tp {
            return self.on_tp_post_only_rejected(sym_idx, client_order_id, now_ms);
        }

        // Rejected IOC sell: prune terminal ID and keep pending_ioc retry schedule active so on_clock retries!
        if let Some(pos) = self.open_positions[sym_idx].as_mut() {
            if let Some(pending) = pos.pending_ioc.as_mut() {
                let matched = pending.client_order_id == client_order_id
                    || pending
                        .in_flight_order_ids
                        .iter()
                        .any(|id| id == client_order_id);
                pending
                    .in_flight_order_ids
                    .retain(|id| id != client_order_id);
                if matched {
                    let max_next = now_ms + self.config.ioc_retry_interval_ms;
                    if pending.next_retry_ms > max_next {
                        pending.next_retry_ms = max_next;
                    }
                }
            }
        }

        if self.micro_toxicity.is_some() {
            if let Some(guard) = self.micro_toxicity.as_mut() {
                guard.advance_to_ts(now_ms);
            }
            for s in 0..self.armed_bids.len() {
                if self.armed_bids[s].is_none() {
                    continue;
                }
                let cancel = self
                    .micro_toxicity
                    .as_mut()
                    .is_some_and(|g| g.should_cancel_armed_bid(s, now_ms));
                if cancel {
                    self.cancel_armed_bid(s, CancelReason::ToxicFlow, &mut actions);
                }
            }
        }

        actions
    }

    pub fn on_tp_post_only_rejected(
        &mut self,
        sym_idx: usize,
        client_order_id: &str,
        now_ms: i64,
    ) -> Vec<WickAction> {
        let mut actions = Vec::new();
        let tp_px_opt = match self.open_positions.get_mut(sym_idx) {
            Some(Some(pos)) => {
                if pos.tp_order.as_ref().map(|t| t.client_order_id.as_str())
                    != Some(client_order_id)
                {
                    return actions;
                }
                pos.tp_order = None;
                Some(pos.tp_px)
            }
            _ => return actions,
        };
        let Some(tp_px) = tp_px_opt else {
            return actions;
        };
        let ref_px = self.ioc_reference_price(sym_idx, tp_px);

        if ref_px >= tp_px {
            self.start_ioc_exit(
                IocExitRequest {
                    sym_idx,
                    reason: ExitReason::TpPostOnlyFallback,
                    tp_cancel_reason: CancelReason::Requote,
                    slippage_bps: self.config.tp_post_only_fallback_slippage_bps,
                    fallback_px: ref_px,
                    now_ms,
                },
                &mut actions,
            );
        } else {
            let should_rearm = match self.open_positions[sym_idx].as_mut() {
                Some(pos) => {
                    pos.tp_rearm_attempts += 1;
                    pos.tp_rearm_attempts <= TP_REARM_MAX_RETRIES
                }
                None => false,
            };
            if should_rearm {
                self.place_tp_order_for_open_position(sym_idx, &mut actions);
            } else if let Some(pos) = self.open_positions[sym_idx].as_ref() {
                actions.push(WickAction::EmitExitEscalation {
                    symbol: self.config.symbols[sym_idx].clone(),
                    sym_idx,
                    remaining_qty: pos.remaining_qty,
                    reason: ExitReason::TpPassive,
                    attempts: pos.tp_rearm_attempts,
                });
            }
        }
        if self.micro_toxicity.is_some() {
            if let Some(guard) = self.micro_toxicity.as_mut() {
                guard.advance_to_ts(now_ms);
            }
            for s in 0..self.armed_bids.len() {
                if self.armed_bids[s].is_none() {
                    continue;
                }
                let cancel = self
                    .micro_toxicity
                    .as_mut()
                    .is_some_and(|g| g.should_cancel_armed_bid(s, now_ms));
                if cancel {
                    self.cancel_armed_bid(s, CancelReason::ToxicFlow, &mut actions);
                }
            }
        }

        actions
    }

    /// Synchronize the internal `f64` remaining position quantity with an authoritative
    /// `Decimal`-tracked quantity after partial fills so IEEE-754 rounding never accumulates.
    pub fn sync_open_position_remaining_qty(&mut self, sym_idx: usize, remaining_qty: f64) {
        if !remaining_qty.is_finite() || remaining_qty < 0.0 {
            return;
        }
        if let Some(Some(pos)) = self.open_positions.get_mut(sym_idx) {
            pos.remaining_qty = remaining_qty;
        }
    }

    /// Synchronize tracked `equity_usd` from an authoritative ledger equity snapshot
    /// (e.g., on trade close or exchange balance reconciliation) while preserving
    /// peak, UTC rollover, and drawdown/daily-kill halt invariants.
    pub fn sync_equity_usd(&mut self, equity_usd: f64, now_ms: i64) {
        if !equity_usd.is_finite() || equity_usd <= 0.0 {
            return;
        }
        let clamped = equity_usd.max(1.0);
        if (clamped - self.equity_usd).abs() <= 1e-12 {
            return;
        }
        self.equity_usd = clamped;
        if self.equity_usd > self.peak_usd {
            self.peak_usd = self.equity_usd;
        }
        self.check_utc_rollover_and_halts(now_ms);
        self.risk_dirty = true;
    }

    pub fn on_exit_fill(
        &mut self,
        sym_idx: usize,
        client_order_id: &str,
        exit_px: f64,
        filled_qty: f64,
        is_maker: bool,
        now_ms: i64,
    ) -> Result<Option<ClosedTradeSummary>, GbdtWickError> {
        self.on_exit_fill_with_actions(
            sym_idx,
            client_order_id,
            exit_px,
            filled_qty,
            is_maker,
            now_ms,
        )
        .map(|(closed, _actions)| closed)
    }

    pub fn on_exit_fill_with_actions(
        &mut self,
        sym_idx: usize,
        client_order_id: &str,
        exit_px: f64,
        filled_qty: f64,
        is_maker: bool,
        now_ms: i64,
    ) -> Result<(Option<ClosedTradeSummary>, Vec<WickAction>), GbdtWickError> {
        if sym_idx >= self.open_positions.len() {
            return Err(GbdtWickError::InvalidExecutionEvent(format!(
                "sym_idx {sym_idx} out of range"
            )));
        }
        if !exit_px.is_finite() || exit_px <= 0.0 || !filled_qty.is_finite() || filled_qty <= 0.0 {
            return Err(GbdtWickError::InvalidExecutionEvent(format!(
                "invalid exit fill exit_px={exit_px} filled_qty={filled_qty}"
            )));
        }

        let pos = self.open_positions[sym_idx].as_mut().ok_or_else(|| {
            GbdtWickError::InvalidExecutionEvent(format!(
                "no open position for symbol {}",
                self.config.symbols[sym_idx]
            ))
        })?;

        let matched_tp = pos
            .tp_order
            .as_ref()
            .is_some_and(|t| t.client_order_id == client_order_id);
        let matched_canceling_tp = pos
            .canceling_tp
            .as_ref()
            .is_some_and(|t| t.client_order_id == client_order_id);
        let matched_ioc = pos.pending_ioc.as_ref().is_some_and(|p| {
            p.client_order_id == client_order_id
                || p.in_flight_order_ids.iter().any(|id| id == client_order_id)
        });
        if !matched_tp && !matched_canceling_tp && !matched_ioc {
            return Err(GbdtWickError::InvalidExecutionEvent(format!(
                "exit fill client_order_id '{client_order_id}' does not match active exit order for {}",
                self.config.symbols[sym_idx]
            )));
        }

        let reason = if matched_ioc {
            pos.pending_ioc
                .as_ref()
                .map_or(ExitReason::TtlTimeout, |p| p.reason)
        } else {
            ExitReason::TpPassive
        };

        let qty = filled_qty.min(pos.remaining_qty);
        let entry_notional = pos.fill_px * qty;
        let exit_notional = exit_px * qty;
        let gross_pnl = exit_notional - entry_notional;
        let exit_fee_bps = if is_maker {
            self.config.maker_fee_bps
        } else {
            self.config.taker_fee_bps
        };
        let fee_usd = entry_notional * (self.config.maker_fee_bps * 1e-4)
            + exit_notional * (exit_fee_bps * 1e-4);
        let net_pnl = gross_pnl - fee_usd;

        pos.remaining_qty = (pos.remaining_qty - qty).max(0.0);
        if matched_tp {
            if let Some(tp) = pos.tp_order.as_mut() {
                tp.remaining_qty = (tp.remaining_qty - qty).max(0.0);
                if tp.remaining_qty <= 1e-12 {
                    pos.tp_order = None;
                }
            }
        }
        let mut canceling_tp_cleared = false;
        if matched_canceling_tp {
            if let Some(canceling) = pos.canceling_tp.as_mut() {
                canceling.remaining_qty = (canceling.remaining_qty - qty).max(0.0);
                if canceling.remaining_qty <= 1e-12 {
                    pos.canceling_tp = None;
                    canceling_tp_cleared = true;
                }
            }
        }
        pos.realized_exit_notional_usd += exit_notional;
        pos.realized_gross_pnl_usd += gross_pnl;
        pos.realized_fee_usd += fee_usd;
        let is_closed = pos.remaining_qty <= 1e-12;

        self.equity_usd = (self.equity_usd + net_pnl).max(1.0);
        if self.equity_usd > self.peak_usd {
            self.peak_usd = self.equity_usd;
        }
        self.check_utc_rollover_and_halts(now_ms);
        self.risk_dirty = true;

        let mut actions = Vec::new();
        if is_closed {
            let closed = self.open_positions[sym_idx].take().expect("open pos");
            let cancel_reason = match reason {
                ExitReason::CatastrophicSl => CancelReason::CatastrophicSl,
                ExitReason::TtlTimeout => CancelReason::TtlTimeout,
                ExitReason::TpPassive | ExitReason::TpPostOnlyFallback => CancelReason::Requote,
            };
            // Cancel any unfilled remainder of the partially-filled entry bid still resting on the book.
            self.cancel_armed_bid(sym_idx, cancel_reason, &mut actions);
            let total_net_pnl = closed.realized_gross_pnl_usd - closed.realized_fee_usd;
            let avg_exit_px = closed.realized_exit_notional_usd / closed.initial_qty;
            return Ok((
                Some(ClosedTradeSummary {
                    symbol: self.config.symbols[sym_idx].clone(),
                    sym_idx,
                    entry_px: closed.fill_px,
                    avg_exit_px,
                    filled_qty: closed.initial_qty,
                    gross_pnl_usd: closed.realized_gross_pnl_usd,
                    fee_usd: closed.realized_fee_usd,
                    net_pnl_usd: total_net_pnl,
                    equity_after_usd: self.equity_usd,
                    reason,
                }),
                actions,
            ));
        }

        if canceling_tp_cleared && !self.release_gated_ioc_if_ready(sym_idx, now_ms, &mut actions) {
            self.place_replacement_tp_if_ready(sym_idx, &mut actions);
        }

        Ok((None, actions))
    }

    fn check_utc_rollover_and_halts(&mut self, now_ms: i64) {
        let cur_day_idx = utc_day_index(now_ms);
        if cur_day_idx > self.day_utc_index {
            self.day_utc_index = cur_day_idx;
            self.day_utc = utc_day_string(now_ms);
            self.day_start_usd = self.equity_usd;
            if self.daily_kill_halted {
                self.daily_kill_halted = false;
            }
            self.risk_dirty = true;
        }
        let dd_pct = 100.0 * (self.peak_usd - self.equity_usd) / self.peak_usd.max(1.0);
        if dd_pct >= self.config.emergency_max_dd_halt_pct && !self.emergency_max_dd_halted {
            self.emergency_max_dd_halted = true;
            self.risk_dirty = true;
        }
        let day_pnl_pct = 100.0 * (self.equity_usd / self.day_start_usd.max(1.0) - 1.0);
        if day_pnl_pct <= self.config.daily_kill_switch_pct && !self.daily_kill_halted {
            self.daily_kill_halted = true;
            self.risk_dirty = true;
        }
    }

    fn cancel_armed_bid(
        &mut self,
        sym_idx: usize,
        reason: CancelReason,
        actions: &mut Vec<WickAction>,
    ) {
        if let Some(armed) = self.armed_bids[sym_idx].take() {
            actions.push(WickAction::CancelOrder {
                client_order_id: armed.client_order_id.clone(),
                symbol: self.config.symbols[sym_idx].clone(),
                sym_idx,
                reason,
            });
            self.canceling_bids[sym_idx].push(armed);
        }
    }

    fn cancel_all_armed_bids(&mut self, reason: CancelReason, actions: &mut Vec<WickAction>) {
        self.cancel_all_armed_bids_except(None, reason, actions);
    }

    fn cancel_all_armed_bids_except(
        &mut self,
        skip_sym_idx: Option<usize>,
        reason: CancelReason,
        actions: &mut Vec<WickAction>,
    ) {
        for sym_idx in 0..self.armed_bids.len() {
            if skip_sym_idx == Some(sym_idx) {
                continue;
            }
            self.cancel_armed_bid(sym_idx, reason, actions);
        }
    }

    fn start_ioc_exit(&mut self, req: IocExitRequest, actions: &mut Vec<WickAction>) {
        if self.open_positions[req.sym_idx]
            .as_ref()
            .is_none_or(|pos| pos.remaining_qty <= 1e-12)
        {
            return;
        }
        // Cancel any unfilled remainder of a partially-filled entry bid still resting on the book
        // so a crash/timeout exit cannot continue filling more entry qty mid-SL.
        self.cancel_armed_bid(req.sym_idx, req.tp_cancel_reason, actions);

        let Some(pos) = self.open_positions[req.sym_idx].as_mut() else {
            return;
        };
        pos.tp_replace_pending = false;

        // If a passive TP order is resting, cancel it first and GATE PlaceLimitIocSell until
        // OrderCanceled/OrderRejected is observed (eliminating cancel-race double-sell short-flips).
        if let Some(tp) = pos.tp_order.take() {
            actions.push(WickAction::CancelOrder {
                client_order_id: tp.client_order_id.clone(),
                symbol: self.config.symbols[req.sym_idx].clone(),
                sym_idx: req.sym_idx,
                reason: req.tp_cancel_reason,
            });
            pos.canceling_tp = Some(CancelingTpOrder {
                client_order_id: tp.client_order_id,
                remaining_qty: tp.remaining_qty,
                cancel_sent_ms: req.now_ms,
                cancel_reason: req.tp_cancel_reason,
                cancel_attempts: 1,
                escalated: false,
            });
            pos.pending_ioc_gate = Some(GatedIocExit {
                reason: req.reason,
                base_slippage_bps: req.slippage_bps,
                fallback_px: req.fallback_px,
            });
            return;
        }

        // If a TP cancel is already in flight (e.g., from partial entry resize), attach the IOC
        // exit gate to wait for that cancel to settle before emitting PlaceLimitIocSell.
        if pos.canceling_tp.is_some() {
            pos.pending_ioc_gate = Some(GatedIocExit {
                reason: req.reason,
                base_slippage_bps: req.slippage_bps,
                fallback_px: req.fallback_px,
            });
            return;
        }

        // No resting or canceling TP order exists -> emit Limit IOC SELL immediately.
        self.emit_ioc_sell_attempt_0(
            req.sym_idx,
            GatedIocExit {
                reason: req.reason,
                base_slippage_bps: req.slippage_bps,
                fallback_px: req.fallback_px,
            },
            req.now_ms,
            actions,
        );
    }

    fn release_gated_ioc_if_ready(
        &mut self,
        sym_idx: usize,
        now_ms: i64,
        actions: &mut Vec<WickAction>,
    ) -> bool {
        let gated = match self.open_positions[sym_idx].as_mut() {
            Some(pos) if pos.canceling_tp.is_none() && pos.pending_ioc.is_none() => {
                pos.pending_ioc_gate.take()
            }
            _ => None,
        };
        let Some(gated) = gated else {
            return false;
        };
        self.emit_ioc_sell_attempt_0(sym_idx, gated, now_ms, actions);
        true
    }

    fn emit_ioc_sell_attempt_0(
        &mut self,
        sym_idx: usize,
        gated: GatedIocExit,
        now_ms: i64,
        actions: &mut Vec<WickAction>,
    ) {
        let Some(remaining_qty) = self.open_positions[sym_idx]
            .as_ref()
            .map(|p| p.remaining_qty)
        else {
            return;
        };
        if remaining_qty <= 1e-12 {
            return;
        }

        let ioc_order_id = self.alloc_order_id("ioc", sym_idx);
        let ref_px = self.ioc_reference_price(sym_idx, gated.fallback_px);
        let tick = self.precisions[sym_idx].tick_size;
        let cap_bps = self.config.ioc_slippage_cap_bps;
        let limit_px = quantize_ioc_sell_limit_px(ref_px, gated.base_slippage_bps, cap_bps, tick);

        if let Some(pos) = self.open_positions[sym_idx].as_mut() {
            pos.pending_ioc = Some(PendingIocExit {
                client_order_id: ioc_order_id.clone(),
                in_flight_order_ids: vec![ioc_order_id.clone()],
                reason: gated.reason,
                base_slippage_bps: gated.base_slippage_bps,
                attempt: 0,
                next_retry_ms: now_ms + self.config.ioc_retry_interval_ms,
                escalated: false,
            });
            actions.push(WickAction::PlaceLimitIocSell {
                client_order_id: ioc_order_id,
                symbol: self.config.symbols[sym_idx].clone(),
                sym_idx,
                price: limit_px,
                qty: pos.remaining_qty,
                reason: gated.reason,
                attempt: 0,
                slippage_bps: gated.base_slippage_bps.min(cap_bps),
            });
        }
    }

    fn place_replacement_tp_if_ready(&mut self, sym_idx: usize, actions: &mut Vec<WickAction>) {
        let should_place = match self.open_positions[sym_idx].as_mut() {
            Some(pos)
                if pos.tp_replace_pending
                    && pos.canceling_tp.is_none()
                    && pos.tp_order.is_none()
                    && pos.pending_ioc.is_none()
                    && pos.pending_ioc_gate.is_none()
                    && pos.remaining_qty > 1e-12 =>
            {
                pos.tp_replace_pending = false;
                true
            }
            _ => false,
        };
        if should_place {
            self.place_tp_order_for_open_position(sym_idx, actions);
        }
    }

    fn place_tp_order_for_open_position(&mut self, sym_idx: usize, actions: &mut Vec<WickAction>) {
        let tp_order_id = self.alloc_order_id("tp", sym_idx);
        if let Some(pos) = self.open_positions[sym_idx].as_mut() {
            if pos.remaining_qty <= 1e-12 {
                return;
            }
            let qty = pos.remaining_qty;
            let tp_px = pos.tp_px;
            pos.tp_order = Some(ActiveTpOrder {
                client_order_id: tp_order_id.clone(),
                remaining_qty: qty,
            });
            actions.push(WickAction::PlacePostOnlyTpSell {
                client_order_id: tp_order_id,
                symbol: self.config.symbols[sym_idx].clone(),
                sym_idx,
                price: tp_px,
                qty,
            });
        }
    }

    fn ioc_reference_price(&self, sym_idx: usize, fallback_px: f64) -> f64 {
        let q = self.quotes[sym_idx];
        if q.bid1.is_finite() && q.bid1 > 0.0 {
            q.bid1
        } else if q.last_px.is_finite() && q.last_px > 0.0 {
            q.last_px
        } else {
            fallback_px
        }
    }

    fn alloc_order_id(&mut self, prefix: &str, sym_idx: usize) -> String {
        let seq = self.next_order_seq;
        self.next_order_seq += 1;
        format!("sbv2-{prefix}-{sym_idx}-{seq}")
    }
}

enum ClockExitStep {
    ReleaseGatedIoc,
    PlaceReplacementTp,
    RetryTpCancel,
    EscalateTpCancel,
    RetryIoc,
    EscalateIoc,
}

struct IocExitRequest {
    sym_idx: usize,
    reason: ExitReason,
    tp_cancel_reason: CancelReason,
    slippage_bps: f64,
    fallback_px: f64,
    now_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ESTABLISHED_ALL_36;
    use crate::quantize::floor_to_tick;
    use crate::ring_buffer::{OhlcvBar, MINUTE_MS, WARMUP_BARS_REQUIRED};
    use hft_model_runtime::gbdt::{LightGbmEnsembleV1, LIGHTGBM_ENSEMBLE_SCHEMA_V1};

    fn test_ensemble(leaf_logit: f64) -> PreparedLightGbmEnsemble {
        test_model(leaf_logit).prepare().expect("prepare")
    }

    fn test_model(leaf_logit: f64) -> LightGbmEnsembleV1 {
        let feature_names: Vec<String> = crate::features::FEATURE_NAMES.map(str::to_owned).to_vec();
        let make_booster = |objective: &str, leaf: f64| {
            format!(
                "tree\nversion=v4\nnum_class=1\nnum_tree_per_iteration=1\nmax_feature_idx=50\nobjective={objective}\n\nTree=0\nnum_leaves=1\nnum_cat=0\nleaf_value={leaf}\nis_linear=0\nshrinkage=1\nend of trees\n"
            )
        };
        LightGbmEnsembleV1 {
            schema_version: LIGHTGBM_ENSEMBLE_SCHEMA_V1.to_string(),
            model_id: "engine_unit_model".to_string(),
            model_sha256: "d".repeat(64),
            feature_names,
            lgbm_clf_std_model: make_booster("binary sigmoid:1", leaf_logit),
            lgbm_clf_et_model: make_booster("binary sigmoid:1", leaf_logit),
            lgbm_reg_huber_model: make_booster("huber", leaf_logit * 100.0),
            rolling_seed_scores: vec![0.50; 25],
        }
    }

    #[test]
    fn same_width_swapped_columns_fail_before_strategy_startup() {
        let mut model = test_model(1.0);
        model.feature_names.swap(1, 2);
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1_000.0);
        let result = GbdtWickCore::new(cfg, model.prepare().unwrap(), 0, None);
        assert!(matches!(result, Err(GbdtWickError::InvalidConfig(message))
            if message.contains(crate::features::FEATURE_SCHEMA)));
    }

    fn test_precisions() -> Vec<SymbolPrecision> {
        ESTABLISHED_ALL_36
            .iter()
            .map(|sym| SymbolPrecision {
                symbol: (*sym).to_string(),
                tick_size: 0.01,
                qty_step: 0.01,
                min_order_qty: 0.01,
                min_notional_value: 5.0,
            })
            .collect()
    }

    fn warm_up_core(core: &mut GbdtWickCore, last_close_ms: i64) {
        let first_open = last_close_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
        for step in 0..WARMUP_BARS_REQUIRED {
            let open_ms = first_open + (step as i64) * MINUTE_MS;
            for s in 0..EXPECTED_SYMBOL_COUNT {
                core.ring_mut()
                    .push_warmup_bar(
                        s,
                        OhlcvBar {
                            bar_open_ms: open_ms,
                            open: 100.0,
                            high: 100.5,
                            low: 99.5,
                            close: 100.0,
                            turnover: 10_000.0,
                        },
                    )
                    .expect("warmup");
            }
        }
        core.ring_mut()
            .finalize_warmup(last_close_ms - MINUTE_MS)
            .expect("finalize");
        for s in 0..EXPECTED_SYMBOL_COUNT {
            core.on_quote(s, 99.95, 100.05);
        }
    }

    #[test]
    fn catastrophic_sl_fires_strictly_before_tp_and_retries_ioc_then_escalates() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        let actions = core.on_minute_close(t0, t0 + 100).expect("requote");
        let bid = actions
            .iter()
            .find_map(|a| match a {
                WickAction::PlacePostOnlyBid {
                    client_order_id,
                    sym_idx: 1,
                    price,
                    qty,
                    ..
                } => Some((client_order_id.clone(), *price, *qty)),
                _ => None,
            })
            .expect("armed ETH bid");
        assert!((bid.1 - 98.0).abs() < 1e-9);
        let prev_q50_len = core.rolling_q50().len();

        // Fill entry on sym 1 -> mutates rolling_q50 and places PostOnly TP at ceil_tick(100.0)
        let fill_actions = core
            .on_entry_fill(1, &bid.0, bid.1, bid.2, t0 + 5_000)
            .expect("entry fill");
        assert_eq!(core.rolling_q50().len(), prev_q50_len + 1);
        let tp_id = match fill_actions.as_slice() {
            [WickAction::PlacePostOnlyTpSell {
                client_order_id,
                price,
                ..
            }] if (*price - 100.0).abs() < 1e-9 => client_order_id.clone(),
            other => panic!("unexpected entry fill actions: {other:?}"),
        };

        // Trade drops -800 bps (98.0 * 0.92 = 90.16) -> SL cancels TP FIRST and gates IOC until cancel ack.
        core.on_quote(1, 90.0, 90.2);
        let sl_actions = core.on_trade(1, 90.16, t0 + 10_000);
        assert_eq!(sl_actions.len(), 1);
        assert!(matches!(
            &sl_actions[0],
            WickAction::CancelOrder {
                client_order_id,
                reason: CancelReason::CatastrophicSl,
                ..
            } if client_order_id == &tp_id
        ));

        // Once OrderCanceled(tp_id) arrives -> gated IOC attempt 0 is emitted with 150 bps bound.
        let released = core.on_order_canceled(1, &tp_id, t0 + 10_000);
        assert_eq!(released.len(), 1);
        match &released[0] {
            WickAction::PlaceLimitIocSell {
                reason: ExitReason::CatastrophicSl,
                attempt: 0,
                slippage_bps,
                price,
                ..
            } => {
                assert!((*slippage_bps - 150.0).abs() < 1e-9);
                assert!((*price - floor_to_tick(90.0 * 0.985, 0.01)).abs() < 1e-9);
            }
            other => panic!("unexpected SL action: {other:?}"),
        }

        // Retry 1 (+500ms): 200 bps
        let r1 = core.on_clock(t0 + 10_500);
        assert!(matches!(
            r1.as_slice(),
            [WickAction::PlaceLimitIocSell { attempt: 1, slippage_bps, .. }] if (*slippage_bps - 200.0).abs() < 1e-9
        ));
        // Retry 2 (+1000ms): 250 bps (cap)
        let r2 = core.on_clock(t0 + 11_000);
        assert!(matches!(
            r2.as_slice(),
            [WickAction::PlaceLimitIocSell { attempt: 2, slippage_bps, .. }] if (*slippage_bps - 250.0).abs() < 1e-9
        ));
        // Retry 3 (+1500ms): 250 bps (capped!)
        let r3 = core.on_clock(t0 + 11_500);
        assert!(matches!(
            r3.as_slice(),
            [WickAction::PlaceLimitIocSell { attempt: 3, slippage_bps, .. }] if (*slippage_bps - 250.0).abs() < 1e-9
        ));
        // After 3 retries fail (+2000ms): EmitExitEscalation (never unprotected Market!)
        let esc = core.on_clock(t0 + 12_000);
        assert!(matches!(
            esc.as_slice(),
            [WickAction::EmitExitEscalation {
                sym_idx: 1,
                reason: ExitReason::CatastrophicSl,
                attempts: 3,
                ..
            }]
        ));
        // No duplicate escalation
        assert!(core.on_clock(t0 + 12_500).is_empty());
    }

    #[test]
    fn tp_post_only_rejection_falls_back_to_50bps_ioc_and_tracks_fees_and_risk_halts() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        let actions = core.on_minute_close(t0, t0 + 100).expect("requote");
        let (bid_id, bid_px, bid_qty) = actions
            .iter()
            .find_map(|a| match a {
                WickAction::PlacePostOnlyBid {
                    client_order_id,
                    sym_idx: 1,
                    price,
                    qty,
                    ..
                } => Some((client_order_id.clone(), *price, *qty)),
                _ => None,
            })
            .expect("armed bid");

        let fill_actions = core
            .on_entry_fill(1, &bid_id, bid_px, bid_qty, t0 + 1_000)
            .expect("entry fill");
        let tp_id = match &fill_actions[0] {
            WickAction::PlacePostOnlyTpSell {
                client_order_id, ..
            } => client_order_id.clone(),
            other => panic!("expected TP order, got {other:?}"),
        };

        // Market already crossed above anchor_mid=100.0 -> TP PostOnly rejected -> immediate 50 bps IOC
        core.on_quote(1, 100.5, 100.6);
        let fb = core.on_tp_post_only_rejected(1, &tp_id, t0 + 1_300);
        let ioc_id = match fb.as_slice() {
            [WickAction::PlaceLimitIocSell {
                client_order_id,
                reason: ExitReason::TpPostOnlyFallback,
                slippage_bps,
                price,
                ..
            }] => {
                assert!((*slippage_bps - 50.0).abs() < 1e-9);
                assert!((*price - floor_to_tick(100.5 * 0.995, 0.01)).abs() < 1e-9);
                client_order_id.clone()
            }
            other => panic!("expected TP fallback IOC, got {other:?}"),
        };

        // Exit fill at 100.5 as taker (5.5 bps exit + 2.0 bps maker entry)
        let closed = core
            .on_exit_fill(1, &ioc_id, 100.5, bid_qty, false, t0 + 1_400)
            .expect("exit fill")
            .expect("closed");
        assert!(closed.net_pnl_usd > 0.0);
        assert!(core.equity_usd() > 1000.0);
        assert_eq!(core.open_position_count(), 0);
    }

    #[test]
    fn ttl_60m_exit_fires_at_exact_deadline() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        let actions = core.on_minute_close(t0, t0 + 100).expect("requote");
        let (bid_id, bid_px, bid_qty) = actions
            .iter()
            .find_map(|a| match a {
                WickAction::PlacePostOnlyBid {
                    client_order_id,
                    sym_idx: 2,
                    price,
                    qty,
                    ..
                } => Some((client_order_id.clone(), *price, *qty)),
                _ => None,
            })
            .expect("armed bid");

        let entry_ms = t0 + 2_000;
        let fill_actions = core
            .on_entry_fill(2, &bid_id, bid_px, bid_qty, entry_ms)
            .expect("entry fill");
        let tp_id = match &fill_actions[0] {
            WickAction::PlacePostOnlyTpSell {
                client_order_id, ..
            } => client_order_id.clone(),
            other => panic!("expected TP sell, got {other:?}"),
        };

        assert!(core.on_clock(entry_ms + 3_599_999).is_empty());
        let ttl_actions = core.on_clock(entry_ms + 3_600_000);
        assert_eq!(ttl_actions.len(), 1);
        assert!(matches!(
            &ttl_actions[0],
            WickAction::CancelOrder {
                client_order_id,
                reason: CancelReason::TtlTimeout,
                ..
            } if client_order_id == &tp_id
        ));

        let released = core.on_order_canceled(2, &tp_id, entry_ms + 3_600_100);
        assert_eq!(released.len(), 1);
        assert!(matches!(
            released[0],
            WickAction::PlaceLimitIocSell {
                reason: ExitReason::TtlTimeout,
                attempt: 0,
                slippage_bps,
                ..
            } if (slippage_bps - 100.0).abs() < 1e-9
        ));
    }

    #[test]
    fn cb_trigger_cancels_armed_bids_and_extends_sliding_60m_cooldown() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        let armed = core.on_minute_close(t0, t0 + 100).expect("requote");
        assert!(armed
            .iter()
            .any(|a| matches!(a, WickAction::PlacePostOnlyBid { .. })));
        assert_eq!(core.armed_bid_count(), 36);

        // Push a BTC -200 bps crash minute (100 -> 98.0 -> r15m ~ -202 bps <= -150 bps)
        let m_next = t0;
        for s in 0..EXPECTED_SYMBOL_COUNT {
            let close = if s == 0 { 98.0 } else { 100.0 };
            core.ring_mut()
                .ingest_closed_bar(
                    s,
                    OhlcvBar {
                        bar_open_ms: m_next,
                        open: 100.0,
                        high: 100.0,
                        low: close,
                        close,
                        turnover: 10_000.0,
                    },
                )
                .expect("ingest");
        }
        let close_ms = m_next + MINUTE_MS;
        let cb_actions = core
            .on_minute_close(close_ms, close_ms + 100)
            .expect("cb requote");
        assert_eq!(core.armed_bid_count(), 0);
        assert_eq!(
            cb_actions
                .iter()
                .filter(|a| matches!(
                    a,
                    WickAction::CancelOrder {
                        reason: CancelReason::CircuitBreaker,
                        ..
                    }
                ))
                .count(),
            36
        );
        assert_eq!(core.cb_blocked_until_ms(), close_ms + 3_600_000);
        assert!(core.is_cb_active(close_ms + 3_599_999));
        assert!(!core.is_cb_active(close_ms + 3_600_000));
    }

    #[test]
    fn max_concurrent_4_cancels_remaining_armed_bids() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        let actions = core.on_minute_close(t0, t0 + 100).expect("requote");
        let bids: Vec<(usize, String, f64, f64)> = actions
            .iter()
            .filter_map(|a| match a {
                WickAction::PlacePostOnlyBid {
                    sym_idx,
                    client_order_id,
                    price,
                    qty,
                    ..
                } => Some((*sym_idx, client_order_id.clone(), *price, *qty)),
                _ => None,
            })
            .collect();
        assert_eq!(bids.len(), 36);

        for (idx, &(s, ref id, px, qty)) in bids.iter().enumerate().take(3) {
            let a = core
                .on_entry_fill(s, id, px, qty, t0 + 1_000 + idx as i64)
                .expect("fill");
            assert_eq!(a.len(), 1);
        }
        let (s4, ref id4, px4, qty4) = bids[3];
        let a4 = core
            .on_entry_fill(s4, id4, px4, qty4, t0 + 2_000)
            .expect("4th fill");
        assert_eq!(core.open_position_count(), 4);
        assert_eq!(core.armed_bid_count(), 0);
        // 1 TP placement + 32 cancels of remaining armed bids
        assert_eq!(a4.len(), 33);
    }

    #[test]
    fn cancel_race_tp_fill_aborts_pending_sl_ioc_and_partial_tp_fill_releases_remaining_only() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        let actions = core.on_minute_close(t0, t0 + 100).expect("requote");
        let find_bid = |sym: usize| {
            actions
                .iter()
                .find_map(|a| match a {
                    WickAction::PlacePostOnlyBid {
                        sym_idx,
                        client_order_id,
                        price,
                        qty,
                        ..
                    } if *sym_idx == sym => Some((client_order_id.clone(), *price, *qty)),
                    _ => None,
                })
                .expect("armed bid")
        };

        // --- Subcase A: Full cancel-race TP fill during pending SL -> ZERO IOC emitted (no double-sell) ---
        let (bid1_id, bid1_px, bid1_qty) = find_bid(1);
        let fill1 = core
            .on_entry_fill(1, &bid1_id, bid1_px, bid1_qty, t0 + 1_000)
            .expect("entry 1");
        let tp1_id = match &fill1[0] {
            WickAction::PlacePostOnlyTpSell {
                client_order_id, ..
            } => client_order_id.clone(),
            other => panic!("expected TP sell, got {other:?}"),
        };

        core.on_quote(1, 90.0, 90.1);
        let sl1 = core.on_trade(1, 90.16, t0 + 2_000);
        assert!(matches!(
            sl1.as_slice(),
            [WickAction::CancelOrder { client_order_id, reason: CancelReason::CatastrophicSl, .. }]
            if client_order_id == &tp1_id
        ));

        // During 250ms cancel window, TP1 fills in full -> accepted cleanly as TpPassive, aborts IOC!
        let closed1 = core
            .on_exit_fill(1, &tp1_id, 100.0, bid1_qty, true, t0 + 2_100)
            .expect("cancel-race tp fill")
            .expect("position closed");
        assert_eq!(closed1.reason, ExitReason::TpPassive);
        assert_eq!(core.open_position_count(), 0);
        // Late cancel/reject ack and subsequent clock ticks MUST NOT emit any IOC sell!
        assert!(core.on_order_canceled(1, &tp1_id, t0 + 2_250).is_empty());
        assert!(core.on_clock(t0 + 3_000).is_empty());

        // --- Subcase B: Partial cancel-race TP fill during pending TTL -> IOC emits ONLY remaining qty ---
        let (bid2_id, bid2_px, bid2_qty) = find_bid(2);
        let entry2_ms = t0 + 2_000;
        let fill2 = core
            .on_entry_fill(2, &bid2_id, bid2_px, bid2_qty, entry2_ms)
            .expect("entry 2");
        let tp2_id = match &fill2[0] {
            WickAction::PlacePostOnlyTpSell {
                client_order_id, ..
            } => client_order_id.clone(),
            other => panic!("expected TP sell, got {other:?}"),
        };

        let ttl2 = core.on_clock(entry2_ms + 3_600_000);
        assert!(matches!(
            ttl2.as_slice(),
            [WickAction::CancelOrder { client_order_id, reason: CancelReason::TtlTimeout, .. }]
            if client_order_id == &tp2_id
        ));

        // Partial TP fill (1.0 out of bid2_qty) during cancel window
        let partial_qty = 1.0;
        let expected_rem = bid2_qty - partial_qty;
        assert!(core
            .on_exit_fill(2, &tp2_id, 100.0, partial_qty, true, entry2_ms + 3_600_100)
            .expect("partial cancel-race tp fill")
            .is_none());

        // Cancel ack releases gated IOC ONLY for expected_rem
        let released2 = core.on_order_canceled(2, &tp2_id, entry2_ms + 3_600_250);
        let ioc2_id = match released2.as_slice() {
            [WickAction::PlaceLimitIocSell {
                client_order_id,
                qty,
                reason: ExitReason::TtlTimeout,
                attempt: 0,
                ..
            }] => {
                assert!((*qty - expected_rem).abs() < 1e-9);
                client_order_id.clone()
            }
            other => panic!("expected gated IOC for remaining qty, got {other:?}"),
        };

        // If IOC attempt 0 is rejected (e.g., risk/exchange reject), retry schedule MUST stay active!
        assert!(core
            .on_order_rejected(2, &ioc2_id, entry2_ms + 3_600_260)
            .is_empty());
        let retry1 = core.on_clock(entry2_ms + 3_600_750);
        assert!(matches!(
            retry1.as_slice(),
            [WickAction::PlaceLimitIocSell { attempt: 1, qty, .. }] if (*qty - expected_rem).abs() < 1e-9
        ));
    }

    #[test]
    fn tp_cancel_ack_timeout_retries_cancel_then_escalates_without_double_sell() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        let actions = core.on_minute_close(t0, t0 + 100).expect("requote");
        let (bid_id, bid_px, bid_qty) = actions
            .iter()
            .find_map(|a| match a {
                WickAction::PlacePostOnlyBid {
                    sym_idx: 1,
                    client_order_id,
                    price,
                    qty,
                    ..
                } => Some((client_order_id.clone(), *price, *qty)),
                _ => None,
            })
            .expect("armed bid");

        let fill = core
            .on_entry_fill(1, &bid_id, bid_px, bid_qty, t0 + 1_000)
            .expect("fill");
        let tp_id = match &fill[0] {
            WickAction::PlacePostOnlyTpSell {
                client_order_id, ..
            } => client_order_id.clone(),
            other => panic!("expected TP sell, got {other:?}"),
        };

        core.on_quote(1, 90.0, 90.1);
        let sl = core.on_trade(1, 90.16, t0 + 2_000);
        assert_eq!(sl.len(), 1);
        assert!(matches!(sl[0], WickAction::CancelOrder { .. }));

        // Before TP_CANCEL_ACK_TIMEOUT_MS -> no duplicate cancel or premature IOC.
        assert!(core
            .on_clock(t0 + 2_000 + TP_CANCEL_ACK_TIMEOUT_MS - 1)
            .is_empty());

        // Attempt 2 cancel retry
        let r2 = core.on_clock(t0 + 2_000 + TP_CANCEL_ACK_TIMEOUT_MS);
        assert!(matches!(
            r2.as_slice(),
            [WickAction::CancelOrder { client_order_id, .. }] if client_order_id == &tp_id
        ));

        // Attempt 3 cancel retry
        let r3 = core.on_clock(t0 + 2_000 + 2 * TP_CANCEL_ACK_TIMEOUT_MS);
        assert!(matches!(
            r3.as_slice(),
            [WickAction::CancelOrder { client_order_id, .. }] if client_order_id == &tp_id
        ));

        // Exceeded TP_CANCEL_MAX_RETRIES -> EmitExitEscalation (never unprotected IOC while TP may be live!)
        let esc = core.on_clock(t0 + 2_000 + 3 * TP_CANCEL_ACK_TIMEOUT_MS);
        assert!(matches!(
            esc.as_slice(),
            [WickAction::EmitExitEscalation {
                sym_idx: 1,
                reason: ExitReason::CatastrophicSl,
                attempts: TP_CANCEL_MAX_RETRIES,
                ..
            }]
        ));
    }

    #[test]
    fn cancel_race_requote_bid_fill_opens_managed_position_cancels_replacement_and_arms_tp() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        // Minute T: arm initial bids
        let actions_t0 = core.on_minute_close(t0, t0 + 100).expect("requote t0");
        let (old_bid_id, old_px, old_qty, old_score) = actions_t0
            .iter()
            .find_map(|a| match a {
                WickAction::PlacePostOnlyBid {
                    sym_idx: 1,
                    client_order_id,
                    price,
                    qty,
                    score,
                    ..
                } => Some((client_order_id.clone(), *price, *qty, *score)),
                _ => None,
            })
            .expect("initial bid");

        // Minute T+1: requote moves old_bid_id into canceling_bids and places replacement new_bid_id
        for s in 0..EXPECTED_SYMBOL_COUNT {
            core.ring_mut()
                .push_live_bar(
                    s,
                    OhlcvBar {
                        bar_open_ms: t0,
                        open: 100.0,
                        high: 100.5,
                        low: 99.5,
                        close: 100.0,
                        turnover: 10_000.0,
                    },
                )
                .expect("live bar");
        }
        core.on_quote(1, 100.95, 101.05);
        let actions_t1 = core
            .on_minute_close(t0 + MINUTE_MS, t0 + MINUTE_MS + 100)
            .expect("requote t1");
        assert_eq!(core.canceling_bid_count(), 36);
        let new_bid_id = actions_t1
            .iter()
            .find_map(|a| match a {
                WickAction::PlacePostOnlyBid {
                    sym_idx: 1,
                    client_order_id,
                    ..
                } => Some(client_order_id.clone()),
                _ => None,
            })
            .expect("replacement bid");
        assert_ne!(old_bid_id, new_bid_id);

        // Cancel-race fill arrives on old_bid_id during 250ms cancel window!
        let prev_q50_len = core.rolling_q50().len();
        let race_actions = core
            .on_entry_fill(1, &old_bid_id, old_px, old_qty, t0 + MINUTE_MS + 150)
            .expect("cancel-race bid fill must succeed");
        assert_eq!(core.open_position_count(), 1);
        assert_eq!(core.rolling_q50().len(), prev_q50_len + 1);
        assert!((core.rolling_q50().as_vec().last().copied().unwrap() - old_score).abs() < 1e-12);

        // Must arm TP SELL at old anchor_mid (100.0) AND immediately emit CancelOrder for replacement new_bid_id!
        assert_eq!(race_actions.len(), 2);
        assert!(matches!(
            &race_actions[0],
            WickAction::PlacePostOnlyTpSell { sym_idx: 1, price, qty, .. }
            if (*price - 100.0).abs() < 1e-9 && (*qty - old_qty).abs() < 1e-9
        ));
        assert!(matches!(
            &race_actions[1],
            WickAction::CancelOrder { client_order_id, sym_idx: 1, reason: CancelReason::Requote, .. }
            if client_order_id == &new_bid_id
        ));

        // Different entry order (new_bid_id) attempting to fill on already-open symbol MUST error.
        assert!(core
            .on_entry_fill(1, &new_bid_id, 99.0, old_qty, t0 + MINUTE_MS + 160)
            .is_err());

        // OrderCanceled / OrderRejected cleanly removes remaining canceling_bids entries.
        let before_cancels = core.canceling_bid_count();
        core.on_order_canceled(1, &new_bid_id, t0 + MINUTE_MS + 250);
        assert_eq!(core.canceling_bid_count(), before_cancels - 1);
    }

    #[test]
    fn partial_entry_fills_accumulate_vwap_record_q50_once_and_replace_tp_qty() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        let actions = core.on_minute_close(t0, t0 + 100).expect("requote");
        let (bid_id, _bid_px, bid_qty) = actions
            .iter()
            .find_map(|a| match a {
                WickAction::PlacePostOnlyBid {
                    sym_idx: 1,
                    client_order_id,
                    price,
                    qty,
                    ..
                } => Some((client_order_id.clone(), *price, *qty)),
                _ => None,
            })
            .expect("armed bid");
        assert!(bid_qty >= 2.5);
        let prev_q50_len = core.rolling_q50().len();

        // Clip 1: 1.0 @ 98.0 -> opens position, records rolling_q50 ONCE, arms TP1 for 1.0
        let a1 = core
            .on_entry_fill(1, &bid_id, 98.0, 1.0, t0 + 1_000)
            .expect("clip 1");
        assert_eq!(core.rolling_q50().len(), prev_q50_len + 1);
        let tp1_id = match a1.as_slice() {
            [WickAction::PlacePostOnlyTpSell {
                client_order_id,
                qty,
                ..
            }] => {
                assert!((*qty - 1.0).abs() < 1e-9);
                client_order_id.clone()
            }
            other => panic!("expected TP1 for clip 1, got {other:?}"),
        };

        // Clip 2 on SAME bid_id: 1.5 @ 97.6 -> accumulates VWAP = (98.0 + 146.4) / 2.5 = 97.76,
        // does NOT duplicate rolling_q50, cancels TP1 to replace with cumulative qty = 2.5!
        let a2 = core
            .on_entry_fill(1, &bid_id, 97.6, 1.5, t0 + 1_100)
            .expect("clip 2");
        assert_eq!(core.rolling_q50().len(), prev_q50_len + 1);
        let snap = core.open_position_snapshot(1).expect("open pos");
        assert!((snap.fill_px - 97.76).abs() < 1e-12);
        assert!((snap.initial_qty - 2.5).abs() < 1e-12);
        assert!((snap.remaining_qty - 2.5).abs() < 1e-12);
        assert!(matches!(
            a2.as_slice(),
            [WickAction::CancelOrder { client_order_id, reason: CancelReason::Requote, .. }]
            if client_order_id == &tp1_id
        ));

        // Once TP1 cancels -> replacement TP2 is placed for full cumulative qty = 2.5!
        let a3 = core.on_order_canceled(1, &tp1_id, t0 + 1_350);
        let tp2_id = match a3.as_slice() {
            [WickAction::PlacePostOnlyTpSell {
                client_order_id,
                qty,
                price,
                ..
            }] => {
                assert!((*qty - 2.5).abs() < 1e-9);
                assert!((*price - 100.0).abs() < 1e-9);
                client_order_id.clone()
            }
            other => panic!("expected replacement TP2 for 2.5 qty, got {other:?}"),
        };

        // Full TP2 exit closes position with exact VWAP entry_px = 97.76 and filled_qty = 2.5.
        let closed = core
            .on_exit_fill(1, &tp2_id, 100.0, 2.5, true, t0 + 2_000)
            .expect("exit fill")
            .expect("closed");
        assert!((closed.entry_px - 97.76).abs() < 1e-12);
        assert!((closed.filled_qty - 2.5).abs() < 1e-12);
        assert_eq!(core.open_position_count(), 0);
    }

    #[test]
    fn forward_only_utc_rollover_in_engine_preserves_daily_kill_on_backward_ts() {
        let day1_ms = 1_765_152_000_000; // 2025-12-08
        let prev_day_ms = day1_ms - 86_400_000; // 2025-12-07
        let next_day_ms = day1_ms + 86_400_000; // 2025-12-09
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let ensemble = test_ensemble(2.0);

        let mut persisted = StrategyBV2PersistedState::initial(
            ensemble.model_sha256(),
            ensemble.rolling_seed_scores(),
            day1_ms,
            1000.0,
        )
        .expect("initial");
        persisted.daily_kill_halted = true;
        persisted.emergency_max_dd_halted = true;
        persisted.equity_usd = Some(940.0);

        // Restart with init_timestamp_ms = 0 (1970-01-01): MUST NOT clear daily_kill_halted!
        let mut core = GbdtWickCore::new(cfg, ensemble, 0, Some(persisted)).expect("core");
        assert_eq!(core.day_utc(), "2025-12-08");
        assert!(core.is_daily_kill_halted());
        assert!(core.is_emergency_max_dd_halted());

        // Backward clock ticks (epoch 0 and yesterday): daily_kill_halted stays latched!
        core.on_clock(0);
        core.on_clock(prev_day_ms);
        assert_eq!(core.day_utc(), "2025-12-08");
        assert!(core.is_daily_kill_halted());
        assert!(core.is_emergency_max_dd_halted());

        // Next UTC day: daily_kill_halted clears, emergency_max_dd_halted stays sticky!
        core.on_clock(next_day_ms);
        assert_eq!(core.day_utc(), "2025-12-09");
        assert!(!core.is_daily_kill_halted());
        assert!(core.is_emergency_max_dd_halted());
    }

    #[test]
    fn ioc_retry_at_250bps_cap_clamps_within_slippage_cap_on_coarse_tick() {
        let t0 = 1_765_152_000_000;
        let mut precs = test_precisions();
        precs[1].tick_size = 0.1; // Coarse 0.1 tick on sym 1
        let cfg = GbdtWickConfig::strategy_b_v2_default(precs, 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        let actions = core.on_minute_close(t0, t0 + 100).expect("requote");
        let (bid_id, bid_px, bid_qty) = actions
            .iter()
            .find_map(|a| match a {
                WickAction::PlacePostOnlyBid {
                    sym_idx: 1,
                    client_order_id,
                    price,
                    qty,
                    ..
                } => Some((client_order_id.clone(), *price, *qty)),
                _ => None,
            })
            .expect("armed bid");

        let fill = core
            .on_entry_fill(1, &bid_id, bid_px, bid_qty, t0 + 1_000)
            .expect("fill");
        let tp_id = match &fill[0] {
            WickAction::PlacePostOnlyTpSell {
                client_order_id, ..
            } => client_order_id.clone(),
            other => panic!("expected TP, got {other:?}"),
        };

        // Trigger SL and cancel TP; set bid1 = 100.1 right before retry #2/#3 (250 bps cap).
        core.on_quote(1, 90.0, 90.2);
        let _ = core.on_trade(1, 90.16, t0 + 2_000);
        let _ = core.on_order_canceled(1, &tp_id, t0 + 2_100);
        let _ = core.on_clock(t0 + 2_600); // retry #1 (200 bps)

        core.on_quote(1, 100.1, 100.2);
        let r2 = core.on_clock(t0 + 3_100); // retry #2 (250 bps cap)
        match r2.as_slice() {
            [WickAction::PlaceLimitIocSell {
                attempt: 2,
                slippage_bps,
                price,
                ..
            }] => {
                assert!((*slippage_bps - 250.0).abs() < 1e-9);
                assert!((*price - 97.6).abs() < 1e-9, "expected 97.6, got {price}");
                let adverse_bps = (100.1 - *price) / 100.1 * 10_000.0;
                assert!(
                    adverse_bps <= 250.0,
                    "adverse_bps={adverse_bps} exceeded 250 cap"
                );
            }
            other => panic!("expected retry #2 IOC sell, got {other:?}"),
        }
    }

    #[test]
    fn restart_restores_persisted_equity_usd_and_does_not_trip_emergency_max_dd() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let ensemble = test_ensemble(2.0);

        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join("strategy_b_v2_state.json");

        // Profitable account grew $1,000 -> $1,200 (peak_usd = 1200.0, equity_usd = Some(1200.0))
        let mut saved = StrategyBV2PersistedState::initial(
            ensemble.model_sha256(),
            ensemble.rolling_seed_scores(),
            t0,
            1000.0,
        )
        .expect("initial");
        saved.equity_usd = Some(1200.0);
        saved.peak_usd = 1200.0;
        saved.save_atomic(&state_path).expect("save");

        let loaded = StrategyBV2PersistedState::load_from_path(&state_path)
            .expect("load")
            .expect("some");
        assert_eq!(loaded.equity_usd, Some(1200.0));

        // Restart with initial_equity_usd = 1000.0 and loaded state:
        // MUST restore equity_usd = 1200.0 (not 1000.0!) so DD = 0% and EMERGENCY_MAX_DD stays false!
        let mut core = GbdtWickCore::new(cfg, ensemble, t0 + 60_000, Some(loaded)).expect("core");
        assert!((core.equity_usd() - 1200.0).abs() < 1e-12);
        assert!((core.peak_usd() - 1200.0).abs() < 1e-12);

        core.on_clock(t0 + 120_000);
        assert!(!core.is_emergency_max_dd_halted());
        assert!(!core.is_daily_kill_halted());
        assert_eq!(core.persisted_state().equity_usd, Some(1200.0));
    }

    #[test]
    fn order_rejected_handles_tp_rearm_escalation_and_canceling_tp_release() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        let actions = core.on_minute_close(t0, t0 + 100).expect("requote");
        let (bid1_id, bid1_px, bid1_qty) = actions
            .iter()
            .find_map(|a| match a {
                WickAction::PlacePostOnlyBid {
                    sym_idx: 1,
                    client_order_id,
                    price,
                    qty,
                    ..
                } => Some((client_order_id.clone(), *price, *qty)),
                _ => None,
            })
            .expect("bid 1");

        let fill1 = core
            .on_entry_fill(1, &bid1_id, bid1_px, bid1_qty, t0 + 1_000)
            .expect("fill 1");
        let mut cur_tp_id = match &fill1[0] {
            WickAction::PlacePostOnlyTpSell {
                client_order_id, ..
            } => client_order_id.clone(),
            other => panic!("expected TP sell, got {other:?}"),
        };

        // Market below tp_px (100.0): rejecting TP re-arms up to TP_REARM_MAX_RETRIES times, then escalates!
        core.on_quote(1, 98.5, 98.6);
        for attempt in 1..=TP_REARM_MAX_RETRIES {
            let rearm =
                core.on_order_rejected(1, &cur_tp_id, t0 + 1_000 + i64::from(attempt) * 100);
            cur_tp_id = match rearm.as_slice() {
                [WickAction::PlacePostOnlyTpSell {
                    client_order_id,
                    qty,
                    ..
                }] => {
                    assert!((*qty - bid1_qty).abs() < 1e-9);
                    client_order_id.clone()
                }
                other => panic!("expected re-armed TP sell on attempt {attempt}, got {other:?}"),
            };
        }
        let esc = core.on_order_rejected(1, &cur_tp_id, t0 + 2_000);
        assert!(matches!(
            esc.as_slice(),
            [WickAction::EmitExitEscalation {
                sym_idx: 1,
                reason: ExitReason::TpPassive,
                ..
            }]
        ));

        // On sym 2: SL cancels TP -> if cancel/TP receives OrderRejected, gated IOC MUST still release!
        let (bid2_id, bid2_px, bid2_qty) = actions
            .iter()
            .find_map(|a| match a {
                WickAction::PlacePostOnlyBid {
                    sym_idx: 2,
                    client_order_id,
                    price,
                    qty,
                    ..
                } => Some((client_order_id.clone(), *price, *qty)),
                _ => None,
            })
            .expect("bid 2");
        let fill2 = core
            .on_entry_fill(2, &bid2_id, bid2_px, bid2_qty, t0 + 1_000)
            .expect("fill 2");
        let tp2_id = match &fill2[0] {
            WickAction::PlacePostOnlyTpSell {
                client_order_id, ..
            } => client_order_id.clone(),
            other => panic!("expected TP2 sell, got {other:?}"),
        };
        core.on_quote(2, 90.0, 90.1);
        let sl2 = core.on_trade(2, 90.16, t0 + 2_500);
        assert!(matches!(sl2.as_slice(), [WickAction::CancelOrder { .. }]));

        let released = core.on_order_rejected(2, &tp2_id, t0 + 2_600);
        assert!(matches!(
            released.as_slice(),
            [WickAction::PlaceLimitIocSell {
                sym_idx: 2,
                reason: ExitReason::CatastrophicSl,
                attempt: 0,
                ..
            }]
        ));
    }

    #[test]
    fn burst_delayed_ioc_attempt_0_fill_after_retry_1_closes_position_without_leak() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        let actions = core.on_minute_close(t0, t0 + 100).expect("requote");
        let (bid_id, bid_px, bid_qty) = actions
            .iter()
            .find_map(|a| match a {
                WickAction::PlacePostOnlyBid {
                    sym_idx: 1,
                    client_order_id,
                    price,
                    qty,
                    ..
                } => Some((client_order_id.clone(), *price, *qty)),
                _ => None,
            })
            .expect("armed bid");

        let fill = core
            .on_entry_fill(1, &bid_id, bid_px, bid_qty, t0 + 1_000)
            .expect("entry fill");
        let tp_id = match &fill[0] {
            WickAction::PlacePostOnlyTpSell {
                client_order_id, ..
            } => client_order_id.clone(),
            other => panic!("expected TP sell, got {other:?}"),
        };

        // Trigger SL at t0 + 2_000, cancel TP, release IOC attempt 0 at t0 + 2_100.
        core.on_quote(1, 90.0, 90.2);
        let _ = core.on_trade(1, 90.16, t0 + 2_000);
        let released = core.on_order_canceled(1, &tp_id, t0 + 2_100);
        let ioc0_id = match released.as_slice() {
            [WickAction::PlaceLimitIocSell {
                client_order_id,
                attempt: 0,
                ..
            }] => client_order_id.clone(),
            other => panic!("expected IOC attempt 0, got {other:?}"),
        };

        // Under 750ms burst latency, 500ms clock fires retry attempt 1 BEFORE ioc0 settles.
        let retry1 = core.on_clock(t0 + 2_600);
        let ioc1_id = match retry1.as_slice() {
            [WickAction::PlaceLimitIocSell {
                client_order_id,
                attempt: 1,
                ..
            }] => client_order_id.clone(),
            other => panic!("expected IOC retry attempt 1, got {other:?}"),
        };
        assert_ne!(ioc0_id, ioc1_id);

        // At t0 + 2_850 (750ms after ioc0), burst-delayed ioc0 fills in full -> MUST close cleanly!
        let (closed, close_actions) = core
            .on_exit_fill_with_actions(1, &ioc0_id, 90.0, bid_qty, false, t0 + 2_850)
            .expect("burst-delayed attempt 0 fill must be accepted");
        let closed = closed.expect("position closed");
        assert_eq!(closed.reason, ExitReason::CatastrophicSl);
        assert!(close_actions.is_empty());
        assert_eq!(core.open_position_count(), 0);

        // Late cancel/reject on orphaned retry attempt 1 must be a clean no-op with zero errors.
        assert!(core.on_order_canceled(1, &ioc1_id, t0 + 3_350).is_empty());
        assert!(core.on_order_rejected(1, &ioc1_id, t0 + 3_350).is_empty());
        assert_eq!(core.open_position_count(), 0);
    }

    #[test]
    fn partial_entry_cancels_resting_bid_on_sl_ttl_and_tp_close_and_retains_canceling_bid() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
        warm_up_core(&mut core, t0);

        let actions = core.on_minute_close(t0, t0 + 100).expect("requote");
        let find_bid = |sym: usize| {
            actions
                .iter()
                .find_map(|a| match a {
                    WickAction::PlacePostOnlyBid {
                        sym_idx,
                        client_order_id,
                        price,
                        qty,
                        ..
                    } if *sym_idx == sym => Some((client_order_id.clone(), *price, *qty)),
                    _ => None,
                })
                .expect("armed bid")
        };

        // --- Subcase A: SL trigger while 70% of entry bid is still resting cancels entry bid + TP ---
        let (bid1_id, bid1_px, bid1_qty) = find_bid(1);
        let clip1 = (bid1_qty * 0.30 * 100.0).floor() / 100.0;
        let a1 = core
            .on_entry_fill(1, &bid1_id, bid1_px, clip1, t0 + 1_000)
            .expect("clip 1");
        let tp1_id = match a1.as_slice() {
            [WickAction::PlacePostOnlyTpSell {
                client_order_id, ..
            }] => client_order_id.clone(),
            other => panic!("expected TP1, got {other:?}"),
        };

        core.on_quote(1, 90.0, 90.2);
        let sl_actions = core.on_trade(1, 90.16, t0 + 2_000);
        assert_eq!(sl_actions.len(), 2);
        assert!(matches!(
            &sl_actions[0],
            WickAction::CancelOrder {
                client_order_id,
                sym_idx: 1,
                reason: CancelReason::CatastrophicSl,
                ..
            } if client_order_id == &bid1_id
        ));
        assert!(matches!(
            &sl_actions[1],
            WickAction::CancelOrder {
                client_order_id,
                sym_idx: 1,
                reason: CancelReason::CatastrophicSl,
                ..
            } if client_order_id == &tp1_id
        ));

        // --- Subcase B: TP close while 70% of entry bid is still resting cancels entry bid ---
        let (bid2_id, bid2_px, bid2_qty) = find_bid(2);
        let clip2 = (bid2_qty * 0.30 * 100.0).floor() / 100.0;
        let prev_q50_len = core.rolling_q50().len();
        let a2 = core
            .on_entry_fill(2, &bid2_id, bid2_px, clip2, t0 + 1_000)
            .expect("sym 2 clip 1");
        assert_eq!(core.rolling_q50().len(), prev_q50_len + 1);
        let tp2_id = match a2.as_slice() {
            [WickAction::PlacePostOnlyTpSell {
                client_order_id, ..
            }] => client_order_id.clone(),
            other => panic!("expected TP2, got {other:?}"),
        };

        let (closed2, close_actions2) = core
            .on_exit_fill_with_actions(2, &tp2_id, 100.0, clip2, true, t0 + 1_500)
            .expect("TP2 close");
        assert!(closed2.is_some());
        assert_eq!(core.open_position_count(), 1); // sym 1 still open; sym 2 closed
        assert!(matches!(
            close_actions2.as_slice(),
            [WickAction::CancelOrder {
                client_order_id,
                sym_idx: 2,
                reason: CancelReason::Requote,
                ..
            }] if client_order_id == &bid2_id
        ));

        // --- Subcase C: Partial cancel-race fill on canceling_bids retains bid until full or canceled ---
        let race_clip_a = (bid2_qty * 0.20 * 100.0).floor() / 100.0;
        let race_clip_b = (bid2_qty * 0.25 * 100.0).floor() / 100.0;
        let race_actions_a = core
            .on_entry_fill(2, &bid2_id, bid2_px, race_clip_a, t0 + 1_600)
            .expect("cancel-race partial clip A must find retained canceling bid");
        assert!(matches!(
            race_actions_a.as_slice(),
            [WickAction::PlacePostOnlyTpSell { .. }]
        ));
        // Must NOT double-count rolling_q50 for the same entry order!
        assert_eq!(core.rolling_q50().len(), prev_q50_len + 1);
        // Remaining unfilled bid must STILL be tracked in canceling_bids until full or OrderCanceled.
        let race_actions_b = core
            .on_entry_fill(2, &bid2_id, bid2_px, race_clip_b, t0 + 1_650)
            .expect("cancel-race partial clip B must succeed");
        assert!(matches!(
            race_actions_b.as_slice(),
            [WickAction::CancelOrder {
                reason: CancelReason::Requote,
                ..
            }]
        ));
        // OrderCanceled removes remaining canceling_bids entry cleanly.
        let before_canceling = core.canceling_bid_count();
        core.on_order_canceled(2, &bid2_id, t0 + 1_750);
        assert_eq!(core.canceling_bid_count(), before_canceling - 1);
    }

    #[test]
    fn dual_liq_shadow_observer_never_alters_live_actions_or_cb_state() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut baseline =
            GbdtWickCore::new(cfg.clone(), test_ensemble(2.0), t0, None).expect("baseline core");
        let mut shadowed =
            GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("shadowed core");
        warm_up_core(&mut baseline, t0);
        warm_up_core(&mut shadowed, t0);

        // Inject massive aligned dual-venue long-liquidation cascade ($50M across Binance SELL + Bybit Buy)
        // plus non-long liquidations that must be ignored.
        assert!(shadowed.on_liquidation_event(
            Some(0),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            30_000_000.0,
            t0 - 15_000
        ));
        assert!(shadowed.on_liquidation_event(
            Some(1),
            LiquidationVenue::BybitLinear,
            RawLiquidationSide::Buy,
            20_000_000.0,
            t0 - 5_000
        ));
        assert!(!shadowed.on_liquidation_event(
            Some(2),
            LiquidationVenue::BybitLinear,
            RawLiquidationSide::Sell,
            99_000_000.0,
            t0 - 2_000
        ));

        let base_actions = baseline.on_minute_close(t0, t0 + 100).expect("baseline");
        let shad_actions = shadowed.on_minute_close(t0, t0 + 100).expect("shadowed");

        // Strict zero-behavioral-change invariance across orders, CB state, and persisted state.
        assert_eq!(base_actions, shad_actions);
        assert!(!base_actions.is_empty());
        assert_eq!(
            baseline.cb_blocked_until_ms(),
            shadowed.cb_blocked_until_ms()
        );
        assert_eq!(baseline.armed_bid_count(), shadowed.armed_bid_count());
        assert_eq!(baseline.persisted_state(), shadowed.persisted_state());
        assert_eq!(baseline.state_dirty(), shadowed.state_dirty());

        // Meanwhile, shadow telemetry accurately records the $50M cascade and lead over native CB.
        let snap = shadowed
            .last_shadow_dual_liq_snapshot()
            .expect("shadow snapshot populated on minute close");
        assert!((snap.market_long_liq_60s_usd - 50_000_000.0).abs() < 1e-6);
        assert!(snap.cond_dual_liq_60s);
        assert!(snap.shadow_would_block);
        assert!(!snap.native_cb_active);
        assert!(snap.shadow_led_native_cb);
        assert_eq!(snap.suppressed_symbol_count, 2);
        assert_eq!(snap.shadow_lead_count, 1);
        assert_eq!(snap.ignored_non_long_events, 1);
        assert!(shadowed.shadow_symbol_would_suppress(0, t0));
        assert!(shadowed.shadow_symbol_would_suppress(1, t0));
        assert!(!shadowed.shadow_symbol_would_suppress(2, t0));
    }

    #[test]
    fn dual_liq_shadow_does_not_claim_lead_during_existing_native_cb_cooldown() {
        let t0 = 1_765_152_000_000;
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        let mut persisted = StrategyBV2PersistedState::initial(
            test_ensemble(2.0).model_sha256(),
            test_ensemble(2.0).rolling_seed_scores(),
            t0,
            1000.0,
        )
        .expect("persisted");
        // Native CB already active from a prior minute (cooldown expires 59m in the future).
        persisted.cb_blocked_until_ms = t0 + 3_540_000;
        let mut core =
            GbdtWickCore::new(cfg, test_ensemble(2.0), t0, Some(persisted)).expect("core");
        warm_up_core(&mut core, t0);

        assert!(core.on_liquidation_event(
            Some(0),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            5_000_000.0,
            t0 - 5_000
        ));
        let actions = core.on_minute_close(t0, t0 + 100).expect("minute close");
        assert!(actions.is_empty());
        let cb = core.last_cb_snapshot().expect("cb");
        assert!(!cb.triggered);
        let snap = core.last_shadow_dual_liq_snapshot().expect("shadow");
        assert!(snap.cond_dual_liq_60s);
        assert!(snap.native_cb_active);
        assert!(!snap.shadow_led_native_cb);
        assert_eq!(snap.shadow_lead_count, 0);
    }

    #[test]
    fn regime_sizing_scales_slot_notional_across_isolated_partial_and_broad_sync() {
        use crate::config::RegimeSizingPolicy;
        use crate::features::MarketSyncRegime;
        use crate::ring_buffer::{OhlcvBar, MINUTE_MS, WARMUP_BARS_REQUIRED};

        let run_case = |btc_ret_bp: f64,
                        alt_ret_bp: f64,
                        policy: Option<RegimeSizingPolicy>|
         -> (
            MarketSyncRegime,
            Vec<(usize, f64)>,
            StrategyBV2PersistedState,
        ) {
            let t0 = 1_765_152_000_000_i64;
            let mut precisions = test_precisions();
            // Simulate realistic BTC min clip (~$90 at $90k) vs alt ($5 min notional) to verify
            // graceful skip at 0.25x ($62.5) without panic.
            precisions[0].tick_size = 0.1;
            precisions[0].qty_step = 0.001;
            precisions[0].min_order_qty = 0.001;
            let mut cfg = GbdtWickConfig::strategy_b_v2_default(precisions, 1000.0);
            cfg.regime_sizing = policy;
            let mut core = GbdtWickCore::new(cfg, test_ensemble(2.0), t0, None).expect("core");
            let start = t0 - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
            let btc_scale = (btc_ret_bp * 1e-4).exp();
            let alt_scale = (alt_ret_bp * 1e-4).exp();
            for m in 0..WARMUP_BARS_REQUIRED {
                let open_ms = start + (m as i64) * MINUTE_MS;
                let is_last = m + 1 == WARMUP_BARS_REQUIRED;
                for s in 0..EXPECTED_SYMBOL_COUNT {
                    let base = if s == 0 { 90_000.0 } else { 100.0 };
                    let close = if is_last {
                        base * if s == 0 { btc_scale } else { alt_scale }
                    } else {
                        base
                    };
                    core.ring_mut()
                        .ingest_closed_bar(
                            s,
                            OhlcvBar {
                                bar_open_ms: open_ms,
                                open: base,
                                high: base.max(close),
                                low: base.min(close),
                                close,
                                turnover: 5_000.0,
                            },
                        )
                        .expect("bar");
                }
            }
            for s in 0..EXPECTED_SYMBOL_COUNT {
                let px = if s == 0 { 90_000.0 } else { 100.0 };
                core.on_quote(s, px - 0.05, px + 0.05);
            }
            let actions = core.on_minute_close(t0, t0 + 100).expect("minute close");
            let regime = core.last_regime_snapshot().expect("regime snapshot").regime;
            let bids = actions
                .into_iter()
                .filter_map(|a| match a {
                    WickAction::PlacePostOnlyBid {
                        sym_idx,
                        notional_usd,
                        ..
                    } => Some((sym_idx, notional_usd)),
                    _ => None,
                })
                .collect();
            (regime, bids, core.persisted_state())
        };

        let p2 = Some(RegimeSizingPolicy::p2_soft());
        let (iso_reg, iso_bids, iso_state) = run_case(20.0, 0.0, p2);
        assert_eq!(iso_reg, MarketSyncRegime::Isolated);
        // BTC ($90k * 0.001 = $90) exceeds $62.5 slot and is skipped fail-closed; alts quantize to ~$62.5.
        assert!(!iso_bids.iter().any(|(s, _)| *s == 0));
        let alt_iso = iso_bids.iter().find(|(s, _)| *s == 1).expect("alt bid").1;
        assert!(
            (alt_iso - 62.5).abs() < 1.0,
            "isolated 0.25x slot expected ~$62.5, got {alt_iso}"
        );

        let (part_reg, part_bids, _) = run_case(-15.0, -10.0, p2);
        assert_eq!(part_reg, MarketSyncRegime::PartialSync);
        let alt_part = part_bids.iter().find(|(s, _)| *s == 1).expect("alt bid").1;
        assert!(
            (alt_part - 125.0).abs() < 1.0,
            "partial_sync 0.50x slot expected ~$125, got {alt_part}"
        );

        let (sync_reg, sync_bids, _) = run_case(-70.0, -65.0, p2);
        assert_eq!(sync_reg, MarketSyncRegime::BroadSync);
        let alt_sync = sync_bids.iter().find(|(s, _)| *s == 1).expect("alt bid").1;
        assert!(
            (alt_sync - 250.0).abs() < 1.0,
            "broad_sync 1.00x slot expected ~$250, got {alt_sync}"
        );

        // None policy matches uniform 1.00x across all regimes and preserves state schema v1.
        let (_, base_iso_bids, base_state) = run_case(20.0, 0.0, None);
        let alt_base = base_iso_bids
            .iter()
            .find(|(s, _)| *s == 1)
            .expect("alt base bid")
            .1;
        assert!((alt_base - 250.0).abs() < 1.0);
        assert_eq!(iso_state, base_state);
    }
}
