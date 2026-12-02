//! Monday Lite v3.2 Top-45 Cross-Venue Archive 44-Factor Causal Engine (`v32`).
//!
//! Single source of truth shared between `monday_lab_extract_v32` and `monday_lab_gate_v32`:
//!   - Ingests historical Bybit `ob200.zip` + `trades.csv.gz` + `oi_basis_funding.json`
//!     AND historical Binance Vision `aggTrades.zip` + `metrics.zip` across ALL Top-45 Crypto perps.
//!   - Strictly causal cross-venue timestamps:
//!       * Binance `aggTrades` shifted by `+cross_venue_delay_ms` (default `+8ms`)
//!       * Binance `metrics` (5m bars) shifted by `+300_000ms` (bar-close visibility only)
//!   - Computes 8 strictly signed cross-venue microstructure & whale positioning factors (`F36..F43`)
//!     appended to Bybit `F00..F35` -> exact 44F causal tensor (`MTCN44I8`) with 300s dynamic
//!     Triple-Barrier (`25-80 bps`) path labels.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use chrono::NaiveDateTime;
use zip::ZipArchive;

use crate::{CausalSeriesCursor, EwmaZ, NUM_F, UNSIGNED_MASK};

pub const NUM_F44: usize = 44;

pub const V32_EXTRA_FACTOR_NAMES: [&str; 8] = [
    "F36_Bn_TradePx_LeadGap_5s",
    "F37_Bn_TradePx_LeadGap_15s",
    "F38_Bn_AggTrade_Imb_5s",
    "F39_Bn_AggTrade_Imb_30s",
    "F40_Bn_Large_Sweep_10s",
    "F41_CrossVenue_Flow_Resonance_5s",
    "F42_Bn_Taker_BuySell_LogRatio_5m",
    "F43_Bn_TopTrader_PosLS_Delta_5m",
];

/// All 8 new v3.2 cross-venue factors (`F36..F43`) are strictly signed (flip sign on Long<->Short).
pub const UNSIGNED_MASK_44: [bool; NUM_F44] = {
    let mut m = [false; NUM_F44];
    let mut i = 0;
    while i < NUM_F {
        m[i] = UNSIGNED_MASK[i];
        i += 1;
    }
    m
};

#[derive(Clone, Copy, Debug)]
pub struct BnAggTrade {
    pub ts_ms: u64,
    pub price: f64,
    pub usd: f64,
    pub is_buy: bool,
}

/// Loads Binance Vision daily `{sym}-aggTrades-{day}.zip`, shifting timestamps by `+delay_ms`.
pub fn load_bn_agg_trades(path: &Path, delay_ms: u64) -> Vec<BnAggTrade> {
    let Ok(f) = File::open(path) else {
        return Vec::new();
    };
    let Ok(mut archive) = ZipArchive::new(f) else {
        return Vec::new();
    };
    let Ok(entry) = archive.by_index(0) else {
        return Vec::new();
    };
    let mut rdr = BufReader::with_capacity(512 * 1024, entry);
    let mut out = Vec::with_capacity(120_000);
    let mut line = String::with_capacity(128);
    let mut first = true;
    while rdr.read_line(&mut line).unwrap_or(0) > 0 {
        if first {
            first = false;
            if line.starts_with("agg_trade_id") {
                line.clear();
                continue;
            }
        }
        // agg_trade_id,price,quantity,first_trade_id,last_trade_id,transact_time,is_buyer_maker
        let mut it = line.trim_end().split(',');
        let _id = it.next();
        let px = it.next().and_then(|s| s.parse::<f64>().ok());
        let qty = it.next().and_then(|s| s.parse::<f64>().ok());
        let _f = it.next();
        let _l = it.next();
        let ts = it.next().and_then(|s| s.parse::<u64>().ok());
        let ibm = it.next().map(|s| s == "true" || s == "True");
        if let (Some(p), Some(q), Some(t), Some(buyer_is_maker)) = (px, qty, ts, ibm) {
            if p > 0.0 && q > 0.0 {
                out.push(BnAggTrade {
                    ts_ms: t.saturating_add(delay_ms),
                    price: p,
                    usd: p * q,
                    is_buy: !buyer_is_maker,
                });
            }
        }
        line.clear();
    }
    out.sort_unstable_by_key(|x| x.ts_ms);
    out
}

