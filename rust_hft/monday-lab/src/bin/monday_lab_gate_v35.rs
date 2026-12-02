//! Monday Lite v3.5 Live-Collector 46-Factor Tick-by-Tick L2 Queue Gate (`monday_lab_gate_v35`).
//!
//! Replays frozen 46F (or 36F) `ModelBundle`s over unseen raw 7-stream live collector
//! `.ndjson.gz` days (`bybit_ob200`, `bybit_trades`, `bybit_tickers_oi`, `bybit_liquidations`,
//! `binance_bookticker`, `binance_aggtrade`, `binance_liquidations`) using:
//!   - Shared `monday_lab::v35` causal 7-way K-way merge & aligned liquidation signs
//!   - Shared `monday_lab::sim` tick-by-tick L2 queue fill simulator (`12ms / 25ms / 50ms + 100% Taker`)
//!   - Automated 7-Gate `PROMOTE / REJECT` verdict + immutable SHA-256 `ledger.jsonl` entry.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use clap::Parser;
use monday_lab::sim::*;
use monday_lab::v35::*;
use monday_lab::*;
use rayon::prelude::*;
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Parser, Debug)]
struct Cli {
    #[arg(long)]
    spec: PathBuf,
    #[arg(long)]
    model_bundle: PathBuf,
    /// Root directory containing YYYY-MM-DD folders of 7-stream `.ndjson.gz` files.
    #[arg(long)]
    raw_dir: PathBuf,
    /// Optional comma-separated YYYY-MM-DD holdout dates (defaults to `spec.holdout_days`).
    #[arg(long, default_value = "")]
    holdout_dates: String,
    /// Optional hour-bucket slice `START:END` (0-based, end-exclusive) over sorted discovered hours.
    #[arg(long, default_value = "")]
    bucket_slice: String,
    /// Skip the most recent N hours of the final day (e.g. 1 if reading a live directory).
    #[arg(long, default_value_t = 0)]
    skip_latest_hours: usize,
    #[arg(long)]
    ledger: PathBuf,
    #[arg(long)]
    report_out: Option<PathBuf>,
    /// Warmup seconds before emitting live signals (default 600s = 10 min).
    #[arg(long, default_value_t = 600)]
    warmup_secs: u64,
}

struct LiveSymSim {
    tick: f64,
    inv_tick: f64,
    bids: BTreeMap<i64, f64>,
    asks: BTreeMap<i64, f64>,
    f36: Factor36State,
    extra: LiveExtraState,
    arms: Vec<SimArm>,
    seq_ring: [[f32; NUM_F46]; SEQ_LEN],
    seq_count: usize,
    last_ts_ms: u64,
}

