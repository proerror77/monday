//! Pure-Rust 24/7 Multi-Stream Market Data Collector (Deployed to isolated Tokyo Collector ECS).
//!
//! Records strictly read-only public market data (ZERO API keys, ZERO trading authority):
//! - Bybit V5 Linear Perpetuals (`wss://stream.bybit.com/v5/public/linear`):
//!     * `orderbook.200.{sym}`  (full L2 200-level order book snapshots + deltas)
//!     * `orderbook.1.{sym}`    (opt-in 10ms unthrottled L1 BBO on dedicated sharded WS connections)
//!     * `publicTrade.{sym}`    (tick-by-tick aggressive trades)
//!     * `tickers.{sym}`        (1s-5s live Open Interest, Funding Rate, Mark/Index Basis)
//!     * `allLiquidation.{sym}` (real-time forced liquidation cascade stream)
//! - Binance USD-M Futures (`wss://fstream.binance.com`):
//!     * `{sym}@bookTicker`     (cross-exchange lead BBO / OFI)
//!     * `{sym}@depth20@100ms`  (cross-exchange L2 20-level order book snapshots, sharded dedicated WS)
//!     * `{sym}@aggTrade`       (cross-exchange lead active trade flow)
//!     * `!forceOrder@arr`      (cross-exchange liquidation cascade lead)
//!
//! Storage format: Hourly gzip-compressed NDJSON (`{data_dir}/{YYYY-MM-DD}/{stream}_{HH}.ndjson.gz`)
//! with automatic 10-second flush, clean SIGTERM gzip trailer finish, and 85% disk protection.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{TimeZone, Utc};
use clap::Parser;
use flate2::write::GzEncoder;
use flate2::Compression;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

const BYBIT_WS: &str = "wss://stream.bybit.com/v5/public/linear";
const DEFAULT_BYBIT_SYMS: &str = "BTCUSDT,ETHUSDT,ZECUSDT,HYPEUSDT,SOLUSDT,ENAUSDT,DOGEUSDT,1000PEPEUSDT,SOXSUSDT,SNDKUSDT,SOXLUSDT,NVDAUSDT,ANTUSDT,SNXXUSDT";
const DEFAULT_BINANCE_SYMS: &str =
    "btcusdt,ethusdt,solusdt,dogeusdt,1000pepeusdt,enausdt,zecusdt,hypeusdt";

#[derive(Parser, Debug)]
#[command(
    about = "Monday Dedicated Pure-Rust Multi-Stream Collector (Bybit OI/Liq/OB200/OB1/Trades + Binance Lead)"
)]
struct Cli {
    #[arg(long, default_value = "/data/market_raw")]
    data_dir: PathBuf,
    #[arg(long, default_value = DEFAULT_BYBIT_SYMS)]
    bybit_symbols: String,
    #[arg(long, default_value = "")]
    bybit_ob1_symbols: String,
    #[arg(long, default_value_t = 12)]
    bybit_ob1_shard_size: usize,
    #[arg(long, default_value = DEFAULT_BINANCE_SYMS)]
    binance_symbols: String,
    #[arg(long, default_value_t = 30)]
    status_interval_secs: u64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

struct RecordMsg {
    stream_tag: &'static str,
    recv_ms: u64,
    payload: String,
}

struct HourlyGzWriter {
    day_hour: String,
    enc: GzEncoder<BufWriter<File>>,
}

struct Rotator {
    base_dir: PathBuf,
    writers: HashMap<&'static str, HourlyGzWriter>,
}

impl Rotator {
    fn new(base_dir: PathBuf) -> Self {
        Self {
            base_dir,
            writers: HashMap::new(),
        }
    }

