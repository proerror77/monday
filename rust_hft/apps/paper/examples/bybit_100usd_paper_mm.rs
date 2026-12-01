//! `$100` Binance-lead -> Bybit-lag maker paper runner (PAPER ONLY).
//!
//! Safety boundary:
//! - Public market data WS + optional signed READ-ONLY `GET /v5/account/fee-rate` (zero POST/order calls).
//! - All fills are simulated by `strategy_lob_flow_grid::LeadLagPaperEngine` (queue-position + latency model).
//!
//! The EXACT same live event stream feeds parallel arms comparing `tokyo_10ms` vs `local_120ms`
//! and Round 24 `zero_fee_tick_capture_100usd` (+1 tick passive TP hold) vs Round 23 immediate flatten.
//! All events are stamped with the LOCAL receive wall-clock (ms) so the two venues share one
//! clock (no cross-venue exchange clock skew inside the simulator).

#[path = "bybit_common/mod.rs"]
mod bybit_common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bybit_common::{env_get, load_env_file, pf, ReadOnlyBybit, ENV_LOCAL_PATH};
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{json, Value};
use strategy_lob_flow_grid::{
    LeadBookTick, LeadLagMakerConfig, LeadLagPaperEngine, SymbolPaperSummary, TargetBookTick,
    TargetPublicTrade,
};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

const DEFAULT_OUT: &str =
    "/Users/proerror/.gemini/antigravity-cli/brain/5a6e9ec1-ba36-4589-af9b-8278a08383af/scratch/bybit_100usd_paper_r25_positive_confirm.json";
const SECS_PER_DAY: f64 = 86_400.0;
const INVENTORY_HOLD_WARN_MS: u64 = 180_000;
const INVENTORY_FLAT_EPS_USD: f64 = 1.0;

#[derive(Parser, Debug)]
#[command(about = "Bybit $100 lead-lag paper maker (PAPER ONLY; public WS + read-only fee-rate GET)")]
struct Cli {
    #[arg(long, default_value = "KORUUSDT,SKDDUSDT,SNXXUSDT,BEUSDT")]
    symbols: String,
    #[arg(long, default_value_t = 120)]
    duration_secs: u64,
    #[arg(long, default_value_t = 100.0)]
    equity_usd: f64,
    /// Fallback maker fee (bps) when account fees are unavailable; also the `flat_2bps` reference arm.
    #[arg(long, default_value_t = 2.0)]
    maker_fee_bps: f64,
    #[arg(long, default_value_t = 15.0)]
    daily_max_loss_pct: f64,
    /// Fetch real per-symbol maker fees via signed read-only `GET /v5/account/fee-rate`.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    use_account_fees: bool,
    #[arg(long, default_value = DEFAULT_OUT)]
    out: PathBuf,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Debug, Clone, Serialize)]
struct InstrumentInfo {
    symbol: String,
    tick_size: f64,
    qty_step: f64,
    min_order_qty: f64,
    min_notional_usd: f64,
}

#[derive(Debug)]
enum Ev {
    Lead(String, LeadBookTick),
    TargetBook(String, TargetBookTick),
    Trade(String, TargetPublicTrade),
}

#[derive(Default)]
struct Counters {
    binance_msgs: AtomicU64,
    binance_book_ticks: AtomicU64,
    bybit_msgs: AtomicU64,
    bybit_book_ticks: AtomicU64,
    bybit_trades: AtomicU64,
}

