//! Governed Pure-Rust Bybit V5 Dual-Track ML Live-Small Runner + Real-Time Web UI & Risk Control Desk.
//!
//! Tracks (both strictly OOS-validated across 32 unseen holdout partitions at 12ms & 25ms):
//! - Crypto (`2.0 / 5.5 bps`): `CausalGRU-32` (`seq_gru32_crypto.json`) + `HardSL_Trail` (`-2.8*vol` SL, `+3.0*vol` trail, `90s` rev)
//! - Zero-Fee (`0.0 / 2.75 bps`): `v2.1 Dilated 1D-TCN` (`tcn_weights_zerofee_v2.json`) + `BellmanV2` Calibrated ML Exit (`exit_v2_v2tcn_zerofee.json`)
//!
//! Governance & Risk Protection:
//! - Requires explicit `HFT_EXECUTION_MODE=LiveSmall`, `BYBIT_LIVE_ENABLED=true`, and SHA-256 matched `LinearPerpRuntimeContract`.
//! - Enforces 1x isolated leverage (`initialize_symbol_1x`), Bybit server-side DCP (`15s`), single resting order per symbol,
//!   order/symbol/portfolio exposure caps (`$16/$24/$60`), and 3-tier drawdown protection (`-$5/-$10/-$15` hard kill latch).
//! - Real-time anomaly auto-pause engine (reconcile errors >= 3, stale WS > 10s, external unknown positions, exposure breach).
//! - Embedded pure-Rust HTTP Web UI + JSON Control API (token-protected) with custom SVG logo, live positions/orders/radar,
//!   readable structured Chinese audit log viewer, and one-click Pause / Resume / Cancel All / Flatten / Emergency Kill.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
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
use integration::signing::BybitCredentials;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use strategy_lob_flow_grid::{
    ColabSeqModelWeights, DeepExitV3Weights, DeepMetaCriticV2Weights, LearnedExitPolicyWeights,
    SharedMicroFeatureHub, TargetPublicTrade, CRITIC_V2_DIM, EXIT_POLICY_DIM, EXIT_V3_DIM,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, RwLock};
use tokio_tungstenite::tungstenite::Message;

const DASHBOARD_HTML: &str = include_str!("seq_ml_dashboard.html");
const BYBIT_PUBLIC_LINEAR_WS: &str = "wss://stream.bybit.com/v5/public/linear";
const DEFAULT_CRYPTO_SYMS: &str = "ZECUSDT,HYPEUSDT,SOLUSDT,ENAUSDT,DOGEUSDT,1000PEPEUSDT";
const DEFAULT_ZEROFEE_SYMS: &str = "SOXSUSDT,SNDKUSDT,SOXLUSDT,NVDAUSDT,ANTUSDT,SNXXUSDT";
const MAX_HOLD_MS: u64 = 1_200_000; // 20 min max hold
const ENTRY_CHASE_WINDOW_MS: u64 = 5_000;
const EXIT_CHASE_ESCALATE_MS: u64 = 15_000;
const MIN_REQUOTE_MS: u64 = 1_200;
const DEFAULT_MAX_CONCURRENT: usize = 4;
const MAX_WS_TOPICS_PER_CONN: usize = 30;
const MAX_LOG_RING: usize = 400;