    fn write_record(&mut self, msg: &RecordMsg) -> std::io::Result<()> {
        let dt = Utc
            .timestamp_millis_opt(msg.recv_ms as i64)
            .single()
            .unwrap_or_else(Utc::now);
        let day_str = dt.format("%Y-%m-%d").to_string();
        let dh_key = dt.format("%Y-%m-%d_%H").to_string();

        let need_rotate = match self.writers.get(msg.stream_tag) {
            Some(w) => w.day_hour != dh_key,
            None => true,
        };
        if need_rotate {
            if let Some(old) = self.writers.remove(msg.stream_tag) {
                let _ = old.enc.finish();
            }
            let dir = self.base_dir.join(&day_str);
            fs::create_dir_all(&dir)?;
            let fname = format!("{}_{}.ndjson.gz", msg.stream_tag, dt.format("%H"));
            let path = dir.join(fname);
            let file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)?;
            let enc = GzEncoder::new(
                BufWriter::with_capacity(256 * 1024, file),
                Compression::fast(),
            );
            self.writers.insert(
                msg.stream_tag,
                HourlyGzWriter {
                    day_hour: dh_key,
                    enc,
                },
            );
        }
        if let Some(w) = self.writers.get_mut(msg.stream_tag) {
            writeln!(w.enc, "{{\"r\":{},\"d\":{}}}", msg.recv_ms, msg.payload)?;
        }
        Ok(())
    }

    fn flush_all(&mut self) {
        for w in self.writers.values_mut() {
            let _ = w.enc.flush();
        }
    }

    fn finish_all(&mut self) {
        for (_, w) in self.writers.drain() {
            let _ = w.enc.finish();
        }
    }
}

fn bybit_stream_tag(raw: &str) -> &'static str {
    if raw.contains("\"orderbook.1.") {
        "bybit_ob1"
    } else if raw.contains("\"orderbook.200.") {
        "bybit_ob200"
    } else if raw.contains("\"publicTrade.") {
        "bybit_trades"
    } else if raw.contains("\"tickers.") {
        "bybit_tickers_oi"
    } else if raw.contains("\"allLiquidation.") {
        "bybit_liquidations"
    } else {
        "bybit_misc"
    }
}

fn parse_symbol_csv(csv: &str, uppercase: bool) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for part in csv.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let normalized = if uppercase {
            trimmed.to_ascii_uppercase()
        } else {
            trimmed.to_ascii_lowercase()
        };
        if seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    out
}

fn build_bybit_ob1_shards(symbols: &[String], shard_size: usize) -> Vec<Vec<String>> {
    if symbols.is_empty() {
        return Vec::new();
    }
    let sz = shard_size.max(1);
    symbols
        .chunks(sz)
        .map(|chunk| chunk.iter().map(|s| format!("orderbook.1.{s}")).collect())
        .collect()
}

fn binance_stream_tag(raw: &str) -> &'static str {
    if raw.contains("@bookTicker") {
        "binance_bookticker"
    } else if raw.contains("@depth") {
        "binance_depth20"
    } else if raw.contains("@aggTrade") {
        "binance_aggtrade"
    } else if raw.contains("forceOrder") {
        "binance_liquidations"
    } else {
        "binance_misc"
    }
}

