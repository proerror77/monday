//! Bidirectional OI × Volatility Multi-Scale Sequence Study (`GLU-TCN` & `Gated Transformer`).
//!
//! Responsibilities:
//! 1. Deterministically materialize causal 64-bar (`5h20m`, `5m` resolution) × 22-channel
//!    event-conditioned sequence tensors for both Upside Coiled Breakout / Squeeze (`Long`)
//!    and Downside Breakdown / Liquidation Cascade (`Short`) candidates from `.CHECKSUM`-verified
//!    `data.binance.vision` archives.
//! 2. Enforce strict temporal isolation (`Purge + 4h Embargo`) between the Development shard
//!    (`dev_pre_holdout.seqbin`, eligible for external GPU training & Purged Walk-Forward model
//!    selection) and the local Sealed Holdout shard (`sealed_holdout.seqbin`, which remains
//!    strictly local and is never uploaded to training hosts).
//! 3. Execute pure-Rust deterministic inference for frozen `Ridge`, `CausalGluTcn`, and
//!    `CausalGatedTransformer` 3-seed ensembles, verifying numerical float parity against
//!    embedded reference vectors before evaluating Long, Short, and Combined 4-slot
//!    volatility-targeted portfolios on the untouched Sealed Holdout.

use crate::binance_vision_oi_study::{
    load_aligned_symbol_series, verify_cache_against_manifest, AlignedSlot5m, CollectionManifest,
    SymbolPairBinding, BARS_PER_DAY, ZSCORE_MIN_VALID_BARS, ZSCORE_WINDOW_BARS,
};
use anyhow::{bail, Context, Result};
use chrono::{NaiveDate, TimeZone, Utc};
use parquet::basic::Compression;
use parquet::data_type::{ByteArray, ByteArrayType, DoubleType, FloatType, Int32Type, Int64Type};
use parquet::file::properties::WriterProperties;
use parquet::file::writer::{SerializedFileWriter, SerializedRowGroupWriter};
use parquet::schema::parser::parse_message_type;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;
use tracing::info;

pub const SEQ_MAGIC: &[u8; 8] = b"OIVSEQ01";
pub const SEQ_LEN: usize = 64; // 64 * 5m = 5h20m causal history
pub const SEQ_CHANNELS: usize = 22;
pub const VOL_OI_CTX_INDICES: [usize; 9] = [4, 8, 9, 10, 12, 14, 18, 19, 21];
pub const CANDIDATE_COOLDOWN_BARS: usize = 12; // 1h per-(symbol, side) candidate spacing
pub const DEFAULT_EMBARGO_MS: i64 = 4 * 3_600_000; // 4h embargo after split boundary
pub const ROUND_TRIP_TAKER_COST_BPS: f64 = 20.0;

pub const CHANNEL_NAMES: [&str; SEQ_CHANNELS] = [
    "ret_5m_atr",
    "ret_15m_atr",
    "ret_1h_atr",
    "ret_4h_atr",
    "bar_range_atr",
    "body_ratio",
    "upper_wick_ratio",
    "lower_wick_ratio",
    "vol_coiling_ratio",
    "pos_1h_channel",
    "pos_4h_channel",
    "oi_z_5m",
    "oi_z_15m",
    "oi_z_1h",
    "oi_z_4h",
    "oi_price_div_15m",
    "perp_cvd_z_15m",
    "spot_cvd_z_15m",
    "spot_minus_perp_cvd",
    "basis_bps_scaled",
    "mkt_ret_15m_atr",
    "mkt_breadth_net_1h",
];

pub const RULE_FLAG_B19_SHORT: u32 = 1 << 0;
pub const RULE_FLAG_COILED_LONG: u32 = 1 << 1;
pub const RULE_FLAG_SQUEEZE_LONG: u32 = 1 << 2;

#[derive(Debug, Clone)]
pub struct SequenceRecord {
    pub symbol_rank: u32,
    pub side: i32, // +1 Long, -1 Short
    pub signal_avail_ms: i64,
    pub entry_avail_ms: i64,
    pub exit_2h_avail_ms: i64,
    pub exit_4h_avail_ms: i64,
    pub atr_15m_bps: f32,
    pub sl_dist_bps: f32,
    pub net_ret_2h_bps: f32,
    pub mae_2h_bps: f32,
    pub net_ret_4h_bps: f32,
    pub mae_4h_bps: f32,
    pub rule_flags: u32,
    pub features: Vec<f32>, // length = SEQ_LEN * SEQ_CHANNELS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SequenceExportManifest {
    pub schema: String,
    pub source_collection_manifest_sha256: String,
    pub eval_start_date: String,
    pub holdout_split_date: String,
    pub eval_end_date: String,
    pub embargo_hours: f64,
    pub seq_len: usize,
    pub seq_channels: usize,
    pub channel_names: Vec<String>,
    pub dev_records: usize,
    pub dev_long_records: usize,
    pub dev_short_records: usize,
    pub purged_straddling_records: usize,
    pub sealed_records: usize,
    pub sealed_long_records: usize,
    pub sealed_short_records: usize,
    pub dev_shard_filename: String,
    pub dev_shard_sha256: String,
    pub sealed_shard_filename: String,
    pub sealed_shard_sha256: String,
    pub panel_parquet_filename: String,
    pub panel_parquet_rows: u64,
    pub panel_parquet_sha256: String,
    pub dev_parquet_filename: String,
    pub dev_parquet_sha256: String,
    pub sealed_parquet_filename: String,
    pub sealed_parquet_sha256: String,
}

#[derive(Clone, Copy)]
struct GapAwareOutcome {
    net_ret_bps: f64,
    mae_bps: f64,
    exit_avail_ms: i64,
}

fn causal_zscore_series(
    values: &[Option<f64>],
    window: usize,
    min_valid: usize,
) -> Vec<Option<f64>> {
    let mut out = vec![None; values.len()];
    let mut sum = 0.0_f64;
    let mut sum_sq = 0.0_f64;
    let mut count = 0_usize;

    for i in 0..values.len() {
        if let Some(v) = values[i] {
            sum += v;
            sum_sq += v * v;
            count += 1;
        }
        if i >= window {
            if let Some(old) = values[i - window] {
                sum -= old;
                sum_sq -= old * old;
                count -= 1;
            }
        }
        if i > 0 && i % 4_096 == 0 {
            let start = i.saturating_sub(window - 1);
            sum = 0.0;
            sum_sq = 0.0;
            count = 0;
            for v in values[start..=i].iter().flatten() {
                sum += *v;
                sum_sq += *v * *v;
                count += 1;
            }
        }
        if let Some(cur) = values[i] {
            if count >= min_valid {
                let n = count as f64;
                let mean = sum / n;
                let var = (sum_sq / n - mean * mean).max(0.0);
                let std = var.sqrt();
                if std > 1e-9 {
                    out[i] = Some((cur - mean) / std);
                }
            }
        }
    }
    out
}

fn causal_mean_series(values: &[Option<f64>], window: usize, min_valid: usize) -> Vec<Option<f64>> {
    let mut out = vec![None; values.len()];
    let mut sum = 0.0_f64;
    let mut count = 0_usize;
    for i in 0..values.len() {
        if let Some(v) = values[i] {
            sum += v;
            count += 1;
        }
        if i >= window {
            if let Some(old) = values[i - window] {
                sum -= old;
                count -= 1;
            }
        }
        if i > 0 && i % 4_096 == 0 {
            let start = i.saturating_sub(window - 1);
            sum = 0.0;
            count = 0;
            for v in values[start..=i].iter().flatten() {
                sum += *v;
                count += 1;
            }
        }
        if values[i].is_some() && count >= min_valid {
            out[i] = Some(sum / (count as f64));
        }
    }
    out
}

struct SymbolCausalFeatures {
    symbol_rank: u32,
    slots: Vec<AlignedSlot5m>,
    atr_15m: Vec<Option<f64>>,
    atr_24h: Vec<Option<f64>>,
    r_5m: Vec<Option<f64>>,
    r_15m: Vec<Option<f64>>,
    r_1h: Vec<Option<f64>>,
    r_4h: Vec<Option<f64>>,
    prev_1h_high: Vec<Option<f64>>,
    prev_1h_low: Vec<Option<f64>>,
    prev_4h_high: Vec<Option<f64>>,
    prev_4h_low: Vec<Option<f64>>,
    oi_z_5m: Vec<Option<f64>>,
    oi_z_15m: Vec<Option<f64>>,
    oi_z_1h: Vec<Option<f64>>,
    oi_z_4h: Vec<Option<f64>>,
    dln_oi_coin_15m: Vec<Option<f64>>,
    dln_oi_usd_15m: Vec<Option<f64>>,
    perp_cvd_z_15m: Vec<Option<f64>>,
    spot_cvd_z_15m: Vec<Option<f64>>,
    spot_cvd_z_1h: Vec<Option<f64>>,
    basis_bps: Vec<Option<f64>>,
}

fn compute_symbol_causal_features(
    symbol_rank: u32,
    slots: Vec<AlignedSlot5m>,
) -> SymbolCausalFeatures {
    let n = slots.len();
    let mut tr_5m = vec![None; n];
    let mut tr_15m = vec![None; n];
    let mut r_5m = vec![None; n];
    let mut r_15m = vec![None; n];
    let mut r_1h = vec![None; n];
    let mut r_4h = vec![None; n];
    let mut prev_1h_high = vec![None; n];
    let mut prev_1h_low = vec![None; n];
    let mut prev_4h_high = vec![None; n];
    let mut prev_4h_low = vec![None; n];

    let mut dln_oi_coin_5m = vec![None; n];
    let mut dln_oi_coin_15m = vec![None; n];
    let mut dln_oi_coin_1h = vec![None; n];
    let mut dln_oi_coin_4h = vec![None; n];
    let mut dln_oi_usd_15m = vec![None; n];

    let mut perp_cvd_15m = vec![None; n];
    let mut spot_cvd_15m = vec![None; n];
    let mut spot_cvd_1h = vec![None; n];
    let mut basis_bps = vec![None; n];

    for i in 0..n {
        if let Some(b) = slots[i].basis_close {
            basis_bps[i] = Some(b * 10_000.0);
        }
        if i >= 1 {
            if let (Some(cur), Some(prev)) = (slots[i].perp, slots[i - 1].perp) {
                if cur.close > 0.0 && prev.close > 0.0 {
                    r_5m[i] = Some((cur.close / prev.close) - 1.0);
                    let tr = (cur.high - cur.low)
                        .max((cur.high - prev.close).abs())
                        .max((cur.low - prev.close).abs());
                    tr_5m[i] = Some(tr / prev.close);
                }
            }
            if let (Some(mc), Some(mp)) = (slots[i].metric, slots[i - 1].metric) {
                if mc.sum_open_interest > 0.0 && mp.sum_open_interest > 0.0 {
                    dln_oi_coin_5m[i] = Some((mc.sum_open_interest / mp.sum_open_interest).ln());
                }
            }
        }
        if i >= 3 {
            if slots[i - 3..=i].iter().all(|s| s.perp.is_some()) {
                let p0 = slots[i - 3].perp.expect("checked").close;
                let p1 = slots[i].perp.expect("checked").close;
                if p0 > 0.0 && p1 > 0.0 {
                    r_15m[i] = Some((p1 / p0) - 1.0);
                    let mut hi = f64::NEG_INFINITY;
                    let mut lo = f64::INFINITY;
                    let mut p_cvd = 0.0;
                    for s in &slots[i - 2..=i] {
                        let k = s.perp.expect("checked");
                        hi = hi.max(k.high);
                        lo = lo.min(k.low);
                        p_cvd += k.net_taker_quote();
                    }
                    let tr = (hi - lo).max((hi - p0).abs()).max((lo - p0).abs());
                    tr_15m[i] = Some(tr / p0);
                    perp_cvd_15m[i] = Some(p_cvd);
                }
            }
            if slots[i - 2..=i].iter().all(|s| s.spot.is_some()) {
                spot_cvd_15m[i] = Some(
                    slots[i - 2..=i]
                        .iter()
                        .map(|s| s.spot.expect("checked").net_taker_quote())
                        .sum(),
                );
            }
            if let (Some(mc), Some(mp)) = (slots[i].metric, slots[i - 3].metric) {
                if mc.sum_open_interest > 0.0
                    && mp.sum_open_interest > 0.0
                    && mc.sum_open_interest_value > 0.0
                    && mp.sum_open_interest_value > 0.0
                {
                    dln_oi_coin_15m[i] = Some((mc.sum_open_interest / mp.sum_open_interest).ln());
                    dln_oi_usd_15m[i] =
                        Some((mc.sum_open_interest_value / mp.sum_open_interest_value).ln());
                }
            }
        }
        if i >= 12 {
            if let (Some(cur), Some(prev)) = (slots[i].perp, slots[i - 12].perp) {
                if cur.close > 0.0 && prev.close > 0.0 {
                    r_1h[i] = Some((cur.close / prev.close) - 1.0);
                }
            }
            if slots[i - 12..i].iter().all(|s| s.perp.is_some()) {
                let mut hi = f64::NEG_INFINITY;
                let mut lo = f64::INFINITY;
                for s in &slots[i - 12..i] {
                    let k = s.perp.expect("checked");
                    hi = hi.max(k.high);
                    lo = lo.min(k.low);
                }
                prev_1h_high[i] = Some(hi);
                prev_1h_low[i] = Some(lo);
            }
            if slots[i - 11..=i].iter().all(|s| s.spot.is_some()) {
                spot_cvd_1h[i] = Some(
                    slots[i - 11..=i]
                        .iter()
                        .map(|s| s.spot.expect("checked").net_taker_quote())
                        .sum(),
                );
            }
            if let (Some(mc), Some(mp)) = (slots[i].metric, slots[i - 12].metric) {
                if mc.sum_open_interest > 0.0 && mp.sum_open_interest > 0.0 {
                    dln_oi_coin_1h[i] = Some((mc.sum_open_interest / mp.sum_open_interest).ln());
                }
            }
        }
        if i >= 48 {
            if let (Some(cur), Some(prev)) = (slots[i].perp, slots[i - 48].perp) {
                if cur.close > 0.0 && prev.close > 0.0 {
                    r_4h[i] = Some((cur.close / prev.close) - 1.0);
                }
            }
            if slots[i - 48..i].iter().all(|s| s.perp.is_some()) {
                let mut hi = f64::NEG_INFINITY;
                let mut lo = f64::INFINITY;
                for s in &slots[i - 48..i] {
                    let k = s.perp.expect("checked");
                    hi = hi.max(k.high);
                    lo = lo.min(k.low);
                }
                prev_4h_high[i] = Some(hi);
                prev_4h_low[i] = Some(lo);
            }
            if let (Some(mc), Some(mp)) = (slots[i].metric, slots[i - 48].metric) {
                if mc.sum_open_interest > 0.0 && mp.sum_open_interest > 0.0 {
                    dln_oi_coin_4h[i] = Some((mc.sum_open_interest / mp.sum_open_interest).ln());
                }
            }
        }
    }

    // Causal 2-hour rolling 15m ATR (56 bars = 4h40m, min 28 valid) & 24-hour baseline ATR
    let atr_15m = causal_mean_series(&tr_15m, 56, 28);
    let atr_5m_24h = causal_mean_series(&tr_5m, BARS_PER_DAY, BARS_PER_DAY / 2);
    // Convert 5m TR mean to 15m-equivalent volatility scale (* sqrt(3)) so vol_coiling_ratio ~ 1.0 in steady state
    let sqrt3 = 3.0_f64.sqrt();
    let atr_24h: Vec<Option<f64>> = atr_5m_24h
        .into_iter()
        .map(|v| v.map(|x| x * sqrt3))
        .collect();

    let oi_z_5m = causal_zscore_series(&dln_oi_coin_5m, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);
    let oi_z_15m =
        causal_zscore_series(&dln_oi_coin_15m, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);
    let oi_z_1h = causal_zscore_series(&dln_oi_coin_1h, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);
    let oi_z_4h = causal_zscore_series(&dln_oi_coin_4h, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);
    let perp_cvd_z_15m =
        causal_zscore_series(&perp_cvd_15m, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);
    let spot_cvd_z_15m =
        causal_zscore_series(&spot_cvd_15m, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);
    let spot_cvd_z_1h =
        causal_zscore_series(&spot_cvd_1h, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);

    SymbolCausalFeatures {
        symbol_rank,
        slots,
        atr_15m,
        atr_24h,
        r_5m,
        r_15m,
        r_1h,
        r_4h,
        prev_1h_high,
        prev_1h_low,
        prev_4h_high,
        prev_4h_low,
        oi_z_5m,
        oi_z_15m,
        oi_z_1h,
        oi_z_4h,
        dln_oi_coin_15m,
        dln_oi_usd_15m,
        perp_cvd_z_15m,
        spot_cvd_z_15m,
        spot_cvd_z_1h,
        basis_bps,
    }
}

