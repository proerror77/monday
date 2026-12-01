//! Pure-Rust Deterministic Historical Backtester for High-Volume Breakeven / Positive Maker Search:
//! Replays Bybit `ob200` + Bybit `trades.csv.gz` + optional Binance USD-M `aggTrades` in strict
//! chronological order with explicit wire propagation delays (`lead_md_delay_ms` + `latency_ms`).

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use clap::Parser;
use serde::Serialize;
use serde_json::{json, Value};
use strategy_lob_flow_grid::{
    AbsorptionRangeConfig, AbsorptionRangeEngine, AbsorptionRangeSummary, DirectPredConfig,
    DirectPredSummary, DualHorizonDirectEngine, L2DepthUpdate, TargetPublicTrade,
};

#[derive(Parser, Debug)]
#[command(about = "Historical 200-level L2 + Tick-Trade + Cross-Venue Lead Backtester")]
struct Cli {
    #[arg(long)]
    data_dir: PathBuf,
    #[arg(long, default_value = "SOLUSDT,XRPUSDT,DOGEUSDT,1000PEPEUSDT")]
    symbols: String,
    #[arg(long, default_value = "2026-11-29")]
    days: String,
    #[arg(long, default_value = "dev_search")]
    split_role: String,
    #[arg(long, default_value_t = 2.0)]
    maker_fee_bps: f64,
    #[arg(long, default_value_t = 5.5)]
    taker_fee_bps: f64,
    #[arg(long, default_value_t = 12)]
    latency_ms: u64,
    #[arg(long, default_value_t = 8)]
    lead_md_delay_ms: u64,
    #[arg(long)]
    out: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
struct Spec {
    symbol: String,
    tick_size: f64,
    qty_step: f64,
    min_order_qty: f64,
    min_notional_usd: f64,
}

#[derive(Debug, Clone, Copy)]
struct LeadTrade {
    recv_ts_ms: u64,
    price: f64,
    qty: f64,
    is_buyer_maker: bool,
}

#[derive(Debug, Serialize)]
struct PartitionBacktestResult {
    symbol: String,
    day: String,
    split_role: String,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
    spec: Spec,
    ob_events: u64,
    trade_events: u64,
    lead_events: u64,
    elapsed_secs: f64,
    arms: Vec<AbsorptionRangeSummary>,
    prev_direct_pred_baseline: DirectPredSummary,
}

fn load_spec(data_dir: &Path, sym: &str) -> Result<Spec, String> {
    let p = data_dir.join(format!("{sym}_instrument.json"));
    let txt = fs::read_to_string(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
    let v: Value = serde_json::from_str(&txt).map_err(|e| e.to_string())?;
    let item = v
        .pointer("/result/list/0")
        .ok_or_else(|| format!("missing /result/list/0 in {}", p.display()))?;
    let pf = |ptr: &str| -> Result<f64, String> {
        let x = item
            .pointer(ptr)
            .ok_or_else(|| format!("{sym}: missing {ptr}"))?;
        match x {
            Value::String(s) => s.trim().parse::<f64>().map_err(|e| e.to_string()),
            Value::Number(n) => n.as_f64().ok_or_else(|| format!("{sym}: bad num {ptr}")),
            _ => Err(format!("{sym}: unexpected json type at {ptr}")),
        }
    };
    Ok(Spec {
        symbol: sym.to_string(),
        tick_size: pf("/priceFilter/tickSize")?,
        qty_step: pf("/lotSizeFilter/qtyStep")?,
        min_order_qty: pf("/lotSizeFilter/minOrderQty")?,
        min_notional_usd: pf("/lotSizeFilter/minNotionalValue").unwrap_or(5.0),
    })
}

fn parse_ob200_line(
    line: &str,
    inv_tick: f64,
    tick_bids: &mut Vec<(i64, f64)>,
    tick_asks: &mut Vec<(i64, f64)>,
    f64_bids: &mut Vec<(f64, f64)>,
    f64_asks: &mut Vec<(f64, f64)>,
) -> Option<(u64, bool)> {
    tick_bids.clear();
    tick_asks.clear();
    f64_bids.clear();
    f64_asks.clear();

    let is_snapshot = if line.contains("\"type\":\"snapshot\"") {
        true
    } else if line.contains("\"type\":\"delta\"") {
        false
    } else {
        return None;
    };

    let cts = extract_u64_after(line, "\"cts\":").unwrap_or(0);
    let ts_ms = if cts > 0 {
        cts
    } else {
        extract_u64_after(line, "\"ts\":")?
    };

    if let Some(b_pos) = line.find("\"b\":[") {
        parse_pq_array(&line[b_pos + 5..], inv_tick, tick_bids, f64_bids);
    }
    if let Some(a_pos) = line.find("\"a\":[") {
        parse_pq_array(&line[a_pos + 5..], inv_tick, tick_asks, f64_asks);
    }
    Some((ts_ms, is_snapshot))
}

#[inline]
fn extract_u64_after(hay: &str, needle: &str) -> Option<u64> {
    let idx = if needle == "\"cts\":" {
        hay.rfind(needle)?
    } else {
        hay.find(needle)?
    };
    let bytes = hay[idx + needle.len()..].as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    let mut val = 0u64;
    let mut digits = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        val = val.saturating_mul(10).saturating_add((bytes[i] - b'0') as u64);
        i += 1;
        digits += 1;
    }
    if digits > 0 {
        Some(val)
    } else {
        None
    }
}

#[inline]
fn parse_pq_array(
    s: &str,
    inv_tick: f64,
    out_ticks: &mut Vec<(i64, f64)>,
    out_f64: &mut Vec<(f64, f64)>,
) {
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        if bytes[i] == b']' {
            break;
        }
        if bytes[i] == b'[' {
            i += 1;
            while i < n && bytes[i] != b'"' {
                i += 1;
            }
            i += 1;
            let p_start = i;
            while i < n && bytes[i] != b'"' {
                i += 1;
            }
            let p_str = &s[p_start..i];
            i += 1;
            while i < n && bytes[i] != b'"' {
                i += 1;
            }
            i += 1;
            let q_start = i;
            while i < n && bytes[i] != b'"' {
                i += 1;
            }
            let q_str = &s[q_start..i];
            i += 1;
            while i < n && bytes[i] != b']' {
                i += 1;
            }
            if i < n && bytes[i] == b']' {
                i += 1;
            }
            if let (Ok(p), Ok(q)) = (p_str.parse::<f64>(), q_str.parse::<f64>()) {
                let pt = (p * inv_tick).round() as i64;
                if pt > 0 && q.is_finite() {
                    out_ticks.push((pt, q));
                    out_f64.push((p, q));
                }
            }
            while i < n && (bytes[i] == b',' || bytes[i] == b' ') {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
}

#[inline]
fn parse_trade_csv_line(line: &str) -> Option<TargetPublicTrade> {
    if line.is_empty() || line.starts_with("timestamp") {
        return None;
    }
    let mut it = line.split(',');
    let ts_sec: f64 = it.next()?.parse().ok()?;
    let _sym = it.next()?;
    let side_str = it.next()?;
    let qty: f64 = it.next()?.parse().ok()?;
    let price: f64 = it.next()?.parse().ok()?;
    if !(ts_sec.is_finite() && price > 0.0 && qty > 0.0) {
        return None;
    }
    let ts_ms = (ts_sec * 1_000.0).round() as u64;
    let is_buyer_maker = side_str == "Sell";
    Some(TargetPublicTrade {
        ts_ms,
        price,
        qty,
        is_buyer_maker,
    })
}

/// Parse one CSV line from Binance USD-M `aggTrades`:
/// `agg_trade_id,price,quantity,first_trade_id,last_trade_id,transact_time,is_buyer_maker`
#[inline]
fn parse_binance_agg_line(line: &str, md_delay_ms: u64) -> Option<LeadTrade> {
    if line.is_empty() || line.starts_with("agg_trade") {
        return None;
    }
    let mut it = line.split(',');
    let _id = it.next()?;
    let price: f64 = it.next()?.parse().ok()?;
    let qty: f64 = it.next()?.parse().ok()?;
    let _f_id = it.next()?;
    let _l_id = it.next()?;
    let tx_ms: u64 = it.next()?.parse().ok()?;
    let bm_str = it.next()?.trim();
    if !(price.is_finite() && price > 0.0 && qty.is_finite() && qty > 0.0) {
        return None;
    }
    let is_buyer_maker = bm_str.eq_ignore_ascii_case("true");
    Some(LeadTrade {
        recv_ts_ms: tx_ms.saturating_add(md_delay_ms),
        price,
        qty,
        is_buyer_maker,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeadSourceKind {
    BinanceAgg,
    BybitTrades,
}

fn default_lead_for_symbol(sym: &str) -> (&str, f64) {
    match sym {
        "SOXLUSDT" => ("NVDAUSDT", 2.2),
        "SOXSUSDT" => ("SOXLUSDT", -1.0),
        "SNXXUSDT" => ("NVDAUSDT", 1.8),
        "NVDAUSDT" => ("SOXLUSDT", 0.40),
        "MSTRUSDT" => ("BTCUSDT", 1.5),
        "KORUUSDT" => ("BTCUSDT", 0.8),
        _ => (sym, 1.0),
    }
}

fn run_single_partition(
    data_dir: &Path,
    spec: &Spec,
    day: &str,
    split_role: &str,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
    latency_ms: u64,
    lead_md_delay_ms: u64,
) -> Result<PartitionBacktestResult, String> {
    let t0 = Instant::now();
    let sym = &spec.symbol;
    let ob_path = data_dir.join(format!("{sym}_{day}_ob200.zip"));
    let tr_path = data_dir.join(format!("{sym}_{day}_trades.csv.gz"));
    let binance_lead_path = data_dir.join(format!("{sym}_{day}_binance_agg.zip"));
    let (cross_sym, default_beta) = default_lead_for_symbol(sym);
    let bybit_lead_path = data_dir.join(format!("{cross_sym}_{day}_trades.csv.gz"));

    if !ob_path.exists() || !tr_path.exists() {
        return Err(format!(
            "missing archive for {sym} {day}: {} / {}",
            ob_path.display(),
            tr_path.display()
        ));
    }

    let mut ob_child = Command::new("unzip")
        .arg("-p")
        .arg(&ob_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn unzip {}: {e}", ob_path.display()))?;
    let mut tr_child = Command::new("gzip")
        .arg("-dc")
        .arg(&tr_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn gzip {}: {e}", tr_path.display()))?;

    let (mut lead_child, lead_kind, lead_beta, eff_lead_delay_ms) = if binance_lead_path.exists() {
        (
            Some(
                Command::new("unzip")
                    .arg("-p")
                    .arg(&binance_lead_path)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("spawn unzip {}: {e}", binance_lead_path.display()))?,
            ),
            LeadSourceKind::BinanceAgg,
            1.0,
            lead_md_delay_ms,
        )
    } else if cross_sym != sym && bybit_lead_path.exists() {
        // Same-exchange Bybit publicTrade stream (conservative 2ms internal feed processing delay)
        (
            Some(
                Command::new("gzip")
                    .arg("-dc")
                    .arg(&bybit_lead_path)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("spawn gzip {}: {e}", bybit_lead_path.display()))?,
            ),
            LeadSourceKind::BybitTrades,
            default_beta,
            2,
        )
    } else {
        (None, LeadSourceKind::BinanceAgg, 1.0, lead_md_delay_ms)
    };

    let mut ob_reader = BufReader::with_capacity(256 * 1024, ob_child.stdout.take().unwrap());
    let mut tr_reader = BufReader::with_capacity(256 * 1024, tr_child.stdout.take().unwrap());
    let mut lead_reader = lead_child
        .as_mut()
        .map(|c| BufReader::with_capacity(256 * 1024, c.stdout.take().unwrap()));

    let mk_cfg = |mut c: AbsorptionRangeConfig| {
        c.maker_fee_bps = maker_fee_bps;
        c.taker_fee_bps = taker_fee_bps;
        c.simulated_order_latency_ms = latency_ms;
        c
    };

    let impulse_trig = if maker_fee_bps > 0.0 { 3.6 } else { 3.0 };
    let trend_trig = if maker_fee_bps > 0.0 { 8.0 } else { 6.0 };

    let mut arms = vec![
        AbsorptionRangeEngine::new(mk_cfg(AbsorptionRangeConfig::baseline_l1_bbo_100usd(
            sym,
            spec.tick_size,
            spec.qty_step,
            spec.min_order_qty,
            spec.min_notional_usd,
        ))),
        AbsorptionRangeEngine::new(mk_cfg(
            AbsorptionRangeConfig::tick_flip_queue_scratch_100usd(
                "S1_TickFlip_QueueScratch_24h",
                sym,
                spec.tick_size,
                spec.qty_step,
                spec.min_order_qty,
                spec.min_notional_usd,
                maker_fee_bps,
                false,
            ),
        )),
        AbsorptionRangeEngine::new(mk_cfg(
            AbsorptionRangeConfig::tick_flip_queue_scratch_100usd(
                "S2_TickFlip_QueueScratch_RTH",
                sym,
                spec.tick_size,
                spec.qty_step,
                spec.min_order_qty,
                spec.min_notional_usd,
                maker_fee_bps,
                true,
            ),
        )),
        AbsorptionRangeEngine::new(mk_cfg(
            AbsorptionRangeConfig::detox_box_fast_breakeven_100usd(
                "S3_DeTox_Box_FastBE",
                sym,
                spec.tick_size,
                spec.qty_step,
                spec.min_order_qty,
                spec.min_notional_usd,
                maker_fee_bps,
            ),
        )),
        AbsorptionRangeEngine::new(mk_cfg(
            AbsorptionRangeConfig::one_sided_pullback_fast_breakeven_100usd(
                "S4_OneSided_Pullback_FastBE_24h",
                sym,
                spec.tick_size,
                spec.qty_step,
                spec.min_order_qty,
                spec.min_notional_usd,
                maker_fee_bps,
                trend_trig,
                false,
                false,
                lead_beta,
            ),
        )),
        AbsorptionRangeEngine::new(mk_cfg(
            AbsorptionRangeConfig::one_sided_pullback_fast_breakeven_100usd(
                "S5_OneSided_Pullback_FastBE_RTH",
                sym,
                spec.tick_size,
                spec.qty_step,
                spec.min_order_qty,
                spec.min_notional_usd,
                maker_fee_bps,
                trend_trig,
                true,
                false,
                lead_beta,
            ),
        )),
        AbsorptionRangeEngine::new(mk_cfg(
            AbsorptionRangeConfig::one_sided_pullback_fast_breakeven_100usd(
                "S6_LeadShield_OneSided_FastBE",
                sym,
                spec.tick_size,
                spec.qty_step,
                spec.min_order_qty,
                spec.min_notional_usd,
                maker_fee_bps,
                trend_trig,
                false,
                true,
                lead_beta,
            ),
        )),
        AbsorptionRangeEngine::new(mk_cfg(
            AbsorptionRangeConfig::lead_impulse_join_breakeven_100usd(
                "S7_LeadImpulse_JoinL1_FastBE",
                sym,
                spec.tick_size,
                spec.qty_step,
                spec.min_order_qty,
                spec.min_notional_usd,
                maker_fee_bps,
                lead_beta,
                impulse_trig,
                false,
            ),
        )),
    ];

    let mut dp_cfg = DirectPredConfig::mainstream_crypto_100usd(
        sym,
        spec.tick_size,
        spec.qty_step,
        spec.min_order_qty,
        spec.min_notional_usd,
    );
    dp_cfg.maker_fee_bps = maker_fee_bps;
    dp_cfg.simulated_order_latency_ms = latency_ms;
    let mut prev_direct_pred = DualHorizonDirectEngine::new(dp_cfg);

    let inv_tick = 1.0 / spec.tick_size;
    let mut ob_line = String::with_capacity(16 * 1024);
    let mut tr_line = String::with_capacity(256);
    let mut ld_line = String::with_capacity(256);
    let mut tick_bids = Vec::with_capacity(220);
    let mut tick_asks = Vec::with_capacity(220);
    let mut f64_bids = Vec::with_capacity(64);
    let mut f64_asks = Vec::with_capacity(64);

    let mut next_ob: Option<(u64, bool)> = None;
    let mut next_tr: Option<TargetPublicTrade> = None;
    let mut next_ld: Option<LeadTrade> = None;
    let mut ob_eof = false;
    let mut tr_eof = false;
    let mut ld_eof = lead_reader.is_none();
    let mut ob_events = 0u64;
    let mut trade_events = 0u64;
    let mut lead_events = 0u64;
    let mut last_ts = 0u64;

    loop {
        while next_ob.is_none() && !ob_eof {
            ob_line.clear();
            let n = ob_reader
                .read_line(&mut ob_line)
                .map_err(|e| format!("read ob {sym} {day}: {e}"))?;
            if n == 0 {
                ob_eof = true;
            } else if let Some(parsed) = parse_ob200_line(
                &ob_line,
                inv_tick,
                &mut tick_bids,
                &mut tick_asks,
                &mut f64_bids,
                &mut f64_asks,
            ) {
                next_ob = Some(parsed);
            }
        }
        while next_tr.is_none() && !tr_eof {
            tr_line.clear();
            let n = tr_reader
                .read_line(&mut tr_line)
                .map_err(|e| format!("read tr {sym} {day}: {e}"))?;
            if n == 0 {
                tr_eof = true;
            } else if let Some(tr) = parse_trade_csv_line(tr_line.trim_end()) {
                next_tr = Some(tr);
            }
        }
        while next_ld.is_none() && !ld_eof {
            ld_line.clear();
            let n = lead_reader
                .as_mut()
                .unwrap()
                .read_line(&mut ld_line)
                .map_err(|e| format!("read lead {sym} {day}: {e}"))?;
            if n == 0 {
                ld_eof = true;
            } else {
                let parsed = match lead_kind {
                    LeadSourceKind::BinanceAgg => {
                        parse_binance_agg_line(ld_line.trim_end(), eff_lead_delay_ms)
                    }
                    LeadSourceKind::BybitTrades => {
                        parse_trade_csv_line(ld_line.trim_end()).map(|t| LeadTrade {
                            recv_ts_ms: t.ts_ms.saturating_add(eff_lead_delay_ms),
                            price: t.price,
                            qty: t.qty,
                            is_buyer_maker: t.is_buyer_maker,
                        })
                    }
                };
                if let Some(ld) = parsed {
                    next_ld = Some(ld);
                }
            }
        }

        let t_ob = next_ob.map(|(t, _)| t).unwrap_or(u64::MAX);
        let t_tr = next_tr.map(|t| t.ts_ms).unwrap_or(u64::MAX);
        let t_ld = next_ld.map(|l| l.recv_ts_ms).unwrap_or(u64::MAX);
        let min_t = t_ob.min(t_tr).min(t_ld);
        if min_t == u64::MAX {
            break;
        }

        if t_tr == min_t {
            let tr = next_tr.take().unwrap();
            last_ts = last_ts.max(tr.ts_ms);
            trade_events += 1;
            for arm in &mut arms {
                arm.on_public_trade(tr);
            }
            prev_direct_pred.on_public_trade(tr);
        } else if t_ob == min_t {
            let (ob_ts, is_snap) = next_ob.take().unwrap();
            last_ts = last_ts.max(ob_ts);
            ob_events += 1;
            for arm in &mut arms {
                arm.on_tick_depth_update(ob_ts, is_snap, &tick_bids, &tick_asks);
            }
            let upd = L2DepthUpdate {
                ts_ms: ob_ts,
                is_snapshot: is_snap,
                bids: f64_bids.clone(),
                asks: f64_asks.clone(),
            };
            prev_direct_pred.on_depth_update(&upd);
        } else {
            let ld = next_ld.take().unwrap();
            last_ts = last_ts.max(ld.recv_ts_ms);
            lead_events += 1;
            for arm in &mut arms {
                arm.on_lead_trade(ld.recv_ts_ms, ld.price, ld.qty, ld.is_buyer_maker);
            }
        }
    }

    let _ = ob_child.wait();
    let _ = tr_child.wait();
    if let Some(mut c) = lead_child {
        let _ = c.wait();
    }

    let arm_summaries: Vec<AbsorptionRangeSummary> =
        arms.iter_mut().map(|a| a.summary(last_ts)).collect();
    let dp_summary = prev_direct_pred.summary(last_ts);
    let elapsed_secs = t0.elapsed().as_secs_f64();

    eprintln!(
        "[DONE] {sym} {day} (fee={maker_fee_bps}/{taker_fee_bps}bps, lead_ev={lead_events}, {elapsed_secs:.1}s)\n  L1=${:+.2}({:.0}) | S1_Q24=${:+.2}({:.0}) | S2_QRTH=${:+.2}({:.0}) | S3_BoxBE=${:+.2}({:.0}) | S4_One24=${:+.2}({:.0}) | S5_OneRTH=${:+.2}({:.0}) | S6_Shield=${:+.2}({:.0}) | S7_Imp=${:+.2}({:.0})",
        arm_summaries[0].net_pnl_usd, arm_summaries[0].total_volume_usd,
        arm_summaries[1].net_pnl_usd, arm_summaries[1].total_volume_usd,
        arm_summaries[2].net_pnl_usd, arm_summaries[2].total_volume_usd,
        arm_summaries[3].net_pnl_usd, arm_summaries[3].total_volume_usd,
        arm_summaries[4].net_pnl_usd, arm_summaries[4].total_volume_usd,
        arm_summaries[5].net_pnl_usd, arm_summaries[5].total_volume_usd,
        arm_summaries[6].net_pnl_usd, arm_summaries[6].total_volume_usd,
        arm_summaries[7].net_pnl_usd, arm_summaries[7].total_volume_usd,
    );

    Ok(PartitionBacktestResult {
        symbol: sym.clone(),
        day: day.to_string(),
        split_role: split_role.to_string(),
        maker_fee_bps,
        taker_fee_bps,
        spec: spec.clone(),
        ob_events,
        trade_events,
        lead_events,
        elapsed_secs,
        arms: arm_summaries,
        prev_direct_pred_baseline: dp_summary,
    })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let started = Instant::now();
    let symbols: Vec<String> = cli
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

    let mut specs = Vec::new();
    for s in &symbols {
        specs.push(load_spec(&cli.data_dir, s)?);
    }

    let mut tasks = Vec::new();
    for day in &days {
        for spec in &specs {
            tasks.push((spec.clone(), day.clone(), cli.split_role.clone()));
        }
    }

    let results: Vec<Result<PartitionBacktestResult, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = tasks
            .iter()
            .map(|(spec, day, role)| {
                let data_dir = &cli.data_dir;
                let mf = cli.maker_fee_bps;
                let tf = cli.taker_fee_bps;
                let lat = cli.latency_ms;
                let md_lat = cli.lead_md_delay_ms;
                scope.spawn(move || {
                    run_single_partition(data_dir, spec, day, role, mf, tf, lat, md_lat)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let mut partitions = Vec::new();
    for r in results {
        partitions.push(r?);
    }

    let report = json!({
        "schema_version": "monday.high_volume_breakeven_search.v1",
        "assumptions": {
            "maker_fee_bps": cli.maker_fee_bps,
            "taker_fee_bps_on_hard_stop": cli.taker_fee_bps,
            "simulated_order_latency_ms": cli.latency_ms,
            "simulated_lead_md_delay_ms": cli.lead_md_delay_ms,
            "total_cross_venue_reaction_ms": cli.latency_ms + cli.lead_md_delay_ms,
            "queue_model": "back_of_queue_entry_plus_conservative_fifo_cancel_shrinkage",
            "equity_usd_per_arm": 100.0,
            "order_clip_usd": 20.0,
        },
        "total_wall_secs": started.elapsed().as_secs_f64(),
        "partitions": partitions,
    });

    if let Some(parent) = cli.out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(&cli.out, format!("{}\n", serde_json::to_string_pretty(&report)?))?;
    Ok(())
}
