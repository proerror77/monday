//! Monday Lite v3 Pure-Rust Parallel 36-Factor Causal Extractor (`monday_lab_extract`).
//!
//! Streams raw Bybit `ob200.zip` + `trades.csv.gz` + lead asset `trades.csv.gz` + strictly
//! causal `5m OI / 1m Basis / Funding` JSON -> exports immutable `MTCN0036` binary tensor
//! and 4-horizon (15s/30s/60s/180s) causal IC audit.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use clap::Parser;
use flate2::write::GzEncoder;
use flate2::Compression;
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
    symbols: String,
    #[arg(long)]
    days: String,
    #[arg(long, default_value = "")]
    val_days: String,
    #[arg(long)]
    export_mtcn36: PathBuf,
    #[arg(long)]
    ic_audit_out: Option<PathBuf>,
}

struct PartitionOut {
    symbol_id: u32,
    is_val: u32,
    frames: Vec<[f32; 45]>, // 0=rel_sec, 1=vol_1m, 2=r15, 3=r60, 4=r180, 5=r300, 6=log_mid_bps, 7=spread_bps, 8=day_idx, 9..45=z[36]
}

fn process_partition(
    data_dir: &Path,
    oi_dir: &Path,
    sym: &str,
    day: &str,
    sym_id: u32,
    is_val: u32,
    day_index: u32,
) -> Result<PartitionOut, String> {
    let tick = load_tick_size(data_dir, sym);
    let inv_tick = 1.0 / tick;
    let trades = load_trades(&data_dir.join(format!("{sym}_{day}_trades.csv.gz")));
    let (lead_sym, lead_beta) = default_lead(sym);
    let lead_trades = load_trades(&data_dir.join(format!("{lead_sym}_{day}_trades.csv.gz")));

    let oi_path = oi_dir.join(format!("{sym}_oi_basis_funding.json"));
    let oi_file: OiBasisFile = serde_json::from_str(
        &fs::read_to_string(&oi_path).map_err(|e| format!("read {}: {e}", oi_path.display()))?,
    )
    .map_err(|e| format!("parse {}: {e}", oi_path.display()))?;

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
    let mut raw_2s: Vec<Frame2s> = Vec::with_capacity(44_000);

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
            fstate.on_trade(&trades[tr_idx]);
            tr_idx += 1;
        }
        while ld_idx < lead_trades.len() && lead_trades[ld_idx].ts_ms <= ts_ms {
            fstate.on_lead_trade(&lead_trades[ld_idx]);
            ld_idx += 1;
        }
        if is_snap {
            bids.clear();
            asks.clear();
        }
        for &(pt, q) in &b_buf {
            if q <= 0.0 { bids.remove(&pt); } else { bids.insert(pt, q); }
        }
        for &(pt, q) in &a_buf {
            if q <= 0.0 { asks.remove(&pt); } else { asks.insert(pt, q); }
        }
        if bids.is_empty() || asks.is_empty() { continue; }
        let (&bt, &bq) = bids.iter().next_back().unwrap();
        let (&at, &aq) = asks.iter().next().unwrap();
        if bt >= at { continue; }

        if let Some(fr) = fstate.on_book(ts_ms, bt, bq, at, aq, &bids, &asks) {
            raw_2s.push(fr);
        }
    }

    let n = raw_2s.len();
    let mut frames = Vec::with_capacity(n);
    let m0 = raw_2s.first().map(|x| x.mid).unwrap_or(1.0).max(1e-12);
    for i in 0..n {
        let fr = &raw_2s[i];
        let fwd_ret = |step_delta: usize, max_dt: u64| -> f32 {
            if i + step_delta < n && raw_2s[i + step_delta].rel_sec - fr.rel_sec <= max_dt {
                (((raw_2s[i + step_delta].mid / fr.mid) - 1.0) * 10_000.0) as f32
            } else {
                f32::NAN
            }
        };
        let mut row = [0.0f32; 45];
        row[0] = fr.rel_sec as f32;
        row[1] = fr.vol_1m as f32;
        row[2] = fwd_ret(8, 22);     // ~16s
        row[3] = fwd_ret(30, 72);    // ~60s
        row[4] = fwd_ret(90, 210);   // ~180s
        row[5] = fwd_ret(150, 340);  // ~300s (5-minute large-move target!)
        row[6] = ((fr.mid / m0).ln() * 10_000.0) as f32;
        row[7] = fr.spread_bps as f32;
        row[8] = day_index as f32;
        row[9..45].copy_from_slice(&fr.z);
        frames.push(row);
    }

    Ok(PartitionOut { symbol_id: sym_id, is_val, frames })
}

#[derive(Serialize)]
struct FactorIcRow {
    idx: usize,
    name: String,
    ic_15s: f64,
    ic_60s: f64,
    ic_180s: f64,
    ic_300s: f64,
}

