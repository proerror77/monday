//! Pure-Rust Binance-lead -> Bybit-lag post-only maker engine with a realistic
//! queue-position / order-latency paper fill simulator and markout attribution.
//!
//! Boundary rules:
//! - Pure deterministic computation: zero network I/O, zero API keys, zero order submission.
//! - Every cancel and every new order takes effect `simulated_order_latency_ms` after the
//!   decision, so a quote that is being cancelled stays exposed to toxic flow during the
//!   cancel-in-flight window.
//! - Fills are modelled conservatively: back-of-queue joins, strict cross-through instant fills,
//!   and exact maker fees on every fill.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

const BPS: f64 = 10_000.0;
/// `|inventory|` above this (USD) marks one side as inventory-reducing (flattening).
const FLATTEN_INVENTORY_USD: f64 = 5.0;
/// Net edge (after maker fee) below which a flattening quote is cancelled.
const FLATTEN_CANCEL_NET_EDGE_BPS: f64 = 0.0;
const QTY_EPS: f64 = 1e-12;
/// A resting quote is re-priced toward the market only if the better price improves its
/// distance by at least this many bps (avoids requote spam that loses queue position).
const CHASE_IMPROVEMENT_BPS: f64 = 2.0;
const MARKOUT_HORIZONS_MS: [u64; 3] = [1_000, 5_000, 30_000];
const MAX_LEVERAGE: f64 = 1.2;

// ============================================================================
// 1. Configuration
// ============================================================================

fn d_equity_usd() -> f64 {
    100.0
}
fn d_order_clip_usd() -> f64 {
    20.0
}
fn d_max_notional_usd() -> f64 {
    120.0
}
fn d_reduce_only_threshold_usd() -> f64 {
    60.0
}
fn d_maker_fee_bps() -> f64 {
    2.0
}
fn d_min_edge_over_fee_bps() -> f64 {
    1.0
}
fn d_cancel_trigger_edge_bps() -> f64 {
    0.5
}
fn d_max_inventory_skew_bps() -> f64 {
    4.0
}
fn d_basis_ema_alpha() -> f64 {
    0.02
}
fn d_daily_kill_switch_loss_usd() -> f64 {
    3.0
}
fn d_simulated_order_latency_ms() -> u64 {
    10
}
fn d_min_quote_life_ms() -> u64 {
    150
}
fn d_lead_momentum_window_ms() -> u64 {
    500
}
/// Negative value = flatten urgency disabled (inventory-reducing side uses the entry gate).
fn d_flatten_min_edge_over_fee_bps() -> f64 {
    -1.0
}

/// Configuration of the `$100` Binance-lead -> Bybit-lag maker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeadLagMakerConfig {
    pub symbol: String,
    pub tick_size: f64,
    pub lot_size: f64,
    pub min_order_qty: f64,
    pub min_notional_usd: f64,
    #[serde(default = "d_equity_usd")]
    pub equity_usd: f64,
    #[serde(default = "d_order_clip_usd")]
    pub order_clip_usd: f64,
    /// Hard absolute inventory ceiling in USD (`<= 1.2x` equity).
    #[serde(default = "d_max_notional_usd")]
    pub max_notional_usd: f64,
    /// `|inventory| >= threshold` -> only quote the inventory-reducing side.
    #[serde(default = "d_reduce_only_threshold_usd")]
    pub reduce_only_threshold_usd: f64,
    /// Maker fee per side in bps (Bybit Non-VIP `0.02%` = `2.0` bps per side).
    #[serde(default = "d_maker_fee_bps")]
    pub maker_fee_bps: f64,
    /// Required edge above the maker fee, in bps per side. Half-spread from the reservation
    /// price is `maker_fee_bps + min_edge_over_fee_bps`.
    #[serde(default = "d_min_edge_over_fee_bps")]
    pub min_edge_over_fee_bps: f64,
    /// Cancel-First trigger: cancel when `edge_bps - maker_fee_bps <= cancel_trigger_edge_bps`.
    #[serde(default = "d_cancel_trigger_edge_bps")]
    pub cancel_trigger_edge_bps: f64,
    /// Reservation-price skew (bps) at full inventory (`|inventory| == max_notional_usd`).
    #[serde(default = "d_max_inventory_skew_bps")]
    pub max_inventory_skew_bps: f64,
    /// EMA alpha for the static Binance-Bybit basis.
    #[serde(default = "d_basis_ema_alpha")]
    pub basis_ema_alpha: f64,
    /// Hard stop: `net_pnl <= -daily_kill_switch_loss_usd` trips the kill switch.
    #[serde(default = "d_daily_kill_switch_loss_usd")]
    pub daily_kill_switch_loss_usd: f64,
    /// Simulated order / cancel latency (Aliyun Tokyo ECS -> Bybit).
    #[serde(default = "d_simulated_order_latency_ms")]
    pub simulated_order_latency_ms: u64,
    /// Minimum resting time before a price requote is allowed (Cancel-First bypasses it).
    #[serde(default = "d_min_quote_life_ms")]
    pub min_quote_life_ms: u64,
    /// Coarse-tick favored-half gate: an inventory-increasing quote needs
    /// `gross edge from reservation >= place_tick_fraction * Bybit tick` (in price terms).
    /// `0.0` disables the gate. When the gate binds (coarse tick), quotes behind the BBO are
    /// blocked instead of resting on the vulnerable half of the tick.
    #[serde(default)]
    pub place_tick_fraction: f64,
    /// Immediate Cancel-First on an inventory-increasing quote once its gross edge from the
    /// reservation price falls below `cancel_tick_fraction * tick`. `0.0` disables.
    #[serde(default)]
    pub cancel_tick_fraction: f64,
    /// Window of the Binance microprice momentum filter.
    #[serde(default = "d_lead_momentum_window_ms")]
    pub lead_momentum_window_ms: u64,
    /// Binance burst veto: `return > +veto` cancels/vetoes Asks, `return < -veto` cancels/vetoes
    /// Bids. `0.0` disables.
    #[serde(default)]
    pub lead_momentum_veto_bps: f64,
    /// Entry edge above fee for the inventory-REDUCING side once `|inventory| > $5` (bypasses
    /// the `place_tick_fraction` hurdle). Negative = disabled.
    #[serde(default = "d_flatten_min_edge_over_fee_bps")]
    pub flatten_min_edge_over_fee_bps: f64,
    /// Minimum ticks of profit above `avg_cost` required on passive exits during Phase 1 (`0` = off).
    #[serde(default)]
    pub min_take_profit_ticks: i64,
    /// Hold window (ms) during which Phase 1 holds out for `avg_cost +/- min_take_profit_ticks` (`0` = off).
    #[serde(default)]
    pub passive_hold_ms: u64,
    /// Hard inventory age (ms) after which Phase 3 cuts inventory without cost floor (`0` = off).
    #[serde(default)]
    pub hard_flatten_ms: u64,
    /// Inventory USD threshold above which Phase 2 allows 0-tick scratch exits (`0.0` = off).
    #[serde(default)]
    pub soft_flatten_usd: f64,
    /// Unrealized adverse move (bps from `avg_cost`) that triggers Phase 3 stop-flatten (`0.0` = off).
    #[serde(default)]
    pub position_stop_loss_bps: f64,
    /// Minimum lead ticks required to warm up `ema_basis_bps` before entry quoting (`0` = off).
    #[serde(default)]
    pub warmup_lead_ticks: u64,
}