pub struct BnMetricsCursors {
    pub taker_log_ratio: CausalSeriesCursor,
    pub top_pos_log_ratio: CausalSeriesCursor,
}

/// Loads Binance Vision daily `{sym}-metrics-{day}.zip` with strict `+300_000ms` bar-close shift.
pub fn load_bn_metrics(path: &Path) -> BnMetricsCursors {
    let mut taker_pts: Vec<[f64; 2]> = Vec::new();
    let mut top_pts: Vec<[f64; 2]> = Vec::new();

    if let Ok(f) = File::open(path) {
        if let Ok(mut archive) = ZipArchive::new(f) {
            if let Ok(entry) = archive.by_index(0) {
                let mut rdr = BufReader::with_capacity(64 * 1024, entry);
                let mut line = String::with_capacity(256);
                let mut first = true;
                while rdr.read_line(&mut line).unwrap_or(0) > 0 {
                    if first {
                        first = false;
                        if line.starts_with("create_time") {
                            line.clear();
                            continue;
                        }
                    }
                    // 0:create_time, 1:symbol, 2:sum_oi, 3:sum_oi_val, 4:cnt_top_ls, 5:sum_top_ls, 6:cnt_ls, 7:sum_taker_ls_vol_ratio
                    let cols: Vec<&str> = line.trim_end().split(',').collect();
                    if cols.len() >= 8 {
                        if let Ok(ndt) = NaiveDateTime::parse_from_str(cols[0], "%Y-%m-%d %H:%M:%S")
                        {
                            let ts_ms = ndt.and_utc().timestamp_millis() as f64;
                            if let Ok(top_r) = cols[5].parse::<f64>() {
                                if top_r > 1e-6 {
                                    top_pts.push([ts_ms, top_r.ln()]);
                                }
                            }
                            if let Ok(tkr_r) = cols[7].parse::<f64>() {
                                if tkr_r > 1e-6 {
                                    taker_pts.push([ts_ms, tkr_r.ln()]);
                                }
                            }
                        }
                    }
                    line.clear();
                }
            }
        }
    }
    taker_pts.sort_by(|a, b| a[0].total_cmp(&b[0]));
    top_pts.sort_by(|a, b| a[0].total_cmp(&b[0]));

    BnMetricsCursors {
        taker_log_ratio: CausalSeriesCursor::new(&taker_pts, 300_000),
        top_pos_log_ratio: CausalSeriesCursor::new(&top_pts, 300_000),
    }
}

/// Strictly causal state for the 8 new cross-venue Binance microstructure & whale positioning factors.
pub struct CrossVenue32State {
    bn_last_px: f64,
    bn_has_px: bool,
    bn_gap_5s: VecDeque<(u64, f64)>,
    bn_gap_5s_sum: f64,
    bn_gap_15s: VecDeque<(u64, f64)>,
    bn_gap_15s_sum: f64,

    bn_tr_5s: VecDeque<(u64, f64, f64)>,
    bn_tr_5s_signed: f64,
    bn_tr_5s_abs: f64,

    bn_tr_30s: VecDeque<(u64, f64, f64)>,
    bn_tr_30s_signed: f64,
    bn_tr_30s_abs: f64,

    bn_large_10s: VecDeque<(u64, f64)>,
    bn_large_10s_sum: f64,
    ewma_tr_usd: f64,

    by_tr_5s: VecDeque<(u64, f64, f64)>,
    by_tr_5s_signed: f64,
    by_tr_5s_abs: f64,

    metrics: BnMetricsCursors,
    ez: [EwmaZ; 8],
}

