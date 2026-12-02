//! Monday Lite v3.5 Live-Collector 46-Factor Causal Extractor & IC Auditor (`monday_lab_extract_v35`).
//!
//! Uses the shared `monday_lab::v35` strictly causal 7-way K-way merge engine (with aligned
//! Bybit/Binance liquidation market-impact signs) to emit:
//!   - 46-factor 4-horizon (`15s / 60s / 180s / 300s`) causal IC audit JSON
//!   - Optional `MTCN0046` compressed training tensor (with `day_index` + `is_val` split per day!)

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;

use clap::Parser;
use flate2::write::GzEncoder;
use flate2::Compression;
use monday_lab::v35::*;
use monday_lab::*;
use serde::Serialize;
use serde_json::Value;

#[derive(Parser, Debug)]
struct Cli {
    /// Root directory containing YYYY-MM-DD folders of `.ndjson.gz` files.
    #[arg(long)]
    raw_dir: PathBuf,
    /// Comma-separated target Crypto symbols (e.g. ZECUSDT,HYPEUSDT,SOLUSDT,ENAUSDT,DOGEUSDT,1000PEPEUSDT).
    #[arg(long)]
    symbols: String,
    /// Optional comma-separated YYYY-MM-DD dates (empty = auto-discover all date folders).
    #[arg(long, default_value = "")]
    dates: String,
    /// Optional comma-separated YYYY-MM-DD validation dates (marked `is_val=1` in MTCN0046 export).
    #[arg(long, default_value = "")]
    val_dates: String,
    /// Optional hour-bucket slice `START:END` (0-based, end-exclusive) over sorted discovered hours.
    #[arg(long, default_value = "")]
    bucket_slice: String,
    /// Optional validation split using the last N hours of the selected bucket slice (overrides `val_dates` if > 0).
    #[arg(long, default_value_t = 0)]
    val_tail_hours: usize,
    /// Skip the most recent N hours (e.g. 1 to avoid currently open gzip files if live).
    #[arg(long, default_value_t = 0)]
    skip_latest_hours: usize,
    /// Output JSON path for the 46-factor 4-horizon IC audit.
    #[arg(long)]
    ic_audit_out: PathBuf,
    /// Optional output path for compressed `MTCN0046` binary tensor.
    #[arg(long)]
    export_mtcn46: Option<PathBuf>,
}

struct Frame46 {
    is_val: bool,
    day_index: u32,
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
            frames: Vec::with_capacity(64_000),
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
    let val_dates: Vec<String> = cli
        .val_dates
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut buckets = discover_hour_buckets(&cli.raw_dir, &date_filter);
    if cli.skip_latest_hours > 0 && buckets.len() > cli.skip_latest_hours {
        let keep = buckets.len() - cli.skip_latest_hours;
        buckets.truncate(keep);
    }
    if !cli.bucket_slice.trim().is_empty() {
        let parts: Vec<&str> = cli.bucket_slice.split(':').collect();
        if parts.len() == 2 {
            let st: usize = parts[0].trim().parse().unwrap_or(0);
            let ed: usize = parts[1].trim().parse().unwrap_or(buckets.len()).min(buckets.len());
            buckets = if st < ed { buckets[st..ed].to_vec() } else { Vec::new() };
        }
    }
    let val_start_bucket = if cli.val_tail_hours > 0 && cli.val_tail_hours < buckets.len() {
        Some(buckets.len() - cli.val_tail_hours)
    } else {
        None
    };

    // Assign monotonic 0-based day_index per discovered calendar date (for recency decay weighting)
    let mut unique_days: Vec<String> = buckets.iter().map(|(d, _)| d.clone()).collect();
    unique_days.sort();
    unique_days.dedup();
    let day_idx_map: HashMap<String, u32> = unique_days
        .iter()
        .enumerate()
        .map(|(i, d)| (d.clone(), i as u32))
        .collect();

