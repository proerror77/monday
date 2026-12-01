//! Governed Pure-Rust Bybit Dual-Horizon Direct Predictive Runner (`Paper` & `LiveSmall`)
//! with Full Order-Intent vs Actual-Fill Append-Only Audit Logging & Active Inventory Protection.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use adapter_bybit_execution::linear_perp_gate::{
    BybitLinearPerpClient, LinearOrderRequest, LinearPerpRuntimeContract, LiveRiskTier,
    ReconciledOpenOrder, VenueReconciledState,
};
use chrono::{TimeZone, Utc};
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use hft_core::Side;
use integration::signing::{BybitCredentials, BybitSigner};
use serde::Serialize;
use serde_json::{json, Value};
use strategy_lob_flow_grid::{
    DesiredMakerOrder, DirectPredConfig, DirectPredSummary, DualHorizonDirectEngine,
    L2DepthUpdate, OneMinBar, TargetPublicTrade,
};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

const DEFAULT_SYMBOLS: &str = "SOLUSDT,XRPUSDT,DOGEUSDT,ADAUSDT,NEARUSDT,1000PEPEUSDT";
const MAX_LIVE_HOLD_MS: u64 = 300_000;
const EMERGENCY_STOP_LOSS_BPS: f64 = 48.0;
const MIN_LIVE_ENTRY_ORDER_LIFE_MS: u64 = 5_000;

#[derive(Parser, Debug)]
#[command(about = "Bybit $100 Dual-Horizon Direct Predictive Maker (Paper & Governed LiveSmall)")]
struct Cli {
    #[arg(long, default_value = "paper")]
    mode: String,
    #[arg(long, default_value = DEFAULT_SYMBOLS)]
    symbols: String,
    #[arg(long, default_value_t = 3600)]
    duration_secs: u64,
    #[arg(long, default_value_t = 100.0)]
    equity_usd: f64,
    #[arg(long)]
    runtime_contract: Option<PathBuf>,
    #[arg(long)]
    emit_contract_to: Option<PathBuf>,
    #[arg(long, default_value = "/opt/bybit-paper/logs/live_audit_events.jsonl")]
    audit_jsonl: PathBuf,
    #[arg(long, default_value = "/opt/bybit-paper/out/HARD_KILL_LATCHED")]
    kill_latch_file: PathBuf,
    #[arg(long, default_value = "/tmp/bybit_direct_pred_report.json")]
    out: PathBuf,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

fn fmt_iso_ms(ts_ms: u64) -> String {
    Utc.timestamp_millis_opt(ts_ms as i64)
        .single()
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| ts_ms.to_string())
}

fn append_audit_jsonl(path: &Path, event: &Value) {
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        if let Ok(line) = serde_json::to_string(event) {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn pf(v: &Value) -> Option<f64> {
    match v {
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

fn mask_key(key: &str) -> String {
    let ch: Vec<char> = key.chars().collect();
    if ch.len() <= 8 {
        "****".into()
    } else {
        let h: String = ch[..4].iter().collect();
        let t: String = ch[ch.len() - 4..].iter().collect();
        format!("{h}...{t}")
    }
}

fn load_env_map() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for candidate in [
        "/opt/bybit-paper/.env.runtime",
        "/opt/bybit-paper/.env.local",
        "/Users/proerror/Documents/monday/.env.local",
    ] {
        if let Ok(txt) = std::fs::read_to_string(candidate) {
            for line in txt.lines() {
                let line = line.trim().strip_prefix("export ").unwrap_or(line.trim());
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    out.insert(
                        k.trim().to_string(),
                        v.trim().trim_matches('"').trim_matches('\'').to_string(),
                    );
                }
            }
            break;
        }
    }
    out
}

fn env_lookup(map: &BTreeMap<String, String>, k: &str) -> Option<String> {
    std::env::var(k)
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| map.get(k).cloned().filter(|s| !s.is_empty()))
}

#[derive(Debug, Clone, Serialize)]
struct InstrumentSpec {
    symbol: String,
    tick_size: f64,
    price_decimals: usize,
    qty_step: f64,
    qty_decimals: usize,
    min_order_qty: f64,
    min_notional_usd: f64,
}

/// Stored audit snapshot of an intended order at the moment we sent it to Bybit.
#[derive(Debug, Clone, Serialize)]
struct PlannedOrderRecord {
    planned_ts_ms: u64,
    planned_ts_iso: String,
    order_id: String,
    client_order_id: String,
    symbol: String,
    planned_side: String,
    reduce_only: bool,
    planned_price: f64,
    planned_qty: f64,
    planned_notional_usd: f64,
    best_bid_at_plan: f64,
    best_ask_at_plan: f64,
    book_placement_pos: String,
    micro_pred_20s_bps: f64,
    trend_pred_3m_bps: f64,
    pos_qty_before: f64,
}

fn classify_book_placement(
    side: Side,
    price: f64,
    bid: f64,
    ask: f64,
    tick: f64,
    ro: bool,
    fronted_wall: bool,
) -> String {
    let wall_tag = if fronted_wall { "[大单墙前垫单]" } else { "" };
    match side {
        Side::Buy => {
            let role = if ro { "平空止盈" } else { "开多进场" };
            if (price - bid).abs() < 0.5 * tick {
                format!("{role}@买一排队(BestBid={bid})")
            } else if price > bid {
                format!("{role}@盘口内抢先买一({price}>Bid={bid})")
            } else {
                let ticks_away = ((bid - price) / tick).round() as i64;
                format!("{role}@买一外第{ticks_away}档{wall_tag}({price})")
            }
        }
        Side::Sell => {
            let role = if ro { "平多止盈" } else { "开空进场" };
            if (price - ask).abs() < 0.5 * tick {
                format!("{role}@卖一排队(BestAsk={ask})")
            } else if price < ask {
                format!("{role}@盘口内抢先卖一({price}<Ask={ask})")
            } else {
                let ticks_away = ((price - ask) / tick).round() as i64;
                format!("{role}@卖一外第{ticks_away}档{wall_tag}({price})")
            }
        }
    }
}

fn decimals_from_step_str(s: &str) -> usize {
    let s = s.trim().trim_end_matches('0');
    match s.split_once('.') {
        Some((_, frac)) => frac.len(),
        None => 0,
    }
}

async fn fetch_instrument(http: &reqwest::Client, base: &str, sym: &str) -> Result<InstrumentSpec, String> {
    let url = format!("{base}/v5/market/instruments-info?category=linear&symbol={sym}");
    let v: Value = http
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("instruments-info {sym}: {}", e.without_url()))?
        .json()
        .await
        .map_err(|e| format!("instruments-info json {sym}: {e}"))?;
    let item = v
        .pointer("/result/list/0")
        .ok_or_else(|| format!("missing instrument {sym}"))?;
    let tick_s = item
        .pointer("/priceFilter/tickSize")
        .and_then(|x| x.as_str())
        .ok_or_else(|| format!("{sym}: missing tickSize"))?;
    let step_s = item
        .pointer("/lotSizeFilter/qtyStep")
        .and_then(|x| x.as_str())
        .ok_or_else(|| format!("{sym}: missing qtyStep"))?;
    let tick = tick_s.parse::<f64>().map_err(|e| e.to_string())?;
    let step = step_s.parse::<f64>().map_err(|e| e.to_string())?;
    let min_qty = item
        .pointer("/lotSizeFilter/minOrderQty")
        .and_then(pf)
        .ok_or_else(|| format!("{sym}: missing minOrderQty"))?;
    let min_notional = item
        .pointer("/lotSizeFilter/minNotionalValue")
        .and_then(pf)
        .unwrap_or(5.0);
    Ok(InstrumentSpec {
        symbol: sym.to_string(),
        tick_size: tick,
        price_decimals: decimals_from_step_str(tick_s),
        qty_step: step,
        qty_decimals: decimals_from_step_str(step_s),
        min_order_qty: min_qty,
        min_notional_usd: min_notional,
    })
}

