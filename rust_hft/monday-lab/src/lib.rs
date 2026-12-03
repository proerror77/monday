//! Monday Lite v3 Core Library (`monday-lab`).
//!
//! Single source of truth shared across:
//!   - `monday_lab_extract`: Pure-Rust causal 36-factor extractor (`MTCN0036`) + 4-horizon IC audit
//!   - `monday_lab_gate`: Pure-Rust tick-by-tick L2 queue simulator (`12/25/50ms` + `100% Taker`) & 7-Gate Ledger
//!   - `monday_collector`: Pure-Rust 24/7 multi-stream Bybit + Binance collector
//!
//! Trust boundary: ZERO execution adapters, ZERO exchange credentials, ZERO order-submission APIs.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod portfolio;
pub mod sim;
pub mod v32;
pub mod v35;

pub const NUM_F: usize = 36;
pub const SEQ_LEN: usize = 64;
pub const STRIDE_SECS: usize = 2;

pub const UNSIGNED_MASK: [bool; NUM_F] = {
    let mut m = [false; NUM_F];
    m[18] = true; // F18_OI_Delta_5m_Unsigned
    m[20] = true; // F20_OI_Trend_30m_Unsigned
    m[28] = true; // F28_Vol_Squeeze_Expansion
    m[29] = true; // F29_Spread_Regime_Ratio
    m[32] = true; // F32_Vol_Burst_15s_600s
    m[33] = true; // F33_Session_Sin_UTC
    m[34] = true; // F34_Funding_Phase_Sin
    m[35] = true; // F35_Trailing_Flow_Regime_2h
    m
};

pub const FACTOR_NAMES: [&str; NUM_F] = [
    "F00_OFI_L1_5s",
    "F01_OFI_L1_30s",
    "F02_OFI_L2_5_10s",
    "F03_OFI_L6_20_30s",
    "F04_OFI_Shallow_Deep_Div",
    "F05_OFI_Accel_5s_30s",
    "F06_Queue_Depletion_3s",
    "F07_Iceberg_Refill_15s",
    "F08_Book_Convexity_Imb",
    "F09_MicroPrice_Accel_5s",
    "F10_Active_Taker_Imb_5s",
    "F11_Active_Taker_Imb_30s",
    "F12_Active_Taker_Accel_5s_60s",
    "F13_Trade_Arrival_Asym_10s",
    "F14_Large_Taker_Sweep_15s",
    "F15_MultiTick_Sweep_10s",
    "F16_Trade_Sign_Autocorr_30s",
    "F17_Kyle_Lambda_30s",
    "F18_OI_Delta_5m_Unsigned",
    "F19_OI_Signed_Flow_5m",
    "F20_OI_Trend_30m_Unsigned",
    "F21_Perp_Spot_Basis_1m",
    "F22_Basis_Delta_5m",
    "F23_Funding_Carry_Pressure",
    "F24_Ret_5s_VolNorm",
    "F25_Ret_15s_VolNorm",
    "F26_Ret_60s_VolNorm",
    "F27_Breakout_Channel_5m",
    "F28_Vol_Squeeze_Expansion",
    "F29_Spread_Regime_Ratio",
    "F30_CrossLead_Gap_15s",
    "F31_CrossLead_ActiveFlow_5s",
    "F32_Vol_Burst_15s_600s",
    "F33_Session_Sin_UTC",
    "F34_Funding_Phase_Sin",
    "F35_Trailing_Flow_Regime_2h",
];

// ============================================================================
// 1. Unified Experiment Specification & Immutable ModelBundle Contracts
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExperimentSpec {
    pub experiment_id: String,
    pub track: String, // "crypto" or "zerofee"
    pub symbols: Vec<String>,
    pub train_days: Vec<String>,
    pub val_days: Vec<String>,
    pub holdout_days: Vec<String>,
    pub arch: String,        // "gru32" or "tcn"
    pub horizon_secs: u64,   // 60, 180, or 300
    pub seeds: Vec<u64>,     // e.g. [42, 1337, 2026]
    pub epochs: usize,
    #[serde(default = "default_recency_hl")]
    pub recency_half_life_days: f64,
    #[serde(default = "default_cls_hurdle")]
    pub cls_hurdle_bps: f64,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
    pub clip_usd: f64,
    pub exit_mode: String,   // "BreakoutFlowExit" | "HardSLFlowTrail" | "BellmanHybrid"
    #[serde(default)]
    pub gate: GateThresholds,
}

fn default_recency_hl() -> f64 { 4.0 }
fn default_cls_hurdle() -> f64 { 20.0 }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateThresholds {
    pub min_holdout_days: usize,
    pub min_net_pnl_usd: f64,
    pub min_pos_symbol_ratio: f64,
    pub require_positive_ex_best_symbol: bool,
    pub max_latency_decay_pct: f64,
    pub min_taker_gross_bps: f64,
    pub min_taker_net_bps: f64,
    pub max_worst_symbol_loss_usd: f64,
    pub min_pos_day_ratio: f64,
}

