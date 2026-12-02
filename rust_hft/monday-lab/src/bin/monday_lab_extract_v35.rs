//! Monday Lite v3.5 Live-Collector 46-Factor Causal Extractor & IC Auditor (`monday_lab_extract_v35`).
//!
//! Strictly causal 7-way K-way merge over live Tokyo collector `.ndjson.gz` streams:
//!   1. `bybit_ob200`           -> L2 orderbook updates (reuses exact `Factor36State`)
//!   2. `bybit_trades`          -> Bybit public trades (+ BTC lead trades)
//!   3. `bybit_tickers_oi`      -> Real-time 1s Open Interest, Mark/Index Basis, Funding
//!   4. `bybit_liquidations`    -> Real-time Bybit `allLiquidation` forced orders
//!   5. `binance_bookticker`    -> Real-time same-symbol + BTC Binance L1 BBO & OFI
//!   6. `binance_aggtrade`      -> Real-time same-symbol Binance aggressive taker flow
//!   7. `binance_liquidations`  -> Real-time Binance `!forceOrder@arr` forced orders
//!
//! Emits 46 strictly causal factors (`F00..F35` + 10 exclusive v3.5 live factors `F36..F45`),
//! computes a 4-horizon (`15s / 60s / 180s / 300s`) volatility-normalized causal IC audit,
//! and optionally exports an `MTCN0046` compressed training tensor.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use clap::Parser;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use monday_lab::*;
use serde::Serialize;
use serde_json::Value;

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

#[derive(Parser, Debug)]
struct Cli {
    /// Root directory containing YYYY-MM-DD folders of `.ndjson.gz` files.
    #[arg(long)]
    raw_dir: PathBuf,
    /// Comma-separated target Crypto symbols to audit/extract (e.g. ZECUSDT,HYPEUSDT,SOLUSDT,ENAUSDT,DOGEUSDT,1000PEPEUSDT).
    #[arg(long)]
    symbols: String,
    /// Optional comma-separated YYYY-MM-DD dates (empty = auto-discover all date folders).
    #[arg(long, default_value = "")]
    dates: String,
    /// Skip the most recent N hours (default 1 to avoid currently open gzip files if live).
    #[arg(long, default_value_t = 0)]
    skip_latest_hours: usize,
    /// Output JSON path for the 46-factor 4-horizon IC audit.
    #[arg(long)]
    ic_audit_out: PathBuf,
    /// Optional output path for compressed `MTCN0046` binary tensor.
    #[arg(long)]
    export_mtcn46: Option<PathBuf>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum StreamKind {
    BybitOb,
    BybitTrades,
    BybitTickers,
    BybitLiq,
    BinanceBbo,
    BinanceAggTrade,
    BinanceLiq,
}

const STREAM_SPECS: [(&str, StreamKind); 7] = [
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
        // Min-heap by recv_ms, tie-break by stream_idx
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
            Ok(0) | Err(_) => return None, // Graceful EOF even on partially written gz
            Ok(_) => {
                if let Some(r) = extract_u64_field(&line, "\"r\":") {
                    return Some((r, line));
                }
            }
        }
    }
}

fn default_tick_for_symbol(sym: &str) -> f64 {
    match sym {
        "BTCUSDT" => 0.1,
        "ETHUSDT" | "ZECUSDT" => 0.01,
        "SOLUSDT" => 0.01,
        "HYPEUSDT" => 0.001,
        "ENAUSDT" => 0.0001,
        "DOGEUSDT" => 0.00001,
        "1000PEPEUSDT" => 0.0000001,
        "XRPUSDT" | "ADAUSDT" | "SUIUSDT" => 0.0001,
        _ => 0.0001,
    }
}

fn json_f64(v: &Value, key: &str) -> Option<f64> {
    let x = v.get(key)?;
    if let Some(f) = x.as_f64() {
        Some(f)
    } else if let Some(s) = x.as_str() {
        s.parse::<f64>().ok()
    } else {
        None
    }
}