#[derive(Parser, Debug)]
#[command(about = "Governed Pure-Rust Bybit Dual-Track ML Live Runner (Crypto GRU-32 + Zero-Fee TCN/BellmanV2) + Web UI")]
struct Cli {
    #[arg(long, default_value = "live-small")]
    mode: String,
    #[arg(long, default_value = DEFAULT_CRYPTO_SYMS)]
    crypto_symbols: String,
    #[arg(long, default_value = DEFAULT_ZEROFEE_SYMS)]
    zerofee_symbols: String,
    #[arg(long)]
    crypto_model: Option<PathBuf>,
    #[arg(long)]
    zerofee_model: Option<PathBuf>,
    #[arg(long)]
    zerofee_exit_policy: Option<PathBuf>,
    /// Phase 1 Module C: 32D Differentiable Deep Optimal-Exit V3 JSON weights (replaces hardcoded Track 1 exit rules).
    #[arg(long)]
    crypto_deep_exit: Option<PathBuf>,
    /// Phase 1 Module B: 28D OOF Deep Meta-Critic V2 JSON weights (replaces hardcoded Track 1 entry thresholds, sizing & SideSlWaveGuard).
    #[arg(long)]
    crypto_meta_critic: Option<PathBuf>,
    #[arg(long)]
    runtime_contract: Option<PathBuf>,
    #[arg(long)]
    emit_contract_to: Option<PathBuf>,
    #[arg(long, default_value_t = 900)]
    warmup_secs: usize,
    #[arg(long, default_value_t = 100.0)]
    order_clip_usd: f64,
    /// Per-trade Hard-SL risk budget as a fraction of live equity (inverse-vol sizing; 0 = legacy fixed clip).
    #[arg(long, default_value_t = 0.004)]
    risk_per_trade_pct: f64,
    #[arg(long, default_value_t = 35.0)]
    min_clip_usd: f64,
    #[arg(long, default_value_t = 160.0)]
    max_clip_usd: f64,
    /// Dynamic single-clip upper bound as a multiple of live equity (e.g. 0.80 for 5x conservative, 2.2 for 10x hedged).
    #[arg(long, default_value_t = 0.80)]
    max_clip_equity_ratio: f64,
    /// Maximum concurrent open positions + active entry chases.
    #[arg(long, default_value_t = DEFAULT_MAX_CONCURRENT)]
    max_concurrent: usize,
    /// Maximum concurrent open positions + active entries on the SAME side (prevents stacking correlated directional bets).
    #[arg(long, default_value_t = 3)]
    max_same_side: usize,
    /// Portfolio net directional exposure cap |Long - Short| as multiple of live equity.
    #[arg(long, default_value_t = 1.8)]
    max_net_exposure_ratio: f64,
    /// Maximum allowed L1 spread (bps) for opening a new Crypto position (2x relaxed for ZeroFee).
    #[arg(long, default_value_t = 3.5)]
    max_entry_spread_bps: f64,
    /// Maximum allowed 1-minute volatility (bps) for opening a new Crypto position (0 = disabled; 4d ablation showed 26bp cap halves profit).
    #[arg(long, default_value_t = 0.0)]
    max_entry_vol_1m_bps: f64,
    /// BTC 5-minute macro impulse guard (bps): blocks counter-trend alt entries when |BTC 5m ret| >= threshold (0 = disabled).
    #[arg(long, default_value_t = 0.0)]
    btc_guard_5m_bps: f64,
    /// BTC 15-minute macro impulse guard (bps): blocks counter-trend alt entries when |BTC 15m ret| >= threshold (0 = disabled).
    #[arg(long, default_value_t = 0.0)]
    btc_guard_15m_bps: f64,
    /// Enable Crypto profit breakeven lock (off by default: 4-day ob200 ablation proved BE lock cuts 4d net profit by -67%).
    #[arg(long, default_value_t = false)]
    enable_breakeven_lock: bool,
    /// Disable fast-flow exhaustion Maker profit-taking once peak >= trail_arm (enabled by default: 4-day ob200 ablation champion V2_0).
    #[arg(long, default_value_t = false)]
    disable_fast_flow_maker_exit: bool,
    /// Per-symbol UTC daily realized loss threshold to cut sizing to 0.5x.
    #[arg(long, default_value_t = 2.0)]
    symbol_daily_shrink_usd: f64,
    /// Per-symbol UTC daily realized loss threshold to halt new entries until UTC midnight.
    #[arg(long, default_value_t = 4.0)]
    symbol_daily_halt_usd: f64,
    /// Enable Track 2 Bi-Directional Trend Breakout PostOnly Maker-Retest engine (180d 6/6 plateau verified).
    #[arg(long, default_value_t = false)]
    enable_track2_trend: bool,
    /// Track 2 single-trade notional clip as fraction of live equity (e.g. 0.45 -> ~$94 on $208 equity).
    #[arg(long, default_value_t = 0.45)]
    track2_clip_equity_ratio: f64,
    /// Track 2 minimum single-trade notional clip (USD).
    #[arg(long, default_value_t = 50.0)]
    track2_min_clip_usd: f64,
    /// Track 2 maximum single-trade notional clip (USD).
    #[arg(long, default_value_t = 150.0)]
    track2_max_clip_usd: f64,
    /// Track 2 maximum combined open positions + resting PostOnly retest orders.
    #[arg(long, default_value_t = 3)]
    track2_max_concurrent: usize,
    /// Track 2 breakout channel lookback in 1h bars (default 24h).
    #[arg(long, default_value_t = 24)]
    track2_ch_hours: usize,
    /// Track 2 resting PostOnly retest order validity window in hours (default 4h).
    #[arg(long, default_value_t = 4)]
    track2_retest_wait_hours: u64,
    /// Track 2 minimum 1h breakout turnover multiple vs channel average (default 1.5x).
    #[arg(long, default_value_t = 1.5)]
    track2_vol_mult: f64,
    /// Track 2 hard stop-loss fraction from entry (default 0.030 = 3.0%).
    #[arg(long, default_value_t = 0.030)]
    track2_sl_pct: f64,
    /// Track 2 favorable excursion to arm trailing stop (default 0.020 = 2.0%).
    #[arg(long, default_value_t = 0.020)]
    track2_trail_act_pct: f64,
    /// Track 2 trailing giveback from running peak/trough (default 0.040 = 4.0%).
    #[arg(long, default_value_t = 0.040)]
    track2_trail_give_pct: f64,
    /// Track 2 maximum position hold duration in hours (default 72h).
    #[arg(long, default_value_t = 72)]
    track2_max_hold_hours: u64,
    /// Atomic persistence file for open Track 2 position ownership across restarts.
    #[arg(long, default_value = "/opt/bybit-paper/out/track2_positions.json")]
    track2_state_file: PathBuf,
    /// Contract fields used only with `--emit-contract-to`.
    #[arg(long, default_value = "monday-bybit-linear-200usd-5x-dual-ml-v1")]
    contract_id: String,
    #[arg(long, default_value_t = 5)]
    contract_leverage: u32,
    #[arg(long, default_value_t = 200.0)]
    contract_capital_usd: f64,
    #[arg(long, default_value_t = 200.0)]
    contract_max_order_usd: f64,
    #[arg(long, default_value_t = 250.0)]
    contract_max_symbol_usd: f64,
    #[arg(long, default_value_t = 900.0)]
    contract_max_total_usd: f64,
    #[arg(long, default_value_t = 10.0)]
    contract_tier1_loss_usd: f64,
    #[arg(long, default_value_t = 20.0)]
    contract_tier2_loss_usd: f64,
    #[arg(long, default_value_t = 30.0)]
    contract_tier3_loss_usd: f64,
    #[arg(long, default_value_t = 0)]
    duration_secs: u64,
    #[arg(long, default_value = "0.0.0.0:8787")]
    ui_bind: String,
    #[arg(long, default_value = "/opt/bybit-paper/logs/seq_ml_live_audit.jsonl")]
    audit_jsonl: PathBuf,
    #[arg(long, default_value = "/opt/bybit-paper/out/HARD_KILL_LATCHED")]
    kill_latch_file: PathBuf,
    #[arg(long, default_value = "/opt/bybit-paper/out/PAUSE_ENTRIES")]
    pause_flag_file: PathBuf,
    #[arg(long, default_value = "/opt/bybit-paper/out/seq_ml_live_latest.json")]
    out: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
enum TrackKind {
    Crypto,
    ZeroFee,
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

#[derive(Debug, Clone)]
struct ActiveChase {
    side: Side,
    reduce_only: bool,
    started_ms: u64,
    last_requote_ms: u64,
    target_notional_usd: f64,
    critic_size_mult: f64,
    reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum PositionOwner {
    Track1MeanRev,
    Track2TrendRetest,
}

#[derive(Debug, Clone)]
struct Track2PendingRetest {
    side: Side,
    limit_px: f64,
    order_id: String,
    expires_ms: u64,
    missing_since_ms: Option<u64>,
    target_notional_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Track2PersistedPos {
    side_sign: f64,
    entry_px: f64,
    best_px: f64,
    trail_armed: bool,
    entered_ms: u64,
}

#[derive(Debug, Clone)]
struct OhlcvBar {
    start_ms: u64,
    high: f64,
    low: f64,
    close: f64,
    turnover: f64,
}

#[derive(Debug, Clone)]
struct Track2ScanResult {
    btc_dir: i8,
    scanned_syms: usize,
    candidates: Vec<(String, Side, f64, f64)>, // (symbol, side, raw_break_px, vol_ratio)
}

struct SymbolLiveState {
    spec: InstrumentSpec,
    track: TrackKind,
    hub: SharedMicroFeatureHub,
    ob_updates: u64,
    trades: u64,
    lead_trades: u64,
    pos_owner: Option<PositionOwner>,
    pos_first_seen_ms: Option<u64>,
    last_entry_avg_price: f64,
    peak_upnl_bps: f64,
    last_open_upnl_usd: f64,
    daily_realized_pnl_usd: f64,
    daily_pnl_utc_day: u64,
    active_chase: Option<ActiveChase>,
    track2_pending: Option<Track2PendingRetest>,
    track2_side_sign: f64,
    track2_best_px: f64,
    track2_trail_armed: bool,
    track2_cooldown_until_ms: u64,
    last_exit_note: String,
    last_trade_close_ms: u64,
    last_flatten_ms: u64,
    entry_requote_blocked_until_ms: u64,
    mid_ring: VecDeque<(u64, f64)>,
    depth_ring: VecDeque<(u64, f64, f64)>,
    upnl_ring: VecDeque<(u64, f64)>,
}

#[derive(Debug)]
enum ControlCmd {
    Pause(String),
    Resume,
    CancelAll,
    FlattenSymbol(String),
    EmergencyKill(String),
}

#[derive(Debug, Clone, Serialize, Default)]
struct UiPositionRow {
    symbol: String,
    track: String,
    signed_qty: f64,
    notional_usd: f64,
    avg_entry_price: f64,
    mark_price: f64,
    unrealized_pnl_usd: f64,
    upnl_bps: f64,
    hold_secs: u64,
    exit_guard: String,
}

#[derive(Debug, Clone, Serialize, Default)]
struct UiOrderRow {
    symbol: String,
    side: String,
    reduce_only: bool,
    price: f64,
    leaves_qty: f64,
    age_secs: u64,
    order_id: String,
}

#[derive(Debug, Clone, Serialize, Default)]
struct UiSymbolRow {
    symbol: String,
    track: String,
    mid: f64,
    spread_bps: f64,
    vol_1m_bps: f64,
    dynamic_clip_usd: f64,
    daily_pnl_usd: f64,
    risk_state: String,
    u_hat: f64,
    p_long: f64,
    p_short: f64,
    pred_bps: f64,
    gate_open: bool,
    grid_secs: usize,
    ob_updates: u64,
    trades: u64,
}

#[derive(Debug, Clone, Serialize, Default)]
struct UiSnapshot {
    updated_iso: String,
    mode: String,
    contract_sha256: String,
    paused: bool,
    pause_reason: String,
    hard_kill_latched: bool,
    warmup_secs: usize,
    warmup_remaining_secs: usize,
    anchor_equity_usd: f64,
    current_equity_usd: f64,
    available_balance_usd: f64,
    session_pnl_usd: f64,
    max_drawdown_usd: f64,
    tier1_loss_usd: f64,
    tier2_loss_usd: f64,
    hard_kill_loss_usd: f64,
    max_leverage: u32,
    risk_tier: String,
    total_exposure_usd: f64,
    net_exposure_usd: f64,
    max_net_exposure_usd: f64,
    max_order_usd: f64,
    max_symbol_exposure_usd: f64,
    max_total_exposure_usd: f64,
    orders_submitted: u64,
    orders_cancelled: u64,
    real_fills_logged: u64,
    emergency_flattens: u64,
    ws_msgs: u64,
    ws_reconnects: u64,
    ws_age_secs: u64,
    reconcile_error_streak: u64,
    track2_enabled: bool,
    track2_btc_regime: i8,
    track2_active_slots: usize,
    deep_exit_enabled: bool,
    meta_critic_enabled: bool,
    positions: Vec<UiPositionRow>,
    open_orders: Vec<UiOrderRow>,
    symbols: Vec<UiSymbolRow>,
}

struct SharedUiState {
    snapshot: RwLock<UiSnapshot>,
    logs: RwLock<VecDeque<Value>>,
    auth_token: String,
    ctrl_tx: mpsc::UnboundedSender<ControlCmd>,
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

fn pf(v: &Value) -> Option<f64> {
    match v {
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

fn decimals_from_step_str(s: &str) -> usize {
    let s = s.trim().trim_end_matches('0');
    match s.split_once('.') {
        Some((_, frac)) => frac.len(),
        None => 0,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymbolRiskThrottle {
    Normal,
    HalfThrottle,
    Halted,
}

impl SymbolRiskThrottle {
    fn from_daily_pnl(daily_pnl_usd: f64, shrink_loss_usd: f64, halt_loss_usd: f64) -> Self {
        if halt_loss_usd > 0.0 && daily_pnl_usd <= -halt_loss_usd {
            Self::Halted
        } else if shrink_loss_usd > 0.0 && daily_pnl_usd <= -shrink_loss_usd {
            Self::HalfThrottle
        } else {
            Self::Normal
        }
    }

    fn scale(self) -> f64 {
        match self {
            Self::Normal => 1.0,
            Self::HalfThrottle => 0.5,
            Self::Halted => 0.0,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::HalfThrottle => "HalfThrottle",
            Self::Halted => "Halted",
        }
    }
}

/// Volatility-targeted inverse-vol sizing with signal-conviction tilt and account/symbol throttles.
#[allow(clippy::too_many_arguments)]
fn compute_inverse_vol_clip_usd(
    track: TrackKind,
    vol_1m_bps: f64,
    u_hat: f64,
    eq_now: f64,
    legacy_clip_usd: f64,
    risk_per_trade_pct: f64,
    min_clip_usd: f64,
    max_clip_usd: f64,
    max_clip_equity_ratio: f64,
    account_scale: f64,
    symbol_throttle: SymbolRiskThrottle,
) -> f64 {
    let sym_scale = symbol_throttle.scale();
    if sym_scale <= 0.0 || account_scale <= 0.0 {
        return 0.0;
    }
    let eq_cap = (eq_now * max_clip_equity_ratio.max(0.1)).max(min_clip_usd);
    let base_notional = if risk_per_trade_pct > 0.0 {
        let vn = vol_1m_bps.clamp(4.0, 60.0);
        let hard_sl_bps = match track {
            TrackKind::Crypto => (2.8 * vn).clamp(24.0, 65.0),
            TrackKind::ZeroFee => (5.5 * vn).clamp(55.0, 130.0),
        };
        let risk_usd = (eq_now * risk_per_trade_pct).clamp(0.25, 25.0);
        // Conviction tilt in [0.85x, 1.25x] based on signal magnitude
        let conv_mult = (0.85 + 0.25 * (u_hat.abs() - 0.35).clamp(0.0, 1.6)).clamp(0.85, 1.25);
        (risk_usd / (hard_sl_bps * 1e-4)) * conv_mult
    } else {
        legacy_clip_usd.min(eq_now * 0.55)
    };
    let eff_max = max_clip_usd.min(eq_cap);
    let scaled = base_notional.clamp(min_clip_usd, eff_max) * account_scale * sym_scale;
    if scaled < min_clip_usd * 0.5 {
        0.0
    } else {
        scaled
    }
}

/// Computes live signed net directional exposure across all open positions and resting entry orders.
fn compute_net_signed_exposure_usd(venue_state: &VenueReconciledState) -> f64 {
    let mut net = 0.0;
    for pos in venue_state.positions.values() {
        if pos.signed_qty.abs() > 1e-12 {
            let px = if pos.mark_price > 0.0 {
                pos.mark_price
            } else {
                pos.avg_entry_price
            };
            net += pos.signed_qty * px;
        }
    }
    for ord in &venue_state.open_orders {
        if !ord.reduce_only && ord.leaves_qty > 0.0 && ord.price > 0.0 {
            let sign = if ord.side == Side::Buy { 1.0 } else { -1.0 };
            net += sign * ord.leaves_qty * ord.price;
        }
    }
    net
}

/// Maximum new notional allowed on `side` without violating |net_signed + side * notional| <= max_net_usd.
/// Opposite-side hedge orders that reduce |net_signed| receive full hedge allowance!
fn net_directional_room_usd(net_signed: f64, side: Side, max_net_usd: f64) -> f64 {
    if max_net_usd <= 0.0 {
        return f64::INFINITY;
    }
    let dir = if side == Side::Buy { 1.0 } else { -1.0 };
    if dir > 0.0 {
        (max_net_usd - net_signed).max(0.0)
    } else {
        (max_net_usd + net_signed).max(0.0)
    }
}

/// Expiring-hedge-resistant net directional room + same-side gross cap:
/// Excludes opposite-side positions that are actively exiting or nearing 20m timeout (>=17m old)
/// from providing temporary hedge credit, and enforces an independent same-side gross ceiling.
fn compute_effective_entry_net_room_usd(
    venue_state: &VenueReconciledState,
    expiring_or_exiting_syms: &HashSet<String>,
    side: Side,
    max_net_usd: f64,
) -> f64 {
    if max_net_usd <= 0.0 {
        return f64::INFINITY;
    }
    let new_dir = if side == Side::Buy { 1.0 } else { -1.0 };
    let mut eff_net = 0.0;
    let mut same_side_gross = 0.0;

    for (sym, pos) in &venue_state.positions {
        if pos.signed_qty.abs() <= 1e-12 {
            continue;
        }
        let px = if pos.mark_price > 0.0 {
            pos.mark_price
        } else {
            pos.avg_entry_price
        };
        let signed_val = pos.signed_qty * px;
        let is_same_side = signed_val * new_dir > 0.0;
        if is_same_side {
            eff_net += signed_val;
            same_side_gross += signed_val.abs();
        } else if !expiring_or_exiting_syms.contains(sym) {
            eff_net += signed_val;
        }
    }
    for ord in &venue_state.open_orders {
        if !ord.reduce_only && ord.leaves_qty > 0.0 && ord.price > 0.0 {
            let sign = if ord.side == Side::Buy { 1.0 } else { -1.0 };
            let signed_val = sign * ord.leaves_qty * ord.price;
            eff_net += signed_val;
            if ord.side == side {
                same_side_gross += signed_val.abs();
            }
        }
    }
    let net_room = net_directional_room_usd(eff_net, side, max_net_usd);
    let same_side_gross_room = (max_net_usd * 1.05 - same_side_gross).max(0.0);
    net_room.min(same_side_gross_room)
}

/// Available-balance margin room (prevents Bybit `110007: ab not enough` rejections),
/// preserving a 5% ($8..$25) cash buffer and deducting entries already submitted in the same 1s tick.
fn compute_margin_room_usd(
    avail_balance_usd: f64,
    eq_now: f64,
    max_leverage: u32,
    same_tick_reserved_usd: f64,
) -> f64 {
    let cash_buffer = (eq_now * 0.05).clamp(8.0, 25.0);
    let lev = (max_leverage as f64).max(1.0);
    (((avail_balance_usd - cash_buffer).max(0.0) * lev * 0.90) - same_tick_reserved_usd).max(0.0)
}

/// Preserve resting entry orders briefly after a small partial fill (e.g. $14 out of $392)
/// while still inside the 5s `ENTRY_CHASE_WINDOW_MS`, so the remainder fills instead of leaving a dust position.
fn should_keep_partial_entry_order(
    active_chase: Option<&ActiveChase>,
    ts_ms: u64,
    pos_value_usd: f64,
) -> bool {
    let Some(ch) = active_chase else {
        return false;
    };
    !ch.reduce_only
        && ts_ms.saturating_sub(ch.started_ms) < ENTRY_CHASE_WINDOW_MS
        && ch.target_notional_usd > 0.0
        && pos_value_usd < ch.target_notional_usd * 0.85
}

/// Compute BTC rolling return (in bps) over `lookback_ms` from 1s sampled `(ts_ms, price)` ring.
fn rolling_return_bps(ring: &VecDeque<(u64, f64)>, now_ms: u64, lookback_ms: u64) -> f64 {
    let Some(&(_, cur_px)) = ring.back() else {
        return 0.0;
    };
    if cur_px <= 0.0 {
        return 0.0;
    }
    let target_ts = now_ms.saturating_sub(lookback_ms);
    // Find earliest point at or after target_ts (require at least 60% of window populated)
    let Some(&(first_ts, _)) = ring.front() else {
        return 0.0;
    };
    if now_ms.saturating_sub(first_ts) < (lookback_ms * 6 / 10) {
        return 0.0;
    }
    for &(t, px) in ring {
        if t >= target_ts && px > 0.0 {
            return (cur_px / px - 1.0) * 10_000.0;
        }
    }
    0.0
}

/// Macro BTC waterfall/squeeze guard: blocks counter-trend alt entries during sharp BTC moves.
fn btc_allows_entry_side(
    btc_ret_5m_bps: f64,
    btc_ret_15m_bps: f64,
    side: Side,
    lim_5m_bps: f64,
    lim_15m_bps: f64,
) -> bool {
    let dump_5m = lim_5m_bps > 0.0 && btc_ret_5m_bps <= -lim_5m_bps;
    let dump_15m = lim_15m_bps > 0.0 && btc_ret_15m_bps <= -lim_15m_bps;
    let pump_5m = lim_5m_bps > 0.0 && btc_ret_5m_bps >= lim_5m_bps;
    let pump_15m = lim_15m_bps > 0.0 && btc_ret_15m_bps >= lim_15m_bps;
    match side {
        Side::Buy => !(dump_5m || dump_15m),
        Side::Sell => !(pump_5m || pump_15m),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CryptoExitDecision {
    Hold,
    MakerChase(String),
    UrgentIoc(String),
}

/// Deterministic Crypto exit engine adopting the 4-day ob200 ablation champion (`V2_0`):
/// Hard-SL + `(3.0 * vol_1m).clamp(24, 75)` Trailing-TP + `fast_flow` Maker exhaustion exit,
/// with optional Breakeven Lock disabled by default.
#[allow(clippy::too_many_arguments)]
fn eval_crypto_exit_decision(
    vol_1m: f64,
    upnl_bps: f64,
    peak_upnl_bps: f64,
    age_ms: u64,
    side_s: f64,
    u_hat: f64,
    fast_flow: f64,
    enable_breakeven_lock: bool,
    enable_fast_flow_maker_exit: bool,
) -> (CryptoExitDecision, String) {
    let hard_sl = (2.8 * vol_1m).clamp(24.0, 65.0);
    let trail_arm = (3.0 * vol_1m).clamp(24.0, 75.0);
    let giveback = (0.35 * peak_upnl_bps).max(10.0);
    let note = if enable_breakeven_lock {
        let be_arm = (1.6 * vol_1m).clamp(24.0, 40.0);
        format!("SL -{hard_sl:.0}bp | Trail +{trail_arm:.0}bp | BE +{be_arm:.0}bp")
    } else if enable_fast_flow_maker_exit {
        format!("SL -{hard_sl:.0}bp | Trail +{trail_arm:.0}bp | FlowExit")
    } else {
        format!("SL -{hard_sl:.0}bp | Trail +{trail_arm:.0}bp")
    };

    if upnl_bps <= -hard_sl {
        return (
            CryptoExitDecision::UrgentIoc(format!(
                "Crypto硬止损触发({upnl_bps:+.1}bp <= -{hard_sl:.1}bp)"
            )),
            note,
        );
    }
    if peak_upnl_bps >= trail_arm {
        if upnl_bps <= peak_upnl_bps - giveback {
            if upnl_bps <= 5.0 {
                return (
                    CryptoExitDecision::UrgentIoc(format!(
                        "Crypto移动止盈保底IOC(峰值{peak_upnl_bps:+.1}bp 回撤至{upnl_bps:+.1}bp)"
                    )),
                    note,
                );
            }
            return (
                CryptoExitDecision::MakerChase(format!(
                    "Crypto移动止盈Maker追单(峰值{peak_upnl_bps:+.1}bp 回撤至{upnl_bps:+.1}bp)"
                )),
                note,
            );
        }
        if enable_fast_flow_maker_exit {
            let exhausting =
                (side_s > 0.0 && fast_flow <= -0.35) || (side_s < 0.0 && fast_flow >= 0.35);
            if exhausting {
                return (
                    CryptoExitDecision::MakerChase(format!(
                        "Crypto盘口衰竭Maker止盈(峰值{peak_upnl_bps:+.1}bp flow={fast_flow:+.2})"
                    )),
                    note,
                );
            }
        }
    }
    if enable_breakeven_lock {
        let be_arm = (1.6 * vol_1m).clamp(24.0, 40.0);
        if peak_upnl_bps >= be_arm && upnl_bps <= 8.0 {
            if upnl_bps <= 2.0 {
                return (
                    CryptoExitDecision::UrgentIoc(format!(
                        "Crypto盈利保本IOC(峰值{peak_upnl_bps:+.1}bp 回撤至{upnl_bps:+.1}bp)"
                    )),
                    note,
                );
            }
            return (
                CryptoExitDecision::MakerChase(format!(
                    "Crypto盈利保本Maker追单(峰值{peak_upnl_bps:+.1}bp 回撤至{upnl_bps:+.1}bp)"
                )),
                note,
            );
        }
    }
    if age_ms >= MAX_HOLD_MS {
        return (
            CryptoExitDecision::MakerChase("达到20分钟最大持仓超时平仓".into()),
            note,
        );
    }
    if age_ms >= 90_000 && ((side_s > 0.0 && u_hat <= -0.95) || (side_s < 0.0 && u_hat >= 0.95)) {
        return (
            CryptoExitDecision::MakerChase(format!("GRU信号强反转(u={u_hat:+.2})Maker平仓")),
            note,
        );
    }
    (CryptoExitDecision::Hold, note)
}

fn calc_spread_bps(bbo: Option<(i64, f64, i64, f64)>, tick_size: f64) -> f64 {
    if let Some((bt, _, at, _)) = bbo {
        let mid = 0.5 * (bt + at) as f64 * tick_size;
        if mid > 0.0 && at > bt {
            return ((at - bt) as f64 * tick_size / mid) * 10_000.0;
        }
    }
    0.0
}

/// Portfolio-level same-side Hard-SL wave guard:
/// If >= 2 positions on the SAME side hit Hard-SL within 5 minutes (e.g. a correlated waterfall crash),
/// pause new entries on that exact side for 3 minutes while allowing opposite-side entries normally.
#[derive(Debug, Default)]
struct SideSlWaveGuard {
    long_sl_ms: VecDeque<u64>,
    short_sl_ms: VecDeque<u64>,
    long_cooldown_until_ms: u64,
    short_cooldown_until_ms: u64,
}

impl SideSlWaveGuard {
    fn record_hard_sl(&mut self, side_s: f64, ts_ms: u64) -> Option<u64> {
        const WINDOW_MS: u64 = 300_000;
        const COOLDOWN_MS: u64 = 180_000;
        let (q, cd) = if side_s > 0.0 {
            (&mut self.long_sl_ms, &mut self.long_cooldown_until_ms)
        } else {
            (&mut self.short_sl_ms, &mut self.short_cooldown_until_ms)
        };
        while q.front().map(|&t| ts_ms.saturating_sub(t) > WINDOW_MS).unwrap_or(false) {
            q.pop_front();
        }
        q.push_back(ts_ms);
        if q.len() >= 2 {
            let until = ts_ms.saturating_add(COOLDOWN_MS);
            *cd = (*cd).max(until);
            Some(*cd)
        } else {
            None
        }
    }

    fn allows_side(&self, side: Side, ts_ms: u64) -> bool {
        match side {
            Side::Buy => ts_ms >= self.long_cooldown_until_ms,
            Side::Sell => ts_ms >= self.short_cooldown_until_ms,
        }
    }
}

/// Tick-aware entry spread check matching backtester parity (`max_sp.max((2.2 * tick_bps).min(6.0))`),
/// so tight 1-tick liquid symbols (3–4.5 bp like ONDO/1000PEPE/WLD/STRK) pass while coarse-tick
/// wide-spread books (>= 6.0 bp like 9bp ATOM) or gapped books (>= 3 ticks) stay blocked.
fn tick_aware_spread_ok(spread_bps: f64, mid: f64, tick_size: f64, max_sp_bps: f64) -> bool {
    if max_sp_bps <= 0.0 {
        return true;
    }
    if !(spread_bps > 0.0 && mid > 0.0 && tick_size > 0.0) {
        return false;
    }
    let tick_bps = (tick_size / mid) * 10_000.0;
    let eff_max = max_sp_bps.max((2.2 * tick_bps).min(6.0));
    spread_bps <= eff_max
}

fn format_decimal(val: f64, decimals: usize) -> String {
    format!("{:.prec$}", val, prec = decimals)
}

fn round_qty_down(qty: f64, step: f64) -> f64 {
    if step <= 0.0 || !qty.is_finite() || qty <= 0.0 {
        return 0.0;
    }
    // Add 1e-9 epsilon before floor so exact decimal multiples like 0.956 / 0.001 (= 955.9999999999999)
    // never truncate down to 0.955 and leave 0.001 dust positions on the exchange!
    (((qty / step) + 1e-9).floor() * step).max(0.0)
}

fn round_px_to_tick(px: f64, tick_size: f64) -> f64 {
    if tick_size <= 0.0 || !px.is_finite() || px <= 0.0 {
        return 0.0;
    }
    ((px / tick_size).round() * tick_size).max(tick_size)
}

/// Distinguish Track 2 passive retest entry orders (`t2en-*`) from Track 1 BBO chase orders (`mlen-*`).
fn is_track2_entry_order(ord: &ReconciledOpenOrder) -> bool {
    !ord.reduce_only && ord.order_link_id.starts_with("t2en-")
}

/// Count Track 1 open positions + Track 1 resting entry orders on `side` (excluding Track 2 owned slots).
fn count_track1_same_side_active(
    venue_state: &VenueReconciledState,
    t2_owned_syms: &HashSet<String>,
    side: Side,
) -> usize {
    let pos_cnt = venue_state
        .positions
        .iter()
        .filter(|(sym, p)| {
            !t2_owned_syms.contains(*sym)
                && ((side == Side::Buy && p.signed_qty > 1e-12)
                    || (side == Side::Sell && p.signed_qty < -1e-12))
        })
        .count();
    let ord_cnt = venue_state
        .open_orders
        .iter()
        .filter(|o| !o.reduce_only && !is_track2_entry_order(o) && o.side == side && o.leaves_qty > 0.0)
        .count();
    pos_cnt + ord_cnt
}

/// Compute BTCUSDT 4h EMA(fast/slow) macro trend regime with hysteresis buffer (`+1` bull, `-1` bear, `0` neutral).
fn compute_btc_ema4h_regime(bars: &[OhlcvBar], fast: usize, slow: usize, buf: f64) -> i8 {
    if bars.len() <= slow || fast == 0 || slow <= fast {
        return 0;
    }
    let af = 2.0 / (fast as f64 + 1.0);
    let as_ = 2.0 / (slow as f64 + 1.0);
    let mut ef = bars[0].close;
    let mut es = bars[0].close;
    let mut cur = 0_i8;
    for (i, b) in bars.iter().enumerate() {
        if !(b.close.is_finite() && b.close > 0.0) {
            continue;
        }
        if i > 0 {
            ef = af * b.close + (1.0 - af) * ef;
            es = as_ * b.close + (1.0 - as_) * es;
        }
        if i >= slow {
            if ef > es * (1.0 + buf) {
                cur = 1;
            } else if ef < es * (1.0 - buf) {
                cur = -1;
            }
        }
    }
    cur
}

/// Detect 24h breakout + volume expansion aligned with `btc_dir` on strictly closed 1h bars.
/// Returns `Some((side, raw_breakout_px, vol_ratio))` when triggered.
fn detect_track2_retest_signal(
    bars_1h: &[OhlcvBar],
    ch_hours: usize,
    vol_mult: f64,
    btc_dir: i8,
) -> Option<(Side, f64, f64)> {
    if btc_dir == 0 || ch_hours < 4 || bars_1h.len() < ch_hours + 1 {
        return None;
    }
    let last = bars_1h.last()?;
    let prior = &bars_1h[bars_1h.len() - 1 - ch_hours..bars_1h.len() - 1];
    let mut bh = f64::NEG_INFINITY;
    let mut bl = f64::INFINITY;
    let mut sum_tov = 0.0_f64;
    for b in prior {
        if !(b.high.is_finite() && b.low.is_finite() && b.high > 0.0 && b.low > 0.0) {
            return None;
        }
        if b.high > bh {
            bh = b.high;
        }
        if b.low < bl {
            bl = b.low;
        }
        sum_tov += b.turnover.max(0.0);
    }
    let avg_tov = sum_tov / (prior.len() as f64);
    if !(avg_tov > 0.0 && bh.is_finite() && bl.is_finite() && bh > 0.0 && bl > 0.0) {
        return None;
    }
    let vr = last.turnover / avg_tov;
    if vr < vol_mult {
        return None;
    }
    if btc_dir == 1 && last.close > bh && last.close <= bh * 1.030 {
        return Some((Side::Buy, bh, vr));
    }
    if btc_dir == -1 && last.close < bl && last.close >= bl * 0.970 {
        return Some((Side::Sell, bl, vr));
    }
    None
}

/// Compute strictly passive `PostOnly` retest limit price clamped to BBO, rejecting instant failed breakouts (>1.5% past level).
fn compute_track2_passive_limit_px(
    side: Side,
    raw_break_px: f64,
    bid_px: f64,
    ask_px: f64,
    tick_size: f64,
) -> Option<f64> {
    if !(raw_break_px > 0.0 && bid_px > 0.0 && ask_px > 0.0 && tick_size > 0.0) {
        return None;
    }
    let rounded = round_px_to_tick(raw_break_px, tick_size);
    match side {
        Side::Buy => {
            if bid_px < raw_break_px * 0.985 {
                return None; // Breakout already failed below level before order placement
            }
            let px = rounded.min(bid_px);
            (px > 0.0).then_some(px)
        }
        Side::Sell => {
            if ask_px > raw_break_px * 1.015 {
                return None; // Breakdown already snapped back above level
            }
            let px = rounded.max(ask_px);
            (px > 0.0).then_some(px)
        }
    }
}

/// Deterministic Track 2 exit evaluator matching 180-day verified `MR_24h_BTCE12_SL3.0_Tr4.0`:
/// - Hard SL `-sl_pct` -> Urgent IOC
/// - Trailing stop (when armed at `+trail_act_pct`, retraced `trail_give_pct` from running best) -> Maker Chase
/// - Max hold (`max_hold_ms`) -> Maker Chase
#[allow(clippy::too_many_arguments)]
fn eval_track2_exit_decision(
    side_s: f64,
    entry_px: f64,
    cur_px: f64,
    best_px: f64,
    trail_armed: bool,
    age_ms: u64,
    sl_pct: f64,
    trail_give_pct: f64,
    max_hold_ms: u64,
) -> (CryptoExitDecision, String) {
    let note = format!(
        "T2 SL -{:.1}% | Tr -{:.1}% ({}) | {:.1}h/{:.0}h",
        sl_pct * 100.0,
        trail_give_pct * 100.0,
        if trail_armed { "ARMED" } else { "wait" },
        age_ms as f64 / 3_600_000.0,
        max_hold_ms as f64 / 3_600_000.0,
    );
    if !(entry_px > 0.0 && cur_px > 0.0 && best_px > 0.0) {
        return (CryptoExitDecision::Hold, note);
    }
    if side_s > 0.0 {
        let sl_px = entry_px * (1.0 - sl_pct);
        if cur_px <= sl_px {
            let ret_pct = (cur_px / entry_px - 1.0) * 100.0;
            return (
                CryptoExitDecision::UrgentIoc(format!(
                    "Track2多头硬止损({ret_pct:+.2}% <= -{:.1}%)",
                    sl_pct * 100.0
                )),
                note,
            );
        }
        if trail_armed && trail_give_pct > 0.0 {
            let tr_px = best_px * (1.0 - trail_give_pct);
            if cur_px <= tr_px {
                let ret_pct = (cur_px / entry_px - 1.0) * 100.0;
                return (
                    CryptoExitDecision::MakerChase(format!(
                        "Track2多头移动止盈({ret_pct:+.2}%, 回撤>{:.1}%)",
                        trail_give_pct * 100.0
                    )),
                    note,
                );
            }
        }
    } else {
        let sl_px = entry_px * (1.0 + sl_pct);
        if cur_px >= sl_px {
            let ret_pct = (1.0 - cur_px / entry_px) * 100.0;
            return (
                CryptoExitDecision::UrgentIoc(format!(
                    "Track2空头硬止损({ret_pct:+.2}% <= -{:.1}%)",
                    sl_pct * 100.0
                )),
                note,
            );
        }
        if trail_armed && trail_give_pct > 0.0 {
            let tr_px = best_px * (1.0 + trail_give_pct);
            if cur_px >= tr_px {
                let ret_pct = (1.0 - cur_px / entry_px) * 100.0;
                return (
                    CryptoExitDecision::MakerChase(format!(
                        "Track2空头移动止盈({ret_pct:+.2}%, 回撤>{:.1}%)",
                        trail_give_pct * 100.0
                    )),
                    note,
                );
            }
        }
    }
    if max_hold_ms > 0 && age_ms >= max_hold_ms {
        return (
            CryptoExitDecision::MakerChase(format!(
                "Track2达到{:.0}h最大持仓Maker平仓",
                max_hold_ms as f64 / 3_600_000.0
            )),
            note,
        );
    }
    (CryptoExitDecision::Hold, note)
}

fn load_track2_positions(path: &Path) -> HashMap<String, Track2PersistedPos> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|txt| serde_json::from_str::<HashMap<String, Track2PersistedPos>>(&txt).ok())
        .unwrap_or_default()
}

fn save_track2_positions(path: &Path, states: &BTreeMap<String, SymbolLiveState>) {
    let mut map: HashMap<String, Track2PersistedPos> = HashMap::new();
    for (sym, st) in states {
        if st.pos_owner == Some(PositionOwner::Track2TrendRetest) {
            if let Some(t0) = st.pos_first_seen_ms {
                if st.last_entry_avg_price > 0.0 {
                    map.insert(
                        sym.clone(),
                        Track2PersistedPos {
                            side_sign: st.track2_side_sign,
                            entry_px: st.last_entry_avg_price,
                            best_px: st.track2_best_px,
                            trail_armed: st.track2_trail_armed,
                            entered_ms: t0,
                        },
                    );
                }
            }
        }
    }
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let tmp = path.with_extension("json.tmp");
    if let Ok(txt) = serde_json::to_string_pretty(&map) {
        if std::fs::write(&tmp, txt).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

async fn fetch_closed_klines(
    http: &reqwest::Client,
    base_url: &str,
    sym: &str,
    interval: &str,
    interval_ms: u64,
    limit: usize,
) -> Result<Vec<OhlcvBar>, String> {
    let url = format!(
        "{}/v5/market/kline?category=linear&symbol={}&interval={}&limit={}",
        base_url.trim_end_matches('/'),
        sym,
        interval,
        limit
    );
    let resp = http
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("kline GET {sym}({interval}) err: {e}"))?;
    let val: Value = resp
        .json()
        .await
        .map_err(|e| format!("kline JSON {sym}({interval}) err: {e}"))?;
    if val["retCode"].as_i64().unwrap_or(-1) != 0 {
        return Err(format!("kline {sym}({interval}) retCode={}", val["retCode"]));
    }
    let now = now_ms();
    let mut bars = Vec::with_capacity(limit);
    if let Some(arr) = val["result"]["list"].as_array() {
        for r in arr {
            let start_ms = r[0].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            if start_ms == 0 || start_ms.saturating_add(interval_ms) > now {
                continue; // Drop incomplete in-progress bar (strictly closed bars only!)
            }
            let high = r[2].as_str().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            let low = r[3].as_str().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            let close = r[4].as_str().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            let turnover = r[6].as_str().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            if close > 0.0 && high > 0.0 && low > 0.0 {
                bars.push(OhlcvBar {
                    start_ms,
                    high,
                    low,
                    close,
                    turnover,
                });
            }
        }
    }
    bars.sort_by_key(|b| b.start_ms);
    Ok(bars)
}

fn spawn_track2_hourly_scan(
    http: reqwest::Client,
    base_url: String,
    syms: Vec<String>,
    ch_hours: usize,
    vol_mult: f64,
    tx: mpsc::UnboundedSender<Track2ScanResult>,
) {
    tokio::spawn(async move {
        let btc_bars = match fetch_closed_klines(&http, &base_url, "BTCUSDT", "240", 4 * 3_600_000, 100).await {
            Ok(b) => b,
            Err(e) => {
                eprintln!("[TRACK2] BTC 4h kline fetch failed: {e}");
                return;
            }
        };
        let btc_dir = compute_btc_ema4h_regime(&btc_bars, 12, 36, 0.003);
        let mut cands = Vec::new();
        let mut scanned = 0usize;
        if btc_dir != 0 {
            let need = (ch_hours + 6).min(100);
            for sym in &syms {
                if let Ok(bars_1h) =
                    fetch_closed_klines(&http, &base_url, sym, "60", 3_600_000, need).await
                {
                    scanned += 1;
                    if let Some((side, raw_px, vr)) =
                        detect_track2_retest_signal(&bars_1h, ch_hours, vol_mult, btc_dir)
                    {
                        cands.push((sym.clone(), side, raw_px, vr));
                    }
                }
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
            cands.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
        }
        let _ = tx.send(Track2ScanResult {
            btc_dir,
            scanned_syms: scanned,
            candidates: cands,
        });
    });
}

fn load_env_map() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for candidate in [
        "/opt/bybit-paper/.env.runtime",
        "/opt/bybit-paper/.env.local",
        ".env.local",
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

fn default_lead_for_symbol(sym: &str) -> (&'static str, f64) {
    match sym {
        "SOXLUSDT" => ("NVDAUSDT", 2.20),
        "SOXSUSDT" => ("SOXLUSDT", -1.00),
        "SNXXUSDT" => ("NVDAUSDT", 1.80),
        "SNDKUSDT" => ("SOXLUSDT", 0.85),
        "NVDAUSDT" => ("SOXLUSDT", 0.40),
        "ANTUSDT" => ("NVDAUSDT", 0.65),
        "DOGEUSDT" | "1000PEPEUSDT" | "ENAUSDT" => ("BTCUSDT", 1.45),
        "ZECUSDT" | "HYPEUSDT" => ("BTCUSDT", 1.25),
        _ => ("BTCUSDT", 1.20),
    }
}

async fn push_audit(ui: &Arc<SharedUiState>, path: &Path, ev: Value) {
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        if let Ok(line) = serde_json::to_string(&ev) {
            let _ = writeln!(f, "{line}");
        }
    }
    let mut ring = ui.logs.write().await;
    if ring.len() >= MAX_LOG_RING {
        ring.pop_front();
    }
    ring.push_back(ev);
}

fn load_tail_logs(path: &Path) -> VecDeque<Value> {
    let mut dq = VecDeque::with_capacity(MAX_LOG_RING);
    if let Ok(txt) = std::fs::read_to_string(path) {
        for line in txt.lines().rev().take(MAX_LOG_RING).collect::<Vec<_>>().into_iter().rev() {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                dq.push_back(v);
            }
        }
    }
    dq
}

async fn fetch_instrument(
    http: &reqwest::Client,
    base: &str,
    sym: &str,
) -> Result<InstrumentSpec, String> {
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

fn check_entry_signal(hub: &SharedMicroFeatureHub) -> (f64, bool, f64) {
    let (u_hat, _r_hat, p_long, p_short) = hub.latest_tcn_out;
    let (u_th, p_edge_th, p_fl, bps_hurdle, bps_mult) = hub.tcn_calibration();
    let vol_1m = hub.mean_1m_vol_bps();
    let scaled_bps = (u_hat * vol_1m * bps_mult).clamp(-120.0, 120.0);
    let vol_ok = hub.latest_z[9] >= 0.05;
    let long_ok = vol_ok
        && u_hat >= u_th
        && scaled_bps >= bps_hurdle
        && p_long >= p_fl
        && (p_long - p_short) >= p_edge_th;
    let short_ok = vol_ok
        && u_hat <= -u_th
        && scaled_bps <= -bps_hurdle
        && p_short >= p_fl
        && (p_short - p_long) >= p_edge_th;
    (u_hat, long_ok || short_ok, scaled_bps)
}

fn eval_bellman_exit(
    hub: &SharedMicroFeatureHub,
    side_s: f64,
    upnl_bps: f64,
    peak_upnl_bps: f64,
    hold_secs: f64,
) -> Option<(f64, f64, f64, f64, u64)> {
    let exit_net = hub.exit_policy_model.as_ref()?;
    let (u_hat, _, p_long, p_short) = hub.latest_tcn_out;
    let (p_dir, p_opp) = if side_s > 0.0 {
        (p_long, p_short)
    } else {
        (p_short, p_long)
    };
    let vol_1m = hub.mean_1m_vol_bps();
    let v_norm = vol_1m.max(4.0);
    let mut phi = [0.0f32; EXIT_POLICY_DIM];
    for (c, &zv) in hub.latest_z.iter().enumerate() {
        phi[c] = (if c == 9 || c == 14 { zv } else { side_s * zv }) as f32;
    }
    phi[16] = (side_s * u_hat) as f32;
    phi[17] = (p_dir - p_opp) as f32;
    phi[18] = p_opp as f32;
    phi[19] = (upnl_bps / v_norm).clamp(-6.0, 8.0) as f32;
    phi[20] = ((peak_upnl_bps - upnl_bps) / v_norm).clamp(0.0, 6.0) as f32;
    phi[21] = (peak_upnl_bps / v_norm).clamp(0.0, 8.0) as f32;
    phi[22] = (1.0 + hold_secs / 60.0).ln().clamp(0.0, 4.0) as f32;
    phi[23] = (vol_1m / 15.0).ln().clamp(-2.0, 2.0) as f32;
    let (pm, pu) = exit_net.forward(&phi);
    Some((
        pm,
        pu,
        exit_net.val_maker_exit_thresh,
        exit_net.val_urgent_exit_thresh,
        exit_net.min_hold_secs,
    ))
}

/// Strictly causal cross-market context computed once per 1s tick across BTCUSDT + Liquid-Top28 altcoins.
#[derive(Debug, Clone, Copy, Default)]
struct CrossMarketContext {
    btc_r10: f64,
    btc_r60: f64,
    btc_r300: f64,
    btc_accel: f64,
    breadth_diff: f64,
    mkt_abs_r60: f64,
}

/// Causal log-return (in bps) matching Python `lm[t] - lm[t - dt]` in `train_phase1_exit_and_critic.py`.
fn rolling_log_return_bps(
    ring: &VecDeque<(u64, f64)>,
    now_ms: u64,
    lookback_ms: u64,
) -> Option<f64> {
    let &(_, cur_px) = ring.back()?;
    if cur_px <= 0.0 {
        return None;
    }
    let &(first_ts, _) = ring.front()?;
    if now_ms.saturating_sub(first_ts) < (lookback_ms * 6 / 10) {
        return None;
    }
    let target_ts = now_ms.saturating_sub(lookback_ms);
    for &(t, px) in ring {
        if t >= target_ts && px > 0.0 {
            return Some((cur_px / px).ln() * 10_000.0);
        }
    }
    None
}

fn compute_cross_market_context(
    btc_ring: &VecDeque<(u64, f64)>,
    alt_r60s: &[f64],
    now_ms: u64,
) -> CrossMarketContext {
    let btc_ret10 = rolling_log_return_bps(btc_ring, now_ms, 10_000).unwrap_or(0.0);
    let btc_ret60 = rolling_log_return_bps(btc_ring, now_ms, 60_000).unwrap_or(0.0);
    let btc_ret300 = rolling_log_return_bps(btc_ring, now_ms, 300_000).unwrap_or(0.0);

    let btc_r10 = (btc_ret10 / 20.0).clamp(-5.0, 5.0);
    let btc_r60 = (btc_ret60 / 40.0).clamp(-5.0, 5.0);
    let btc_r300 = (btc_ret300 / 80.0).clamp(-5.0, 5.0);
    let btc_accel = ((btc_ret10 - btc_ret60 / 6.0) / 15.0).clamp(-5.0, 5.0);

    let mut finite_vals: Vec<f64> = alt_r60s.iter().copied().filter(|v| v.is_finite()).collect();
    let (breadth_diff, mkt_abs_r60) = if finite_vals.is_empty() {
        (0.0, 0.0)
    } else {
        let n = finite_vals.len() as f64;
        let up_cnt = finite_vals.iter().filter(|&&v| v >= 15.0).count() as f64;
        let dn_cnt = finite_vals.iter().filter(|&&v| v <= -15.0).count() as f64;
        finite_vals.sort_by(|a, b| a.total_cmp(b));
        let mid = finite_vals.len() / 2;
        let median = if finite_vals.len() % 2 == 1 {
            finite_vals[mid]
        } else {
            0.5 * (finite_vals[mid - 1] + finite_vals[mid])
        };
        ((up_cnt - dn_cnt) / n, (median.abs() / 40.0).clamp(0.0, 5.0))
    };

    CrossMarketContext {
        btc_r10,
        btc_r60,
        btc_r300,
        btc_accel,
        breadth_diff,
        mkt_abs_r60,
    }
}

fn rolling_depth_delta(
    depth_ring: &VecDeque<(u64, f64, f64)>,
    now_ms: u64,
    lookback_ms: u64,
    side_s: f64,
) -> f64 {
    let Some(&(_, lb_now, la_now)) = depth_ring.back() else {
        return 0.0;
    };
    let Some(&(first_ts, _, _)) = depth_ring.front() else {
        return 0.0;
    };
    if now_ms.saturating_sub(first_ts) < (lookback_ms / 2) {
        return 0.0;
    }
    let target_ts = now_ms.saturating_sub(lookback_ms);
    for &(t, lb0, la0) in depth_ring {
        if t >= target_ts {
            return if side_s > 0.0 {
                lb_now - lb0
            } else {
                la_now - la0
            };
        }
    }
    0.0
}

fn rolling_upnl_vel10(
    upnl_ring: &VecDeque<(u64, f64)>,
    now_ms: u64,
    age_ms: u64,
    cur_upnl_bps: f64,
) -> f64 {
    if age_ms < 10_000 {
        return 0.0;
    }
    let Some(&(first_ts, _)) = upnl_ring.front() else {
        return 0.0;
    };
    if now_ms.saturating_sub(first_ts) < 8_000 {
        return 0.0;
    }
    let target_ts = now_ms.saturating_sub(10_000);
    for &(t, u0) in upnl_ring {
        if t >= target_ts {
            return cur_upnl_bps - u0;
        }
    }
    0.0
}

/// Exact 32D feature assembly matching `train_phase1_exit_and_critic.py` (`X_ex`).
#[allow(clippy::too_many_arguments)]
fn build_deep_exit_v3_features(
    latest_z: &[f64; 16],
    side_s: f64,
    u_hat: f64,
    p_dir: f64,
    p_opp: f64,
    upnl_bps: f64,
    peak_upnl_bps: f64,
    upnl_vel10: f64,
    hold_secs: f64,
    vol_1m_bps: f64,
    spread_bps: f64,
    log_bid5: f64,
    log_ask5: f64,
    same_depth_drop30s: f64,
    ctx: CrossMarketContext,
) -> [f32; EXIT_V3_DIM] {
    let v = vol_1m_bps.clamp(4.0, 60.0);
    let sp = spread_bps.clamp(0.0, 50.0);
    let pk = peak_upnl_bps.max(0.0);
    let mut phi = [0.0f32; EXIT_V3_DIM];
    for (c, &zv) in latest_z.iter().enumerate() {
        phi[c] = (if c == 9 || c == 14 { zv } else { side_s * zv }) as f32;
    }
    phi[16] = (side_s * u_hat) as f32;
    phi[17] = (p_dir - p_opp) as f32;
    phi[18] = p_opp as f32;
    phi[19] = (upnl_bps / v).clamp(-6.0, 8.0) as f32;
    phi[20] = ((pk - upnl_bps) / v).clamp(0.0, 6.0) as f32;
    phi[21] = (pk / v).clamp(0.0, 8.0) as f32;
    phi[22] = (upnl_vel10 / v).clamp(-5.0, 5.0) as f32;
    phi[23] = (1.0 + hold_secs.max(0.0) / 60.0).ln().clamp(0.0, 4.0) as f32;
    phi[24] = (v / 15.0).ln().clamp(-2.0, 2.0) as f32;
    phi[25] = (sp / v).clamp(0.0, 3.0) as f32;
    phi[26] = (side_s * (log_bid5 - log_ask5)).clamp(-4.0, 4.0) as f32;
    phi[27] = same_depth_drop30s.clamp(-4.0, 4.0) as f32;
    phi[28] = (side_s * ctx.btc_r10) as f32;
    phi[29] = (side_s * ctx.btc_r60) as f32;
    phi[30] = (side_s * ctx.btc_accel) as f32;
    phi[31] = (side_s * ctx.breadth_diff) as f32;
    phi
}

/// Exact 28D feature assembly matching `train_phase1_exit_and_critic.py` (`x_cr`).
#[allow(clippy::too_many_arguments)]
fn build_meta_critic_v2_features(
    latest_z: &[f64; 16],
    side_s: f64,
    u_hat: f64,
    p_dir: f64,
    p_opp: f64,
    vol_1m_bps: f64,
    spread_bps: f64,
    log_bid5: f64,
    log_ask5: f64,
    ctx: CrossMarketContext,
) -> [f32; CRITIC_V2_DIM] {
    let v = vol_1m_bps.clamp(4.0, 60.0);
    let sp = spread_bps.clamp(0.0, 50.0);
    let mut x = [0.0f32; CRITIC_V2_DIM];
    for (c, &zv) in latest_z.iter().enumerate() {
        x[c] = (if c == 9 || c == 14 { zv } else { side_s * zv }) as f32;
    }
    x[16] = (side_s * u_hat) as f32;
    x[17] = (p_dir - p_opp) as f32;
    x[18] = p_opp as f32;
    x[19] = (v / 15.0).ln().clamp(-2.0, 2.0) as f32;
    x[20] = (sp / 5.0).clamp(0.0, 3.0) as f32;
    x[21] = (side_s * (log_bid5 - log_ask5)).clamp(-4.0, 4.0) as f32;
    x[22] = (0.5 * (log_bid5 + log_ask5) - 10.0).clamp(-5.0, 5.0) as f32;
    x[23] = (side_s * ctx.btc_r10) as f32;
    x[24] = (side_s * ctx.btc_r60) as f32;
    x[25] = (side_s * ctx.btc_r300) as f32;
    x[26] = (side_s * ctx.breadth_diff) as f32;
    x[27] = ctx.mkt_abs_r60 as f32;
    x
}

/// Phase 1 Module C Exit Engine: 32D `DeepOptimalExitV3` + single-trade physical dollar catastrophe rail.
/// Replaces all 5 hardcoded Track 1 exit rules (`2.8*vol` SL, `3.0*vol` trail, `35%` giveback, `fast_flow`, `90s` rev).
#[allow(clippy::too_many_arguments)]
fn eval_crypto_deep_exit_v3(
    exit_v3: &DeepExitV3Weights,
    phi: &[f32; EXIT_V3_DIM],
    vol_1m_bps: f64,
    upnl_bps: f64,
    age_ms: u64,
    eq_now_usd: f64,
    pos_notional_usd: f64,
) -> (CryptoExitDecision, String) {
    let v = vol_1m_bps.clamp(4.0, 60.0);
    let cat_usd = (exit_v3.cat_loss_pct_equity.max(0.005) * eq_now_usd.max(50.0)).max(1.0);
    let cat_bps_cap = (cat_usd / pos_notional_usd.max(50.0)) * 10_000.0;
    let cat_sl = (3.8 * v).clamp(38.0, 85.0).min(cat_bps_cap);
    let (p_mkr, p_urg) = exit_v3.forward(phi);
    let note = format!(
        "DLv3 pM={p_mkr:.2}/{:.2} pU={p_urg:.2}/{:.2} Cat-{cat_sl:.0}bp(${cat_usd:.1})",
        exit_v3.maker_thresh, exit_v3.urgent_thresh
    );

    if upnl_bps <= -cat_sl {
        return (
            CryptoExitDecision::UrgentIoc(format!(
                "DeepExitV3物理外层止损({upnl_bps:+.1}bp <= -{cat_sl:.1}bp, 限损${cat_usd:.2})"
            )),
            note,
        );
    }
    if age_ms >= exit_v3.min_hold_secs.saturating_mul(1_000) {
        if p_urg >= exit_v3.urgent_thresh {
            return (
                CryptoExitDecision::UrgentIoc(format!(
                    "DeepExitV3崩盘急平IOC(pU={p_urg:.2}>={:.2} upnl={upnl_bps:+.1}bp)",
                    exit_v3.urgent_thresh
                )),
                note,
            );
        }
        if p_mkr >= exit_v3.maker_thresh {
            return (
                CryptoExitDecision::MakerChase(format!(
                    "DeepExitV3最优停时Maker离场(pM={p_mkr:.2}>={:.2} upnl={upnl_bps:+.1}bp)",
                    exit_v3.maker_thresh
                )),
                note,
            );
        }
    }
    if age_ms >= MAX_HOLD_MS {
        return (
            CryptoExitDecision::MakerChase("达到20分钟最大持仓超时平仓".into()),
            note,
        );
    }
    (CryptoExitDecision::Hold, note)
}

/// Phase 1 Module B Entry & Continuous Sizing Engine: Focused candidate pool -> 28D `DeepMetaCriticV2`.
/// Returns `(u_hat, accepted, scaled_bps, critic_pred_bps, critic_size_mult)`.
#[allow(clippy::too_many_arguments)]
fn eval_crypto_meta_critic_entry(
    hub: &SharedMicroFeatureHub,
    spread_bps: f64,
    log_bid5: f64,
    log_ask5: f64,
    ctx: CrossMarketContext,
    critic: &DeepMetaCriticV2Weights,
) -> (f64, bool, f64, f64, f64) {
    let (u_hat, _r_hat, p_long, p_short) = hub.latest_tcn_out;
    let (u_th, p_edge_th, _p_fl, bps_hurdle, bps_mult) = hub.tcn_calibration();
    let vol_1m = hub.mean_1m_vol_bps().clamp(4.0, 60.0);
    let scaled_bps = (u_hat * vol_1m * bps_mult).clamp(-120.0, 120.0);
    let side_s = if u_hat >= 0.0 { 1.0 } else { -1.0 };
    let (p_dir, p_opp) = if side_s > 0.0 {
        (p_long, p_short)
    } else {
        (p_short, p_long)
    };
    let focused_ok = hub.latest_z[9] >= 0.02
        && u_hat.abs() >= u_th * 0.78
        && scaled_bps.abs() >= bps_hurdle * 0.75
        && (p_dir - p_opp) >= p_edge_th * 0.70;
    if !focused_ok {
        return (u_hat, false, scaled_bps, 0.0, 0.0);
    }
    let x_cr = build_meta_critic_v2_features(
        &hub.latest_z,
        side_s,
        u_hat,
        p_dir,
        p_opp,
        vol_1m,
        spread_bps,
        log_bid5,
        log_ask5,
        ctx,
    );
    let (pred_bps, size_w) = critic.forward(&x_cr);
    if size_w < critic.w_min_thresh {
        return (u_hat, false, scaled_bps, pred_bps, 0.0);
    }
    let size_mult = (size_w / critic.w_norm_mean.max(1e-6)).clamp(0.35, 1.35);
    (u_hat, true, scaled_bps, pred_bps, size_mult)
}

/// Clean inverse-vol base notional scaled directly by `DeepMetaCriticV2` continuous `critic_size_mult`
/// (without stacking legacy heuristic `conv_mult`), matching `train_phase1_v2_portfolio.py` 1-to-1.
#[allow(clippy::too_many_arguments)]
fn compute_critic_sized_clip_usd(
    vol_1m_bps: f64,
    critic_size_mult: f64,
    eq_now: f64,
    legacy_clip_usd: f64,
    risk_per_trade_pct: f64,
    min_clip_usd: f64,
    max_clip_usd: f64,
    max_clip_equity_ratio: f64,
    account_scale: f64,
    symbol_throttle: SymbolRiskThrottle,
) -> f64 {
    let sym_scale = symbol_throttle.scale();
    if sym_scale <= 0.0 || account_scale <= 0.0 || critic_size_mult <= 0.0 {
        return 0.0;
    }
    let eq_cap = (eq_now * max_clip_equity_ratio.max(0.1)).max(min_clip_usd);
    let eff_max = max_clip_usd.min(eq_cap);
    let base_notional = if risk_per_trade_pct > 0.0 {
        let vn = vol_1m_bps.clamp(4.0, 60.0);
        let sl_ref = (2.8 * vn).clamp(24.0, 65.0);
        let risk_usd = (eq_now * risk_per_trade_pct).clamp(0.25, 25.0);
        (risk_usd / (sl_ref * 1e-4)).clamp(min_clip_usd, eff_max)
    } else {
        legacy_clip_usd.min(eq_now * 0.55)
    };
    let sized = (base_notional * critic_size_mult.clamp(0.35, 1.35)).min(eff_max)
        * account_scale
        * sym_scale;
    if sized < min_clip_usd * 0.30 {
        0.0
    } else {
        sized
    }
}

// ---------------------------------------------------------------------------
// Embedded Lightweight Pure-Rust HTTP Server (Dashboard + Tokenized Control API)
// ---------------------------------------------------------------------------
#[derive(Deserialize)]
struct FlattenBody {
    symbol: String,
}

fn extract_query_param<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    let (_, q) = target.split_once('?')?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v);
            }
        }
    }
    None
}

async fn write_http(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(hdr.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.shutdown().await;
}

async fn handle_http_conn(mut stream: TcpStream, ui: Arc<SharedUiState>) {
    let mut buf = vec![0u8; 16_384];
    let n = match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => n,
        _ => return,
    };
    let req_str = String::from_utf8_lossy(&buf[..n]);
    let mut lines = req_str.lines();
    let Some(first) = lines.next() else { return };
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");

    let mut auth_hdr = String::new();
    for l in lines {
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("authorization") {
                auth_hdr = v.trim().to_string();
            }
        }
    }
    let body_str = req_str
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.trim())
        .unwrap_or("");

