//! Monday Lite v3.2 Top-45 Cross-Venue 44-Factor Causal Extractor (`monday_lab_extract_v32`).
//!
//! Streams Bybit `ob200.zip` + `trades.csv.gz` + `oi_basis_funding.json` + lead trades
//! AND Binance Vision `aggTrades.zip` (+8ms causal delay) + `metrics.zip` (+5m bar-close shift)
//! across ALL Top-45 Crypto perpetuals in parallel -> computes:
//!   - 44 strictly causal factors (`F00..F35` Bybit + `F36..F43` Binance cross-venue)
//!   - 300s dynamic Triple-Barrier (`25-80 bps`) path-aware labels
//!   - 4-horizon (`15s / 60s / 180s / 300s`) causal IC audit JSON
//!   - Compact quantized `MTCN44I8` binary tensor (`65 bytes/frame`, fits 45 symbols x 7 days cleanly in GPU RAM!)

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use clap::Parser;
use flate2::write::GzEncoder;
use flate2::Compression;
use monday_lab::v32::*;
use monday_lab::*;
use rayon::prelude::*;
use serde::Serialize;
use zip::ZipArchive;

#[derive(Parser, Debug)]
struct Cli {
    #[arg(long)]
    data_dir: PathBuf,
    #[arg(long)]
    oi_dir: PathBuf,
    #[arg(long)]
    bn_dir: PathBuf,
    #[arg(long)]
    symbols: String,
    #[arg(long)]
    days: String,
    #[arg(long, default_value = "")]
    val_days: String,
    #[arg(long, default_value_t = 8)]
    cross_venue_delay_ms: u64,
    #[arg(long)]
    export_mtcn44: PathBuf,
    #[arg(long)]
    ic_audit_out: Option<PathBuf>,
}

struct Row44 {
    rel_sec: f32,
    vol_1m: f32,
    r15: f32,
    r60: f32,
    r180: f32,
    r300: f32,
    tb_flags: u8,
    z_i8: [i8; NUM_F44],
}

struct Part44 {
    symbol_id: u32,
    is_val: u32,
    day_index: u32,
    rows: Vec<Row44>,
}