async fn fetch_historical_1m_klines(
    http: &reqwest::Client,
    base: &str,
    sym: &str,
) -> Result<Vec<OneMinBar>, String> {
    let url = format!("{base}/v5/market/kline?category=linear&symbol={sym}&interval=1&limit=360");
    let v: Value = http
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("kline {sym}: {}", e.without_url()))?
        .json()
        .await
        .map_err(|e| format!("kline json {sym}: {e}"))?;
    let arr = v["result"]["list"]
        .as_array()
        .ok_or_else(|| format!("kline {sym}: missing list"))?;
    let mut bars = Vec::with_capacity(arr.len());
    for row in arr {
        let Some(r) = row.as_array() else { continue };
        if r.len() < 7 {
            continue;
        }
        let (Some(ts), Some(o), Some(h), Some(l), Some(c), Some(turn)) = (
            r[0].as_str().and_then(|s| s.parse::<u64>().ok()),
            pf(&r[1]),
            pf(&r[2]),
            pf(&r[3]),
            pf(&r[4]),
            pf(&r[6]),
        ) else {
            continue;
        };
        bars.push(OneMinBar {
            start_ms: ts,
            open: o,
            high: h,
            low: l,
            close: c,
            turnover_usd: turn,
        });
    }
    bars.sort_by_key(|b| b.start_ms);
    if bars.len() > 1 {
        bars.pop();
    }
    Ok(bars)
}

async fn fetch_account_maker_fees(
    http: &reqwest::Client,
    base: &str,
    creds: &BybitCredentials,
) -> Result<BTreeMap<String, (f64, f64)>, String> {
    let signer = BybitSigner::new(creds.clone());
    let path = "/v5/account/fee-rate";
    let query = "category=linear";
    let headers = signer.generate_headers("GET", path, query, None);
    let mut req = http.get(format!("{base}{path}?{query}"));
    for (k, v) in &headers {
        req = req.header(k, v);
    }
    let v: Value = req
        .send()
        .await
        .map_err(|e| format!("fee-rate: {}", e.without_url()))?
        .json()
        .await
        .map_err(|e| format!("fee-rate json: {e}"))?;
    let mut out = BTreeMap::new();
    if let Some(arr) = v["result"]["list"].as_array() {
        for item in arr {
            if let (Some(s), Some(m), Some(t)) = (
                item.get("symbol").and_then(|x| x.as_str()),
                item.get("makerFeeRate").and_then(pf),
                item.get("takerFeeRate").and_then(pf),
            ) {
                out.insert(s.to_string(), (m * 10_000.0, t * 10_000.0));
            }
        }
    }
    Ok(out)
}

enum StreamEv {
    Depth(String, L2DepthUpdate),
    Trade(String, TargetPublicTrade),
}

#[derive(Default)]
struct WsCounters {
    ws_msgs: AtomicU64,
    depth_updates: AtomicU64,
    public_trades: AtomicU64,
}