impl CrossVenue32State {
    pub fn new(metrics: BnMetricsCursors) -> Self {
        Self {
            bn_last_px: 0.0,
            bn_has_px: false,
            bn_gap_5s: VecDeque::with_capacity(64),
            bn_gap_5s_sum: 0.0,
            bn_gap_15s: VecDeque::with_capacity(128),
            bn_gap_15s_sum: 0.0,
            bn_tr_5s: VecDeque::with_capacity(512),
            bn_tr_5s_signed: 0.0,
            bn_tr_5s_abs: 0.0,
            bn_tr_30s: VecDeque::with_capacity(2048),
            bn_tr_30s_signed: 0.0,
            bn_tr_30s_abs: 0.0,
            bn_large_10s: VecDeque::with_capacity(256),
            bn_large_10s_sum: 0.0,
            ewma_tr_usd: 1_000.0,
            by_tr_5s: VecDeque::with_capacity(512),
            by_tr_5s_signed: 0.0,
            by_tr_5s_abs: 0.0,
            metrics,
            ez: std::array::from_fn(|_| EwmaZ::new(240.0)),
        }
    }

    pub fn on_bybit_trade(&mut self, ts_ms: u64, usd: f64, is_buy: bool) {
        let s = if is_buy { usd } else { -usd };
        self.by_tr_5s.push_back((ts_ms, s, usd));
        self.by_tr_5s_signed += s;
        self.by_tr_5s_abs += usd;
    }

    pub fn on_bn_agg_trade(&mut self, tr: &BnAggTrade) {
        self.bn_last_px = tr.price;
        self.bn_has_px = true;
        let s = if tr.is_buy { tr.usd } else { -tr.usd };

        self.bn_tr_5s.push_back((tr.ts_ms, s, tr.usd));
        self.bn_tr_5s_signed += s;
        self.bn_tr_5s_abs += tr.usd;

        self.bn_tr_30s.push_back((tr.ts_ms, s, tr.usd));
        self.bn_tr_30s_signed += s;
        self.bn_tr_30s_abs += tr.usd;

        // Adaptive large-sweep detector (>= max($5,000, 6x EWMA trade size))
        let thr = (6.0 * self.ewma_tr_usd).max(5_000.0);
        if tr.usd >= thr {
            self.bn_large_10s.push_back((tr.ts_ms, s));
            self.bn_large_10s_sum += s;
        }
        self.ewma_tr_usd = 0.995 * self.ewma_tr_usd + 0.005 * tr.usd.min(250_000.0);
    }

    fn prune(&mut self, ts_ms: u64) {
        while let Some(&(t, g)) = self.bn_gap_5s.front() {
            if ts_ms.saturating_sub(t) > 5_000 {
                self.bn_gap_5s.pop_front();
                self.bn_gap_5s_sum -= g;
            } else {
                break;
            }
        }
        while let Some(&(t, g)) = self.bn_gap_15s.front() {
            if ts_ms.saturating_sub(t) > 15_000 {
                self.bn_gap_15s.pop_front();
                self.bn_gap_15s_sum -= g;
            } else {
                break;
            }
        }
        while let Some(&(t, s, a)) = self.bn_tr_5s.front() {
            if ts_ms.saturating_sub(t) > 5_000 {
                self.bn_tr_5s.pop_front();
                self.bn_tr_5s_signed -= s;
                self.bn_tr_5s_abs -= a;
            } else {
                break;
            }
        }
        while let Some(&(t, s, a)) = self.bn_tr_30s.front() {
            if ts_ms.saturating_sub(t) > 30_000 {
                self.bn_tr_30s.pop_front();
                self.bn_tr_30s_signed -= s;
                self.bn_tr_30s_abs -= a;
            } else {
                break;
            }
        }
        while let Some(&(t, s)) = self.bn_large_10s.front() {
            if ts_ms.saturating_sub(t) > 10_000 {
                self.bn_large_10s.pop_front();
                self.bn_large_10s_sum -= s;
            } else {
                break;
            }
        }
        while let Some(&(t, s, a)) = self.by_tr_5s.front() {
            if ts_ms.saturating_sub(t) > 5_000 {
                self.by_tr_5s.pop_front();
                self.by_tr_5s_signed -= s;
                self.by_tr_5s_abs -= a;
            } else {
                break;
            }
        }
    }

