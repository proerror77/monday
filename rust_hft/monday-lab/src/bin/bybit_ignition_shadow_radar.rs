//! Pure-Rust Zero-Order Live Bybit V5 Shadow Radar ("妖币第一波起爆雷达": R1 & R5).
//!
//! - Subscribes to Bybit V5 Public Linear WebSockets (`kline.1.*` + `orderbook.1.*`) for Top 80 pure-Crypto perpetuals.
//! - ZERO API keys, ZERO live order submission paths — 100% read-only Shadow/Paper slippage & tick-fill verifier.
//! - Bootstraps 250 1-minute historical bars per coin at startup so R1 (60m) and R5 (240m) are armed immediately.
//! - On confirmed 1m ignition (`confirm == true`), captures exact `T+0ms` and `T+200ms` live BBO Ask1 (measuring true
//!   spike-entry slippage vs bar close!) and simulates tick-by-tick live `orderbook.1` Limit-TP / Trailing-Stop / Hard-SL fills.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{TimeZone, Utc};
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

const BYBIT_PUBLIC_LINEAR_WS: &str = "wss://stream.bybit.com/v5/public/linear";
const MAX_TOPICS_PER_WS: usize = 30;
const ENTRY_DELAY_MS: u64 = 200; // Realistic REST order placement latency after 1m bar close
const TAKER_FEE_BPS: f64 = 5.5;
const MAKER_FEE_BPS: f64 = 2.0;

const EXCLUDE_NON_CRYPTO: &[&str] = &[
    "USDCUSDT", "USDEUSDT", "FDUSDUSDT", "DAIUSDT", "TUSDUSDT", "PYUSDUSDT", "EURUSDT",
    "PAXGUSDT", "XAUTUSDT", "SOXLUSDT", "SOXSUSDT", "SNXXUSDT", "SNDKUSDT", "NVDAUSDT",
    "ANTUSDT", "KORUUSDT", "TSLAUSDT", "AAPLUSDT", "AMZNUSDT", "METAUSDT", "MSFTUSDT",
    "GOOGLUSDT", "COINUSDT", "MSTRUSDT", "QQQUSDT", "SPYUSDT", "TQQQUSDT", "SQQQUSDT",
    "MRVLUSDT", "MUUSDT", "NBISUSDT", "DRAMUSDT", "BTCUSDT",
];

