use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use crate::config::{EXPECTED_SYMBOL_COUNT, FEATURE_COUNT};
use crate::ring_buffer::{MultiSymbolBarRing, WARMUP_BARS_REQUIRED};

pub const CB_RECENT_WICKS_15M_THRESHOLD: f64 = 8.0;
pub const CB_BTC_R15M_THRESHOLD_BPS: f64 = -150.0;
pub const CB_BTC_R60M_THRESHOLD_BPS: f64 = -250.0;
pub const CB_CS_FRAC_DOWN_15M_THRESHOLD: f64 = 0.90;
pub const CB_CS_MED_R15M_THRESHOLD_BPS: f64 = -80.0;
pub const WICK_RANGE_THRESHOLD: f64 = 0.012;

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
) -> Option<([[f32; FEATURE_COUNT]; EXPECTED_SYMBOL_COUNT], CircuitBreakerSnapshot)> {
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
    let cs_med15_v = nanmedian(&r15m);
    let cs_disp15_v = nanstd_ddof0(&r15m, nanmean(&r15m));

    let rw5_v: f64 = wick_counts_60[55..60].iter().map(|&c| f64::from(c)).sum();
    let rw15_v: f64 = wick_counts_60[45..60].iter().map(|&c| f64::from(c)).sum();
    let rw60_v: f64 = wick_counts_60.iter().map(|&c| f64::from(c)).sum();

    let cond_recent_wicks_15m = rw15_v >= CB_RECENT_WICKS_15M_THRESHOLD;
    let cond_btc_r15m = btc_r15_v <= CB_BTC_R15M_THRESHOLD_BPS;
    let cond_btc_r60m = btc_r60_v <= CB_BTC_R60M_THRESHOLD_BPS;
    let cond_cs_waterfall =
        cs_fd15_v >= CB_CS_FRAC_DOWN_15M_THRESHOLD && cs_med15_v <= CB_CS_MED_R15M_THRESHOLD_BPS;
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

#[inline]
fn np_maximum(a: f64, b: f64) -> f64 {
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

fn frac_negative(slice: &[f64]) -> f64 {
    let count = slice.iter().filter(|&&x| x < 0.0).count();
    (count as f64) / (slice.len() as f64)
}

fn nanmedian(slice: &[f64]) -> f64 {
    let mut vals: Vec<f64> = slice.iter().copied().filter(|x| !x.is_nan()).collect();
    if vals.is_empty() {
        return f64::NAN;
    }
    vals.sort_by(f64::total_cmp);
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        0.5 * (vals[mid - 1] + vals[mid])
    }
}