impl Default for GateThresholds {
    fn default() -> Self {
        Self {
            min_holdout_days: 3,
            min_net_pnl_usd: 0.0,
            min_pos_symbol_ratio: 0.60,
            require_positive_ex_best_symbol: true,
            max_latency_decay_pct: 15.0,
            min_taker_gross_bps: 0.5,
            min_taker_net_bps: -999.0, // set to 0.0 for zero-fee track
            max_worst_symbol_loss_usd: 3.0,
            min_pos_day_ratio: 0.60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalCfg {
    pub u_thresh: f64,
    pub prob_edge: f64,
    pub prob_floor: f64,
    pub bps_hurdle: f64,
    pub pred_bps_mult: f64,
    #[serde(default)]
    pub min_vol_1m_bps: f64,
    #[serde(default)]
    pub max_spread_bps: f64,
    #[serde(default)]
    pub min_vol_burst_z: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExitCalCfg {
    pub maker_thresh: f64,
    pub urgent_thresh: f64,
    pub min_hold_secs: f64,
}

/// Portable, content-addressed model artifact exported by offline cloud GPU trainer
/// and consumed directly by Pure-Rust tick-by-tick backtester & live runtime.
#[derive(Debug, Deserialize)]
pub struct ModelBundle {
    pub name: String,
    pub arch: String,
    /// Input feature dimension (36 for v3 archive, 44 for v3.2 cross-venue, 46 for v3.5 live; auto-inferred if omitted)
    #[serde(default)]
    pub feature_dim: Option<usize>,
    #[serde(default)]
    pub active_cols: Vec<usize>,
    /// Explicit unsigned feature column indices for Siamese Long/Short symmetry (inferred from feature_dim if empty)
    #[serde(default)]
    pub unsigned_cols: Vec<usize>,
    pub target_col: usize,
    pub cal: CalCfg,
    pub exit_cal: Option<ExitCalCfg>,
    /// Single-model legacy field (still accepted when `ensemble_members` is absent)
    pub entry_weights: Option<HashMap<String, Value>>,
    /// Multi-seed ensemble members (each is one Siamese GRU or TCN weight map)
    #[serde(default)]
    pub ensemble_members: Vec<HashMap<String, Value>>,
    pub exit_weights: Option<HashMap<String, Value>>,
}

// ============================================================================
// 2. Deterministic Zero-Framework Pure-Rust Neural Inference (Siamese GRU / TCN)
// ============================================================================

fn parse_vec1(v: &Value) -> Vec<f32> {
    v.as_array()
        .expect("1d array")
        .iter()
        .map(|x| x.as_f64().unwrap() as f32)
        .collect()
}

fn parse_mat2(v: &Value) -> Vec<Vec<f32>> {
    v.as_array()
        .expect("2d array")
        .iter()
        .map(parse_vec1)
        .collect()
}

fn parse_ten3(v: &Value) -> Vec<Vec<Vec<f32>>> {
    v.as_array()
        .expect("3d array")
        .iter()
        .map(parse_mat2)
        .collect()
}

#[inline]
pub fn sigmoid_f32(x: f32) -> f32 {
    1.0 / (1.0 + (-x.clamp(-20.0, 20.0)).exp())
}

#[inline]
pub fn silu_f32(x: f32) -> f32 {
    x * sigmoid_f32(x)
}

fn resolve_unsigned_mask(inferred_dim: usize, unsigned_cols: &[usize]) -> Vec<bool> {
    let cap = inferred_dim.max(v35::NUM_F46);
    let mut mask = vec![false; cap];
    if !unsigned_cols.is_empty() {
        for &c in unsigned_cols {
            if c < cap {
                mask[c] = true;
            }
        }
    } else if inferred_dim == v35::NUM_F46 {
        for (i, &v) in v35::UNSIGNED_MASK_46.iter().enumerate() {
            mask[i] = v;
        }
    } else {
        for (i, &v) in v32::UNSIGNED_MASK_44.iter().enumerate() {
            mask[i] = v;
        }
    }
    mask
}

pub struct Gru36Net {
    h: usize,
    in_c: usize,
    active_cols: Vec<usize>,
    unsigned_mask: Vec<bool>,
    w_ih: Vec<Vec<f32>>,
    w_hh: Vec<Vec<f32>>,
    b_ih: Vec<f32>,
    b_hh: Vec<f32>,
    fc1_w: Vec<Vec<f32>>,
    fc1_b: Vec<f32>,
    fc2_w: Vec<Vec<f32>>,
    fc2_b: Vec<f32>,
}

impl Gru36Net {
    pub fn from_map(m: &HashMap<String, Value>, active_cols: Vec<usize>) -> Self {
        let in_c = parse_mat2(&m["gru.weight_ih_l0"])[0].len();
        let mask = resolve_unsigned_mask(in_c, &[]);
        Self::from_map_with_mask(m, active_cols, mask)
    }

    pub fn from_map_with_mask(
        m: &HashMap<String, Value>,
        active_cols: Vec<usize>,
        unsigned_mask: Vec<bool>,
    ) -> Self {
        let w_ih = parse_mat2(&m["gru.weight_ih_l0"]);
        let w_hh = parse_mat2(&m["gru.weight_hh_l0"]);
        let b_ih = parse_vec1(&m["gru.bias_ih_l0"]);
        let b_hh = parse_vec1(&m["gru.bias_hh_l0"]);
        let h = w_ih.len() / 3;
        let in_c = w_ih[0].len();
        let cols = if active_cols.len() == in_c {
            active_cols
        } else {
            (0..in_c).collect()
        };
        Self {
            h,
            in_c,
            active_cols: cols,
            unsigned_mask,
            w_ih,
            w_hh,
            b_ih,
            b_hh,
            fc1_w: parse_mat2(&m["fc1.weight"]),
            fc1_b: parse_vec1(&m["fc1.bias"]),
            fc2_w: parse_mat2(&m["fc2.weight"]),
            fc2_b: parse_vec1(&m["fc2.bias"]),
        }
    }

    #[allow(clippy::needless_range_loop)]
    fn branch<const F: usize>(&self, seq: &[[f32; F]; SEQ_LEN], flip: bool) -> [f32; 3] {
        let h_sz = self.h;
        let mut h = vec![0.0f32; h_sz];
        let mut h_next = vec![0.0f32; h_sz];
        let mut gi = vec![0.0f32; 3 * h_sz];
        let mut gh = vec![0.0f32; 3 * h_sz];
        let mut x_cur = vec![0.0f32; self.in_c];

        for t in 0..SEQ_LEN {
            for (k, &c) in self.active_cols.iter().enumerate() {
                let is_unsigned = self.unsigned_mask.get(c).copied().unwrap_or(false);
                let sgn = if flip && !is_unsigned { -1.0 } else { 1.0 };
                x_cur[k] = seq[t][c] * sgn;
            }
            for r in 0..(3 * h_sz) {
                let mut si = self.b_ih[r];
                let row_i = &self.w_ih[r];
                for k in 0..self.in_c {
                    si += row_i[k] * x_cur[k];
                }
                gi[r] = si;

                let mut sh = self.b_hh[r];
                let row_h = &self.w_hh[r];
                for j in 0..h_sz {
                    sh += row_h[j] * h[j];
                }
                gh[r] = sh;
            }
            for j in 0..h_sz {
                let r_gate = sigmoid_f32(gi[j] + gh[j]);
                let z_gate = sigmoid_f32(gi[h_sz + j] + gh[h_sz + j]);
                let n_gate = (gi[2 * h_sz + j] + r_gate * gh[2 * h_sz + j]).tanh();
                h_next[j] = (1.0 - z_gate) * n_gate + z_gate * h[j];
            }
            h.copy_from_slice(&h_next);
        }

        let mut cat = Vec::with_capacity(h_sz + self.in_c);
        cat.extend_from_slice(&h);
        cat.extend_from_slice(&x_cur);
        let mut mid = vec![0.0f32; self.fc1_b.len()];
        for (o, row) in self.fc1_w.iter().enumerate() {
            let mut s = self.fc1_b[o];
            for (a, b) in row.iter().zip(cat.iter()) {
                s += a * b;
            }
            mid[o] = silu_f32(s);
        }
        let mut out = [0.0f32; 3];
        for o in 0..3 {
            let mut s = self.fc2_b[o];
            for (a, b) in self.fc2_w[o].iter().zip(mid.iter()) {
                s += a * b;
            }
            out[o] = s;
        }
        out
    }

    pub fn forward_dim<const F: usize>(&self, seq: &[[f32; F]; SEQ_LEN]) -> (f64, f64, f64) {
        let p = self.branch(seq, false);
        let n = self.branch(seq, true);
        let u = (0.5 * (p[0] - n[0])).clamp(-8.0, 8.0) as f64;
        let pl = sigmoid_f32(0.5 * (p[1] + n[2])) as f64;
        let ps = sigmoid_f32(0.5 * (p[2] + n[1])) as f64;
        (u, pl, ps)
    }

    pub fn forward(&self, seq: &[[f32; NUM_F]; SEQ_LEN]) -> (f64, f64, f64) {
        self.forward_dim(seq)
    }

    pub fn forward46(&self, seq: &[[f32; v35::NUM_F46]; SEQ_LEN]) -> (f64, f64, f64) {
        self.forward_dim(seq)
    }
}

pub struct Tcn36Net {
    h: usize,
    in_c: usize,
    active_cols: Vec<usize>,
    unsigned_mask: Vec<bool>,
    in_w: Vec<Vec<f32>>,
    in_b: Vec<f32>,
    c1_w: Vec<Vec<Vec<Vec<f32>>>>,
    c1_b: Vec<Vec<f32>>,
    c2_w: Vec<Vec<Vec<Vec<f32>>>>,
    c2_b: Vec<Vec<f32>>,
    dilations: [usize; 4],
    fc1_w: Vec<Vec<f32>>,
    fc1_b: Vec<f32>,
    fc2_w: Vec<Vec<f32>>,
    fc2_b: Vec<f32>,
}

impl Tcn36Net {
    pub fn from_map(m: &HashMap<String, Value>, active_cols: Vec<usize>) -> Self {
        let in_c = parse_ten3(&m["input_proj.weight"])[0].len();
        let mask = resolve_unsigned_mask(in_c, &[]);
        Self::from_map_with_mask(m, active_cols, mask)
    }

    pub fn from_map_with_mask(
        m: &HashMap<String, Value>,
        active_cols: Vec<usize>,
        unsigned_mask: Vec<bool>,
    ) -> Self {
        let in_raw = parse_ten3(&m["input_proj.weight"]);
        let h = in_raw.len();
        let in_c = in_raw[0].len();
        let cols = if active_cols.len() == in_c {
            active_cols
        } else {
            (0..in_c).collect()
        };
        let in_w = in_raw.iter().map(|r| r.iter().map(|c| c[0]).collect()).collect();
        let in_b = parse_vec1(&m["input_proj.bias"]);
        let mut c1_w = Vec::new();
        let mut c1_b = Vec::new();
        let mut c2_w = Vec::new();
        let mut c2_b = Vec::new();
        for i in 0..4 {
            c1_w.push(parse_ten3(&m[&format!("conv1s.{i}.weight")]));
            c1_b.push(parse_vec1(&m[&format!("conv1s.{i}.bias")]));
            c2_w.push(parse_ten3(&m[&format!("conv2s.{i}.weight")]));
            c2_b.push(parse_vec1(&m[&format!("conv2s.{i}.bias")]));
        }
        Self {
            h,
            in_c,
            active_cols: cols,
            unsigned_mask,
            in_w,
            in_b,
            c1_w,
            c1_b,
            c2_w,
            c2_b,
            dilations: [1, 2, 4, 8],
            fc1_w: parse_mat2(&m["fc1.weight"]),
            fc1_b: parse_vec1(&m["fc1.bias"]),
            fc2_w: parse_mat2(&m["fc2.weight"]),
            fc2_b: parse_vec1(&m["fc2.bias"]),
        }
    }

    fn conv1d_causal(inp: &[Vec<f32>], w: &[Vec<Vec<f32>>], b: &[f32], dil: usize) -> Vec<Vec<f32>> {
        let h = inp.len();
        let t_len = inp[0].len();
        let mut out = vec![vec![0.0f32; t_len]; h];
        for oc in 0..h {
            let bias = b[oc];
            let w_oc = &w[oc];
            for t in 0..t_len {
                let mut acc = bias;
                for ic in 0..h {
                    let w_ic = &w_oc[ic];
                    let row = &inp[ic];
                    if t >= 2 * dil { acc += w_ic[0] * row[t - 2 * dil]; }
                    if t >= dil { acc += w_ic[1] * row[t - dil]; }
                    acc += w_ic[2] * row[t];
                }
                out[oc][t] = silu_f32(acc);
            }
        }
        out
    }

    #[allow(clippy::needless_range_loop)]
    fn branch<const F: usize>(&self, seq: &[[f32; F]; SEQ_LEN], flip: bool) -> [f32; 3] {
        let mut x = vec![vec![0.0f32; SEQ_LEN]; self.h];
        let mut x_last = vec![0.0f32; self.in_c];
        let mut xt = vec![0.0f32; self.in_c];
        for t in 0..SEQ_LEN {
            for (k, &c) in self.active_cols.iter().enumerate() {
                let is_unsigned = self.unsigned_mask.get(c).copied().unwrap_or(false);
                let sgn = if flip && !is_unsigned { -1.0 } else { 1.0 };
                xt[k] = seq[t][c] * sgn;
            }
            if t == SEQ_LEN - 1 {
                x_last.copy_from_slice(&xt);
            }
            for oc in 0..self.h {
                let mut s = self.in_b[oc];
                for k in 0..self.in_c {
                    s += self.in_w[oc][k] * xt[k];
                }
                x[oc][t] = s;
            }
        }
        for i in 0..4 {
            let u = Self::conv1d_causal(&x, &self.c1_w[i], &self.c1_b[i], self.dilations[i]);
            let v = Self::conv1d_causal(&u, &self.c2_w[i], &self.c2_b[i], self.dilations[i]);
            for oc in 0..self.h {
                for t in 0..SEQ_LEN {
                    x[oc][t] += v[oc][t];
                }
            }
        }
        let mut cat = Vec::with_capacity(self.h + self.in_c);
        for oc in 0..self.h {
            cat.push(x[oc][SEQ_LEN - 1]);
        }
        cat.extend_from_slice(&x_last);
        let mut mid = vec![0.0f32; self.fc1_b.len()];
        for (o, row) in self.fc1_w.iter().enumerate() {
            let mut s = self.fc1_b[o];
            for (a, b) in row.iter().zip(cat.iter()) {
                s += a * b;
            }
            mid[o] = silu_f32(s);
        }
        let mut out = [0.0f32; 3];
        for o in 0..3 {
            let mut s = self.fc2_b[o];
            for (a, b) in self.fc2_w[o].iter().zip(mid.iter()) {
                s += a * b;
            }
            out[o] = s;
        }
        out
    }

    pub fn forward_dim<const F: usize>(&self, seq: &[[f32; F]; SEQ_LEN]) -> (f64, f64, f64) {
        let p = self.branch(seq, false);
        let n = self.branch(seq, true);
        let u = (0.5 * (p[0] - n[0])).clamp(-8.0, 8.0) as f64;
        let pl = sigmoid_f32(0.5 * (p[1] + n[2])) as f64;
        let ps = sigmoid_f32(0.5 * (p[2] + n[1])) as f64;
        (u, pl, ps)
    }

    pub fn forward(&self, seq: &[[f32; NUM_F]; SEQ_LEN]) -> (f64, f64, f64) {
        self.forward_dim(seq)
    }

    pub fn forward46(&self, seq: &[[f32; v35::NUM_F46]; SEQ_LEN]) -> (f64, f64, f64) {
        self.forward_dim(seq)
    }
}

/// Siamese Multi-Scale Causal Conv1d (k=3, k=7) -> Causal GRU -> Temporal Attention Pooling.
/// Zero external ML dependencies; 100% deterministic float parity with PyTorch `SiameseMsConvGru`.
pub struct MsConvGruNet {
    conv_c: usize,
    h: usize,
    in_c: usize,
    active_cols: Vec<usize>,
    unsigned_mask: Vec<bool>,
    ck3_w: Vec<Vec<Vec<f32>>>, // [conv_c, in_c, 3]
    ck3_b: Vec<f32>,
    ck7_w: Vec<Vec<Vec<f32>>>, // [conv_c, in_c, 7]
    ck7_b: Vec<f32>,
    w_ih: Vec<Vec<f32>>, // [3*h, 2*conv_c]
    w_hh: Vec<Vec<f32>>, // [3*h, h]
    b_ih: Vec<f32>,
    b_hh: Vec<f32>,
    attn_w: Vec<f32>, // [h]
    attn_b: f32,
    fc1_w: Vec<Vec<f32>>, // [head_h, 2*h + in_c]
    fc1_b: Vec<f32>,
    fc2_w: Vec<Vec<f32>>, // [3, head_h]
    fc2_b: Vec<f32>,
}

impl MsConvGruNet {
    pub fn from_map_with_mask(
        m: &HashMap<String, Value>,
        active_cols: Vec<usize>,
        unsigned_mask: Vec<bool>,
    ) -> Self {
        let ck3_w = parse_ten3(&m["conv_k3.weight"]);
        let ck3_b = parse_vec1(&m["conv_k3.bias"]);
        let ck7_w = parse_ten3(&m["conv_k7.weight"]);
        let ck7_b = parse_vec1(&m["conv_k7.bias"]);
        let conv_c = ck3_w.len();
        let in_c = ck3_w[0].len();
        let cols = if active_cols.len() == in_c {
            active_cols
        } else {
            (0..in_c).collect()
        };
        let w_ih = parse_mat2(&m["gru.weight_ih_l0"]);
        let w_hh = parse_mat2(&m["gru.weight_hh_l0"]);
        let b_ih = parse_vec1(&m["gru.bias_ih_l0"]);
        let b_hh = parse_vec1(&m["gru.bias_hh_l0"]);
        let h = w_ih.len() / 3;
        let attn_w_mat = parse_mat2(&m["attn.weight"]);
        let attn_b_vec = parse_vec1(&m["attn.bias"]);
        Self {
            conv_c,
            h,
            in_c,
            active_cols: cols,
            unsigned_mask,
            ck3_w,
            ck3_b,
            ck7_w,
            ck7_b,
            w_ih,
            w_hh,
            b_ih,
            b_hh,
            attn_w: attn_w_mat[0].clone(),
            attn_b: attn_b_vec[0],
            fc1_w: parse_mat2(&m["fc1.weight"]),
            fc1_b: parse_vec1(&m["fc1.bias"]),
            fc2_w: parse_mat2(&m["fc2.weight"]),
            fc2_b: parse_vec1(&m["fc2.bias"]),
        }
    }

    #[allow(clippy::needless_range_loop)]
    fn branch<const F: usize>(&self, seq: &[[f32; F]; SEQ_LEN], flip: bool) -> [f32; 3] {
        // 1. Build signed input buffer x_seq[t][k]
        let mut x_seq = vec![vec![0.0f32; self.in_c]; SEQ_LEN];
        for t in 0..SEQ_LEN {
            for (k, &c) in self.active_cols.iter().enumerate() {
                let is_unsigned = self.unsigned_mask.get(c).copied().unwrap_or(false);
                let sgn = if flip && !is_unsigned { -1.0 } else { 1.0 };
                x_seq[t][k] = seq[t][c] * sgn;
            }
        }

        // 2. Causal multi-scale conv (k=3, k=7) -> concat [2*conv_c] per step t -> GRU
        let c2 = 2 * self.conv_c;
        let h_sz = self.h;
        let mut conv_in = vec![0.0f32; c2];
        let mut h = vec![0.0f32; h_sz];
        let mut h_next = vec![0.0f32; h_sz];
        let mut gi = vec![0.0f32; 3 * h_sz];
        let mut gh = vec![0.0f32; 3 * h_sz];
        let mut h_all = vec![vec![0.0f32; h_sz]; SEQ_LEN];
        let mut logits = [0.0f32; SEQ_LEN];
        let mut max_logit = f32::NEG_INFINITY;

        for t in 0..SEQ_LEN {
            // k=3 causal conv
            for oc in 0..self.conv_c {
                let mut acc = self.ck3_b[oc];
                let w_oc = &self.ck3_w[oc];
                for tap in 0..3 {
                    let shift = 2 - tap;
                    if t >= shift {
                        let x_src = &x_seq[t - shift];
                        for ic in 0..self.in_c {
                            acc += w_oc[ic][tap] * x_src[ic];
                        }
                    }
                }
                conv_in[oc] = silu_f32(acc);
            }
            // k=7 causal conv
            for oc in 0..self.conv_c {
                let mut acc = self.ck7_b[oc];
                let w_oc = &self.ck7_w[oc];
                for tap in 0..7 {
                    let shift = 6 - tap;
                    if t >= shift {
                        let x_src = &x_seq[t - shift];
                        for ic in 0..self.in_c {
                            acc += w_oc[ic][tap] * x_src[ic];
                        }
                    }
                }
                conv_in[self.conv_c + oc] = silu_f32(acc);
            }
            // GRU step
            for r in 0..(3 * h_sz) {
                let mut si = self.b_ih[r];
                let row_i = &self.w_ih[r];
                for k in 0..c2 {
                    si += row_i[k] * conv_in[k];
                }
                gi[r] = si;

                let mut sh = self.b_hh[r];
                let row_h = &self.w_hh[r];
                for j in 0..h_sz {
                    sh += row_h[j] * h[j];
                }
                gh[r] = sh;
            }
            for j in 0..h_sz {
                let r_gate = sigmoid_f32(gi[j] + gh[j]);
                let z_gate = sigmoid_f32(gi[h_sz + j] + gh[h_sz + j]);
                let n_gate = (gi[2 * h_sz + j] + r_gate * gh[2 * h_sz + j]).tanh();
                h_next[j] = (1.0 - z_gate) * n_gate + z_gate * h[j];
            }
            h.copy_from_slice(&h_next);
            h_all[t].copy_from_slice(&h);

            let mut lg = self.attn_b;
            for j in 0..h_sz {
                lg += self.attn_w[j] * h[j];
            }
            logits[t] = lg;
            if lg > max_logit {
                max_logit = lg;
            }
        }

        // 3. Temporal Attention Pooling
        let mut exp_sum = 0.0f32;
        let mut weights = [0.0f32; SEQ_LEN];
        for t in 0..SEQ_LEN {
            let e = (logits[t] - max_logit).exp();
            weights[t] = e;
            exp_sum += e;
        }
        let inv_sum = 1.0 / exp_sum.max(1e-12);
        let mut h_attn = vec![0.0f32; h_sz];
        for t in 0..SEQ_LEN {
            let w = weights[t] * inv_sum;
            for j in 0..h_sz {
                h_attn[j] += w * h_all[t][j];
            }
        }

        // 4. Skip-fusion head: [h_last, h_attn, x_last]
        let mut cat = Vec::with_capacity(2 * h_sz + self.in_c);
        cat.extend_from_slice(&h);
        cat.extend_from_slice(&h_attn);
        cat.extend_from_slice(&x_seq[SEQ_LEN - 1]);

        let mut mid = vec![0.0f32; self.fc1_b.len()];
        for (o, row) in self.fc1_w.iter().enumerate() {
            let mut s = self.fc1_b[o];
            for (a, b) in row.iter().zip(cat.iter()) {
                s += a * b;
            }
            mid[o] = silu_f32(s);
        }
        let mut out = [0.0f32; 3];
        for o in 0..3 {
            let mut s = self.fc2_b[o];
            for (a, b) in self.fc2_w[o].iter().zip(mid.iter()) {
                s += a * b;
            }
            out[o] = s;
        }
        out
    }

    pub fn forward_dim<const F: usize>(&self, seq: &[[f32; F]; SEQ_LEN]) -> (f64, f64, f64) {
        let p = self.branch(seq, false);
        let n = self.branch(seq, true);
        let u = (0.5 * (p[0] - n[0])).clamp(-8.0, 8.0) as f64;
        let pl = sigmoid_f32(0.5 * (p[1] + n[2])) as f64;
        let ps = sigmoid_f32(0.5 * (p[2] + n[1])) as f64;
        (u, pl, ps)
    }
}

pub enum SingleEntryNet {
    Gru(Gru36Net),
    Tcn(Tcn36Net),
    MsConvGru(MsConvGruNet),
}

impl SingleEntryNet {
    pub fn forward_dim<const F: usize>(&self, seq: &[[f32; F]; SEQ_LEN]) -> (f64, f64, f64) {
        match self {
            SingleEntryNet::Gru(g) => g.forward_dim(seq),
            SingleEntryNet::Tcn(t) => t.forward_dim(seq),
            SingleEntryNet::MsConvGru(m) => m.forward_dim(seq),
        }
    }

    pub fn forward(&self, seq: &[[f32; NUM_F]; SEQ_LEN]) -> (f64, f64, f64) {
        self.forward_dim(seq)
    }

    pub fn forward44(&self, seq: &[[f32; v32::NUM_F44]; SEQ_LEN]) -> (f64, f64, f64) {
        self.forward_dim(seq)
    }

    pub fn forward46(&self, seq: &[[f32; v35::NUM_F46]; SEQ_LEN]) -> (f64, f64, f64) {
        self.forward_dim(seq)
    }
}

/// Supports both 1-seed and N-seed ensembles natively (equal-weight forecast averaging),
/// across 36F (`v3`), 44F (`v3.2`), and 46F (`v3.5`) feature tensors.
pub struct EnsembleEntryModel {
    pub members: Vec<SingleEntryNet>,
}

impl EnsembleEntryModel {
    pub fn from_bundle(b: &ModelBundle) -> Self {
        let inferred_dim = b.feature_dim.unwrap_or(NUM_F);
        let cols = if b.active_cols.is_empty() {
            (0..inferred_dim).collect()
        } else {
            b.active_cols.clone()
        };
        let unsigned_mask = resolve_unsigned_mask(inferred_dim, &b.unsigned_cols);
        let raw_list: Vec<&HashMap<String, Value>> = if !b.ensemble_members.is_empty() {
            b.ensemble_members.iter().collect()
        } else if let Some(ref single) = b.entry_weights {
            vec![single]
        } else {
            panic!("ModelBundle '{}' has neither ensemble_members nor entry_weights", b.name);
        };
        let members = raw_list
            .into_iter()
            .map(|w| match b.arch.as_str() {
                "gru32" => SingleEntryNet::Gru(Gru36Net::from_map_with_mask(
                    w,
                    cols.clone(),
                    unsigned_mask.clone(),
                )),
                "tcn" => SingleEntryNet::Tcn(Tcn36Net::from_map_with_mask(
                    w,
                    cols.clone(),
                    unsigned_mask.clone(),
                )),
                "ms_convgru" => SingleEntryNet::MsConvGru(MsConvGruNet::from_map_with_mask(
                    w,
                    cols.clone(),
                    unsigned_mask.clone(),
                )),
                other => panic!("Unsupported architecture: {other}"),
            })
            .collect();
        Self { members }
    }

    pub fn forward_dim<const F: usize>(&self, seq: &[[f32; F]; SEQ_LEN]) -> (f64, f64, f64) {
        let n = self.members.len() as f64;
        let (mut su, mut spl, mut sps) = (0.0, 0.0, 0.0);
        for m in &self.members {
            let (u, pl, ps) = m.forward_dim(seq);
            su += u;
            spl += pl;
            sps += ps;
        }
        (su / n, spl / n, sps / n)
    }

    pub fn forward(&self, seq: &[[f32; NUM_F]; SEQ_LEN]) -> (f64, f64, f64) {
        self.forward_dim(seq)
    }

    pub fn forward44(&self, seq: &[[f32; v32::NUM_F44]; SEQ_LEN]) -> (f64, f64, f64) {
        self.forward_dim(seq)
    }

    pub fn forward46(&self, seq: &[[f32; v35::NUM_F46]; SEQ_LEN]) -> (f64, f64, f64) {
        self.forward_dim(seq)
    }
}

pub struct ExitNet44 {
    fc1_w: Vec<Vec<f32>>,
    fc1_b: Vec<f32>,
    fc2_w: Vec<Vec<f32>>,
    fc2_b: Vec<f32>,
    fc3_w: Vec<Vec<f32>>,
    fc3_b: Vec<f32>,
}

impl ExitNet44 {
    pub fn from_map(m: &HashMap<String, Value>) -> Self {
        Self {
            fc1_w: parse_mat2(&m["fc1.weight"]),
            fc1_b: parse_vec1(&m["fc1.bias"]),
            fc2_w: parse_mat2(&m["fc2.weight"]),
            fc2_b: parse_vec1(&m["fc2.bias"]),
            fc3_w: parse_mat2(&m["fc3.weight"]),
            fc3_b: parse_vec1(&m["fc3.bias"]),
        }
    }

    pub fn predict(&self, phi: &[f32; 44]) -> (f64, f64) {
        let mut h1 = vec![0.0f32; self.fc1_b.len()];
        for (o, row) in self.fc1_w.iter().enumerate() {
            let mut s = self.fc1_b[o];
            for (a, b) in row.iter().zip(phi.iter()) { s += a * b; }
            h1[o] = silu_f32(s);
        }
        let mut h2 = vec![0.0f32; self.fc2_b.len()];
        for (o, row) in self.fc2_w.iter().enumerate() {
            let mut s = self.fc2_b[o];
            for (a, b) in row.iter().zip(h1.iter()) { s += a * b; }
            h2[o] = silu_f32(s);
        }
        let mut o0 = self.fc3_b[0];
        let mut o1 = self.fc3_b[1];
        for (j, &v) in h2.iter().enumerate() {
            o0 += self.fc3_w[0][j] * v;
            o1 += self.fc3_w[1][j] * v;
        }
        (sigmoid_f32(o0) as f64, sigmoid_f32(o1) as f64)
    }
}

// ============================================================================
// 3. Shared Causal Data Parsing & 36-Factor Streaming Engine
// ============================================================================

#[derive(Debug, Clone)]
pub struct TradeEv {
    pub ts_ms: u64,
    pub price: f64,
    pub qty: f64,
    pub is_buy: bool,
}

#[derive(Debug, Deserialize)]
pub struct OiBasisFile {
    pub oi_5m: Vec<[f64; 2]>,
    pub premium_1m_bps: Vec<[f64; 2]>,
    pub funding_bps: Vec<[f64; 2]>,
}

/// Strictly causal point-in-time cursor: bars become visible ONLY after `start_ms + bar_close_shift_ms`.
pub struct CausalSeriesCursor {
    pts: Vec<(u64, f64)>,
    idx: usize,
}

impl CausalSeriesCursor {
    pub fn new(raw: &[[f64; 2]], bar_close_shift_ms: u64) -> Self {
        let mut pts: Vec<(u64, f64)> = raw
            .iter()
            .map(|r| (r[0] as u64 + bar_close_shift_ms, r[1]))
            .collect();
        pts.sort_by_key(|x| x.0);
        Self { pts, idx: 0 }
    }

    pub fn advance_to(&mut self, ts_ms: u64) {
        while self.idx + 1 < self.pts.len() && self.pts[self.idx + 1].0 <= ts_ms {
            self.idx += 1;
        }
    }

    pub fn current(&self, ts_ms: u64) -> Option<f64> {
        if self.pts.is_empty() || self.pts[0].0 > ts_ms {
            None
        } else {
            Some(self.pts[self.idx].1)
        }
    }

    pub fn lag(&self, steps: usize, ts_ms: u64) -> Option<f64> {
        if self.pts.is_empty() || self.pts[0].0 > ts_ms || self.idx < steps {
            None
        } else {
            Some(self.pts[self.idx - steps].1)
        }
    }
}

pub struct EwmaZ {
    mean: f64,
    var: f64,
    n: u64,
    alpha: f64,
}

impl EwmaZ {
    pub fn new(half_life_secs: f64) -> Self {
        Self {
            mean: 0.0,
            var: 1.0,
            n: 0,
            alpha: 1.0 - (-2.0_f64.ln() / half_life_secs).exp(),
        }
    }

    pub fn update(&mut self, x: f64) -> f64 {
        if !x.is_finite() { return 0.0; }
        self.n += 1;
        if self.n == 1 {
            self.mean = x;
            self.var = 1e-6;
            return 0.0;
        }
        let a = if self.n < 60 { 1.0 / (self.n as f64) } else { self.alpha };
        let diff = x - self.mean;
        self.mean += a * diff;
        self.var = (1.0 - a) * (self.var + a * diff * diff);
        ((x - self.mean) / self.var.max(1e-12).sqrt()).clamp(-5.0, 5.0)
    }
}

pub fn default_lead(sym: &str) -> (&'static str, f64) {
    match sym {
        "SOXLUSDT" => ("NVDAUSDT", 2.20),
        "SOXSUSDT" => ("SOXLUSDT", -1.00),
        "SNXXUSDT" => ("NVDAUSDT", 1.80),
        "SNDKUSDT" => ("SOXLUSDT", 0.85),
        "NVDAUSDT" => ("SOXLUSDT", 0.40),
        "ANTUSDT" => ("NVDAUSDT", 0.65),
        "MSTRUSDT" => ("BTCUSDT", 1.50),
        "KORUUSDT" => ("BTCUSDT", 0.80),
        "DOGEUSDT" | "1000PEPEUSDT" | "WIFUSDT" | "ENAUSDT" => ("BTCUSDT", 1.45),
        "ZECUSDT" | "HYPEUSDT" | "VANAUSDT" => ("BTCUSDT", 1.25),
        _ => ("BTCUSDT", 1.20),
    }
}

pub fn load_tick_size(data_dir: &Path, sym: &str) -> f64 {
    let ticks_p = data_dir.join("ticks.json");
    if let Ok(txt) = fs::read_to_string(ticks_p) {
        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
            if let Some(entry) = v.get(sym) {
                if let Some(ts) = entry
                    .as_f64()
                    .or_else(|| entry.as_str().and_then(|s| s.parse::<f64>().ok()))
                {
                    if ts > 0.0 {
                        return ts;
                    }
                }
            }
        }
    }
    let p = data_dir.join(format!("{sym}_instrument.json"));
    if let Ok(txt) = fs::read_to_string(p) {
        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
            if let Some(ts) = v
                .pointer("/result/list/0/priceFilter/tickSize")
                .and_then(|x| x.as_str())
                .and_then(|s| s.parse::<f64>().ok())
            {
                if ts > 0.0 {
                    return ts;
                }
            }
        }
    }
    0.001
}

pub fn load_trades(path: &Path) -> Vec<TradeEv> {
    let Ok(f) = File::open(path) else { return Vec::new(); };
    let rdr = BufReader::with_capacity(256 * 1024, GzDecoder::new(f));
    let mut out = Vec::with_capacity(250_000);
    for (idx, line) in rdr.lines().enumerate() {
        let Ok(l) = line else { continue };
        if idx == 0 || l.is_empty() { continue; }
        let mut it = l.split(',');
        let Some(ts_s) = it.next() else { continue };
        let _sym = it.next();
        let Some(side_s) = it.next() else { continue };
        let Some(sz_s) = it.next() else { continue };
        let Some(px_s) = it.next() else { continue };
        if let (Ok(ts_f), Ok(qty), Ok(price)) = (ts_s.parse::<f64>(), sz_s.parse::<f64>(), px_s.parse::<f64>()) {
            if price > 0.0 && qty > 0.0 {
                out.push(TradeEv {
                    ts_ms: (ts_f * 1000.0).round() as u64,
                    price,
                    qty,
                    is_buy: side_s.eq_ignore_ascii_case("Buy"),
                });
            }
        }
    }
    out.sort_by_key(|t| t.ts_ms);
    out
}

#[inline]
pub fn extract_u64_field(hay: &str, needle: &str) -> Option<u64> {
    let idx = hay.find(needle)?;
    let bytes = &hay.as_bytes()[idx + needle.len()..];
    let mut i = 0;
    while i < bytes.len() && bytes[i] == b' ' { i += 1; }
    let mut val = 0u64;
    let mut dig = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        val = val.saturating_mul(10).saturating_add((bytes[i] - b'0') as u64);
        i += 1;
        dig += 1;
    }
    if dig > 0 { Some(val) } else { None }
}

#[inline]
pub fn parse_levels_fast(line: &str, key: &str, inv_tick: f64, out: &mut Vec<(i64, f64)>) {
    out.clear();
    let Some(idx) = line.find(key) else { return };
    let s = &line[idx + key.len()..];
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        if bytes[i] == b']' { break; }
        if bytes[i] == b'[' {
            i += 1;
            while i < n && bytes[i] != b'"' { i += 1; }
            i += 1;
            let ps = i;
            while i < n && bytes[i] != b'"' { i += 1; }
            let p_str = &s[ps..i];
            i += 1;
            while i < n && bytes[i] != b'"' { i += 1; }
            i += 1;
            let qs = i;
            while i < n && bytes[i] != b'"' { i += 1; }
            let q_str = &s[qs..i];
            i += 1;
            while i < n && bytes[i] != b']' { i += 1; }
            if i < n { i += 1; }
            if let (Ok(p), Ok(q)) = (p_str.parse::<f64>(), q_str.parse::<f64>()) {
                let pt = (p * inv_tick).round() as i64;
                if pt > 0 && q.is_finite() { out.push((pt, q)); }
            }
        } else {
            i += 1;
        }
    }
}

