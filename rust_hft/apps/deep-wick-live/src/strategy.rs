use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::str::FromStr;

use crate::spec::DeepWickSpec;
use crate::{round_n, utc_day_str, DeepWickError, DwResult};

pub const MAX_BAR_CLOSE_AGE_MS: i64 = 125_000;

pub fn decimal_from_f64(val: f64) -> Option<Decimal> {
    if !val.is_finite() {
        return None;
    }
    Decimal::from_str(&val.to_string()).ok()
}

pub fn quantize_down(val: f64, step: f64) -> f64 {
    if !(val.is_finite() && step.is_finite() && val > 0.0 && step > 0.0) {
        return 0.0;
    }
    let Some(d_val) = decimal_from_f64(val) else {
        return 0.0;
    };
    let Some(d_step) = decimal_from_f64(step) else {
        return 0.0;
    };
    if d_step <= Decimal::ZERO {
        return 0.0;
    }
    let units = (d_val / d_step).round_dp_with_strategy(0, RoundingStrategy::ToZero);
    (units * d_step).to_f64().unwrap_or(0.0)
}

pub fn quantize_up(val: f64, step: f64) -> f64 {
    if !(val.is_finite() && step.is_finite() && val > 0.0 && step > 0.0) {
        return 0.0;
    }
    let Some(d_val) = decimal_from_f64(val) else {
        return 0.0;
    };
    let Some(d_step) = decimal_from_f64(step) else {
        return 0.0;
    };
    if d_step <= Decimal::ZERO {
        return 0.0;
    }
    let units = (d_val / d_step).round_dp_with_strategy(0, RoundingStrategy::AwayFromZero);
    (units * d_step).to_f64().unwrap_or(0.0)
}

pub fn format_quantized_decimal(d_val: Decimal, step: f64) -> String {
    let Some(d_step) = decimal_from_f64(step).map(|d| d.normalize()) else {
        return "0".to_string();
    };
    if d_step <= Decimal::ZERO {
        return "0".to_string();
    }
    let scale = d_step.scale();
    let quantized = d_val.round_dp_with_strategy(scale, RoundingStrategy::ToZero);
    let normalized = quantized.normalize();
    let text = normalized.to_string();
    if text.is_empty() || text == "-0" {
        "0".to_string()
    } else {
        text
    }
}

pub fn format_quantized(val: f64, step: f64) -> String {
    let Some(d_val) = decimal_from_f64(val) else {
        return "0".to_string();
    };
    format_quantized_decimal(d_val, step)
}