#[allow(clippy::too_many_arguments)]
fn process_partition(
    data_dir: &Path,
    oi_dir: &Path,
    bn_dir: &Path,
    sym: &str,
    day: &str,
    sym_id: u32,
    is_val: u32,
    day_index: u32,
    cross_venue_delay_ms: u64,
) -> Result<Part44, String> {
    let tick = load_tick_size(data_dir, sym);
    let inv_tick = 1.0 / tick;
    let trades = load_trades(&data_dir.join(format!("{sym}_{day}_trades.csv.gz")));
    let (lead_sym, lead_beta) = default_lead(sym);
    let lead_trades = load_trades(&data_dir.join(format!("{lead_sym}_{day}_trades.csv.gz")));

    let oi_path = oi_dir.join(format!("{sym}_oi_basis_funding.json"));
    let oi_file: OiBasisFile = fs::read_to_string(&oi_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(OiBasisFile {
            oi_5m: Vec::new(),
            premium_1m_bps: Vec::new(),
            funding_bps: Vec::new(),
        });

    let bn_agg = load_bn_agg_trades(
        &bn_dir.join(format!("{sym}-aggTrades-{day}.zip")),
        cross_venue_delay_ms,
    );
    let bn_metrics = load_bn_metrics(&bn_dir.join(format!("{sym}-metrics-{day}.zip")));
    let mut cv_state = CrossVenue32State::new(bn_metrics);

    let ob_path = data_dir.join(format!("{sym}_{day}_ob200.zip"));
    let zf = File::open(&ob_path).map_err(|e| format!("open {}: {e}", ob_path.display()))?;
    let mut archive = ZipArchive::new(zf).map_err(|e| format!("zip {}: {e}", ob_path.display()))?;
    let entry = archive.by_index(0).map_err(|e| format!("zip entry: {e}"))?;
    let mut rdr = BufReader::with_capacity(512 * 1024, entry);

    let mut bids: BTreeMap<i64, f64> = BTreeMap::new();
    let mut asks: BTreeMap<i64, f64> = BTreeMap::new();
    let mut b_buf = Vec::with_capacity(256);
    let mut a_buf = Vec::with_capacity(256);
    let mut fstate = Factor36State::new(tick, lead_beta, &oi_file);

    let mut tr_idx = 0usize;
    let mut ld_idx = 0usize;
    let mut bn_idx = 0usize;

    let mut mids: Vec<f64> = Vec::with_capacity(44_000);
    let mut rel_secs: Vec<u64> = Vec::with_capacity(44_000);
    let mut vols: Vec<f32> = Vec::with_capacity(44_000);
    let mut spreads: Vec<f32> = Vec::with_capacity(44_000);
    let mut zs: Vec<[i8; NUM_F44]> = Vec::with_capacity(44_000);

    let mut line = String::with_capacity(16_384);
    while rdr.read_line(&mut line).unwrap_or(0) > 0 {
        let Some(ts_ms) = extract_u64_field(&line, "\"ts\":") else {
            line.clear();
            continue;
        };
        let is_snap = line.contains("\"snapshot\"");
        parse_levels_fast(&line, "\"b\":[", inv_tick, &mut b_buf);
        parse_levels_fast(&line, "\"a\":[", inv_tick, &mut a_buf);
        line.clear();

        while tr_idx < trades.len() && trades[tr_idx].ts_ms <= ts_ms {
            let tr = &trades[tr_idx];
            fstate.on_trade(tr);
            cv_state.on_bybit_trade(tr.ts_ms, tr.price * tr.qty, tr.is_buy);
            tr_idx += 1;
        }
        while ld_idx < lead_trades.len() && lead_trades[ld_idx].ts_ms <= ts_ms {
            fstate.on_lead_trade(&lead_trades[ld_idx]);
            ld_idx += 1;
        }
        while bn_idx < bn_agg.len() && bn_agg[bn_idx].ts_ms <= ts_ms {
            cv_state.on_bn_agg_trade(&bn_agg[bn_idx]);
            bn_idx += 1;
        }

        if is_snap {
            bids.clear();
            asks.clear();
        }
        for &(pt, q) in &b_buf {
            if q <= 0.0 {
                bids.remove(&pt);
            } else {
                bids.insert(pt, q);
            }
        }
        for &(pt, q) in &a_buf {
            if q <= 0.0 {
                asks.remove(&pt);
            } else {
                asks.insert(pt, q);
            }
        }
        if bids.is_empty() || asks.is_empty() {
            continue;
        }
        let (&bt, &bq) = bids.iter().next_back().unwrap();
        let (&at, &aq) = asks.iter().next().unwrap();
        if bt >= at {
            continue;
        }

        if let Some(fr) = fstate.on_book(ts_ms, bt, bq, at, aq, &bids, &asks) {
            let z8 = cv_state.snapshot_8f(ts_ms, fr.mid);
            let mut z44_i8 = [0i8; NUM_F44];
            for (dst, &src) in z44_i8[..NUM_F].iter_mut().zip(fr.z.iter()) {
                *dst = quantize_z_i8(src);
            }
            for (dst, &src) in z44_i8[NUM_F..].iter_mut().zip(z8.iter()) {
                *dst = quantize_z_i8(src);
            }
            mids.push(fr.mid);
            rel_secs.push(fr.rel_sec);
            vols.push(fr.vol_1m as f32);
            spreads.push(fr.spread_bps as f32);
            zs.push(z44_i8);
        }
    }

    let n = mids.len();
    let mut rows = Vec::with_capacity(n);
    for i in 0..n {
        let fwd_ret = |step_delta: usize, max_dt: u64| -> f32 {
            if i + step_delta < n && rel_secs[i + step_delta].saturating_sub(rel_secs[i]) <= max_dt
            {
                (((mids[i + step_delta] / mids[i]) - 1.0) * 10_000.0) as f32
            } else {
                f32::NAN
            }
        };
        let (tb_l, tb_s, tb_ok) =
            compute_triple_barrier_300s(&mids, &rel_secs, i, (vols[i] as f64).clamp(4.0, 60.0));
        let mut flags = 0u8;
        if tb_l {
            flags |= 1;
        }
        if tb_s {
            flags |= 2;
        }
        if tb_ok {
            flags |= 4;
        }
        if spreads[i] <= 2.5 {
            flags |= 8;
        }
        rows.push(Row44 {
            rel_sec: rel_secs[i] as f32,
            vol_1m: vols[i],
            r15: fwd_ret(8, 22),
            r60: fwd_ret(30, 72),
            r180: fwd_ret(90, 210),
            r300: fwd_ret(150, 340),
            tb_flags: flags,
            z_i8: zs[i],
        });
    }

    Ok(Part44 {
        symbol_id: sym_id,
        is_val,
        day_index,
        rows,
    })
}

#[derive(Serialize)]
struct FactorIc44Row {
    idx: usize,
    name: String,
    source: &'static str,
    ic_15s: f64,
    ic_60s: f64,
    ic_180s: f64,
    ic_300s: f64,
    n_samples: u64,
}

fn compute_ic_audit(parts: &[Part44]) -> Vec<FactorIc44Row> {
    let mut sx = [[0.0f64; 4]; NUM_F44];
    let mut sy = [[0.0f64; 4]; NUM_F44];
    let mut sxx = [[0.0f64; 4]; NUM_F44];
    let mut syy = [[0.0f64; 4]; NUM_F44];
    let mut sxy = [[0.0f64; 4]; NUM_F44];
    let mut cnt = [[0u64; 4]; NUM_F44];

    for p in parts {
        for r in &p.rows {
            if r.rel_sec < 900.0 {
                continue;
            }
            let vol = (r.vol_1m as f64).max(4.0);
            let rets = [r.r15 as f64, r.r60 as f64, r.r180 as f64, r.r300 as f64];
            for (h, &ret) in rets.iter().enumerate() {
                if !ret.is_finite() {
                    continue;
                }
                let y = (ret / vol).clamp(-5.0, 5.0);
                for c in 0..NUM_F44 {
                    let x = (r.z_i8[c] as f64) * 0.04;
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

    (0..NUM_F44)
        .map(|c| {
            let (name, source) = if c < NUM_F {
                (FACTOR_NAMES[c].to_string(), "bybit_36f")
            } else {
                (V32_EXTRA_FACTOR_NAMES[c - NUM_F].to_string(), "binance_v32")
            };
            FactorIc44Row {
                idx: c,
                name,
                source,
                ic_15s: corr(c, 0),
                ic_60s: corr(c, 1),
                ic_180s: corr(c, 2),
                ic_300s: corr(c, 3),
                n_samples: cnt[c][1],
            }
        })
        .collect()
}

fn save_mtcn44i8(path: &Path, parts: &[Part44]) -> std::io::Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let f = File::create(path)?;
    let mut w = GzEncoder::new(BufWriter::with_capacity(512 * 1024, f), Compression::fast());
    w.write_all(b"MTCN44I8")?;
    w.write_all(&(parts.len() as u32).to_le_bytes())?;
    w.write_all(&(NUM_F44 as u32).to_le_bytes())?;
    w.write_all(&(SEQ_LEN as u32).to_le_bytes())?;
    w.write_all(&(STRIDE_SECS as u32).to_le_bytes())?;
    for p in parts {
        w.write_all(&p.symbol_id.to_le_bytes())?;
        w.write_all(&p.is_val.to_le_bytes())?;
        w.write_all(&p.day_index.to_le_bytes())?;
        w.write_all(&(p.rows.len() as u32).to_le_bytes())?;
        for r in &p.rows {
            w.write_all(&r.rel_sec.to_le_bytes())?;
            w.write_all(&r.vol_1m.to_le_bytes())?;
            w.write_all(&r.r60.to_le_bytes())?;
            w.write_all(&r.r180.to_le_bytes())?;
            w.write_all(&r.r300.to_le_bytes())?;
            w.write_all(&[r.tb_flags])?;
            let bytes: &[u8] =
                unsafe { std::slice::from_raw_parts(r.z_i8.as_ptr() as *const u8, NUM_F44) };
            w.write_all(bytes)?;
        }
    }
    w.finish()?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let syms: Vec<String> = cli
        .symbols
        .split(',')
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();
    let days: Vec<String> = cli
        .days
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let val_days: Vec<String> = cli
        .val_days
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut tasks = Vec::new();
    for (sid, s) in syms.iter().enumerate() {
        for (did, d) in days.iter().enumerate() {
            let ob_path = cli.data_dir.join(format!("{s}_{d}_ob200.zip"));
            if !ob_path.exists() {
                eprintln!("[SKIP MISSING] {}", ob_path.display());
                continue;
            }
            let iv = if val_days.contains(d) { 1u32 } else { 0u32 };
            tasks.push((s.clone(), d.clone(), sid as u32, iv, did as u32));
        }
    }

    let results: Vec<Part44> = tasks
        .into_par_iter()
        .filter_map(|(s, d, sid, iv, did)| {
            match process_partition(
                &cli.data_dir,
                &cli.oi_dir,
                &cli.bn_dir,
                &s,
                &d,
                sid,
                iv,
                did,
                cli.cross_venue_delay_ms,
            ) {
                Ok(r) if r.rows.len() >= 1000 => {
                    eprintln!(
                        "[44F v3.2] {s:14} {d} (day={did}, val={iv}) | frames={}",
                        r.rows.len()
                    );
                    Some(r)
                }
                Ok(r) => {
                    eprintln!("[SKIP SHORT] {s:14} {d} | frames={}", r.rows.len());
                    None
                }
                Err(e) => {
                    eprintln!("[ERR] {s} {d}: {e}");
                    None
                }
            }
        })
        .collect();

    let audit = compute_ic_audit(&results);
    if let Some(out_ic) = &cli.ic_audit_out {
        if let Some(p) = out_ic.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(out_ic, serde_json::to_string_pretty(&audit)?)?;
    }
    println!("--- v3.2 Top-45 Cross-Venue New Factors (F36..F43) ---");
    for f in &audit[NUM_F..] {
        println!(
            "  F{:02} {:34} | 15s={:+.4}  60s={:+.4}  180s={:+.4}  300s={:+.4} (n={})",
            f.idx, f.name, f.ic_15s, f.ic_60s, f.ic_180s, f.ic_300s, f.n_samples
        );
    }

    save_mtcn44i8(&cli.export_mtcn44, &results)?;
    let tot: usize = results.iter().map(|p| p.rows.len()).sum();
    println!(
        "[MTCN44I8 SAVED] {} | partitions={} | frames={tot}",
        cli.export_mtcn44.display(),
        results.len()
    );
    Ok(())
}
