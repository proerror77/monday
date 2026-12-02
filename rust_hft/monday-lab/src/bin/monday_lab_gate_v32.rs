//! Monday Lite v3.2 Top-45 Cross-Venue 44-Factor Tick-by-Tick L2 Queue Gate (`monday_lab_gate_v32`).
//!
//! Runs frozen 44F (or 36F) `ModelBundle`s (`gru32`, `tcn`, or `ms_convgru`) across ALL unseen
//! Sealed Holdout days & Top-45 Crypto symbols, interleaving Bybit `ob200.zip` + `trades.csv.gz`
//! with Binance Vision `aggTrades.zip` (+8ms delay) + `metrics.zip` (+5m bar close), evaluating
//! `12ms / 25ms / 50ms + 100% Taker` via shared `monday_lab::sim` and emitting 7-Gate Ledger verdicts.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use clap::Parser;
use monday_lab::sim::*;
use monday_lab::v32::*;
use monday_lab::*;
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use zip::ZipArchive;

#[derive(Parser, Debug)]
struct Cli {
    #[arg(long)]
    spec: PathBuf,
    #[arg(long)]
    model_bundle: PathBuf,
    #[arg(long)]
    data_dir: PathBuf,
    #[arg(long)]
    oi_dir: PathBuf,
    #[arg(long)]
    bn_dir: PathBuf,
    #[arg(long)]
    ledger: PathBuf,
    #[arg(long)]
    report_out: Option<PathBuf>,
    #[arg(long, default_value_t = 8)]
    lead_md_delay_ms: u64,
    #[arg(long, default_value_t = 8)]
    cross_venue_delay_ms: u64,
}