#[derive(Parser, Debug)]
#[command(about = "Zero-Order Live Bybit WS Shadow Radar for R1/R5 High-Vol Ignition Breakouts")]
struct Cli {
    #[arg(long, default_value_t = 80)]
    max_symbols: usize,
    #[arg(long, default_value_t = 100.0)]
    shadow_clip_usd: f64,
    #[arg(long, default_value = "/opt/bybit-paper/logs/ignition_shadow_radar.jsonl")]
    audit_jsonl: PathBuf,
    #[arg(long, default_value = "/opt/bybit-paper/out/ignition_shadow_radar.json")]
    status_json: PathBuf,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Bar1m {
    ts_ms: u64,
    o: f64,
    h: f64,
    l: f64,
    c: f64,
    tov: f64,
}

#[derive(Debug, Clone, Copy, Default)]
struct Bbo {
    bid: f64,
    ask: f64,
    ts_ms: u64,
}

impl Bbo {
    fn spread_bps(&self) -> f64 {
        if self.bid > 0.0 && self.ask > self.bid {
            (self.ask - self.bid) / (0.5 * (self.ask + self.bid)) * 10_000.0
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
enum RuleKind {
    R1Fresh60m,
    R5Fresh240m,
}

impl RuleKind {
    fn label(self) -> &'static str {
        match self {
            Self::R1Fresh60m => "R1_Fresh60m_30mTrail",
            Self::R5Fresh240m => "R5_Fresh240m_45mTrail",
        }
    }
    fn params(self) -> (f64, f64, f64, f64, u64) {
        // (sl_pct, tp_pct, trail_arm, trail_give, max_hold_ms)
        match self {
            Self::R1Fresh60m => (0.020, 0.050, 0.015, 0.010, 30 * 60_000),
            Self::R5Fresh240m => (0.025, 0.070, 0.020, 0.012, 45 * 60_000),
        }
    }
}

#[derive(Debug, Clone)]
struct PendingEntry {
    sym: String,
    rule: RuleKind,
    signal_ts_ms: u64,
    execute_at_ms: u64,
    bar_close: f64,
    ask_0ms: f64,
    bid_0ms: f64,
    spread_0ms_bps: f64,
    r5_pct: f64,
    vol_mult: f64,
    btc_r5_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
struct OpenShadowPos {
    sym: String,
    rule: RuleKind,
    signal_ts_iso: String,
    entry_ts_ms: u64,
    bar_close: f64,
    ask_0ms: f64,
    entry_ask_200ms: f64,
    slip_0ms_bps: f64,
    slip_200ms_bps: f64,
    spread_0ms_bps: f64,
    sl_px: f64,
    tp_px: f64,
    peak_bid: f64,
    trail_armed: bool,
    max_hold_ms: u64,
    r5_pct: f64,
    vol_mult: f64,
    btc_r5_pct: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
struct RuleStats {
    signals_total: u64,
    trades_closed: u64,
    wins: u64,
    sum_slip_0ms_bps: f64,
    sum_slip_200ms_bps: f64,
    sum_gross_vs_close_bps: f64,
    sum_net_real_bps: f64,
    pnl_usd: f64,
}

struct SymState {
    bars: VecDeque<Bar1m>,
    bbo: Bbo,
    cooldown_until_ms: HashMap<&'static str, u64>,
}

enum WsEv {
    Book { sym: String, bid: f64, ask: f64, ts_ms: u64 },
    KlineConfirm { sym: String, bar: Bar1m, rx_ts_ms: u64 },
    Reconnected(String),
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn fmt_iso(ts_ms: u64) -> String {
    Utc.timestamp_millis_opt(ts_ms as i64)
        .single()
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| ts_ms.to_string())
}

fn pf(v: &Value) -> Option<f64> {
    match v {
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

fn curl_json(url: &str) -> Result<Value, String> {
    let out = Command::new("curl")
        .args(["-sS", "--max-time", "10", url])
        .output()
        .map_err(|e| format!("curl exec error: {e}"))?;
    if !out.status.success() {
        return Err(format!("curl failed on {url}"));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("json parse err: {e}"))
}

fn discover_top_symbols(max_syms: usize) -> Result<Vec<String>, String> {
    let v = curl_json("https://api.bybit.com/v5/market/tickers?category=linear")?;
    let arr = v["result"]["list"]
        .as_array()
        .ok_or_else(|| "missing ticker list".to_string())?;
    let mut rows: Vec<(String, f64, f64)> = Vec::new();
    for x in arr {
        let Some(sym) = x.get("symbol").and_then(|s| s.as_str()) else {
            continue;
        };
        if !sym.ends_with("USDT") || EXCLUDE_NON_CRYPTO.contains(&sym) || sym.starts_with("1000000") {
            continue;
        }
        let fr = x.get("fundingRate").and_then(pf).unwrap_or(0.0);
        // Filter out zero-funding tokenized equity perps
        if fr.abs() < 1e-12 {
            continue;
        }
        let oi = x.get("openInterestValue").and_then(pf).unwrap_or(0.0);
        let tov = x.get("turnover24h").and_then(pf).unwrap_or(0.0);
        if oi < 2_000_000.0 && tov < 5_000_000.0 {
            continue;
        }
        rows.push((sym.to_string(), oi, tov));
    }
    let mut by_oi = rows.clone();
    by_oi.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut by_tov = rows;
    by_tov.sort_by(|a, b| b.2.total_cmp(&a.2));

    let mut out = vec!["BTCUSDT".to_string()];
    let oi_quota = (max_syms * 65 / 100).max(10);
    for (s, _, _) in by_oi.into_iter().take(oi_quota) {
        if !out.contains(&s) {
            out.push(s);
        }
    }
    for (s, _, _) in by_tov {
        if out.len() > max_syms {
            break;
        }
        if !out.contains(&s) {
            out.push(s);
        }
    }
    Ok(out)
}

fn fetch_bootstrap_bars(sym: &str) -> Vec<Bar1m> {
    let url = format!(
        "https://api.bybit.com/v5/market/kline?category=linear&symbol={sym}&interval=1&limit=260"
    );
    let Ok(v) = curl_json(&url) else {
        return Vec::new();
    };
    let Some(arr) = v["result"]["list"].as_array() else {
        return Vec::new();
    };
    let mut bars: Vec<Bar1m> = arr
        .iter()
        .filter_map(|r| {
            let a = r.as_array()?;
            Some(Bar1m {
                ts_ms: a.first()?.as_str()?.parse::<u64>().ok()?,
                o: pf(a.get(1)?)?,
                h: pf(a.get(2)?)?,
                l: pf(a.get(3)?)?,
                c: pf(a.get(4)?)?,
                tov: pf(a.get(6)?)?,
            })
        })
        .collect();
    bars.sort_by_key(|b| b.ts_ms);
    // Drop the latest in-progress candle so history holds only closed candles
    if bars.len() > 1 {
        bars.pop();
    }
    bars
}

/// Evaluate R1 (60m fresh breakout) and R5 (240m fresh breakout) on closed 1-minute bar history.
fn evaluate_ignition_rules(bars: &VecDeque<Bar1m>) -> Vec<(RuleKind, f64, f64, f64)> {
    let n = bars.len();
    if n < 70 {
        return Vec::new();
    }
    let cur = bars[n - 1];
    if cur.c <= cur.o || cur.tov < 150_000.0 {
        return Vec::new();
    }
    let rng = cur.h - cur.l;
    if rng <= 0.0 || (cur.h - cur.c) / rng > 0.25 {
        return Vec::new();
    }
    let tma60: f64 = bars.iter().skip(n - 60).map(|b| b.tov).sum::<f64>() / 60.0;
    if tma60 <= 0.0 {
        return Vec::new();
    }
    let vol_mult = cur.tov / tma60;
    let c5 = bars[n - 6].c;
    if c5 <= 0.0 {
        return Vec::new();
    }
    let r5 = cur.c / c5 - 1.0;

    let mut fired = Vec::new();

    // R1: 5m >= +3.5%, prior 60m < +3.0%, close >= max_high(60m), vol >= 5x, tov >= $150k
    if r5 >= 0.035 && vol_mult >= 5.0 {
        let c65 = bars[n - 66].c;
        let max_h60 = bars
            .iter()
            .skip(n - 61)
            .take(60)
            .map(|b| b.h)
            .fold(0.0f64, f64::max);
        if c65 > 0.0 && (c5 / c65 - 1.0) < 0.03 && cur.c >= max_h60 {
            fired.push((RuleKind::R1Fresh60m, r5 * 100.0, vol_mult, cur.tov));
        }
    }

    // R5: 5m >= +4.0%, prior 240m < +5.0%, close >= max_high(240m), vol >= 6x, tov >= $200k
    if n >= 250 && r5 >= 0.040 && vol_mult >= 6.0 && cur.tov >= 200_000.0 {
        let c245 = bars[n - 246].c;
        let max_h240 = bars
            .iter()
            .skip(n - 241)
            .take(240)
            .map(|b| b.h)
            .fold(0.0f64, f64::max);
        if c245 > 0.0 && (c5 / c245 - 1.0) < 0.05 && cur.c >= max_h240 {
            fired.push((RuleKind::R5Fresh240m, r5 * 100.0, vol_mult, cur.tov));
        }
    }
    fired
}

fn append_jsonl(path: &PathBuf, ev: &Value) {
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        if let Ok(s) = serde_json::to_string(ev) {
            let _ = writeln!(f, "{s}");
        }
    }
}

async fn ws_shard_loop(
    topics: Vec<String>,
    tx: mpsc::UnboundedSender<WsEv>,
    ws_msgs: Arc<AtomicU64>,
    ws_reconnects: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    let mut first = true;
    while !stop.load(Ordering::Relaxed) {
        if !first {
            ws_reconnects.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        first = false;
        let Ok(Ok((mut ws, _))) = tokio::time::timeout(
            Duration::from_secs(12),
            tokio_tungstenite::connect_async(BYBIT_PUBLIC_LINEAR_WS),
        )
        .await
        else {
            let _ = tx.send(WsEv::Reconnected("connect failed".into()));
            continue;
        };
        let mut sub_ok = true;
        for chunk in topics.chunks(10) {
            if ws
                .send(Message::Text(
                    json!({"op": "subscribe", "args": chunk}).to_string(),
                ))
                .await
                .is_err()
            {
                sub_ok = false;
                break;
            }
        }
        if !sub_ok {
            continue;
        }
        let mut ping_iv = tokio::time::interval(Duration::from_secs(20));
        ping_iv.tick().await;
        while !stop.load(Ordering::Relaxed) {
            let msg = tokio::select! {
                _ = ping_iv.tick() => {
                    if ws.send(Message::Text(json!({"op":"ping"}).to_string())).await.is_err() {
                        break;
                    }
                    continue;
                }
                m = tokio::time::timeout(Duration::from_secs(25), ws.next()) => match m {
                    Ok(Some(Ok(m))) => m,
                    _ => break,
                }
            };
            if let Message::Text(txt) = msg {
                ws_msgs.fetch_add(1, Ordering::Relaxed);
                let Ok(v) = serde_json::from_str::<Value>(txt.as_str()) else {
                    continue;
                };
                let Some(topic) = v.get("topic").and_then(|x| x.as_str()) else {
                    continue;
                };
                let Some(data) = v.get("data") else { continue };
                let rx_ts = now_ms();
                if let Some(sym) = topic.strip_prefix("orderbook.1.") {
                    let bid = data
                        .get("b")
                        .and_then(|x| x.as_array())
                        .and_then(|a| a.first())
                        .and_then(|p| p.get(0))
                        .and_then(pf)
                        .unwrap_or(0.0);
                    let ask = data
                        .get("a")
                        .and_then(|x| x.as_array())
                        .and_then(|a| a.first())
                        .and_then(|p| p.get(0))
                        .and_then(pf)
                        .unwrap_or(0.0);
                    if bid > 0.0 || ask > 0.0 {
                        let _ = tx.send(WsEv::Book {
                            sym: sym.to_string(),
                            bid,
                            ask,
                            ts_ms: rx_ts,
                        });
                    }
                } else if let Some(sym) = topic.strip_prefix("kline.1.") {
                    let Some(arr) = data.as_array() else { continue };
                    for item in arr {
                        let confirmed = item.get("confirm").and_then(|x| x.as_bool()).unwrap_or(false);
                        if !confirmed {
                            continue;
                        }
                        if let (Some(ts), Some(o), Some(h), Some(l), Some(c), Some(tov)) = (
                            item.get("start").and_then(|x| x.as_u64()),
                            item.get("open").and_then(pf),
                            item.get("high").and_then(pf),
                            item.get("low").and_then(pf),
                            item.get("close").and_then(pf),
                            item.get("turnover").and_then(pf),
                        ) {
                            let _ = tx.send(WsEv::KlineConfirm {
                                sym: sym.to_string(),
                                bar: Bar1m { ts_ms: ts, o, h, l, c, tov },
                                rx_ts_ms: rx_ts,
                            });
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
    let syms = discover_top_symbols(cli.max_symbols)?;
    eprintln!(
        "[SHADOW-RADAR] Discovered {} pure-Crypto symbols (incl. BTCUSDT). Bootstrapping 260x1m history...",
        syms.len()
    );

    let mut states: BTreeMap<String, SymState> = BTreeMap::new();
    for (idx, s) in syms.iter().enumerate() {
        let bars = fetch_bootstrap_bars(s);
        let mut dq = VecDeque::with_capacity(300);
        for b in bars {
            dq.push_back(b);
        }
        states.insert(
            s.clone(),
            SymState {
                bars: dq,
                bbo: Bbo::default(),
                cooldown_until_ms: HashMap::new(),
            },
        );
        if (idx + 1) % 20 == 0 || idx + 1 == syms.len() {
            eprintln!("[SHADOW-RADAR] Bootstrapped {}/{} symbols", idx + 1, syms.len());
        }
        tokio::time::sleep(Duration::from_millis(35)).await;
    }

    let mut topics = Vec::with_capacity(syms.len() * 2);
    for s in &syms {
        topics.push(format!("kline.1.{s}"));
        topics.push(format!("orderbook.1.{s}"));
    }

    let stop = Arc::new(AtomicBool::new(false));
    let ws_msgs = Arc::new(AtomicU64::new(0));
    let ws_reconnects = Arc::new(AtomicU64::new(0));
    let (tx, mut rx) = mpsc::unbounded_channel::<WsEv>();
    let shard_cnt = topics.chunks(MAX_TOPICS_PER_WS).len();
    for shard in topics.chunks(MAX_TOPICS_PER_WS) {
        tokio::spawn(ws_shard_loop(
            shard.to_vec(),
            tx.clone(),
            ws_msgs.clone(),
            ws_reconnects.clone(),
            stop.clone(),
        ));
    }
    eprintln!(
        "[SHADOW-RADAR] LIVE (ZERO-ORDER SHADOW ONLY) | {} symbols | {} WS shards | clip=${:.0}",
        syms.len(),
        shard_cnt,
        cli.shadow_clip_usd
    );

    let mut pending: Vec<PendingEntry> = Vec::new();
    let mut open_pos: Vec<OpenShadowPos> = Vec::new();
    let mut stats: BTreeMap<String, RuleStats> = BTreeMap::new();
    stats.insert(RuleKind::R1Fresh60m.label().into(), RuleStats::default());
    stats.insert(RuleKind::R5Fresh240m.label().into(), RuleStats::default());

    let started_iso = fmt_iso(now_ms());
    let mut last_dump = Instant::now();

    loop {
        let ev = tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(50)) => None,
            m = rx.recv() => m,
        };
        let ts_now = now_ms();

        if let Some(first) = ev {
            let mut batch = vec![first];
            while batch.len() < 128 {
                match rx.try_recv() {
                    Ok(e) => batch.push(e),
                    Err(_) => break,
                }
            }
            for e in batch {
                match e {
                    WsEv::Book { sym, bid, ask, ts_ms } => {
                        if let Some(st) = states.get_mut(&sym) {
                            if bid > 0.0 {
                                st.bbo.bid = bid;
                            }
                            if ask > 0.0 {
                                st.bbo.ask = ask;
                            }
                            st.bbo.ts_ms = ts_ms;
                        }
                    }
                    WsEv::KlineConfirm { sym, bar, rx_ts_ms } => {
                        let btc_r5 = states
                            .get("BTCUSDT")
                            .and_then(|b| {
                                let n = b.bars.len();
                                if n >= 6 && b.bars[n - 6].c > 0.0 {
                                    Some((b.bars[n - 1].c / b.bars[n - 6].c - 1.0) * 100.0)
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0.0);

                        if let Some(st) = states.get_mut(&sym) {
                            let is_dup = st.bars.back().map(|b| b.ts_ms == bar.ts_ms).unwrap_or(false);
                            if !is_dup {
                                st.bars.push_back(bar);
                                while st.bars.len() > 300 {
                                    st.bars.pop_front();
                                }
                                if sym != "BTCUSDT" {
                                    let fired = evaluate_ignition_rules(&st.bars);
                                    for (rule, r5_pct, vol_mult, tov_usd) in fired {
                                        let r_lbl = rule.label();
                                        let cd = st.cooldown_until_ms.get(r_lbl).copied().unwrap_or(0);
                                        if rx_ts_ms < cd {
                                            continue;
                                        }
                                        let already_open = open_pos
                                            .iter()
                                            .any(|p| p.sym == sym && p.rule == rule)
                                            || pending.iter().any(|p| p.sym == sym && p.rule == rule);
                                        if already_open {
                                            continue;
                                        }
                                        let ask0 = if st.bbo.ask > 0.0 { st.bbo.ask } else { bar.c };
                                        let bid0 = if st.bbo.bid > 0.0 { st.bbo.bid } else { bar.c };
                                        let sp0 = st.bbo.spread_bps();
                                        st.cooldown_until_ms.insert(r_lbl, rx_ts_ms + 15 * 60_000);
                                        stats.entry(r_lbl.into()).or_default().signals_total += 1;
                                        pending.push(PendingEntry {
                                            sym: sym.clone(),
                                            rule,
                                            signal_ts_ms: rx_ts_ms,
                                            execute_at_ms: rx_ts_ms + ENTRY_DELAY_MS,
                                            bar_close: bar.c,
                                            ask_0ms: ask0,
                                            bid_0ms: bid0,
                                            spread_0ms_bps: sp0,
                                            r5_pct,
                                            vol_mult,
                                            btc_r5_pct: btc_r5,
                                        });
                                        append_jsonl(
                                            &cli.audit_jsonl,
                                            &json!({
                                                "event": "IGNITION_SIGNAL",
                                                "ts_iso": fmt_iso(rx_ts_ms),
                                                "symbol": sym,
                                                "rule": r_lbl,
                                                "bar_close": bar.c,
                                                "ask_0ms": ask0,
                                                "bid_0ms": bid0,
                                                "slip_0ms_bps": (ask0 / bar.c - 1.0) * 10_000.0,
                                                "spread_0ms_bps": sp0,
                                                "r5_pct": r5_pct,
                                                "vol_mult": vol_mult,
                                                "tov_usd": tov_usd,
                                                "btc_r5_pct": btc_r5,
                                            }),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    WsEv::Reconnected(m) => {
                        eprintln!("[SHADOW-RADAR][WS] {m}");
                    }
                }
            }
        }

        // 1. Promote pending entries whose 200ms execution latency elapsed -> fill at REAL live Ask1!
        let mut still_pending = Vec::new();
        for p in pending.drain(..) {
            if ts_now < p.execute_at_ms {
                still_pending.push(p);
                continue;
            }
            let ask200 = states
                .get(&p.sym)
                .map(|s| if s.bbo.ask > 0.0 { s.bbo.ask } else { p.ask_0ms })
                .unwrap_or(p.ask_0ms);
            let bid200 = states
                .get(&p.sym)
                .map(|s| if s.bbo.bid > 0.0 { s.bbo.bid } else { p.bid_0ms })
                .unwrap_or(p.bid_0ms);
            let (sl_pct, tp_pct, _, _, max_hold_ms) = p.rule.params();
            let slip_0 = (p.ask_0ms / p.bar_close - 1.0) * 10_000.0;
            let slip_200 = (ask200 / p.bar_close - 1.0) * 10_000.0;
            open_pos.push(OpenShadowPos {
                sym: p.sym,
                rule: p.rule,
                signal_ts_iso: fmt_iso(p.signal_ts_ms),
                entry_ts_ms: ts_now,
                bar_close: p.bar_close,
                ask_0ms: p.ask_0ms,
                entry_ask_200ms: ask200,
                slip_0ms_bps: slip_0,
                slip_200ms_bps: slip_200,
                spread_0ms_bps: p.spread_0ms_bps,
                sl_px: ask200 * (1.0 - sl_pct),
                tp_px: ask200 * (1.0 + tp_pct),
                peak_bid: bid200,
                trail_armed: false,
                max_hold_ms,
                r5_pct: p.r5_pct,
                vol_mult: p.vol_mult,
                btc_r5_pct: p.btc_r5_pct,
            });
        }
        pending = still_pending;

        // 2. Tick-by-tick BBO exit matching for all open shadow positions
        let mut still_open = Vec::new();
        for mut pos in open_pos.drain(..) {
            let cur_bid = states
                .get(&pos.sym)
                .map(|s| s.bbo.bid)
                .filter(|&b| b > 0.0)
                .unwrap_or(pos.peak_bid);
            let (_, _, trail_arm, trail_give, _) = pos.rule.params();
            if cur_bid > pos.peak_bid {
                pos.peak_bid = cur_bid;
            }
            if pos.peak_bid >= pos.entry_ask_200ms * (1.0 + trail_arm) {
                pos.trail_armed = true;
                let new_sl = pos.peak_bid * (1.0 - trail_give);
                if new_sl > pos.sl_px {
                    pos.sl_px = new_sl;
                }
            }

            let hold_ms = ts_now.saturating_sub(pos.entry_ts_ms);
            let exit_hit: Option<(f64, f64, &'static str)> = if cur_bid <= pos.sl_px {
                Some((cur_bid, TAKER_FEE_BPS, if pos.trail_armed { "TRAIL_SL" } else { "HARD_SL" }))
            } else if cur_bid >= pos.tp_px {
                // Resting limit TP fills at tp_px as Maker!
                Some((pos.tp_px, MAKER_FEE_BPS, "LIMIT_TP"))
            } else if hold_ms >= pos.max_hold_ms {
                Some((cur_bid, TAKER_FEE_BPS, "MAX_HOLD"))
            } else {
                None
            };

            if let Some((exit_px, exit_fee_bps, reason)) = exit_hit {
                let gross_vs_close = (exit_px / pos.bar_close - 1.0) * 10_000.0;
                let gross_real = (exit_px / pos.entry_ask_200ms - 1.0) * 10_000.0;
                let net_real = gross_real - TAKER_FEE_BPS - exit_fee_bps;
                let pnl_usd = cli.shadow_clip_usd * (net_real / 10_000.0);
                let st_entry = stats.entry(pos.rule.label().into()).or_default();
                st_entry.trades_closed += 1;
                if net_real > 0.0 {
                    st_entry.wins += 1;
                }
                st_entry.sum_slip_0ms_bps += pos.slip_0ms_bps;
                st_entry.sum_slip_200ms_bps += pos.slip_200ms_bps;
                st_entry.sum_gross_vs_close_bps += gross_vs_close;
                st_entry.sum_net_real_bps += net_real;
                st_entry.pnl_usd += pnl_usd;

                append_jsonl(
                    &cli.audit_jsonl,
                    &json!({
                        "event": "SHADOW_TRADE_CLOSED",
                        "ts_iso": fmt_iso(ts_now),
                        "symbol": pos.sym,
                        "rule": pos.rule.label(),
                        "reason": reason,
                        "hold_secs": hold_ms / 1000,
                        "bar_close": pos.bar_close,
                        "ask_0ms": pos.ask_0ms,
                        "entry_ask_200ms": pos.entry_ask_200ms,
                        "exit_px": exit_px,
                        "slip_0ms_bps": pos.slip_0ms_bps,
                        "slip_200ms_bps": pos.slip_200ms_bps,
                        "gross_vs_close_bps": gross_vs_close,
                        "gross_real_bps": gross_real,
                        "net_real_bps": net_real,
                        "pnl_usd": pnl_usd,
                        "r5_pct": pos.r5_pct,
                        "vol_mult": pos.vol_mult,
                        "btc_r5_pct": pos.btc_r5_pct,
                    }),
                );
            } else {
                still_open.push(pos);
            }
        }
        open_pos = still_open;

        // 3. Periodic 30s status snapshot
        if last_dump.elapsed() >= Duration::from_secs(30) {
            last_dump = Instant::now();
            let bbo_active = states.values().filter(|s| s.bbo.ask > 0.0).count();
            let bars_ready = states.values().filter(|s| s.bars.len() >= 240).count();
            let snap = json!({
                "mode": "ZERO_ORDER_SHADOW_ONLY",
                "started_iso": started_iso,
                "updated_iso": fmt_iso(ts_now),
                "symbols_tracked": states.len(),
                "bbo_active": bbo_active,
                "bars_240_ready": bars_ready,
                "ws_msgs": ws_msgs.load(Ordering::Relaxed),
                "ws_reconnects": ws_reconnects.load(Ordering::Relaxed),
                "shadow_clip_usd": cli.shadow_clip_usd,
                "open_shadow_positions": open_pos,
                "rule_stats": stats,
            });
            if let Some(p) = cli.status_json.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            let _ = std::fs::write(&cli.status_json, serde_json::to_string_pretty(&snap).unwrap_or_default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignition_rules_trigger_on_fresh_breakout_and_reject_extended_coin() {
        let mut bars = VecDeque::new();
        // 245 calm bars hovering around 1.00 with $20k/min turnover
        for i in 0..245u64 {
            bars.push_back(Bar1m {
                ts_ms: i * 60_000,
                o: 1.00,
                h: 1.005,
                l: 0.995,
                c: 1.00,
                tov: 20_000.0,
            });
        }
        // 4 small buildup bars + 1 huge 5m breakout bar (+4.5%, $260k tov, strong close)
        for i in 245..249u64 {
            bars.push_back(Bar1m {
                ts_ms: i * 60_000,
                o: 1.00,
                h: 1.01,
                l: 0.999,
                c: 1.008,
                tov: 30_000.0,
            });
        }
        bars.push_back(Bar1m {
            ts_ms: 249 * 60_000,
            o: 1.01,
            h: 1.046,
            l: 1.009,
            c: 1.045,
            tov: 260_000.0,
        });
        let fired = evaluate_ignition_rules(&bars);
        assert_eq!(fired.len(), 2, "Fresh 4h breakout should fire both R1 and R5: {fired:?}");

        // Reject upper-wick climax (>25% upper wick)
        bars.back_mut().unwrap().h = 1.08;
        assert!(evaluate_ignition_rules(&bars).is_empty());
    }
}