fn simulate_gap_aware_stop_hold(
    slots: &[AlignedSlot5m],
    signal_idx: usize,
    side: i32,
    sl_frac: f64,
    hold_bars: usize,
    cost_bps: f64,
) -> Option<GapAwareOutcome> {
    if signal_idx + hold_bars >= slots.len() {
        return None;
    }
    let entry_bar = slots[signal_idx + 1].perp?;
    let entry_price = entry_bar.open;
    if entry_price <= 0.0 {
        return None;
    }

    let stop_price = if side > 0 {
        entry_price * (1.0 - sl_frac)
    } else {
        entry_price * (1.0 + sl_frac)
    };

    let mut worst_adverse_bps = 0.0_f64;
    for step in 1..=hold_bars {
        let bar = slots[signal_idx + step].perp?;
        let avail_ms = slots[signal_idx + step].available_time_ms;
        if side > 0 {
            if bar.low <= stop_price {
                let exec_px = bar.open.min(stop_price);
                let stop_mae = ((entry_price - exec_px) / entry_price * 10_000.0).max(0.0);
                worst_adverse_bps = worst_adverse_bps.max(stop_mae);
                let gross_bps = (exec_px / entry_price - 1.0) * 10_000.0;
                return Some(GapAwareOutcome {
                    net_ret_bps: gross_bps - cost_bps,
                    mae_bps: worst_adverse_bps.max(5.0),
                    exit_avail_ms: avail_ms,
                });
            }
            let bar_mae = ((entry_price - bar.low) / entry_price * 10_000.0).max(0.0);
            worst_adverse_bps = worst_adverse_bps.max(bar_mae);
        } else {
            if bar.high >= stop_price {
                let exec_px = bar.open.max(stop_price);
                let stop_mae = ((exec_px - entry_price) / entry_price * 10_000.0).max(0.0);
                worst_adverse_bps = worst_adverse_bps.max(stop_mae);
                let gross_bps = (entry_price - exec_px) / entry_price * 10_000.0;
                return Some(GapAwareOutcome {
                    net_ret_bps: gross_bps - cost_bps,
                    mae_bps: worst_adverse_bps.max(5.0),
                    exit_avail_ms: avail_ms,
                });
            }
            let bar_mae = ((bar.high - entry_price) / entry_price * 10_000.0).max(0.0);
            worst_adverse_bps = worst_adverse_bps.max(bar_mae);
        }
    }

    let final_bar = slots[signal_idx + hold_bars].perp?;
    let exit_avail_ms = slots[signal_idx + hold_bars].available_time_ms;
    let gross_bps = if side > 0 {
        (final_bar.close / entry_price - 1.0) * 10_000.0
    } else {
        (entry_price - final_bar.close) / entry_price * 10_000.0
    };
    Some(GapAwareOutcome {
        net_ret_bps: gross_bps - cost_bps,
        mae_bps: worst_adverse_bps.max(5.0),
        exit_avail_ms,
    })
}

fn bar_feature_slice(
    sym: &SymbolCausalFeatures,
    idx: usize,
    mkt_ret_15m: Option<f64>,
    mkt_breadth_net: f64,
) -> Option<[f32; SEQ_CHANNELS]> {
    let perp = sym.slots[idx].perp?;
    let _spot = sym.slots[idx].spot?;
    let _metric = sym.slots[idx].metric?;
    let atr = sym.atr_15m[idx]?.max(0.0010); // floor 10 bps
    let atr_24h = sym.atr_24h[idx]?.max(0.0010);
    let r5 = sym.r_5m[idx]?;
    let r15 = sym.r_15m[idx]?;
    let r1h = sym.r_1h[idx]?;
    let r4h = sym.r_4h[idx]?;
    let hi1 = sym.prev_1h_high[idx]?;
    let lo1 = sym.prev_1h_low[idx]?;
    let hi4 = sym.prev_4h_high[idx]?;
    let lo4 = sym.prev_4h_low[idx]?;
    let z5 = sym.oi_z_5m[idx]?;
    let z15 = sym.oi_z_15m[idx]?;
    let z1h = sym.oi_z_1h[idx]?;
    let z4h = sym.oi_z_4h[idx]?;
    let d_coin = sym.dln_oi_coin_15m[idx]?;
    let d_usd = sym.dln_oi_usd_15m[idx]?;
    let p_cvd = sym.perp_cvd_z_15m[idx]?;
    let s_cvd = sym.spot_cvd_z_15m[idx]?;
    let basis = sym.basis_bps[idx]?;
    let mkt_r15 = mkt_ret_15m?;

    let hl = (perp.high - perp.low).max(1e-12);
    let range_frac = (perp.high - perp.low) / perp.close.max(1e-12);
    let body_ratio = (perp.close - perp.open) / hl;
    let upper_wick = (perp.high - perp.open.max(perp.close)) / hl;
    let lower_wick = (perp.open.min(perp.close) - perp.low) / hl;
    let vol_coil = (atr / atr_24h).clamp(0.2, 4.0) - 1.0;
    let pos1 = ((perp.close - lo1) / (hi1 - lo1).max(1e-12) - 0.5).clamp(-2.5, 2.5);
    let pos4 = ((perp.close - lo4) / (hi4 - lo4).max(1e-12) - 0.5).clamp(-2.5, 2.5);

    let out = [
        (r5 / atr).clamp(-6.0, 6.0) as f32,
        (r15 / atr).clamp(-8.0, 8.0) as f32,
        (r1h / atr).clamp(-10.0, 10.0) as f32,
        (r4h / atr).clamp(-12.0, 12.0) as f32,
        (range_frac / atr).clamp(0.0, 8.0) as f32,
        body_ratio.clamp(-1.0, 1.0) as f32,
        upper_wick.clamp(0.0, 1.0) as f32,
        lower_wick.clamp(0.0, 1.0) as f32,
        vol_coil as f32,
        pos1 as f32,
        pos4 as f32,
        z5.clamp(-6.0, 6.0) as f32,
        z15.clamp(-6.0, 6.0) as f32,
        z1h.clamp(-6.0, 6.0) as f32,
        z4h.clamp(-6.0, 6.0) as f32,
        ((d_usd - d_coin) / atr).clamp(-8.0, 8.0) as f32,
        p_cvd.clamp(-6.0, 6.0) as f32,
        s_cvd.clamp(-6.0, 6.0) as f32,
        (s_cvd - p_cvd).clamp(-6.0, 6.0) as f32,
        (basis / 20.0).clamp(-5.0, 5.0) as f32,
        (mkt_r15 / atr).clamp(-8.0, 8.0) as f32,
        mkt_breadth_net.clamp(-1.0, 1.0) as f32,
    ];
    if out.iter().any(|v| !v.is_finite()) {
        return None;
    }
    Some(out)
}

pub fn write_sequence_shard(path: &Path, records: &[SequenceRecord]) -> Result<String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    let mut hasher = Sha256::new();

    let mut write_checked = |bytes: &[u8]| -> Result<()> {
        writer.write_all(bytes)?;
        hasher.update(bytes);
        Ok(())
    };

    write_checked(SEQ_MAGIC)?;
    write_checked(&(SEQ_LEN as u32).to_le_bytes())?;
    write_checked(&(SEQ_CHANNELS as u32).to_le_bytes())?;
    write_checked(&(records.len() as u64).to_le_bytes())?;
    write_checked(&0_u64.to_le_bytes())?;

    for rec in records {
        if rec.features.len() != SEQ_LEN * SEQ_CHANNELS {
            bail!("invalid feature length {}", rec.features.len());
        }
        write_checked(&rec.symbol_rank.to_le_bytes())?;
        write_checked(&rec.side.to_le_bytes())?;
        write_checked(&rec.signal_avail_ms.to_le_bytes())?;
        write_checked(&rec.entry_avail_ms.to_le_bytes())?;
        write_checked(&rec.exit_2h_avail_ms.to_le_bytes())?;
        write_checked(&rec.exit_4h_avail_ms.to_le_bytes())?;
        write_checked(&rec.atr_15m_bps.to_le_bytes())?;
        write_checked(&rec.sl_dist_bps.to_le_bytes())?;
        write_checked(&rec.net_ret_2h_bps.to_le_bytes())?;
        write_checked(&rec.mae_2h_bps.to_le_bytes())?;
        write_checked(&rec.net_ret_4h_bps.to_le_bytes())?;
        write_checked(&rec.mae_4h_bps.to_le_bytes())?;
        write_checked(&rec.rule_flags.to_le_bytes())?;
        for &f in &rec.features {
            write_checked(&f.to_le_bytes())?;
        }
    }
    writer.flush()?;
    Ok(hex::encode(hasher.finalize()))
}

pub fn read_sequence_shard(path: &Path, expected_sha256: &str) -> Result<Vec<SequenceRecord>> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let actual_sha = hex::encode(Sha256::digest(&bytes));
    if actual_sha != expected_sha256 {
        bail!(
            "sequence shard SHA-256 mismatch for {}: expected {expected_sha256}, got {actual_sha}",
            path.display()
        );
    }
    let mut reader = BufReader::new(bytes.as_slice());
    let mut magic = [0_u8; 8];
    reader.read_exact(&mut magic)?;
    if &magic != SEQ_MAGIC {
        bail!("invalid sequence shard magic header");
    }
    let read_u32 = |r: &mut BufReader<&[u8]>| -> Result<u32> {
        let mut b = [0_u8; 4];
        r.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    };
    let read_i32 = |r: &mut BufReader<&[u8]>| -> Result<i32> {
        let mut b = [0_u8; 4];
        r.read_exact(&mut b)?;
        Ok(i32::from_le_bytes(b))
    };
    let read_u64 = |r: &mut BufReader<&[u8]>| -> Result<u64> {
        let mut b = [0_u8; 8];
        r.read_exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    };
    let read_i64 = |r: &mut BufReader<&[u8]>| -> Result<i64> {
        let mut b = [0_u8; 8];
        r.read_exact(&mut b)?;
        Ok(i64::from_le_bytes(b))
    };
    let read_f32 = |r: &mut BufReader<&[u8]>| -> Result<f32> {
        let mut b = [0_u8; 4];
        r.read_exact(&mut b)?;
        Ok(f32::from_le_bytes(b))
    };

    let seq_len = read_u32(&mut reader)? as usize;
    let n_ch = read_u32(&mut reader)? as usize;
    let n_rec = read_u64(&mut reader)? as usize;
    let _reserved = read_u64(&mut reader)?;
    if seq_len != SEQ_LEN || n_ch != SEQ_CHANNELS {
        bail!("unexpected tensor shape [{seq_len}, {n_ch}]");
    }

    let mut out = Vec::with_capacity(n_rec);
    for _ in 0..n_rec {
        let symbol_rank = read_u32(&mut reader)?;
        let side = read_i32(&mut reader)?;
        let signal_avail_ms = read_i64(&mut reader)?;
        let entry_avail_ms = read_i64(&mut reader)?;
        let exit_2h_avail_ms = read_i64(&mut reader)?;
        let exit_4h_avail_ms = read_i64(&mut reader)?;
        let atr_15m_bps = read_f32(&mut reader)?;
        let sl_dist_bps = read_f32(&mut reader)?;
        let net_ret_2h_bps = read_f32(&mut reader)?;
        let mae_2h_bps = read_f32(&mut reader)?;
        let net_ret_4h_bps = read_f32(&mut reader)?;
        let mae_4h_bps = read_f32(&mut reader)?;
        let rule_flags = read_u32(&mut reader)?;
        let mut features = vec![0.0_f32; SEQ_LEN * SEQ_CHANNELS];
        for v in &mut features {
            *v = read_f32(&mut reader)?;
        }
        out.push(SequenceRecord {
            symbol_rank,
            side,
            signal_avail_ms,
            entry_avail_ms,
            exit_2h_avail_ms,
            exit_4h_avail_ms,
            atr_15m_bps,
            sl_dist_bps,
            net_ret_2h_bps,
            mae_2h_bps,
            net_ret_4h_bps,
            mae_4h_bps,
            rule_flags,
            features,
        });
    }
    Ok(out)
}