impl LeadLagMakerConfig {
    /// Build a config with the documented `$100` defaults.
    pub fn new(
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
            equity_usd: d_equity_usd(),
            order_clip_usd: d_order_clip_usd(),
            max_notional_usd: d_max_notional_usd(),
            reduce_only_threshold_usd: d_reduce_only_threshold_usd(),
            maker_fee_bps: d_maker_fee_bps(),
            min_edge_over_fee_bps: d_min_edge_over_fee_bps(),
            cancel_trigger_edge_bps: d_cancel_trigger_edge_bps(),
            max_inventory_skew_bps: d_max_inventory_skew_bps(),
            basis_ema_alpha: d_basis_ema_alpha(),
            daily_kill_switch_loss_usd: d_daily_kill_switch_loss_usd(),
            simulated_order_latency_ms: d_simulated_order_latency_ms(),
            min_quote_life_ms: d_min_quote_life_ms(),
            place_tick_fraction: 0.0,
            cancel_tick_fraction: 0.0,
            lead_momentum_window_ms: d_lead_momentum_window_ms(),
            lead_momentum_veto_bps: 0.0,
            flatten_min_edge_over_fee_bps: d_flatten_min_edge_over_fee_bps(),
            min_take_profit_ticks: 0,
            passive_hold_ms: 0,
            hard_flatten_ms: 0,
            soft_flatten_usd: 0.0,
            position_stop_loss_bps: 0.0,
            warmup_lead_ticks: 0,
        }
    }

    /// Selective-quoting profile tuned for coarse-tick (`>= ~10 bps` tick) symbols on `$100`:
    /// entry edge `3.5` bps, favored-half gate `0.52` tick, Cancel-First at `0.36` tick,
    /// `8` bps / `500` ms Binance momentum veto and `0.3` bps flatten urgency.
    pub fn tuned_coarse_tick_100usd(
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
    ) -> Self {
        let mut c = Self::new(symbol, tick_size, lot_size, min_order_qty, min_notional_usd);
        c.min_edge_over_fee_bps = 3.5;
        c.cancel_trigger_edge_bps = 1.8;
        c.place_tick_fraction = 0.52;
        c.cancel_tick_fraction = 0.36;
        c.lead_momentum_window_ms = 500;
        c.lead_momentum_veto_bps = 8.0;
        c.flatten_min_edge_over_fee_bps = 0.3;
        c
    }

    /// Zero-maker-fee (`0.0 bps`) coarse-tick / wide-spread capture profile for `$100` capital:
    /// holds `+1 tick` cost-anchored passive take-profit for `20s` (avoiding 1-5s micro-dip dumps),
    /// shifts to `0-tick` scratch flatten (`$0` loss at `0` fee) at `20s..45s` or `|inv| >= $35`,
    /// and cuts stale/adverse positions after `45s` or `-18 bps`.
    pub fn zero_fee_tick_capture_100usd(
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
    ) -> Self {
        let mut c = Self::new(symbol, tick_size, lot_size, min_order_qty, min_notional_usd);
        c.maker_fee_bps = 0.0;
        c.order_clip_usd = 20.0;
        c.max_notional_usd = 60.0;
        c.reduce_only_threshold_usd = 40.0;
        c.daily_kill_switch_loss_usd = 15.0;
        c.min_edge_over_fee_bps = 5.2;
        c.cancel_trigger_edge_bps = 2.0;
        c.place_tick_fraction = 0.56;
        c.cancel_tick_fraction = 0.38;
        c.lead_momentum_window_ms = 500;
        c.lead_momentum_veto_bps = 7.0;
        c.flatten_min_edge_over_fee_bps = 0.2;
        c.min_take_profit_ticks = 1;
        c.passive_hold_ms = 20_000;
        c.hard_flatten_ms = 45_000;
        c.soft_flatten_usd = 35.0;
        c.position_stop_loss_bps = 18.0;
        c.warmup_lead_ticks = 25;
        c
    }

    /// Half-spread (bps) from the reservation price: `maker_fee_bps + min_edge_over_fee_bps`.
    #[inline]
    pub fn half_spread_bps(&self) -> f64 {
        self.maker_fee_bps + self.min_edge_over_fee_bps
    }

    /// Fail-closed config validation.
    pub fn validate(&self) -> Result<(), String> {
        let positive = [
            ("tick_size", self.tick_size),
            ("lot_size", self.lot_size),
            ("min_order_qty", self.min_order_qty),
            ("min_notional_usd", self.min_notional_usd),
            ("equity_usd", self.equity_usd),
            ("order_clip_usd", self.order_clip_usd),
            ("max_notional_usd", self.max_notional_usd),
            ("reduce_only_threshold_usd", self.reduce_only_threshold_usd),
            ("daily_kill_switch_loss_usd", self.daily_kill_switch_loss_usd),
        ];
        for (name, v) in positive {
            if !v.is_finite() || v <= 0.0 {
                return Err(format!("{name} must be finite and > 0, got {v}"));
            }
        }
        let non_negative = [
            ("maker_fee_bps", self.maker_fee_bps),
            ("min_edge_over_fee_bps", self.min_edge_over_fee_bps),
            ("cancel_trigger_edge_bps", self.cancel_trigger_edge_bps),
            ("max_inventory_skew_bps", self.max_inventory_skew_bps),
        ];
        for (name, v) in non_negative {
            if !v.is_finite() || v < 0.0 {
                return Err(format!("{name} must be finite and >= 0, got {v}"));
            }
        }
        if !(self.basis_ema_alpha > 0.0 && self.basis_ema_alpha <= 1.0) {
            return Err("basis_ema_alpha must be in (0, 1]".into());
        }
        if self.max_notional_usd > MAX_LEVERAGE * self.equity_usd + 1e-9 {
            return Err(format!(
                "max_notional_usd {} exceeds {MAX_LEVERAGE}x equity {}",
                self.max_notional_usd, self.equity_usd
            ));
        }
        if self.reduce_only_threshold_usd > self.max_notional_usd {
            return Err("reduce_only_threshold_usd must be <= max_notional_usd".into());
        }
        if self.order_clip_usd < self.min_notional_usd {
            return Err("order_clip_usd must be >= min_notional_usd".into());
        }
        if self.min_edge_over_fee_bps <= self.cancel_trigger_edge_bps {
            return Err(
                "min_edge_over_fee_bps must exceed cancel_trigger_edge_bps or every quote self-cancels"
                    .into(),
            );
        }
        for (name, v) in [
            ("place_tick_fraction", self.place_tick_fraction),
            ("cancel_tick_fraction", self.cancel_tick_fraction),
            ("lead_momentum_veto_bps", self.lead_momentum_veto_bps),
        ] {
            if !v.is_finite() || v < 0.0 {
                return Err(format!("{name} must be finite and >= 0, got {v}"));
            }
        }
        if self.cancel_tick_fraction > self.place_tick_fraction {
            return Err(
                "cancel_tick_fraction must be <= place_tick_fraction or placed quotes self-cancel"
                    .into(),
            );
        }
        if self.lead_momentum_veto_bps > 0.0 && self.lead_momentum_window_ms == 0 {
            return Err("lead_momentum_window_ms must be > 0 when the momentum veto is on".into());
        }
        if !self.flatten_min_edge_over_fee_bps.is_finite() {
            return Err("flatten_min_edge_over_fee_bps must be finite".into());
        }
        if self.flatten_min_edge_over_fee_bps > self.min_edge_over_fee_bps {
            return Err("flatten_min_edge_over_fee_bps must be <= min_edge_over_fee_bps".into());
        }
        if self.min_take_profit_ticks < 0 {
            return Err("min_take_profit_ticks must be >= 0".into());
        }
        for (name, v) in [
            ("soft_flatten_usd", self.soft_flatten_usd),
            ("position_stop_loss_bps", self.position_stop_loss_bps),
        ] {
            if !v.is_finite() || v < 0.0 {
                return Err(format!("{name} must be finite and >= 0, got {v}"));
            }
        }
        if self.hard_flatten_ms > 0
            && self.passive_hold_ms > 0
            && self.hard_flatten_ms < self.passive_hold_ms
        {
            return Err("hard_flatten_ms must be >= passive_hold_ms when both are > 0".into());
        }
        Ok(())
    }
}

impl Default for LeadLagMakerConfig {
    fn default() -> Self {
        Self::new("BTCUSDT", 0.1, 0.001, 0.001, 5.0)
    }
}

// ============================================================================
// 2. Market events
// ============================================================================

/// Binance USDM `bookTicker` (lead venue).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LeadBookTick {
    pub ts_ms: u64,
    pub bid: f64,
    pub bid_qty: f64,
    pub ask: f64,
    pub ask_qty: f64,
}

/// Bybit L1 `orderbook.1` (target venue).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TargetBookTick {
    pub ts_ms: u64,
    pub bid: f64,
    pub bid_qty: f64,
    pub ask: f64,
    pub ask_qty: f64,
}

/// Bybit `publicTrade`. `is_buyer_maker == true` means a market SELL hit the Bid;
/// `false` means a market BUY lifted the Ask.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TargetPublicTrade {
    pub ts_ms: u64,
    pub price: f64,
    pub qty: f64,
    pub is_buyer_maker: bool,
}

/// Unified replay event.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum LeadLagEvent {
    Lead(LeadBookTick),
    TargetBook(TargetBookTick),
    TargetTrade(TargetPublicTrade),
}

// ============================================================================
// 3. Ledger types
// ============================================================================

/// Quote side. `Bid` fills are buys; `Ask` fills are sells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuoteSide {
    Bid,
    Ask,
}

impl QuoteSide {
    #[inline]
    fn idx(self) -> usize {
        match self {
            QuoteSide::Bid => 0,
            QuoteSide::Ask => 1,
        }
    }
}

/// One simulated maker fill with exact fee and delayed markouts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FillRecord {
    pub fill_id: u64,
    pub order_id: u64,
    pub ts_ms: u64,
    pub side: QuoteSide,
    pub price: f64,
    pub qty: f64,
    pub notional_usd: f64,
    pub fee_usd: f64,
    /// `true` when the market crossed through our resting price (adverse selection).
    pub is_adverse_cross: bool,
    /// Realized P&L (before fees) contributed by this fill.
    pub realized_pnl_usd: f64,
    pub inventory_after_usd: f64,
    pub markout_1s_bps: Option<f64>,
    pub markout_5s_bps: Option<f64>,
    pub markout_30s_bps: Option<f64>,
}

impl FillRecord {
    fn markout(&self, horizon_idx: usize) -> Option<f64> {
        match horizon_idx {
            0 => self.markout_1s_bps,
            1 => self.markout_5s_bps,
            _ => self.markout_30s_bps,
        }
    }

    fn set_markout(&mut self, horizon_idx: usize, v: f64) {
        match horizon_idx {
            0 => self.markout_1s_bps = Some(v),
            1 => self.markout_5s_bps = Some(v),
            _ => self.markout_30s_bps = Some(v),
        }
    }

    fn compute_markout(&self, mark_mid: f64) -> f64 {
        match self.side {
            QuoteSide::Bid => (mark_mid - self.price) / self.price * BPS,
            QuoteSide::Ask => (self.price - mark_mid) / self.price * BPS,
        }
    }
}

/// Per-symbol paper summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SymbolPaperSummary {
    pub symbol: String,
    pub lead_ticks: u64,
    pub target_ticks: u64,
    pub target_trades: u64,
    pub quotes_placed: u64,
    pub cancels_sent: u64,
    /// Edge-triggered cancels that pulled a still-resting quote before price crossed it.
    pub cancel_first_saves: u64,
    /// Cancel-Firsts caused by the Binance momentum burst veto.
    pub momentum_veto_cancels: u64,
    pub fills_count: u64,
    pub buy_fills: u64,
    pub sell_fills: u64,
    pub total_volume_usd: f64,
    pub fees_paid_usd: f64,
    pub realized_pnl_usd: f64,
    pub unrealized_pnl_usd: f64,
    pub net_pnl_usd: f64,
    pub net_pnl_bps_per_volume: f64,
    pub max_drawdown_usd: f64,
    pub ending_inventory_usd: f64,
    pub kill_switch_triggered: bool,
    pub avg_markout_1s_bps: f64,
    pub avg_markout_5s_bps: f64,
    pub avg_markout_30s_bps: f64,
    pub avg_bybit_spread_bps: f64,
    pub avg_binance_spread_bps: f64,
}

/// Read-only view of a live resting quote.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RestingQuoteView {
    pub price: f64,
    pub qty_remaining: f64,
    pub queue_ahead: f64,
    pub live_since_ms: u64,
    pub cancel_in_flight: bool,
}

// ============================================================================
// 4. Engine
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelReason {
    EdgeTrigger,
    MomentumVeto,
    Requote,
    RiskHalt,
}

#[derive(Debug, Clone, Copy)]
struct Resting {
    id: u64,
    price_ticks: i64,
    qty_remaining: f64,
    queue_ahead: f64,
    live_since_ms: u64,
}

#[derive(Debug, Clone, Copy)]
struct PendingPlace {
    eff_ms: u64,
    price_ticks: i64,
    qty: f64,
}

#[derive(Debug, Clone, Copy)]
struct PendingCancel {
    eff_ms: u64,
    order_id: u64,
    reason: CancelReason,
}

#[derive(Debug, Clone, Copy, Default)]
struct SideState {
    live: Option<Resting>,
    pending_place: Option<PendingPlace>,
    pending_cancel: Option<PendingCancel>,
}

#[derive(Debug, Clone, Copy)]
struct PendingMarkout {
    fill_idx: usize,
    horizon_idx: usize,
    due_ms: u64,
}

/// Binance-lead / Bybit-lag post-only maker paper engine.
pub struct LeadLagPaperEngine {
    cfg: LeadLagMakerConfig,
    cfg_ok: bool,
    lead: Option<LeadBookTick>,
    target: Option<TargetBookTick>,
    ema_basis_bps: Option<f64>,
    now_ms: u64,
    sides: [SideState; 2],
    next_order_id: u64,
    next_fill_id: u64,
    // position / pnl ledger
    pos_qty: f64,
    avg_cost: f64,
    pos_opened_ms: Option<u64>,
    clip_scale: f64,
    force_reduce_only: bool,
    realized_pnl: f64,
    fees_paid: f64,
    total_volume: f64,
    last_fill_price: f64,
    peak_net: f64,
    max_drawdown: f64,
    kill: bool,
    fills: Vec<FillRecord>,
    pending_markouts: Vec<PendingMarkout>,
    // counters
    lead_ticks: u64,
    target_ticks: u64,
    target_trades: u64,
    quotes_placed: u64,
    cancels_sent: u64,
    cancel_first_saves: u64,
    momentum_veto_cancels: u64,
    lead_hist: VecDeque<(u64, f64)>,
    post_only_rejects: u64,
    buy_fills: u64,
    sell_fills: u64,
    bybit_spread_sum_bps: f64,
    binance_spread_sum_bps: f64,
}