async fn run_bybit_l50_ws_once(
    symbols: &[String],
    tx: &mpsc::UnboundedSender<StreamEv>,
    counters: &WsCounters,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<(), String> {
    let url = "wss://stream.bybit.com/v5/public/linear";
    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(12), tokio_tungstenite::connect_async(url))
        .await
        .map_err(|_| "bybit ws connect timeout".to_string())?
        .map_err(|e| format!("bybit ws connect: {e}"))?;
    let args: Vec<String> = symbols
        .iter()
        .flat_map(|s| [format!("orderbook.50.{s}"), format!("publicTrade.{s}")])
        .collect();
    ws.send(Message::Text(json!({"op": "subscribe", "args": args}).to_string().into()))
        .await
        .map_err(|e| format!("bybit ws subscribe: {e}"))?;

    let mut ping_iv = tokio::time::interval(Duration::from_secs(20));
    ping_iv.tick().await;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Ok(());
        }
        let msg = tokio::select! {
            _ = tokio::time::sleep(rem.min(Duration::from_millis(500))) => {
                if Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                continue;
            }
            _ = ping_iv.tick() => {
                ws.send(Message::Text(json!({"op": "ping"}).to_string().into()))
                    .await
                    .map_err(|e| format!("bybit ws ping: {e}"))?;
                continue;
            }
            m = ws.next() => match m {
                None => return Err("bybit ws EOF".into()),
                Some(Err(e)) => return Err(format!("bybit ws read: {e}")),
                Some(Ok(m)) => m,
            }
        };
        match msg {
            Message::Text(txt) => {
                counters.ws_msgs.fetch_add(1, Ordering::Relaxed);
                let ts = now_ms();
                let Ok(v) = serde_json::from_str::<Value>(txt.as_str()) else {
                    continue;
                };
                let Some(topic) = v.get("topic").and_then(|t| t.as_str()) else {
                    continue;
                };
                let Some(data) = v.get("data") else { continue };
                if let Some(sym) = topic.strip_prefix("orderbook.50.") {
                    let is_snap = v.get("type").and_then(|t| t.as_str()) == Some("snapshot");
                    let parse_side = |key: &str| -> Vec<(f64, f64)> {
                        data.get(key)
                            .and_then(|x| x.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|lvl| {
                                        Some((lvl.get(0).and_then(pf)?, lvl.get(1).and_then(pf)?))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default()
                    };
                    let bids = parse_side("b");
                    let asks = parse_side("a");
                    if !bids.is_empty() || !asks.is_empty() {
                        counters.depth_updates.fetch_add(1, Ordering::Relaxed);
                        let _ = tx.send(StreamEv::Depth(
                            sym.to_string(),
                            L2DepthUpdate {
                                ts_ms: ts,
                                is_snapshot: is_snap,
                                bids,
                                asks,
                            },
                        ));
                    }
                } else if let Some(sym) = topic.strip_prefix("publicTrade.") {
                    let Some(arr) = data.as_array() else { continue };
                    for t in arr {
                        let (Some(p), Some(q), Some(s)) = (
                            t.get("p").and_then(pf),
                            t.get("v").and_then(pf),
                            t.get("S").and_then(|x| x.as_str()),
                        ) else {
                            continue;
                        };
                        counters.public_trades.fetch_add(1, Ordering::Relaxed);
                        let _ = tx.send(StreamEv::Trade(
                            sym.to_string(),
                            TargetPublicTrade {
                                ts_ms: ts,
                                price: p,
                                qty: q,
                                is_buyer_maker: s.eq_ignore_ascii_case("Sell"),
                            },
                        ));
                    }
                }
            }
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Message::Close(_) => return Err("bybit ws close".into()),
            _ => {}
        }
    }
}

async fn bybit_l50_ws_loop(
    symbols: Vec<String>,
    tx: mpsc::UnboundedSender<StreamEv>,
    counters: Arc<WsCounters>,
    deadline: Instant,
    stop: Arc<AtomicBool>,
) -> Vec<String> {
    let mut drops = Vec::new();
    while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
        if let Err(e) = run_bybit_l50_ws_once(&symbols, &tx, &counters, deadline, &stop).await {
            drops.push(e);
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
    }
    drops
}

fn format_decimal(val: f64, decimals: usize) -> String {
    format!("{:.prec$}", val, prec = decimals)
}