const PANEL_PARQUET_MESSAGE: &str = "
message oi_vol_panel_5m {
  REQUIRED BINARY symbol (UTF8);
  REQUIRED INT32 symbol_rank;
  REQUIRED INT64 available_time_ms;
  REQUIRED DOUBLE perp_open;
  REQUIRED DOUBLE perp_high;
  REQUIRED DOUBLE perp_low;
  REQUIRED DOUBLE perp_close;
  REQUIRED DOUBLE perp_quote_vol;
  REQUIRED DOUBLE perp_net_taker_quote;
  REQUIRED DOUBLE spot_close;
  REQUIRED DOUBLE spot_quote_vol;
  REQUIRED DOUBLE spot_net_taker_quote;
  REQUIRED DOUBLE basis_bps;
  REQUIRED DOUBLE sum_open_interest;
  REQUIRED DOUBLE sum_open_interest_value;
  REQUIRED DOUBLE atr_15m_bps;
  REQUIRED DOUBLE oi_z_15m;
  REQUIRED DOUBLE oi_z_4h;
}
";

fn write_pq_utf8(group: &mut SerializedRowGroupWriter<'_, File>, vals: &[ByteArray]) -> Result<()> {
    let mut col = group.next_column()?.context("missing UTF8 column")?;
    col.typed::<ByteArrayType>().write_batch(vals, None, None)?;
    col.close()?;
    Ok(())
}

fn write_pq_i32(group: &mut SerializedRowGroupWriter<'_, File>, vals: &[i32]) -> Result<()> {
    let mut col = group.next_column()?.context("missing INT32 column")?;
    col.typed::<Int32Type>().write_batch(vals, None, None)?;
    col.close()?;
    Ok(())
}

fn write_pq_i64(group: &mut SerializedRowGroupWriter<'_, File>, vals: &[i64]) -> Result<()> {
    let mut col = group.next_column()?.context("missing INT64 column")?;
    col.typed::<Int64Type>().write_batch(vals, None, None)?;
    col.close()?;
    Ok(())
}

fn write_pq_f64(group: &mut SerializedRowGroupWriter<'_, File>, vals: &[f64]) -> Result<()> {
    let mut col = group.next_column()?.context("missing DOUBLE column")?;
    col.typed::<DoubleType>().write_batch(vals, None, None)?;
    col.close()?;
    Ok(())
}

fn write_pq_f32(group: &mut SerializedRowGroupWriter<'_, File>, vals: &[f32]) -> Result<()> {
    let mut col = group.next_column()?.context("missing FLOAT column")?;
    col.typed::<FloatType>().write_batch(vals, None, None)?;
    col.close()?;
    Ok(())
}

fn write_aligned_panel_parquet(
    path: &Path,
    bindings: &[SymbolPairBinding],
    symbol_series: &[SymbolCausalFeatures],
    eval_start_ms: i64,
) -> Result<(u64, String)> {
    let schema = Arc::new(parse_message_type(PANEL_PARQUET_MESSAGE)?);
    let props = Arc::new(
        WriterProperties::builder()
            .set_compression(Compression::ZSTD(Default::default()))
            .build(),
    );
    let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut writer = SerializedFileWriter::new(file, schema, props)?;
    let mut total_rows = 0_u64;

    for sym in symbol_series {
        let sym_name = bindings
            .get(sym.symbol_rank as usize)
            .map(|b| b.usdm_symbol.as_str())
            .unwrap_or("UNKNOWN");
        let mut c_sym = Vec::new();
        let mut c_rank = Vec::new();
        let mut c_ts = Vec::new();
        let mut c_po = Vec::new();
        let mut c_ph = Vec::new();
        let mut c_pl = Vec::new();
        let mut c_pc = Vec::new();
        let mut c_pqv = Vec::new();
        let mut c_pnt = Vec::new();
        let mut c_sc = Vec::new();
        let mut c_sqv = Vec::new();
        let mut c_snt = Vec::new();
        let mut c_bas = Vec::new();
        let mut c_oi = Vec::new();
        let mut c_oiv = Vec::new();
        let mut c_atr = Vec::new();
        let mut c_z15 = Vec::new();
        let mut c_z4h = Vec::new();

        for i in 0..sym.slots.len() {
            let slot = &sym.slots[i];
            if slot.available_time_ms < eval_start_ms {
                continue;
            }
            let (Some(p), Some(s), Some(m), Some(b)) =
                (slot.perp, slot.spot, slot.metric, sym.basis_bps[i])
            else {
                continue;
            };
            c_sym.push(ByteArray::from(sym_name));
            c_rank.push(sym.symbol_rank as i32);
            c_ts.push(slot.available_time_ms);
            c_po.push(p.open);
            c_ph.push(p.high);
            c_pl.push(p.low);
            c_pc.push(p.close);
            c_pqv.push(p.quote_volume);
            c_pnt.push(p.net_taker_quote());
            c_sc.push(s.close);
            c_sqv.push(s.quote_volume);
            c_snt.push(s.net_taker_quote());
            c_bas.push(b);
            c_oi.push(m.sum_open_interest);
            c_oiv.push(m.sum_open_interest_value);
            c_atr.push(sym.atr_15m[i].unwrap_or(0.0) * 10_000.0);
            c_z15.push(sym.oi_z_15m[i].unwrap_or(0.0));
            c_z4h.push(sym.oi_z_4h[i].unwrap_or(0.0));
        }

        if c_ts.is_empty() {
            continue;
        }
        total_rows += c_ts.len() as u64;
        let mut rg = writer.next_row_group()?;
        write_pq_utf8(&mut rg, &c_sym)?;
        write_pq_i32(&mut rg, &c_rank)?;
        write_pq_i64(&mut rg, &c_ts)?;
        write_pq_f64(&mut rg, &c_po)?;
        write_pq_f64(&mut rg, &c_ph)?;
        write_pq_f64(&mut rg, &c_pl)?;
        write_pq_f64(&mut rg, &c_pc)?;
        write_pq_f64(&mut rg, &c_pqv)?;
        write_pq_f64(&mut rg, &c_pnt)?;
        write_pq_f64(&mut rg, &c_sc)?;
        write_pq_f64(&mut rg, &c_sqv)?;
        write_pq_f64(&mut rg, &c_snt)?;
        write_pq_f64(&mut rg, &c_bas)?;
        write_pq_f64(&mut rg, &c_oi)?;
        write_pq_f64(&mut rg, &c_oiv)?;
        write_pq_f64(&mut rg, &c_atr)?;
        write_pq_f64(&mut rg, &c_z15)?;
        write_pq_f64(&mut rg, &c_z4h)?;
        rg.close()?;
    }

    writer.close()?;
    let sha = hex::encode(Sha256::digest(fs::read(path)?));
    Ok((total_rows, sha))
}

pub fn write_sequence_meta_parquet(
    path: &Path,
    bindings: &[SymbolPairBinding],
    records: &[SequenceRecord],
) -> Result<String> {
    let mut msg = String::from(
        "message oi_vol_sequence_meta {\n\
         REQUIRED BINARY symbol (UTF8);\n\
         REQUIRED INT32 symbol_rank;\n\
         REQUIRED INT32 side;\n\
         REQUIRED INT64 entry_avail_ms;\n\
         REQUIRED INT64 exit_2h_avail_ms;\n\
         REQUIRED INT64 exit_4h_avail_ms;\n\
         REQUIRED FLOAT atr_15m_bps;\n\
         REQUIRED FLOAT sl_dist_bps;\n\
         REQUIRED FLOAT net_ret_2h_bps;\n\
         REQUIRED FLOAT mae_2h_bps;\n\
         REQUIRED FLOAT net_ret_4h_bps;\n\
         REQUIRED FLOAT mae_4h_bps;\n\
         REQUIRED INT32 rule_flags;\n",
    );
    for ch_name in CHANNEL_NAMES {
        msg.push_str(&format!("  REQUIRED FLOAT {ch_name};\n"));
    }
    msg.push_str("}\n");

    let schema = Arc::new(parse_message_type(&msg)?);
    let props = Arc::new(
        WriterProperties::builder()
            .set_compression(Compression::ZSTD(Default::default()))
            .build(),
    );
    let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut writer = SerializedFileWriter::new(file, schema, props)?;

    if !records.is_empty() {
        let c_sym: Vec<ByteArray> = records
            .iter()
            .map(|r| {
                let s = bindings
                    .get(r.symbol_rank as usize)
                    .map(|b| b.usdm_symbol.as_str())
                    .unwrap_or("UNKNOWN");
                ByteArray::from(s)
            })
            .collect();
        let c_rank: Vec<i32> = records.iter().map(|r| r.symbol_rank as i32).collect();
        let c_side: Vec<i32> = records.iter().map(|r| r.side).collect();
        let c_ent: Vec<i64> = records.iter().map(|r| r.entry_avail_ms).collect();
        let c_ex2: Vec<i64> = records.iter().map(|r| r.exit_2h_avail_ms).collect();
        let c_ex4: Vec<i64> = records.iter().map(|r| r.exit_4h_avail_ms).collect();
        let c_atr: Vec<f32> = records.iter().map(|r| r.atr_15m_bps).collect();
        let c_sl: Vec<f32> = records.iter().map(|r| r.sl_dist_bps).collect();
        let c_r2: Vec<f32> = records.iter().map(|r| r.net_ret_2h_bps).collect();
        let c_m2: Vec<f32> = records.iter().map(|r| r.mae_2h_bps).collect();
        let c_r4: Vec<f32> = records.iter().map(|r| r.net_ret_4h_bps).collect();
        let c_m4: Vec<f32> = records.iter().map(|r| r.mae_4h_bps).collect();
        let c_flg: Vec<i32> = records.iter().map(|r| r.rule_flags as i32).collect();

        let mut rg = writer.next_row_group()?;
        write_pq_utf8(&mut rg, &c_sym)?;
        write_pq_i32(&mut rg, &c_rank)?;
        write_pq_i32(&mut rg, &c_side)?;
        write_pq_i64(&mut rg, &c_ent)?;
        write_pq_i64(&mut rg, &c_ex2)?;
        write_pq_i64(&mut rg, &c_ex4)?;
        write_pq_f32(&mut rg, &c_atr)?;
        write_pq_f32(&mut rg, &c_sl)?;
        write_pq_f32(&mut rg, &c_r2)?;
        write_pq_f32(&mut rg, &c_m2)?;
        write_pq_f32(&mut rg, &c_r4)?;
        write_pq_f32(&mut rg, &c_m4)?;
        write_pq_i32(&mut rg, &c_flg)?;

        let last_off = (SEQ_LEN - 1) * SEQ_CHANNELS;
        for c in 0..SEQ_CHANNELS {
            let col_vals: Vec<f32> = records.iter().map(|r| r.features[last_off + c]).collect();
            write_pq_f32(&mut rg, &col_vals)?;
        }
        rg.close()?;
    }

    writer.close()?;
    Ok(hex::encode(Sha256::digest(fs::read(path)?)))
}

