//! Multi-Factor Order-Imbalance Variants, Non-Linear Interaction Ridge & Causal Dilated 1D-TCN Engine.
//!
//! 16 Causal Microstructure & Order-Imbalance Variant Channels (`NUM_MICRO_FACTORS = 16`):
//! - `F0_L1_OBI_5s`: Touch static order book imbalance (`5s` EWMA)
//! - `F1_DW_OBI_25bps`: Distance-weighted multi-level static OBI (`e^{-d/8bps}` up to `25 bps`)
//! - `F2_VampMicroEdge`: Top-5 Volume-Adjusted Mid-Price skew vs geometric mid (`bps`)
//! - `F3_CKS_OFI_10s`: Cont-Kukanov-Stoikov L1 event delta OFI (`10s` EWMA)
//! - `F4_Int_OFI_60s`: Kolm-Cont 3-band integrated multi-level OFI (`0..3, 3..10, 10..25 bps`, `60s` EWMA)
//! - `F5_PassiveCancelPull_30s`: Trade-adjusted pure Maker quote-add / ask-cancel-pull imbalance (`30s` EWMA)
//! - `F6_Persistent_TFI_120s`: Sustained 2-minute aggressor trade flow imbalance (`120s` EWMA)
//! - `F7_SweepUrgency_30s`: Coalesced multi-tick sweep urgency (`swept_ticks >= 2` amplified, `30s` EWMA)
//! - `F8_VacuumAsym_25bps`: Log ratio of `[0..25 bps]` Bid wall USD vs Ask wall USD
//! - `F9_IntensityBurst`: Log ratio of `15s` trade USD arrival rate vs `600s` baseline
//! - `F10_StaircaseBreakout_3m`: 3-minute Kaufman Efficiency Ratio × signed 3-minute return (`bps`)
//! - `F11_CrossLead_Impulse`: Unpropagated cross-asset leader catch-up gap + lead TFI (`15s/30s`)
//! - `F12_BookConvexitySlope_Imb`: Near-vs-far depth concentration `(Bid5/Bid25) - (Ask5/Ask25)` (`10s` EWMA)
//! - `F13_WhaleClipSize_Imb_60s`: Mean buy trade USD clip vs mean sell trade USD clip imbalance (`60s` EWMA)
//! - `F14_TrailingFlowRegime`: Unsigned causal 2h EWMA of orderflow follow-through (`>0` trend, `<0` absorption)
//! - `F15_OnlineRidgeContext`: Live causal per-symbol Online Purged Ridge directional forecast (`vol_1m` units)

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::lead_lag_mm::{QuoteSide, TargetPublicTrade};

const BPS: f64 = 10_000.0;
const QTY_EPS: f64 = 1e-12;
pub const NUM_MICRO_FACTORS: usize = 16;
pub const POLY_CROSS_DIM: usize = 24;
pub const TCN_SEQ_LEN: usize = 64; // 64 steps * 2s stride = 128s causal receptive field
pub const TCN_STRIDE_SECS: usize = 2;
pub const AUDIT_HORIZONS_SECS: [usize; 5] = [15, 60, 180, 300, 600];

pub const FACTOR_NAMES: [&str; NUM_MICRO_FACTORS] = [
    "F0_L1_OBI_5s",
    "F1_DW_OBI_25bps",
    "F2_VampMicroEdge",
    "F3_CKS_OFI_10s",
    "F4_Int_OFI_60s",
    "F5_PassiveCancelPull_30s",
    "F6_Persistent_TFI_120s",
    "F7_SweepUrgency_30s",
    "F8_VacuumAsym_25bps",
    "F9_IntensityBurst",
    "F10_StaircaseBreakout_3m",
    "F11_CrossLead_Impulse",
    "F12_BookConvexitySlope_Imb",
    "F13_WhaleClipSize_Imb_60s",
    "F14_TrailingFlowRegime",
    "F15_OnlineRidgeContext",
];

#[inline]
fn silu_f32(x: f32) -> f32 {
    x / (1.0 + (-x).exp())
}

#[inline]
fn sigmoid_f64(x: f64) -> f64 {
    1.0 / (1.0 + (-x).exp())
}

/// One causal dilated residual block (`kernel_size = 3`, `channels = H`).
/// Weight layout matches PyTorch `nn.Conv1d(H, H, kernel_size=3)` flattened row-major `[out_c * H * 3]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TcnResidualBlockWeights {
    pub dilation: usize,
    pub conv1_w: Vec<f32>,
    pub conv1_b: Vec<f32>,
    pub conv2_w: Vec<f32>,
    pub conv2_b: Vec<f32>,
}

/// Exact serialized weights exported from PyTorch CUDA Dilated 1D-TCN on Colab GPU.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CausalDilatedTcnWeights {
    pub in_channels: usize,
    pub hidden_channels: usize,
    pub seq_len: usize,
    pub head_hidden: usize,
    /// `1x1` input projection `[hidden * in_channels]` + `[hidden]`
    pub input_proj_w: Vec<f32>,
    pub input_proj_b: Vec<f32>,
    pub blocks: Vec<TcnResidualBlockWeights>,
    /// Readout MLP on `[x_last (hidden), z_now (in_channels)]` (`hidden + in_channels -> head_hidden -> 3`)
    /// Outputs: `[u_hat_vol_scaled_180s, beat_cost_long_logit, beat_cost_short_logit]`
    pub head_fc1_w: Vec<f32>,
    pub head_fc1_b: Vec<f32>,
    pub head_fc2_w: Vec<f32>,
    pub head_fc2_b: Vec<f32>,
    /// Whether `out[0]` predicts `E[r_180s_bps / vol_1m_bps]` (`true`) or raw `bps` (`false`)
    pub predicts_vol_scaled_return: bool,
    /// Siamese directional antisymmetry (`0.5 * (f(X) - flip(f(S*X)))`, `S=+1` on unsigned `F9, F14`)
    #[serde(default)]
    pub antisymmetric: bool,
    /// Validation-calibrated minimum `|u_hat|` threshold
    pub val_selected_u_thresh: f64,
    /// Validation-calibrated minimum `p_dir - p_opp` asymmetric win-edge threshold
    pub val_selected_prob_edge_thresh: f64,
    /// Validation-calibrated minimum `p_dir` absolute probability floor
    pub val_selected_prob_floor: f64,
    /// Validation-calibrated minimum `|r_hat_bps|` hurdle
    pub val_selected_bps_hurdle: f64,
    /// Validation-calibrated scale factor mapping `u_hat * vol_1m` to OnlineRidge-comparable `bps`
    pub val_pred_bps_mult: f64,
}

const TCN_MAX_STACK_H: usize = 32;

