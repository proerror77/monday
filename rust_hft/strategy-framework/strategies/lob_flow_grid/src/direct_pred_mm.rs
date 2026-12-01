//! Pure-Rust High-Frequency Deep-LOB Predictive Wall-Fronting Maker Engine (Path C v3).
//!
//! 100% Bybit self-contained (zero Binance / external lead dependency):
//! 1. **High-Frequency Microstructure + Trend Reservation Skew**:
//!    - Combines 50-level orderbook + aggressor trade flow (`30s` Online Bayesian Ridge on
//!      `[ofi_1s, ofi_5s, ml_obi_20, tfi_2s, microprice_edge, book_slope_asym]`) with a
//!      strictly purged `1m -> 5m` Walk-Forward Ridge trend filter (`r_hat_trend_bps`, `atr_5m_bps`).
//! 2. **Deep-LOB Passive Placement + L50 Liquidity-Wall Front-Running (NEVER Quotes L1!)**:
//!    - Entry orders NEVER rest at `BestBid` / `BestAsk` (Level 1), eliminating L1 adverse selection.
//!    - Places `Post-Only` entries `7.5–18 bps` (`>= 3 ticks`, LOB Level 4–12) deeper than BBO around
//!      the predicted `reservation_mid`, dynamically snapping **1 tick in front of the largest L50
//!      liquidity wall** so sweeps fill at a discount and bounce off the wall behind us.
//! 3. **Fast High-Frequency Mean-Snapback `reduceOnly` Exit (`+9.2 bps` -> `+5.2 bps`)**:
//!    - Because entry fills `8–16 bps` better than mid, snapping back merely to the prior BBO
//!      clears `+9.2 bps` gross (`+5.2 bps` net after `4.0 bps` Maker fees) within `10s–90s`.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::lead_lag_mm::{FillRecord, QuoteSide, RestingQuoteView, TargetPublicTrade};

const BPS: f64 = 10_000.0;
const QTY_EPS: f64 = 1e-12;
const MICRO_DIM: usize = 6;
const TREND_DIM: usize = 6;
const TREND_HORIZON_BARS: usize = 5;
const MICRO_HORIZON_MS: u64 = 20_000;
const MIN_REVERSAL_HOLD_MS: u64 = 45_000;
const MARKOUT_HORIZONS_MS: [u64; 3] = [1_000, 5_000, 30_000];

/// One 1-minute OHLCV bar (`start_ms` aligned to minute).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OneMinBar {
    pub start_ms: u64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub turnover_usd: f64,
}

/// Multi-level Bybit `orderbook.50` update (`is_snapshot = true` replaces book; `false` applies delta).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct L2DepthUpdate {
    pub ts_ms: u64,
    pub is_snapshot: bool,
    /// `(price, qty)` pairs; `qty == 0.0` deletes the price level.
    pub bids: Vec<(f64, f64)>,
    pub asks: Vec<(f64, f64)>,
}

/// Configuration for the High-Frequency Deep-LOB Predictive Maker (`$100` budget).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectPredConfig {
    pub symbol: String,
    pub tick_size: f64,
    pub lot_size: f64,
    pub min_order_qty: f64,
    pub min_notional_usd: f64,
    pub equity_usd: f64,
    pub order_clip_usd: f64,
    pub max_symbol_notional_usd: f64,
    /// Bybit regular crypto Maker fee (`2.0` bps per leg = `4.0` bps round-trip).
    pub maker_fee_bps: f64,
    /// Minimum LOB depth offset from `BestBid` / `BestAsk` (bps). Enforces NEVER quoting Level 1!
    pub min_lob_offset_bps: f64,
    /// Target deep-LOB offset from reservation price (bps), scaled up by `0.28 * atr_5m_bps`.
    pub base_lob_offset_bps: f64,
    /// Local search window (bps) around target depth to front-run the largest L50 liquidity wall by 1 tick.
    pub wall_search_bps: f64,
    /// Minimum predictive signal bias (bps) required to rest a deep LOB entry on that side.
    pub min_signal_bias_bps: f64,
    /// Required composite edge above fees (kept for config validation compatibility).
    pub min_net_alpha_bps: f64,
    /// Composite forecast below which a resting entry quote is pulled.
    pub cancel_alpha_bps: f64,
    /// Adverse short-term L2 flow threshold (bps) that cancels an unfilled resting deep entry quote.
    pub cancel_adverse_micro_bps: f64,
    /// Counter-trend `5m` forecast threshold (bps) that blocks opposing deep entries.
    pub trend_veto_bps: f64,
    /// `500ms` shock threshold (bps) that triggers immediate adverse-side Cancel-First veto on entries.
    pub shock_veto_500ms_bps: f64,
    /// Phase-1 snapback take-profit target (gross bps from deep `avg_cost`, e.g. `+9.5` bps = right back at pre-wick mid!).
    pub phase1_tp_bps: f64,
    /// Phase-2 aged passive take-profit target (gross bps from `avg_cost`, e.g. `+5.2` bps > `4.0` fee).
    pub phase2_tp_bps: f64,
    /// Hold duration (ms) for Phase 1 (`90s`) before relaxing TP to `phase2_tp_bps`.
    pub phase1_hold_ms: u64,
    /// Hard inventory hold duration (ms) (`210s`) before Phase 3 passive BBO exit.
    pub hard_flatten_ms: u64,
    /// Minimum adverse price excursion from discounted `avg_cost` (bps) before Phase 3 passive stop.
    pub stop_loss_bps: f64,
    /// Adverse signal flip threshold (bps) after `>= 45s` hold that triggers Phase 3 exit.
    pub reversal_exit_bps: f64,
    /// Per-symbol daily kill-switch loss cap in USD.
    pub daily_kill_switch_loss_usd: f64,
    /// Simulated order/cancel wire latency in Paper mode (Tokyo = `5` ms).
    pub simulated_order_latency_ms: u64,
    /// Minimum quote resting life (ms) before non-urgent requotes.
    pub min_quote_life_ms: u64,
}

impl DirectPredConfig {
    /// Default High-Frequency Deep-LOB Wall-Fronting Maker config for mainstream Bybit Crypto Perps
    /// (`SOL`, `XRP`, `DOGE`, `ADA`, `NEAR`, `1000PEPE`) at `2.0 bps` Maker fee (`4.0 bps` round-trip) on `$100` capital.
    pub fn mainstream_crypto_100usd(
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
            equity_usd: 100.0,
            order_clip_usd: 15.0,
            max_symbol_notional_usd: 18.0, // Strict single-clip cap ($18 - $15 = $3 < $5 min_notional, zero $5 shards!)
            maker_fee_bps: 2.0,
            min_lob_offset_bps: 7.0,       // NEVER quote L1! Always >= max(3 ticks, 7.0 bps) deeper than BestBid/BestAsk
            base_lob_offset_bps: 9.0,      // Base 9.0..16.5 bps deep in LOB (LOB Level 4..12), paying for fees via entry discount!
            wall_search_bps: 6.0,          // Search 6 bps window in L50 book to step 1 tick in front of thickest liquidity wall
            min_signal_bias_bps: 1.2,      // Active HF quoting whenever composite predictive skew >= +1.2 bps
            min_net_alpha_bps: 1.6,
            cancel_alpha_bps: 2.0,
            cancel_adverse_micro_bps: 4.5, // Pull deep quote if short-term L2 turns <= -4.5 bps toxic sweep
            trend_veto_bps: 5.0,           // Veto catching knives against a > 5.0 bps 5m trend
            shock_veto_500ms_bps: 8.0,
            phase1_tp_bps: 9.2,            // +9.2 bps gross (+5.2 bps net after 4 bps fees — snaps back right at pre-wick mid in 10-90s!)
            phase2_tp_bps: 5.2,            // +5.2 bps gross (+1.2 bps net scratch from 90s..210s for fast HF turnover)
            phase1_hold_ms: 90_000,        // 90s Phase-1 snapback window
            hard_flatten_ms: 210_000,      // 3.5 min max passive hold for high-frequency capital recycling
            stop_loss_bps: 28.0,           // -28 bps below already-discounted (-9..16 bps) entry = -38..44 bps from pre-wick mid
            reversal_exit_bps: 6.5,
            daily_kill_switch_loss_usd: 15.0,
            simulated_order_latency_ms: 5,
            min_quote_life_ms: 2_500,
        }
    }

    #[inline]
    pub fn entry_alpha_hurdle_bps(&self) -> f64 {
        2.0 * self.maker_fee_bps + self.min_net_alpha_bps
    }

    pub fn validate(&self) -> Result<(), String> {
        for (name, v) in [
            ("tick_size", self.tick_size),
            ("lot_size", self.lot_size),
            ("min_order_qty", self.min_order_qty),
            ("min_notional_usd", self.min_notional_usd),
            ("equity_usd", self.equity_usd),
            ("order_clip_usd", self.order_clip_usd),
            ("max_symbol_notional_usd", self.max_symbol_notional_usd),
            ("min_lob_offset_bps", self.min_lob_offset_bps),
            ("base_lob_offset_bps", self.base_lob_offset_bps),
            ("phase1_tp_bps", self.phase1_tp_bps),
            ("phase2_tp_bps", self.phase2_tp_bps),
            ("stop_loss_bps", self.stop_loss_bps),
            ("daily_kill_switch_loss_usd", self.daily_kill_switch_loss_usd),
        ] {
            if !v.is_finite() || v <= 0.0 {
                return Err(format!("{name} must be finite and > 0, got {v}"));
            }
        }
        if self.maker_fee_bps < 0.0 || !self.maker_fee_bps.is_finite() {
            return Err("maker_fee_bps must be finite and >= 0".into());
        }
        if self.base_lob_offset_bps < self.min_lob_offset_bps {
            return Err("base_lob_offset_bps must be >= min_lob_offset_bps".into());
        }
        if self.entry_alpha_hurdle_bps() <= self.cancel_alpha_bps {
            return Err("entry_alpha_hurdle_bps must exceed cancel_alpha_bps".into());
        }
        if self.phase1_tp_bps < self.phase2_tp_bps {
            return Err("phase1_tp_bps must be >= phase2_tp_bps".into());
        }
        if self.hard_flatten_ms < self.phase1_hold_ms {
            return Err("hard_flatten_ms must be >= phase1_hold_ms".into());
        }
        Ok(())
    }
}