impl LiveSymSim {
    fn new(sym: &str, empty_oi: &OiBasisFile, spec: &ExperimentSpec) -> Self {
        let tick = default_tick_for_symbol(sym);
        let (_, lead_beta) = default_lead(sym);
        let ex_mode = ExitMode::parse(&spec.exit_mode);
        let arms = vec![
            SimArm::new(ex_mode, false, 12, spec.clip_usd, spec.maker_fee_bps, spec.taker_fee_bps),
            SimArm::new(ex_mode, false, 25, spec.clip_usd, spec.maker_fee_bps, spec.taker_fee_bps),
            SimArm::new(ex_mode, false, 50, spec.clip_usd, spec.maker_fee_bps, spec.taker_fee_bps),
            SimArm::new(ex_mode, true, 12, spec.clip_usd, spec.maker_fee_bps, spec.taker_fee_bps),
        ];
        Self {
            tick,
            inv_tick: 1.0 / tick,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            f36: Factor36State::new(tick, lead_beta, empty_oi),
            extra: LiveExtraState::new(),
            arms,
            seq_ring: [[0.0f32; NUM_F46]; SEQ_LEN],
            seq_count: 0,
            last_ts_ms: 0,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn simulate_live_day(
    raw_dir: &Path,
    day: &str,
    hours: &[String],
    syms: &[String],
    model: &EnsembleEntryModel,
    cal: &CalCfg,
    exit_net: Option<&ExitNet44>,
    exit_cal: Option<&ExitCalCfg>,
    spec: &ExperimentSpec,
    warmup_secs: u64,
) -> Vec<SimOutcome> {
    let empty_oi = OiBasisFile {
        oi_5m: Vec::new(),
        premium_1m_bps: Vec::new(),
        funding_bps: Vec::new(),
    };
    let mut sims: HashMap<String, LiveSymSim> = HashMap::new();
    for s in syms {
        sims.insert(s.clone(), LiveSymSim::new(s, &empty_oi, spec));
    }

    let mut b_buf = Vec::with_capacity(256);
    let mut a_buf = Vec::with_capacity(256);

    for hh in hours {
        let mut msgs = 0u64;
        for (kind, recv_ms, line) in HourMergeIter::open(raw_dir, day, hh) {
            msgs += 1;
            match kind {
                StreamKind::BybitOb => {
                    let Some(sym) = extract_topic_symbol(&line, "\"topic\":\"orderbook.200.") else {
                        continue;
                    };
                    let Some(sim) = sims.get_mut(sym) else {
                        continue;
                    };
                    sim.last_ts_ms = recv_ms;
                    let is_snap = line.contains("\"type\":\"snapshot\"");
                    parse_levels_fast(&line, "\"b\":[", sim.inv_tick, &mut b_buf);
                    parse_levels_fast(&line, "\"a\":[", sim.inv_tick, &mut a_buf);
                    if is_snap {
                        sim.bids.clear();
                        sim.asks.clear();
                    }
                    for &(pt, q) in &b_buf {
                        if q <= 0.0 {
                            sim.bids.remove(&pt);
                        } else {
                            sim.bids.insert(pt, q);
                        }
                    }
                    for &(pt, q) in &a_buf {
                        if q <= 0.0 {
                            sim.asks.remove(&pt);
                        } else {
                            sim.asks.insert(pt, q);
                        }
                    }
                    if sim.bids.is_empty() || sim.asks.is_empty() {
                        continue;
                    }
                    let (&bt, &bq) = sim.bids.iter().next_back().unwrap();
                    let (&at, &aq) = sim.asks.iter().next().unwrap();
                    if bt >= at {
                        continue;
                    }
                    for arm in &mut sim.arms {
                        arm.on_book(recv_ms, bt, bq, at, aq, &sim.bids, &sim.asks, sim.tick);
                    }
                    if let Some(fr) =
                        sim.f36.on_book(recv_ms, bt, bq, at, aq, &sim.bids, &sim.asks)
                    {
                        let depth_usd = top20_depth_usd(&sim.bids, &sim.asks, sim.tick);
                        let z10 = sim.extra.snapshot_10f(recv_ms, fr.mid, depth_usd);
                        let mut z46 = [0.0f32; NUM_F46];
                        z46[..NUM_F].copy_from_slice(&fr.z);
                        z46[NUM_F..].copy_from_slice(&z10);
                        if sim.seq_count < SEQ_LEN {
                            sim.seq_ring[sim.seq_count] = z46;
                            sim.seq_count += 1;
                        } else {
                            sim.seq_ring.copy_within(1..SEQ_LEN, 0);
                            sim.seq_ring[SEQ_LEN - 1] = z46;
                        }
                        if fr.rel_sec >= warmup_secs && sim.seq_count == SEQ_LEN {
                            let (u, pl, ps) = model.forward46(&sim.seq_ring);
                            for arm in &mut sim.arms {
                                arm.on_signal(
                                    recv_ms,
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
                StreamKind::BybitTrades => {
                    let Some(sym) = extract_topic_symbol(&line, "\"topic\":\"publicTrade.") else {
                        continue;
                    };
                    let is_btc = sym == "BTCUSDT";
                    if !is_btc && !sims.contains_key(sym) {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let Some(arr) = v.pointer("/d/data").and_then(|x| x.as_array()) else {
                        continue;
                    };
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
                        if let Some(sim) = sims.get_mut(sym) {
                            for arm in &mut sim.arms {
                                arm.on_trade(&ev, sim.tick);
                            }
                            sim.f36.on_trade(&ev);
                            sim.extra.on_bybit_trade_usd(recv_ms, px * qty);
                        }
                        if is_btc {
                            for (k, sim) in sims.iter_mut() {
                                if k != "BTCUSDT" {
                                    sim.f36.on_lead_trade(&ev);
                                }
                            }
                        }
                    }
                }
                StreamKind::BybitTickers => {
                    let Some(sym) = extract_topic_symbol(&line, "\"topic\":\"tickers.") else {
                        continue;
                    };
                    let Some(sim) = sims.get_mut(sym) else {
                        continue;
                    };
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let Some(d) = v.pointer("/d/data") else {
                        continue;
                    };
                    sim.extra.on_ticker_oi(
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
                    if !is_btc && !sims.contains_key(sym) {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let Some(arr) = v.pointer("/d/data").and_then(|x| x.as_array()) else {
                        continue;
                    };
                    for t in arr {
                        let px = json_f64(t, "p").unwrap_or(0.0);
                        let qty = json_f64(t, "v").unwrap_or(0.0);
                        if px <= 0.0 || qty <= 0.0 {
                            continue;
                        }
                        let sign = bybit_liq_impact_sign(t.get("S").and_then(|x| x.as_str()));
                        let signed_usd = sign * px * qty;
                        if let Some(sim) = sims.get_mut(sym) {
                            sim.extra.on_bybit_liq(recv_ms, signed_usd);
                        }
                        if is_btc {
                            for (k, sim) in sims.iter_mut() {
                                if k != "BTCUSDT" {
                                    sim.extra.on_bybit_liq(recv_ms, 0.25 * signed_usd);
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
                    let Some(sim) = sims.get_mut(sym) else {
                        continue;
                    };
                    sim.extra.on_binance_bbo(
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
                    let Some(sim) = sims.get_mut(sym) else {
                        continue;
                    };
                    let px = json_f64(d, "p").unwrap_or(0.0);
                    let qty = json_f64(d, "q").unwrap_or(0.0);
                    let buyer_is_maker = d.get("m").and_then(|x| x.as_bool()).unwrap_or(false);
                    let usd = px * qty;
                    let signed = if buyer_is_maker { -usd } else { usd };
                    sim.extra.on_binance_aggtrade(recv_ms, signed, usd);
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
                    if !is_btc && !sims.contains_key(sym) {
                        continue;
                    }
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
                    if let Some(sim) = sims.get_mut(sym) {
                        sim.extra.on_binance_liq(recv_ms, signed_usd);
                    }
                    if is_btc {
                        for (k, sim) in sims.iter_mut() {
                            if k != "BTCUSDT" {
                                sim.extra.on_binance_liq(recv_ms, 0.25 * signed_usd);
                            }
                        }
                    }
                }
            }
        }
        eprintln!("[GATE v3.5] Replayed {day} {hh}:00 UTC | merged_msgs={msgs}");
    }

    let mut out = Vec::new();
    for (sym, mut sim) in sims {
        if !sim.bids.is_empty() && !sim.asks.is_empty() {
            for arm in &mut sim.arms {
                arm.force_eod_close(sim.last_ts_ms, &sim.bids, &sim.asks, sim.tick);
            }
        }
        for arm in sim.arms {
            out.push(arm.into_outcome(day, &sym));
        }
    }
    out
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let spec: ExperimentSpec = toml::from_str(&fs::read_to_string(&cli.spec)?)?;
    let bundle_bytes = fs::read(&cli.model_bundle)?;
    let model_sha256 = format!("{:x}", Sha256::digest(&bundle_bytes));
    let bundle: ModelBundle = serde_json::from_slice(&bundle_bytes)?;
    let model = EnsembleEntryModel::from_bundle(&bundle);
    let exit_net = bundle.exit_weights.as_ref().map(ExitNet44::from_map);

    let date_filter: Vec<String> = if !cli.holdout_dates.trim().is_empty() {
        cli.holdout_dates
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else if !cli.bucket_slice.trim().is_empty() {
        Vec::new() // Auto-discover all dates when slicing globally by hour bucket!
    } else {
        spec.holdout_days.clone()
    };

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

    let mut by_day: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (d, hh) in buckets {
        by_day.entry(d).or_default().push(hh);
    }
    let day_tasks: Vec<(String, Vec<String>)> = by_day.into_iter().collect();
    let holdout_labels: Vec<String> = day_tasks.iter().map(|(d, _)| d.clone()).collect();
    eprintln!(
        "[GATE v3.5] Running {} unseen live holdout day(s): {:?}",
        day_tasks.len(),
        holdout_labels
    );

    let outcomes: Vec<SimOutcome> = day_tasks
        .par_iter()
        .flat_map(|(day, hours)| {
            simulate_live_day(
                &cli.raw_dir,
                day,
                hours,
                &spec.symbols,
                &model,
                &bundle.cal,
                exit_net.as_ref(),
                bundle.exit_cal.as_ref(),
                &spec,
                cli.warmup_secs,
            )
        })
        .collect();

    finalize_and_emit_verdict(
        &outcomes,
        &spec,
        &bundle,
        model_sha256,
        model.members.len(),
        holdout_labels,
        &cli.ledger,
        cli.report_out.as_deref(),
        "v3.5 (46F Live Stream)",
    )?;
    Ok(())
}
