//! Streaming 5-second 18-channel microstructure ring buffer and sub-second `MicroTransformer30s2m`
//! passive-entry toxic-flow guard for `GbdtWickCore` and `GbdtWickStrategy`.
//!
//! Operates strictly with injected PIT timestamps and zero heap allocations on hot-path updates
//! and model inference. In [`MicroToxicityMode::Shadow`] mode it is purely observational and never
//! alters orders or persisted state; in [`MicroToxicityMode::ActiveBidGuard`] mode it suppresses
//! toxic `PlacePostOnlyBid` arms at minute close and cancels resting entry bids sub-second when
//! `fair_alpha_bps <= -bid_pull_threshold_bps`, while leaving reduce-only exits untouched.

pub use hft_model_runtime::micro_transformer::{
    MicroToxicityGuardConfig, MicroToxicityMode, DEFAULT_ASK_PULL_THRESHOLD_BPS,
    DEFAULT_BID_PULL_THRESHOLD_BPS, DEFAULT_MIN_EVAL_INTERVAL_MS, MAX_ALLOWED_EVAL_INTERVAL_MS,
    MIN_ALLOWED_EVAL_INTERVAL_MS,
};
use hft_model_runtime::micro_transformer::{
    MicroTransformerPrediction, MicroTransformerScratch, PreparedMicroTransformer30s2m,
    MICRO_BIN_MS, MICRO_CHANNELS, MICRO_SEQ_LEN,
};
use serde::{Deserialize, Serialize};

use crate::config::EXPECTED_SYMBOL_COUNT;
use crate::dual_liq_shadow::RawLiquidationSide;
use crate::GbdtWickError;