/// Shared 36-factor causal streaming state (used identically in extractor & tick backtester!).
pub struct Factor36State {
    tick: f64,
    lead_beta: f64,
    oi_cur: CausalSeriesCursor,
    prem_cur: CausalSeriesCursor,
    fund_cur: CausalSeriesCursor,
    first_sec: Option<u64>,
    last_sec: u64,
    prev_l1: Option<(i64, f64, i64, f64)>,
    prev_b2_5_usd: f64,
    prev_a2_5_usd: f64,
    prev_b6_20_usd: f64,
    prev_a6_20_usd: f64,
    sec_ofi_l1: f64,
    sec_ofi_l2_5: f64,
    sec_ofi_l6_20: f64,
    sec_l1_bid_add: f64,
    sec_l1_ask_add: f64,
    sec_buy_usd: f64,
    sec_sell_usd: f64,
    sec_buy_cnt: f64,
    sec_sell_cnt: f64,
    sec_large_signed: f64,
    sec_sweep_signed: f64,
    sec_lead_buy: f64,
    sec_lead_sell: f64,
    lead_last_px: f64,
    ewma_trade_usd: f64,
    prev_trade_sign: f64,
    ewma_sign_ac: f64,
    burst_side: bool,
    burst_last_ms: u64,
    burst_min_p: f64,
    burst_max_p: f64,
    burst_usd: f64,
    ew_ofi_l1_5s: f64,
    ew_ofi_l1_30s: f64,
    ew_ofi_l2_5_10s: f64,
    ew_ofi_l6_20_30s: f64,
    ew_qdep_3s: f64,
    ew_refill_15s: f64,
    ew_vamp_5s: f64,
    ew_taker_5s: f64,
    ew_taker_30s: f64,
    ew_taker_60s: f64,
    ew_arr_10s: f64,
    ew_large_15s: f64,
    ew_sweep_10s: f64,
    ew_lambda_30s: f64,
    ew_vol_15s: f64,
    ew_vol_600s: f64,
    ew_spread_med: f64,
    ew_lead_flow_5s: f64,
    ew_flow_regime_2h: f64,
    mid_hist: VecDeque<(u64, f64, f64)>,
    vol_sq_15s: f64,
    vol_sq_15m: f64,
    prev_mid: f64,
    prev_b_l1_usd: f64,
    prev_a_l1_usd: f64,
    z_norms: Vec<EwmaZ>,
}