fn compute_ic_audit(parts: &[PartitionOut]) -> Vec<FactorIcRow> {
    let (mut sx, mut sy, mut sxx, mut syy, mut sxy) = ([[0.0f64; 4]; NUM_F], [[0.0f64; 4]; NUM_F], [[0.0f64; 4]; NUM_F], [[0.0f64; 4]; NUM_F], [[0.0f64; 4]; NUM_F]);
    let mut cnt = [[0u64; 4]; NUM_F];
    for p in parts {
        for r in &p.frames {
            if r[0] < 900.0 { continue; }
            let vol = (r[1] as f64).max(4.0);
            for h in 0..4 {
                let ret = r[2 + h] as f64;
                if !ret.is_finite() { continue; }
                let y = (ret / vol).clamp(-5.0, 5.0);
                for c in 0..NUM_F {
                    let x = r[9 + c] as f64;
                    if x.is_finite() {
                        sx[c][h] += x; sy[c][h] += y;
                        sxx[c][h] += x * x; syy[c][h] += y * y;
                        sxy[c][h] += x * y; cnt[c][h] += 1;
                    }
                }
            }
        }
    }
    let corr = |c: usize, h: usize| -> f64 {
        let n = cnt[c][h] as f64;
        if n < 100.0 { return 0.0; }
        let num = n * sxy[c][h] - sx[c][h] * sy[c][h];
        let den = ((n * sxx[c][h] - sx[c][h] * sx[c][h]).max(0.0) * (n * syy[c][h] - sy[c][h] * sy[c][h]).max(0.0)).sqrt();
        if den > 1e-12 { num / den } else { 0.0 }
    };
    (0..NUM_F)
        .map(|c| FactorIcRow {
            idx: c,
            name: FACTOR_NAMES[c].to_string(),
            ic_15s: (corr(c, 0) * 10_000.0).round() / 10_000.0,
            ic_60s: (corr(c, 1) * 10_000.0).round() / 10_000.0,
            ic_180s: (corr(c, 2) * 10_000.0).round() / 10_000.0,
            ic_300s: (corr(c, 3) * 10_000.0).round() / 10_000.0,
        })
        .collect()
}

fn save_mtcn0036(path: &Path, parts: &[PartitionOut]) -> std::io::Result<()> {
    if let Some(p) = path.parent() { fs::create_dir_all(p)?; }
    let f = File::create(path)?;
    let mut w = GzEncoder::new(BufWriter::with_capacity(256 * 1024, f), Compression::fast());
    w.write_all(b"MTCN036B")?; // v2 header: 45 floats/row (includes 300s return + day_index for recency weighting!)
    w.write_all(&(parts.len() as u32).to_le_bytes())?;
    w.write_all(&(NUM_F as u32).to_le_bytes())?;
    w.write_all(&(SEQ_LEN as u32).to_le_bytes())?;
    w.write_all(&(STRIDE_SECS as u32).to_le_bytes())?;
    for p in parts {
        w.write_all(&p.symbol_id.to_le_bytes())?;
        w.write_all(&p.is_val.to_le_bytes())?;
        w.write_all(&(p.frames.len() as u32).to_le_bytes())?;
        for row in &p.frames {
            for &v in row { w.write_all(&v.to_le_bytes())?; }
        }
    }
    w.finish()?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let syms: Vec<String> = cli.symbols.split(',').map(|s| s.trim().to_ascii_uppercase()).filter(|s| !s.is_empty()).collect();
    let days: Vec<String> = cli.days.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let val_days: Vec<String> = cli.val_days.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();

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

    let results: Vec<PartitionOut> = tasks
        .into_par_iter()
        .filter_map(|(s, d, sid, iv, did)| match process_partition(&cli.data_dir, &cli.oi_dir, &s, &d, sid, iv, did) {
            Ok(r) if r.frames.len() >= 1000 => {
                eprintln!("[36F] {s:12} {d} (day={did}, val={iv}) | frames={}", r.frames.len());
                Some(r)
            }
            Ok(r) => {
                eprintln!("[SKIP SHORT] {s:12} {d} | frames={}", r.frames.len());
                None
            }
            Err(e) => {
                eprintln!("[ERR] {s} {d}: {e}");
                None
            }
        })
        .collect();

    let audit = compute_ic_audit(&results);
    if let Some(out_ic) = &cli.ic_audit_out {
        fs::write(out_ic, serde_json::to_string_pretty(&audit)?)?;
    }
    save_mtcn0036(&cli.export_mtcn36, &results)?;
    let tot: usize = results.iter().map(|p| p.frames.len()).sum();
    println!("[MTCN0036 SAVED] {} | partitions={} | frames={tot}", cli.export_mtcn36.display(), results.len());
    Ok(())
}