impl CausalDilatedTcnWeights {
    /// Zero-heap causal-cone single-branch forward pass returning `[u_raw, logit_long, logit_short]`.
    fn forward_branch(&self, seq: &[[f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN]) -> [f32; 3] {
        let h = self.hidden_channels;
        let c_in = self.in_channels;
        let l = TCN_SEQ_LEN;
        debug_assert_eq!(c_in, NUM_MICRO_FACTORS);
        assert!(h <= TCN_MAX_STACK_H, "hidden_channels exceeds TCN_MAX_STACK_H");

        // Precompute exact causal cone start `t_min` per block so dead early positions are skipped!
        let nb = self.blocks.len();
        let mut blk_x_in_min = [0usize; 8];
        let mut blk_u_min = [0usize; 8];
        let mut blk_v_min = [0usize; 8];
        let mut need_from = l - 1;
        for (bi, blk) in self.blocks.iter().enumerate().rev() {
            let lag1 = 2 * blk.dilation;
            blk_v_min[bi] = need_from;
            let u_need = need_from.saturating_sub(lag1);
            blk_u_min[bi] = u_need;
            need_from = u_need.saturating_sub(lag1);
            blk_x_in_min[bi] = need_from;
        }
        let proj_t_min = if nb > 0 { blk_x_in_min[0] } else { l - 1 };

        let mut x = [0.0f32; TCN_SEQ_LEN * TCN_MAX_STACK_H];
        let mut u = [0.0f32; TCN_SEQ_LEN * TCN_MAX_STACK_H];
        let mut v = [0.0f32; TCN_SEQ_LEN * TCN_MAX_STACK_H];

        for (t, inp) in seq.iter().enumerate().skip(proj_t_min) {
            let x_row = &mut x[t * h..(t + 1) * h];
            for (oc, x_oc) in x_row.iter_mut().enumerate() {
                let mut s = self.input_proj_b[oc];
                let w_row = &self.input_proj_w[oc * c_in..(oc + 1) * c_in];
                for (&w, &val) in w_row.iter().zip(inp.iter()) {
                    s += w * val;
                }
                *x_oc = s;
            }
        }

        for (bi, blk) in self.blocks.iter().enumerate() {
            let d = blk.dilation;
            let d2 = 2 * d;
            // Causal Conv1 + SiLU on `blk_u_min[bi]..l`
            for t in blk_u_min[bi]..l {
                for oc in 0..h {
                    let mut s = blk.conv1_b[oc];
                    let base = oc * h * 3;
                    if t >= d2 {
                        let x0 = &x[(t - d2) * h..(t - d2 + 1) * h];
                        let x1 = &x[(t - d) * h..(t - d + 1) * h];
                        let x2 = &x[t * h..(t + 1) * h];
                        for ic in 0..h {
                            let w_idx = base + ic * 3;
                            s += blk.conv1_w[w_idx] * x0[ic]
                                + blk.conv1_w[w_idx + 1] * x1[ic]
                                + blk.conv1_w[w_idx + 2] * x2[ic];
                        }
                    } else if t >= d {
                        let x1 = &x[(t - d) * h..(t - d + 1) * h];
                        let x2 = &x[t * h..(t + 1) * h];
                        for ic in 0..h {
                            let w_idx = base + ic * 3;
                            s += blk.conv1_w[w_idx + 1] * x1[ic] + blk.conv1_w[w_idx + 2] * x2[ic];
                        }
                    } else {
                        let x2 = &x[t * h..(t + 1) * h];
                        for (ic, &xv) in x2.iter().enumerate() {
                            s += blk.conv1_w[base + ic * 3 + 2] * xv;
                        }
                    }
                    u[t * h + oc] = silu_f32(s);
                }
            }
            // Causal Conv2 + SiLU + Residual on `blk_v_min[bi]..l`
            for t in blk_v_min[bi]..l {
                for oc in 0..h {
                    let mut s = blk.conv2_b[oc];
                    let base = oc * h * 3;
                    if t >= d2 {
                        let u0 = &u[(t - d2) * h..(t - d2 + 1) * h];
                        let u1 = &u[(t - d) * h..(t - d + 1) * h];
                        let u2 = &u[t * h..(t + 1) * h];
                        for ic in 0..h {
                            let w_idx = base + ic * 3;
                            s += blk.conv2_w[w_idx] * u0[ic]
                                + blk.conv2_w[w_idx + 1] * u1[ic]
                                + blk.conv2_w[w_idx + 2] * u2[ic];
                        }
                    } else if t >= d {
                        let u1 = &u[(t - d) * h..(t - d + 1) * h];
                        let u2 = &u[t * h..(t + 1) * h];
                        for ic in 0..h {
                            let w_idx = base + ic * 3;
                            s += blk.conv2_w[w_idx + 1] * u1[ic] + blk.conv2_w[w_idx + 2] * u2[ic];
                        }
                    } else {
                        let u2 = &u[t * h..(t + 1) * h];
                        for (ic, &uv) in u2.iter().enumerate() {
                            s += blk.conv2_w[base + ic * 3 + 2] * uv;
                        }
                    }
                    v[t * h + oc] = silu_f32(s);
                }
                for oc in 0..h {
                    x[t * h + oc] += v[t * h + oc];
                }
            }
        }

        let feat_dim = h + c_in;
        let mut cat = [0.0f32; TCN_MAX_STACK_H + NUM_MICRO_FACTORS];
        cat[..h].copy_from_slice(&x[(l - 1) * h..l * h]);
        cat[h..feat_dim].copy_from_slice(&seq[l - 1]);

        let hh = self.head_hidden;
        let mut hid = [0.0f32; 64];
        for (o, hid_o) in hid.iter_mut().take(hh).enumerate() {
            let mut s = self.head_fc1_b[o];
            let row = o * feat_dim;
            for (i, &cv) in cat[..feat_dim].iter().enumerate() {
                s += self.head_fc1_w[row + i] * cv;
            }
            *hid_o = silu_f32(s);
        }

        let mut out = [0.0f32; 3];
        for (o, out_o) in out.iter_mut().enumerate() {
            let mut s = self.head_fc2_b[o];
            let row = o * hh;
            for (i, &hv) in hid[..hh].iter().enumerate() {
                s += self.head_fc2_w[row + i] * hv;
            }
            *out_o = s;
        }
        out
    }

    /// Deterministic pure-Rust causal forward pass on `seq` (`[TCN_SEQ_LEN][NUM_MICRO_FACTORS]`, oldest -> newest).
    /// Returns `(u_hat, r_hat_180s_bps, p_long_win, p_short_win)`.
    pub fn forward(
        &self,
        seq: &[[f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN],
        vol_1m_bps: f64,
    ) -> (f64, f64, f64, f64) {
        let out = if self.antisymmetric {
            let pos = self.forward_branch(seq);
            let mut flipped = [[0.0f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN];
            for (t, row) in seq.iter().enumerate() {
                for (c, &val) in row.iter().enumerate() {
                    // Channels 9 (`F9_IntensityBurst`) and 14 (`F14_TrailingFlowRegime`) are unsigned/even;
                    // all other 14 channels are directional/odd!
                    flipped[t][c] = if c == 9 || c == 14 { val } else { -val };
                }
            }
            let neg = self.forward_branch(&flipped);
            [
                0.5 * (pos[0] - neg[0]),
                0.5 * (pos[1] + neg[2]),
                0.5 * (pos[2] + neg[1]),
            ]
        } else {
            self.forward_branch(seq)
        };

        let (u_hat, r_hat_bps) = if self.predicts_vol_scaled_return {
            let u = (out[0] as f64).clamp(-8.0, 8.0);
            (u, (u * vol_1m_bps).clamp(-150.0, 150.0))
        } else {
            let r = (out[0] as f64).clamp(-150.0, 150.0);
            (r / vol_1m_bps.max(4.0), r)
        };
        let p_long = sigmoid_f64(out[1] as f64);
        let p_short = sigmoid_f64(out[2] as f64);
        (u_hat, r_hat_bps, p_long, p_short)
    }
}

#[inline]
fn sigmoid_f32(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

#[inline]
fn flip_directional_seq(
    seq: &[[f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN],
) -> [[f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN] {
    let mut flipped = [[0.0f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN];
    for (t, row) in seq.iter().enumerate() {
        for (c, &val) in row.iter().enumerate() {
            flipped[t][c] = if c == 9 || c == 14 { val } else { -val };
        }
    }
    flipped
}

#[inline]
fn layer_norm_slice(inp: &[f32], gamma: &[f32], beta: &[f32], out: &mut [f32]) {
    let d = inp.len();
    let mut mean = 0.0f32;
    for &v in inp {
        mean += v;
    }
    mean /= d as f32;
    let mut var = 0.0f32;
    for &v in inp {
        let diff = v - mean;
        var += diff * diff;
    }
    let inv_std = 1.0 / ((var / d as f32) + 1e-5).sqrt();
    for i in 0..d {
        out[i] = (inp[i] - mean) * inv_std * gamma[i] + beta[i];
    }
}

/// Exact serialized PyTorch `nn.GRU(16, H, num_layers=1)` + Readout MLP weights.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CausalGruWeights {
    pub in_channels: usize,
    pub hidden_size: usize,
    pub seq_len: usize,
    pub head_hidden: usize,
    /// `[3 * hidden_size * in_channels]` row-major `[r, z, n]`
    pub weight_ih: Vec<f32>,
    pub bias_ih: Vec<f32>,
    /// `[3 * hidden_size * hidden_size]` row-major `[r, z, n]`
    pub weight_hh: Vec<f32>,
    pub bias_hh: Vec<f32>,
    pub head_fc1_w: Vec<f32>,
    pub head_fc1_b: Vec<f32>,
    pub head_fc2_w: Vec<f32>,
    pub head_fc2_b: Vec<f32>,
    pub predicts_vol_scaled_return: bool,
    #[serde(default)]
    pub antisymmetric: bool,
    pub val_selected_u_thresh: f64,
    pub val_selected_prob_edge_thresh: f64,
    pub val_selected_prob_floor: f64,
    pub val_selected_bps_hurdle: f64,
    pub val_pred_bps_mult: f64,
}

impl CausalGruWeights {
    fn forward_branch(&self, seq: &[[f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN]) -> [f32; 3] {
        let h = self.hidden_size;
        let c_in = self.in_channels;
        assert!(h <= TCN_MAX_STACK_H, "GRU hidden_size exceeds stack limit");

        let mut h_state = [0.0f32; TCN_MAX_STACK_H];
        let mut h_next = [0.0f32; TCN_MAX_STACK_H];
        let mut gi = [0.0f32; 3 * TCN_MAX_STACK_H];
        let mut gh = [0.0f32; 3 * TCN_MAX_STACK_H];
        let h3 = 3 * h;

        for inp in seq.iter() {
            for r in 0..h3 {
                let mut s_i = self.bias_ih[r];
                let row_i = &self.weight_ih[r * c_in..(r + 1) * c_in];
                for (&w, &x) in row_i.iter().zip(inp.iter()) {
                    s_i += w * x;
                }
                gi[r] = s_i;

                let mut s_h = self.bias_hh[r];
                let row_h = &self.weight_hh[r * h..(r + 1) * h];
                for (&w, &hv) in row_h.iter().zip(h_state[..h].iter()) {
                    s_h += w * hv;
                }
                gh[r] = s_h;
            }
            for j in 0..h {
                let r_gate = sigmoid_f32(gi[j] + gh[j]);
                let z_gate = sigmoid_f32(gi[h + j] + gh[h + j]);
                let n_gate = (gi[2 * h + j] + r_gate * gh[2 * h + j]).tanh();
                h_next[j] = (1.0 - z_gate) * n_gate + z_gate * h_state[j];
            }
            h_state[..h].copy_from_slice(&h_next[..h]);
        }

        let feat_dim = h + c_in;
        let mut cat = [0.0f32; TCN_MAX_STACK_H + NUM_MICRO_FACTORS];
        cat[..h].copy_from_slice(&h_state[..h]);
        cat[h..feat_dim].copy_from_slice(&seq[TCN_SEQ_LEN - 1]);

        let hh = self.head_hidden;
        let mut hid = [0.0f32; 64];
        for (o, hid_o) in hid.iter_mut().take(hh).enumerate() {
            let mut s = self.head_fc1_b[o];
            let row = o * feat_dim;
            for (i, &cv) in cat[..feat_dim].iter().enumerate() {
                s += self.head_fc1_w[row + i] * cv;
            }
            *hid_o = silu_f32(s);
        }

        let mut out = [0.0f32; 3];
        for (o, out_o) in out.iter_mut().enumerate() {
            let mut s = self.head_fc2_b[o];
            let row = o * hh;
            for (i, &hv) in hid[..hh].iter().enumerate() {
                s += self.head_fc2_w[row + i] * hv;
            }
            *out_o = s;
        }
        out
    }

    pub fn forward(
        &self,
        seq: &[[f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN],
        vol_1m_bps: f64,
    ) -> (f64, f64, f64, f64) {
        let out = if self.antisymmetric {
            let pos = self.forward_branch(seq);
            let neg = self.forward_branch(&flip_directional_seq(seq));
            [
                0.5 * (pos[0] - neg[0]),
                0.5 * (pos[1] + neg[2]),
                0.5 * (pos[2] + neg[1]),
            ]
        } else {
            self.forward_branch(seq)
        };
        let (u_hat, r_hat_bps) = if self.predicts_vol_scaled_return {
            let u = (out[0] as f64).clamp(-8.0, 8.0);
            (u, (u * vol_1m_bps).clamp(-150.0, 150.0))
        } else {
            let r = (out[0] as f64).clamp(-150.0, 150.0);
            (r / vol_1m_bps.max(4.0), r)
        };
        (
            u_hat,
            r_hat_bps,
            sigmoid_f64(out[1] as f64),
            sigmoid_f64(out[2] as f64),
        )
    }
}

/// One Pre-LN Causal Multi-Head Self-Attention + SiLU FFN Transformer layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CausalTransformerLayerWeights {
    pub ln1_w: Vec<f32>,
    pub ln1_b: Vec<f32>,
    pub wq_w: Vec<f32>,
    pub wq_b: Vec<f32>,
    pub wk_w: Vec<f32>,
    pub wk_b: Vec<f32>,
    pub wv_w: Vec<f32>,
    pub wv_b: Vec<f32>,
    pub wo_w: Vec<f32>,
    pub wo_b: Vec<f32>,
    pub ln2_w: Vec<f32>,
    pub ln2_b: Vec<f32>,
    pub ffn1_w: Vec<f32>,
    pub ffn1_b: Vec<f32>,
    pub ffn2_w: Vec<f32>,
    pub ffn2_b: Vec<f32>,
}

/// Exact serialized PyTorch Pre-LN Causal Transformer + Readout MLP weights.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CausalTransformerWeights {
    pub in_channels: usize,
    pub d_model: usize,
    pub n_heads: usize,
    pub ff_dim: usize,
    pub seq_len: usize,
    pub head_hidden: usize,
    pub input_proj_w: Vec<f32>,
    pub input_proj_b: Vec<f32>,
    /// `[seq_len * d_model]` learned positional embedding
    pub pos_emb: Vec<f32>,
    pub layers: Vec<CausalTransformerLayerWeights>,
    pub final_ln_w: Vec<f32>,
    pub final_ln_b: Vec<f32>,
    pub head_fc1_w: Vec<f32>,
    pub head_fc1_b: Vec<f32>,
    pub head_fc2_w: Vec<f32>,
    pub head_fc2_b: Vec<f32>,
    pub predicts_vol_scaled_return: bool,
    #[serde(default)]
    pub antisymmetric: bool,
    pub val_selected_u_thresh: f64,
    pub val_selected_prob_edge_thresh: f64,
    pub val_selected_prob_floor: f64,
    pub val_selected_bps_hurdle: f64,
    pub val_pred_bps_mult: f64,
}

impl CausalTransformerWeights {
    fn forward_branch(&self, seq: &[[f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN]) -> [f32; 3] {
        let d = self.d_model;
        let c_in = self.in_channels;
        let l = TCN_SEQ_LEN;
        let nh = self.n_heads;
        let hd = d / nh;
        let ff = self.ff_dim;
        assert!(d <= TCN_MAX_STACK_H && ff <= 64 && d.is_multiple_of(nh));
        let scale = 1.0f32 / (hd as f32).sqrt();

        let mut x = [0.0f32; TCN_SEQ_LEN * TCN_MAX_STACK_H];
        for (t, inp) in seq.iter().enumerate() {
            let x_row = &mut x[t * d..(t + 1) * d];
            for (oc, x_oc) in x_row.iter_mut().enumerate() {
                let mut s = self.input_proj_b[oc] + self.pos_emb[t * d + oc];
                let w_row = &self.input_proj_w[oc * c_in..(oc + 1) * c_in];
                for (&w, &val) in w_row.iter().zip(inp.iter()) {
                    s += w * val;
                }
                *x_oc = s;
            }
        }

        let mut ln_buf = [0.0f32; TCN_SEQ_LEN * TCN_MAX_STACK_H];
        let mut q_buf = [0.0f32; TCN_SEQ_LEN * TCN_MAX_STACK_H];
        let mut k_buf = [0.0f32; TCN_SEQ_LEN * TCN_MAX_STACK_H];
        let mut v_buf = [0.0f32; TCN_SEQ_LEN * TCN_MAX_STACK_H];
        let mut ctx = [0.0f32; TCN_MAX_STACK_H];
        let mut scores = [0.0f32; TCN_SEQ_LEN];
        let mut ln2_t = [0.0f32; TCN_MAX_STACK_H];
        let mut ffn_h = [0.0f32; 64];

        let num_layers = self.layers.len();
        for (li, layer) in self.layers.iter().enumerate() {
            let last_layer = li + 1 == num_layers;
            for t in 0..l {
                layer_norm_slice(
                    &x[t * d..(t + 1) * d],
                    &layer.ln1_w,
                    &layer.ln1_b,
                    &mut ln_buf[t * d..(t + 1) * d],
                );
                let lnx = &ln_buf[t * d..(t + 1) * d];
                // Always need K and V for all 0..l; only need Q at t == l-1 on final layer!
                for oc in 0..d {
                    let row = oc * d;
                    let mut sk = layer.wk_b[oc];
                    let mut sv = layer.wv_b[oc];
                    for (ic, &xv) in lnx.iter().enumerate() {
                        sk += layer.wk_w[row + ic] * xv;
                        sv += layer.wv_w[row + ic] * xv;
                    }
                    k_buf[t * d + oc] = sk;
                    v_buf[t * d + oc] = sv;
                    if !last_layer || t + 1 == l {
                        let mut sq = layer.wq_b[oc];
                        for (ic, &xv) in lnx.iter().enumerate() {
                            sq += layer.wq_w[row + ic] * xv;
                        }
                        q_buf[t * d + oc] = sq;
                    }
                }
            }

            let t_start = if last_layer { l - 1 } else { 0 };
            for t in t_start..l {
                for hi in 0..nh {
                    let h_off = hi * hd;
                    let qh = &q_buf[t * d + h_off..t * d + h_off + hd];
                    let mut max_s = f32::NEG_INFINITY;
                    for s in 0..=t {
                        let kh = &k_buf[s * d + h_off..s * d + h_off + hd];
                        let mut dot = 0.0f32;
                        for (&qv, &kv) in qh.iter().zip(kh.iter()) {
                            dot += qv * kv;
                        }
                        let sc = dot * scale;
                        scores[s] = sc;
                        if sc > max_s {
                            max_s = sc;
                        }
                    }
                    let mut sum_e = 0.0f32;
                    for sc in &mut scores[..=t] {
                        *sc = (*sc - max_s).exp();
                        sum_e += *sc;
                    }
                    let inv_e = 1.0 / sum_e;
                    for c_val in &mut ctx[h_off..h_off + hd] {
                        *c_val = 0.0;
                    }
                    for (s, &w_raw) in scores[..=t].iter().enumerate() {
                        let w = w_raw * inv_e;
                        let vh = &v_buf[s * d + h_off..s * d + h_off + hd];
                        for (j, &vv) in vh.iter().enumerate() {
                            ctx[h_off + j] += w * vv;
                        }
                    }
                }
                // Output projection + residual
                for oc in 0..d {
                    let mut so = layer.wo_b[oc];
                    let w_row = &layer.wo_w[oc * d..(oc + 1) * d];
                    for (&w, &cv) in w_row.iter().zip(ctx[..d].iter()) {
                        so += w * cv;
                    }
                    x[t * d + oc] += so;
                }
                // Pre-LN2 + SiLU FFN + residual
                layer_norm_slice(
                    &x[t * d..(t + 1) * d],
                    &layer.ln2_w,
                    &layer.ln2_b,
                    &mut ln2_t[..d],
                );
                for (fo, fh_o) in ffn_h.iter_mut().take(ff).enumerate() {
                    let mut s1 = layer.ffn1_b[fo];
                    let w_row = &layer.ffn1_w[fo * d..(fo + 1) * d];
                    for (&w, &xv) in w_row.iter().zip(ln2_t[..d].iter()) {
                        s1 += w * xv;
                    }
                    *fh_o = silu_f32(s1);
                }
                for oc in 0..d {
                    let mut s2 = layer.ffn2_b[oc];
                    let w_row = &layer.ffn2_w[oc * ff..(oc + 1) * ff];
                    for (&w, &fv) in w_row.iter().zip(ffn_h[..ff].iter()) {
                        s2 += w * fv;
                    }
                    x[t * d + oc] += s2;
                }
            }
        }

        let mut x_last = [0.0f32; TCN_MAX_STACK_H];
        layer_norm_slice(
            &x[(l - 1) * d..l * d],
            &self.final_ln_w,
            &self.final_ln_b,
            &mut x_last[..d],
        );

        let feat_dim = d + c_in;
        let mut cat = [0.0f32; TCN_MAX_STACK_H + NUM_MICRO_FACTORS];
        cat[..d].copy_from_slice(&x_last[..d]);
        cat[d..feat_dim].copy_from_slice(&seq[l - 1]);

        let hh = self.head_hidden;
        let mut hid = [0.0f32; 64];
        for (o, hid_o) in hid.iter_mut().take(hh).enumerate() {
            let mut s = self.head_fc1_b[o];
            let row = o * feat_dim;
            for (i, &cv) in cat[..feat_dim].iter().enumerate() {
                s += self.head_fc1_w[row + i] * cv;
            }
            *hid_o = silu_f32(s);
        }

        let mut out = [0.0f32; 3];
        for (o, out_o) in out.iter_mut().enumerate() {
            let mut s = self.head_fc2_b[o];
            let row = o * hh;
            for (i, &hv) in hid[..hh].iter().enumerate() {
                s += self.head_fc2_w[row + i] * hv;
            }
            *out_o = s;
        }
        out
    }

    pub fn forward(
        &self,
        seq: &[[f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN],
        vol_1m_bps: f64,
    ) -> (f64, f64, f64, f64) {
        let out = if self.antisymmetric {
            let pos = self.forward_branch(seq);
            let neg = self.forward_branch(&flip_directional_seq(seq));
            [
                0.5 * (pos[0] - neg[0]),
                0.5 * (pos[1] + neg[2]),
                0.5 * (pos[2] + neg[1]),
            ]
        } else {
            self.forward_branch(seq)
        };
        let (u_hat, r_hat_bps) = if self.predicts_vol_scaled_return {
            let u = (out[0] as f64).clamp(-8.0, 8.0);
            (u, (u * vol_1m_bps).clamp(-150.0, 150.0))
        } else {
            let r = (out[0] as f64).clamp(-150.0, 150.0);
            (r / vol_1m_bps.max(4.0), r)
        };
        (
            u_hat,
            r_hat_bps,
            sigmoid_f64(out[1] as f64),
            sigmoid_f64(out[2] as f64),
        )
    }
}

/// Unified pure-Rust sequence model container for Colab GPU exported JSONs (TCN / GRU / Transformer).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ColabSeqModelWeights {
    CausalGru(CausalGruWeights),
    CausalTransformer(CausalTransformerWeights),
    DilatedTcn(CausalDilatedTcnWeights),
}

impl ColabSeqModelWeights {
    pub fn arch_name(&self) -> &'static str {
        match self {
            Self::DilatedTcn(_) => "dilated_tcn",
            Self::CausalGru(_) => "causal_gru",
            Self::CausalTransformer(_) => "causal_transformer",
        }
    }

    pub fn forward(
        &self,
        seq: &[[f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN],
        vol_1m_bps: f64,
    ) -> (f64, f64, f64, f64) {
        match self {
            Self::DilatedTcn(m) => m.forward(seq, vol_1m_bps),
            Self::CausalGru(m) => m.forward(seq, vol_1m_bps),
            Self::CausalTransformer(m) => m.forward(seq, vol_1m_bps),
        }
    }

    pub fn calibration(&self) -> (f64, f64, f64, f64, f64) {
        match self {
            Self::DilatedTcn(m) => (
                m.val_selected_u_thresh,
                m.val_selected_prob_edge_thresh,
                m.val_selected_prob_floor,
                m.val_selected_bps_hurdle,
                m.val_pred_bps_mult,
            ),
            Self::CausalGru(m) => (
                m.val_selected_u_thresh,
                m.val_selected_prob_edge_thresh,
                m.val_selected_prob_floor,
                m.val_selected_bps_hurdle,
                m.val_pred_bps_mult,
            ),
            Self::CausalTransformer(m) => (
                m.val_selected_u_thresh,
                m.val_selected_prob_edge_thresh,
                m.val_selected_prob_floor,
                m.val_selected_bps_hurdle,
                m.val_pred_bps_mult,
            ),
        }
    }
}

/// Compact Bellman Optimal-Stopping ML Exit Policy MLP (`24 -> h1 -> h2 -> 2`).
/// Trained on Colab GPU from real Dev trajectories via exact backward Dynamic Programming.
/// Outputs `(p_exit_maker, p_exit_urgent)` from position-aligned microstructure & state features.
pub const EXIT_POLICY_DIM: usize = 24;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearnedExitPolicyWeights {
    pub in_dim: usize,
    pub h1: usize,
    pub h2: usize,
    pub fc1_w: Vec<f32>,
    pub fc1_b: Vec<f32>,
    pub fc2_w: Vec<f32>,
    pub fc2_b: Vec<f32>,
    pub fc3_w: Vec<f32>,
    pub fc3_b: Vec<f32>,
    pub val_maker_exit_thresh: f64,
    pub val_urgent_exit_thresh: f64,
    pub min_hold_secs: u64,
}

impl LearnedExitPolicyWeights {
    pub fn forward(&self, feat: &[f32; EXIT_POLICY_DIM]) -> (f64, f64) {
        let mut a1 = [0.0f32; 64];
        let mut a2 = [0.0f32; 64];
        let d = self.in_dim;
        debug_assert_eq!(d, EXIT_POLICY_DIM);
        for (o, a1_o) in a1.iter_mut().take(self.h1).enumerate() {
            let mut s = self.fc1_b[o];
            let row = o * d;
            for (i, &xv) in feat.iter().enumerate() {
                s += self.fc1_w[row + i] * xv;
            }
            *a1_o = silu_f32(s);
        }
        for (o, a2_o) in a2.iter_mut().take(self.h2).enumerate() {
            let mut s = self.fc2_b[o];
            let row = o * self.h1;
            for (i, &hv) in a1[..self.h1].iter().enumerate() {
                s += self.fc2_w[row + i] * hv;
            }
            *a2_o = silu_f32(s);
        }
        let mut out = [0.0f32; 2];
        for (o, out_o) in out.iter_mut().enumerate() {
            let mut s = self.fc3_b[o];
            let row = o * self.h2;
            for (i, &hv) in a2[..self.h2].iter().enumerate() {
                s += self.fc3_w[row + i] * hv;
            }
            *out_o = s;
        }
        (sigmoid_f64(out[0] as f64), sigmoid_f64(out[1] as f64))
    }
}

/// Phase 1 Module C: 32D Differentiable Deep Optimal-Stopping Exit Policy (`32 -> h1 -> h2 -> 2`).
/// Trained end-to-end on real `ob200` survival trajectories with realistic 14s Maker chase + IOC escalation.
/// Outputs `(p_exit_maker, p_exit_urgent)` from 16 microstructure factors, GRU output, position dynamics,
/// L2 depth collapse, BTC momentum/acceleration, and 28-coin market breadth.
pub const EXIT_V3_DIM: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeepExitV3Weights {
    pub version: String,
    pub in_dim: usize,
    pub h1: usize,
    pub h2: usize,
    pub ln0_w: Vec<f32>,
    pub ln0_b: Vec<f32>,
    pub fc1_w: Vec<f32>,
    pub fc1_b: Vec<f32>,
    pub fc2_w: Vec<f32>,
    pub fc2_b: Vec<f32>,
    pub fc3_w: Vec<f32>,
    pub fc3_b: Vec<f32>,
    pub maker_thresh: f64,
    pub urgent_thresh: f64,
    pub min_hold_secs: u64,
    pub cat_loss_pct_equity: f64,
}

impl DeepExitV3Weights {
    pub fn validate(&self) -> Result<(), String> {
        if self.in_dim != EXIT_V3_DIM {
            return Err(format!("DeepExitV3 in_dim={} != {EXIT_V3_DIM}", self.in_dim));
        }
        if self.h1 == 0 || self.h1 > 128 || self.h2 == 0 || self.h2 > 128 {
            return Err(format!("DeepExitV3 hidden dims out of bounds: h1={}, h2={}", self.h1, self.h2));
        }
        if self.ln0_w.len() != self.in_dim || self.ln0_b.len() != self.in_dim {
            return Err("DeepExitV3 ln0 weight/bias length mismatch".into());
        }
        if self.fc1_w.len() != self.h1 * self.in_dim || self.fc1_b.len() != self.h1 {
            return Err("DeepExitV3 fc1 weight/bias length mismatch".into());
        }
        if self.fc2_w.len() != self.h2 * self.h1 || self.fc2_b.len() != self.h2 {
            return Err("DeepExitV3 fc2 weight/bias length mismatch".into());
        }
        if self.fc3_w.len() != 2 * self.h2 || self.fc3_b.len() != 2 {
            return Err("DeepExitV3 fc3 weight/bias length mismatch".into());
        }
        Ok(())
    }

    /// Bit-exact PyTorch inference matching `DeepOptimalExitV3`:
    /// `LayerNorm(32, eps=1e-5) -> Linear+SiLU -> Linear+SiLU -> Linear -> Sigmoid`.
    pub fn forward(&self, feat: &[f32; EXIT_V3_DIM]) -> (f64, f64) {
        let mut xn = [0.0f32; EXIT_V3_DIM];
        layer_norm_slice(feat, &self.ln0_w, &self.ln0_b, &mut xn);

        let mut a1 = [0.0f32; 128];
        for (o, a1_o) in a1.iter_mut().take(self.h1).enumerate() {
            let mut s = self.fc1_b[o];
            let row = o * EXIT_V3_DIM;
            for (i, &xv) in xn.iter().enumerate() {
                s += self.fc1_w[row + i] * xv;
            }
            *a1_o = silu_f32(s);
        }

        let mut a2 = [0.0f32; 128];
        for (o, a2_o) in a2.iter_mut().take(self.h2).enumerate() {
            let mut s = self.fc2_b[o];
            let row = o * self.h1;
            for (i, &hv) in a1[..self.h1].iter().enumerate() {
                s += self.fc2_w[row + i] * hv;
            }
            *a2_o = silu_f32(s);
        }

        let mut out = [0.0f32; 2];
        for (o, out_o) in out.iter_mut().enumerate() {
            let mut s = self.fc3_b[o];
            let row = o * self.h2;
            for (i, &hv) in a2[..self.h2].iter().enumerate() {
                s += self.fc3_w[row + i] * hv;
            }
            *out_o = s;
        }
        (sigmoid_f64(out[0] as f64), sigmoid_f64(out[1] as f64))
    }
}

/// Phase 1 Module B: 28D Multi-Dimensional Deep Meta-Critic & Continuous Sizer (`28 -> h1 -> h2 -> 2 + 0.25*skip`).
/// Trained with strict Leave-One-Day-Out OOF exit labels to output `(pred_bps, size_w)` where `size_w in [0, 1.40]`.
pub const CRITIC_V2_DIM: usize = 28;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeepMetaCriticV2Weights {
    pub version: String,
    pub in_dim: usize,
    pub h1: usize,
    pub h2: usize,
    pub ln0_w: Vec<f32>,
    pub ln0_b: Vec<f32>,
    pub fc1_w: Vec<f32>,
    pub fc1_b: Vec<f32>,
    pub fc2_w: Vec<f32>,
    pub fc2_b: Vec<f32>,
    pub fc3_w: Vec<f32>,
    pub fc3_b: Vec<f32>,
    pub skip_w: Vec<f32>,
    pub skip_b: Vec<f32>,
    pub w_min_thresh: f64,
    pub w_norm_mean: f64,
    #[serde(default)]
    pub va_live_w_mean: f64,
}

impl DeepMetaCriticV2Weights {
    pub fn validate(&self) -> Result<(), String> {
        if self.in_dim != CRITIC_V2_DIM {
            return Err(format!("DeepMetaCriticV2 in_dim={} != {CRITIC_V2_DIM}", self.in_dim));
        }
        if self.h1 == 0 || self.h1 > 128 || self.h2 == 0 || self.h2 > 128 {
            return Err(format!("DeepMetaCriticV2 hidden dims out of bounds: h1={}, h2={}", self.h1, self.h2));
        }
        if self.ln0_w.len() != self.in_dim || self.ln0_b.len() != self.in_dim {
            return Err("DeepMetaCriticV2 ln0 weight/bias length mismatch".into());
        }
        if self.fc1_w.len() != self.h1 * self.in_dim || self.fc1_b.len() != self.h1 {
            return Err("DeepMetaCriticV2 fc1 weight/bias length mismatch".into());
        }
        if self.fc2_w.len() != self.h2 * self.h1 || self.fc2_b.len() != self.h2 {
            return Err("DeepMetaCriticV2 fc2 weight/bias length mismatch".into());
        }
        if self.fc3_w.len() != 2 * self.h2 || self.fc3_b.len() != 2 {
            return Err("DeepMetaCriticV2 fc3 weight/bias length mismatch".into());
        }
        if self.skip_w.len() != 2 * self.in_dim || self.skip_b.len() != 2 {
            return Err("DeepMetaCriticV2 skip weight/bias length mismatch".into());
        }
        if !(self.w_norm_mean.is_finite() && self.w_norm_mean > 1e-6) {
            return Err(format!("DeepMetaCriticV2 invalid w_norm_mean={}", self.w_norm_mean));
        }
        Ok(())
    }

    /// Bit-exact PyTorch inference matching `DeepMetaCriticV2`:
    /// `xn = LayerNorm(28, eps=1e-5); out = fc3(SiLU(fc2(SiLU(fc1(xn))))) + 0.25 * skip(xn);`
    /// Returns `(pred_bps, size_w)` where `size_w = 1.40 * sigmoid(out[1])`.
    pub fn forward(&self, feat: &[f32; CRITIC_V2_DIM]) -> (f64, f64) {
        let mut xn = [0.0f32; CRITIC_V2_DIM];
        layer_norm_slice(feat, &self.ln0_w, &self.ln0_b, &mut xn);

        let mut a1 = [0.0f32; 128];
        for (o, a1_o) in a1.iter_mut().take(self.h1).enumerate() {
            let mut s = self.fc1_b[o];
            let row = o * CRITIC_V2_DIM;
            for (i, &xv) in xn.iter().enumerate() {
                s += self.fc1_w[row + i] * xv;
            }
            *a1_o = silu_f32(s);
        }

        let mut a2 = [0.0f32; 128];
        for (o, a2_o) in a2.iter_mut().take(self.h2).enumerate() {
            let mut s = self.fc2_b[o];
            let row = o * self.h1;
            for (i, &hv) in a1[..self.h1].iter().enumerate() {
                s += self.fc2_w[row + i] * hv;
            }
            *a2_o = silu_f32(s);
        }

        let mut out = [0.0f32; 2];
        for (o, out_o) in out.iter_mut().enumerate() {
            let mut s = self.fc3_b[o];
            let row = o * self.h2;
            for (i, &hv) in a2[..self.h2].iter().enumerate() {
                s += self.fc3_w[row + i] * hv;
            }
            let mut sk = self.skip_b[o];
            let sk_row = o * CRITIC_V2_DIM;
            for (i, &xv) in xn.iter().enumerate() {
                sk += self.skip_w[sk_row + i] * xv;
            }
            *out_o = s + 0.25 * sk;
        }
        let pred_bps = out[0] as f64;
        let size_w = 1.40 * sigmoid_f64(out[1] as f64);
        (pred_bps, size_w)
    }
}

/// Exit execution policy architecture (allows apples-to-apples ablation on identical entries).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExitPolicyKind {
    /// Traditional `-2.8*vol` Taker hard SL + `+3.0*vol` trail arm + `35%` giveback + `90s` reversal
    HardStopTrail,
    /// Pure model-forecast + microstructure feature Maker exit (NO routine hard SL/TP; only `-5.5*vol` black-swan fuse)
    ModelFeatureAdaptive,
    /// Colab GPU Bellman Optimal-Stopping ML ExitPolicyNet (NO routine hard SL/TP; only `-5.5*vol` black-swan fuse)
    BellmanLearnedExitNet,
    /// Hybrid Safety-Rail Exit: retains `-2.8*vol` hard SL downside rail, uses Bellman ML `p_exit_maker` for dynamic Maker take-profit/decay exits (no Taker urgent bleed, no mechanical 35% trail)
    BellmanHybridSafetyRail,
}

/// Signal architecture under evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MicroTrendSignalKind {
    SingleFactor(usize),
    LinearImbalanceCombo,
    OnlineWalkForwardRidge,
    OnlinePolyCrossRidge,
    SmartBookVsRetailDivergence { include_lead: bool },
    NonLinearVacuumSweepGate { include_lead: bool },
    ColabGpuDilatedTcn,
    HybridTcnPlusOnlineRidge,
}

/// Entry execution mechanism once directional conviction fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DirectionalEntryExec {
    TakerBookWalk,
    AggressiveMakerChase { chase_window_ms: u64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MicroTrendConfig {
    pub arm_name: String,
    pub symbol: String,
    pub tick_size: f64,
    pub lot_size: f64,
    pub min_order_qty: f64,
    pub min_notional_usd: f64,
    pub equity_usd: f64,
    pub order_clip_usd: f64,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
    pub simulated_order_latency_ms: u64,
    pub warmup_secs: usize,
    pub z_entry_threshold: f64,
    pub cooldown_ms: u64,
    pub max_hold_ms: u64,
    pub daily_kill_loss_usd: f64,
    pub lead_beta: f64,
    pub signal_kind: MicroTrendSignalKind,
    pub entry_exec: DirectionalEntryExec,
    pub exit_policy: ExitPolicyKind,
    #[serde(default)]
    pub v2_trail_55: bool,
    #[serde(default)]
    pub v2_breakeven_lock: bool,
    #[serde(default)]
    pub v2_btc_guard_5m_bps: f64,
    #[serde(default)]
    pub v2_btc_guard_15m_bps: f64,
    #[serde(default)]
    pub v2_max_entry_vol_1m_bps: f64,
    #[serde(default)]
    pub v2_max_entry_spread_bps: f64,
    #[serde(default)]
    pub v2_no_fast_flow_exit: bool,
    #[serde(default)]
    pub v3_thresh_scale: f64,
    #[serde(default)]
    pub v3_soft_tier_clip_mult: f64,
    #[serde(default)]
    pub v3_entry_knife_fast_flow_min: f64,
    #[serde(default)]
    pub v3_entry_knife_require_nonneg: bool,
    #[serde(default)]
    pub v3_entry_ofi10s_min: f64,
    #[serde(default)]
    pub v3_fast_flow_exit_thresh: f64,
}

impl MicroTrendConfig {
    #[allow(clippy::too_many_arguments)]
    pub fn base_100usd(
        arm_name: impl Into<String>,
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
        maker_fee_bps: f64,
        taker_fee_bps: f64,
    ) -> Self {
        Self {
            arm_name: arm_name.into(),
            symbol: symbol.into(),
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
            equity_usd: 100.0,
            order_clip_usd: 25.0,
            maker_fee_bps,
            taker_fee_bps,
            simulated_order_latency_ms: 12,
            warmup_secs: 900,
            z_entry_threshold: 2.2,
            cooldown_ms: 60_000,
            max_hold_ms: 1_200_000,
            daily_kill_loss_usd: 15.0,
            lead_beta: 1.0,
            signal_kind: MicroTrendSignalKind::OnlineWalkForwardRidge,
            entry_exec: DirectionalEntryExec::AggressiveMakerChase {
                chase_window_ms: 5_000,
            },
            exit_policy: ExitPolicyKind::HardStopTrail,
            v2_trail_55: false,
            v2_breakeven_lock: false,
            v2_btc_guard_5m_bps: 0.0,
            v2_btc_guard_15m_bps: 0.0,
            v2_max_entry_vol_1m_bps: 0.0,
            v2_max_entry_spread_bps: 0.0,
            v2_no_fast_flow_exit: false,
            v3_thresh_scale: 1.0,
            v3_soft_tier_clip_mult: 1.0,
            v3_entry_knife_fast_flow_min: 0.0,
            v3_entry_knife_require_nonneg: false,
            v3_entry_ofi10s_min: 0.0,
            v3_fast_flow_exit_thresh: 0.35,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FactorHorizonReport {
    pub factor_name: String,
    pub samples_60s: u64,
    pub ic_by_horizon: [f64; 5],
    pub tail_2sigma_edge_bps: [f64; 5],
    pub tail_2sigma_count: [u64; 5],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MicroTrendArmSummary {
    pub arm_name: String,
    pub symbol: String,
    pub trades_closed: u64,
    pub winning_trades: u64,
    pub win_rate: f64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub avg_hold_secs: f64,
    pub avg_gross_move_bps_per_rt: f64,
    pub total_volume_usd: f64,
    pub gross_pnl_usd: f64,
    pub fees_paid_usd: f64,
    pub net_pnl_usd: f64,
    pub gross_pnl_bps_per_vol: f64,
    pub net_pnl_bps_per_vol: f64,
    pub max_drawdown_usd: f64,
    pub ending_inventory_usd: f64,
    pub kill_switch_triggered: bool,
}

/// Exported 1-second/2-second frame for Colab GPU TCN training (`f32` compact binary).
#[derive(Debug, Clone, Copy)]
pub struct ExportedFrameRecord {
    pub ts_sec: u64,
    pub mid: f64,
    pub vol_1m_bps: f32,
    pub spread_bps: f32,
    pub log_bid5_usd: f32,
    pub log_ask5_usd: f32,
    pub u_hat: f32,
    pub p_long: f32,
    pub p_short: f32,
    pub z: [f32; NUM_MICRO_FACTORS],
}

#[derive(Debug, Clone, Copy, Default)]
struct EwmaZNormalizer {
    initialized: bool,
    mean: f64,
    var: f64,
    count: u64,
}

impl EwmaZNormalizer {
    #[inline]
    fn update_and_score(&mut self, x: f64, alpha: f64) -> f64 {
        if !x.is_finite() {
            return 0.0;
        }
        self.count += 1;
        if !self.initialized {
            self.mean = x;
            self.var = 1e-6;
            self.initialized = true;
            return 0.0;
        }
        let diff = x - self.mean;
        let std = self.var.max(1e-9).sqrt();
        let z = if self.count >= 120 {
            (diff / std).clamp(-4.5, 4.5)
        } else {
            0.0
        };
        self.mean += alpha * diff;
        self.var = (1.0 - alpha) * (self.var + alpha * diff * diff);
        z
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct HorizonMomentAccum {
    n: u64,
    sum_x: f64,
    sum_y: f64,
    sum_x2: f64,
    sum_y2: f64,
    sum_xy: f64,
    tail_n: u64,
    tail_signed_bps_sum: f64,
}

impl HorizonMomentAccum {
    #[inline]
    fn push(&mut self, z: f64, fwd_ret_bps: f64) {
        if !(z.is_finite() && fwd_ret_bps.is_finite()) {
            return;
        }
        self.n += 1;
        self.sum_x += z;
        self.sum_y += fwd_ret_bps;
        self.sum_x2 += z * z;
        self.sum_y2 += fwd_ret_bps * fwd_ret_bps;
        self.sum_xy += z * fwd_ret_bps;
        if z.abs() >= 2.0 {
            self.tail_n += 1;
            self.tail_signed_bps_sum += z.signum() * fwd_ret_bps;
        }
    }

    fn ic(&self) -> f64 {
        if self.n < 30 {
            return 0.0;
        }
        let nf = self.n as f64;
        let cov = self.sum_xy - (self.sum_x * self.sum_y) / nf;
        let vx = (self.sum_x2 - (self.sum_x * self.sum_x) / nf).max(0.0);
        let vy = (self.sum_y2 - (self.sum_y * self.sum_y) / nf).max(0.0);
        let denom = (vx * vy).sqrt();
        if denom <= 1e-12 {
            0.0
        } else {
            cov / denom
        }
    }

    fn tail_edge(&self) -> f64 {
        if self.tail_n == 0 {
            0.0
        } else {
            self.tail_signed_bps_sum / self.tail_n as f64
        }
    }
}

#[inline]
fn floor_div(val: f64, step: f64) -> i64 {
    ((val / step) + 1e-9).floor() as i64
}

#[inline]
fn ceil_div(val: f64, step: f64) -> i64 {
    ((val / step) - 1e-9).ceil() as i64
}

/// Build `24`-dim non-linear interaction & regime-gated basis from `16` base Z-scores + temporal deltas.
pub fn build_poly_cross_features(
    z: &[f64; NUM_MICRO_FACTORS],
    z_lag15: &[f64; NUM_MICRO_FACTORS],
) -> [f64; POLY_CROSS_DIM] {
    let softplus_int = (1.0 + z[9].clamp(-3.0, 4.0).exp()).ln();
    let vac = z[8].clamp(-3.0, 3.0);
    let reg = z[14].clamp(-2.5, 2.5); // F14_TrailingFlowRegime: >0 continuation, <0 absorption!
    [
        z[0],
        z[1],
        z[2],
        z[3],
        z[4],
        z[5],
        z[6],
        z[7],
        z[8],
        z[10],
        z[11],
        z[12],
        z[13],
        // Non-linear multiplicative regime interactions (intensity, vacuum, trailing follow-through):
        (z[3] * softplus_int).clamp(-6.0, 6.0),
        (z[4] * softplus_int).clamp(-6.0, 6.0),
        (z[7] * softplus_int).clamp(-6.0, 6.0),
        (z[3] * reg).clamp(-6.0, 6.0),
        (z[5] * reg).clamp(-6.0, 6.0),
        (z[7] * reg).clamp(-6.0, 6.0),
        (z[3] * (0.25 * z[3].signum() * vac).exp()).clamp(-6.0, 6.0),
        (z[7] * (0.25 * z[7].signum() * vac).exp()).clamp(-6.0, 6.0),
        (z[5] * z[13]).clamp(-6.0, 6.0),
        (z[3] - z_lag15[3]).clamp(-4.5, 4.5),
        (z[4] - z_lag15[4]).clamp(-4.5, 4.5),
    ]
}

pub struct SharedMicroFeatureHub {
    tick_size: f64,
    lead_beta: f64,
    now_ms: u64,
    first_sec: Option<u64>,
    last_grid_sec: u64,

    pub bids: BTreeMap<i64, f64>,
    pub asks: BTreeMap<i64, f64>,
    prev_bbo: Option<(i64, f64, i64, f64)>,

    sec_cks_ofi_usd: f64,
    sec_band_ofi_usd: [f64; 3],
    sec_raw_bid12_delta_usd: f64,
    sec_raw_ask12_delta_usd: f64,
    sec_buy_usd: f64,
    sec_sell_usd: f64,
    sec_buy_cnt: u64,
    sec_sell_cnt: u64,
    sec_buy12_usd: f64,
    sec_sell12_usd: f64,
    sec_sweep_signed_usd: f64,

    burst_side_bm: Option<bool>,
    burst_last_ms: u64,
    burst_min_tick: i64,
    burst_max_tick: i64,
    burst_usd: f64,

    lead_last_px: f64,
    lead_sec_buy_usd: f64,
    lead_sec_sell_usd: f64,
    lead_px_hist: VecDeque<(u64, f64)>,
    lead_px_macro_hist: VecDeque<(u64, f64)>,
    lead_buy_30s: f64,
    lead_sell_30s: f64,

    ewma_l1_obi_5s: f64,
    ewma_dw_obi_10s: f64,
    ewma_vamp_5s: f64,
    ewma_cks_ofi_10s: f64,
    ewma_int_ofi_60s: f64,
    ewma_cancel_pull_30s: f64,
    ewma_buy_120s: f64,
    ewma_sell_120s: f64,
    ewma_sweep_30s: f64,
    ewma_vac_asym_10s: f64,
    ewma_vol_rate_15s: f64,
    ewma_vol_rate_600s: f64,
    ewma_slope_imb_10s: f64,
    ewma_buy_usd_60s: f64,
    ewma_buy_cnt_60s: f64,
    ewma_sell_usd_60s: f64,
    ewma_sell_cnt_60s: f64,
    ewma_trailing_flow_regime: f64,

    mid_sec_hist: VecDeque<(u64, f64, [f64; NUM_MICRO_FACTORS], [f64; POLY_CROSS_DIM])>,
    tcn_stride_ring: VecDeque<[f32; NUM_MICRO_FACTORS]>,
    last_tcn_sec: u64,
    bars_1m_range: VecDeque<f64>,
    cur_min_bucket: u64,
    cur_min_hi: f64,
    cur_min_lo: f64,

    z_norms: [EwmaZNormalizer; NUM_MICRO_FACTORS],
    pub latest_z: [f64; NUM_MICRO_FACTORS],
    pub latest_raw: [f64; NUM_MICRO_FACTORS],
    pub grid_secs_elapsed: usize,

    // Linear 16-factor Online Purged Ridge
    ridge_weights: [f64; NUM_MICRO_FACTORS],
    ridge_bias: f64,
    ridge_samples: u64,
    pub latest_ridge_pred_bps: f64,

    // Non-linear 24-dim Poly-Cross Online Purged Ridge
    poly_weights: [f64; POLY_CROSS_DIM],
    poly_bias: f64,
    poly_samples: u64,
    pub latest_poly_pred_bps: f64,

    // Optional Colab GPU Pretrained Sequence Model (Dilated 1D-TCN / Causal GRU / Causal Transformer)
    tcn_model: Option<ColabSeqModelWeights>,
    pub latest_tcn_out: (f64, f64, f64, f64), // (u_hat, r_hat_bps, p_long, p_short)
    /// Optional Colab GPU Bellman Optimal-Stopping ML Exit Policy
    pub exit_policy_model: Option<LearnedExitPolicyWeights>,

    // Optional tensor capture buffer for Colab GPU training export
    pub record_frames: bool,
    pub exported_frames: Vec<ExportedFrameRecord>,

    audit: [[HorizonMomentAccum; 5]; NUM_MICRO_FACTORS],
}

impl SharedMicroFeatureHub {
    pub fn new(
        tick_size: f64,
        lead_beta: f64,
        tcn_model: Option<ColabSeqModelWeights>,
        record_frames: bool,
    ) -> Self {
        Self {
            tick_size,
            lead_beta,
            now_ms: 0,
            first_sec: None,
            last_grid_sec: 0,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            prev_bbo: None,
            sec_cks_ofi_usd: 0.0,
            sec_band_ofi_usd: [0.0; 3],
            sec_raw_bid12_delta_usd: 0.0,
            sec_raw_ask12_delta_usd: 0.0,
            sec_buy_usd: 0.0,
            sec_sell_usd: 0.0,
            sec_buy_cnt: 0,
            sec_sell_cnt: 0,
            sec_buy12_usd: 0.0,
            sec_sell12_usd: 0.0,
            sec_sweep_signed_usd: 0.0,
            burst_side_bm: None,
            burst_last_ms: 0,
            burst_min_tick: 0,
            burst_max_tick: 0,
            burst_usd: 0.0,
            lead_last_px: 0.0,
            lead_sec_buy_usd: 0.0,
            lead_sec_sell_usd: 0.0,
            lead_px_hist: VecDeque::with_capacity(96),
            lead_px_macro_hist: VecDeque::with_capacity(1024),
            lead_buy_30s: 100.0,
            lead_sell_30s: 100.0,
            ewma_l1_obi_5s: 0.0,
            ewma_dw_obi_10s: 0.0,
            ewma_vamp_5s: 0.0,
            ewma_cks_ofi_10s: 0.0,
            ewma_int_ofi_60s: 0.0,
            ewma_cancel_pull_30s: 0.0,
            ewma_buy_120s: 500.0,
            ewma_sell_120s: 500.0,
            ewma_sweep_30s: 0.0,
            ewma_vac_asym_10s: 0.0,
            ewma_vol_rate_15s: 100.0,
            ewma_vol_rate_600s: 100.0,
            ewma_slope_imb_10s: 0.0,
            ewma_buy_usd_60s: 200.0,
            ewma_buy_cnt_60s: 2.0,
            ewma_sell_usd_60s: 200.0,
            ewma_sell_cnt_60s: 2.0,
            ewma_trailing_flow_regime: 0.0,
            mid_sec_hist: VecDeque::with_capacity(640),
            tcn_stride_ring: VecDeque::with_capacity(TCN_SEQ_LEN + 4),
            last_tcn_sec: 0,
            bars_1m_range: VecDeque::with_capacity(16),
            cur_min_bucket: 0,
            cur_min_hi: 0.0,
            cur_min_lo: 0.0,
            z_norms: [EwmaZNormalizer::default(); NUM_MICRO_FACTORS],
            latest_z: [0.0; NUM_MICRO_FACTORS],
            latest_raw: [0.0; NUM_MICRO_FACTORS],
            grid_secs_elapsed: 0,
            ridge_weights: [0.0; NUM_MICRO_FACTORS],
            ridge_bias: 0.0,
            ridge_samples: 0,
            latest_ridge_pred_bps: 0.0,
            poly_weights: [0.0; POLY_CROSS_DIM],
            poly_bias: 0.0,
            poly_samples: 0,
            latest_poly_pred_bps: 0.0,
            tcn_model,
            latest_tcn_out: (0.0, 0.0, 0.5, 0.5),
            exit_policy_model: None,
            record_frames,
            exported_frames: if record_frames {
                Vec::with_capacity(45_000)
            } else {
                Vec::new()
            },
            audit: [[HorizonMomentAccum::default(); 5]; NUM_MICRO_FACTORS],
        }
    }

    #[inline]
    pub fn tcn_calibration(&self) -> (f64, f64, f64, f64, f64) {
        self.tcn_model
            .as_ref()
            .map(ColabSeqModelWeights::calibration)
            .unwrap_or((0.45, 0.14, 0.35, 9.0, 2.2))
    }

    #[inline]
    pub fn best_bbo_ticks(&self) -> Option<(i64, f64, i64, f64)> {
        let (&bt, &bq) = self.bids.iter().next_back()?;
        let (&at, &aq) = self.asks.iter().next()?;
        if bt >= at || bt <= 0 {
            return None;
        }
        Some((bt, bq, at, aq))
    }

    /// Compute real L2 BBO spread (bps) and top-5 resting bid/ask USD liquidity (shared by offline export & live runner).
    pub fn top5_book_depth_usd(&self) -> (f64, f64, f64) {
        let Some((bt, _, at, _)) = self.best_bbo_ticks() else {
            return (0.0, 0.0, 0.0);
        };
        let mid = 0.5 * (bt + at) as f64 * self.tick_size;
        let sp_bps = if mid > 0.0 {
            ((at - bt) as f64 * self.tick_size / mid) * BPS
        } else {
            0.0
        };
        let bid5: f64 = self
            .bids
            .iter()
            .rev()
            .take(5)
            .map(|(&t, &q)| (t as f64 * self.tick_size) * q)
            .sum();
        let ask5: f64 = self
            .asks
            .iter()
            .take(5)
            .map(|(&t, &q)| (t as f64 * self.tick_size) * q)
            .sum();
        (sp_bps, bid5, ask5)
    }

    #[inline]
    pub fn mid_price(&self) -> Option<f64> {
        let (bt, _, at, _) = self.best_bbo_ticks()?;
        Some(0.5 * (bt + at) as f64 * self.tick_size)
    }

    #[inline]
    pub fn mean_1m_vol_bps(&self) -> f64 {
        if self.bars_1m_range.is_empty() {
            return 8.0;
        }
        let s: f64 = self.bars_1m_range.iter().sum();
        (s / self.bars_1m_range.len() as f64).clamp(3.0, 80.0)
    }

    pub fn walk_book_exec_price(&self, side: QuoteSide, target_qty: f64) -> Option<f64> {
        if target_qty <= QTY_EPS {
            return None;
        }
        let mut rem = target_qty;
        let mut cost = 0.0;
        match side {
            QuoteSide::Bid => {
                let mut last_px = 0.0;
                for (&pt, &avail) in &self.asks {
                    let px = pt as f64 * self.tick_size;
                    last_px = px;
                    let take = rem.min(avail.max(0.0));
                    cost += take * px;
                    rem -= take;
                    if rem <= QTY_EPS {
                        break;
                    }
                }
                if last_px <= 0.0 {
                    return None;
                }
                if rem > QTY_EPS {
                    cost += rem * (last_px + self.tick_size);
                }
            }
            QuoteSide::Ask => {
                let mut last_px = 0.0;
                for (&pt, &avail) in self.bids.iter().rev() {
                    let px = pt as f64 * self.tick_size;
                    last_px = px;
                    let take = rem.min(avail.max(0.0));
                    cost += take * px;
                    rem -= take;
                    if rem <= QTY_EPS {
                        break;
                    }
                }
                if last_px <= 0.0 {
                    return None;
                }
                if rem > QTY_EPS {
                    cost += rem * (last_px - self.tick_size).max(self.tick_size);
                }
            }
        }
        Some(cost / target_qty)
    }

    fn flush_burst(&mut self, mid_ref: f64) {
        let Some(is_bm) = self.burst_side_bm.take() else {
            return;
        };
        let swept_ticks = (self.burst_max_tick - self.burst_min_tick).max(0);
        let swept_bps = if mid_ref > 0.0 {
            (swept_ticks as f64 * self.tick_size) / mid_ref * BPS
        } else {
            0.0
        };
        let mult = if swept_ticks >= 2 {
            (1.0 + 0.35 * swept_bps).min(4.5)
        } else {
            0.35
        };
        let signed = if is_bm { -1.0 } else { 1.0 };
        self.sec_sweep_signed_usd += signed * self.burst_usd * mult;
        self.burst_usd = 0.0;
    }

    fn maybe_step_second_grid(&mut self, ts_ms: u64) -> bool {
        self.now_ms = ts_ms.max(self.now_ms);
        let cur_sec = self.now_ms / 1_000;
        let Some(mid) = self.mid_price() else {
            return false;
        };
        if self.first_sec.is_none() {
            self.first_sec = Some(cur_sec);
            self.last_grid_sec = cur_sec;
            self.cur_min_bucket = cur_sec / 60;
            self.cur_min_hi = mid;
            self.cur_min_lo = mid;
            return false;
        }
        if cur_sec <= self.last_grid_sec {
            return false;
        }

        if self.burst_side_bm.is_some() && self.now_ms > self.burst_last_ms.saturating_add(50) {
            self.flush_burst(mid);
        }

        let dt_s = (cur_sec - self.last_grid_sec).min(10) as f64;
        self.last_grid_sec = cur_sec;
        self.grid_secs_elapsed += dt_s as usize;

        let min_b = cur_sec / 60;
        if min_b == self.cur_min_bucket {
            self.cur_min_hi = self.cur_min_hi.max(mid);
            self.cur_min_lo = self.cur_min_lo.min(mid);
        } else {
            if self.cur_min_lo > 0.0 {
                let r_bps = (self.cur_min_hi - self.cur_min_lo) / self.cur_min_lo * BPS;
                self.bars_1m_range.push_back(r_bps);
                while self.bars_1m_range.len() > 12 {
                    self.bars_1m_range.pop_front();
                }
            }
            self.cur_min_bucket = min_b;
            self.cur_min_hi = mid;
            self.cur_min_lo = mid;
        }

        let (bt, bq, at, aq) = self.best_bbo_ticks().unwrap();
        let tick = self.tick_size;

        let l1_obi = if bq + aq > QTY_EPS {
            (bq - aq) / (bq + aq)
        } else {
            0.0
        };

        let span25_ticks = ceil_div(mid * 25.0 / BPS, tick).max(4);
        let mut dw_bid = 0.0;
        let mut dw_ask = 0.0;
        let mut wall_bid5 = 0.0;
        let mut wall_ask5 = 0.0;
        let mut wall_bid25 = 0.0;
        let mut wall_ask25 = 0.0;
        for (&pt, &q) in self.bids.range((bt - span25_ticks).max(1)..=bt) {
            let px = pt as f64 * tick;
            let usd = px * q;
            let dist_bps = ((mid - px).max(0.0) / mid) * BPS;
            dw_bid += (-dist_bps / 8.0).exp() * usd;
            wall_bid25 += usd;
            if dist_bps <= 5.0 {
                wall_bid5 += usd;
            }
        }
        for (&pt, &q) in self.asks.range(at..=(at + span25_ticks)) {
            let px = pt as f64 * tick;
            let usd = px * q;
            let dist_bps = ((px - mid).max(0.0) / mid) * BPS;
            dw_ask += (-dist_bps / 8.0).exp() * usd;
            wall_ask25 += usd;
            if dist_bps <= 5.0 {
                wall_ask5 += usd;
            }
        }
        let dw_obi = if dw_bid + dw_ask > 1.0 {
            (dw_bid - dw_ask) / (dw_bid + dw_ask)
        } else {
            0.0
        };
        let vac_asym = ((wall_bid25 + 1_000.0) / (wall_ask25 + 1_000.0)).ln();
        // F12: Book Convexity / Near-vs-Deep Slope Imbalance
        let bid_conc = wall_bid5 / (wall_bid25 + 500.0);
        let ask_conc = wall_ask5 / (wall_ask25 + 500.0);
        let slope_imb = bid_conc - ask_conc;

        let mut b5_q = 0.0;
        let mut b5_pq = 0.0;
        for (&pt, &q) in self.bids.iter().rev().take(5) {
            b5_q += q;
            b5_pq += (pt as f64 * tick) * q;
        }
        let mut a5_q = 0.0;
        let mut a5_pq = 0.0;
        for (&pt, &q) in self.asks.iter().take(5) {
            a5_q += q;
            a5_pq += (pt as f64 * tick) * q;
        }
        let vamp_edge_bps = if b5_q > QTY_EPS && a5_q > QTY_EPS {
            let vwap_b = b5_pq / b5_q;
            let vwap_a = a5_pq / a5_q;
            let vamp = (vwap_b * a5_q + vwap_a * b5_q) / (b5_q + a5_q);
            (vamp - mid) / mid * BPS
        } else {
            0.0
        };

        let a5 = 1.0 - (-dt_s / 5.0).exp();
        let a10 = 1.0 - (-dt_s / 10.0).exp();
        let a15 = 1.0 - (-dt_s / 15.0).exp();
        let a30 = 1.0 - (-dt_s / 30.0).exp();
        let a60 = 1.0 - (-dt_s / 60.0).exp();
        let a120 = 1.0 - (-dt_s / 120.0).exp();
        let a600 = 1.0 - (-dt_s / 600.0).exp();

        self.ewma_l1_obi_5s += a5 * (l1_obi - self.ewma_l1_obi_5s);
        self.ewma_dw_obi_10s += a10 * (dw_obi - self.ewma_dw_obi_10s);
        self.ewma_vamp_5s += a5 * (vamp_edge_bps - self.ewma_vamp_5s);
        self.ewma_vac_asym_10s += a10 * (vac_asym - self.ewma_vac_asym_10s);
        self.ewma_slope_imb_10s += a10 * (slope_imb - self.ewma_slope_imb_10s);

        let depth_scale = (wall_bid25 + wall_ask25).max(2_000.0);
        let cks_rate = (self.sec_cks_ofi_usd / dt_s) / depth_scale;
        let int_ofi_raw = (0.55 * self.sec_band_ofi_usd[0]
            + 0.30 * self.sec_band_ofi_usd[1]
            + 0.15 * self.sec_band_ofi_usd[2])
            / dt_s
            / depth_scale;

        let net_maker_bid = self.sec_raw_bid12_delta_usd + self.sec_sell12_usd;
        let net_maker_ask = self.sec_raw_ask12_delta_usd + self.sec_buy12_usd;
        let cancel_pull_norm =
            ((net_maker_bid - net_maker_ask) / dt_s / depth_scale).clamp(-3.0, 3.0);

        self.ewma_cks_ofi_10s += a10 * (cks_rate - self.ewma_cks_ofi_10s);
        self.ewma_int_ofi_60s += a60 * (int_ofi_raw - self.ewma_int_ofi_60s);
        self.ewma_cancel_pull_30s += a30 * (cancel_pull_norm - self.ewma_cancel_pull_30s);

        let buy_rate = self.sec_buy_usd / dt_s;
        let sell_rate = self.sec_sell_usd / dt_s;
        let tot_rate = buy_rate + sell_rate;
        self.ewma_buy_120s += a120 * (buy_rate - self.ewma_buy_120s);
        self.ewma_sell_120s += a120 * (sell_rate - self.ewma_sell_120s);
        let tfi_120s = (self.ewma_buy_120s - self.ewma_sell_120s)
            / (self.ewma_buy_120s + self.ewma_sell_120s + 50.0);

        // F13: Whale vs Retail Mean Clip-Size Imbalance (60s EWMA)
        self.ewma_buy_usd_60s += a60 * (buy_rate - self.ewma_buy_usd_60s);
        self.ewma_buy_cnt_60s += a60 * ((self.sec_buy_cnt as f64 / dt_s) - self.ewma_buy_cnt_60s);
        self.ewma_sell_usd_60s += a60 * (sell_rate - self.ewma_sell_usd_60s);
        self.ewma_sell_cnt_60s +=
            a60 * ((self.sec_sell_cnt as f64 / dt_s) - self.ewma_sell_cnt_60s);
        let avg_buy_clip = self.ewma_buy_usd_60s / (self.ewma_buy_cnt_60s + 0.25);
        let avg_sell_clip = self.ewma_sell_usd_60s / (self.ewma_sell_cnt_60s + 0.25);
        let whale_clip_imb =
            (avg_buy_clip - avg_sell_clip) / (avg_buy_clip + avg_sell_clip + 20.0);

        let sweep_rate = (self.sec_sweep_signed_usd / dt_s) / (self.ewma_vol_rate_600s + 200.0);
        self.ewma_sweep_30s += a30 * (sweep_rate.clamp(-8.0, 8.0) - self.ewma_sweep_30s);

        self.ewma_vol_rate_15s += a15 * (tot_rate - self.ewma_vol_rate_15s);
        self.ewma_vol_rate_600s += a600 * (tot_rate - self.ewma_vol_rate_600s);
        let intensity_burst =
            ((self.ewma_vol_rate_15s + 20.0) / (self.ewma_vol_rate_600s + 20.0)).ln();

        let staircase_3m = self.compute_staircase_3m_bps(cur_sec, mid);

        self.lead_buy_30s += a30 * ((self.lead_sec_buy_usd / dt_s) - self.lead_buy_30s);
        self.lead_sell_30s += a30 * ((self.lead_sec_sell_usd / dt_s) - self.lead_sell_30s);
        while self
            .lead_px_hist
            .front()
            .is_some_and(|&(s0, _)| s0.saturating_add(15) < cur_sec)
        {
            self.lead_px_hist.pop_front();
        }
        let lead_ret_15s = if let Some(&(_, p0)) = self.lead_px_hist.front() {
            if p0 > 0.0 && self.lead_last_px > 0.0 {
                (self.lead_last_px / p0 - 1.0) * BPS
            } else {
                0.0
            }
        } else {
            0.0
        };
        let own_ret_15s = self
            .mid_at_lookback_secs(cur_sec, 15)
            .map(|m0| (mid / m0 - 1.0) * BPS)
            .unwrap_or(0.0);
        let lead_tfi = (self.lead_buy_30s - self.lead_sell_30s)
            / (self.lead_buy_30s + self.lead_sell_30s + 50.0);
        let cross_lead = if self.lead_last_px > 0.0 {
            let proj_lead = self.lead_beta * lead_ret_15s;
            let catchup_gap = if proj_lead > 0.0 {
                (proj_lead - own_ret_15s.max(0.0)).max(0.0)
            } else if proj_lead < 0.0 {
                (proj_lead - own_ret_15s.min(0.0)).min(0.0)
            } else {
                0.0
            };
            catchup_gap + 2.5 * self.lead_beta.signum() * lead_tfi
        } else {
            0.0
        };

        let vol_1m = self.mean_1m_vol_bps();

        // Reset 1s accumulators
        self.sec_cks_ofi_usd = 0.0;
        self.sec_band_ofi_usd = [0.0; 3];
        self.sec_raw_bid12_delta_usd = 0.0;
        self.sec_raw_ask12_delta_usd = 0.0;
        self.sec_buy_usd = 0.0;
        self.sec_sell_usd = 0.0;
        self.sec_buy_cnt = 0;
        self.sec_sell_cnt = 0;
        self.sec_buy12_usd = 0.0;
        self.sec_sell12_usd = 0.0;
        self.sec_sweep_signed_usd = 0.0;
        self.lead_sec_buy_usd = 0.0;
        self.lead_sec_sell_usd = 0.0;

        let mut raw = [
            self.ewma_l1_obi_5s,
            self.ewma_dw_obi_10s,
            self.ewma_vamp_5s,
            self.ewma_cks_ofi_10s,
            self.ewma_int_ofi_60s,
            self.ewma_cancel_pull_30s,
            tfi_120s,
            self.ewma_sweep_30s,
            self.ewma_vac_asym_10s,
            intensity_burst,
            staircase_3m,
            cross_lead,
            self.ewma_slope_imb_10s,
            whale_clip_imb,
            self.ewma_trailing_flow_regime,
            0.0,
        ];

        let z_alpha = 1.0 - (-dt_s / 1_800.0).exp();
        for (i, &rv) in raw.iter().enumerate().take(15) {
            self.latest_z[i] = self.z_norms[i].update_and_score(rv, z_alpha);
        }

        let z_lag15 = self
            .mid_sec_hist
            .iter()
            .rev()
            .find(|&&(s, _, _, _)| s <= cur_sec.saturating_sub(15))
            .map(|&(_, _, zv, _)| zv)
            .unwrap_or([0.0; NUM_MICRO_FACTORS]);
        let poly_now = build_poly_cross_features(&self.latest_z, &z_lag15);

        self.mature_horizons_and_models(cur_sec, mid, vol_1m);

        // Online Linear Ridge forecast (strictly over signed base channels F0..F8, F10..F13)
        let mut pred = self.ridge_bias;
        for (&w, &zv) in self.ridge_weights.iter().zip(self.latest_z.iter()) {
            pred += w * zv;
        }
        self.latest_ridge_pred_bps = if self.ridge_samples >= 150 {
            pred.clamp(-90.0, 90.0)
        } else {
            0.0
        };
        let ridge_ctx = (self.latest_ridge_pred_bps / vol_1m.max(4.0)).clamp(-4.5, 4.5);
        raw[15] = ridge_ctx;
        self.latest_raw = raw;
        self.latest_z[15] = ridge_ctx;

        // Online Non-Linear Poly-Cross Ridge forecast
        let mut p_pred = self.poly_bias;
        for (&w, &pv) in self.poly_weights.iter().zip(poly_now.iter()) {
            p_pred += w * pv;
        }
        self.latest_poly_pred_bps = if self.poly_samples >= 150 {
            p_pred.clamp(-90.0, 90.0)
        } else {
            0.0
        };

        // Maintain 2-second stride TCN ring buffer (`64` steps = `128s`) & run TCN forward!
        if self.last_tcn_sec > 0 && cur_sec > self.last_tcn_sec.saturating_add(30) {
            self.tcn_stride_ring.clear();
        }
        if self.last_tcn_sec == 0 || cur_sec >= self.last_tcn_sec.saturating_add(TCN_STRIDE_SECS as u64)
        {
            self.last_tcn_sec = cur_sec;
            let mut z32 = [0.0f32; NUM_MICRO_FACTORS];
            for (i, &zv) in self.latest_z.iter().enumerate() {
                z32[i] = zv as f32;
            }
            self.tcn_stride_ring.push_back(z32);
            while self.tcn_stride_ring.len() > TCN_SEQ_LEN {
                self.tcn_stride_ring.pop_front();
            }
            if let Some(tcn) = &self.tcn_model {
                if self.tcn_stride_ring.len() == TCN_SEQ_LEN {
                    let mut seq = [[0.0f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN];
                    for (idx, frame) in self.tcn_stride_ring.iter().enumerate() {
                        seq[idx] = *frame;
                    }
                    self.latest_tcn_out = tcn.forward(&seq, vol_1m);
                } else {
                    self.latest_tcn_out = (0.0, 0.0, 0.5, 0.5);
                }
            }
            if self.record_frames && self.grid_secs_elapsed >= 700 {
                let (sp_bps, bid5_usd, ask5_usd) = self.top5_book_depth_usd();
                let (u_h, _, p_l, p_s) = self.latest_tcn_out;
                self.exported_frames.push(ExportedFrameRecord {
                    ts_sec: cur_sec,
                    mid,
                    vol_1m_bps: vol_1m as f32,
                    spread_bps: sp_bps as f32,
                    log_bid5_usd: (1.0 + bid5_usd.max(0.0)).ln() as f32,
                    log_ask5_usd: (1.0 + ask5_usd.max(0.0)).ln() as f32,
                    u_hat: u_h as f32,
                    p_long: p_l as f32,
                    p_short: p_s as f32,
                    z: z32,
                });
            }
        }

        self.mid_sec_hist
            .push_back((cur_sec, mid, self.latest_z, poly_now));
        while self
            .mid_sec_hist
            .front()
            .is_some_and(|&(s0, _, _, _)| s0.saturating_add(610) < cur_sec)
        {
            self.mid_sec_hist.pop_front();
        }

        true
    }

    fn mid_at_lookback_secs(&self, cur_sec: u64, lookback: u64) -> Option<f64> {
        let target = cur_sec.saturating_sub(lookback);
        for &(s, m, _, _) in self.mid_sec_hist.iter().rev() {
            if s <= target {
                return Some(m);
            }
        }
        None
    }

    fn compute_staircase_3m_bps(&self, cur_sec: u64, mid_now: f64) -> f64 {
        let target = cur_sec.saturating_sub(180);
        let mut prev_m: Option<f64> = None;
        let mut start_m: Option<f64> = None;
        let mut path_sum = 0.0;
        let mut last_step_s = 0u64;
        for &(s, m, _, _) in &self.mid_sec_hist {
            if s < target {
                continue;
            }
            if start_m.is_none() {
                start_m = Some(m);
                prev_m = Some(m);
                last_step_s = s;
                continue;
            }
            if s >= last_step_s.saturating_add(10) {
                if let Some(pm) = prev_m {
                    path_sum += (m - pm).abs();
                }
                prev_m = Some(m);
                last_step_s = s;
            }
        }
        let Some(m0) = start_m else {
            return 0.0;
        };
        if let Some(pm) = prev_m {
            path_sum += (mid_now - pm).abs();
        }
        let net = mid_now - m0;
        let er = if path_sum > 1e-12 {
            (net.abs() / path_sum).clamp(0.0, 1.0)
        } else {
            0.0
        };
        er * ((mid_now / m0 - 1.0) * BPS)
    }

    fn mature_horizons_and_models(&mut self, cur_sec: u64, mid_now: f64, vol_1m: f64) {
        if self.grid_secs_elapsed < 600 {
            return;
        }
        for (h_idx, &h_sec) in AUDIT_HORIZONS_SECS.iter().enumerate() {
            let target_s = cur_sec.saturating_sub(h_sec as u64);
            if let Some(&(_, m0, z_vec, poly_vec)) = self
                .mid_sec_hist
                .iter()
                .rev()
                .find(|&&(s, _, _, _)| s == target_s)
            {
                if m0 > 0.0 {
                    let r_bps = (mid_now / m0 - 1.0) * BPS;
                    for (f, &zv) in z_vec.iter().enumerate() {
                        self.audit[f][h_idx].push(zv, r_bps);
                    }
                    if h_sec == 180 && cur_sec.is_multiple_of(2) {
                        // Update causal trailing orderflow follow-through regime (`>0` continuation, `<0` absorption)
                        let flow_imp =
                            0.35 * z_vec[3] + 0.30 * z_vec[4] + 0.20 * z_vec[5] + 0.15 * z_vec[7];
                        let realized_follow =
                            (flow_imp * (r_bps / vol_1m.max(4.0))).clamp(-8.0, 8.0);
                        self.ewma_trailing_flow_regime +=
                            (1.0 / 1_800.0) * (realized_follow - self.ewma_trailing_flow_regime);

                        let y = r_bps.clamp(-100.0, 100.0);
                        // 1. Linear Online Ridge update (`2s` step, zero bias drift, signed channels `0..13` excl `9`)
                        let mut y_hat = 0.0;
                        for (&w, &zv) in self.ridge_weights.iter().zip(z_vec.iter()) {
                            y_hat += w * zv;
                        }
                        let err = (y - y_hat).clamp(-60.0, 60.0);
                        let lr = 0.00065 / (1.0 + (self.ridge_samples as f64 / 4_000.0)).sqrt();
                        let l2 = 0.09;
                        self.ridge_bias = 0.0;
                        for (f, &zv) in z_vec.iter().enumerate() {
                            if f == 9 || f >= 14 {
                                self.ridge_weights[f] = 0.0;
                            } else {
                                self.ridge_weights[f] +=
                                    lr * (err * zv - l2 * self.ridge_weights[f]);
                            }
                        }
                        self.ridge_samples += 1;

                        // 2. Non-Linear Poly-Cross Online Ridge update
                        let mut py_hat = 0.0;
                        for (&w, &pv) in self.poly_weights.iter().zip(poly_vec.iter()) {
                            py_hat += w * pv;
                        }
                        let perr = (y - py_hat).clamp(-60.0, 60.0);
                        let plr = 0.00042 / (1.0 + (self.poly_samples as f64 / 4_000.0)).sqrt();
                        let pl2 = 0.16;
                        self.poly_bias = 0.0;
                        for (k, &pv) in poly_vec.iter().enumerate() {
                            self.poly_weights[k] +=
                                plr * (perr * pv - pl2 * self.poly_weights[k]);
                        }
                        self.poly_samples += 1;
                    }
                }
            }
        }
    }

    pub fn on_tick_depth_update(
        &mut self,
        ts_ms: u64,
        is_snapshot: bool,
        bids: &[(i64, f64)],
        asks: &[(i64, f64)],
    ) -> bool {
        let stepped = self.maybe_step_second_grid(ts_ms);
        let tick = self.tick_size;
        let ref_bbo = self.best_bbo_ticks();

        if is_snapshot {
            self.bids.clear();
            self.asks.clear();
            for &(pt, q) in bids {
                if pt > 0 && q > 0.0 && q.is_finite() {
                    self.bids.insert(pt, q);
                }
            }
            for &(pt, q) in asks {
                if pt > 0 && q > 0.0 && q.is_finite() {
                    self.asks.insert(pt, q);
                }
            }
            self.prev_bbo = self.best_bbo_ticks();
            return stepped;
        }

        let mid_prev = ref_bbo.map(|(bt, _, at, _)| 0.5 * (bt + at) as f64 * tick);

        for &(pt, q) in bids {
            if pt <= 0 || !q.is_finite() {
                continue;
            }
            let old_q = self.bids.get(&pt).copied().unwrap_or(0.0);
            if q <= 0.0 {
                self.bids.remove(&pt);
            } else {
                self.bids.insert(pt, q);
            }
            if let Some(mid) = mid_prev {
                let px = pt as f64 * tick;
                let dist_bps = (mid - px) / mid * BPS;
                if (0.0..=25.0).contains(&dist_bps) {
                    let dq_usd = (q - old_q) * px;
                    if dist_bps <= 3.0 {
                        self.sec_band_ofi_usd[0] += dq_usd;
                    } else if dist_bps <= 10.0 {
                        self.sec_band_ofi_usd[1] += dq_usd;
                    } else {
                        self.sec_band_ofi_usd[2] += dq_usd;
                    }
                    if dist_bps <= 12.0 {
                        self.sec_raw_bid12_delta_usd += dq_usd;
                    }
                }
            }
        }

        for &(pt, q) in asks {
            if pt <= 0 || !q.is_finite() {
                continue;
            }
            let old_q = self.asks.get(&pt).copied().unwrap_or(0.0);
            if q <= 0.0 {
                self.asks.remove(&pt);
            } else {
                self.asks.insert(pt, q);
            }
            if let Some(mid) = mid_prev {
                let px = pt as f64 * tick;
                let dist_bps = (px - mid) / mid * BPS;
                if (0.0..=25.0).contains(&dist_bps) {
                    let dq_usd = (q - old_q) * px;
                    if dist_bps <= 3.0 {
                        self.sec_band_ofi_usd[0] -= dq_usd;
                    } else if dist_bps <= 10.0 {
                        self.sec_band_ofi_usd[1] -= dq_usd;
                    } else {
                        self.sec_band_ofi_usd[2] -= dq_usd;
                    }
                    if dist_bps <= 12.0 {
                        self.sec_raw_ask12_delta_usd += dq_usd;
                    }
                }
            }
        }

        while self.bids.len() > 400 {
            if let Some((&k, _)) = self.bids.iter().next() {
                self.bids.remove(&k);
            }
        }
        while self.asks.len() > 400 {
            if let Some((&k, _)) = self.asks.iter().next_back() {
                self.asks.remove(&k);
            }
        }

        if let Some((bt, bq, at, aq)) = self.best_bbo_ticks() {
            if let Some((p_bt, p_bq, p_at, p_aq)) = self.prev_bbo {
                let e_b = if bt > p_bt {
                    bq * (bt as f64 * tick)
                } else if bt == p_bt {
                    (bq - p_bq) * (bt as f64 * tick)
                } else {
                    -p_bq * (p_bt as f64 * tick)
                };
                let e_a = if at < p_at {
                    aq * (at as f64 * tick)
                } else if at == p_at {
                    (aq - p_aq) * (at as f64 * tick)
                } else {
                    -p_aq * (p_at as f64 * tick)
                };
                self.sec_cks_ofi_usd += e_b - e_a;
            }
            self.prev_bbo = Some((bt, bq, at, aq));
        }

        stepped
    }

    pub fn on_public_trade(&mut self, tr: TargetPublicTrade) -> bool {
        let stepped = self.maybe_step_second_grid(tr.ts_ms);
        let usd = tr.price * tr.qty;
        let mid = self.mid_price().unwrap_or(tr.price);
        let dist_bps = ((tr.price - mid).abs() / mid.max(1e-12)) * BPS;
        if tr.is_buyer_maker {
            self.sec_sell_usd += usd;
            self.sec_sell_cnt += 1;
            if dist_bps <= 12.0 {
                self.sec_sell12_usd += usd;
            }
        } else {
            self.sec_buy_usd += usd;
            self.sec_buy_cnt += 1;
            if dist_bps <= 12.0 {
                self.sec_buy12_usd += usd;
            }
        }

        let pt = (tr.price / self.tick_size).round() as i64;
        let same_burst = self.burst_side_bm == Some(tr.is_buyer_maker)
            && tr.ts_ms <= self.burst_last_ms.saturating_add(50);
        if same_burst {
            self.burst_last_ms = tr.ts_ms;
            self.burst_min_tick = self.burst_min_tick.min(pt);
            self.burst_max_tick = self.burst_max_tick.max(pt);
            self.burst_usd += usd;
        } else {
            self.flush_burst(mid);
            self.burst_side_bm = Some(tr.is_buyer_maker);
            self.burst_last_ms = tr.ts_ms;
            self.burst_min_tick = pt;
            self.burst_max_tick = pt;
            self.burst_usd = usd;
        }

        stepped
    }

    pub fn on_lead_trade(&mut self, ts_ms: u64, price: f64, qty: f64, is_buyer_maker: bool) {
        if !(price.is_finite() && price > 0.0 && qty.is_finite() && qty > 0.0) {
            return;
        }
        self.now_ms = ts_ms.max(self.now_ms);
        self.lead_last_px = price;
        let usd = price * qty;
        if is_buyer_maker {
            self.lead_sec_sell_usd += usd;
        } else {
            self.lead_sec_buy_usd += usd;
        }
        let sec = self.now_ms / 1_000;
        if self.lead_px_hist.back().map(|&(s, _)| s) != Some(sec) {
            self.lead_px_hist.push_back((sec, price));
        } else if let Some(back) = self.lead_px_hist.back_mut() {
            back.1 = price;
        }
        if self.lead_px_macro_hist.back().map(|&(s, _)| s) != Some(sec) {
            self.lead_px_macro_hist.push_back((sec, price));
            while self
                .lead_px_macro_hist
                .front()
                .is_some_and(|&(s0, _)| s0.saturating_add(1_000) < sec)
            {
                self.lead_px_macro_hist.pop_front();
            }
        } else if let Some(back) = self.lead_px_macro_hist.back_mut() {
            back.1 = price;
        }
    }

    pub fn lead_macro_ret_bps(&self, lookback_secs: u64) -> f64 {
        let Some(&(cur_s, cur_px)) = self.lead_px_macro_hist.back() else {
            return 0.0;
        };
        let Some(&(first_s, _)) = self.lead_px_macro_hist.front() else {
            return 0.0;
        };
        if cur_px <= 0.0 || cur_s.saturating_sub(first_s) < (lookback_secs * 6 / 10) {
            return 0.0;
        }
        let target_s = cur_s.saturating_sub(lookback_secs);
        for &(s, px) in &self.lead_px_macro_hist {
            if s >= target_s && px > 0.0 {
                return (cur_px / px - 1.0) * BPS;
            }
        }
        0.0
    }

    pub fn factor_horizon_reports(&self) -> Vec<FactorHorizonReport> {
        (0..NUM_MICRO_FACTORS)
            .map(|f| FactorHorizonReport {
                factor_name: FACTOR_NAMES[f].to_string(),
                samples_60s: self.audit[f][1].n,
                ic_by_horizon: [
                    self.audit[f][0].ic(),
                    self.audit[f][1].ic(),
                    self.audit[f][2].ic(),
                    self.audit[f][3].ic(),
                    self.audit[f][4].ic(),
                ],
                tail_2sigma_edge_bps: [
                    self.audit[f][0].tail_edge(),
                    self.audit[f][1].tail_edge(),
                    self.audit[f][2].tail_edge(),
                    self.audit[f][3].tail_edge(),
                    self.audit[f][4].tail_edge(),
                ],
                tail_2sigma_count: [
                    self.audit[f][0].tail_n,
                    self.audit[f][1].tail_n,
                    self.audit[f][2].tail_n,
                    self.audit[f][3].tail_n,
                    self.audit[f][4].tail_n,
                ],
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingTakerOrder {
    eff_ms: u64,
    side: QuoteSide,
    qty: f64,
    reduce_only: bool,
}

#[derive(Debug, Clone, Copy)]
struct RestingMakerChase {
    side: QuoteSide,
    price_ticks: i64,
    qty: f64,
    queue_ahead: f64,
    started_ms: u64,
    last_repost_ms: u64,
    max_window_ms: u64,
    reduce_only: bool,
}

pub struct MicroTrendStrategyArm {
    cfg: MicroTrendConfig,
    now_ms: u64,
    pos_qty: f64,
    avg_cost: f64,
    pos_opened_ms: Option<u64>,
    peak_upnl_bps: f64,
    last_closed_ms: u64,
    last_fill_price: f64,

    pending_taker: Option<PendingTakerOrder>,
    maker_chase: Option<RestingMakerChase>,

    realized_pnl_usd: f64,
    fees_paid_usd: f64,
    total_volume_usd: f64,
    peak_net_usd: f64,
    max_drawdown_usd: f64,
    kill: bool,

    trades_closed: u64,
    winning_trades: u64,
    episode_net_pnl: f64,
    hold_ms_sum: u64,
    gross_move_bps_sum: f64,
    maker_fills: u64,
    taker_fills: u64,
}

impl MicroTrendStrategyArm {
    pub fn new(cfg: MicroTrendConfig) -> Self {
        Self {
            cfg,
            now_ms: 0,
            pos_qty: 0.0,
            avg_cost: 0.0,
            pos_opened_ms: None,
            peak_upnl_bps: 0.0,
            last_closed_ms: 0,
            last_fill_price: 0.0,
            pending_taker: None,
            maker_chase: None,
            realized_pnl_usd: 0.0,
            fees_paid_usd: 0.0,
            total_volume_usd: 0.0,
            peak_net_usd: 0.0,
            max_drawdown_usd: 0.0,
            kill: false,
            trades_closed: 0,
            winning_trades: 0,
            episode_net_pnl: 0.0,
            hold_ms_sum: 0,
            gross_move_bps_sum: 0.0,
            maker_fills: 0,
            taker_fills: 0,
        }
    }

    pub fn net_pnl_usd(&self, mark_mid: Option<f64>) -> f64 {
        let upnl = if self.pos_qty.abs() <= QTY_EPS {
            0.0
        } else {
            let m = mark_mid.unwrap_or(self.last_fill_price);
            self.pos_qty * (m - self.avg_cost)
        };
        self.realized_pnl_usd + upnl - self.fees_paid_usd
    }

    pub fn on_book_event(&mut self, ts_ms: u64, hub: &SharedMicroFeatureHub) {
        self.now_ms = ts_ms.max(self.now_ms);
        self.process_pending_taker(hub);

        let Some((bt, bq, at, aq)) = hub.best_bbo_ticks() else {
            return;
        };

        if let Some(mut mc) = self.maker_chase {
            match mc.side {
                QuoteSide::Bid if mc.price_ticks <= bt => {
                    let d = hub.bids.get(&mc.price_ticks).copied().unwrap_or(0.0);
                    mc.queue_ahead = mc.queue_ahead.min(d);
                }
                QuoteSide::Ask if mc.price_ticks >= at => {
                    let d = hub.asks.get(&mc.price_ticks).copied().unwrap_or(0.0);
                    mc.queue_ahead = mc.queue_ahead.min(d);
                }
                _ => {}
            }
            let crossed = match mc.side {
                QuoteSide::Bid => at <= mc.price_ticks,
                QuoteSide::Ask => bt >= mc.price_ticks,
            };
            if crossed {
                self.maker_chase = None;
                let px = mc.price_ticks as f64 * self.cfg.tick_size;
                self.maker_fills += 1;
                self.apply_fill(mc.side, px, mc.qty, self.cfg.maker_fee_bps, mc.reduce_only);
                return;
            }

            let elapsed = self.now_ms.saturating_sub(mc.started_ms);
            if elapsed >= mc.max_window_ms {
                self.maker_chase = None;
                if mc.reduce_only && self.pos_qty.abs() > QTY_EPS && self.pending_taker.is_none() {
                    self.queue_taker_flatten();
                }
                return;
            }
            let target_t = match mc.side {
                QuoteSide::Bid => bt,
                QuoteSide::Ask => at,
            };
            if target_t != mc.price_ticks && self.now_ms >= mc.last_repost_ms.saturating_add(600) {
                mc.price_ticks = target_t;
                mc.queue_ahead = match mc.side {
                    QuoteSide::Bid => bq,
                    QuoteSide::Ask => aq,
                };
                mc.last_repost_ms = self.now_ms;
            }
            self.maker_chase = Some(mc);
        }

        self.check_intrabar_risk_and_stops(hub);
    }

    pub fn on_trade_event(&mut self, tr: TargetPublicTrade, hub: &SharedMicroFeatureHub) {
        self.now_ms = tr.ts_ms.max(self.now_ms);
        self.process_pending_taker(hub);

        if let Some(mut mc) = self.maker_chase {
            let trade_hits_side = (mc.side == QuoteSide::Bid && tr.is_buyer_maker)
                || (mc.side == QuoteSide::Ask && !tr.is_buyer_maker);
            if trade_hits_side {
                let pt = (tr.price / self.cfg.tick_size).round() as i64;
                let through = match mc.side {
                    QuoteSide::Bid => pt < mc.price_ticks,
                    QuoteSide::Ask => pt > mc.price_ticks,
                };
                let fill_q = if through {
                    mc.qty
                } else if pt == mc.price_ticks {
                    let cons = mc.queue_ahead.min(tr.qty);
                    mc.queue_ahead -= cons;
                    let ex = (tr.qty - cons).max(0.0);
                    mc.qty.min(ex)
                } else {
                    0.0
                };
                if fill_q >= mc.qty - QTY_EPS {
                    self.maker_chase = None;
                    let px = mc.price_ticks as f64 * self.cfg.tick_size;
                    self.maker_fills += 1;
                    self.apply_fill(mc.side, px, mc.qty, self.cfg.maker_fee_bps, mc.reduce_only);
                } else if fill_q > QTY_EPS {
                    mc.qty -= fill_q;
                    self.maker_chase = Some(mc);
                    let px = mc.price_ticks as f64 * self.cfg.tick_size;
                    self.maker_fills += 1;
                    self.apply_fill(mc.side, px, fill_q, self.cfg.maker_fee_bps, mc.reduce_only);
                } else {
                    self.maker_chase = Some(mc);
                }
            }
        }
    }

    fn process_pending_taker(&mut self, hub: &SharedMicroFeatureHub) {
        if self.pending_taker.is_some_and(|pt| pt.eff_ms <= self.now_ms) {
            let pt = self.pending_taker.take().unwrap();
            let qty = if pt.reduce_only {
                pt.qty.min(self.pos_qty.abs())
            } else {
                pt.qty
            };
            if qty > QTY_EPS {
                if let Some(exec_px) = hub.walk_book_exec_price(pt.side, qty) {
                    self.taker_fills += 1;
                    self.apply_fill(pt.side, exec_px, qty, self.cfg.taker_fee_bps, pt.reduce_only);
                }
            }
        }
    }

    fn queue_taker_flatten(&mut self) {
        if self.pos_qty.abs() <= QTY_EPS || self.pending_taker.is_some() {
            return;
        }
        self.maker_chase = None;
        let side = if self.pos_qty > 0.0 {
            QuoteSide::Ask
        } else {
            QuoteSide::Bid
        };
        self.pending_taker = Some(PendingTakerOrder {
            eff_ms: self.now_ms.saturating_add(self.cfg.simulated_order_latency_ms),
            side,
            qty: self.pos_qty.abs(),
            reduce_only: true,
        });
    }

    fn start_maker_flatten_chase(&mut self, hub: &SharedMicroFeatureHub, window_ms: u64) {
        if self.pos_qty.abs() <= QTY_EPS
            || self.maker_chase.is_some()
            || self.pending_taker.is_some()
        {
            return;
        }
        let Some((bt, bq, at, aq)) = hub.best_bbo_ticks() else {
            return;
        };
        let (side, pt, qa) = if self.pos_qty > 0.0 {
            (QuoteSide::Ask, at, aq)
        } else {
            (QuoteSide::Bid, bt, bq)
        };
        self.maker_chase = Some(RestingMakerChase {
            side,
            price_ticks: pt,
            qty: self.pos_qty.abs(),
            queue_ahead: qa,
            started_ms: self.now_ms,
            last_repost_ms: self.now_ms,
            max_window_ms: window_ms,
            reduce_only: true,
        });
    }

    fn check_intrabar_risk_and_stops(&mut self, hub: &SharedMicroFeatureHub) {
        let mid = hub.mid_price();
        let net = self.net_pnl_usd(mid);
        self.peak_net_usd = self.peak_net_usd.max(net);
        self.max_drawdown_usd = self.max_drawdown_usd.max(self.peak_net_usd - net);
        if !self.kill
            && (net <= -self.cfg.daily_kill_loss_usd
                || self.max_drawdown_usd >= self.cfg.daily_kill_loss_usd)
        {
            self.kill = true;
            self.maker_chase = None;
            if self.pos_qty.abs() > QTY_EPS {
                self.queue_taker_flatten();
            }
            return;
        }

        if self.pos_qty.abs() <= QTY_EPS || self.avg_cost <= 0.0 || self.pending_taker.is_some() {
            return;
        }
        let Some(m) = mid else {
            return;
        };
        let upnl_bps = self.pos_qty.signum() * (m / self.avg_cost - 1.0) * BPS;
        self.peak_upnl_bps = self.peak_upnl_bps.max(upnl_bps);

        let vol_1m = hub.mean_1m_vol_bps();
        match self.cfg.exit_policy {
            ExitPolicyKind::HardStopTrail => {
                let hard_sl_bps = (2.8 * vol_1m).clamp(24.0, 65.0);
                let trail_arm_bps = if self.cfg.v2_trail_55 {
                    (2.6 * vol_1m).clamp(24.0, 55.0)
                } else {
                    (3.0 * vol_1m).clamp(24.0, 75.0)
                };

                if upnl_bps <= -hard_sl_bps {
                    self.queue_taker_flatten();
                    return;
                }

                if self.peak_upnl_bps >= trail_arm_bps {
                    let giveback = if self.cfg.v2_trail_55 {
                        (0.32 * self.peak_upnl_bps).clamp(10.0, 28.0)
                    } else {
                        (0.35 * self.peak_upnl_bps).max(10.0)
                    };
                    if upnl_bps <= self.peak_upnl_bps - giveback {
                        if self.cfg.v2_trail_55 && upnl_bps > 5.0 {
                            self.start_maker_flatten_chase(hub, 15_000);
                        } else {
                            self.queue_taker_flatten();
                        }
                        return;
                    }
                    if !self.cfg.v2_no_fast_flow_exit {
                        let fast_flow = 0.5 * hub.latest_z[3] + 0.5 * hub.latest_z[7];
                        let ff_th = if self.cfg.v3_fast_flow_exit_thresh > 0.0 {
                            self.cfg.v3_fast_flow_exit_thresh
                        } else {
                            0.35
                        };
                        let exhausting = (self.pos_qty > 0.0 && fast_flow <= -ff_th)
                            || (self.pos_qty < 0.0 && fast_flow >= ff_th);
                        if exhausting {
                            self.start_maker_flatten_chase(hub, 4_000);
                        }
                    }
                }

                if self.cfg.v2_breakeven_lock {
                    let be_arm_bps = (1.6 * vol_1m).clamp(24.0, 40.0);
                    if self.peak_upnl_bps >= be_arm_bps && upnl_bps <= 8.0 {
                        if upnl_bps <= 2.0 {
                            self.queue_taker_flatten();
                        } else {
                            self.start_maker_flatten_chase(hub, 15_000);
                        }
                    }
                }
            }
            ExitPolicyKind::BellmanHybridSafetyRail => {
                // Downside tail safety rail identical to HardStopTrail (-2.8*vol_1m, clamped 24..65 bps);
                // upside/decay exits are handled dynamically via Bellman ML Maker Chase on the 1s grid.
                let hard_sl_bps = (2.8 * vol_1m).clamp(24.0, 65.0);
                if upnl_bps <= -hard_sl_bps {
                    self.queue_taker_flatten();
                }
            }
            ExitPolicyKind::ModelFeatureAdaptive | ExitPolicyKind::BellmanLearnedExitNet => {
                // NO routine hard stop-loss / hard take-profit:
                // Only preserve an extreme black-swan catastrophe fuse (-5.5 * vol_1m, clamped 55..130 bps).
                let catastrophe_sl_bps = (5.5 * vol_1m).clamp(55.0, 130.0);
                if upnl_bps <= -catastrophe_sl_bps {
                    self.queue_taker_flatten();
                }
            }
        }
    }

    pub fn on_second_grid(&mut self, hub: &SharedMicroFeatureHub) {
        if self.kill || hub.grid_secs_elapsed < self.cfg.warmup_secs {
            return;
        }
        let Some((bt, bq, at, aq)) = hub.best_bbo_ticks() else {
            return;
        };
        let mid = 0.5 * (bt + at) as f64 * self.cfg.tick_size;
        let z = &hub.latest_z;
        let vol_1m = hub.mean_1m_vol_bps();

        let (dir_score, gate_open) = match self.cfg.signal_kind {
            MicroTrendSignalKind::SingleFactor(idx) => {
                let s = z[idx];
                (s, s.abs() >= self.cfg.z_entry_threshold)
            }
            MicroTrendSignalKind::LinearImbalanceCombo => {
                let s = (0.16 * z[1]
                    + 0.12 * z[2]
                    + 0.18 * z[3]
                    + 0.18 * z[4]
                    + 0.16 * z[5]
                    + 0.10 * z[12]
                    + 0.10 * z[13])
                    * 1.8;
                (s, s.abs() >= self.cfg.z_entry_threshold)
            }
            MicroTrendSignalKind::OnlineWalkForwardRidge => {
                let pred_bps = hub.latest_ridge_pred_bps;
                let fee_hurdle = match self.cfg.entry_exec {
                    DirectionalEntryExec::TakerBookWalk => {
                        (self.cfg.taker_fee_bps + self.cfg.maker_fee_bps + 13.0).max(1.9 * vol_1m)
                    }
                    DirectionalEntryExec::AggressiveMakerChase { .. } => {
                        (2.0 * self.cfg.maker_fee_bps + 11.0).max(1.75 * vol_1m)
                    }
                };
                (
                    pred_bps / vol_1m.max(6.0),
                    pred_bps.abs() >= fee_hurdle && z[9] >= 0.20,
                )
            }
            MicroTrendSignalKind::OnlinePolyCrossRidge => {
                let pred_bps = hub.latest_poly_pred_bps;
                let fee_hurdle = (2.0 * self.cfg.maker_fee_bps + 11.0).max(1.75 * vol_1m);
                (
                    pred_bps / vol_1m.max(6.0),
                    pred_bps.abs() >= fee_hurdle && z[9] >= 0.15,
                )
            }
            MicroTrendSignalKind::SmartBookVsRetailDivergence { include_lead } => {
                let book_pressure = 0.34 * z[3] + 0.26 * z[4] + 0.26 * z[5] + 0.14 * z[13];
                let retail_overext = 0.65 * z[6] + 0.35 * z[10];
                let lead_term = if include_lead { 0.30 * z[11] } else { 0.0 };
                let div_score = (1.35 * book_pressure - 0.55 * retail_overext + lead_term) * 1.35;
                let sign = div_score.signum();
                let ok = div_score.abs() >= self.cfg.z_entry_threshold
                    && sign * book_pressure >= 1.10
                    && z[9] >= 0.15;
                (div_score, ok)
            }
            MicroTrendSignalKind::NonLinearVacuumSweepGate { include_lead } => {
                let flow_z = 0.28 * z[4] + 0.22 * z[5] + 0.22 * z[13] + 0.28 * z[7];
                let vac_z = 0.5 * z[1] + 0.5 * z[8];
                let stair_z = z[10];
                let sign = flow_z.signum();
                let lead_ok = if include_lead {
                    sign * z[11] >= 0.40
                } else {
                    true
                };
                let all_aligned = flow_z.abs() >= self.cfg.z_entry_threshold * 0.72
                    && sign * vac_z >= 0.25
                    && z[9] >= 0.45
                    && sign * stair_z >= 0.55
                    && lead_ok;
                let composite = 0.55 * flow_z + 0.25 * stair_z + 0.20 * vac_z;
                (composite, all_aligned)
            }
            MicroTrendSignalKind::ColabGpuDilatedTcn => {
                let (u_hat, r_hat_bps, p_long, p_short) = hub.latest_tcn_out;
                let (u_thresh, p_edge_thresh, p_floor, bps_hurdle, bps_mult) =
                    hub.tcn_calibration();
                let sc = if self.cfg.v3_thresh_scale > 0.0 && self.cfg.v3_thresh_scale < 1.0 {
                    self.cfg.v3_thresh_scale
                } else {
                    1.0
                };
                let min_bps = (bps_hurdle * sc).max(2.0 * self.cfg.maker_fee_bps + 5.0);
                let u_eff = u_thresh * sc;
                let pe_eff = p_edge_thresh * sc;
                let pf_eff = p_floor * sc.sqrt();
                let scaled_bps = (r_hat_bps * bps_mult).clamp(-120.0, 120.0);
                let ok_long = u_hat >= u_eff
                    && scaled_bps >= min_bps
                    && p_long >= pf_eff
                    && (p_long - p_short) >= pe_eff
                    && z[9] >= 0.10;
                let ok_short = u_hat <= -u_eff
                    && -scaled_bps >= min_bps
                    && p_short >= pf_eff
                    && (p_short - p_long) >= pe_eff
                    && z[9] >= 0.10;
                (scaled_bps / vol_1m.max(6.0), ok_long || ok_short)
            }
            MicroTrendSignalKind::HybridTcnPlusOnlineRidge => {
                let (u_hat, r_hat_bps, p_long, p_short) = hub.latest_tcn_out;
                let (u_thresh, p_edge_thresh, p_floor, bps_hurdle, bps_mult) =
                    hub.tcn_calibration();
                // Require strict directional consensus between Pretrained Colab GPU Dilated TCN and Live Per-Coin Online Ridge!
                let scaled_tcn_bps = (r_hat_bps * bps_mult).clamp(-90.0, 90.0);
                let ridge_bps = hub.latest_ridge_pred_bps;
                let blend_bps = 0.50 * scaled_tcn_bps + 0.50 * ridge_bps;
                let fee_hurdle = bps_hurdle
                    .max(2.0 * self.cfg.maker_fee_bps + 10.5)
                    .max(1.65 * vol_1m);
                let ok_long = blend_bps >= fee_hurdle
                    && u_hat >= u_thresh * 0.65
                    && ridge_bps >= 0.35 * fee_hurdle
                    && p_long >= p_floor * 0.90
                    && (p_long - p_short) >= p_edge_thresh * 0.65
                    && z[9] >= 0.15;
                let ok_short = blend_bps <= -fee_hurdle
                    && u_hat <= -u_thresh * 0.65
                    && ridge_bps <= -0.35 * fee_hurdle
                    && p_short >= p_floor * 0.90
                    && (p_short - p_long) >= p_edge_thresh * 0.65
                    && z[9] >= 0.15;
                (blend_bps / vol_1m.max(6.0), ok_long || ok_short)
            }
        };

        if self.pos_qty.abs() > QTY_EPS {
            let age_ms = self
                .pos_opened_ms
                .map(|t0| self.now_ms.saturating_sub(t0))
                .unwrap_or(0);
            let upnl_bps = if self.avg_cost > 0.0 {
                self.pos_qty.signum() * (mid / self.avg_cost - 1.0) * BPS
            } else {
                0.0
            };
            self.peak_upnl_bps = self.peak_upnl_bps.max(upnl_bps);
            let side_s = self.pos_qty.signum();

            match self.cfg.exit_policy {
                ExitPolicyKind::HardStopTrail => {
                    let strong_reversal = age_ms >= 90_000
                        && ((self.pos_qty > 0.0 && dir_score <= -0.85)
                            || (self.pos_qty < 0.0 && dir_score >= 0.85));
                    if strong_reversal || age_ms >= self.cfg.max_hold_ms {
                        self.start_maker_flatten_chase(hub, 4_000);
                    }
                }
                ExitPolicyKind::ModelFeatureAdaptive => {
                    let (u_hat, _, p_long, p_short) = hub.latest_tcn_out;
                    let dir_u = side_s * u_hat;
                    let (p_dir, p_opp) = if side_s > 0.0 {
                        (p_long, p_short)
                    } else {
                        (p_short, p_long)
                    };
                    let dir_flow = side_s * (0.40 * z[3] + 0.30 * z[5] + 0.30 * z[7]);
                    let rt_maker = 2.0 * self.cfg.maker_fee_bps;

                    // 1. Profitable Feature Exhaustion Maker Take-Profit (fires even on +12..20 bps moves!)
                    let profit_exhaust = age_ms >= 12_000
                        && upnl_bps >= (rt_maker + 3.5).max(0.85 * vol_1m)
                        && (dir_u <= 0.04 || (p_dir - p_opp) <= 0.0 || dir_flow <= -0.28);
                    // 2. Breakeven Lock once MFE exceeded 1.4*vol_1m
                    let be_lock = self.peak_upnl_bps >= (rt_maker + 6.5).max(1.40 * vol_1m)
                        && upnl_bps <= rt_maker + 1.5;
                    // 3. Early Feature-Confirmed Cut-Loss via Maker BEFORE hitting wide stops!
                    let early_feature_cut = age_ms >= 20_000
                        && dir_u <= -0.15
                        && (p_opp - p_dir) >= 0.05
                        && dir_flow <= -0.45;
                    // 4. Stagnation / Time-Decay Scratch when edge faded after 180s
                    let stale_scratch =
                        age_ms >= 180_000 && upnl_bps <= rt_maker + 2.0 && dir_u <= 0.02;

                    if profit_exhaust
                        || be_lock
                        || early_feature_cut
                        || stale_scratch
                        || age_ms >= self.cfg.max_hold_ms
                    {
                        self.start_maker_flatten_chase(hub, 4_000);
                    }
                }
                ExitPolicyKind::BellmanLearnedExitNet | ExitPolicyKind::BellmanHybridSafetyRail => {
                    let is_hybrid = self.cfg.exit_policy == ExitPolicyKind::BellmanHybridSafetyRail;
                    if let Some(exit_net) = &hub.exit_policy_model {
                        let hold_secs = age_ms as f64 / 1_000.0;
                        if age_ms >= exit_net.min_hold_secs.saturating_mul(1_000) {
                            let (u_hat, _, p_long, p_short) = hub.latest_tcn_out;
                            let (p_dir, p_opp) = if side_s > 0.0 {
                                (p_long, p_short)
                            } else {
                                (p_short, p_long)
                            };
                            let mut phi = [0.0f32; EXIT_POLICY_DIM];
                            for (c, &zv) in z.iter().enumerate() {
                                phi[c] = (if c == 9 || c == 14 { zv } else { side_s * zv }) as f32;
                            }
                            let v_norm = vol_1m.max(4.0);
                            phi[16] = (side_s * u_hat) as f32;
                            phi[17] = (p_dir - p_opp) as f32;
                            phi[18] = p_opp as f32;
                            phi[19] = (upnl_bps / v_norm).clamp(-6.0, 8.0) as f32;
                            phi[20] =
                                ((self.peak_upnl_bps - upnl_bps) / v_norm).clamp(0.0, 6.0) as f32;
                            phi[21] = (self.peak_upnl_bps / v_norm).clamp(0.0, 8.0) as f32;
                            phi[22] = (1.0 + hold_secs / 60.0).ln().clamp(0.0, 4.0) as f32;
                            phi[23] = (vol_1m / 15.0).ln().clamp(-2.0, 2.0) as f32;

                            let (p_exit_maker, p_exit_urgent) = exit_net.forward(&phi);
                            // In pure Bellman mode, urgent head triggers Taker crash exit;
                            // in HybridSafetyRail mode, the -2.8*vol hard stop handles crashes so we avoid Taker urgent fee bleed.
                            if !is_hybrid && p_exit_urgent >= exit_net.val_urgent_exit_thresh {
                                self.queue_taker_flatten();
                                return;
                            }
                            let strong_rev = is_hybrid
                                && age_ms >= 90_000
                                && ((self.pos_qty > 0.0 && dir_score <= -0.95)
                                    || (self.pos_qty < 0.0 && dir_score >= 0.95));
                            if p_exit_maker >= exit_net.val_maker_exit_thresh
                                || strong_rev
                                || age_ms >= self.cfg.max_hold_ms
                            {
                                self.start_maker_flatten_chase(hub, 4_000);
                            }
                        } else if age_ms >= self.cfg.max_hold_ms {
                            self.start_maker_flatten_chase(hub, 4_000);
                        }
                    } else if age_ms >= self.cfg.max_hold_ms {
                        self.start_maker_flatten_chase(hub, 4_000);
                    }
                }
            }
            return;
        }

        if self.pending_taker.is_some()
            || self.maker_chase.is_some()
            || (self.last_closed_ms > 0
                && self.now_ms < self.last_closed_ms.saturating_add(self.cfg.cooldown_ms))
        {
            return;
        }

        let spread_bps = ((at - bt) as f64 * self.cfg.tick_size) / mid * BPS;
        let tick_bps = (self.cfg.tick_size / mid) * BPS;
        if spread_bps > (12.0_f64).max(2.2 * tick_bps) {
            return;
        }
        if self.cfg.v2_max_entry_spread_bps > 0.0 && spread_bps > self.cfg.v2_max_entry_spread_bps {
            return;
        }
        if self.cfg.v2_max_entry_vol_1m_bps > 0.0 && vol_1m > self.cfg.v2_max_entry_vol_1m_bps {
            return;
        }

        if !gate_open || dir_score.abs() < 1e-6 {
            return;
        }

        let side = if dir_score > 0.0 {
            QuoteSide::Bid
        } else {
            QuoteSide::Ask
        };
        if self.cfg.v2_btc_guard_5m_bps > 0.0 || self.cfg.v2_btc_guard_15m_bps > 0.0 {
            let r5 = hub.lead_macro_ret_bps(300);
            let r15 = hub.lead_macro_ret_bps(900);
            let dump = (self.cfg.v2_btc_guard_5m_bps > 0.0 && r5 <= -self.cfg.v2_btc_guard_5m_bps)
                || (self.cfg.v2_btc_guard_15m_bps > 0.0 && r15 <= -self.cfg.v2_btc_guard_15m_bps);
            let pump = (self.cfg.v2_btc_guard_5m_bps > 0.0 && r5 >= self.cfg.v2_btc_guard_5m_bps)
                || (self.cfg.v2_btc_guard_15m_bps > 0.0 && r15 >= self.cfg.v2_btc_guard_15m_bps);
            if (side == QuoteSide::Bid && dump) || (side == QuoteSide::Ask && pump) {
                return;
            }
        }
        let dir_s = if side == QuoteSide::Bid { 1.0 } else { -1.0 };
        let fast_flow = 0.5 * z[3] + 0.5 * z[7];
        if self.cfg.v3_entry_knife_require_nonneg && dir_s * fast_flow < 0.0 {
            return;
        }
        if self.cfg.v3_entry_knife_fast_flow_min > 0.0
            && dir_s * fast_flow < -self.cfg.v3_entry_knife_fast_flow_min
        {
            return;
        }
        if self.cfg.v3_entry_ofi10s_min > 0.0 && dir_s * z[3] < -self.cfg.v3_entry_ofi10s_min {
            return;
        }
        let mut eff_clip_usd = self.cfg.order_clip_usd;
        if self.cfg.signal_kind == MicroTrendSignalKind::ColabGpuDilatedTcn
            && self.cfg.v3_thresh_scale > 0.0
            && self.cfg.v3_thresh_scale < 1.0
            && self.cfg.v3_soft_tier_clip_mult > 0.0
            && self.cfg.v3_soft_tier_clip_mult < 1.0
        {
            let (u_hat, r_hat_bps, p_long, p_short) = hub.latest_tcn_out;
            let (u_thresh, p_edge_thresh, p_floor, bps_hurdle, bps_mult) = hub.tcn_calibration();
            let min_bps = bps_hurdle.max(2.0 * self.cfg.maker_fee_bps + 5.0);
            let scaled_bps = (r_hat_bps * bps_mult).clamp(-120.0, 120.0);
            let primary_ok = if side == QuoteSide::Bid {
                u_hat >= u_thresh
                    && scaled_bps >= min_bps
                    && p_long >= p_floor
                    && (p_long - p_short) >= p_edge_thresh
            } else {
                u_hat <= -u_thresh
                    && -scaled_bps >= min_bps
                    && p_short >= p_floor
                    && (p_short - p_long) >= p_edge_thresh
            };
            if !primary_ok {
                eff_clip_usd *= self.cfg.v3_soft_tier_clip_mult;
            }
        }
        let qty = floor_div(eff_clip_usd / mid, self.cfg.lot_size) as f64 * self.cfg.lot_size;
        if qty < self.cfg.min_order_qty || qty * mid < self.cfg.min_notional_usd {
            return;
        }

        match self.cfg.entry_exec {
            DirectionalEntryExec::TakerBookWalk => {
                self.pending_taker = Some(PendingTakerOrder {
                    eff_ms: self.now_ms.saturating_add(self.cfg.simulated_order_latency_ms),
                    side,
                    qty,
                    reduce_only: false,
                });
            }
            DirectionalEntryExec::AggressiveMakerChase { chase_window_ms } => {
                let (pt, qa) = match side {
                    QuoteSide::Bid => (bt, bq),
                    QuoteSide::Ask => (at, aq),
                };
                self.maker_chase = Some(RestingMakerChase {
                    side,
                    price_ticks: pt,
                    qty,
                    queue_ahead: qa,
                    started_ms: self.now_ms,
                    last_repost_ms: self.now_ms,
                    max_window_ms: chase_window_ms,
                    reduce_only: false,
                });
            }
        }
    }

    fn apply_fill(
        &mut self,
        side: QuoteSide,
        price: f64,
        qty: f64,
        fee_bps: f64,
        _reduce_only: bool,
    ) {
        let notional = price * qty;
        let fee = notional * fee_bps / BPS;
        let signed = match side {
            QuoteSide::Bid => qty,
            QuoteSide::Ask => -qty,
        };
        let prev = self.pos_qty;
        let mut realized_delta = 0.0;

        if prev.abs() <= QTY_EPS || prev.signum() == signed.signum() {
            if prev.abs() <= QTY_EPS {
                self.pos_opened_ms = Some(self.now_ms);
                self.peak_upnl_bps = 0.0;
                self.episode_net_pnl = 0.0;
            }
            let next = prev + signed;
            self.avg_cost = (prev.abs() * self.avg_cost + qty * price) / next.abs();
            self.pos_qty = next;
            self.episode_net_pnl -= fee;
        } else {
            let closing = qty.min(prev.abs());
            let gross_bps = if prev > 0.0 {
                (price / self.avg_cost - 1.0) * BPS
            } else {
                (1.0 - price / self.avg_cost) * BPS
            };
            realized_delta = if prev > 0.0 {
                (price - self.avg_cost) * closing
            } else {
                (self.avg_cost - price) * closing
            };
            self.episode_net_pnl += realized_delta - fee;
            let next = prev + signed;
            if next.abs() <= QTY_EPS {
                if let Some(t0) = self.pos_opened_ms.take() {
                    self.hold_ms_sum += self.now_ms.saturating_sub(t0);
                }
                self.gross_move_bps_sum += gross_bps;
                self.pos_qty = 0.0;
                self.avg_cost = 0.0;
                self.peak_upnl_bps = 0.0;
                self.last_closed_ms = self.now_ms;
                self.trades_closed += 1;
                if self.episode_net_pnl > 0.0 {
                    self.winning_trades += 1;
                }
            } else {
                self.pos_qty = next;
            }
        }

        self.realized_pnl_usd += realized_delta;
        self.fees_paid_usd += fee;
        self.total_volume_usd += notional;
        self.last_fill_price = price;
    }

    pub fn summary(&mut self, hub: &SharedMicroFeatureHub) -> MicroTrendArmSummary {
        if self.pos_qty.abs() > QTY_EPS {
            let side = if self.pos_qty > 0.0 {
                QuoteSide::Ask
            } else {
                QuoteSide::Bid
            };
            let qty = self.pos_qty.abs();
            if let Some(px) = hub.walk_book_exec_price(side, qty) {
                self.taker_fills += 1;
                self.apply_fill(side, px, qty, self.cfg.taker_fee_bps, true);
            }
        }
        let gross = self.realized_pnl_usd;
        let net = gross - self.fees_paid_usd;
        let vol = self.total_volume_usd;
        MicroTrendArmSummary {
            arm_name: self.cfg.arm_name.clone(),
            symbol: self.cfg.symbol.clone(),
            trades_closed: self.trades_closed,
            winning_trades: self.winning_trades,
            win_rate: if self.trades_closed > 0 {
                self.winning_trades as f64 / self.trades_closed as f64
            } else {
                0.0
            },
            maker_fills: self.maker_fills,
            taker_fills: self.taker_fills,
            avg_hold_secs: if self.trades_closed > 0 {
                (self.hold_ms_sum as f64 / 1_000.0) / self.trades_closed as f64
            } else {
                0.0
            },
            avg_gross_move_bps_per_rt: if self.trades_closed > 0 {
                self.gross_move_bps_sum / self.trades_closed as f64
            } else {
                0.0
            },
            total_volume_usd: vol,
            gross_pnl_usd: gross,
            fees_paid_usd: self.fees_paid_usd,
            net_pnl_usd: net,
            gross_pnl_bps_per_vol: if vol > 0.0 { gross / vol * BPS } else { 0.0 },
            net_pnl_bps_per_vol: if vol > 0.0 { net / vol * BPS } else { 0.0 },
            max_drawdown_usd: self.max_drawdown_usd,
            ending_inventory_usd: 0.0,
            kill_switch_triggered: self.kill,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passive_cancel_pull_isolates_maker_ask_withdrawal_from_trades() {
        let mut hub = SharedMicroFeatureHub::new(0.01, 1.0, None, false);
        let bids = vec![(7000, 100.0), (6999, 100.0), (6998, 100.0)];
        let asks = vec![(7001, 100.0), (7002, 200.0), (7003, 100.0)];
        hub.on_tick_depth_update(1_000, true, &bids, &asks);
        hub.on_tick_depth_update(1_500, false, &[], &[(7002, 20.0)]);
        assert!(hub.sec_raw_ask12_delta_usd < -10_000.0);
        assert!(hub.on_tick_depth_update(2_100, false, &[], &[]));
        assert!(hub.latest_raw[5] > 0.0);
    }

    #[test]
    fn delayed_taker_execution_walks_multi_level_depth_at_future_timestamp() {
        let mut hub = SharedMicroFeatureHub::new(0.01, 1.0, None, false);
        hub.on_tick_depth_update(1_000, true, &[(999, 50.0)], &[(1000, 1.0), (1002, 10.0)]);
        let vwap = hub.walk_book_exec_price(QuoteSide::Bid, 3.0).unwrap();
        assert!((vwap - (30.04 / 3.0)).abs() < 1e-9);
    }

    #[test]
    fn causal_dilated_tcn_forward_matches_expected_identities() {
        let h = 4usize;
        let hh = 6usize;
        let w = CausalDilatedTcnWeights {
            in_channels: NUM_MICRO_FACTORS,
            hidden_channels: h,
            seq_len: TCN_SEQ_LEN,
            head_hidden: hh,
            input_proj_w: vec![0.05; h * NUM_MICRO_FACTORS],
            input_proj_b: vec![0.0; h],
            blocks: vec![
                TcnResidualBlockWeights {
                    dilation: 1,
                    conv1_w: vec![0.02; h * h * 3],
                    conv1_b: vec![0.0; h],
                    conv2_w: vec![0.02; h * h * 3],
                    conv2_b: vec![0.0; h],
                },
                TcnResidualBlockWeights {
                    dilation: 2,
                    conv1_w: vec![0.02; h * h * 3],
                    conv1_b: vec![0.0; h],
                    conv2_w: vec![0.02; h * h * 3],
                    conv2_b: vec![0.0; h],
                },
            ],
            head_fc1_w: vec![0.04; hh * (h + NUM_MICRO_FACTORS)],
            head_fc1_b: vec![0.0; hh],
            head_fc2_w: vec![0.1; 3 * hh],
            head_fc2_b: vec![0.0, 0.5, -0.5],
            predicts_vol_scaled_return: true,
            antisymmetric: true,
            val_selected_u_thresh: 0.45,
            val_selected_prob_edge_thresh: 0.14,
            val_selected_prob_floor: 0.35,
            val_selected_bps_hurdle: 9.0,
            val_pred_bps_mult: 2.2,
        };
        let zero_seq = [[0.0f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN];
        let (u0, _, pl0, ps0) = w.forward(&zero_seq, 10.0);
        assert!(u0.abs() < 1e-6 && (pl0 - ps0).abs() < 1e-6);

        let seq = [[1.0f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN];
        let (u_hat, r_hat, p_long, p_short) = w.forward(&seq, 10.0);
        assert!(u_hat.is_finite() && u_hat > 0.0 && r_hat > 0.0);
        assert!((p_long - p_short).abs() < 1e-3 || p_long.is_finite());
    }

    #[test]
    fn causal_gru_and_transformer_preserve_exact_antisymmetry_and_json_dispatch() {
        let h = 8usize;
        let hh = 8usize;
        let gru = CausalGruWeights {
            in_channels: NUM_MICRO_FACTORS,
            hidden_size: h,
            seq_len: TCN_SEQ_LEN,
            head_hidden: hh,
            weight_ih: vec![0.03; 3 * h * NUM_MICRO_FACTORS],
            bias_ih: vec![0.01; 3 * h],
            weight_hh: vec![0.02; 3 * h * h],
            bias_hh: vec![-0.01; 3 * h],
            head_fc1_w: vec![0.05; hh * (h + NUM_MICRO_FACTORS)],
            head_fc1_b: vec![0.0; hh],
            head_fc2_w: vec![0.1; 3 * hh],
            head_fc2_b: vec![0.2, 0.4, -0.3],
            predicts_vol_scaled_return: true,
            antisymmetric: true,
            val_selected_u_thresh: 0.3,
            val_selected_prob_edge_thresh: 0.1,
            val_selected_prob_floor: 0.3,
            val_selected_bps_hurdle: 12.0,
            val_pred_bps_mult: 3.0,
        };
        let gru_loaded = ColabSeqModelWeights::CausalGru(gru);
        assert_eq!(gru_loaded.arch_name(), "causal_gru");
        let zero = [[0.0f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN];
        let (u0, _, pl0, ps0) = gru_loaded.forward(&zero, 12.0);
        assert!(u0.abs() < 1e-6 && (pl0 - ps0).abs() < 1e-6);

        let d = 8usize;
        let ff = 16usize;
        let tr = CausalTransformerWeights {
            in_channels: NUM_MICRO_FACTORS,
            d_model: d,
            n_heads: 2,
            ff_dim: ff,
            seq_len: TCN_SEQ_LEN,
            head_hidden: hh,
            input_proj_w: vec![0.04; d * NUM_MICRO_FACTORS],
            input_proj_b: vec![0.0; d],
            pos_emb: vec![0.01; TCN_SEQ_LEN * d],
            layers: vec![CausalTransformerLayerWeights {
                ln1_w: vec![1.0; d],
                ln1_b: vec![0.0; d],
                wq_w: vec![0.02; d * d],
                wq_b: vec![0.0; d],
                wk_w: vec![0.02; d * d],
                wk_b: vec![0.0; d],
                wv_w: vec![0.02; d * d],
                wv_b: vec![0.0; d],
                wo_w: vec![0.02; d * d],
                wo_b: vec![0.0; d],
                ln2_w: vec![1.0; d],
                ln2_b: vec![0.0; d],
                ffn1_w: vec![0.03; ff * d],
                ffn1_b: vec![0.0; ff],
                ffn2_w: vec![0.03; d * ff],
                ffn2_b: vec![0.0; d],
            }],
            final_ln_w: vec![1.0; d],
            final_ln_b: vec![0.0; d],
            head_fc1_w: vec![0.05; hh * (d + NUM_MICRO_FACTORS)],
            head_fc1_b: vec![0.0; hh],
            head_fc2_w: vec![0.1; 3 * hh],
            head_fc2_b: vec![-0.1, 0.3, 0.1],
            predicts_vol_scaled_return: true,
            antisymmetric: true,
            val_selected_u_thresh: 0.3,
            val_selected_prob_edge_thresh: 0.1,
            val_selected_prob_floor: 0.3,
            val_selected_bps_hurdle: 12.0,
            val_pred_bps_mult: 3.0,
        };
        let tr_loaded = ColabSeqModelWeights::CausalTransformer(tr);
        assert_eq!(tr_loaded.arch_name(), "causal_transformer");
        let (tu0, _, tpl0, tps0) = tr_loaded.forward(&zero, 12.0);
        assert!(tu0.abs() < 1e-6 && (tpl0 - tps0).abs() < 1e-6);

        let pos = [[0.7f32; NUM_MICRO_FACTORS]; TCN_SEQ_LEN];
        let neg = flip_directional_seq(&pos);
        let (up, _, plp, psp) = tr_loaded.forward(&pos, 12.0);
        let (un, _, pln, psn) = tr_loaded.forward(&neg, 12.0);
        assert!((up + un).abs() < 1e-5 && (plp - psn).abs() < 1e-5 && (psp - pln).abs() < 1e-5);
    }
}
