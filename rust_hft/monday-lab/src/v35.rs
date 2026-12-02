//! Monday Lite v3.5 Live-Collector 46-Factor Causal Engine (`v35`).
//!
//! Single source of truth shared between `monday_lab_extract_v35` (training tensor export &
//! 4-horizon IC audit) and `monday_lab_gate_v35` (tick-by-tick L2 queue backtesting & 7-Gate verdict).
//!
//! Key physical contract — **Dual-Exchange Liquidation Sign Alignment**:
//!   - Bybit v5 `allLiquidation` field `"S"` is the side of the *liquidated position*:
//!     - `"Buy"`  = long position liquidated  -> forced SELL hitting bids  -> signed_usd < 0
//!     - `"Sell"` = short position liquidated -> forced BUY lifting asks   -> signed_usd > 0
//!   - Binance `!forceOrder@arr` field `"S"` is the side of the *liquidation execution order*:
//!     - `"SELL"` = forced SELL hitting bids  -> signed_usd < 0
//!     - `"BUY"`  = forced BUY lifting asks   -> signed_usd > 0
//!
//! Aligning both exchanges to **Market Execution Impact Sign** ensures `F39`, `F40`, `F44`,
//! and `F45_CrossVenue_Liq_Resonance_30s` superimpose constructively instead of cancelling out.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;

use flate2::read::GzDecoder;
use serde_json::Value;

use crate::{extract_u64_field, EwmaZ, NUM_F, UNSIGNED_MASK};

pub const NUM_F46: usize = 46;

pub const EXTRA_FACTOR_NAMES: [&str; 10] = [
    "F36_RT_OI_Delta_10s",
    "F37_RT_OI_Signed_Flow_30s",
    "F38_RT_Basis_1s",
    "F39_Bybit_Liq_Imb_15s",
    "F40_Bybit_Liq_DepthPen_60s",
    "F41_Binance_Lead_Gap_5s",
    "F42_Binance_Lead_OFI_5s",
    "F43_Binance_AggTrade_Imb_5s",
    "F44_Binance_Liq_Imb_15s",
    "F45_CrossVenue_Liq_Resonance_30s",
];

/// Exact 46-factor unsigned mask for Siamese Long/Short symmetry.
/// All existing unsigned flags from `UNSIGNED_MASK` (0..36) plus `F36_RT_OI_Delta_10s`
/// (magnitude of OI expansion does not flip sign when mirroring long <-> short).
pub const UNSIGNED_MASK_46: [bool; NUM_F46] = {
    let mut m = [false; NUM_F46];
    let mut i = 0;
    while i < NUM_F {
        m[i] = UNSIGNED_MASK[i];
        i += 1;
    }
    m[36] = true; // F36_RT_OI_Delta_10s
    m
};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum StreamKind {
    BybitOb,
    BybitTrades,
    BybitTickers,
    BybitLiq,
    BinanceBbo,
    BinanceAggTrade,
    BinanceLiq,
}

pub const STREAM_SPECS: [(&str, StreamKind); 7] = [
    ("bybit_ob200", StreamKind::BybitOb),
    ("bybit_trades", StreamKind::BybitTrades),
    ("bybit_tickers_oi", StreamKind::BybitTickers),
    ("bybit_liquidations", StreamKind::BybitLiq),
    ("binance_bookticker", StreamKind::BinanceBbo),
    ("binance_aggtrade", StreamKind::BinanceAggTrade),
    ("binance_liquidations", StreamKind::BinanceLiq),
];

struct StreamReader {
    kind: StreamKind,
    rdr: BufReader<GzDecoder<File>>,
}

struct HeapItem {
    recv_ms: u64,
    stream_idx: usize,
    line: String,
}

impl Eq for HeapItem {}
impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.recv_ms == other.recv_ms && self.stream_idx == other.stream_idx
    }
}
impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .recv_ms
            .cmp(&self.recv_ms)
            .then_with(|| other.stream_idx.cmp(&self.stream_idx))
    }
}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn read_next_valid_line(sr: &mut StreamReader) -> Option<(u64, String)> {
    let mut line = String::with_capacity(2048);
    loop {
        line.clear();
        match sr.rdr.read_line(&mut line) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {
                if let Some(r) = extract_u64_field(&line, "\"r\":") {
                    return Some((r, line));
                }
            }
        }
    }
}

/// Strictly causal 7-way K-way min-heap merge iterator over one `(day, hh)` collector bucket.
pub struct HourMergeIter {
    readers: Vec<StreamReader>,
    heap: BinaryHeap<HeapItem>,
}

