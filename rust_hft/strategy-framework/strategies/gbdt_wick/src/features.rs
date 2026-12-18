use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use crate::config::{EXPECTED_SYMBOL_COUNT, FEATURE_COUNT};
use crate::ring_buffer::MultiSymbolBarRing;

/// A change to ordered names, rank semantics or numeric encoding requires a new version.
pub const FEATURE_SCHEMA: &str = "monday.strategy_b.features.v1";
pub const FEATURE_NAMES: [&str; FEATURE_COUNT] = [
    "is_long",
    "r1m",
    "r5m",
    "r15m",
    "r60m",
    "r240m",
    "r1440m",
    "dir_r5m",
    "dir_r15m",
    "dir_r60m",
    "dir_r240m",
    "atr15_bps",
    "atr60_bps",
    "atr240_bps",
    "atr_ratio_15_240",
    "atr_ratio_60_1440",
    "depth_over_atr60",
    "depth_over_atr240",
    "z_close_60m",
    "z_close_240m",
    "dd_from_240m_hi",
    "rally_from_240m_lo",
    "consec_adverse_bars",
    "log_tv_60m",
    "log_tv_1440m",
    "tv_surge_5_60",
    "tv_surge_15_240",
    "tv_rank_cs",
    "btc_r5m",
    "btc_r15m",
    "btc_r60m",
    "btc_r240m",
    "btc_abs_r15m",
    "btc_atr60_bps",
    "btc_vol_ratio_15_240",
    "btc_dir_r15m",
    "cs_frac_down_5m",
    "cs_frac_down_15m",
    "cs_frac_down_60m",
    "cs_med_r15m",
    "cs_disp_15m",
    "sym_rel_btc_15m",
    "sym_rel_btc_60m",
    "recent_wicks_5m",
    "recent_wicks_15m",
    "recent_wicks_60m",
    "hour_sin",
    "hour_cos",
    "dow_sin",
    "dow_cos",
    "depth_bps",
];