pub const MICRO_RING_SLOTS: usize = 64;
const MICRO_RING_MASK: i64 = (MICRO_RING_SLOTS as i64) - 1;
pub const MAX_BBO_STALE_BINS: i64 = 12; // 60s max causal carry-forward for L1 BBO
pub const MAX_AUX_STALE_BINS: i64 = 60; // 300s max causal carry-forward for OI/mark/Binance
pub const LARGE_TRADE_USD: f64 = 5_000.0;
const BIN_MS_I64: i64 = MICRO_BIN_MS as i64;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PrimaryBboInput {
    pub sym_idx: usize,
    pub bid1: f64,
    pub bid1_qty: f64,
    pub ask1: f64,
    pub ask1_qty: f64,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MicroTradeInput {
    pub sym_idx: usize,
    pub price: f64,
    pub qty: f64,
    pub is_buy: bool,
    pub is_reference_venue: bool,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MicroLiqInput {
    pub sym_idx: usize,
    pub raw_side: RawLiquidationSide,
    pub notional_usd: f64,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MicroTickerMetaInput {
    pub sym_idx: usize,
    pub open_interest_usd: Option<f64>,
    pub mark_price: Option<f64>,
    pub index_price: Option<f64>,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MicroToxicityEval {
    pub sym_idx: usize,
    pub evaluated_at_ms: i64,
    pub prediction: MicroTransformerPrediction,
    pub toxic_bid_pull: bool,
    pub toxic_ask_pull: bool,
    pub completed_bins: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MicroToxicityTelemetry {
    pub mode: MicroToxicityMode,
    pub eval_count: u64,
    pub would_suppress_entry_count: u64,
    pub suppressed_entry_count: u64,
    pub would_cancel_armed_count: u64,
    pub canceled_armed_count: u64,
    pub last_eval: Option<MicroToxicityEval>,
}

#[derive(Debug, Clone, Copy)]
struct SymbolLiveBin {
    bid1: f64,
    ask1: f64,
    bid1_sz: f64,
    ask1_sz: f64,
    last_bbo_bin: i64,
    last_bbo_ts_ms: i64,
    prev_mid: f64,
    prev_mid_bin: i64,

    bb_buy_usd: f64,
    bb_sell_usd: f64,
    bb_lrg_buy: f64,
    bb_lrg_sell: f64,
    bb_tr_hi: f64,
    bb_tr_lo: f64,

    bn_last: f64,
    last_bn_bin: i64,
    last_bn_ts_ms: i64,
    prev_bn: f64,
    prev_bn_bin: i64,
    bn_buy_usd: f64,
    bn_sell_usd: f64,

    liq_buy_usd: f64,
    liq_sell_usd: f64,

    oi_usd: f64,
    last_oi_bin: i64,
    last_oi_ts_ms: i64,
    mark_px: f64,
    last_mark_bin: i64,
    last_mark_ts_ms: i64,
    index_px: f64,
    last_index_bin: i64,
    last_index_ts_ms: i64,
}

impl Default for SymbolLiveBin {
    fn default() -> Self {
        Self {
            bid1: f64::NAN,
            ask1: f64::NAN,
            bid1_sz: 0.0,
            ask1_sz: 0.0,
            last_bbo_bin: i64::MIN / 2,
            last_bbo_ts_ms: i64::MIN / 2,
            prev_mid: f64::NAN,
            prev_mid_bin: i64::MIN / 2,
            bb_buy_usd: 0.0,
            bb_sell_usd: 0.0,
            bb_lrg_buy: 0.0,
            bb_lrg_sell: 0.0,
            bb_tr_hi: f64::NAN,
            bb_tr_lo: f64::NAN,
            bn_last: f64::NAN,
            last_bn_bin: i64::MIN / 2,
            last_bn_ts_ms: i64::MIN / 2,
            prev_bn: f64::NAN,
            prev_bn_bin: i64::MIN / 2,
            bn_buy_usd: 0.0,
            bn_sell_usd: 0.0,
            liq_buy_usd: 0.0,
            liq_sell_usd: 0.0,
            oi_usd: f64::NAN,
            last_oi_bin: i64::MIN / 2,
            last_oi_ts_ms: i64::MIN / 2,
            mark_px: f64::NAN,
            last_mark_bin: i64::MIN / 2,
            last_mark_ts_ms: i64::MIN / 2,
            index_px: f64::NAN,
            last_index_bin: i64::MIN / 2,
            last_index_ts_ms: i64::MIN / 2,
        }
    }
}

impl SymbolLiveBin {
    #[inline]
    fn clear_flow_accumulators(&mut self) {
        self.bb_buy_usd = 0.0;
        self.bb_sell_usd = 0.0;
        self.bb_lrg_buy = 0.0;
        self.bb_lrg_sell = 0.0;
        self.bb_tr_hi = f64::NAN;
        self.bb_tr_lo = f64::NAN;
        self.bn_buy_usd = 0.0;
        self.bn_sell_usd = 0.0;
        self.liq_buy_usd = 0.0;
        self.liq_sell_usd = 0.0;
    }

    #[inline]
    fn invalidate_bbo(&mut self) {
        self.bid1 = f64::NAN;
        self.ask1 = f64::NAN;
        self.bid1_sz = 0.0;
        self.ask1_sz = 0.0;
        self.last_bbo_bin = i64::MIN / 2;
        self.last_bbo_ts_ms = i64::MIN / 2;
        self.prev_mid = f64::NAN;
        self.prev_mid_bin = i64::MIN / 2;
    }

    #[inline]
    fn invalidate_reference(&mut self) {
        self.bn_last = f64::NAN;
        self.last_bn_bin = i64::MIN / 2;
        self.last_bn_ts_ms = i64::MIN / 2;
        self.prev_bn = f64::NAN;
        self.prev_bn_bin = i64::MIN / 2;
        self.bn_buy_usd = 0.0;
        self.bn_sell_usd = 0.0;
    }

    #[inline]
    fn invalidate_aux_meta(&mut self) {
        self.oi_usd = f64::NAN;
        self.last_oi_bin = i64::MIN / 2;
        self.last_oi_ts_ms = i64::MIN / 2;
        self.mark_px = f64::NAN;
        self.last_mark_bin = i64::MIN / 2;
        self.last_mark_ts_ms = i64::MIN / 2;
        self.index_px = f64::NAN;
        self.last_index_bin = i64::MIN / 2;
        self.last_index_ts_ms = i64::MIN / 2;
    }

    #[inline]
    fn bbo_is_fresh(&self, bin: i64) -> bool {
        bin.saturating_sub(self.last_bbo_bin) <= MAX_BBO_STALE_BINS
            && self.bid1.is_finite()
            && self.ask1.is_finite()
            && self.bid1 > 0.0
            && self.ask1 >= self.bid1
    }

    #[inline]
    fn bn_is_fresh(&self, bin: i64) -> bool {
        bin.saturating_sub(self.last_bn_bin) <= MAX_AUX_STALE_BINS
            && self.bn_last.is_finite()
            && self.bn_last > 0.0
    }

    #[inline]
    fn oi_is_fresh(&self, bin: i64) -> bool {
        bin.saturating_sub(self.last_oi_bin) <= MAX_AUX_STALE_BINS
            && self.oi_usd.is_finite()
            && self.oi_usd > 0.0
    }

    #[inline]
    fn mk_is_fresh(&self, bin: i64) -> bool {
        bin.saturating_sub(self.last_mark_bin) <= MAX_AUX_STALE_BINS
            && bin.saturating_sub(self.last_index_bin) <= MAX_AUX_STALE_BINS
            && self.mark_px.is_finite()
            && self.index_px.is_finite()
            && self.index_px > 0.0
    }
}

#[inline]
fn signed_log1p(x: f64) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    (x.signum() * x.abs().ln_1p()) as f32
}

#[inline]
fn clean_f32(x: f64) -> f32 {
    if x.is_finite() {
        x as f32
    } else {
        0.0
    }
}

/// Zero-allocation streaming 18-channel 5-second microstructure ring + `MicroTransformer30s2m`
/// adverse-selection guard.
#[derive(Debug, Clone)]
pub struct MicroToxicityGuard {
    config: MicroToxicityGuardConfig,
    model: PreparedMicroTransformer30s2m,
    btc_idx: usize,
    current_bin: Option<i64>,
    completed_bins: u32,
    live: Box<[SymbolLiveBin; EXPECTED_SYMBOL_COUNT]>,
    rings: Box<[[[f32; MICRO_CHANNELS]; MICRO_RING_SLOTS]; EXPECTED_SYMBOL_COUNT]>,
    oi_rings: Box<[[f64; MICRO_RING_SLOTS]; EXPECTED_SYMBOL_COUNT]>,
    last_eval_ms: [i64; EXPECTED_SYMBOL_COUNT],
    last_eval_bin: [i64; EXPECTED_SYMBOL_COUNT],
    last_symbol_eval: [Option<MicroToxicityEval>; EXPECTED_SYMBOL_COUNT],
    scratch: Box<MicroTransformerScratch>,
    seq_buf: Box<[[f32; MICRO_CHANNELS]; MICRO_SEQ_LEN]>,
    eval_count: u64,
    would_suppress_entry_count: u64,
    suppressed_entry_count: u64,
    would_cancel_armed_count: u64,
    canceled_armed_count: u64,
    last_eval: Option<MicroToxicityEval>,
}

impl MicroToxicityGuard {
    pub fn new(
        config: MicroToxicityGuardConfig,
        model: PreparedMicroTransformer30s2m,
        strategy_symbols: &[String],
    ) -> Result<Self, GbdtWickError> {
        config.validate().map_err(GbdtWickError::InvalidConfig)?;
        if model.symbols() != strategy_symbols {
            return Err(GbdtWickError::InvalidConfig(
                "micro_toxicity model symbol universe does not match strategy symbols".to_string(),
            ));
        }
        let btc_idx = strategy_symbols
            .iter()
            .position(|s| s == "BTCUSDT")
            .ok_or_else(|| {
                GbdtWickError::InvalidConfig(
                    "micro_toxicity requires BTCUSDT anchor in strategy symbols".to_string(),
                )
            })?;
        Ok(Self {
            config,
            model,
            btc_idx,
            current_bin: None,
            completed_bins: 0,
            live: Box::new([SymbolLiveBin::default(); EXPECTED_SYMBOL_COUNT]),
            rings: Box::new([[[0.0_f32; MICRO_CHANNELS]; MICRO_RING_SLOTS]; EXPECTED_SYMBOL_COUNT]),
            oi_rings: Box::new([[f64::NAN; MICRO_RING_SLOTS]; EXPECTED_SYMBOL_COUNT]),
            last_eval_ms: [i64::MIN / 2; EXPECTED_SYMBOL_COUNT],
            last_eval_bin: [i64::MIN / 2; EXPECTED_SYMBOL_COUNT],
            last_symbol_eval: [None; EXPECTED_SYMBOL_COUNT],
            scratch: Box::new(MicroTransformerScratch::new()),
            seq_buf: Box::new([[0.0_f32; MICRO_CHANNELS]; MICRO_SEQ_LEN]),
            eval_count: 0,
            would_suppress_entry_count: 0,
            suppressed_entry_count: 0,
            would_cancel_armed_count: 0,
            canceled_armed_count: 0,
            last_eval: None,
        })
    }

    #[inline]
    pub const fn config(&self) -> MicroToxicityGuardConfig {
        self.config
    }

    #[inline]
    pub const fn mode(&self) -> MicroToxicityMode {
        self.config.mode
    }

    pub fn model_sha256(&self) -> &str {
        self.model.model_sha256()
    }

    #[inline]
    pub fn btc_idx(&self) -> usize {
        self.btc_idx
    }

    #[inline]
    pub fn completed_bins(&self) -> u32 {
        self.completed_bins
    }

    #[inline]
    pub fn telemetry(&self) -> MicroToxicityTelemetry {
        MicroToxicityTelemetry {
            mode: self.config.mode,
            eval_count: self.eval_count,
            would_suppress_entry_count: self.would_suppress_entry_count,
            suppressed_entry_count: self.suppressed_entry_count,
            would_cancel_armed_count: self.would_cancel_armed_count,
            canceled_armed_count: self.canceled_armed_count,
            last_eval: self.last_eval,
        }
    }

    pub fn last_symbol_eval(&self, sym_idx: usize) -> Option<MicroToxicityEval> {
        self.last_symbol_eval.get(sym_idx).copied().flatten()
    }

    /// Read-only snapshot of the current in-progress 5-second bin's 18-channel microstructure
    /// feature vector for `sym_idx`. Returns `None` if no bin is active or `sym_idx` is invalid.
    pub fn live_feature_snapshot(&self, sym_idx: usize) -> Option<[f32; MICRO_CHANNELS]> {
        if sym_idx >= EXPECTED_SYMBOL_COUNT {
            return None;
        }
        let cur_bin = self.current_bin?;
        let (btc_ret, btc_bn_timb) = self.compute_btc_pair(cur_bin);
        let (row, _) = self.compute_bin_features_single(sym_idx, cur_bin, btc_ret, btc_bn_timb);
        Some(row)
    }

    fn compute_bin_features_single(
        &self,
        sym_idx: usize,
        bin: i64,
        btc_ret: f32,
        btc_bn_timb: f32,
    ) -> ([f32; MICRO_CHANNELS], f64) {
        let st = &self.live[sym_idx];
        let valid_bbo = st.bbo_is_fresh(bin);
        let mid = if valid_bbo {
            0.5 * (st.bid1 + st.ask1)
        } else {
            f64::NAN
        };

        let bb_ret = if valid_bbo
            && st.prev_mid_bin == bin - 1
            && st.prev_mid.is_finite()
            && st.prev_mid > 0.0
        {
            clean_f32((1e4 * (mid / st.prev_mid).ln()).clamp(-500.0, 500.0))
        } else {
            0.0
        };
        let spread_bps = if valid_bbo {
            clean_f32((1e4 * (st.ask1 - st.bid1) / mid.max(1e-12)).clamp(0.0, 200.0))
        } else {
            5.0
        };

        let b_usd = if valid_bbo && st.bid1_sz > 0.0 {
            st.bid1 * st.bid1_sz
        } else {
            0.0
        };
        let a_usd = if valid_bbo && st.ask1_sz > 0.0 {
            st.ask1 * st.ask1_sz
        } else {
            0.0
        };
        let l1_imb = if b_usd + a_usd > 0.0 {
            clean_f32((b_usd - a_usd) / (b_usd + a_usd))
        } else {
            0.0
        };
        let micro_dev = if valid_bbo && st.bid1_sz + st.ask1_sz > 0.0 {
            let micro_px =
                (st.ask1 * st.bid1_sz + st.bid1 * st.ask1_sz) / (st.bid1_sz + st.ask1_sz);
            clean_f32((1e4 * (micro_px - mid) / mid.max(1e-12)).clamp(-50.0, 50.0))
        } else {
            0.0
        };

        let tot_bb = st.bb_buy_usd + st.bb_sell_usd;
        let bb_timb = if tot_bb > 0.0 {
            clean_f32((st.bb_buy_usd - st.bb_sell_usd) / tot_bb)
        } else {
            0.0
        };
        let bb_cvd_l = signed_log1p(st.bb_buy_usd - st.bb_sell_usd);
        let bb_vol_l = clean_f32(tot_bb.max(0.0).ln_1p());
        let bb_lrg_imb = if tot_bb > 0.0 {
            clean_f32(((st.bb_lrg_buy - st.bb_lrg_sell) / tot_bb).clamp(-1.0, 1.0))
        } else {
            0.0
        };
        let bb_rng = if valid_bbo
            && st.bb_tr_hi.is_finite()
            && st.bb_tr_lo.is_finite()
            && st.bb_tr_hi >= st.bb_tr_lo
        {
            clean_f32((1e4 * (st.bb_tr_hi - st.bb_tr_lo) / mid.max(1e-12)).clamp(0.0, 500.0))
        } else {
            0.0
        };

        let valid_bn = valid_bbo && st.bn_is_fresh(bin);
        let bn_basis = if valid_bn {
            clean_f32((1e4 * (st.bn_last - mid) / mid.max(1e-12)).clamp(-150.0, 150.0))
        } else {
            0.0
        };
        let bn_ret = if st.bn_is_fresh(bin)
            && st.prev_bn_bin == bin - 1
            && st.prev_bn.is_finite()
            && st.prev_bn > 0.0
        {
            clean_f32((1e4 * (st.bn_last / st.prev_bn).ln()).clamp(-500.0, 500.0))
        } else {
            0.0
        };
        let tot_bn = st.bn_buy_usd + st.bn_sell_usd;
        let bn_timb = if tot_bn > 0.0 {
            clean_f32((st.bn_buy_usd - st.bn_sell_usd) / tot_bn)
        } else {
            0.0
        };
        let bn_cvd_l = signed_log1p(st.bn_buy_usd - st.bn_sell_usd);
        let liq_net_l = signed_log1p(st.liq_buy_usd - st.liq_sell_usd);

        let cur_oi = if st.oi_is_fresh(bin) {
            st.oi_usd
        } else {
            f64::NAN
        };
        let oi_ret60 = if cur_oi.is_finite() && self.completed_bins >= 12 {
            let prev_slot = ((bin - 12) & MICRO_RING_MASK) as usize;
            let oi_prev = self.oi_rings[sym_idx][prev_slot];
            if oi_prev.is_finite() && oi_prev > 0.0 {
                clean_f32((1e4 * (cur_oi - oi_prev) / oi_prev).clamp(-300.0, 300.0))
            } else {
                0.0
            }
        } else {
            0.0
        };

        let mk_basis = if st.mk_is_fresh(bin) {
            clean_f32((1e4 * (st.mark_px - st.index_px) / st.index_px).clamp(-200.0, 200.0))
        } else {
            0.0
        };

        (
            [
                bb_ret,
                spread_bps,
                l1_imb,
                micro_dev,
                bb_timb,
                bb_cvd_l,
                bb_vol_l,
                bb_lrg_imb,
                bb_rng,
                bn_basis,
                bn_ret,
                bn_timb,
                bn_cvd_l,
                liq_net_l,
                oi_ret60,
                mk_basis,
                btc_ret,
                btc_bn_timb,
            ],
            cur_oi,
        )
    }

    fn compute_btc_pair(&self, bin: i64) -> (f32, f32) {
        let st = &self.live[self.btc_idx];
        let btc_ret = if st.bbo_is_fresh(bin)
            && st.prev_mid_bin == bin - 1
            && st.prev_mid.is_finite()
            && st.prev_mid > 0.0
        {
            let mid = 0.5 * (st.bid1 + st.ask1);
            clean_f32((1e4 * (mid / st.prev_mid).ln()).clamp(-500.0, 500.0))
        } else {
            0.0
        };
        let tot_bn = st.bn_buy_usd + st.bn_sell_usd;
        let btc_bn_timb = if tot_bn > 0.0 {
            clean_f32((st.bn_buy_usd - st.bn_sell_usd) / tot_bn)
        } else {
            0.0
        };
        (btc_ret, btc_bn_timb)
    }

    fn finalize_single_bin(&mut self, bin: i64) {
        let slot = (bin & MICRO_RING_MASK) as usize;
        let (btc_ret, btc_bn_timb) = self.compute_btc_pair(bin);

        for s in 0..EXPECTED_SYMBOL_COUNT {
            let (row, cur_oi) = self.compute_bin_features_single(s, bin, btc_ret, btc_bn_timb);
            self.rings[s][slot] = row;
            self.oi_rings[s][slot] = cur_oi;

            let st = &mut self.live[s];
            if st.bbo_is_fresh(bin) {
                st.prev_mid = 0.5 * (st.bid1 + st.ask1);
                st.prev_mid_bin = bin;
            } else {
                st.prev_mid = f64::NAN;
                st.prev_mid_bin = i64::MIN / 2;
            }
            if st.bn_is_fresh(bin) {
                st.prev_bn = st.bn_last;
                st.prev_bn_bin = bin;
            } else {
                st.prev_bn = f64::NAN;
                st.prev_bn_bin = i64::MIN / 2;
            }
            st.clear_flow_accumulators();
        }
        self.completed_bins = self.completed_bins.saturating_add(1);
    }

    pub fn advance_to_ts(&mut self, ts_ms: i64) {
        if ts_ms < 0 {
            return;
        }
        let target_bin = ts_ms.div_euclid(BIN_MS_I64);
        let Some(cur_bin) = self.current_bin else {
            self.current_bin = Some(target_bin);
            return;
        };
        if target_bin <= cur_bin {
            return;
        }
        let gap = target_bin.saturating_sub(cur_bin);
        if gap > MICRO_RING_SLOTS as i64 {
            // Large idle outage (> 320s): reset rings cleanly so stale pre-outage quotes never leak
            for s in 0..EXPECTED_SYMBOL_COUNT {
                self.rings[s] = [[0.0_f32; MICRO_CHANNELS]; MICRO_RING_SLOTS];
                self.oi_rings[s] = [f64::NAN; MICRO_RING_SLOTS];
                self.live[s].invalidate_bbo();
                self.live[s].invalidate_reference();
                self.live[s].invalidate_aux_meta();
                self.live[s].clear_flow_accumulators();
            }
            self.completed_bins = 0;
            self.current_bin = Some(target_bin);
            return;
        }
        for b in cur_bin..target_bin {
            self.finalize_single_bin(b);
        }
        self.current_bin = Some(target_bin);
    }

    pub fn on_primary_bbo(&mut self, input: PrimaryBboInput) -> bool {
        if input.sym_idx >= EXPECTED_SYMBOL_COUNT
            || !input.bid1.is_finite()
            || !input.ask1.is_finite()
            || input.bid1 <= 0.0
            || input.ask1 < input.bid1
        {
            return false;
        }
        self.advance_to_ts(input.ts_ms);
        let Some(cur_bin) = self.current_bin else {
            return false;
        };
        let event_bin = input.ts_ms.div_euclid(BIN_MS_I64);
        if event_bin < cur_bin {
            return false;
        }
        let st = &mut self.live[input.sym_idx];
        if input.ts_ms < st.last_bbo_ts_ms {
            return false;
        }
        st.bid1 = input.bid1;
        st.ask1 = input.ask1;
        if input.bid1_qty.is_finite() && input.bid1_qty >= 0.0 {
            st.bid1_sz = input.bid1_qty;
        }
        if input.ask1_qty.is_finite() && input.ask1_qty >= 0.0 {
            st.ask1_sz = input.ask1_qty;
        }
        st.last_bbo_bin = cur_bin;
        st.last_bbo_ts_ms = input.ts_ms;
        true
    }

    pub fn on_trade(&mut self, input: MicroTradeInput) -> bool {
        if input.sym_idx >= EXPECTED_SYMBOL_COUNT
            || !input.price.is_finite()
            || input.price <= 0.0
            || !input.qty.is_finite()
            || input.qty <= 0.0
        {
            return false;
        }
        self.advance_to_ts(input.ts_ms);
        let Some(cur_bin) = self.current_bin else {
            return false;
        };
        let event_bin = input.ts_ms.div_euclid(BIN_MS_I64);
        if event_bin < cur_bin {
            return false;
        }
        let notional = input.price * input.qty;
        if !notional.is_finite() || notional <= 0.0 {
            return false;
        }
        let st = &mut self.live[input.sym_idx];
        if input.is_reference_venue {
            if input.ts_ms >= st.last_bn_ts_ms {
                st.bn_last = input.price;
                st.last_bn_bin = cur_bin;
                st.last_bn_ts_ms = input.ts_ms;
            }
            if input.is_buy {
                st.bn_buy_usd += notional;
            } else {
                st.bn_sell_usd += notional;
            }
        } else {
            if input.is_buy {
                st.bb_buy_usd += notional;
                if notional >= LARGE_TRADE_USD {
                    st.bb_lrg_buy += notional;
                }
            } else {
                st.bb_sell_usd += notional;
                if notional >= LARGE_TRADE_USD {
                    st.bb_lrg_sell += notional;
                }
            }
            if !st.bb_tr_hi.is_finite() || input.price > st.bb_tr_hi {
                st.bb_tr_hi = input.price;
            }
            if !st.bb_tr_lo.is_finite() || input.price < st.bb_tr_lo {
                st.bb_tr_lo = input.price;
            }
        }
        true
    }

    pub fn on_liquidation(&mut self, input: MicroLiqInput) -> bool {
        if input.sym_idx >= EXPECTED_SYMBOL_COUNT
            || !input.notional_usd.is_finite()
            || input.notional_usd <= 0.0
        {
            return false;
        }
        self.advance_to_ts(input.ts_ms);
        let Some(cur_bin) = self.current_bin else {
            return false;
        };
        let event_bin = input.ts_ms.div_euclid(BIN_MS_I64);
        if event_bin < cur_bin {
            return false;
        }
        let st = &mut self.live[input.sym_idx];
        match input.raw_side {
            RawLiquidationSide::Buy => st.liq_buy_usd += input.notional_usd,
            RawLiquidationSide::Sell => st.liq_sell_usd += input.notional_usd,
        }
        true
    }

    pub fn on_ticker_meta(&mut self, input: MicroTickerMetaInput) -> bool {
        if input.sym_idx >= EXPECTED_SYMBOL_COUNT {
            return false;
        }
        self.advance_to_ts(input.ts_ms);
        let Some(cur_bin) = self.current_bin else {
            return false;
        };
        let event_bin = input.ts_ms.div_euclid(BIN_MS_I64);
        if event_bin < cur_bin {
            return false;
        }
        let st = &mut self.live[input.sym_idx];
        let mut updated = false;
        if let Some(oi) = input
            .open_interest_usd
            .filter(|v| v.is_finite() && *v > 0.0)
        {
            if input.ts_ms >= st.last_oi_ts_ms {
                st.oi_usd = oi;
                st.last_oi_bin = cur_bin;
                st.last_oi_ts_ms = input.ts_ms;
                updated = true;
            }
        }
        if let Some(mk) = input.mark_price.filter(|v| v.is_finite() && *v > 0.0) {
            if input.ts_ms >= st.last_mark_ts_ms {
                st.mark_px = mk;
                st.last_mark_bin = cur_bin;
                st.last_mark_ts_ms = input.ts_ms;
                updated = true;
            }
        }
        if let Some(ix) = input.index_price.filter(|v| v.is_finite() && *v > 0.0) {
            if input.ts_ms >= st.last_index_ts_ms {
                st.index_px = ix;
                st.last_index_bin = cur_bin;
                st.last_index_ts_ms = input.ts_ms;
                updated = true;
            }
        }
        updated
    }

    pub fn on_disconnect(&mut self, is_reference_venue: bool, sym_idx: Option<usize>) {
        match sym_idx {
            Some(idx) if idx < EXPECTED_SYMBOL_COUNT => {
                if is_reference_venue {
                    self.live[idx].invalidate_reference();
                } else {
                    self.live[idx].invalidate_bbo();
                }
            }
            None => {
                for st in self.live.iter_mut() {
                    if is_reference_venue {
                        st.invalidate_reference();
                    } else {
                        st.invalidate_bbo();
                    }
                }
            }
            _ => {}
        }
    }

    /// Evaluates `MicroTransformer30s2m` on symbol `sym_idx` using the 59 completed 5s bins plus
    /// the live in-progress bin snapshot. Returns `None` when not warmed up, BBO is stale, or
    /// sub-second throttle (`min_eval_interval_ms`) suppresses redundant evaluation.
    pub fn evaluate_symbol(
        &mut self,
        sym_idx: usize,
        now_ms: i64,
        force: bool,
    ) -> Option<MicroToxicityEval> {
        if sym_idx >= EXPECTED_SYMBOL_COUNT || now_ms < 0 {
            return None;
        }
        self.advance_to_ts(now_ms);
        let cur_bin = self.current_bin?;
        let eval_bin = now_ms.div_euclid(BIN_MS_I64);
        if eval_bin < cur_bin {
            return None;
        }
        if !self.live[sym_idx].bbo_is_fresh(cur_bin) {
            return None;
        }
        let required_completed = if self.config.require_full_warmup {
            (MICRO_SEQ_LEN - 1) as u32
        } else {
            0
        };
        if self.completed_bins < required_completed {
            return None;
        }
        if !force
            && (now_ms < self.last_eval_ms[sym_idx]
                || (cur_bin == self.last_eval_bin[sym_idx]
                    && now_ms.saturating_sub(self.last_eval_ms[sym_idx])
                        < self.config.min_eval_interval_ms))
        {
            return None;
        }

        let avail = (self.completed_bins as usize).min(MICRO_SEQ_LEN - 1);
        let pad = (MICRO_SEQ_LEN - 1) - avail;
        for t in 0..pad {
            self.seq_buf[t] = [0.0_f32; MICRO_CHANNELS];
        }
        let first_hist_bin = cur_bin - (avail as i64);
        for offset in 0..avail {
            let slot = ((first_hist_bin + (offset as i64)) & MICRO_RING_MASK) as usize;
            self.seq_buf[pad + offset] = self.rings[sym_idx][slot];
        }
        let (btc_ret, btc_bn_timb) = self.compute_btc_pair(cur_bin);
        let (live_row, _) =
            self.compute_bin_features_single(sym_idx, cur_bin, btc_ret, btc_bn_timb);
        self.seq_buf[MICRO_SEQ_LEN - 1] = live_row;

        let pred = self
            .model
            .predict_raw_with_scratch(&self.seq_buf, &mut self.scratch);
        let toxic_bid_pull = pred.fair_alpha_bps.is_finite()
            && f64::from(pred.fair_alpha_bps) <= -self.config.bid_pull_threshold_bps;
        let toxic_ask_pull = pred.fair_alpha_bps.is_finite()
            && f64::from(pred.fair_alpha_bps) >= self.config.ask_pull_threshold_bps;

        let ev = MicroToxicityEval {
            sym_idx,
            evaluated_at_ms: now_ms,
            prediction: pred,
            toxic_bid_pull,
            toxic_ask_pull,
            completed_bins: self.completed_bins,
        };
        self.last_eval_ms[sym_idx] = self.last_eval_ms[sym_idx].max(now_ms);
        self.last_eval_bin[sym_idx] = cur_bin;
        self.last_symbol_eval[sym_idx] = Some(ev);
        self.last_eval = Some(ev);
        self.eval_count = self.eval_count.saturating_add(1);
        Some(ev)
    }

    /// Evaluates whether a new `PlacePostOnlyBid` at minute close should be suppressed.
    /// Always returns `false` in [`MicroToxicityMode::Shadow`] while recording shadow telemetry.
    pub fn should_suppress_entry_bid(&mut self, sym_idx: usize, now_ms: i64) -> bool {
        let Some(ev) = self.evaluate_symbol(sym_idx, now_ms, true) else {
            return false;
        };
        if !ev.toxic_bid_pull {
            return false;
        }
        match self.config.mode {
            MicroToxicityMode::Shadow => {
                self.would_suppress_entry_count = self.would_suppress_entry_count.saturating_add(1);
                false
            }
            MicroToxicityMode::ActiveBidGuard => {
                self.suppressed_entry_count = self.suppressed_entry_count.saturating_add(1);
                true
            }
        }
    }

    /// Evaluates sub-second whether an already resting `armed_bid` should be canceled immediately.
    /// Always returns `false` in [`MicroToxicityMode::Shadow`] while recording shadow telemetry.
    pub fn should_cancel_armed_bid(&mut self, sym_idx: usize, now_ms: i64) -> bool {
        let Some(ev) = self.evaluate_symbol(sym_idx, now_ms, false) else {
            return false;
        };
        if !ev.toxic_bid_pull {
            return false;
        }
        match self.config.mode {
            MicroToxicityMode::Shadow => {
                self.would_cancel_armed_count = self.would_cancel_armed_count.saturating_add(1);
                false
            }
            MicroToxicityMode::ActiveBidGuard => {
                self.canceled_armed_count = self.canceled_armed_count.saturating_add(1);
                true
            }
        }
    }
}