#[allow(clippy::too_many_arguments)]
async fn sync_live_symbol_orders(
    client: &BybitLinearPerpClient,
    venue_state: &mut VenueReconciledState,
    spec: &InstrumentSpec,
    bbo: Option<(f64, f64, f64, f64)>,
    preds_bps: (f64, f64, f64),
    atr_tp_bps: (f64, f64),
    desired_bid: Option<DesiredMakerOrder>,
    desired_ask: Option<DesiredMakerOrder>,
    audit_path: &Path,
    planned_by_oid: &mut HashMap<String, PlannedOrderRecord>,
    planned_by_cid: &mut HashMap<String, PlannedOrderRecord>,
    live_seq: &mut u64,
    orders_submitted: &mut u64,
    orders_cancelled: &mut u64,
    gate_rejects: &mut Vec<String>,
) {
    let (best_bid, _, best_ask, _) = bbo.unwrap_or((0.0, 0.0, 0.0, 0.0));
    let pos_before = venue_state
        .positions
        .get(&spec.symbol)
        .map(|p| p.signed_qty)
        .unwrap_or(0.0);

    for (side, desired) in [(Side::Buy, desired_bid), (Side::Sell, desired_ask)] {
        let existing: Vec<_> = venue_state
            .open_orders
            .iter()
            .filter(|o| o.symbol == spec.symbol && o.side == side)
            .cloned()
            .collect();
        match desired {
            None => {
                for o in existing {
                    let now_t = now_ms();
                    let age_ms = planned_by_oid
                        .get(&o.order_id)
                        .map(|p| now_t.saturating_sub(p.planned_ts_ms))
                        .unwrap_or(MIN_LIVE_ENTRY_ORDER_LIFE_MS);
                    let urgent_adverse = match side {
                        Side::Buy => preds_bps.0 <= -4.0 || preds_bps.1 <= 0.0,
                        Side::Sell => preds_bps.0 >= 4.0 || preds_bps.1 >= 0.0,
                    };
                    if !o.reduce_only && age_ms < MIN_LIVE_ENTRY_ORDER_LIFE_MS && !urgent_adverse {
                        continue;
                    }
                    if client.cancel_single_order(&spec.symbol, &o.order_id).await.is_ok() {
                        *orders_cancelled += 1;
                        let ts = now_ms();
                        let ev = json!({
                            "event": "ORDER_CANCELLED",
                            "ts_ms": ts,
                            "ts_iso": fmt_iso_ms(ts),
                            "symbol": spec.symbol,
                            "side": format!("{side:?}"),
                            "cancelled_price": o.price,
                            "cancelled_qty": o.leaves_qty,
                            "order_id": o.order_id,
                            "reason": "SIGNAL_DECAY_OR_FILTER_VETO",
                        });
                        append_audit_jsonl(audit_path, &ev);
                        eprintln!(
                            "[AUDIT][撤单] {} {} {:?} @ {} qty={} oid={} (信号衰减/风控撤单)",
                            fmt_iso_ms(ts), spec.symbol, side, o.price, o.leaves_qty, o.order_id
                        );
                        venue_state.open_orders.retain(|x| x.order_id != o.order_id);
                    }
                }
            }
            Some(d) => {
                let price_diff_bps = if d.price > 0.0 && existing.len() == 1 {
                    (existing[0].price - d.price).abs() / d.price * 10_000.0
                } else {
                    999.0
                };
                let deadband_bps = if d.reduce_only { 0.8 } else { 2.4 };
                if existing.len() == 1
                    && existing[0].reduce_only == d.reduce_only
                    && ((existing[0].price - d.price).abs() < 0.5 * spec.tick_size
                        || price_diff_bps < deadband_bps)
                {
                    continue;
                }
                if existing.len() == 1 && existing[0].reduce_only == d.reduce_only {
                    let age_ms = planned_by_oid
                        .get(&existing[0].order_id)
                        .map(|p| now_ms().saturating_sub(p.planned_ts_ms))
                        .unwrap_or(MIN_LIVE_ENTRY_ORDER_LIFE_MS);
                    if age_ms < 4_000 {
                        continue;
                    }
                }
                for o in existing {
                    if client.cancel_single_order(&spec.symbol, &o.order_id).await.is_ok() {
                        *orders_cancelled += 1;
                        venue_state.open_orders.retain(|x| x.order_id != o.order_id);
                    }
                }
                // Cap concurrent non-reduceOnly resting orders + open positions to <= 4 ($60 total cap)
                let active_entries = venue_state
                    .open_orders
                    .iter()
                    .filter(|o| !o.reduce_only)
                    .count();
                if !d.reduce_only && active_entries + venue_state.positions.len() >= 4 {
                    continue;
                }
                *live_seq += 1;
                let ts = now_ms();
                let cid = format!(
                    "mdp-{}-{}-{}",
                    spec.symbol.to_ascii_lowercase(),
                    ts % 1_000_000,
                    *live_seq
                );
                let price_str = format_decimal(d.price, spec.price_decimals);
                let qty_str = format_decimal(d.qty, spec.qty_decimals);
                let placement_pos = classify_book_placement(
                    side,
                    d.price,
                    best_bid,
                    best_ask,
                    spec.tick_size,
                    d.reduce_only,
                    d.fronted_wall,
                );
                let req = LinearOrderRequest {
                    symbol: spec.symbol.clone(),
                    side,
                    price: d.price,
                    qty: d.qty,
                    price_str: price_str.clone(),
                    qty_str: qty_str.clone(),
                    reduce_only: d.reduce_only,
                    client_order_id: cid.clone(),
                    now_us: now_us(),
                };
                match client.submit_governed_post_only_order(venue_state, &req).await {
                    Ok(oid) => {
                        *orders_submitted += 1;
                        let rec = PlannedOrderRecord {
                            planned_ts_ms: ts,
                            planned_ts_iso: fmt_iso_ms(ts),
                            order_id: oid.clone(),
                            client_order_id: cid.clone(),
                            symbol: spec.symbol.clone(),
                            planned_side: format!("{side:?}"),
                            reduce_only: d.reduce_only,
                            planned_price: d.price,
                            planned_qty: d.qty,
                            planned_notional_usd: d.price * d.qty,
                            best_bid_at_plan: best_bid,
                            best_ask_at_plan: best_ask,
                            book_placement_pos: placement_pos.clone(),
                            micro_pred_20s_bps: preds_bps.0,
                            trend_pred_3m_bps: preds_bps.1,
                            pos_qty_before: pos_before,
                        };
                        let ev = json!({
                            "event": "ORDER_PLACED",
                            "plan": &rec,
                            "portfolio_exposure_usd": venue_state.total_exposure_usd(),
                            "equity_usd": venue_state.current_equity_usd,
                        });
                        append_audit_jsonl(audit_path, &ev);
                        eprintln!(
                            "[AUDIT][预挂单成功] {} | {} | 方向={:?}(只减仓={}) | 预计挂价={} 数量={}(${:.2}) | 位置={} | 趋势预测10m={:+.2}bps 盘口择时30s={:+.2}bps ATR5m={:.1}bps 目标TP={:.1}bps | 挂前持仓={} | oid={}",
                            rec.planned_ts_iso,
                            rec.symbol,
                            side,
                            d.reduce_only,
                            price_str,
                            qty_str,
                            rec.planned_notional_usd,
                            placement_pos,
                            preds_bps.1,
                            preds_bps.0,
                            atr_tp_bps.0,
                            atr_tp_bps.1,
                            pos_before,
                            oid
                        );
                        planned_by_oid.insert(oid.clone(), rec.clone());
                        planned_by_cid.insert(cid.clone(), rec);
                        // Immediately record in local open_orders cache so next 1s tick never double-places!
                        venue_state.open_orders.push(ReconciledOpenOrder {
                            order_id: oid,
                            order_link_id: cid,
                            symbol: spec.symbol.clone(),
                            side,
                            price: d.price,
                            qty: d.qty,
                            leaves_qty: d.qty,
                            reduce_only: d.reduce_only,
                        });
                    }
                    Err(e) => {
                        let ev = json!({
                            "event": "ORDER_REJECTED_OR_SKIPPED",
                            "ts_ms": ts,
                            "ts_iso": fmt_iso_ms(ts),
                            "symbol": spec.symbol,
                            "intended_side": format!("{side:?}"),
                            "reduce_only": d.reduce_only,
                            "intended_price": d.price,
                            "intended_qty": d.qty,
                            "placement_pos": placement_pos,
                            "reason": e,
                        });
                        append_audit_jsonl(audit_path, &ev);
                        if gate_rejects.len() < 40 {
                            gate_rejects.push(format!("{}: {e}", spec.symbol));
                        }
                    }
                }
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if let Some(path) = &cli.emit_contract_to {
        let c = LinearPerpRuntimeContract::default_100usd_crypto_contract();
        let sha = c.contract_sha256()?;
        if let Some(p) = path.parent() {
            if !p.as_os_str().is_empty() {
                std::fs::create_dir_all(p)?;
            }
        }
        std::fs::write(path, format!("{}\n", serde_json::to_string_pretty(&c)?))?;
        println!("CONTRACT_PATH={}", path.display());
        println!("CONTRACT_SHA256={sha}");
        return Ok(());
    }

    let is_live_small = match cli.mode.as_str() {
        "paper" => false,
        "live-small" => true,
        other => return Err(format!("unsupported --mode `{other}`").into()),
    };

    if is_live_small && cli.kill_latch_file.exists() {
        eprintln!(
            "[direct-pred] HARD_KILL_LATCHED file exists at {} — refusing to start live orders until manually reviewed!",
            cli.kill_latch_file.display()
        );
        return Ok(());
    }

    let env_map = load_env_map();
    let base_url = env_lookup(&env_map, "BYBIT_REST_URL")
        .unwrap_or_else(|| "https://api.bybit.com".to_string());
    let api_key = env_lookup(&env_map, "BYBIT_API_KEY");
    let api_secret = env_lookup(&env_map, "BYBIT_API_SECRET")
        .or_else(|| env_lookup(&env_map, "BYBIT_SECRET"));
    let creds = match (api_key, api_secret) {
        (Some(k), Some(s)) => Some(BybitCredentials::new(k, s)),
        _ => None,
    };
    let key_masked = creds.as_ref().map(|c| mask_key(&c.api_key));

    let mut live_client: Option<Arc<BybitLinearPerpClient>> = None;
    let mut contract_sha_verified: Option<String> = None;
    if is_live_small {
        let exec_mode = env_lookup(&env_map, "HFT_EXECUTION_MODE").unwrap_or_default();
        let live_flag = env_lookup(&env_map, "BYBIT_LIVE_ENABLED").unwrap_or_default();
        if exec_mode != "LiveSmall" || live_flag != "true" {
            return Err("LiveSmall blocked: requires HFT_EXECUTION_MODE=LiveSmall and BYBIT_LIVE_ENABLED=true".into());
        }
        let contract_path = cli
            .runtime_contract
            .as_ref()
            .ok_or("LiveSmall blocked: --runtime-contract <path> is required")?;
        let raw = std::fs::read_to_string(contract_path)?;
        let contract: LinearPerpRuntimeContract = serde_json::from_str(&raw)?;
        let actual_sha = contract.contract_sha256()?;
        let expected_sha = env_lookup(&env_map, "BYBIT_LIVE_SMALL_CONTRACT_SHA256")
            .ok_or("LiveSmall blocked: BYBIT_LIVE_SMALL_CONTRACT_SHA256 env var is required")?;
        if actual_sha != expected_sha.trim() {
            return Err(format!(
                "LiveSmall blocked: contract SHA-256 mismatch (actual {actual_sha} != expected {expected_sha})"
            )
            .into());
        }
        let cr = creds
            .clone()
            .ok_or("LiveSmall blocked: BYBIT_API_KEY / BYBIT_API_SECRET missing")?;
        contract_sha_verified = Some(actual_sha);
        live_client = Some(Arc::new(BybitLinearPerpClient::new(contract, cr, &base_url)?));
    }

    let symbols: Vec<String> = cli
        .symbols
        .split(',')
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let mut specs = BTreeMap::new();
    for s in &symbols {
        let sp = fetch_instrument(&http, &base_url, s).await?;
        specs.insert(s.clone(), sp);
    }
    let fees = if let Some(cr) = &creds {
        fetch_account_maker_fees(&http, &base_url, cr).await.unwrap_or_default()
    } else {
        BTreeMap::new()
    };

    let mut engines = BTreeMap::new();
    for s in &symbols {
        let sp = &specs[s];
        let mut cfg = DirectPredConfig::mainstream_crypto_100usd(
            s.clone(),
            sp.tick_size,
            sp.qty_step,
            sp.min_order_qty,
            sp.min_notional_usd,
        );
        cfg.equity_usd = cli.equity_usd;
        if let Some(&(m_bps, _)) = fees.get(s) {
            cfg.maker_fee_bps = m_bps;
        }
        cfg.validate()?;
        let mut eng = DualHorizonDirectEngine::new(cfg);
        eng.set_live_external_execution(is_live_small);
        let bars = fetch_historical_1m_klines(&http, &base_url, s).await.unwrap_or_default();
        eng.seed_historical_klines(bars);
        engines.insert(s.clone(), eng);
    }

    // Arm Ctrl-C / SIGTERM cleanup BEFORE any live mutation
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop_sig = stop.clone();
        let cl_sig = live_client.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("sigterm handler");
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {},
                    _ = sigterm.recv() => {},
                }
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
            }
            stop_sig.store(true, Ordering::SeqCst);
            if let Some(c) = cl_sig {
                let _ = c.cancel_all_linear_orders().await;
            }
        });
    }

    let session_start_ms = now_ms();
    let mut seen_exec_ids: HashSet<String> = HashSet::new();
    let mut planned_by_oid: HashMap<String, PlannedOrderRecord> = HashMap::new();
    let mut planned_by_cid: HashMap<String, PlannedOrderRecord> = HashMap::new();
    let mut pos_first_seen_ms: HashMap<String, u64> = HashMap::new();
    let mut venue_state = VenueReconciledState::default();

    if let Some(client) = &live_client {
        let _ = client.cancel_all_linear_orders().await?;
        let _ = client.arm_dcp_deadman_switch().await;
        for s in &symbols {
            client.initialize_symbol_1x(s).await?;
        }
        // Pre-seed seen_exec_ids so historical fills from prior days are not re-logged
        if let Ok(prior_execs) = client.fetch_recent_executions().await {
            for ex in prior_execs {
                seen_exec_ids.insert(ex.exec_id);
            }
        }
        client.reconcile_state(&mut venue_state, session_start_ms).await?;
        if venue_state.current_equity_usd < 80.0 || venue_state.current_equity_usd > 125.0 {
            return Err(format!(
                "LiveSmall blocked: reconciled account equity ${:.2} outside $100 isolated band [$80, $125]",
                venue_state.current_equity_usd
            )
            .into());
        }
        let boot_ev = json!({
            "event": "SESSION_START_RECONCILED",
            "ts_ms": session_start_ms,
            "ts_iso": fmt_iso_ms(session_start_ms),
            "mode": "live-small",
            "contract_sha256": &contract_sha_verified,
            "anchor_equity_usd": venue_state.anchor_equity_usd,
            "available_balance_usd": venue_state.available_balance_usd,
            "max_order_usd": client.contract().max_order_notional_usd,
            "max_symbol_exposure_usd": client.contract().max_symbol_exposure_usd,
            "max_total_exposure_usd": client.contract().max_total_exposure_usd,
            "hard_kill_loss_usd": client.contract().tier3_hard_kill_loss_usd,
        });
        append_audit_jsonl(&cli.audit_jsonl, &boot_ev);
        eprintln!(
            "[AUDIT][实盘启动基线] {} | 初始权益=${:.4} 可用=${:.4} | 单笔上限=${} 单币上限=${} 总敞口上限=${} 硬止损=-${}",
            fmt_iso_ms(session_start_ms),
            venue_state.current_equity_usd,
            venue_state.available_balance_usd,
            client.contract().max_order_notional_usd,
            client.contract().max_symbol_exposure_usd,
            client.contract().max_total_exposure_usd,
            client.contract().tier3_hard_kill_loss_usd,
        );
    }

    let counters = Arc::new(WsCounters::default());
    let (tx, mut rx) = mpsc::unbounded_channel::<StreamEv>();
    let deadline = Instant::now() + Duration::from_secs(cli.duration_secs);
    let ws_handle = tokio::spawn(bybit_l50_ws_loop(
        symbols.clone(),
        tx,
        counters.clone(),
        deadline,
        stop.clone(),
    ));

    let mut last_log = Instant::now();
    let mut last_reconcile = Instant::now();
    let mut last_live_sync = Instant::now();
    let mut paper_peak = 0.0_f64;
    let mut paper_max_dd = 0.0_f64;
    let mut paper_tier = LiveRiskTier::Normal;
    let mut live_seq = 0_u64;
    let mut live_orders_submitted = 0_u64;
    let mut live_orders_cancelled = 0_u64;
    let mut real_fills_logged = 0_u64;
    let mut emergency_flattens = 0_u64;
    let mut live_gate_rejects = Vec::new();
    let mut errors = Vec::new();

    loop {
        if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
            break;
        }
        let ev = tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(200)) => None,
            m = rx.recv() => match m {
                Some(e) => Some(e),
                None => break,
            }
        };
        if let Some(ev) = ev {
            match ev {
                StreamEv::Depth(sym, upd) => {
                    if let Some(e) = engines.get_mut(&sym) {
                        e.on_depth_update(&upd);
                    }
                }
                StreamEv::Trade(sym, tr) => {
                    if let Some(e) = engines.get_mut(&sym) {
                        e.on_public_trade(tr);
                    }
                }
            }
        }

        if !is_live_small {
            let port_net: f64 = engines.values().map(|e| e.net_pnl_usd()).sum();
            paper_peak = paper_peak.max(port_net);
            paper_max_dd = paper_max_dd.max(paper_peak - port_net);
            let loss = (-port_net).max(paper_peak - port_net);
            let new_tier = if loss >= 0.15 * cli.equity_usd {
                LiveRiskTier::HardKill15Pct
            } else if loss >= 0.10 * cli.equity_usd {
                LiveRiskTier::ReduceOnly10Pct
            } else if loss >= 0.05 * cli.equity_usd {
                LiveRiskTier::Warn5Pct
            } else {
                LiveRiskTier::Normal
            };
            if new_tier != paper_tier {
                paper_tier = new_tier;
                let (scale, ro) = match new_tier {
                    LiveRiskTier::Normal => (1.0, false),
                    LiveRiskTier::Warn5Pct => (0.5, false),
                    LiveRiskTier::ReduceOnly10Pct => (0.5, true),
                    LiveRiskTier::HardKill15Pct => (0.0, true),
                };
                let ts = now_ms();
                for e in engines.values_mut() {
                    e.set_portfolio_risk_controls(scale, ro, ts);
                }
                if new_tier == LiveRiskTier::HardKill15Pct {
                    break;
                }
            }
        } else if let Some(client) = &live_client {
            if last_reconcile.elapsed() >= Duration::from_millis(2_000) {
                last_reconcile = Instant::now();
                let ts = now_ms();
                if let Err(e) = client.reconcile_state(&mut venue_state, ts).await {
                    errors.push(format!("reconcile: {e}"));
                } else {
                    // 1. Poll actual exchange fills & match against planned order audit!
                    if let Ok(execs) = client.fetch_recent_executions().await {
                        for ex in execs.into_iter().rev() {
                            if seen_exec_ids.contains(&ex.exec_id) {
                                continue;
                            }
                            seen_exec_ids.insert(ex.exec_id.clone());
                            if ex.exec_time_ms + 5_000 < session_start_ms {
                                continue;
                            }
                            real_fills_logged += 1;
                            let plan = planned_by_oid
                                .get(&ex.order_id)
                                .or_else(|| planned_by_cid.get(&ex.order_link_id));
                            let price_diff_bps = plan
                                .map(|p| (ex.exec_price / p.planned_price - 1.0) * 10_000.0)
                                .unwrap_or(0.0);
                            let wait_ms = plan
                                .map(|p| ex.exec_time_ms.saturating_sub(p.planned_ts_ms))
                                .unwrap_or(0);
                            let cur_pos = venue_state.positions.get(&ex.symbol);
                            let fill_ev = json!({
                                "event": "ACTUAL_EXCHANGE_FILL",
                                "fill_ts_ms": ex.exec_time_ms,
                                "fill_ts_iso": fmt_iso_ms(ex.exec_time_ms),
                                "exec_id": ex.exec_id,
                                "order_id": ex.order_id,
                                "client_order_id": ex.order_link_id,
                                "symbol": ex.symbol,
                                "actual_side": ex.side,
                                "actual_exec_price": ex.exec_price,
                                "actual_exec_qty": ex.exec_qty,
                                "actual_exec_value_usd": ex.exec_value_usd,
                                "actual_fee_usd": ex.exec_fee_usd,
                                "is_maker": ex.is_maker,
                                "queue_wait_ms": wait_ms,
                                "price_vs_planned_bps": price_diff_bps,
                                "planned_order": plan,
                                "reconciled_position_after": cur_pos,
                                "total_portfolio_exposure_usd": venue_state.total_exposure_usd(),
                                "current_equity_usd": venue_state.current_equity_usd,
                                "session_pnl_usd": venue_state.session_pnl_usd,
                            });
                            append_audit_jsonl(&cli.audit_jsonl, &fill_ev);
                            eprintln!(
                                "[AUDIT][实际成交] {} | {} {} | 预计挂单={:?}@{}({}) -> 实际成交价={} 成交量={}(${:.2}) 偏差={:+.2}bps 排队={}ms Maker={} 手续费=${:.4} | 成交后持仓={:.4} 总敞口=${:.2} 账户盈亏=${:+.4}",
                                fmt_iso_ms(ex.exec_time_ms),
                                ex.symbol,
                                ex.side,
                                plan.map(|p| p.planned_side.as_str()).unwrap_or("?"),
                                plan.map(|p| p.planned_price).unwrap_or(0.0),
                                plan.map(|p| p.book_placement_pos.as_str()).unwrap_or("?"),
                                ex.exec_price,
                                ex.exec_qty,
                                ex.exec_value_usd,
                                price_diff_bps,
                                wait_ms,
                                ex.is_maker,
                                ex.exec_fee_usd,
                                cur_pos.map(|p| p.signed_qty).unwrap_or(0.0),
                                venue_state.total_exposure_usd(),
                                venue_state.session_pnl_usd,
                            );
                        }
                    }

                    // 2. Sync exchange positions + enforce active inventory unstuck (>180s or -25bps)
                    for s in &symbols {
                        if let Some(pos) = venue_state.positions.get(s).cloned() {
                            let t0 = *pos_first_seen_ms.entry(s.clone()).or_insert(ts);
                            let age_ms = ts.saturating_sub(t0);
                            let upnl_bps = if pos.avg_entry_price > 0.0 && pos.mark_price > 0.0 {
                                pos.signed_qty.signum()
                                    * (pos.mark_price / pos.avg_entry_price - 1.0)
                                    * 10_000.0
                            } else {
                                0.0
                            };
                            if age_ms >= MAX_LIVE_HOLD_MS || upnl_bps <= -EMERGENCY_STOP_LOSS_BPS {
                                let close_side = if pos.signed_qty > 0.0 {
                                    Side::Sell
                                } else {
                                    Side::Buy
                                };
                                let sp = &specs[s];
                                let q_str = format_decimal(pos.signed_qty.abs(), sp.qty_decimals);
                                for o in venue_state
                                    .open_orders
                                    .iter()
                                    .filter(|o| &o.symbol == s)
                                    .cloned()
                                    .collect::<Vec<_>>()
                                {
                                    let _ = client.cancel_single_order(s, &o.order_id).await;
                                }
                                let cid = format!("emerg-{}-{}", s.to_ascii_lowercase(), ts % 1_000_000);
                                if let Ok(oid) = client
                                    .submit_emergency_reduce_only_ioc(s, close_side, &q_str, &cid)
                                    .await
                                {
                                    emergency_flattens += 1;
                                    pos_first_seen_ms.remove(s);
                                    let emerg_rec = PlannedOrderRecord {
                                        planned_ts_ms: ts,
                                        planned_ts_iso: fmt_iso_ms(ts),
                                        order_id: oid.clone(),
                                        client_order_id: cid.clone(),
                                        symbol: s.clone(),
                                        planned_side: format!("{close_side:?}"),
                                        reduce_only: true,
                                        planned_price: pos.mark_price,
                                        planned_qty: pos.signed_qty.abs(),
                                        planned_notional_usd: pos.mark_price * pos.signed_qty.abs(),
                                        best_bid_at_plan: pos.mark_price,
                                        best_ask_at_plan: pos.mark_price,
                                        book_placement_pos: format!(
                                            "灾难风控/25m超时IOC只减仓(持仓{}s,浮盈{:+.1}bps)",
                                            age_ms / 1000,
                                            upnl_bps
                                        ),
                                        micro_pred_20s_bps: 0.0,
                                        trend_pred_3m_bps: 0.0,
                                        pos_qty_before: pos.signed_qty,
                                    };
                                    planned_by_oid.insert(oid.clone(), emerg_rec.clone());
                                    planned_by_cid.insert(cid, emerg_rec);
                                    let ev = json!({
                                        "event": "INVENTORY_EMERGENCY_FLATTEN",
                                        "ts_ms": ts,
                                        "ts_iso": fmt_iso_ms(ts),
                                        "symbol": s,
                                        "close_side": format!("{close_side:?}"),
                                        "qty": q_str,
                                        "hold_age_ms": age_ms,
                                        "unrealized_bps": upnl_bps,
                                        "order_id": oid,
                                    });
                                    append_audit_jsonl(&cli.audit_jsonl, &ev);
                                    eprintln!(
                                        "[AUDIT][库存超时/止损强平] {} | {} {:?} qty={} | 持仓时长={}s 浮盈={:+.2}bps -> IOC只减仓单 oid={}",
                                        fmt_iso_ms(ts), s, close_side, q_str, age_ms / 1000, upnl_bps, oid
                                    );
                                }
                            }
                        } else {
                            pos_first_seen_ms.remove(s);
                        }

                        let (sq, avg) = venue_state
                            .positions
                            .get(s)
                            .map(|p| (p.signed_qty, p.avg_entry_price))
                            .unwrap_or((0.0, 0.0));
                        if let Some(eng) = engines.get_mut(s) {
                            eng.reconcile_exchange_position(sq, avg, ts);
                            eng.set_portfolio_risk_controls(
                                venue_state.clip_scale(),
                                venue_state.tier >= LiveRiskTier::ReduceOnly10Pct,
                                ts,
                            );
                        }
                    }

                    // 3. Hard -15% (-$15) daily stop latch + flatten all positions + permanent stop
                    if venue_state.hard_kill_latched {
                        let _ = client.cancel_all_linear_orders().await;
                        for (s, pos) in &venue_state.positions {
                            let close_side = if pos.signed_qty > 0.0 {
                                Side::Sell
                            } else {
                                Side::Buy
                            };
                            let q_str = format_decimal(pos.signed_qty.abs(), specs[s].qty_decimals);
                            let cid = format!("kill-{}-{}", s.to_ascii_lowercase(), ts % 100_000);
                            let _ = client
                                .submit_emergency_reduce_only_ioc(s, close_side, &q_str, &cid)
                                .await;
                        }
                        let latch = json!({
                            "event": "HARD_KILL_15PCT_LATCHED",
                            "ts_ms": ts,
                            "ts_iso": fmt_iso_ms(ts),
                            "anchor_equity_usd": venue_state.anchor_equity_usd,
                            "current_equity_usd": venue_state.current_equity_usd,
                            "max_drawdown_usd": venue_state.max_drawdown_usd,
                        });
                        append_audit_jsonl(&cli.audit_jsonl, &latch);
                        let _ = std::fs::write(&cli.kill_latch_file, serde_json::to_string_pretty(&latch)?);
                        eprintln!("[AUDIT][硬熔断停机] 触发 -$15 (-15%) 日亏损红线，已全撤并清空全部持仓，写入永久锁死文件！");
                        break;
                    }
                }
            }

            if last_live_sync.elapsed() >= Duration::from_millis(1_000) && !venue_state.hard_kill_latched {
                last_live_sync = Instant::now();
                let mut ranked_syms = symbols.clone();
                ranked_syms.sort_by(|a, b| {
                    let pa = venue_state.positions.contains_key(a) as u8;
                    let pb = venue_state.positions.contains_key(b) as u8;
                    let ca = engines[a].latest_predictions_bps().2.abs();
                    let cb = engines[b].latest_predictions_bps().2.abs();
                    pb.cmp(&pa).then_with(|| cb.total_cmp(&ca))
                });
                for s in &ranked_syms {
                    let has_live_bid = venue_state
                        .open_orders
                        .iter()
                        .any(|o| &o.symbol == s && o.side == Side::Buy);
                    let has_live_ask = venue_state
                        .open_orders
                        .iter()
                        .any(|o| &o.symbol == s && o.side == Side::Sell);
                    let eng = engines.get_mut(s).unwrap();
                    let bbo = eng.best_bbo();
                    let preds = eng.latest_predictions_bps();
                    let atr_tp = (eng.realized_atr_5m_bps(), eng.effective_tp1_bps());
                    let (b, a) = eng.desired_live_orders_with_hysteresis(has_live_bid, has_live_ask);
                    sync_live_symbol_orders(
                        client,
                        &mut venue_state,
                        &specs[s],
                        bbo,
                        preds,
                        atr_tp,
                        b,
                        a,
                        &cli.audit_jsonl,
                        &mut planned_by_oid,
                        &mut planned_by_cid,
                        &mut live_seq,
                        &mut live_orders_submitted,
                        &mut live_orders_cancelled,
                        &mut live_gate_rejects,
                    )
                    .await;
                }
            }
        }

        if last_log.elapsed() >= Duration::from_secs(30) {
            last_log = Instant::now();
            let ts = now_ms();
            if is_live_small {
                let hb = json!({
                    "event": "RISK_INVENTORY_HEARTBEAT",
                    "ts_ms": ts,
                    "ts_iso": fmt_iso_ms(ts),
                    "equity_usd": venue_state.current_equity_usd,
                    "session_pnl_usd": venue_state.session_pnl_usd,
                    "max_drawdown_usd": venue_state.max_drawdown_usd,
                    "risk_tier": venue_state.tier,
                    "total_exposure_usd": venue_state.total_exposure_usd(),
                    "open_positions": &venue_state.positions,
                    "open_orders_count": venue_state.open_orders.len(),
                    "orders_submitted": live_orders_submitted,
                    "orders_cancelled": live_orders_cancelled,
                    "real_fills_logged": real_fills_logged,
                });
                append_audit_jsonl(&cli.audit_jsonl, &hb);
                let radar: Vec<String> = symbols
                    .iter()
                    .map(|sym| {
                        let e = &engines[sym];
                        let (m, tr, _) = e.latest_predictions_bps();
                        format!("{sym}(10m={tr:+.1},L2={m:+.1},TP={:.0})", e.effective_tp1_bps())
                    })
                    .collect();
                eprintln!(
                    "[AUDIT][风控库存心跳] {} | 真实权益=${:.4} 当日盈亏=${:+.4} 最大回撤=${:.4} 档位={:?} | 总库存敞口=${:.2}/${:.0} 持仓币数={} 活跃挂单={} 累计下单={} 撤单={} 成交={}\n[AUDIT][预测雷达] {}",
                    fmt_iso_ms(ts),
                    venue_state.current_equity_usd,
                    venue_state.session_pnl_usd,
                    venue_state.max_drawdown_usd,
                    venue_state.tier,
                    venue_state.total_exposure_usd(),
                    live_client.as_ref().map(|c| c.contract().max_total_exposure_usd).unwrap_or(60.0),
                    venue_state.positions.len(),
                    venue_state.open_orders.len(),
                    live_orders_submitted,
                    live_orders_cancelled,
                    real_fills_logged,
                    radar.join(" | "),
                );
            } else {
                let port_net: f64 = engines.values().map(|e| e.net_pnl_usd()).sum();
                eprintln!(
                    "[direct-pred][paper] t+{}s depth={} trades={} paper_net=${:.4}",
                    (ts - session_start_ms) / 1000,
                    counters.depth_updates.load(Ordering::Relaxed),
                    counters.public_trades.load(Ordering::Relaxed),
                    port_net,
                );
            }
        }
    }

    stop.store(true, Ordering::SeqCst);
    if let Some(client) = &live_client {
        let _ = client.cancel_all_linear_orders().await;
        let _ = client.reconcile_state(&mut venue_state, now_ms()).await;
    }
    if let Ok(Ok(ws_errs)) = tokio::time::timeout(Duration::from_secs(2), ws_handle).await {
        errors.extend(ws_errs);
    }

    let end_ms = now_ms();
    let run_secs = ((end_ms - session_start_ms) as f64 / 1000.0).max(1.0);
    let mut sym_reports: Vec<DirectPredSummary> = Vec::new();
    for s in &symbols {
        sym_reports.push(engines[s].summary(end_ms));
    }

    let report = json!({
        "schema_version": "monday.bybit_direct_pred_path_c.v2",
        "generated_at_unix_ms": end_ms,
        "mode": cli.mode,
        "live_orders_enabled": is_live_small,
        "contract_sha256_verified": contract_sha_verified,
        "api_key_masked": key_masked,
        "audit_jsonl_path": cli.audit_jsonl,
        "run_secs": run_secs,
        "live_venue_reconciled": if is_live_small { serde_json::to_value(&venue_state)? } else { Value::Null },
        "live_execution_counters": {
            "orders_submitted": live_orders_submitted,
            "orders_cancelled": live_orders_cancelled,
            "real_fills_logged": real_fills_logged,
            "emergency_flattens": emergency_flattens,
            "gate_rejects": live_gate_rejects,
        },
        "symbols": sym_reports,
        "errors": errors,
    });

    if let Some(p) = cli.out.parent() {
        if !p.as_os_str().is_empty() {
            std::fs::create_dir_all(p)?;
        }
    }
    std::fs::write(&cli.out, format!("{}\n", serde_json::to_string_pretty(&report)?))?;
    Ok(())
}
