use hft_model_runtime::gbdt::PreparedLightGbmEnsemble;

use crate::config::{GbdtWickConfig, SymbolPrecision, EXPECTED_SYMBOL_COUNT};
use crate::features::{compute_features_and_breaker, CircuitBreakerSnapshot};
use crate::quantize::{ceil_to_tick, floor_to_tick, quantize_entry_bid};
use crate::ring_buffer::MultiSymbolBarRing;
use crate::rolling_quantile::RollingQuantileGate;
use crate::state::{utc_day_string, StrategyBV2PersistedState, STATE_SCHEMA_VERSION_V1};
use crate::GbdtWickError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    Requote,
    CircuitBreaker,
    RiskHalt,
    CatastrophicSl,
    TtlTimeout,
    MaxConcurrentReached,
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

#[derive(Debug, Clone)]
struct ArmedBid {
    client_order_id: String,
    price: f64,
    qty: f64,
    anchor_mid: f64,
    score: f64,
}

#[derive(Debug, Clone)]
struct PendingIocExit {
    client_order_id: String,
    reason: ExitReason,
    base_slippage_bps: f64,
    attempt: u32,
    next_retry_ms: i64,
    escalated: bool,
}

#[derive(Debug, Clone)]
struct OpenPosition {
    fill_px: f64,
    initial_qty: f64,
    remaining_qty: f64,
    tp_px: f64,
    sl_px: f64,
    entry_ms: i64,
    tp_order_id: Option<String>,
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
    ensemble: PreparedLightGbmEnsemble,
    ring: MultiSymbolBarRing,
    rolling_q50: RollingQuantileGate,
    quotes: Vec<QuoteState>,
    armed_bids: Vec<Option<ArmedBid>>,
    open_positions: Vec<Option<OpenPosition>>,
    equity_usd: f64,
    peak_usd: f64,
    day_utc: String,
    day_start_usd: f64,
    cb_blocked_until_ms: i64,
    daily_kill_halted: bool,
    emergency_max_dd_halted: bool,
    last_cb_snapshot: Option<CircuitBreakerSnapshot>,
    next_order_seq: u64,
    state_dirty: bool,
}