/// Desired live or paper quote emitted by the predictive engine on one side.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DesiredMakerOrder {
    pub side: QuoteSide,
    pub price_ticks: i64,
    pub price: f64,
    pub qty: f64,
    pub reduce_only: bool,
    /// `true` when this deep-LOB order was snapped 1 tick in front of a detected L50 liquidity wall.
    pub fronted_wall: bool,
}

/// Per-symbol predictive diagnostics & PnL summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectPredSummary {
    pub symbol: String,
    pub book_updates: u64,
    pub trade_events: u64,
    pub kline_bars_loaded: usize,
    pub matured_micro_samples: u64,
    pub micro_oos_directional_hit_rate: f64,
    pub latest_micro_pred_bps: f64,
    pub latest_trend_pred_bps: f64,
    pub latest_composite_pred_bps: f64,
    pub trend_veto_blocks: u64,
    pub quotes_placed: u64,
    pub cancels_sent: u64,
    pub cancel_first_saves: u64,
    pub shock_veto_cancels: u64,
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
}

// ---- Small Linear Algebra Helper (Deterministic Gauss-Jordan Ridge Solver) ----

#[allow(clippy::needless_range_loop)]
fn solve_symmetric_6x6(mut a: [[f64; 6]; 6], mut b: [f64; 6]) -> Option<[f64; 6]> {
    for col in 0..6 {
        let mut pivot = col;
        let mut best = a[col][col].abs();
        for (row, a_row) in a.iter().enumerate().skip(col + 1) {
            if a_row[col].abs() > best {
                best = a_row[col].abs();
                pivot = row;
            }
        }
        if best < 1e-12 || !best.is_finite() {
            return None;
        }
        if pivot != col {
            a.swap(col, pivot);
            b.swap(col, pivot);
        }
        let diag = a[col][col];
        for v in &mut a[col][col..6] {
            *v /= diag;
        }
        b[col] /= diag;
        for row in 0..6 {
            if row == col {
                continue;
            }
            let factor = a[row][col];
            if factor == 0.0 {
                continue;
            }
            for k in col..6 {
                a[row][k] -= factor * a[col][k];
            }
            b[row] -= factor * b[col];
        }
    }
    Some(b)
}

fn dot6(w: &[f64; 6], x: &[f64; 6]) -> f64 {
    let mut s = 0.0;
    for i in 0..6 {
        s += w[i] * x[i];
    }
    s
}

// ---- 1. Primary Multi-Minute (1m -> 10m) Purged Walk-Forward Ridge Predictor ----

struct MediumTrendModel {
    bars: VecDeque<OneMinBar>,
    building_bar: Option<OneMinBar>,
    weights: [f64; TREND_DIM],
    last_pred_bps: f64,
    atr_5m_bps: f64,
}

impl MediumTrendModel {
    fn new() -> Self {
        // Multi-minute momentum + 5m volume-flow prior before >= 40 bars are loaded
        Self {
            bars: VecDeque::with_capacity(400),
            building_bar: None,
            weights: [0.0, 0.22, 0.24, 0.14, 0.10, 2.2],
            last_pred_bps: 0.0,
            atr_5m_bps: 28.0,
        }
    }

    fn seed_bars(&mut self, mut history: Vec<OneMinBar>) {
        history.sort_by_key(|b| b.start_ms);
        history.dedup_by_key(|b| b.start_ms);
        self.bars.clear();
        for b in history {
            if b.close > 0.0 && b.high >= b.low && b.low > 0.0 {
                self.bars.push_back(b);
                if self.bars.len() > 360 {
                    self.bars.pop_front();
                }
            }
        }
        self.refit_purged_ridge();
        self.atr_5m_bps = self.compute_atr_5m_bps();
        self.last_pred_bps = self.predict_now();
    }

    fn on_price_trade(&mut self, ts_ms: u64, price: f64, notional_usd: f64) {
        if !(price.is_finite() && price > 0.0) {
            return;
        }
        let bucket = (ts_ms / 60_000) * 60_000;
        match &mut self.building_bar {
            None => {
                self.building_bar = Some(OneMinBar {
                    start_ms: bucket,
                    open: price,
                    high: price,
                    low: price,
                    close: price,
                    turnover_usd: notional_usd.max(0.0),
                });
            }
            Some(cur) if cur.start_ms == bucket => {
                cur.high = cur.high.max(price);
                cur.low = cur.low.min(price);
                cur.close = price;
                cur.turnover_usd += notional_usd.max(0.0);
            }
            Some(cur) if bucket > cur.start_ms => {
                let finished = *cur;
                if self.bars.back().map(|b| b.start_ms < finished.start_ms).unwrap_or(true) {
                    self.bars.push_back(finished);
                    if self.bars.len() > 360 {
                        self.bars.pop_front();
                    }
                    self.refit_purged_ridge();
                    self.atr_5m_bps = self.compute_atr_5m_bps();
                }
                self.building_bar = Some(OneMinBar {
                    start_ms: bucket,
                    open: price,
                    high: price,
                    low: price,
                    close: price,
                    turnover_usd: notional_usd.max(0.0),
                });
            }
            _ => {}
        }
        self.last_pred_bps = self.predict_now();
    }

    fn compute_atr_5m_bps(&self) -> f64 {
        let vec: Vec<OneMinBar> = self.bars.iter().copied().collect();
        if vec.len() < 10 {
            return 28.0;
        }
        let mut sum = 0.0;
        let mut cnt = 0usize;
        let start = vec.len().saturating_sub(60);
        let mut idx = start;
        while idx + 5 <= vec.len() {
            let win = &vec[idx..idx + 5];
            let hi = win.iter().map(|b| b.high).fold(f64::NEG_INFINITY, f64::max);
            let lo = win.iter().map(|b| b.low).fold(f64::INFINITY, f64::min);
            let cl = win[4].close;
            if cl > 0.0 && hi >= lo {
                sum += (hi - lo) / cl * BPS;
                cnt += 1;
            }
            idx += 5;
        }
        if cnt == 0 {
            28.0
        } else {
            (sum / cnt as f64).clamp(15.0, 90.0)
        }
    }

    fn features_at(slice: &[OneMinBar], idx: usize) -> Option<[f64; TREND_DIM]> {
        if idx < 20 || idx >= slice.len() {
            return None;
        }
        let c = slice[idx].close;
        let c3 = slice[idx - 3].close;
        let c10 = slice[idx - 10].close;
        let c20 = slice[idx - 20].close;
        if c <= 0.0 || c3 <= 0.0 || c10 <= 0.0 || c20 <= 0.0 {
            return None;
        }
        let r3 = ((c / c3 - 1.0) * BPS).clamp(-120.0, 120.0);
        let r10 = ((c / c10 - 1.0) * BPS).clamp(-220.0, 220.0);
        let r20 = ((c / c20 - 1.0) * BPS).clamp(-320.0, 320.0);
        let mut ema_fast = slice[idx - 20].close;
        let mut ema_slow = slice[idx - 20].close;
        let mut vol_sum = 0.0;
        for b in &slice[idx - 19..=idx] {
            ema_fast = 0.22 * b.close + 0.78 * ema_fast;
            ema_slow = 0.08 * b.close + 0.92 * ema_slow;
            vol_sum += b.turnover_usd;
        }
        let ema_gap = ((ema_fast - ema_slow) / c * BPS).clamp(-180.0, 180.0);
        let avg_vol = (vol_sum / 20.0).max(1.0);
        let mut vf_sum = 0.0;
        for b in &slice[idx - 4..=idx] {
            let clv = if b.high > b.low {
                (2.0 * b.close - b.high - b.low) / (b.high - b.low)
            } else {
                0.0
            };
            vf_sum += clv * (1.0 + b.turnover_usd / avg_vol).ln();
        }
        let vol_flow_5m = (vf_sum / 5.0).clamp(-4.0, 4.0);
        Some([1.0, r3, r10, r20, ema_gap, vol_flow_5m])
    }