impl HourMergeIter {
    pub fn open(raw_dir: &Path, day: &str, hh: &str) -> Self {
        let mut readers = Vec::new();
        let mut heap = BinaryHeap::new();
        for &(prefix, kind) in &STREAM_SPECS {
            let p = raw_dir.join(day).join(format!("{prefix}_{hh}.ndjson.gz"));
            if let Ok(f) = File::open(&p) {
                let mut sr = StreamReader {
                    kind,
                    rdr: BufReader::with_capacity(128 * 1024, GzDecoder::new(f)),
                };
                if let Some((r, line)) = read_next_valid_line(&mut sr) {
                    let sidx = readers.len();
                    readers.push(sr);
                    heap.push(HeapItem {
                        recv_ms: r,
                        stream_idx: sidx,
                        line,
                    });
                }
            }
        }
        Self { readers, heap }
    }
}

impl Iterator for HourMergeIter {
    type Item = (StreamKind, u64, String);

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.heap.pop()?;
        let kind = self.readers[item.stream_idx].kind;
        if let Some((nr, nline)) = read_next_valid_line(&mut self.readers[item.stream_idx]) {
            self.heap.push(HeapItem {
                recv_ms: nr,
                stream_idx: item.stream_idx,
                line: nline,
            });
        }
        Some((kind, item.recv_ms, item.line))
    }
}

pub fn discover_hour_buckets(raw_dir: &Path, date_filter: &[String]) -> Vec<(String, String)> {
    let mut dates = Vec::new();
    if let Ok(rd) = fs::read_dir(raw_dir) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("20")
                    && (date_filter.is_empty() || date_filter.contains(&name))
                {
                    dates.push(name);
                }
            }
        }
    }
    dates.sort();

    let mut buckets = Vec::new();
    for d in dates {
        let dp = raw_dir.join(&d);
        let mut hours = BTreeSet::new();
        if let Ok(rd) = fs::read_dir(&dp) {
            for e in rd.flatten() {
                let fnm = e.file_name().to_string_lossy().to_string();
                if let Some(stem) = fnm.strip_suffix(".ndjson.gz") {
                    if let Some(pos) = stem.rfind('_') {
                        let hh = &stem[pos + 1..];
                        if hh.len() == 2 && hh.chars().all(|c| c.is_ascii_digit()) {
                            hours.insert(hh.to_string());
                        }
                    }
                }
            }
        }
        for hh in hours {
            buckets.push((d.clone(), hh));
        }
    }
    buckets
}

pub fn default_tick_for_symbol(sym: &str) -> f64 {
    match sym {
        "BTCUSDT" => 0.1,
        "ETHUSDT" | "ZECUSDT" | "SOLUSDT" => 0.01,
        "HYPEUSDT" => 0.001,
        "ENAUSDT" | "XRPUSDT" | "ADAUSDT" | "SUIUSDT" => 0.0001,
        "DOGEUSDT" => 0.00001,
        "1000PEPEUSDT" => 0.0000001,
        _ => 0.0001,
    }
}

pub fn json_f64(v: &Value, key: &str) -> Option<f64> {
    let x = v.get(key)?;
    if let Some(f) = x.as_f64() {
        Some(f)
    } else if let Some(s) = x.as_str() {
        s.parse::<f64>().ok()
    } else {
        None
    }
}

