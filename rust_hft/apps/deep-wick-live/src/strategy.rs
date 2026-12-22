use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::str::FromStr;

use crate::gbdt_runtime::GbdtLiveRuntime;
use crate::spec::DeepWickSpec;
use crate::{round_n, utc_day_str, DeepWickError, DwResult};

pub const MAX_BAR_CLOSE_AGE_MS: i64 = 125_000;
pub const MIN_BAR_REMAINING_FOR_ARM_MS: i64 = 5_000;
pub const EXPIRED_ARM_WINDOW_MS: i64 = 300_000;
pub const EXPIRED_ARM_BACKOFF_THRESHOLD: usize = 2;
pub const EXPIRED_ARM_COOLDOWN_MS: i64 = 900_000;
/// Minimum distinct symbols printing >=120bp wicks within 15m required to trip a full-market
/// 60m systemic CB (prevents a single choppy meme coin from halting all 35 other symbols).
pub const CB_MIN_WICK_SYMBOLS_15M: usize = 3;
/// Per-symbol 15m wick-count noise cap: skip only that single symbol without halting the market.
pub const PER_SYMBOL_WICK_CAP_15M: usize = 4;
/// Reject arming a shallow bounce immediately after a vertical >= +150bp 1m green spike bar.
pub const MAX_PRIOR_BAR_PUMP_BPS_FOR_ENTRY: f64 = 150.0;

/// Strictly causal (<= t-1) RSI-R31 3-regime market-synchronization thresholds.
pub const REGIME_ISO_BTC_R60M_GT_BPS: f64 = 0.0;
pub const REGIME_ISO_CS_MED_R60M_GT_BPS: f64 = -20.0;
pub const REGIME_ISO_CS_NDOWN_100BP_MAX: u32 = 2;
pub const REGIME_SYNC_CS_FRAC_DOWN_50BP_MIN: f64 = 0.50;
pub const REGIME_SYNC_BTC_R60M_LE_BPS: f64 = -50.0;
pub const REGIME_SYNC_CS_MED_R60M_LE_BPS: f64 = -60.0;
pub const REGIME_SYNC_CS_NDOWN_100BP_MIN: u32 = 8;
pub const REGIME_DOWN_50BP_THRESHOLD_BPS: f64 = -50.0;
pub const REGIME_DOWN_100BP_THRESHOLD_BPS: f64 = -100.0;

/// Sealed-holdout winner `P2`: continuous soft sizing (`0.25x / 0.50x / 1.00x`).
pub const P2_ISOLATED_SLOT_MULT: f64 = 0.25;
pub const P2_PARTIAL_SYNC_SLOT_MULT: f64 = 0.50;
pub const P2_BROAD_SYNC_SLOT_MULT: f64 = 1.00;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarketSyncRegime {
    Isolated,
    PartialSync,
    BroadSync,
}