    /// Strictly purged walk-forward fit: label `y_i` uses `bars[i + 10].close`, so only
    /// indices `i <= len - 11` are ever included in `(X^T X, X^T y)`.
    fn refit_purged_ridge(&mut self) {
        let vec: Vec<OneMinBar> = self.bars.iter().copied().collect();
        if vec.len() < 35 {
            return;
        }
        let prior = [0.0, 0.22, 0.24, 0.14, 0.10, 2.2];
        let lambda = 45.0;
        let mut xtx = [[0.0; TREND_DIM]; TREND_DIM];
        let mut xty = [0.0; TREND_DIM];
        for d in 0..TREND_DIM {
            xtx[d][d] = lambda;
            xty[d] = lambda * prior[d];
        }
        let last_train = vec.len() - 1 - TREND_HORIZON_BARS;
        for i in 20..=last_train {
            let Some(x) = Self::features_at(&vec, i) else {
                continue;
            };
            let y = ((vec[i + TREND_HORIZON_BARS].close / vec[i].close - 1.0) * BPS)
                .clamp(-250.0, 250.0);
            for r in 0..TREND_DIM {
                xty[r] += x[r] * y;
                for c in 0..TREND_DIM {
                    xtx[r][c] += x[r] * x[c];
                }
            }
        }
        if let Some(w) = solve_symmetric_6x6(xtx, xty) {
            self.weights = w;
        }
    }

    fn predict_now(&self) -> f64 {
        let mut vec: Vec<OneMinBar> = self.bars.iter().copied().collect();
        if let Some(cur) = self.building_bar {
            if vec.last().map(|b| b.start_ms < cur.start_ms).unwrap_or(true) {
                vec.push(cur);
            }
        }
        let Some(idx) = vec.len().checked_sub(1) else {
            return 0.0;
        };
        let Some(x) = Self::features_at(&vec, idx) else {
            return 0.0;
        };
        dot6(&self.weights, &x).clamp(-60.0, 60.0)
    }
}

// ---- 2. Short-Horizon (50-Level L2 + Trade Flow -> 20s) Online Ridge Predictor ----

#[derive(Clone, Copy)]
struct PendingMicroSample {
    due_ms: u64,
    mid_at_entry: f64,
    x: [f64; MICRO_DIM],
    pred_at_entry: f64,
}

struct OnlineMicroModel {
    prior: [f64; MICRO_DIM],
    weights: [f64; MICRO_DIM],
    xtx: [[f64; MICRO_DIM]; MICRO_DIM],
    xty: [f64; MICRO_DIM],
    pending: VecDeque<PendingMicroSample>,
    last_sample_ms: u64,
    matured_count: u64,
    oos_hits: u64,
    oos_evals: u64,
}

impl OnlineMicroModel {
    fn new() -> Self {
        // Empirically signed microstructure priors (bps per unit normalized signal):
        // [ofi_1s, ofi_5s, ml_obi_20, tfi_2s, micro_edge, book_slope]
        let prior = [4.2, 3.2, 2.6, 3.8, 3.8, 1.6];
        let prior_strength = 35.0;
        let mut xtx = [[0.0; MICRO_DIM]; MICRO_DIM];
        let mut xty = [0.0; MICRO_DIM];
        for i in 0..MICRO_DIM {
            xtx[i][i] = prior_strength;
            xty[i] = prior_strength * prior[i];
        }
        Self {
            prior,
            weights: prior,
            xtx,
            xty,
            pending: VecDeque::new(),
            last_sample_ms: 0,
            matured_count: 0,
            oos_hits: 0,
            oos_evals: 0,
        }
    }

    /// Settle all strictly matured `20s` labels (`due_ms <= now_ms`) with exponential forgetting
    /// (`gamma = 0.997`) anchored to the prior so weights adapt smoothly without blow-up.
    fn settle_matured(&mut self, now_ms: u64, current_mid: f64) {
        if !(current_mid.is_finite() && current_mid > 0.0) {
            return;
        }
        let mut updated = false;
        while self.pending.front().is_some_and(|s| s.due_ms <= now_ms) {
            let s = self.pending.pop_front().unwrap();
            let realized_bps = ((current_mid / s.mid_at_entry - 1.0) * BPS).clamp(-80.0, 80.0);
            if s.pred_at_entry.abs() >= 1.5 && realized_bps.abs() >= 0.5 {
                self.oos_evals += 1;
                if s.pred_at_entry.signum() == realized_bps.signum() {
                    self.oos_hits += 1;
                }
            }
            let gamma = 0.997;
            let prior_anchor = 0.10;
            for r in 0..MICRO_DIM {
                self.xty[r] = gamma * self.xty[r] + prior_anchor * self.prior[r] + s.x[r] * realized_bps;
                for c in 0..MICRO_DIM {
                    self.xtx[r][c] = gamma * self.xtx[r][c] + s.x[r] * s.x[c];
                }
                self.xtx[r][r] += prior_anchor;
            }
            self.matured_count += 1;
            updated = true;
        }
        if updated {
            if let Some(w) = solve_symmetric_6x6(self.xtx, self.xty) {
                self.weights = w;
            }
        }
    }

    fn predict_and_record(&mut self, now_ms: u64, mid: f64, x: [f64; MICRO_DIM]) -> f64 {
        let pred = dot6(&self.weights, &x).clamp(-40.0, 40.0);
        // Sample at 250ms cadence so consecutive correlated millisecond ticks don't overweight 1 instant.
        if now_ms >= self.last_sample_ms.saturating_add(250) && mid > 0.0 {
            self.last_sample_ms = now_ms;
            self.pending.push_back(PendingMicroSample {
                due_ms: now_ms.saturating_add(MICRO_HORIZON_MS),
                mid_at_entry: mid,
                x,
                pred_at_entry: pred,
            });
            if self.pending.len() > 400 {
                self.pending.pop_front();
            }
        }
        pred
    }

    fn oos_hit_rate(&self) -> f64 {
        if self.oos_evals == 0 {
            0.0
        } else {
            self.oos_hits as f64 / self.oos_evals as f64
        }
    }
}

// ---- 3. Orderbook + Execution State Machine ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelReason {
    AlphaDecay,
    ShockVeto,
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
    reduce_only: bool,
}

#[derive(Debug, Clone, Copy)]
struct PendingPlace {
    eff_ms: u64,
    price_ticks: i64,
    qty: f64,
    reduce_only: bool,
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

fn floor_div(x: f64, step: f64) -> i64 {
    let q = x / step;
    let r = q.round();
    if (q - r).abs() < 1e-7_f64.max(q.abs() * 1e-12) {
        r as i64
    } else {
        q.floor() as i64
    }
}

fn ceil_div(x: f64, step: f64) -> i64 {
    let q = x / step;
    let r = q.round();
    if (q - r).abs() < 1e-7_f64.max(q.abs() * 1e-12) {
        r as i64
    } else {
        q.ceil() as i64
    }
}

/// Dual-Horizon Direct Predictive Maker Engine (usable identically in Paper and governed LiveSmall).
pub struct DualHorizonDirectEngine {
    cfg: DirectPredConfig,
    cfg_ok: bool,
    now_ms: u64,
    // 50-level L2 book: key = price_ticks (`Bid` iterated `.rev()`, `Ask` iterated forward)
    bids: BTreeMap<i64, f64>,
    asks: BTreeMap<i64, f64>,
    prev_l5_bids: [(i64, f64); 5],
    prev_l5_asks: [(i64, f64); 5],
    has_prev_l5: bool,
    ofi_fast_ema: f64,
    ofi_med_ema: f64,
    last_ofi_ms: u64,
    recent_trades: VecDeque<(u64, f64, bool)>, // (ts_ms, notional_usd, is_buy_aggressor)
    mid_hist_500ms: VecDeque<(u64, f64)>,
    trend_model: MediumTrendModel,
    micro_model: OnlineMicroModel,
    latest_micro_bps: f64,
    latest_trend_bps: f64,
    latest_comp_bps: f64,
    // Paper order/fill ledger & risk state
    live_external_execution: bool,
    sides: [SideState; 2],
    next_order_id: u64,
    next_fill_id: u64,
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
    // Telemetry
    book_updates: u64,
    trade_events: u64,
    trend_veto_blocks: u64,
    quotes_placed: u64,
    cancels_sent: u64,
    cancel_first_saves: u64,
    shock_veto_cancels: u64,
    buy_fills: u64,
    sell_fills: u64,
}

impl DualHorizonDirectEngine {
    pub fn new(cfg: DirectPredConfig) -> Self {
        let cfg_ok = cfg.validate().is_ok();
        Self {
            cfg,
            cfg_ok,
            now_ms: 0,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            prev_l5_bids: [(0, 0.0); 5],
            prev_l5_asks: [(0, 0.0); 5],
            has_prev_l5: false,
            ofi_fast_ema: 0.0,
            ofi_med_ema: 0.0,
            last_ofi_ms: 0,
            recent_trades: VecDeque::new(),
            mid_hist_500ms: VecDeque::new(),
            trend_model: MediumTrendModel::new(),
            micro_model: OnlineMicroModel::new(),
            latest_micro_bps: 0.0,
            latest_trend_bps: 0.0,
            latest_comp_bps: 0.0,
            live_external_execution: false,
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
            book_updates: 0,
            trade_events: 0,
            trend_veto_blocks: 0,
            quotes_placed: 0,
            cancels_sent: 0,
            cancel_first_saves: 0,
            shock_veto_cancels: 0,
            buy_fills: 0,
            sell_fills: 0,
        }
    }