pub fn extract_topic_symbol<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let p = line.find(prefix)?;
    let rest = &line[p + prefix.len()..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

pub fn top20_depth_usd(bids: &BTreeMap<i64, f64>, asks: &BTreeMap<i64, f64>, tick: f64) -> f64 {
    let mut sum = 0.0;
    for (&pt, &q) in bids.iter().rev().take(20) {
        sum += (pt as f64) * tick * q;
    }
    for (&pt, &q) in asks.iter().take(20) {
        sum += (pt as f64) * tick * q;
    }
    sum
}

/// Canonical Market Execution Impact Sign for Bybit v5 `allLiquidation`.
/// Bybit `"S":"Buy"` = long liquidated (forced SELL -> `-1.0`); `"Sell"` = short liquidated (forced BUY -> `+1.0`).
#[inline]
pub fn bybit_liq_impact_sign(side_str: Option<&str>) -> f64 {
    match side_str {
        Some("Sell") => 1.0,
        Some("Buy") => -1.0,
        _ => 0.0,
    }
}

/// Canonical Market Execution Impact Sign for Binance `!forceOrder@arr`.
/// Binance `"S":"BUY"` = forced BUY (short liquidated -> `+1.0`); `"SELL"` = forced SELL (long liquidated -> `-1.0`).
#[inline]
pub fn binance_liq_impact_sign(side_str: Option<&str>) -> f64 {
    match side_str {
        Some("BUY") => 1.0,
        Some("SELL") => -1.0,
        _ => 0.0,
    }
}

pub struct LiveExtraState {
    oi_hist: VecDeque<(u64, f64)>,
    mid_hist: VecDeque<(u64, f64)>,
    cur_oi: f64,
    cur_mark: f64,
    cur_index: f64,

    by_liq_15s: VecDeque<(u64, f64)>,
    by_liq_15s_sum: f64,
    by_liq_30s: VecDeque<(u64, f64)>,
    by_liq_30s_sum: f64,
    by_liq_60s: VecDeque<(u64, f64)>,
    by_liq_60s_sum: f64,
    by_vol_15s: VecDeque<(u64, f64)>,
    by_vol_15s_sum: f64,

    bn_bid: f64,
    bn_bid_q: f64,
    bn_ask: f64,
    bn_ask_q: f64,
    bn_has_bbo: bool,
    bn_ofi_5s: VecDeque<(u64, f64, f64)>,
    bn_ofi_num: f64,
    bn_ofi_den: f64,
    bn_gap_5s: VecDeque<(u64, f64)>,
    bn_gap_sum: f64,

    bn_tr_5s: VecDeque<(u64, f64, f64)>,
    bn_tr_signed: f64,
    bn_tr_abs: f64,

    bn_liq_15s: VecDeque<(u64, f64)>,
    bn_liq_15s_sum: f64,
    bn_liq_30s: VecDeque<(u64, f64)>,
    bn_liq_30s_sum: f64,

    ez: [EwmaZ; 10],
}

impl Default for LiveExtraState {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveExtraState {
    pub fn new() -> Self {
        Self {
            oi_hist: VecDeque::with_capacity(128),
            mid_hist: VecDeque::with_capacity(128),
            cur_oi: 0.0,
            cur_mark: 0.0,
            cur_index: 0.0,
            by_liq_15s: VecDeque::with_capacity(64),
            by_liq_15s_sum: 0.0,
            by_liq_30s: VecDeque::with_capacity(128),
            by_liq_30s_sum: 0.0,
            by_liq_60s: VecDeque::with_capacity(256),
            by_liq_60s_sum: 0.0,
            by_vol_15s: VecDeque::with_capacity(512),
            by_vol_15s_sum: 0.0,
            bn_bid: 0.0,
            bn_bid_q: 0.0,
            bn_ask: 0.0,
            bn_ask_q: 0.0,
            bn_has_bbo: false,
            bn_ofi_5s: VecDeque::with_capacity(512),
            bn_ofi_num: 0.0,
            bn_ofi_den: 0.0,
            bn_gap_5s: VecDeque::with_capacity(128),
            bn_gap_sum: 0.0,
            bn_tr_5s: VecDeque::with_capacity(512),
            bn_tr_signed: 0.0,
            bn_tr_abs: 0.0,
            bn_liq_15s: VecDeque::with_capacity(64),
            bn_liq_15s_sum: 0.0,
            bn_liq_30s: VecDeque::with_capacity(128),
            bn_liq_30s_sum: 0.0,
            ez: std::array::from_fn(|_| EwmaZ::new(240.0)),
        }
    }

    pub fn on_bybit_trade_usd(&mut self, ts: u64, usd: f64) {
        self.by_vol_15s.push_back((ts, usd));
        self.by_vol_15s_sum += usd;
        while let Some(&(t, u)) = self.by_vol_15s.front() {
            if ts.saturating_sub(t) > 15_000 {
                self.by_vol_15s.pop_front();
                self.by_vol_15s_sum -= u;
            } else {
                break;
            }
        }
    }

    pub fn on_ticker_oi(
        &mut self,
        ts: u64,
        oi: Option<f64>,
        mark: Option<f64>,
        index: Option<f64>,
    ) {
        if let Some(v) = oi {
            if v > 0.0 {
                self.cur_oi = v;
                self.oi_hist.push_back((ts, v));
                while let Some(&(t, _)) = self.oi_hist.front() {
                    if ts.saturating_sub(t) > 65_000 {
                        self.oi_hist.pop_front();
                    } else {
                        break;
                    }
                }
            }
        }
        if let Some(m) = mark {
            if m > 0.0 {
                self.cur_mark = m;
            }
        }
        if let Some(i) = index {
            if i > 0.0 {
                self.cur_index = i;
            }
        }
    }

    pub fn on_bybit_liq(&mut self, ts: u64, signed_usd: f64) {
        self.by_liq_15s.push_back((ts, signed_usd));
        self.by_liq_15s_sum += signed_usd;
        self.by_liq_30s.push_back((ts, signed_usd));
        self.by_liq_30s_sum += signed_usd;
        self.by_liq_60s.push_back((ts, signed_usd));
        self.by_liq_60s_sum += signed_usd;
    }

    pub fn on_binance_bbo(&mut self, ts: u64, b: f64, bq: f64, a: f64, aq: f64) {
        if b <= 0.0 || a <= 0.0 || b >= a {
            return;
        }
        if self.bn_has_bbo {
            let db = if b > self.bn_bid {
                bq
            } else if b < self.bn_bid {
                -self.bn_bid_q
            } else {
                bq - self.bn_bid_q
            };
            let da = if a < self.bn_ask {
                aq
            } else if a > self.bn_ask {
                -self.bn_ask_q
            } else {
                aq - self.bn_ask_q
            };
            let ofi = db - da;
            let den = bq + aq + 1e-6;
            self.bn_ofi_5s.push_back((ts, ofi, den));
            self.bn_ofi_num += ofi;
            self.bn_ofi_den += den;
        }
        self.bn_bid = b;
        self.bn_bid_q = bq;
        self.bn_ask = a;
        self.bn_ask_q = aq;
        self.bn_has_bbo = true;
    }

    pub fn on_binance_aggtrade(&mut self, ts: u64, signed_usd: f64, abs_usd: f64) {
        self.bn_tr_5s.push_back((ts, signed_usd, abs_usd));
        self.bn_tr_signed += signed_usd;
        self.bn_tr_abs += abs_usd;
    }

    pub fn on_binance_liq(&mut self, ts: u64, signed_usd: f64) {
        self.bn_liq_15s.push_back((ts, signed_usd));
        self.bn_liq_15s_sum += signed_usd;
        self.bn_liq_30s.push_back((ts, signed_usd));
        self.bn_liq_30s_sum += signed_usd;
    }

    fn prune(&mut self, ts: u64) {
        while let Some(&(t, u)) = self.by_liq_15s.front() {
            if ts.saturating_sub(t) > 15_000 {
                self.by_liq_15s.pop_front();
                self.by_liq_15s_sum -= u;
            } else {
                break;
            }
        }
        while let Some(&(t, u)) = self.by_liq_30s.front() {
            if ts.saturating_sub(t) > 30_000 {
                self.by_liq_30s.pop_front();
                self.by_liq_30s_sum -= u;
            } else {
                break;
            }
        }
        while let Some(&(t, u)) = self.by_liq_60s.front() {
            if ts.saturating_sub(t) > 60_000 {
                self.by_liq_60s.pop_front();
                self.by_liq_60s_sum -= u;
            } else {
                break;
            }
        }
        while let Some(&(t, u)) = self.by_vol_15s.front() {
            if ts.saturating_sub(t) > 15_000 {
                self.by_vol_15s.pop_front();
                self.by_vol_15s_sum -= u;
            } else {
                break;
            }
        }
        while let Some(&(t, o, d)) = self.bn_ofi_5s.front() {
            if ts.saturating_sub(t) > 5_000 {
                self.bn_ofi_5s.pop_front();
                self.bn_ofi_num -= o;
                self.bn_ofi_den -= d;
            } else {
                break;
            }
        }
        while let Some(&(t, g)) = self.bn_gap_5s.front() {
            if ts.saturating_sub(t) > 5_000 {
                self.bn_gap_5s.pop_front();
                self.bn_gap_sum -= g;
            } else {
                break;
            }
        }
        while let Some(&(t, s, a)) = self.bn_tr_5s.front() {
            if ts.saturating_sub(t) > 5_000 {
                self.bn_tr_5s.pop_front();
                self.bn_tr_signed -= s;
                self.bn_tr_abs -= a;
            } else {
                break;
            }
        }
        while let Some(&(t, u)) = self.bn_liq_15s.front() {
            if ts.saturating_sub(t) > 15_000 {
                self.bn_liq_15s.pop_front();
                self.bn_liq_15s_sum -= u;
            } else {
                break;
            }
        }
        while let Some(&(t, u)) = self.bn_liq_30s.front() {
            if ts.saturating_sub(t) > 30_000 {
                self.bn_liq_30s.pop_front();
                self.bn_liq_30s_sum -= u;
            } else {
                break;
            }
        }
    }

    fn oi_at_lag(&self, ts: u64, lag_ms: u64) -> Option<f64> {
        let target = ts.saturating_sub(lag_ms);
        let mut best = None;
        for &(t, v) in &self.oi_hist {
            if t <= target {
                best = Some(v);
            } else {
                break;
            }
        }
        best
    }

    fn mid_at_lag(&self, ts: u64, lag_ms: u64) -> Option<f64> {
        let target = ts.saturating_sub(lag_ms);
        let mut best = None;
        for &(t, v) in &self.mid_hist {
            if t <= target {
                best = Some(v);
            } else {
                break;
            }
        }
        best
    }

    /// Raw pre-zscore values for the 10 live factors (useful for diagnostics and unit tests).
    pub fn raw_10f(&mut self, ts: u64, by_mid: f64, top20_depth_usd: f64) -> [f64; 10] {
        self.prune(ts);
        self.mid_hist.push_back((ts, by_mid));
        while let Some(&(t, _)) = self.mid_hist.front() {
            if ts.saturating_sub(t) > 65_000 {
                self.mid_hist.pop_front();
            } else {
                break;
            }
        }

        let f36 = if self.cur_oi > 0.0 {
            self.oi_at_lag(ts, 10_000)
                .map(|p| ((self.cur_oi / p) - 1.0) * 10_000.0)
                .unwrap_or(0.0)
        } else {
            0.0
        };

        let f37 = if self.cur_oi > 0.0 {
            let oi_d30 = self
                .oi_at_lag(ts, 30_000)
                .map(|p| ((self.cur_oi / p) - 1.0) * 10_000.0)
                .unwrap_or(0.0);
            let ret_30 = self
                .mid_at_lag(ts, 30_000)
                .map(|m| ((by_mid / m) - 1.0) * 10_000.0)
                .unwrap_or(0.0);
            oi_d30 * ret_30.signum()
        } else {
            0.0
        };

        let f38 = if self.cur_mark > 0.0 && self.cur_index > 0.0 {
            ((self.cur_mark / self.cur_index) - 1.0) * 10_000.0
        } else {
            0.0
        };

        let f39 = self.by_liq_15s_sum / (self.by_vol_15s_sum.max(0.0) + 1_000.0);
        let f40 = self.by_liq_60s_sum / (top20_depth_usd.max(0.0) + 2_000.0);

        let f41 = if self.bn_has_bbo && by_mid > 0.0 {
            let bn_mid = 0.5 * (self.bn_bid + self.bn_ask);
            let gap_bps = ((bn_mid / by_mid) - 1.0) * 10_000.0;
            self.bn_gap_5s.push_back((ts, gap_bps));
            self.bn_gap_sum += gap_bps;
            self.bn_gap_sum / (self.bn_gap_5s.len() as f64)
        } else {
            0.0
        };

        let f42 = if self.bn_ofi_den > 1e-6 {
            self.bn_ofi_num / self.bn_ofi_den
        } else {
            0.0
        };

        let f43 = self.bn_tr_signed / (self.bn_tr_abs.max(0.0) + 1_000.0);
        let f44 =
            self.bn_liq_15s_sum.signum() * (1.0 + self.bn_liq_15s_sum.abs() / 1_000.0).ln();

        // Both by_liq_30s_sum and bn_liq_30s_sum are now aligned to Market Execution Impact Sign!
        // Simultaneous liquidations on both venues boost resonance 1.5x constructively.
        let tot30 = self.by_liq_30s_sum + self.bn_liq_30s_sum;
        let agree_boost = if self.by_liq_30s_sum * self.bn_liq_30s_sum > 0.0 {
            1.5
        } else {
            1.0
        };
        let f45 = agree_boost * tot30.signum() * (1.0 + tot30.abs() / 2_000.0).ln();

        [f36, f37, f38, f39, f40, f41, f42, f43, f44, f45]
    }

    pub fn snapshot_10f(&mut self, ts: u64, by_mid: f64, top20_depth_usd: f64) -> [f32; 10] {
        let raws = self.raw_10f(ts, by_mid, top20_depth_usd);
        let mut out = [0.0f32; 10];
        for i in 0..10 {
            out[i] = self.ez[i].update(raws[i]) as f32;
        }
        out
    }
}