    eprintln!(
        "[v3.5] Discovered {} hour buckets across {} days (val_start_bucket={:?}) for {} symbols: {:?}",
        buckets.len(),
        unique_days.len(),
        val_start_bucket,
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

    for (b_idx, (day, hh)) in buckets.iter().enumerate() {
        let cur_day_idx = *day_idx_map.get(day).unwrap_or(&0);
        let cur_is_val = match val_start_bucket {
            Some(vs) => b_idx >= vs,
            None => val_dates.contains(day),
        };
        let mut hour_msgs = 0u64;
        for (kind, recv_ms, line) in HourMergeIter::open(&cli.raw_dir, day, hh) {
            hour_msgs += 1;
            match kind {
                StreamKind::BybitOb => {
                    let Some(sym) = extract_topic_symbol(&line, "\"topic\":\"orderbook.200.") else {
                        continue;
                    };
                    let Some(eng) = engines.get_mut(sym) else {
                        continue;
                    };
                    *stream_counts.entry("bybit_ob200".into()).or_insert(0) += 1;
                    let is_snap = line.contains("\"type\":\"snapshot\"");
                    parse_levels_fast(&line, "\"b\":[", eng.inv_tick, &mut b_buf);
                    parse_levels_fast(&line, "\"a\":[", eng.inv_tick, &mut a_buf);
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
                            is_val: cur_is_val,
                            day_index: cur_day_idx,
                            rel_sec: fr.rel_sec as f32,
                            vol_1m: fr.vol_1m as f32,
                            mid: fr.mid,
                            spread_bps: fr.spread_bps as f32,
                            z46,
                        });
                    }
                }
                StreamKind::BybitTrades => {
                    let Some(sym) = extract_topic_symbol(&line, "\"topic\":\"publicTrade.") else {
                        continue;
                    };
                    let is_btc = sym == "BTCUSDT";
                    if !is_btc && !engines.contains_key(sym) {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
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
                    let Some(sym) = extract_topic_symbol(&line, "\"topic\":\"tickers.") else {
                        continue;
                    };
                    let Some(eng) = engines.get_mut(sym) else {
                        continue;
                    };
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let Some(d) = v.pointer("/d/data") else {
                        continue;
                    };
                    *stream_counts.entry("bybit_tickers_oi".into()).or_insert(0) += 1;
                    eng.extra.on_ticker_oi(
                        recv_ms,
                        json_f64(d, "openInterest"),
                        json_f64(d, "markPrice"),
                        json_f64(d, "indexPrice"),
                    );
                }
                StreamKind::BybitLiq => {
                    let Some(sym) = extract_topic_symbol(&line, "\"topic\":\"allLiquidation.") else {
                        continue;
                    };
                    let is_btc = sym == "BTCUSDT";
                    if !is_btc && !engines.contains_key(sym) {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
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
                        // Aligned Market Execution Impact Sign (Buy=long liq -> -1.0; Sell=short liq -> +1.0)
                        let sign = bybit_liq_impact_sign(t.get("S").and_then(|x| x.as_str()));
                        let signed_usd = sign * px * qty;
                        if let Some(eng) = engines.get_mut(sym) {
                            eng.extra.on_bybit_liq(recv_ms, signed_usd);
                        }
                        if is_btc {
                            for (k, eng) in engines.iter_mut() {
                                if k != "BTCUSDT" {
                                    eng.extra.on_bybit_liq(recv_ms, 0.25 * signed_usd);
                                }
                            }
                        }
                    }
                }
                StreamKind::BinanceBbo => {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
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
                    eng.extra.on_binance_bbo(
                        recv_ms,
                        json_f64(d, "b").unwrap_or(0.0),
                        json_f64(d, "B").unwrap_or(0.0),
                        json_f64(d, "a").unwrap_or(0.0),
                        json_f64(d, "A").unwrap_or(0.0),
                    );
                }
                StreamKind::BinanceAggTrade => {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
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
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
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
                    let sign = binance_liq_impact_sign(o.get("S").and_then(|x| x.as_str()));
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

    let mut sx = [[0.0f64; 4]; NUM_F46];
    let mut sy = [[0.0f64; 4]; NUM_F46];
    let mut sxx = [[0.0f64; 4]; NUM_F46];
    let mut syy = [[0.0f64; 4]; NUM_F46];
    let mut sxy = [[0.0f64; 4]; NUM_F46];
    let mut cnt = [[0u64; 4]; NUM_F46];

    let mut total_frames = 0usize;
    // Partition exported MTCN0046 cleanly by (symbol_id, is_val) so train and val never leak across boundary!
    let mut export_parts: Vec<(u32, u32, Vec<[f32; 55]>)> = Vec::new();

    for sym in &syms {
        let Some(eng) = engines.get(sym) else {
            continue;
        };
        let n = eng.frames.len();
        total_frames += n;
        eprintln!("[v3.5] Symbol {sym:12} | 2s_frames={n}");
        let m0 = eng.frames.first().map(|x| x.mid).unwrap_or(1.0).max(1e-12);
        let mut tr_rows: Vec<[f32; 55]> = Vec::new();
        let mut va_rows: Vec<[f32; 55]> = Vec::new();

        for i in 0..n {
            let fr = &eng.frames[i];
            let is_val = fr.is_val;
            // Strictly prevent forward returns from crossing train -> val boundary!
            let fwd_ret = |step_delta: usize, max_dt: f32| -> f32 {
                if i + step_delta < n {
                    let fut = &eng.frames[i + step_delta];
                    if fut.is_val == is_val && fut.rel_sec - fr.rel_sec <= max_dt {
                        return (((fut.mid / fr.mid) - 1.0) * 10_000.0) as f32;
                    }
                }
                f32::NAN
            };
            let rets = [
                fwd_ret(8, 22.0),
                fwd_ret(30, 72.0),
                fwd_ret(90, 210.0),
                fwd_ret(150, 340.0),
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
                row[8] = fr.day_index as f32;
                row[9..55].copy_from_slice(&fr.z46);
                if is_val {
                    va_rows.push(row);
                } else {
                    tr_rows.push(row);
                }
            }

            if fr.rel_sec < 600.0 {
                continue;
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
        if cli.export_mtcn46.is_some() {
            if tr_rows.len() >= 256 {
                export_parts.push((eng.sym_id, 0, tr_rows));
            }
            if va_rows.len() >= 256 {
                export_parts.push((eng.sym_id, 1, va_rows));
            }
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
    println!("--- Top v3.5 Live Factors (F36..F45, Sign-Aligned) ---");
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
        for (sid, is_val, rows) in &export_parts {
            w.write_all(&sid.to_le_bytes())?;
            w.write_all(&is_val.to_le_bytes())?;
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
