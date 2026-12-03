//! Pure-Rust 16-Factor Order-Imbalance Variants, Online Poly-Cross Ridge & Causal Dilated 1D-TCN Backtester.
//!
//! Capabilities:
//! 1. Full `16-Factor × 5-Horizon [15s, 60s, 180s, 300s, 600s]` IC & `|Z|>=2` Tail-Move (`bps`) audit
//! 2. Compact binary sequence tensor exporter (`--export-tensors`) for Colab GPU PyTorch `1D-TCN` training
//! 3. Strict `12ms`-latency + `ob200` depth-walk + queue-priority Maker-Chase evaluation across 14 strategy arms
//!    (`Single-Factor` vs `Linear Ridge` vs `Poly-Cross Non-Linear Ridge` vs `Colab GPU Dilated 1D-TCN` vs `Hybrid TCN+Ridge`).

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use clap::Parser;
use serde::Serialize;
use serde_json::{json, Value};
use strategy_lob_flow_grid::{
    ColabSeqModelWeights, DirectionalEntryExec, ExitPolicyKind, ExportedFrameRecord,
    FactorHorizonReport, LearnedExitPolicyWeights, MicroTrendArmSummary, MicroTrendConfig,
    MicroTrendSignalKind, MicroTrendStrategyArm, SharedMicroFeatureHub, TargetPublicTrade,
    AUDIT_HORIZONS_SECS, NUM_MICRO_FACTORS, TCN_SEQ_LEN, TCN_STRIDE_SECS,
};