struct LiveExtraState {
    // 1s Real-time OI & Basis
    oi_hist: VecDeque<(u64, f64)>,
    mid_hist: VecDeque<(u64, f64)>,
    cur_oi: f64,
    cur_mark: f64,
    cur_index: f64,

    // Bybit liquidations (ts_ms, signed_usd) where Buy(short liq)=+usd, Sell(long liq)=-usd
    by_liq_15s: VecDeque<(u64, f64)>,
    by_liq_15s_sum: f64,
    by_liq_60s: VecDeque<(u64, f64)>,
    by_liq_60s_sum: f64,
    by_liq_30s: VecDeque<(u64, f64)>,
    by_liq_30s_sum: f64,
    by_vol_15s: VecDeque<(u64, f64)>,
    by_vol_15s_sum: f64,

    // Binance same-symbol BBO & OFI
    bn_bid: f64,
    bn_bid_q: f64,
    bn_ask: f64,
    bn_ask_q: f64,
    bn_has_bbo: bool,
    bn_ofi_5s: VecDeque<(u64, f64, f64)>, // (ts, ofi, denom)
    bn_ofi_num: f64,
    bn_ofi_den: f64,
    bn_gap_5s: VecDeque<(u64, f64)>,
    bn_gap_sum: f64,

    // Binance same-symbol aggTrade
    bn_tr_5s: VecDeque<(u64, f64, f64)>, // (ts, signed_usd, abs_usd)
    bn_tr_signed: f64,
    bn_tr_abs: f64,

    // Binance liquidations (same-symbol + BTC spillover)
    bn_liq_15s: VecDeque<(u64, f64)>,
    bn_liq_15s_sum: f64,
    bn_liq_30s: VecDeque<(u64, f64)>,
    bn_liq_30s_sum: f64,

    // Causal EWMA z-scorers (240s half-life = 4 minutes, matching Factor36State)
    ez: [EwmaZ; 10],
}