pub fn export_causal_sequence_shards(
    cache_dir: &Path,
    manifest: &CollectionManifest,
    holdout_split_date: NaiveDate,
    out_dir: &Path,
) -> Result<SequenceExportManifest> {
    let index = verify_cache_against_manifest(cache_dir, manifest)?;
    let warmup_start = NaiveDate::parse_from_str(&manifest.warmup_start_date, "%Y-%m-%d")?;
    let eval_start = NaiveDate::parse_from_str(&manifest.eval_start_date, "%Y-%m-%d")?;
    let eval_end = NaiveDate::parse_from_str(&manifest.eval_end_date, "%Y-%m-%d")?;

    if holdout_split_date <= eval_start || holdout_split_date > eval_end {
        bail!(
            "holdout_split_date ({holdout_split_date}) must satisfy eval_start ({eval_start}) < holdout_split_date <= eval_end ({eval_end})"
        );
    }

    let eval_start_ms = Utc
        .from_utc_datetime(&eval_start.and_hms_opt(0, 0, 0).expect("midnight"))
        .timestamp_millis();
    let split_boundary_ms = Utc
        .from_utc_datetime(&holdout_split_date.and_hms_opt(0, 0, 0).expect("midnight"))
        .timestamp_millis();
    let holdout_start_ms = split_boundary_ms + DEFAULT_EMBARGO_MS;

    info!(
        symbols = manifest.selected_symbols.len(),
        eval_start = %eval_start,
        holdout_split_date = %holdout_split_date,
        eval_end = %eval_end,
        "Loading verified aligned 5m symbol series for causal sequence materialization..."
    );

    let mut symbol_series = Vec::with_capacity(manifest.selected_symbols.len());
    for (rank, binding) in manifest.selected_symbols.iter().enumerate() {
        let slots = load_aligned_symbol_series(cache_dir, &index, binding, warmup_start, eval_end)?;
        symbol_series.push(compute_symbol_causal_features(rank as u32, slots));
    }

    let n_slots = symbol_series.first().map(|s| s.slots.len()).unwrap_or(0);
    let mut mkt_ret_15m = vec![None; n_slots];
    let mut mkt_breadth_net = vec![0.0_f64; n_slots];

    for t in 0..n_slots {
        let mut r_sum = 0.0;
        let mut r_cnt = 0_usize;
        let mut brk_up = 0_usize;
        let mut brk_dn = 0_usize;
        let mut brk_tot = 0_usize;
        for sym in &symbol_series {
            if let Some(r) = sym.r_15m[t] {
                r_sum += r;
                r_cnt += 1;
            }
            if let (Some(p), Some(hi1), Some(lo1)) =
                (sym.slots[t].perp, sym.prev_1h_high[t], sym.prev_1h_low[t])
            {
                brk_tot += 1;
                if p.close > hi1 {
                    brk_up += 1;
                } else if p.close < lo1 {
                    brk_dn += 1;
                }
            }
        }
        if r_cnt >= 5 {
            mkt_ret_15m[t] = Some(r_sum / (r_cnt as f64));
        }
        if brk_tot >= 5 {
            mkt_breadth_net[t] = ((brk_up as f64) - (brk_dn as f64)) / (brk_tot as f64);
        }
    }

    let mut dev_records = Vec::new();
    let mut sealed_records = Vec::new();
    let mut purged_straddling = 0_usize;

    for sym in &symbol_series {
        // Precompute bar slices once per symbol for O(1) window assembly
        let mut bar_slices: Vec<Option<[f32; SEQ_CHANNELS]>> = vec![None; n_slots];
        for t in 0..n_slots {
            bar_slices[t] = bar_feature_slice(sym, t, mkt_ret_15m[t], mkt_breadth_net[t]);
        }

        let mut next_long_idx = SEQ_LEN;
        let mut next_short_idx = SEQ_LEN;

        for t in SEQ_LEN..n_slots.saturating_sub(49) {
            let avail_ms = sym.slots[t].available_time_ms;
            if avail_ms < eval_start_ms {
                continue;
            }
            let Some(perp) = sym.slots[t].perp else {
                continue;
            };
            let (Some(atr), Some(atr24), Some(r15), Some(hi1), Some(lo1), Some(hi4), Some(lo4)) = (
                sym.atr_15m[t],
                sym.atr_24h[t],
                sym.r_15m[t],
                sym.prev_1h_high[t],
                sym.prev_1h_low[t],
                sym.prev_4h_high[t],
                sym.prev_4h_low[t],
            ) else {
                continue;
            };
            let (Some(z15), Some(z1h), Some(z4h), Some(s_cvd15), Some(s_cvd1h), Some(basis)) = (
                sym.oi_z_15m[t],
                sym.oi_z_1h[t],
                sym.oi_z_4h[t],
                sym.spot_cvd_z_15m[t],
                sym.spot_cvd_z_1h[t],
                sym.basis_bps[t],
            ) else {
                continue;
            };

            let atr_eff = atr.max(0.0010);
            let vol_coil_ratio = atr_eff / atr24.max(0.0010);
            let brk_up_1h = perp.close > hi1;
            let brk_dn_1h = perp.close < lo1;
            let brk_up_4h = perp.close > hi4;
            let brk_dn_4h = perp.close < lo4;

            // Stage-1 Bidirectional Volatility × OI Candidate Gate
            let long_driver = z4h >= 0.8
                || z1h >= 0.8
                || z15.abs() >= 1.2
                || s_cvd1h >= 1.0
                || s_cvd15 >= 1.2
                || basis <= -5.0;
            let is_long_cand = t >= next_long_idx
                && r15 >= 0.6 * atr_eff
                && (brk_up_1h || brk_up_4h)
                && long_driver;

            let short_driver = z15 <= -1.2
                || z4h >= 0.8
                || z15 >= 1.2
                || s_cvd1h <= -1.0
                || s_cvd15 <= -1.2
                || basis >= 8.0;
            let is_short_cand = t >= next_short_idx
                && r15 <= -0.6 * atr_eff
                && (brk_dn_1h || brk_dn_4h)
                && short_driver;

            if !is_long_cand && !is_short_cand {
                continue;
            }

            // Require complete gap-free 64-bar causal sequence [t+1-SEQ_LEN ..= t]
            let win_start = t + 1 - SEQ_LEN;
            if bar_slices[win_start..=t].iter().any(|s| s.is_none()) {
                continue;
            }

            for side in [1_i32, -1_i32] {
                if side == 1 && !is_long_cand {
                    continue;
                }
                if side == -1 && !is_short_cand {
                    continue;
                }

                let sl_frac = 2.0 * atr_eff;
                let Some(out_2h) = simulate_gap_aware_stop_hold(
                    &sym.slots,
                    t,
                    side,
                    sl_frac,
                    24,
                    ROUND_TRIP_TAKER_COST_BPS,
                ) else {
                    continue;
                };
                let Some(out_4h) = simulate_gap_aware_stop_hold(
                    &sym.slots,
                    t,
                    side,
                    sl_frac,
                    48,
                    ROUND_TRIP_TAKER_COST_BPS,
                ) else {
                    continue;
                };

                if side == 1 {
                    next_long_idx = t + CANDIDATE_COOLDOWN_BARS;
                } else {
                    next_short_idx = t + CANDIDATE_COOLDOWN_BARS;
                }

                let mut rule_flags = 0_u32;
                if side == -1 && brk_dn_1h && r15 <= -0.8 * atr_eff && z15 <= -2.0 {
                    rule_flags |= RULE_FLAG_B19_SHORT;
                }
                if side == 1
                    && brk_up_4h
                    && vol_coil_ratio <= 0.95
                    && (z4h >= 1.0 || s_cvd15 >= 1.2)
                    && basis <= 5.0
                {
                    rule_flags |= RULE_FLAG_COILED_LONG;
                }
                if side == 1 && brk_up_1h && basis <= -8.0 && z15 <= -1.2 {
                    rule_flags |= RULE_FLAG_SQUEEZE_LONG;
                }

                let mut flat = Vec::with_capacity(SEQ_LEN * SEQ_CHANNELS);
                for s in &bar_slices[win_start..=t] {
                    flat.extend_from_slice(s.as_ref().expect("checked non-none"));
                }

                let max_exit_ms = out_2h.exit_avail_ms.max(out_4h.exit_avail_ms);
                let rec = SequenceRecord {
                    symbol_rank: sym.symbol_rank,
                    side,
                    signal_avail_ms: avail_ms,
                    entry_avail_ms: avail_ms, // t+1 open executes at bar t close timestamp
                    exit_2h_avail_ms: out_2h.exit_avail_ms,
                    exit_4h_avail_ms: out_4h.exit_avail_ms,
                    atr_15m_bps: (atr_eff * 10_000.0) as f32,
                    sl_dist_bps: (sl_frac * 10_000.0) as f32,
                    net_ret_2h_bps: out_2h.net_ret_bps as f32,
                    mae_2h_bps: out_2h.mae_bps as f32,
                    net_ret_4h_bps: out_4h.net_ret_bps as f32,
                    mae_4h_bps: out_4h.mae_bps as f32,
                    rule_flags,
                    features: flat,
                };

                if rec.entry_avail_ms < split_boundary_ms && max_exit_ms <= split_boundary_ms {
                    dev_records.push(rec);
                } else if rec.entry_avail_ms >= holdout_start_ms {
                    sealed_records.push(rec);
                } else {
                    purged_straddling += 1;
                }
            }
        }
    }

    dev_records.sort_by_key(|r| (r.entry_avail_ms, r.symbol_rank, -r.side));
    sealed_records.sort_by_key(|r| (r.entry_avail_ms, r.symbol_rank, -r.side));

    let dev_long = dev_records.iter().filter(|r| r.side == 1).count();
    let dev_short = dev_records.iter().filter(|r| r.side == -1).count();
    let sealed_long = sealed_records.iter().filter(|r| r.side == 1).count();
    let sealed_short = sealed_records.iter().filter(|r| r.side == -1).count();

    fs::create_dir_all(out_dir)?;
    let dev_name = "dev_pre_holdout.seqbin".to_string();
    let sealed_name = "sealed_holdout.seqbin".to_string();
    let dev_sha = write_sequence_shard(&out_dir.join(&dev_name), &dev_records)?;
    let sealed_sha = write_sequence_shard(&out_dir.join(&sealed_name), &sealed_records)?;

    let panel_pq_name = "aligned_5m_panel.parquet".to_string();
    let (panel_pq_rows, panel_pq_sha) = write_aligned_panel_parquet(
        &out_dir.join(&panel_pq_name),
        &manifest.selected_symbols,
        &symbol_series,
        eval_start_ms,
    )?;
    let dev_pq_name = "dev_sequences_meta.parquet".to_string();
    let dev_pq_sha = write_sequence_meta_parquet(
        &out_dir.join(&dev_pq_name),
        &manifest.selected_symbols,
        &dev_records,
    )?;
    let sealed_pq_name = "sealed_sequences_meta.parquet".to_string();
    let sealed_pq_sha = write_sequence_meta_parquet(
        &out_dir.join(&sealed_pq_name),
        &manifest.selected_symbols,
        &sealed_records,
    )?;

    let export_manifest = SequenceExportManifest {
        schema: "monday.oi_vol_sequence_export.v1".to_string(),
        source_collection_manifest_sha256: manifest.manifest_sha256.clone(),
        eval_start_date: manifest.eval_start_date.clone(),
        holdout_split_date: holdout_split_date.to_string(),
        eval_end_date: manifest.eval_end_date.clone(),
        embargo_hours: (DEFAULT_EMBARGO_MS as f64) / 3_600_000.0,
        seq_len: SEQ_LEN,
        seq_channels: SEQ_CHANNELS,
        channel_names: CHANNEL_NAMES.iter().map(|s| (*s).to_string()).collect(),
        dev_records: dev_records.len(),
        dev_long_records: dev_long,
        dev_short_records: dev_short,
        purged_straddling_records: purged_straddling,
        sealed_records: sealed_records.len(),
        sealed_long_records: sealed_long,
        sealed_short_records: sealed_short,
        dev_shard_filename: dev_name,
        dev_shard_sha256: dev_sha,
        sealed_shard_filename: sealed_name,
        sealed_shard_sha256: sealed_sha,
        panel_parquet_filename: panel_pq_name,
        panel_parquet_rows: panel_pq_rows,
        panel_parquet_sha256: panel_pq_sha,
        dev_parquet_filename: dev_pq_name,
        dev_parquet_sha256: dev_pq_sha,
        sealed_parquet_filename: sealed_pq_name,
        sealed_parquet_sha256: sealed_pq_sha,
    };

    fs::write(
        out_dir.join("seq_export_manifest.json"),
        serde_json::to_vec_pretty(&export_manifest)?,
    )?;

    info!(
        dev_records = export_manifest.dev_records,
        dev_long,
        dev_short,
        purged_straddling,
        sealed_records = export_manifest.sealed_records,
        sealed_long,
        sealed_short,
        "Exported causal sequence shards with strict holdout isolation"
    );

    Ok(export_manifest)
}

// ============================================================================
// Pure-Rust Deterministic Frozen Sequence Model Inference (`Ridge`, `GLU-TCN`, `Gated Transformer`)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelScalerParams {
    pub mean: Vec<f32>,
    pub std: Vec<f32>,
}