pub const CB_RECENT_WICKS_15M_THRESHOLD: f64 = 8.0;
pub const CB_BTC_R15M_THRESHOLD_BPS: f64 = -150.0;
pub const CB_BTC_R60M_THRESHOLD_BPS: f64 = -250.0;
pub const CB_CS_FRAC_DOWN_15M_THRESHOLD: f64 = 0.90;
pub const CB_CS_MED_R15M_THRESHOLD_BPS: f64 = -80.0;
pub const WICK_RANGE_THRESHOLD: f64 = 0.012;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MarketSyncRegime {
    Isolated,
    PartialSync,
    BroadSync,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MarketRegimeSnapshot {
    pub regime: MarketSyncRegime,
    pub btc_r60m: f64,
    pub cs_med_r60m: f64,
    pub cs_frac_down_60m_50bp: f64,
    pub cs_n_down_60m_100bp: u32,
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

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CircuitBreakerSnapshot {
    pub triggered: bool,
    pub recent_wicks_15m: f64,
    pub btc_r15m: f64,
    pub btc_r60m: f64,
    pub cs_frac_down_15m: f64,
    pub cs_med_r15m: f64,
    pub cond_recent_wicks_15m: bool,
    pub cond_btc_r15m: bool,
    pub cond_btc_r60m: bool,
    pub cond_cs_waterfall: bool,
}

pub fn compute_features_and_breaker(
    ring: &MultiSymbolBarRing,
    depth_bps: f64,
    bar_close_ms: i64,
) -> Option<(
    [[f32; FEATURE_COUNT]; EXPECTED_SYMBOL_COUNT],
    CircuitBreakerSnapshot,
)> {
    compute_features_breaker_and_regime(ring, depth_bps, bar_close_ms)
        .map(|(features, cb, _)| (features, cb))
}

pub fn compute_features_breaker_and_regime(
    ring: &MultiSymbolBarRing,
    depth_bps: f64,
    bar_close_ms: i64,
) -> Option<(
    [[f32; FEATURE_COUNT]; EXPECTED_SYMBOL_COUNT],
    CircuitBreakerSnapshot,
    MarketRegimeSnapshot,
)> {
    if ring.symbol_count() != EXPECTED_SYMBOL_COUNT || !ring.is_ready() {
        return None;
    }

    const NS: usize = EXPECTED_SYMBOL_COUNT;
    let hot = ring.hot_states();

    // Keep only cross-sectional inputs in scratch arrays. Other columns are
    // consumed once per symbol while writing its output row.
    let mut r5m = [0.0; NS];
    let mut r15m = [0.0; NS];
    let mut r60m = [0.0; NS];
    let mut tv1440 = [0.0; NS];
    let mut rw5_total = 0_u32;
    let mut rw15_total = 0_u32;
    let mut rw60_total = 0_u32;

    for s in 0..NS {
        let st = &hot[s];
        r5m[s] = st.r5m;
        r15m[s] = st.r15m;
        r60m[s] = st.r60m;
        tv1440[s] = st.tv1440.mean();
        rw5_total += u32::from(st.wick5);
        rw15_total += u32::from(st.wick15);
        rw60_total += u32::from(st.wick60);
    }

    let mut tv_rank_order: [usize; NS] = std::array::from_fn(|i| i);
    tv_rank_order.sort_by(|&a, &b| {
        let ka = nan_to_neg_one(tv1440[a]);
        let kb = nan_to_neg_one(tv1440[b]);
        ka.total_cmp(&kb)
    });
    let mut tv_rank_cs = [0.0_f64; NS];
    let rank_denom = (NS - 1) as f64;
    for (rank, &sym_idx) in tv_rank_order.iter().enumerate() {
        tv_rank_cs[sym_idx] = (rank as f64) / rank_denom;
    }

    let btc = ring.btc_idx();
    let btc_r5_v = r5m[btc];
    let btc_r15_v = r15m[btc];
    let btc_r60_v = r60m[btc];
    let btc_r240_v = hot[btc].r240m;
    let btc_abs_r15_v = btc_r15_v.abs();
    let btc_atr60_v = hot[btc].atr60.mean();
    let btc_vol_ratio_v = hot[btc].atr15.mean() / np_maximum(hot[btc].atr240.mean(), 1.0);

    let cs_fd5_v = frac_negative(&r5m);
    let cs_fd15_v = frac_negative(&r15m);
    let cs_fd60_v = frac_negative(&r60m);
    let cs_med15_v = nanmedian_36(&r15m);
    let cs_med60_v = nanmedian_36(&r60m);
    let cs_disp15_v = nanstd_ddof0(&r15m, nanmean(&r15m));

    let mut n_down60_50bp = 0_u32;
    let mut n_down60_100bp = 0_u32;
    for &ret in &r60m {
        if ret <= REGIME_DOWN_50BP_THRESHOLD_BPS {
            n_down60_50bp += 1;
            if ret <= REGIME_DOWN_100BP_THRESHOLD_BPS {
                n_down60_100bp += 1;
            }
        }
    }
    let cs_fdown60_50_v = f64::from(n_down60_50bp) / (NS as f64);
    let regime_snapshot = MarketRegimeSnapshot {
        regime: classify_market_sync_regime(btc_r60_v, cs_med60_v, cs_fdown60_50_v, n_down60_100bp),
        btc_r60m: btc_r60_v,
        cs_med_r60m: cs_med60_v,
        cs_frac_down_60m_50bp: cs_fdown60_50_v,
        cs_n_down_60m_100bp: n_down60_100bp,
    };

    let rw5_v = f64::from(rw5_total);
    let rw15_v = f64::from(rw15_total);
    let rw60_v = f64::from(rw60_total);

    let cond_recent_wicks_15m = rw15_v >= CB_RECENT_WICKS_15M_THRESHOLD;
    let cond_btc_r15m = !btc_r15_v.is_finite() || btc_r15_v <= CB_BTC_R15M_THRESHOLD_BPS;
    let cond_btc_r60m = !btc_r60_v.is_finite() || btc_r60_v <= CB_BTC_R60M_THRESHOLD_BPS;
    let cond_cs_waterfall =
        cs_fd15_v >= CB_CS_FRAC_DOWN_15M_THRESHOLD && cs_med15_v <= CB_CS_MED_R15M_THRESHOLD_BPS;
    let triggered = cond_recent_wicks_15m || cond_btc_r15m || cond_btc_r60m || cond_cs_waterfall;

    let cb_snapshot = CircuitBreakerSnapshot {
        triggered,
        recent_wicks_15m: rw15_v,
        btc_r15m: btc_r15_v,
        btc_r60m: btc_r60_v,
        cs_frac_down_15m: cs_fd15_v,
        cs_med_r15m: cs_med15_v,
        cond_recent_wicks_15m,
        cond_btc_r15m,
        cond_btc_r60m,
        cond_cs_waterfall,
    };

    let ts_sec = bar_close_ms.div_euclid(1_000);
    let hr = (ts_sec.rem_euclid(86_400) as f64) / 3_600.0;
    let dow = ((ts_sec.div_euclid(86_400) + 3).rem_euclid(7)) as f64;
    let hour_sin = (2.0 * PI * hr / 24.0).sin();
    let hour_cos = (2.0 * PI * hr / 24.0).cos();
    let dow_sin = (2.0 * PI * dow / 7.0).sin();
    let dow_cos = (2.0 * PI * dow / 7.0).cos();

    // Derive shared f32 columns once. Copying the template keeps the live
    // path and offline export on the same conversion and non-finite policy.
    let mut common = [0.0_f32; FEATURE_COUNT];
    common[0] = 1.0;
    common[28..41].copy_from_slice(
        &[
            btc_r5_v,
            btc_r15_v,
            btc_r60_v,
            btc_r240_v,
            btc_abs_r15_v,
            btc_atr60_v,
            btc_vol_ratio_v,
            btc_r15_v,
            cs_fd5_v,
            cs_fd15_v,
            cs_fd60_v,
            cs_med15_v,
            cs_disp15_v,
        ]
        .map(feature_f32),
    );
    common[43..].copy_from_slice(
        &[
            rw5_v, rw15_v, rw60_v, hour_sin, hour_cos, dow_sin, dow_cos, depth_bps,
        ]
        .map(feature_f32),
    );

    let features = std::array::from_fn(|s| {
        let st = &hot[s];
        let atr15 = st.atr15.mean();
        let atr60 = st.atr60.mean();
        let atr240 = st.atr240.mean();
        let atr1440 = st.atr1440.mean();
        let (diff60, std60) = st.var60.zscore_parts(st.c_last, st.c_ref);
        let (diff240, std240) = st.var240.zscore_parts(st.c_last, st.c_ref);
        let log_tv = |v| np_maximum(v, 0.0).ln_1p();
        let log_tv_60 = log_tv(st.tv60.mean());
        let mut row = common;
        row[1..7].copy_from_slice(
            &[st.r1m, st.r5m, st.r15m, st.r60m, st.r240m, st.r1440m].map(feature_f32),
        );
        row.copy_within(2..6, 7); // Long-only directional returns.
        row[11..28].copy_from_slice(
            &[
                atr15,
                atr60,
                atr240,
                atr15 / np_maximum(atr240, 1.0),
                atr60 / np_maximum(atr1440, 1.0),
                depth_bps / np_maximum(atr60, 1.0),
                depth_bps / np_maximum(atr240, 1.0),
                np_clip(diff60 / np_maximum(std60, 1e-8), -10.0, 10.0),
                np_clip(diff240 / np_maximum(std240, 1e-8), -10.0, 10.0),
                1e4 * (st.c_last - st.hi240) / np_maximum(st.hi240, 1e-12),
                1e4 * (st.c_last - st.lo240) / np_maximum(st.lo240, 1e-12),
                f64::from(st.consec_streak),
                log_tv_60,
                log_tv(tv1440[s]),
                log_tv(st.tv5.mean()) - log_tv_60,
                log_tv(st.tv15.mean()) - log_tv(st.tv240.mean()),
                tv_rank_cs[s],
            ]
            .map(feature_f32),
        );
        row[41] = feature_f32(st.r15m - btc_r15_v);
        row[42] = feature_f32(st.r60m - btc_r60_v);
        row
    });

    Some((features, cb_snapshot, regime_snapshot))
}

/// Patch ONLY the three depth-dependent columns (`depth_over_atr60`, `depth_over_atr240`,
/// `depth_bps`) in place for compacted symbol rows `rows[i]` corresponding to `sym_indices[i]`.
/// Bit-identical to recomputing `compute_features_and_breaker(ring, depth_bps, bar_close_ms)`.
pub fn update_compacted_features_for_depth(
    rows: &mut [[f32; FEATURE_COUNT]],
    sym_indices: &[usize],
    ring: &MultiSymbolBarRing,
    depth_bps: f64,
) {
    debug_assert_eq!(rows.len(), sym_indices.len());
    let hot = ring.hot_states();
    let depth_col = feature_f32(depth_bps);
    for (row, &sym_idx) in rows.iter_mut().zip(sym_indices.iter()) {
        let st = &hot[sym_idx];
        row[16] = feature_f32(depth_bps / np_maximum(st.atr60.mean(), 1.0));
        row[17] = feature_f32(depth_bps / np_maximum(st.atr240.mean(), 1.0));
        row[50] = depth_col;
    }
}

#[inline]
fn feature_f32(value: f64) -> f32 {
    let value = value as f32;
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

#[inline]
pub(crate) fn np_maximum(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a >= b {
        a
    } else {
        b
    }
}

#[inline]
fn np_clip(val: f64, lo: f64, hi: f64) -> f64 {
    if val.is_nan() {
        f64::NAN
    } else if val < lo {
        lo
    } else if val > hi {
        hi
    } else {
        val
    }
}

#[inline]
fn nan_to_neg_one(val: f64) -> f64 {
    if val.is_nan() {
        -1.0
    } else if val == f64::INFINITY {
        f64::MAX
    } else if val == f64::NEG_INFINITY {
        f64::MIN
    } else {
        val
    }
}

fn nanmean(slice: &[f64]) -> f64 {
    let mut sum = 0.0_f64;
    let mut count = 0_usize;
    for &x in slice {
        if !x.is_nan() {
            sum += x;
            count += 1;
        }
    }
    if count == 0 {
        f64::NAN
    } else {
        sum / (count as f64)
    }
}

fn nanstd_ddof0(slice: &[f64], mean: f64) -> f64 {
    if mean.is_nan() {
        return f64::NAN;
    }
    let mut sq_sum = 0.0_f64;
    let mut count = 0_usize;
    for &x in slice {
        if !x.is_nan() {
            let d = x - mean;
            sq_sum += d * d;
            count += 1;
        }
    }
    if count == 0 {
        f64::NAN
    } else {
        (sq_sum / (count as f64)).sqrt()
    }
}

fn frac_negative(slice: &[f64]) -> f64 {
    let count = slice.iter().filter(|&&x| x < 0.0).count();
    (count as f64) / (slice.len() as f64)
}

fn nanmedian_36(slice: &[f64; EXPECTED_SYMBOL_COUNT]) -> f64 {
    let mut vals = [0.0_f64; EXPECTED_SYMBOL_COUNT];
    let mut n = 0_usize;
    for &x in slice {
        if !x.is_nan() {
            vals[n] = x;
            n += 1;
        }
    }
    if n == 0 {
        return f64::NAN;
    }
    let valid = &mut vals[..n];
    valid.sort_by(f64::total_cmp);
    let mid = n / 2;
    if n % 2 == 1 {
        valid[mid]
    } else {
        0.5 * (valid[mid - 1] + valid[mid])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ESTABLISHED_ALL_36, FROZEN_GRACE_WINDOW_MS};
    use crate::ring_buffer::{OhlcvBar, MINUTE_MS, WARMUP_BARS_REQUIRED};

    fn nanmax(slice: &[f64]) -> f64 {
        let mut best: Option<f64> = None;
        for &x in slice {
            if !x.is_nan() {
                best = Some(match best {
                    Some(cur) if cur >= x => cur,
                    _ => x,
                });
            }
        }
        best.unwrap_or(f64::NAN)
    }

    fn nanmin(slice: &[f64]) -> f64 {
        let mut best: Option<f64> = None;
        for &x in slice {
            if !x.is_nan() {
                best = Some(match best {
                    Some(cur) if cur <= x => cur,
                    _ => x,
                });
            }
        }
        best.unwrap_or(f64::NAN)
    }

    fn compute_features_and_breaker_reference(
        ring: &MultiSymbolBarRing,
        depth_bps: f64,
        bar_close_ms: i64,
    ) -> Option<(
        [[f32; FEATURE_COUNT]; EXPECTED_SYMBOL_COUNT],
        CircuitBreakerSnapshot,
    )> {
        if ring.symbol_count() != EXPECTED_SYMBOL_COUNT || !ring.is_ready() {
            return None;
        }
        const NS: usize = EXPECTED_SYMBOL_COUNT;
        const W: usize = WARMUP_BARS_REQUIRED;

        let mut r1m = [0.0_f64; NS];
        let mut r5m = [0.0_f64; NS];
        let mut r15m = [0.0_f64; NS];
        let mut r60m = [0.0_f64; NS];
        let mut r240m = [0.0_f64; NS];
        let mut r1440m = [0.0_f64; NS];
        let mut atr15 = [0.0_f64; NS];
        let mut atr60 = [0.0_f64; NS];
        let mut atr240 = [0.0_f64; NS];
        let mut atr1440 = [0.0_f64; NS];
        let mut z60 = [0.0_f64; NS];
        let mut z240 = [0.0_f64; NS];
        let mut dd240 = [0.0_f64; NS];
        let mut rl240 = [0.0_f64; NS];
        let mut consec = [0.0_f64; NS];
        let mut tv5 = [0.0_f64; NS];
        let mut tv15 = [0.0_f64; NS];
        let mut tv60 = [0.0_f64; NS];
        let mut tv240 = [0.0_f64; NS];
        let mut tv1440 = [0.0_f64; NS];
        let mut wick_counts_60 = [0_u32; 60];

        let mut o_buf = vec![0.0_f64; W];
        let mut h_buf = vec![0.0_f64; W];
        let mut l_buf = vec![0.0_f64; W];
        let mut c_buf = vec![0.0_f64; W];
        let mut tv_buf = vec![0.0_f64; W];
        let mut hl_buf = vec![0.0_f64; W];

        for s in 0..NS {
            let deque = ring.ring_slice(s)?;
            let start = deque.len() - W;
            for (j, bar) in deque.iter().skip(start).enumerate() {
                o_buf[j] = bar.open;
                h_buf[j] = bar.high;
                l_buf[j] = bar.low;
                c_buf[j] = bar.close;
                tv_buf[j] = bar.turnover;
                hl_buf[j] = 1e4 * (bar.high - bar.low) / np_maximum(bar.open, 1e-12);
            }
            let c_last = c_buf[W - 1];
            let lc_last = np_maximum(c_last, 1e-12).ln();
            r1m[s] = 1e4 * (lc_last - np_maximum(c_buf[W - 2], 1e-12).ln());
            r5m[s] = 1e4 * (lc_last - np_maximum(c_buf[W - 6], 1e-12).ln());
            r15m[s] = 1e4 * (lc_last - np_maximum(c_buf[W - 16], 1e-12).ln());
            r60m[s] = 1e4 * (lc_last - np_maximum(c_buf[W - 61], 1e-12).ln());
            r240m[s] = 1e4 * (lc_last - np_maximum(c_buf[W - 241], 1e-12).ln());
            r1440m[s] = 1e4 * (lc_last - np_maximum(c_buf[W - 1441], 1e-12).ln());

            atr15[s] = nanmean(&hl_buf[W - 15..W]);
            atr60[s] = nanmean(&hl_buf[W - 60..W]);
            atr240[s] = nanmean(&hl_buf[W - 240..W]);
            atr1440[s] = nanmean(&hl_buf[W - 1440..W]);

            let c60_mean = nanmean(&c_buf[W - 60..W]);
            let c60_std = nanstd_ddof0(&c_buf[W - 60..W], c60_mean);
            z60[s] = np_clip((c_last - c60_mean) / np_maximum(c60_std, 1e-8), -10.0, 10.0);

            let c240_mean = nanmean(&c_buf[W - 240..W]);
            let c240_std = nanstd_ddof0(&c_buf[W - 240..W], c240_mean);
            z240[s] = np_clip(
                (c_last - c240_mean) / np_maximum(c240_std, 1e-8),
                -10.0,
                10.0,
            );

            let hi240 = nanmax(&h_buf[W - 240..W]);
            let lo240 = nanmin(&l_buf[W - 240..W]);
            dd240[s] = 1e4 * (c_last - hi240) / np_maximum(hi240, 1e-12);
            rl240[s] = 1e4 * (c_last - lo240) / np_maximum(lo240, 1e-12);

            let mut st = 0.0_f64;
            for j in (W - 30)..W {
                if c_buf[j] > o_buf[j] {
                    st = if st > 0.0 { st + 1.0 } else { 1.0 };
                } else if c_buf[j] < o_buf[j] {
                    st = if st < 0.0 { st - 1.0 } else { -1.0 };
                } else {
                    st = 0.0;
                }
            }
            consec[s] = st;

            tv5[s] = nanmean(&tv_buf[W - 5..W]);
            tv15[s] = nanmean(&tv_buf[W - 15..W]);
            tv60[s] = nanmean(&tv_buf[W - 60..W]);
            tv240[s] = nanmean(&tv_buf[W - 240..W]);
            tv1440[s] = nanmean(&tv_buf[W - 1440..W]);

            for (offset, count) in wick_counts_60.iter_mut().enumerate() {
                let j = W - 60 + offset;
                let denom = np_maximum(o_buf[j], 1e-12);
                let down_wick = (o_buf[j] - l_buf[j]) / denom >= WICK_RANGE_THRESHOLD;
                let up_wick = (h_buf[j] - o_buf[j]) / denom >= WICK_RANGE_THRESHOLD;
                if down_wick || up_wick {
                    *count += 1;
                }
            }
        }

        let mut tv_rank_order: [usize; NS] = std::array::from_fn(|i| i);
        tv_rank_order.sort_by(|&a, &b| {
            let ka = nan_to_neg_one(tv1440[a]);
            let kb = nan_to_neg_one(tv1440[b]);
            ka.total_cmp(&kb)
        });
        let mut tv_rank_cs = [0.0_f64; NS];
        let rank_denom = (NS - 1) as f64;
        for (rank, &sym_idx) in tv_rank_order.iter().enumerate() {
            tv_rank_cs[sym_idx] = (rank as f64) / rank_denom;
        }

        let btc = ring.btc_idx();
        let btc_r5_v = r5m[btc];
        let btc_r15_v = r15m[btc];
        let btc_r60_v = r60m[btc];
        let btc_r240_v = r240m[btc];
        let btc_abs_r15_v = btc_r15_v.abs();
        let btc_atr60_v = atr60[btc];
        let btc_vol_ratio_v = atr15[btc] / np_maximum(atr240[btc], 1.0);

        let cs_fd5_v = frac_negative(&r5m);
        let cs_fd15_v = frac_negative(&r15m);
        let cs_fd60_v = frac_negative(&r60m);
        let cs_med15_v = nanmedian_36(&r15m);
        let cs_disp15_v = nanstd_ddof0(&r15m, nanmean(&r15m));

        let rw5_v: f64 = wick_counts_60[55..60].iter().map(|&c| f64::from(c)).sum();
        let rw15_v: f64 = wick_counts_60[45..60].iter().map(|&c| f64::from(c)).sum();
        let rw60_v: f64 = wick_counts_60.iter().map(|&c| f64::from(c)).sum();

        let cond_recent_wicks_15m = rw15_v >= CB_RECENT_WICKS_15M_THRESHOLD;
        let cond_btc_r15m = !btc_r15_v.is_finite() || btc_r15_v <= CB_BTC_R15M_THRESHOLD_BPS;
        let cond_btc_r60m = !btc_r60_v.is_finite() || btc_r60_v <= CB_BTC_R60M_THRESHOLD_BPS;
        let cond_cs_waterfall = cs_fd15_v >= CB_CS_FRAC_DOWN_15M_THRESHOLD
            && cs_med15_v <= CB_CS_MED_R15M_THRESHOLD_BPS;
        let triggered =
            cond_recent_wicks_15m || cond_btc_r15m || cond_btc_r60m || cond_cs_waterfall;

        let cb_snapshot = CircuitBreakerSnapshot {
            triggered,
            recent_wicks_15m: rw15_v,
            btc_r15m: btc_r15_v,
            btc_r60m: btc_r60_v,
            cs_frac_down_15m: cs_fd15_v,
            cs_med_r15m: cs_med15_v,
            cond_recent_wicks_15m,
            cond_btc_r15m,
            cond_btc_r60m,
            cond_cs_waterfall,
        };

        let ts_sec = bar_close_ms.div_euclid(1_000);
        let hr = (ts_sec.rem_euclid(86_400) as f64) / 3_600.0;
        let dow = ((ts_sec.div_euclid(86_400) + 3).rem_euclid(7)) as f64;
        let hour_sin = (2.0 * PI * hr / 24.0).sin();
        let hour_cos = (2.0 * PI * hr / 24.0).cos();
        let dow_sin = (2.0 * PI * dow / 7.0).sin();
        let dow_cos = (2.0 * PI * dow / 7.0).cos();

        let mut features = [[0.0_f32; FEATURE_COUNT]; NS];
        for s in 0..NS {
            let log_tv_5 = np_maximum(tv5[s], 0.0).ln_1p();
            let log_tv_15 = np_maximum(tv15[s], 0.0).ln_1p();
            let log_tv_60 = np_maximum(tv60[s], 0.0).ln_1p();
            let log_tv_240 = np_maximum(tv240[s], 0.0).ln_1p();
            let log_tv_1440 = np_maximum(tv1440[s], 0.0).ln_1p();

            let row_f64: [f64; FEATURE_COUNT] = [
                1.0,
                r1m[s],
                r5m[s],
                r15m[s],
                r60m[s],
                r240m[s],
                r1440m[s],
                r5m[s],
                r15m[s],
                r60m[s],
                r240m[s],
                atr15[s],
                atr60[s],
                atr240[s],
                atr15[s] / np_maximum(atr240[s], 1.0),
                atr60[s] / np_maximum(atr1440[s], 1.0),
                depth_bps / np_maximum(atr60[s], 1.0),
                depth_bps / np_maximum(atr240[s], 1.0),
                z60[s],
                z240[s],
                dd240[s],
                rl240[s],
                consec[s],
                log_tv_60,
                log_tv_1440,
                log_tv_5 - log_tv_60,
                log_tv_15 - log_tv_240,
                tv_rank_cs[s],
                btc_r5_v,
                btc_r15_v,
                btc_r60_v,
                btc_r240_v,
                btc_abs_r15_v,
                btc_atr60_v,
                btc_vol_ratio_v,
                btc_r15_v,
                cs_fd5_v,
                cs_fd15_v,
                cs_fd60_v,
                cs_med15_v,
                cs_disp15_v,
                r15m[s] - btc_r15_v,
                r60m[s] - btc_r60_v,
                rw5_v,
                rw15_v,
                rw60_v,
                hour_sin,
                hour_cos,
                dow_sin,
                dow_cos,
                depth_bps,
            ];
            for (dst, &val) in features[s].iter_mut().zip(row_f64.iter()) {
                let v32 = val as f32;
                *dst = if v32.is_finite() { v32 } else { 0.0_f32 };
            }
        }
        Some((features, cb_snapshot))
    }

    #[test]
    fn incremental_soa_matches_reference_across_5500_stress_bars() {
        let symbols: Vec<String> = ESTABLISHED_ALL_36
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let mut ring = MultiSymbolBarRing::new(symbols, FROZEN_GRACE_WINDOW_MS).expect("ring");

        // Total bars = 1,445 warmup + 5,200 live = 6,645 consecutive bars (> 4x 1440 re-anchor cycles!)
        const TOTAL_BARS: usize = WARMUP_BARS_REQUIRED + 5_200;
        let base_open_ms = 1_765_152_000_000_i64;
        let mut max_abs_diff = 0.0_f64;
        let mut compared_minutes = 0_usize;

        for step in 0..TOTAL_BARS {
            let open_ms = base_open_ms + (step as i64) * MINUTE_MS;
            for s in 0..EXPECTED_SYMBOL_COUNT {
                // Diverse stress regimes across symbols:
                // s=0 (BTC): $100,000 scale with tiny $0.05..$10 moves (catastrophic cancellation probe)
                // s=1: $0.0001 micro-cap scale
                // s=2: zero-turnover flat bars (and occasional spike)
                // s=3: NaN bursts entering and leaving every window (5, 15, 60, 240, 1440)
                // s=4: 50x volatility spikes & crashes (triggers re-anchor and monotonic deque stress)
                // s=5..35: mixed realistic oscillatory + trend regimes
                let phase = ((step * 31 + s * 17) % 197) as f64 / 197.0;
                let bar = match s {
                    0 => {
                        let c = 100_000.0 + (phase - 0.5) * 4.0 + ((step % 50) as f64) * 0.01;
                        let o = c - (phase - 0.5) * 0.5;
                        OhlcvBar {
                            bar_open_ms: open_ms,
                            open: o,
                            high: o.max(c) + 0.25,
                            low: o.min(c) - 0.25,
                            close: c,
                            turnover: 1_500_000.0 + phase * 250_000.0,
                        }
                    }
                    1 => {
                        let c = 0.0001 * (1.0 + (phase - 0.5) * 0.02);
                        let o = 0.0001 * (1.0 + (phase - 0.5) * 0.015);
                        OhlcvBar {
                            bar_open_ms: open_ms,
                            open: o,
                            high: o.max(c) * 1.004,
                            low: o.min(c) * 0.996,
                            close: c,
                            turnover: 5_000.0 * (1.0 + phase),
                        }
                    }
                    2 => OhlcvBar {
                        bar_open_ms: open_ms,
                        open: 42.0,
                        high: 42.0,
                        low: 42.0,
                        close: 42.0,
                        turnover: 0.0,
                    },
                    3 => {
                        if (1_500..1_510).contains(&step)
                            || (2_000..2_250).contains(&step)
                            || step % 313 == 0
                        {
                            OhlcvBar {
                                bar_open_ms: open_ms,
                                open: f64::NAN,
                                high: f64::NAN,
                                low: f64::NAN,
                                close: f64::NAN,
                                turnover: f64::NAN,
                            }
                        } else {
                            let c = 25.0 + phase * 2.0;
                            OhlcvBar {
                                bar_open_ms: open_ms,
                                open: c * 0.999,
                                high: c * 1.003,
                                low: c * 0.997,
                                close: c,
                                turnover: 10_000.0 + phase * 1_000.0,
                            }
                        }
                    }
                    4 => {
                        let mult = if (2_500..2_520).contains(&step) {
                            50.0
                        } else if (3_500..3_520).contains(&step) {
                            0.05
                        } else {
                            1.0
                        };
                        let o = 10.0 * mult * (1.0 + (phase - 0.5) * 0.03);
                        let c = o * (1.0 + (phase - 0.5) * 0.04);
                        OhlcvBar {
                            bar_open_ms: open_ms,
                            open: o,
                            high: o.max(c) * 1.02,
                            low: o.min(c) * 0.98,
                            close: c,
                            turnover: 80_000.0 * mult,
                        }
                    }
                    _ => {
                        let base = 0.5 + (s as f64) * 7.3;
                        let trend = 1.0 + 0.00005 * ((step % 500) as f64 - 250.0);
                        let o = base * trend * (1.0 + (phase - 0.5) * 0.01);
                        let c = o * (1.0 + ((step + s) % 3) as f64 * 0.002 - 0.002);
                        let wick_boost = if (step + s) % 101 == 0 { 0.015 } else { 0.002 };
                        OhlcvBar {
                            bar_open_ms: open_ms,
                            open: o,
                            high: o.max(c) * (1.0 + wick_boost),
                            low: o.min(c) * (1.0 - wick_boost),
                            close: c,
                            turnover: 20_000.0 * (1.0 + phase) + (s as f64) * 100.0,
                        }
                    }
                };
                ring.ingest_closed_bar(s, bar).expect("ingest");
            }

            if step + 1 >= WARMUP_BARS_REQUIRED {
                // Compare every 10th bar + key transition boundaries (NaN bursts, spikes, re-anchors)
                let check_now = step % 10 == 0
                    || (1_498..1_520).contains(&step)
                    || (1_735..1_755).contains(&step)
                    || (2_245..2_265).contains(&step)
                    || (2_498..2_530).contains(&step)
                    || (2_875..2_895).contains(&step)
                    || (3_498..3_530).contains(&step)
                    || step + 1 == TOTAL_BARS;
                if check_now {
                    let close_ms = open_ms + MINUTE_MS;
                    let (fast_f, fast_cb) =
                        compute_features_and_breaker(&ring, 200.0, close_ms).expect("fast");
                    let (ref_f, ref_cb) =
                        compute_features_and_breaker_reference(&ring, 200.0, close_ms)
                            .expect("ref");
                    assert_eq!(
                        fast_cb.triggered, ref_cb.triggered,
                        "CB mismatch at step {step}"
                    );
                    assert_eq!(
                        fast_cb.recent_wicks_15m, ref_cb.recent_wicks_15m,
                        "wicks mismatch at step {step}"
                    );
                    for s in 0..EXPECTED_SYMBOL_COUNT {
                        for f in 0..FEATURE_COUNT {
                            let diff = (f64::from(fast_f[s][f]) - f64::from(ref_f[s][f])).abs();
                            max_abs_diff = max_abs_diff.max(diff);
                            assert!(
                                diff <= 1e-6,
                                "step={step} sym={s} feat={f}: fast={} ref={} diff={diff:e}",
                                fast_f[s][f],
                                ref_f[s][f]
                            );
                        }
                    }
                    compared_minutes += 1;
                }
            }
        }
        assert!(compared_minutes >= 600);
        eprintln!(
            "Incremental SoA 5,200-bar stress test ({compared_minutes} checked minutes): max_abs_diff={max_abs_diff:.3e}"
        );
    }

    #[test]
    fn btc_circuit_breaker_fails_closed_on_nan_and_infinite_returns() {
        let symbols: Vec<String> = ESTABLISHED_ALL_36
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let base_ts = 1_765_152_000_000_i64;
        let first_open = base_ts - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;

        for bad_close in [f64::NAN, f64::INFINITY] {
            let mut ring = MultiSymbolBarRing::new(symbols.clone(), 1_500).expect("ring");
            for step in 0..WARMUP_BARS_REQUIRED {
                let open_ms = first_open + (step as i64) * MINUTE_MS;
                for s in 0..EXPECTED_SYMBOL_COUNT {
                    ring.push_warmup_bar(
                        s,
                        OhlcvBar {
                            bar_open_ms: open_ms,
                            open: 100.0,
                            high: 100.1,
                            low: 99.9,
                            close: 100.0,
                            turnover: 1_000.0,
                        },
                    )
                    .expect("push warmup");
                }
            }
            let btc = ring.btc_idx();
            let (_, cb_before) =
                compute_features_and_breaker(&ring, 200.0, base_ts).expect("cb before");
            assert!(
                !cb_before.triggered,
                "healthy flat baseline must not trip CB"
            );

            let next_open_ms = base_ts;
            for s in 0..EXPECTED_SYMBOL_COUNT {
                let close = if s == btc { bad_close } else { 100.0 };
                ring.ingest_closed_bar(
                    s,
                    OhlcvBar {
                        bar_open_ms: next_open_ms,
                        open: 100.0,
                        high: 100.1,
                        low: 99.9,
                        close,
                        turnover: 1_000.0,
                    },
                )
                .expect("ingest corrupted btc bar");
            }
            let (features, cb_after) =
                compute_features_and_breaker(&ring, 200.0, next_open_ms + MINUTE_MS)
                    .expect("cb after");
            assert!(
                !cb_after.btc_r15m.is_finite(),
                "corrupt close {bad_close:?} must yield non-finite btc_r15m"
            );
            assert!(
                !cb_after.btc_r60m.is_finite(),
                "corrupt close {bad_close:?} must yield non-finite btc_r60m"
            );
            assert!(
                cb_after.cond_btc_r15m,
                "cond_btc_r15m must fail closed on {bad_close:?}"
            );
            assert!(
                cb_after.cond_btc_r60m,
                "cond_btc_r60m must fail closed on {bad_close:?}"
            );
            assert!(
                cb_after.triggered,
                "circuit breaker must fail closed on {bad_close:?}"
            );
            // Feature vector 0.0_f32 normalization invariant stays untouched.
            for row in &features {
                for &val in row {
                    assert!(val.is_finite(), "feature vector must stay finite");
                }
            }
        }
    }

    #[test]
    fn classify_market_sync_regime_matches_r31_contract_and_handles_non_finite() {
        assert_eq!(
            classify_market_sync_regime(25.0, -5.0, 0.10, 1),
            MarketSyncRegime::Isolated
        );
        assert_eq!(
            classify_market_sync_regime(0.1, -19.9, 0.05, 2),
            MarketSyncRegime::Isolated
        );
        assert_eq!(
            classify_market_sync_regime(5.0, -10.0, 0.20, 3),
            MarketSyncRegime::PartialSync
        );
        assert_eq!(
            classify_market_sync_regime(-10.0, -35.0, 0.30, 4),
            MarketSyncRegime::PartialSync
        );
        assert_eq!(
            classify_market_sync_regime(-50.0, -10.0, 0.10, 1),
            MarketSyncRegime::BroadSync
        );
        assert_eq!(
            classify_market_sync_regime(-10.0, -60.0, 0.10, 1),
            MarketSyncRegime::BroadSync
        );
        assert_eq!(
            classify_market_sync_regime(-10.0, -10.0, 0.50, 1),
            MarketSyncRegime::BroadSync
        );
        assert_eq!(
            classify_market_sync_regime(-10.0, -10.0, 0.10, 8),
            MarketSyncRegime::BroadSync
        );
        // Defensive non-finite handling never spuriously classifies as Isolated or BroadSync.
        assert_eq!(
            classify_market_sync_regime(f64::NAN, f64::NAN, f64::NAN, 0),
            MarketSyncRegime::PartialSync
        );
    }

    #[test]
    fn update_compacted_features_for_depth_matches_full_recompute_bit_for_bit() {
        let syms: Vec<String> = ESTABLISHED_ALL_36
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let mut ring = MultiSymbolBarRing::new(syms, FROZEN_GRACE_WINDOW_MS).expect("ring");
        let base_ts = 1_765_000_020_000_i64;
        for m in 0..WARMUP_BARS_REQUIRED {
            let open_ms = base_ts - ((WARMUP_BARS_REQUIRED - m) as i64) * MINUTE_MS;
            for s in 0..EXPECTED_SYMBOL_COUNT {
                let px = 100.0 + ((s as f64) * 0.5) + ((m % 17) as f64) * 0.1;
                ring.ingest_closed_bar(
                    s,
                    OhlcvBar {
                        bar_open_ms: open_ms,
                        open: px,
                        high: px * 1.004,
                        low: px * 0.996,
                        close: px * 1.001,
                        turnover: 2_000.0 + (s as f64) * 100.0,
                    },
                )
                .expect("bar");
            }
        }
        let (mut f200, _) = compute_features_and_breaker(&ring, 200.0, base_ts).expect("200");
        let (f120, _) = compute_features_and_breaker(&ring, 120.0, base_ts).expect("120");
        let all_idx: [usize; EXPECTED_SYMBOL_COUNT] = std::array::from_fn(|i| i);
        update_compacted_features_for_depth(&mut f200, &all_idx, &ring, 120.0);
        for s in 0..EXPECTED_SYMBOL_COUNT {
            for c in 0..FEATURE_COUNT {
                assert_eq!(
                    f200[s][c].to_bits(),
                    f120[s][c].to_bits(),
                    "mismatch at sym={s} col={c}"
                );
            }
        }
    }
}