#[derive(Parser, Debug)]
#[command(about = "16-Factor Microstructure Trend, Non-Linear Ridge & Colab GPU 1D-TCN/GRU/Transformer Backtester")]
struct Cli {
    #[arg(long)]
    data_dir: PathBuf,
    #[arg(long, default_value = "SOLUSDT,XRPUSDT,DOGEUSDT,1000PEPEUSDT")]
    symbols: String,
    #[arg(long, default_value = "2026-11-29")]
    days: String,
    #[arg(long, default_value = "")]
    val_days: String,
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
    #[arg(long, default_value_t = 2.2)]
    z_thresh: f64,
    #[arg(long, default_value_t = false)]
    use_binance_lead: bool,
    #[arg(long)]
    tcn_weights: Option<PathBuf>,
    #[arg(long)]
    exit_policy: Option<PathBuf>,
    #[arg(long)]
    export_tensors: Option<PathBuf>,
    #[arg(long, default_value_t = false)]
    export_only: bool,
    #[arg(long, default_value_t = false)]
    v2_ablation_only: bool,
    #[arg(long, default_value_t = false)]
    v3_opt_ablation: bool,
    #[arg(long)]
    out: Option<PathBuf>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeadSourceKind {
    BinanceAgg,
    BybitTrades,
}

#[derive(Debug, Serialize)]
struct PartitionResult {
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
    factor_horizon_audit: Vec<FactorHorizonReport>,
    arms: Vec<MicroTrendArmSummary>,
    #[serde(skip)]
    exported_frames: Vec<ExportedFrameRecord>,
}

fn default_lead_for_symbol(sym: &str) -> (&str, f64) {
    match sym {
        // Track B: Zero-Maker-Fee Stock / ETF Perps
        "SOXLUSDT" => ("NVDAUSDT", 2.20),
        "SOXSUSDT" => ("SOXLUSDT", -1.00),
        "SNXXUSDT" => ("NVDAUSDT", 1.80),
        "SNDKUSDT" => ("SOXLUSDT", 0.85),
        "NVDAUSDT" => ("SOXLUSDT", 0.40),
        "ANTUSDT" => ("NVDAUSDT", 0.65),
        "MSTRUSDT" => ("BTCUSDT", 1.50),
        "KORUUSDT" => ("BTCUSDT", 0.80),
        // Track A: High-Beta / Meme Crypto Perps -> Bybit BTCUSDT universal market leader
        "DOGEUSDT" | "1000PEPEUSDT" | "WIFUSDT" | "ENAUSDT" => ("BTCUSDT", 1.45),
        "ZECUSDT" | "HYPEUSDT" | "VANAUSDT" => ("BTCUSDT", 1.25),
        "BTCUSDT" => ("SOLUSDT", 0.85),
        _ => ("BTCUSDT", 1.20),
    }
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

#[inline]
fn extract_u64_after(hay: &str, needle: &str) -> Option<u64> {
    let idx = if needle == "\"cts\":" {
        hay.rfind(needle)?
    } else {
        hay.find(needle)?
    };
    let bytes = &hay.as_bytes()[idx + needle.len()..];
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
fn parse_pq_ticks(s: &str, inv_tick: f64, out_ticks: &mut Vec<(i64, f64)>) {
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

fn parse_ob200_ticks(
    line: &str,
    inv_tick: f64,
    tick_bids: &mut Vec<(i64, f64)>,
    tick_asks: &mut Vec<(i64, f64)>,
) -> Option<(u64, bool)> {
    tick_bids.clear();
    tick_asks.clear();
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
        parse_pq_ticks(&line[b_pos + 5..], inv_tick, tick_bids);
    }
    if let Some(a_pos) = line.find("\"a\":[") {
        parse_pq_ticks(&line[a_pos + 5..], inv_tick, tick_asks);
    }
    Some((ts_ms, is_snapshot))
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
    Some(TargetPublicTrade {
        ts_ms: (ts_sec * 1_000.0).round() as u64,
        price,
        qty,
        is_buyer_maker: side_str == "Sell",
    })
}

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
    Some(LeadTrade {
        recv_ts_ms: tx_ms.saturating_add(md_delay_ms),
        price,
        qty,
        is_buyer_maker: bm_str.eq_ignore_ascii_case("true"),
    })
}

#[allow(clippy::too_many_arguments)]
fn build_arms(
    spec: &Spec,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
    latency_ms: u64,
    lead_beta: f64,
    z_thresh: f64,
    has_tcn: bool,
    has_exit_net: bool,
    v2_ablation_only: bool,
    v3_opt_ablation: bool,
) -> Vec<MicroTrendStrategyArm> {
    let mk_cfg = |name: &str,
                  kind: MicroTrendSignalKind,
                  exec: DirectionalEntryExec,
                  exit: ExitPolicyKind,
                  zt: f64| {
        let mut c = MicroTrendConfig::base_100usd(
            name,
            &spec.symbol,
            spec.tick_size,
            spec.qty_step,
            spec.min_order_qty,
            spec.min_notional_usd,
            maker_fee_bps,
            taker_fee_bps,
        );
        c.simulated_order_latency_ms = latency_ms;
        c.lead_beta = lead_beta;
        c.signal_kind = kind;
        c.entry_exec = exec;
        c.exit_policy = exit;
        c.z_entry_threshold = zt;
        c
    };
    let mk_ex = |name: &str,
                 kind: MicroTrendSignalKind,
                 exec: DirectionalEntryExec,
                 exit: ExitPolicyKind,
                 zt: f64| {
        MicroTrendStrategyArm::new(mk_cfg(name, kind, exec, exit, zt))
    };
    let mk = |name: &str, kind: MicroTrendSignalKind, exec: DirectionalEntryExec, zt: f64| {
        mk_ex(name, kind, exec, ExitPolicyKind::HardStopTrail, zt)
    };
    let taker = DirectionalEntryExec::TakerBookWalk;
    let chase = DirectionalEntryExec::AggressiveMakerChase {
        chase_window_ms: 5_000,
    };

    if v2_ablation_only && has_tcn {
        let base_tcn = |name: &str| {
            mk_cfg(
                name,
                MicroTrendSignalKind::ColabGpuDilatedTcn,
                chase,
                ExitPolicyKind::HardStopTrail,
                z_thresh,
            )
        };
        let mut arms = Vec::new();
        // 0. Exact original A11 backtester baseline (with fast_flow Maker exit)
        arms.push(MicroTrendStrategyArm::new(base_tcn("V2_0_BacktestV1_WithFastFlow")));
        // 1. Exact old live v1 (without fast_flow)
        let mut c1 = base_tcn("V2_1_LiveV1_Exact_NoFastFlow");
        c1.v2_no_fast_flow_exit = true;
        arms.push(MicroTrendStrategyArm::new(c1));
        // 2. Trail55 + 0.32 giveback only (on LiveV1)
        let mut c2 = base_tcn("V2_2_Trail55_Only");
        c2.v2_no_fast_flow_exit = true;
        c2.v2_trail_55 = true;
        arms.push(MicroTrendStrategyArm::new(c2));
        // 3. Breakeven Lock only (on LiveV1)
        let mut c3 = base_tcn("V2_3_BreakevenLock_Only");
        c3.v2_no_fast_flow_exit = true;
        c3.v2_breakeven_lock = true;
        arms.push(MicroTrendStrategyArm::new(c3));
        // 4. BTC 5m/15m macro guard only (on LiveV1)
        let mut c4 = base_tcn("V2_4_BtcGuard_35_60_Only");
        c4.v2_no_fast_flow_exit = true;
        c4.v2_btc_guard_5m_bps = 35.0;
        c4.v2_btc_guard_15m_bps = 60.0;
        arms.push(MicroTrendStrategyArm::new(c4));
        // 5. Vol<=26bp & Spread<=2.5bp entry gates only (on LiveV1)
        let mut c5 = base_tcn("V2_5_Vol26_Spread25_Only");
        c5.v2_no_fast_flow_exit = true;
        c5.v2_max_entry_vol_1m_bps = 26.0;
        c5.v2_max_entry_spread_bps = 2.5;
        arms.push(MicroTrendStrategyArm::new(c5));
        // 6. FULL LIVE V2 currently running on bybit-100usd-paper-tokyo
        let mut c6 = base_tcn("V2_6_FULL_LIVE_V2");
        c6.v2_no_fast_flow_exit = true;
        c6.v2_trail_55 = true;
        c6.v2_breakeven_lock = true;
        c6.v2_btc_guard_5m_bps = 35.0;
        c6.v2_btc_guard_15m_bps = 60.0;
        c6.v2_max_entry_vol_1m_bps = 26.0;
        c6.v2_max_entry_spread_bps = 2.5;
        arms.push(MicroTrendStrategyArm::new(c6.clone()));
        // 7. FULL V2 + fast_flow Maker profit-take
        let mut c7 = c6.clone();
        c7.arm_name = "V2_7_FULL_V2_PLUS_FastFlow".into();
        c7.v2_no_fast_flow_exit = false;
        arms.push(MicroTrendStrategyArm::new(c7));
        // 8. V2 WITHOUT Breakeven Lock + fast_flow
        let mut c8 = c6.clone();
        c8.arm_name = "V2_8_V2_NO_BE_LOCK_PLUS_FF".into();
        c8.v2_breakeven_lock = false;
        c8.v2_no_fast_flow_exit = false;
        arms.push(MicroTrendStrategyArm::new(c8));
        // 9. V2 WITHOUT Breakeven Lock (no fast_flow)
        let mut c9 = c6;
        c9.arm_name = "V2_9_V2_NO_BE_LOCK_NO_FF".into();
        c9.v2_breakeven_lock = false;
        c9.v2_no_fast_flow_exit = true;
        arms.push(MicroTrendStrategyArm::new(c9));
        return arms;
    }

    if v3_opt_ablation && has_tcn {
        let base_v3 = |name: &str| {
            let mut c = mk_cfg(
                name,
                MicroTrendSignalKind::ColabGpuDilatedTcn,
                chase,
                ExitPolicyKind::HardStopTrail,
                z_thresh,
            );
            c.v2_max_entry_spread_bps = 3.5;
            c
        };
        let mut arms = Vec::new();
        // 0. Exact live V2_0 champion baseline (spread<=3.5bp, fast_flow exit 0.35)
        arms.push(MicroTrendStrategyArm::new(base_v3("V3_0_LiveV2_0_Baseline")));
        // 1. Entry 10s anti-knife Soft: block if adverse fast_flow < -1.20
        let mut c1 = base_v3("V3_1_EntryKnife_Soft_120");
        c1.v3_entry_knife_fast_flow_min = 1.20;
        arms.push(MicroTrendStrategyArm::new(c1));
        // 2. Entry 10s anti-knife Med: block if adverse fast_flow < -0.60
        let mut c2 = base_v3("V3_2_EntryKnife_Med_060");
        c2.v3_entry_knife_fast_flow_min = 0.60;
        arms.push(MicroTrendStrategyArm::new(c2));
        // 3. Entry 10s anti-knife Strict: require dir * fast_flow >= 0.0
        let mut c3 = base_v3("V3_3_EntryKnife_Strict_000");
        c3.v3_entry_knife_require_nonneg = true;
        arms.push(MicroTrendStrategyArm::new(c3));
        // 4. Pure F3_CKS_OFI_10s entry shield: block if dir * z[3] < -0.80
        let mut c4 = base_v3("V3_4_EntryOFI10s_080");
        c4.v3_entry_ofi10s_min = 0.80;
        arms.push(MicroTrendStrategyArm::new(c4));
        // 5. Relaxed threshold 0.90x full clip
        let mut c5 = base_v3("V3_5_Thresh_090_Full");
        c5.v3_thresh_scale = 0.90;
        arms.push(MicroTrendStrategyArm::new(c5));
        // 6. Relaxed threshold 0.85x full clip
        let mut c6 = base_v3("V3_6_Thresh_085_Full");
        c6.v3_thresh_scale = 0.85;
        arms.push(MicroTrendStrategyArm::new(c6));
        // 7. Tiered 0.85x (primary 1.0x clip, soft [0.85..1.0) -> 0.5x clip)
        let mut c7 = base_v3("V3_7_Tiered_085_HalfClip");
        c7.v3_thresh_scale = 0.85;
        c7.v3_soft_tier_clip_mult = 0.50;
        arms.push(MicroTrendStrategyArm::new(c7));
        // 8. Tiered 0.80x (primary 1.0x clip, soft [0.80..1.0) -> 0.5x clip)
        let mut c8 = base_v3("V3_8_Tiered_080_HalfClip");
        c8.v3_thresh_scale = 0.80;
        c8.v3_soft_tier_clip_mult = 0.50;
        arms.push(MicroTrendStrategyArm::new(c8));
        // 9. Combo: Tiered 0.85x + EntryKnife Soft 1.20
        let mut c9 = base_v3("V3_9_Tiered085_KnifeSoft");
        c9.v3_thresh_scale = 0.85;
        c9.v3_soft_tier_clip_mult = 0.50;
        c9.v3_entry_knife_fast_flow_min = 1.20;
        arms.push(MicroTrendStrategyArm::new(c9));
        // 10. Tighter fast_flow Maker exit threshold (0.20 vs 0.35)
        let mut c10 = base_v3("V3_10_FastFlowExit_020");
        c10.v3_fast_flow_exit_thresh = 0.20;
        arms.push(MicroTrendStrategyArm::new(c10));
        return arms;
    }

    let mut v = vec![
        mk("A0_Single_L1_OBI_Taker", MicroTrendSignalKind::SingleFactor(0), taker, z_thresh),
        mk("A1_Single_CKS_OFI_10s_Taker", MicroTrendSignalKind::SingleFactor(3), taker, z_thresh),
        mk("A2_Single_Int_OFI_60s_Taker", MicroTrendSignalKind::SingleFactor(4), taker, z_thresh),
        mk("A3_Single_PassiveCancelPull_Taker", MicroTrendSignalKind::SingleFactor(5), taker, z_thresh),
        mk("A4_Single_SweepUrgency_Taker", MicroTrendSignalKind::SingleFactor(7), taker, z_thresh),
        mk("A5_Linear_AllImbalance_Taker", MicroTrendSignalKind::LinearImbalanceCombo, taker, z_thresh),
        mk("A6_Online_Ridge_16F_MakerChase", MicroTrendSignalKind::OnlineWalkForwardRidge, chase, z_thresh),
        mk("A7_Online_PolyCross24_MakerChase", MicroTrendSignalKind::OnlinePolyCrossRidge, chase, z_thresh),
        mk("A8_SmartBook_Lead_Div_MakerChase", MicroTrendSignalKind::SmartBookVsRetailDivergence { include_lead: true }, chase, z_thresh),
        mk("A9_NonLinear_4DimGate_MakerChase", MicroTrendSignalKind::NonLinearVacuumSweepGate { include_lead: false }, chase, z_thresh),
        mk("A10_CrossLead_4DimGate_MakerChase", MicroTrendSignalKind::NonLinearVacuumSweepGate { include_lead: true }, chase, z_thresh),
    ];
    if has_tcn {
        v.push(mk_ex(
            "A11_Colab_GPU_Dilated_TCN_MakerChase",
            MicroTrendSignalKind::ColabGpuDilatedTcn,
            chase,
            ExitPolicyKind::HardStopTrail,
            z_thresh,
        ));
        v.push(mk_ex(
            "A12_Colab_GPU_Dilated_TCN_Taker",
            MicroTrendSignalKind::ColabGpuDilatedTcn,
            taker,
            ExitPolicyKind::HardStopTrail,
            z_thresh,
        ));
        v.push(mk_ex(
            "A13_Hybrid_TCN_OnlineRidge_MakerChase",
            MicroTrendSignalKind::HybridTcnPlusOnlineRidge,
            chase,
            ExitPolicyKind::HardStopTrail,
            z_thresh,
        ));
        v.push(mk_ex(
            "A14_Colab_GPU_FeatureExit_NoHardSL",
            MicroTrendSignalKind::ColabGpuDilatedTcn,
            chase,
            ExitPolicyKind::ModelFeatureAdaptive,
            z_thresh,
        ));
        if has_exit_net {
            v.push(mk_ex(
                "A15_Colab_GPU_BellmanML_Exit_NoHardSL",
                MicroTrendSignalKind::ColabGpuDilatedTcn,
                chase,
                ExitPolicyKind::BellmanLearnedExitNet,
                z_thresh,
            ));
            v.push(mk_ex(
                "A16_Colab_GPU_BellmanHybrid_SafetyRail",
                MicroTrendSignalKind::ColabGpuDilatedTcn,
                chase,
                ExitPolicyKind::BellmanHybridSafetyRail,
                z_thresh,
            ));
        }
    }
    v
}

#[allow(clippy::too_many_arguments)]
fn run_partition(
    data_dir: &Path,
    spec: &Spec,
    _symbol_id: u32,
    day: &str,
    is_val: u32,
    split_role: &str,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
    latency_ms: u64,
    lead_md_delay_ms: u64,
    z_thresh: f64,
    use_binance_lead: bool,
    tcn_model: Option<ColabSeqModelWeights>,
    exit_policy: Option<LearnedExitPolicyWeights>,
    record_frames: bool,
    export_only: bool,
    v2_ablation_only: bool,
    v3_opt_ablation: bool,
) -> Result<PartitionResult, String> {
    let t0 = Instant::now();
    let sym = &spec.symbol;
    let ob_path = data_dir.join(format!("{sym}_{day}_ob200.zip"));
    let tr_path = data_dir.join(format!("{sym}_{day}_trades.csv.gz"));
    let binance_lead_path = data_dir.join(format!("{sym}_{day}_binance_agg.zip"));
    let (cross_sym, default_beta) = default_lead_for_symbol(sym);
    let bybit_lead_path = data_dir.join(format!("{cross_sym}_{day}_trades.csv.gz"));

    if !ob_path.exists() || !tr_path.exists() {
        return Err(format!("missing archive for {sym} {day}"));
    }

    let mut ob_child = Command::new("unzip")
        .arg("-p")
        .arg(&ob_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut tr_child = Command::new("gzip")
        .arg("-dc")
        .arg(&tr_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;

    let (mut lead_child, lead_kind, lead_beta, eff_lead_delay_ms) =
        if use_binance_lead && binance_lead_path.exists() {
            (
                Some(
                    Command::new("unzip")
                        .arg("-p")
                        .arg(&binance_lead_path)
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .map_err(|e| e.to_string())?,
                ),
                LeadSourceKind::BinanceAgg,
                1.0,
                lead_md_delay_ms,
            )
        } else if cross_sym != sym && bybit_lead_path.exists() {
            (
                Some(
                    Command::new("gzip")
                        .arg("-dc")
                        .arg(&bybit_lead_path)
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .map_err(|e| e.to_string())?,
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

    let has_tcn = tcn_model.is_some();
    let has_exit_net = exit_policy.is_some();
    let mut hub = SharedMicroFeatureHub::new(spec.tick_size, lead_beta, tcn_model, record_frames);
    hub.exit_policy_model = exit_policy;
    let mut arms = if export_only {
        Vec::new()
    } else {
        build_arms(
            spec,
            maker_fee_bps,
            taker_fee_bps,
            latency_ms,
            lead_beta,
            z_thresh,
            has_tcn,
            has_exit_net,
            v2_ablation_only,
            v3_opt_ablation,
        )
    };

    let inv_tick = 1.0 / spec.tick_size;
    let mut ob_line = String::with_capacity(16 * 1024);
    let mut tr_line = String::with_capacity(256);
    let mut ld_line = String::with_capacity(256);
    let mut tick_bids = Vec::with_capacity(220);
    let mut tick_asks = Vec::with_capacity(220);

    let mut next_ob: Option<(u64, bool)> = None;
    let mut next_tr: Option<TargetPublicTrade> = None;
    let mut next_ld: Option<LeadTrade> = None;
    let mut ob_eof = false;
    let mut tr_eof = false;
    let mut ld_eof = lead_reader.is_none();
    let mut ob_events = 0u64;
    let mut trade_events = 0u64;
    let mut lead_events = 0u64;

    loop {
        while next_ob.is_none() && !ob_eof {
            ob_line.clear();
            let n = ob_reader.read_line(&mut ob_line).map_err(|e| e.to_string())?;
            if n == 0 {
                ob_eof = true;
            } else if let Some(parsed) =
                parse_ob200_ticks(&ob_line, inv_tick, &mut tick_bids, &mut tick_asks)
            {
                next_ob = Some(parsed);
            }
        }
        while next_tr.is_none() && !tr_eof {
            tr_line.clear();
            let n = tr_reader.read_line(&mut tr_line).map_err(|e| e.to_string())?;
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
                .map_err(|e| e.to_string())?;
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
            trade_events += 1;
            for arm in &mut arms {
                arm.on_trade_event(tr, &hub);
            }
            if hub.on_public_trade(tr) {
                for arm in &mut arms {
                    arm.on_second_grid(&hub);
                }
            }
        } else if t_ob == min_t {
            let (ob_ts, is_snap) = next_ob.take().unwrap();
            ob_events += 1;
            let stepped = hub.on_tick_depth_update(ob_ts, is_snap, &tick_bids, &tick_asks);
            for arm in &mut arms {
                arm.on_book_event(ob_ts, &hub);
            }
            if stepped {
                for arm in &mut arms {
                    arm.on_second_grid(&hub);
                }
            }
        } else {
            let ld = next_ld.take().unwrap();
            lead_events += 1;
            hub.on_lead_trade(ld.recv_ts_ms, ld.price, ld.qty, ld.is_buyer_maker);
        }
    }

    let _ = ob_child.wait();
    let _ = tr_child.wait();
    if let Some(mut c) = lead_child {
        let _ = c.wait();
    }

    let factor_horizon_audit = hub.factor_horizon_reports();
    let summaries: Vec<MicroTrendArmSummary> = arms.iter_mut().map(|a| a.summary(&hub)).collect();
    let exported_frames = std::mem::take(&mut hub.exported_frames);
    let elapsed_secs = t0.elapsed().as_secs_f64();

    if export_only {
        eprintln!(
            "[EXPORT] {sym} {day} (is_val={is_val}, {elapsed_secs:.1}s) | frames={}",
            exported_frames.len()
        );
    } else if v3_opt_ablation && summaries.len() >= 11 {
        eprintln!(
            "[V3-OPT] {sym} {day} ({elapsed_secs:.1}s) | Base=${:+.2} | KnSoft=${:+.2} | KnMed=${:+.2} | Th090=${:+.2} | Tier85=${:+.2} | FF20=${:+.2}",
            summaries[0].net_pnl_usd,
            summaries[1].net_pnl_usd,
            summaries[2].net_pnl_usd,
            summaries[5].net_pnl_usd,
            summaries[7].net_pnl_usd,
            summaries[10].net_pnl_usd,
        );
    } else if v2_ablation_only && summaries.len() >= 10 {
        eprintln!(
            "[V2-ABL] {sym} {day} ({elapsed_secs:.1}s) | BT_V1=${:+.2} | LiveV1=${:+.2} | LiveV2=${:+.2} | V2+FF=${:+.2} | NoBE+FF=${:+.2}",
            summaries[0].net_pnl_usd,
            summaries[1].net_pnl_usd,
            summaries[6].net_pnl_usd,
            summaries[7].net_pnl_usd,
            summaries[8].net_pnl_usd,
        );
    } else if has_tcn && has_exit_net {
        eprintln!(
            "[DONE] {sym} {day} ({elapsed_secs:.1}s) | Ridge=${:+.2} | HardSL=${:+.2} | FeatEx=${:+.2} | BellML=${:+.2}",
            summaries[6].net_pnl_usd,
            summaries[11].net_pnl_usd,
            summaries[14].net_pnl_usd,
            summaries[15].net_pnl_usd,
        );
    } else if has_tcn {
        eprintln!(
            "[DONE] {sym} {day} ({elapsed_secs:.1}s) | Ridge=${:+.2} | HardSL=${:+.2} | Tkr=${:+.2} | Hybrid=${:+.2} | FeatEx=${:+.2}",
            summaries[6].net_pnl_usd,
            summaries[11].net_pnl_usd,
            summaries[12].net_pnl_usd,
            summaries[13].net_pnl_usd,
            summaries[14].net_pnl_usd,
        );
    } else {
        eprintln!(
            "[DONE] {sym} {day} ({elapsed_secs:.1}s) | L1_OBI=${:+.2} | Ridge16=${:+.2} | Poly24=${:+.2} | DivChase=${:+.2} | Lead4Dim=${:+.2}",
            summaries[0].net_pnl_usd,
            summaries[6].net_pnl_usd,
            summaries[7].net_pnl_usd,
            summaries[8].net_pnl_usd,
            summaries[10].net_pnl_usd,
        );
    }

    Ok(PartitionResult {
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
        factor_horizon_audit,
        arms: summaries,
        exported_frames,
    })
}

fn find_forward_ret_bps(
    frames: &[ExportedFrameRecord],
    start_idx: usize,
    horizon_s: u64,
    tol_s: u64,
) -> f32 {
    let f0 = &frames[start_idx];
    if f0.mid <= 0.0 {
        return f32::NAN;
    }
    let target_s = f0.ts_sec.saturating_add(horizon_s);
    // Two-pointer / forward scan (horizon_s / 2s ≈ 30..90 steps!)
    let mut j = start_idx + 1;
    while j < frames.len() && frames[j].ts_sec < target_s {
        j += 1;
    }
    if j < frames.len() && frames[j].ts_sec <= target_s.saturating_add(tol_s) && frames[j].mid > 0.0
    {
        ((frames[j].mid / f0.mid - 1.0) * 10_000.0) as f32
    } else {
        f32::NAN
    }
}

fn write_exported_tensors(path: &Path, partitions: &[PartitionResult]) -> Result<usize, String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let file = File::create(path).map_err(|e| e.to_string())?;
    let mut w = BufWriter::with_capacity(1024 * 1024, file);
    const ROW_FLOATS: u32 = 28;
    w.write_all(b"MTCN0003").map_err(|e| e.to_string())?;
    w.write_all(&(partitions.len() as u32).to_le_bytes())
        .map_err(|e| e.to_string())?;
    w.write_all(&(NUM_MICRO_FACTORS as u32).to_le_bytes())
        .map_err(|e| e.to_string())?;
    w.write_all(&(TCN_SEQ_LEN as u32).to_le_bytes())
        .map_err(|e| e.to_string())?;
    w.write_all(&(TCN_STRIDE_SECS as u32).to_le_bytes())
        .map_err(|e| e.to_string())?;
    w.write_all(&ROW_FLOATS.to_le_bytes())
        .map_err(|e| e.to_string())?;

    let mut total_frames = 0usize;
    for p in partitions {
        let frames = &p.exported_frames;
        let t0 = frames.first().map(|f| f.ts_sec).unwrap_or(0);
        let mid0 = frames
            .iter()
            .find(|f| f.mid > 0.0)
            .map(|f| f.mid)
            .unwrap_or(1.0);
        let sym_b = p.symbol.as_bytes();
        let day_b = p.day.as_bytes();
        w.write_all(&(sym_b.len() as u32).to_le_bytes())
            .map_err(|e| e.to_string())?;
        w.write_all(sym_b).map_err(|e| e.to_string())?;
        w.write_all(&(day_b.len() as u32).to_le_bytes())
            .map_err(|e| e.to_string())?;
        w.write_all(day_b).map_err(|e| e.to_string())?;
        w.write_all(&t0.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&(frames.len() as u32).to_le_bytes())
            .map_err(|e| e.to_string())?;
        for (idx, fr) in frames.iter().enumerate() {
            let rel_sec = fr.ts_sec.saturating_sub(t0) as f32;
            let r180 = find_forward_ret_bps(frames, idx, 180, 6);
            let r60 = find_forward_ret_bps(frames, idx, 60, 4);
            let log_mid_bps = if fr.mid > 0.0 {
                ((fr.mid / mid0).ln() * 10_000.0) as f32
            } else {
                0.0
            };
            let tick_bps = if fr.mid > 0.0 {
                ((p.spec.tick_size / fr.mid) * 10_000.0) as f32
            } else {
                0.0
            };
            let mut row = [0.0f32; 28];
            row[0] = rel_sec;
            row[1] = fr.vol_1m_bps;
            row[2] = r180;
            row[3] = r60;
            row[4] = log_mid_bps;
            row[5] = fr.spread_bps;
            row[6] = fr.log_bid5_usd;
            row[7] = fr.log_ask5_usd;
            row[8] = fr.u_hat;
            row[9] = fr.p_long;
            row[10] = fr.p_short;
            row[11] = tick_bps;
            row[12..28].copy_from_slice(&fr.z);
            for val in &row {
                w.write_all(&val.to_le_bytes()).map_err(|e| e.to_string())?;
            }
        }
        total_frames += frames.len();
    }
    w.flush().map_err(|e| e.to_string())?;
    Ok(total_frames)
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
    let val_set: HashSet<String> = cli
        .val_days
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let tcn_model: Option<ColabSeqModelWeights> = if let Some(ref p) = cli.tcn_weights {
        let s = fs::read_to_string(p)?;
        let m: ColabSeqModelWeights = serde_json::from_str(&s)?;
        eprintln!("[LOADED SEQ MODEL] arch={} path={}", m.arch_name(), p.display());
        Some(m)
    } else {
        None
    };

    let exit_policy: Option<LearnedExitPolicyWeights> = if let Some(ref p) = cli.exit_policy {
        let s = fs::read_to_string(p)?;
        let e: LearnedExitPolicyWeights = serde_json::from_str(&s)?;
        eprintln!(
            "[LOADED EXIT POLICY] path={} maker_th={:.3} urgent_th={:.3} min_hold={}s",
            p.display(),
            e.val_maker_exit_thresh,
            e.val_urgent_exit_thresh,
            e.min_hold_secs
        );
        Some(e)
    } else {
        None
    };

    let mut specs = Vec::new();
    for s in &symbols {
        specs.push(load_spec(&cli.data_dir, s)?);
    }

    let mut tasks = Vec::new();
    for day in &days {
        let is_val = u32::from(val_set.contains(day));
        for (sym_idx, spec) in specs.iter().enumerate() {
            tasks.push((sym_idx as u32, spec.clone(), day.clone(), is_val));
        }
    }

    let record_frames = cli.export_tensors.is_some();
    let max_parallel = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8)
        .min(16);
    let mut partitions = Vec::with_capacity(tasks.len());
    for chunk in tasks.chunks(max_parallel) {
        let chunk_res: Vec<Result<PartitionResult, String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|(sym_id, spec, day, is_val)| {
                    let data_dir = &cli.data_dir;
                    let role = &cli.split_role;
                    let mf = cli.maker_fee_bps;
                    let tf = cli.taker_fee_bps;
                    let lat = cli.latency_ms;
                    let md_lat = cli.lead_md_delay_ms;
                    let zt = cli.z_thresh;
                    let ubl = cli.use_binance_lead;
                    let tcn = tcn_model.clone();
                    let ex = exit_policy.clone();
                    let eo = cli.export_only;
                    let v2a = cli.v2_ablation_only;
                    let v3a = cli.v3_opt_ablation;
                    scope.spawn(move || {
                        run_partition(
                            data_dir,
                            spec,
                            *sym_id,
                            day,
                            *is_val,
                            role,
                            mf,
                            tf,
                            lat,
                            md_lat,
                            zt,
                            ubl,
                            tcn,
                            ex,
                            record_frames,
                            eo,
                            v2a,
                            v3a,
                        )
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for r in chunk_res {
            partitions.push(r?);
        }
    }

    if let Some(ref tensor_path) = cli.export_tensors {
        let total_frames = write_exported_tensors(tensor_path, &partitions)?;
        eprintln!(
            "[TENSORS SAVED] {} | partitions={} | total_2s_frames={}",
            tensor_path.display(),
            partitions.len(),
            total_frames
        );
    }

    if let Some(ref out_path) = cli.out {
        let report = json!({
            "schema_version": "monday.micro_trend_directional_audit.v2",
            "audit_horizons_secs": AUDIT_HORIZONS_SECS,
            "assumptions": {
                "maker_fee_bps": cli.maker_fee_bps,
                "taker_fee_bps": cli.taker_fee_bps,
                "simulated_order_latency_ms": cli.latency_ms,
                "simulated_lead_md_delay_ms": cli.lead_md_delay_ms,
                "z_entry_threshold": cli.z_thresh,
                "use_binance_lead": cli.use_binance_lead,
                "tcn_weights_path": cli.tcn_weights,
                "equity_usd": 100.0,
                "order_clip_usd": 25.0,
            },
            "total_wall_secs": started.elapsed().as_secs_f64(),
            "partitions": partitions,
        });
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(out_path, format!("{}\n", serde_json::to_string_pretty(&report)?))?;
    }
    Ok(())
}