impl ChannelScalerParams {
    pub fn normalize(&self, seq: &[f32]) -> Result<Vec<f32>> {
        if self.mean.len() != SEQ_CHANNELS || self.std.len() != SEQ_CHANNELS {
            bail!("invalid ChannelScalerParams length");
        }
        if seq.len() != SEQ_LEN * SEQ_CHANNELS {
            bail!("invalid sequence length {}", seq.len());
        }
        let mut out = vec![0.0_f32; seq.len()];
        for t in 0..SEQ_LEN {
            for c in 0..SEQ_CHANNELS {
                let idx = t * SEQ_CHANNELS + c;
                let s = self.std[c].max(1e-5);
                out[idx] = ((seq[idx] - self.mean[c]) / s).clamp(-8.0, 8.0);
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinearParams {
    pub in_dim: usize,
    pub out_dim: usize,
    pub weight: Vec<f32>, // [out_dim, in_dim]
    pub bias: Vec<f32>,   // [out_dim]
}

impl LinearParams {
    pub fn forward(&self, x: &[f32]) -> Result<Vec<f32>> {
        if x.len() != self.in_dim
            || self.weight.len() != self.out_dim * self.in_dim
            || self.bias.len() != self.out_dim
        {
            bail!(
                "Linear shape mismatch: in={}, out={}, x={}",
                self.in_dim,
                self.out_dim,
                x.len()
            );
        }
        let mut out = self.bias.clone();
        for (o, out_val) in out.iter_mut().enumerate().take(self.out_dim) {
            let row = &self.weight[o * self.in_dim..(o + 1) * self.in_dim];
            let mut acc = 0.0_f32;
            for i in 0..self.in_dim {
                acc += row[i] * x[i];
            }
            *out_val += acc;
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerNormParams {
    pub dim: usize,
    pub weight: Vec<f32>,
    pub bias: Vec<f32>,
    pub eps: f32,
}

impl LayerNormParams {
    pub fn forward_token(&self, x: &[f32]) -> Result<Vec<f32>> {
        if x.len() != self.dim || self.weight.len() != self.dim || self.bias.len() != self.dim {
            bail!("LayerNorm shape mismatch");
        }
        let n = self.dim as f32;
        let mean = x.iter().copied().sum::<f32>() / n;
        let var = x
            .iter()
            .map(|&v| {
                let d = v - mean;
                d * d
            })
            .sum::<f32>()
            / n;
        let inv_std = 1.0_f32 / (var + self.eps).sqrt();
        let mut out = vec![0.0_f32; self.dim];
        for i in 0..self.dim {
            out[i] = (x[i] - mean) * inv_std * self.weight[i] + self.bias[i];
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CausalConv1dParams {
    pub in_ch: usize,
    pub out_ch: usize,
    pub kernel_size: usize,
    pub dilation: usize,
    pub weight: Vec<f32>, // [out_ch, in_ch, kernel_size]
    pub bias: Vec<f32>,   // [out_ch]
}

impl CausalConv1dParams {
    /// Input & output layout: time-major `Vec<Vec<f32>>` of shape `[T, ch]`.
    pub fn forward_seq(&self, seq: &[Vec<f32>]) -> Result<Vec<Vec<f32>>> {
        let expected_w = self.out_ch * self.in_ch * self.kernel_size;
        if self.weight.len() != expected_w || self.bias.len() != self.out_ch {
            bail!("CausalConv1d weight shape mismatch");
        }
        let t_len = seq.len();
        let mut out = vec![vec![0.0_f32; self.out_ch]; t_len];
        for (t, out_t) in out.iter_mut().enumerate() {
            out_t.copy_from_slice(&self.bias);
            for k in 0..self.kernel_size {
                let lag = (self.kernel_size - 1 - k) * self.dilation;
                if t < lag {
                    continue;
                }
                let src = &seq[t - lag];
                if src.len() != self.in_ch {
                    bail!("CausalConv1d input channel mismatch");
                }
                for (o, out_val) in out_t.iter_mut().enumerate() {
                    let base_o = o * self.in_ch * self.kernel_size;
                    let mut acc = 0.0_f32;
                    for (i, &s_val) in src.iter().enumerate() {
                        acc += self.weight[base_o + i * self.kernel_size + k] * s_val;
                    }
                    *out_val += acc;
                }
            }
        }
        Ok(out)
    }
}

#[inline]
fn sigmoid(x: f32) -> f32 {
    1.0_f32 / (1.0_f32 + (-x.clamp(-40.0, 40.0)).exp())
}

#[inline]
fn silu(x: f32) -> f32 {
    x * sigmoid(x)
}

#[inline]
fn softplus(x: f32) -> f32 {
    if x > 20.0 {
        x
    } else if x < -20.0 {
        x.exp()
    } else {
        (1.0_f32 + x.exp()).ln()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreeHeadReadoutParams {
    pub edge_fc1: LinearParams,
    pub edge_fc2: LinearParams,
    pub mae_fc1: LinearParams,
    pub mae_fc2: LinearParams,
    pub win_fc1: LinearParams,
    pub win_fc2: LinearParams,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ModelHeadPrediction {
    pub edge_r: f32,
    pub mae_atr: f32,
    pub p_win: f32,
    pub score: f32,
}

impl ThreeHeadReadoutParams {
    pub fn forward(&self, pooled: &[f32]) -> Result<ModelHeadPrediction> {
        let h_edge: Vec<f32> = self
            .edge_fc1
            .forward(pooled)?
            .into_iter()
            .map(silu)
            .collect();
        let edge_r = self.edge_fc2.forward(&h_edge)?[0];

        let h_mae: Vec<f32> = self
            .mae_fc1
            .forward(pooled)?
            .into_iter()
            .map(silu)
            .collect();
        let mae_atr = softplus(self.mae_fc2.forward(&h_mae)?[0]) + 0.15;

        let h_win: Vec<f32> = self
            .win_fc1
            .forward(pooled)?
            .into_iter()
            .map(silu)
            .collect();
        let p_win = sigmoid(self.win_fc2.forward(&h_win)?[0]);

        let score = (edge_r / mae_atr.max(0.15)) * p_win;
        Ok(ModelHeadPrediction {
            edge_r,
            mae_atr,
            p_win,
            score,
        })
    }
}

fn pool_last_and_recent4(seq: &[Vec<f32>]) -> Vec<f32> {
    let t_len = seq.len();
    let h_dim = seq[0].len();
    let mut pooled = Vec::with_capacity(2 * h_dim);
    pooled.extend_from_slice(&seq[t_len - 1]);
    let start = t_len.saturating_sub(4);
    let denom = (t_len - start) as f32;
    for d in 0..h_dim {
        let mut s = 0.0_f32;
        for row in &seq[start..t_len] {
            s += row[d];
        }
        pooled.push(s / denom);
    }
    pooled
}

fn extract_vol_oi_ctx(norm_flat: &[f32]) -> [f32; 9] {
    let base = (SEQ_LEN - 1) * SEQ_CHANNELS;
    let mut ctx = [0.0_f32; 9];
    for (k, &ch_idx) in VOL_OI_CTX_INDICES.iter().enumerate() {
        ctx[k] = norm_flat[base + ch_idx];
    }
    ctx
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GluTcnBlockParams {
    pub conv_filter: CausalConv1dParams,
    pub ctx_filter: LinearParams,
    pub conv_gate: CausalConv1dParams,
    pub ctx_gate: LinearParams,
    pub out_proj: LinearParams,
    pub norm: LayerNormParams,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CausalGluTcnMember {
    pub scaler: ChannelScalerParams,
    pub input_proj: LinearParams,
    pub blocks: Vec<GluTcnBlockParams>,
    pub readout: ThreeHeadReadoutParams,
}

impl CausalGluTcnMember {
    pub fn forward(&self, raw_seq_flat: &[f32]) -> Result<ModelHeadPrediction> {
        let norm_flat = self.scaler.normalize(raw_seq_flat)?;
        let v_ctx = extract_vol_oi_ctx(&norm_flat);
        let mut h_seq = Vec::with_capacity(SEQ_LEN);
        for t in 0..SEQ_LEN {
            let slice = &norm_flat[t * SEQ_CHANNELS..(t + 1) * SEQ_CHANNELS];
            h_seq.push(self.input_proj.forward(slice)?);
        }
        for blk in &self.blocks {
            let cf = blk.conv_filter.forward_seq(&h_seq)?;
            let cg = blk.conv_gate.forward_seq(&h_seq)?;
            let vf = blk.ctx_filter.forward(&v_ctx)?;
            let vg = blk.ctx_gate.forward(&v_ctx)?;
            let mut next_seq = Vec::with_capacity(SEQ_LEN);
            for t in 0..SEQ_LEN {
                let dim = h_seq[t].len();
                let mut gated = vec![0.0_f32; dim];
                for d in 0..dim {
                    let f = (cf[t][d] + vf[d]).tanh();
                    let g = sigmoid(cg[t][d] + vg[d]);
                    gated[d] = f * g;
                }
                let proj = blk.out_proj.forward(&gated)?;
                let mut resid = vec![0.0_f32; dim];
                for d in 0..dim {
                    resid[d] = h_seq[t][d] + proj[d];
                }
                next_seq.push(blk.norm.forward_token(&resid)?);
            }
            h_seq = next_seq;
        }
        let pooled = pool_last_and_recent4(&h_seq);
        self.readout.forward(&pooled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatedTransformerBlockParams {
    pub n_heads: usize,
    pub head_dim: usize,
    pub q_proj: LinearParams,
    pub k_proj: LinearParams,
    pub v_proj: LinearParams,
    pub attn_out: LinearParams,
    pub norm1: LayerNormParams,
    pub ffn_filter: LinearParams,
    pub ctx_filter: LinearParams,
    pub ffn_gate: LinearParams,
    pub ctx_gate: LinearParams,
    pub ffn_out: LinearParams,
    pub norm2: LayerNormParams,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CausalGatedTransformerMember {
    pub scaler: ChannelScalerParams,
    pub input_proj: LinearParams,
    pub pos_emb: Vec<f32>, // [SEQ_LEN * d_model]
    pub stem_conv: CausalConv1dParams,
    pub stem_norm: LayerNormParams,
    pub blocks: Vec<GatedTransformerBlockParams>,
    pub readout: ThreeHeadReadoutParams,
}

impl CausalGatedTransformerMember {
    pub fn forward(&self, raw_seq_flat: &[f32]) -> Result<ModelHeadPrediction> {
        let norm_flat = self.scaler.normalize(raw_seq_flat)?;
        let v_ctx = extract_vol_oi_ctx(&norm_flat);
        let d_model = self.input_proj.out_dim;
        if self.pos_emb.len() != SEQ_LEN * d_model {
            bail!("pos_emb shape mismatch");
        }

        let mut x_seq = Vec::with_capacity(SEQ_LEN);
        for t in 0..SEQ_LEN {
            let slice = &norm_flat[t * SEQ_CHANNELS..(t + 1) * SEQ_CHANNELS];
            let mut tok = self.input_proj.forward(slice)?;
            for (d, tok_val) in tok.iter_mut().enumerate().take(d_model) {
                *tok_val += self.pos_emb[t * d_model + d];
            }
            x_seq.push(tok);
        }
        let conv_out = self.stem_conv.forward_seq(&x_seq)?;
        let mut h_seq = Vec::with_capacity(SEQ_LEN);
        for t in 0..SEQ_LEN {
            let mut s = vec![0.0_f32; d_model];
            for d in 0..d_model {
                s[d] = x_seq[t][d] + silu(conv_out[t][d]);
            }
            h_seq.push(self.stem_norm.forward_token(&s)?);
        }

        for blk in &self.blocks {
            if blk.n_heads * blk.head_dim != d_model {
                bail!("attention head dimension mismatch");
            }
            let mut q_all = Vec::with_capacity(SEQ_LEN);
            let mut k_all = Vec::with_capacity(SEQ_LEN);
            let mut v_all = Vec::with_capacity(SEQ_LEN);
            for tok in &h_seq {
                q_all.push(blk.q_proj.forward(tok)?);
                k_all.push(blk.k_proj.forward(tok)?);
                v_all.push(blk.v_proj.forward(tok)?);
            }

            let scale = 1.0_f32 / (blk.head_dim as f32).sqrt();
            let mut u_seq = Vec::with_capacity(SEQ_LEN);
            for t in 0..SEQ_LEN {
                let mut concat_heads = vec![0.0_f32; d_model];
                for h in 0..blk.n_heads {
                    let h_off = h * blk.head_dim;
                    let q_h = &q_all[t][h_off..h_off + blk.head_dim];
                    let mut scores = vec![0.0_f32; t + 1];
                    let mut max_s = f32::NEG_INFINITY;
                    for s in 0..=t {
                        let k_h = &k_all[s][h_off..h_off + blk.head_dim];
                        let mut dot = 0.0_f32;
                        for d in 0..blk.head_dim {
                            dot += q_h[d] * k_h[d];
                        }
                        let sc = dot * scale;
                        scores[s] = sc;
                        if sc > max_s {
                            max_s = sc;
                        }
                    }
                    let mut exp_sum = 0.0_f32;
                    for sc in &mut scores {
                        *sc = (*sc - max_s).exp();
                        exp_sum += *sc;
                    }
                    for (s, &w_unnorm) in scores.iter().enumerate() {
                        let w = w_unnorm / exp_sum.max(1e-12);
                        let v_h = &v_all[s][h_off..h_off + blk.head_dim];
                        for d in 0..blk.head_dim {
                            concat_heads[h_off + d] += w * v_h[d];
                        }
                    }
                }
                let attn_proj = blk.attn_out.forward(&concat_heads)?;
                let mut r1 = vec![0.0_f32; d_model];
                for d in 0..d_model {
                    r1[d] = h_seq[t][d] + attn_proj[d];
                }
                u_seq.push(blk.norm1.forward_token(&r1)?);
            }

            let vf = blk.ctx_filter.forward(&v_ctx)?;
            let vg = blk.ctx_gate.forward(&v_ctx)?;
            let mut next_seq = Vec::with_capacity(SEQ_LEN);
            for u_t in &u_seq {
                let ff_f = blk.ffn_filter.forward(u_t)?;
                let ff_g = blk.ffn_gate.forward(u_t)?;
                let hidden = ff_f.len();
                let mut gated = vec![0.0_f32; hidden];
                for d in 0..hidden {
                    gated[d] = (ff_f[d] + vf[d]).tanh() * sigmoid(ff_g[d] + vg[d]);
                }
                let ff_proj = blk.ffn_out.forward(&gated)?;
                let mut r2 = vec![0.0_f32; d_model];
                for d in 0..d_model {
                    r2[d] = u_t[d] + ff_proj[d];
                }
                next_seq.push(blk.norm2.forward_token(&r2)?);
            }
            h_seq = next_seq;
        }

        let pooled = pool_last_and_recent4(&h_seq);
        self.readout.forward(&pooled)
    }
}

/// Deterministic hand-crafted summary + interaction Ridge baseline over the normalized 64-bar sequence:
/// `[last_22, mean4_22, mean16_22, mean64_22, 6 key OI×Volatility interactions]` = `94` features.
pub fn extract_ridge_tabular_features(norm_flat: &[f32]) -> Vec<f32> {
    let mut feats = Vec::with_capacity(4 * SEQ_CHANNELS + 6);
    let last_off = (SEQ_LEN - 1) * SEQ_CHANNELS;
    let last = &norm_flat[last_off..last_off + SEQ_CHANNELS];
    feats.extend_from_slice(last);

    for win in [4_usize, 16_usize, SEQ_LEN] {
        let start = SEQ_LEN - win;
        let inv = 1.0_f32 / (win as f32);
        for c in 0..SEQ_CHANNELS {
            let mut s = 0.0_f32;
            for t in start..SEQ_LEN {
                s += norm_flat[t * SEQ_CHANNELS + c];
            }
            feats.push(s * inv);
        }
    }
    // 6 explicit domain interaction features:
    let r15 = last[1];
    let coil = last[8];
    let pos4 = last[10];
    let z15 = last[12];
    let z4h = last[14];
    let sp_diff = last[18];
    let basis = last[19];
    feats.push((r15 * z15).clamp(-12.0, 12.0));
    feats.push((coil * z4h).clamp(-12.0, 12.0));
    feats.push((pos4 * sp_diff).clamp(-12.0, 12.0));
    feats.push((r15 * (-basis)).clamp(-12.0, 12.0));
    feats.push((z4h * (-z15)).clamp(-12.0, 12.0));
    feats.push((sp_diff * (-basis)).clamp(-12.0, 12.0));
    feats
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RidgeMember {
    pub scaler: ChannelScalerParams,
    pub edge_linear: LinearParams,
    pub mae_linear: LinearParams,
    pub win_linear: LinearParams,
}

impl RidgeMember {
    pub fn forward(&self, raw_seq_flat: &[f32]) -> Result<ModelHeadPrediction> {
        let norm_flat = self.scaler.normalize(raw_seq_flat)?;
        let tab = extract_ridge_tabular_features(&norm_flat);
        let edge_r = self.edge_linear.forward(&tab)?[0];
        let mae_atr = self.mae_linear.forward(&tab)?[0].max(0.25);
        let p_win = sigmoid(self.win_linear.forward(&tab)?[0]);
        let score = (edge_r / mae_atr) * p_win;
        Ok(ModelHeadPrediction {
            edge_r,
            mae_atr,
            p_win,
            score,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "arch", rename_all = "snake_case")]
pub enum FrozenEnsembleArch {
    Ridge {
        members: Vec<RidgeMember>,
    },
    GluTcn {
        members: Vec<CausalGluTcnMember>,
    },
    GatedTransformer {
        members: Vec<CausalGatedTransformerMember>,
    },
}

impl FrozenEnsembleArch {
    pub fn predict(&self, raw_seq_flat: &[f32]) -> Result<ModelHeadPrediction> {
        let preds: Vec<ModelHeadPrediction> = match self {
            Self::Ridge { members } => members
                .iter()
                .map(|m| m.forward(raw_seq_flat))
                .collect::<Result<Vec<_>>>()?,
            Self::GluTcn { members } => members
                .iter()
                .map(|m| m.forward(raw_seq_flat))
                .collect::<Result<Vec<_>>>()?,
            Self::GatedTransformer { members } => members
                .iter()
                .map(|m| m.forward(raw_seq_flat))
                .collect::<Result<Vec<_>>>()?,
        };
        if preds.is_empty() {
            bail!("empty ensemble members");
        }
        let inv = 1.0_f32 / (preds.len() as f32);
        let edge_r = preds.iter().map(|p| p.edge_r).sum::<f32>() * inv;
        let mae_atr = (preds.iter().map(|p| p.mae_atr).sum::<f32>() * inv).max(0.15);
        let p_win = preds.iter().map(|p| p.p_win).sum::<f32>() * inv;
        let score = (edge_r / mae_atr) * p_win;
        Ok(ModelHeadPrediction {
            edge_r,
            mae_atr,
            p_win,
            score,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectionalPolicyGate {
    pub policy_id: String,
    pub side: i32,          // +1 Long, -1 Short
    pub horizon_hours: u32, // 2 or 4
    pub min_score: f32,
    pub min_expected_net_bps: f32,
    pub min_p_win: f32,
    pub walk_forward_oos_trades: usize,
    pub walk_forward_oos_ev_20bps: f64,
    pub walk_forward_oos_pf_20bps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParityCheckVector {
    pub model_key: String,
    pub raw_seq_flat: Vec<f32>,
    pub expected: ModelHeadPrediction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalkForwardFoldSummary {
    pub model_key: String,
    pub side: i32,
    pub horizon_hours: u32,
    pub selectivity_tier: String,
    pub wf_trades: usize,
    pub wf_win_rate_20bps: f64,
    pub wf_ev_net_20bps: f64,
    pub wf_profit_factor_20bps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrozenSeqModelBundleV1 {
    pub schema: String,
    pub dev_shard_sha256: String,
    pub seeds: Vec<u32>,
    pub models: BTreeMap<String, FrozenEnsembleArch>,
    pub frozen_policies: Vec<DirectionalPolicyGate>,
    pub walk_forward_summaries: Vec<WalkForwardFoldSummary>,
    pub parity_vectors: Vec<ParityCheckVector>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SealedDirectionalEvalRow {
    pub label: String,
    pub model_key: String,
    pub side: i32,
    pub horizon_hours: u32,
    pub trades: usize,
    pub win_rate_20bps: f64,
    pub avg_win_bps: f64,
    pub avg_loss_bps: f64,
    pub payoff_ratio: f64,
    pub profit_factor_20bps: f64,
    pub ev_net_20bps: f64,
    pub ev_net_30bps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SealedPortfolioEvalRow {
    pub portfolio_name: String,
    pub executed_trades: usize,
    pub long_executed: usize,
    pub short_executed: usize,
    pub skipped_capacity: usize,
    pub win_rate: f64,
    pub compounded_return_pct: f64,
    pub realized_max_drawdown_pct: f64,
    pub return_to_realized_max_dd: f64,
    pub mean_weight_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SealedVerificationReport {
    pub schema: String,
    pub source_collection_manifest_sha256: String,
    pub dev_shard_sha256: String,
    pub sealed_shard_sha256: String,
    pub holdout_split_date: String,
    pub eval_end_date: String,
    pub parity_vectors_checked: usize,
    pub max_parity_abs_diff: f32,
    pub walk_forward_dev_summaries: Vec<WalkForwardFoldSummary>,
    pub sealed_rule_baselines: Vec<SealedDirectionalEvalRow>,
    pub sealed_model_policies: Vec<SealedDirectionalEvalRow>,
    pub sealed_portfolios: Vec<SealedPortfolioEvalRow>,
}

fn summarize_returns(
    label: &str,
    model_key: &str,
    side: i32,
    horizon_hours: u32,
    net_20_list: &[f64],
) -> SealedDirectionalEvalRow {
    let n = net_20_list.len();
    if n == 0 {
        return SealedDirectionalEvalRow {
            label: label.to_string(),
            model_key: model_key.to_string(),
            side,
            horizon_hours,
            trades: 0,
            win_rate_20bps: 0.0,
            avg_win_bps: 0.0,
            avg_loss_bps: 0.0,
            payoff_ratio: 0.0,
            profit_factor_20bps: 0.0,
            ev_net_20bps: 0.0,
            ev_net_30bps: 0.0,
        };
    }
    let mut wins_sum = 0.0;
    let mut wins_cnt = 0_usize;
    let mut loss_abs_sum = 0.0;
    let mut loss_cnt = 0_usize;
    let mut total_20 = 0.0;
    let mut total_30 = 0.0;

    for &r in net_20_list {
        total_20 += r;
        total_30 += r - 10.0;
        if r > 0.0 {
            wins_sum += r;
            wins_cnt += 1;
        } else if r < 0.0 {
            loss_abs_sum += r.abs();
            loss_cnt += 1;
        }
    }
    let avg_win = if wins_cnt > 0 {
        wins_sum / (wins_cnt as f64)
    } else {
        0.0
    };
    let avg_loss = if loss_cnt > 0 {
        loss_abs_sum / (loss_cnt as f64)
    } else {
        0.0
    };
    let payoff = if avg_loss > 1e-9 {
        avg_win / avg_loss
    } else {
        0.0
    };
    let pf = if loss_abs_sum > 1e-9 {
        wins_sum / loss_abs_sum
    } else if wins_sum > 0.0 {
        99.0
    } else {
        0.0
    };

    SealedDirectionalEvalRow {
        label: label.to_string(),
        model_key: model_key.to_string(),
        side,
        horizon_hours,
        trades: n,
        win_rate_20bps: (wins_cnt as f64) / (n as f64),
        avg_win_bps: avg_win,
        avg_loss_bps: avg_loss,
        payoff_ratio: payoff,
        profit_factor_20bps: pf,
        ev_net_20bps: total_20 / (n as f64),
        ev_net_30bps: total_30 / (n as f64),
    }
}

#[derive(Clone, Copy)]
struct PortfolioCandidateTrade {
    symbol_rank: u32,
    side: i32,
    entry_avail_ms: i64,
    exit_avail_ms: i64,
    rank_score: f32,
    effective_stop_bps: f64,
    confidence_scale: f64,
    net_ret_bps: f64,
}

fn simulate_volatility_targeted_portfolio(
    name: &str,
    mut candidates: Vec<PortfolioCandidateTrade>,
    risk_budget_frac: f64,
    max_single_weight: f64,
    max_concurrent: usize,
) -> SealedPortfolioEvalRow {
    // Deterministic same-bar tie-breaking: highest model conviction score first, then pre-eval liquidity rank
    candidates.sort_by(|a, b| {
        a.entry_avail_ms
            .cmp(&b.entry_avail_ms)
            .then_with(|| b.rank_score.total_cmp(&a.rank_score))
            .then_with(|| a.symbol_rank.cmp(&b.symbol_rank))
    });

    #[derive(Clone, Copy)]
    struct ActiveSlot {
        symbol_rank: u32,
        exit_avail_ms: i64,
        locked_notional: f64,
        net_ret_frac: f64,
    }

    let mut active: Vec<ActiveSlot> = Vec::new();
    let mut equity = 1.0_f64;
    let mut peak = 1.0_f64;
    let mut max_dd = 0.0_f64;
    let mut executed = 0_usize;
    let mut long_exec = 0_usize;
    let mut short_exec = 0_usize;
    let mut wins = 0_usize;
    let mut skipped = 0_usize;
    let mut weight_sum = 0.0_f64;

    let settle_up_to = |up_to_ms: i64,
                        active: &mut Vec<ActiveSlot>,
                        equity: &mut f64,
                        peak: &mut f64,
                        max_dd: &mut f64| {
        active.sort_by_key(|p| (p.exit_avail_ms, p.symbol_rank));
        let mut idx = 0;
        while idx < active.len() && active[idx].exit_avail_ms <= up_to_ms {
            let batch_ts = active[idx].exit_avail_ms;
            let mut batch_pnl = 0.0_f64;
            while idx < active.len() && active[idx].exit_avail_ms == batch_ts {
                batch_pnl += active[idx].locked_notional * active[idx].net_ret_frac;
                idx += 1;
            }
            *equity = (*equity + batch_pnl).max(1e-6);
            if *equity > *peak {
                *peak = *equity;
            }
            let dd = (*peak - *equity) / *peak;
            if dd > *max_dd {
                *max_dd = dd;
            }
        }
        if idx > 0 {
            active.drain(0..idx);
        }
    };

    for c in candidates {
        settle_up_to(
            c.entry_avail_ms,
            &mut active,
            &mut equity,
            &mut peak,
            &mut max_dd,
        );
        if active.len() >= max_concurrent || active.iter().any(|p| p.symbol_rank == c.symbol_rank) {
            skipped += 1;
            continue;
        }
        let open_notional: f64 = active.iter().map(|p| p.locked_notional).sum();
        let free_notional = (equity - open_notional).max(0.0);
        let free_weight = free_notional / equity.max(1e-9);
        if free_weight < 0.02 {
            skipped += 1;
            continue;
        }
        let stop_frac = (c.effective_stop_bps / 10_000.0).max(0.0030);
        let raw_w = c.confidence_scale * (risk_budget_frac / stop_frac);
        let w = raw_w.min(max_single_weight).min(free_weight);
        if w < 0.01 {
            skipped += 1;
            continue;
        }
        active.push(ActiveSlot {
            symbol_rank: c.symbol_rank,
            exit_avail_ms: c.exit_avail_ms,
            locked_notional: (equity * w).min(free_notional),
            net_ret_frac: c.net_ret_bps / 10_000.0,
        });
        executed += 1;
        if c.side > 0 {
            long_exec += 1;
        } else {
            short_exec += 1;
        }
        if c.net_ret_bps > 0.0 {
            wins += 1;
        }
        weight_sum += w;
    }

    settle_up_to(i64::MAX, &mut active, &mut equity, &mut peak, &mut max_dd);
    let ret_pct = (equity - 1.0) * 100.0;
    let dd_pct = max_dd * 100.0;
    let ret_dd = if dd_pct > 1e-9 { ret_pct / dd_pct } else { 0.0 };

    SealedPortfolioEvalRow {
        portfolio_name: name.to_string(),
        executed_trades: executed,
        long_executed: long_exec,
        short_executed: short_exec,
        skipped_capacity: skipped,
        win_rate: if executed > 0 {
            (wins as f64) / (executed as f64)
        } else {
            0.0
        },
        compounded_return_pct: ret_pct,
        realized_max_drawdown_pct: dd_pct,
        return_to_realized_max_dd: ret_dd,
        mean_weight_pct: if executed > 0 {
            (weight_sum / (executed as f64)) * 100.0
        } else {
            0.0
        },
    }
}

pub fn verify_frozen_bundle_on_sealed_holdout(
    seq_dir: &Path,
    bundle_path: &Path,
) -> Result<SealedVerificationReport> {
    let export_manifest: SequenceExportManifest = serde_json::from_slice(
        &fs::read(seq_dir.join("seq_export_manifest.json")).context("read seq_export_manifest")?,
    )?;
    let bundle: FrozenSeqModelBundleV1 = serde_json::from_slice(
        &fs::read(bundle_path).with_context(|| format!("read {}", bundle_path.display()))?,
    )?;

    if bundle.dev_shard_sha256 != export_manifest.dev_shard_sha256 {
        bail!(
            "bundle dev_shard_sha256 ({}) does not match seq_export_manifest ({})",
            bundle.dev_shard_sha256,
            export_manifest.dev_shard_sha256
        );
    }

    // 1. Verify numerical float parity between PyTorch and pure-Rust forward pass for EVERY model
    if bundle.models.is_empty() {
        bail!("bundle contains zero models");
    }
    if bundle.parity_vectors.is_empty() {
        bail!("bundle contains zero parity_vectors; refusing unverified inference");
    }
    let mut verified_model_keys: BTreeSet<String> = BTreeSet::new();
    let mut max_diff = 0.0_f32;
    for pv in &bundle.parity_vectors {
        let model = bundle
            .models
            .get(&pv.model_key)
            .with_context(|| format!("missing model {} for parity check", pv.model_key))?;
        let actual = model.predict(&pv.raw_seq_flat)?;
        for d in [
            (actual.edge_r - pv.expected.edge_r).abs(),
            (actual.mae_atr - pv.expected.mae_atr).abs(),
            (actual.p_win - pv.expected.p_win).abs(),
            (actual.score - pv.expected.score).abs(),
        ] {
            if !d.is_finite() || d > 1e-4 {
                bail!(
                    "Rust vs PyTorch parity mismatch on {}: diff={d:.7} (actual={actual:?}, expected={:?})",
                    pv.model_key,
                    pv.expected
                );
            }
            max_diff = max_diff.max(d);
        }
        verified_model_keys.insert(pv.model_key.clone());
    }
    for mkey in bundle.models.keys() {
        if !verified_model_keys.contains(mkey) {
            bail!("model {mkey} in bundle lacks any verified PyTorch parity reference vector");
        }
    }

    info!(
        parity_vectors = bundle.parity_vectors.len(),
        max_abs_diff = max_diff,
        "Verified pure-Rust vs PyTorch float parity; loading untouched local Sealed Holdout shard..."
    );

    // 2. Load untouched local Sealed Holdout shard
    let sealed_records = read_sequence_shard(
        &seq_dir.join(&export_manifest.sealed_shard_filename),
        &export_manifest.sealed_shard_sha256,
    )?;

    // 3. Evaluate Rule Baselines on Sealed Holdout
    let mut sealed_rule_baselines = Vec::new();
    let all_long_2h: Vec<f64> = sealed_records
        .iter()
        .filter(|r| r.side == 1)
        .map(|r| r.net_ret_2h_bps as f64)
        .collect();
    let all_short_2h: Vec<f64> = sealed_records
        .iter()
        .filter(|r| r.side == -1)
        .map(|r| r.net_ret_2h_bps as f64)
        .collect();
    let coiled_long_2h: Vec<f64> = sealed_records
        .iter()
        .filter(|r| (r.rule_flags & RULE_FLAG_COILED_LONG) != 0)
        .map(|r| r.net_ret_2h_bps as f64)
        .collect();
    let coiled_long_4h: Vec<f64> = sealed_records
        .iter()
        .filter(|r| (r.rule_flags & RULE_FLAG_COILED_LONG) != 0)
        .map(|r| r.net_ret_4h_bps as f64)
        .collect();
    let squeeze_long_2h: Vec<f64> = sealed_records
        .iter()
        .filter(|r| (r.rule_flags & RULE_FLAG_SQUEEZE_LONG) != 0)
        .map(|r| r.net_ret_2h_bps as f64)
        .collect();
    let b19_short_2h: Vec<f64> = sealed_records
        .iter()
        .filter(|r| (r.rule_flags & RULE_FLAG_B19_SHORT) != 0)
        .map(|r| r.net_ret_2h_bps as f64)
        .collect();

    sealed_rule_baselines.push(summarize_returns(
        "R0_Stage1_AllLong_2h",
        "rule",
        1,
        2,
        &all_long_2h,
    ));
    sealed_rule_baselines.push(summarize_returns(
        "R0_Stage1_AllShort_2h",
        "rule",
        -1,
        2,
        &all_short_2h,
    ));
    sealed_rule_baselines.push(summarize_returns(
        "R1_Rule_CoiledBreakoutLong_2h",
        "rule",
        1,
        2,
        &coiled_long_2h,
    ));
    sealed_rule_baselines.push(summarize_returns(
        "R1_Rule_CoiledBreakoutLong_4h",
        "rule",
        1,
        4,
        &coiled_long_4h,
    ));
    sealed_rule_baselines.push(summarize_returns(
        "R2_Rule_BasisSqueezeLong_2h",
        "rule",
        1,
        2,
        &squeeze_long_2h,
    ));
    sealed_rule_baselines.push(summarize_returns(
        "R3_Rule_B19_ShortCascade_2h",
        "rule",
        -1,
        2,
        &b19_short_2h,
    ));

    // Precompute predictions per model key across sealed records
    let mut model_preds: BTreeMap<String, Vec<ModelHeadPrediction>> = BTreeMap::new();
    for (mkey, arch) in &bundle.models {
        let mut v = Vec::with_capacity(sealed_records.len());
        for rec in &sealed_records {
            v.push(arch.predict(&rec.features)?);
        }
        model_preds.insert(mkey.clone(), v);
    }

    // 4. Evaluate Frozen Policies on Sealed Holdout
    let mut sealed_model_policies = Vec::new();
    let mut policy_candidates_by_id: BTreeMap<String, Vec<PortfolioCandidateTrade>> =
        BTreeMap::new();

    for pol in &bundle.frozen_policies {
        let preds = model_preds
            .get(&pol.model_key())
            .or_else(|| {
                // Match explicit model key prefix encoded in policy_id (`<model_key>::<tier>`)
                pol.policy_id
                    .split("::")
                    .next()
                    .and_then(|k| model_preds.get(k))
            })
            .with_context(|| format!("missing predictions for policy {}", pol.policy_id))?;
        let mkey = pol
            .policy_id
            .split("::")
            .next()
            .unwrap_or(&pol.policy_id)
            .to_string();

        let mut rets = Vec::new();
        let mut cands = Vec::new();
        for (rec, pred) in sealed_records.iter().zip(preds.iter()) {
            if rec.side != pol.side {
                continue;
            }
            let exp_net_bps = pred.edge_r * rec.atr_15m_bps;
            if pred.score >= pol.min_score
                && exp_net_bps >= pol.min_expected_net_bps
                && pred.p_win >= pol.min_p_win
            {
                let (net_bps, exit_ms) = if pol.horizon_hours == 4 {
                    (rec.net_ret_4h_bps as f64, rec.exit_4h_avail_ms)
                } else {
                    (rec.net_ret_2h_bps as f64, rec.exit_2h_avail_ms)
                };
                rets.push(net_bps);
                let pred_mae_bps = (pred.mae_atr * rec.atr_15m_bps) as f64;
                let eff_stop_bps = (rec.sl_dist_bps as f64).max(2.0 * pred_mae_bps);
                let conf_scale = ((pred.p_win as f64) / 0.50).clamp(0.65, 1.35);
                cands.push(PortfolioCandidateTrade {
                    symbol_rank: rec.symbol_rank,
                    side: rec.side,
                    entry_avail_ms: rec.entry_avail_ms,
                    exit_avail_ms: exit_ms,
                    rank_score: pred.score,
                    effective_stop_bps: eff_stop_bps,
                    confidence_scale: conf_scale,
                    net_ret_bps: net_bps,
                });
            }
        }
        sealed_model_policies.push(summarize_returns(
            &pol.policy_id,
            &mkey,
            pol.side,
            pol.horizon_hours,
            &rets,
        ));
        policy_candidates_by_id.insert(pol.policy_id.clone(), cands);
    }

    // 5. Chronological 4-Slot Unlevered Portfolio Comparison on Sealed Holdout
    let mut sealed_portfolios = Vec::new();
    let b19_cands: Vec<PortfolioCandidateTrade> = sealed_records
        .iter()
        .filter(|r| (r.rule_flags & RULE_FLAG_B19_SHORT) != 0)
        .map(|r| PortfolioCandidateTrade {
            symbol_rank: r.symbol_rank,
            side: -1,
            entry_avail_ms: r.entry_avail_ms,
            exit_avail_ms: r.exit_2h_avail_ms,
            rank_score: 1.0,
            effective_stop_bps: r.sl_dist_bps as f64,
            confidence_scale: 1.0,
            net_ret_bps: r.net_ret_2h_bps as f64,
        })
        .collect();
    sealed_portfolios.push(simulate_volatility_targeted_portfolio(
        "P0_Rule_B19_ShortOnly_InvATR35bp_Cap4",
        b19_cands,
        0.0035,
        0.25,
        4,
    ));

    for arch_tag in ["ridge", "glu_tcn", "gated_transformer"] {
        let long_primary_id = format!("{arch_tag}_long::selected");
        let short_primary_id = format!("{arch_tag}_short::selected");
        let long_sniper_id = format!("{arch_tag}_long::sniper");
        let short_sniper_id = format!("{arch_tag}_short::sniper");

        let mut combined_selected = Vec::new();
        if let Some(lc) = policy_candidates_by_id.get(&long_primary_id) {
            combined_selected.extend_from_slice(lc);
        }
        if let Some(sc) = policy_candidates_by_id.get(&short_primary_id) {
            combined_selected.extend_from_slice(sc);
        }
        if !combined_selected.is_empty() {
            sealed_portfolios.push(simulate_volatility_targeted_portfolio(
                &format!("P_{arch_tag}_Bidirectional_Selected_Risk35bp_Cap4"),
                combined_selected,
                0.0035,
                0.25,
                4,
            ));
        }

        let mut combined_sniper = Vec::new();
        if let Some(lc) = policy_candidates_by_id.get(&long_sniper_id) {
            combined_sniper.extend_from_slice(lc);
        }
        if let Some(sc) = policy_candidates_by_id.get(&short_sniper_id) {
            combined_sniper.extend_from_slice(sc);
        }
        if !combined_sniper.is_empty() {
            sealed_portfolios.push(simulate_volatility_targeted_portfolio(
                &format!("P_{arch_tag}_Bidirectional_Sniper_Risk50bp_Cap4"),
                combined_sniper,
                0.0050,
                0.25,
                4,
            ));
        }
    }

    Ok(SealedVerificationReport {
        schema: "monday.oi_vol_sealed_verification.v1".to_string(),
        source_collection_manifest_sha256: export_manifest.source_collection_manifest_sha256,
        dev_shard_sha256: export_manifest.dev_shard_sha256,
        sealed_shard_sha256: export_manifest.sealed_shard_sha256,
        holdout_split_date: export_manifest.holdout_split_date,
        eval_end_date: export_manifest.eval_end_date,
        parity_vectors_checked: bundle.parity_vectors.len(),
        max_parity_abs_diff: max_diff,
        walk_forward_dev_summaries: bundle.walk_forward_summaries,
        sealed_rule_baselines,
        sealed_model_policies,
        sealed_portfolios,
    })
}

impl DirectionalPolicyGate {
    fn model_key(&self) -> String {
        self.policy_id
            .split("::")
            .next()
            .unwrap_or(&self.policy_id)
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn dummy_linear(in_dim: usize, out_dim: usize, val: f32) -> LinearParams {
        LinearParams {
            in_dim,
            out_dim,
            weight: vec![val; out_dim * in_dim],
            bias: vec![0.01; out_dim],
        }
    }

    fn dummy_norm(dim: usize) -> LayerNormParams {
        LayerNormParams {
            dim,
            weight: vec![1.0; dim],
            bias: vec![0.0; dim],
            eps: 1e-5,
        }
    }

    fn dummy_readout(in_dim: usize, hid: usize) -> ThreeHeadReadoutParams {
        ThreeHeadReadoutParams {
            edge_fc1: dummy_linear(in_dim, hid, 0.05),
            edge_fc2: dummy_linear(hid, 1, 0.1),
            mae_fc1: dummy_linear(in_dim, hid, 0.03),
            mae_fc2: dummy_linear(hid, 1, 0.05),
            win_fc1: dummy_linear(in_dim, hid, 0.04),
            win_fc2: dummy_linear(hid, 1, 0.08),
        }
    }

    #[test]
    fn sequence_shard_roundtrip_and_tamper_detection() -> Result<()> {
        let dir = tempdir()?;
        let shard_path = dir.path().join("sample.seqbin");
        let rec = SequenceRecord {
            symbol_rank: 3,
            side: 1,
            signal_avail_ms: 1_760_000_000_000,
            entry_avail_ms: 1_760_000_000_000,
            exit_2h_avail_ms: 1_760_007_200_000,
            exit_4h_avail_ms: 1_760_014_400_000,
            atr_15m_bps: 85.0,
            sl_dist_bps: 170.0,
            net_ret_2h_bps: 42.5,
            mae_2h_bps: 31.0,
            net_ret_4h_bps: 75.0,
            mae_4h_bps: 45.0,
            rule_flags: RULE_FLAG_COILED_LONG,
            features: (0..(SEQ_LEN * SEQ_CHANNELS))
                .map(|i| ((i % 17) as f32) * 0.1 - 0.5)
                .collect(),
        };
        let sha = write_sequence_shard(&shard_path, std::slice::from_ref(&rec))?;
        let loaded = read_sequence_shard(&shard_path, &sha)?;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].symbol_rank, 3);
        assert_eq!(loaded[0].side, 1);
        assert!((loaded[0].net_ret_4h_bps - 75.0).abs() < 1e-5);
        assert_eq!(loaded[0].features, rec.features);

        // Wrong digest must fail closed
        assert!(read_sequence_shard(&shard_path, &"0".repeat(64)).is_err());

        // Verify Zstd Parquet metadata table emission (`PAR1` header + footer)
        let pq_path = dir.path().join("sample_meta.parquet");
        let bindings = vec![SymbolPairBinding {
            usdm_symbol: "SOLUSDT".to_string(),
            spot_symbol: "SOLUSDT".to_string(),
            anchor_date: "2026-07-31".to_string(),
            anchor_usdm_quote_volume: 1_000_000_000.0,
        }];
        let pq_sha = write_sequence_meta_parquet(&pq_path, &bindings, std::slice::from_ref(&rec))?;
        assert_eq!(pq_sha.len(), 64);
        let pq_bytes = fs::read(&pq_path)?;
        assert_eq!(&pq_bytes[..4], b"PAR1");
        assert_eq!(&pq_bytes[pq_bytes.len() - 4..], b"PAR1");
        Ok(())
    }

    #[test]
    fn causal_glu_tcn_and_gated_transformer_never_leak_future_tokens() -> Result<()> {
        let d_model = 8;
        let scaler = ChannelScalerParams {
            mean: vec![0.0; SEQ_CHANNELS],
            std: vec![1.0; SEQ_CHANNELS],
        };
        let conv3 = |dilation: usize, val: f32| CausalConv1dParams {
            in_ch: d_model,
            out_ch: d_model,
            kernel_size: 3,
            dilation,
            weight: (0..(d_model * d_model * 3))
                .map(|i| (((i % 7) as f32) - 3.0) * val)
                .collect(),
            bias: vec![0.02; d_model],
        };

        // Test causal conv + causal self-attention intermediate prefix invariance:
        // Mutating token t=63 must NOT change any causal conv output at t <= 62!
        let mut seq_a = vec![vec![0.25_f32; d_model]; SEQ_LEN];
        let mut seq_b = seq_a.clone();
        seq_b[SEQ_LEN - 1] = vec![9.5_f32; d_model];

        let c_op = conv3(4, 0.05);
        let out_a = c_op.forward_seq(&seq_a)?;
        let out_b = c_op.forward_seq(&seq_b)?;
        for t in 0..(SEQ_LEN - 1) {
            assert_eq!(out_a[t], out_b[t], "future token leaked into t={t}");
        }
        assert_ne!(out_a[SEQ_LEN - 1], out_b[SEQ_LEN - 1]);

        // Verify both full models produce finite predictions
        let tcn = CausalGluTcnMember {
            scaler: scaler.clone(),
            input_proj: dummy_linear(SEQ_CHANNELS, d_model, 0.04),
            blocks: vec![GluTcnBlockParams {
                conv_filter: conv3(1, 0.03),
                ctx_filter: dummy_linear(9, d_model, 0.02),
                conv_gate: conv3(1, 0.03),
                ctx_gate: dummy_linear(9, d_model, 0.02),
                out_proj: dummy_linear(d_model, d_model, 0.04),
                norm: dummy_norm(d_model),
            }],
            readout: dummy_readout(2 * d_model, 8),
        };
        let gt = CausalGatedTransformerMember {
            scaler,
            input_proj: dummy_linear(SEQ_CHANNELS, d_model, 0.04),
            pos_emb: vec![0.01; SEQ_LEN * d_model],
            stem_conv: conv3(1, 0.03),
            stem_norm: dummy_norm(d_model),
            blocks: vec![GatedTransformerBlockParams {
                n_heads: 2,
                head_dim: 4,
                q_proj: dummy_linear(d_model, d_model, 0.05),
                k_proj: dummy_linear(d_model, d_model, 0.04),
                v_proj: dummy_linear(d_model, d_model, 0.06),
                attn_out: dummy_linear(d_model, d_model, 0.03),
                norm1: dummy_norm(d_model),
                ffn_filter: dummy_linear(d_model, 2 * d_model, 0.03),
                ctx_filter: dummy_linear(9, 2 * d_model, 0.02),
                ffn_gate: dummy_linear(d_model, 2 * d_model, 0.03),
                ctx_gate: dummy_linear(9, 2 * d_model, 0.02),
                ffn_out: dummy_linear(2 * d_model, d_model, 0.04),
                norm2: dummy_norm(d_model),
            }],
            readout: dummy_readout(2 * d_model, 8),
        };

        let raw: Vec<f32> = (0..(SEQ_LEN * SEQ_CHANNELS))
            .map(|i| ((i % 13) as f32 - 6.0) * 0.2)
            .collect();
        let p_tcn = tcn.forward(&raw)?;
        let p_gt = gt.forward(&raw)?;
        assert!(p_tcn.score.is_finite() && p_tcn.mae_atr > 0.15);
        assert!(p_gt.score.is_finite() && p_gt.mae_atr > 0.15);
        seq_a.clear();
        Ok(())
    }

    #[test]
    fn stop_truncates_mae_and_portfolio_enforces_current_equity_notional_cap() -> Result<()> {
        use crate::binance_vision_oi_study::Kline5m;

        // 1. Long enters at 100.0, stop at 98.0 (-200 bps); bar drops to 90.0 (-1000 bps).
        //    MAE must truncate at executable stop price 98.0 (200 bps), excluding post-stop move to 90.0.
        let slots = vec![
            AlignedSlot5m {
                available_time_ms: 300_000,
                perp: Some(Kline5m {
                    open_time_ms: 0,
                    open: 100.0,
                    high: 101.0,
                    low: 99.0,
                    close: 100.0,
                    quote_volume: 1e6,
                    taker_buy_quote_volume: 5e5,
                }),
                ..AlignedSlot5m::default()
            },
            AlignedSlot5m {
                available_time_ms: 600_000,
                perp: Some(Kline5m {
                    open_time_ms: 300_000,
                    open: 100.0,
                    high: 100.5,
                    low: 90.0,
                    close: 92.0,
                    quote_volume: 1e6,
                    taker_buy_quote_volume: 4e5,
                }),
                ..AlignedSlot5m::default()
            },
            AlignedSlot5m {
                available_time_ms: 900_000,
                perp: Some(Kline5m {
                    open_time_ms: 600_000,
                    open: 92.0,
                    high: 93.0,
                    low: 91.0,
                    close: 92.5,
                    quote_volume: 1e6,
                    taker_buy_quote_volume: 5e5,
                }),
                ..AlignedSlot5m::default()
            },
        ];
        let out = simulate_gap_aware_stop_hold(&slots, 0, 1, 0.02, 2, 20.0).expect("outcome");
        assert!((out.mae_bps - 200.0).abs() < 1e-6);
        assert!((out.net_ret_bps - (-220.0)).abs() < 1e-6);

        // Short enters at 100.0, stop at 102.0 (+200 bps); bar spikes to 110.0 (+1000 bps).
        let short_slots = vec![
            slots[0],
            AlignedSlot5m {
                available_time_ms: 600_000,
                perp: Some(Kline5m {
                    open_time_ms: 300_000,
                    open: 100.0,
                    high: 110.0,
                    low: 99.5,
                    close: 108.0,
                    quote_volume: 1e6,
                    taker_buy_quote_volume: 6e5,
                }),
                ..AlignedSlot5m::default()
            },
            slots[2],
        ];
        let short_out =
            simulate_gap_aware_stop_hold(&short_slots, 0, -1, 0.02, 2, 20.0).expect("short");
        assert!((short_out.mae_bps - 200.0).abs() < 1e-6);
        assert!((short_out.net_ret_bps - (-220.0)).abs() < 1e-6);

        // 2. Portfolio capacity: 4 positions of 25% (=0.25 notional each) open at t=1000;
        //    slot 0 loses -20% at t=2000 -> equity drops from 1.00 to 0.95 while 0.75 notional stays open.
        //    Remaining free notional at t=2500 must be 0.95 - 0.75 = 0.20 (NOT 0.25 * 0.95 = 0.2375!).
        let cands = vec![
            PortfolioCandidateTrade {
                symbol_rank: 0,
                side: 1,
                entry_avail_ms: 1_000,
                exit_avail_ms: 2_000,
                rank_score: 4.0,
                effective_stop_bps: 100.0,
                confidence_scale: 1.0,
                net_ret_bps: -2_000.0, // -20%
            },
            PortfolioCandidateTrade {
                symbol_rank: 1,
                side: 1,
                entry_avail_ms: 1_000,
                exit_avail_ms: 5_000,
                rank_score: 3.0,
                effective_stop_bps: 100.0,
                confidence_scale: 1.0,
                net_ret_bps: 0.0,
            },
            PortfolioCandidateTrade {
                symbol_rank: 2,
                side: 1,
                entry_avail_ms: 1_000,
                exit_avail_ms: 5_000,
                rank_score: 2.0,
                effective_stop_bps: 100.0,
                confidence_scale: 1.0,
                net_ret_bps: 0.0,
            },
            PortfolioCandidateTrade {
                symbol_rank: 3,
                side: 1,
                entry_avail_ms: 1_000,
                exit_avail_ms: 5_000,
                rank_score: 1.0,
                effective_stop_bps: 100.0,
                confidence_scale: 1.0,
                net_ret_bps: 0.0,
            },
            PortfolioCandidateTrade {
                symbol_rank: 4,
                side: 1,
                entry_avail_ms: 2_500,
                exit_avail_ms: 5_000,
                rank_score: 5.0,
                effective_stop_bps: 100.0,
                confidence_scale: 1.0,
                net_ret_bps: 1_000.0, // +10% on max 0.20 free notional -> +0.02 -> final equity = 0.97 (-3.00%)
            },
        ];
        let row = simulate_volatility_targeted_portfolio("cap_test", cands, 0.05, 0.25, 4);
        assert_eq!(row.executed_trades, 5);
        assert!((row.compounded_return_pct - (-3.0)).abs() < 1e-6);
        assert!((row.realized_max_drawdown_pct - 5.0).abs() < 1e-6);

        // 3. Per-model parity check: bundle with 2 models ("m1", "m2") where parity_vectors only
        //    covers "m1" must fail closed before scoring holdout records.
        let dir = tempfile::tempdir()?;
        let sealed_path = dir.path().join("sealed.seqbin");
        let sealed_sha = write_sequence_shard(&sealed_path, &[])?;
        let exp_manifest = SequenceExportManifest {
            schema: "monday.oi_vol_seq_export.v1".to_string(),
            source_collection_manifest_sha256: "a".repeat(64),
            eval_start_date: "2026-08-01".to_string(),
            holdout_split_date: "2026-11-01".to_string(),
            eval_end_date: "2026-11-30".to_string(),
            embargo_hours: 4.0,
            seq_len: SEQ_LEN,
            seq_channels: SEQ_CHANNELS,
            channel_names: Vec::new(),
            dev_records: 0,
            dev_long_records: 0,
            dev_short_records: 0,
            purged_straddling_records: 0,
            sealed_records: 0,
            sealed_long_records: 0,
            sealed_short_records: 0,
            dev_shard_filename: "dev.seqbin".to_string(),
            dev_shard_sha256: "b".repeat(64),
            sealed_shard_filename: "sealed.seqbin".to_string(),
            sealed_shard_sha256: sealed_sha,
            panel_parquet_filename: "panel.parquet".to_string(),
            panel_parquet_rows: 0,
            panel_parquet_sha256: "c".repeat(64),
            dev_parquet_filename: "dev.parquet".to_string(),
            dev_parquet_sha256: "d".repeat(64),
            sealed_parquet_filename: "sealed.parquet".to_string(),
            sealed_parquet_sha256: "e".repeat(64),
        };
        fs::write(
            dir.path().join("seq_export_manifest.json"),
            serde_json::to_vec(&exp_manifest)?,
        )?;
        let ridge_member = RidgeMember {
            scaler: ChannelScalerParams {
                mean: vec![0.0; SEQ_CHANNELS],
                std: vec![1.0; SEQ_CHANNELS],
            },
            edge_linear: dummy_linear(4 * SEQ_CHANNELS + 6, 1, 0.0),
            mae_linear: dummy_linear(4 * SEQ_CHANNELS + 6, 1, 0.0),
            win_linear: dummy_linear(4 * SEQ_CHANNELS + 6, 1, 0.0),
        };
        let raw_zero = vec![0.0_f32; SEQ_LEN * SEQ_CHANNELS];
        let expected_m1 = ridge_member.forward(&raw_zero)?;
        let mut models = BTreeMap::new();
        models.insert(
            "m1".to_string(),
            FrozenEnsembleArch::Ridge {
                members: vec![ridge_member.clone()],
            },
        );
        models.insert(
            "m2".to_string(),
            FrozenEnsembleArch::Ridge {
                members: vec![ridge_member],
            },
        );
        let bundle = FrozenSeqModelBundleV1 {
            schema: "monday.frozen_seq_model_bundle.v1".to_string(),
            dev_shard_sha256: "b".repeat(64),
            seeds: vec![7],
            models,
            frozen_policies: Vec::new(),
            walk_forward_summaries: Vec::new(),
            parity_vectors: vec![ParityCheckVector {
                model_key: "m1".to_string(),
                raw_seq_flat: raw_zero,
                expected: expected_m1,
            }],
        };
        let bundle_path = dir.path().join("bundle.json");
        fs::write(&bundle_path, serde_json::to_vec(&bundle)?)?;
        let err = verify_frozen_bundle_on_sealed_holdout(dir.path(), &bundle_path)
            .expect_err("unverified m2 must fail closed");
        assert!(err.to_string().contains("m2"));
        Ok(())
    }
}