async fn timed_get(client: &reqwest::Client, url: &str) -> Result<(f64, Value), String> {
    let t0 = Instant::now();
    let resp = client.get(url).send().await.map_err(|e| format!("{url}: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| format!("{url}: {e}"))?;
    let rtt = t0.elapsed().as_secs_f64() * 1000.0;
    if !status.is_success() {
        return Err(format!("{url}: HTTP {status}: {}", body.chars().take(200).collect::<String>()));
    }
    let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    Ok((rtt, v))
}

async fn fetch_instrument(client: &reqwest::Client, sym: &str) -> Result<InstrumentInfo, String> {
    let url = format!("https://api.bybit.com/v5/market/instruments-info?category=linear&symbol={sym}");
    let (_, v) = timed_get(client, &url).await?;
    let item = v
        .pointer("/result/list/0")
        .ok_or_else(|| format!("{sym}: instruments-info returned no list entry"))?;
    let tick = item.pointer("/priceFilter/tickSize").and_then(pf);
    let step = item.pointer("/lotSizeFilter/qtyStep").and_then(pf);
    let min_qty = item.pointer("/lotSizeFilter/minOrderQty").and_then(pf);
    let min_notional = item
        .pointer("/lotSizeFilter/minNotionalValue")
        .and_then(pf)
        .unwrap_or(5.0);
    match (tick, step, min_qty) {
        (Some(t), Some(s), Some(q)) if t > 0.0 && s > 0.0 && q > 0.0 => Ok(InstrumentInfo {
            symbol: sym.to_string(),
            tick_size: t,
            qty_step: s,
            min_order_qty: q,
            min_notional_usd: min_notional,
        }),
        _ => Err(format!("{sym}: incomplete instrument filters")),
    }
}

async fn run_binance_ws(
    symbols: Vec<String>,
    tx: mpsc::UnboundedSender<Ev>,
    counters: Arc<Counters>,
    deadline: Instant,
) -> Result<(), String> {
    let streams: Vec<String> = symbols
        .iter()
        .map(|s| format!("{}@bookTicker", s.to_ascii_lowercase()))
        .collect();
    let url = format!("wss://fstream.binance.com/stream?streams={}", streams.join("/"));
    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async(&url))
        .await
        .map_err(|_| "binance ws connect timeout".to_string())?
        .map_err(|e| format!("binance ws connect: {e}"))?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        let msg = match tokio::time::timeout(remaining, ws.next()).await {
            Err(_) => return Ok(()),
            Ok(None) => return Err("binance ws closed by peer".into()),
            Ok(Some(Err(e))) => return Err(format!("binance ws read: {e}")),
            Ok(Some(Ok(m))) => m,
        };
        match msg {
            Message::Text(txt) => {
                counters.binance_msgs.fetch_add(1, Ordering::Relaxed);
                let ts = now_ms();
                let Ok(v) = serde_json::from_str::<Value>(txt.as_str()) else {
                    continue;
                };
                let Some(d) = v.get("data") else { continue };
                let (Some(sym), Some(b), Some(bq), Some(a), Some(aq)) = (
                    d.get("s").and_then(|x| x.as_str()),
                    d.get("b").and_then(pf),
                    d.get("B").and_then(pf),
                    d.get("a").and_then(pf),
                    d.get("A").and_then(pf),
                ) else {
                    continue;
                };
                counters.binance_book_ticks.fetch_add(1, Ordering::Relaxed);
                let _ = tx.send(Ev::Lead(
                    sym.to_ascii_uppercase(),
                    LeadBookTick {
                        ts_ms: ts,
                        bid: b,
                        bid_qty: bq,
                        ask: a,
                        ask_qty: aq,
                    },
                ));
            }
            Message::Ping(p) => {
                ws.send(Message::Pong(p)).await.map_err(|e| format!("binance pong: {e}"))?;
            }
            Message::Close(_) => return Err("binance ws close frame".into()),
            _ => {}
        }
    }
}

#[derive(Default, Clone, Copy)]
struct TopOfBook {
    bid: Option<(f64, f64)>,
    ask: Option<(f64, f64)>,
}

fn apply_levels(side: &mut Option<(f64, f64)>, levels: &Value) {
    let Some(arr) = levels.as_array() else { return };
    for lvl in arr {
        let (Some(p), Some(q)) = (lvl.get(0).and_then(pf), lvl.get(1).and_then(pf)) else {
            continue;
        };
        if q <= 0.0 {
            if side.map(|(sp, _)| (sp - p).abs() < f64::EPSILON * p.abs().max(1.0)).unwrap_or(false) {
                *side = None;
            }
        } else {
            *side = Some((p, q));
        }
    }
}