    pub fn snapshot_8f(&mut self, ts_ms: u64, by_mid: f64) -> [f32; 8] {
        self.prune(ts_ms);
        self.metrics.taker_log_ratio.advance_to(ts_ms);
        self.metrics.top_pos_log_ratio.advance_to(ts_ms);

        let (f36, f37) = if self.bn_has_px && by_mid > 0.0 {
            let gap = ((self.bn_last_px / by_mid) - 1.0) * 10_000.0;
            self.bn_gap_5s.push_back((ts_ms, gap));
            self.bn_gap_5s_sum += gap;
            self.bn_gap_15s.push_back((ts_ms, gap));
            self.bn_gap_15s_sum += gap;
            (
                self.bn_gap_5s_sum / (self.bn_gap_5s.len() as f64),
                self.bn_gap_15s_sum / (self.bn_gap_15s.len() as f64),
            )
        } else {
            (0.0, 0.0)
        };

        let bn_imb_5s = self.bn_tr_5s_signed / (self.bn_tr_5s_abs.max(0.0) + 1_000.0);
        let bn_imb_30s = self.bn_tr_30s_signed / (self.bn_tr_30s_abs.max(0.0) + 2_500.0);
        let large_10s = self.bn_large_10s_sum.signum()
            * (1.0 + self.bn_large_10s_sum.abs() / 2_000.0).ln();

        let by_imb_5s = self.by_tr_5s_signed / (self.by_tr_5s_abs.max(0.0) + 1_000.0);
        let agree_boost = if by_imb_5s * bn_imb_5s > 0.0 { 1.5 } else { 0.5 };
        let f41 = agree_boost * (0.65 * bn_imb_5s + 0.35 * by_imb_5s);

        let f42 = self.metrics.taker_log_ratio.current(ts_ms).unwrap_or(0.0);
        let f43 = match (
            self.metrics.top_pos_log_ratio.current(ts_ms),
            self.metrics.top_pos_log_ratio.lag(1, ts_ms),
        ) {
            (Some(cur), Some(prev)) => cur - prev,
            _ => 0.0,
        };

        let raws = [f36, f37, bn_imb_5s, bn_imb_30s, large_10s, f41, f42, f43];
        let mut out = [0.0f32; 8];
        for i in 0..8 {
            out[i] = self.ez[i].update(raws[i]) as f32;
        }
        out
    }
}

/// Computes strictly path-aware 300s dynamic Triple-Barrier labels (`25-80 bps` target!).
/// Returns `(tb_long_hit, tb_short_hit, tb_valid)`.
pub fn compute_triple_barrier_300s(
    mids: &[f64],
    rel_secs: &[u64],
    i: usize,
    vol_1m_bps: f64,
) -> (bool, bool, bool) {
    let n = mids.len();
    let max_step = 150usize; // 150 * 2s = 300s
    if i + 30 >= n {
        return (false, false, false);
    }
    let m0 = mids[i];
    let t0 = rel_secs[i];
    if m0 <= 0.0 {
        return (false, false, false);
    }
    // Dynamic 25-80 bps profit target & 20-65 bps stop loss (>1.25:1 reward/risk)
    let tp_bps = (2.2 * vol_1m_bps).clamp(25.0, 80.0);
    let sl_bps = (1.8 * vol_1m_bps).clamp(20.0, 65.0);

    let mut long_done = false;
    let mut long_hit = false;
    let mut short_done = false;
    let mut short_hit = false;

    let end = (i + max_step).min(n - 1);
    let mut saw_full = false;
    for j in (i + 1)..=end {
        let dt = rel_secs[j].saturating_sub(t0);
        if dt > 340 {
            break;
        }
        if dt >= 260 {
            saw_full = true;
        }
        let r_bps = ((mids[j] / m0) - 1.0) * 10_000.0;
        if !long_done {
            if r_bps >= tp_bps {
                long_hit = true;
                long_done = true;
            } else if r_bps <= -sl_bps {
                long_hit = false;
                long_done = true;
            }
        }
        if !short_done {
            if r_bps <= -tp_bps {
                short_hit = true;
                short_done = true;
            } else if r_bps >= sl_bps {
                short_hit = false;
                short_done = true;
            }
        }
        if long_done && short_done {
            return (long_hit, short_hit, true);
        }
    }
    (long_hit, short_hit, saw_full || long_done || short_done)
}

#[inline]
pub fn quantize_z_i8(v: f32) -> i8 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(-5.0, 5.0) * 25.0).round() as i8
}