pub struct Frame2s {
    pub rel_sec: u64,
    pub mid: f64,
    pub vol_1m: f64,
    pub spread_bps: f64,
    pub z: [f32; NUM_F],
}

impl Factor36State {
    pub fn new(tick: f64, lead_beta: f64, oi: &OiBasisFile) -> Self {
        Self {
            tick,
            lead_beta,
            // Strict causal shifts: 5m OI visible ONLY after +300s; 1m premium visible ONLY after +60s
            oi_cur: CausalSeriesCursor::new(&oi.oi_5m, 300_000),
            prem_cur: CausalSeriesCursor::new(&oi.premium_1m_bps, 60_000),
            fund_cur: CausalSeriesCursor::new(&oi.funding_bps, 0),
            first_sec: None,
            last_sec: 0,
            prev_l1: None,
            prev_b2_5_usd: 0.0,
            prev_a2_5_usd: 0.0,
            prev_b6_20_usd: 0.0,
            prev_a6_20_usd: 0.0,
            sec_ofi_l1: 0.0,
            sec_ofi_l2_5: 0.0,
            sec_ofi_l6_20: 0.0,
            sec_l1_bid_add: 0.0,
            sec_l1_ask_add: 0.0,
            sec_buy_usd: 0.0,
            sec_sell_usd: 0.0,
            sec_buy_cnt: 0.0,
            sec_sell_cnt: 0.0,
            sec_large_signed: 0.0,
            sec_sweep_signed: 0.0,
            sec_lead_buy: 0.0,
            sec_lead_sell: 0.0,
            lead_last_px: 0.0,
            ewma_trade_usd: 100.0,
            prev_trade_sign: 0.0,
            ewma_sign_ac: 0.0,
            burst_side: true,
            burst_last_ms: 0,
            burst_min_p: 0.0,
            burst_max_p: 0.0,
            burst_usd: 0.0,
            ew_ofi_l1_5s: 0.0,
            ew_ofi_l1_30s: 0.0,
            ew_ofi_l2_5_10s: 0.0,
            ew_ofi_l6_20_30s: 0.0,
            ew_qdep_3s: 0.0,
            ew_refill_15s: 0.0,
            ew_vamp_5s: 0.0,
            ew_taker_5s: 0.0,
            ew_taker_30s: 0.0,
            ew_taker_60s: 0.0,
            ew_arr_10s: 0.0,
            ew_large_15s: 0.0,
            ew_sweep_10s: 0.0,
            ew_lambda_30s: 0.0,
            ew_vol_15s: 1.0,
            ew_vol_600s: 1.0,
            ew_spread_med: 1.5,
            ew_lead_flow_5s: 0.0,
            ew_flow_regime_2h: 0.0,
            mid_hist: VecDeque::with_capacity(400),
            vol_sq_15s: 0.0,
            vol_sq_15m: 1.0,
            prev_mid: 0.0,
            prev_b_l1_usd: 0.0,
            prev_a_l1_usd: 0.0,
            z_norms: (0..NUM_F).map(|_| EwmaZ::new(1800.0)).collect(),
        }
    }