async fn run_bybit_ws(
    symbols: Vec<String>,
    tx: mpsc::UnboundedSender<Ev>,
    counters: Arc<Counters>,
    deadline: Instant,
) -> Result<(), String> {
    let url = "wss://stream.bybit.com/v5/public/linear";
    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async(url))
        .await
        .map_err(|_| "bybit ws connect timeout".to_string())?
        .map_err(|e| format!("bybit ws connect: {e}"))?;
    let args: Vec<String> = symbols
        .iter()
        .flat_map(|s| [format!("orderbook.1.{s}"), format!("publicTrade.{s}")])
        .collect();
    ws.send(Message::Text(json!({"op": "subscribe", "args": args}).to_string().into()))
        .await
        .map_err(|e| format!("bybit subscribe: {e}"))?;

    let mut books: BTreeMap<String, TopOfBook> = BTreeMap::new();
    let mut ping_iv = tokio::time::interval(Duration::from_secs(20));
    ping_iv.tick().await;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        let msg = tokio::select! {
            _ = tokio::time::sleep(remaining) => return Ok(()),
            _ = ping_iv.tick() => {
                ws.send(Message::Text(json!({"op": "ping"}).to_string().into()))
                    .await
                    .map_err(|e| format!("bybit ping: {e}"))?;
                continue;
            }
            m = ws.next() => match m {
                None => return Err("bybit ws closed by peer".into()),
                Some(Err(e)) => return Err(format!("bybit ws read: {e}")),
                Some(Ok(m)) => m,
            },
        };
        match msg {
            Message::Text(txt) => {
                counters.bybit_msgs.fetch_add(1, Ordering::Relaxed);
                let ts = now_ms();
                let Ok(v) = serde_json::from_str::<Value>(txt.as_str()) else {
                    continue;
                };
                let Some(topic) = v.get("topic").and_then(|t| t.as_str()) else {
                    continue;
                };
                let Some(data) = v.get("data") else { continue };
                if let Some(sym) = topic.strip_prefix("orderbook.1.") {
                    let is_snapshot = v.get("type").and_then(|t| t.as_str()) == Some("snapshot");
                    let book = books.entry(sym.to_string()).or_default();
                    if is_snapshot {
                        *book = TopOfBook::default();
                    }
                    if let Some(b) = data.get("b") {
                        apply_levels(&mut book.bid, b);
                    }
                    if let Some(a) = data.get("a") {
                        apply_levels(&mut book.ask, a);
                    }
                    if let (Some((bp, bq)), Some((ap, aq))) = (book.bid, book.ask) {
                        counters.bybit_book_ticks.fetch_add(1, Ordering::Relaxed);
                        let _ = tx.send(Ev::TargetBook(
                            sym.to_string(),
                            TargetBookTick {
                                ts_ms: ts,
                                bid: bp,
                                bid_qty: bq,
                                ask: ap,
                                ask_qty: aq,
                            },
                        ));
                    }
                } else if let Some(sym) = topic.strip_prefix("publicTrade.") {
                    let Some(arr) = data.as_array() else { continue };
                    for t in arr {
                        let (Some(p), Some(q), Some(side)) = (
                            t.get("p").and_then(pf),
                            t.get("v").and_then(pf),
                            t.get("S").and_then(|s| s.as_str()),
                        ) else {
                            continue;
                        };
                        counters.bybit_trades.fetch_add(1, Ordering::Relaxed);
                        let _ = tx.send(Ev::Trade(
                            sym.to_string(),
                            TargetPublicTrade {
                                ts_ms: ts,
                                price: p,
                                qty: q,
                                // `Sell` => market seller hit the Bid => buyer is the resting maker.
                                is_buyer_maker: side.eq_ignore_ascii_case("Sell"),
                            },
                        ));
                    }
                }
            }
            Message::Ping(p) => {
                ws.send(Message::Pong(p)).await.map_err(|e| format!("bybit pong: {e}"))?;
            }
            Message::Close(_) => return Err("bybit ws close frame".into()),
            _ => {}
        }
    }
}

/// Reconnect wrapper: a dropped WS (e.g. TLS EOF) is retried until the deadline; each drop is recorded.
async fn binance_with_reconnect(
    symbols: Vec<String>,
    tx: mpsc::UnboundedSender<Ev>,
    counters: Arc<Counters>,
    deadline: Instant,
) -> Vec<String> {
    let mut events = Vec::new();
    while Instant::now() < deadline {
        match run_binance_ws(symbols.clone(), tx.clone(), counters.clone(), deadline).await {
            Ok(()) => break,
            Err(e) => {
                events.push(format!("binance ws dropped, reconnecting: {e}"));
                tokio::time::sleep(Duration::from_millis(1000)).await;
            }
        }
    }
    events
}