#[allow(clippy::too_many_arguments)]
fn simulate_partition_v32(
    data_dir: &Path,
    oi_dir: &Path,
    bn_dir: &Path,
    sym: &str,
    day: &str,
    model: &EnsembleEntryModel,
    cal: &CalCfg,
    exit_net: Option<&ExitNet44>,
    exit_cal: Option<&ExitCalCfg>,
    spec: &ExperimentSpec,
    lead_md_delay_ms: u64,
    cross_venue_delay_ms: u64,
) -> Result<Vec<SimOutcome>, String> {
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
    let mut archive = ZipArchive::new(zf).map_err(|e| format!("zip: {e}"))?;
    let entry = archive.by_index(0).map_err(|e| format!("entry: {e}"))?;
    let mut rdr = BufReader::with_capacity(512 * 1024, entry);

    let mut bids: BTreeMap<i64, f64> = BTreeMap::new();
    let mut asks: BTreeMap<i64, f64> = BTreeMap::new();
    let mut b_buf = Vec::with_capacity(256);
    let mut a_buf = Vec::with_capacity(256);
    let mut fstate = Factor36State::new(tick, lead_beta, &oi_file);

    let ex_mode = ExitMode::parse(&spec.exit_mode);
    let mut arms = vec![
        SimArm::new(ex_mode, false, 12, spec.clip_usd, spec.maker_fee_bps, spec.taker_fee_bps),
        SimArm::new(ex_mode, false, 25, spec.clip_usd, spec.maker_fee_bps, spec.taker_fee_bps),
        SimArm::new(ex_mode, false, 50, spec.clip_usd, spec.maker_fee_bps, spec.taker_fee_bps),
        SimArm::new(ex_mode, true, 12, spec.clip_usd, spec.maker_fee_bps, spec.taker_fee_bps),
    ];

    let mut tr_idx = 0usize;
    let mut ld_idx = 0usize;
    let mut bn_idx = 0usize;
    let mut last_ts_ms = 0u64;
    let mut seq_ring = [[0.0f32; NUM_F44]; SEQ_LEN];
    let mut seq_count = 0usize;

    let mut line = String::with_capacity(16_384);
    while rdr.read_line(&mut line).unwrap_or(0) > 0 {
        let Some(ts_ms) = extract_u64_field(&line, "\"ts\":") else {
            line.clear();
            continue;
        };
        last_ts_ms = ts_ms;
        let is_snap = line.contains("\"snapshot\"");
        parse_levels_fast(&line, "\"b\":[", inv_tick, &mut b_buf);
        parse_levels_fast(&line, "\"a\":[", inv_tick, &mut a_buf);
        line.clear();

        while tr_idx < trades.len() && trades[tr_idx].ts_ms <= ts_ms {
            let tr = &trades[tr_idx];
            tr_idx += 1;
            for arm in &mut arms {
                arm.on_trade(tr, tick);
            }
            fstate.on_trade(tr);
            cv_state.on_bybit_trade(tr.ts_ms, tr.price * tr.qty, tr.is_buy);
        }
        let ld_cut = ts_ms.saturating_sub(lead_md_delay_ms);
        while ld_idx < lead_trades.len() && lead_trades[ld_idx].ts_ms <= ld_cut {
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

        for arm in &mut arms {
            arm.on_book(ts_ms, bt, bq, at, aq, &bids, &asks, tick);
        }
        if let Some(fr) = fstate.on_book(ts_ms, bt, bq, at, aq, &bids, &asks) {
            let z8 = cv_state.snapshot_8f(ts_ms, fr.mid);
            let mut z44 = [0.0f32; NUM_F44];
            z44[..NUM_F].copy_from_slice(&fr.z);
            z44[NUM_F..].copy_from_slice(&z8);
            if seq_count < SEQ_LEN {
                seq_ring[seq_count] = z44;
                seq_count += 1;
            } else {
                seq_ring.copy_within(1..SEQ_LEN, 0);
                seq_ring[SEQ_LEN - 1] = z44;
            }
            if fr.rel_sec >= 900
                && seq_count == SEQ_LEN
                && arms.iter().any(|a| a.needs_signal(ts_ms, fr.vol_1m, fr.z[32], cal))
            {
                let (u, pl, ps) = model.forward44(&seq_ring);
                for arm in &mut arms {
                    arm.on_signal(
                        ts_ms,
                        fr.mid,
                        fr.vol_1m,
                        &fr.z,
                        u,
                        pl,
                        ps,
                        cal,
                        exit_net,
                        exit_cal,
                    );
                }
            }
        }
    }
    for arm in &mut arms {
        arm.force_eod_close(last_ts_ms, &bids, &asks, tick);
    }
    Ok(arms.into_iter().map(|a| a.into_outcome(day, sym)).collect())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let spec: ExperimentSpec = toml::from_str(&fs::read_to_string(&cli.spec)?)?;
    let bundle_bytes = fs::read(&cli.model_bundle)?;
    let model_sha256 = format!("{:x}", Sha256::digest(&bundle_bytes));
    let bundle: ModelBundle = serde_json::from_slice(&bundle_bytes)?;
    let model = EnsembleEntryModel::from_bundle(&bundle);
    let exit_net = bundle.exit_weights.as_ref().map(ExitNet44::from_map);

    let mut tasks = Vec::new();
    for d in &spec.holdout_days {
        for s in &spec.symbols {
            let ob = cli.data_dir.join(format!("{s}_{d}_ob200.zip"));
            if ob.exists() {
                tasks.push((s.clone(), d.clone()));
            } else {
                eprintln!("[GATE v3.2 SKIP MISSING] {}", ob.display());
            }
        }
    }

    let outcomes: Vec<SimOutcome> = tasks
        .par_iter()
        .flat_map(|(s, d)| {
            simulate_partition_v32(
                &cli.data_dir,
                &cli.oi_dir,
                &cli.bn_dir,
                s,
                d,
                &model,
                &bundle.cal,
                exit_net.as_ref(),
                bundle.exit_cal.as_ref(),
                &spec,
                cli.lead_md_delay_ms,
                cli.cross_venue_delay_ms,
            )
            .unwrap_or_else(|e| {
                eprintln!("[GATE v3.2 ERR] {s} {d}: {e}");
                Vec::new()
            })
        })
        .collect();

    finalize_and_emit_verdict(
        &outcomes,
        &spec,
        &bundle,
        model_sha256,
        model.members.len(),
        spec.holdout_days.clone(),
        &cli.ledger,
        cli.report_out.as_deref(),
        "v3.2 (44F Cross-Venue Top-45)",
    )?;
    Ok(())
}