impl GbdtWickCore {
    pub fn new(
        config: GbdtWickConfig,
        ensemble: PreparedLightGbmEnsemble,
        now_ms: i64,
        persisted: Option<StrategyBV2PersistedState>,
    ) -> Result<Self, GbdtWickError> {
        config.validate()?;
        if ensemble.feature_names().len() != crate::config::FEATURE_COUNT {
            return Err(GbdtWickError::InvalidConfig(format!(
                "ensemble feature count {} != {}",
                ensemble.feature_names().len(),
                crate::config::FEATURE_COUNT
            )));
        }

        let precisions = config.precision_by_symbol_index()?;
        let ring = MultiSymbolBarRing::new(config.symbols.clone(), config.grace_window_ms)?;

        let state = match persisted {
            Some(mut loaded) => {
                loaded.reconcile_on_load(
                    ensemble.model_sha256(),
                    ensemble.rolling_seed_scores(),
                    now_ms,
                    config.initial_equity_usd,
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
        let n = config.symbols.len();

        Ok(Self {
            equity_usd: config.initial_equity_usd,
            peak_usd: state.peak_usd.max(config.initial_equity_usd),
            day_utc: state.day_utc,
            day_start_usd: state.day_start_usd,
            cb_blocked_until_ms: state.cb_blocked_until_ms,
            daily_kill_halted: state.daily_kill_halted,
            emergency_max_dd_halted: state.emergency_max_dd_halted,
            config,
            precisions,
            ensemble,
            ring,
            rolling_q50,
            quotes: vec![QuoteState::default(); n],
            armed_bids: vec![None; n],
            open_positions: vec![None; n],
            last_cb_snapshot: None,
            next_order_seq: 1,
            state_dirty: false,
        })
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

    pub fn open_position_count(&self) -> usize {
        self.open_positions.iter().filter(|p| p.is_some()).count()
    }

    pub fn armed_bid_count(&self) -> usize {
        self.armed_bids.iter().filter(|b| b.is_some()).count()
    }

    pub fn state_dirty(&self) -> bool {
        self.state_dirty
    }

    pub fn take_state_if_dirty(&mut self) -> Option<StrategyBV2PersistedState> {
        if !self.state_dirty {
            return None;
        }
        self.state_dirty = false;
        Some(self.persisted_state())
    }

    pub fn persisted_state(&self) -> StrategyBV2PersistedState {
        StrategyBV2PersistedState {
            schema_version: STATE_SCHEMA_VERSION_V1.to_string(),
            model_sha256: self.ensemble.model_sha256().to_string(),
            rolling_q50: self.rolling_q50.as_vec(),
            cb_blocked_until_ms: self.cb_blocked_until_ms,
            emergency_max_dd_halted: self.emergency_max_dd_halted,
            daily_kill_halted: self.daily_kill_halted,
            day_utc: self.day_utc.clone(),
            day_start_usd: self.day_start_usd,
            peak_usd: self.peak_usd,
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

        let Some((features, cb_snap)) =
            compute_features_and_breaker(&self.ring, self.config.depth_bps, bar_close_ms)
        else {
            if self.daily_kill_halted || self.emergency_max_dd_halted {
                self.cancel_all_armed_bids(CancelReason::RiskHalt, &mut actions);
            }
            return Ok(actions);
        };

        self.last_cb_snapshot = Some(cb_snap);
        if cb_snap.triggered {
            let next_until = bar_close_ms + self.config.cb_cooldown_ms;
            if next_until > self.cb_blocked_until_ms {
                self.cb_blocked_until_ms = next_until;
                self.state_dirty = true;
            }
        }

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
        let slot_notional_usd = self.equity_usd / (self.config.max_concurrent as f64);

        for (s, feat_row) in features.iter().enumerate().take(EXPECTED_SYMBOL_COUNT) {
            if self.open_positions[s].is_some() {
                continue;
            }
            let scored = self
                .ensemble
                .predict_sanitized(feat_row)
                .map_err(GbdtWickError::ModelInference)?;
            if scored.ensemble_score < threshold {
                continue;
            }

            let q = self.quotes[s];
            if !(q.bid1.is_finite() && q.ask1.is_finite() && q.bid1 > 0.0 && q.ask1 >= q.bid1) {
                continue;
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
                anchor_mid,
                score: scored.ensemble_score,
            });
            actions.push(WickAction::PlacePostOnlyBid {
                client_order_id,
                symbol: self.config.symbols[s].clone(),
                sym_idx: s,
                price: quantized.price,
                qty: quantized.qty,
                notional_usd: quantized.notional_usd,
                anchor_mid,
                score: scored.ensemble_score,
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

        let should_trigger_sl = match &self.open_positions[sym_idx] {
            Some(pos) => pos.pending_ioc.is_none() && px <= pos.sl_px,
            None => false,
        };
        if !should_trigger_sl {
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
        actions
    }

    pub fn on_clock(&mut self, now_ms: i64) -> Vec<WickAction> {
        self.check_utc_rollover_and_halts(now_ms);
        let mut actions = Vec::new();

        for sym_idx in 0..self.open_positions.len() {
            let action_kind = match &self.open_positions[sym_idx] {
                None => continue,
                Some(pos) => {
                    if let Some(pending) = &pos.pending_ioc {
                        if pending.escalated || now_ms < pending.next_retry_ms {
                            None
                        } else if pending.attempt >= self.config.ioc_retry_max {
                            Some(ClockExitStep::Escalate)
                        } else {
                            Some(ClockExitStep::Retry)
                        }
                    } else if now_ms >= pos.entry_ms + self.config.ttl_ms {
                        Some(ClockExitStep::StartTtl)
                    } else {
                        None
                    }
                }
            };

            match action_kind {
                None => {}
                Some(ClockExitStep::StartTtl) => {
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
                }
                Some(ClockExitStep::Retry) => {
                    let next_order_id = self.alloc_order_id("ioc_retry", sym_idx);
                    let ref_px = self.ioc_reference_price(
                        sym_idx,
                        self.open_positions[sym_idx]
                            .as_ref()
                            .map_or(0.0, |p| p.fill_px),
                    );
                    let tick = self.precisions[sym_idx].tick_size;
                    if let Some(pos) = self.open_positions[sym_idx].as_mut() {
                        if let Some(pending) = pos.pending_ioc.as_mut() {
                            pending.attempt += 1;
                            let slippage_bps = (pending.base_slippage_bps
                                + f64::from(pending.attempt) * self.config.ioc_retry_widen_bps)
                                .min(self.config.ioc_slippage_cap_bps);
                            let limit_px =
                                floor_to_tick(ref_px * (1.0 - slippage_bps * 1e-4), tick);
                            pending.client_order_id = next_order_id.clone();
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
                Some(ClockExitStep::Escalate) => {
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
        if self.open_positions[sym_idx].is_some() {
            return Err(GbdtWickError::InvalidExecutionEvent(format!(
                "symbol {} already has an open position",
                self.config.symbols[sym_idx]
            )));
        }
        let armed = self.armed_bids[sym_idx].take().ok_or_else(|| {
            GbdtWickError::InvalidExecutionEvent(format!(
                "no armed bid for symbol {} matching {client_order_id}",
                self.config.symbols[sym_idx]
            ))
        })?;
        if armed.client_order_id != client_order_id {
            self.armed_bids[sym_idx] = Some(armed);
            return Err(GbdtWickError::InvalidExecutionEvent(format!(
                "armed bid client_order_id mismatch for {}: got '{client_order_id}'",
                self.config.symbols[sym_idx]
            )));
        }
        if armed.price <= 0.0 || armed.qty <= 0.0 {
            return Err(GbdtWickError::InvalidExecutionEvent(
                "corrupt armed bid".to_string(),
            ));
        }

        self.rolling_q50.record_entry_fill(armed.score)?;
        self.state_dirty = true;

        let tp_px = ceil_to_tick(armed.anchor_mid, self.precisions[sym_idx].tick_size);
        let sl_px = fill_px * (1.0 - self.config.catastrophic_sl_bps * 1e-4);
        let tp_order_id = self.alloc_order_id("tp", sym_idx);

        self.open_positions[sym_idx] = Some(OpenPosition {
            fill_px,
            initial_qty: filled_qty,
            remaining_qty: filled_qty,
            tp_px,
            sl_px,
            entry_ms: now_ms,
            tp_order_id: Some(tp_order_id.clone()),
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

        if self.open_position_count() >= self.config.max_concurrent {
            self.cancel_all_armed_bids(CancelReason::MaxConcurrentReached, &mut actions);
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
                if pos.tp_order_id.as_deref() != Some(client_order_id) {
                    return actions;
                }
                pos.tp_order_id = None;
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
            let tp_order_id = self.alloc_order_id("tp", sym_idx);
            if let Some(pos) = self.open_positions[sym_idx].as_mut() {
                let qty = pos.remaining_qty;
                pos.tp_order_id = Some(tp_order_id.clone());
                actions.push(WickAction::PlacePostOnlyTpSell {
                    client_order_id: tp_order_id,
                    symbol: self.config.symbols[sym_idx].clone(),
                    sym_idx,
                    price: tp_px,
                    qty,
                });
            }
        }
        actions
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

        let matched_tp = pos.tp_order_id.as_deref() == Some(client_order_id);
        let matched_ioc = pos
            .pending_ioc
            .as_ref()
            .is_some_and(|p| p.client_order_id == client_order_id);
        if !matched_tp && !matched_ioc {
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
        pos.realized_exit_notional_usd += exit_notional;
        pos.realized_gross_pnl_usd += gross_pnl;
        pos.realized_fee_usd += fee_usd;
        let is_closed = pos.remaining_qty <= 1e-12;

        self.equity_usd = (self.equity_usd + net_pnl).max(1.0);
        if self.equity_usd > self.peak_usd {
            self.peak_usd = self.equity_usd;
        }
        self.check_utc_rollover_and_halts(now_ms);
        self.state_dirty = true;

        if is_closed {
            let closed = self.open_positions[sym_idx].take().expect("open pos");
            let total_net_pnl = closed.realized_gross_pnl_usd - closed.realized_fee_usd;
            let avg_exit_px = closed.realized_exit_notional_usd / closed.initial_qty;
            return Ok(Some(ClosedTradeSummary {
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
            }));
        }

        Ok(None)
    }

    fn check_utc_rollover_and_halts(&mut self, now_ms: i64) {
        let cur_day = utc_day_string(now_ms);
        if cur_day != self.day_utc {
            self.day_utc = cur_day;
            self.day_start_usd = self.equity_usd;
            if self.daily_kill_halted {
                self.daily_kill_halted = false;
            }
            self.state_dirty = true;
        }
        let dd_pct = 100.0 * (self.peak_usd - self.equity_usd) / self.peak_usd.max(1.0);
        if dd_pct >= self.config.emergency_max_dd_halt_pct && !self.emergency_max_dd_halted {
            self.emergency_max_dd_halted = true;
            self.state_dirty = true;
        }
        let day_pnl_pct = 100.0 * (self.equity_usd / self.day_start_usd.max(1.0) - 1.0);
        if day_pnl_pct <= self.config.daily_kill_switch_pct && !self.daily_kill_halted {
            self.daily_kill_halted = true;
            self.state_dirty = true;
        }
    }

    fn cancel_all_armed_bids(&mut self, reason: CancelReason, actions: &mut Vec<WickAction>) {
        for sym_idx in 0..self.armed_bids.len() {
            if let Some(armed) = self.armed_bids[sym_idx].take() {
                actions.push(WickAction::CancelOrder {
                    client_order_id: armed.client_order_id,
                    symbol: self.config.symbols[sym_idx].clone(),
                    sym_idx,
                    reason,
                });
            }
        }
    }

    fn start_ioc_exit(&mut self, req: IocExitRequest, actions: &mut Vec<WickAction>) {
        let ioc_order_id = self.alloc_order_id("ioc", req.sym_idx);
        let ref_px = self.ioc_reference_price(req.sym_idx, req.fallback_px);
        let tick = self.precisions[req.sym_idx].tick_size;
        let limit_px = floor_to_tick(ref_px * (1.0 - req.slippage_bps * 1e-4), tick);

        if let Some(pos) = self.open_positions[req.sym_idx].as_mut() {
            if let Some(tp_id) = pos.tp_order_id.take() {
                actions.push(WickAction::CancelOrder {
                    client_order_id: tp_id,
                    symbol: self.config.symbols[req.sym_idx].clone(),
                    sym_idx: req.sym_idx,
                    reason: req.tp_cancel_reason,
                });
            }
            pos.pending_ioc = Some(PendingIocExit {
                client_order_id: ioc_order_id.clone(),
                reason: req.reason,
                base_slippage_bps: req.slippage_bps,
                attempt: 0,
                next_retry_ms: req.now_ms + self.config.ioc_retry_interval_ms,
                escalated: false,
            });
            actions.push(WickAction::PlaceLimitIocSell {
                client_order_id: ioc_order_id,
                symbol: self.config.symbols[req.sym_idx].clone(),
                sym_idx: req.sym_idx,
                price: limit_px,
                qty: pos.remaining_qty,
                reason: req.reason,
                attempt: 0,
                slippage_bps: req.slippage_bps,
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
    StartTtl,
    Retry,
    Escalate,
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
    use crate::config::{ESTABLISHED_ALL_36, FEATURE_COUNT};
    use crate::ring_buffer::{OhlcvBar, MINUTE_MS, WARMUP_BARS_REQUIRED};
    use hft_model_runtime::gbdt::{LightGbmEnsembleV1, LIGHTGBM_ENSEMBLE_SCHEMA_V1};

    fn test_ensemble(leaf_logit: f64) -> PreparedLightGbmEnsemble {
        let feature_names: Vec<String> = (0..FEATURE_COUNT).map(|i| format!("f{i}")).collect();
        let make_booster = |objective: &str, leaf: f64| {
            format!(
                "tree\nversion=v4\nnum_class=1\nnum_tree_per_iteration=1\nmax_feature_idx=50\nobjective={objective}\n\nTree=0\nnum_leaves=1\nnum_cat=0\nleaf_value={leaf}\nis_linear=0\nshrinkage=1\nend of trees\n"
            )
        };
        let ens = LightGbmEnsembleV1 {
            schema_version: LIGHTGBM_ENSEMBLE_SCHEMA_V1.to_string(),
            model_id: "engine_unit_model".to_string(),
            model_sha256: "d".repeat(64),
            feature_names,
            lgbm_clf_std_model: make_booster("binary sigmoid:1", leaf_logit),
            lgbm_clf_et_model: make_booster("binary sigmoid:1", leaf_logit),
            lgbm_reg_huber_model: make_booster("huber", leaf_logit * 100.0),
            rolling_seed_scores: vec![0.50; 25],
        };
        ens.prepare().expect("prepare")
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
        assert!(matches!(
            fill_actions.as_slice(),
            [WickAction::PlacePostOnlyTpSell { price, .. }] if (*price - 100.0).abs() < 1e-9
        ));

        // Trade drops -800 bps (98.0 * 0.92 = 90.16) -> SL fires, cancels TP, places IOC with 150 bps bound.
        core.on_quote(1, 90.0, 90.2);
        let sl_actions = core.on_trade(1, 90.16, t0 + 10_000);
        assert_eq!(sl_actions.len(), 2);
        assert!(matches!(
            sl_actions[0],
            WickAction::CancelOrder {
                reason: CancelReason::CatastrophicSl,
                ..
            }
        ));
        match &sl_actions[1] {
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
        core.on_entry_fill(2, &bid_id, bid_px, bid_qty, entry_ms)
            .expect("entry fill");

        assert!(core.on_clock(entry_ms + 3_599_999).is_empty());
        let ttl_actions = core.on_clock(entry_ms + 3_600_000);
        assert_eq!(ttl_actions.len(), 2);
        assert!(matches!(
            ttl_actions[0],
            WickAction::CancelOrder {
                reason: CancelReason::TtlTimeout,
                ..
            }
        ));
        assert!(matches!(
            ttl_actions[1],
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
        assert!(armed.iter().any(|a| matches!(a, WickAction::PlacePostOnlyBid { .. })));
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
        let cb_actions = core.on_minute_close(close_ms, close_ms + 100).expect("cb requote");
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
            let a = core.on_entry_fill(s, id, px, qty, t0 + 1_000 + idx as i64).expect("fill");
            assert_eq!(a.len(), 1);
        }
        let (s4, ref id4, px4, qty4) = bids[3];
        let a4 = core.on_entry_fill(s4, id4, px4, qty4, t0 + 2_000).expect("4th fill");
        assert_eq!(core.open_position_count(), 4);
        assert_eq!(core.armed_bid_count(), 0);
        // 1 TP placement + 32 cancels of remaining armed bids
        assert_eq!(a4.len(), 33);
    }
}