async fn bybit_with_reconnect(
    symbols: Vec<String>,
    tx: mpsc::UnboundedSender<Ev>,
    counters: Arc<Counters>,
    deadline: Instant,
) -> Vec<String> {
    let mut events = Vec::new();
    while Instant::now() < deadline {
        match run_bybit_ws(symbols.clone(), tx.clone(), counters.clone(), deadline).await {
            Ok(()) => break,
            Err(e) => {
                events.push(format!("bybit ws dropped, reconnecting: {e}"));
                tokio::time::sleep(Duration::from_millis(1000)).await;
            }
        }
    }
    events
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
enum RiskTier {
    Normal,
    Warn5Pct,
    ReduceOnly10Pct,
    HardKill15Pct,
}

#[derive(Debug, Serialize)]
struct TierTransition {
    ts_ms: u64,
    tier: RiskTier,
    portfolio_net_pnl_usd: f64,
}

struct Profile {
    name: &'static str,
    latency_ms: u64,
    fee_mode: &'static str,
    maker_fee_bps_by_symbol: BTreeMap<String, f64>,
    engines: BTreeMap<String, LeadLagPaperEngine>,
    last_net: BTreeMap<String, f64>,
    inv_since: BTreeMap<String, u64>,
    inv_warned: BTreeMap<String, bool>,
    inventory_hold_warnings: Vec<String>,
    tier: RiskTier,
    worst_tier: RiskTier,
    tier_log: Vec<TierTransition>,
    halted_at_ms: Option<u64>,
    peak_net: f64,
    max_drawdown_usd: f64,
    equity_usd: f64,
    daily_max_loss_pct: f64,
}

impl Profile {
    fn portfolio_net(&self) -> f64 {
        self.last_net.values().sum()
    }

    fn feed(&mut self, sym: &str, ev: &Ev, ts: u64) {
        if self.halted_at_ms.is_some() {
            return;
        }
        let Some(eng) = self.engines.get_mut(sym) else {
            return;
        };
        match ev {
            Ev::Lead(_, t) => eng.on_lead_tick(*t),
            Ev::TargetBook(_, t) => eng.on_target_tick(*t),
            Ev::Trade(_, t) => eng.on_target_trade(*t),
        }
        let net = eng.net_pnl_usd();
        let inv = eng.inventory_usd();
        self.last_net.insert(sym.to_string(), net);

        // Inventory hold-duration warning (> 180 s non-flat).
        if inv.abs() >= INVENTORY_FLAT_EPS_USD {
            let since = *self.inv_since.entry(sym.to_string()).or_insert(ts);
            if ts.saturating_sub(since) > INVENTORY_HOLD_WARN_MS
                && !self.inv_warned.get(sym).copied().unwrap_or(false)
            {
                self.inv_warned.insert(sym.to_string(), true);
                self.inventory_hold_warnings.push(format!(
                    "{sym}: inventory ${inv:.2} held > {}s",
                    INVENTORY_HOLD_WARN_MS / 1000
                ));
            }
        } else {
            self.inv_since.remove(sym);
            self.inv_warned.remove(sym);
        }

        // Portfolio drawdown + 3-tier daily guard.
        let port = self.portfolio_net();
        self.peak_net = self.peak_net.max(port);
        self.max_drawdown_usd = self.max_drawdown_usd.max(self.peak_net - port);
        let loss_pct = -port / self.equity_usd * 100.0;
        let hard = self.daily_max_loss_pct;
        let new_tier = if loss_pct >= hard {
            RiskTier::HardKill15Pct
        } else if loss_pct >= hard * (2.0 / 3.0) {
            RiskTier::ReduceOnly10Pct
        } else if loss_pct >= hard * (1.0 / 3.0) {
            RiskTier::Warn5Pct
        } else {
            RiskTier::Normal
        };
        if new_tier != self.tier {
            self.tier = new_tier;
            self.worst_tier = self.worst_tier.max(new_tier);
            self.tier_log.push(TierTransition {
                ts_ms: ts,
                tier: new_tier,
                portfolio_net_pnl_usd: port,
            });
            eprintln!(
                "[paper-mm][{}] risk tier -> {:?} (portfolio net ${:.4}, loss {:.2}%)",
                self.name, new_tier, port, loss_pct
            );
            let (clip_scale, force_ro) = match new_tier {
                RiskTier::Normal => (1.0, false),
                RiskTier::Warn5Pct => (0.5, false),
                RiskTier::ReduceOnly10Pct => (0.5, true),
                RiskTier::HardKill15Pct => (0.0, true),
            };
            for e in self.engines.values_mut() {
                e.set_portfolio_risk_controls(clip_scale, force_ro, ts);
            }
            if new_tier == RiskTier::HardKill15Pct {
                // Hard portfolio kill: freeze the whole profile (no further events processed).
                self.halted_at_ms = Some(ts);
            }
        }
    }
}

#[derive(Debug, Serialize)]
struct PerSymbolReport {
    summary: SymbolPaperSummary,
    extrapolated_daily_volume_usd: f64,
}

#[derive(Debug, Serialize)]
struct PortfolioReport {
    fills: u64,
    buy_fills: u64,
    sell_fills: u64,
    volume_usd: f64,
    extrapolated_daily_volume_usd: f64,
    fees_paid_usd: f64,
    realized_pnl_usd: f64,
    unrealized_pnl_usd: f64,
    net_pnl_usd: f64,
    net_pnl_bps_per_volume: f64,
    max_drawdown_usd: f64,
    cancel_first_saves: u64,
    quotes_placed: u64,
    cancels_sent: u64,
    avg_markout_1s_bps_fill_weighted: f64,
    avg_markout_5s_bps_fill_weighted: f64,
    avg_markout_30s_bps_fill_weighted: f64,
    kill_switch_triggered_symbols: Vec<String>,
    portfolio_hard_kill_triggered: bool,
    portfolio_halted_at_ms: Option<u64>,
    final_risk_tier: RiskTier,
    risk_tier_log: Vec<TierTransition>,
    inventory_hold_warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ProfileReport {
    simulated_order_latency_ms: u64,
    fee_mode: &'static str,
    maker_fee_bps_by_symbol: BTreeMap<String, f64>,
    risk_tier_reached: RiskTier,
    max_portfolio_drawdown_usd: f64,
    portfolio: PortfolioReport,
    symbols: Vec<PerSymbolReport>,
}

fn build_profile_report(p: &Profile, end_ms: u64, run_secs: f64) -> ProfileReport {
    let mut symbols = Vec::new();
    let mut port = PortfolioReport {
        fills: 0,
        buy_fills: 0,
        sell_fills: 0,
        volume_usd: 0.0,
        extrapolated_daily_volume_usd: 0.0,
        fees_paid_usd: 0.0,
        realized_pnl_usd: 0.0,
        unrealized_pnl_usd: 0.0,
        net_pnl_usd: 0.0,
        net_pnl_bps_per_volume: 0.0,
        max_drawdown_usd: p.max_drawdown_usd,
        cancel_first_saves: 0,
        quotes_placed: 0,
        cancels_sent: 0,
        avg_markout_1s_bps_fill_weighted: 0.0,
        avg_markout_5s_bps_fill_weighted: 0.0,
        avg_markout_30s_bps_fill_weighted: 0.0,
        kill_switch_triggered_symbols: Vec::new(),
        portfolio_hard_kill_triggered: p.halted_at_ms.is_some(),
        portfolio_halted_at_ms: p.halted_at_ms,
        final_risk_tier: p.tier,
        risk_tier_log: Vec::new(),
        inventory_hold_warnings: p.inventory_hold_warnings.clone(),
    };
    let (mut m1, mut m5, mut m30) = (0.0, 0.0, 0.0);
    for (sym, eng) in &p.engines {
        let s = eng.summary(end_ms);
        port.fills += s.fills_count;
        port.buy_fills += s.buy_fills;
        port.sell_fills += s.sell_fills;
        port.volume_usd += s.total_volume_usd;
        port.fees_paid_usd += s.fees_paid_usd;
        port.realized_pnl_usd += s.realized_pnl_usd;
        port.unrealized_pnl_usd += s.unrealized_pnl_usd;
        port.net_pnl_usd += s.net_pnl_usd;
        port.cancel_first_saves += s.cancel_first_saves;
        port.quotes_placed += s.quotes_placed;
        port.cancels_sent += s.cancels_sent;
        m1 += s.avg_markout_1s_bps * s.fills_count as f64;
        m5 += s.avg_markout_5s_bps * s.fills_count as f64;
        m30 += s.avg_markout_30s_bps * s.fills_count as f64;
        if s.kill_switch_triggered {
            port.kill_switch_triggered_symbols.push(sym.clone());
        }
        symbols.push(PerSymbolReport {
            extrapolated_daily_volume_usd: s.total_volume_usd / run_secs * SECS_PER_DAY,
            summary: s,
        });
    }
    if port.fills > 0 {
        let n = port.fills as f64;
        port.avg_markout_1s_bps_fill_weighted = m1 / n;
        port.avg_markout_5s_bps_fill_weighted = m5 / n;
        port.avg_markout_30s_bps_fill_weighted = m30 / n;
    }
    if port.volume_usd > 0.0 {
        port.net_pnl_bps_per_volume = port.net_pnl_usd / port.volume_usd * 10_000.0;
    }
    port.extrapolated_daily_volume_usd = port.volume_usd / run_secs * SECS_PER_DAY;
    port.risk_tier_log = p
        .tier_log
        .iter()
        .map(|t| TierTransition {
            ts_ms: t.ts_ms,
            tier: t.tier,
            portfolio_net_pnl_usd: t.portfolio_net_pnl_usd,
        })
        .collect();
    ProfileReport {
        simulated_order_latency_ms: p.latency_ms,
        fee_mode: p.fee_mode,
        maker_fee_bps_by_symbol: p.maker_fee_bps_by_symbol.clone(),
        risk_tier_reached: p.worst_tier,
        max_portfolio_drawdown_usd: p.max_drawdown_usd,
        portfolio: port,
        symbols,
    }
}

/// Per-symbol maker/taker fee rates (bps) from signed read-only `GET /v5/account/fee-rate`.
async fn fetch_account_fees(
    api: &ReadOnlyBybit,
) -> Result<BTreeMap<String, (f64, f64)>, String> {
    let v = api.get("/v5/account/fee-rate", "category=linear").await?;
    let list = v["result"]["list"].as_array().cloned().unwrap_or_default();
    let mut out = BTreeMap::new();
    for item in &list {
        let (Some(sym), Some(m), Some(t)) = (
            item.get("symbol").and_then(|s| s.as_str()),
            item.get("makerFeeRate").and_then(pf),
            item.get("takerFeeRate").and_then(pf),
        ) else {
            continue;
        };
        out.insert(sym.to_string(), (m * 10_000.0, t * 10_000.0));
    }
    if out.is_empty() {
        return Err("fee-rate returned no symbols".into());
    }
    Ok(out)
}

#[derive(Clone, Copy)]
enum FeeMode {
    /// Round 24 `zero_fee_tick_capture_100usd` (+1 tick passive TP hold) on real account fees.
    ActualR24,
    /// Round 23 control (`tuned_coarse_tick_100usd` immediate flatten) on real account fees.
    ActualR23Control,
    /// Flat 2 bps reference fee.
    Flat,
}

fn make_profile(
    name: &'static str,
    latency_ms: u64,
    fee_mode: FeeMode,
    cli: &Cli,
    instruments: &[InstrumentInfo],
    account_fees: &BTreeMap<String, (f64, f64)>,
    skipped: &mut Vec<String>,
) -> Result<Profile, String> {
    let kill_loss = cli.equity_usd * cli.daily_max_loss_pct / 100.0;
    let mut engines = BTreeMap::new();
    let mut fee_by_symbol = BTreeMap::new();
    for ins in instruments {
        let maker_fee_bps = match fee_mode {
            FeeMode::ActualR24 | FeeMode::ActualR23Control => account_fees
                .get(&ins.symbol)
                .map(|f| f.0)
                .unwrap_or(cli.maker_fee_bps),
            FeeMode::Flat => cli.maker_fee_bps,
        };
        let mut cfg = if matches!(fee_mode, FeeMode::ActualR24) && maker_fee_bps <= 0.0 {
            let mut c = LeadLagMakerConfig::zero_fee_tick_capture_100usd(
                ins.symbol.clone(),
                ins.tick_size,
                ins.qty_step,
                ins.min_order_qty,
                ins.min_notional_usd,
            );
            c.equity_usd = cli.equity_usd;
            c.order_clip_usd = 0.2 * cli.equity_usd;
            c.max_notional_usd = 0.6 * cli.equity_usd;
            c.reduce_only_threshold_usd = 0.4 * cli.equity_usd;
            c.soft_flatten_usd = 0.35 * cli.equity_usd;
            c
        } else {
            let mut c = LeadLagMakerConfig::tuned_coarse_tick_100usd(
                ins.symbol.clone(),
                ins.tick_size,
                ins.qty_step,
                ins.min_order_qty,
                ins.min_notional_usd,
            );
            c.equity_usd = cli.equity_usd;
            c.order_clip_usd = 0.2 * cli.equity_usd;
            c.max_notional_usd = 1.2 * cli.equity_usd;
            c.reduce_only_threshold_usd = 0.6 * cli.equity_usd;
            c.maker_fee_bps = maker_fee_bps;
            if maker_fee_bps <= 0.0 {
                c.min_edge_over_fee_bps = 2.2;
                c.cancel_trigger_edge_bps = 0.9;
                c.flatten_min_edge_over_fee_bps = 0.2;
            }
            c
        };
        cfg.daily_kill_switch_loss_usd = kill_loss;
        cfg.simulated_order_latency_ms = latency_ms;
        if let Err(e) = cfg.validate() {
            let msg = format!("{}: skipped (config validate failed: {e})", ins.symbol);
            if !skipped.contains(&msg) {
                skipped.push(msg);
            }
            continue;
        }
        fee_by_symbol.insert(ins.symbol.clone(), maker_fee_bps);
        engines.insert(ins.symbol.clone(), LeadLagPaperEngine::new(cfg));
    }
    if engines.is_empty() {
        return Err("no tradable symbols after instrument/config validation".into());
    }
    Ok(Profile {
        name,
        latency_ms,
        fee_mode: match fee_mode {
            FeeMode::ActualR24 => "actual_account_fees_r24_tp_hold",
            FeeMode::ActualR23Control => "actual_account_fees_r23_control",
            FeeMode::Flat => "flat_reference_fee",
        },
        maker_fee_bps_by_symbol: fee_by_symbol,
        engines,
        last_net: BTreeMap::new(),
        inv_since: BTreeMap::new(),
        inv_warned: BTreeMap::new(),
        inventory_hold_warnings: Vec::new(),
        tier: RiskTier::Normal,
        worst_tier: RiskTier::Normal,
        tier_log: Vec::new(),
        halted_at_ms: None,
        peak_net: 0.0,
        max_drawdown_usd: 0.0,
        equity_usd: cli.equity_usd,
        daily_max_loss_pct: cli.daily_max_loss_pct,
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let symbols: Vec<String> = cli
        .symbols
        .split(',')
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();
    if symbols.is_empty() {
        return Err("--symbols is empty".into());
    }
    let mut errors: Vec<String> = Vec::new();

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    // 1. Baseline REST RTT telemetry (public endpoints, no auth).
    let bybit_rtt = timed_get(&http, "https://api.bybit.com/v5/market/time")
        .await
        .map(|(r, _)| r)
        .map_err(|e| errors.push(format!("bybit rest rtt: {e}")))
        .ok();
    let binance_rtt = timed_get(&http, "https://fapi.binance.com/fapi/v1/ping")
        .await
        .map(|(r, _)| r)
        .map_err(|e| errors.push(format!("binance rest rtt: {e}")))
        .ok();

    // 2. Exact per-symbol instrument precision (Bybit V5 public REST).
    let mut instruments = Vec::new();
    for sym in &symbols {
        match fetch_instrument(&http, sym).await {
            Ok(i) => instruments.push(i),
            Err(e) => errors.push(format!("instrument fetch: {e}")),
        }
    }
    if instruments.is_empty() {
        return Err(format!("no instruments resolved; errors: {errors:?}").into());
    }

    // 2b. Real per-symbol maker fees (signed READ-ONLY GET). Credentials are never printed.
    let mut account_fees: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    let mut fee_source = "cli_fallback_flat";
    let mut api_key_masked: Option<String> = None;
    if cli.use_account_fees {
        let env_file = load_env_file(ENV_LOCAL_PATH);
        let live_enabled = env_get(&env_file, "BYBIT_LIVE_ENABLED").unwrap_or_default();
        let mode = env_get(&env_file, "HFT_EXECUTION_MODE").unwrap_or_default();
        if mode != "Paper" || live_enabled != "false" {
            errors.push("account fees skipped: Paper/live-disabled gates not satisfied".into());
        } else if let Some(api) = ReadOnlyBybit::from_env(&env_file) {
            api_key_masked = Some(api.api_key_masked().to_string());
            match fetch_account_fees(&api).await {
                Ok(f) => {
                    account_fees = f;
                    fee_source = "bybit_v5_account_fee_rate";
                }
                Err(e) => errors.push(format!("account fee-rate: {e}")),
            }
        } else {
            errors.push("account fees skipped: no API credentials available".into());
        }
    }
    let fees_selected: BTreeMap<String, Value> = instruments
        .iter()
        .map(|i| {
            let v = account_fees
                .get(&i.symbol)
                .map(|(m, t)| json!({"maker_fee_bps": m, "taker_fee_bps": t}))
                .unwrap_or(Value::Null);
            (i.symbol.clone(), v)
        })
        .collect();

    // 3. Parallel arms on the exact same live stream.
    let mut skipped = Vec::new();
    let mut arms: Vec<Profile> = vec![
        make_profile("tokyo_10ms_r24_zero_fee_tp", 10, FeeMode::ActualR24, &cli, &instruments, &account_fees, &mut skipped)?,
        make_profile("local_120ms_r24_zero_fee_tp", 120, FeeMode::ActualR24, &cli, &instruments, &account_fees, &mut skipped)?,
        make_profile("tokyo_10ms_r23_control", 10, FeeMode::ActualR23Control, &cli, &instruments, &account_fees, &mut skipped)?,
        make_profile("tokyo_10ms_flat_2bps", 10, FeeMode::Flat, &cli, &instruments, &account_fees, &mut skipped)?,
    ];
    let live_symbols: Vec<String> = arms[0].engines.keys().cloned().collect();
    eprintln!(
        "[paper-mm] PAPER ONLY | symbols={:?} | duration={}s | equity=${} | fee_source={} | daily_max_loss={}%",
        live_symbols, cli.duration_secs, cli.equity_usd, fee_source, cli.daily_max_loss_pct
    );

    // 4. Dual live WS ingestion.
    let counters = Arc::new(Counters::default());
    let (tx, mut rx) = mpsc::unbounded_channel::<Ev>();
    let deadline = Instant::now() + Duration::from_secs(cli.duration_secs);
    let start_ms = now_ms();
    let bn = tokio::spawn(binance_with_reconnect(
        live_symbols.clone(),
        tx.clone(),
        counters.clone(),
        deadline,
    ));
    let by = tokio::spawn(bybit_with_reconnect(
        live_symbols.clone(),
        tx.clone(),
        counters.clone(),
        deadline,
    ));
    drop(tx);

    let mut last_progress = Instant::now();
    loop {
        let ev = tokio::select! {
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => break,
            ev = rx.recv() => match ev { Some(e) => e, None => break },
        };
        let (sym, ts) = match &ev {
            Ev::Lead(s, t) => (s.clone(), t.ts_ms),
            Ev::TargetBook(s, t) => (s.clone(), t.ts_ms),
            Ev::Trade(s, t) => (s.clone(), t.ts_ms),
        };
        for arm in arms.iter_mut() {
            arm.feed(&sym, &ev, ts);
        }
        if last_progress.elapsed() >= Duration::from_secs(30) {
            last_progress = Instant::now();
            let nets: Vec<String> = arms
                .iter()
                .map(|a| format!("{}=${:.4}", a.name, a.portfolio_net()))
                .collect();
            eprintln!(
                "[paper-mm] t+{}s binance_ticks={} bybit_ticks={} trades={} | {}",
                (now_ms() - start_ms) / 1000,
                counters.binance_book_ticks.load(Ordering::Relaxed),
                counters.bybit_book_ticks.load(Ordering::Relaxed),
                counters.bybit_trades.load(Ordering::Relaxed),
                nets.join(" "),
            );
        }
    }
    let end_ms = now_ms();
    let run_secs = ((end_ms - start_ms) as f64 / 1000.0).max(1.0);

    for (name, h) in [("binance", bn), ("bybit", by)] {
        match tokio::time::timeout(Duration::from_secs(3), h).await {
            Ok(Ok(evs)) => errors.extend(evs),
            Ok(Err(e)) => errors.push(format!("{name} ws task join: {e}")),
            Err(_) => {}
        }
    }

    let mut profiles_json = serde_json::Map::new();
    for arm in &arms {
        let rep = build_profile_report(arm, end_ms, run_secs);
        let p = &rep.portfolio;
        eprintln!(
            "[paper-mm][{}] fills={} vol=${:.2} fees=${:.4} net=${:.4} maxDD=${:.4} saves={} momentum_veto={} markout 1s/5s/30s={:.2}/{:.2}/{:.2}bps tier={:?}",
            arm.name,
            p.fills,
            p.volume_usd,
            p.fees_paid_usd,
            p.net_pnl_usd,
            rep.max_portfolio_drawdown_usd,
            p.cancel_first_saves,
            rep.symbols.iter().map(|s| s.summary.momentum_veto_cancels).sum::<u64>(),
            p.avg_markout_1s_bps_fill_weighted,
            p.avg_markout_5s_bps_fill_weighted,
            p.avg_markout_30s_bps_fill_weighted,
            rep.risk_tier_reached,
        );
        profiles_json.insert(arm.name.to_string(), serde_json::to_value(&rep)?);
    }

    let telemetry = json!({
        "run_secs": run_secs,
        "binance_ws_msgs": counters.binance_msgs.load(Ordering::Relaxed),
        "binance_book_ticks": counters.binance_book_ticks.load(Ordering::Relaxed),
        "bybit_ws_msgs": counters.bybit_msgs.load(Ordering::Relaxed),
        "bybit_book_ticks": counters.bybit_book_ticks.load(Ordering::Relaxed),
        "bybit_public_trades": counters.bybit_trades.load(Ordering::Relaxed),
        "rest_rtt_ms": { "bybit": bybit_rtt, "binance": binance_rtt },
        "clock_note": "all events stamped with local receive wall-clock ms",
    });
    let report = json!({
        "schema_version": "monday.bybit_100usd_paper_r24_zero_fee.v1",
        "generated_at_unix_ms": end_ms,
        "paper_only": true,
        "orders_submitted": false,
        "read_only_signed_get_used": !account_fees.is_empty(),
        "api_key_masked": api_key_masked,
        "fee_source": fee_source,
        "account_fees_selected_symbols": fees_selected,
        "config": {
            "symbols_requested": symbols,
            "symbols_simulated": live_symbols,
            "duration_secs": cli.duration_secs,
            "equity_usd": cli.equity_usd,
            "order_clip_usd": 0.2 * cli.equity_usd,
            "max_notional_usd": 0.6 * cli.equity_usd,
            "reduce_only_threshold_usd": 0.4 * cli.equity_usd,
            "fallback_maker_fee_bps": cli.maker_fee_bps,
            "daily_max_loss_pct": cli.daily_max_loss_pct,
            "per_symbol_kill_switch_usd": cli.equity_usd * cli.daily_max_loss_pct / 100.0,
            "engine_profile": "LeadLagMakerConfig::zero_fee_tick_capture_100usd (+1 tick 20s passive TP hold, 20-45s 0-tick scratch, -18bps/45s stop flatten)",
        },
        "instruments": instruments,
        "skipped_symbols": skipped,
        "telemetry": telemetry,
        "profiles": Value::Object(profiles_json),
        "errors": errors,
        "caveats": [
            "paper fills use a queue-position + latency model, not real exchange matching",
            "extrapolated_daily_volume_usd = volume / run_secs * 86400 from a short sample; not a forecast",
            "all 3 portfolio risk tiers (-5% shrink 50%, -10% force reduce-only, -15% hard kill) are engine-enforced via set_portfolio_risk_controls",
        ],
    });

    if let Some(parent) = cli.out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&cli.out, format!("{}\n", serde_json::to_string_pretty(&report)?))?;
    eprintln!("[paper-mm] wrote report to {}", cli.out.display());

    if counters.binance_book_ticks.load(Ordering::Relaxed) == 0
        && counters.bybit_book_ticks.load(Ordering::Relaxed) == 0
    {
        return Err(format!("no live market data received; errors: {:?}", report["errors"]).into());
    }
    Ok(())
}
