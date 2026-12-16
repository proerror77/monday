//! Pure frozen Rust inference for the RSI-R29 30s+2m `MicroTransformer` microstructure alpha
//! and passive quote-skew / adverse-selection guard.
//!
//! Architecture matches PyTorch `MicroTransformer30s2mNet` bit-for-bit (FP32):
//! - Input: `60` causal 5-second bins x `18` multi-exchange microstructure channels (`300s` window)
//! - Patch projection: `12` non-overlapping `5 x 18 = 90` patches -> `Linear(90, 64) + LayerNorm(64) + SiLU + pos_emb`
//! - Encoder: `2` Pre-LN `TransformerEncoderLayer` blocks (`d_model=64`, `nhead=4`, `ffn=128`, exact `GELU`)
//! - Pooling: learned attention pool over `12` patches concatenated with final patch (`128` dims)
//! - Head: `Linear(128, 64) + LayerNorm(64) + SiLU + Linear(64, 3)` -> `[y_30s_bps/10, y_2m_bps/10, log_vol_2m]`
//! - Hot-path inference uses a caller-owned [`MicroTransformerScratch`] with zero heap allocations.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::valid_sha256;

pub const MICRO_TRANSFORMER_SCHEMA_V1: &str = "monday.micro_transformer_30s2m.v1";
pub const MICRO_BIN_MS: u64 = 5_000;
pub const MICRO_SEQ_LEN: usize = 60;
pub const MICRO_PATCH_LEN: usize = 5;
pub const MICRO_NUM_PATCHES: usize = MICRO_SEQ_LEN / MICRO_PATCH_LEN;
pub const MICRO_CHANNELS: usize = 18;
pub const MICRO_PATCH_DIM: usize = MICRO_PATCH_LEN * MICRO_CHANNELS;
pub const MICRO_D_MODEL: usize = 64;
pub const MICRO_NUM_HEADS: usize = 4;
pub const MICRO_HEAD_DIM: usize = MICRO_D_MODEL / MICRO_NUM_HEADS;
pub const MICRO_FFN_DIM: usize = 128;
pub const MICRO_NUM_LAYERS: usize = 2;
pub const MICRO_HEAD_IN_DIM: usize = MICRO_D_MODEL * 2;
pub const MICRO_OUTPUT_DIM: usize = 3;
pub const MICRO_MAX_SEEDS: usize = 8;
pub const MICRO_SYMBOL_COUNT: usize = 36;
pub const MICRO_NORM_CLIP: f32 = 6.0;
pub const MICRO_FAIR_ALPHA_W_30S: f32 = 0.60;
pub const MICRO_FAIR_ALPHA_W_2M: f32 = 0.40;
pub const DEFAULT_BID_PULL_THRESHOLD_BPS: f64 = 3.0;
pub const DEFAULT_ASK_PULL_THRESHOLD_BPS: f64 = 3.0;
pub const DEFAULT_MIN_EVAL_INTERVAL_MS: i64 = 250;
pub const MIN_ALLOWED_EVAL_INTERVAL_MS: i64 = 50;
pub const MAX_ALLOWED_EVAL_INTERVAL_MS: i64 = 5_000;
const LAYER_NORM_EPS: f64 = 1e-5;
const ATTN_SCALE: f32 = 0.25; // 1.0 / sqrt(16.0)
const RETURN_BPS_SCALE: f32 = 10.0;