impl MarketSyncRegime {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Isolated => "isolated",
            Self::PartialSync => "partial_sync",
            Self::BroadSync => "broad_sync",
        }
    }

    pub const fn p2_slot_multiplier(self) -> f64 {
        match self {
            Self::Isolated => P2_ISOLATED_SLOT_MULT,
            Self::PartialSync => P2_PARTIAL_SYNC_SLOT_MULT,
            Self::BroadSync => P2_BROAD_SYNC_SLOT_MULT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MarketRegimeSnapshot {
    pub regime: MarketSyncRegime,
    pub slot_mult: f64,
    pub btc_r60m_bps: f64,
    pub cs_med_r60m_bps: f64,
    pub cs_frac_down_60m_50bp: f64,
    pub cs_n_down_60m_100bp: u32,
    pub ready_symbols: usize,
}

impl Default for MarketRegimeSnapshot {
    fn default() -> Self {
        Self {
            regime: MarketSyncRegime::PartialSync,
            slot_mult: MarketSyncRegime::PartialSync.p2_slot_multiplier(),
            btc_r60m_bps: 0.0,
            cs_med_r60m_bps: 0.0,
            cs_frac_down_60m_50bp: 0.0,
            cs_n_down_60m_100bp: 0,
            ready_symbols: 0,
        }
    }
}

#[inline]
pub fn classify_market_sync_regime(
    btc_r60m: f64,
    cs_med_r60m: f64,
    cs_frac_down_60m_50bp: f64,
    cs_n_down_60m_100bp: u32,
) -> MarketSyncRegime {
    let pre_isolated = btc_r60m.is_finite()
        && cs_med_r60m.is_finite()
        && btc_r60m > REGIME_ISO_BTC_R60M_GT_BPS
        && cs_med_r60m > REGIME_ISO_CS_MED_R60M_GT_BPS
        && cs_n_down_60m_100bp <= REGIME_ISO_CS_NDOWN_100BP_MAX;
    if pre_isolated {
        return MarketSyncRegime::Isolated;
    }
    let pre_broad_sync = (cs_frac_down_60m_50bp.is_finite()
        && cs_frac_down_60m_50bp >= REGIME_SYNC_CS_FRAC_DOWN_50BP_MIN)
        || (btc_r60m.is_finite() && btc_r60m <= REGIME_SYNC_BTC_R60M_LE_BPS)
        || (cs_med_r60m.is_finite() && cs_med_r60m <= REGIME_SYNC_CS_MED_R60M_LE_BPS)
        || cs_n_down_60m_100bp >= REGIME_SYNC_CS_NDOWN_100BP_MIN;
    if pre_broad_sync {
        MarketSyncRegime::BroadSync
    } else {
        MarketSyncRegime::PartialSync
    }
}

#[inline]
fn is_two_sided_wick(bar: Bar1m, threshold_abs_bps: f64) -> bool {
    if !(bar.open.is_finite() && bar.open > 0.0 && bar.low.is_finite() && bar.high.is_finite()) {
        return false;
    }
    let drop_bp = (bar.low / bar.open - 1.0) * 1e4;
    let rise_bp = (bar.high / bar.open - 1.0) * 1e4;
    drop_bp <= -threshold_abs_bps || rise_bp >= threshold_abs_bps
}

#[inline]
fn current_bar_close_ms(now_ms: i64) -> i64 {
    (now_ms.div_euclid(60_000) + 1) * 60_000
}

fn latest_bar_index_at_or_before(ring: &VecDeque<Bar1m>, max_ts_ms: i64) -> Option<usize> {
    (0..ring.len())
        .rev()
        .find(|&idx| ring[idx].ts_ms <= max_ts_ms)
}

fn has_contiguous_window_ending_at(
    ring: &VecDeque<Bar1m>,
    end_idx: usize,
    min_bars: usize,
) -> bool {
    if min_bars == 0 || end_idx + 1 < min_bars || end_idx >= ring.len() {
        return false;
    }
    let start = end_idx + 1 - min_bars;
    for idx in (start + 1)..=end_idx {
        if ring[idx].ts_ms - ring[idx - 1].ts_ms != 60_000 {
            return false;
        }
    }
    true
}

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

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Bar1m {
    pub ts_ms: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    #[serde(default)]
    pub volume: f64,
    #[serde(default)]
    pub turnover: f64,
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
    pub regime: MarketSyncRegime,
    pub regime_slot_mult: f64,
    pub depth_bps: f64,
    pub tp_bps: f64,
    pub gbdt_score: Option<f64>,
    pub gbdt_threshold: Option<f64>,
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
    #[serde(default)]
    pub depth_bps: f64,
    #[serde(default)]
    pub tp_bps: f64,
    #[serde(default)]
    pub gbdt_score: Option<f64>,
    #[serde(default)]
    pub gbdt_threshold: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenPosition {
    pub symbol: String,
    pub qty: f64,
    pub entry_price: f64,
    pub opened_at_ms: i64,
    pub tp_price: f64,
    #[serde(default)]
    pub tp_bps: f64,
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
    pub symbol_expired_arm_ts_ms: BTreeMap<String, Vec<i64>>,
    #[serde(default)]
    pub symbol_arm_cooldown_until_ms: BTreeMap<String, i64>,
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
    #[serde(default)]
    pub gbdt_rolling_scores_200: Vec<f64>,
    #[serde(default)]
    pub gbdt_rolling_scores_120: Vec<f64>,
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
            symbol_expired_arm_ts_ms: BTreeMap::new(),
            symbol_arm_cooldown_until_ms: BTreeMap::new(),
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
            gbdt_rolling_scores_200: Vec::new(),
            gbdt_rolling_scores_120: Vec::new(),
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
    pub gbdt: Option<GbdtLiveRuntime>,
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
            if *sym != spec.market_ref_symbol {
                all_tracked.push((*sym).to_string());
            }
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
            gbdt: None,
            ring_len,
        }
    }

    pub fn attach_gbdt(&mut self, runtime: GbdtLiveRuntime) {
        self.state.gbdt_rolling_scores_200 = runtime.gate_200_scores();
        self.state.gbdt_rolling_scores_120 = runtime.gate_120_scores();
        self.gbdt = Some(runtime);
    }

    pub fn rebuild_gbdt_ring_from_bars(&mut self) -> DwResult<Option<i64>> {
        let Some(gbdt) = self.gbdt.as_mut() else {
            return Ok(None);
        };
        gbdt.rebuild_from_bars(&self.bars)
    }

    pub fn on_live_gbdt_bar(&mut self, sym: &str, bar: Bar1m) -> DwResult<Option<i64>> {
        let Some(gbdt) = self.gbdt.as_mut() else {
            return Ok(None);
        };
        gbdt.on_live_bar(sym, bar)
    }

    pub fn flush_gbdt_grace(&mut self, now_ms: i64) -> DwResult<Option<i64>> {
        let Some(gbdt) = self.gbdt.as_mut() else {
            return Ok(None);
        };
        gbdt.flush_grace(now_ms)
    }

    pub fn record_gbdt_entry_fill(&mut self, depth_bps: f64, score: f64) -> DwResult<()> {
        let Some(gbdt) = self.gbdt.as_mut() else {
            return Ok(());
        };
        gbdt.record_entry_fill(depth_bps, score)?;
        self.state.gbdt_rolling_scores_200 = gbdt.gate_200_scores();
        self.state.gbdt_rolling_scores_120 = gbdt.gate_120_scores();
        Ok(())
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
        let alt_min = if self.spec.requires_gbdt_model() {
            self.spec.min_warmup_bars
        } else {
            16
        };
        let mut missing = Vec::new();
        if !self.has_contiguous_bar_window(
            self.spec.market_ref_symbol,
            self.spec.min_warmup_bars,
            Some(now_ms),
        ) {
            missing.push(self.spec.market_ref_symbol.to_string());
        }
        for sym in self.spec.universe {
            if *sym == self.spec.market_ref_symbol {
                continue;
            }
            if !self.has_contiguous_bar_window(sym, alt_min, Some(now_ms)) {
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
        if self.spec.requires_gbdt_model() {
            let gbdt_ready = self.gbdt.as_ref().is_some_and(|g| g.is_ready_fresh(now_ms));
            let ready_alts = self
                .spec
                .universe
                .iter()
                .filter(|sym| self.has_contiguous_bar_window(sym, 16, now_ms))
                .count();
            let ok = btc_ok && gbdt_ready && ready_alts >= self.spec.min_ready_universe_symbols;
            return (
                ok,
                WarmupCounts {
                    btc_bars: btc_len,
                    btc_contiguous: usize::from(btc_ok),
                    ready_alts,
                },
            );
        }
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

    pub fn record_expired_arm(&mut self, sym: &str, now_ms: i64) -> Option<i64> {
        let cutoff = now_ms - EXPIRED_ARM_WINDOW_MS;
        let hist = self
            .state
            .symbol_expired_arm_ts_ms
            .entry(sym.to_string())
            .or_default();
        hist.retain(|&ts| ts >= cutoff && ts <= now_ms);
        hist.push(now_ms);
        if hist.len() >= EXPIRED_ARM_BACKOFF_THRESHOLD {
            let until_ms = now_ms + EXPIRED_ARM_COOLDOWN_MS;
            let entry = self
                .state
                .symbol_arm_cooldown_until_ms
                .entry(sym.to_string())
                .or_insert(0);
            if until_ms > *entry {
                *entry = until_ms;
            }
            hist.clear();
            Some(*entry)
        } else {
            None
        }
    }

    pub fn clear_expired_arm_backoff(&mut self, sym: &str) {
        self.state.symbol_expired_arm_ts_ms.remove(sym);
        self.state.symbol_arm_cooldown_until_ms.remove(sym);
    }

    pub fn replay_recent_systemic_cb(&mut self, now_ms: i64) -> Option<(i64, String)> {
        let btc_bars = self.bars.get(self.spec.market_ref_symbol)?;
        if btc_bars.len() < 16 {
            return None;
        }
        let cooldown_ms = self.spec.cb_cooldown_seconds * 1000;
        let wick_abs_bps = self.spec.cb_wick_drop_bps.abs();
        let mut latest_replayed: Option<(i64, String)> = None;

        for btc_idx in 0..btc_bars.len() {
            let ts_k = btc_bars[btc_idx].ts_ms;
            let bar_close_ms = ts_k + 60_000;
            if bar_close_ms > now_ms {
                continue;
            }
            let until_ms = bar_close_ms + cooldown_ms;
            if until_ms <= now_ms {
                continue;
            }

            let mut reasons = Vec::new();
            if has_contiguous_window_ending_at(btc_bars, btc_idx, 16) {
                let btc_r15m = (btc_bars[btc_idx].close / btc_bars[btc_idx - 15].close - 1.0) * 1e4;
                if btc_r15m <= self.spec.cb_btc_r15m_bps {
                    reasons.push(format!("btc_r15m={btc_r15m:.1}bp"));
                }
            }
            if has_contiguous_window_ending_at(btc_bars, btc_idx, 61) {
                let btc_r60m = (btc_bars[btc_idx].close / btc_bars[btc_idx - 60].close - 1.0) * 1e4;
                if btc_r60m <= self.spec.cb_btc_r60m_bps {
                    reasons.push(format!("btc_r60m={btc_r60m:.1}bp"));
                }
            }

            let mut r15_list = Vec::with_capacity(self.spec.universe.len());
            let mut wicks_15m = 0_usize;
            let mut wick_symbols_15m = 0_usize;
            for sym in self.spec.universe {
                let Some(ring) = self.bars.get(*sym) else {
                    continue;
                };
                let Some(end_idx) = latest_bar_index_at_or_before(ring, ts_k) else {
                    continue;
                };
                if ts_k - ring[end_idx].ts_ms > 60_000 {
                    continue;
                }
                if !has_contiguous_window_ending_at(ring, end_idx, 16) {
                    continue;
                }
                let r15 = (ring[end_idx].close / ring[end_idx - 15].close - 1.0) * 1e4;
                r15_list.push(r15);
                let mut sym_wicks = 0_usize;
                for bar in ring.iter().take(end_idx + 1).skip(end_idx + 1 - 15) {
                    if is_two_sided_wick(*bar, wick_abs_bps) {
                        sym_wicks += 1;
                    }
                }
                wicks_15m += sym_wicks;
                if sym_wicks > 0 {
                    wick_symbols_15m += 1;
                }
            }

            if r15_list.len() >= self.spec.min_ready_universe_symbols {
                let down_count = r15_list.iter().filter(|x| **x < 0.0).count();
                let cs_frac_down = down_count as f64 / r15_list.len() as f64;
                let cs_med_r15 = median_f64(&mut r15_list);
                if cs_frac_down >= self.spec.cb_cs_frac_down_15m
                    && cs_med_r15 <= self.spec.cb_cs_med_r15m_bps
                {
                    reasons.push(format!("breadth={cs_frac_down:.2},med={cs_med_r15:.1}bp"));
                }
                if wicks_15m >= self.spec.cb_wick_count_15m
                    && wick_symbols_15m >= CB_MIN_WICK_SYMBOLS_15M
                {
                    reasons.push(format!("wicks_15m={wicks_15m}({wick_symbols_15m}syms)"));
                }
            }

            if !reasons.is_empty() {
                let joined = reasons.join(";");
                if until_ms > self.state.cb_blocked_until_ms {
                    self.state.cb_blocked_until_ms = until_ms;
                    self.state.cb_last_reason = Some(joined.clone());
                    latest_replayed = Some((until_ms, joined));
                }
            }
        }
        latest_replayed
    }

    pub fn evaluate_market_regime(&self, now_ms: i64) -> MarketRegimeSnapshot {
        if let Some(gbdt) = &self.gbdt {
            if let Some(snap) = gbdt.market_regime_snapshot() {
                return snap;
            }
        }
        let Some(btc_bars) = self.bars.get(self.spec.market_ref_symbol) else {
            return MarketRegimeSnapshot::default();
        };
        if !self.has_contiguous_bar_window(self.spec.market_ref_symbol, 61, Some(now_ms)) {
            return MarketRegimeSnapshot::default();
        }
        let n_btc = btc_bars.len();
        let btc_r60m = (btc_bars[n_btc - 1].close / btc_bars[n_btc - 61].close - 1.0) * 1e4;

        let mut r60_list = Vec::with_capacity(self.all_tracked.len());
        let mut n_down_50 = 0_u32;
        let mut n_down_100 = 0_u32;
        for sym in &self.all_tracked {
            if !self.has_contiguous_bar_window(sym, 61, Some(now_ms)) {
                continue;
            }
            let Some(ring) = self.bars.get(sym) else {
                continue;
            };
            let len = ring.len();
            let r60 = (ring[len - 1].close / ring[len - 61].close - 1.0) * 1e4;
            if !r60.is_finite() {
                continue;
            }
            r60_list.push(r60);
            if r60 <= REGIME_DOWN_50BP_THRESHOLD_BPS {
                n_down_50 += 1;
                if r60 <= REGIME_DOWN_100BP_THRESHOLD_BPS {
                    n_down_100 += 1;
                }
            }
        }

        if r60_list.len() < self.spec.min_ready_universe_symbols {
            return MarketRegimeSnapshot {
                regime: MarketSyncRegime::PartialSync,
                slot_mult: MarketSyncRegime::PartialSync.p2_slot_multiplier(),
                btc_r60m_bps: round_n(btc_r60m, 2),
                cs_med_r60m_bps: 0.0,
                cs_frac_down_60m_50bp: 0.0,
                cs_n_down_60m_100bp: 0,
                ready_symbols: r60_list.len(),
            };
        }

        let cs_frac_down_50 = f64::from(n_down_50) / r60_list.len() as f64;
        let cs_med_r60m = median_f64(&mut r60_list);
        let regime =
            classify_market_sync_regime(btc_r60m, cs_med_r60m, cs_frac_down_50, n_down_100);
        MarketRegimeSnapshot {
            regime,
            slot_mult: regime.p2_slot_multiplier(),
            btc_r60m_bps: round_n(btc_r60m, 2),
            cs_med_r60m_bps: round_n(cs_med_r60m, 2),
            cs_frac_down_60m_50bp: round_n(cs_frac_down_50, 4),
            cs_n_down_60m_100bp: n_down_100,
            ready_symbols: r60_list.len(),
        }
    }

    pub fn evaluate_systemic_cb(&mut self, now_ms: i64) -> SystemicCbOutcome {
        if self.spec.requires_gbdt_model() && self.gbdt.is_none() {
            return SystemicCbOutcome {
                active: true,
                reason: Some("gbdt_model_not_loaded".to_string()),
                metrics: BTreeMap::new(),
            };
        }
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

        let wick_abs_bps = self.spec.cb_wick_drop_bps.abs();
        let mut r15_list = Vec::with_capacity(self.spec.universe.len());
        let mut wicks_15m = 0_usize;
        let mut wick_symbols_15m = 0_usize;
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
            let mut sym_wicks = 0_usize;
            for bar in ring.iter().skip(len - 15) {
                if is_two_sided_wick(*bar, wick_abs_bps) {
                    sym_wicks += 1;
                }
            }
            wicks_15m += sym_wicks;
            if sym_wicks > 0 {
                wick_symbols_15m += 1;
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
        metrics.insert("wick_symbols_15m".to_string(), wick_symbols_15m as f64);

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
        if wicks_15m >= self.spec.cb_wick_count_15m && wick_symbols_15m >= CB_MIN_WICK_SYMBOLS_15M {
            reasons.push(format!("wicks_15m={wicks_15m}({wick_symbols_15m}syms)"));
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
        let arm_cd_until = self
            .state
            .symbol_arm_cooldown_until_ms
            .get(sym)
            .copied()
            .unwrap_or(0);
        if now_ms < arm_cd_until {
            return false;
        }
        if current_bar_close_ms(now_ms) - now_ms < MIN_BAR_REMAINING_FOR_ARM_MS {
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
        // Per-symbol noise cap & anti-pump-pullback guard.
        if self.symbol_is_choppy_or_pumped(sym) {
            return false;
        }
        let drop_bps = (1.0 - tq.last_px / anchor_mid) * 1e4;
        if self.spec.requires_gbdt_model() {
            let Some(gbdt) = &self.gbdt else {
                return false;
            };
            let sec_trig = self
                .spec
                .secondary_trigger_arm_bps
                .unwrap_or(self.spec.trigger_arm_bps);
            return gbdt
                .evaluate_signal(sym, drop_bps, self.spec.trigger_arm_bps, sec_trig, now_ms)
                .is_some();
        }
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
        let arm_cd_until = self
            .state
            .symbol_arm_cooldown_until_ms
            .get(sym)
            .copied()
            .unwrap_or(0);
        if now_ms < arm_cd_until {
            return None;
        }
        let bar_close_ms = current_bar_close_ms(now_ms);
        if bar_close_ms - now_ms < MIN_BAR_REMAINING_FOR_ARM_MS {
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
        if self.symbol_is_choppy_or_pumped(sym) {
            return None;
        }

        let drop_bps = (1.0 - tq.last_px / anchor_mid) * 1e4;
        let min_trigger_bps = if self.spec.requires_gbdt_model() {
            self.spec
                .secondary_trigger_arm_bps
                .map_or(self.spec.trigger_arm_bps, |s| {
                    s.min(self.spec.trigger_arm_bps)
                })
        } else {
            self.spec.trigger_arm_bps
        };
        if drop_bps < min_trigger_bps {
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

        let (eff_depth_bps, eff_tp_bps, regime, slot_mult, gbdt_score, gbdt_threshold) = if self
            .spec
            .requires_gbdt_model()
        {
            let gbdt = self.gbdt.as_ref()?;
            let sec_trig = self
                .spec
                .secondary_trigger_arm_bps
                .unwrap_or(self.spec.trigger_arm_bps);
            let dec =
                gbdt.evaluate_signal(sym, drop_bps, self.spec.trigger_arm_bps, sec_trig, now_ms)?;
            (
                dec.depth_bps,
                dec.tp_bps,
                dec.regime,
                dec.slot_mult,
                Some(round_n(dec.score, 6)),
                Some(round_n(dec.threshold, 6)),
            )
        } else {
            let regime_snap = self.evaluate_market_regime(now_ms);
            (
                self.spec.depth_bps,
                self.spec.tp_bps,
                regime_snap.regime,
                regime_snap.slot_mult,
                None,
                None,
            )
        };

        let target_bid = anchor_mid * (1.0 - eff_depth_bps * 1e-4);
        let raw_bid = tq.bid1.min(target_bid);
        let bid_px = quantize_down(raw_bid, inst.tick_size);
        if !(bid_px > 0.0 && bid_px < tq.ask1) {
            return None;
        }
        let actual_depth_bps = (1.0 - bid_px / anchor_mid) * 1e4;
        if actual_depth_bps < (eff_depth_bps - 2.0) {
            return None;
        }

        let eff_max_order = match opts.max_order_usd_cap {
            Some(cap) => self.spec.max_order_usd_cap.min(cap),
            None => self.spec.max_order_usd_cap,
        };
        let eff_clip = (self.spec.clip_usd * slot_mult).min(eff_max_order);
        let qty = quantize_down(eff_clip / bid_px, inst.qty_step);
        let notional = qty * bid_px;
        if qty < inst.min_order_qty || notional < inst.min_notional_usd || notional > eff_max_order
        {
            return None;
        }

        let expires_at_ms = (now_ms + self.spec.quote_ttl_seconds * 1000).min(bar_close_ms);
        Some(ArmEntryIntent {
            symbol: sym.to_string(),
            limit_price: bid_px,
            qty,
            notional_usd: round_n(notional, 4),
            anchor_mid,
            trigger_drop_bps: round_n(drop_bps, 2),
            expires_at_ms,
            regime,
            regime_slot_mult: slot_mult,
            depth_bps: eff_depth_bps,
            tp_bps: eff_tp_bps,
            gbdt_score,
            gbdt_threshold,
        })
    }

    pub fn build_open_position(
        &self,
        sym: &str,
        qty: f64,
        entry_price: f64,
        now_ms: i64,
    ) -> OpenPosition {
        self.build_open_position_with_tp(sym, qty, entry_price, now_ms, None)
    }

    pub fn build_open_position_with_tp(
        &self,
        sym: &str,
        qty: f64,
        entry_price: f64,
        now_ms: i64,
        tp_bps_override: Option<f64>,
    ) -> OpenPosition {
        let eff_tp_bps = tp_bps_override
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(self.spec.tp_bps);
        let raw_tp = entry_price * (1.0 + eff_tp_bps * 1e-4);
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
            tp_bps: eff_tp_bps,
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

    pub fn symbol_is_choppy_or_pumped(&self, sym: &str) -> bool {
        let Some(bars) = self.bars.get(sym) else {
            return false;
        };
        if let Some(last_bar) = bars.back() {
            if last_bar.open.is_finite() && last_bar.open > 0.0 {
                let prior_bar_ret_bps = (last_bar.close / last_bar.open - 1.0) * 1e4;
                if prior_bar_ret_bps >= MAX_PRIOR_BAR_PUMP_BPS_FOR_ENTRY {
                    return true;
                }
            }
        }
        let wick_abs_bps = self.spec.cb_wick_drop_bps.abs();
        let sym_wicks = bars
            .iter()
            .rev()
            .take(15)
            .filter(|b| is_two_sided_wick(**b, wick_abs_bps))
            .count();
        sym_wicks >= PER_SYMBOL_WICK_CAP_15M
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
                    ..Default::default()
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
                        ..Default::default()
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
        // Flat bars (btc_r60m == 0.0) map to PartialSync (0.50x P2 slot sizing -> ~$67.50).
        assert_eq!(intent.regime, MarketSyncRegime::PartialSync);
        assert!((intent.regime_slot_mult - 0.50).abs() < 1e-9);
        assert!(intent.notional_usd <= 67.50 + 1e-6);
        assert!(intent.notional_usd >= 66.0);
        // Expiry is clamped to current 1m bar close rather than crossing into next bar.
        assert_eq!(intent.expires_at_ms, current_bar_close_ms(now_ms));
    }

    #[test]
    fn bar_aligned_expiry_rejects_last_5s_and_backoff_throttles_empty_arms() {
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
        let mut engine = DeepWickEngine::new(spec, state, insts, 150);
        let base_ts = 1_766_200_020_000_i64; // exact 60_000ms multiple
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
                    ..Default::default()
                },
            );
            for sym in spec.universe {
                engine.append_closed_bar(
                    sym,
                    Bar1m {
                        ts_ms: ts,
                        open: 100.0,
                        high: 100.1,
                        low: 99.9,
                        close: 100.0,
                        ..Default::default()
                    },
                );
            }
        }
        let empty = BTreeSet::new();
        let opts = EntryEvalOptions {
            max_concurrent_cap: Some(2),
            max_order_usd_cap: Some(165.0),
            in_flight_symbols: &empty,
        };
        // At +56s into the current bar (only 4s left), arming MUST be rejected.
        let late_ms = base_ts + 70 * 60_000 + 56_000;
        engine.update_ticker("ONDOUSDT", 98.80, 98.90, 98.85, late_ms, true);
        assert!(!engine.is_entry_price_trigger_hot("ONDOUSDT", late_ms));
        assert!(engine
            .evaluate_entry_candidate("ONDOUSDT", late_ms, &opts)
            .is_none());

        // At +10s into the bar, arming succeeds with expiry clamped to bar close (+60s).
        let ok_ms = base_ts + 70 * 60_000 + 10_000;
        engine.update_ticker("ONDOUSDT", 98.80, 98.90, 98.85, ok_ms, true);
        let intent = engine
            .evaluate_entry_candidate("ONDOUSDT", ok_ms, &opts)
            .expect("arms with 50s remaining");
        assert_eq!(intent.expires_at_ms, base_ts + 71 * 60_000);

        // 2 expired arms within 5m trigger a 15m symbol arm backoff.
        assert!(engine.record_expired_arm("ONDOUSDT", ok_ms).is_none());
        let t_second = ok_ms + 120_000;
        let cd_until = engine
            .record_expired_arm("ONDOUSDT", t_second)
            .expect("second expired arm within 5m triggers 15m backoff");
        assert_eq!(cd_until, t_second + EXPIRED_ARM_COOLDOWN_MS);
        let t_check = t_second + 5_000;
        engine.update_ticker("ONDOUSDT", 98.80, 98.90, 98.85, t_check, true);
        assert!(!engine.is_entry_price_trigger_hot("ONDOUSDT", t_check));
        assert!(engine
            .evaluate_entry_candidate("ONDOUSDT", t_check, &opts)
            .is_none());

        // Clearing backoff on position fill immediately re-enables arming.
        engine.clear_expired_arm_backoff("ONDOUSDT");
        assert!(engine.is_entry_price_trigger_hot("ONDOUSDT", t_check));
    }

    #[test]
    fn r31_p2_regime_sizing_scales_isolated_partial_and_broad_sync() {
        let spec = spec_for_profile(StrategyProfile::DeepWick1803xLev);
        let make_engine = |btc_end: f64, alt_end: f64| {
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
            let mut engine = DeepWickEngine::new(spec, state, insts, 150);
            let base_ts = 1_766_200_020_000_i64;
            for i in 0..70_i64 {
                let ts = base_ts + i * 60_000;
                // Ramp smoothly over the 60m window so r15m stays modest (no CB trip)
                // while r60m hits the exact target regime.
                let frac = ((i - 9).clamp(0, 60) as f64) / 60.0;
                let btc_px = 90_000.0 + (btc_end - 90_000.0) * frac;
                let alt_px = 100.0 + (alt_end - 100.0) * frac;
                engine.append_closed_bar(
                    "BTCUSDT",
                    Bar1m {
                        ts_ms: ts,
                        open: btc_px,
                        high: btc_px * 1.0005,
                        low: btc_px * 0.9995,
                        close: btc_px,
                        ..Default::default()
                    },
                );
                for sym in spec.universe {
                    engine.append_closed_bar(
                        sym,
                        Bar1m {
                            ts_ms: ts,
                            open: alt_px,
                            high: alt_px * 1.0005,
                            low: alt_px * 0.9995,
                            close: alt_px,
                            ..Default::default()
                        },
                    );
                }
            }
            let now_ms = base_ts + 70 * 60_000 + 5_000;
            let anchor = engine.bars["SOLUSDT"].back().unwrap().close;
            let last_px = anchor * 0.9885; // -115bp dip
            engine.update_ticker(
                "SOLUSDT",
                last_px - 0.02,
                last_px + 0.02,
                last_px,
                now_ms,
                true,
            );
            (engine, now_ms)
        };

        let empty = BTreeSet::new();
        let opts = EntryEvalOptions {
            max_concurrent_cap: Some(2),
            max_order_usd_cap: Some(165.0),
            in_flight_symbols: &empty,
        };

        // 1) Isolated: BTC +30bp, alts +20bp -> 0.25x ($33.75)
        let (mut eng_iso, t_iso) = make_engine(90_270.0, 100.20);
        let iso = eng_iso
            .evaluate_entry_candidate("SOLUSDT", t_iso, &opts)
            .expect("isolated intent");
        assert_eq!(iso.regime, MarketSyncRegime::Isolated);
        assert!((iso.regime_slot_mult - 0.25).abs() < 1e-9);
        assert!(iso.notional_usd <= 33.75 + 1e-6 && iso.notional_usd >= 32.5);

        // 2) PartialSync: BTC -20bp, alts -25bp -> 0.50x ($67.50)
        let (mut eng_part, t_part) = make_engine(89_820.0, 99.75);
        let part = eng_part
            .evaluate_entry_candidate("SOLUSDT", t_part, &opts)
            .expect("partial_sync intent");
        assert_eq!(part.regime, MarketSyncRegime::PartialSync);
        assert!((part.regime_slot_mult - 0.50).abs() < 1e-9);
        assert!(part.notional_usd <= 67.50 + 1e-6 && part.notional_usd >= 66.0);

        // 3) BroadSync: BTC -90bp, alts -85bp -> 1.00x ($135.00)
        let (mut eng_broad, t_broad) = make_engine(89_190.0, 99.15);
        let broad = eng_broad
            .evaluate_entry_candidate("SOLUSDT", t_broad, &opts)
            .expect("broad_sync intent");
        assert_eq!(broad.regime, MarketSyncRegime::BroadSync);
        assert!((broad.regime_slot_mult - 1.00).abs() < 1e-9);
        assert!(broad.notional_usd <= 135.00 + 1e-6 && broad.notional_usd >= 133.0);
    }

    #[test]
    fn single_coin_wick_spam_does_not_halt_market_and_pump_bar_blocks_entry() {
        let spec = spec_for_profile(StrategyProfile::DeepWick1803xLev);
        let state = RuntimeState::new(
            spec.profile,
            "live_small",
            "2026-12-22".to_string(),
            "2026-12-22T00:00:00Z".to_string(),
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
        let mut engine = DeepWickEngine::new(spec, state, insts, 150);
        let base_ts = 1_766_300_040_000_i64;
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
                    ..Default::default()
                },
            );
            for sym in spec.universe {
                // Only MEMEUSDT prints 10 noisy wicks in the last 15 bars; 35 other symbols stay calm.
                let meme_wick = *sym == "MEMEUSDT" && i >= 60;
                // ONDOUSDT prints a +200bp green vertical pump candle on the latest closed bar.
                let ondo_pump = *sym == "ONDOUSDT" && i == 69;
                engine.append_closed_bar(
                    sym,
                    Bar1m {
                        ts_ms: ts,
                        open: 100.0,
                        high: if meme_wick {
                            101.6
                        } else if ondo_pump {
                            102.2
                        } else {
                            100.1
                        },
                        low: if meme_wick { 98.4 } else { 99.9 },
                        close: if ondo_pump { 102.0 } else { 100.0 },
                        ..Default::default()
                    },
                );
            }
        }
        let now_ms = base_ts + 70 * 60_000 + 5_000;
        let cb = engine.evaluate_systemic_cb(now_ms);
        assert!(
            !cb.active,
            "single/two-coin wick spam must NOT trip full-market systemic CB"
        );
        // MEMEUSDT (10 wicks) + ONDOUSDT (1 up-wick from +200bp pump bar) = 11 total across 2 symbols (< 3).
        assert_eq!(cb.metrics.get("wicks_15m").copied(), Some(11.0));
        assert_eq!(cb.metrics.get("wick_symbols_15m").copied(), Some(2.0));

        // MEMEUSDT itself is blocked by per-symbol wick noise cap, ONDOUSDT by pump guard, SOLUSDT passes!
        let empty = BTreeSet::new();
        let opts = EntryEvalOptions {
            max_concurrent_cap: Some(2),
            max_order_usd_cap: Some(165.0),
            in_flight_symbols: &empty,
        };
        engine.update_ticker("MEMEUSDT", 98.7, 98.8, 98.75, now_ms, true);
        engine.update_ticker("ONDOUSDT", 100.6, 100.7, 100.65, now_ms, true);
        engine.update_ticker("SOLUSDT", 98.7, 98.8, 98.75, now_ms, true);
        assert!(engine
            .evaluate_entry_candidate("MEMEUSDT", now_ms, &opts)
            .is_none());
        assert!(engine
            .evaluate_entry_candidate("ONDOUSDT", now_ms, &opts)
            .is_none());
        assert!(engine
            .evaluate_entry_candidate("SOLUSDT", now_ms, &opts)
            .is_some());
    }
}