    pub fn config(&self) -> &DirectPredConfig {
        &self.cfg
    }

    /// Enable external live execution mode: disables internal paper fill simulation so `pos_qty`
    /// and `avg_cost` exclusively reflect reconciled exchange state.
    pub fn set_live_external_execution(&mut self, enabled: bool) {
        self.live_external_execution = enabled;
    }

    /// Bootstrap the `1m -> 3m` walk-forward Ridge trend filter with historical 1-minute K-lines.
    pub fn seed_historical_klines(&mut self, bars: Vec<OneMinBar>) {
        self.trend_model.seed_bars(bars);
        self.latest_trend_bps = self.trend_model.last_pred_bps;
    }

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
                    let idx = if side == QuoteSide::Bid { 0 } else { 1 };
                    self.sides[idx].pending_place = None;
                }
            }
        }
        if !self.live_external_execution {
            self.refresh_quotes(ts);
        }
    }

    /// Sync real exchange position & average entry price (used in governed `LiveSmall` reconciliation).
    pub fn reconcile_exchange_position(&mut self, signed_qty: f64, avg_entry_price: f64, ts_ms: u64) {
        let was_flat = self.pos_qty.abs() <= QTY_EPS;
        self.pos_qty = if signed_qty.abs() <= QTY_EPS { 0.0 } else { signed_qty };
        if self.pos_qty == 0.0 {
            self.avg_cost = 0.0;
            self.pos_opened_ms = None;
        } else {
            if avg_entry_price > 0.0 {
                self.avg_cost = avg_entry_price;
            }
            if was_flat {
                self.pos_opened_ms = Some(ts_ms);
            }
        }
    }

    pub fn best_bbo(&self) -> Option<(f64, f64, f64, f64)> {
        let (&bt, &bq) = self.bids.iter().next_back()?;
        let (&at, &aq) = self.asks.iter().next()?;
        if bt >= at || bt <= 0 {
            return None;
        }
        let tick = self.cfg.tick_size;
        Some((bt as f64 * tick, bq, at as f64 * tick, aq))
    }

    pub fn mid_price(&self) -> Option<f64> {
        let (b, _, a, _) = self.best_bbo()?;
        Some(0.5 * (b + a))
    }

    pub fn inventory_usd(&self) -> f64 {
        let mark = self.mid_price().unwrap_or(self.last_fill_price);
        self.pos_qty * mark
    }

    pub fn net_pnl_usd(&self) -> f64 {
        let upnl = if self.pos_qty == 0.0 {
            0.0
        } else {
            let mark = self.mid_price().unwrap_or(self.last_fill_price);
            self.pos_qty * (mark - self.avg_cost)
        };
        self.realized_pnl + upnl - self.fees_paid
    }

    pub fn kill_switch_triggered(&self) -> bool {
        self.kill
    }

    pub fn latest_predictions_bps(&self) -> (f64, f64, f64) {
        (self.latest_micro_bps, self.latest_trend_bps, self.latest_comp_bps)
    }

    pub fn realized_atr_5m_bps(&self) -> f64 {
        self.trend_model.atr_5m_bps
    }

    /// High-frequency snapback Phase-1 TP (`max(phase1_tp_bps, 0.28 * atr_5m_bps)`, capped at `16 bps`).
    /// Because entry sits `7–17 bps` deep in the LOB, `+9.2..16 bps` TP snaps back right near the pre-wick BBO!
    pub fn effective_tp1_bps(&self) -> f64 {
        self.cfg
            .phase1_tp_bps
            .max(0.28 * self.trend_model.atr_5m_bps)
            .clamp(self.cfg.phase1_tp_bps, 16.0)
    }

    /// Deep-LOB entry offset (`max(base_lob_offset_bps, 0.28 * atr_5m_bps)`, clamped to `[min_lob_offset_bps, 18.0]`).
    pub fn effective_lob_offset_bps(&self) -> f64 {
        self.cfg
            .base_lob_offset_bps
            .max(0.28 * self.trend_model.atr_5m_bps)
            .clamp(self.cfg.min_lob_offset_bps, 18.0)
    }

    /// Volatility-scaled passive stop-loss from discounted entry (`max(stop_loss_bps, 0.90 * atr_5m_bps)`, capped at `45 bps`).
    pub fn effective_stop_bps(&self) -> f64 {
        self.cfg
            .stop_loss_bps
            .max(0.90 * self.trend_model.atr_5m_bps)
            .clamp(self.cfg.stop_loss_bps, 45.0)
    }

    pub fn resting_quote(&self, side: QuoteSide) -> Option<RestingQuoteView> {
        let idx = match side {
            QuoteSide::Bid => 0,
            QuoteSide::Ask => 1,
        };
        let st = &self.sides[idx];
        st.live.map(|o| RestingQuoteView {
            price: o.price_ticks as f64 * self.cfg.tick_size,
            qty_remaining: o.qty_remaining,
            queue_ahead: o.queue_ahead,
            live_since_ms: o.live_since_ms,
            cancel_in_flight: st.pending_cancel.is_some(),
        })
    }

    /// Compute the exact desired `Post-Only` orders `(Bid, Ask)` right now, applying hysteresis
    /// on sides that already have a live resting order on the exchange so quotes don't churn every second.
    pub fn desired_live_orders_with_hysteresis(
        &mut self,
        has_live_bid: bool,
        has_live_ask: bool,
    ) -> (Option<DesiredMakerOrder>, Option<DesiredMakerOrder>) {
        if self.kill || !self.cfg_ok {
            return (None, None);
        }
        let b = self.compute_desired_side(QuoteSide::Bid, !has_live_bid);
        let a = self.compute_desired_side(QuoteSide::Ask, !has_live_ask);
        (b, a)
    }

    pub fn desired_live_orders(&mut self) -> (Option<DesiredMakerOrder>, Option<DesiredMakerOrder>) {
        self.desired_live_orders_with_hysteresis(false, false)
    }

    pub fn on_depth_update(&mut self, upd: &L2DepthUpdate) {
        let ts = self.advance(upd.ts_ms);
        let tick = self.cfg.tick_size;
        if upd.is_snapshot {
            self.bids.clear();
            self.asks.clear();
        }
        for &(p, q) in &upd.bids {
            if p.is_finite() && p > 0.0 && q.is_finite() {
                let pt = (p / tick).round() as i64;
                if q <= 0.0 {
                    self.bids.remove(&pt);
                } else {
                    self.bids.insert(pt, q);
                }
            }
        }
        for &(p, q) in &upd.asks {
            if p.is_finite() && p > 0.0 && q.is_finite() {
                let pt = (p / tick).round() as i64;
                if q <= 0.0 {
                    self.asks.remove(&pt);
                } else {
                    self.asks.insert(pt, q);
                }
            }
        }
        // Keep top 50 levels per side bounded
        while self.bids.len() > 60 {
            if let Some((&k, _)) = self.bids.iter().next() {
                self.bids.remove(&k);
            }
        }
        while self.asks.len() > 60 {
            if let Some((&k, _)) = self.asks.iter().next_back() {
                self.asks.remove(&k);
            }
        }
        // Uncross corrupted book states if an out-of-order delta overlaps
        if let (Some((&bt, _)), Some((&at, _))) = (self.bids.iter().next_back(), self.asks.iter().next()) {
            if bt >= at {
                return;
            }
        }
        self.book_updates += 1;
        if let Some(mid) = self.mid_price() {
            self.trend_model.on_price_trade(ts, mid, 0.0);
            self.mid_hist_500ms.push_back((ts, mid));
            while self
                .mid_hist_500ms
                .front()
                .is_some_and(|(t0, _)| t0.saturating_add(500) < ts)
            {
                self.mid_hist_500ms.pop_front();
            }
            self.micro_model.settle_matured(ts, mid);
            let x = self.extract_micro_features(ts);
            self.latest_micro_bps = self.micro_model.predict_and_record(ts, mid, x);
            self.latest_trend_bps = self.trend_model.last_pred_bps;
            // Path-C v3: High-frequency L2 flow (65%) + 5m K-line regime (35%) skew deep-LOB quotes
            self.latest_comp_bps = 0.65 * self.latest_micro_bps + 0.35 * self.latest_trend_bps;
        }
        if !self.live_external_execution {
            self.fill_crossed_orders(ts);
            self.after_event(ts);
        }
    }

    pub fn on_public_trade(&mut self, tr: TargetPublicTrade) {
        let ts = self.advance(tr.ts_ms);
        if !(tr.price.is_finite() && tr.price > 0.0 && tr.qty.is_finite() && tr.qty > 0.0) {
            return;
        }
        self.trade_events += 1;
        let notional = tr.price * tr.qty;
        // `is_buyer_maker == false` => market BUY aggressor lifted the Ask!
        let is_buy_aggressor = !tr.is_buyer_maker;
        self.recent_trades.push_back((ts, notional, is_buy_aggressor));
        while self
            .recent_trades
            .front()
            .is_some_and(|(t0, _, _)| t0.saturating_add(5_000) < ts)
        {
            self.recent_trades.pop_front();
        }
        self.trend_model.on_price_trade(ts, tr.price, notional);
        self.latest_trend_bps = self.trend_model.last_pred_bps;
        if let Some(mid) = self.mid_price() {
            let x = self.extract_micro_features(ts);
            self.latest_micro_bps = self.micro_model.predict_and_record(ts, mid, x);
            self.latest_comp_bps = 0.65 * self.latest_micro_bps + 0.35 * self.latest_trend_bps;
        }
        if !self.live_external_execution {
            self.apply_trade_fill(ts, tr.price, tr.qty, tr.is_buyer_maker);
            self.after_event(ts);
        }
    }

    fn extract_micro_features(&mut self, ts: u64) -> [f64; MICRO_DIM] {
        let mut l5_b = [(0i64, 0.0f64); 5];
        let mut l5_a = [(0i64, 0.0f64); 5];
        for (i, (&pt, &q)) in self.bids.iter().rev().take(5).enumerate() {
            l5_b[i] = (pt, q);
        }
        for (i, (&pt, &q)) in self.asks.iter().take(5).enumerate() {
            l5_a[i] = (pt, q);
        }
        // Cont-Kukanov-Stoikov multi-level OFI across L1..L5
        let mut raw_ofi = 0.0;
        let mut depth_l5 = 0.0;
        if self.has_prev_l5 {
            let weights = [1.0, 0.7, 0.5, 0.35, 0.25];
            for k in 0..5 {
                let (bp, bq) = l5_b[k];
                let (pbp, pbq) = self.prev_l5_bids[k];
                let d_bid = if bp > pbp {
                    bq
                } else if bp == pbp {
                    bq - pbq
                } else {
                    -pbq
                };
                let (ap, aq) = l5_a[k];
                let (pap, paq) = self.prev_l5_asks[k];
                let d_ask = if ap < pap {
                    aq
                } else if ap == pap {
                    aq - paq
                } else {
                    -paq
                };
                raw_ofi += weights[k] * (d_bid - d_ask);
                depth_l5 += bq + aq;
            }
        } else {
            for k in 0..5 {
                depth_l5 += l5_b[k].1 + l5_a[k].1;
            }
            self.has_prev_l5 = true;
        }
        self.prev_l5_bids = l5_b;
        self.prev_l5_asks = l5_a;

        let norm_ofi_step = if depth_l5 > 0.0 {
            (raw_ofi / (0.35 * depth_l5)).clamp(-1.5, 1.5)
        } else {
            0.0
        };
        let dt_s = if self.last_ofi_ms > 0 {
            ((ts.saturating_sub(self.last_ofi_ms)) as f64 / 1000.0).clamp(0.001, 5.0)
        } else {
            0.05
        };
        self.last_ofi_ms = ts;
        let decay_fast = (-dt_s / 1.0).exp();
        let decay_med = (-dt_s / 5.0).exp();
        self.ofi_fast_ema = decay_fast * self.ofi_fast_ema + norm_ofi_step;
        self.ofi_med_ema = decay_med * self.ofi_med_ema + 0.35 * norm_ofi_step;
        let ofi_1s = self.ofi_fast_ema.tanh();
        let ofi_5s = self.ofi_med_ema.tanh();

        // 20-level exponentially decayed Order Book Imbalance + L1..3 vs L1..20 slope asymmetry
        let (mut w_bid, mut w_ask) = (0.0, 0.0);
        let (mut near_bid, mut tot_bid, mut near_ask, mut tot_ask) = (0.0, 0.0, 0.0, 0.0);
        for (k, (_, &q)) in self.bids.iter().rev().take(20).enumerate() {
            let w = (-0.20 * k as f64).exp();
            w_bid += w * q;
            tot_bid += q;
            if k < 3 {
                near_bid += q;
            }
        }
        for (k, (_, &q)) in self.asks.iter().take(20).enumerate() {
            let w = (-0.20 * k as f64).exp();
            w_ask += w * q;
            tot_ask += q;
            if k < 3 {
                near_ask += q;
            }
        }
        let ml_obi_20 = if w_bid + w_ask > 0.0 {
            ((w_bid - w_ask) / (w_bid + w_ask)).clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let slope_b = if tot_bid > 0.0 { near_bid / tot_bid } else { 0.0 };
        let slope_a = if tot_ask > 0.0 { near_ask / tot_ask } else { 0.0 };
        let book_slope_asym = (slope_b - slope_a).clamp(-1.0, 1.0);

        // 2-second Signed Trade Aggressor Imbalance
        let mut buy_usd = 0.0;
        let mut sell_usd = 0.0;
        let cutoff_2s = ts.saturating_sub(2_000);
        for &(t_ms, usd, is_buy) in &self.recent_trades {
            if t_ms >= cutoff_2s {
                if is_buy {
                    buy_usd += usd;
                } else {
                    sell_usd += usd;
                }
            }
        }
        let tfi_2s = ((buy_usd - sell_usd) / (buy_usd + sell_usd + 1_500.0)).clamp(-1.0, 1.0);

        // Normalized microprice edge in [-0.5, +0.5] -> scaled to [-1.0, +1.0]
        let micro_edge = if let Some((b, bq, a, aq)) = self.best_bbo() {
            let spread = (a - b).max(self.cfg.tick_size);
            let micro = if bq + aq > 0.0 {
                (b * aq + a * bq) / (bq + aq)
            } else {
                0.5 * (b + a)
            };
            let mid = 0.5 * (b + a);
            (2.0 * (micro - mid) / spread).clamp(-1.0, 1.0)
        } else {
            0.0
        };

        [ofi_1s, ofi_5s, ml_obi_20, tfi_2s, micro_edge, book_slope_asym]
    }

    fn shock_dir_500ms(&self) -> i8 {
        let veto = self.cfg.shock_veto_500ms_bps;
        if veto <= 0.0 {
            return 0;
        }
        let (Some(&(_, first)), Some(&(_, last))) =
            (self.mid_hist_500ms.front(), self.mid_hist_500ms.back())
        else {
            return 0;
        };
        if first <= 0.0 {
            return 0;
        }
        let ret = (last / first - 1.0) * BPS;
        if ret > veto {
            1
        } else if ret < -veto {
            -1
        } else {
            0
        }
    }

    #[inline]
    fn is_reducing_side(&self, side: QuoteSide) -> bool {
        match side {
            QuoteSide::Bid => self.pos_qty < -QTY_EPS,
            QuoteSide::Ask => self.pos_qty > QTY_EPS,
        }
    }

    /// Exit phase: `1` = Phase-1 fast snapback TP (`+9.2..16 bps` back to pre-wick BBO, 0–90s),
    /// `2` = Phase-2 scratch TP (`+5.2 bps`, 90–210s),
    /// `3` = Phase-3 passive BBO flatten (stop-loss, reversal >=45s, or >=210s age).
    fn exit_phase(&self) -> u8 {
        if self.pos_qty.abs() <= QTY_EPS {
            return 0;
        }
        let age_ms = self
            .pos_opened_ms
            .map(|t0| self.now_ms.saturating_sub(t0))
            .unwrap_or(0);
        let mark = self.mid_price().unwrap_or(self.last_fill_price);
        let upnl_bps = if self.avg_cost > 0.0 {
            self.pos_qty.signum() * (mark / self.avg_cost - 1.0) * BPS
        } else {
            0.0
        };
        let eff_stop_bps = self.effective_stop_bps();
        let reversal = age_ms >= MIN_REVERSAL_HOLD_MS
            && if self.pos_qty > 0.0 {
                self.latest_trend_bps <= -self.cfg.trend_veto_bps
                    && self.latest_micro_bps <= -self.cfg.reversal_exit_bps
            } else {
                self.latest_trend_bps >= self.cfg.trend_veto_bps
                    && self.latest_micro_bps >= self.cfg.reversal_exit_bps
            };
        if upnl_bps <= -eff_stop_bps || age_ms >= self.cfg.hard_flatten_ms || reversal {
            3
        } else if age_ms >= self.cfg.phase1_hold_ms {
            2
        } else {
            1
        }
    }

    /// Compute deep-LOB entry tick (NEVER Level 1; always `>= max(3 ticks, min_lob_offset_bps)` outside BBO)
    /// and snap 1 tick in front of the thickest nearby L50 liquidity wall when present.
    fn find_deep_lob_ticks(&self, side: QuoteSide, t_bid: i64, t_ask: i64, mid: f64) -> (i64, bool) {
        let tick = self.cfg.tick_size;
        let min_offset_ticks = ceil_div(mid * self.cfg.min_lob_offset_bps / BPS, tick).max(3);
        let skew_bps = (0.55 * self.latest_micro_bps + 0.45 * self.latest_trend_bps).clamp(-6.0, 6.0);
        let reservation_mid = mid * (1.0 + skew_bps / BPS);
        let eff_offset_bps = self.effective_lob_offset_bps();
        let win_ticks = ceil_div(mid * self.cfg.wall_search_bps / BPS, tick).clamp(2, 14);

        match side {
            QuoteSide::Bid => {
                let max_bid_tick = t_bid - min_offset_ticks;
                let raw_tick = floor_div(reservation_mid * (1.0 - eff_offset_bps / BPS), tick)
                    .min(max_bid_tick);
                let mut sum_q = 0.0;
                let mut cnt_q = 0usize;
                for (_, &q) in self.bids.iter().rev().take(20) {
                    sum_q += q;
                    cnt_q += 1;
                }
                let avg_q = if cnt_q > 0 { sum_q / cnt_q as f64 } else { 0.0 };
                let lo = raw_tick - win_ticks;
                let hi = (raw_tick + 2).min(max_bid_tick - 1);
                if lo <= hi && avg_q > 0.0 {
                    let mut best_wall: Option<(i64, f64)> = None;
                    for (&pt, &q) in self.bids.range(lo..=hi) {
                        if best_wall.map(|(_, bq)| q > bq).unwrap_or(true) {
                            best_wall = Some((pt, q));
                        }
                    }
                    if let Some((wall_pt, wall_q)) = best_wall {
                        if wall_q >= 1.6 * avg_q {
                            return ((wall_pt + 1).min(max_bid_tick), true);
                        }
                    }
                }
                (raw_tick, false)
            }
            QuoteSide::Ask => {
                let min_ask_tick = t_ask + min_offset_ticks;
                let raw_tick = ceil_div(reservation_mid * (1.0 + eff_offset_bps / BPS), tick)
                    .max(min_ask_tick);
                let mut sum_q = 0.0;
                let mut cnt_q = 0usize;
                for (_, &q) in self.asks.iter().take(20) {
                    sum_q += q;
                    cnt_q += 1;
                }
                let avg_q = if cnt_q > 0 { sum_q / cnt_q as f64 } else { 0.0 };
                let lo = (raw_tick - 2).max(min_ask_tick + 1);
                let hi = raw_tick + win_ticks;
                if lo <= hi && avg_q > 0.0 {
                    let mut best_wall: Option<(i64, f64)> = None;
                    for (&pt, &q) in self.asks.range(lo..=hi) {
                        if best_wall.map(|(_, bq)| q > bq).unwrap_or(true) {
                            best_wall = Some((pt, q));
                        }
                    }
                    if let Some((wall_pt, wall_q)) = best_wall {
                        if wall_q >= 1.6 * avg_q {
                            return ((wall_pt - 1).max(min_ask_tick), true);
                        }
                    }
                }
                (raw_tick, false)
            }
        }
    }

    fn compute_desired_side(
        &mut self,
        side: QuoteSide,
        strict_entry_hurdle: bool,
    ) -> Option<DesiredMakerOrder> {
        let (b, _, a, _) = self.best_bbo()?;
        let mid = 0.5 * (b + a);
        let tick = self.cfg.tick_size;
        let t_bid = (b / tick).round() as i64;
        let t_ask = (a / tick).round() as i64;

        let reducing = self.is_reducing_side(side);
        if reducing {
            let phase = self.exit_phase();
            let tp_bps = match phase {
                1 => self.effective_tp1_bps(),
                2 => self.cfg.phase2_tp_bps,
                _ => 0.0,
            };
            let price_ticks = match side {
                QuoteSide::Ask => {
                    if phase <= 2 && self.avg_cost > 0.0 {
                        let raw_tp = self.avg_cost * (1.0 + tp_bps / BPS);
                        ceil_div(raw_tp, tick)
                            .max(ceil_div(self.avg_cost, tick) + 1)
                            .max(t_bid + 1)
                    } else {
                        t_ask.max(t_bid + 1)
                    }
                }
                QuoteSide::Bid => {
                    if phase <= 2 && self.avg_cost > 0.0 {
                        let raw_tp = self.avg_cost * (1.0 - tp_bps / BPS);
                        floor_div(raw_tp, tick)
                            .min(floor_div(self.avg_cost, tick) - 1)
                            .min(t_ask - 1)
                    } else {
                        t_bid.min(t_ask - 1)
                    }
                }
            };
            if price_ticks <= 0 {
                return None;
            }
            let price = price_ticks as f64 * tick;
            let qty = floor_div(self.pos_qty.abs(), self.cfg.lot_size) as f64 * self.cfg.lot_size;
            if qty < self.cfg.min_order_qty {
                return None;
            }
            return Some(DesiredMakerOrder {
                side,
                price_ticks,
                price,
                qty,
                reduce_only: true,
                fronted_wall: false,
            });
        }

        // Adverse 500ms shock Cancel-First veto applies to inventory-increasing entries only
        let shock = self.shock_dir_500ms();
        if (side == QuoteSide::Ask && shock > 0) || (side == QuoteSide::Bid && shock < 0) {
            return None;
        }

        if self.force_reduce_only || self.clip_scale <= 0.0 || self.book_updates < 5 {
            return None;
        }
        let inv = self.inventory_usd();
        let signal_req = if strict_entry_hurdle {
            self.cfg.min_signal_bias_bps
        } else {
            -1.2
        };
        let trend_veto = if strict_entry_hurdle {
            self.cfg.trend_veto_bps
        } else {
            self.cfg.trend_veto_bps + 2.0
        };
        let micro_veto = if strict_entry_hurdle {
            2.0
        } else {
            self.cfg.cancel_adverse_micro_bps
        };

        let ((price_ticks, fronted_wall), usd_cap) = match side {
            QuoteSide::Bid => {
                if inv >= self.cfg.max_symbol_notional_usd - self.cfg.min_notional_usd {
                    return None;
                }
                if self.latest_micro_bps >= self.cfg.min_signal_bias_bps
                    && self.latest_trend_bps < -self.cfg.trend_veto_bps
                {
                    if strict_entry_hurdle {
                        self.trend_veto_blocks += 1;
                    }
                    return None;
                }
                if self.latest_comp_bps < signal_req
                    || self.latest_trend_bps < -trend_veto
                    || self.latest_micro_bps < -micro_veto
                {
                    return None;
                }
                (
                    self.find_deep_lob_ticks(QuoteSide::Bid, t_bid, t_ask, mid),
                    self.cfg.max_symbol_notional_usd - inv,
                )
            }
            QuoteSide::Ask => {
                if inv <= -(self.cfg.max_symbol_notional_usd - self.cfg.min_notional_usd) {
                    return None;
                }
                if self.latest_micro_bps <= -self.cfg.min_signal_bias_bps
                    && self.latest_trend_bps > self.cfg.trend_veto_bps
                {
                    if strict_entry_hurdle {
                        self.trend_veto_blocks += 1;
                    }
                    return None;
                }
                if self.latest_comp_bps > -signal_req
                    || self.latest_trend_bps > trend_veto
                    || self.latest_micro_bps > micro_veto
                {
                    return None;
                }
                (
                    self.find_deep_lob_ticks(QuoteSide::Ask, t_bid, t_ask, mid),
                    self.cfg.max_symbol_notional_usd + inv,
                )
            }
        };
        if price_ticks <= 0 {
            return None;
        }
        let price = price_ticks as f64 * tick;
        let usd = (self.cfg.order_clip_usd * self.clip_scale).min(usd_cap);
        if usd < self.cfg.min_notional_usd {
            return None;
        }
        let qty = floor_div(usd / price, self.cfg.lot_size) as f64 * self.cfg.lot_size;
        if qty < self.cfg.min_order_qty || qty * price < self.cfg.min_notional_usd {
            return None;
        }
        Some(DesiredMakerOrder {
            side,
            price_ticks,
            price,
            qty,
            reduce_only: false,
            fronted_wall,
        })
    }

    // ---- Paper latency / queue simulator -----------------------------------

    fn advance(&mut self, ts: u64) -> u64 {
        let ts = ts.max(self.now_ms);
        self.now_ms = ts;
        for idx in 0..2 {
            if self.sides[idx].pending_cancel.is_some_and(|c| c.eff_ms <= ts) {
                let c = self.sides[idx].pending_cancel.take().unwrap();
                if self.sides[idx].live.map(|o| o.id) == Some(c.order_id) {
                    self.sides[idx].live = None;
                    if matches!(c.reason, CancelReason::AlphaDecay | CancelReason::ShockVeto) {
                        self.cancel_first_saves += 1;
                    }
                }
            }
            if self.sides[idx].pending_place.is_some_and(|p| p.eff_ms <= ts) {
                let pp = self.sides[idx].pending_place.take().unwrap();
                if !self.kill && self.sides[idx].live.is_none() {
                    if let Some((b, bq, a, aq)) = self.best_bbo() {
                        let tick = self.cfg.tick_size;
                        let tb = (b / tick).round() as i64;
                        let ta = (a / tick).round() as i64;
                        let valid_post_only = if idx == 0 { pp.price_ticks < ta } else { pp.price_ticks > tb };
                        if valid_post_only {
                            let q_ahead = if idx == 0 {
                                if pp.price_ticks == tb {
                                    bq
                                } else if pp.price_ticks > tb {
                                    0.0
                                } else {
                                    self.bids.get(&pp.price_ticks).copied().unwrap_or(bq)
                                }
                            } else if pp.price_ticks == ta {
                                aq
                            } else if pp.price_ticks < ta {
                                0.0
                            } else {
                                self.asks.get(&pp.price_ticks).copied().unwrap_or(aq)
                            };
                            let id = self.next_order_id;
                            self.next_order_id += 1;
                            self.quotes_placed += 1;
                            self.sides[idx].live = Some(Resting {
                                id,
                                price_ticks: pp.price_ticks,
                                qty_remaining: pp.qty,
                                queue_ahead: q_ahead,
                                live_since_ms: pp.eff_ms,
                                reduce_only: pp.reduce_only,
                            });
                        }
                    }
                }
            }
        }
        if let Some(mid) = self.mid_price() {
            let pending = std::mem::take(&mut self.pending_markouts);
            for pm in pending {
                if pm.due_ms <= ts {
                    let f = &mut self.fills[pm.fill_idx];
                    let mo = match f.side {
                        QuoteSide::Bid => (mid - f.price) / f.price * BPS,
                        QuoteSide::Ask => (f.price - mid) / f.price * BPS,
                    };
                    match pm.horizon_idx {
                        0 => f.markout_1s_bps = Some(mo),
                        1 => f.markout_5s_bps = Some(mo),
                        _ => f.markout_30s_bps = Some(mo),
                    }
                } else {
                    self.pending_markouts.push(pm);
                }
            }
        }
        ts
    }

    fn apply_trade_fill(&mut self, ts: u64, price: f64, qty: f64, is_buyer_maker: bool) {
        let pt = (price / self.cfg.tick_size).round() as i64;
        let idx = if is_buyer_maker { 0 } else { 1 };
        let Some(mut o) = self.sides[idx].live else {
            return;
        };
        let through = if is_buyer_maker {
            pt < o.price_ticks
        } else {
            pt > o.price_ticks
        };
        let (fill_qty, adverse) = if through {
            (o.qty_remaining, true)
        } else if pt == o.price_ticks {
            let consumed = o.queue_ahead.min(qty);
            o.queue_ahead -= consumed;
            let excess = (qty - consumed).max(0.0);
            self.sides[idx].live = Some(o);
            (o.qty_remaining.min(excess), false)
        } else {
            return;
        };
        if fill_qty > QTY_EPS {
            self.execute_fill(idx, fill_qty, ts, adverse);
        }
    }

    fn fill_crossed_orders(&mut self, ts: u64) {
        let Some((b, _, a, _)) = self.best_bbo() else {
            return;
        };
        let tick = self.cfg.tick_size;
        let tb = (b / tick).round() as i64;
        let ta = (a / tick).round() as i64;
        if let Some(o) = self.sides[0].live {
            if ta <= o.price_ticks {
                self.execute_fill(0, o.qty_remaining, ts, true);
            }
        }
        if let Some(o) = self.sides[1].live {
            if tb >= o.price_ticks {
                self.execute_fill(1, o.qty_remaining, ts, true);
            }
        }
    }

    fn execute_fill(&mut self, idx: usize, qty: f64, ts: u64, adverse: bool) {
        let Some(mut o) = self.sides[idx].live else {
            return;
        };
        let mut qty = qty.min(o.qty_remaining);
        if o.reduce_only {
            qty = qty.min(self.pos_qty.abs());
            if qty <= QTY_EPS {
                self.sides[idx].live = None;
                return;
            }
        }
        o.qty_remaining -= qty;
        let (order_id, price_ticks) = (o.id, o.price_ticks);
        if o.qty_remaining <= QTY_EPS {
            self.sides[idx].live = None;
        } else {
            self.sides[idx].live = Some(o);
        }
        let side = if idx == 0 { QuoteSide::Bid } else { QuoteSide::Ask };
        let price = price_ticks as f64 * self.cfg.tick_size;
        let notional = price * qty;
        let fee = notional * self.cfg.maker_fee_bps / BPS;
        let signed = if idx == 0 { qty } else { -qty };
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
        if idx == 0 {
            self.buy_fills += 1;
        } else {
            self.sell_fills += 1;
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

    fn after_event(&mut self, ts: u64) {
        let net = self.net_pnl_usd();
        self.peak_net = self.peak_net.max(net);
        self.max_drawdown = self.max_drawdown.max(self.peak_net - net);
        if !self.kill && net <= -self.cfg.daily_kill_switch_loss_usd {
            self.kill = true;
            for idx in 0..2 {
                self.sides[idx].pending_place = None;
                if let Some(o) = self.sides[idx].live {
                    if self.sides[idx].pending_cancel.is_none() {
                        self.sides[idx].pending_cancel = Some(PendingCancel {
                            eff_ms: ts.saturating_add(self.cfg.simulated_order_latency_ms),
                            order_id: o.id,
                            reason: CancelReason::RiskHalt,
                        });
                        self.cancels_sent += 1;
                    }
                }
            }
            return;
        }
        if !self.live_external_execution {
            self.refresh_quotes(ts);
        }
    }

    fn refresh_quotes(&mut self, ts: u64) {
        if self.kill || !self.cfg_ok {
            return;
        }
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            let idx = if side == QuoteSide::Bid { 0 } else { 1 };
            let shock = self.shock_dir_500ms();
            let shock_veto = !self.is_reducing_side(side)
                && ((side == QuoteSide::Ask && shock > 0)
                    || (side == QuoteSide::Bid && shock < 0));
            if shock_veto {
                self.sides[idx].pending_place = None;
                if let Some(o) = self.sides[idx].live {
                    if self.sides[idx].pending_cancel.is_none() {
                        self.sides[idx].pending_cancel = Some(PendingCancel {
                            eff_ms: ts.saturating_add(self.cfg.simulated_order_latency_ms),
                            order_id: o.id,
                            reason: CancelReason::ShockVeto,
                        });
                        self.cancels_sent += 1;
                        self.shock_veto_cancels += 1;
                    }
                }
                continue;
            }
            let desired_new = self.compute_desired_side(side, true);
            let desired_keep = self.compute_desired_side(side, false);
            let Some(o) = self.sides[idx].live else {
                if let Some(d) = desired_new {
                    if self.sides[idx].pending_place.is_none() {
                        self.sides[idx].pending_place = Some(PendingPlace {
                            eff_ms: ts.saturating_add(self.cfg.simulated_order_latency_ms),
                            price_ticks: d.price_ticks,
                            qty: d.qty,
                            reduce_only: d.reduce_only,
                        });
                    }
                }
                continue;
            };
            if self.sides[idx].pending_cancel.is_some() {
                continue;
            }
            match desired_keep {
                None => {
                    let reason = if o.reduce_only {
                        CancelReason::RiskHalt
                    } else {
                        CancelReason::AlphaDecay
                    };
                    self.sides[idx].pending_cancel = Some(PendingCancel {
                        eff_ms: ts.saturating_add(self.cfg.simulated_order_latency_ms),
                        order_id: o.id,
                        reason,
                    });
                    self.cancels_sent += 1;
                }
                Some(dk) => {
                    if o.price_ticks != dk.price_ticks
                        && ts.saturating_sub(o.live_since_ms) >= self.cfg.min_quote_life_ms
                    {
                        self.sides[idx].pending_cancel = Some(PendingCancel {
                            eff_ms: ts.saturating_add(self.cfg.simulated_order_latency_ms),
                            order_id: o.id,
                            reason: CancelReason::Requote,
                        });
                        self.cancels_sent += 1;
                        if let Some(dn) = desired_new {
                            self.sides[idx].pending_place = Some(PendingPlace {
                                eff_ms: ts.saturating_add(self.cfg.simulated_order_latency_ms),
                                price_ticks: dn.price_ticks,
                                qty: dn.qty,
                                reduce_only: dn.reduce_only,
                            });
                        }
                    }
                }
            }
        }
    }

    pub fn summary(&self, now_ms: u64) -> DirectPredSummary {
        let mid = self.mid_price();
        let mut mo = [0.0; 3];
        for (h, avg) in mo.iter_mut().enumerate() {
            let mut sum = 0.0;
            let mut n = 0u64;
            for f in &self.fills {
                let val = match h {
                    0 => f.markout_1s_bps,
                    1 => f.markout_5s_bps,
                    _ => f.markout_30s_bps,
                }
                .or_else(|| {
                    if f.ts_ms.saturating_add(MARKOUT_HORIZONS_MS[h]) <= now_ms {
                        mid.map(|m| match f.side {
                            QuoteSide::Bid => (m - f.price) / f.price * BPS,
                            QuoteSide::Ask => (f.price - m) / f.price * BPS,
                        })
                    } else {
                        None
                    }
                });
                if let Some(v) = val {
                    sum += v;
                    n += 1;
                }
            }
            if n > 0 {
                *avg = sum / n as f64;
            }
        }
        let upnl = if self.pos_qty == 0.0 {
            0.0
        } else {
            let mark = mid.unwrap_or(self.last_fill_price);
            self.pos_qty * (mark - self.avg_cost)
        };
        let net = self.realized_pnl + upnl - self.fees_paid;
        DirectPredSummary {
            symbol: self.cfg.symbol.clone(),
            book_updates: self.book_updates,
            trade_events: self.trade_events,
            kline_bars_loaded: self.trend_model.bars.len(),
            matured_micro_samples: self.micro_model.matured_count,
            micro_oos_directional_hit_rate: self.micro_model.oos_hit_rate(),
            latest_micro_pred_bps: self.latest_micro_bps,
            latest_trend_pred_bps: self.latest_trend_bps,
            latest_composite_pred_bps: self.latest_comp_bps,
            trend_veto_blocks: self.trend_veto_blocks,
            quotes_placed: self.quotes_placed,
            cancels_sent: self.cancels_sent,
            cancel_first_saves: self.cancel_first_saves,
            shock_veto_cancels: self.shock_veto_cancels,
            fills_count: self.fills.len() as u64,
            buy_fills: self.buy_fills,
            sell_fills: self.sell_fills,
            total_volume_usd: self.total_volume,
            fees_paid_usd: self.fees_paid,
            realized_pnl_usd: self.realized_pnl,
            unrealized_pnl_usd: upnl,
            net_pnl_usd: net,
            net_pnl_bps_per_volume: if self.total_volume > 0.0 {
                net / self.total_volume * BPS
            } else {
                0.0
            },
            max_drawdown_usd: self.max_drawdown,
            ending_inventory_usd: self.inventory_usd(),
            kill_switch_triggered: self.kill,
            avg_markout_1s_bps: mo[0],
            avg_markout_5s_bps: mo[1],
            avg_markout_30s_bps: mo[2],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(ts_ms: u64, bid: f64, bid_sz: f64, ask: f64, ask_sz: f64) -> L2DepthUpdate {
        L2DepthUpdate {
            ts_ms,
            is_snapshot: true,
            bids: vec![(bid, bid_sz), (bid - 0.01, bid_sz * 0.5)],
            asks: vec![(ask, ask_sz), (ask + 0.01, ask_sz * 0.5)],
        }
    }

    #[test]
    fn never_quotes_l1_and_fronts_deep_lob_liquidity_wall_for_fast_snapback() {
        let cfg = DirectPredConfig::mainstream_crypto_100usd("SOLUSDT", 0.01, 0.1, 0.1, 5.0);
        let mut e = DualHorizonDirectEngine::new(cfg);

        // 1. Balanced book (~0 bps signal) -> stays idle
        for k in 0..8 {
            e.on_depth_update(&snap(k * 100, 73.50, 100.0, 73.51, 100.0));
        }
        assert!(e.resting_quote(QuoteSide::Bid).is_none());
        assert!(e.resting_quote(QuoteSide::Ask).is_none());

        // 2. Construct an L50 book with BestBid=73.50, BestAsk=73.51, and a massive Bid Wall at 73.42!
        let deep_book_with_wall = |ts_ms: u64, l1_bid_sz: f64| L2DepthUpdate {
            ts_ms,
            is_snapshot: true,
            bids: vec![
                (73.50, l1_bid_sz),
                (73.49, 80.0),
                (73.47, 90.0),
                (73.45, 100.0),
                (73.43, 90.0),
                (73.42, 6_000.0), // Huge institutional liquidity wall 8 ticks deep!
                (73.40, 120.0),
            ],
            asks: vec![(73.51, 40.0), (73.53, 80.0), (73.58, 100.0)],
        };

        for k in 10..16u64 {
            e.on_public_trade(TargetPublicTrade {
                ts_ms: k * 100,
                price: 73.51,
                qty: 180.0,
                is_buyer_maker: false,
            });
            e.on_depth_update(&deep_book_with_wall(k * 100 + 20, 400.0 + k as f64 * 50.0));
        }
        e.on_depth_update(&deep_book_with_wall(2_000, 900.0));
        e.on_depth_update(&deep_book_with_wall(2_020, 900.0));

        // Verify: NEVER placed at BestBid (73.50)! Snapped 1 tick in front of 73.42 wall -> 73.43!
        let (desired_b, _) = e.desired_live_orders();
        let db = desired_b.expect("deep LOB bid emitted");
        assert!(db.fronted_wall, "must detect and front the 73.42 L50 bid wall");
        assert!((db.price - 73.43).abs() < 1e-9, "expected 73.43 (1 tick ahead of 73.42 wall), got {}", db.price);
        let bid = e.resting_quote(QuoteSide::Bid).expect("resting deep LOB bid");
        assert!(bid.price <= 73.44, "must NEVER sit at L1 73.50: {}", bid.price);

        // 3. Impatient market seller sweeps down to 73.425 -> fills our deep 73.43 Bid (wall at 73.42 holds!)
        e.on_public_trade(TargetPublicTrade {
            ts_ms: 2_200,
            price: 73.42,
            qty: 1_500.0,
            is_buyer_maker: true,
        });
        // Book immediately snaps back to normal BBO 73.49 / 73.50!
        e.on_depth_update(&snap(2_500, 73.49, 400.0, 73.50, 150.0));
        let tp = e.resting_quote(QuoteSide::Ask).expect("fast snapback reduce-only TP ask");
        // Notice TP (~73.50) doesn't even need price to exceed the original 73.51 Ask!
        assert!(tp.price <= 73.51 + 1e-9, "snapback TP sits right back near original BBO: {}", tp.price);

        // 4. Normal buying at 73.51 fills our snapback TP within seconds -> net profit after 4 bps fees!
        e.on_public_trade(TargetPublicTrade {
            ts_ms: 8_000,
            price: 73.51,
            qty: 2_000.0,
            is_buyer_maker: false,
        });
        let s = e.summary(8_000);
        assert_eq!(s.buy_fills, 1);
        assert_eq!(s.sell_fills, 1);
        assert!(s.net_pnl_usd > 0.0, "must net positive on snapback after 4 bps fees: {}", s.net_pnl_usd);
    }

    #[test]
    fn bearish_minute_trend_filter_vetoes_counter_trend_long_entries() {
        let cfg = DirectPredConfig::mainstream_crypto_100usd("XRPUSDT", 0.0001, 0.1, 0.1, 5.0);
        let mut e = DualHorizonDirectEngine::new(cfg);

        // Seed strong bearish 1m K-lines (60 bars, -10 bps/min downtrend)
        let mut bars = Vec::new();
        let mut p = 1.05;
        for i in 0..60u64 {
            let next = p * (1.0 - 0.0010);
            bars.push(OneMinBar {
                start_ms: i * 60_000,
                open: p,
                high: p,
                low: next,
                close: next,
                turnover_usd: 80_000.0,
            });
            p = next;
        }
        e.seed_historical_klines(bars);
        assert!(
            e.latest_predictions_bps().1 < -2.5,
            "bearish trend pred {}",
            e.latest_predictions_bps().1
        );

        // Even with strong temporary L2 bid imbalance, counter-trend Long entry is vetoed!
        let base_ts = 3_660_000;
        for k in 0..10u64 {
            e.on_public_trade(TargetPublicTrade {
                ts_ms: base_ts + k * 50,
                price: 0.9901,
                qty: 10_000.0,
                is_buyer_maker: false,
            });
            e.on_depth_update(&L2DepthUpdate {
                ts_ms: base_ts + k * 50 + 10,
                is_snapshot: true,
                bids: vec![(0.9900, 50_000.0 + k as f64 * 20_000.0)],
                asks: vec![(0.9901, 100.0)],
            });
        }
        assert!(e.resting_quote(QuoteSide::Bid).is_none(), "counter-trend buy must be vetoed");
        assert!(e.summary(base_ts + 1_000).trend_veto_blocks > 0);
    }
}