// ---- float helpers ---------------------------------------------------------

/// `floor(x / step)` that snaps values within float noise of an integer.
fn floor_div(x: f64, step: f64) -> i64 {
    let q = x / step;
    let r = q.round();
    if (q - r).abs() < 1e-7_f64.max(q.abs() * 1e-12) {
        r as i64
    } else {
        q.floor() as i64
    }
}

/// `ceil(x / step)` that snaps values within float noise of an integer.
fn ceil_div(x: f64, step: f64) -> i64 {
    let q = x / step;
    let r = q.round();
    if (q - r).abs() < 1e-7_f64.max(q.abs() * 1e-12) {
        r as i64
    } else {
        q.ceil() as i64
    }
}

fn valid_book(bid: f64, bid_qty: f64, ask: f64, ask_qty: f64) -> bool {
    bid.is_finite()
        && ask.is_finite()
        && bid_qty.is_finite()
        && ask_qty.is_finite()
        && bid > 0.0
        && ask > bid
        && bid_qty >= 0.0
        && ask_qty >= 0.0
}

impl LeadLagPaperEngine {
    pub fn new(config: LeadLagMakerConfig) -> Self {
        let cfg_ok = config.validate().is_ok();
        Self {
            cfg: config,
            cfg_ok,
            lead: None,
            target: None,
            ema_basis_bps: None,
            now_ms: 0,
            sides: [SideState::default(); 2],
            next_order_id: 1,
            next_fill_id: 1,
            pos_qty: 0.0,
            avg_cost: 0.0,
            pos_opened_ms: None,
            clip_scale: 1.0,
            force_reduce_only: false,
            realized_pnl: 0.0,
            fees_paid: 0.0,
            total_volume: 0.0,
            last_fill_price: 0.0,
            peak_net: 0.0,
            max_drawdown: 0.0,
            kill: false,
            fills: Vec::new(),
            pending_markouts: Vec::new(),
            lead_ticks: 0,
            target_ticks: 0,
            target_trades: 0,
            quotes_placed: 0,
            cancels_sent: 0,
            cancel_first_saves: 0,
            momentum_veto_cancels: 0,
            lead_hist: VecDeque::new(),
            post_only_rejects: 0,
            buy_fills: 0,
            sell_fills: 0,
            bybit_spread_sum_bps: 0.0,
            binance_spread_sum_bps: 0.0,
        }
    }

    // ---- public read-only API ---------------------------------------------

    pub fn config(&self) -> &LeadLagMakerConfig {
        &self.cfg
    }

    pub fn fills(&self) -> &[FillRecord] {
        &self.fills
    }

    pub fn kill_switch_triggered(&self) -> bool {
        self.kill
    }

    pub fn ema_basis_bps(&self) -> Option<f64> {
        self.ema_basis_bps
    }

    pub fn post_only_rejects(&self) -> u64 {
        self.post_only_rejects
    }

    pub fn position_qty(&self) -> f64 {
        self.pos_qty
    }

    /// Binance microprice (`mid` when both queue sizes are zero).
    pub fn lead_microprice(&self) -> Option<f64> {
        let l = self.lead?;
        let total = l.bid_qty + l.ask_qty;
        if total > 0.0 {
            Some((l.bid * l.ask_qty + l.ask * l.bid_qty) / total)
        } else {
            Some((l.bid + l.ask) * 0.5)
        }
    }

    /// Binance-anchored fair price on Bybit: `bn_micro / (1 + ema_basis_bps / 1e4)`.
    pub fn fair_price(&self) -> Option<f64> {
        let micro = self.lead_microprice()?;
        Some(micro / (1.0 + self.ema_basis_bps.unwrap_or(0.0) / BPS))
    }

    /// Inventory-skewed reservation price.
    pub fn reservation_price(&self) -> Option<f64> {
        let fair = self.fair_price()?;
        let frac = (self.inventory_usd() / self.cfg.max_notional_usd).clamp(-1.0, 1.0);
        Some(fair * (1.0 - frac * self.cfg.max_inventory_skew_bps / BPS))
    }

    /// Signed inventory marked at the Bybit mid (Binance mid fallback, then last fill price).
    pub fn inventory_usd(&self) -> f64 {
        self.pos_qty * self.mark_price()
    }

    /// Live resting quote (if any) on `side`.
    pub fn resting_quote(&self, side: QuoteSide) -> Option<RestingQuoteView> {
        let st = &self.sides[side.idx()];
        st.live.map(|o| RestingQuoteView {
            price: o.price_ticks as f64 * self.cfg.tick_size,
            qty_remaining: o.qty_remaining,
            queue_ahead: o.queue_ahead,
            live_since_ms: o.live_since_ms,
            cancel_in_flight: st.pending_cancel.is_some(),
        })
    }

    pub fn net_pnl_usd(&self) -> f64 {
        self.realized_pnl + self.unrealized_pnl() - self.fees_paid
    }