    pub fn on_trade(&mut self, tr: &TradeEv) {
        let usd = tr.price * tr.qty;
        self.ewma_trade_usd = 0.995 * self.ewma_trade_usd + 0.005 * usd;
        let sgn = if tr.is_buy { 1.0 } else { -1.0 };
        if self.prev_trade_sign != 0.0 {
            self.ewma_sign_ac = 0.96 * self.ewma_sign_ac + 0.04 * (sgn * self.prev_trade_sign * sgn);
        }
        self.prev_trade_sign = sgn;
        if tr.is_buy {
            self.sec_buy_usd += usd;
            self.sec_buy_cnt += 1.0;
        } else {
            self.sec_sell_usd += usd;
            self.sec_sell_cnt += 1.0;
        }
        if usd >= 2.5 * self.ewma_trade_usd {
            self.sec_large_signed += sgn * usd;
        }
        if tr.is_buy == self.burst_side && tr.ts_ms.saturating_sub(self.burst_last_ms) <= 250 {
            self.burst_usd += usd;
            self.burst_min_p = self.burst_min_p.min(tr.price);
            self.burst_max_p = self.burst_max_p.max(tr.price);
        } else {
            if self.burst_max_p - self.burst_min_p >= 1.5 * self.tick {
                self.sec_sweep_signed += if self.burst_side { self.burst_usd } else { -self.burst_usd };
            }
            self.burst_side = tr.is_buy;
            self.burst_min_p = tr.price;
            self.burst_max_p = tr.price;
            self.burst_usd = usd;
        }
        self.burst_last_ms = tr.ts_ms;
    }

