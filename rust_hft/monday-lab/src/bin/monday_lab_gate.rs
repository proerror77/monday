//! Monday Lite v3 Pure-Rust Multi-Day Tick-by-Tick L2 Queue Simulator & 7-Gate Ledger (`monday_lab_gate`).
//!
//! Runs a frozen `ModelBundle` (single model or N-seed ensemble) across ALL unseen Sealed Holdout
//! days at `12ms`, `25ms`, and `50ms` order arrival latency + `100% Taker` L2 depth-walking stress,
//! evaluates all automated promotion gates, prints Champion/Challenger report, and appends an
//! immutable SHA-256 record to `ledger.jsonl`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use chrono::Utc;
use clap::Parser;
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
    ledger: PathBuf,
    #[arg(long)]
    report_out: Option<PathBuf>,
    #[arg(long, default_value_t = 8)]
    lead_md_delay_ms: u64,
}

fn walk_taker_vwap(is_buy: bool, qty_needed: f64, bids: &BTreeMap<i64, f64>, asks: &BTreeMap<i64, f64>, tick: f64) -> f64 {
    let mut rem = qty_needed;
    let mut cost = 0.0;
    let mut last_px = 0.0;
    if is_buy {
        for (&pt, &q) in asks.iter() {
            let px = pt as f64 * tick;
            last_px = px;
            let take = rem.min(q);
            cost += take * px;
            rem -= take;
            if rem <= 1e-12 { break; }
        }
    } else {
        for (&pt, &q) in bids.iter().rev() {
            let px = pt as f64 * tick;
            last_px = px;
            let take = rem.min(q);
            cost += take * px;
            rem -= take;
            if rem <= 1e-12 { break; }
        }
    }
    if rem > 1e-12 && last_px > 0.0 { cost += rem * last_px; }
    cost / qty_needed.max(1e-12)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitMode {
    BreakoutFlowExit,
    HardSLFlowTrail,
    BellmanHybrid,
}

impl ExitMode {
    fn from_str(s: &str) -> Self {
        match s {
            "HardSLFlowTrail" => ExitMode::HardSLFlowTrail,
            "BellmanHybrid" => ExitMode::BellmanHybrid,
            _ => ExitMode::BreakoutFlowExit,
        }
    }
}

#[derive(Debug, Clone)]
struct PendingOrder {
    is_entry: bool,
    is_taker: bool,
    is_buy: bool,
    qty: f64,
    arrive_ts_ms: u64,
    placed: bool,
    limit_tick: i64,
    limit_px: f64,
    queue_ahead: f64,
    signal_mid: f64,
    start_ts_ms: u64,
    last_repeg_ms: u64,
}

#[derive(Debug, Clone)]
struct Position {
    side: f64,
    qty: f64,
    entry_px: f64,
    entry_ts_ms: u64,
    entry_fee_usd: f64,
    peak_upnl_bps: f64,
}

#[derive(Debug, Clone)]
struct SimOutcome {
    day: String,
    symbol: String,
    latency_ms: u64,
    is_taker_only: bool,
    net_pnl_usd: f64,
    gross_pnl_usd: f64,
    total_volume_usd: f64,
    trades: u64,
    wins: u64,
    maker_fills: u64,
    taker_fills: u64,
    #[allow(dead_code)]
    missed_entries: u64,
    hold_sum_secs: f64,
}

struct SimArm {
    exit_mode: ExitMode,
    taker_only: bool,
    latency_ms: u64,
    clip_usd: f64,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
    pos: Option<Position>,
    pending: Option<PendingOrder>,
    cooldown_until_ms: u64,
    net_pnl_usd: f64,
    gross_pnl_usd: f64,
    total_volume_usd: f64,
    trades: u64,
    wins: u64,
    maker_fills: u64,
    taker_fills: u64,
    #[allow(dead_code)]
    missed_entries: u64,
    hold_sum_secs: f64,
}

impl SimArm {
    fn new(exit_mode: ExitMode, taker_only: bool, latency_ms: u64, clip_usd: f64, mf: f64, tf: f64) -> Self {
        Self {
            exit_mode,
            taker_only,
            latency_ms,
            clip_usd,
            maker_fee_bps: mf,
            taker_fee_bps: tf,
            pos: None,
            pending: None,
            cooldown_until_ms: 0,
            net_pnl_usd: 0.0,
            gross_pnl_usd: 0.0,
            total_volume_usd: 0.0,
            trades: 0,
            wins: 0,
            maker_fills: 0,
            taker_fills: 0,
            missed_entries: 0,
            hold_sum_secs: 0.0,
        }
    }

    fn complete_fill(&mut self, ord: &PendingOrder, fill_px: f64, ts_ms: u64) {
        let notional = ord.qty * fill_px;
        let fee_bps = if ord.is_taker { self.taker_fee_bps } else { self.maker_fee_bps };
        let fee_usd = notional * fee_bps / 10_000.0;
        self.total_volume_usd += notional;
        if ord.is_taker { self.taker_fills += 1; } else { self.maker_fills += 1; }
        if ord.is_entry {
            self.pos = Some(Position {
                side: if ord.is_buy { 1.0 } else { -1.0 },
                qty: ord.qty,
                entry_px: fill_px,
                entry_ts_ms: ts_ms,
                entry_fee_usd: fee_usd,
                peak_upnl_bps: 0.0,
            });
        } else if let Some(p) = self.pos.take() {
            let gross = p.side * (fill_px - p.entry_px) * p.qty;
            let net = gross - (p.entry_fee_usd + fee_usd);
            self.gross_pnl_usd += gross;
            self.net_pnl_usd += net;
            self.trades += 1;
            if net > 0.0 { self.wins += 1; }
            self.hold_sum_secs += ts_ms.saturating_sub(p.entry_ts_ms) as f64 / 1000.0;
            self.cooldown_until_ms = ts_ms + 30_000;
        }
    }

    fn on_trade(&mut self, tr: &TradeEv, tick: f64) {
        let mut filled = None;
        if let Some(ref mut ord) = self.pending {
            if !ord.is_taker && ord.placed && tr.ts_ms >= ord.arrive_ts_ms {
                let tr_tick = (tr.price / tick).round() as i64;
                if ord.is_buy {
                    if tr_tick < ord.limit_tick {
                        filled = Some(ord.limit_px);
                    } else if tr_tick == ord.limit_tick && !tr.is_buy {
                        ord.queue_ahead -= tr.qty;
                        if ord.queue_ahead <= 0.0 { filled = Some(ord.limit_px); }
                    }
                } else if tr_tick > ord.limit_tick {
                    filled = Some(ord.limit_px);
                } else if tr_tick == ord.limit_tick && tr.is_buy {
                    ord.queue_ahead -= tr.qty;
                    if ord.queue_ahead <= 0.0 { filled = Some(ord.limit_px); }
                }
            }
        }
        if let Some(px) = filled {
            let ord = self.pending.take().unwrap();
            self.complete_fill(&ord, px, tr.ts_ms);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_book(&mut self, ts_ms: u64, bt: i64, bq: f64, at: i64, aq: f64, bids: &BTreeMap<i64, f64>, asks: &BTreeMap<i64, f64>, tick: f64) {
        let mid = 0.5 * (bt + at) as f64 * tick;
        let mut fill_px = None;
        let mut cancel_missed = false;
        if let Some(ref mut ord) = self.pending {
            if ts_ms >= ord.arrive_ts_ms {
                if ord.is_taker {
                    fill_px = Some(walk_taker_vwap(ord.is_buy, ord.qty, bids, asks, tick));
                } else if !ord.placed {
                    if ord.is_buy {
                        ord.limit_tick = bt.min(at - 1);
                        ord.limit_px = ord.limit_tick as f64 * tick;
                        ord.queue_ahead = *bids.get(&ord.limit_tick).unwrap_or(&bq);
                    } else {
                        ord.limit_tick = at.max(bt + 1);
                        ord.limit_px = ord.limit_tick as f64 * tick;
                        ord.queue_ahead = *asks.get(&ord.limit_tick).unwrap_or(&aq);
                    }
                    ord.placed = true;
                    ord.last_repeg_ms = ts_ms;
                } else if (ord.is_buy && at <= ord.limit_tick) || (!ord.is_buy && bt >= ord.limit_tick) {
                    fill_px = Some(ord.limit_px);
                } else {
                    let cur_lvl_q = if ord.is_buy { *bids.get(&ord.limit_tick).unwrap_or(&0.0) } else { *asks.get(&ord.limit_tick).unwrap_or(&0.0) };
                    if cur_lvl_q < ord.queue_ahead {
                        ord.queue_ahead = 0.5 * ord.queue_ahead + 0.5 * cur_lvl_q;
                    }
                    if ord.is_entry {
                        let chase_bps = (if ord.is_buy { 1.0 } else { -1.0 }) * (mid / ord.signal_mid - 1.0) * 10_000.0;
                        if chase_bps > 4.0 || ts_ms.saturating_sub(ord.start_ts_ms) >= 12_000 {
                            cancel_missed = true;
                        } else if ts_ms.saturating_sub(ord.last_repeg_ms) >= 2_000 {
                            let desired = if ord.is_buy { bt.min(at - 1) } else { at.max(bt + 1) };
                            if desired != ord.limit_tick {
                                ord.placed = false;
                                ord.arrive_ts_ms = ts_ms + self.latency_ms;
                            }
                        }
                    } else if ts_ms.saturating_sub(ord.start_ts_ms) >= 15_000 {
                        ord.is_taker = true;
                        ord.arrive_ts_ms = ts_ms + self.latency_ms;
                    } else if ts_ms.saturating_sub(ord.last_repeg_ms) >= 2_000 {
                        let desired = if ord.is_buy { bt.min(at - 1) } else { at.max(bt + 1) };
                        if desired != ord.limit_tick {
                            ord.placed = false;
                            ord.arrive_ts_ms = ts_ms + self.latency_ms;
                        }
                    }
                }
            }
        }
        if cancel_missed {
            self.pending = None;
            self.missed_entries += 1;
        } else if let Some(px) = fill_px {
            let ord = self.pending.take().unwrap();
            self.complete_fill(&ord, px, ts_ms);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_signal(
        &mut self,
        ts_ms: u64,
        mid: f64,
        vol_1m: f64,
        z36: &[f32; NUM_F],
        u: f64,
        pl: f64,
        ps: f64,
        cal: &CalCfg,
        exit_net: Option<&ExitNet44>,
        exit_cal: Option<&ExitCalCfg>,
    ) {
        let vn = vol_1m.clamp(4.0, 60.0);
        if let Some(ref mut p) = self.pos {
            let up = p.side * (mid / p.entry_px - 1.0) * 10_000.0;
            if up > p.peak_upnl_bps { p.peak_upnl_bps = up; }
            let pk = p.peak_upnl_bps;
            let hold_s = ts_ms.saturating_sub(p.entry_ts_ms) as f64 / 1000.0;
            let side = p.side;
            let qty = p.qty;
            let (mut want_exit, mut urgent_taker) = (false, false);

            match self.exit_mode {
                ExitMode::BreakoutFlowExit => {
                    let black_swan = (5.5 * vn).clamp(55.0, 130.0);
                    let fast_flow = 0.5 * side * (z36[0] as f64) + 0.5 * side * (z36[10] as f64);
                    if up <= -black_swan || hold_s >= 1200.0 {
                        want_exit = true;
                        urgent_taker = up <= -black_swan;
                    } else if (hold_s >= 16.0 && side * u <= -0.15 && fast_flow <= -0.45)
                        || (pk >= 2.2 * vn && (pk - up) >= (0.40 * pk).max(8.0) && fast_flow <= -0.20)
                    {
                        want_exit = true;
                    }
                }
                ExitMode::HardSLFlowTrail => {
                    let hsl = (2.8 * vn).clamp(24.0, 65.0);
                    let tarm = (3.0 * vn).clamp(24.0, 75.0);
                    if up <= -hsl || (pk >= tarm && up <= pk - (0.35 * pk).max(10.0)) {
                        want_exit = true;
                        urgent_taker = true;
                    } else if (hold_s >= 60.0 && side * u <= -0.80) || hold_s >= 1200.0 {
                        want_exit = true;
                    }
                }
                ExitMode::BellmanHybrid => {
                    let hsl = (2.8 * vn).clamp(24.0, 65.0);
                    if up <= -hsl {
                        want_exit = true;
                        urgent_taker = true;
                    } else if hold_s >= 1200.0 {
                        want_exit = true;
                    } else if let (Some(enet), Some(ecal)) = (exit_net, exit_cal) {
                        if hold_s >= ecal.min_hold_secs {
                            let (p_dir, p_opp) = if side > 0.0 { (pl, ps) } else { (ps, pl) };
                            let mut phi = [0.0f32; 44];
                            for c in 0..NUM_F {
                                phi[c] = if UNSIGNED_MASK[c] { z36[c] } else { (side as f32) * z36[c] };
                            }
                            phi[36] = (side * u) as f32;
                            phi[37] = (p_dir - p_opp) as f32;
                            phi[38] = p_opp as f32;
                            phi[39] = (up / vn).clamp(-6.0, 8.0) as f32;
                            phi[40] = ((pk - up) / vn).clamp(0.0, 6.0) as f32;
                            phi[41] = (pk / vn).clamp(0.0, 8.0) as f32;
                            phi[42] = (1.0 + hold_s / 60.0).ln().clamp(0.0, 4.0) as f32;
                            phi[43] = (vn / 15.0).ln().clamp(-2.0, 2.0) as f32;
                            let (pm, _) = enet.predict(&phi);
                            if pm >= ecal.maker_thresh { want_exit = true; }
                        }
                    }
                }
            }
            if self.taker_only && want_exit { urgent_taker = true; }
            if want_exit {
                let need_rep = match &self.pending {
                    None => true,
                    Some(ord) => urgent_taker && !ord.is_taker,
                };
                if need_rep {
                    self.pending = Some(PendingOrder {
                        is_entry: false,
                        is_taker: urgent_taker,
                        is_buy: side < 0.0,
                        qty,
                        arrive_ts_ms: ts_ms + self.latency_ms,
                        placed: false,
                        limit_tick: 0,
                        limit_px: 0.0,
                        queue_ahead: 0.0,
                        signal_mid: mid,
                        start_ts_ms: ts_ms,
                        last_repeg_ms: ts_ms,
                    });
                }
            }
            return;
        }

        if self.pending.is_some() || ts_ms < self.cooldown_until_ms { return; }
        let scaled = (u * vn * cal.pred_bps_mult).abs().min(120.0);
        let vol_burst = z36[32] as f64;
        let side = if vol_burst >= 0.0 && u >= cal.u_thresh && scaled >= cal.bps_hurdle && pl >= cal.prob_floor && (pl - ps) >= cal.prob_edge {
            1.0
        } else if vol_burst >= 0.0 && u <= -cal.u_thresh && scaled >= cal.bps_hurdle && ps >= cal.prob_floor && (ps - pl) >= cal.prob_edge {
            -1.0
        } else {
            0.0
        };
        if side != 0.0 {
            self.pending = Some(PendingOrder {
                is_entry: true,
                is_taker: self.taker_only,
                is_buy: side > 0.0,
                qty: self.clip_usd / mid.max(1e-9),
                arrive_ts_ms: ts_ms + self.latency_ms,
                placed: false,
                limit_tick: 0,
                limit_px: 0.0,
                queue_ahead: 0.0,
                signal_mid: mid,
                start_ts_ms: ts_ms,
                last_repeg_ms: ts_ms,
            });
        }
    }

    fn force_eod_close(&mut self, ts_ms: u64, bids: &BTreeMap<i64, f64>, asks: &BTreeMap<i64, f64>, tick: f64) {
        self.pending = None;
        if let Some(p) = self.pos.clone() {
            let is_buy = p.side < 0.0;
            let vwap = walk_taker_vwap(is_buy, p.qty, bids, asks, tick);
            let ord = PendingOrder {
                is_entry: false, is_taker: true, is_buy, qty: p.qty,
                arrive_ts_ms: ts_ms, placed: true, limit_tick: 0, limit_px: vwap,
                queue_ahead: 0.0, signal_mid: vwap, start_ts_ms: ts_ms, last_repeg_ms: ts_ms,
            };
            self.complete_fill(&ord, vwap, ts_ms);
        }
    }

    fn into_outcome(self, day: &str, symbol: &str) -> SimOutcome {
        SimOutcome {
            day: day.to_string(),
            symbol: symbol.to_string(),
            latency_ms: self.latency_ms,
            is_taker_only: self.taker_only,
            net_pnl_usd: self.net_pnl_usd,
            gross_pnl_usd: self.gross_pnl_usd,
            total_volume_usd: self.total_volume_usd,
            trades: self.trades,
            wins: self.wins,
            maker_fills: self.maker_fills,
            taker_fills: self.taker_fills,
            missed_entries: self.missed_entries,
            hold_sum_secs: self.hold_sum_secs,
        }
    }
}

/// Evaluates 12ms, 25ms, 50ms MakerChase AND 12ms 100%-Taker in ONE single tick pass!
#[allow(clippy::too_many_arguments)]
fn simulate_partition_all_latencies(
    data_dir: &Path,
    oi_dir: &Path,
    sym: &str,
    day: &str,
    model: &EnsembleEntryModel,
    cal: &CalCfg,
    exit_net: Option<&ExitNet44>,
    exit_cal: Option<&ExitCalCfg>,
    spec: &ExperimentSpec,
    lead_md_delay_ms: u64,
) -> Result<Vec<SimOutcome>, String> {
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
    let mut archive = ZipArchive::new(zf).map_err(|e| format!("zip: {e}"))?;
    let entry = archive.by_index(0).map_err(|e| format!("entry: {e}"))?;
    let mut rdr = BufReader::with_capacity(512 * 1024, entry);

    let mut bids: BTreeMap<i64, f64> = BTreeMap::new();
    let mut asks: BTreeMap<i64, f64> = BTreeMap::new();
    let mut b_buf = Vec::with_capacity(256);
    let mut a_buf = Vec::with_capacity(256);
    let mut fstate = Factor36State::new(tick, lead_beta, &oi_file);

    let ex_mode = ExitMode::from_str(&spec.exit_mode);
    let mut arms = vec![
        SimArm::new(ex_mode, false, 12, spec.clip_usd, spec.maker_fee_bps, spec.taker_fee_bps),
        SimArm::new(ex_mode, false, 25, spec.clip_usd, spec.maker_fee_bps, spec.taker_fee_bps),
        SimArm::new(ex_mode, false, 50, spec.clip_usd, spec.maker_fee_bps, spec.taker_fee_bps),
        SimArm::new(ex_mode, true, 12, spec.clip_usd, spec.maker_fee_bps, spec.taker_fee_bps),
    ];

    let mut tr_idx = 0usize;
    let mut ld_idx = 0usize;
    let mut last_ts_ms = 0u64;
    let mut seq_ring = [[0.0f32; NUM_F]; SEQ_LEN];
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
            for arm in &mut arms { arm.on_trade(tr, tick); }
            fstate.on_trade(tr);
        }
        let ld_cut = ts_ms.saturating_sub(lead_md_delay_ms);
        while ld_idx < lead_trades.len() && lead_trades[ld_idx].ts_ms <= ld_cut {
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

        for arm in &mut arms {
            arm.on_book(ts_ms, bt, bq, at, aq, &bids, &asks, tick);
        }
        if let Some(fr) = fstate.on_book(ts_ms, bt, bq, at, aq, &bids, &asks) {
            if seq_count < SEQ_LEN {
                seq_ring[seq_count] = fr.z;
                seq_count += 1;
            } else {
                seq_ring.copy_within(1..SEQ_LEN, 0);
                seq_ring[SEQ_LEN - 1] = fr.z;
            }
            if fr.rel_sec >= 900 && seq_count == SEQ_LEN {
                let (u, pl, ps) = model.forward(&seq_ring);
                for arm in &mut arms {
                    arm.on_signal(ts_ms, fr.mid, fr.vol_1m, &fr.z, u, pl, ps, cal, exit_net, exit_cal);
                }
            }
        }
    }
    for arm in &mut arms { arm.force_eod_close(last_ts_ms, &bids, &asks, tick); }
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
                eprintln!("[GATE SKIP MISSING] {}", ob.display());
            }
        }
    }

    let outcomes: Vec<SimOutcome> = tasks
        .par_iter()
        .flat_map(|(s, d)| {
            simulate_partition_all_latencies(
                &cli.data_dir,
                &cli.oi_dir,
                s,
                d,
                &model,
                &bundle.cal,
                exit_net.as_ref(),
                bundle.exit_cal.as_ref(),
                &spec,
                cli.lead_md_delay_ms,
            )
            .unwrap_or_else(|e| {
                eprintln!("[GATE ERR] {s} {d}: {e}");
                Vec::new()
            })
        })
        .collect();

    let agg = |lat: u64, taker_only: bool| -> (f64, f64, f64, u64, u64, u64, u64, f64) {
        let mut net = 0.0; let mut grs = 0.0; let mut vol = 0.0;
        let mut tr = 0; let mut w = 0; let mut mkr = 0; let mut tkr = 0; let mut hs = 0.0;
        for o in outcomes.iter().filter(|o| o.latency_ms == lat && o.is_taker_only == taker_only) {
            net += o.net_pnl_usd; grs += o.gross_pnl_usd; vol += o.total_volume_usd;
            tr += o.trades; w += o.wins; mkr += o.maker_fills; tkr += o.taker_fills; hs += o.hold_sum_secs;
        }
        (net, grs, vol, tr, w, mkr, tkr, hs)
    };

    let (n12, _g12, v12, tr12, w12, m12, t12, h12) = agg(12, false);
    let (n25, _, _, _, _, _, _, _) = agg(25, false);
    let (n50, _, _, _, _, _, _, _) = agg(50, false);
    let (ntkr, gtkr, vtkr, _, _, _, _, _) = agg(12, true);

    let mut per_sym: HashMap<String, f64> = HashMap::new();
    let mut per_day: HashMap<String, f64> = HashMap::new();
    for o in outcomes.iter().filter(|o| o.latency_ms == 12 && !o.is_taker_only) {
        *per_sym.entry(o.symbol.clone()).or_insert(0.0) += o.net_pnl_usd;
        *per_day.entry(o.day.clone()).or_insert(0.0) += o.net_pnl_usd;
    }

    let tot_syms = per_sym.len();
    let pos_syms = per_sym.values().filter(|&&v| v > 1e-9).count();
    let best_sym = per_sym.values().cloned().fold(f64::NEG_INFINITY, f64::max).max(0.0);
    let worst_sym = per_sym.values().cloned().fold(f64::INFINITY, f64::min);
    let worst_sym = if worst_sym.is_finite() { worst_sym } else { 0.0 };
    let ex_best = n12 - best_sym;

    let n_days = per_day.len();
    let pos_days = per_day.values().filter(|&&v| v > 1e-9).count();

    let net_bps_12 = if v12 > 0.0 { n12 / v12 * 10_000.0 } else { 0.0 };
    let tkr_gross_bps = if vtkr > 0.0 { gtkr / vtkr * 10_000.0 } else { 0.0 };
    let tkr_net_bps = if vtkr > 0.0 { ntkr / vtkr * 10_000.0 } else { 0.0 };

    let verdict = evaluate_seven_gates(
        &spec.gate,
        n_days,
        pos_days,
        n12,
        n50,
        pos_syms,
        tot_syms,
        ex_best,
        tkr_gross_bps,
        tkr_net_bps,
        worst_sym,
    );

    let entry = LedgerEntry {
        timestamp_utc: Utc::now().to_rfc3339(),
        experiment_id: spec.experiment_id.clone(),
        track: spec.track.clone(),
        model_name: bundle.name.clone(),
        model_sha256,
        arch: bundle.arch.clone(),
        ensemble_size: model.members.len(),
        holdout_days: spec.holdout_days.clone(),
        primary_arm: spec.exit_mode.clone(),
        net_pnl_12ms_usd: (n12 * 1000.0).round() / 1000.0,
        net_bps_12ms: (net_bps_12 * 100.0).round() / 100.0,
        net_pnl_25ms_usd: (n25 * 1000.0).round() / 1000.0,
        net_pnl_50ms_usd: (n50 * 1000.0).round() / 1000.0,
        taker_only_net_usd: (ntkr * 1000.0).round() / 1000.0,
        taker_only_gross_bps: (tkr_gross_bps * 100.0).round() / 100.0,
        trades_12ms: tr12,
        win_rate_pct: if tr12 > 0 { (w12 as f64 / tr12 as f64 * 1000.0).round() / 10.0 } else { 0.0 },
        maker_ratio_pct: if m12 + t12 > 0 { (m12 as f64 / (m12 + t12) as f64 * 1000.0).round() / 10.0 } else { 0.0 },
        avg_hold_secs: if tr12 > 0 { (h12 / tr12 as f64).round() } else { 0.0 },
        pos_symbols: format!("{pos_syms}/{tot_syms}"),
        pos_days: format!("{pos_days}/{n_days}"),
        worst_symbol_usd: (worst_sym * 1000.0).round() / 1000.0,
        ex_best_symbol_usd: (ex_best * 1000.0).round() / 1000.0,
        verdict: verdict.clone(),
    };

    if let Some(parent) = cli.ledger.parent() { fs::create_dir_all(parent)?; }
    let mut lf = OpenOptions::new().create(true).append(true).open(&cli.ledger)?;
    writeln!(lf, "{}", serde_json::to_string(&entry)?)?;

    let mut report = String::new();
    report.push_str(&format!("\n=== MONDAY LITE v3 AUTOMATED GATE VERDICT: [{}] ({}/{}) ===\n", verdict.decision, verdict.passed_count, verdict.total_gates));
    report.push_str(&format!("Experiment: {} | Track: {} | Model: {} ({}x ensemble, {})\n", entry.experiment_id, entry.track, entry.model_name, entry.ensemble_size, entry.arch));
    report.push_str(&format!("12ms Net: ${:+.3} ({:+.2} bps) | 25ms: ${:+.3} | 50ms: ${:+.3} | 100% Taker: ${:+.3} (gross {:+.2} bps)\n", entry.net_pnl_12ms_usd, entry.net_bps_12ms, entry.net_pnl_25ms_usd, entry.net_pnl_50ms_usd, entry.taker_only_net_usd, entry.taker_only_gross_bps));
    report.push_str(&format!("Trades: {} | WR: {:.1}% | Maker: {:.1}% | Hold: {:.0}s | PosSyms: {} | PosDays: {}\n\n", entry.trades_12ms, entry.win_rate_pct, entry.maker_ratio_pct, entry.avg_hold_secs, entry.pos_symbols, entry.pos_days));
    for c in &verdict.checks {
        report.push_str(&format!("  [{}] Gate {}: {:<36} | obs=({}) | req=({})\n", if c.passed { "PASS" } else { "FAIL" }, c.id, c.name, c.observed, c.threshold));
    }
    report.push_str("\nPer-Day Net PnL (12ms):\n");
    let mut dkeys: Vec<&String> = per_day.keys().collect();
    dkeys.sort();
    for dk in dkeys {
        report.push_str(&format!("  {dk}: ${:+.3}\n", per_day[dk]));
    }
    report.push_str("\nPer-Symbol Net PnL (12ms):\n");
    let mut skeys: Vec<&String> = per_sym.keys().collect();
    skeys.sort();
    for sk in skeys {
        report.push_str(&format!("  {:<12}: ${:+.3}\n", sk, per_sym[sk]));
    }

    println!("{report}");
    if let Some(ro) = &cli.report_out {
        fs::write(ro, &report)?;
    }
    Ok(())
}
