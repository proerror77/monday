//! Pure-Rust Real-Time Bybit V5 Public WebSocket Shadow Paper Runner (ZERO REAL ORDERS).
//!
//! Safety boundary:
//! - Uses ONLY public Bybit V5 market-data REST (`instruments-info`) and public linear WebSocket
//!   (`wss://stream.bybit.com/v5/public/linear`: `orderbook.200.*`, `publicTrade.*`).
//! - Zero private API keys, zero signed POST requests, zero real order placement.
//! - Reuses the exact `SharedMicroFeatureHub` + `ColabSeqModelWeights` (Dilated 1D-TCN / Causal GRU /
//!   Causal Transformer) + `MicroTrendStrategyArm` (`12ms` simulated order latency, live L2 queue-priority
//!   `5s` Maker-Chase, live `ob200` depth-walk, `65%` MFE trailing stop, `2.8*vol_1m` hard stop).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{json, Value};
use strategy_lob_flow_grid::{
    ColabSeqModelWeights, DirectionalEntryExec, ExitPolicyKind, LearnedExitPolicyWeights,
    MicroTrendArmSummary, MicroTrendConfig, MicroTrendSignalKind, MicroTrendStrategyArm,
    SharedMicroFeatureHub, TargetPublicTrade,
};
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::tungstenite::Message;

const BYBIT_PUBLIC_LINEAR_WS: &str = "wss://stream.bybit.com/v5/public/linear";