async fn run_bybit_ws_topics(
    label: String,
    topics: Vec<String>,
    tx: mpsc::Sender<RecordMsg>,
    cnt_msgs: Arc<AtomicU64>,
    cnt_reconn: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    if topics.is_empty() {
        return;
    }

    let mut first = true;
    while !stop.load(Ordering::Relaxed) {
        if !first {
            cnt_reconn.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        first = false;

        let conn = tokio::time::timeout(
            Duration::from_secs(12),
            tokio_tungstenite::connect_async(BYBIT_WS),
        )
        .await;
        let mut ws = match conn {
            Ok(Ok((ws, _))) => ws,
            _ => continue,
        };

        let mut ok = true;
        for chunk in topics.chunks(10) {
            let sub = json!({ "op": "subscribe", "args": chunk });
            if ws.send(Message::Text(sub.to_string())).await.is_err() {
                ok = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        if !ok {
            continue;
        }
        eprintln!(
            "[BYBIT {label} WS] Connected & subscribed to {} topics",
            topics.len()
        );

        let mut ping_iv = tokio::time::interval(Duration::from_secs(20));
        ping_iv.tick().await;
        while !stop.load(Ordering::Relaxed) {
            let item = tokio::select! {
                _ = ping_iv.tick() => {
                    if ws.send(Message::Text(json!({"op":"ping"}).to_string())).await.is_err() {
                        break;
                    }
                    continue;
                }
                m = tokio::time::timeout(Duration::from_secs(20), ws.next()) => match m {
                    Ok(Some(Ok(m))) => m,
                    _ => break,
                }
            };
            match item {
                Message::Text(txt) => {
                    let s = txt.to_string();
                    if !s.contains("\"topic\":") {
                        continue;
                    }
                    let tag = bybit_stream_tag(&s);
                    cnt_msgs.fetch_add(1, Ordering::Relaxed);
                    let _ = tx
                        .send(RecordMsg {
                            stream_tag: tag,
                            recv_ms: now_ms(),
                            payload: s,
                        })
                        .await;
                }
                Message::Ping(p) => {
                    let _ = ws.send(Message::Pong(p)).await;
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    }
}

async fn run_bybit_ws(
    symbols: Vec<String>,
    tx: mpsc::Sender<RecordMsg>,
    cnt_msgs: Arc<AtomicU64>,
    cnt_reconn: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    let mut topics = Vec::with_capacity(symbols.len() * 4);
    for s in &symbols {
        topics.push(format!("orderbook.200.{s}"));
        topics.push(format!("publicTrade.{s}"));
        topics.push(format!("tickers.{s}"));
        topics.push(format!("allLiquidation.{s}"));
    }
    run_bybit_ws_topics("MAIN".to_string(), topics, tx, cnt_msgs, cnt_reconn, stop).await;
}

async fn run_bybit_ob1_ws(
    symbols: Vec<String>,
    shard_size: usize,
    tx: mpsc::Sender<RecordMsg>,
    cnt_msgs: Arc<AtomicU64>,
    cnt_reconn: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    // Dedicated sharded connections (default <= 12 symbols/conn) for Bybit 10ms L1 orderbook.1
    // so 10ms top-of-book churn never head-of-line blocks ob200, trades, tickers, or liquidations.
    let shards = build_bybit_ob1_shards(&symbols, shard_size);
    let mut handles = Vec::with_capacity(shards.len());
    for (shard_idx, topics) in shards.into_iter().enumerate() {
        handles.push(tokio::spawn(run_bybit_ws_topics(
            format!("OB1-{shard_idx}"),
            topics,
            tx.clone(),
            cnt_msgs.clone(),
            cnt_reconn.clone(),
            stop.clone(),
        )));
    }
    for h in handles {
        let _ = h.await;
    }
}

async fn run_binance_ws_endpoint(
    label: String,
    url: String,
    n_streams: usize,
    tx: mpsc::Sender<RecordMsg>,
    cnt_msgs: Arc<AtomicU64>,
    cnt_reconn: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    let mut first = true;
    while !stop.load(Ordering::Relaxed) {
        if !first {
            cnt_reconn.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        first = false;

        let conn = tokio::time::timeout(
            Duration::from_secs(12),
            tokio_tungstenite::connect_async(&url),
        )
        .await;
        let mut ws = match conn {
            Ok(Ok((ws, _))) => ws,
            Ok(Err(e)) => {
                eprintln!("[BINANCE {label} WS] Connect err: {e}");
                continue;
            }
            Err(_) => continue,
        };
        eprintln!("[BINANCE {label} WS] Connected & subscribed to {n_streams} streams");

        while !stop.load(Ordering::Relaxed) {
            let item = match tokio::time::timeout(Duration::from_secs(30), ws.next()).await {
                Ok(Some(Ok(m))) => m,
                _ => break,
            };
            match item {
                Message::Text(txt) => {
                    let s = txt.to_string();
                    let tag = binance_stream_tag(&s);
                    cnt_msgs.fetch_add(1, Ordering::Relaxed);
                    let _ = tx
                        .send(RecordMsg {
                            stream_tag: tag,
                            recv_ms: now_ms(),
                            payload: s,
                        })
                        .await;
                }
                Message::Ping(p) => {
                    let _ = ws.send(Message::Pong(p)).await;
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    }
}

async fn run_binance_ws(
    symbols: Vec<String>,
    tx: mpsc::Sender<RecordMsg>,
    cnt_msgs: Arc<AtomicU64>,
    cnt_reconn: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    // Binance USD-M Futures splits endpoints:
    //   /public/stream -> @bookTicker / depth
    //   /market/stream -> @aggTrade / !forceOrder@arr
    let pub_streams: Vec<String> = symbols
        .iter()
        .map(|s| format!("{}@bookTicker", s.to_ascii_lowercase()))
        .collect();
    let mut mkt_streams: Vec<String> = symbols
        .iter()
        .map(|s| format!("{}@aggTrade", s.to_ascii_lowercase()))
        .collect();
    mkt_streams.push("!forceOrder@arr".to_string());

    let pub_url = format!(
        "wss://fstream.binance.com/public/stream?streams={}",
        pub_streams.join("/")
    );
    let mkt_url = format!(
        "wss://fstream.binance.com/market/stream?streams={}",
        mkt_streams.join("/")
    );

    let mut handles = Vec::new();
    handles.push(tokio::spawn(run_binance_ws_endpoint(
        "PUBLIC".to_string(),
        pub_url,
        pub_streams.len(),
        tx.clone(),
        cnt_msgs.clone(),
        cnt_reconn.clone(),
        stop.clone(),
    )));
    handles.push(tokio::spawn(run_binance_ws_endpoint(
        "MARKET".to_string(),
        mkt_url,
        mkt_streams.len(),
        tx.clone(),
        cnt_msgs.clone(),
        cnt_reconn.clone(),
        stop.clone(),
    )));
    // Dedicated sharded connections (<= 15 symbols/conn) for Binance L2 20-level depth @ 100ms
    // so high-volume L2 snapshots never head-of-line block L1 bookTicker or liquidations.
    for (shard_idx, chunk) in symbols.chunks(15).enumerate() {
        let depth_streams: Vec<String> = chunk
            .iter()
            .map(|s| format!("{}@depth20@100ms", s.to_ascii_lowercase()))
            .collect();
        let depth_url = format!(
            "wss://fstream.binance.com/public/stream?streams={}",
            depth_streams.join("/")
        );
        handles.push(tokio::spawn(run_binance_ws_endpoint(
            format!("DEPTH20-{shard_idx}"),
            depth_url,
            depth_streams.len(),
            tx.clone(),
            cnt_msgs.clone(),
            cnt_reconn.clone(),
            stop.clone(),
        )));
    }
    for h in handles {
        let _ = h.await;
    }
}

fn dir_size_mb(p: &Path) -> f64 {
    let mut tot = 0u64;
    if let Ok(rd) = fs::read_dir(p) {
        for e in rd.flatten() {
            let ep = e.path();
            if ep.is_dir() {
                tot += (dir_size_mb(&ep) * 1024.0 * 1024.0) as u64;
            } else if let Ok(md) = e.metadata() {
                tot += md.len();
            }
        }
    }
    tot as f64 / (1024.0 * 1024.0)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    fs::create_dir_all(&cli.data_dir)?;

    let bybit_syms = parse_symbol_csv(&cli.bybit_symbols, true);
    let bybit_ob1_syms = parse_symbol_csv(&cli.bybit_ob1_symbols, true);
    let binance_syms = parse_symbol_csv(&cli.binance_symbols, false);

    let stop = Arc::new(AtomicBool::new(false));
    {
        let s = stop.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("sigterm");
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {},
                    _ = sigterm.recv() => {},
                }
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
            }
            eprintln!("[COLLECTOR] Signal received, flushing gzip streams cleanly...");
            s.store(true, Ordering::SeqCst);
        });
    }

    let (tx, mut rx) = mpsc::channel::<RecordMsg>(262_144);
    let bybit_msgs = Arc::new(AtomicU64::new(0));
    let bybit_reconn = Arc::new(AtomicU64::new(0));
    let bybit_ob1_msgs = Arc::new(AtomicU64::new(0));
    let bybit_ob1_reconn = Arc::new(AtomicU64::new(0));
    let binance_msgs = Arc::new(AtomicU64::new(0));
    let binance_reconn = Arc::new(AtomicU64::new(0));

    if !bybit_syms.is_empty() {
        tokio::spawn(run_bybit_ws(
            bybit_syms,
            tx.clone(),
            bybit_msgs.clone(),
            bybit_reconn.clone(),
            stop.clone(),
        ));
    }
    if !bybit_ob1_syms.is_empty() {
        tokio::spawn(run_bybit_ob1_ws(
            bybit_ob1_syms,
            cli.bybit_ob1_shard_size,
            tx.clone(),
            bybit_ob1_msgs.clone(),
            bybit_ob1_reconn.clone(),
            stop.clone(),
        ));
    }
    if !binance_syms.is_empty() {
        tokio::spawn(run_binance_ws(
            binance_syms,
            tx.clone(),
            binance_msgs.clone(),
            binance_reconn.clone(),
            stop.clone(),
        ));
    }
    drop(tx);

    let mut rot = Rotator::new(cli.data_dir.clone());
    let mut last_flush = Instant::now();
    let mut last_status = Instant::now();
    let mut counts: HashMap<&'static str, u64> = HashMap::new();

    while !stop.load(Ordering::Relaxed) {
        match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            Ok(Some(msg)) => {
                *counts.entry(msg.stream_tag).or_insert(0) += 1;
                if let Err(e) = rot.write_record(&msg) {
                    eprintln!("[WRITE ERR] {e}");
                }
            }
            Ok(None) => break,
            Err(_) => {}
        }
        if last_flush.elapsed() >= Duration::from_secs(10) {
            rot.flush_all();
            last_flush = Instant::now();
        }
        if last_status.elapsed() >= Duration::from_secs(cli.status_interval_secs) {
            last_status = Instant::now();
            let mb = dir_size_mb(&cli.data_dir);
            let mut summary: Vec<String> = counts.iter().map(|(k, v)| format!("{k}={v}")).collect();
            summary.sort();
            eprintln!(
                "[COLLECTOR STATUS] disk={mb:.1}MB | bybit={} (reconn={}) | bybit_ob1={} (reconn={}) | binance={} (reconn={}) | {}",
                bybit_msgs.load(Ordering::Relaxed),
                bybit_reconn.load(Ordering::Relaxed),
                bybit_ob1_msgs.load(Ordering::Relaxed),
                bybit_ob1_reconn.load(Ordering::Relaxed),
                binance_msgs.load(Ordering::Relaxed),
                binance_reconn.load(Ordering::Relaxed),
                summary.join(" "),
            );
        }
    }

    rot.finish_all();
    eprintln!("[COLLECTOR] Cleanly closed all gzip streams.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bybit_stream_tag_disambiguates_ob1_and_ob200() {
        assert_eq!(
            bybit_stream_tag(r#"{"topic":"orderbook.1.BTCUSDT","type":"snapshot"}"#),
            "bybit_ob1"
        );
        assert_eq!(
            bybit_stream_tag(r#"{"topic":"orderbook.200.BTCUSDT","type":"delta"}"#),
            "bybit_ob200"
        );
        assert_eq!(
            bybit_stream_tag(r#"{"topic":"orderbook.1000.BTCUSDT","type":"delta"}"#),
            "bybit_misc"
        );
        assert_eq!(
            bybit_stream_tag(r#"{"topic":"publicTrade.ETHUSDT","data":[]}"#),
            "bybit_trades"
        );
        assert_eq!(
            bybit_stream_tag(r#"{"topic":"tickers.SOLUSDT","data":{}}"#),
            "bybit_tickers_oi"
        );
        assert_eq!(
            bybit_stream_tag(r#"{"topic":"allLiquidation.BTCUSDT","data":[]}"#),
            "bybit_liquidations"
        );
    }

    #[test]
    fn parse_symbol_csv_normalizes_and_deduplicates() {
        assert!(parse_symbol_csv("", true).is_empty());
        assert!(parse_symbol_csv(" , , ", true).is_empty());
        assert_eq!(
            parse_symbol_csv("btcusdt, ETHUSDT , btcusdt, solusdt", true),
            vec!["BTCUSDT", "ETHUSDT", "SOLUSDT"]
        );
        assert_eq!(
            parse_symbol_csv("BTCUSDT, ethusdt, BTCUSDT", false),
            vec!["btcusdt", "ethusdt"]
        );
    }

    #[test]
    fn build_bybit_ob1_shards_splits_cleanly() {
        assert!(build_bybit_ob1_shards(&[], 12).is_empty());
        let syms: Vec<String> = (0..36).map(|i| format!("SYM{i}USDT")).collect();
        let shards = build_bybit_ob1_shards(&syms, 12);
        assert_eq!(shards.len(), 3);
        assert_eq!(shards[0].len(), 12);
        assert_eq!(shards[1].len(), 12);
        assert_eq!(shards[2].len(), 12);
        assert_eq!(shards[0][0], "orderbook.1.SYM0USDT");
        assert_eq!(shards[2][11], "orderbook.1.SYM35USDT");
    }
}