    let provided_tok = extract_query_param(target, "token")
        .map(|s| s.to_string())
        .or_else(|| auth_hdr.strip_prefix("Bearer ").map(|s| s.trim().to_string()))
        .unwrap_or_default();

    let authorized = ui.auth_token.is_empty() || provided_tok == ui.auth_token;

    if method == "GET" && path == "/healthz" {
        write_http(&mut stream, "200 OK", "application/json", b"{\"ok\":true}").await;
        return;
    }
    if method == "GET" && (path == "/" || path == "/index.html") {
        if !authorized {
            write_http(
                &mut stream,
                "401 Unauthorized",
                "text/plain; charset=utf-8",
                "401 Unauthorized: 请在 URL 附带 ?token=<UI_AUTH_TOKEN> 访问东京交易监控面板。".as_bytes(),
            )
            .await;
            return;
        }
        write_http(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            DASHBOARD_HTML.as_bytes(),
        )
        .await;
        return;
    }

    if !authorized {
        write_http(
            &mut stream,
            "401 Unauthorized",
            "application/json",
            b"{\"ok\":false,\"message\":\"Unauthorized: invalid token\"}",
        )
        .await;
        return;
    }

    match (method, path) {
        ("GET", "/api/state") => {
            let snap = ui.snapshot.read().await.clone();
            let body = serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec());
            write_http(&mut stream, "200 OK", "application/json", &body).await;
        }
        ("GET", "/api/logs") => {
            let limit = extract_query_param(target, "limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(150)
                .min(MAX_LOG_RING);
            let logs = ui.logs.read().await;
            let slice: Vec<Value> = logs
                .iter()
                .rev()
                .take(limit)
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let body = serde_json::to_vec(&json!({ "logs": slice })).unwrap_or_else(|_| b"{}".to_vec());
            write_http(&mut stream, "200 OK", "application/json", &body).await;
        }
        ("POST", "/api/pause") => {
            let _ = ui.ctrl_tx.send(ControlCmd::Pause("用户通过监控UI手动暂停开新仓".into()));
            write_http(&mut stream, "200 OK", "application/json", "{\"ok\":true,\"message\":\"已发送暂停开新仓指令（保留已有持仓与风控平仓）\"}".as_bytes()).await;
        }
        ("POST", "/api/resume") => {
            let _ = ui.ctrl_tx.send(ControlCmd::Resume);
            write_http(&mut stream, "200 OK", "application/json", "{\"ok\":true,\"message\":\"已发送恢复交易指令\"}".as_bytes()).await;
        }
        ("POST", "/api/cancel_all") => {
            let _ = ui.ctrl_tx.send(ControlCmd::CancelAll);
            write_http(&mut stream, "200 OK", "application/json", "{\"ok\":true,\"message\":\"已发送全撤挂单指令\"}".as_bytes()).await;
        }
        ("POST", "/api/flatten") => {
            if let Ok(req) = serde_json::from_str::<FlattenBody>(body_str) {
                let sym = req.symbol.trim().to_ascii_uppercase();
                let _ = ui.ctrl_tx.send(ControlCmd::FlattenSymbol(sym.clone()));
                let msg = json!({"ok": true, "message": format!("已发送 {sym} 市价IOC平仓指令")});
                write_http(&mut stream, "200 OK", "application/json", msg.to_string().as_bytes()).await;
            } else {
                write_http(&mut stream, "400 Bad Request", "application/json", b"{\"ok\":false,\"message\":\"invalid json body\"}").await;
            }
        }
        ("POST", "/api/emergency_kill") => {
            let _ = ui.ctrl_tx.send(ControlCmd::EmergencyKill("用户通过监控UI触发紧急全平并熔断停机".into()));
            write_http(&mut stream, "200 OK", "application/json", "{\"ok\":true,\"message\":\"已触发紧急全撤+全平+永久熔断停机\"}".as_bytes()).await;
        }
        _ => {
            write_http(&mut stream, "404 Not Found", "application/json", b"{\"ok\":false,\"message\":\"not found\"}").await;
        }
    }
}

async fn run_ui_server(bind_addr: String, ui: Arc<SharedUiState>) {
    match TcpListener::bind(&bind_addr).await {
        Ok(listener) => {
            eprintln!("[UI SERVER] Listening on http://{bind_addr} (token auth enabled={})", !ui.auth_token.is_empty());
            loop {
                if let Ok((stream, _)) = listener.accept().await {
                    let ui_c = ui.clone();
                    tokio::spawn(handle_http_conn(stream, ui_c));
                }
            }
        }
        Err(e) => {
            eprintln!("[UI SERVER ERROR] Failed to bind {bind_addr}: {e}");
        }
    }
}

// ---------------------------------------------------------------------------
// Public Market Data WS Loop (`orderbook.200.*` + `publicTrade.*` + leads)
// ---------------------------------------------------------------------------
enum WsEvent {
    Book {
        sym: String,
        ts_ms: u64,
        is_snapshot: bool,
        bids: Vec<(i64, f64)>,
        asks: Vec<(i64, f64)>,
    },
    Trade {
        sym: String,
        ts_ms: u64,
        price: f64,
        qty: f64,
        is_buyer_maker: bool,
    },
    Reconnected(String),
}

async fn ws_stream_loop(
    topics: Vec<String>,
    inv_ticks: HashMap<String, f64>,
    tx: mpsc::UnboundedSender<WsEvent>,
    ws_msgs: Arc<AtomicU64>,
    ws_last_msg_ms: Arc<AtomicU64>,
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
        let conn = tokio::time::timeout(
            Duration::from_secs(12),
            tokio_tungstenite::connect_async(BYBIT_PUBLIC_LINEAR_WS),
        )
        .await;
        let mut ws = match conn {
            Ok(Ok((ws, _))) => ws,
            Ok(Err(e)) => {
                let _ = tx.send(WsEvent::Reconnected(format!("WS connect err: {e}")));
                continue;
            }
            Err(_) => {
                let _ = tx.send(WsEvent::Reconnected("WS connect timeout".into()));
                continue;
            }
        };
        // Subscribe in batches of 10 topics per Bybit V5 WS rules
        let mut sub_ok = true;
        for chunk in topics.chunks(10) {
            let sub = json!({ "op": "subscribe", "args": chunk });
            if ws.send(Message::Text(sub.to_string().into())).await.is_err() {
                sub_ok = false;
                break;
            }
        }
        if !sub_ok {
            let _ = tx.send(WsEvent::Reconnected("WS subscribe failed".into()));
            continue;
        }

        let mut ping_iv = tokio::time::interval(Duration::from_secs(20));
        ping_iv.tick().await;
        while !stop.load(Ordering::Relaxed) {
            let msg = tokio::select! {
                _ = ping_iv.tick() => {
                    if ws.send(Message::Text(json!({"op":"ping"}).to_string().into())).await.is_err() {
                        break;
                    }
                    continue;
                }
                m = tokio::time::timeout(Duration::from_secs(15), ws.next()) => match m {
                    Ok(Some(Ok(m))) => m,
                    Ok(Some(Err(e))) => {
                        let _ = tx.send(WsEvent::Reconnected(format!("WS read err: {e}")));
                        break;
                    }
                    Ok(None) => {
                        let _ = tx.send(WsEvent::Reconnected("WS EOF".into()));
                        break;
                    }
                    Err(_) => {
                        let _ = tx.send(WsEvent::Reconnected("WS 15s idle timeout".into()));
                        break;
                    }
                }
            };
            match msg {
                Message::Text(txt) => {
                    let ts = now_ms();
                    ws_msgs.fetch_add(1, Ordering::Relaxed);
                    ws_last_msg_ms.store(ts, Ordering::Relaxed);
                    let Ok(v) = serde_json::from_str::<Value>(txt.as_str()) else {
                        continue;
                    };
                    let Some(topic) = v.get("topic").and_then(|x| x.as_str()) else {
                        continue;
                    };
                    let Some(data) = v.get("data") else { continue };
                    if let Some(sym) = topic.strip_prefix("orderbook.200.") {
                        let Some(&inv_t) = inv_ticks.get(sym) else {
                            continue;
                        };
                        let is_snap = v.get("type").and_then(|x| x.as_str()) == Some("snapshot");
                        let parse_lvls = |key: &str| -> Vec<(i64, f64)> {
                            data.get(key)
                                .and_then(|x| x.as_array())
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|p| {
                                            let px = p.get(0).and_then(pf)?;
                                            let q = p.get(1).and_then(pf)?;
                                            let pt = (px * inv_t).round() as i64;
                                            if pt > 0 && q.is_finite() {
                                                Some((pt, q))
                                            } else {
                                                None
                                            }
                                        })
                                        .collect()
                                })
                                .unwrap_or_default()
                        };
                        let bids = parse_lvls("b");
                        let asks = parse_lvls("a");
                        if !bids.is_empty() || !asks.is_empty() {
                            let _ = tx.send(WsEvent::Book {
                                sym: sym.to_string(),
                                ts_ms: ts,
                                is_snapshot: is_snap,
                                bids,
                                asks,
                            });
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
                            let _ = tx.send(WsEvent::Trade {
                                sym: sym.to_string(),
                                ts_ms: ts,
                                price: p,
                                qty: q,
                                is_buyer_maker: s.eq_ignore_ascii_case("Sell"),
                            });
                        }
                    }
                }
                Message::Ping(p) => {
                    let _ = ws.send(Message::Pong(p)).await;
                }
                Message::Close(_) => {
                    let _ = tx.send(WsEvent::Reconnected("WS close".into()));
                    break;
                }
                _ => {}
            }
        }
    }
}