#[derive(Parser, Debug)]
#[command(about = "Bybit Real-Time Shadow Paper Runner for Colab GPU TCN / GRU / Transformer (READ-ONLY PUBLIC WS)")]
struct Cli {
    /// Comma-separated Bybit linear perpetual symbols (e.g. ZECUSDT,HYPEUSDT,SOLUSDT,ENAUSDT)
    #[arg(long, default_value = "ZECUSDT,HYPEUSDT,SOLUSDT,ENAUSDT")]
    symbols: String,
    /// Path to frozen Colab GPU sequence model JSON (Dilated TCN / Causal GRU / Causal Transformer)
    #[arg(long)]
    model_weights: PathBuf,
    /// Optional path to frozen Bellman ML ExitPolicyNet JSON (`ExitPolicyKind::BellmanLearnedExitNet`)
    #[arg(long)]
    exit_policy: Option<PathBuf>,
    /// Duration in seconds (`0` = run until Ctrl-C)
    #[arg(long, default_value_t = 3600)]
    duration_secs: u64,
    /// Feature warmup seconds before allowing simulated entries (`900` for full production shadow)
    #[arg(long, default_value_t = 900)]
    warmup_secs: usize,
    #[arg(long, default_value_t = 2.0)]
    maker_fee_bps: f64,
    #[arg(long, default_value_t = 5.5)]
    taker_fee_bps: f64,
    #[arg(long, default_value_t = 12)]
    latency_ms: u64,
    #[arg(long, default_value_t = 100.0)]
    equity_usd: f64,
    #[arg(long, default_value_t = 25.0)]
    order_clip_usd: f64,
    #[arg(long, default_value_t = 10)]
    status_interval_secs: u64,
    /// Optional output JSON summary path written on clean shutdown
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
struct InstrumentSpec {
    symbol: String,
    tick_size: f64,
    qty_step: f64,
    min_order_qty: f64,
    min_notional_usd: f64,
}

struct SymbolShadowState {
    spec: InstrumentSpec,
    inv_tick: f64,
    lead_symbol: String,
    hub: SharedMicroFeatureHub,
    arms: Vec<MicroTrendStrategyArm>,
    ob_snapshots: u64,
    ob_deltas: u64,
    trades: u64,
    lead_trades: u64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn default_lead_for_symbol(sym: &str) -> (&'static str, f64) {
    match sym {
        "SOXLUSDT" => ("NVDAUSDT", 2.20),
        "SOXSUSDT" => ("SOXLUSDT", -1.00),
        "SNXXUSDT" => ("NVDAUSDT", 1.80),
        "SNDKUSDT" => ("SOXLUSDT", 0.85),
        "NVDAUSDT" => ("SOXLUSDT", 0.40),
        "ANTUSDT" => ("NVDAUSDT", 0.65),
        "SKHYNIXUSDT" => ("NVDAUSDT", 1.10),
        "MSTRUSDT" => ("BTCUSDT", 1.50),
        "KORUUSDT" => ("BTCUSDT", 0.80),
        "DOGEUSDT" | "1000PEPEUSDT" | "WIFUSDT" | "ENAUSDT" => ("BTCUSDT", 1.45),
        "ZECUSDT" | "HYPEUSDT" | "VANAUSDT" => ("BTCUSDT", 1.25),
        "BTCUSDT" => ("SOLUSDT", 0.85),
        _ => ("BTCUSDT", 1.20),
    }
}

fn parse_f64_json(v: &Value) -> Option<f64> {
    match v {
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

async fn fetch_instrument(client: &reqwest::Client, sym: &str) -> Result<InstrumentSpec, String> {
    let url = format!("https://api.bybit.com/v5/market/instruments-info?category=linear&symbol={sym}");
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("{sym}: request failed: {e}"))?;
    let v: Value = resp
        .json()
        .await
        .map_err(|e| format!("{sym}: json parse failed: {e}"))?;
    let item = v
        .pointer("/result/list/0")
        .ok_or_else(|| format!("{sym}: missing /result/list/0"))?;
    let tick_size = item
        .pointer("/priceFilter/tickSize")
        .and_then(parse_f64_json)
        .ok_or_else(|| format!("{sym}: missing tickSize"))?;
    let qty_step = item
        .pointer("/lotSizeFilter/qtyStep")
        .and_then(parse_f64_json)
        .ok_or_else(|| format!("{sym}: missing qtyStep"))?;
    let min_order_qty = item
        .pointer("/lotSizeFilter/minOrderQty")
        .and_then(parse_f64_json)
        .ok_or_else(|| format!("{sym}: missing minOrderQty"))?;
    let min_notional_usd = item
        .pointer("/lotSizeFilter/minNotionalValue")
        .and_then(parse_f64_json)
        .unwrap_or(5.0);
    Ok(InstrumentSpec {
        symbol: sym.to_string(),
        tick_size,
        qty_step,
        min_order_qty,
        min_notional_usd,
    })
}

fn build_shadow_arms(
    spec: &InstrumentSpec,
    cli: &Cli,
    lead_beta: f64,
    arch_name: &str,
    has_exit_policy: bool,
) -> Vec<MicroTrendStrategyArm> {
    let mk = |name: String,
              kind: MicroTrendSignalKind,
              exec: DirectionalEntryExec,
              exit_policy: ExitPolicyKind| {
        let mut c = MicroTrendConfig::base_100usd(
            name,
            &spec.symbol,
            spec.tick_size,
            spec.qty_step,
            spec.min_order_qty,
            spec.min_notional_usd,
            cli.maker_fee_bps,
            cli.taker_fee_bps,
        );
        c.equity_usd = cli.equity_usd;
        c.order_clip_usd = cli.order_clip_usd;
        c.simulated_order_latency_ms = cli.latency_ms;
        c.warmup_secs = cli.warmup_secs;
        c.lead_beta = lead_beta;
        c.signal_kind = kind;
        c.entry_exec = exec;
        c.exit_policy = exit_policy;
        MicroTrendStrategyArm::new(c)
    };
    let chase = DirectionalEntryExec::AggressiveMakerChase {
        chase_window_ms: 5_000,
    };
    let taker = DirectionalEntryExec::TakerBookWalk;
    let mut arms = vec![
        mk(
            format!("Shadow_ColabGPU_{arch_name}_MakerChase_HardSL"),
            MicroTrendSignalKind::ColabGpuDilatedTcn,
            chase,
            ExitPolicyKind::HardStopTrail,
        ),
        mk(
            format!("Shadow_ColabGPU_{arch_name}_FeatureExit_NoHardSL"),
            MicroTrendSignalKind::ColabGpuDilatedTcn,
            chase,
            ExitPolicyKind::ModelFeatureAdaptive,
        ),
        mk(
            format!("Shadow_ColabGPU_{arch_name}_Taker"),
            MicroTrendSignalKind::ColabGpuDilatedTcn,
            taker,
            ExitPolicyKind::HardStopTrail,
        ),
        mk(
            "Shadow_Online_Ridge_16F_MakerChase".to_string(),
            MicroTrendSignalKind::OnlineWalkForwardRidge,
            chase,
            ExitPolicyKind::HardStopTrail,
        ),
    ];
    if has_exit_policy {
        arms.insert(
            1,
            mk(
                format!("Shadow_ColabGPU_{arch_name}_BellmanML_Exit"),
                MicroTrendSignalKind::ColabGpuDilatedTcn,
                chase,
                ExitPolicyKind::BellmanLearnedExitNet,
            ),
        );
        arms.insert(
            2,
            mk(
                format!("Shadow_ColabGPU_{arch_name}_BellmanHybrid_SafetyRail"),
                MicroTrendSignalKind::ColabGpuDilatedTcn,
                chase,
                ExitPolicyKind::BellmanHybridSafetyRail,
            ),
        );
    }
    arms
}

fn parse_levels(arr: Option<&Vec<Value>>, inv_tick: f64, out: &mut Vec<(i64, f64)>) {
    out.clear();
    let Some(items) = arr else {
        return;
    };
    for pair in items {
        let Some(lv) = pair.as_array() else {
            continue;
        };
        if lv.len() < 2 {
            continue;
        }
        if let (Some(p), Some(q)) = (parse_f64_json(&lv[0]), parse_f64_json(&lv[1])) {
            let pt = (p * inv_tick).round() as i64;
            if pt > 0 && q.is_finite() {
                out.push((pt, q));
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let model_txt = fs::read_to_string(&cli.model_weights)?;
    let model: ColabSeqModelWeights = serde_json::from_str(&model_txt)?;
    let arch_name = model.arch_name();
    let (u_th, pe_th, pf_th, bps_h, bps_m) = model.calibration();
    eprintln!(
        "[SHADOW INIT] mode=READ_ONLY_PUBLIC_WS | arch={arch_name} | cal=(u>={u_th:.3}, p_edge>={pe_th:.3}, p_fl>={pf_th:.2}, bps>={bps_h:.1}, mult={bps_m:.2})"
    );

    let exit_policy: Option<LearnedExitPolicyWeights> = if let Some(ep_path) = &cli.exit_policy {
        let ep_txt = fs::read_to_string(ep_path)?;
        let ep: LearnedExitPolicyWeights = serde_json::from_str(&ep_txt)?;
        eprintln!(
            "[SHADOW EXIT POLICY] loaded path={} maker_th={:.3} urgent_th={:.3} min_hold={}s",
            ep_path.display(),
            ep.val_maker_exit_thresh,
            ep.val_urgent_exit_thresh,
            ep.min_hold_secs
        );
        Some(ep)
    } else {
        None
    };

    let symbols: Vec<String> = cli
        .symbols
        .split(',')
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();
    if symbols.is_empty() {
        return Err("no symbols provided".into());
    }

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()?;

    let mut states: BTreeMap<String, SymbolShadowState> = BTreeMap::new();
    let mut lead_routes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut topics: BTreeSet<String> = BTreeSet::new();

    for sym in &symbols {
        let spec = fetch_instrument(&http, sym).await?;
        let (lead_sym, lead_beta) = default_lead_for_symbol(sym);
        eprintln!(
            "[SPEC] {sym}: tick={} qty_step={} min_qty={} min_notional=${} | lead={lead_sym} (beta={lead_beta:+.2})",
            spec.tick_size, spec.qty_step, spec.min_order_qty, spec.min_notional_usd
        );
        topics.insert(format!("orderbook.200.{sym}"));
        topics.insert(format!("publicTrade.{sym}"));
        topics.insert(format!("publicTrade.{lead_sym}"));
        lead_routes
            .entry(lead_sym.to_string())
            .or_default()
            .push(sym.clone());

        let mut hub = SharedMicroFeatureHub::new(spec.tick_size, lead_beta, Some(model.clone()), false);
        hub.exit_policy_model = exit_policy.clone();
        let arms = build_shadow_arms(&spec, &cli, lead_beta, arch_name, exit_policy.is_some());
        let inv_tick = 1.0 / spec.tick_size;
        states.insert(
            sym.clone(),
            SymbolShadowState {
                spec,
                inv_tick,
                lead_symbol: lead_sym.to_string(),
                hub,
                arms,
                ob_snapshots: 0,
                ob_deltas: 0,
                trades: 0,
                lead_trades: 0,
            },
        );
    }

    let started = Instant::now();
    let deadline = if cli.duration_secs > 0 {
        Some(started + Duration::from_secs(cli.duration_secs))
    } else {
        None
    };

    let mut ws_reconnects = 0u64;
    let mut total_ws_msgs = 0u64;
    let mut tick_bids = Vec::with_capacity(220);
    let mut tick_asks = Vec::with_capacity(220);

    let mut status_tick = tokio::time::interval(Duration::from_secs(cli.status_interval_secs.max(5)));
    status_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    'outer: loop {
        if let Some(dl) = deadline {
            if Instant::now() >= dl {
                break 'outer;
            }
        }
        eprintln!("[WS] Connecting to {BYBIT_PUBLIC_LINEAR_WS} (topics={})...", topics.len());
        let Ok((mut ws, _)) = tokio_tungstenite::connect_async(BYBIT_PUBLIC_LINEAR_WS).await else {
            ws_reconnects += 1;
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };

        // Bybit allows up to 10 args per subscribe frame
        let topic_vec: Vec<String> = topics.iter().cloned().collect();
        for chunk in topic_vec.chunks(10) {
            let sub = json!({ "op": "subscribe", "args": chunk });
            let _ = ws.send(Message::Text(sub.to_string().into())).await;
        }
        eprintln!("[WS] Subscribed cleanly to {} topics.", topic_vec.len());

        let mut ping_tick = tokio::time::interval(Duration::from_secs(18));
        ping_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    let _ = ws.close(None).await;
                    break 'outer;
                }
            }
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    eprintln!("[SHADOW] Ctrl-C received; shutting down gracefully...");
                    let _ = ws.close(None).await;
                    break 'outer;
                }
                _ = ping_tick.tick() => {
                    if ws.send(Message::Text(r#"{"op":"ping"}"#.into())).await.is_err() {
                        ws_reconnects += 1;
                        break;
                    }
                }
                _ = status_tick.tick() => {
                    let elapsed = started.elapsed().as_secs();
                    eprintln!("[TELEMETRY t={elapsed}s | msgs={total_ws_msgs} | reconnects={ws_reconnects}]");
                    for (sym, st) in &states {
                        let mid = st.hub.mid_price().unwrap_or(0.0);
                        let vol1m = st.hub.mean_1m_vol_bps();
                        let (u_hat, _, pl, ps) = st.hub.latest_tcn_out;
                        let net0 = st.arms[0].net_pnl_usd(st.hub.mid_price());
                        let net2 = st.arms[2].net_pnl_usd(st.hub.mid_price());
                        eprintln!(
                            "  {sym:<12} mid={mid:<10.5} vol1m={vol1m:5.1}bps | grid={}s | snap/delta={}/{} tr={} lead={} | seq(u={u_hat:+.3}, pL={pl:.2}, pS={ps:.2}) | SeqChase=${net0:+.3} Ridge=${net2:+.3}",
                            st.hub.grid_secs_elapsed, st.ob_snapshots, st.ob_deltas, st.trades, st.lead_trades
                        );
                    }
                }
                maybe_msg = ws.next() => {
                    let Some(Ok(msg)) = maybe_msg else {
                        ws_reconnects += 1;
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        break;
                    };
                    let Message::Text(txt) = msg else {
                        continue;
                    };
                    total_ws_msgs += 1;
                    let Ok(v) = serde_json::from_str::<Value>(&txt) else {
                        continue;
                    };
                    let Some(topic) = v.get("topic").and_then(Value::as_str) else {
                        continue;
                    };
                    let recv_ms = now_ms();

                    if let Some(sym) = topic.strip_prefix("orderbook.200.") {
                        if let Some(st) = states.get_mut(sym) {
                            let is_snap = v.get("type").and_then(Value::as_str) == Some("snapshot");
                            let ts_ms = v
                                .get("cts")
                                .and_then(Value::as_u64)
                                .or_else(|| v.get("ts").and_then(Value::as_u64))
                                .unwrap_or(recv_ms);
                            if let Some(data) = v.get("data") {
                                parse_levels(data.get("b").and_then(Value::as_array), st.inv_tick, &mut tick_bids);
                                parse_levels(data.get("a").and_then(Value::as_array), st.inv_tick, &mut tick_asks);
                                if is_snap {
                                    st.ob_snapshots += 1;
                                } else {
                                    st.ob_deltas += 1;
                                }
                                let stepped = st.hub.on_tick_depth_update(ts_ms, is_snap, &tick_bids, &tick_asks);
                                for arm in &mut st.arms {
                                    arm.on_book_event(ts_ms, &st.hub);
                                }
                                if stepped {
                                    for arm in &mut st.arms {
                                        arm.on_second_grid(&st.hub);
                                    }
                                }
                            }
                        }
                    } else if let Some(sym) = topic.strip_prefix("publicTrade.") {
                        let Some(items) = v.get("data").and_then(Value::as_array) else {
                            continue;
                        };
                        for item in items {
                            let Some(price) = item.get("p").and_then(parse_f64_json) else {
                                continue;
                            };
                            let Some(qty) = item.get("v").and_then(parse_f64_json) else {
                                continue;
                            };
                            let ts_ms = item.get("T").and_then(Value::as_u64).unwrap_or(recv_ms);
                            let is_buyer_maker = item.get("S").and_then(Value::as_str) == Some("Sell");
                            let tr = TargetPublicTrade {
                                ts_ms,
                                price,
                                qty,
                                is_buyer_maker,
                            };

                            if let Some(st) = states.get_mut(sym) {
                                st.trades += 1;
                                for arm in &mut st.arms {
                                    arm.on_trade_event(tr, &st.hub);
                                }
                                if st.hub.on_public_trade(tr) {
                                    for arm in &mut st.arms {
                                        arm.on_second_grid(&st.hub);
                                    }
                                }
                            }
                            if let Some(followers) = lead_routes.get(sym) {
                                for f_sym in followers {
                                    if let Some(st) = states.get_mut(f_sym) {
                                        st.lead_trades += 1;
                                        st.hub.on_lead_trade(ts_ms.saturating_add(2), price, qty, is_buyer_maker);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut per_symbol_reports = Vec::new();
    for (sym, mut st) in states {
        let arms_summary: Vec<MicroTrendArmSummary> = st
            .arms
            .iter_mut()
            .map(|a| a.summary(&st.hub))
            .collect();
        per_symbol_reports.push(json!({
            "symbol": sym,
            "lead_symbol": st.lead_symbol,
            "spec": st.spec,
            "ob_snapshots": st.ob_snapshots,
            "ob_deltas": st.ob_deltas,
            "trades": st.trades,
            "lead_trades": st.lead_trades,
            "grid_secs_elapsed": st.hub.grid_secs_elapsed,
            "final_mid": st.hub.mid_price(),
            "final_vol_1m_bps": st.hub.mean_1m_vol_bps(),
            "arms": arms_summary,
        }));
    }

    let report = json!({
        "schema_version": "monday.bybit_tcn_shadow_paper.v1",
        "mode": "READ_ONLY_PUBLIC_WS_SHADOW_PAPER",
        "model_arch": arch_name,
        "model_weights_path": cli.model_weights,
        "elapsed_secs": started.elapsed().as_secs_f64(),
        "total_ws_msgs": total_ws_msgs,
        "ws_reconnects": ws_reconnects,
        "assumptions": {
            "maker_fee_bps": cli.maker_fee_bps,
            "taker_fee_bps": cli.taker_fee_bps,
            "simulated_order_latency_ms": cli.latency_ms,
            "warmup_secs": cli.warmup_secs,
            "equity_usd": cli.equity_usd,
            "order_clip_usd": cli.order_clip_usd,
        },
        "symbols": per_symbol_reports,
    });

    if let Some(ref out_path) = cli.out {
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(out_path, format!("{}\n", serde_json::to_string_pretty(&report)?))?;
        eprintln!("[SHADOW SAVED] {}", out_path.display());
    } else {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(())
}