    pub fn on_lead_trade(&mut self, lt: &TradeEv) {
        self.lead_last_px = lt.price;
        let usd = lt.price * lt.qty;
        if lt.is_buy { self.sec_lead_buy += usd; } else { self.sec_lead_sell += usd; }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_book(
        &mut self,
        ts_ms: u64,
        bt: i64,
        bq: f64,
        at: i64,
        aq: f64,
        bids: &BTreeMap<i64, f64>,
        asks: &BTreeMap<i64, f64>,
    ) -> Option<Frame2s> {
        let mid = 0.5 * (bt + at) as f64 * self.tick;
        if let Some((pbt, pbq, pat, paq)) = self.prev_l1 {
            let db = if bt > pbt { bq } else if bt == pbt { bq - pbq } else { -pbq };
            let da = if at < pat { aq } else if at == pat { aq - paq } else { -paq };
            self.sec_ofi_l1 += (db - da) * mid;
            if bt == pbt && bq > pbq { self.sec_l1_bid_add += (bq - pbq) * mid; }
            if at == pat && aq > paq { self.sec_l1_ask_add += (aq - paq) * mid; }
        }
        self.prev_l1 = Some((bt, bq, at, aq));

        let cur_sec = ts_ms / 1000;
        let f_sec = *self.first_sec.get_or_insert(cur_sec);
        if cur_sec <= self.last_sec {
            return None;
        }
        self.last_sec = cur_sec;

        let (mut b_l1_u, mut b_2_5_u, mut b_6_20_u) = (0.0, 0.0, 0.0);
        for (rank, (&pt, &q)) in bids.iter().rev().take(20).enumerate() {
            let u = pt as f64 * self.tick * q;
            if rank == 0 { b_l1_u = u; } else if rank < 5 { b_2_5_u += u; } else { b_6_20_u += u; }
        }
        let (mut a_l1_u, mut a_2_5_u, mut a_6_20_u) = (0.0, 0.0, 0.0);
        for (rank, (&pt, &q)) in asks.iter().take(20).enumerate() {
            let u = pt as f64 * self.tick * q;
            if rank == 0 { a_l1_u = u; } else if rank < 5 { a_2_5_u += u; } else { a_6_20_u += u; }
        }
        if self.prev_b2_5_usd > 0.0 {
            self.sec_ofi_l2_5 = (b_2_5_u - self.prev_b2_5_usd) - (a_2_5_u - self.prev_a2_5_usd);
            self.sec_ofi_l6_20 = (b_6_20_u - self.prev_b6_20_usd) - (a_6_20_u - self.prev_a6_20_usd);
        }
        self.prev_b2_5_usd = b_2_5_u;
        self.prev_a2_5_usd = a_2_5_u;
        self.prev_b6_20_usd = b_6_20_u;
        self.prev_a6_20_usd = a_6_20_u;

        let q_dep = if self.prev_b_l1_usd > 0.0 && self.prev_a_l1_usd > 0.0 {
            ((self.prev_a_l1_usd - a_l1_u) / (self.prev_a_l1_usd + 100.0))
                - ((self.prev_b_l1_usd - b_l1_u) / (self.prev_b_l1_usd + 100.0))
        } else { 0.0 };
        self.prev_b_l1_usd = b_l1_u;
        self.prev_a_l1_usd = a_l1_u;

        let bid_iceberg = (self.sec_l1_bid_add + self.sec_sell_usd).min(self.sec_l1_bid_add * 1.5);
        let ask_iceberg = (self.sec_l1_ask_add + self.sec_buy_usd).min(self.sec_l1_ask_add * 1.5);
        let refill_asym = (bid_iceberg - ask_iceberg) / (bid_iceberg + ask_iceberg + 200.0);

        let b_near_ratio = (b_l1_u + b_2_5_u) / (b_l1_u + b_2_5_u + b_6_20_u + 1.0);
        let a_near_ratio = (a_l1_u + a_2_5_u) / (a_l1_u + a_2_5_u + a_6_20_u + 1.0);
        let convexity_imb = b_near_ratio - a_near_ratio;

        let spread_bps = ((at - bt) as f64 * self.tick / mid) * 10_000.0;
        let vamp = ((bt as f64 * aq + at as f64 * bq) / (bq + aq).max(1e-9)) * self.tick;
        let vamp_bps = ((vamp - mid) / mid) * 10_000.0;

        let r1_bps = if self.prev_mid > 0.0 { (mid / self.prev_mid - 1.0) * 10_000.0 } else { 0.0 };
        self.prev_mid = mid;
        self.vol_sq_15s = 0.87 * self.vol_sq_15s + 0.13 * (r1_bps * r1_bps);
        self.vol_sq_15m = 0.9978 * self.vol_sq_15m + 0.0022 * (r1_bps * r1_bps);
        let vol_1m = (self.vol_sq_15m.max(0.01).sqrt() * 60.0_f64.sqrt()).clamp(4.0, 80.0);
        let vol_15s = (self.vol_sq_15s.max(0.002).sqrt() * 15.0_f64.sqrt()).max(1.0);

        let norm_ofi_l1 = self.sec_ofi_l1 / (b_l1_u + a_l1_u + 500.0).max(500.0);
        let norm_ofi_2_5 = self.sec_ofi_l2_5 / (b_2_5_u + a_2_5_u + 1000.0);
        let norm_ofi_6_20 = self.sec_ofi_l6_20 / (b_6_20_u + a_6_20_u + 2000.0);

        self.ew_ofi_l1_5s = 0.72 * self.ew_ofi_l1_5s + 0.28 * norm_ofi_l1;
        self.ew_ofi_l1_30s = 0.94 * self.ew_ofi_l1_30s + 0.06 * norm_ofi_l1;
        self.ew_ofi_l2_5_10s = 0.85 * self.ew_ofi_l2_5_10s + 0.15 * norm_ofi_2_5;
        self.ew_ofi_l6_20_30s = 0.94 * self.ew_ofi_l6_20_30s + 0.06 * norm_ofi_6_20;
        self.ew_qdep_3s = 0.55 * self.ew_qdep_3s + 0.45 * q_dep;
        self.ew_refill_15s = 0.88 * self.ew_refill_15s + 0.12 * refill_asym;
        let prev_ew_vamp = self.ew_vamp_5s;
        self.ew_vamp_5s = 0.72 * self.ew_vamp_5s + 0.28 * vamp_bps;
        let vamp_accel = self.ew_vamp_5s - prev_ew_vamp;

        let tot_tr = self.sec_buy_usd + self.sec_sell_usd;
        let taker_imb = (self.sec_buy_usd - self.sec_sell_usd) / (tot_tr + 200.0);
        self.ew_taker_5s = 0.72 * self.ew_taker_5s + 0.28 * taker_imb;
        self.ew_taker_30s = 0.94 * self.ew_taker_30s + 0.06 * taker_imb;
        self.ew_taker_60s = 0.97 * self.ew_taker_60s + 0.03 * taker_imb;
        let arr_imb = (self.sec_buy_cnt - self.sec_sell_cnt) / (self.sec_buy_cnt + self.sec_sell_cnt + 2.0);
        self.ew_arr_10s = 0.85 * self.ew_arr_10s + 0.15 * arr_imb;
        self.ew_large_15s = 0.88 * self.ew_large_15s + 0.12 * (self.sec_large_signed / (tot_tr + 500.0));
        self.ew_sweep_10s = 0.85 * self.ew_sweep_10s + 0.15 * (self.sec_sweep_signed / (tot_tr + 500.0));
        let signed_flow = self.sec_buy_usd - self.sec_sell_usd;
        let lambda_inst = if signed_flow.abs() > 100.0 {
            (r1_bps / (signed_flow / 10_000.0)).clamp(-20.0, 20.0) * signed_flow.signum()
        } else { 0.0 };
        self.ew_lambda_30s = 0.94 * self.ew_lambda_30s + 0.06 * lambda_inst;
        self.ew_vol_15s = 0.88 * self.ew_vol_15s + 0.12 * tot_tr;
        self.ew_vol_600s = 0.9967 * self.ew_vol_600s + 0.0033 * tot_tr;
        self.ew_spread_med = 0.995 * self.ew_spread_med + 0.005 * spread_bps;
        let ld_tot = self.sec_lead_buy + self.sec_lead_sell;
        self.ew_lead_flow_5s = 0.72 * self.ew_lead_flow_5s + 0.28 * ((self.sec_lead_buy - self.sec_lead_sell) / (ld_tot + 500.0));

        self.mid_hist.push_back((cur_sec, mid, self.lead_last_px));
        while self.mid_hist.len() > 320 { self.mid_hist.pop_front(); }
        let lookup_hist = |ago_s: u64| -> (f64, f64) {
            let target = cur_sec.saturating_sub(ago_s);
            for &(s, m, lp) in self.mid_hist.iter().rev() {
                if s <= target { return (m, lp); }
            }
            self.mid_hist.front().map(|x| (x.1, x.2)).unwrap_or((mid, self.lead_last_px))
        };
        let (m5, _) = lookup_hist(5);
        let (m15, lp15) = lookup_hist(15);
        let (m60, _) = lookup_hist(60);
        let (m300, _) = lookup_hist(300);

        let ret5 = (mid / m5 - 1.0) * 10_000.0;
        let ret15 = (mid / m15 - 1.0) * 10_000.0;
        let ret60 = (mid / m60 - 1.0) * 10_000.0;
        let ret300 = (mid / m300 - 1.0) * 10_000.0;

        let (mut hi5, mut lo5) = (mid, mid);
        for &(_, m, _) in &self.mid_hist {
            if m > hi5 { hi5 = m; }
            if m < lo5 { lo5 = m; }
        }
        let ch_pos = if hi5 > lo5 { 2.0 * (mid - lo5) / (hi5 - lo5) - 1.0 } else { 0.0 };

        let lead_ret15 = if lp15 > 0.0 && self.lead_last_px > 0.0 {
            (self.lead_last_px / lp15 - 1.0) * 10_000.0
        } else { 0.0 };
        let cross_gap = if lead_ret15.abs() >= 2.0 { self.lead_beta * lead_ret15 - ret15 } else { 0.0 };

        if self.ew_ofi_l1_30s.abs() > 0.05 {
            let align = (self.ew_ofi_l1_30s.signum() * ret15 / vol_1m).clamp(-2.0, 2.0);
            self.ew_flow_regime_2h = 0.9998 * self.ew_flow_regime_2h + 0.0002 * align;
        }

        self.oi_cur.advance_to(ts_ms);
        self.prem_cur.advance_to(ts_ms);
        self.fund_cur.advance_to(ts_ms);
        let oi_now = self.oi_cur.current(ts_ms).unwrap_or(0.0);
        let oi_prev5 = self.oi_cur.lag(1, ts_ms).unwrap_or(oi_now);
        let oi_prev30 = self.oi_cur.lag(6, ts_ms).unwrap_or(oi_now);
        let oi_d5 = if oi_prev5 > 0.0 { ((oi_now - oi_prev5) / oi_prev5 * 10_000.0).clamp(-300.0, 300.0) } else { 0.0 };
        let oi_d30 = if oi_prev30 > 0.0 { ((oi_now - oi_prev30) / oi_prev30 * 10_000.0).clamp(-800.0, 800.0) } else { 0.0 };
        let oi_signed_flow = if ret300.abs() > 2.0 { ret300.signum() * oi_d5 } else { 0.0 };
        let prem_now = self.prem_cur.current(ts_ms).unwrap_or(0.0);
        let prem_prev5 = self.prem_cur.lag(5, ts_ms).unwrap_or(prem_now);
        let prem_d5 = (prem_now - prem_prev5).clamp(-50.0, 50.0);
        let fund_bps = self.fund_cur.current(ts_ms).unwrap_or(0.0);

        let tod = (cur_sec % 86_400) as f64;
        let sess_sin = (2.0 * std::f64::consts::PI * tod / 86_400.0).sin();
        let fund_phase_sin = (2.0 * std::f64::consts::PI * (tod % 28_800.0) / 28_800.0).sin();

        let raw: [f64; NUM_F] = [
            self.ew_ofi_l1_5s,
            self.ew_ofi_l1_30s,
            self.ew_ofi_l2_5_10s,
            self.ew_ofi_l6_20_30s,
            self.ew_ofi_l1_5s - self.ew_ofi_l6_20_30s,
            self.ew_ofi_l1_5s - self.ew_ofi_l1_30s,
            self.ew_qdep_3s,
            self.ew_refill_15s,
            convexity_imb,
            vamp_accel,
            self.ew_taker_5s,
            self.ew_taker_30s,
            self.ew_taker_5s - self.ew_taker_60s,
            self.ew_arr_10s,
            self.ew_large_15s,
            self.ew_sweep_10s,
            self.ewma_sign_ac,
            self.ew_lambda_30s,
            oi_d5,
            oi_signed_flow,
            oi_d30,
            prem_now,
            prem_d5,
            fund_bps,
            (ret5 / vol_1m).clamp(-5.0, 5.0),
            (ret15 / vol_1m).clamp(-5.0, 5.0),
            (ret60 / vol_1m).clamp(-5.0, 5.0),
            ch_pos,
            (vol_15s / vol_1m).ln().clamp(-3.0, 3.0),
            (spread_bps / self.ew_spread_med.max(0.2)).ln().clamp(-2.0, 3.0),
            (cross_gap / vol_1m).clamp(-5.0, 5.0),
            self.ew_lead_flow_5s,
            ((self.ew_vol_15s + 50.0) / (self.ew_vol_600s + 50.0)).ln().clamp(-3.0, 4.0),
            sess_sin,
            fund_phase_sin,
            self.ew_flow_regime_2h,
        ];

        let mut z = [0.0f32; NUM_F];
        for c in 0..NUM_F {
            z[c] = if c == 27 || c == 33 || c == 34 {
                raw[c] as f32
            } else {
                self.z_norms[c].update(raw[c]) as f32
            };
        }

        // Reset 1s accumulators
        self.sec_ofi_l1 = 0.0;
        self.sec_ofi_l2_5 = 0.0;
        self.sec_ofi_l6_20 = 0.0;
        self.sec_l1_bid_add = 0.0;
        self.sec_l1_ask_add = 0.0;
        self.sec_buy_usd = 0.0;
        self.sec_sell_usd = 0.0;
        self.sec_buy_cnt = 0.0;
        self.sec_sell_cnt = 0.0;
        self.sec_large_signed = 0.0;
        self.sec_sweep_signed = 0.0;
        self.sec_lead_buy = 0.0;
        self.sec_lead_sell = 0.0;

        let rel_sec = cur_sec - f_sec;
        if rel_sec.is_multiple_of(STRIDE_SECS as u64) {
            Some(Frame2s { rel_sec, mid, vol_1m, spread_bps, z })
        } else {
            None
        }
    }
}

// ============================================================================
// 4. Automated 7-Gate Promotion Verdict & Immutable Ledger Entry
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateCheck {
    pub id: u8,
    pub name: String,
    pub passed: bool,
    pub observed: String,
    pub threshold: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SevenGateVerdict {
    pub decision: String, // "PROMOTE" or "REJECT"
    pub passed_count: usize,
    pub total_gates: usize,
    pub checks: Vec<GateCheck>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub timestamp_utc: String,
    pub experiment_id: String,
    pub track: String,
    pub model_name: String,
    pub model_sha256: String,
    pub arch: String,
    pub ensemble_size: usize,
    pub holdout_days: Vec<String>,
    pub primary_arm: String,
    pub net_pnl_12ms_usd: f64,
    pub net_bps_12ms: f64,
    pub net_pnl_25ms_usd: f64,
    pub net_pnl_50ms_usd: f64,
    pub taker_only_net_usd: f64,
    pub taker_only_gross_bps: f64,
    pub trades_12ms: u64,
    pub win_rate_pct: f64,
    pub maker_ratio_pct: f64,
    pub avg_hold_secs: f64,
    pub pos_symbols: String,
    pub pos_days: String,
    pub worst_symbol_usd: f64,
    pub ex_best_symbol_usd: f64,
    pub verdict: SevenGateVerdict,
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_seven_gates(
    cfg: &GateThresholds,
    n_holdout_days: usize,
    pos_days: usize,
    net_12ms: f64,
    net_50ms: f64,
    pos_syms: usize,
    tot_syms: usize,
    ex_best_sym_net: f64,
    taker_gross_bps: f64,
    taker_net_bps: f64,
    worst_sym_net: f64,
) -> SevenGateVerdict {
    let g1 = n_holdout_days >= cfg.min_holdout_days && net_12ms > cfg.min_net_pnl_usd;
    let sym_ratio = if tot_syms > 0 { pos_syms as f64 / tot_syms as f64 } else { 0.0 };
    let g2 = sym_ratio >= cfg.min_pos_symbol_ratio
        && (!cfg.require_positive_ex_best_symbol || ex_best_sym_net > 0.0);
    let decay_pct = if net_12ms > 1e-6 {
        ((net_12ms - net_50ms) / net_12ms * 100.0).max(0.0)
    } else {
        100.0
    };
    let g3 = net_50ms > 0.0 && decay_pct < cfg.max_latency_decay_pct;
    let g4 = taker_gross_bps >= cfg.min_taker_gross_bps && taker_net_bps >= cfg.min_taker_net_bps;
    let g5 = worst_sym_net >= -cfg.max_worst_symbol_loss_usd;
    let day_ratio = if n_holdout_days > 0 { pos_days as f64 / n_holdout_days as f64 } else { 0.0 };
    let g6 = day_ratio >= cfg.min_pos_day_ratio;

    let checks = vec![
        GateCheck {
            id: 1,
            name: "Multi-Day Holdout Net Edge".into(),
            passed: g1,
            observed: format!("days={n_holdout_days}, net=${net_12ms:+.3}"),
            threshold: format!("days>={}, net>${:.2}", cfg.min_holdout_days, cfg.min_net_pnl_usd),
        },
        GateCheck {
            id: 2,
            name: "Cross-Symbol Breadth & Ex-Best".into(),
            passed: g2,
            observed: format!("{pos_syms}/{tot_syms} ({:.0}%), ex_best=${ex_best_sym_net:+.3}", sym_ratio * 100.0),
            threshold: format!(">={:.0}% pos & ex_best>$0", cfg.min_pos_symbol_ratio * 100.0),
        },
        GateCheck {
            id: 3,
            name: "Latency Robustness (12ms -> 50ms)".into(),
            passed: g3,
            observed: format!("12ms=${net_12ms:+.3}, 50ms=${net_50ms:+.3} (decay={decay_pct:.1}%)"),
            threshold: format!("50ms>$0 & decay<{:.0}%", cfg.max_latency_decay_pct),
        },
        GateCheck {
            id: 4,
            name: "Anti-Queue-Illusion (100% Taker)".into(),
            passed: g4,
            observed: format!("taker_gross={taker_gross_bps:+.2}bps, taker_net={taker_net_bps:+.2}bps"),
            threshold: format!("gross>={:+.1}bps, net>={:+.1}bps", cfg.min_taker_gross_bps, cfg.min_taker_net_bps),
        },
        GateCheck {
            id: 5,
            name: "Tail Risk / Worst-Symbol Cap".into(),
            passed: g5,
            observed: format!("worst_sym=${worst_sym_net:+.3}"),
            threshold: format!(">= -${:.2}", cfg.max_worst_symbol_loss_usd),
        },
        GateCheck {
            id: 6,
            name: "Multi-Day Regime Consistency".into(),
            passed: g6,
            observed: format!("{pos_days}/{n_holdout_days} days pos ({:.0}%)", day_ratio * 100.0),
            threshold: format!(">={:.0}% pos days", cfg.min_pos_day_ratio * 100.0),
        },
    ];
    let passed_count = checks.iter().filter(|c| c.passed).count();
    let total_gates = checks.len();
    SevenGateVerdict {
        decision: if passed_count == total_gates { "PROMOTE".into() } else { "REJECT".into() },
        passed_count,
        total_gates,
        checks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn causal_oi_cursor_blocks_future_bars_until_close() {
        // 5m bar starting at t=1_000_000ms must NOT be visible until 1_300_000ms!
        let mut cur = CausalSeriesCursor::new(&[[1_000_000.0, 42.0], [1_300_000.0, 55.0]], 300_000);
        cur.advance_to(1_299_999);
        assert_eq!(cur.current(1_299_999), None);
        cur.advance_to(1_300_000);
        assert_eq!(cur.current(1_300_000), Some(42.0));
        cur.advance_to(1_599_999);
        assert_eq!(cur.current(1_599_999), Some(42.0));
        cur.advance_to(1_600_000);
        assert_eq!(cur.current(1_600_000), Some(55.0));
        assert_eq!(cur.lag(1, 1_600_000), Some(42.0));
    }

    #[test]
    fn seven_gate_rejects_single_symbol_outlier_or_latency_collapse() {
        let cfg = GateThresholds::default();
        let v_pass = evaluate_seven_gates(&cfg, 5, 4, 4.5, 4.3, 5, 6, 2.1, 6.2, 1.5, -0.8);
        assert_eq!(v_pass.decision, "PROMOTE");
        assert_eq!(v_pass.passed_count, 6);

        // Fails ex-best-symbol check (one lucky symbol carried everything)
        let v_outlier = evaluate_seven_gates(&cfg, 5, 4, 4.5, 4.3, 4, 6, -0.2, 6.2, 1.5, -0.8);
        assert_eq!(v_outlier.decision, "REJECT");

        // Fails latency robustness (50ms loses >15%)
        let v_lat = evaluate_seven_gates(&cfg, 5, 4, 4.5, 3.0, 5, 6, 2.1, 6.2, 1.5, -0.8);
        assert_eq!(v_lat.decision, "REJECT");
    }

    #[test]
    fn v35_liquidation_sign_alignment_and_constructive_resonance() {
        // Long liquidation on BOTH venues must produce negative Market Execution Impact Sign
        assert_eq!(v35::bybit_liq_impact_sign(Some("Buy")), -1.0);
        assert_eq!(v35::binance_liq_impact_sign(Some("SELL")), -1.0);
        // Short squeeze liquidation on BOTH venues must produce positive Market Execution Impact Sign
        assert_eq!(v35::bybit_liq_impact_sign(Some("Sell")), 1.0);
        assert_eq!(v35::binance_liq_impact_sign(Some("BUY")), 1.0);

        // Simultaneous long liquidations on Bybit + Binance must constructively boost F45 (1.5x)
        let mut st_both = v35::LiveExtraState::new();
        st_both.on_bybit_liq(10_000, v35::bybit_liq_impact_sign(Some("Buy")) * 10_000.0);
        st_both.on_binance_liq(10_500, v35::binance_liq_impact_sign(Some("SELL")) * 10_000.0);
        let r_both = st_both.raw_10f(11_000, 100.0, 50_000.0);

        let mut st_single = v35::LiveExtraState::new();
        st_single.on_bybit_liq(10_000, v35::bybit_liq_impact_sign(Some("Buy")) * 20_000.0);
        let r_single = st_single.raw_10f(11_000, 100.0, 50_000.0);

        // Same total $20k sell liquidation, but dual-venue resonance is 1.5x stronger!
        assert!(r_both[3] < 0.0 && r_both[8] < 0.0 && r_both[9] < 0.0);
        assert!((r_both[9] / r_single[9] - 1.5).abs() < 1e-9);
    }

    #[test]
    fn siamese_46f_gru_and_tcn_exact_antisymmetry() {
        use serde_json::json;

        let f46 = v35::NUM_F46;
        let h = 4usize;
        let hh = 3usize;
        let mk_mat = |rows: usize, cols: usize, seed: f64| -> Value {
            let mut out = Vec::with_capacity(rows);
            for r in 0..rows {
                let mut row = Vec::with_capacity(cols);
                for c in 0..cols {
                    row.push(json!((((r * 31 + c * 17) as f64 + seed).sin()) * 0.2));
                }
                out.push(Value::Array(row));
            }
            Value::Array(out)
        };
        let mk_vec = |n: usize, seed: f64| -> Value {
            Value::Array((0..n).map(|i| json!(((i as f64 + seed).cos()) * 0.1)).collect())
        };

        let mut w_gru = HashMap::new();
        w_gru.insert("gru.weight_ih_l0".into(), mk_mat(3 * h, f46, 1.0));
        w_gru.insert("gru.weight_hh_l0".into(), mk_mat(3 * h, h, 2.0));
        w_gru.insert("gru.bias_ih_l0".into(), mk_vec(3 * h, 3.0));
        w_gru.insert("gru.bias_hh_l0".into(), mk_vec(3 * h, 4.0));
        w_gru.insert("fc1.weight".into(), mk_mat(hh, h + f46, 5.0));
        w_gru.insert("fc1.bias".into(), mk_vec(hh, 6.0));
        w_gru.insert("fc2.weight".into(), mk_mat(3, hh, 7.0));
        w_gru.insert("fc2.bias".into(), mk_vec(3, 8.0));

        let bundle = ModelBundle {
            name: "test_46f_gru".into(),
            arch: "gru32".into(),
            feature_dim: Some(f46),
            active_cols: (0..f46).collect(),
            unsigned_cols: Vec::new(),
            target_col: 3,
            cal: CalCfg {
                u_thresh: 0.5,
                prob_edge: 0.1,
                prob_floor: 0.2,
                bps_hurdle: 15.0,
                pred_bps_mult: 3.0,
                min_vol_1m_bps: 0.0,
                max_spread_bps: 0.0,
                min_vol_burst_z: 0.0,
            },
            exit_cal: None,
            entry_weights: None,
            ensemble_members: vec![w_gru],
            exit_weights: None,
        };
        let model = EnsembleEntryModel::from_bundle(&bundle);

        let mut seq = [[0.0f32; v35::NUM_F46]; SEQ_LEN];
        let mut seq_flip = [[0.0f32; v35::NUM_F46]; SEQ_LEN];
        for t in 0..SEQ_LEN {
            for c in 0..f46 {
                let v = (((t * 13 + c * 7) as f32) * 0.17).sin();
                seq[t][c] = v;
                seq_flip[t][c] = if v35::UNSIGNED_MASK_46[c] { v } else { -v };
            }
        }
        assert!(v35::UNSIGNED_MASK_46[36], "F36_RT_OI_Delta_10s must be unsigned");
        assert!(!v35::UNSIGNED_MASK_46[39], "F39_Bybit_Liq_Imb_15s must be signed");

        let (u1, pl1, ps1) = model.forward46(&seq);
        let (u2, pl2, ps2) = model.forward46(&seq_flip);
        assert!((u1 + u2).abs() < 1e-5, "u antisymmetry failed: {u1} vs {u2}");
        assert!((pl1 - ps2).abs() < 1e-5, "pl/ps swap failed: {pl1} vs {ps2}");
        assert!((ps1 - pl2).abs() < 1e-5, "ps/pl swap failed: {ps1} vs {pl2}");
    }

    #[test]
    fn v32_triple_barrier_300s_path_awareness() {
        let mut mids = vec![100.0; 160];
        let rel_secs: Vec<u64> = (0..160).map(|i| i as u64 * 2).collect();
        // Path 1: clean rally to +35bp (vol=15bp -> tp=33bp, sl=27bp) => long hit, short miss
        for (i, m) in mids.iter_mut().enumerate().skip(1) {
            *m = 100.0 * (1.0 + (i as f64) * 0.0001); // reaches +40bp by step 40
        }
        let (tl, ts, ok) = v32::compute_triple_barrier_300s(&mids, &rel_secs, 0, 15.0);
        assert!(ok && tl && !ts, "clean rally failed: tl={tl} ts={ts} ok={ok}");

        // Path 2: dips -30bp first (hits SL=-27bp!), then rallies +50bp => long MUST BE FALSE!
        let mut whip = vec![100.0; 160];
        whip[10] = 99.70; // -30bp
        whip[50] = 100.50; // +50bp
        let (tl2, _ts2, ok2) = v32::compute_triple_barrier_300s(&whip, &rel_secs, 0, 15.0);
        assert!(ok2 && !tl2, "whipsaw stop-out must invalidate long hit!");
    }

    #[test]
    fn ms_convgru_44f_exact_antisymmetry_and_signed_f36() {
        use serde_json::json;

        let f44 = v32::NUM_F44;
        let cc = 4usize;
        let h = 6usize;
        let hh = 4usize;
        let mk_ten3 = |d0: usize, d1: usize, d2: usize, seed: f64| -> Value {
            Value::Array(
                (0..d0)
                    .map(|i| {
                        Value::Array(
                            (0..d1)
                                .map(|j| {
                                    Value::Array(
                                        (0..d2)
                                            .map(|k| json!((((i * 29 + j * 13 + k * 7) as f64 + seed).sin()) * 0.15))
                                            .collect(),
                                    )
                                })
                                .collect(),
                        )
                    })
                    .collect(),
            )
        };
        let mk_mat = |rows: usize, cols: usize, seed: f64| -> Value {
            Value::Array(
                (0..rows)
                    .map(|r| {
                        Value::Array(
                            (0..cols)
                                .map(|c| json!((((r * 31 + c * 17) as f64 + seed).sin()) * 0.15))
                                .collect(),
                        )
                    })
                    .collect(),
            )
        };
        let mk_vec = |n: usize, seed: f64| -> Value {
            Value::Array((0..n).map(|i| json!(((i as f64 + seed).cos()) * 0.1)).collect())
        };

        let mut w = HashMap::new();
        w.insert("conv_k3.weight".into(), mk_ten3(cc, f44, 3, 1.0));
        w.insert("conv_k3.bias".into(), mk_vec(cc, 2.0));
        w.insert("conv_k7.weight".into(), mk_ten3(cc, f44, 7, 3.0));
        w.insert("conv_k7.bias".into(), mk_vec(cc, 4.0));
        w.insert("gru.weight_ih_l0".into(), mk_mat(3 * h, 2 * cc, 5.0));
        w.insert("gru.weight_hh_l0".into(), mk_mat(3 * h, h, 6.0));
        w.insert("gru.bias_ih_l0".into(), mk_vec(3 * h, 7.0));
        w.insert("gru.bias_hh_l0".into(), mk_vec(3 * h, 8.0));
        w.insert("attn.weight".into(), mk_mat(1, h, 9.0));
        w.insert("attn.bias".into(), mk_vec(1, 10.0));
        w.insert("fc1.weight".into(), mk_mat(hh, 2 * h + f44, 11.0));
        w.insert("fc1.bias".into(), mk_vec(hh, 12.0));
        w.insert("fc2.weight".into(), mk_mat(3, hh, 13.0));
        w.insert("fc2.bias".into(), mk_vec(3, 14.0));

        let bundle = ModelBundle {
            name: "test_44f_ms_convgru".into(),
            arch: "ms_convgru".into(),
            feature_dim: Some(f44),
            active_cols: (0..f44).collect(),
            unsigned_cols: Vec::new(),
            target_col: 3,
            cal: CalCfg {
                u_thresh: 0.5,
                prob_edge: 0.1,
                prob_floor: 0.25,
                bps_hurdle: 20.0,
                pred_bps_mult: 3.0,
                min_vol_1m_bps: 18.0,
                max_spread_bps: 2.5,
                min_vol_burst_z: 0.35,
            },
            exit_cal: None,
            entry_weights: None,
            ensemble_members: vec![w],
            exit_weights: None,
        };
        let model = EnsembleEntryModel::from_bundle(&bundle);
        assert!(!v32::UNSIGNED_MASK_44[36], "F36 in v3.2 must be signed!");

        let mut seq = [[0.0f32; v32::NUM_F44]; SEQ_LEN];
        let mut seq_flip = [[0.0f32; v32::NUM_F44]; SEQ_LEN];
        for t in 0..SEQ_LEN {
            for c in 0..f44 {
                let v = (((t * 11 + c * 5) as f32) * 0.19).sin();
                seq[t][c] = v;
                seq_flip[t][c] = if v32::UNSIGNED_MASK_44[c] { v } else { -v };
            }
        }
        let (u1, pl1, ps1) = model.forward44(&seq);
        let (u2, pl2, ps2) = model.forward44(&seq_flip);
        assert!((u1 + u2).abs() < 1e-5, "MS-ConvGRU u fail: {u1} vs {u2}");
        assert!((pl1 - ps2).abs() < 1e-5, "MS-ConvGRU pl/ps fail: {pl1} vs {ps2}");
        assert!((ps1 - pl2).abs() < 1e-5, "MS-ConvGRU ps/pl fail: {ps1} vs {pl2}");
    }
}