    /// Dynamically enforce portfolio-level risk tiers (Tier-1 clip shrink, Tier-2 force reduce-only).
    pub fn set_portfolio_risk_controls(
        &mut self,
        clip_scale: f64,
        force_reduce_only: bool,
        ts_ms: u64,
    ) {
        let ts = self.advance(ts_ms);
        self.clip_scale = if clip_scale.is_finite() {
            clip_scale.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.force_reduce_only = force_reduce_only;
        if self.force_reduce_only || self.clip_scale <= 0.0 {
            for side in [QuoteSide::Bid, QuoteSide::Ask] {
                if !self.is_reducing_side(side) {
                    self.sides[side.idx()].pending_place = None;
                }
            }
        }
        self.refresh_quotes(ts);
    }

    // ---- event entry points -----------------------------------------------

    pub fn on_event(&mut self, ev: LeadLagEvent) {
        match ev {
            LeadLagEvent::Lead(t) => self.on_lead_tick(t),
            LeadLagEvent::TargetBook(t) => self.on_target_tick(t),
            LeadLagEvent::TargetTrade(t) => self.on_target_trade(t),
        }
    }

    pub fn on_lead_tick(&mut self, t: LeadBookTick) {
        let ts = self.advance(t.ts_ms);
        if !valid_book(t.bid, t.bid_qty, t.ask, t.ask_qty) {
            return;
        }
        self.lead = Some(t);
        self.lead_ticks += 1;
        self.binance_spread_sum_bps += (t.ask - t.bid) / ((t.ask + t.bid) * 0.5) * BPS;
        self.update_basis();
        if let Some(micro) = self.lead_microprice() {
            self.lead_hist.push_back((ts, micro));
            let window = self.cfg.lead_momentum_window_ms;
            while self
                .lead_hist
                .front()
                .is_some_and(|(t0, _)| t0.saturating_add(window) < ts)
            {
                self.lead_hist.pop_front();
            }
        }
        self.after_event(ts);
    }

    pub fn on_target_tick(&mut self, t: TargetBookTick) {
        let ts = self.advance(t.ts_ms);
        if !valid_book(t.bid, t.bid_qty, t.ask, t.ask_qty) {
            return;
        }
        self.target = Some(t);
        self.target_ticks += 1;
        self.bybit_spread_sum_bps += (t.ask - t.bid) / ((t.ask + t.bid) * 0.5) * BPS;
        self.update_basis();
        self.fill_crossed_orders(ts);
        self.after_event(ts);
    }

    pub fn on_target_trade(&mut self, t: TargetPublicTrade) {
        let ts = self.advance(t.ts_ms);
        self.target_trades += 1;
        self.apply_trade(ts, t.price, t.qty, t.is_buyer_maker);
        self.after_event(ts);
    }

    /// Per-symbol summary. Markouts whose horizon has elapsed by `now_ms` are included even if
    /// no later event has settled them yet.
    pub fn summary(&self, now_ms: u64) -> SymbolPaperSummary {
        let mark = self.mark_mid();
        let mut markout_avg = [0.0_f64; 3];
        for (h, avg) in markout_avg.iter_mut().enumerate() {
            let mut sum = 0.0;
            let mut n = 0u64;
            for f in &self.fills {
                let v = f.markout(h).or_else(|| {
                    if f.ts_ms.saturating_add(MARKOUT_HORIZONS_MS[h]) <= now_ms {
                        mark.map(|m| f.compute_markout(m))
                    } else {
                        None
                    }
                });
                if let Some(v) = v {
                    sum += v;
                    n += 1;
                }
            }
            *avg = if n > 0 { sum / n as f64 } else { 0.0 };
        }
        let net = self.net_pnl_usd();
        let avg = |sum: f64, n: u64| if n > 0 { sum / n as f64 } else { 0.0 };
        SymbolPaperSummary {
            symbol: self.cfg.symbol.clone(),
            lead_ticks: self.lead_ticks,
            target_ticks: self.target_ticks,
            target_trades: self.target_trades,
            quotes_placed: self.quotes_placed,
            cancels_sent: self.cancels_sent,
            cancel_first_saves: self.cancel_first_saves,
            momentum_veto_cancels: self.momentum_veto_cancels,
            fills_count: self.fills.len() as u64,
            buy_fills: self.buy_fills,
            sell_fills: self.sell_fills,
            total_volume_usd: self.total_volume,
            fees_paid_usd: self.fees_paid,
            realized_pnl_usd: self.realized_pnl,
            unrealized_pnl_usd: self.unrealized_pnl(),
            net_pnl_usd: net,
            net_pnl_bps_per_volume: if self.total_volume > 0.0 {
                net / self.total_volume * BPS
            } else {
                0.0
            },
            max_drawdown_usd: self.max_drawdown,
            ending_inventory_usd: self.inventory_usd(),
            kill_switch_triggered: self.kill,
            avg_markout_1s_bps: markout_avg[0],
            avg_markout_5s_bps: markout_avg[1],
            avg_markout_30s_bps: markout_avg[2],
            avg_bybit_spread_bps: avg(self.bybit_spread_sum_bps, self.target_ticks),
            avg_binance_spread_bps: avg(self.binance_spread_sum_bps, self.lead_ticks),
        }
    }

    // ---- time / action processing -----------------------------------------

    fn advance(&mut self, ts_ms: u64) -> u64 {
        let ts = ts_ms.max(self.now_ms);
        self.now_ms = ts;
        self.process_due_actions(ts);
        self.settle_markouts(ts);
        ts
    }

    fn process_due_actions(&mut self, ts: u64) {
        let mut due: Vec<(u64, u8, usize)> = Vec::new();
        for idx in 0..2 {
            if let Some(c) = &self.sides[idx].pending_cancel {
                if c.eff_ms <= ts {
                    due.push((c.eff_ms, 0, idx));
                }
            }
            if let Some(p) = &self.sides[idx].pending_place {
                if p.eff_ms <= ts {
                    due.push((p.eff_ms, 1, idx));
                }
            }
        }
        if due.is_empty() {
            return;
        }
        due.sort_unstable();
        for (_, kind, idx) in due {
            if kind == 0 {
                self.apply_cancel(idx);
            } else {
                self.apply_place(idx);
            }
        }
    }

    fn apply_cancel(&mut self, idx: usize) {
        let Some(c) = self.sides[idx].pending_cancel.take() else {
            return;
        };
        if self.sides[idx].live.map(|o| o.id) == Some(c.order_id) {
            self.sides[idx].live = None;
            if matches!(
                c.reason,
                CancelReason::EdgeTrigger | CancelReason::MomentumVeto
            ) {
                self.cancel_first_saves += 1;
            }
        }
    }

    fn apply_place(&mut self, idx: usize) {
        let Some(pp) = self.sides[idx].pending_place.take() else {
            return;
        };
        if self.kill || self.sides[idx].live.is_some() {
            return;
        }
        let Some(t) = self.target else {
            return;
        };
        let tick = self.cfg.tick_size;
        let t_bid = (t.bid / tick).round() as i64;
        let t_ask = (t.ask / tick).round() as i64;
        let queue_ahead = if idx == QuoteSide::Bid.idx() {
            if pp.price_ticks >= t_ask {
                self.post_only_rejects += 1;
                return;
            }
            if pp.price_ticks == t_bid {
                t.bid_qty
            } else if pp.price_ticks > t_bid {
                0.0
            } else {
                t.bid_qty * 2.0
            }
        } else {
            if pp.price_ticks <= t_bid {
                self.post_only_rejects += 1;
                return;
            }
            if pp.price_ticks == t_ask {
                t.ask_qty
            } else if pp.price_ticks < t_ask {
                0.0
            } else {
                t.ask_qty * 2.0
            }
        };
        let id = self.next_order_id;
        self.next_order_id += 1;
        self.quotes_placed += 1;
        self.sides[idx].live = Some(Resting {
            id,
            price_ticks: pp.price_ticks,
            qty_remaining: pp.qty,
            queue_ahead,
            live_since_ms: pp.eff_ms,
        });
    }

    // ---- fills ---------------------------------------------------------------

    fn apply_trade(&mut self, ts: u64, price: f64, qty: f64, is_buyer_maker: bool) {
        if !(price.is_finite() && qty.is_finite() && price > 0.0 && qty > 0.0) {
            return;
        }
        let pt = (price / self.cfg.tick_size).round() as i64;
        let idx = if is_buyer_maker {
            QuoteSide::Bid.idx()
        } else {
            QuoteSide::Ask.idx()
        };
        let Some(mut o) = self.sides[idx].live else {
            return;
        };
        // `through`: the trade printed strictly beyond our price (we were swept).
        let through = if is_buyer_maker {
            pt < o.price_ticks
        } else {
            pt > o.price_ticks
        };
        let fill_qty;
        let adverse;
        if through {
            fill_qty = o.qty_remaining;
            adverse = true;
        } else if pt == o.price_ticks {
            let consumed = o.queue_ahead.min(qty);
            o.queue_ahead -= consumed;
            let excess = qty - consumed;
            fill_qty = o.qty_remaining.min(excess.max(0.0));
            adverse = false;
            self.sides[idx].live = Some(o);
        } else {
            return;
        }
        if fill_qty > QTY_EPS {
            self.fill_order(idx, fill_qty, ts, adverse);
        }
    }

    fn fill_crossed_orders(&mut self, ts: u64) {
        let Some(t) = self.target else {
            return;
        };
        let tick = self.cfg.tick_size;
        let t_bid = (t.bid / tick).round() as i64;
        let t_ask = (t.ask / tick).round() as i64;
        if let Some(o) = self.sides[QuoteSide::Bid.idx()].live {
            if t_ask <= o.price_ticks {
                self.fill_order(QuoteSide::Bid.idx(), o.qty_remaining, ts, true);
            }
        }
        if let Some(o) = self.sides[QuoteSide::Ask.idx()].live {
            if t_bid >= o.price_ticks {
                self.fill_order(QuoteSide::Ask.idx(), o.qty_remaining, ts, true);
            }
        }
    }

    fn fill_order(&mut self, idx: usize, qty: f64, ts: u64, adverse: bool) {
        let Some(mut o) = self.sides[idx].live else {
            return;
        };
        let qty = qty.min(o.qty_remaining);
        o.qty_remaining -= qty;
        let (order_id, price_ticks) = (o.id, o.price_ticks);
        if o.qty_remaining <= QTY_EPS {
            self.sides[idx].live = None;
        } else {
            self.sides[idx].live = Some(o);
        }
        let side = if idx == QuoteSide::Bid.idx() {
            QuoteSide::Bid
        } else {
            QuoteSide::Ask
        };
        self.record_fill(side, order_id, price_ticks, qty, ts, adverse);
    }

    fn record_fill(
        &mut self,
        side: QuoteSide,
        order_id: u64,
        price_ticks: i64,
        qty: f64,
        ts: u64,
        adverse: bool,
    ) {
        let price = price_ticks as f64 * self.cfg.tick_size;
        let notional = price * qty;
        let fee = notional * self.cfg.maker_fee_bps / BPS;
        let signed = match side {
            QuoteSide::Bid => qty,
            QuoteSide::Ask => -qty,
        };
        let pos = self.pos_qty;
        let mut realized_delta = 0.0;
        if pos == 0.0 || pos.signum() == signed.signum() {
            if pos.abs() <= QTY_EPS {
                self.pos_opened_ms = Some(ts);
            }
            let new_pos = pos + signed;
            self.avg_cost = (pos.abs() * self.avg_cost + qty * price) / new_pos.abs();
            self.pos_qty = new_pos;
        } else {
            let closing = qty.min(pos.abs());
            realized_delta = if pos > 0.0 {
                (price - self.avg_cost) * closing
            } else {
                (self.avg_cost - price) * closing
            };
            let remaining = qty - closing;
            self.pos_qty = pos + signed;
            if remaining > QTY_EPS {
                self.avg_cost = price;
                self.pos_opened_ms = Some(ts);
            } else if self.pos_qty.abs() < QTY_EPS {
                self.pos_qty = 0.0;
                self.avg_cost = 0.0;
                self.pos_opened_ms = None;
            }
        }
        self.realized_pnl += realized_delta;
        self.fees_paid += fee;
        self.total_volume += notional;
        self.last_fill_price = price;
        match side {
            QuoteSide::Bid => self.buy_fills += 1,
            QuoteSide::Ask => self.sell_fills += 1,
        }
        let fill_idx = self.fills.len();
        let fill_id = self.next_fill_id;
        self.next_fill_id += 1;
        self.fills.push(FillRecord {
            fill_id,
            order_id,
            ts_ms: ts,
            side,
            price,
            qty,
            notional_usd: notional,
            fee_usd: fee,
            is_adverse_cross: adverse,
            realized_pnl_usd: realized_delta,
            inventory_after_usd: self.inventory_usd(),
            markout_1s_bps: None,
            markout_5s_bps: None,
            markout_30s_bps: None,
        });
        for (h, horizon) in MARKOUT_HORIZONS_MS.iter().enumerate() {
            self.pending_markouts.push(PendingMarkout {
                fill_idx,
                horizon_idx: h,
                due_ms: ts.saturating_add(*horizon),
            });
        }
    }

    fn settle_markouts(&mut self, ts: u64) {
        if self.pending_markouts.is_empty() {
            return;
        }
        let Some(mark) = self.mark_mid() else {
            return;
        };
        let pending = std::mem::take(&mut self.pending_markouts);
        for pm in pending {
            if pm.due_ms <= ts {
                let v = self.fills[pm.fill_idx].compute_markout(mark);
                self.fills[pm.fill_idx].set_markout(pm.horizon_idx, v);
            } else {
                self.pending_markouts.push(pm);
            }
        }
    }

    // ---- pricing / risk --------------------------------------------------------

    fn update_basis(&mut self) {
        let (Some(micro), Some(t)) = (self.lead_microprice(), self.target) else {
            return;
        };
        let bybit_mid = (t.bid + t.ask) * 0.5;
        let sample = (micro / bybit_mid - 1.0) * BPS;
        self.ema_basis_bps = Some(match self.ema_basis_bps {
            None => sample,
            Some(e) => e + self.cfg.basis_ema_alpha * (sample - e),
        });
    }

    fn mark_mid(&self) -> Option<f64> {
        if let Some(t) = self.target {
            return Some((t.bid + t.ask) * 0.5);
        }
        self.lead.map(|l| (l.bid + l.ask) * 0.5)
    }

    fn mark_price(&self) -> f64 {
        self.mark_mid().unwrap_or(self.last_fill_price)
    }

    fn unrealized_pnl(&self) -> f64 {
        if self.pos_qty == 0.0 {
            0.0
        } else {
            self.pos_qty * (self.mark_price() - self.avg_cost)
        }
    }

    fn update_risk(&mut self, ts: u64) {
        let net = self.net_pnl_usd();
        self.peak_net = self.peak_net.max(net);
        self.max_drawdown = self.max_drawdown.max(self.peak_net - net);
        if !self.kill && net <= -self.cfg.daily_kill_switch_loss_usd {
            self.kill = true;
            for idx in 0..2 {
                self.sides[idx].pending_place = None;
                if self.sides[idx].live.is_some() && self.sides[idx].pending_cancel.is_none() {
                    self.schedule_cancel(idx, CancelReason::RiskHalt, ts);
                }
            }
        }
    }

    fn after_event(&mut self, ts: u64) {
        self.update_risk(ts);
        self.refresh_quotes(ts);
    }

    // ---- quoting --------------------------------------------------------------

    fn schedule_cancel(&mut self, idx: usize, reason: CancelReason, ts: u64) {
        let Some(o) = self.sides[idx].live else {
            return;
        };
        self.sides[idx].pending_cancel = Some(PendingCancel {
            eff_ms: ts.saturating_add(self.cfg.simulated_order_latency_ms),
            order_id: o.id,
            reason,
        });
        self.cancels_sent += 1;
    }

    fn schedule_place(&mut self, idx: usize, desired: Option<(i64, f64)>, ts: u64) {
        let Some((price_ticks, qty)) = desired else {
            return;
        };
        if self.sides[idx].pending_place.is_none() {
            self.sides[idx].pending_place = Some(PendingPlace {
                eff_ms: ts.saturating_add(self.cfg.simulated_order_latency_ms),
                price_ticks,
                qty,
            });
        }
    }

    /// Binance microprice momentum over `lead_momentum_window_ms`: `+1` upward burst
    /// (`> +veto` bps), `-1` downward burst (`< -veto` bps), `0` otherwise / disabled.
    fn momentum_dir(&self) -> i8 {
        let veto = self.cfg.lead_momentum_veto_bps;
        let window = self.cfg.lead_momentum_window_ms;
        if veto <= 0.0 || window == 0 {
            return 0;
        }
        let start = self.now_ms.saturating_sub(window);
        let mut in_window = self.lead_hist.iter().filter(|(ts, _)| *ts >= start);
        let (Some(&(_, first)), Some(&(_, last))) = (in_window.next(), in_window.next_back()) else {
            return 0;
        };
        if first <= 0.0 {
            return 0;
        }
        let ret_bps = (last / first - 1.0) * BPS;
        if ret_bps > veto {
            1
        } else if ret_bps < -veto {
            -1
        } else {
            0
        }
    }

    #[inline]
    fn cost_anchored_mode(&self) -> bool {
        self.cfg.min_take_profit_ticks > 0
            || self.cfg.passive_hold_ms > 0
            || self.cfg.hard_flatten_ms > 0
            || self.cfg.position_stop_loss_bps > 0.0
    }

    /// Exit phase when `cost_anchored_mode()` is active:
    /// `0` = off, `1` = +min_take_profit_ticks hold, `2` = 0-tick scratch, `3` = urgent/stop flatten.
    fn reducing_phase(&self) -> u8 {
        if !self.cost_anchored_mode() || self.pos_qty.abs() <= QTY_EPS {
            return 0;
        }
        let pos_age_ms = self
            .pos_opened_ms
            .map(|t0| self.now_ms.saturating_sub(t0))
            .unwrap_or(0);
        let unrealized_bps = if self.avg_cost > 0.0 {
            self.pos_qty.signum() * (self.mark_price() / self.avg_cost - 1.0) * BPS
        } else {
            0.0
        };
        let stop_triggered = self.cfg.position_stop_loss_bps > 0.0
            && unrealized_bps <= -self.cfg.position_stop_loss_bps;
        let hard_aged = self.cfg.hard_flatten_ms > 0 && pos_age_ms >= self.cfg.hard_flatten_ms;
        if stop_triggered || hard_aged {
            return 3;
        }
        let soft_aged_or_stacked = (self.cfg.passive_hold_ms > 0
            && pos_age_ms >= self.cfg.passive_hold_ms)
            || (self.cfg.soft_flatten_usd > 0.0
                && self.inventory_usd().abs() >= self.cfg.soft_flatten_usd);
        if soft_aged_or_stacked {
            2
        } else {
            1
        }
    }

    /// `true` when `side` is the inventory-reducing (flattening) side and flatten urgency is on.
    fn is_reducing_side(&self, side: QuoteSide) -> bool {
        if self.cost_anchored_mode() {
            return match side {
                QuoteSide::Bid => self.pos_qty < -QTY_EPS,
                QuoteSide::Ask => self.pos_qty > QTY_EPS,
            };
        }
        if self.cfg.flatten_min_edge_over_fee_bps < 0.0 {
            return false;
        }
        let inv = self.inventory_usd();
        match side {
            QuoteSide::Bid => inv < -FLATTEN_INVENTORY_USD,
            QuoteSide::Ask => inv > FLATTEN_INVENTORY_USD,
        }
    }

    /// Desired post-only quote `(price_ticks, qty)` for `side`, or `None` when quoting is
    /// disallowed (reduce-only, momentum veto, coarse-tick gate, size limits, invalid book).
    ///
    /// `apply_gate == false` drops the coarse-tick favored-half gate; it is used to decide whether
    /// an already-resting quote may stay (hysteresis: it is only pulled below `cancel_tick_fraction`).
    fn desired_quote(
        &self,
        side: QuoteSide,
        res: f64,
        t: &TargetBookTick,
        apply_gate: bool,
    ) -> Option<(i64, f64)> {
        let cfg = &self.cfg;
        let tick = cfg.tick_size;
        let inv = self.inventory_usd();
        let t_bid = (t.bid / tick).round() as i64;
        let t_ask = (t.ask / tick).round() as i64;
        let spread_bps = (t.ask - t.bid) / ((t.ask + t.bid) * 0.5) * BPS;

        // Binance burst veto: never offer into an upward burst / bid into a downward dump.
        let dir = self.momentum_dir();
        if (side == QuoteSide::Ask && dir > 0) || (side == QuoteSide::Bid && dir < 0) {
            return None;
        }

        // Inventory-reducing side uses the lighter flatten edge and bypasses the tick gate.
        let reducing = self.is_reducing_side(side);
        if !reducing
            && (self.force_reduce_only
                || self.clip_scale <= 0.0
                || self.lead_ticks < cfg.warmup_lead_ticks)
        {
            return None;
        }
        let phase = if reducing { self.reducing_phase() } else { 0 };
        let flatten_hs = cfg.maker_fee_bps + cfg.flatten_min_edge_over_fee_bps.max(0.0);
        let hs = if reducing {
            flatten_hs
        } else {
            cfg.half_spread_bps()
        };
        let hs_offset = res * hs / BPS;
        let gate_offset = if reducing || !apply_gate {
            0.0
        } else {
            cfg.place_tick_fraction * tick
        };
        // Coarse tick: the favored-half gate (not the fee edge) is the binding constraint.
        let gate_binding = gate_offset > hs_offset;
        let offset = hs_offset.max(gate_offset);
        let may_step_inside = spread_bps > 2.0 * hs;

        let (price_ticks, usd_cap) = match side {
            QuoteSide::Bid => {
                if !reducing && inv >= cfg.reduce_only_threshold_usd {
                    return None;
                }
                let mut p = floor_div(res - offset, tick).min(t_ask - 1);
                if !may_step_inside && phase == 0 {
                    p = p.min(t_bid);
                }
                if phase == 1 && self.avg_cost > 0.0 {
                    let tp_ceil = floor_div(self.avg_cost, tick) - cfg.min_take_profit_ticks;
                    p = p.min(tp_ceil).min(t_ask - 1);
                } else if phase == 2 && self.avg_cost > 0.0 {
                    let scratch_ceil = floor_div(self.avg_cost, tick);
                    p = p.min(scratch_ceil).min(t_ask - 1);
                }
                if gate_binding && p < t_bid {
                    return None;
                }
                (p, cfg.max_notional_usd - inv)
            }
            QuoteSide::Ask => {
                if !reducing && inv <= -cfg.reduce_only_threshold_usd {
                    return None;
                }
                let mut p = ceil_div(res + offset, tick).max(t_bid + 1);
                if !may_step_inside && phase == 0 {
                    p = p.max(t_ask);
                }
                if phase == 1 && self.avg_cost > 0.0 {
                    let tp_floor = ceil_div(self.avg_cost, tick) + cfg.min_take_profit_ticks;
                    p = p.max(tp_floor).max(t_bid + 1);
                } else if phase == 2 && self.avg_cost > 0.0 {
                    let scratch_floor = ceil_div(self.avg_cost, tick);
                    p = p.max(scratch_floor).max(t_bid + 1);
                }
                if gate_binding && p > t_ask {
                    return None;
                }
                (p, cfg.max_notional_usd + inv)
            }
        };
        if price_ticks <= 0 {
            return None;
        }
        let price = price_ticks as f64 * tick;
        let qty = if reducing && self.cost_anchored_mode() {
            let pos_lots = floor_div(self.pos_qty.abs(), cfg.lot_size) as f64 * cfg.lot_size;
            let clip_lots =
                floor_div((cfg.order_clip_usd * 1.5) / price, cfg.lot_size) as f64 * cfg.lot_size;
            pos_lots.min(clip_lots.max(cfg.min_order_qty))
        } else {
            let eff_clip = if reducing {
                cfg.order_clip_usd
            } else {
                cfg.order_clip_usd * self.clip_scale
            };
            let usd = eff_clip.min(usd_cap);
            if usd < cfg.min_notional_usd {
                return None;
            }
            floor_div(usd / price, cfg.lot_size) as f64 * cfg.lot_size
        };
        if qty < cfg.min_order_qty || qty * price < cfg.min_notional_usd {
            return None;
        }
        Some((price_ticks, qty))
    }

    fn refresh_quotes(&mut self, ts: u64) {
        if self.kill || !self.cfg_ok {
            return;
        }
        let (Some(t), Some(res)) = (self.target, self.reservation_price()) else {
            return;
        };
        if self.lead.is_none() || !res.is_finite() || res <= 0.0 {
            return;
        }
        let tick_bps = self.cfg.tick_size / ((t.bid + t.ask) * 0.5) * BPS;
        let bid_new = self.desired_quote(QuoteSide::Bid, res, &t, true);
        let ask_new = self.desired_quote(QuoteSide::Ask, res, &t, true);
        let bid_keep = self.desired_quote(QuoteSide::Bid, res, &t, false);
        let ask_keep = self.desired_quote(QuoteSide::Ask, res, &t, false);
        self.reconcile_side(QuoteSide::Bid, bid_new, bid_keep, res, tick_bps, ts);
        self.reconcile_side(QuoteSide::Ask, ask_new, ask_keep, res, tick_bps, ts);
    }

    fn reconcile_side(
        &mut self,
        side: QuoteSide,
        desired: Option<(i64, f64)>,
        desired_keep: Option<(i64, f64)>,
        res: f64,
        tick_bps: f64,
        ts: u64,
    ) {
        // `desired` (gated) places new quotes; `desired_keep` (gate-free) judges resting ones.
        let idx = side.idx();
        let tick = self.cfg.tick_size;

        // Momentum veto: drop any not-yet-live request and Cancel-First the resting quote.
        let dir = self.momentum_dir();
        let vetoed = (side == QuoteSide::Ask && dir > 0) || (side == QuoteSide::Bid && dir < 0);
        if vetoed {
            self.sides[idx].pending_place = None;
            if self.sides[idx].live.is_some() && self.sides[idx].pending_cancel.is_none() {
                self.schedule_cancel(idx, CancelReason::MomentumVeto, ts);
                self.momentum_veto_cancels += 1;
            }
            return;
        }

        let Some(o) = self.sides[idx].live else {
            self.schedule_place(idx, desired, ts);
            return;
        };
        if self.sides[idx].pending_cancel.is_some() {
            return;
        }
        let price = o.price_ticks as f64 * tick;
        let gross_edge_bps = match side {
            QuoteSide::Bid => (res - price) / res * BPS,
            QuoteSide::Ask => (price - res) / res * BPS,
        };
        let reducing = self.is_reducing_side(side);
        let phase = if reducing { self.reducing_phase() } else { 0 };
        let net_trigger = if reducing {
            FLATTEN_CANCEL_NET_EDGE_BPS
        } else {
            self.cfg.cancel_trigger_edge_bps
        };
        let tick_trigger = !reducing
            && self.cfg.cancel_tick_fraction > 0.0
            && gross_edge_bps < self.cfg.cancel_tick_fraction * tick_bps;
        // Cancel-First on entry quotes (or Phase-0/3 urgent flatten); Phase-1/2 cost-anchored
        // take-profit/scratch orders keep queue priority when fair value reaches our target!
        let edge_cancel =
            !(reducing && (phase == 1 || phase == 2)) && (gross_edge_bps - self.cfg.maker_fee_bps <= net_trigger);
        if edge_cancel || tick_trigger {
            self.schedule_cancel(idx, CancelReason::EdgeTrigger, ts);
            self.schedule_place(idx, desired, ts);
            return;
        }
        match desired_keep {
            None => self.schedule_cancel(idx, CancelReason::RiskHalt, ts),
            Some((dp, _)) => {
                if o.price_ticks == dp {
                    return;
                }
                // In Phase 1, keep resting take-profit at `avg_cost + 1 tick` rather than chasing
                // deeper away when fair value flickers higher, so we keep front-of-queue priority.
                if reducing && phase == 1 {
                    let violates_tp = match side {
                        QuoteSide::Ask => o.price_ticks < ceil_div(self.avg_cost, tick) + self.cfg.min_take_profit_ticks,
                        QuoteSide::Bid => o.price_ticks > floor_div(self.avg_cost, tick) - self.cfg.min_take_profit_ticks,
                    };
                    if !violates_tp {
                        return;
                    }
                }
                let more_aggressive = match side {
                    QuoteSide::Bid => o.price_ticks > dp,
                    QuoteSide::Ask => o.price_ticks < dp,
                };
                let improve_ticks = match side {
                    QuoteSide::Bid => dp - o.price_ticks,
                    QuoteSide::Ask => o.price_ticks - dp,
                };
                let improve_bps = improve_ticks as f64 * tick / price * BPS;
                let aged = ts.saturating_sub(o.live_since_ms) >= self.cfg.min_quote_life_ms;
                if (more_aggressive || improve_bps >= CHASE_IMPROVEMENT_BPS) && aged {
                    self.schedule_cancel(idx, CancelReason::Requote, ts);
                    self.schedule_place(idx, desired, ts);
                }
            }
        }
    }
}

// ============================================================================
// 5. Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> LeadLagMakerConfig {
        LeadLagMakerConfig::new("TESTUSDT", 0.0001, 0.001, 1.0, 5.0)
    }

    fn lead(ts: u64, bid: f64, ask: f64) -> LeadBookTick {
        LeadBookTick {
            ts_ms: ts,
            bid,
            bid_qty: 1_000.0,
            ask,
            ask_qty: 1_000.0,
        }
    }

    fn tgt(ts: u64, bid: f64, ask: f64) -> TargetBookTick {
        TargetBookTick {
            ts_ms: ts,
            bid,
            bid_qty: 1_000.0,
            ask,
            ask_qty: 1_000.0,
        }
    }

    fn sell_trade(ts: u64, price: f64, qty: f64) -> TargetPublicTrade {
        TargetPublicTrade {
            ts_ms: ts,
            price,
            qty,
            is_buyer_maker: true,
        }
    }

    fn buy_trade(ts: u64, price: f64, qty: f64) -> TargetPublicTrade {
        TargetPublicTrade {
            ts_ms: ts,
            price,
            qty,
            is_buyer_maker: false,
        }
    }

    #[test]
    fn config_defaults_validate_and_reject_bad_values() {
        assert!(LeadLagMakerConfig::default().validate().is_ok());
        let mut c = cfg();
        assert!(c.validate().is_ok());
        assert_eq!(c.equity_usd, 100.0);
        assert_eq!(c.max_notional_usd, 120.0);
        assert_eq!(c.half_spread_bps(), 3.0);
        c.tick_size = 0.0;
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.max_notional_usd = 200.0; // > 1.2x equity
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.min_edge_over_fee_bps = 0.4; // <= cancel trigger -> self-cancelling quotes
        assert!(c.validate().is_err());
    }

    #[test]
    fn coarse_tick_queue_depletion_round_trip_nets_positive_after_four_bps_fees() {
        // KORUUSDT-like: 13.7 bps Bybit spread. min_edge 5 -> half spread 7 bps -> 2*hs = 14 > 13.7
        // so the maker may NOT step inside the spread and rests at/behind the BBO.
        let mut c = cfg();
        c.min_edge_over_fee_bps = 5.0;
        c.lot_size = 0.1;
        let mut e = LeadLagPaperEngine::new(c);
        e.on_lead_tick(lead(0, 0.7299, 0.7301));
        e.on_target_tick(tgt(0, 0.7295, 0.7305));
        e.on_target_tick(tgt(100, 0.7295, 0.7305));

        let bid = e.resting_quote(QuoteSide::Bid).expect("bid must rest");
        let ask = e.resting_quote(QuoteSide::Ask).expect("ask must rest");
        assert!((bid.price - 0.7294).abs() < 1e-9, "bid {}", bid.price);
        assert!((ask.price - 0.7306).abs() < 1e-9, "ask {}", ask.price);
        // Behind the BBO -> `2x` the displayed level size ahead of us.
        assert_eq!(bid.queue_ahead, 2_000.0);
        assert_eq!(ask.queue_ahead, 2_000.0);

        // Queue depletion at our bid price: 1500 does not reach us, 600 more does.
        e.on_target_trade(sell_trade(200, 0.7294, 1_500.0));
        assert_eq!(e.summary(200).fills_count, 0);
        assert_eq!(e.resting_quote(QuoteSide::Bid).unwrap().queue_ahead, 500.0);
        e.on_target_trade(sell_trade(300, 0.7294, 600.0));
        assert_eq!(e.summary(300).buy_fills, 1);
        assert!(!e.fills()[0].is_adverse_cross);

        // Sell leg: market buys at our ask price deplete the ask queue.
        e.on_target_trade(buy_trade(400, 0.7306, 1_200.0));
        assert_eq!(e.summary(400).sell_fills, 0);
        e.on_target_trade(buy_trade(500, 0.7306, 1_000.0));
        let s = e.summary(500);
        assert_eq!(s.sell_fills, 1);
        assert_eq!(s.buy_fills, 1);
        assert!(s.realized_pnl_usd > 0.0);
        assert!(s.net_pnl_usd > 0.0, "net {}", s.net_pnl_usd);
        // Exact fees: 2 bps of every fill's notional (4 bps for the round trip).
        let fee_bps = s.fees_paid_usd / s.total_volume_usd * BPS;
        assert!((fee_bps - 2.0).abs() < 1e-9, "fee bps {fee_bps}");
        assert!(!s.kill_switch_triggered);
    }

    fn run_toxic_sweep(latency_ms: u64) -> (SymbolPaperSummary, Vec<FillRecord>) {
        let mut c = cfg();
        c.simulated_order_latency_ms = latency_ms;
        let mut e = LeadLagPaperEngine::new(c);
        e.on_lead_tick(lead(0, 0.9999, 1.0001));
        e.on_target_tick(tgt(0, 0.9995, 1.0005));
        e.on_target_tick(tgt(500, 0.9995, 1.0005));
        assert!((e.resting_quote(QuoteSide::Bid).unwrap().price - 0.9997).abs() < 1e-9);
        // Binance drops ~14 bps first; Bybit is still stale.
        e.on_lead_tick(lead(1_000, 0.9985, 0.9987));
        // Toxic market sell sweeps through our stale bid while Bybit is still stale.
        e.on_target_trade(sell_trade(1_050, 0.9996, 5_000.0));
        // Bybit catches up, then 1s markout becomes due.
        e.on_target_tick(tgt(1_100, 0.9984, 0.9988));
        e.on_target_tick(tgt(2_100, 0.9984, 0.9988));
        (e.summary(2_100), e.fills().to_vec())
    }

    #[test]
    fn cancel_first_beats_toxic_sweep_at_10ms_but_loses_at_150ms_latency() {
        let (fast, fast_fills) = run_toxic_sweep(10);
        assert_eq!(fast.fills_count, 0, "10 ms cancel lands before the sweep");
        assert!(fast_fills.is_empty());
        assert!(fast.cancel_first_saves >= 1);
        assert!(fast.cancels_sent >= 1);

        let (slow, slow_fills) = run_toxic_sweep(150);
        assert_eq!(slow.buy_fills, 1, "150 ms latency eats the toxic fill");
        assert!(slow_fills[0].is_adverse_cross);
        assert!((slow_fills[0].price - 0.9997).abs() < 1e-9);
        assert_eq!(slow.cancel_first_saves, 0);
        assert!(
            slow.avg_markout_1s_bps < -5.0,
            "1s markout {}",
            slow.avg_markout_1s_bps
        );
        assert!(slow_fills[0].markout_1s_bps.unwrap() < -5.0);
        assert!(slow.net_pnl_usd < 0.0);
    }

    /// Drive three bid fills (`~$20` each) at constant market, returning the engine.
    fn engine_with_three_bid_fills() -> LeadLagPaperEngine {
        let mut e = LeadLagPaperEngine::new(cfg());
        e.on_lead_tick(lead(0, 0.9999, 1.0001));
        e.on_target_tick(tgt(0, 0.9995, 1.0005));
        let mut ts = 100;
        for _ in 0..3 {
            e.on_target_tick(tgt(ts, 0.9995, 1.0005));
            assert!(e.resting_quote(QuoteSide::Bid).is_some(), "bid must rest");
            ts += 100;
            e.on_target_trade(sell_trade(ts, 0.9990, 5_000.0));
            ts += 100;
        }
        e
    }

    #[test]
    fn inventory_skew_and_reduce_only_suppress_buys_at_sixty_dollars() {
        let mut e = engine_with_three_bid_fills();
        assert_eq!(e.summary(1_000).buy_fills, 3);
        let inv = e.inventory_usd();
        assert!(inv >= 60.0, "inventory {inv}");
        // Positive inventory skews the reservation price below fair.
        let fair = e.fair_price().unwrap();
        let res = e.reservation_price().unwrap();
        assert!(res < fair, "reservation {res} must be below fair {fair}");

        // Reduce-only: no further bids, however long we wait or however often it is swept.
        for k in 0..10u64 {
            e.on_target_tick(tgt(1_000 + k * 100, 0.9995, 1.0005));
            e.on_target_trade(sell_trade(1_050 + k * 100, 0.9990, 5_000.0));
        }
        assert!(e.resting_quote(QuoteSide::Bid).is_none());
        assert_eq!(e.summary(3_000).buy_fills, 3);
        // The inventory-reducing Ask is still quoted.
        assert!(e.resting_quote(QuoteSide::Ask).is_some());
    }

    #[test]
    fn hard_three_dollar_kill_switch_trips_and_blocks_all_quotes() {
        let mut e = engine_with_three_bid_fills();
        assert!(!e.kill_switch_triggered());
        let placed_before = e.summary(1_000).quotes_placed;
        // Market crashes ~6%: long ~$60 loses > $3.
        e.on_lead_tick(lead(2_000, 0.9395, 0.9405));
        e.on_target_tick(tgt(2_000, 0.9395, 0.9405));
        let s = e.summary(2_000);
        assert!(s.net_pnl_usd <= -3.0, "net {}", s.net_pnl_usd);
        assert!(s.kill_switch_triggered);
        assert!(s.max_drawdown_usd >= 3.0);
        // Cancels land after the latency window and nothing is ever quoted again.
        for k in 0..20u64 {
            e.on_lead_tick(lead(2_100 + k * 100, 0.9395, 0.9405));
            e.on_target_tick(tgt(2_100 + k * 100, 0.9395, 0.9405));
        }
        assert!(e.resting_quote(QuoteSide::Bid).is_none());
        assert!(e.resting_quote(QuoteSide::Ask).is_none());
        assert_eq!(e.summary(5_000).quotes_placed, placed_before);
    }

    #[test]
    fn post_only_never_crosses_target_bbo_under_random_flow() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut rnd = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut c = cfg();
        c.simulated_order_latency_ms = 5;
        let mut e = LeadLagPaperEngine::new(c);
        let tick = 0.0001;
        let mut mid_ticks: i64 = 10_000;
        let mut ts = 0u64;
        let mut checks = 0u32;
        for _ in 0..4_000 {
            ts += 1 + rnd() % 40;
            mid_ticks = (mid_ticks + (rnd() % 7) as i64 - 3).clamp(9_000, 11_000);
            let half = 1 + (rnd() % 12) as i64; // 1..12 ticks half-spread
            let bid = (mid_ticks - half) as f64 * tick;
            let ask = (mid_ticks + half) as f64 * tick;
            match rnd() % 3 {
                0 => e.on_lead_tick(lead(ts, bid, ask)),
                1 => e.on_target_tick(tgt(ts, bid, ask)),
                _ => {
                    let sell = rnd() % 2 == 0;
                    let px = if sell { bid } else { ask };
                    let px = px + ((rnd() % 3) as f64 - 1.0) * tick;
                    e.on_target_trade(TargetPublicTrade {
                        ts_ms: ts,
                        price: px,
                        qty: 1.0 + (rnd() % 800) as f64,
                        is_buyer_maker: sell,
                    });
                }
            }
            if let Some(t) = e.target {
                let t_bid = (t.bid / tick).round() as i64;
                let t_ask = (t.ask / tick).round() as i64;
                if let Some(o) = e.sides[QuoteSide::Bid.idx()].live {
                    assert!(o.price_ticks < t_ask, "bid {} crosses ask {t_ask}", o.price_ticks);
                    checks += 1;
                }
                if let Some(o) = e.sides[QuoteSide::Ask.idx()].live {
                    assert!(o.price_ticks > t_bid, "ask {} crosses bid {t_bid}", o.price_ticks);
                    checks += 1;
                }
            }
        }
        assert!(checks > 100, "invariant must be exercised, got {checks}");
        assert!(e.summary(ts).quotes_placed > 50);
    }

    #[test]
    fn static_basis_is_filtered_and_only_binance_innovation_moves_fair_price() {
        let mut e = LeadLagPaperEngine::new(cfg());
        // Binance trades a constant +10 bps above Bybit (funding basis).
        for k in 0..200u64 {
            e.on_lead_tick(lead(k * 10, 1.0009, 1.0011));
            e.on_target_tick(tgt(k * 10, 0.9999, 1.0001));
        }
        let ema = e.ema_basis_bps().unwrap();
        assert!((ema - 10.0).abs() < 0.05, "ema {ema}");
        let fair = e.fair_price().unwrap();
        assert!((fair - 1.0).abs() < 1e-5, "fair {fair}");
        // A genuine +5 bps Binance innovation moves fair by ~+5 bps (not absorbed by the EMA).
        e.on_lead_tick(lead(5_000, 1.0014, 1.0016));
        let fair2 = e.fair_price().unwrap();
        let move_bps = (fair2 / fair - 1.0) * BPS;
        assert!(move_bps > 4.5 && move_bps < 5.2, "move {move_bps}");
    }

    #[test]
    fn steps_inside_wide_fine_tick_spread_but_joins_bbo_on_tight_spread() {
        // RIVER-like wide fine-tick book: 20 bps spread, 1 bp ticks -> step inside, front of queue.
        let mut wide = LeadLagPaperEngine::new(LeadLagMakerConfig::new(
            "RIVERUSDT", 0.001, 0.01, 0.1, 5.0,
        ));
        wide.on_lead_tick(lead(0, 9.999, 10.001));
        wide.on_target_tick(tgt(0, 9.990, 10.010));
        wide.on_target_tick(tgt(100, 9.990, 10.010));
        let b = wide.resting_quote(QuoteSide::Bid).unwrap();
        let a = wide.resting_quote(QuoteSide::Ask).unwrap();
        assert!(b.price > 9.990 && b.price < 10.010);
        assert!(a.price < 10.010 && a.price > 9.990);
        assert_eq!(b.queue_ahead, 0.0);
        assert_eq!(a.queue_ahead, 0.0);

        // Tight 2 bps book: half spread 3 bps -> never inside; bid <= bybit bid, ask >= bybit ask.
        let mut tight = LeadLagPaperEngine::new(cfg());
        tight.on_lead_tick(lead(0, 0.9999, 1.0001));
        tight.on_target_tick(tgt(0, 0.9999, 1.0001));
        tight.on_target_tick(tgt(100, 0.9999, 1.0001));
        let b = tight.resting_quote(QuoteSide::Bid).unwrap();
        let a = tight.resting_quote(QuoteSide::Ask).unwrap();
        assert!(b.price <= 0.9999 + 1e-12, "bid {}", b.price);
        assert!(a.price >= 1.0001 - 1e-12, "ask {}", a.price);
        assert!(b.queue_ahead > 0.0 && a.queue_ahead > 0.0);
    }

    /// `13 bps` coarse-tick market (tick `0.001` @ `~0.77`), 1-tick Bybit spread `0.769 / 0.770`.
    fn coarse_cfg() -> LeadLagMakerConfig {
        LeadLagMakerConfig::tuned_coarse_tick_100usd("KORUUSDT", 0.001, 0.1, 1.0, 5.0)
    }

    fn lead_mid(ts: u64, mid: f64) -> LeadBookTick {
        lead(ts, mid - 0.0001, mid + 0.0001)
    }

    /// Reservation ~ `bid + 0.5 tick` first (both sides blocked), then lead lifts it to
    /// `~bid + 0.66 tick` (favored for the Bid). Returns the engine with the Bid resting.
    fn favored_bid_engine(cfg: LeadLagMakerConfig) -> LeadLagPaperEngine {
        let mut e = LeadLagPaperEngine::new(cfg);
        e.on_lead_tick(lead_mid(0, 0.7695));
        e.on_target_tick(tgt(0, 0.769, 0.770));
        e.on_lead_tick(lead_mid(100, 0.7695));
        assert!(e.resting_quote(QuoteSide::Bid).is_none());
        assert!(e.resting_quote(QuoteSide::Ask).is_none());
        e.on_lead_tick(lead_mid(300, 0.7697));
        e.on_lead_tick(lead_mid(400, 0.7697)); // activates the bid placed at 300
        e
    }

    #[test]
    fn tuned_coarse_tick_favored_half_blocks_vulnerable_side_and_cancels_at_036_tick() {
        let c = coarse_cfg();
        assert!(c.validate().is_ok());
        let mut e = LeadLagPaperEngine::new(c);
        let tick_bps = 0.001 / 0.7695 * BPS;
        assert!((tick_bps - 13.0).abs() < 0.1, "tick {tick_bps} bps");

        // Reservation sits at the exact middle of the tick (0.5 < 0.52): BOTH sides blocked.
        e.on_lead_tick(lead_mid(0, 0.7695));
        e.on_target_tick(tgt(0, 0.769, 0.770));
        e.on_lead_tick(lead_mid(100, 0.7695));
        e.on_target_tick(tgt(200, 0.769, 0.770));
        assert!(e.resting_quote(QuoteSide::Bid).is_none(), "vulnerable bid half");
        assert!(e.resting_quote(QuoteSide::Ask).is_none(), "vulnerable ask half");
        assert_eq!(e.summary(200).quotes_placed, 0);

        // Binance lifts fair to ~bid + 0.66 tick: only the favored Bid joins the BBO.
        e.on_lead_tick(lead_mid(300, 0.7697));
        e.on_lead_tick(lead_mid(400, 0.7697));
        let bid = e.resting_quote(QuoteSide::Bid).expect("favored bid rests");
        assert!((bid.price - 0.769).abs() < 1e-9, "bid {}", bid.price);
        assert_eq!(bid.queue_ahead, 1_000.0, "joins the BBO at the back of the queue");
        assert!(
            e.resting_quote(QuoteSide::Ask).is_none(),
            "ask is only 0.34 tick above fair"
        );
        let res = e.reservation_price().unwrap();
        assert!(res - 0.769 >= 0.52 * 0.001, "res {res}");

        // Drift to ~bid + 0.45 tick (between 0.36 and 0.52): hysteresis keeps the quote.
        e.on_lead_tick(lead_mid(500, 0.76945));
        let q = e.resting_quote(QuoteSide::Bid).expect("still resting");
        assert!(!q.cancel_in_flight);
        let res = e.reservation_price().unwrap();
        assert!((res - 0.769) / 0.001 > 0.36 && (res - 0.769) / 0.001 < 0.52);

        // Drift below 0.36 tick (~0.30): immediate Cancel-First, even though the legacy
        // net-edge trigger (1.8 bps) has NOT fired.
        e.on_lead_tick(lead_mid(600, 0.7693));
        let res = e.reservation_price().unwrap();
        assert!((res - 0.769) / 0.001 < 0.36, "res {res}");
        let gross_net_edge = (res - 0.769) / res * BPS - 2.0;
        assert!(gross_net_edge > 1.8, "legacy trigger must not be what fired");
        assert!(e.resting_quote(QuoteSide::Bid).unwrap().cancel_in_flight);
        e.on_target_tick(tgt(700, 0.769, 0.770));
        assert!(e.resting_quote(QuoteSide::Bid).is_none());
        let s = e.summary(700);
        assert!(s.cancel_first_saves >= 1);
        assert_eq!(s.fills_count, 0);
        assert_eq!(s.momentum_veto_cancels, 0);
    }

    #[test]
    fn lead_momentum_freight_train_veto_cancels_ask_on_upward_burst() {
        let mut c = cfg();
        c.lead_momentum_window_ms = 500;
        c.lead_momentum_veto_bps = 8.0;
        let mut e = LeadLagPaperEngine::new(c);
        e.on_lead_tick(lead_mid(0, 1.0));
        e.on_target_tick(tgt(0, 0.9995, 1.0005));
        e.on_target_tick(tgt(100, 0.9995, 1.0005));
        assert!((e.resting_quote(QuoteSide::Ask).unwrap().price - 1.0003).abs() < 1e-9);
        assert!(e.resting_quote(QuoteSide::Bid).is_some());

        // Binance prints +10 bps within 200 ms: freight train.
        e.on_lead_tick(lead_mid(1_000, 1.0));
        e.on_lead_tick(lead_mid(1_200, 1.001));
        let ask = e.resting_quote(QuoteSide::Ask).expect("cancel still in flight");
        assert!(ask.cancel_in_flight);
        assert_eq!(e.summary(1_200).momentum_veto_cancels, 1);
        assert_eq!(e.summary(1_200).fills_count, 0);

        // Cancel lands; the Ask stays vetoed while the burst is inside the window.
        e.on_lead_tick(lead_mid(1_300, 1.001));
        assert!(e.resting_quote(QuoteSide::Ask).is_none());
        e.on_lead_tick(lead_mid(1_400, 1.001));
        assert!(e.resting_quote(QuoteSide::Ask).is_none(), "no new asks into the burst");
        assert_eq!(e.summary(1_400).momentum_veto_cancels, 1);
        assert!(e.summary(1_400).cancel_first_saves >= 1);

        // Burst leaves the 500 ms window: veto lifts and the Ask is quoted again.
        e.on_lead_tick(lead_mid(1_800, 1.001));
        e.on_lead_tick(lead_mid(1_900, 1.001));
        e.on_lead_tick(lead_mid(2_000, 1.001));
        assert!(e.resting_quote(QuoteSide::Ask).is_some());
        assert_eq!(e.summary(2_000).momentum_veto_cancels, 1);

        // Mirror: a downward dump vetoes Bids only.
        let mut c = cfg();
        c.lead_momentum_veto_bps = 8.0;
        let mut d = LeadLagPaperEngine::new(c);
        d.on_lead_tick(lead_mid(0, 1.0));
        d.on_target_tick(tgt(0, 0.9995, 1.0005));
        d.on_target_tick(tgt(100, 0.9995, 1.0005));
        assert!(d.resting_quote(QuoteSide::Bid).is_some());
        d.on_lead_tick(lead_mid(1_000, 1.0));
        d.on_lead_tick(lead_mid(1_200, 0.999));
        assert!(d.resting_quote(QuoteSide::Bid).unwrap().cancel_in_flight);
        assert_eq!(d.summary(1_200).momentum_veto_cancels, 1);
    }

    #[test]
    fn asymmetric_flatten_urgency_exits_inventory_faster_than_entry_gate() {
        // Flat inventory in the favored-bid state: the Ask is blocked by the entry gate.
        let mut e = favored_bid_engine(coarse_cfg());
        assert!(e.resting_quote(QuoteSide::Ask).is_none());
        let bid = e.resting_quote(QuoteSide::Bid).expect("favored bid rests");
        assert!((bid.price - 0.769).abs() < 1e-9);

        // Control engine: identical but flatten urgency disabled.
        let mut legacy_cfg = coarse_cfg();
        legacy_cfg.flatten_min_edge_over_fee_bps = -1.0;
        let mut ctl = favored_bid_engine(legacy_cfg);

        // A market sell sweeps through the bid -> ~$20 long inventory (> $5).
        for eng in [&mut e, &mut ctl] {
            eng.on_target_trade(sell_trade(500, 0.768, 5_000.0));
            assert_eq!(eng.summary(500).buy_fills, 1);
            assert!(eng.inventory_usd() > 5.0);
            eng.on_target_tick(tgt(600, 0.769, 0.770)); // activates any placed ask
        }

        // Flatten side: Ask rests at the Bybit ask with edge >= fee + 0.3 bps (gross 4.4 bps),
        // although it is only ~0.36 tick above fair (< the 0.52 tick entry hurdle).
        let ask = e.resting_quote(QuoteSide::Ask).expect("flatten ask rests");
        assert!((ask.price - 0.770).abs() < 1e-9, "ask {}", ask.price);
        let res = e.reservation_price().unwrap();
        let gross_bps = (ask.price - res) / res * BPS;
        assert!(gross_bps >= e.config().maker_fee_bps + 0.3, "gross {gross_bps}");
        assert!(ask.price - res < 0.52 * 0.001, "bypasses the entry tick hurdle");
        // Same state without flatten urgency: the entry gate still blocks the Ask.
        assert!(ctl.resting_quote(QuoteSide::Ask).is_none());

        // Fair drifts so the (inventory-increasing) Bid loses its favored half: Bid is
        // cancelled while the flatten Ask keeps resting.
        e.on_lead_tick(lead_mid(700, 0.7694));
        e.on_target_tick(tgt(800, 0.769, 0.770));
        e.on_target_tick(tgt(900, 0.769, 0.770));
        assert!(e.resting_quote(QuoteSide::Bid).is_none(), "entry side stays gated");
        assert!(e.resting_quote(QuoteSide::Ask).is_some(), "flatten side keeps exiting");

        // The flatten Ask round-trips out via maker: queue at the BBO depletes and it fills.
        e.on_target_trade(buy_trade(1_000, 0.770, 1_200.0));
        e.on_target_trade(buy_trade(1_100, 0.770, 1_000.0));
        let s = e.summary(1_100);
        assert_eq!(s.sell_fills, 1);
        assert!(s.ending_inventory_usd.abs() < 5.0, "inv {}", s.ending_inventory_usd);
        assert!(s.realized_pnl_usd > 0.0);
    }

    #[test]
    fn zero_fee_phase1_holds_one_tick_take_profit_through_five_second_dip() {
        let mut c =
            LeadLagMakerConfig::zero_fee_tick_capture_100usd("KORUUSDT", 0.01, 0.01, 0.01, 5.0);
        c.warmup_lead_ticks = 3;
        let mut e = LeadLagPaperEngine::new(c);
        // Seed neutral 0-bps basis at 7.785; first two lead ticks must block entry quoting.
        e.on_target_tick(tgt(0, 7.78, 7.79));
        e.on_lead_tick(lead_mid(10, 7.785));
        e.on_lead_tick(lead_mid(50, 7.7865));
        e.on_target_tick(tgt(70, 7.78, 7.79));
        assert!(e.resting_quote(QuoteSide::Bid).is_none(), "warmup blocks early entry");

        // 3rd lead tick completes warmup with fair > 7.78 + 0.56*0.01 -> Bid rests at 7.78.
        e.on_lead_tick(lead_mid(100, 7.7865));
        e.on_target_tick(tgt(120, 7.78, 7.79));
        assert!((e.resting_quote(QuoteSide::Bid).unwrap().price - 7.78).abs() < 1e-9);

        // Filled long at 7.78 ($20 clip).
        e.on_target_trade(sell_trade(200, 7.77, 1_500.0));
        assert_eq!(e.summary(200).buy_fills, 1);
        e.on_target_tick(tgt(250, 7.78, 7.79));
        let tp_ask = e.resting_quote(QuoteSide::Ask).expect("phase-1 TP ask");
        assert!((tp_ask.price - 7.79).abs() < 1e-9);

        // 3s later, book dips 1 tick to 7.77/7.78 (< 18 bps stop loss, < 20s passive_hold_ms):
        // Phase 1 MUST keep holding out for 7.79 (+1 tick profit) instead of dumping at 7.78!
        e.on_lead_tick(lead_mid(3_200, 7.775));
        e.on_target_tick(tgt(3_250, 7.77, 7.78));
        e.on_target_tick(tgt(3_300, 7.77, 7.78));
        let held_ask = e.resting_quote(QuoteSide::Ask).expect("still resting at TP");
        assert!((held_ask.price - 7.79).abs() < 1e-9, "must not dump at 7.78 during 3s dip");

        // At 12s, price recovers to 7.78/7.79 and lifts 7.79 -> full +1 tick round-trip profit!
        e.on_lead_tick(lead_mid(12_000, 7.786));
        e.on_target_tick(tgt(12_050, 7.78, 7.79));
        e.on_target_trade(buy_trade(12_100, 7.80, 1_500.0));
        let s = e.summary(12_100);
        assert_eq!(s.sell_fills, 1);
        assert!(s.ending_inventory_usd.abs() < 1e-6, "clean zero-dust exit: {}", s.ending_inventory_usd);
        assert!(s.net_pnl_usd > 0.02, "expected +1 tick (~$0.0256) profit, got {}", s.net_pnl_usd);
    }

    #[test]
    fn zero_fee_phase2_scratch_and_phase3_stop_loss_transitions() {
        let mut c =
            LeadLagMakerConfig::zero_fee_tick_capture_100usd("KORUUSDT", 0.01, 0.01, 0.01, 5.0);
        c.warmup_lead_ticks = 1;
        let mut e = LeadLagPaperEngine::new(c);
        e.on_target_tick(tgt(0, 7.78, 7.79));
        e.on_lead_tick(lead_mid(10, 7.785)); // seed 0-bps basis
        e.on_lead_tick(lead_mid(20, 7.7865)); // innovate upward
        e.on_target_tick(tgt(40, 7.78, 7.79));
        e.on_target_trade(sell_trade(100, 7.77, 1_500.0)); // Long @ 7.78
        e.on_target_tick(tgt(120, 7.77, 7.78));
        assert!((e.resting_quote(QuoteSide::Ask).unwrap().price - 7.79).abs() < 1e-9);

        // After 21s (>= passive_hold_ms = 20_000), Phase 2 shifts Ask down to scratch 7.78 (0 loss).
        e.on_lead_tick(lead_mid(21_200, 7.775));
        e.on_target_tick(tgt(21_220, 7.77, 7.78));
        e.on_target_tick(tgt(21_250, 7.77, 7.78));
        assert!((e.resting_quote(QuoteSide::Ask).unwrap().price - 7.78).abs() < 1e-9);

        // Gradual adverse drift > 18 bps (below 7 bps/500ms momentum veto) to 7.76/7.77 (~-19.3 bps)
        // triggers Phase 3 urgent stop-loss Ask @ 7.77.
        e.on_lead_tick(lead_mid(23_000, 7.770));
        e.on_lead_tick(lead_mid(24_000, 7.765));
        e.on_target_tick(tgt(24_020, 7.76, 7.77));
        e.on_target_tick(tgt(24_050, 7.76, 7.77));
        assert!((e.resting_quote(QuoteSide::Ask).unwrap().price - 7.77).abs() < 1e-9);
    }

    #[test]
    fn portfolio_risk_controls_shrink_clip_and_force_reduce_only() {
        let mut c =
            LeadLagMakerConfig::zero_fee_tick_capture_100usd("KORUUSDT", 0.01, 0.01, 0.01, 5.0);
        c.warmup_lead_ticks = 1;
        let mut e = LeadLagPaperEngine::new(c);
        e.set_portfolio_risk_controls(0.5, false, 0);
        e.on_target_tick(tgt(10, 7.78, 7.79));
        e.on_lead_tick(lead_mid(20, 7.785)); // seed 0-bps basis
        e.on_lead_tick(lead_mid(30, 7.7865)); // innovate upward
        e.on_target_tick(tgt(50, 7.78, 7.79));
        let half_bid = e.resting_quote(QuoteSide::Bid).expect("shrunk bid");
        // 50% of $20 = $10 -> ~1.28 qty
        assert!((half_bid.qty_remaining * half_bid.price - 10.0).abs() < 0.2);

        // Fill that shrunk bid so we hold ~$10 long, then activate Tier-2 force_reduce_only:
        // entry Bid is cancelled/blocked while reducing Ask remains active.
        e.on_target_trade(sell_trade(100, 7.77, 1_500.0));
        e.on_target_tick(tgt(120, 7.78, 7.79));
        e.set_portfolio_risk_controls(0.5, true, 150);
        e.on_target_tick(tgt(200, 7.78, 7.79));
        assert!(e.resting_quote(QuoteSide::Bid).is_none(), "entry blocked in reduce-only");
        assert!(e.resting_quote(QuoteSide::Ask).is_some(), "reducing exit stays live");
    }
}