/// Returns `true` ONLY when every open order on `sym` was confirmed cancelled (`retCode == 0`).
/// If any order returns `110001` (already filled/gone) or an HTTP error, returns `false` so
/// entry-chase requotes MUST abort and wait for exchange reconciliation instead of double-filling!
async fn cancel_symbol_orders(
    client: &BybitLinearPerpClient,
    venue_state: &mut VenueReconciledState,
    sym: &str,
    orders_cancelled: &mut u64,
) -> bool {
    let to_cancel: Vec<String> = venue_state
        .open_orders
        .iter()
        .filter(|o| o.symbol == sym)
        .map(|o| o.order_id.clone())
        .collect();
    let mut all_confirmed_cancelled = true;
    for oid in to_cancel {
        match client.cancel_single_order_confirmed(sym, &oid).await {
            Ok(true) => {
                *orders_cancelled += 1;
                venue_state.open_orders.retain(|x| x.order_id != oid);
            }
            Ok(false) => {
                // retCode=110001: order already gone on exchange (most likely FILLED!).
                // Remove from local open_orders, but signal caller NOT to place a second entry!
                venue_state.open_orders.retain(|x| x.order_id != oid);
                all_confirmed_cancelled = false;
            }
            Err(_) => {
                all_confirmed_cancelled = false;
            }
        }
    }
    all_confirmed_cancelled
}