pub const MICRO_CHANNEL_NAMES: [&str; MICRO_CHANNELS] = [
    "bb_ret",
    "spread_bps",
    "l1_imb",
    "micro_dev",
    "bb_timb",
    "bb_cvd_l",
    "bb_vol_l",
    "bb_lrg_imb",
    "bb_rng",
    "bn_basis",
    "bn_ret",
    "bn_timb",
    "bn_cvd_l",
    "liq_net_l",
    "oi_ret60",
    "mk_basis",
    "btc_ret",
    "btc_bn_timb",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MicroTransformerLayerWeightsV1 {
    /// `[192 * 64]` row-major `[Q; K; V]` input projection.
    pub self_attn_in_proj_weight: Vec<f32>,
    /// `[192]` bias for `[Q; K; V]` input projection.
    pub self_attn_in_proj_bias: Vec<f32>,
    /// `[64 * 64]` row-major output projection.
    pub self_attn_out_proj_weight: Vec<f32>,
    /// `[64]` output projection bias.
    pub self_attn_out_proj_bias: Vec<f32>,
    /// `[128 * 64]` row-major FFN first linear weight.
    pub linear1_weight: Vec<f32>,
    /// `[128]` FFN first linear bias.
    pub linear1_bias: Vec<f32>,
    /// `[64 * 128]` row-major FFN second linear weight.
    pub linear2_weight: Vec<f32>,
    /// `[64]` FFN second linear bias.
    pub linear2_bias: Vec<f32>,
    /// `[64]` Pre-LN attention LayerNorm weight.
    pub norm1_weight: Vec<f32>,
    /// `[64]` Pre-LN attention LayerNorm bias.
    pub norm1_bias: Vec<f32>,
    /// `[64]` Pre-LN FFN LayerNorm weight.
    pub norm2_weight: Vec<f32>,
    /// `[64]` Pre-LN FFN LayerNorm bias.
    pub norm2_bias: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MicroTransformerSeedWeightsV1 {
    pub seed: u32,
    /// `[12 * 64]` positional embedding.
    pub pos_emb: Vec<f32>,
    /// `[64 * 90]` row-major patch linear weight.
    pub patch_proj_weight: Vec<f32>,
    /// `[64]` patch linear bias.
    pub patch_proj_bias: Vec<f32>,
    /// `[64]` patch LayerNorm weight.
    pub patch_ln_weight: Vec<f32>,
    /// `[64]` patch LayerNorm bias.
    pub patch_ln_bias: Vec<f32>,
    /// Exactly `2` Pre-LN encoder layers.
    pub layers: Vec<MicroTransformerLayerWeightsV1>,
    /// `[64]` attention pooling linear weight.
    pub attn_pool_weight: Vec<f32>,
    /// Attention pooling linear bias.
    pub attn_pool_bias: f32,
    /// `[64 * 128]` row-major head first linear weight.
    pub head_0_weight: Vec<f32>,
    /// `[64]` head first linear bias.
    pub head_0_bias: Vec<f32>,
    /// `[64]` head LayerNorm weight.
    pub head_ln_weight: Vec<f32>,
    /// `[64]` head LayerNorm bias.
    pub head_ln_bias: Vec<f32>,
    /// `[3 * 64]` row-major head output linear weight.
    pub head_out_weight: Vec<f32>,
    /// `[3]` head output linear bias.
    pub head_out_bias: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MicroTransformer30s2mV1 {
    pub schema_version: String,
    pub model_id: String,
    pub model_sha256: String,
    pub dataset_snapshot_digest: String,
    pub symbols: Vec<String>,
    /// Train-only channel means `[18]`.
    pub norm_mu: Vec<f32>,
    /// Train-only channel stddevs `[18]` (strictly `> 0`).
    pub norm_sd: Vec<f32>,
    /// 1..=8 independently trained seeds averaged at inference time.
    pub seeds: Vec<MicroTransformerSeedWeightsV1>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MicroTransformerPrediction {
    pub alpha_30s_bps: f32,
    pub alpha_2m_bps: f32,
    pub fair_alpha_bps: f32,
    pub log_vol_2m: f32,
    pub vol_2m_bps: f32,
}

#[derive(Debug, Clone)]
struct ForwardWork {
    h: [[f32; MICRO_D_MODEL]; MICRO_NUM_PATCHES],
    ln_buf: [[f32; MICRO_D_MODEL]; MICRO_NUM_PATCHES],
    qkv: [[f32; MICRO_D_MODEL * 3]; MICRO_NUM_PATCHES],
    attn_out: [[f32; MICRO_D_MODEL]; MICRO_NUM_PATCHES],
    ffn: [f32; MICRO_FFN_DIM],
    pooled: [f32; MICRO_HEAD_IN_DIM],
    head_hidden: [f32; MICRO_D_MODEL],
}

/// Reusable fixed-size workspace eliminating heap allocations on the inference hot path.
#[derive(Debug, Clone)]
pub struct MicroTransformerScratch {
    norm_seq: [[f32; MICRO_CHANNELS]; MICRO_SEQ_LEN],
    work: ForwardWork,
}

impl Default for MicroTransformerScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl MicroTransformerScratch {
    pub fn new() -> Self {
        Self {
            norm_seq: [[0.0; MICRO_CHANNELS]; MICRO_SEQ_LEN],
            work: ForwardWork {
                h: [[0.0; MICRO_D_MODEL]; MICRO_NUM_PATCHES],
                ln_buf: [[0.0; MICRO_D_MODEL]; MICRO_NUM_PATCHES],
                qkv: [[0.0; MICRO_D_MODEL * 3]; MICRO_NUM_PATCHES],
                attn_out: [[0.0; MICRO_D_MODEL]; MICRO_NUM_PATCHES],
                ffn: [0.0; MICRO_FFN_DIM],
                pooled: [0.0; MICRO_HEAD_IN_DIM],
                head_hidden: [0.0; MICRO_D_MODEL],
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct PreparedLayer {
    in_proj_w: Vec<f32>,
    in_proj_b: [f32; MICRO_D_MODEL * 3],
    out_proj_w: Vec<f32>,
    out_proj_b: [f32; MICRO_D_MODEL],
    linear1_w: Vec<f32>,
    linear1_b: [f32; MICRO_FFN_DIM],
    linear2_w: Vec<f32>,
    linear2_b: [f32; MICRO_D_MODEL],
    norm1_w: [f32; MICRO_D_MODEL],
    norm1_b: [f32; MICRO_D_MODEL],
    norm2_w: [f32; MICRO_D_MODEL],
    norm2_b: [f32; MICRO_D_MODEL],
}

#[derive(Debug, Clone, PartialEq)]
struct PreparedSeed {
    seed: u32,
    pos_emb: [[f32; MICRO_D_MODEL]; MICRO_NUM_PATCHES],
    patch_proj_w: Vec<f32>,
    patch_proj_b: [f32; MICRO_D_MODEL],
    patch_ln_w: [f32; MICRO_D_MODEL],
    patch_ln_b: [f32; MICRO_D_MODEL],
    layers: [PreparedLayer; MICRO_NUM_LAYERS],
    attn_pool_w: [f32; MICRO_D_MODEL],
    attn_pool_b: f32,
    head_0_w: Vec<f32>,
    head_0_b: [f32; MICRO_D_MODEL],
    head_ln_w: [f32; MICRO_D_MODEL],
    head_ln_b: [f32; MICRO_D_MODEL],
    head_out_w: [[f32; MICRO_D_MODEL]; MICRO_OUTPUT_DIM],
    head_out_b: [f32; MICRO_OUTPUT_DIM],
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedMicroTransformer30s2m {
    model_id: String,
    model_sha256: String,
    dataset_snapshot_digest: String,
    symbols: Vec<String>,
    norm_mu: [f32; MICRO_CHANNELS],
    norm_inv_sd: [f32; MICRO_CHANNELS],
    seeds: Vec<PreparedSeed>,
}

fn check_vec(name: &str, values: &[f32], expected_len: usize) -> Result<(), String> {
    if values.len() != expected_len {
        return Err(format!(
            "{name} length mismatch: expected {expected_len}, got {}",
            values.len()
        ));
    }
    if let Some((idx, v)) = values.iter().enumerate().find(|(_, v)| !v.is_finite()) {
        return Err(format!("{name}[{idx}] is non-finite ({v})"));
    }
    Ok(())
}

fn copy_array<const N: usize>(name: &str, values: &[f32]) -> Result<[f32; N], String> {
    check_vec(name, values, N)?;
    let mut out = [0.0_f32; N];
    out.copy_from_slice(values);
    Ok(out)
}

fn hash_f32_slice(hasher: &mut Sha256, values: &[f32]) {
    hasher.update((values.len() as u64).to_le_bytes());
    for &v in values {
        let canonical = if v == 0.0 { 0.0_f32 } else { v };
        hasher.update(canonical.to_le_bytes());
    }
}

fn hash_str(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

impl MicroTransformer30s2mV1 {
    /// Deterministic IEEE-754 little-endian digest over schema, metadata, normalization stats,
    /// and all seed tensors so Python and Rust verify identical bytes without JSON float drift.
    pub fn canonical_weights_sha256(&self) -> String {
        let mut h = Sha256::new();
        hash_str(&mut h, &self.schema_version);
        hash_str(&mut h, &self.model_id);
        hash_str(&mut h, &self.dataset_snapshot_digest);
        h.update((self.symbols.len() as u64).to_le_bytes());
        for sym in &self.symbols {
            hash_str(&mut h, sym);
        }
        hash_f32_slice(&mut h, &self.norm_mu);
        hash_f32_slice(&mut h, &self.norm_sd);
        h.update((self.seeds.len() as u64).to_le_bytes());
        for seed in &self.seeds {
            h.update(seed.seed.to_le_bytes());
            hash_f32_slice(&mut h, &seed.pos_emb);
            hash_f32_slice(&mut h, &seed.patch_proj_weight);
            hash_f32_slice(&mut h, &seed.patch_proj_bias);
            hash_f32_slice(&mut h, &seed.patch_ln_weight);
            hash_f32_slice(&mut h, &seed.patch_ln_bias);
            h.update((seed.layers.len() as u64).to_le_bytes());
            for layer in &seed.layers {
                hash_f32_slice(&mut h, &layer.self_attn_in_proj_weight);
                hash_f32_slice(&mut h, &layer.self_attn_in_proj_bias);
                hash_f32_slice(&mut h, &layer.self_attn_out_proj_weight);
                hash_f32_slice(&mut h, &layer.self_attn_out_proj_bias);
                hash_f32_slice(&mut h, &layer.linear1_weight);
                hash_f32_slice(&mut h, &layer.linear1_bias);
                hash_f32_slice(&mut h, &layer.linear2_weight);
                hash_f32_slice(&mut h, &layer.linear2_bias);
                hash_f32_slice(&mut h, &layer.norm1_weight);
                hash_f32_slice(&mut h, &layer.norm1_bias);
                hash_f32_slice(&mut h, &layer.norm2_weight);
                hash_f32_slice(&mut h, &layer.norm2_bias);
            }
            hash_f32_slice(&mut h, &seed.attn_pool_weight);
            let canonical_apb = if seed.attn_pool_bias == 0.0 {
                0.0_f32
            } else {
                seed.attn_pool_bias
            };
            h.update(canonical_apb.to_le_bytes());
            hash_f32_slice(&mut h, &seed.head_0_weight);
            hash_f32_slice(&mut h, &seed.head_0_bias);
            hash_f32_slice(&mut h, &seed.head_ln_weight);
            hash_f32_slice(&mut h, &seed.head_ln_bias);
            hash_f32_slice(&mut h, &seed.head_out_weight);
            hash_f32_slice(&mut h, &seed.head_out_bias);
        }
        let digest = h.finalize();
        let mut hex_out = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex_out, "{byte:02x}");
        }
        hex_out
    }

    pub fn from_json(raw: &str) -> Result<Self, String> {
        let model: Self = serde_json::from_str(raw)
            .map_err(|err| format!("failed to parse MicroTransformer30s2mV1 JSON: {err}"))?;
        let _ = model.prepare()?;
        Ok(model)
    }

    pub fn prepare(&self) -> Result<PreparedMicroTransformer30s2m, String> {
        if self.schema_version != MICRO_TRANSFORMER_SCHEMA_V1 {
            return Err(format!(
                "unsupported MicroTransformer schema_version '{}', expected '{MICRO_TRANSFORMER_SCHEMA_V1}'",
                self.schema_version
            ));
        }
        if self.model_id.trim().is_empty() {
            return Err("MicroTransformer model_id cannot be empty".to_string());
        }
        if !valid_sha256(&self.model_sha256) {
            return Err(format!(
                "MicroTransformer model_sha256 '{}' is not valid 64-char lowercase hex",
                self.model_sha256
            ));
        }
        if !valid_sha256(&self.dataset_snapshot_digest) {
            return Err(format!(
                "MicroTransformer dataset_snapshot_digest '{}' is not valid 64-char lowercase hex",
                self.dataset_snapshot_digest
            ));
        }
        if self.symbols.len() != MICRO_SYMBOL_COUNT {
            return Err(format!(
                "MicroTransformer symbols count must be {MICRO_SYMBOL_COUNT}, got {}",
                self.symbols.len()
            ));
        }
        let mut sym_seen = std::collections::HashSet::with_capacity(MICRO_SYMBOL_COUNT);
        for sym in &self.symbols {
            if sym.trim().is_empty()
                || *sym != sym.to_ascii_uppercase()
                || !sym_seen.insert(sym.as_str())
            {
                return Err(format!(
                    "invalid or duplicate MicroTransformer symbol '{sym}'"
                ));
            }
        }
        if !sym_seen.contains("BTCUSDT") {
            return Err("MicroTransformer symbols must include BTCUSDT anchor".to_string());
        }
        if self.seeds.is_empty() || self.seeds.len() > MICRO_MAX_SEEDS {
            return Err(format!(
                "MicroTransformer seed count must be in 1..={MICRO_MAX_SEEDS}, got {}",
                self.seeds.len()
            ));
        }

        let norm_mu = copy_array::<MICRO_CHANNELS>("norm_mu", &self.norm_mu)?;
        let norm_sd = copy_array::<MICRO_CHANNELS>("norm_sd", &self.norm_sd)?;
        let mut norm_inv_sd = [0.0_f32; MICRO_CHANNELS];
        for (idx, (&sd, inv)) in norm_sd.iter().zip(&mut norm_inv_sd).enumerate() {
            if sd <= 0.0 || !sd.is_finite() {
                return Err(format!("norm_sd[{idx}] must be finite and > 0, got {sd}"));
            }
            *inv = 1.0 / sd;
        }

        let mut prepared_seeds = Vec::with_capacity(self.seeds.len());
        let mut seed_ids = std::collections::HashSet::with_capacity(self.seeds.len());
        for (si, s) in self.seeds.iter().enumerate() {
            if !seed_ids.insert(s.seed) {
                return Err(format!("duplicate MicroTransformer seed {}", s.seed));
            }
            let prefix = format!("seeds[{si}]");
            check_vec(
                &format!("{prefix}.pos_emb"),
                &s.pos_emb,
                MICRO_NUM_PATCHES * MICRO_D_MODEL,
            )?;
            let mut pos_emb = [[0.0_f32; MICRO_D_MODEL]; MICRO_NUM_PATCHES];
            for (p, row) in pos_emb.iter_mut().enumerate() {
                row.copy_from_slice(&s.pos_emb[p * MICRO_D_MODEL..(p + 1) * MICRO_D_MODEL]);
            }
            check_vec(
                &format!("{prefix}.patch_proj_weight"),
                &s.patch_proj_weight,
                MICRO_D_MODEL * MICRO_PATCH_DIM,
            )?;
            let patch_proj_b = copy_array::<MICRO_D_MODEL>(
                &format!("{prefix}.patch_proj_bias"),
                &s.patch_proj_bias,
            )?;
            let patch_ln_w = copy_array::<MICRO_D_MODEL>(
                &format!("{prefix}.patch_ln_weight"),
                &s.patch_ln_weight,
            )?;
            let patch_ln_b =
                copy_array::<MICRO_D_MODEL>(&format!("{prefix}.patch_ln_bias"), &s.patch_ln_bias)?;

            if s.layers.len() != MICRO_NUM_LAYERS {
                return Err(format!(
                    "{prefix}.layers length must be {MICRO_NUM_LAYERS}, got {}",
                    s.layers.len()
                ));
            }
            let mut layers_vec = Vec::with_capacity(MICRO_NUM_LAYERS);
            for (li, layer) in s.layers.iter().enumerate() {
                let lp = format!("{prefix}.layers[{li}]");
                check_vec(
                    &format!("{lp}.self_attn_in_proj_weight"),
                    &layer.self_attn_in_proj_weight,
                    MICRO_D_MODEL * 3 * MICRO_D_MODEL,
                )?;
                let in_proj_b = copy_array::<{ MICRO_D_MODEL * 3 }>(
                    &format!("{lp}.self_attn_in_proj_bias"),
                    &layer.self_attn_in_proj_bias,
                )?;
                check_vec(
                    &format!("{lp}.self_attn_out_proj_weight"),
                    &layer.self_attn_out_proj_weight,
                    MICRO_D_MODEL * MICRO_D_MODEL,
                )?;
                let out_proj_b = copy_array::<MICRO_D_MODEL>(
                    &format!("{lp}.self_attn_out_proj_bias"),
                    &layer.self_attn_out_proj_bias,
                )?;
                check_vec(
                    &format!("{lp}.linear1_weight"),
                    &layer.linear1_weight,
                    MICRO_FFN_DIM * MICRO_D_MODEL,
                )?;
                let linear1_b = copy_array::<MICRO_FFN_DIM>(
                    &format!("{lp}.linear1_bias"),
                    &layer.linear1_bias,
                )?;
                check_vec(
                    &format!("{lp}.linear2_weight"),
                    &layer.linear2_weight,
                    MICRO_D_MODEL * MICRO_FFN_DIM,
                )?;
                let linear2_b = copy_array::<MICRO_D_MODEL>(
                    &format!("{lp}.linear2_bias"),
                    &layer.linear2_bias,
                )?;
                let norm1_w = copy_array::<MICRO_D_MODEL>(
                    &format!("{lp}.norm1_weight"),
                    &layer.norm1_weight,
                )?;
                let norm1_b =
                    copy_array::<MICRO_D_MODEL>(&format!("{lp}.norm1_bias"), &layer.norm1_bias)?;
                let norm2_w = copy_array::<MICRO_D_MODEL>(
                    &format!("{lp}.norm2_weight"),
                    &layer.norm2_weight,
                )?;
                let norm2_b =
                    copy_array::<MICRO_D_MODEL>(&format!("{lp}.norm2_bias"), &layer.norm2_bias)?;
                layers_vec.push(PreparedLayer {
                    in_proj_w: layer.self_attn_in_proj_weight.clone(),
                    in_proj_b,
                    out_proj_w: layer.self_attn_out_proj_weight.clone(),
                    out_proj_b,
                    linear1_w: layer.linear1_weight.clone(),
                    linear1_b,
                    linear2_w: layer.linear2_weight.clone(),
                    linear2_b,
                    norm1_w,
                    norm1_b,
                    norm2_w,
                    norm2_b,
                });
            }
            let layers: [PreparedLayer; MICRO_NUM_LAYERS] = layers_vec
                .try_into()
                .map_err(|_| "layer array conversion failed".to_string())?;

            let attn_pool_w = copy_array::<MICRO_D_MODEL>(
                &format!("{prefix}.attn_pool_weight"),
                &s.attn_pool_weight,
            )?;
            if !s.attn_pool_bias.is_finite() {
                return Err(format!("{prefix}.attn_pool_bias is non-finite"));
            }
            check_vec(
                &format!("{prefix}.head_0_weight"),
                &s.head_0_weight,
                MICRO_D_MODEL * MICRO_HEAD_IN_DIM,
            )?;
            let head_0_b =
                copy_array::<MICRO_D_MODEL>(&format!("{prefix}.head_0_bias"), &s.head_0_bias)?;
            let head_ln_w = copy_array::<MICRO_D_MODEL>(
                &format!("{prefix}.head_ln_weight"),
                &s.head_ln_weight,
            )?;
            let head_ln_b =
                copy_array::<MICRO_D_MODEL>(&format!("{prefix}.head_ln_bias"), &s.head_ln_bias)?;
            check_vec(
                &format!("{prefix}.head_out_weight"),
                &s.head_out_weight,
                MICRO_OUTPUT_DIM * MICRO_D_MODEL,
            )?;
            let mut head_out_w = [[0.0_f32; MICRO_D_MODEL]; MICRO_OUTPUT_DIM];
            for (o, row) in head_out_w.iter_mut().enumerate() {
                row.copy_from_slice(&s.head_out_weight[o * MICRO_D_MODEL..(o + 1) * MICRO_D_MODEL]);
            }
            let head_out_b = copy_array::<MICRO_OUTPUT_DIM>(
                &format!("{prefix}.head_out_bias"),
                &s.head_out_bias,
            )?;

            prepared_seeds.push(PreparedSeed {
                seed: s.seed,
                pos_emb,
                patch_proj_w: s.patch_proj_weight.clone(),
                patch_proj_b,
                patch_ln_w,
                patch_ln_b,
                layers,
                attn_pool_w,
                attn_pool_b: s.attn_pool_bias,
                head_0_w: s.head_0_weight.clone(),
                head_0_b,
                head_ln_w,
                head_ln_b,
                head_out_w,
                head_out_b,
            });
        }

        let computed_sha = self.canonical_weights_sha256();
        if computed_sha != self.model_sha256 {
            return Err(format!(
                "MicroTransformer model_sha256 mismatch: declared {}, computed {computed_sha}",
                self.model_sha256
            ));
        }

        Ok(PreparedMicroTransformer30s2m {
            model_id: self.model_id.clone(),
            model_sha256: self.model_sha256.clone(),
            dataset_snapshot_digest: self.dataset_snapshot_digest.clone(),
            symbols: self.symbols.clone(),
            norm_mu,
            norm_inv_sd,
            seeds: prepared_seeds,
        })
    }
}

#[inline]
fn silu_f32(x: f32) -> f32 {
    x / (1.0 + (-x).exp())
}

/// Pure-Rust `erf(x)` via Abramowitz & Stegun 7.1.26 in `f64` (max absolute error `<= 1.5e-7`,
/// well within FP32 precision) matching PyTorch `nn.GELU(approximate='none')`.
#[inline]
fn erf_f64(x: f64) -> f64 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let ax = x.abs();
    let t = 1.0 / (1.0 + 0.3275911 * ax);
    let poly = t
        * (0.254829592
            + t * (-0.284496736 + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429))));
    sign * (1.0 - poly * (-ax * ax).exp())
}

#[inline]
fn gelu_f32(x: f32) -> f32 {
    let xd = f64::from(x);
    (0.5 * xd * (1.0 + erf_f64(xd * std::f64::consts::FRAC_1_SQRT_2))) as f32
}

#[inline]
fn layer_norm_64(
    input: &[f32; MICRO_D_MODEL],
    weight: &[f32; MICRO_D_MODEL],
    bias: &[f32; MICRO_D_MODEL],
    out: &mut [f32; MICRO_D_MODEL],
) {
    let mut sum = 0.0_f64;
    for &x in input {
        sum += f64::from(x);
    }
    let mean = sum / (MICRO_D_MODEL as f64);
    let mut var_sum = 0.0_f64;
    for &x in input {
        let d = f64::from(x) - mean;
        var_sum += d * d;
    }
    let inv_std = 1.0 / (var_sum / (MICRO_D_MODEL as f64) + LAYER_NORM_EPS).sqrt();
    for i in 0..MICRO_D_MODEL {
        let norm = (f64::from(input[i]) - mean) * inv_std;
        out[i] = (norm * f64::from(weight[i]) + f64::from(bias[i])) as f32;
    }
}

#[inline]
fn dot_slice(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let mut s0 = 0.0_f32;
    let mut s1 = 0.0_f32;
    let mut s2 = 0.0_f32;
    let mut s3 = 0.0_f32;
    let (ca, ra) = a.as_chunks::<4>();
    let (cb, rb) = b.as_chunks::<4>();
    for (xa, xb) in ca.iter().zip(cb.iter()) {
        s0 += xa[0] * xb[0];
        s1 += xa[1] * xb[1];
        s2 += xa[2] * xb[2];
        s3 += xa[3] * xb[3];
    }
    let mut rem = (s0 + s1) + (s2 + s3);
    for (&x, &y) in ra.iter().zip(rb.iter()) {
        rem += x * y;
    }
    rem
}

impl PreparedSeed {
    fn forward(
        &self,
        norm_seq: &[[f32; MICRO_CHANNELS]; MICRO_SEQ_LEN],
        sc: &mut ForwardWork,
    ) -> [f32; MICRO_OUTPUT_DIM] {
        // 1. Patch projection: 12 patches of (5 * 18 = 90) -> Linear(90, 64) -> LayerNorm(64) -> SiLU + pos_emb
        let mut patch_flat = [0.0_f32; MICRO_PATCH_DIM];
        let mut proj_tmp = [0.0_f32; MICRO_D_MODEL];
        for p in 0..MICRO_NUM_PATCHES {
            for k in 0..MICRO_PATCH_LEN {
                let dst = k * MICRO_CHANNELS;
                patch_flat[dst..dst + MICRO_CHANNELS]
                    .copy_from_slice(&norm_seq[p * MICRO_PATCH_LEN + k]);
            }
            for (o, dst) in proj_tmp.iter_mut().enumerate() {
                let row = &self.patch_proj_w[o * MICRO_PATCH_DIM..(o + 1) * MICRO_PATCH_DIM];
                *dst = dot_slice(row, &patch_flat) + self.patch_proj_b[o];
            }
            layer_norm_64(&proj_tmp, &self.patch_ln_w, &self.patch_ln_b, &mut sc.h[p]);
            for o in 0..MICRO_D_MODEL {
                sc.h[p][o] = silu_f32(sc.h[p][o]) + self.pos_emb[p][o];
            }
        }

        // 2. Two Pre-LN TransformerEncoderLayer blocks
        for layer in &self.layers {
            // 2a. Pre-LN + QKV projection for all 12 patches
            for p in 0..MICRO_NUM_PATCHES {
                layer_norm_64(&sc.h[p], &layer.norm1_w, &layer.norm1_b, &mut sc.ln_buf[p]);
                for o in 0..(MICRO_D_MODEL * 3) {
                    let row = &layer.in_proj_w[o * MICRO_D_MODEL..(o + 1) * MICRO_D_MODEL];
                    sc.qkv[p][o] = dot_slice(row, &sc.ln_buf[p]) + layer.in_proj_b[o];
                }
            }

            // 2b. 4-head scaled dot-product self-attention
            for p in 0..MICRO_NUM_PATCHES {
                sc.attn_out[p].fill(0.0);
            }
            for head in 0..MICRO_NUM_HEADS {
                let h_off = head * MICRO_HEAD_DIM;
                let k_off = MICRO_D_MODEL + h_off;
                let v_off = MICRO_D_MODEL * 2 + h_off;
                for qi in 0..MICRO_NUM_PATCHES {
                    let q_vec = &sc.qkv[qi][h_off..h_off + MICRO_HEAD_DIM];
                    let mut scores = [0.0_f32; MICRO_NUM_PATCHES];
                    let mut max_s = f32::NEG_INFINITY;
                    for (kj, score) in scores.iter_mut().enumerate() {
                        let k_vec = &sc.qkv[kj][k_off..k_off + MICRO_HEAD_DIM];
                        let s = dot_slice(q_vec, k_vec) * ATTN_SCALE;
                        *score = s;
                        if s > max_s {
                            max_s = s;
                        }
                    }
                    let mut exp_sum = 0.0_f32;
                    for s in &mut scores {
                        *s = (*s - max_s).exp();
                        exp_sum += *s;
                    }
                    let inv_sum = 1.0 / exp_sum;
                    let out_slice = &mut sc.attn_out[qi][h_off..h_off + MICRO_HEAD_DIM];
                    for (kj, &score) in scores.iter().enumerate() {
                        let w = score * inv_sum;
                        let v_vec = &sc.qkv[kj][v_off..v_off + MICRO_HEAD_DIM];
                        for d in 0..MICRO_HEAD_DIM {
                            out_slice[d] = w.mul_add(v_vec[d], out_slice[d]);
                        }
                    }
                }
            }

            // 2c. Attention output projection + residual
            for p in 0..MICRO_NUM_PATCHES {
                for o in 0..MICRO_D_MODEL {
                    let row = &layer.out_proj_w[o * MICRO_D_MODEL..(o + 1) * MICRO_D_MODEL];
                    sc.h[p][o] += dot_slice(row, &sc.attn_out[p]) + layer.out_proj_b[o];
                }
            }

            // 2d. Pre-LN + FFN (Linear 64->128 + GELU + Linear 128->64) + residual
            for p in 0..MICRO_NUM_PATCHES {
                layer_norm_64(&sc.h[p], &layer.norm2_w, &layer.norm2_b, &mut sc.ln_buf[p]);
                for f in 0..MICRO_FFN_DIM {
                    let row = &layer.linear1_w[f * MICRO_D_MODEL..(f + 1) * MICRO_D_MODEL];
                    sc.ffn[f] = gelu_f32(dot_slice(row, &sc.ln_buf[p]) + layer.linear1_b[f]);
                }
                for o in 0..MICRO_D_MODEL {
                    let row = &layer.linear2_w[o * MICRO_FFN_DIM..(o + 1) * MICRO_FFN_DIM];
                    sc.h[p][o] += dot_slice(row, &sc.ffn) + layer.linear2_b[o];
                }
            }
        }

        // 3. Attention pooling over 12 patches concatenated with final causal patch h[11]
        let mut pool_scores = [0.0_f32; MICRO_NUM_PATCHES];
        let mut max_p = f32::NEG_INFINITY;
        for (p, score) in pool_scores.iter_mut().enumerate() {
            let s = dot_slice(&self.attn_pool_w, &sc.h[p]) + self.attn_pool_b;
            *score = s;
            if s > max_p {
                max_p = s;
            }
        }
        let mut p_sum = 0.0_f32;
        for s in &mut pool_scores {
            *s = (*s - max_p).exp();
            p_sum += *s;
        }
        let inv_p = 1.0 / p_sum;
        sc.pooled[..MICRO_D_MODEL].fill(0.0);
        for (p, &score) in pool_scores.iter().enumerate() {
            let w = score * inv_p;
            for d in 0..MICRO_D_MODEL {
                sc.pooled[d] = w.mul_add(sc.h[p][d], sc.pooled[d]);
            }
        }
        sc.pooled[MICRO_D_MODEL..MICRO_HEAD_IN_DIM].copy_from_slice(&sc.h[MICRO_NUM_PATCHES - 1]);

        // 4. MLP head: Linear(128, 64) -> LayerNorm(64) -> SiLU -> Linear(64, 3)
        let mut h0_raw = [0.0_f32; MICRO_D_MODEL];
        for (o, dst) in h0_raw.iter_mut().enumerate() {
            let row = &self.head_0_w[o * MICRO_HEAD_IN_DIM..(o + 1) * MICRO_HEAD_IN_DIM];
            *dst = dot_slice(row, &sc.pooled) + self.head_0_b[o];
        }
        layer_norm_64(
            &h0_raw,
            &self.head_ln_w,
            &self.head_ln_b,
            &mut sc.head_hidden,
        );
        for x in &mut sc.head_hidden {
            *x = silu_f32(*x);
        }

        let mut out = [0.0_f32; MICRO_OUTPUT_DIM];
        for (o, dst) in out.iter_mut().enumerate() {
            *dst = dot_slice(&self.head_out_w[o], &sc.head_hidden) + self.head_out_b[o];
        }
        out[0] *= RETURN_BPS_SCALE;
        out[1] *= RETURN_BPS_SCALE;
        out
    }
}

impl PreparedMicroTransformer30s2m {
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    pub fn model_sha256(&self) -> &str {
        &self.model_sha256
    }

    pub fn dataset_snapshot_digest(&self) -> &str {
        &self.dataset_snapshot_digest
    }

    pub fn symbols(&self) -> &[String] {
        &self.symbols
    }

    pub fn seed_count(&self) -> usize {
        self.seeds.len()
    }

    /// Runs zero-allocation inference on already-normalized `(60 x 18)` inputs clipped to `[-6, 6]`.
    pub fn predict_normalized_with_scratch(
        &self,
        norm_seq: &[[f32; MICRO_CHANNELS]; MICRO_SEQ_LEN],
        scratch: &mut MicroTransformerScratch,
    ) -> MicroTransformerPrediction {
        let mut acc = [0.0_f64; MICRO_OUTPUT_DIM];
        for seed in &self.seeds {
            let pred = seed.forward(norm_seq, &mut scratch.work);
            acc[0] += f64::from(pred[0]);
            acc[1] += f64::from(pred[1]);
            acc[2] += f64::from(pred[2]);
        }
        let inv_n = 1.0 / (self.seeds.len() as f64);
        let alpha_30s_bps = (acc[0] * inv_n) as f32;
        let alpha_2m_bps = (acc[1] * inv_n) as f32;
        let log_vol_2m = (acc[2] * inv_n) as f32;
        let fair_alpha_bps =
            MICRO_FAIR_ALPHA_W_30S * alpha_30s_bps + MICRO_FAIR_ALPHA_W_2M * alpha_2m_bps;
        let vol_2m_bps = log_vol_2m.clamp(0.0, 6.0).exp_m1();
        MicroTransformerPrediction {
            alpha_30s_bps,
            alpha_2m_bps,
            fair_alpha_bps,
            log_vol_2m,
            vol_2m_bps,
        }
    }

    /// Standardizes raw `(60 x 18)` channels using frozen train-only `(norm_mu, norm_sd)`, clips
    /// to `[-6, 6]` (replacing non-finite entries with `0.0`), and runs zero-allocation inference.
    pub fn predict_raw_with_scratch(
        &self,
        raw_seq: &[[f32; MICRO_CHANNELS]; MICRO_SEQ_LEN],
        scratch: &mut MicroTransformerScratch,
    ) -> MicroTransformerPrediction {
        for (t, raw_row) in raw_seq.iter().enumerate() {
            for (c, &raw) in raw_row.iter().enumerate() {
                let clean = if raw.is_finite() { raw } else { 0.0 };
                let z = (clean - self.norm_mu[c]) * self.norm_inv_sd[c];
                scratch.norm_seq[t][c] = z.clamp(-MICRO_NORM_CLIP, MICRO_NORM_CLIP);
            }
        }
        let mut acc = [0.0_f64; MICRO_OUTPUT_DIM];
        for seed in &self.seeds {
            let pred = seed.forward(&scratch.norm_seq, &mut scratch.work);
            acc[0] += f64::from(pred[0]);
            acc[1] += f64::from(pred[1]);
            acc[2] += f64::from(pred[2]);
        }
        let inv_n = 1.0 / (self.seeds.len() as f64);
        let alpha_30s_bps = (acc[0] * inv_n) as f32;
        let alpha_2m_bps = (acc[1] * inv_n) as f32;
        let log_vol_2m = (acc[2] * inv_n) as f32;
        let fair_alpha_bps =
            MICRO_FAIR_ALPHA_W_30S * alpha_30s_bps + MICRO_FAIR_ALPHA_W_2M * alpha_2m_bps;
        let vol_2m_bps = log_vol_2m.clamp(0.0, 6.0).exp_m1();
        MicroTransformerPrediction {
            alpha_30s_bps,
            alpha_2m_bps,
            fair_alpha_bps,
            log_vol_2m,
            vol_2m_bps,
        }
    }
}

/// Configuration for Avellaneda-Stoikov passive quote skewing and toxic-side pulling using
/// [`MicroTransformerPrediction`]. Shared by sub-100ms passive MM and passive-entry overlays.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PassiveQuoteSkewConfig {
    pub base_half_spread_bps: f64,
    pub k_alpha: f64,
    pub gamma_inv_bps: f64,
    pub vol_spread_coeff: f64,
    pub bid_pull_threshold_bps: f64,
    pub ask_pull_threshold_bps: f64,
    pub max_alpha_clip_bps: f64,
    pub min_vol_floor_bps: f64,
    pub max_spread_bps: f64,
}

impl Default for PassiveQuoteSkewConfig {
    fn default() -> Self {
        Self {
            base_half_spread_bps: 2.5,
            k_alpha: 1.2,
            gamma_inv_bps: 6.0,
            vol_spread_coeff: 0.05,
            bid_pull_threshold_bps: 3.0,
            ask_pull_threshold_bps: 3.0,
            max_alpha_clip_bps: 30.0,
            min_vol_floor_bps: 5.0,
            max_spread_bps: 25.0,
        }
    }
}

impl PassiveQuoteSkewConfig {
    pub fn validate(&self) -> Result<(), String> {
        let non_neg = [
            ("base_half_spread_bps", self.base_half_spread_bps),
            ("k_alpha", self.k_alpha),
            ("gamma_inv_bps", self.gamma_inv_bps),
            ("vol_spread_coeff", self.vol_spread_coeff),
        ];
        for (name, v) in non_neg {
            if !v.is_finite() || v < 0.0 {
                return Err(format!("{name} must be finite and >= 0, got {v}"));
            }
        }
        let pos = [
            ("bid_pull_threshold_bps", self.bid_pull_threshold_bps),
            ("ask_pull_threshold_bps", self.ask_pull_threshold_bps),
            ("max_alpha_clip_bps", self.max_alpha_clip_bps),
            ("min_vol_floor_bps", self.min_vol_floor_bps),
            ("max_spread_bps", self.max_spread_bps),
        ];
        for (name, v) in pos {
            if !v.is_finite() || v <= 0.0 {
                return Err(format!("{name} must be finite and > 0, got {v}"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PassiveQuoteSkewDecision {
    pub bid_price: Option<f64>,
    pub ask_price: Option<f64>,
    pub pull_bid: bool,
    pub pull_ask: bool,
    pub skew_bps: f64,
    pub half_spread_bps: f64,
    pub fair_alpha_bps: f64,
}

/// Computes strictly post-only skewed passive bid/ask quotes (`bid <= bid1`, `ask >= ask1`) and
/// toxic-side pull flags from a [`MicroTransformerPrediction`] and current L1 top-of-book.
/// Returns `None` (fail-closed) when L1 quotes or prediction are invalid or spread exceeds cap.
pub fn compute_passive_quote_skew(
    pred: MicroTransformerPrediction,
    bid1: f64,
    ask1: f64,
    inventory_frac: f64,
    cfg: PassiveQuoteSkewConfig,
) -> Option<PassiveQuoteSkewDecision> {
    if !(bid1.is_finite()
        && ask1.is_finite()
        && bid1 > 0.0
        && ask1 >= bid1
        && inventory_frac.is_finite()
        && pred.fair_alpha_bps.is_finite()
        && pred.vol_2m_bps.is_finite())
    {
        return None;
    }
    let mid = 0.5 * (bid1 + ask1);
    let spread_bps = 1e4 * (ask1 - bid1) / mid;
    if !spread_bps.is_finite() || spread_bps > cfg.max_spread_bps {
        return None;
    }

    let al = f64::from(pred.fair_alpha_bps).clamp(-cfg.max_alpha_clip_bps, cfg.max_alpha_clip_bps);
    let vol = f64::from(pred.vol_2m_bps).max(cfg.min_vol_floor_bps);
    let q_frac = inventory_frac.clamp(-1.5, 1.5);

    let skew_bps = cfg.k_alpha * al - cfg.gamma_inv_bps * q_frac;
    let half_spread_bps = cfg
        .base_half_spread_bps
        .max(0.5 * spread_bps + cfg.vol_spread_coeff * vol);

    let pull_bid = al <= -cfg.bid_pull_threshold_bps;
    let pull_ask = al >= cfg.ask_pull_threshold_bps;

    let bid_price = if pull_bid {
        None
    } else {
        let raw = mid * (1.0 + (skew_bps - half_spread_bps) * 1e-4);
        let clamped = raw.min(bid1);
        (clamped.is_finite() && clamped > 0.0).then_some(clamped)
    };
    let ask_price = if pull_ask {
        None
    } else {
        let raw = mid * (1.0 + (skew_bps + half_spread_bps) * 1e-4);
        let clamped = raw.max(ask1);
        (clamped.is_finite() && clamped > 0.0).then_some(clamped)
    };

    Some(PassiveQuoteSkewDecision {
        bid_price,
        ask_price,
        pull_bid,
        pull_ask,
        skew_bps,
        half_spread_bps,
        fair_alpha_bps: al,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MicroToxicityMode {
    /// Observational-only telemetry: never suppresses entries or cancels resting orders.
    Shadow,
    /// Active passive-entry protection: suppresses toxic entry bids and cancels resting entry
    /// bids sub-second when `fair_alpha_bps <= -bid_pull_threshold_bps`. Never blocks exits.
    ActiveBidGuard,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MicroToxicityGuardConfig {
    pub mode: MicroToxicityMode,
    pub bid_pull_threshold_bps: f64,
    pub ask_pull_threshold_bps: f64,
    pub min_eval_interval_ms: i64,
    pub require_full_warmup: bool,
}

impl Default for MicroToxicityGuardConfig {
    fn default() -> Self {
        Self {
            mode: MicroToxicityMode::Shadow,
            bid_pull_threshold_bps: DEFAULT_BID_PULL_THRESHOLD_BPS,
            ask_pull_threshold_bps: DEFAULT_ASK_PULL_THRESHOLD_BPS,
            min_eval_interval_ms: DEFAULT_MIN_EVAL_INTERVAL_MS,
            require_full_warmup: true,
        }
    }
}

impl MicroToxicityGuardConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !self.bid_pull_threshold_bps.is_finite()
            || self.bid_pull_threshold_bps <= 0.0
            || self.bid_pull_threshold_bps > 100.0
        {
            return Err(format!(
                "micro_toxicity.bid_pull_threshold_bps={} must be in (0, 100]",
                self.bid_pull_threshold_bps
            ));
        }
        if !self.ask_pull_threshold_bps.is_finite()
            || self.ask_pull_threshold_bps <= 0.0
            || self.ask_pull_threshold_bps > 100.0
        {
            return Err(format!(
                "micro_toxicity.ask_pull_threshold_bps={} must be in (0, 100]",
                self.ask_pull_threshold_bps
            ));
        }
        if !(MIN_ALLOWED_EVAL_INTERVAL_MS..=MAX_ALLOWED_EVAL_INTERVAL_MS)
            .contains(&self.min_eval_interval_ms)
        {
            return Err(format!(
                "micro_toxicity.min_eval_interval_ms={} must be in [{MIN_ALLOWED_EVAL_INTERVAL_MS}, {MAX_ALLOWED_EVAL_INTERVAL_MS}]",
                self.min_eval_interval_ms
            ));
        }
        Ok(())
    }
}