pub fn slice_qty_for_order_cap(
    qty: f64,
    ref_price: f64,
    inst: &InstrumentMeta,
    max_order_usd: f64,
) -> DwResult<Vec<f64>> {
    if !(qty.is_finite() && ref_price.is_finite() && ref_price > 0.0 && inst.qty_step > 0.0) {
        return Ok(Vec::new());
    }
    let d_step = decimal_from_f64(inst.qty_step)
        .ok_or_else(|| DeepWickError::Envelope(format!("invalid qty_step for {}", inst.symbol)))?;
    let d_qty = decimal_from_f64(qty.abs())
        .ok_or_else(|| DeepWickError::Envelope(format!("invalid qty for {}", inst.symbol)))?;
    let d_price = decimal_from_f64(ref_price)
        .ok_or_else(|| DeepWickError::Envelope(format!("invalid ref_price for {}", inst.symbol)))?;
    let d_cap = decimal_from_f64(max_order_usd)
        .ok_or_else(|| DeepWickError::Envelope("invalid max_order_usd".to_string()))?;

    let d_total_units = (d_qty / d_step).round_dp_with_strategy(0, RoundingStrategy::ToZero);
    if d_total_units <= Decimal::ZERO {
        return Ok(Vec::new());
    }
    let denom = d_price * d_step;
    if denom <= Decimal::ZERO {
        return Err(DeepWickError::Envelope(format!(
            "non-positive notional unit for {}",
            inst.symbol
        )));
    }
    let d_max_units = (d_cap / denom).round_dp_with_strategy(0, RoundingStrategy::ToZero);
    if d_max_units <= Decimal::ZERO {
        return Err(DeepWickError::Envelope(format!(
            "cannot size chunk for {} under max_order_usd={max_order_usd:.2} at price={ref_price}",
            inst.symbol
        )));
    }
    let mut chunks = Vec::new();
    let mut rem_units = d_total_units;
    let mut guard = 0_usize;
    while rem_units > Decimal::ZERO && guard < 1000 {
        guard += 1;
        let ch_units = if rem_units <= d_max_units {
            rem_units
        } else {
            d_max_units
        };
        let chunk_val = (ch_units * d_step).to_f64().unwrap_or(0.0);
        if chunk_val > 0.0 {
            chunks.push(chunk_val);
        }
        rem_units -= ch_units;
    }
    Ok(chunks)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstrumentMeta {
    pub symbol: String,
    pub tick_size: f64,
    pub qty_step: f64,
    pub min_order_qty: f64,
    pub min_notional_usd: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Bar1m {
    pub ts_ms: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct TickerQuote {
    pub bid1: f64,
    pub ask1: f64,
    pub last_px: f64,
    pub updated_ms: i64,
}

impl TickerQuote {
    pub fn is_valid(self) -> bool {
        self.bid1.is_finite()
            && self.ask1.is_finite()
            && self.last_px.is_finite()
            && self.bid1 > 0.0
            && self.ask1 >= self.bid1
            && self.last_px > 0.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmEntryIntent {
    pub symbol: String,
    pub limit_price: f64,
    pub qty: f64,
    pub notional_usd: f64,
    pub anchor_mid: f64,
    pub trigger_drop_bps: f64,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmedEntryOrder {
    pub symbol: String,
    pub order_id: String,
    #[serde(default)]
    pub order_link_id: String,
    pub limit_price: f64,
    pub qty: f64,
    pub anchor_mid: f64,
    pub armed_at_ms: i64,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenPosition {
    pub symbol: String,
    pub qty: f64,
    pub entry_price: f64,
    pub opened_at_ms: i64,
    pub tp_price: f64,
    pub sl_price: f64,
    pub deadline_ms: i64,
    #[serde(default)]
    pub tp_order_id: Option<String>,
    #[serde(default)]
    pub tp_order_price: Option<f64>,
    #[serde(default)]
    pub tp_order_qty: f64,
    #[serde(default)]
    pub pending_exit_reason: Option<String>,
    #[serde(default)]
    pub last_exit_order_id: Option<String>,
    #[serde(default)]
    pub cum_closed_qty: f64,
    #[serde(default)]
    pub cum_entry_cost_closed_usd: f64,
    #[serde(default)]
    pub cum_exit_notional_usd: f64,
    #[serde(default)]
    pub cum_exit_fee_usd: f64,
    #[serde(default)]
    pub unattributed_closed_qty: f64,
    #[serde(default)]
    pub exit_order_accounted_qty: BTreeMap<String, f64>,
    #[serde(default)]
    pub exit_order_accounted_notional_usd: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeState {
    pub profile: String,
    pub mode: String,
    #[serde(default)]
    pub day_utc: String,
    #[serde(default)]
    pub day_start_equity_usd: f64,
    #[serde(default)]
    pub equity_usd: f64,
    #[serde(default)]
    pub available_balance_usd: f64,
    #[serde(default)]
    pub peak_equity_usd: f64,
    #[serde(default)]
    pub shadow_cash_balance_usd: f64,
    #[serde(default)]
    pub day_new_entry_halted: bool,
    #[serde(default)]
    pub day_halt_reason: Option<String>,
    #[serde(default)]
    pub emergency_paused: bool,
    #[serde(default)]
    pub emergency_pause_reason: Option<String>,
    #[serde(default)]
    pub cb_blocked_until_ms: i64,
    #[serde(default)]
    pub cb_last_reason: Option<String>,
    #[serde(default)]
    pub armed_entries: BTreeMap<String, ArmedEntryOrder>,
    #[serde(default)]
    pub open_positions: BTreeMap<String, OpenPosition>,
    #[serde(default)]
    pub symbol_cooldown_until_ms: BTreeMap<String, i64>,
    #[serde(default)]
    pub total_trades: u64,
    #[serde(default)]
    pub win_trades: u64,
    #[serde(default)]
    pub tp_hits: u64,
    #[serde(default)]
    pub sl_hits: u64,
    #[serde(default)]
    pub ttl_hits: u64,
    #[serde(default)]
    pub cumulative_volume_usd: f64,
    #[serde(default)]
    pub cumulative_realized_pnl_usd: f64,
    #[serde(default)]
    pub started_at_utc: String,
    #[serde(default)]
    pub last_reconcile_ms: i64,
    #[serde(default)]
    pub ws_last_msg_ms: i64,
}

impl RuntimeState {
    pub fn new(profile: &str, mode: &str, day_utc: String, started_at_utc: String) -> Self {
        Self {
            profile: profile.to_string(),
            mode: mode.to_string(),
            day_utc,
            day_start_equity_usd: 0.0,
            equity_usd: 0.0,
            available_balance_usd: 0.0,
            peak_equity_usd: 0.0,
            shadow_cash_balance_usd: 0.0,
            day_new_entry_halted: false,
            day_halt_reason: None,
            emergency_paused: false,
            emergency_pause_reason: None,
            cb_blocked_until_ms: 0,
            cb_last_reason: None,
            armed_entries: BTreeMap::new(),
            open_positions: BTreeMap::new(),
            symbol_cooldown_until_ms: BTreeMap::new(),
            total_trades: 0,
            win_trades: 0,
            tp_hits: 0,
            sl_hits: 0,
            ttl_hits: 0,
            cumulative_volume_usd: 0.0,
            cumulative_realized_pnl_usd: 0.0,
            started_at_utc,
            last_reconcile_ms: 0,
            ws_last_msg_ms: 0,
        }
    }

    pub fn rounded_for_persistence(&self) -> Self {
        let mut out = self.clone();
        out.day_start_equity_usd = round_n(out.day_start_equity_usd, 6);
        out.equity_usd = round_n(out.equity_usd, 6);
        out.available_balance_usd = round_n(out.available_balance_usd, 6);
        out.peak_equity_usd = round_n(out.peak_equity_usd, 6);
        out.shadow_cash_balance_usd = round_n(out.shadow_cash_balance_usd, 6);
        out.cumulative_volume_usd = round_n(out.cumulative_volume_usd, 4);
        out.cumulative_realized_pnl_usd = round_n(out.cumulative_realized_pnl_usd, 6);
        out
    }
}

pub struct ExitFillAccountParams<'a> {
    pub order_id: &'a str,
    pub exec_qty: f64,
    pub avg_px: f64,
    pub is_taker: bool,
    pub qty_step: f64,
}

pub fn account_exit_order_fill_on_pos(
    pos: &mut OpenPosition,
    params: &ExitFillAccountParams<'_>,
) -> f64 {
    if params.order_id.is_empty() {
        return 0.0;
    }
    let prev_q = *pos
        .exit_order_accounted_qty
        .entry(params.order_id.to_string())
        .or_insert(0.0);
    let prev_notional = *pos
        .exit_order_accounted_notional_usd
        .entry(params.order_id.to_string())
        .or_insert(0.0);

    if !(params.exec_qty.is_finite()
        && params.exec_qty > prev_q
        && params.avg_px.is_finite()
        && params.avg_px > 0.0)
    {
        return 0.0;
    }
    let delta_q = params.exec_qty - prev_q;
    let available_to_account = pos.qty + pos.unattributed_closed_qty;
    let applied_q = if available_to_account > 0.0 {
        delta_q.min(available_to_account)
    } else {
        0.0
    };
    if applied_q <= 0.0 {
        return 0.0;
    }
    let target_cum_notional = params.exec_qty * params.avg_px;
    let raw_delta_notional = (target_cum_notional - prev_notional).max(0.0);
    let exit_notional = if applied_q >= delta_q - 1e-12 {
        raw_delta_notional
    } else {
        raw_delta_notional * (applied_q / delta_q)
    };
    let fee_rate = if params.is_taker { 0.00055 } else { 0.0002 };
    let entry_cost = applied_q * pos.entry_price;
    let fee = entry_cost * 0.0002 + exit_notional * fee_rate;
    pos.cum_closed_qty += applied_q;
    pos.cum_entry_cost_closed_usd += entry_cost;
    pos.cum_exit_notional_usd += exit_notional;
    pos.cum_exit_fee_usd += fee;

    let absorbed = applied_q.min(pos.unattributed_closed_qty);
    let rem_unattr = pos.unattributed_closed_qty - absorbed;
    pos.unattributed_closed_qty = if rem_unattr <= params.qty_step * 0.25 {
        0.0
    } else {
        rem_unattr
    };
    let net_qty_dec = applied_q - absorbed;
    let rem = pos.qty - net_qty_dec;
    pos.qty = if rem <= params.qty_step * 0.25 {
        0.0
    } else {
        rem
    };
    pos.exit_order_accounted_qty
        .insert(params.order_id.to_string(), prev_q + applied_q);
    pos.exit_order_accounted_notional_usd
        .insert(params.order_id.to_string(), prev_notional + exit_notional);
    applied_q
}

#[derive(Debug, Clone, Default)]
pub struct WarmupCounts {
    pub btc_bars: usize,
    pub btc_contiguous: usize,
    pub ready_alts: usize,
}

#[derive(Debug, Clone)]
pub struct EntryEvalOptions<'a> {
    pub max_concurrent_cap: Option<usize>,
    pub max_order_usd_cap: Option<f64>,
    pub in_flight_symbols: &'a BTreeSet<String>,
}

#[derive(Debug, Clone)]
pub struct SystemicCbOutcome {
    pub active: bool,
    pub reason: Option<String>,
    pub metrics: BTreeMap<String, f64>,
}

pub struct DeepWickEngine {
    pub spec: DeepWickSpec,
    pub state: RuntimeState,
    pub instruments: BTreeMap<String, InstrumentMeta>,
    pub universe_set: BTreeSet<String>,
    pub all_tracked: Vec<String>,
    pub bars: BTreeMap<String, VecDeque<Bar1m>>,
    pub tickers: BTreeMap<String, TickerQuote>,
    ring_len: usize,
}

impl DeepWickEngine {
    pub fn new(
        spec: DeepWickSpec,
        state: RuntimeState,
        instruments: BTreeMap<String, InstrumentMeta>,
        ring_len: usize,
    ) -> Self {
        let universe_set: BTreeSet<String> =
            spec.universe.iter().map(|s| (*s).to_string()).collect();
        let mut all_tracked = Vec::with_capacity(spec.universe.len() + 1);
        all_tracked.push(spec.market_ref_symbol.to_string());
        for sym in spec.universe {
            all_tracked.push((*sym).to_string());
        }
        let mut bars = BTreeMap::new();
        let mut tickers = BTreeMap::new();
        for sym in &all_tracked {
            bars.insert(sym.clone(), VecDeque::with_capacity(ring_len));
            tickers.insert(sym.clone(), TickerQuote::default());
        }
        Self {
            spec,
            state,
            instruments,
            universe_set,
            all_tracked,
            bars,
            tickers,
            ring_len,
        }
    }

    pub fn append_closed_bar(&mut self, sym: &str, bar: Bar1m) -> bool {
        let Some(ring) = self.bars.get_mut(sym) else {
            return false;
        };
        if !(bar.open.is_finite()
            && bar.high.is_finite()
            && bar.low.is_finite()
            && bar.close.is_finite()
            && bar.open > 0.0
            && bar.close > 0.0
            && bar.low > 0.0
            && bar.high >= bar.low)
        {
            return false;
        }
        if let Some(last) = ring.back() {
            if bar.ts_ms <= last.ts_ms {
                return false;
            }
        }
        if ring.len() >= self.ring_len {
            ring.pop_front();
        }
        ring.push_back(bar);
        true
    }

    pub fn update_ticker(
        &mut self,
        sym: &str,
        bid1: f64,
        ask1: f64,
        last_px: f64,
        now_ms: i64,
        from_ws: bool,
    ) {
        let Some(tq) = self.tickers.get_mut(sym) else {
            return;
        };
        if bid1 > 0.0 && bid1.is_finite() {
            tq.bid1 = bid1;
        }
        if ask1 > 0.0 && ask1.is_finite() {
            tq.ask1 = ask1;
        }
        if last_px > 0.0 && last_px.is_finite() {
            tq.last_px = last_px;
        }
        tq.updated_ms = now_ms;
        if from_ws && now_ms > self.state.ws_last_msg_ms {
            self.state.ws_last_msg_ms = now_ms;
        }
    }

    pub fn merge_backfilled_bars(&mut self, sym: &str, incoming: &[Bar1m]) -> usize {
        let Some(ring) = self.bars.get(sym) else {
            return 0;
        };
        let mut by_ts: BTreeMap<i64, Bar1m> = ring.iter().map(|b| (b.ts_ms, *b)).collect();
        let mut added = 0_usize;
        for bar in incoming {
            if !(bar.open.is_finite()
                && bar.high.is_finite()
                && bar.low.is_finite()
                && bar.close.is_finite()
                && bar.open > 0.0
                && bar.close > 0.0
                && bar.low > 0.0
                && bar.high >= bar.low)
            {
                continue;
            }
            if !by_ts.contains_key(&bar.ts_ms) {
                added += 1;
            }
            by_ts.insert(bar.ts_ms, *bar);
        }
        let mut ordered: Vec<Bar1m> = by_ts.into_values().collect();
        if ordered.len() > self.ring_len {
            let drain_end = ordered.len() - self.ring_len;
            ordered.drain(0..drain_end);
        }
        self.bars.insert(sym.to_string(), ordered.into());
        added
    }

    pub fn has_contiguous_bar_window(
        &self,
        sym: &str,
        min_bars: usize,
        now_ms: Option<i64>,
    ) -> bool {
        let Some(ring) = self.bars.get(sym) else {
            return false;
        };
        if ring.len() < min_bars || min_bars == 0 {
            return false;
        }
        let start = ring.len() - min_bars;
        for idx in (start + 1)..ring.len() {
            if ring[idx].ts_ms - ring[idx - 1].ts_ms != 60_000 {
                return false;
            }
        }
        if let Some(now) = now_ms {
            let Some(latest) = ring.back() else {
                return false;
            };
            if latest.ts_ms > now + 5_000 {
                return false;
            }
            let close_age_ms = now - (latest.ts_ms + 60_000);
            if close_age_ms > MAX_BAR_CLOSE_AGE_MS {
                return false;
            }
        }
        true
    }

    pub fn symbols_needing_backfill(&self, now_ms: i64) -> Vec<String> {
        let mut missing = Vec::new();
        if !self.has_contiguous_bar_window(
            self.spec.market_ref_symbol,
            self.spec.min_warmup_bars,
            Some(now_ms),
        ) {
            missing.push(self.spec.market_ref_symbol.to_string());
        }
        for sym in self.spec.universe {
            if !self.has_contiguous_bar_window(sym, 16, Some(now_ms)) {
                missing.push((*sym).to_string());
            }
        }
        missing
    }

    pub fn is_warmed_up(&self, now_ms: Option<i64>) -> (bool, WarmupCounts) {
        let btc_len = self
            .bars
            .get(self.spec.market_ref_symbol)
            .map_or(0, VecDeque::len);
        let btc_ok = self.has_contiguous_bar_window(
            self.spec.market_ref_symbol,
            self.spec.min_warmup_bars,
            now_ms,
        );
        let ready_alts = self
            .spec
            .universe
            .iter()
            .filter(|sym| self.has_contiguous_bar_window(sym, 16, now_ms))
            .count();
        let ok = btc_ok && ready_alts >= self.spec.min_ready_universe_symbols;
        (
            ok,
            WarmupCounts {
                btc_bars: btc_len,
                btc_contiguous: usize::from(btc_ok),
                ready_alts,
            },
        )
    }

    pub fn evaluate_systemic_cb(&mut self, now_ms: i64) -> SystemicCbOutcome {
        let (ok, counts) = self.is_warmed_up(Some(now_ms));
        if !ok {
            return SystemicCbOutcome {
                active: true,
                reason: Some(format!(
                    "kline_window_incomplete_or_stale(btc={},btc_ok={},alts={})",
                    counts.btc_bars, counts.btc_contiguous, counts.ready_alts
                )),
                metrics: BTreeMap::new(),
            };
        }

        let Some(btc_bars) = self.bars.get(self.spec.market_ref_symbol) else {
            return SystemicCbOutcome {
                active: true,
                reason: Some("missing_btc_bars".to_string()),
                metrics: BTreeMap::new(),
            };
        };
        let n_btc = btc_bars.len();
        if n_btc < 61 {
            return SystemicCbOutcome {
                active: true,
                reason: Some("insufficient_btc_bars".to_string()),
                metrics: BTreeMap::new(),
            };
        }
        let btc_now = btc_bars[n_btc - 1].close;
        let btc_15 = btc_bars[n_btc - 16].close;
        let btc_60 = btc_bars[n_btc - 61].close;
        let btc_r15m = (btc_now / btc_15 - 1.0) * 1e4;
        let btc_r60m = (btc_now / btc_60 - 1.0) * 1e4;

        let mut r15_list = Vec::with_capacity(self.spec.universe.len());
        let mut wicks_15m = 0_usize;
        for sym in self.spec.universe {
            if !self.has_contiguous_bar_window(sym, 16, Some(now_ms)) {
                continue;
            }
            let Some(ring) = self.bars.get(*sym) else {
                continue;
            };
            let len = ring.len();
            let r15 = (ring[len - 1].close / ring[len - 16].close - 1.0) * 1e4;
            r15_list.push(r15);
            for bar in ring.iter().skip(len - 15) {
                let drop_bp = (bar.low / bar.open - 1.0) * 1e4;
                if drop_bp <= self.spec.cb_wick_drop_bps {
                    wicks_15m += 1;
                }
            }
        }

        if r15_list.len() < self.spec.min_ready_universe_symbols {
            return SystemicCbOutcome {
                active: true,
                reason: Some("insufficient_universe_r15".to_string()),
                metrics: BTreeMap::new(),
            };
        }

        let down_count = r15_list.iter().filter(|x| **x < 0.0).count();
        let cs_frac_down = down_count as f64 / r15_list.len() as f64;
        let cs_med_r15 = median_f64(&mut r15_list);

        let mut metrics = BTreeMap::new();
        metrics.insert("btc_r15m_bps".to_string(), round_n(btc_r15m, 2));
        metrics.insert("btc_r60m_bps".to_string(), round_n(btc_r60m, 2));
        metrics.insert("cs_frac_down_15m".to_string(), round_n(cs_frac_down, 4));
        metrics.insert("cs_med_r15m_bps".to_string(), round_n(cs_med_r15, 2));
        metrics.insert("wicks_15m".to_string(), wicks_15m as f64);

        let mut reasons = Vec::new();
        if btc_r15m <= self.spec.cb_btc_r15m_bps {
            reasons.push(format!("btc_r15m={btc_r15m:.1}bp"));
        }
        if btc_r60m <= self.spec.cb_btc_r60m_bps {
            reasons.push(format!("btc_r60m={btc_r60m:.1}bp"));
        }
        if cs_frac_down >= self.spec.cb_cs_frac_down_15m
            && cs_med_r15 <= self.spec.cb_cs_med_r15m_bps
        {
            reasons.push(format!("breadth={cs_frac_down:.2},med={cs_med_r15:.1}bp"));
        }
        if wicks_15m >= self.spec.cb_wick_count_15m {
            reasons.push(format!("wicks_15m={wicks_15m}"));
        }

        if !reasons.is_empty() {
            let until_ms = now_ms + self.spec.cb_cooldown_seconds * 1000;
            if until_ms > self.state.cb_blocked_until_ms {
                self.state.cb_blocked_until_ms = until_ms;
            }
            let joined = reasons.join(";");
            self.state.cb_last_reason = Some(joined.clone());
            return SystemicCbOutcome {
                active: true,
                reason: Some(joined),
                metrics,
            };
        }

        if now_ms < self.state.cb_blocked_until_ms {
            let prev = self.state.cb_last_reason.as_deref().unwrap_or("unknown");
            return SystemicCbOutcome {
                active: true,
                reason: Some(format!("cooldown({prev})")),
                metrics,
            };
        }
        SystemicCbOutcome {
            active: false,
            reason: None,
            metrics,
        }
    }

    pub fn check_day_rollover_and_equity_halts(
        &mut self,
        live_equity_usd: f64,
        available_balance_usd: f64,
        now_ms: i64,
        daily_halt_usd_cap: Option<f64>,
    ) -> (bool, bool) {
        if !(live_equity_usd.is_finite() && live_equity_usd > 0.0) {
            self.state.emergency_paused = true;
            self.state.emergency_pause_reason =
                Some(format!("invalid_live_equity({live_equity_usd})"));
            return (true, true);
        }

        let day_now = utc_day_str(now_ms);
        if self.state.day_utc.is_empty() {
            self.state.day_utc = day_now;
            self.state.day_start_equity_usd = live_equity_usd;
        } else if day_now != self.state.day_utc {
            self.state.day_utc = day_now;
            self.state.day_start_equity_usd = live_equity_usd;
            self.state.day_new_entry_halted = false;
            self.state.day_halt_reason = None;
        }

        self.state.equity_usd = live_equity_usd;
        self.state.available_balance_usd = if available_balance_usd.is_finite() {
            available_balance_usd.max(0.0)
        } else {
            0.0
        };
        if live_equity_usd > self.state.peak_equity_usd {
            self.state.peak_equity_usd = live_equity_usd;
        }
        if self.state.day_start_equity_usd <= 0.0 {
            self.state.day_start_equity_usd = live_equity_usd;
        }

        let eff_daily_halt = match daily_halt_usd_cap {
            Some(cap) => self.spec.daily_new_entry_halt_usd.min(cap),
            None => self.spec.daily_new_entry_halt_usd,
        };
        let day_pnl = live_equity_usd - self.state.day_start_equity_usd;
        let dd_pct = if self.state.peak_equity_usd > 0.0 {
            (1.0 - live_equity_usd / self.state.peak_equity_usd).max(0.0)
        } else {
            0.0
        };

        if day_pnl <= -self.spec.emergency_daily_loss_usd {
            let reason = format!(
                "emergency_daily_loss_{day_pnl:.2}usd_le_-{:.2}",
                self.spec.emergency_daily_loss_usd
            );
            self.state.emergency_paused = true;
            self.state.emergency_pause_reason = Some(reason.clone());
            self.state.day_new_entry_halted = true;
            self.state.day_halt_reason = Some(reason);
        } else if dd_pct >= self.spec.emergency_account_dd_pct {
            let reason = format!(
                "emergency_account_dd_{:.2}pct_ge_{:.1}pct",
                dd_pct * 100.0,
                self.spec.emergency_account_dd_pct * 100.0
            );
            self.state.emergency_paused = true;
            self.state.emergency_pause_reason = Some(reason.clone());
            self.state.day_new_entry_halted = true;
            self.state.day_halt_reason = Some(reason);
        } else if day_pnl <= -eff_daily_halt && !self.state.day_new_entry_halted {
            self.state.day_new_entry_halted = true;
            self.state.day_halt_reason = Some(format!(
                "daily_pnl_{day_pnl:.2}usd_le_-{eff_daily_halt:.2}usd"
            ));
        }

        (self.state.day_new_entry_halted, self.state.emergency_paused)
    }

    pub fn is_entry_price_trigger_hot(&self, sym: &str, now_ms: i64) -> bool {
        if !self.universe_set.contains(sym) {
            return false;
        }
        if self.state.emergency_paused || self.state.day_new_entry_halted {
            return false;
        }
        if now_ms < self.state.cb_blocked_until_ms {
            return false;
        }
        if self.state.ws_last_msg_ms <= 0
            || (now_ms - self.state.ws_last_msg_ms) > self.spec.ws_stale_ms
        {
            return false;
        }
        if self.state.open_positions.contains_key(sym) || self.state.armed_entries.contains_key(sym)
        {
            return false;
        }
        let cd_until = self
            .state
            .symbol_cooldown_until_ms
            .get(sym)
            .copied()
            .unwrap_or(0);
        if now_ms < cd_until {
            return false;
        }
        let Some(tq) = self.tickers.get(sym) else {
            return false;
        };
        if !tq.is_valid() || (now_ms - tq.updated_ms) > self.spec.ticker_stale_ms {
            return false;
        }
        let Some(bars) = self.bars.get(sym) else {
            return false;
        };
        if bars.len() < 2 {
            return false;
        }
        let Some(last_bar) = bars.back() else {
            return false;
        };
        if (now_ms - (last_bar.ts_ms + 60_000)) > self.spec.anchor_max_age_ms {
            return false;
        }
        let anchor_mid = last_bar.close;
        if !(anchor_mid.is_finite() && anchor_mid > 0.0) {
            return false;
        }
        let drop_bps = (1.0 - tq.last_px / anchor_mid) * 1e4;
        drop_bps >= self.spec.trigger_arm_bps
    }

    pub fn evaluate_entry_candidate(
        &mut self,
        sym: &str,
        now_ms: i64,
        opts: &EntryEvalOptions<'_>,
    ) -> Option<ArmEntryIntent> {
        if !self.universe_set.contains(sym) {
            return None;
        }
        if self.state.emergency_paused || self.state.day_new_entry_halted {
            return None;
        }
        if now_ms < self.state.cb_blocked_until_ms {
            return None;
        }
        if self.state.ws_last_msg_ms <= 0
            || (now_ms - self.state.ws_last_msg_ms) > self.spec.ws_stale_ms
        {
            return None;
        }

        let eff_max_conc = match opts.max_concurrent_cap {
            Some(cap) => self.spec.max_concurrent.min(cap),
            None => self.spec.max_concurrent,
        };
        let mut occupied: BTreeSet<&str> = BTreeSet::new();
        for s in self.state.open_positions.keys() {
            occupied.insert(s.as_str());
        }
        for s in self.state.armed_entries.keys() {
            occupied.insert(s.as_str());
        }
        for s in opts.in_flight_symbols {
            occupied.insert(s.as_str());
        }
        if occupied.contains(sym) || occupied.len() >= eff_max_conc {
            return None;
        }
        let cd_until = self
            .state
            .symbol_cooldown_until_ms
            .get(sym)
            .copied()
            .unwrap_or(0);
        if now_ms < cd_until {
            return None;
        }

        let inst = self.instruments.get(sym)?.clone();
        let tq = *self.tickers.get(sym)?;
        if !tq.is_valid() || (now_ms - tq.updated_ms) > self.spec.ticker_stale_ms {
            return None;
        }
        let (anchor_mid, last_bar_ts_ms) = {
            let bars = self.bars.get(sym)?;
            if bars.len() < 2 {
                return None;
            }
            let last_bar = bars.back()?;
            (last_bar.close, last_bar.ts_ms)
        };
        if (now_ms - (last_bar_ts_ms + 60_000)) > self.spec.anchor_max_age_ms {
            return None;
        }
        if !(anchor_mid.is_finite() && anchor_mid > 0.0) {
            return None;
        }

        let drop_bps = (1.0 - tq.last_px / anchor_mid) * 1e4;
        if drop_bps < self.spec.trigger_arm_bps {
            return None;
        }

        let mid = 0.5 * (tq.bid1 + tq.ask1);
        let spread_bps = (tq.ask1 - tq.bid1) / mid * 1e4;
        if spread_bps > self.spec.max_entry_spread_bps {
            return None;
        }

        let (ok_warm, _) = self.is_warmed_up(Some(now_ms));
        if !ok_warm || !self.has_contiguous_bar_window(sym, 16, Some(now_ms)) {
            return None;
        }
        let cb = self.evaluate_systemic_cb(now_ms);
        if cb.active {
            return None;
        }

        let target_bid = anchor_mid * (1.0 - self.spec.depth_bps * 1e-4);
        let raw_bid = tq.bid1.min(target_bid);
        let bid_px = quantize_down(raw_bid, inst.tick_size);
        if !(bid_px > 0.0 && bid_px < tq.ask1) {
            return None;
        }
        let actual_depth_bps = (1.0 - bid_px / anchor_mid) * 1e4;
        if actual_depth_bps < (self.spec.depth_bps - 2.0) {
            return None;
        }

        let eff_max_order = match opts.max_order_usd_cap {
            Some(cap) => self.spec.max_order_usd_cap.min(cap),
            None => self.spec.max_order_usd_cap,
        };
        let eff_clip = self.spec.clip_usd.min(eff_max_order);
        let qty = quantize_down(eff_clip / bid_px, inst.qty_step);
        let notional = qty * bid_px;
        if qty < inst.min_order_qty || notional < inst.min_notional_usd || notional > eff_max_order
        {
            return None;
        }

        Some(ArmEntryIntent {
            symbol: sym.to_string(),
            limit_price: bid_px,
            qty,
            notional_usd: round_n(notional, 4),
            anchor_mid,
            trigger_drop_bps: round_n(drop_bps, 2),
            expires_at_ms: now_ms + self.spec.quote_ttl_seconds * 1000,
        })
    }

    pub fn build_open_position(
        &self,
        sym: &str,
        qty: f64,
        entry_price: f64,
        now_ms: i64,
    ) -> OpenPosition {
        let raw_tp = entry_price * (1.0 + self.spec.tp_bps * 1e-4);
        let tp_px = match self.instruments.get(sym) {
            Some(inst) => quantize_up(raw_tp, inst.tick_size),
            None => raw_tp,
        };
        let sl_px = entry_price * (1.0 - self.spec.catastrophic_sl_bps * 1e-4);
        OpenPosition {
            symbol: sym.to_string(),
            qty,
            entry_price,
            opened_at_ms: now_ms,
            tp_price: tp_px,
            sl_price: sl_px,
            deadline_ms: now_ms + self.spec.ttl_seconds * 1000,
            tp_order_id: None,
            tp_order_price: None,
            tp_order_qty: 0.0,
            pending_exit_reason: None,
            last_exit_order_id: None,
            cum_closed_qty: 0.0,
            cum_entry_cost_closed_usd: 0.0,
            cum_exit_notional_usd: 0.0,
            cum_exit_fee_usd: 0.0,
            unattributed_closed_qty: 0.0,
            exit_order_accounted_qty: BTreeMap::new(),
            exit_order_accounted_notional_usd: BTreeMap::new(),
        }
    }

    pub fn evaluate_position_exit(
        &self,
        pos: &OpenPosition,
        now_ms: i64,
        fresh_bid1: Option<f64>,
        mark_price: Option<f64>,
    ) -> Option<&'static str> {
        let mut min_px: Option<f64> = None;
        let mut push_cand = |px: f64| {
            if px.is_finite() && px > 0.0 {
                min_px = Some(match min_px {
                    Some(cur) => cur.min(px),
                    None => px,
                });
            }
        };
        if let Some(tq) = self.tickers.get(&pos.symbol) {
            if tq.is_valid() && (now_ms - tq.updated_ms) <= self.spec.ticker_stale_ms {
                push_cand(tq.last_px.min(tq.bid1));
            }
        }
        if let Some(b1) = fresh_bid1 {
            push_cand(b1);
        }
        if let Some(mp) = mark_price {
            push_cand(mp);
        }
        if let Some(m) = min_px {
            if m <= pos.sl_price {
                return Some("catastrophic_sl");
            }
        }
        if now_ms >= pos.deadline_ms {
            return Some("ttl_60m");
        }
        None
    }

    pub fn expired_armed_entries(&self, now_ms: i64) -> Vec<ArmedEntryOrder> {
        self.state
            .armed_entries
            .values()
            .filter(|o| now_ms >= o.expires_at_ms)
            .cloned()
            .collect()
    }
}

fn median_f64(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        values[n / 2]
    } else {
        0.5 * (values[n / 2 - 1] + values[n / 2])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{spec_for_profile, StrategyProfile};

    #[test]
    fn decimal_quantization_matches_python() {
        assert!((quantize_down(100.129, 0.01) - 100.12).abs() < 1e-12);
        assert!((quantize_up(100.121, 0.01) - 100.13).abs() < 1e-12);
        assert_eq!(format_quantized(123.456, 0.01), "123.45");
        assert_eq!(format_quantized(100.0, 0.1), "100");
        assert_eq!(format_quantized(0.00012349, 0.000001), "0.000123");
    }

    #[test]
    fn slice_qty_for_order_cap_obeys_notional_limit() {
        let inst = InstrumentMeta {
            symbol: "SOLUSDT".to_string(),
            tick_size: 0.01,
            qty_step: 0.1,
            min_order_qty: 0.1,
            min_notional_usd: 5.0,
        };
        let chunks = slice_qty_for_order_cap(1.5, 100.0, &inst, 55.0).unwrap();
        assert_eq!(chunks, vec![0.5, 0.5, 0.5]);
        assert!(chunks.iter().all(|q| q * 100.0 <= 55.0 + 1e-9));
    }

    #[test]
    fn systemic_cb_and_two_stage_arming_work_deterministically() {
        let spec = spec_for_profile(StrategyProfile::DeepWick1803xLev);
        let state = RuntimeState::new(
            spec.profile,
            "live_small",
            "2026-12-20".to_string(),
            "2026-12-20T00:00:00Z".to_string(),
        );
        let mut insts = BTreeMap::new();
        for sym in spec.universe {
            insts.insert(
                (*sym).to_string(),
                InstrumentMeta {
                    symbol: (*sym).to_string(),
                    tick_size: 0.01,
                    qty_step: 0.01,
                    min_order_qty: 0.01,
                    min_notional_usd: 5.0,
                },
            );
        }
        let mut engine = DeepWickEngine::new(spec, state, insts, 90);
        let base_ts = 1_766_200_000_000_i64;
        for i in 0..70_i64 {
            let ts = base_ts + i * 60_000;
            engine.append_closed_bar(
                "BTCUSDT",
                Bar1m {
                    ts_ms: ts,
                    open: 90_000.0,
                    high: 90_050.0,
                    low: 89_950.0,
                    close: 90_000.0,
                },
            );
            for sym in spec.universe {
                engine.append_closed_bar(
                    sym,
                    Bar1m {
                        ts_ms: ts,
                        open: 100.0,
                        high: 100.2,
                        low: 99.8,
                        close: 100.0,
                    },
                );
            }
        }
        let now_ms = base_ts + 70 * 60_000 + 5_000;
        engine.update_ticker("SOLUSDT", 98.80, 98.90, 98.85, now_ms, true);
        let empty = BTreeSet::new();
        let intent = engine
            .evaluate_entry_candidate(
                "SOLUSDT",
                now_ms,
                &EntryEvalOptions {
                    max_concurrent_cap: Some(2),
                    max_order_usd_cap: Some(165.0),
                    in_flight_symbols: &empty,
                },
            )
            .expect("should arm SOLUSDT on -115bp dip");
        assert!((intent.limit_price - 98.20).abs() < 1e-9);
        assert!(intent.notional_usd <= 135.0 + 1e-6);
        assert!(intent.notional_usd >= 133.0);
    }
}