#[allow(clippy::too_many_arguments)]
async fn emergency_flatten_symbol(
    client: &BybitLinearPerpClient,
    venue_state: &mut VenueReconciledState,
    spec: &InstrumentSpec,
    signed_qty: f64,
    reason: &str,
    orders_cancelled: &mut u64,
    emergency_flattens: &mut u64,
    ui: &Arc<SharedUiState>,
    audit_path: &Path,
) -> bool {
    cancel_symbol_orders(client, venue_state, &spec.symbol, orders_cancelled).await;
    let close_side = if signed_qty > 0.0 {
        Side::Sell
    } else {
        Side::Buy
    };
    let q_rounded = round_qty_down(signed_qty.abs(), spec.qty_step).max(spec.min_order_qty);
    let q_str = format_decimal(q_rounded, spec.qty_decimals);
    let ts = now_ms();
    let cid = format!(
        "emg-{}-{}",
        spec.symbol.to_ascii_lowercase(),
        ts % 1_000_000
    );
    match client
        .submit_emergency_reduce_only_ioc(&spec.symbol, close_side, &q_str, &cid)
        .await
    {
        Ok(oid) => {
            *emergency_flattens += 1;
            let ev = json!({
                "event": "INVENTORY_EMERGENCY_FLATTEN",
                "ts_ms": ts,
                "ts_iso": fmt_iso_ms(ts),
                "symbol": spec.symbol,
                "close_side": format!("{close_side:?}"),
                "qty": q_str,
                "order_id": oid,
                "reason": reason,
                "summary": format!("{} {:?} qty={} IOC强平 ({})", spec.symbol, close_side, q_str, reason),
            });
            push_audit(ui, audit_path, ev).await;
            eprintln!(
                "[LIVE][强平IOC] {} {} {:?} qty={} oid={} reason={}",
                fmt_iso_ms(ts),
                spec.symbol,
                close_side,
                q_str,
                oid,
                reason
            );
            true
        }
        Err(e) => {
            let ev = json!({
                "event": "FLATTEN_ERROR",
                "ts_ms": ts,
                "ts_iso": fmt_iso_ms(ts),
                "symbol": spec.symbol,
                "reason": format!("{reason} | err={e}"),
                "summary": format!("{} 强平失败: {}", spec.symbol, e),
            });
            push_audit(ui, audit_path, ev).await;
            false
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    let crypto_syms: Vec<String> = cli
        .crypto_symbols
        .split(',')
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();
    let zerofee_syms: Vec<String> = cli
        .zerofee_symbols
        .split(',')
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();
    let mut all_syms = Vec::new();
    for s in crypto_syms.iter().chain(zerofee_syms.iter()) {
        if !all_syms.contains(s) {
            all_syms.push(s.clone());
        }
    }

    if let Some(path) = &cli.emit_contract_to {
        let mut c = LinearPerpRuntimeContract::default_100usd_crypto_contract();
        c.contract_id = cli.contract_id.clone();
        c.allowed_symbols = all_syms.clone();
        c.max_leverage = cli.contract_leverage;
        c.allocated_capital_usd = cli.contract_capital_usd;
        c.max_order_notional_usd = cli.contract_max_order_usd;
        c.max_symbol_exposure_usd = cli.contract_max_symbol_usd;
        c.max_total_exposure_usd = cli.contract_max_total_usd;
        c.max_slippage_bps = 0.0;
        c.tier1_shrink_loss_usd = cli.contract_tier1_loss_usd;
        c.tier2_reduce_only_loss_usd = cli.contract_tier2_loss_usd;
        c.tier3_hard_kill_loss_usd = cli.contract_tier3_loss_usd;
        c.dcp_window_secs = 15;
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
            "[LIVE] HARD_KILL_LATCHED exists at {} — refusing to start until manually reviewed!",
            cli.kill_latch_file.display()
        );
        return Ok(());
    }

    let crypto_model_path = cli
        .crypto_model
        .as_ref()
        .ok_or("--crypto-model <path> is required")?;
    let zf_model_path = cli
        .zerofee_model
        .as_ref()
        .ok_or("--zerofee-model <path> is required")?;
    let zf_exit_path = cli
        .zerofee_exit_policy
        .as_ref()
        .ok_or("--zerofee-exit-policy <path> is required")?;

    let crypto_model: ColabSeqModelWeights =
        serde_json::from_str(&std::fs::read_to_string(crypto_model_path)?)?;
    let zf_model: ColabSeqModelWeights =
        serde_json::from_str(&std::fs::read_to_string(zf_model_path)?)?;
    let zf_exit_net: LearnedExitPolicyWeights =
        serde_json::from_str(&std::fs::read_to_string(zf_exit_path)?)?;
    let crypto_deep_exit: Option<DeepExitV3Weights> = match &cli.crypto_deep_exit {
        Some(p) => {
            let m: DeepExitV3Weights = serde_json::from_str(&std::fs::read_to_string(p)?)?;
            m.validate()?;
            eprintln!(
                "[LOADED DEEP EXIT V3] version={} path={} m_th={:.2} u_th={:.2} min_hold={}s cat_eq={:.3}",
                m.version, p.display(), m.maker_thresh, m.urgent_thresh, m.min_hold_secs, m.cat_loss_pct_equity
            );
            Some(m)
        }
        None => None,
    };
    let crypto_meta_critic: Option<DeepMetaCriticV2Weights> = match &cli.crypto_meta_critic {
        Some(p) => {
            let m: DeepMetaCriticV2Weights = serde_json::from_str(&std::fs::read_to_string(p)?)?;
            m.validate()?;
            eprintln!(
                "[LOADED META CRITIC V2] version={} path={} w_min={:.4} w_norm={:.4}",
                m.version, p.display(), m.w_min_thresh, m.w_norm_mean
            );
            Some(m)
        }
        None => None,
    };

    let env_map = load_env_map();
    let base_url = env_lookup(&env_map, "BYBIT_REST_URL")
        .unwrap_or_else(|| "https://api.bybit.com".to_string());
    let ui_auth_token = env_lookup(&env_map, "UI_AUTH_TOKEN").unwrap_or_default();

    let mut live_client: Option<Arc<BybitLinearPerpClient>> = None;
    let mut contract_sha_verified = String::new();
    let mut allowed_set: HashSet<String> = all_syms.iter().cloned().collect();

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
        let contract: LinearPerpRuntimeContract =
            serde_json::from_str(&std::fs::read_to_string(contract_path)?)?;
        let actual_sha = contract.contract_sha256()?;
        let expected_sha = env_lookup(&env_map, "BYBIT_LIVE_SMALL_CONTRACT_SHA256")
            .ok_or("LiveSmall blocked: BYBIT_LIVE_SMALL_CONTRACT_SHA256 missing")?;
        if actual_sha != expected_sha.trim() {
            return Err(format!(
                "LiveSmall blocked: contract SHA-256 mismatch (actual {actual_sha} != expected {expected_sha})"
            )
            .into());
        }
        let api_key = env_lookup(&env_map, "BYBIT_API_KEY")
            .ok_or("LiveSmall blocked: BYBIT_API_KEY missing")?;
        let api_secret = env_lookup(&env_map, "BYBIT_API_SECRET")
            .or_else(|| env_lookup(&env_map, "BYBIT_SECRET"))
            .ok_or("LiveSmall blocked: BYBIT_API_SECRET missing")?;
        allowed_set = contract.allowed_symbols.iter().cloned().collect();
        contract_sha_verified = actual_sha;
        live_client = Some(Arc::new(BybitLinearPerpClient::new(
            contract,
            BybitCredentials::new(api_key, api_secret),
            &base_url,
        )?));
    }

    // Start Embedded Web UI & Control Server immediately
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<ControlCmd>();
    let ui = Arc::new(SharedUiState {
        snapshot: RwLock::new(UiSnapshot {
            mode: cli.mode.clone(),
            contract_sha256: contract_sha_verified.clone(),
            warmup_secs: cli.warmup_secs,
            warmup_remaining_secs: cli.warmup_secs,
            ..Default::default()
        }),
        logs: RwLock::new(load_tail_logs(&cli.audit_jsonl)),
        auth_token: ui_auth_token,
        ctrl_tx,
    });
    tokio::spawn(run_ui_server(cli.ui_bind.clone(), ui.clone()));

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()?;

    let mut states: BTreeMap<String, SymbolLiveState> = BTreeMap::new();
    let mut inv_ticks: HashMap<String, f64> = HashMap::new();
    let mut lead_routes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut topics: BTreeSet<String> = BTreeSet::new();

    for sym in &all_syms {
        let spec = fetch_instrument(&http, &base_url, sym).await?;
        let track = if zerofee_syms.contains(sym) {
            TrackKind::ZeroFee
        } else {
            TrackKind::Crypto
        };
        let (lead_sym, lead_beta) = default_lead_for_symbol(sym);
        let mut hub = match track {
            TrackKind::Crypto => {
                SharedMicroFeatureHub::new(spec.tick_size, lead_beta, Some(crypto_model.clone()), false)
            }
            TrackKind::ZeroFee => {
                let mut h = SharedMicroFeatureHub::new(
                    spec.tick_size,
                    lead_beta,
                    Some(zf_model.clone()),
                    false,
                );
                h.exit_policy_model = Some(zf_exit_net.clone());
                h
            }
        };
        let _ = &mut hub;
        topics.insert(format!("orderbook.200.{sym}"));
        topics.insert(format!("publicTrade.{sym}"));
        topics.insert(format!("publicTrade.{lead_sym}"));
        lead_routes
            .entry(lead_sym.to_string())
            .or_default()
            .push(sym.clone());
        inv_ticks.insert(sym.clone(), 1.0 / spec.tick_size);
        states.insert(
            sym.clone(),
            SymbolLiveState {
                spec,
                track,
                hub,
                ob_updates: 0,
                trades: 0,
                lead_trades: 0,
                pos_owner: None,
                pos_first_seen_ms: None,
                last_entry_avg_price: 0.0,
                peak_upnl_bps: 0.0,
                last_open_upnl_usd: 0.0,
                daily_realized_pnl_usd: 0.0,
                daily_pnl_utc_day: now_ms() / 86_400_000,
                active_chase: None,
                track2_pending: None,
                track2_side_sign: 0.0,
                track2_best_px: 0.0,
                track2_trail_armed: false,
                track2_cooldown_until_ms: 0,
                last_exit_note: "-".into(),
                last_trade_close_ms: 0,
                last_flatten_ms: 0,
                entry_requote_blocked_until_ms: 0,
                mid_ring: VecDeque::with_capacity(96),
                depth_ring: VecDeque::with_capacity(48),
                upnl_ring: VecDeque::with_capacity(24),
            },
        );
    }

    // Arm SIGTERM / SIGINT clean order cancellation BEFORE any live mutation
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
    let mut venue_state = VenueReconciledState::default();
    let mut seen_exec_ids: HashSet<String> = HashSet::new();
    let mut order_placed_ms: HashMap<String, u64> = HashMap::new();
    let mut paused = cli.pause_flag_file.exists();
    let mut pause_reason = if paused {
        "启动检测到 PAUSE_ENTRIES 标志文件".to_string()
    } else {
        String::new()
    };

    if let Some(client) = &live_client {
        let _ = client.cancel_all_linear_orders().await?;
        let _ = client.arm_dcp_deadman_switch().await;
        for (idx, s) in all_syms.iter().enumerate() {
            if idx > 0 {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            if let Err(e) = client.initialize_symbol_contract_leverage(s).await {
                eprintln!("[WARN] initialize_symbol_contract_leverage({s}) attempt 1: {e} — retrying after 1s");
                tokio::time::sleep(Duration::from_millis(1000)).await;
                if let Err(e2) = client.initialize_symbol_contract_leverage(s).await {
                    eprintln!("[WARN] initialize_symbol_contract_leverage({s}) attempt 2 failed: {e2}");
                }
            }
        }
        if let Ok(prior_execs) = client.fetch_recent_executions().await {
            for ex in prior_execs {
                seen_exec_ids.insert(ex.exec_id);
            }
        }
        client
            .reconcile_state(&mut venue_state, session_start_ms)
            .await?;
        if venue_state.current_equity_usd < 80.0 || venue_state.current_equity_usd > 280.0 {
            return Err(format!(
                "LiveSmall blocked: reconciled equity ${:.2} outside isolated band [$80, $280]",
                venue_state.current_equity_usd
            )
            .into());
        }
        let ev = json!({
            "event": "SESSION_START_RECONCILED",
            "ts_ms": session_start_ms,
            "ts_iso": fmt_iso_ms(session_start_ms),
            "symbol": "SYSTEM",
            "contract_sha256": &contract_sha_verified,
            "equity_usd": venue_state.current_equity_usd,
            "available_balance_usd": venue_state.available_balance_usd,
            "crypto_arch": crypto_model.arch_name(),
            "crypto_deep_exit_version": crypto_deep_exit.as_ref().map(|m| m.version.as_str()).unwrap_or("rules_v2_0"),
            "crypto_meta_critic_version": crypto_meta_critic.as_ref().map(|m| m.version.as_str()).unwrap_or("rules_fixed"),
            "zerofee_arch": zf_model.arch_name(),
            "summary": format!(
                "东京双轨深度学习实盘启动 | 权益=${:.4} 可用=${:.4} | Crypto={}({}) [Exit={} Critic={}] | Track2={} | 预热{}s",
                venue_state.current_equity_usd,
                venue_state.available_balance_usd,
                crypto_model.arch_name(),
                crypto_syms.len(),
                crypto_deep_exit.as_ref().map(|m| m.version.as_str()).unwrap_or("RulesV2"),
                crypto_meta_critic.as_ref().map(|m| m.version.as_str()).unwrap_or("RulesFixed"),
                if cli.enable_track2_trend { "ON" } else { "OFF" },
                cli.warmup_secs
            ),
        });
        push_audit(&ui, &cli.audit_jsonl, ev).await;
    }

    let ws_msgs = Arc::new(AtomicU64::new(0));
    let ws_last_msg_ms = Arc::new(AtomicU64::new(session_start_ms));
    let ws_reconnects = Arc::new(AtomicU64::new(0));
    let (ws_tx, mut ws_rx) = mpsc::unbounded_channel::<WsEvent>();
    let all_topics: Vec<String> = topics.into_iter().collect();
    for shard in all_topics.chunks(MAX_WS_TOPICS_PER_CONN) {
        tokio::spawn(ws_stream_loop(
            shard.to_vec(),
            inv_ticks.clone(),
            ws_tx.clone(),
            ws_msgs.clone(),
            ws_last_msg_ms.clone(),
            ws_reconnects.clone(),
            stop.clone(),
        ));
    }

    let started = Instant::now();
    let deadline = if cli.duration_secs > 0 {
        Some(started + Duration::from_secs(cli.duration_secs))
    } else {
        None
    };

    let mut last_reconcile = Instant::now();
    let mut last_sec_tick = Instant::now();
    let mut last_hb = Instant::now();
    let mut live_seq = 0u64;
    let mut orders_submitted = 0u64;
    let mut orders_cancelled = 0u64;
    let mut real_fills_logged = 0u64;
    let mut emergency_flattens = 0u64;
    let mut reconcile_error_streak = 0u64;

    let mut bid_buf = Vec::with_capacity(256);
    let mut ask_buf = Vec::with_capacity(256);
    let mut btc_price_ring: VecDeque<(u64, f64)> = VecDeque::with_capacity(1024);
    let mut sl_wave_guard = SideSlWaveGuard::default();

    // Restore persisted Track 2 position ownership across restarts so 72h trend holds are never misclassified as Track 1!
    let (t2_scan_tx, mut t2_scan_rx) = mpsc::unbounded_channel::<Track2ScanResult>();
    let mut track2_btc_regime: i8 = 0;
    let mut track2_last_scan_hour: u64 = 0;
    let mut track2_initial_scan_sent = false;
    let mut track2_scan_inflight = false;
    let mut track2_state_dirty = false;
    let mut track2_last_persist_ms: u64 = 0;
    if cli.enable_track2_trend {
        let persisted = load_track2_positions(&cli.track2_state_file);
        for (sym, saved) in persisted {
            if let Some(pos) = venue_state.positions.get(&sym) {
                if pos.signed_qty.abs() > 1e-12 && pos.signed_qty.signum() * saved.side_sign > 0.0 {
                    if let Some(st) = states.get_mut(&sym) {
                        st.pos_owner = Some(PositionOwner::Track2TrendRetest);
                        st.pos_first_seen_ms = Some(saved.entered_ms);
                        st.last_entry_avg_price = if pos.avg_entry_price > 0.0 {
                            pos.avg_entry_price
                        } else {
                            saved.entry_px
                        };
                        st.track2_side_sign = pos.signed_qty.signum();
                        st.track2_best_px = saved.best_px;
                        st.track2_trail_armed = saved.trail_armed;
                    }
                }
            }
        }
        save_track2_positions(&cli.track2_state_file, &states);
    }

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Some(dl) = deadline {
            if Instant::now() >= dl {
                break;
            }
        }

        // 1. Drain UI Control Commands immediately
        while let Ok(cmd) = ctrl_rx.try_recv() {
            let ts = now_ms();
            match cmd {
                ControlCmd::Pause(reason) => {
                    paused = true;
                    pause_reason = reason.clone();
                    let _ = std::fs::write(&cli.pause_flag_file, &reason);
                    if let Some(c) = &live_client {
                        // Cancel only non-reduceOnly opening orders so exits keep working
                        let entry_oids: Vec<(String, String)> = venue_state
                            .open_orders
                            .iter()
                            .filter(|o| !o.reduce_only)
                            .map(|o| (o.symbol.clone(), o.order_id.clone()))
                            .collect();
                        for (s, oid) in entry_oids {
                            if c.cancel_single_order(&s, &oid).await.is_ok() {
                                orders_cancelled += 1;
                                venue_state.open_orders.retain(|x| x.order_id != oid);
                            }
                        }
                    }
                    push_audit(
                        &ui,
                        &cli.audit_jsonl,
                        json!({
                            "event": "MANUAL_OR_AUTO_PAUSE",
                            "ts_ms": ts, "ts_iso": fmt_iso_ms(ts), "symbol": "SYSTEM",
                            "reason": reason,
                            "summary": format!("已暂停开新仓并撤销全部开仓挂单: {}", pause_reason),
                        }),
                    )
                    .await;
                }
                ControlCmd::Resume => {
                    if !venue_state.hard_kill_latched {
                        paused = false;
                        pause_reason.clear();
                        reconcile_error_streak = 0;
                        let _ = std::fs::remove_file(&cli.pause_flag_file);
                        push_audit(
                            &ui,
                            &cli.audit_jsonl,
                            json!({
                                "event": "TRADING_RESUMED",
                                "ts_ms": ts, "ts_iso": fmt_iso_ms(ts), "symbol": "SYSTEM",
                                "summary": "用户确认恢复策略开新仓",
                            }),
                        )
                        .await;
                    }
                }
                ControlCmd::CancelAll => {
                    if let Some(c) = &live_client {
                        if let Ok(n) = c.cancel_all_linear_orders().await {
                            orders_cancelled += n as u64;
                            venue_state.open_orders.clear();
                        }
                    }
                    for st in states.values_mut() {
                        st.active_chase = None;
                        st.track2_pending = None;
                    }
                    push_audit(
                        &ui,
                        &cli.audit_jsonl,
                        json!({
                            "event": "ORDER_CANCEL_ALL",
                            "ts_ms": ts, "ts_iso": fmt_iso_ms(ts), "symbol": "SYSTEM",
                            "summary": "手动触发全撤全部线性合约挂单",
                        }),
                    )
                    .await;
                }
                ControlCmd::FlattenSymbol(sym) => {
                    if let (Some(c), Some(st)) = (&live_client, states.get_mut(&sym)) {
                        if let Some(pos) = venue_state.positions.get(&sym).cloned() {
                            if pos.signed_qty.abs() > 1e-12 {
                                emergency_flatten_symbol(
                                    c,
                                    &mut venue_state,
                                    &st.spec,
                                    pos.signed_qty,
                                    "用户监控面板手动一键平仓",
                                    &mut orders_cancelled,
                                    &mut emergency_flattens,
                                    &ui,
                                    &cli.audit_jsonl,
                                )
                                .await;
                                st.active_chase = None;
                            }
                        }
                    }
                }
                ControlCmd::EmergencyKill(reason) => {
                    paused = true;
                    pause_reason = reason.clone();
                    venue_state.hard_kill_latched = true;
                    if let Some(c) = &live_client {
                        let _ = c.cancel_all_linear_orders().await;
                        for (s, pos) in venue_state.positions.clone() {
                            if let Some(st) = states.get(&s) {
                                if pos.signed_qty.abs() > 1e-12 {
                                    let _ = emergency_flatten_symbol(
                                        c,
                                        &mut venue_state,
                                        &st.spec,
                                        pos.signed_qty,
                                        &reason,
                                        &mut orders_cancelled,
                                        &mut emergency_flattens,
                                        &ui,
                                        &cli.audit_jsonl,
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                    let latch = json!({
                        "event": "HARD_KILL_LATCHED",
                        "ts_ms": ts, "ts_iso": fmt_iso_ms(ts), "symbol": "SYSTEM",
                        "reason": reason,
                        "equity_usd": venue_state.current_equity_usd,
                        "summary": format!("永久熔断停机已锁死: {}", pause_reason),
                    });
                    let _ = std::fs::write(&cli.kill_latch_file, serde_json::to_string_pretty(&latch)?);
                    let _ = std::fs::remove_file(&cli.track2_state_file);
                    push_audit(&ui, &cli.audit_jsonl, latch).await;
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
            }
        }

        // 2. Process incoming public WS market-data events (non-blocking burst drain)
        let ev = tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(120)) => None,
            m = ws_rx.recv() => m,
        };
        if let Some(first_ev) = ev {
            let mut batch = vec![first_ev];
            while batch.len() < 128 {
                match ws_rx.try_recv() {
                    Ok(e) => batch.push(e),
                    Err(_) => break,
                }
            }
            for e in batch {
                match e {
                    WsEvent::Book {
                        sym,
                        ts_ms,
                        is_snapshot,
                        bids,
                        asks,
                    } => {
                        if let Some(st) = states.get_mut(&sym) {
                            st.ob_updates += 1;
                            bid_buf.clear();
                            ask_buf.clear();
                            bid_buf.extend_from_slice(&bids);
                            ask_buf.extend_from_slice(&asks);
                            st.hub
                                .on_tick_depth_update(ts_ms, is_snapshot, &bid_buf, &ask_buf);
                        }
                    }
                    WsEvent::Trade {
                        sym,
                        ts_ms,
                        price,
                        qty,
                        is_buyer_maker,
                    } => {
                        if let Some(st) = states.get_mut(&sym) {
                            st.trades += 1;
                            st.hub.on_public_trade(TargetPublicTrade {
                                ts_ms,
                                price,
                                qty,
                                is_buyer_maker,
                            });
                        }
                        if sym == "BTCUSDT" && price > 0.0 {
                            let push_now = btc_price_ring
                                .back()
                                .map(|&(last_t, _)| ts_ms.saturating_sub(last_t) >= 1_000)
                                .unwrap_or(true);
                            if push_now {
                                btc_price_ring.push_back((ts_ms, price));
                                while btc_price_ring
                                    .front()
                                    .map(|&(t0, _)| ts_ms.saturating_sub(t0) > 1_000_000)
                                    .unwrap_or(false)
                                {
                                    btc_price_ring.pop_front();
                                }
                            }
                        }
                        if let Some(targets) = lead_routes.get(&sym) {
                            for tgt in targets {
                                if let Some(st) = states.get_mut(tgt) {
                                    st.lead_trades += 1;
                                    st.hub.on_lead_trade(ts_ms, price, qty, is_buyer_maker);
                                }
                            }
                        }
                    }
                    WsEvent::Reconnected(msg) => {
                        let ts = now_ms();
                        push_audit(
                            &ui,
                            &cli.audit_jsonl,
                            json!({
                                "event": "WS_RECONNECT",
                                "ts_ms": ts, "ts_iso": fmt_iso_ms(ts), "symbol": "SYSTEM",
                                "reason": msg,
                                "summary": format!("行情WS重连: {msg}"),
                            }),
                        )
                        .await;
                    }
                }
            }
        }

        // 3. Exchange Reconciliation + Fill Audit + Anomaly Auto-Pause (every 2s)
        if let Some(client) = &live_client {
            if last_reconcile.elapsed() >= Duration::from_secs(2) {
                last_reconcile = Instant::now();
                let ts = now_ms();
                let prev_eq = venue_state.current_equity_usd;
                let prev_upl: f64 = venue_state
                    .positions
                    .values()
                    .map(|p| p.unrealized_pnl_usd)
                    .sum();
                match client.reconcile_state(&mut venue_state, ts).await {
                    Err(e) => {
                        reconcile_error_streak += 1;
                        if reconcile_error_streak >= 3 && !paused {
                            paused = true;
                            pause_reason = format!("连续对账失败 {} 次: {}", reconcile_error_streak, e);
                            let _ = client.cancel_all_linear_orders().await;
                            push_audit(
                                &ui,
                                &cli.audit_jsonl,
                                json!({
                                    "event": "ANOMALY_AUTO_PAUSE",
                                    "ts_ms": ts, "ts_iso": fmt_iso_ms(ts), "symbol": "SYSTEM",
                                    "reason": &pause_reason,
                                    "summary": format!("异常自动暂停: {}", pause_reason),
                                }),
                            )
                            .await;
                        }
                    }
                    Ok(()) => {
                        reconcile_error_streak = 0;
                        // Detect mid-session capital top-up (e.g., +$100 deposit) so session PnL stays pure trading PnL
                        let cur_upl: f64 = venue_state
                            .positions
                            .values()
                            .map(|p| p.unrealized_pnl_usd)
                            .sum();
                        let eq_jump = venue_state.current_equity_usd - prev_eq;
                        if prev_eq > 0.0 && eq_jump >= 15.0 && (eq_jump - (cur_upl - prev_upl)).abs() >= 12.0 {
                            if let Some(a) = venue_state.anchor_equity_usd.as_mut() {
                                *a += eq_jump;
                            }
                            venue_state.peak_equity_usd = venue_state
                                .peak_equity_usd
                                .max(venue_state.current_equity_usd);
                            venue_state.session_pnl_usd = venue_state.current_equity_usd
                                - venue_state.anchor_equity_usd.unwrap_or(venue_state.current_equity_usd);
                            push_audit(
                                &ui,
                                &cli.audit_jsonl,
                                json!({
                                    "event": "CAPITAL_DEPOSIT_DETECTED",
                                    "ts_ms": ts, "ts_iso": fmt_iso_ms(ts), "symbol": "SYSTEM",
                                    "deposit_usd": eq_jump,
                                    "new_equity_usd": venue_state.current_equity_usd,
                                    "summary": format!("检测到账户加仓入金 +${:.2}，已自动重锚基线至 ${:.2}（单笔/杠杆上限自动平滑适配）", eq_jump, venue_state.current_equity_usd),
                                }),
                            )
                            .await;
                        }
                        // 3a. Log actual exchange fills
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
                                // Exact fee-adjusted per-symbol daily realized PnL from real exchange fills
                                if let Some(st) = states.get_mut(&ex.symbol) {
                                    let fill_day = ex.exec_time_ms / 86_400_000;
                                    if fill_day > 0 && st.daily_pnl_utc_day != fill_day {
                                        st.daily_pnl_utc_day = fill_day;
                                        st.daily_realized_pnl_usd = 0.0;
                                    }
                                    st.daily_realized_pnl_usd -= ex.exec_fee_usd;
                                    if ex.closed_size > 0.0 && st.last_entry_avg_price > 0.0 {
                                        let closed_dir = if ex.side.eq_ignore_ascii_case("Sell") {
                                            1.0
                                        } else {
                                            -1.0
                                        };
                                        st.daily_realized_pnl_usd += closed_dir
                                            * (ex.exec_price - st.last_entry_avg_price)
                                            * ex.closed_size;
                                    } else if ex.closed_size <= 0.0 && ex.exec_price > 0.0 {
                                        // Opening fill: capture fallback entry price immediately in case position closes fast
                                        if st.last_entry_avg_price <= 0.0 {
                                            st.last_entry_avg_price = ex.exec_price;
                                        }
                                    }
                                }
                                let pos_after = venue_state
                                    .positions
                                    .get(&ex.symbol)
                                    .map(|p| p.signed_qty)
                                    .unwrap_or(0.0);
                                let ev = json!({
                                    "event": "ACTUAL_EXCHANGE_FILL",
                                    "ts_ms": ex.exec_time_ms,
                                    "ts_iso": fmt_iso_ms(ex.exec_time_ms),
                                    "fill_ts_ms": ex.exec_time_ms,
                                    "fill_ts_iso": fmt_iso_ms(ex.exec_time_ms),
                                    "symbol": ex.symbol,
                                    "side": ex.side,
                                    "price": ex.exec_price,
                                    "qty": ex.exec_qty,
                                    "value_usd": ex.exec_value_usd,
                                    "fee_usd": ex.exec_fee_usd,
                                    "is_maker": ex.is_maker,
                                    "pos_after": pos_after,
                                    "equity_usd": venue_state.current_equity_usd,
                                    "session_pnl_usd": venue_state.session_pnl_usd,
                                    "summary": format!(
                                        "{} {} 成交 qty={} @ {} (${:.2}, Maker={}, 费=${:.4}) | 持仓={:.4} 盈亏=${:+.4}",
                                        ex.symbol, ex.side, ex.exec_qty, ex.exec_price, ex.exec_value_usd,
                                        ex.is_maker, ex.exec_fee_usd, pos_after, venue_state.session_pnl_usd
                                    ),
                                });
                                push_audit(&ui, &cli.audit_jsonl, ev).await;
                            }
                        }

                        // 3b. Anomaly Checks: External unknown symbol, over-exposure, stale WS
                        let ws_age = ts.saturating_sub(ws_last_msg_ms.load(Ordering::Relaxed)) / 1000;
                        let unknown_pos: Option<String> = venue_state
                            .positions
                            .keys()
                            .find(|s| !allowed_set.contains(*s))
                            .cloned();
                        let sym_cap = client.contract().max_symbol_exposure_usd;
                        let tot_cap = client.contract().max_total_exposure_usd;
                        let over_sym: Option<(String, f64)> = venue_state
                            .positions
                            .iter()
                            .find(|(_, p)| p.position_value_usd > sym_cap * 1.15)
                            .map(|(s, p)| (s.clone(), p.position_value_usd));
                        let tot_exp = venue_state.total_exposure_usd();

                        let anomaly = if let Some(s) = unknown_pos {
                            Some(format!("检测到合约白名单外未知持仓 {s}，已自动暂停开新仓"))
                        } else if let Some((s, v)) = over_sym {
                            Some(format!("单币 {s} 敞口 ${v:.2} 超出合约上限 ${sym_cap:.0}，已自动暂停开新仓"))
                        } else if tot_exp > tot_cap * 1.05 {
                            Some(format!("账户总敞口 ${tot_exp:.2} 超出合约上限 ${tot_cap:.0}，已自动暂停开新仓"))
                        } else if ws_age > 12 {
                            Some(format!("行情WS已静默 {ws_age}s (>12s)，已自动暂停开新仓并撤单"))
                        } else {
                            None
                        };
                        if let Some(reason) = anomaly {
                            if !paused {
                                paused = true;
                                pause_reason = reason.clone();
                                let entry_oids: Vec<(String, String)> = venue_state
                                    .open_orders
                                    .iter()
                                    .filter(|o| !o.reduce_only)
                                    .map(|o| (o.symbol.clone(), o.order_id.clone()))
                                    .collect();
                                for (s, oid) in entry_oids {
                                    if client.cancel_single_order(&s, &oid).await.is_ok() {
                                        orders_cancelled += 1;
                                        venue_state.open_orders.retain(|x| x.order_id != oid);
                                    }
                                }
                                push_audit(
                                    &ui,
                                    &cli.audit_jsonl,
                                    json!({
                                        "event": "ANOMALY_AUTO_PAUSE",
                                        "ts_ms": ts, "ts_iso": fmt_iso_ms(ts), "symbol": "SYSTEM",
                                        "reason": &reason,
                                        "summary": format!("账户/行情异常自动暂停: {reason}"),
                                    }),
                                )
                                .await;
                            }
                        }

                        // 3c. Hard -15% Drawdown Kill-Switch (uses equity-proportional scaled tier3)
                        if venue_state.hard_kill_latched {
                            let (_, _, hk_usd) = venue_state.effective_tier_losses(client.contract());
                            let _ = client.cancel_all_linear_orders().await;
                            for (s, pos) in venue_state.positions.clone() {
                                if let Some(st) = states.get(&s) {
                                    if pos.signed_qty.abs() > 1e-12 {
                                        let _ = emergency_flatten_symbol(
                                            client,
                                            &mut venue_state,
                                            &st.spec,
                                            pos.signed_qty,
                                            &format!("触发 -${hk_usd:.0} (-15%) 硬熔断停机"),
                                            &mut orders_cancelled,
                                            &mut emergency_flattens,
                                            &ui,
                                            &cli.audit_jsonl,
                                        )
                                        .await;
                                    }
                                }
                            }
                            let latch = json!({
                                "event": "HARD_KILL_15PCT_LATCHED",
                                "ts_ms": ts, "ts_iso": fmt_iso_ms(ts), "symbol": "SYSTEM",
                                "anchor_equity_usd": venue_state.anchor_equity_usd,
                                "current_equity_usd": venue_state.current_equity_usd,
                                "max_drawdown_usd": venue_state.max_drawdown_usd,
                                "summary": format!("触发 -${:.0} (-15%) 硬熔断！已全撤全平并锁死停机，当前权益=${:.4}", hk_usd, venue_state.current_equity_usd),
                            });
                            let _ = std::fs::write(&cli.kill_latch_file, serde_json::to_string_pretty(&latch)?);
                    let _ = std::fs::remove_file(&cli.track2_state_file);
                            push_audit(&ui, &cli.audit_jsonl, latch).await;
                            stop.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
            }
        }

        // 4. 1-Second Strategy Control, Exit Protection, Order Execution & UI Snapshot Update
        if last_sec_tick.elapsed() >= Duration::from_secs(1) {
            last_sec_tick = Instant::now();
            let ts = now_ms();
            let can_open_new = !paused
                && !venue_state.hard_kill_latched
                && venue_state.tier < LiveRiskTier::ReduceOnly10Pct;

            // Update causal 1s mid & top-5 L2 depth rings and compute cross-market BTC + 28-coin breadth context
            let mut alt_r60s: Vec<f64> = Vec::with_capacity(states.len());
            for (sym_k, st_k) in states.iter_mut() {
                if let Some(m) = st_k.hub.mid_price() {
                    if m > 0.0 {
                        st_k.mid_ring.push_back((ts, m));
                        while st_k
                            .mid_ring
                            .front()
                            .map(|&(t0, _)| ts.saturating_sub(t0) > 75_000)
                            .unwrap_or(false)
                        {
                            st_k.mid_ring.pop_front();
                        }
                        if st_k.track == TrackKind::Crypto && sym_k != "BTCUSDT" {
                            if let Some(r60) = rolling_log_return_bps(&st_k.mid_ring, ts, 60_000) {
                                alt_r60s.push(r60);
                            }
                        }
                    }
                }
                let (_, bid5_usd, ask5_usd) = st_k.hub.top5_book_depth_usd();
                if bid5_usd > 0.0 || ask5_usd > 0.0 {
                    st_k.depth_ring.push_back((
                        ts,
                        (1.0 + bid5_usd.max(0.0)).ln(),
                        (1.0 + ask5_usd.max(0.0)).ln(),
                    ));
                    while st_k
                        .depth_ring
                        .front()
                        .map(|&(t0, _, _)| ts.saturating_sub(t0) > 40_000)
                        .unwrap_or(false)
                    {
                        st_k.depth_ring.pop_front();
                    }
                }
            }
            let cross_ctx = compute_cross_market_context(&btc_price_ring, &alt_r60s, ts);

            if let Some(client) = &live_client {
                let mut sym_list: Vec<String> = states.keys().cloned().collect();
                // Process symbols holding active positions FIRST for exit protection
                sym_list.sort_by_key(|s| (!venue_state.positions.contains_key(s)) as u8);
                let expiring_or_exiting_syms: HashSet<String> = states
                    .iter()
                    .filter(|(_, s)| {
                        let is_t2 = s.pos_owner == Some(PositionOwner::Track2TrendRetest);
                        let near_timeout = !is_t2
                            && s.pos_first_seen_ms
                                .map(|t0| ts.saturating_sub(t0) >= MAX_HOLD_MS.saturating_sub(180_000))
                                .unwrap_or(false);
                        let exiting = matches!(&s.active_chase, Some(c) if c.reduce_only);
                        near_timeout || exiting
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                let t2_owned_syms: HashSet<String> = states
                    .iter()
                    .filter(|(_, s)| s.pos_owner == Some(PositionOwner::Track2TrendRetest))
                    .map(|(k, _)| k.clone())
                    .collect();
                let mut same_tick_reserved_entry_usd = 0.0_f64;

                for sym in sym_list {
                    let st = states.get_mut(&sym).unwrap();
                    let cur_utc_day = ts / 86_400_000;
                    if st.daily_pnl_utc_day != cur_utc_day {
                        st.daily_pnl_utc_day = cur_utc_day;
                        st.daily_realized_pnl_usd = 0.0;
                    }
                    let pos_opt = venue_state.positions.get(&sym).cloned();
                    let bbo = st.hub.best_bbo_ticks();
                    let mid = st.hub.mid_price().unwrap_or(0.0);
                    let spread_bps = calc_spread_bps(bbo, st.spec.tick_size);
                    let (_, bid5_usd, ask5_usd) = st.hub.top5_book_depth_usd();
                    let log_bid5 = (1.0 + bid5_usd.max(0.0)).ln();
                    let log_ask5 = (1.0 + ask5_usd.max(0.0)).ln();
                    let vol_1m = st.hub.mean_1m_vol_bps();
                    let (u_hat, gate_open, scaled_bps, critic_pred_bps, critic_size_mult) =
                        if st.track == TrackKind::Crypto {
                            if let Some(ref critic) = crypto_meta_critic {
                                eval_crypto_meta_critic_entry(
                                    &st.hub,
                                    spread_bps,
                                    log_bid5,
                                    log_ask5,
                                    cross_ctx,
                                    critic,
                                )
                            } else {
                                let (u, g, sb) = check_entry_signal(&st.hub);
                                (u, g, sb, 0.0, 1.0)
                            }
                        } else {
                            let (u, g, sb) = check_entry_signal(&st.hub);
                            (u, g, sb, 0.0, 1.0)
                        };

                    // --- A. Position Management & Exit Execution ---
                    if let Some(pos) = pos_opt {
                        if pos.signed_qty.abs() > 1e-12 {
                            let is_newly_seen = st.pos_first_seen_ms.is_none();
                            let t0 = *st.pos_first_seen_ms.get_or_insert(ts);
                            let age_ms = ts.saturating_sub(t0);
                            let side_s = pos.signed_qty.signum();
                            let ref_px = if mid > 0.0 { mid } else { pos.mark_price };

                            // Assign deterministic Track 1 vs Track 2 ownership on first fill sight
                            if is_newly_seen || st.pos_owner.is_none() {
                                let matched_t2 = st
                                    .track2_pending
                                    .as_ref()
                                    .map(|p| {
                                        (p.side == Side::Buy && side_s > 0.0)
                                            || (p.side == Side::Sell && side_s < 0.0)
                                    })
                                    .unwrap_or(false);
                                if matched_t2 {
                                    st.pos_owner = Some(PositionOwner::Track2TrendRetest);
                                    let entry_px = if pos.avg_entry_price > 0.0 {
                                        pos.avg_entry_price
                                    } else {
                                        ref_px
                                    };
                                    st.track2_side_sign = side_s;
                                    st.track2_best_px = entry_px;
                                    st.track2_trail_armed = false;
                                    track2_state_dirty = true;
                                    push_audit(
                                        &ui,
                                        &cli.audit_jsonl,
                                        json!({
                                            "event": "TRACK2_POSITION_OPENED",
                                            "ts_ms": ts, "ts_iso": fmt_iso_ms(ts),
                                            "symbol": sym,
                                            "side": if side_s > 0.0 { "Buy" } else { "Sell" },
                                            "entry_price": entry_px,
                                            "notional_usd": pos.position_value_usd,
                                            "summary": format!(
                                                "Track2顺势回踩成交 {} {} @ {:.5} (${:.2} | SL -{:.1}% / Trail +{:.1}%/-{:.1}%)",
                                                sym,
                                                if side_s > 0.0 { "做多" } else { "做空" },
                                                entry_px,
                                                pos.position_value_usd,
                                                cli.track2_sl_pct * 100.0,
                                                cli.track2_trail_act_pct * 100.0,
                                                cli.track2_trail_give_pct * 100.0,
                                            ),
                                        }),
                                    )
                                    .await;
                                } else if st.pos_owner.is_none() {
                                    st.pos_owner = Some(PositionOwner::Track1MeanRev);
                                }
                            }

                            let is_t2_pos = st.pos_owner == Some(PositionOwner::Track2TrendRetest);
                            let upnl_bps = if pos.avg_entry_price > 0.0 && ref_px > 0.0 {
                                side_s * (ref_px / pos.avg_entry_price - 1.0) * 10_000.0
                            } else {
                                0.0
                            };
                            st.peak_upnl_bps = st.peak_upnl_bps.max(upnl_bps);
                            st.upnl_ring.push_back((ts, upnl_bps));
                            while st
                                .upnl_ring
                                .front()
                                .map(|&(t0, _)| ts.saturating_sub(t0) > 15_000)
                                .unwrap_or(false)
                            {
                                st.upnl_ring.pop_front();
                            }
                            st.last_open_upnl_usd = pos.unrealized_pnl_usd;
                            if pos.avg_entry_price > 0.0 {
                                st.last_entry_avg_price = pos.avg_entry_price;
                            }
                            let close_side = if side_s > 0.0 { Side::Sell } else { Side::Buy };

                            // Preserve resting entry order briefly after a small partial fill so remainder fills cleanly
                            let keep_partial_entry = if is_t2_pos {
                                st.track2_pending
                                    .as_ref()
                                    .map(|p| {
                                        ts.saturating_sub(t0) < 300_000
                                            && p.target_notional_usd > 0.0
                                            && pos.position_value_usd < p.target_notional_usd * 0.75
                                    })
                                    .unwrap_or(false)
                            } else {
                                should_keep_partial_entry_order(
                                    st.active_chase.as_ref(),
                                    ts,
                                    pos.position_value_usd,
                                )
                            };
                            if !keep_partial_entry {
                                if matches!(&st.active_chase, Some(c) if !c.reduce_only) {
                                    st.active_chase = None;
                                }
                                if st.track2_pending.is_some() {
                                    st.track2_pending = None;
                                }
                                // Cancel any stale non-reduceOnly order on this symbol
                                let stray_entry: Vec<String> = venue_state
                                    .open_orders
                                    .iter()
                                    .filter(|o| o.symbol == sym && !o.reduce_only)
                                    .map(|o| o.order_id.clone())
                                    .collect();
                                for oid in stray_entry {
                                    if client.cancel_single_order(&sym, &oid).await.is_ok() {
                                        orders_cancelled += 1;
                                        venue_state.open_orders.retain(|x| x.order_id != oid);
                                    }
                                }
                            }

                            let mut urgent_ioc_reason: Option<String> = None;
                            let mut start_maker_exit_reason: Option<String> = None;

                            if is_t2_pos {
                                let entry_px = if pos.avg_entry_price > 0.0 {
                                    pos.avg_entry_price
                                } else {
                                    st.last_entry_avg_price
                                };
                                if st.track2_best_px <= 0.0 && entry_px > 0.0 {
                                    st.track2_best_px = entry_px;
                                }
                                if ref_px > 0.0 && entry_px > 0.0 {
                                    if side_s > 0.0 && ref_px > st.track2_best_px {
                                        st.track2_best_px = ref_px;
                                        if (st.track2_best_px / entry_px - 1.0)
                                            >= cli.track2_trail_act_pct
                                            && !st.track2_trail_armed
                                        {
                                            st.track2_trail_armed = true;
                                            track2_state_dirty = true;
                                        }
                                    } else if side_s < 0.0
                                        && (st.track2_best_px <= 0.0 || ref_px < st.track2_best_px)
                                    {
                                        st.track2_best_px = ref_px;
                                        if (1.0 - st.track2_best_px / entry_px)
                                            >= cli.track2_trail_act_pct
                                            && !st.track2_trail_armed
                                        {
                                            st.track2_trail_armed = true;
                                            track2_state_dirty = true;
                                        }
                                    }
                                }
                                let (decision, note) = eval_track2_exit_decision(
                                    side_s,
                                    entry_px,
                                    ref_px,
                                    st.track2_best_px,
                                    st.track2_trail_armed,
                                    age_ms,
                                    cli.track2_sl_pct,
                                    cli.track2_trail_give_pct,
                                    cli.track2_max_hold_hours.saturating_mul(3_600_000),
                                );
                                st.last_exit_note = note;
                                match decision {
                                    CryptoExitDecision::UrgentIoc(r) => {
                                        urgent_ioc_reason = Some(r);
                                    }
                                    CryptoExitDecision::MakerChase(r) => {
                                        start_maker_exit_reason = Some(r);
                                    }
                                    CryptoExitDecision::Hold => {}
                                }
                            } else {
                                match st.track {
                                    TrackKind::Crypto => {
                                        let (decision, note) =
                                            if let Some(ref exit_v3) = crypto_deep_exit {
                                                let (_, _, p_l, p_s) = st.hub.latest_tcn_out;
                                                let (p_dir, p_opp) = if side_s > 0.0 {
                                                    (p_l, p_s)
                                                } else {
                                                    (p_s, p_l)
                                                };
                                                let upnl_vel10 = rolling_upnl_vel10(
                                                    &st.upnl_ring,
                                                    ts,
                                                    age_ms,
                                                    upnl_bps,
                                                );
                                                let same_depth_drop30s = rolling_depth_delta(
                                                    &st.depth_ring,
                                                    ts,
                                                    30_000,
                                                    side_s,
                                                );
                                                let phi = build_deep_exit_v3_features(
                                                    &st.hub.latest_z,
                                                    side_s,
                                                    u_hat,
                                                    p_dir,
                                                    p_opp,
                                                    upnl_bps,
                                                    st.peak_upnl_bps,
                                                    upnl_vel10,
                                                    age_ms as f64 / 1000.0,
                                                    vol_1m,
                                                    spread_bps,
                                                    log_bid5,
                                                    log_ask5,
                                                    same_depth_drop30s,
                                                    cross_ctx,
                                                );
                                                eval_crypto_deep_exit_v3(
                                                    exit_v3,
                                                    &phi,
                                                    vol_1m,
                                                    upnl_bps,
                                                    age_ms,
                                                    venue_state.current_equity_usd,
                                                    pos.position_value_usd,
                                                )
                                            } else {
                                                let fast_flow = 0.5 * st.hub.latest_z[3]
                                                    + 0.5 * st.hub.latest_z[7];
                                                eval_crypto_exit_decision(
                                                    vol_1m,
                                                    upnl_bps,
                                                    st.peak_upnl_bps,
                                                    age_ms,
                                                    side_s,
                                                    u_hat,
                                                    fast_flow,
                                                    cli.enable_breakeven_lock,
                                                    !cli.disable_fast_flow_maker_exit,
                                                )
                                            };
                                        st.last_exit_note = note;
                                        match decision {
                                            CryptoExitDecision::UrgentIoc(r) => {
                                                urgent_ioc_reason = Some(r);
                                            }
                                            CryptoExitDecision::MakerChase(r) => {
                                                start_maker_exit_reason = Some(r);
                                            }
                                            CryptoExitDecision::Hold => {}
                                        }
                                    }
                                    TrackKind::ZeroFee => {
                                        let cat_sl = (5.5 * vol_1m).clamp(55.0, 130.0);
                                        if upnl_bps <= -cat_sl {
                                            urgent_ioc_reason = Some(format!("ZeroFee黑天鹅熔断({upnl_bps:+.1}bp <= -{cat_sl:.1}bp)"));
                                        } else if let Some((pm, pu, m_th, u_th, mh_s)) = eval_bellman_exit(
                                            &st.hub,
                                            side_s,
                                            upnl_bps,
                                            st.peak_upnl_bps,
                                            age_ms as f64 / 1000.0,
                                        ) {
                                            st.last_exit_note = format!("Bellman pM={pm:.2}/{m_th:.2} pU={pu:.2}/{u_th:.2}");
                                            if age_ms >= mh_s.saturating_mul(1_000) {
                                                if pu >= u_th {
                                                    urgent_ioc_reason = Some(format!("BellmanV2崩盘紧急离场(pU={pu:.2}>={u_th:.2})"));
                                                } else if pm >= m_th {
                                                    start_maker_exit_reason = Some(format!("BellmanV2最优停时Maker止盈(pM={pm:.2}>={m_th:.2})"));
                                                }
                                            }
                                        }
                                        if urgent_ioc_reason.is_none()
                                            && start_maker_exit_reason.is_none()
                                            && age_ms >= MAX_HOLD_MS
                                        {
                                            start_maker_exit_reason = Some("ZeroFee达到20分钟最大持仓Maker平仓".into());
                                        }
                                    }
                                }
                            }

                            if let Some(reason) = urgent_ioc_reason {
                                if ts.saturating_sub(st.last_flatten_ms) >= 5_000
                                    && emergency_flatten_symbol(
                                        client,
                                        &mut venue_state,
                                        &st.spec,
                                        pos.signed_qty,
                                        &reason,
                                        &mut orders_cancelled,
                                        &mut emergency_flattens,
                                        &ui,
                                        &cli.audit_jsonl,
                                    )
                                    .await
                                {
                                    st.last_flatten_ms = ts;
                                    st.active_chase = None;
                                    st.last_open_upnl_usd = 0.0;
                                    st.pos_first_seen_ms = None;
                                    st.peak_upnl_bps = 0.0;
                                    st.upnl_ring.clear();
                                    st.last_trade_close_ms = ts;
                                    if is_t2_pos {
                                        st.pos_owner = None;
                                        st.track2_side_sign = 0.0;
                                        st.track2_best_px = 0.0;
                                        st.track2_trail_armed = false;
                                        st.track2_cooldown_until_ms = ts + 2 * 3_600_000;
                                        track2_state_dirty = true;
                                    } else {
                                        st.pos_owner = None;
                                        if crypto_meta_critic.is_none() && reason.contains("硬止损") {
                                            if let Some(until_ms) = sl_wave_guard.record_hard_sl(side_s, ts) {
                                                let dir_lbl = if side_s > 0.0 { "多头Buy" } else { "空头Sell" };
                                                push_audit(
                                                    &ui,
                                                    &cli.audit_jsonl,
                                                    json!({
                                                        "event": "SIDE_HARD_SL_WAVE_COOLDOWN",
                                                        "ts_ms": ts, "ts_iso": fmt_iso_ms(ts),
                                                        "symbol": sym,
                                                        "cooldown_until_iso": fmt_iso_ms(until_ms),
                                                        "summary": format!("5分钟内{}连续触发2笔硬止损（瀑布保护），暂停该方向开新仓3分钟", dir_lbl),
                                                    }),
                                                )
                                                .await;
                                            }
                                        }
                                    }
                                }
                                continue;
                            }

                            if ts.saturating_sub(st.last_flatten_ms) < 5_000 {
                                // Recently sent an IOC flatten for this symbol; wait for REST reconcile before new exit actions.
                                continue;
                            }

                            if let Some(reason) = start_maker_exit_reason {
                                if !matches!(&st.active_chase, Some(c) if c.reduce_only) {
                                    st.active_chase = Some(ActiveChase {
                                        side: close_side,
                                        reduce_only: true,
                                        started_ms: ts,
                                        last_requote_ms: 0,
                                        target_notional_usd: 0.0,
                                        critic_size_mult: 1.0,
                                        reason,
                                    });
                                }
                            }

                            // Drive active Reduce-Only Maker Chase at BBO (escalate to IOC after 15s unfilled!)
                            if let Some(ch) = st.active_chase.clone() {
                                if ch.reduce_only {
                                    if ts.saturating_sub(ch.started_ms) >= EXIT_CHASE_ESCALATE_MS
                                    {
                                        let esc_reason = format!(
                                            "{} (Maker追单15s未成交升级IOC)",
                                            ch.reason
                                        );
                                        if emergency_flatten_symbol(
                                            client,
                                            &mut venue_state,
                                            &st.spec,
                                            pos.signed_qty,
                                            &esc_reason,
                                            &mut orders_cancelled,
                                            &mut emergency_flattens,
                                            &ui,
                                            &cli.audit_jsonl,
                                        )
                                        .await
                                        {
                                            st.last_flatten_ms = ts;
                                            st.last_open_upnl_usd = 0.0;
                                            st.pos_first_seen_ms = None;
                                            st.peak_upnl_bps = 0.0;
                                            st.upnl_ring.clear();
                                            st.last_trade_close_ms = ts;
                                            if is_t2_pos {
                                                st.pos_owner = None;
                                                st.track2_side_sign = 0.0;
                                                st.track2_best_px = 0.0;
                                                st.track2_trail_armed = false;
                                                st.track2_cooldown_until_ms = ts + 2 * 3_600_000;
                                                track2_state_dirty = true;
                                            } else {
                                                st.pos_owner = None;
                                            }
                                        }
                                        st.active_chase = None;
                                        continue;
                                    }
                                    if let Some((bt, _, at, _)) = bbo {
                                        let target_px = if close_side == Side::Buy {
                                            bt as f64 * st.spec.tick_size
                                        } else {
                                            at as f64 * st.spec.tick_size
                                        };
                                        let existing = venue_state
                                            .open_orders
                                            .iter()
                                            .find(|o| o.symbol == sym && o.reduce_only)
                                            .cloned();
                                        let need_replace = match existing {
                                            None => true,
                                            Some(ref o) => {
                                                (o.price - target_px).abs() >= 0.5 * st.spec.tick_size
                                                    && ts.saturating_sub(ch.last_requote_ms)
                                                        >= MIN_REQUOTE_MS
                                            }
                                        };
                                        if need_replace {
                                            let had_existing = existing.is_some();
                                            let cancelled_cleanly = cancel_symbol_orders(
                                                client,
                                                &mut venue_state,
                                                &sym,
                                                &mut orders_cancelled,
                                            )
                                            .await;
                                            if had_existing && !cancelled_cleanly {
                                                // Prior reduce_only order disappeared (110001 = likely FILLED!).
                                                // Pause briefly for next REST reconcile instead of firing a redundant exit order.
                                                st.active_chase = None;
                                                st.last_flatten_ms = ts;
                                                continue;
                                            }
                                            let q = round_qty_down(
                                                pos.signed_qty.abs(),
                                                st.spec.qty_step,
                                            )
                                            .max(st.spec.min_order_qty);
                                            live_seq += 1;
                                            let cid = format!(
                                                "mlex-{}-{}",
                                                sym.to_ascii_lowercase(),
                                                live_seq
                                            );
                                            let req = LinearOrderRequest {
                                                symbol: sym.clone(),
                                                side: close_side,
                                                price: target_px,
                                                qty: q,
                                                price_str: format_decimal(
                                                    target_px,
                                                    st.spec.price_decimals,
                                                ),
                                                qty_str: format_decimal(q, st.spec.qty_decimals),
                                                reduce_only: true,
                                                client_order_id: cid.clone(),
                                                now_us: now_us(),
                                            };
                                            if let Ok(oid) = client
                                                .submit_governed_post_only_order(&venue_state, &req)
                                                .await
                                            {
                                                orders_submitted += 1;
                                                order_placed_ms.insert(oid.clone(), ts);
                                                venue_state.open_orders.push(ReconciledOpenOrder {
                                                    order_id: oid.clone(),
                                                    order_link_id: cid,
                                                    symbol: sym.clone(),
                                                    side: close_side,
                                                    price: target_px,
                                                    qty: q,
                                                    leaves_qty: q,
                                                    reduce_only: true,
                                                });
                                                if let Some(c_mut) = st.active_chase.as_mut() {
                                                    c_mut.last_requote_ms = ts;
                                                }
                                                push_audit(
                                                    &ui,
                                                    &cli.audit_jsonl,
                                                    json!({
                                                        "event": "EXIT_MAKER_PLACED",
                                                        "ts_ms": ts, "ts_iso": fmt_iso_ms(ts),
                                                        "symbol": sym, "side": format!("{close_side:?}"),
                                                        "price": target_px, "qty": q, "order_id": oid,
                                                        "reason": ch.reason,
                                                        "summary": format!("{} 平仓Maker挂单 {:?} {} @ {} ({})", sym, close_side, req.qty_str, req.price_str, ch.reason),
                                                    }),
                                                )
                                                .await;
                                            }
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                    }

                    // --- B. Flat Position: Reset trackers & manage Entry Maker Chase ---
                    if st.pos_first_seen_ms.is_some() {
                        if st.pos_owner == Some(PositionOwner::Track2TrendRetest) {
                            st.track2_cooldown_until_ms = ts + 2 * 3_600_000;
                            st.track2_side_sign = 0.0;
                            st.track2_best_px = 0.0;
                            st.track2_trail_armed = false;
                            track2_state_dirty = true;
                        }
                        st.pos_owner = None;
                        st.last_open_upnl_usd = 0.0;
                        st.pos_first_seen_ms = None;
                        st.peak_upnl_bps = 0.0;
                        st.upnl_ring.clear();
                        st.last_trade_close_ms = ts;
                        st.last_exit_note = "-".into();
                        if matches!(&st.active_chase, Some(c) if c.reduce_only) {
                            st.active_chase = None;
                            cancel_symbol_orders(
                                client,
                                &mut venue_state,
                                &sym,
                                &mut orders_cancelled,
                            )
                            .await;
                        }
                    }

                    // Manage resting Track 2 PostOnly Retest limit order lifecycle (independent of Track 1's 5s chase!)
                    if let Some(mut pend) = st.track2_pending.clone() {
                        let still_open = venue_state
                            .open_orders
                            .iter()
                            .any(|o| o.order_id == pend.order_id);
                        if !still_open {
                            // Disappeared from open_orders while flat (either just filled before next reconcile, or PostOnly rejected).
                            // Keep track2_pending armed for 8s (>=2 reconcile cycles) so fill attribution never misses Track 2!
                            let miss_since = *pend.missing_since_ms.get_or_insert(ts);
                            if ts.saturating_sub(miss_since) >= 8_000 {
                                st.track2_pending = None;
                            } else {
                                st.track2_pending = Some(pend);
                            }
                        } else if !can_open_new || ts >= pend.expires_ms {
                            if client.cancel_single_order(&sym, &pend.order_id).await.is_ok() {
                                orders_cancelled += 1;
                                venue_state
                                    .open_orders
                                    .retain(|o| o.order_id != pend.order_id);
                                push_audit(
                                    &ui,
                                    &cli.audit_jsonl,
                                    json!({
                                        "event": "TRACK2_RETEST_EXPIRED",
                                        "ts_ms": ts, "ts_iso": fmt_iso_ms(ts),
                                        "symbol": sym,
                                        "order_id": pend.order_id,
                                        "summary": format!("Track2回踩挂单超时/暂停撤单 {} @ {:.5}", sym, pend.limit_px),
                                    }),
                                )
                                .await;
                            }
                            st.track2_pending = None;
                        } else {
                            pend.missing_since_ms = None;
                            st.track2_pending = Some(pend);
                        }
                    }

                    // Expire Track 1 entry chase after 5s
                    if let Some(ch) = st.active_chase.clone() {
                        if !ch.reduce_only
                            && (!can_open_new || ts.saturating_sub(ch.started_ms) >= ENTRY_CHASE_WINDOW_MS)
                        {
                            let had_open = venue_state
                                .open_orders
                                .iter()
                                .any(|o| o.symbol == sym && !o.reduce_only && !is_track2_entry_order(o));
                            let cancelled_cleanly = cancel_symbol_orders(
                                client,
                                &mut venue_state,
                                &sym,
                                &mut orders_cancelled,
                            )
                            .await;
                            if had_open && !cancelled_cleanly {
                                // Order disappeared on exchange (110001 = likely FILLED right at timeout!).
                                // Block new entries for 8s until REST reconcile confirms position so we NEVER double-fill!
                                st.entry_requote_blocked_until_ms = ts + 8_000;
                            }
                            st.active_chase = None;
                        }
                    }

                    // Trigger new Track 1 entry when warmed up, flat, no Track 2 order on this symbol, signal gate open, and within caps
                    let has_t2_order = st.track2_pending.is_some()
                        || venue_state
                            .open_orders
                            .iter()
                            .any(|o| o.symbol == sym && is_track2_entry_order(o));
                    let t1_active_positions = venue_state
                        .positions
                        .keys()
                        .filter(|s| !t2_owned_syms.contains(*s))
                        .count();
                    let t1_active_entries = venue_state
                        .open_orders
                        .iter()
                        .filter(|o| !o.reduce_only && !is_track2_entry_order(o))
                        .count();
                    let cooldown_ok = ts.saturating_sub(st.last_trade_close_ms) >= 30_000
                        && ts >= st.entry_requote_blocked_until_ms;
                    let max_sp = match st.track {
                        TrackKind::Crypto => cli.max_entry_spread_bps,
                        TrackKind::ZeroFee => cli.max_entry_spread_bps * 2.0,
                    };
                    let spread_ok = tick_aware_spread_ok(spread_bps, mid, st.spec.tick_size, max_sp);
                    let vol_ok = st.track != TrackKind::Crypto
                        || cli.max_entry_vol_1m_bps <= 0.0
                        || vol_1m <= cli.max_entry_vol_1m_bps;
                    let side = if u_hat >= 0.0 { Side::Buy } else { Side::Sell };
                    let same_side_ok = cli.max_same_side == 0
                        || count_track1_same_side_active(&venue_state, &t2_owned_syms, side)
                            < cli.max_same_side;
                    let sl_wave_ok =
                        crypto_meta_critic.is_some() || sl_wave_guard.allows_side(side, ts);
                    let btc_ret_5m = rolling_return_bps(&btc_price_ring, ts, 300_000);
                    let btc_ret_15m = rolling_return_bps(&btc_price_ring, ts, 900_000);
                    let btc_ok = st.track != TrackKind::Crypto
                        || btc_allows_entry_side(
                            btc_ret_5m,
                            btc_ret_15m,
                            side,
                            cli.btc_guard_5m_bps,
                            cli.btc_guard_15m_bps,
                        );
                    let sym_throttle = SymbolRiskThrottle::from_daily_pnl(
                        st.daily_realized_pnl_usd,
                        cli.symbol_daily_shrink_usd,
                        cli.symbol_daily_halt_usd,
                    );
                    if can_open_new
                        && !has_t2_order
                        && st.hub.grid_secs_elapsed >= cli.warmup_secs
                        && gate_open
                        && spread_ok
                        && vol_ok
                        && same_side_ok
                        && sl_wave_ok
                        && btc_ok
                        && sym_throttle != SymbolRiskThrottle::Halted
                        && cooldown_ok
                        && st.active_chase.is_none()
                        && (t1_active_positions + t1_active_entries)
                            < cli.max_concurrent.max(1)
                    {
                        let entry_reason = if st.track == TrackKind::Crypto
                            && crypto_meta_critic.is_some()
                        {
                            format!(
                                "DL_Critic入场 u={:+.2} pred={:+.1}bp cr={:+.1}bp w={:.2}x vol={:.1}bp sp={:.2}bp",
                                u_hat, scaled_bps, critic_pred_bps, critic_size_mult, vol_1m, spread_bps
                            )
                        } else {
                            format!(
                                "{:?}入场 u={:+.2} pred={:+.1}bps vol={:.1}bp sp={:.2}bp",
                                st.track, u_hat, scaled_bps, vol_1m, spread_bps
                            )
                        };
                        st.active_chase = Some(ActiveChase {
                            side,
                            reduce_only: false,
                            started_ms: ts,
                            last_requote_ms: 0,
                            target_notional_usd: 0.0,
                            critic_size_mult,
                            reason: entry_reason,
                        });
                    }

                    // Drive active Entry Post-Only Maker Chase at BBO
                    if let Some(ch) = st.active_chase.clone() {
                        if !ch.reduce_only && can_open_new {
                            if let Some((bt, _, at, _)) = bbo {
                                let target_px = if ch.side == Side::Buy {
                                    bt as f64 * st.spec.tick_size
                                } else {
                                    at as f64 * st.spec.tick_size
                                };
                                let existing = venue_state
                                    .open_orders
                                    .iter()
                                    .find(|o| o.symbol == sym && !o.reduce_only)
                                    .cloned();
                                if ch.last_requote_ms > 0 && existing.is_none() {
                                    // We already placed an entry order in this chase and it disappeared from open_orders
                                    // without us cancelling it (either filled in a split reconcile snapshot or PostOnly-cancelled).
                                    // Terminate chase and wait >=2 reconcile cycles so we can NEVER double-fill!
                                    st.active_chase = None;
                                    st.entry_requote_blocked_until_ms = ts + 8_000;
                                    continue;
                                }
                                let need_replace = match existing {
                                    None => true,
                                    Some(ref o) => {
                                        (o.price - target_px).abs() >= 0.5 * st.spec.tick_size
                                            && ts.saturating_sub(ch.last_requote_ms)
                                                >= MIN_REQUOTE_MS
                                    }
                                };
                                if need_replace && target_px > 0.0 {
                                    let had_existing = existing.is_some();
                                    let cancelled_cleanly = cancel_symbol_orders(
                                        client,
                                        &mut venue_state,
                                        &sym,
                                        &mut orders_cancelled,
                                    )
                                    .await;
                                    if had_existing && !cancelled_cleanly {
                                        // Prior entry order returned 110001 (already filled!) or cancel failed.
                                        // Block new entries for 8s (>=2 REST reconcile cycles) so we NEVER double-fill!
                                        st.active_chase = None;
                                        st.entry_requote_blocked_until_ms = ts + 8_000;
                                        continue;
                                    }
                                    // Volatility-targeted inverse-vol sizing + pending-entry gross, expiring-hedge net, and margin caps
                                    let eq_now = venue_state.current_equity_usd.max(50.0);
                                    let dyn_total_cap = client
                                        .contract()
                                        .max_total_exposure_usd
                                        .min(eq_now * (client.contract().max_leverage as f64 - 0.2).max(1.0));
                                    let total_with_entries = venue_state.total_exposure_with_entries_usd();
                                    let gross_room = (dyn_total_cap - total_with_entries).max(0.0);
                                    let max_net_usd = (eq_now * cli.max_net_exposure_ratio).min(dyn_total_cap);
                                    let net_room = compute_effective_entry_net_room_usd(
                                        &venue_state,
                                        &expiring_or_exiting_syms,
                                        ch.side,
                                        max_net_usd,
                                    );
                                    let margin_room = compute_margin_room_usd(
                                        venue_state.available_balance_usd,
                                        eq_now,
                                        client.contract().max_leverage,
                                        same_tick_reserved_entry_usd,
                                    );
                                    let sym_throttle = SymbolRiskThrottle::from_daily_pnl(
                                        st.daily_realized_pnl_usd,
                                        cli.symbol_daily_shrink_usd,
                                        cli.symbol_daily_halt_usd,
                                    );
                                    let target_clip = if st.track == TrackKind::Crypto
                                        && crypto_meta_critic.is_some()
                                    {
                                        compute_critic_sized_clip_usd(
                                            vol_1m,
                                            ch.critic_size_mult,
                                            eq_now,
                                            cli.order_clip_usd,
                                            cli.risk_per_trade_pct,
                                            cli.min_clip_usd,
                                            cli.max_clip_usd,
                                            cli.max_clip_equity_ratio,
                                            venue_state.clip_scale(),
                                            sym_throttle,
                                        )
                                    } else {
                                        compute_inverse_vol_clip_usd(
                                            st.track,
                                            vol_1m,
                                            u_hat,
                                            eq_now,
                                            cli.order_clip_usd,
                                            cli.risk_per_trade_pct,
                                            cli.min_clip_usd,
                                            cli.max_clip_usd,
                                            cli.max_clip_equity_ratio,
                                            venue_state.clip_scale(),
                                            sym_throttle,
                                        )
                                    };
                                    let clip_usd = target_clip
                                        .min(client.contract().max_order_notional_usd - 0.5)
                                        .min(gross_room)
                                        .min(net_room)
                                        .min(margin_room)
                                        .max(0.0);
                                    // Refuse tiny residual dust entries (e.g. $37 when net_room/margin is nearly full)
                                    // that waste a concurrency slot; require >= 60% of min_clip_usd!
                                    let min_effective_clip = (cli.min_clip_usd * 0.6)
                                        .max(st.spec.min_notional_usd + 0.5);
                                    let q = if clip_usd >= min_effective_clip {
                                        round_qty_down(clip_usd / target_px, st.spec.qty_step)
                                            .max(st.spec.min_order_qty)
                                    } else {
                                        st.active_chase = None;
                                        st.entry_requote_blocked_until_ms = ts + 5_000;
                                        0.0
                                    };
                                    if q > 0.0
                                        && q * target_px <= client.contract().max_order_notional_usd
                                        && total_with_entries + q * target_px <= dyn_total_cap + 1e-6
                                    {
                                        live_seq += 1;
                                        let cid = format!(
                                            "mlen-{}-{}",
                                            sym.to_ascii_lowercase(),
                                            live_seq
                                        );
                                        let req = LinearOrderRequest {
                                            symbol: sym.clone(),
                                            side: ch.side,
                                            price: target_px,
                                            qty: q,
                                            price_str: format_decimal(
                                                target_px,
                                                st.spec.price_decimals,
                                            ),
                                            qty_str: format_decimal(q, st.spec.qty_decimals),
                                            reduce_only: false,
                                            client_order_id: cid.clone(),
                                            now_us: now_us(),
                                        };
                                        match client
                                            .submit_governed_post_only_order(&venue_state, &req)
                                            .await
                                        {
                                            Ok(oid) => {
                                                orders_submitted += 1;
                                                same_tick_reserved_entry_usd += q * target_px;
                                                order_placed_ms.insert(oid.clone(), ts);
                                                venue_state.open_orders.push(ReconciledOpenOrder {
                                                    order_id: oid.clone(),
                                                    order_link_id: cid,
                                                    symbol: sym.clone(),
                                                    side: ch.side,
                                                    price: target_px,
                                                    qty: q,
                                                    leaves_qty: q,
                                                    reduce_only: false,
                                                });
                                                if let Some(c_mut) = st.active_chase.as_mut() {
                                                    c_mut.last_requote_ms = ts;
                                                    c_mut.target_notional_usd = q * target_px;
                                                }
                                                push_audit(
                                                    &ui,
                                                    &cli.audit_jsonl,
                                                    json!({
                                                        "event": "ORDER_PLACED",
                                                        "ts_ms": ts, "ts_iso": fmt_iso_ms(ts),
                                                        "symbol": sym, "side": format!("{:?}", ch.side),
                                                        "price": target_px, "qty": q,
                                                        "notional_usd": q * target_px, "order_id": oid,
                                                        "reason": ch.reason,
                                                        "summary": format!("{} 开仓Maker挂单 {:?} {} @ {} (${:.2}) | {}", sym, ch.side, req.qty_str, req.price_str, q * target_px, ch.reason),
                                                    }),
                                                )
                                                .await;
                                            }
                                            Err(e) => {
                                                push_audit(
                                                    &ui,
                                                    &cli.audit_jsonl,
                                                    json!({
                                                        "event": "ORDER_REJECTED",
                                                        "ts_ms": ts, "ts_iso": fmt_iso_ms(ts),
                                                        "symbol": sym, "reason": e,
                                                        "summary": format!("{} 挂单被风控门/交易所拒绝: {}", sym, e),
                                                    }),
                                                )
                                                .await;
                                                st.active_chase = None;
                                                st.entry_requote_blocked_until_ms = ts + 15_000;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // --- C. Track 2 Hourly Breakout Scanner & Passive PostOnly Retest Placer (Non-Blocking!) ---
                if cli.enable_track2_trend {
                    let cur_utc_hour = ts / 3_600_000;
                    let sec_of_hour = (ts % 3_600_000) / 1_000;
                    let due_initial = !track2_initial_scan_sent && started.elapsed() >= Duration::from_secs(20);
                    let due_hourly = track2_initial_scan_sent
                        && cur_utc_hour > track2_last_scan_hour
                        && sec_of_hour >= 10;
                    if !track2_scan_inflight && (due_initial || due_hourly) {
                        track2_initial_scan_sent = true;
                        track2_last_scan_hour = cur_utc_hour;
                        track2_scan_inflight = true;
                        let scan_syms: Vec<String> = states
                            .iter()
                            .filter(|(_, s)| s.track == TrackKind::Crypto)
                            .map(|(k, _)| k.clone())
                            .collect();
                        spawn_track2_hourly_scan(
                            http.clone(),
                            base_url.clone(),
                            scan_syms,
                            cli.track2_ch_hours,
                            cli.track2_vol_mult,
                            t2_scan_tx.clone(),
                        );
                    }

                    while let Ok(scan) = t2_scan_rx.try_recv() {
                        track2_scan_inflight = false;
                        track2_btc_regime = scan.btc_dir;
                        let regime_lbl = match scan.btc_dir {
                            1 => "多头BULL",
                            -1 => "空头BEAR",
                            _ => "中性NEUTRAL",
                        };
                        push_audit(
                            &ui,
                            &cli.audit_jsonl,
                            json!({
                                "event": "TRACK2_HOURLY_SCAN",
                                "ts_ms": ts, "ts_iso": fmt_iso_ms(ts),
                                "symbol": "SYSTEM",
                                "btc_regime": scan.btc_dir,
                                "scanned": scan.scanned_syms,
                                "candidates": scan.candidates.len(),
                                "summary": format!(
                                    "Track2顺势整点扫描完成 | BTC 4h EMA(12/36)={} | 扫描{}币 | 命中{}个24h放量突破候选",
                                    regime_lbl, scan.scanned_syms, scan.candidates.len()
                                ),
                            }),
                        )
                        .await;

                        if can_open_new && scan.btc_dir != 0 {
                            let mut t2_slots = states
                                .values()
                                .filter(|s| {
                                    s.pos_owner == Some(PositionOwner::Track2TrendRetest)
                                        || s.track2_pending.is_some()
                                })
                                .count();
                            let eq_now = venue_state.current_equity_usd.max(50.0);
                            let dyn_total_cap = client
                                .contract()
                                .max_total_exposure_usd
                                .min(eq_now * (client.contract().max_leverage as f64 - 0.2).max(1.0));
                            let max_net_usd = (eq_now * cli.max_net_exposure_ratio).min(dyn_total_cap);

                            for (sym, side, raw_px, vr) in scan.candidates {
                                if t2_slots >= cli.track2_max_concurrent.max(1) {
                                    break;
                                }
                                if venue_state.positions.contains_key(&sym) {
                                    continue;
                                }
                                let Some(st) = states.get_mut(&sym) else {
                                    continue;
                                };
                                if st.active_chase.is_some()
                                    || st.track2_pending.is_some()
                                    || ts < st.track2_cooldown_until_ms
                                    || ts < st.entry_requote_blocked_until_ms
                                {
                                    continue;
                                }
                                let sym_throttle = SymbolRiskThrottle::from_daily_pnl(
                                    st.daily_realized_pnl_usd,
                                    cli.symbol_daily_shrink_usd,
                                    cli.symbol_daily_halt_usd,
                                );
                                if sym_throttle == SymbolRiskThrottle::Halted {
                                    continue;
                                }
                                let Some((bt, _, at, _)) = st.hub.best_bbo_ticks() else {
                                    continue;
                                };
                                let bid_px = bt as f64 * st.spec.tick_size;
                                let ask_px = at as f64 * st.spec.tick_size;
                                let Some(lim_px) = compute_track2_passive_limit_px(
                                    side,
                                    raw_px,
                                    bid_px,
                                    ask_px,
                                    st.spec.tick_size,
                                ) else {
                                    continue;
                                };

                                let total_with_entries = venue_state.total_exposure_with_entries_usd();
                                let gross_room = (dyn_total_cap - total_with_entries).max(0.0);
                                let net_room = compute_effective_entry_net_room_usd(
                                    &venue_state,
                                    &expiring_or_exiting_syms,
                                    side,
                                    max_net_usd,
                                );
                                let margin_room = compute_margin_room_usd(
                                    venue_state.available_balance_usd,
                                    eq_now,
                                    client.contract().max_leverage,
                                    same_tick_reserved_entry_usd,
                                );
                                let target_clip = (eq_now * cli.track2_clip_equity_ratio)
                                    .clamp(cli.track2_min_clip_usd, cli.track2_max_clip_usd)
                                    * venue_state.clip_scale()
                                    * sym_throttle.scale();
                                let clip_usd = target_clip
                                    .min(client.contract().max_order_notional_usd - 0.5)
                                    .min(gross_room)
                                    .min(net_room)
                                    .min(margin_room)
                                    .max(0.0);
                                let min_eff = (cli.track2_min_clip_usd * 0.7)
                                    .max(st.spec.min_notional_usd + 0.5);
                                if clip_usd < min_eff {
                                    continue;
                                }
                                let q = round_qty_down(clip_usd / lim_px, st.spec.qty_step)
                                    .max(st.spec.min_order_qty);
                                if q <= 0.0
                                    || q * lim_px > client.contract().max_order_notional_usd
                                    || total_with_entries + q * lim_px > dyn_total_cap + 1e-6
                                {
                                    continue;
                                }

                                live_seq += 1;
                                let cid = format!("t2en-{}-{}", sym.to_ascii_lowercase(), live_seq);
                                let req = LinearOrderRequest {
                                    symbol: sym.clone(),
                                    side,
                                    price: lim_px,
                                    qty: q,
                                    price_str: format_decimal(lim_px, st.spec.price_decimals),
                                    qty_str: format_decimal(q, st.spec.qty_decimals),
                                    reduce_only: false,
                                    client_order_id: cid.clone(),
                                    now_us: now_us(),
                                };
                                match client
                                    .submit_governed_post_only_order(&venue_state, &req)
                                    .await
                                {
                                    Ok(oid) => {
                                        let notional = q * lim_px;
                                        orders_submitted += 1;
                                        t2_slots += 1;
                                        same_tick_reserved_entry_usd += notional;
                                        order_placed_ms.insert(oid.clone(), ts);
                                        venue_state.open_orders.push(ReconciledOpenOrder {
                                            order_id: oid.clone(),
                                            order_link_id: cid,
                                            symbol: sym.clone(),
                                            side,
                                            price: lim_px,
                                            qty: q,
                                            leaves_qty: q,
                                            reduce_only: false,
                                        });
                                        let exp_ms = ts
                                            + cli.track2_retest_wait_hours.saturating_mul(3_600_000);
                                        st.track2_pending = Some(Track2PendingRetest {
                                            side,
                                            limit_px: lim_px,
                                            order_id: oid.clone(),
                                            expires_ms: exp_ms,
                                            missing_since_ms: None,
                                            target_notional_usd: notional,
                                        });
                                        push_audit(
                                            &ui,
                                            &cli.audit_jsonl,
                                            json!({
                                                "event": "TRACK2_RETEST_PLACED",
                                                "ts_ms": ts, "ts_iso": fmt_iso_ms(ts),
                                                "symbol": sym, "side": format!("{side:?}"),
                                                "price": lim_px, "qty": q, "notional_usd": notional,
                                                "vol_ratio": vr, "order_id": oid,
                                                "expires_iso": fmt_iso_ms(exp_ms),
                                                "summary": format!(
                                                    "Track2顺势24h突破挂回踩单 {:?} {} {} @ {} (${:.2} | 放量{:.1}x | 有效{}h)",
                                                    side, sym, req.qty_str, req.price_str, notional, vr, cli.track2_retest_wait_hours
                                                ),
                                            }),
                                        )
                                        .await;
                                    }
                                    Err(e) => {
                                        push_audit(
                                            &ui,
                                            &cli.audit_jsonl,
                                            json!({
                                                "event": "TRACK2_RETEST_REJECTED",
                                                "ts_ms": ts, "ts_iso": fmt_iso_ms(ts),
                                                "symbol": sym, "reason": e,
                                                "summary": format!("Track2回踩挂单被风控门/交易所拒绝 {}: {}", sym, e),
                                            }),
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                    }

                    if track2_state_dirty && ts.saturating_sub(track2_last_persist_ms) >= 5_000 {
                        save_track2_positions(&cli.track2_state_file, &states);
                        track2_state_dirty = false;
                        track2_last_persist_ms = ts;
                    }
                }
            }

            // 4b. Build Fresh UI Snapshot
            let min_grid = states
                .values()
                .map(|s| s.hub.grid_secs_elapsed)
                .min()
                .unwrap_or(0);
            let warmup_rem = cli.warmup_secs.saturating_sub(min_grid);

            let pos_rows: Vec<UiPositionRow> = venue_state
                .positions
                .values()
                .map(|p| {
                    let st = states.get(&p.symbol);
                    let trk = st
                        .map(|s| match s.pos_owner {
                            Some(PositionOwner::Track2TrendRetest) => "Track2_Trend".to_string(),
                            _ => format!("Track1_{:?}", s.track),
                        })
                        .unwrap_or_else(|| "External".into());
                    let hold_s = st
                        .and_then(|s| s.pos_first_seen_ms)
                        .map(|t0| ts.saturating_sub(t0) / 1000)
                        .unwrap_or(0);
                    let upnl_bps = if p.avg_entry_price > 0.0 && p.mark_price > 0.0 {
                        p.signed_qty.signum() * (p.mark_price / p.avg_entry_price - 1.0) * 10_000.0
                    } else {
                        0.0
                    };
                    UiPositionRow {
                        symbol: p.symbol.clone(),
                        track: trk,
                        signed_qty: p.signed_qty,
                        notional_usd: p.position_value_usd,
                        avg_entry_price: p.avg_entry_price,
                        mark_price: p.mark_price,
                        unrealized_pnl_usd: p.unrealized_pnl_usd,
                        upnl_bps,
                        hold_secs: hold_s,
                        exit_guard: st.map(|s| s.last_exit_note.clone()).unwrap_or_else(|| "EXTERNAL".into()),
                    }
                })
                .collect();

            let ord_rows: Vec<UiOrderRow> = venue_state
                .open_orders
                .iter()
                .map(|o| UiOrderRow {
                    symbol: o.symbol.clone(),
                    side: format!("{:?}", o.side),
                    reduce_only: o.reduce_only,
                    price: o.price,
                    leaves_qty: o.leaves_qty,
                    age_secs: order_placed_ms
                        .get(&o.order_id)
                        .map(|t0| ts.saturating_sub(*t0) / 1000)
                        .unwrap_or(0),
                    order_id: o.order_id.clone(),
                })
                .collect();

            let eq_snap = venue_state.current_equity_usd.max(50.0);
            let net_exp_snap = compute_net_signed_exposure_usd(&venue_state);
            let max_net_snap = (eq_snap * cli.max_net_exposure_ratio).min(
                live_client
                    .as_ref()
                    .map(|c| c.contract().max_total_exposure_usd)
                    .unwrap_or(900.0),
            );
            let sym_rows: Vec<UiSymbolRow> = states
                .values()
                .map(|s| {
                    let (_, _, p_l, p_s) = s.hub.latest_tcn_out;
                    let vol_1m = s.hub.mean_1m_vol_bps();
                    let sp_bps = calc_spread_bps(s.hub.best_bbo_ticks(), s.spec.tick_size);
                    let (_, bid5_u, ask5_u) = s.hub.top5_book_depth_usd();
                    let lbid5 = (1.0 + bid5_u.max(0.0)).ln();
                    let lask5 = (1.0 + ask5_u.max(0.0)).ln();
                    let (u_hat, gate_open, pred_bps, cr_mult) = if s.track == TrackKind::Crypto {
                        if let Some(ref critic) = crypto_meta_critic {
                            let (u, g, sb, _cp, wm) = eval_crypto_meta_critic_entry(
                                &s.hub,
                                sp_bps,
                                lbid5,
                                lask5,
                                cross_ctx,
                                critic,
                            );
                            (u, g, sb, if wm > 0.0 { wm } else { 1.0 })
                        } else {
                            let (u, g, sb) = check_entry_signal(&s.hub);
                            (u, g, sb, 1.0)
                        }
                    } else {
                        let (u, g, sb) = check_entry_signal(&s.hub);
                        (u, g, sb, 1.0)
                    };
                    let throttle = SymbolRiskThrottle::from_daily_pnl(
                        s.daily_realized_pnl_usd,
                        cli.symbol_daily_shrink_usd,
                        cli.symbol_daily_halt_usd,
                    );
                    let dyn_clip = if s.track == TrackKind::Crypto && crypto_meta_critic.is_some() {
                        compute_critic_sized_clip_usd(
                            vol_1m,
                            cr_mult,
                            eq_snap,
                            cli.order_clip_usd,
                            cli.risk_per_trade_pct,
                            cli.min_clip_usd,
                            cli.max_clip_usd,
                            cli.max_clip_equity_ratio,
                            venue_state.clip_scale(),
                            throttle,
                        )
                    } else {
                        compute_inverse_vol_clip_usd(
                            s.track,
                            vol_1m,
                            u_hat,
                            eq_snap,
                            cli.order_clip_usd,
                            cli.risk_per_trade_pct,
                            cli.min_clip_usd,
                            cli.max_clip_usd,
                            cli.max_clip_equity_ratio,
                            venue_state.clip_scale(),
                            throttle,
                        )
                    };
                    UiSymbolRow {
                        symbol: s.spec.symbol.clone(),
                        track: format!("{:?}", s.track),
                        mid: s.hub.mid_price().unwrap_or(0.0),
                        spread_bps: sp_bps,
                        vol_1m_bps: vol_1m,
                        dynamic_clip_usd: dyn_clip,
                        daily_pnl_usd: s.daily_realized_pnl_usd,
                        risk_state: throttle.label().to_string(),
                        u_hat,
                        p_long: p_l,
                        p_short: p_s,
                        pred_bps,
                        gate_open,
                        grid_secs: s.hub.grid_secs_elapsed,
                        ob_updates: s.ob_updates,
                        trades: s.trades,
                    }
                })
                .collect();

            let snap = UiSnapshot {
                updated_iso: fmt_iso_ms(ts),
                mode: cli.mode.clone(),
                contract_sha256: contract_sha_verified.clone(),
                paused,
                pause_reason: pause_reason.clone(),
                hard_kill_latched: venue_state.hard_kill_latched,
                warmup_secs: cli.warmup_secs,
                warmup_remaining_secs: warmup_rem,
                anchor_equity_usd: venue_state
                    .anchor_equity_usd
                    .unwrap_or(venue_state.current_equity_usd),
                current_equity_usd: venue_state.current_equity_usd,
                available_balance_usd: venue_state.available_balance_usd,
                session_pnl_usd: venue_state.session_pnl_usd,
                max_drawdown_usd: venue_state.max_drawdown_usd,
                tier1_loss_usd: live_client
                    .as_ref()
                    .map(|c| venue_state.effective_tier_losses(c.contract()).0)
                    .unwrap_or(10.0),
                tier2_loss_usd: live_client
                    .as_ref()
                    .map(|c| venue_state.effective_tier_losses(c.contract()).1)
                    .unwrap_or(20.0),
                hard_kill_loss_usd: live_client
                    .as_ref()
                    .map(|c| venue_state.effective_tier_losses(c.contract()).2)
                    .unwrap_or(30.0),
                max_leverage: live_client
                    .as_ref()
                    .map(|c| c.contract().max_leverage)
                    .unwrap_or(5),
                risk_tier: format!("{:?}", venue_state.tier),
                total_exposure_usd: venue_state.total_exposure_usd(),
                net_exposure_usd: net_exp_snap,
                max_net_exposure_usd: max_net_snap,
                max_order_usd: live_client
                    .as_ref()
                    .map(|c| c.contract().max_order_notional_usd)
                    .unwrap_or(16.0),
                max_symbol_exposure_usd: live_client
                    .as_ref()
                    .map(|c| c.contract().max_symbol_exposure_usd)
                    .unwrap_or(24.0),
                max_total_exposure_usd: live_client
                    .as_ref()
                    .map(|c| c.contract().max_total_exposure_usd)
                    .unwrap_or(60.0),
                orders_submitted,
                orders_cancelled,
                real_fills_logged,
                emergency_flattens,
                ws_msgs: ws_msgs.load(Ordering::Relaxed),
                ws_reconnects: ws_reconnects.load(Ordering::Relaxed),
                ws_age_secs: ts.saturating_sub(ws_last_msg_ms.load(Ordering::Relaxed)) / 1000,
                reconcile_error_streak,
                track2_enabled: cli.enable_track2_trend,
                track2_btc_regime,
                track2_active_slots: states
                    .values()
                    .filter(|s| {
                        s.pos_owner == Some(PositionOwner::Track2TrendRetest)
                            || s.track2_pending.is_some()
                    })
                    .count(),
                deep_exit_enabled: crypto_deep_exit.is_some(),
                meta_critic_enabled: crypto_meta_critic.is_some(),
                positions: pos_rows,
                open_orders: ord_rows,
                symbols: sym_rows,
            };
            *ui.snapshot.write().await = snap.clone();

            // 4c. 30-Second Structured Heartbeat Audit Log & Latest JSON Snapshot
            if last_hb.elapsed() >= Duration::from_secs(30) {
                last_hb = Instant::now();
                let hb = json!({
                    "event": "RISK_INVENTORY_HEARTBEAT",
                    "ts_ms": ts,
                    "ts_iso": fmt_iso_ms(ts),
                    "symbol": "SYSTEM",
                    "equity_usd": snap.current_equity_usd,
                    "session_pnl_usd": snap.session_pnl_usd,
                    "max_drawdown_usd": snap.max_drawdown_usd,
                    "risk_tier": snap.risk_tier,
                    "paused": snap.paused,
                    "total_exposure_usd": snap.total_exposure_usd,
                    "open_positions": snap.positions.len(),
                    "open_orders": snap.open_orders.len(),
                    "orders_submitted": orders_submitted,
                    "real_fills_logged": real_fills_logged,
                    "warmup_remaining_secs": warmup_rem,
                });
                push_audit(&ui, &cli.audit_jsonl, hb).await;
                let _ = std::fs::write(&cli.out, serde_json::to_string_pretty(&snap).unwrap_or_default());
            }
        }
    }

    stop.store(true, Ordering::SeqCst);
    if let Some(client) = &live_client {
        let _ = client.cancel_all_linear_orders().await;
        let _ = client.reconcile_state(&mut venue_state, now_ms()).await;
    }
    let snap = ui.snapshot.read().await.clone();
    let _ = std::fs::write(&cli.out, serde_json::to_string_pretty(&snap)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverse_vol_sizing_scales_down_high_vol_and_respects_throttles() {
        let low_vol = compute_inverse_vol_clip_usd(
            TrackKind::Crypto,
            6.5,
            0.8,
            200.0,
            100.0,
            0.004,
            35.0,
            160.0,
            0.80,
            1.0,
            SymbolRiskThrottle::Normal,
        );
        let high_vol = compute_inverse_vol_clip_usd(
            TrackKind::Crypto,
            22.0,
            0.8,
            200.0,
            100.0,
            0.004,
            35.0,
            160.0,
            0.80,
            1.0,
            SymbolRiskThrottle::Normal,
        );
        assert!(
            low_vol > high_vol * 1.15,
            "Low-vol blue-chip ({low_vol:.1}) should size meaningfully larger than high-vol alt ({high_vol:.1})"
        );
        assert!(low_vol <= 160.0 && high_vol >= 35.0);

        // 10x hedged option-B profile unlocks low-vol blue-chip clip up to $420 while scaling down high-vol alts
        let b_low_vol = compute_inverse_vol_clip_usd(
            TrackKind::Crypto,
            7.5,
            0.8,
            205.0,
            100.0,
            0.0085,
            80.0,
            420.0,
            2.20,
            1.0,
            SymbolRiskThrottle::Normal,
        );
        let b_high_vol = compute_inverse_vol_clip_usd(
            TrackKind::Crypto,
            25.0,
            0.8,
            205.0,
            100.0,
            0.0085,
            80.0,
            420.0,
            2.20,
            1.0,
            SymbolRiskThrottle::Normal,
        );
        assert!(
            b_low_vol >= 350.0 && b_low_vol <= 420.0,
            "Option-B low-vol clip should reach [$350, $420], got {b_low_vol:.1}"
        );
        assert!(
            b_high_vol < b_low_vol * 0.75 && b_high_vol >= 200.0,
            "Option-B high-vol clip should scale down vs low-vol, got {b_high_vol:.1}"
        );

        let half = compute_inverse_vol_clip_usd(
            TrackKind::Crypto,
            10.0,
            0.8,
            200.0,
            100.0,
            0.004,
            35.0,
            160.0,
            0.80,
            1.0,
            SymbolRiskThrottle::HalfThrottle,
        );
        let normal = compute_inverse_vol_clip_usd(
            TrackKind::Crypto,
            10.0,
            0.8,
            200.0,
            100.0,
            0.004,
            35.0,
            160.0,
            0.80,
            1.0,
            SymbolRiskThrottle::Normal,
        );
        assert!((half - normal * 0.5).abs() < 1e-6);

        let halted = compute_inverse_vol_clip_usd(
            TrackKind::Crypto,
            10.0,
            0.8,
            200.0,
            100.0,
            0.004,
            35.0,
            160.0,
            0.80,
            1.0,
            SymbolRiskThrottle::Halted,
        );
        assert_eq!(halted, 0.0);
    }

    #[test]
    fn net_directional_cap_blocks_same_side_stacking_but_allows_opposite_hedge() {
        let max_net = 360.0;
        // Already +$340 net long
        let same_side_room = net_directional_room_usd(340.0, Side::Buy, max_net);
        let hedge_side_room = net_directional_room_usd(340.0, Side::Sell, max_net);
        assert!((same_side_room - 20.0).abs() < 1e-9);
        assert!((hedge_side_room - 700.0).abs() < 1e-9);

        // Fully saturated long -> zero room for more longs, full room for shorts
        assert_eq!(net_directional_room_usd(380.0, Side::Buy, max_net), 0.0);
        assert!(net_directional_room_usd(380.0, Side::Sell, max_net) >= 360.0);
    }

    #[test]
    fn symbol_daily_loss_throttle_tiers() {
        assert_eq!(
            SymbolRiskThrottle::from_daily_pnl(-1.5, 2.0, 4.0),
            SymbolRiskThrottle::Normal
        );
        assert_eq!(
            SymbolRiskThrottle::from_daily_pnl(-2.5, 2.0, 4.0),
            SymbolRiskThrottle::HalfThrottle
        );
        assert_eq!(
            SymbolRiskThrottle::from_daily_pnl(-4.1, 2.0, 4.0),
            SymbolRiskThrottle::Halted
        );
    }

    #[test]
    fn btc_macro_guard_blocks_counter_trend_only() {
        // BTC dumping -40bp in 5m -> block Long, allow Short
        assert!(!btc_allows_entry_side(-40.0, -20.0, Side::Buy, 35.0, 60.0));
        assert!(btc_allows_entry_side(-40.0, -20.0, Side::Sell, 35.0, 60.0));
        // BTC ripping +65bp in 15m -> block Short, allow Long
        assert!(btc_allows_entry_side(10.0, 65.0, Side::Buy, 35.0, 60.0));
        assert!(!btc_allows_entry_side(10.0, 65.0, Side::Sell, 35.0, 60.0));
        // Normal chop -> both allowed
        assert!(btc_allows_entry_side(-15.0, 20.0, Side::Buy, 35.0, 60.0));
        assert!(btc_allows_entry_side(-15.0, 20.0, Side::Sell, 35.0, 60.0));
    }

    #[test]
    fn crypto_exit_v2_0_fast_flow_and_optional_breakeven_lock() {
        // Default V2_0 champion: vol_1m=20bp -> trail_arm=60bp, giveback=max(0.35*peak, 10bp).
        // Peak +65bp with exhausting fast_flow (-0.42 on Long) triggers Maker profit-taking immediately!
        let (dec_ff, _) =
            eval_crypto_exit_decision(20.0, 58.0, 65.0, 120_000, 1.0, 0.2, -0.42, false, true);
        assert!(matches!(dec_ff, CryptoExitDecision::MakerChase(_)), "got {dec_ff:?}");

        // Same setup on Short side with exhausting positive fast_flow (+0.40) also triggers Maker exit.
        let (dec_ff_s, _) =
            eval_crypto_exit_decision(20.0, 58.0, 65.0, 120_000, -1.0, -0.2, 0.40, false, true);
        assert!(matches!(dec_ff_s, CryptoExitDecision::MakerChase(_)), "got {dec_ff_s:?}");

        // Peak +65bp with healthy flow (+0.10) and minor pullback (+52bp > 65 - 22.75 = 42.25) holds.
        let (dec_hold_trail, _) =
            eval_crypto_exit_decision(20.0, 52.0, 65.0, 120_000, 1.0, 0.2, 0.10, false, true);
        assert_eq!(dec_hold_trail, CryptoExitDecision::Hold);

        // Peak +65bp pulling back past 35% giveback (+40bp <= 42.25) triggers Maker trailing exit.
        let (dec_tr, _) =
            eval_crypto_exit_decision(20.0, 40.0, 65.0, 120_000, 1.0, 0.2, 0.10, false, true);
        assert!(matches!(dec_tr, CryptoExitDecision::MakerChase(_)), "got {dec_tr:?}");

        // With default enable_breakeven_lock=false, peak +38bp (< trail_arm 60bp) pulling back to +7bp HOLDS.
        let (dec_no_be, _) =
            eval_crypto_exit_decision(20.0, 7.0, 38.0, 120_000, 1.0, 0.2, 0.0, false, true);
        assert_eq!(dec_no_be, CryptoExitDecision::Hold);

        // Optional enable_breakeven_lock=true still locks BE via Maker (+7bp) or Urgent IOC (+1.5bp).
        let (dec_be_mkr, _) =
            eval_crypto_exit_decision(20.0, 7.0, 38.0, 120_000, 1.0, 0.2, 0.0, true, true);
        assert!(matches!(dec_be_mkr, CryptoExitDecision::MakerChase(_)), "got {dec_be_mkr:?}");
        let (dec_be_ioc, _) =
            eval_crypto_exit_decision(20.0, 1.5, 38.0, 120_000, 1.0, 0.2, 0.0, true, true);
        assert!(matches!(dec_be_ioc, CryptoExitDecision::UrgentIoc(_)), "got {dec_be_ioc:?}");
    }

    #[test]
    fn tick_aware_spread_allows_one_tick_liquid_symbols_and_blocks_gapped_books() {
        // ONDO-like coin: mid=0.26, tick=0.0001 -> 1 tick = 3.85bp. Tight 1-tick book passes even with max_sp=3.5!
        assert!(tick_aware_spread_ok(3.85, 0.26, 0.0001, 3.5));
        // 3-tick gapped ONDO book (11.5bp > 2.2 * 3.85 = 8.46bp) is blocked!
        assert!(!tick_aware_spread_ok(11.5, 0.26, 0.0001, 3.5));
        // Narrow-tick coin (ETH mid=3000, tick=0.01 -> 0.03bp): max_sp=5.0 blocks 6.0bp gap cleanly.
        assert!(tick_aware_spread_ok(1.2, 3000.0, 0.01, 5.0));
        assert!(!tick_aware_spread_ok(6.0, 3000.0, 0.01, 5.0));
        // Coarse-tick coin (ATOM mid=1.102, tick=0.001 -> 9.07bp 1-tick spread): hard-capped at 6.0bp!
        assert!(!tick_aware_spread_ok(9.07, 1.102, 0.001, 5.0));
    }

    #[test]
    fn side_sl_wave_guard_pauses_only_crashing_side_for_3_minutes() {
        let mut g = SideSlWaveGuard::default();
        assert!(g.allows_side(Side::Buy, 1_000_000));
        // First Long SL -> still allowed
        assert!(g.record_hard_sl(1.0, 1_000_000).is_none());
        assert!(g.allows_side(Side::Buy, 1_010_000));
        // Second Long SL within 5m -> blocks Buy for 3m, still allows Sell!
        assert!(g.record_hard_sl(1.0, 1_060_000).is_some());
        assert!(!g.allows_side(Side::Buy, 1_120_000));
        assert!(g.allows_side(Side::Sell, 1_120_000));
        // After 3 minutes (1_060_000 + 180_000 = 1_240_000) -> Buy allowed again
        assert!(g.allows_side(Side::Buy, 1_240_000));
    }

    #[test]
    fn round_qty_down_preserves_exact_decimal_multiples_without_dust() {
        // Real TAOUSDT bug case: 0.956 / 0.001 = 955.9999999999999 in IEEE-754!
        assert!((round_qty_down(0.956, 0.001) - 0.956).abs() < 1e-12);
        assert_eq!(format_decimal(round_qty_down(0.956, 0.001), 3), "0.956");
        // Still floors genuine fractions cleanly
        assert_eq!(format_decimal(round_qty_down(0.9569, 0.001), 3), "0.956");
        assert_eq!(format_decimal(round_qty_down(3.38, 0.01), 2), "3.38");
    }

    #[test]
    fn margin_room_preserves_cash_buffer_and_deducts_same_tick_reservations() {
        // $200 eq -> cash_buffer=$10. At avail=$50, lev=10x -> ($40)*10*0.90 = $360 room.
        let r0 = compute_margin_room_usd(50.0, 200.0, 10, 0.0);
        assert!((r0 - 360.0).abs() < 1e-6, "got {r0}");
        // After reserving $365 in same 1s tick -> 0 room left (prevents 110007 spam!)
        assert_eq!(compute_margin_room_usd(50.0, 200.0, 10, 365.0), 0.0);
        // Below $10 cash buffer -> 0 room
        assert_eq!(compute_margin_room_usd(9.5, 200.0, 10, 0.0), 0.0);
    }

    #[test]
    fn partial_entry_fill_preserved_inside_chase_window_and_cancelled_after() {
        let ch = ActiveChase {
            side: Side::Sell,
            reduce_only: false,
            started_ms: 10_000,
            last_requote_ms: 10_000,
            target_notional_usd: 392.0,
            critic_size_mult: 1.0,
            reason: "entry".into(),
        };
        // $14.16 partial fill at t+2s (< 5s, < 85% of $392) -> KEEP resting entry order!
        assert!(should_keep_partial_entry_order(Some(&ch), 12_000, 14.16));
        // Once >= 85% filled ($340) -> cancel any leftover dust
        assert!(!should_keep_partial_entry_order(Some(&ch), 12_000, 340.0));
        // After 5s entry chase window expires -> cancel residual
        assert!(!should_keep_partial_entry_order(Some(&ch), 15_100, 14.16));
    }

    #[test]
    fn expiring_opposite_hedge_cannot_inflate_same_side_net_room() {
        let mut st = VenueReconciledState::default();
        st.positions.insert(
            "AAVEUSDT".into(),
            adapter_bybit_execution::linear_perp_gate::ReconciledPosition {
                symbol: "AAVEUSDT".into(),
                signed_qty: 6.58,
                avg_entry_price: 91.0,
                mark_price: 91.0,
                position_value_usd: 598.78,
                unrealized_pnl_usd: 0.0,
            },
        );
        st.positions.insert(
            "LINKUSDT".into(),
            adapter_bybit_execution::linear_perp_gate::ReconciledPosition {
                symbol: "LINKUSDT".into(),
                signed_qty: 70.4,
                avg_entry_price: 8.51,
                mark_price: 8.51,
                position_value_usd: 599.10,
                unrealized_pnl_usd: 0.0,
            },
        );
        // ENA Short ($390) is about to expire at 20m timeout!
        st.positions.insert(
            "ENAUSDT".into(),
            adapter_bybit_execution::linear_perp_gate::ReconciledPosition {
                symbol: "ENAUSDT".into(),
                signed_qty: -3900.0,
                avg_entry_price: 0.10,
                mark_price: 0.10,
                position_value_usd: 390.0,
                unrealized_pnl_usd: 0.0,
            },
        );
        let mut expiring = HashSet::new();
        expiring.insert("ENAUSDT".to_string());
        // With max_net=$1351, AAVE+LINK = $1197.88; excluding expiring ENA leaves only $153.12 room (NOT $543!)
        let room = compute_effective_entry_net_room_usd(&st, &expiring, Side::Buy, 1351.0);
        assert!(room < 154.0 && room > 152.0, "expected ~$153.12, got {room}");
    }

    #[test]
    fn track2_btc_ema4h_regime_hysteresis_bull_and_bear() {
        let mut up_bars = Vec::new();
        for i in 0..60 {
            let px = 60_000.0 + (i as f64) * 200.0;
            up_bars.push(OhlcvBar {
                start_ms: (i as u64) * 4 * 3_600_000,
                high: px + 50.0,
                low: px - 100.0,
                close: px,
                turnover: 1_000_000.0,
            });
        }
        assert_eq!(compute_btc_ema4h_regime(&up_bars, 12, 36, 0.003), 1);

        let mut dn_bars = Vec::new();
        for i in 0..60 {
            let px = 70_000.0 - (i as f64) * 200.0;
            dn_bars.push(OhlcvBar {
                start_ms: (i as u64) * 4 * 3_600_000,
                high: px + 100.0,
                low: px - 50.0,
                close: px,
                turnover: 1_000_000.0,
            });
        }
        assert_eq!(compute_btc_ema4h_regime(&dn_bars, 12, 36, 0.003), -1);
    }

    #[test]
    fn track2_retest_signal_detects_24h_breakout_and_respects_btc_direction() {
        let mut bars = Vec::new();
        for i in 0..24 {
            bars.push(OhlcvBar {
                start_ms: (i as u64) * 3_600_000,
                high: 101.0,
                low: 99.0,
                close: 100.0,
                turnover: 1_000_000.0,
            });
        }
        // 25th closed bar breaks above 24h high (101.0) at 102.2 (+1.19% <= 3%) with 2.0x volume!
        bars.push(OhlcvBar {
            start_ms: 24 * 3_600_000,
            high: 102.5,
            low: 100.4,
            close: 102.2,
            turnover: 2_000_000.0,
        });
        // Aligned with BTC bull (+1) -> triggers Buy retest at 101.0
        let sig = detect_track2_retest_signal(&bars, 24, 1.5, 1);
        assert!(sig.is_some());
        let (side, bh, vr) = sig.unwrap();
        assert_eq!(side, Side::Buy);
        assert!((bh - 101.0).abs() < 1e-9);
        assert!((vr - 2.0).abs() < 1e-9);
        // Misaligned with BTC bear (-1) -> blocked!
        assert!(detect_track2_retest_signal(&bars, 24, 1.5, -1).is_none());
        // Overextended close (> +3% above 101.0 = 104.5) -> blocked!
        bars.last_mut().unwrap().close = 104.5;
        assert!(detect_track2_retest_signal(&bars, 24, 1.5, 1).is_none());
    }

    #[test]
    fn track2_passive_limit_px_clamps_strictly_passive_and_rejects_failed_breakout() {
        // Normal breakout above bh=101.0 with bid=102.0, ask=102.1 -> rests passively at 101.0
        assert_eq!(
            compute_track2_passive_limit_px(Side::Buy, 101.0, 102.0, 102.1, 0.1),
            Some(101.0)
        );
        // Slightly pulled back below bh (bid=100.5, still >= 98.5% of 101) -> clamped passive at bid=100.5
        assert_eq!(
            compute_track2_passive_limit_px(Side::Buy, 101.0, 100.5, 100.6, 0.1),
            Some(100.5)
        );
        // Collapsed >1.5% below bh (bid=99.0) -> rejected as failed breakout!
        assert_eq!(
            compute_track2_passive_limit_px(Side::Buy, 101.0, 99.0, 99.1, 0.1),
            None
        );
        // Short breakdown below bl=99.0 with bid=98.0, ask=98.1 -> rests passively at 99.0
        assert_eq!(
            compute_track2_passive_limit_px(Side::Sell, 99.0, 98.0, 98.1, 0.1),
            Some(99.0)
        );
    }

    #[test]
    fn track2_exit_decision_enforces_hard_sl_trailing_stop_and_max_hold() {
        // Long entry 100, cur 96.9 (-3.1% <= -3.0%) -> UrgentIoc SL
        let (d_sl, _) = eval_track2_exit_decision(1.0, 100.0, 96.9, 100.5, false, 60_000, 0.03, 0.04, 72 * 3_600_000);
        assert!(matches!(d_sl, CryptoExitDecision::UrgentIoc(_)));
        // Long entry 100, best 106 (armed), cur 102.5 (retrace 3.3% < 4%) -> Hold
        let (d_hold, _) = eval_track2_exit_decision(1.0, 100.0, 102.5, 106.0, true, 3_600_000, 0.03, 0.04, 72 * 3_600_000);
        assert_eq!(d_hold, CryptoExitDecision::Hold);
        // Long entry 100, best 106 (armed), cur 101.7 (retrace 4.06% >= 4%) -> MakerChase Trail
        let (d_tr, _) = eval_track2_exit_decision(1.0, 100.0, 101.7, 106.0, true, 3_600_000, 0.03, 0.04, 72 * 3_600_000);
        assert!(matches!(d_tr, CryptoExitDecision::MakerChase(_)));
        // Max hold 72h reached -> MakerChase
        let (d_tm, _) = eval_track2_exit_decision(-1.0, 100.0, 99.5, 99.0, false, 72 * 3_600_000, 0.03, 0.04, 72 * 3_600_000);
        assert!(matches!(d_tm, CryptoExitDecision::MakerChase(_)));
    }

    #[test]
    fn track2_order_prefix_separates_track1_and_track2_counts() {
        let mut st = VenueReconciledState::default();
        st.open_orders.push(ReconciledOpenOrder {
            order_id: "o1".into(),
            order_link_id: "mlen-solusdt-1".into(),
            symbol: "SOLUSDT".into(),
            side: Side::Buy,
            price: 100.0,
            qty: 1.0,
            leaves_qty: 1.0,
            reduce_only: false,
        });
        st.open_orders.push(ReconciledOpenOrder {
            order_id: "o2".into(),
            order_link_id: "t2en-xrpusdt-2".into(),
            symbol: "XRPUSDT".into(),
            side: Side::Buy,
            price: 1.0,
            qty: 90.0,
            leaves_qty: 90.0,
            reduce_only: false,
        });
        assert!(!is_track2_entry_order(&st.open_orders[0]));
        assert!(is_track2_entry_order(&st.open_orders[1]));
        let t2_syms = HashSet::new();
        assert_eq!(count_track1_same_side_active(&st, &t2_syms, Side::Buy), 1);
    }

    #[test]
    fn deep_exit_v3_enforces_physical_dollar_catastrophe_rail_and_thresholds() {
        let mk_exit = |b0: f32, b1: f32| DeepExitV3Weights {
            version: "test_exit_v3".into(),
            in_dim: EXIT_V3_DIM,
            h1: 4,
            h2: 2,
            ln0_w: vec![1.0; EXIT_V3_DIM],
            ln0_b: vec![0.0; EXIT_V3_DIM],
            fc1_w: vec![0.0; 4 * EXIT_V3_DIM],
            fc1_b: vec![0.0; 4],
            fc2_w: vec![0.0; 2 * 4],
            fc2_b: vec![0.0; 2],
            fc3_w: vec![0.0; 2 * 2],
            fc3_b: vec![b0, b1],
            maker_thresh: 0.65,
            urgent_thresh: 0.45,
            min_hold_secs: 10,
            cat_loss_pct_equity: 0.019,
        };
        let phi = [0.0f32; EXIT_V3_DIM];

        // 1) Physical dollar catastrophe rail: $200 equity * 0.019 = $3.80 max loss.
        //    On a $520 notional position, cat_bps_cap = (3.80 / 520.0) * 10000 = 73.08bp (< 85bp!).
        //    Even at age_ms = 4s (< min_hold 10s), -75bp MUST trigger UrgentIoc (never lose -$7)!
        let quiet_exit = mk_exit(-4.0, -4.0);
        assert!(quiet_exit.validate().is_ok());
        let (d_cat, _) = eval_crypto_deep_exit_v3(&quiet_exit, &phi, 25.0, -75.0, 4_000, 200.0, 520.0);
        assert!(matches!(d_cat, CryptoExitDecision::UrgentIoc(_)));

        //    At -60bp (< 73.08bp cap) with low probs -> Hold!
        let (d_hold, _) = eval_crypto_deep_exit_v3(&quiet_exit, &phi, 25.0, -60.0, 20_000, 200.0, 520.0);
        assert_eq!(d_hold, CryptoExitDecision::Hold);

        // 2) Neural urgent crash head (sigmoid(0.5) = 0.622 >= 0.45): blocked at 5s (< min_hold), fires UrgentIoc at 12s!
        let urg_exit = mk_exit(-4.0, 0.5);
        let (d_early, _) = eval_crypto_deep_exit_v3(&urg_exit, &phi, 15.0, -10.0, 5_000, 200.0, 300.0);
        assert_eq!(d_early, CryptoExitDecision::Hold);
        let (d_urg, _) = eval_crypto_deep_exit_v3(&urg_exit, &phi, 15.0, -10.0, 12_000, 200.0, 300.0);
        assert!(matches!(d_urg, CryptoExitDecision::UrgentIoc(_)));

        // 3) Neural optimal-stopping Maker exit head (sigmoid(1.0) = 0.731 >= 0.65) -> MakerChase!
        let mkr_exit = mk_exit(1.0, -4.0);
        let (d_mkr, _) = eval_crypto_deep_exit_v3(&mkr_exit, &phi, 15.0, 25.0, 15_000, 200.0, 300.0);
        assert!(matches!(d_mkr, CryptoExitDecision::MakerChase(_)));

        // 4) Max hold 20m -> MakerChase!
        let (d_max, _) = eval_crypto_deep_exit_v3(&quiet_exit, &phi, 15.0, 5.0, MAX_HOLD_MS, 200.0, 300.0);
        assert!(matches!(d_max, CryptoExitDecision::MakerChase(_)));
    }

    #[test]
    fn cross_market_context_and_critic_sizing_match_python_formulas() {
        let mut btc = VecDeque::new();
        for s in 0..=300u64 {
            btc.push_back((s * 1_000, 100_000.0 + (s as f64) * (400.0 / 300.0)));
        }
        let alts = vec![25.0, 20.0, 18.0, -20.0, 5.0];
        let ctx = compute_cross_market_context(&btc, &alts, 300_000);
        assert!((ctx.breadth_diff - 0.4).abs() < 1e-6, "got {}", ctx.breadth_diff);
        assert!((ctx.mkt_abs_r60 - (18.0 / 40.0)).abs() < 1e-6, "got {}", ctx.mkt_abs_r60);
        assert!(ctx.btc_r300 > 0.45 && ctx.btc_r300 < 0.55, "got {}", ctx.btc_r300);

        let half = compute_critic_sized_clip_usd(
            10.0, 0.50, 200.0, 140.0, 0.0125, 90.0, 520.0, 2.6, 1.0, SymbolRiskThrottle::Normal,
        );
        assert!((half - 260.0).abs() < 1e-6, "got {half}");
        let full = compute_critic_sized_clip_usd(
            10.0, 1.35, 200.0, 140.0, 0.0125, 90.0, 520.0, 2.6, 1.0, SymbolRiskThrottle::Normal,
        );
        assert!((full - 520.0).abs() < 1e-6, "got {full}");
    }

    #[test]
    fn meta_critic_v2_skip_connection_and_bounds_work_deterministically() {
        let critic = DeepMetaCriticV2Weights {
            version: "test_critic_v2".into(),
            in_dim: CRITIC_V2_DIM,
            h1: 4,
            h2: 2,
            ln0_w: vec![1.0; CRITIC_V2_DIM],
            ln0_b: vec![0.0; CRITIC_V2_DIM],
            fc1_w: vec![0.0; 4 * CRITIC_V2_DIM],
            fc1_b: vec![0.0; 4],
            fc2_w: vec![0.0; 2 * 4],
            fc2_b: vec![0.0; 2],
            fc3_w: vec![0.0; 2 * 2],
            fc3_b: vec![2.0, 0.0],
            skip_w: vec![0.0; 2 * CRITIC_V2_DIM],
            skip_b: vec![4.0, 0.0],
            w_min_thresh: 0.02,
            w_norm_mean: 0.14,
            va_live_w_mean: 0.02,
        };
        assert!(critic.validate().is_ok());
        let x = [0.0f32; CRITIC_V2_DIM];
        let (pred_bps, size_w) = critic.forward(&x);
        // out[0] = 2.0 + 0.25 * 4.0 = 3.0; out[1] = 0.0 -> 1.40 * sigmoid(0) = 0.70!
        assert!((pred_bps - 3.0).abs() < 1e-6, "got {pred_bps}");
        assert!((size_w - 0.70).abs() < 1e-6, "got {size_w}");
    }

    #[test]
    fn phase1_prod_weights_match_pytorch_golden_vectors_within_1e5() {
        let exit_path = Path::new(
            "/Users/proerror/.gemini/antigravity-cli/brain/6419417e-3402-46bf-b672-aabf50521060/scratch/phase1_dl/crypto_deep_exit_v3_prod.json",
        );
        if exit_path.exists() {
            let txt = std::fs::read_to_string(exit_path).expect("read exit json");
            let m: DeepExitV3Weights = serde_json::from_str(&txt).expect("parse exit json");
            m.validate().expect("validate exit");
            let mut x = [0.0f32; EXIT_V3_DIM];
            for (i, v) in x.iter_mut().enumerate() {
                *v = ((i % 7) as f32 - 3.0) * 0.25;
            }
            let (pm, pu) = m.forward(&x);
            assert!(
                (pm - 0.4417226).abs() < 1e-5,
                "DeepExitV3 p_maker parity mismatch: rust={pm:.7} vs pytorch=0.4417226"
            );
            assert!(
                (pu - 0.0097775).abs() < 1e-5,
                "DeepExitV3 p_urgent parity mismatch: rust={pu:.7} vs pytorch=0.0097775"
            );
        }

        let critic_path = Path::new(
            "/Users/proerror/.gemini/antigravity-cli/brain/6419417e-3402-46bf-b672-aabf50521060/scratch/phase1_dl/crypto_meta_critic_v3_prod.json",
        );
        if critic_path.exists() {
            let txt = std::fs::read_to_string(critic_path).expect("read critic json");
            let m: DeepMetaCriticV2Weights = serde_json::from_str(&txt).expect("parse critic json");
            m.validate().expect("validate critic");
            let mut x = [0.0f32; CRITIC_V2_DIM];
            for (i, v) in x.iter_mut().enumerate() {
                *v = ((i % 5) as f32 - 2.0) * 0.30;
            }
            let (pred_bps, size_w) = m.forward(&x);
            assert!(
                (pred_bps - (-0.4568429)).abs() < 1e-5,
                "DeepMetaCriticV2 pred_bps parity mismatch: rust={pred_bps:.7} vs pytorch=-0.4568429"
            );
            assert!(
                (size_w - 0.4482885).abs() < 1e-5,
                "DeepMetaCriticV2 size_w parity mismatch: rust={size_w:.7} vs pytorch=0.4482885"
            );
        }
    }
}