impl LiveExtraState {
    fn new() -> Self {
        Self {
            oi_hist: VecDeque::with_capacity(128),
            mid_hist: VecDeque::with_capacity(128),
            cur_oi: 0.0,
            cur_mark: 0.0,
            cur_index: 0.0,
            by_liq_15s: VecDeque::with_capacity(64),
            by_liq_15s_sum: 0.0,
            by_liq_60s: VecDeque::with_capacity(256),
            by_liq_60s_sum: 0.0,
            by_liq_30s: VecDeque::with_capacity(128),
            by_liq_30s_sum: 0.0,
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

    fn on_bybit_trade_usd(&mut self, ts: u64, usd: f64) {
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

    fn on_ticker_oi(&mut self, ts: u64, oi: Option<f64>, mark: Option<f64>, index: Option<f64>) {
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

    fn on_bybit_liq(&mut self, ts: u64, signed_usd: f64) {
        self.by_liq_15s.push_back((ts, signed_usd));
        self.by_liq_15s_sum += signed_usd;
        self.by_liq_30s.push_back((ts, signed_usd));
        self.by_liq_30s_sum += signed_usd;
        self.by_liq_60s.push_back((ts, signed_usd));
        self.by_liq_60s_sum += signed_usd;
    }

    fn on_binance_bbo(&mut self, ts: u64, b: f64, bq: f64, a: f64, aq: f64) {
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

    fn on_binance_aggtrade(&mut self, ts: u64, signed_usd: f64, abs_usd: f64) {
        self.bn_tr_5s.push_back((ts, signed_usd, abs_usd));
        self.bn_tr_signed += signed_usd;
        self.bn_tr_abs += abs_usd;
    }

    fn on_binance_liq(&mut self, ts: u64, signed_usd: f64) {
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
        let mut best: Option<f64> = None;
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
        let mut best: Option<f64> = None;
        for &(t, v) in &self.mid_hist {
            if t <= target {
                best = Some(v);
            } else {
                break;
            }
        }
        best
    }

    /// Compute the 10 causal v3.5 live factors at a 2s book snapshot.
    fn snapshot_10f(&mut self, ts: u64, by_mid: f64, top20_depth_usd: f64) -> [f32; 10] {
        self.prune(ts);
        self.mid_hist.push_back((ts, by_mid));
        while let Some(&(t, _)) = self.mid_hist.front() {
            if ts.saturating_sub(t) > 65_000 {
                self.mid_hist.pop_front();
            } else {
                break;
            }
        }

        // F36: Real-time 10s OI delta (bps)
        let f36_raw = if self.cur_oi > 0.0 {
            if let Some(prev) = self.oi_at_lag(ts, 10_000) {
                ((self.cur_oi / prev) - 1.0) * 10_000.0
            } else {
                0.0
            }
        } else {
            0.0
        };

        // F37: Real-time 30s signed OI flow (sign(ret_30s) * oi_delta_30s_bps)
        let f37_raw = if self.cur_oi > 0.0 {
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

        // F38: Real-time 1s Mark-Index basis (bps)
        let f38_raw = if self.cur_mark > 0.0 && self.cur_index > 0.0 {
            ((self.cur_mark / self.cur_index) - 1.0) * 10_000.0
        } else {
            0.0
        };

        // F39: Bybit 15s liquidation imbalance normalized by 15s trade volume
        let f39_raw = self.by_liq_15s_sum / (self.by_vol_15s_sum.max(0.0) + 1_000.0);

        // F40: Bybit 60s liquidation penetration vs live L2 top-20 USD depth
        let f40_raw = self.by_liq_60s_sum / (top20_depth_usd.max(0.0) + 2_000.0);

        // F41: Binance same-symbol lead mid gap vs Bybit mid (bps, 5s smoothed)
        let f41_raw = if self.bn_has_bbo && by_mid > 0.0 {
            let bn_mid = 0.5 * (self.bn_bid + self.bn_ask);
            let gap_bps = ((bn_mid / by_mid) - 1.0) * 10_000.0;
            self.bn_gap_5s.push_back((ts, gap_bps));
            self.bn_gap_sum += gap_bps;
            self.bn_gap_sum / (self.bn_gap_5s.len() as f64)
        } else {
            0.0
        };

        // F42: Binance same-symbol 5s L1 OFI
        let f42_raw = if self.bn_ofi_den > 1e-6 {
            self.bn_ofi_num / self.bn_ofi_den
        } else {
            0.0
        };

        // F43: Binance same-symbol 5s aggTrade imbalance
        let f43_raw = self.bn_tr_signed / (self.bn_tr_abs.max(0.0) + 1_000.0);

        // F44: Binance 15s liquidation signed shock (log-compressed USD)
        let f44_raw = self.bn_liq_15s_sum.signum() * (1.0 + self.bn_liq_15s_sum.abs() / 1_000.0).ln();

        // F45: Cross-venue 30s liquidation resonance (Bybit + Binance signed pressure)
        let tot30 = self.by_liq_30s_sum + self.bn_liq_30s_sum;
        let agree_boost = if self.by_liq_30s_sum * self.bn_liq_30s_sum > 0.0 {
            1.5
        } else {
            1.0
        };
        let f45_raw = agree_boost * tot30.signum() * (1.0 + tot30.abs() / 2_000.0).ln();

        let raws = [
            f36_raw, f37_raw, f38_raw, f39_raw, f40_raw, f41_raw, f42_raw, f43_raw, f44_raw,
            f45_raw,
        ];
        let mut out = [0.0f32; 10];
        for i in 0..10 {
            out[i] = self.ez[i].update(raws[i]) as f32;
        }
        out
    }
}

struct Frame46 {
    rel_sec: f32,
    vol_1m: f32,
    mid: f64,
    spread_bps: f32,
    z46: [f32; NUM_F46],
}

struct SymEngine {
    sym_id: u32,
    tick: f64,
    inv_tick: f64,
    bids: BTreeMap<i64, f64>,
    asks: BTreeMap<i64, f64>,
    f36: Factor36State,
    extra: LiveExtraState,
    frames: Vec<Frame46>,
}

impl SymEngine {
    fn new(sym: &str, sym_id: u32, empty_oi: &OiBasisFile) -> Self {
        let tick = default_tick_for_symbol(sym);
        let (_, lead_beta) = default_lead(sym);
        Self {
            sym_id,
            tick,
            inv_tick: 1.0 / tick,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            f36: Factor36State::new(tick, lead_beta, empty_oi),
            extra: LiveExtraState::new(),
            frames: Vec::with_capacity(32_000),
        }
    }
}

#[derive(Serialize)]
struct FactorIc46Row {
    idx: usize,
    name: String,
    source: &'static str,
    ic_15s: f64,
    ic_60s: f64,
    ic_180s: f64,
    ic_300s: f64,
    n_samples: u64,
}

#[derive(Serialize)]
struct AuditReport46 {
    hours_processed: usize,
    symbols: Vec<String>,
    total_2s_frames: usize,
    stream_counts: HashMap<String, u64>,
    factors: Vec<FactorIc46Row>,
}

fn discover_hour_buckets(raw_dir: &Path, date_filter: &[String]) -> Vec<(String, String)> {
    let mut dates = Vec::new();
    if let Ok(rd) = fs::read_dir(raw_dir) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("20") && (date_filter.is_empty() || date_filter.contains(&name)) {
                    dates.push(name);
                }
            }
        }
    }
    dates.sort();

    let mut buckets = Vec::new();
    for d in dates {
        let dp = raw_dir.join(&d);
        let mut hours = std::collections::BTreeSet::new();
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

fn extract_topic_symbol<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let p = line.find(prefix)?;
    let rest = &line[p + prefix.len()..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn top20_depth_usd(bids: &BTreeMap<i64, f64>, asks: &BTreeMap<i64, f64>, tick: f64) -> f64 {
    let mut sum = 0.0;
    for (&pt, &q) in bids.iter().rev().take(20) {
        sum += (pt as f64) * tick * q;
    }
    for (&pt, &q) in asks.iter().take(20) {
        sum += (pt as f64) * tick * q;
    }
    sum
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let syms: Vec<String> = cli
        .symbols
        .split(',')
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();
    let date_filter: Vec<String> = cli
        .dates
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut buckets = discover_hour_buckets(&cli.raw_dir, &date_filter);
    if cli.skip_latest_hours > 0 && buckets.len() > cli.skip_latest_hours {
        let keep = buckets.len() - cli.skip_latest_hours;
        buckets.truncate(keep);
    }
    eprintln!(
        "[v3.5] Discovered {} hour buckets for {} symbols: {:?}",
        buckets.len(),
        syms.len(),
        syms
    );

    let empty_oi = OiBasisFile {
        oi_5m: Vec::new(),
        premium_1m_bps: Vec::new(),
        funding_bps: Vec::new(),
    };
    let mut engines: HashMap<String, SymEngine> = HashMap::new();
    for (idx, s) in syms.iter().enumerate() {
        engines.insert(s.clone(), SymEngine::new(s, idx as u32, &empty_oi));
    }

    let mut stream_counts: HashMap<String, u64> = HashMap::new();
    let mut b_buf = Vec::with_capacity(256);
    let mut a_buf = Vec::with_capacity(256);

    for (day, hh) in &buckets {
        let mut readers: Vec<StreamReader> = Vec::new();
        let mut heap: BinaryHeap<HeapItem> = BinaryHeap::new();

        for &(prefix, kind) in &STREAM_SPECS {
            let p = cli
                .raw_dir
                .join(day)
                .join(format!("{prefix}_{hh}.ndjson.gz"));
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

        let mut hour_msgs = 0u64;
        while let Some(item) = heap.pop() {
            let kind = readers[item.stream_idx].kind;
            if let Some((nr, nline)) = read_next_valid_line(&mut readers[item.stream_idx]) {
                heap.push(HeapItem {
                    recv_ms: nr,
                    stream_idx: item.stream_idx,
                    line: nline,
                });
            }
            hour_msgs += 1;
            let line = &item.line;
            let recv_ms = item.recv_ms;

            match kind {
                StreamKind::BybitOb => {
                    let Some(sym) = extract_topic_symbol(line, "\"topic\":\"orderbook.200.") else {
                        continue;
                    };
                    let Some(eng) = engines.get_mut(sym) else {
                        continue;
                    };
                    *stream_counts.entry("bybit_ob200".into()).or_insert(0) += 1;
                    let is_snap = line.contains("\"type\":\"snapshot\"");
                    parse_levels_fast(line, "\"b\":[", eng.inv_tick, &mut b_buf);
                    parse_levels_fast(line, "\"a\":[", eng.inv_tick, &mut a_buf);
                    if is_snap {
                        eng.bids.clear();
                        eng.asks.clear();
                    }
                    for &(pt, q) in &b_buf {
                        if q <= 0.0 {
                            eng.bids.remove(&pt);
                        } else {
                            eng.bids.insert(pt, q);
                        }
                    }
                    for &(pt, q) in &a_buf {
                        if q <= 0.0 {
                            eng.asks.remove(&pt);
                        } else {
                            eng.asks.insert(pt, q);
                        }
                    }
                    if eng.bids.is_empty() || eng.asks.is_empty() {
                        continue;
                    }
                    let (&bt, &bq) = eng.bids.iter().next_back().unwrap();
                    let (&at, &aq) = eng.asks.iter().next().unwrap();
                    if bt >= at {
                        continue;
                    }
                    if let Some(fr) = eng.f36.on_book(recv_ms, bt, bq, at, aq, &eng.bids, &eng.asks)
                    {
                        let depth_usd = top20_depth_usd(&eng.bids, &eng.asks, eng.tick);
                        let z10 = eng.extra.snapshot_10f(recv_ms, fr.mid, depth_usd);
                        let mut z46 = [0.0f32; NUM_F46];
                        z46[..NUM_F].copy_from_slice(&fr.z);
                        z46[NUM_F..].copy_from_slice(&z10);
                        eng.frames.push(Frame46 {
                            rel_sec: fr.rel_sec as f32,
                            vol_1m: fr.vol_1m as f32,
                            mid: fr.mid,
                            spread_bps: fr.spread_bps as f32,
                            z46,
                        });
                    }
                }
                StreamKind::BybitTrades => {
                    let Some(sym) = extract_topic_symbol(line, "\"topic\":\"publicTrade.") else {
                        continue;
                    };
                    let is_btc = sym == "BTCUSDT";
                    if !is_btc && !engines.contains_key(sym) {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    let Some(arr) = v.pointer("/d/data").and_then(|x| x.as_array()) else {
                        continue;
                    };
                    *stream_counts.entry("bybit_trades".into()).or_insert(0) += arr.len() as u64;
                    for t in arr {
                        let px = json_f64(t, "p").unwrap_or(0.0);
                        let qty = json_f64(t, "v").unwrap_or(0.0);
                        if px <= 0.0 || qty <= 0.0 {
                            continue;
                        }
                        let is_buy = t.get("S").and_then(|x| x.as_str()) == Some("Buy");
                        let ev = TradeEv {
                            ts_ms: recv_ms,
                            price: px,
                            qty,
                            is_buy,
                        };
                        if let Some(eng) = engines.get_mut(sym) {
                            eng.f36.on_trade(&ev);
                            eng.extra.on_bybit_trade_usd(recv_ms, px * qty);
                        }
                        if is_btc {
                            for (k, eng) in engines.iter_mut() {
                                if k != "BTCUSDT" {
                                    eng.f36.on_lead_trade(&ev);
                                }
                            }
                        }
                    }
                }
                StreamKind::BybitTickers => {
                    let Some(sym) = extract_topic_symbol(line, "\"topic\":\"tickers.") else {
                        continue;
                    };
                    let Some(eng) = engines.get_mut(sym) else {
                        continue;
                    };
                    let Ok(v) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    let Some(d) = v.pointer("/d/data") else {
                        continue;
                    };
                    *stream_counts.entry("bybit_tickers_oi".into()).or_insert(0) += 1;
                    let oi = json_f64(d, "openInterest");
                    let mark = json_f64(d, "markPrice");
                    let index = json_f64(d, "indexPrice");
                    eng.extra.on_ticker_oi(recv_ms, oi, mark, index);
                }
                StreamKind::BybitLiq => {
                    let Some(sym) = extract_topic_symbol(line, "\"topic\":\"allLiquidation.") else {
                        continue;
                    };
                    let is_btc = sym == "BTCUSDT";
                    if !is_btc && !engines.contains_key(sym) {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    let Some(arr) = v.pointer("/d/data").and_then(|x| x.as_array()) else {
                        continue;
                    };
                    *stream_counts
                        .entry("bybit_liquidations".into())
                        .or_insert(0) += arr.len() as u64;
                    for t in arr {
                        let px = json_f64(t, "p").unwrap_or(0.0);
                        let qty = json_f64(t, "v").unwrap_or(0.0);
                        if px <= 0.0 || qty <= 0.0 {
                            continue;
                        }
                        // Buy side liquidation = forced buy (short squeezed, upward impulse);
                        // Sell side liquidation = forced sell (long liquidated, downward impulse).
                        let sign = if t.get("S").and_then(|x| x.as_str()) == Some("Buy") {
                            1.0
                        } else {
                            -1.0
                        };
                        let signed_usd = sign * px * qty;
                        if let Some(eng) = engines.get_mut(sym) {
                            eng.extra.on_bybit_liq(recv_ms, signed_usd);
                        }
                        if is_btc {
                            for (k, eng) in engines.iter_mut() {
                                if k != "BTCUSDT" {
                                    // BTC liquidation spillover weighted 0.25x
                                    eng.extra.on_bybit_liq(recv_ms, 0.25 * signed_usd);
                                }
                            }
                        }
                    }
                }
                StreamKind::BinanceBbo => {
                    let Ok(v) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    let Some(d) = v.pointer("/d/data") else {
                        continue;
                    };
                    let Some(sym) = d.get("s").and_then(|x| x.as_str()) else {
                        continue;
                    };
                    let Some(eng) = engines.get_mut(sym) else {
                        continue;
                    };
                    *stream_counts
                        .entry("binance_bookticker".into())
                        .or_insert(0) += 1;
                    let b = json_f64(d, "b").unwrap_or(0.0);
                    let bq = json_f64(d, "B").unwrap_or(0.0);
                    let a = json_f64(d, "a").unwrap_or(0.0);
                    let aq = json_f64(d, "A").unwrap_or(0.0);
                    eng.extra.on_binance_bbo(recv_ms, b, bq, a, aq);
                }
                StreamKind::BinanceAggTrade => {
                    let Ok(v) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    let Some(d) = v.pointer("/d/data") else {
                        continue;
                    };
                    let Some(sym) = d.get("s").and_then(|x| x.as_str()) else {
                        continue;
                    };
                    let Some(eng) = engines.get_mut(sym) else {
                        continue;
                    };
                    *stream_counts.entry("binance_aggtrade".into()).or_insert(0) += 1;
                    let px = json_f64(d, "p").unwrap_or(0.0);
                    let qty = json_f64(d, "q").unwrap_or(0.0);
                    let buyer_is_maker = d.get("m").and_then(|x| x.as_bool()).unwrap_or(false);
                    let usd = px * qty;
                    let signed = if buyer_is_maker { -usd } else { usd };
                    eng.extra.on_binance_aggtrade(recv_ms, signed, usd);
                }
                StreamKind::BinanceLiq => {
                    let Ok(v) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    let Some(o) = v.pointer("/d/data/o") else {
                        continue;
                    };
                    let Some(sym) = o.get("s").and_then(|x| x.as_str()) else {
                        continue;
                    };
                    let is_btc = sym == "BTCUSDT";
                    if !is_btc && !engines.contains_key(sym) {
                        continue;
                    }
                    *stream_counts
                        .entry("binance_liquidations".into())
                        .or_insert(0) += 1;
                    let px = json_f64(o, "ap")
                        .filter(|&x| x > 0.0)
                        .or_else(|| json_f64(o, "p"))
                        .unwrap_or(0.0);
                    let qty = json_f64(o, "q").unwrap_or(0.0);
                    if px <= 0.0 || qty <= 0.0 {
                        continue;
                    }
                    let sign = if o.get("S").and_then(|x| x.as_str()) == Some("BUY") {
                        1.0
                    } else {
                        -1.0
                    };
                    let signed_usd = sign * px * qty;
                    if let Some(eng) = engines.get_mut(sym) {
                        eng.extra.on_binance_liq(recv_ms, signed_usd);
                    }
                    if is_btc {
                        for (k, eng) in engines.iter_mut() {
                            if k != "BTCUSDT" {
                                eng.extra.on_binance_liq(recv_ms, 0.25 * signed_usd);
                            }
                        }
                    }
                }
            }
        }
        eprintln!("[v3.5] Finished {day} {hh}:00 UTC | merged_msgs={hour_msgs}");
    }

    // Compute 4-horizon (15s / 60s / 180s / 300s) causal IC audit across all 46 factors
    let mut sx = [[0.0f64; 4]; NUM_F46];
    let mut sy = [[0.0f64; 4]; NUM_F46];
    let mut sxx = [[0.0f64; 4]; NUM_F46];
    let mut syy = [[0.0f64; 4]; NUM_F46];
    let mut sxy = [[0.0f64; 4]; NUM_F46];
    let mut cnt = [[0u64; 4]; NUM_F46];

    let mut total_frames = 0usize;
    let mut ordered_syms: Vec<&String> = syms.iter().collect();
    ordered_syms.sort();

    // Optional MTCN0046 export (55 floats/row: 9 meta + 46 factors)
    let mut export_parts: Vec<(u32, Vec<[f32; 55]>)> = Vec::new();

    for sym in &syms {
        let Some(eng) = engines.get(sym) else {
            continue;
        };
        let n = eng.frames.len();
        total_frames += n;
        eprintln!("[v3.5] Symbol {sym:12} | 2s_frames={n}");
        let m0 = eng.frames.first().map(|x| x.mid).unwrap_or(1.0).max(1e-12);
        let mut rows = if cli.export_mtcn46.is_some() {
            Vec::with_capacity(n)
        } else {
            Vec::new()
        };

        for i in 0..n {
            let fr = &eng.frames[i];
            let fwd_ret = |step_delta: usize, max_dt: f32| -> f32 {
                if i + step_delta < n && eng.frames[i + step_delta].rel_sec - fr.rel_sec <= max_dt {
                    (((eng.frames[i + step_delta].mid / fr.mid) - 1.0) * 10_000.0) as f32
                } else {
                    f32::NAN
                }
            };
            let rets = [
                fwd_ret(8, 22.0),    // ~16s
                fwd_ret(30, 72.0),   // ~60s
                fwd_ret(90, 210.0),  // ~180s
                fwd_ret(150, 340.0), // ~300s
            ];

            if cli.export_mtcn46.is_some() {
                let mut row = [0.0f32; 55];
                row[0] = fr.rel_sec;
                row[1] = fr.vol_1m;
                row[2] = rets[0];
                row[3] = rets[1];
                row[4] = rets[2];
                row[5] = rets[3];
                row[6] = ((fr.mid / m0).ln() * 10_000.0) as f32;
                row[7] = fr.spread_bps;
                row[8] = 0.0; // day_idx placeholder
                row[9..55].copy_from_slice(&fr.z46);
                rows.push(row);
            }

            if fr.rel_sec < 600.0 {
                continue; // 10-min warmup
            }
            let vol = (fr.vol_1m as f64).max(4.0);
            for h in 0..4 {
                let r = rets[h] as f64;
                if !r.is_finite() {
                    continue;
                }
                let y = (r / vol).clamp(-5.0, 5.0);
                for c in 0..NUM_F46 {
                    let x = fr.z46[c] as f64;
                    if x.is_finite() {
                        sx[c][h] += x;
                        sy[c][h] += y;
                        sxx[c][h] += x * x;
                        syy[c][h] += y * y;
                        sxy[c][h] += x * y;
                        cnt[c][h] += 1;
                    }
                }
            }
        }
        if cli.export_mtcn46.is_some() && rows.len() >= 500 {
            export_parts.push((eng.sym_id, rows));
        }
    }

    let corr = |c: usize, h: usize| -> f64 {
        let n = cnt[c][h] as f64;
        if n < 100.0 {
            return 0.0;
        }
        let num = n * sxy[c][h] - sx[c][h] * sy[c][h];
        let den = ((n * sxx[c][h] - sx[c][h] * sx[c][h]).max(0.0)
            * (n * syy[c][h] - sy[c][h] * sy[c][h]).max(0.0))
        .sqrt();
        if den > 1e-12 {
            (num / den * 10_000.0).round() / 10_000.0
        } else {
            0.0
        }
    };

    let mut factors = Vec::with_capacity(NUM_F46);
    for c in 0..NUM_F46 {
        let (name, source) = if c < NUM_F {
            (FACTOR_NAMES[c].to_string(), "v3_bybit_36f")
        } else {
            (EXTRA_FACTOR_NAMES[c - NUM_F].to_string(), "v35_live_collector")
        };
        factors.push(FactorIc46Row {
            idx: c,
            name,
            source,
            ic_15s: corr(c, 0),
            ic_60s: corr(c, 1),
            ic_180s: corr(c, 2),
            ic_300s: corr(c, 3),
            n_samples: cnt[c][1],
        });
    }

    let report = AuditReport46 {
        hours_processed: buckets.len(),
        symbols: syms.clone(),
        total_2s_frames: total_frames,
        stream_counts,
        factors,
    };

    if let Some(parent) = cli.ic_audit_out.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&cli.ic_audit_out, serde_json::to_string_pretty(&report)?)?;
    println!(
        "[v3.5 AUDIT SAVED] {} | hours={} | frames={}",
        cli.ic_audit_out.display(),
        report.hours_processed,
        report.total_2s_frames
    );
    println!("--- Top v3.5 Live Factors (F36..F45) ---");
    for f in &report.factors[NUM_F..] {
        println!(
            "  F{:02} {:34} | 15s={:+.4}  60s={:+.4}  180s={:+.4}  300s={:+.4} (n={})",
            f.idx, f.name, f.ic_15s, f.ic_60s, f.ic_180s, f.ic_300s, f.n_samples
        );
    }

    if let Some(out_bin) = &cli.export_mtcn46 {
        if let Some(parent) = out_bin.parent() {
            fs::create_dir_all(parent)?;
        }
        let f = File::create(out_bin)?;
        let mut w = GzEncoder::new(BufWriter::with_capacity(256 * 1024, f), Compression::fast());
        w.write_all(b"MTCN0046")?;
        w.write_all(&(export_parts.len() as u32).to_le_bytes())?;
        w.write_all(&(NUM_F46 as u32).to_le_bytes())?;
        w.write_all(&(SEQ_LEN as u32).to_le_bytes())?;
        w.write_all(&(STRIDE_SECS as u32).to_le_bytes())?;
        for (sid, rows) in &export_parts {
            w.write_all(&sid.to_le_bytes())?;
            w.write_all(&0u32.to_le_bytes())?; // is_val
            w.write_all(&(rows.len() as u32).to_le_bytes())?;
            for row in rows {
                for &v in row {
                    w.write_all(&v.to_le_bytes())?;
                }
            }
        }
        w.finish()?;
        println!(
            "[MTCN0046 SAVED] {} | partitions={}",
            out_bin.display(),
            export_parts.len()
        );
    }

    Ok(())
}
