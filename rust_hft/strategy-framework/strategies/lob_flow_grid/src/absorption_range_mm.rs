//! De-Toxified Orderbook + Absorbed-Trade Support/Resistance Range Market Maker.
//!
//! Core microstructure mechanism (100% causal / zero lookahead):
//! 1. **De-Spoofed Persistent LOB Depth Profile**:
//!    - Tracks level continuity and ignores fleeting spoof walls (`dwell < min_dwell_ms`)
//!      while capping outlier single-order spikes (`<= outlier_depth_cap_mult * avg_top20_usd`).
//!    - Integrates persistent resting bid/ask notional over time with exponential decay (`zone_halflife_secs`).
//! 2. **De-Toxified Absorbed Trade Profile (`去掉毒订单 / 孤立巨单`)**:
//!    - Coalesces same-side public prints within `burst_coalesce_ms` (`50 ms`) into true aggressor parent bursts.
//!    - Classifies a burst as **Toxic** when it sweeps across multiple price levels
//!      (`swept_ticks >= 2 && swept_bps >= toxic_sweep_bps`) or exceeds `toxic_size_mult * ewma_burst_usd`.
//!    - Excludes toxic bursts from zone construction (feeding them instead into a fast Cancel-First
//!      toxicity radar), while accumulating **clean absorbed seller/buyer volume** per tick.
//! 3. **Structural `[Support S, Resistance R]` Range Market Making + Breakout Escape**:
//!    - Identifies the dominant Support cluster `S` and Resistance cluster `R`.
//!    - Quotes `Post-Only` inside `[S + front_ticks, R - front_ticks]` ONLY when net tradable width
//!      clears `[min_range_width_bps, max_range_width_bps]` and toxicity is benign.
//!    - Exits via Half-Range (`~65%` of box, clearing fees + net target) or Full-Range opposite edge,
//!      with fast passive-then-IOC Taker escape if the structural support/resistance breaks.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::lead_lag_mm::{QuoteSide, TargetPublicTrade};

const BPS: f64 = 10_000.0;
const QTY_EPS: f64 = 1e-12;
const MARKOUT_HORIZONS_MS: [u64; 3] = [1_000, 5_000, 30_000];

/// Exit target mode once one leg fills inside `[Support, Resistance]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RangeExitMode {
    /// Lock in profit past the range midpoint (`65%` of `[S, R]`, floored by `min_tp_gross_bps`).
    HalfRange,
    /// Rest take-profit at the opposite structural boundary (`R - front_ticks` or `S + front_ticks`).
    FullRange,
    /// Intraday 15m directional momentum filter + one-sided pullback entry at de-toxified Support/Resistance.
    TrendAlignedOneSided,
    /// Single-venue high-turnover shallow L2-L5 absorption + immediate breakeven/scratch exit ("一打平就出去").
    FastBreakevenSingleVenue,
    /// L1 Queue-Imbalance protected maker + immediate +1 tick / 0-tick scratch exit (ideal for 0-fee pairs).
    QueueImbalanceScratch,
    /// Cross-venue Binance fair-value lead + high-turnover L1/L2 entry + immediate breakeven/lead-flip exit.
    CrossVenueLeadBreakeven,
    /// Cross-venue Binance fair-value lead + Bybit de-toxified Support/Resistance + immediate breakeven exit.
    CrossVenueAbsorbBreakeven,
    /// Short-horizon lead-asset momentum impulse minus own move (`beta * lead_ret_1.5s - own_ret_1.5s`) + fast breakeven.
    LeadImpulseJoinBreakeven,
    /// Naive L1 BBO baseline mode (quotes `BestBid` / `BestAsk` directly without structural range).
    NaiveL1Bbo,
}

/// Configuration for the Absorption Range Market Maker and its ablation arms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbsorptionRangeConfig {
    pub arm_name: String,
    pub symbol: String,
    pub tick_size: f64,
    pub lot_size: f64,
    pub min_order_qty: f64,
    pub min_notional_usd: f64,
    pub equity_usd: f64,
    pub order_clip_usd: f64,
    pub max_position_usd: f64,
    /// Maker fee per side in bps (`2.0` bps on standard Bybit = `4.0` bps round-trip).
    pub maker_fee_bps: f64,
    /// Taker fee per side in bps (`5.5` bps on standard Bybit, charged on hard breakout IOC stops).
    pub taker_fee_bps: f64,
    /// Simulated wire latency for both order placement and cancellation (`10` ms Tokyo).
    pub simulated_order_latency_ms: u64,
    /// Minimum resting order life (`ms`) before non-urgent requotes.
    pub min_quote_life_ms: u64,
    /// Rolling exponential decay halflife (`secs`) for LOB + absorbed trade profile (`300s` = 5m).
    pub zone_halflife_secs: f64,
    /// Warmup duration (`ms`) before structural zone entries are enabled.
    pub warmup_ms: u64,
    /// Enable de-toxification (filter toxic sweeps, outlier bursts, and fleeting spoof walls).
    pub filter_toxic_and_spoof: bool,
    /// Minimum continuous level survival (`ms`) before resting depth counts toward support/resistance.
    pub min_dwell_ms: u64,
    /// Cap single-level depth spike at `mult * mean_top20_usd` when accumulating profile.
    pub outlier_depth_cap_mult: f64,
    /// Window (`ms`) to coalesce fragmented child prints of one market sweep.
    pub burst_coalesce_ms: u64,
    /// Minimum price span (`bps`) across `>= 2` ticks for a coalesced burst to be flagged toxic.
    pub toxic_sweep_bps: f64,
    /// Burst notional multiple above rolling EWMA to flag an isolated jumbo print as toxic.
    pub toxic_size_mult: f64,
    /// Weight of clean absorbed trade USD relative to time-averaged persistent book USD.
    pub absorbed_trade_weight: f64,
    /// Maximum distance (`bps` from `mid`) scanned for local support/resistance clusters.
    pub max_zone_scan_bps: f64,
    /// Minimum tradable range width (`bps` between bid quote and ask quote) required to open quotes.
    pub min_range_width_bps: f64,
    /// Maximum tradable range width (`bps`) so quotes stay in an active intraday micro-box.
    pub max_range_width_bps: f64,
    /// Maximum distance (`bps`) from current BBO to our entry quote before actually resting the order
    /// (avoids resting dead orders far away until price enters the striking zone).
    pub max_resting_dist_bps: f64,
    /// Required cluster prominence multiple over the scanned band's mean score.
    pub min_prominence_ratio: f64,
    /// Maximum toxicity ratio `toxic_ema / (toxic_ema + clean_ema)` allowed for new entries.
    pub max_toxicity_ratio: f64,
    /// Minimum gross take-profit (`bps` from `avg_cost`) in Phase 1 (`> 2 * maker_fee_bps`).
    pub min_tp_gross_bps: f64,
    /// Phase-1 hold duration (`ms`) before stepping TP down to fee-covering scratch (`+4.8 bps`).
    pub phase1_hold_ms: u64,
    /// Maximum inventory hold duration (`ms`) before passive BBO flatten.
    pub max_hold_ms: u64,
    /// Soft breakout distance (`bps` beyond structural `S` or `R` peak) triggering immediate BBO exit.
    pub soft_breakout_beyond_zone_bps: f64,
    /// Hard stop-loss (`bps` from `avg_cost`) triggering immediate Taker IOC stop across the spread.
    pub hard_taker_stop_bps: f64,
    /// Daily kill-switch drawdown cap (`USD`).
    pub daily_kill_loss_usd: f64,
    /// Required cross-venue Binance fair-value edge (`bps` above `2 * maker_fee_bps`) for CrossVenue modes.
    pub min_lead_edge_over_fees_bps: f64,
    /// Beta multiplier applied to lead-asset short-horizon return (`1.0` same coin, `2.2` NVDA->SOXL, `1.5` BTC->MSTR).
    pub lead_beta: f64,
    /// Restrict new entries to US Regular Trading Hours (`13:30..21:00 UTC`).
    pub rth_utc_only: bool,
    /// Enable tick-accurate instant breakeven / +1-tick scratch exit ("一打平就出去").
    pub instant_breakeven_exit: bool,
    /// Minimum blended 5m/15m trend (`bps`) for one-sided pullback quoting (`0.0` = two-sided).
    pub one_sided_trend_min_bps: f64,
    /// Require lead-asset / cross-venue momentum & fair-value confirmation when lead feed is present.
    pub use_lead_shield: bool,
    pub exit_mode: RangeExitMode,
}

impl AbsorptionRangeConfig {
    /// Core De-Toxified Absorption Range MM (`Half-Range TP`, `$100` equity, `2.0/5.5 bps` fees).
    pub fn clean_half_range_100usd(
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
    ) -> Self {
        Self {
            arm_name: "Clean_Absorption_HalfTP".into(),
            symbol: symbol.into(),
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
            equity_usd: 100.0,
            order_clip_usd: 20.0,
            max_position_usd: 24.0, // Strict single-clip cap per symbol
            maker_fee_bps: 2.0,
            taker_fee_bps: 5.5,
            simulated_order_latency_ms: 10,
            min_quote_life_ms: 2_000,
            zone_halflife_secs: 300.0, // 5-minute rolling profile
            warmup_ms: 120_000,        // 2-minute initial profile warmup
            filter_toxic_and_spoof: true,
            min_dwell_ms: 1_500,
            outlier_depth_cap_mult: 3.0,
            burst_coalesce_ms: 50,
            toxic_sweep_bps: 3.0,
            toxic_size_mult: 6.0,
            absorbed_trade_weight: 1.6,
            max_zone_scan_bps: 28.0,
            min_range_width_bps: 10.0,
            max_range_width_bps: 32.0,
            max_resting_dist_bps: 14.0,
            min_prominence_ratio: 1.35,
            max_toxicity_ratio: 0.38,
            min_tp_gross_bps: 8.0, // >= +4.0 bps net after 4.0 bps round-trip maker fee
            phase1_hold_ms: 120_000,
            max_hold_ms: 240_000,
            soft_breakout_beyond_zone_bps: 12.0,
            hard_taker_stop_bps: 22.0,
            daily_kill_loss_usd: 15.0,
            min_lead_edge_over_fees_bps: 0.0,
            lead_beta: 1.0,
            rth_utc_only: false,
            instant_breakeven_exit: false,
            one_sided_trend_min_bps: 0.0,
            use_lead_shield: false,
            exit_mode: RangeExitMode::HalfRange,
        }
    }

    /// S1/S2: L1 Queue-Imbalance + De-Toxified Flow Veto + Instant Tick-Flip Breakeven Scratch.
    #[allow(clippy::too_many_arguments)]
    pub fn tick_flip_queue_scratch_100usd(
        arm_name: impl Into<String>,
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
        maker_fee_bps: f64,
        rth_utc_only: bool,
    ) -> Self {
        let mut c = Self::queue_imbalance_scratch_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = arm_name.into();
        c.maker_fee_bps = maker_fee_bps;
        c.min_quote_life_ms = 1_200;
        c.min_tp_gross_bps = 2.0 * maker_fee_bps + 2.4;
        c.phase1_hold_ms = 22_000;
        c.max_hold_ms = 110_000;
        c.soft_breakout_beyond_zone_bps = 22.0;
        c.hard_taker_stop_bps = 38.0;
        c.rth_utc_only = rth_utc_only;
        c.instant_breakeven_exit = true;
        c
    }

    /// S3: Two-sided De-Toxified Support/Resistance Box + Stage-2 Breakeven Exit ("先薄利、超时一打平就出去").
    pub fn detox_box_fast_breakeven_100usd(
        arm_name: impl Into<String>,
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
        maker_fee_bps: f64,
    ) -> Self {
        let mut c = Self::fast_breakeven_single_venue_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = arm_name.into();
        c.maker_fee_bps = maker_fee_bps;
        c.max_zone_scan_bps = 20.0;
        c.min_range_width_bps = (2.0 * maker_fee_bps + 3.0).max(5.0);
        c.max_range_width_bps = 40.0;
        c.max_resting_dist_bps = 12.0;
        c.min_prominence_ratio = 1.25;
        c.min_tp_gross_bps = 2.0 * maker_fee_bps + 2.5;
        c.phase1_hold_ms = 28_000;
        c.max_hold_ms = 120_000;
        c.soft_breakout_beyond_zone_bps = 22.0;
        c.hard_taker_stop_bps = 38.0;
        c.instant_breakeven_exit = true;
        c
    }

    /// S4/S5/S6: One-Sided Intraday Momentum + De-Toxified Support/Resistance Pullback + Stage-2 Breakeven Exit.
    #[allow(clippy::too_many_arguments)]
    pub fn one_sided_pullback_fast_breakeven_100usd(
        arm_name: impl Into<String>,
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
        maker_fee_bps: f64,
        one_sided_trend_min_bps: f64,
        rth_utc_only: bool,
        use_lead_shield: bool,
        lead_beta: f64,
    ) -> Self {
        let mut c = Self::clean_half_range_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = arm_name.into();
        c.maker_fee_bps = maker_fee_bps;
        c.warmup_ms = 60_000;
        c.max_zone_scan_bps = 22.0;
        c.max_resting_dist_bps = 12.0;
        c.min_prominence_ratio = 1.22;
        c.min_tp_gross_bps = 2.0 * maker_fee_bps + 2.6;
        c.phase1_hold_ms = 32_000;
        c.max_hold_ms = 160_000;
        c.soft_breakout_beyond_zone_bps = 22.0;
        c.hard_taker_stop_bps = 38.0;
        c.rth_utc_only = rth_utc_only;
        c.instant_breakeven_exit = true;
        c.one_sided_trend_min_bps = one_sided_trend_min_bps;
        c.use_lead_shield = use_lead_shield;
        c.lead_beta = lead_beta;
        c.min_lead_edge_over_fees_bps = if maker_fee_bps > 0.0 { 1.0 } else { 0.0 };
        c.exit_mode = RangeExitMode::TrendAlignedOneSided;
        c
    }

    /// Core De-Toxified Absorption Range MM (`Full-Range Opposite-Boundary TP`).
    pub fn clean_full_range_100usd(
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
    ) -> Self {
        let mut c = Self::clean_half_range_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = "Clean_Absorption_FullTP".into();
        c.min_tp_gross_bps = 9.0;
        c.phase1_hold_ms = 120_000;
        c.exit_mode = RangeExitMode::FullRange;
        c
    }

    /// Ablation control: Raw cumulative book + raw trades WITHOUT removing toxic sweeps or spoof walls.
    pub fn naive_raw_range_100usd(
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
    ) -> Self {
        let mut c = Self::clean_half_range_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = "Naive_Raw_Range_NoDetox".into();
        c.filter_toxic_and_spoof = false;
        c.min_dwell_ms = 0;
        c.outlier_depth_cap_mult = 100.0;
        c.max_toxicity_ratio = 1.0; // No toxic flow gate
        c
    }

    /// Hybrid arm: Intraday 15m directional trend + one-sided passive entry at de-toxified Support/Resistance.
    pub fn trend_aligned_absorption_100usd(
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
    ) -> Self {
        let mut c = Self::clean_half_range_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = "Trend_OneSided_Absorption".into();
        c.min_tp_gross_bps = 10.5;
        c.phase1_hold_ms = 150_000;
        c.exit_mode = RangeExitMode::TrendAlignedOneSided;
        c
    }

    /// Hybrid arm v2: 15m directional trend + de-toxified S/R pullback + fast breakeven/micro-edge exit ("一打平就走").
    pub fn trend_aligned_fast_breakeven_100usd(
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
        maker_fee_bps: f64,
    ) -> Self {
        let mut c = Self::clean_half_range_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = "Trend_OneSided_FastBE".into();
        c.maker_fee_bps = maker_fee_bps;
        c.min_init_and_tp_for_fee(maker_fee_bps);
        c.exit_mode = RangeExitMode::TrendAlignedOneSided;
        c
    }

    fn min_init_and_tp_for_fee(&mut self, maker_fee_bps: f64) {
        self.min_tp_gross_bps = 2.0 * maker_fee_bps + 2.8;
        self.phase1_hold_ms = 35_000;
        self.max_hold_ms = 120_000;
        self.soft_breakout_beyond_zone_bps = 14.0;
        self.hard_taker_stop_bps = 35.0;
    }

    /// H4 / S7: Lead-asset 1.5s unpriced momentum impulse (`beta * lead_ret_1.5s - own_ret_1.5s`) + 4s TTL + immediate breakeven.
    #[allow(clippy::too_many_arguments)]
    pub fn lead_impulse_join_breakeven_100usd(
        arm_name: impl Into<String>,
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
        maker_fee_bps: f64,
        lead_beta: f64,
        trigger_impulse_bps: f64,
        rth_utc_only: bool,
    ) -> Self {
        let mut c = Self::fast_breakeven_single_venue_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = arm_name.into();
        c.maker_fee_bps = maker_fee_bps;
        c.warmup_ms = 15_000;
        c.min_quote_life_ms = 1_200;
        c.min_tp_gross_bps = 2.0 * maker_fee_bps + 2.4;
        c.phase1_hold_ms = 22_000;
        c.max_hold_ms = 95_000;
        c.soft_breakout_beyond_zone_bps = 20.0;
        c.hard_taker_stop_bps = 36.0;
        c.lead_beta = lead_beta;
        c.min_lead_edge_over_fees_bps = trigger_impulse_bps;
        c.rth_utc_only = rth_utc_only;
        c.instant_breakeven_exit = true;
        c.exit_mode = RangeExitMode::LeadImpulseJoinBreakeven;
        c
    }

    /// H1: High-volume single-venue shallow de-toxified absorption + immediate breakeven/scratch exit ("一打平就走").
    pub fn fast_breakeven_single_venue_100usd(
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
    ) -> Self {
        let mut c = Self::clean_half_range_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = "H1_Bybit_FastBreakeven".into();
        c.warmup_ms = 60_000;
        c.max_zone_scan_bps = 15.0;
        c.min_range_width_bps = 5.0;
        c.max_range_width_bps = 35.0;
        c.max_resting_dist_bps = 10.0;
        c.min_prominence_ratio = 1.20;
        c.phase1_hold_ms = 18_000;
        c.max_hold_ms = 40_000;
        c.soft_breakout_beyond_zone_bps = 8.0;
        c.hard_taker_stop_bps = 16.0;
        c.exit_mode = RangeExitMode::FastBreakevenSingleVenue;
        c
    }

    /// H0: L1 Queue-Imbalance protected maker + immediate +1 tick / 0-tick scratch exit.
    pub fn queue_imbalance_scratch_100usd(
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
    ) -> Self {
        let mut c = Self::fast_breakeven_single_venue_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = "H0_QueueImb_FastScratch".into();
        c.warmup_ms = 15_000;
        c.min_quote_life_ms = 800;
        c.phase1_hold_ms = 15_000;
        c.max_hold_ms = 35_000;
        c.exit_mode = RangeExitMode::QueueImbalanceScratch;
        c
    }

    /// H2: Cross-venue Binance fair-value lead + high-volume L1/L2 entry + immediate breakeven/lead-flip exit.
    pub fn cross_venue_lead_breakeven_100usd(
        arm_name: impl Into<String>,
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
        min_lead_edge_over_fees_bps: f64,
    ) -> Self {
        let mut c = Self::fast_breakeven_single_venue_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = arm_name.into();
        c.warmup_ms = 30_000;
        c.min_quote_life_ms = 500;
        c.phase1_hold_ms = 18_000;
        c.max_hold_ms = 38_000;
        c.hard_taker_stop_bps = 18.0;
        c.min_lead_edge_over_fees_bps = min_lead_edge_over_fees_bps;
        c.exit_mode = RangeExitMode::CrossVenueLeadBreakeven;
        c
    }

    /// H3: Cross-venue Binance fair-value lead + Bybit de-toxified Support/Resistance + immediate breakeven exit.
    pub fn cross_venue_absorb_breakeven_100usd(
        arm_name: impl Into<String>,
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
        min_lead_edge_over_fees_bps: f64,
    ) -> Self {
        let mut c = Self::fast_breakeven_single_venue_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = arm_name.into();
        c.warmup_ms = 60_000;
        c.min_quote_life_ms = 1_000;
        c.phase1_hold_ms = 20_000;
        c.max_hold_ms = 45_000;
        c.hard_taker_stop_bps = 18.0;
        c.min_lead_edge_over_fees_bps = min_lead_edge_over_fees_bps;
        c.exit_mode = RangeExitMode::CrossVenueAbsorbBreakeven;
        c
    }

    /// Baseline control: Traditional L1 BBO two-sided market making (`BestBid` / `BestAsk`).
    pub fn baseline_l1_bbo_100usd(
        symbol: impl Into<String>,
        tick_size: f64,
        lot_size: f64,
        min_order_qty: f64,
        min_notional_usd: f64,
    ) -> Self {
        let mut c = Self::clean_half_range_100usd(
            symbol,
            tick_size,
            lot_size,
            min_order_qty,
            min_notional_usd,
        );
        c.arm_name = "Baseline_L1_BBO_MM".into();
        c.warmup_ms = 10_000;
        c.min_tp_gross_bps = 4.5;
        c.exit_mode = RangeExitMode::NaiveL1Bbo;
        c
    }
}

/// Summary diagnostics emitted at the end of a historical replay run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbsorptionRangeSummary {
    pub arm_name: String,
    pub symbol: String,
    pub book_updates: u64,
    pub public_trades: u64,
    pub clean_bursts: u64,
    pub toxic_bursts_filtered: u64,
    pub toxic_cancel_saves: u64,
    pub quotes_placed: u64,
    pub cancels_sent: u64,
    pub maker_fills: u64,
    pub taker_stop_fills: u64,
    pub closed_round_trips: u64,
    pub winning_round_trips: u64,
    pub win_rate: f64,
    pub breakout_exits: u64,
    pub total_volume_usd: f64,
    pub gross_pnl_usd: f64,
    pub fees_paid_usd: f64,
    pub net_pnl_usd: f64,
    pub gross_pnl_bps_per_vol: f64,
    pub net_pnl_bps_per_vol: f64,
    pub max_drawdown_usd: f64,
    pub ending_inventory_usd: f64,
    pub kill_switch_triggered: bool,
    pub avg_markout_1s_bps: f64,
    pub avg_markout_5s_bps: f64,
    pub avg_markout_30s_bps: f64,
}

#[derive(Debug, Clone, Copy)]
struct LevelProfile {
    resting_bid_usd_sec: f64,
    resting_ask_usd_sec: f64,
    absorbed_sell_usd: f64,
    absorbed_buy_usd: f64,
    last_decay_ms: u64,
}

impl LevelProfile {
    fn new(ts_ms: u64) -> Self {
        Self {
            resting_bid_usd_sec: 0.0,
            resting_ask_usd_sec: 0.0,
            absorbed_sell_usd: 0.0,
            absorbed_buy_usd: 0.0,
            last_decay_ms: ts_ms,
        }
    }

    #[inline]
    fn decay_to(&mut self, ts_ms: u64, tau_ms: f64) {
        if ts_ms > self.last_decay_ms {
            let dt = (ts_ms - self.last_decay_ms) as f64;
            let f = (-dt / tau_ms).exp();
            self.resting_bid_usd_sec *= f;
            self.resting_ask_usd_sec *= f;
            self.absorbed_sell_usd *= f;
            self.absorbed_buy_usd *= f;
            self.last_decay_ms = ts_ms;
        }
    }
}

#[derive(Debug, Clone)]
struct CoalescedBurst {
    is_buyer_maker: bool, // true => Taker Sell hitting Bid; false => Taker Buy lifting Ask
    start_ms: u64,
    last_ms: u64,
    min_tick: i64,
    max_tick: i64,
    total_usd: f64,
    prints: Vec<(i64, f64)>,
}

#[derive(Debug, Clone, Copy)]
struct OneMinRangeBar {
    bucket_ms: u64,
    open: f64,
    high: f64,
    low: f64,
    close: f64,
}

#[derive(Debug, Clone, Copy)]
struct StickySideAnchor {
    zone_peak_tick: i64,
    quote_tick: i64,
    opposite_peak_tick: i64,
    initial_wall_qty: f64,
    armed_at_ms: u64,
}

#[derive(Debug, Clone, Copy)]
struct RestingOrder {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelKind {
    Requote,
    ToxicOrCollapse,
    KillSwitch,
}

#[derive(Debug, Clone, Copy)]
struct PendingCancel {
    eff_ms: u64,
    order_id: u64,
    kind: CancelKind,
}

#[derive(Debug, Default, Clone, Copy)]
struct SideSlot {
    live: Option<RestingOrder>,
    pending_place: Option<PendingPlace>,
    pending_cancel: Option<PendingCancel>,
}

#[derive(Debug, Clone, Copy)]
struct PendingMarkout {
    side: QuoteSide,
    fill_price: f64,
    horizon_idx: usize,
    due_ms: u64,
}

/// Deterministic event-driven De-Toxified Absorption Range Market Making Engine.
pub struct AbsorptionRangeEngine {
    cfg: AbsorptionRangeConfig,
    tau_ms: f64,
    first_event_ms: Option<u64>,
    now_ms: u64,
    last_book_sample_ms: u64,
    last_profile_gc_ms: u64,

    // Live reconstructed L2 book (`price_ticks -> qty`)
    bids: BTreeMap<i64, f64>,
    asks: BTreeMap<i64, f64>,
    bid_first_seen: BTreeMap<i64, u64>,
    ask_first_seen: BTreeMap<i64, u64>,

    // Rolling de-spoofed depth + de-toxified absorbed volume profile
    profile: BTreeMap<i64, LevelProfile>,
    active_burst: Option<CoalescedBurst>,
    ewma_burst_usd: f64,

    // Fast toxicity & directional sweep radar (`10s` decay)
    clean_flow_ema: f64,
    toxic_buy_ema: f64,
    toxic_sell_ema: f64,
    last_flow_decay_ms: u64,

    // Active structural range & sticky entry anchors
    bars_1m: VecDeque<OneMinRangeBar>,
    building_bar: Option<OneMinRangeBar>,
    sticky_anchors: [Option<StickySideAnchor>; 2],
    active_entry_support_tick: Option<i64>,
    active_entry_resist_tick: Option<i64>,

    // Optional Cross-Venue / Cross-Asset Lead state
    lead_last_price: f64,
    lead_ticks_seen: u64,
    lead_basis_seeded: bool,
    ema_basis_bps: f64,
    last_basis_ms: u64,
    lead_hist_500ms: VecDeque<(u64, f64)>,
    lead_hist_1500ms: VecDeque<(u64, f64)>,
    lead_hist_10s: VecDeque<(u64, f64)>,
    own_hist_1500ms: VecDeque<(u64, f64)>,

    // Order simulation & accounting
    sides: [SideSlot; 2],
    next_order_id: u64,
    pos_qty: f64,
    avg_cost: f64,
    pos_opened_ms: Option<u64>,
    episode_realized_net: f64,
    episode_had_breakout: bool,
    last_fill_price: f64,

    realized_pnl_usd: f64,
    fees_paid_usd: f64,
    total_volume_usd: f64,
    peak_net_usd: f64,
    max_drawdown_usd: f64,
    kill: bool,

    // Counters & markouts
    book_updates: u64,
    public_trades: u64,
    clean_bursts: u64,
    toxic_bursts_filtered: u64,
    toxic_cancel_saves: u64,
    quotes_placed: u64,
    cancels_sent: u64,
    maker_fills: u64,
    taker_stop_fills: u64,
    closed_round_trips: u64,
    winning_round_trips: u64,
    breakout_exits: u64,
    pending_markouts: Vec<PendingMarkout>,
    markout_sums: [f64; 3],
    markout_counts: [u64; 3],
}

#[inline]
fn floor_div(val: f64, step: f64) -> i64 {
    ((val / step) + 1e-9).floor() as i64
}

#[inline]
fn ceil_div(val: f64, step: f64) -> i64 {
    ((val / step) - 1e-9).ceil() as i64
}

impl AbsorptionRangeEngine {
    pub fn new(cfg: AbsorptionRangeConfig) -> Self {
        let tau_secs = cfg.zone_halflife_secs.max(10.0) / std::f64::consts::LN_2;
        Self {
            cfg,
            tau_ms: tau_secs * 1_000.0,
            first_event_ms: None,
            now_ms: 0,
            last_book_sample_ms: 0,
            last_profile_gc_ms: 0,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            bid_first_seen: BTreeMap::new(),
            ask_first_seen: BTreeMap::new(),
            profile: BTreeMap::new(),
            active_burst: None,
            ewma_burst_usd: 250.0,
            clean_flow_ema: 100.0,
            toxic_buy_ema: 0.0,
            toxic_sell_ema: 0.0,
            last_flow_decay_ms: 0,
            bars_1m: VecDeque::with_capacity(16),
            building_bar: None,
            sticky_anchors: [None, None],
            active_entry_support_tick: None,
            active_entry_resist_tick: None,
            lead_last_price: 0.0,
            lead_ticks_seen: 0,
            lead_basis_seeded: false,
            ema_basis_bps: 0.0,
            last_basis_ms: 0,
            lead_hist_500ms: VecDeque::with_capacity(64),
            lead_hist_1500ms: VecDeque::with_capacity(128),
            lead_hist_10s: VecDeque::with_capacity(512),
            own_hist_1500ms: VecDeque::with_capacity(128),
            sides: [SideSlot::default(), SideSlot::default()],
            next_order_id: 1,
            pos_qty: 0.0,
            avg_cost: 0.0,
            pos_opened_ms: None,
            episode_realized_net: 0.0,
            episode_had_breakout: false,
            last_fill_price: 0.0,
            realized_pnl_usd: 0.0,
            fees_paid_usd: 0.0,
            total_volume_usd: 0.0,
            peak_net_usd: 0.0,
            max_drawdown_usd: 0.0,
            kill: false,
            book_updates: 0,
            public_trades: 0,
            clean_bursts: 0,
            toxic_bursts_filtered: 0,
            toxic_cancel_saves: 0,
            quotes_placed: 0,
            cancels_sent: 0,
            maker_fills: 0,
            taker_stop_fills: 0,
            closed_round_trips: 0,
            winning_round_trips: 0,
            breakout_exits: 0,
            pending_markouts: Vec::with_capacity(64),
            markout_sums: [0.0; 3],
            markout_counts: [0; 3],
        }
    }

    pub fn best_bbo_ticks(&self) -> Option<(i64, f64, i64, f64)> {
        let (&bt, &bq) = self.bids.iter().next_back()?;
        let (&at, &aq) = self.asks.iter().next()?;
        if bt >= at || bt <= 0 {
            return None;
        }
        Some((bt, bq, at, aq))
    }

    pub fn mid_price(&self) -> Option<f64> {
        let (bt, _, at, _) = self.best_bbo_ticks()?;
        Some(0.5 * (bt + at) as f64 * self.cfg.tick_size)
    }

    pub fn gross_pnl_usd(&self) -> f64 {
        let upnl = if self.pos_qty.abs() <= QTY_EPS {
            0.0
        } else {
            let mark = self.mid_price().unwrap_or(self.last_fill_price);
            self.pos_qty * (mark - self.avg_cost)
        };
        self.realized_pnl_usd + upnl
    }

    pub fn net_pnl_usd(&self) -> f64 {
        self.gross_pnl_usd() - self.fees_paid_usd
    }

    pub fn inventory_usd(&self) -> f64 {
        let mark = self.mid_price().unwrap_or(self.last_fill_price);
        self.pos_qty * mark
    }

    /// Feed a pre-parsed `(price_ticks, qty)` L2 snapshot or delta update.
    pub fn on_tick_depth_update(
        &mut self,
        ts_ms: u64,
        is_snapshot: bool,
        bids: &[(i64, f64)],
        asks: &[(i64, f64)],
    ) {
        let ts = self.advance_clock(ts_ms);
        self.flush_matured_burst(ts);

        if is_snapshot {
            self.bids.clear();
            self.asks.clear();
        }
        for &(pt, q) in bids {
            if pt <= 0 || !q.is_finite() {
                continue;
            }
            if q <= 0.0 {
                self.bids.remove(&pt);
                self.bid_first_seen.remove(&pt);
            } else {
                if !self.bids.contains_key(&pt) {
                    self.bid_first_seen.insert(pt, ts);
                }
                self.bids.insert(pt, q);
            }
        }
        for &(pt, q) in asks {
            if pt <= 0 || !q.is_finite() {
                continue;
            }
            if q <= 0.0 {
                self.asks.remove(&pt);
                self.ask_first_seen.remove(&pt);
            } else {
                if !self.asks.contains_key(&pt) {
                    self.ask_first_seen.insert(pt, ts);
                }
                self.asks.insert(pt, q);
            }
        }

        // Bound book memory to 400 levels per side so full Bybit ob200 state stays lossless
        while self.bids.len() > 400 {
            if let Some((&k, _)) = self.bids.iter().next() {
                self.bids.remove(&k);
                self.bid_first_seen.remove(&k);
            }
        }
        while self.asks.len() > 400 {
            if let Some((&k, _)) = self.asks.iter().next_back() {
                self.asks.remove(&k);
                self.ask_first_seen.remove(&k);
            }
        }

        let Some((bt, _, at, _)) = self.best_bbo_ticks() else {
            return;
        };
        if bt >= at {
            return;
        }
        self.book_updates += 1;

        // Conservative FIFO queue shrinkage when resting liquidity at our level cancels!
        if let Some(mut o) = self.sides[0].live {
            if o.price_ticks <= bt {
                let d_now = self.bids.get(&o.price_ticks).copied().unwrap_or(0.0);
                if d_now < o.queue_ahead {
                    o.queue_ahead = d_now;
                    self.sides[0].live = Some(o);
                }
            }
        }
        if let Some(mut o) = self.sides[1].live {
            if o.price_ticks >= at {
                let d_now = self.asks.get(&o.price_ticks).copied().unwrap_or(0.0);
                if d_now < o.queue_ahead {
                    o.queue_ahead = d_now;
                    self.sides[1].live = Some(o);
                }
            }
        }

        // Update 1-minute rolling bars for causal 10m oscillating-box Efficiency Ratio check
        let mid_now = 0.5 * (bt + at) as f64 * self.cfg.tick_size;
        self.update_1m_bar(ts, mid_now);
        self.own_hist_1500ms.push_back((ts, mid_now));
        while self
            .own_hist_1500ms
            .front()
            .is_some_and(|&(t0, _)| t0.saturating_add(1_500) < ts)
        {
            self.own_hist_1500ms.pop_front();
        }

        // Sample persistent L2 depth every 250ms into the rolling profile
        if ts >= self.last_book_sample_ms.saturating_add(250) {
            let dt_s = if self.last_book_sample_ms > 0 {
                ((ts - self.last_book_sample_ms) as f64 / 1000.0).clamp(0.05, 2.0)
            } else {
                0.25
            };
            self.last_book_sample_ms = ts;
            self.accumulate_persistent_depth(ts, dt_s);
        }

        // Periodic GC of distant stale profile nodes every 60s
        if ts >= self.last_profile_gc_ms.saturating_add(60_000) {
            self.last_profile_gc_ms = ts;
            self.gc_distant_profile(bt, at);
        }

        self.fill_crossed_orders(ts, bt, at);
        self.after_event(ts);
    }

    /// Feed an external lead-venue print (e.g. Binance USD-M `aggTrade` with wire delay already added).
    pub fn on_lead_trade(&mut self, ts_ms: u64, price: f64, _qty: f64, _is_buyer_maker: bool) {
        if !(price.is_finite() && price > 0.0) {
            return;
        }
        let ts = self.advance_clock(ts_ms);
        self.lead_last_price = price;
        self.lead_ticks_seen += 1;
        self.lead_hist_500ms.push_back((ts, price));
        while self
            .lead_hist_500ms
            .front()
            .is_some_and(|&(t0, _)| t0.saturating_add(500) < ts)
        {
            self.lead_hist_500ms.pop_front();
        }
        self.lead_hist_1500ms.push_back((ts, price));
        while self
            .lead_hist_1500ms
            .front()
            .is_some_and(|&(t0, _)| t0.saturating_add(1_500) < ts)
        {
            self.lead_hist_1500ms.pop_front();
        }
        self.lead_hist_10s.push_back((ts, price));
        while self
            .lead_hist_10s
            .front()
            .is_some_and(|&(t0, _)| t0.saturating_add(10_000) < ts)
        {
            self.lead_hist_10s.pop_front();
        }
        if let Some(mid) = self.mid_price() {
            let raw_basis = (price / mid - 1.0) * BPS;
            if !self.lead_basis_seeded {
                self.ema_basis_bps = raw_basis;
                self.lead_basis_seeded = true;
                self.last_basis_ms = ts;
            } else if ts > self.last_basis_ms {
                let dt_s = (ts - self.last_basis_ms) as f64 / 1000.0;
                let w = 1.0 - (-dt_s / 300.0).exp();
                self.ema_basis_bps += w * (raw_basis - self.ema_basis_bps).clamp(-15.0, 15.0);
                self.last_basis_ms = ts;
            }
        }
        if matches!(
            self.cfg.exit_mode,
            RangeExitMode::CrossVenueLeadBreakeven
                | RangeExitMode::CrossVenueAbsorbBreakeven
                | RangeExitMode::LeadImpulseJoinBreakeven
        ) {
            self.after_event(ts);
        }
    }

    #[inline]
    fn lead_ret_10s_bps(&self) -> f64 {
        let (Some(&(_, p0)), Some(&(_, p1))) =
            (self.lead_hist_10s.front(), self.lead_hist_10s.back())
        else {
            return 0.0;
        };
        if p0 <= 0.0 { 0.0 } else { (p1 / p0 - 1.0) * BPS }
    }

    #[inline]
    fn lead_ret_1500ms_bps(&self) -> f64 {
        let (Some(&(_, p0)), Some(&(_, p1))) =
            (self.lead_hist_1500ms.front(), self.lead_hist_1500ms.back())
        else {
            return 0.0;
        };
        if p0 <= 0.0 { 0.0 } else { (p1 / p0 - 1.0) * BPS }
    }

    #[inline]
    fn own_ret_1500ms_bps(&self) -> f64 {
        let (Some(&(_, p0)), Some(&(_, p1))) =
            (self.own_hist_1500ms.front(), self.own_hist_1500ms.back())
        else {
            return 0.0;
        };
        if p0 <= 0.0 { 0.0 } else { (p1 / p0 - 1.0) * BPS }
    }

    #[inline]
    fn in_allowed_session(ts_ms: u64, rth_utc_only: bool) -> bool {
        if !rth_utc_only {
            return true;
        }
        let sec_of_day = (ts_ms / 1_000) % 86_400;
        // 13:30 UTC (48600s) .. 21:00 UTC (75600s)
        (48_600..=75_600).contains(&sec_of_day)
    }

    #[inline]
    fn lead_fair_bybit_mid(&self) -> Option<f64> {
        if !self.lead_basis_seeded || self.lead_ticks_seen < 25 || self.lead_last_price <= 0.0 {
            return None;
        }
        Some(self.lead_last_price / (1.0 + self.ema_basis_bps / BPS))
    }

    #[inline]
    fn lead_ret_500ms_bps(&self) -> f64 {
        let (Some(&(_, p0)), Some(&(_, p1))) =
            (self.lead_hist_500ms.front(), self.lead_hist_500ms.back())
        else {
            return 0.0;
        };
        if p0 <= 0.0 {
            0.0
        } else {
            (p1 / p0 - 1.0) * BPS
        }
    }

    #[inline]
    fn top3_bid_share(&self) -> f64 {
        let b3: f64 = self.bids.iter().rev().take(3).map(|(_, &q)| q).sum();
        let a3: f64 = self.asks.iter().take(3).map(|(_, &q)| q).sum();
        if b3 + a3 <= QTY_EPS {
            0.5
        } else {
            b3 / (b3 + a3)
        }
    }

    pub fn on_public_trade(&mut self, tr: TargetPublicTrade) {
        if !(tr.price.is_finite() && tr.price > 0.0 && tr.qty.is_finite() && tr.qty > 0.0) {
            return;
        }
        let ts = self.advance_clock(tr.ts_ms);
        self.public_trades += 1;
        let pt = (tr.price / self.cfg.tick_size).round() as i64;
        let usd = tr.price * tr.qty;

        // 1. Update resting maker fills first (strictly before the strategy reacts to this trade!)
        self.apply_trade_fill(ts, pt, tr.qty, tr.is_buyer_maker);

        // 2. Coalesce consecutive same-side prints within `burst_coalesce_ms`
        let append_current = self.active_burst.as_ref().is_some_and(|b| {
            b.is_buyer_maker == tr.is_buyer_maker
                && ts <= b.last_ms.saturating_add(self.cfg.burst_coalesce_ms)
        });
        if append_current {
            let b = self.active_burst.as_mut().unwrap();
            b.last_ms = ts;
            b.min_tick = b.min_tick.min(pt);
            b.max_tick = b.max_tick.max(pt);
            b.total_usd += usd;
            if let Some(last) = b.prints.last_mut().filter(|(t, _)| *t == pt) {
                last.1 += usd;
            } else {
                b.prints.push((pt, usd));
            }
        } else {
            if let Some(prev) = self.active_burst.take() {
                self.settle_coalesced_burst(ts, prev);
            }
            self.active_burst = Some(CoalescedBurst {
                is_buyer_maker: tr.is_buyer_maker,
                start_ms: ts,
                last_ms: ts,
                min_tick: pt,
                max_tick: pt,
                total_usd: usd,
                prints: vec![(pt, usd)],
            });
        }

        self.after_event(ts);
    }

    fn flush_matured_burst(&mut self, ts: u64) {
        let expired = self
            .active_burst
            .as_ref()
            .is_some_and(|b| ts > b.last_ms.saturating_add(self.cfg.burst_coalesce_ms));
        if expired {
            if let Some(b) = self.active_burst.take() {
                self.settle_coalesced_burst(ts, b);
            }
        }
    }

    fn decay_flow_emas(&mut self, ts: u64) {
        if self.last_flow_decay_ms == 0 {
            self.last_flow_decay_ms = ts;
            return;
        }
        if ts > self.last_flow_decay_ms {
            let dt_s = (ts - self.last_flow_decay_ms) as f64 / 1000.0;
            // 10s exponential decay on fast toxicity radar
            let f = (-dt_s / 10.0).exp();
            self.clean_flow_ema *= f;
            self.toxic_buy_ema *= f;
            self.toxic_sell_ema *= f;
            self.last_flow_decay_ms = ts;
        }
    }

    fn settle_coalesced_burst(&mut self, ts: u64, burst: CoalescedBurst) {
        self.decay_flow_emas(ts);
        let mid = self
            .mid_price()
            .unwrap_or(burst.min_tick as f64 * self.cfg.tick_size);
        let swept_ticks = burst.max_tick - burst.min_tick;
        let swept_bps = if mid > 0.0 {
            (swept_ticks as f64 * self.cfg.tick_size) / mid * BPS
        } else {
            0.0
        };
        let is_jumbo_outlier = burst.total_usd > self.cfg.toxic_size_mult * self.ewma_burst_usd.max(50.0);
        // Update rolling burst EWMA conservatively (clamped so one whale print doesn't blind future checks)
        let capped_for_ewma = burst.total_usd.min(4.0 * self.ewma_burst_usd.max(100.0));
        self.ewma_burst_usd = 0.992 * self.ewma_burst_usd + 0.008 * capped_for_ewma;

        let is_toxic = self.cfg.filter_toxic_and_spoof
            && ((swept_ticks >= 2 && swept_bps >= self.cfg.toxic_sweep_bps) || is_jumbo_outlier);

        if is_toxic {
            self.toxic_bursts_filtered += 1;
            if burst.is_buyer_maker {
                self.toxic_sell_ema += burst.total_usd;
            } else {
                self.toxic_buy_ema += burst.total_usd;
            }
        } else {
            self.clean_bursts += 1;
            self.clean_flow_ema += burst.total_usd;
            let tau_ms = self.tau_ms;
            for (pt, usd) in burst.prints {
                let node = self
                    .profile
                    .entry(pt)
                    .or_insert_with(|| LevelProfile::new(burst.start_ms));
                node.decay_to(ts, tau_ms);
                if burst.is_buyer_maker {
                    // Seller hit Bid and was absorbed -> Support evidence
                    node.absorbed_sell_usd += usd;
                } else {
                    // Buyer lifted Ask and was absorbed -> Resistance evidence
                    node.absorbed_buy_usd += usd;
                }
            }
        }
    }

    fn accumulate_persistent_depth(&mut self, ts: u64, dt_s: f64) {
        let Some((bt, _, at, _)) = self.best_bbo_ticks() else {
            return;
        };
        let tick = self.cfg.tick_size;
        let mid = 0.5 * (bt + at) as f64 * tick;
        let max_scan_ticks = ceil_div(mid * (self.cfg.max_zone_scan_bps + 6.0) / BPS, tick).max(6);

        // Compute mean top-20 USD depth to cap single-order spoof walls
        let mut sum_usd = 0.0;
        let mut cnt = 0usize;
        for (&pt, &q) in self.bids.iter().rev().take(20) {
            sum_usd += (pt as f64 * tick) * q;
            cnt += 1;
        }
        for (&pt, &q) in self.asks.iter().take(20) {
            sum_usd += (pt as f64 * tick) * q;
            cnt += 1;
        }
        let avg_lvl_usd = if cnt > 0 { sum_usd / cnt as f64 } else { 1_000.0 };
        let cap_usd = (self.cfg.outlier_depth_cap_mult * avg_lvl_usd).max(500.0);
        let min_dwell = if self.cfg.filter_toxic_and_spoof {
            self.cfg.min_dwell_ms
        } else {
            0
        };
        let tau_ms = self.tau_ms;

        let lo_bid = (bt - max_scan_ticks).max(1);
        for (&pt, &q) in self.bids.range(lo_bid..=bt) {
            let born = self.bid_first_seen.get(&pt).copied().unwrap_or(ts);
            if ts.saturating_sub(born) < min_dwell {
                continue;
            }
            let usd = ((pt as f64 * tick) * q).min(cap_usd);
            let node = self
                .profile
                .entry(pt)
                .or_insert_with(|| LevelProfile::new(ts));
            node.decay_to(ts, tau_ms);
            node.resting_bid_usd_sec += usd * dt_s;
        }

        let hi_ask = at + max_scan_ticks;
        for (&pt, &q) in self.asks.range(at..=hi_ask) {
            let born = self.ask_first_seen.get(&pt).copied().unwrap_or(ts);
            if ts.saturating_sub(born) < min_dwell {
                continue;
            }
            let usd = ((pt as f64 * tick) * q).min(cap_usd);
            let node = self
                .profile
                .entry(pt)
                .or_insert_with(|| LevelProfile::new(ts));
            node.decay_to(ts, tau_ms);
            node.resting_ask_usd_sec += usd * dt_s;
        }
    }

    fn gc_distant_profile(&mut self, bt: i64, at: i64) {
        let mid = 0.5 * (bt + at) as f64 * self.cfg.tick_size;
        let keep_ticks = ceil_div(mid * 80.0 / BPS, self.cfg.tick_size).max(40);
        let lo = bt - keep_ticks;
        let hi = at + keep_ticks;
        self.profile.retain(|&pt, _| pt >= lo && pt <= hi);
    }

    fn score_at(&self, pt: i64, ts: u64, is_support: bool) -> f64 {
        let Some(node) = self.profile.get(&pt) else {
            return 0.0;
        };
        let f = if ts > node.last_decay_ms {
            (-((ts - node.last_decay_ms) as f64) / self.tau_ms).exp()
        } else {
            1.0
        };
        let tau_s = self.tau_ms / 1_000.0;
        if is_support {
            (node.resting_bid_usd_sec * f / tau_s)
                + self.cfg.absorbed_trade_weight * (node.absorbed_sell_usd * f)
        } else {
            (node.resting_ask_usd_sec * f / tau_s)
                + self.cfg.absorbed_trade_weight * (node.absorbed_buy_usd * f)
        }
    }

    fn update_1m_bar(&mut self, ts: u64, mid: f64) {
        if !(mid.is_finite() && mid > 0.0) {
            return;
        }
        let bucket = (ts / 60_000) * 60_000;
        match &mut self.building_bar {
            None => {
                self.building_bar = Some(OneMinRangeBar {
                    bucket_ms: bucket,
                    open: mid,
                    high: mid,
                    low: mid,
                    close: mid,
                });
            }
            Some(cur) if cur.bucket_ms == bucket => {
                cur.high = cur.high.max(mid);
                cur.low = cur.low.min(mid);
                cur.close = mid;
            }
            Some(cur) if bucket > cur.bucket_ms => {
                let done = *cur;
                self.bars_1m.push_back(done);
                while self.bars_1m.len() > 20 {
                    self.bars_1m.pop_front();
                }
                self.building_bar = Some(OneMinRangeBar {
                    bucket_ms: bucket,
                    open: mid,
                    high: mid,
                    low: mid,
                    close: mid,
                });
            }
            _ => {}
        }
    }

    /// Intraday 15-minute momentum return (`bps`) for `TrendAlignedOneSided` mode.
    fn trend_15m_bps(&self) -> Option<f64> {
        if self.bars_1m.len() < 10 {
            return None;
        }
        let start_idx = self.bars_1m.len().saturating_sub(15);
        let open_0 = self.bars_1m[start_idx].open;
        let close_now = self
            .building_bar
            .map(|b| b.close)
            .unwrap_or_else(|| self.bars_1m.back().unwrap().close);
        if open_0 <= 0.0 || close_now <= 0.0 {
            return None;
        }
        Some((close_now / open_0 - 1.0) * BPS)
    }

    /// Blended 5m + 15m directional momentum (`bps`) plus current 1m bar shock guard.
    fn blended_trend_bps(&self) -> Option<(f64, f64)> {
        if self.bars_1m.len() < 5 {
            return None;
        }
        let close_now = self
            .building_bar
            .map(|b| b.close)
            .unwrap_or_else(|| self.bars_1m.back().unwrap().close);
        if close_now <= 0.0 {
            return None;
        }
        let idx5 = self.bars_1m.len().saturating_sub(5);
        let idx15 = self.bars_1m.len().saturating_sub(15);
        let open5 = self.bars_1m[idx5].open;
        let open15 = self.bars_1m[idx15].open;
        if open5 <= 0.0 || open15 <= 0.0 {
            return None;
        }
        let r5 = (close_now / open5 - 1.0) * BPS;
        let r15 = (close_now / open15 - 1.0) * BPS;
        let cur_1m = self
            .building_bar
            .map(|b| if b.open > 0.0 { (b.close / b.open - 1.0) * BPS } else { 0.0 })
            .unwrap_or(0.0);
        Some((0.55 * r5 + 0.45 * r15, cur_1m))
    }

    /// Causal rolling 10-bar mean 1-minute volatility range (`bps`) for volatility-normalized TP & trend gates.
    fn mean_1m_range_bps(&self) -> f64 {
        if self.bars_1m.is_empty() {
            return 6.0;
        }
        let start = self.bars_1m.len().saturating_sub(10);
        let mut sum = 0.0;
        let mut cnt = 0usize;
        for b in self.bars_1m.iter().skip(start) {
            if b.close > 0.0 {
                sum += (b.high - b.low).max(0.0) / b.close * BPS;
                cnt += 1;
            }
        }
        if cnt > 0 {
            (sum / cnt as f64).clamp(2.0, 45.0)
        } else {
            6.0
        }
    }

    /// Detect a prominent single-sided Support (for `Bid`) or Resistance (for `Ask`) pullback zone
    /// without falsely requiring a static wall on the opposite side during a directional trend!
    fn detect_one_sided_zone(&self, ts: u64, side: QuoteSide) -> Option<(i64, f64, i64)> {
        let first = self.first_event_ms?;
        if ts.saturating_sub(first) < self.cfg.warmup_ms {
            return None;
        }
        let (bt, _, at, _) = self.best_bbo_ticks()?;
        let tick = self.cfg.tick_size;
        let mid = 0.5 * (bt + at) as f64 * tick;
        let tick_bps = (tick / mid) * BPS;
        let min_init_bps = (2.2_f64).max(1.2 * tick_bps);
        let eff_scan_bps = self.cfg.max_zone_scan_bps.max(6.0 * tick_bps);
        let min_init_ticks = ceil_div(mid * min_init_bps / BPS, tick).max(1);
        let max_scan_ticks = ceil_div(mid * eff_scan_bps / BPS, tick).max(min_init_ticks + 3);
        let k_rad = ((mid * 1.2 / BPS) / tick).round().clamp(1.0, 3.0) as i64;
        let front_ticks = ((mid * 0.8 / BPS) / tick).round().clamp(1.0, 2.0) as i64;

        match side {
            QuoteSide::Bid => {
                let s_lo = (bt - max_scan_ticks).max(1);
                let s_hi = bt - min_init_ticks;
                if s_lo > s_hi {
                    return None;
                }
                let mut best_s: Option<(i64, f64)> = None;
                let mut sum_s = 0.0;
                let mut cnt_s = 0usize;
                for pt in s_lo..=s_hi {
                    let mut ks = 0.0;
                    let mut wsum = 0.0;
                    for d in -k_rad..=k_rad {
                        let w = 1.0 / (1.0 + d.abs() as f64);
                        ks += w * self.score_at(pt + d, ts, true);
                        wsum += w;
                    }
                    let val = ks / wsum;
                    sum_s += val;
                    cnt_s += 1;
                    if best_s.map(|(_, b)| val > b).unwrap_or(true) {
                        best_s = Some((pt, val));
                    }
                }
                let (s_tick, s_val) = best_s?;
                let mean_s = if cnt_s > 0 { sum_s / cnt_s as f64 } else { 0.0 };
                if mean_s <= 1.0 || s_val < self.cfg.min_prominence_ratio * mean_s {
                    return None;
                }
                let live_s_qty: f64 = self
                    .bids
                    .range((s_tick - k_rad)..=(s_tick + k_rad).min(bt))
                    .map(|(_, &q)| q)
                    .sum();
                if self.cfg.filter_toxic_and_spoof && live_s_qty <= QTY_EPS {
                    return None;
                }
                let q_tick = (s_tick + front_ticks).min(bt - 1);
                Some((s_tick, live_s_qty, q_tick))
            }
            QuoteSide::Ask => {
                let r_lo = at + min_init_ticks;
                let r_hi = at + max_scan_ticks;
                let mut best_r: Option<(i64, f64)> = None;
                let mut sum_r = 0.0;
                let mut cnt_r = 0usize;
                for pt in r_lo..=r_hi {
                    let mut kr = 0.0;
                    let mut wsum = 0.0;
                    for d in -k_rad..=k_rad {
                        let w = 1.0 / (1.0 + d.abs() as f64);
                        kr += w * self.score_at(pt + d, ts, false);
                        wsum += w;
                    }
                    let val = kr / wsum;
                    sum_r += val;
                    cnt_r += 1;
                    if best_r.map(|(_, b)| val > b).unwrap_or(true) {
                        best_r = Some((pt, val));
                    }
                }
                let (r_tick, r_val) = best_r?;
                let mean_r = if cnt_r > 0 { sum_r / cnt_r as f64 } else { 0.0 };
                if mean_r <= 1.0 || r_val < self.cfg.min_prominence_ratio * mean_r {
                    return None;
                }
                let live_r_qty: f64 = self
                    .asks
                    .range((r_tick - k_rad).max(at)..=(r_tick + k_rad))
                    .map(|(_, &q)| q)
                    .sum();
                if self.cfg.filter_toxic_and_spoof && live_r_qty <= QTY_EPS {
                    return None;
                }
                let q_tick = (r_tick - front_ticks).max(at + 1);
                Some((r_tick, live_r_qty, q_tick))
            }
        }
    }

    /// True when the last ~10 minutes exhibit oscillating range behavior rather than a one-way trend.
    fn is_oscillating_box_regime(&self) -> bool {
        if !self.cfg.filter_toxic_and_spoof
            || matches!(
                self.cfg.exit_mode,
                RangeExitMode::NaiveL1Bbo
                    | RangeExitMode::TrendAlignedOneSided
                    | RangeExitMode::FastBreakevenSingleVenue
                    | RangeExitMode::QueueImbalanceScratch
                    | RangeExitMode::CrossVenueLeadBreakeven
                    | RangeExitMode::CrossVenueAbsorbBreakeven
            )
        {
            return true;
        }
        if self.bars_1m.len() < 6 {
            return false;
        }
        let start_idx = self.bars_1m.len().saturating_sub(10);
        let open_0 = self.bars_1m[start_idx].open;
        let mut hi = f64::NEG_INFINITY;
        let mut lo = f64::INFINITY;
        let mut sum_ranges = 0.0;
        let mut prev_close: Option<f64> = None;
        for b in self.bars_1m.iter().skip(start_idx) {
            hi = hi.max(b.high);
            lo = lo.min(b.low);
            let tr = if let Some(pc) = prev_close {
                b.high.max(pc) - b.low.min(pc)
            } else {
                b.high - b.low
            };
            sum_ranges += tr.max(1e-12);
            prev_close = Some(b.close);
        }
        let close_now = if let Some(cur) = self.building_bar {
            hi = hi.max(cur.high);
            lo = lo.min(cur.low);
            let tr = if let Some(pc) = prev_close {
                cur.high.max(pc) - cur.low.min(pc)
            } else {
                cur.high - cur.low
            };
            sum_ranges += tr;
            cur.close
        } else {
            self.bars_1m.back().unwrap().close
        };
        if close_now <= 0.0 || sum_ranges <= 0.0 {
            return false;
        }
        let net_drift = (close_now - open_0).abs();
        let efficiency_ratio = net_drift / sum_ranges;
        let span_bps = (hi - lo) / close_now * BPS;
        // Oscillating box: low directional efficiency (<= 0.35) and bounded 10m volatility span
        efficiency_ratio <= 0.35 && (10.0..=55.0).contains(&span_bps)
    }

    /// Detect a fresh balanced `[Support, Resistance]` pair with `mid` in the interior (`>= 4.5 bps`
    /// inside both boundaries) to arm a new sticky entry quote.
    fn detect_fresh_interior_box(&self, ts: u64) -> Option<(i64, f64, i64, f64, i64, i64)> {
        let first = self.first_event_ms?;
        if ts.saturating_sub(first) < self.cfg.warmup_ms {
            return None;
        }
        if !self.is_oscillating_box_regime() {
            return None;
        }
        let (bt, _, at, _) = self.best_bbo_ticks()?;
        let tick = self.cfg.tick_size;
        let mid = 0.5 * (bt + at) as f64 * tick;
        let tick_bps = (tick / mid) * BPS;
        let min_init_bps = if matches!(
            self.cfg.exit_mode,
            RangeExitMode::FastBreakevenSingleVenue | RangeExitMode::CrossVenueAbsorbBreakeven
        ) {
            2.0_f64.max(1.2 * tick_bps)
        } else if self.cfg.filter_toxic_and_spoof {
            4.5_f64.max(1.5 * tick_bps)
        } else {
            2.5_f64.max(1.2 * tick_bps)
        };
        let eff_scan_bps = self.cfg.max_zone_scan_bps.max(6.0 * tick_bps);
        let min_init_ticks = ceil_div(mid * min_init_bps / BPS, tick).max(1);
        let max_scan_ticks = ceil_div(mid * eff_scan_bps / BPS, tick).max(min_init_ticks + 3);
        let k_rad = ((mid * 1.2 / BPS) / tick).round().clamp(1.0, 3.0) as i64;
        let front_ticks = ((mid * 1.0 / BPS) / tick).round().clamp(1.0, 2.0) as i64;

        // Exclude `[bt - min_init_ticks + 1 ..= bt]` so we NEVER mistake current L1 trades for a support wall!
        let s_lo = (bt - max_scan_ticks).max(1);
        let s_hi = bt - min_init_ticks;
        if s_lo > s_hi {
            return None;
        }
        let mut best_s: Option<(i64, f64)> = None;
        let mut sum_s = 0.0;
        let mut cnt_s = 0usize;
        for pt in s_lo..=s_hi {
            let mut ks = 0.0;
            let mut wsum = 0.0;
            for d in -k_rad..=k_rad {
                let w = 1.0 / (1.0 + d.abs() as f64);
                ks += w * self.score_at(pt + d, ts, true);
                wsum += w;
            }
            let val = ks / wsum;
            sum_s += val;
            cnt_s += 1;
            if best_s.map(|(_, b)| val > b).unwrap_or(true) {
                best_s = Some((pt, val));
            }
        }

        let r_lo = at + min_init_ticks;
        let r_hi = at + max_scan_ticks;
        let mut best_r: Option<(i64, f64)> = None;
        let mut sum_r = 0.0;
        let mut cnt_r = 0usize;
        for pt in r_lo..=r_hi {
            let mut kr = 0.0;
            let mut wsum = 0.0;
            for d in -k_rad..=k_rad {
                let w = 1.0 / (1.0 + d.abs() as f64);
                kr += w * self.score_at(pt + d, ts, false);
                wsum += w;
            }
            let val = kr / wsum;
            sum_r += val;
            cnt_r += 1;
            if best_r.map(|(_, b)| val > b).unwrap_or(true) {
                best_r = Some((pt, val));
            }
        }

        let (s_tick, s_val) = best_s?;
        let (r_tick, r_val) = best_r?;
        let mean_s = if cnt_s > 0 { sum_s / cnt_s as f64 } else { 0.0 };
        let mean_r = if cnt_r > 0 { sum_r / cnt_r as f64 } else { 0.0 };
        if mean_s <= 1.0 || mean_r <= 1.0 {
            return None;
        }
        if s_val < self.cfg.min_prominence_ratio * mean_s
            || r_val < self.cfg.min_prominence_ratio * mean_r
        {
            return None;
        }

        let live_s_qty: f64 = self
            .bids
            .range((s_tick - k_rad)..=(s_tick + k_rad).min(bt))
            .map(|(_, &q)| q)
            .sum();
        let live_r_qty: f64 = self
            .asks
            .range((r_tick - k_rad).max(at)..=(r_tick + k_rad))
            .map(|(_, &q)| q)
            .sum();
        if self.cfg.filter_toxic_and_spoof && (live_s_qty <= QTY_EPS || live_r_qty <= QTY_EPS) {
            return None;
        }

        let bid_q_tick = (s_tick + front_ticks).min(bt - 1);
        let ask_q_tick = (r_tick - front_ticks).max(at + 1);
        if ask_q_tick <= bid_q_tick {
            return None;
        }
        let width_bps = ((ask_q_tick - bid_q_tick) as f64 * tick) / mid * BPS;
        let eff_max_width = self.cfg.max_range_width_bps.max(5.5 * tick_bps);
        if width_bps < self.cfg.min_range_width_bps || width_bps > eff_max_width {
            return None;
        }
        Some((s_tick, live_s_qty, r_tick, live_r_qty, bid_q_tick, ask_q_tick))
    }

    #[inline]
    fn toxicity_metrics(&mut self, ts: u64) -> (f64, f64, f64) {
        self.decay_flow_emas(ts);
        let tot_tox = self.toxic_buy_ema + self.toxic_sell_ema;
        let denom = tot_tox + self.clean_flow_ema + 50.0;
        let tox_ratio = tot_tox / denom;
        let buy_tox_share = self.toxic_buy_ema / denom;
        let sell_tox_share = self.toxic_sell_ema / denom;
        (tox_ratio, buy_tox_share, sell_tox_share)
    }

    fn advance_clock(&mut self, ts_ms: u64) -> u64 {
        let ts = ts_ms.max(self.now_ms);
        if self.first_event_ms.is_none() {
            self.first_event_ms = Some(ts);
        }
        self.now_ms = ts;

        for idx in 0..2 {
            if self.sides[idx].pending_cancel.is_some_and(|c| c.eff_ms <= ts) {
                let c = self.sides[idx].pending_cancel.take().unwrap();
                if self.sides[idx].live.map(|o| o.id) == Some(c.order_id) {
                    self.sides[idx].live = None;
                    self.sticky_anchors[idx] = None;
                    if c.kind == CancelKind::ToxicOrCollapse {
                        self.toxic_cancel_saves += 1;
                    }
                }
            }
            if self.sides[idx].pending_place.is_some_and(|p| p.eff_ms <= ts) {
                let pp = self.sides[idx].pending_place.take().unwrap();
                if !self.kill && self.sides[idx].live.is_none() {
                    if let Some((bt, bq, at, aq)) = self.best_bbo_ticks() {
                        let valid_post_only = if idx == 0 {
                            pp.price_ticks < at
                        } else {
                            pp.price_ticks > bt
                        };
                        if valid_post_only {
                            let q_ahead = if idx == 0 {
                                if pp.price_ticks > bt {
                                    0.0
                                } else {
                                    self.bids.get(&pp.price_ticks).copied().unwrap_or(bq)
                                }
                            } else if pp.price_ticks < at {
                                0.0
                            } else {
                                self.asks.get(&pp.price_ticks).copied().unwrap_or(aq)
                            };
                            let id = self.next_order_id;
                            self.next_order_id += 1;
                            self.quotes_placed += 1;
                            self.sides[idx].live = Some(RestingOrder {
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
            let mut i = 0;
            while i < self.pending_markouts.len() {
                if self.pending_markouts[i].due_ms <= ts {
                    let pm = self.pending_markouts.swap_remove(i);
                    let mo = match pm.side {
                        QuoteSide::Bid => (mid - pm.fill_price) / pm.fill_price * BPS,
                        QuoteSide::Ask => (pm.fill_price - mid) / pm.fill_price * BPS,
                    };
                    self.markout_sums[pm.horizon_idx] += mo;
                    self.markout_counts[pm.horizon_idx] += 1;
                } else {
                    i += 1;
                }
            }
        }

        ts
    }

    fn apply_trade_fill(&mut self, ts: u64, pt: i64, qty: f64, is_buyer_maker: bool) {
        let idx = if is_buyer_maker { 0 } else { 1 };
        let Some(mut o) = self.sides[idx].live else {
            return;
        };
        let through = if is_buyer_maker {
            pt < o.price_ticks
        } else {
            pt > o.price_ticks
        };
        let fill_qty = if through {
            o.qty_remaining
        } else if pt == o.price_ticks {
            let consumed = o.queue_ahead.min(qty);
            o.queue_ahead -= consumed;
            let excess = (qty - consumed).max(0.0);
            self.sides[idx].live = Some(o);
            o.qty_remaining.min(excess)
        } else {
            0.0
        };
        if fill_qty > QTY_EPS {
            self.execute_maker_fill(idx, fill_qty, ts);
        }
    }

    fn fill_crossed_orders(&mut self, ts: u64, bt: i64, at: i64) {
        if let Some(o) = self.sides[0].live {
            if at <= o.price_ticks {
                self.execute_maker_fill(0, o.qty_remaining, ts);
            }
        }
        if let Some(o) = self.sides[1].live {
            if bt >= o.price_ticks {
                self.execute_maker_fill(1, o.qty_remaining, ts);
            }
        }
    }

    fn execute_maker_fill(&mut self, idx: usize, qty: f64, ts: u64) {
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
        let price_ticks = o.price_ticks;
        if o.qty_remaining <= QTY_EPS {
            self.sides[idx].live = None;
        } else {
            self.sides[idx].live = Some(o);
        }
        let price = price_ticks as f64 * self.cfg.tick_size;
        let side = if idx == 0 { QuoteSide::Bid } else { QuoteSide::Ask };
        self.maker_fills += 1;
        self.apply_fill_accounting(side, price, qty, self.cfg.maker_fee_bps, ts, true);
    }

    fn execute_taker_breakout_flatten(&mut self, ts: u64) {
        if self.pos_qty.abs() <= QTY_EPS {
            return;
        }
        let Some((bt, _, at, _)) = self.best_bbo_ticks() else {
            return;
        };
        let qty = self.pos_qty.abs();
        let (side, exec_tick) = if self.pos_qty > 0.0 {
            // Sell across BestBid (plus 1 tick conservative impact cushion if thin)
            (QuoteSide::Ask, bt)
        } else {
            // Buy across BestAsk
            (QuoteSide::Bid, at)
        };
        // Cancel any resting reduceOnly order on that side
        for idx in 0..2 {
            self.sides[idx].live = None;
            self.sides[idx].pending_place = None;
            self.sides[idx].pending_cancel = None;
        }
        let price = exec_tick as f64 * self.cfg.tick_size;
        self.taker_stop_fills += 1;
        self.episode_had_breakout = true;
        self.apply_fill_accounting(side, price, qty, self.cfg.taker_fee_bps, ts, false);
    }

    fn apply_fill_accounting(
        &mut self,
        side: QuoteSide,
        price: f64,
        qty: f64,
        fee_bps: f64,
        ts: u64,
        record_markout: bool,
    ) {
        let notional = price * qty;
        let fee = notional * fee_bps / BPS;
        let signed = match side {
            QuoteSide::Bid => qty,
            QuoteSide::Ask => -qty,
        };
        let prev_pos = self.pos_qty;
        let mut realized_delta = 0.0;

        if prev_pos.abs() <= QTY_EPS || prev_pos.signum() == signed.signum() {
            if prev_pos.abs() <= QTY_EPS {
                self.pos_opened_ms = Some(ts);
                self.episode_realized_net = 0.0;
                self.episode_had_breakout = false;
                let filled_idx = match side {
                    QuoteSide::Bid => 0,
                    QuoteSide::Ask => 1,
                };
                if let Some(anc) = self.sticky_anchors[filled_idx] {
                    if filled_idx == 0 {
                        self.active_entry_support_tick = Some(anc.zone_peak_tick);
                        self.active_entry_resist_tick = Some(anc.opposite_peak_tick);
                    } else {
                        self.active_entry_resist_tick = Some(anc.zone_peak_tick);
                        self.active_entry_support_tick = Some(anc.opposite_peak_tick);
                    }
                }
                self.sticky_anchors = [None, None];
            }
            let new_pos = prev_pos + signed;
            self.avg_cost = (prev_pos.abs() * self.avg_cost + qty * price) / new_pos.abs();
            self.pos_qty = new_pos;
            self.episode_realized_net -= fee;
        } else {
            let closing = qty.min(prev_pos.abs());
            realized_delta = if prev_pos > 0.0 {
                (price - self.avg_cost) * closing
            } else {
                (self.avg_cost - price) * closing
            };
            self.episode_realized_net += realized_delta - fee;
            let new_pos = prev_pos + signed;
            if new_pos.abs() <= QTY_EPS {
                self.pos_qty = 0.0;
                self.avg_cost = 0.0;
                self.pos_opened_ms = None;
                self.active_entry_support_tick = None;
                self.active_entry_resist_tick = None;
                self.closed_round_trips += 1;
                if self.episode_realized_net > 0.0 {
                    self.winning_round_trips += 1;
                }
                if self.episode_had_breakout {
                    self.breakout_exits += 1;
                }
            } else if new_pos.signum() != prev_pos.signum() {
                self.pos_qty = new_pos;
                self.avg_cost = price;
                self.pos_opened_ms = Some(ts);
                self.episode_realized_net = 0.0;
                self.episode_had_breakout = false;
            } else {
                self.pos_qty = new_pos;
            }
        }

        self.realized_pnl_usd += realized_delta;
        self.fees_paid_usd += fee;
        self.total_volume_usd += notional;
        self.last_fill_price = price;

        if record_markout {
            for (h, &horizon) in MARKOUT_HORIZONS_MS.iter().enumerate() {
                self.pending_markouts.push(PendingMarkout {
                    side,
                    fill_price: price,
                    horizon_idx: h,
                    due_ms: ts.saturating_add(horizon),
                });
            }
        }
    }

    fn after_event(&mut self, ts: u64) {
        let net = self.net_pnl_usd();
        self.peak_net_usd = self.peak_net_usd.max(net);
        self.max_drawdown_usd = self.max_drawdown_usd.max(self.peak_net_usd - net);
        if !self.kill && (net <= -self.cfg.daily_kill_loss_usd || self.max_drawdown_usd >= self.cfg.daily_kill_loss_usd) {
            self.kill = true;
            if self.pos_qty.abs() > QTY_EPS {
                self.execute_taker_breakout_flatten(ts);
            }
            for idx in 0..2 {
                self.sides[idx].pending_place = None;
                if let Some(o) = self.sides[idx].live {
                    if self.sides[idx].pending_cancel.is_none() {
                        self.sides[idx].pending_cancel = Some(PendingCancel {
                            eff_ms: ts.saturating_add(self.cfg.simulated_order_latency_ms),
                            order_id: o.id,
                            kind: CancelKind::KillSwitch,
                        });
                        self.cancels_sent += 1;
                    }
                }
            }
            return;
        }

        // Check hard breakout stop on open inventory first (tick-aware so wide-tick pairs never stop on 1 tick)
        if self.pos_qty.abs() > QTY_EPS && self.avg_cost > 0.0 {
            if let Some(mid) = self.mid_price() {
                let tick_bps = (self.cfg.tick_size / mid) * BPS;
                let eff_hard_stop = self.cfg.hard_taker_stop_bps.max(4.5 * tick_bps);
                let upnl_bps = self.pos_qty.signum() * (mid / self.avg_cost - 1.0) * BPS;
                if upnl_bps <= -eff_hard_stop {
                    self.execute_taker_breakout_flatten(ts);
                    return;
                }
            }
        }

        self.refresh_quotes(ts);
    }

    fn compute_desired_order(&mut self, side: QuoteSide, ts: u64, has_live: bool) -> (Option<(i64, f64, bool)>, bool) {
        let Some((bt, _, at, _)) = self.best_bbo_ticks() else {
            return (None, false);
        };
        let tick = self.cfg.tick_size;
        let mid = 0.5 * (bt + at) as f64 * tick;
        let tick_bps = (tick / mid) * BPS;

        let is_reducing = match side {
            QuoteSide::Bid => self.pos_qty < -QTY_EPS,
            QuoteSide::Ask => self.pos_qty > QTY_EPS,
        };

        let (tox_ratio, buy_tox, sell_tox) = self.toxicity_metrics(ts);

        if is_reducing {
            let age_ms = self.pos_opened_ms.map(|t0| ts.saturating_sub(t0)).unwrap_or(0);
            let qty = floor_div(self.pos_qty.abs(), self.cfg.lot_size) as f64 * self.cfg.lot_size;
            if qty < self.cfg.min_order_qty {
                return (None, false);
            }
            let eff_soft_stop = self.cfg.soft_breakout_beyond_zone_bps.max(2.5 * tick_bps);
            let upnl_bps = self.pos_qty.signum() * (mid / self.avg_cost - 1.0) * BPS;

            // Two-Stage Micro-Edge + Instant Fee-Breakeven Scratch ("先吃薄利回弹，超时一打平立刻出去"):
            if self.cfg.instant_breakeven_exit {
                let fee_rt_bps = 2.0 * self.cfg.maker_fee_bps;
                let vol_1m = self.mean_1m_range_bps();
                let eff_tp_bps = self
                    .cfg
                    .min_tp_gross_bps
                    .max(fee_rt_bps + (0.38 * vol_1m).min(6.5));
                let eff_soft_stop_dyn = eff_soft_stop.max(1.8 * vol_1m);
                let soft_stop_hit = age_ms >= 8_000 && upnl_bps <= -eff_soft_stop_dyn;
                let lead_hard_rev = self.cfg.exit_mode == RangeExitMode::LeadImpulseJoinBreakeven
                    && age_ms >= 2_500
                    && if self.pos_qty > 0.0 {
                        self.cfg.lead_beta * self.lead_ret_1500ms_bps() <= -8.0
                    } else {
                        self.cfg.lead_beta * self.lead_ret_1500ms_bps() >= 8.0
                    };
                if soft_stop_hit {
                    self.episode_had_breakout = true;
                }

                let target_tick = if soft_stop_hit || age_ms >= self.cfg.max_hold_ms || lead_hard_rev {
                    match side {
                        QuoteSide::Ask => at.max(bt + 1),
                        QuoteSide::Bid => bt.min(at - 1),
                    }
                } else {
                    match side {
                        QuoteSide::Ask => {
                            let be_tick = if self.cfg.maker_fee_bps <= 1e-9 {
                                ceil_div(self.avg_cost, tick)
                            } else {
                                ceil_div(self.avg_cost * (1.0 + fee_rt_bps / BPS), tick)
                            };
                            let min_win_tick = if self.cfg.maker_fee_bps <= 1e-9 {
                                be_tick + 1
                            } else {
                                be_tick
                            };
                            let tp_tick = ceil_div(self.avg_cost * (1.0 + eff_tp_bps / BPS), tick)
                                .max(min_win_tick);
                            if age_ms < self.cfg.phase1_hold_ms {
                                tp_tick.max(bt + 1)
                            } else {
                                be_tick.max(bt + 1)
                            }
                        }
                        QuoteSide::Bid => {
                            let be_tick = if self.cfg.maker_fee_bps <= 1e-9 {
                                floor_div(self.avg_cost, tick)
                            } else {
                                floor_div(self.avg_cost * (1.0 - fee_rt_bps / BPS), tick)
                            };
                            let max_win_tick = if self.cfg.maker_fee_bps <= 1e-9 {
                                be_tick - 1
                            } else {
                                be_tick
                            };
                            let tp_tick = floor_div(self.avg_cost * (1.0 - eff_tp_bps / BPS), tick)
                                .min(max_win_tick);
                            if age_ms < self.cfg.phase1_hold_ms {
                                tp_tick.min(at - 1)
                            } else {
                                be_tick.min(at - 1)
                            }
                        }
                    }
                };
                return (Some((target_tick, qty, true)), false);
            }

            // Legacy Fast Breakeven / Scratch modes:
            if matches!(
                self.cfg.exit_mode,
                RangeExitMode::FastBreakevenSingleVenue
                    | RangeExitMode::QueueImbalanceScratch
                    | RangeExitMode::CrossVenueLeadBreakeven
                    | RangeExitMode::CrossVenueAbsorbBreakeven
                    | RangeExitMode::LeadImpulseJoinBreakeven
            ) {
                let impulse_reversed = self.cfg.exit_mode == RangeExitMode::LeadImpulseJoinBreakeven
                    && age_ms >= 1_000
                    && if self.pos_qty > 0.0 {
                        self.lead_ret_1500ms_bps() <= -2.5
                    } else {
                        self.lead_ret_1500ms_bps() >= 2.5
                    };
                let lead_turned_against = impulse_reversed
                    || (matches!(
                        self.cfg.exit_mode,
                        RangeExitMode::CrossVenueLeadBreakeven | RangeExitMode::CrossVenueAbsorbBreakeven
                    ) && age_ms >= 1_500
                        && self.lead_fair_bybit_mid().is_some_and(|fair| {
                            if self.pos_qty > 0.0 {
                                fair < self.avg_cost * (1.0 - 0.5 / BPS)
                            } else {
                                fair > self.avg_cost * (1.0 + 0.5 / BPS)
                            }
                        }));
                let queue_turned_against = self.cfg.exit_mode == RangeExitMode::QueueImbalanceScratch
                    && age_ms >= 2_000
                    && if self.pos_qty > 0.0 {
                        self.top3_bid_share() < 0.35
                    } else {
                        self.top3_bid_share() > 0.65
                    };

                if upnl_bps <= -eff_soft_stop {
                    self.episode_had_breakout = true;
                }

                let target_tick = if upnl_bps <= -eff_soft_stop
                    || age_ms >= self.cfg.max_hold_ms
                    || lead_turned_against
                    || queue_turned_against
                {
                    // Immediate passive BBO scratch/flatten
                    match side {
                        QuoteSide::Ask => at.max(bt + 1),
                        QuoteSide::Bid => bt.min(at - 1),
                    }
                } else if age_ms >= self.cfg.phase1_hold_ms {
                    // Phase-2 exact fee-breakeven scratch (0-tick at 0 fee, +4.0 bps at 2 bps fee)
                    let fee_be_bps = 2.0 * self.cfg.maker_fee_bps;
                    match side {
                        QuoteSide::Ask => ceil_div(self.avg_cost * (1.0 + fee_be_bps / BPS), tick).max(bt + 1),
                        QuoteSide::Bid => floor_div(self.avg_cost * (1.0 - fee_be_bps / BPS), tick).min(at - 1),
                    }
                } else {
                    // Phase-1 immediate breakeven + micro-edge (+1 tick at 0 fee, or 2*fee + 0.6 bps)
                    let tp_bps = 2.0 * self.cfg.maker_fee_bps + 0.6;
                    match side {
                        QuoteSide::Ask => ceil_div(self.avg_cost * (1.0 + tp_bps / BPS), tick)
                            .max(ceil_div(self.avg_cost, tick) + 1)
                            .max(bt + 1),
                        QuoteSide::Bid => floor_div(self.avg_cost * (1.0 - tp_bps / BPS), tick)
                            .min(floor_div(self.avg_cost, tick) - 1)
                            .min(at - 1),
                    }
                };
                return (Some((target_tick, qty, true)), false);
            }

            // Soft structural breakout check AFTER a 5s wick-absorption grace window!
            let soft_breakout = age_ms >= 5_000
                && if self.pos_qty > 0.0 {
                    let anchor_s = self
                        .active_entry_support_tick
                        .map(|t| t as f64 * tick)
                        .unwrap_or(self.avg_cost);
                    let breach_bps = (anchor_s - mid) / anchor_s * BPS;
                    breach_bps >= self.cfg.soft_breakout_beyond_zone_bps
                } else {
                    let anchor_r = self
                        .active_entry_resist_tick
                        .map(|t| t as f64 * tick)
                        .unwrap_or(self.avg_cost);
                    let breach_bps = (mid - anchor_r) / anchor_r * BPS;
                    breach_bps >= self.cfg.soft_breakout_beyond_zone_bps
                };

            if soft_breakout {
                self.episode_had_breakout = true;
            }

            let target_tick = if soft_breakout || age_ms >= self.cfg.max_hold_ms {
                // Urgent passive flatten at BBO
                match side {
                    QuoteSide::Ask => at.max(bt + 1),
                    QuoteSide::Bid => bt.min(at - 1),
                }
            } else if age_ms >= self.cfg.phase1_hold_ms {
                // Phase-2 exact fee-breakeven scratch (`2 * maker_fee_bps`, i.e. 0.0 bps at 0 fee!)
                let scratch_bps = 2.0 * self.cfg.maker_fee_bps;
                match side {
                    QuoteSide::Ask => ceil_div(self.avg_cost * (1.0 + scratch_bps / BPS), tick).max(bt + 1),
                    QuoteSide::Bid => floor_div(self.avg_cost * (1.0 - scratch_bps / BPS), tick).min(at - 1),
                }
            } else {
                // Phase-1 structural take-profit
                match self.cfg.exit_mode {
                    RangeExitMode::NaiveL1Bbo | RangeExitMode::TrendAlignedOneSided => {
                        let tp_bps = self.cfg.min_tp_gross_bps;
                        match side {
                            QuoteSide::Ask => ceil_div(self.avg_cost * (1.0 + tp_bps / BPS), tick).max(bt + 1),
                            QuoteSide::Bid => floor_div(self.avg_cost * (1.0 - tp_bps / BPS), tick).min(at - 1),
                        }
                    }
                    RangeExitMode::HalfRange => {
                        let min_tp = self.cfg.min_tp_gross_bps;
                        match side {
                            QuoteSide::Ask => {
                                let floor_t = ceil_div(self.avg_cost * (1.0 + min_tp / BPS), tick);
                                let box_t = match (self.active_entry_support_tick, self.active_entry_resist_tick) {
                                    (Some(s), Some(r)) if r > s => s + ((0.65 * (r - s) as f64).round() as i64),
                                    _ => floor_t,
                                };
                                box_t.max(floor_t).max(bt + 1)
                            }
                            QuoteSide::Bid => {
                                let ceil_t = floor_div(self.avg_cost * (1.0 - min_tp / BPS), tick);
                                let box_t = match (self.active_entry_support_tick, self.active_entry_resist_tick) {
                                    (Some(s), Some(r)) if r > s => r - ((0.65 * (r - s) as f64).round() as i64),
                                    _ => ceil_t,
                                };
                                box_t.min(ceil_t).min(at - 1)
                            }
                        }
                    }
                    RangeExitMode::FullRange => {
                        let min_tp = self.cfg.min_tp_gross_bps;
                        match side {
                            QuoteSide::Ask => {
                                let floor_t = ceil_div(self.avg_cost * (1.0 + min_tp / BPS), tick);
                                let full_t = self
                                    .active_entry_resist_tick
                                    .map(|r| r - 1)
                                    .unwrap_or(floor_t);
                                full_t.max(floor_t).max(bt + 1)
                            }
                            QuoteSide::Bid => {
                                let ceil_t = floor_div(self.avg_cost * (1.0 - min_tp / BPS), tick);
                                let full_t = self
                                    .active_entry_support_tick
                                    .map(|s| s + 1)
                                    .unwrap_or(ceil_t);
                                full_t.min(ceil_t).min(at - 1)
                            }
                        }
                    }
                    _ => match side {
                        QuoteSide::Ask => at.max(bt + 1),
                        QuoteSide::Bid => bt.min(at - 1),
                    },
                }
            };

            return (Some((target_tick, qty, true)), false);
        }

        // Inventory-increasing entry side: do NOT add to an existing open position on the same side
        // or open opposite leg when single-clip cap is reached
        let inv = self.inventory_usd();
        let cap_rem = match side {
            QuoteSide::Bid => self.cfg.max_position_usd - inv,
            QuoteSide::Ask => self.cfg.max_position_usd + inv,
        };
        if cap_rem < self.cfg.min_notional_usd || self.pos_qty.abs() > QTY_EPS {
            return (None, false);
        }

        let side_idx = match side {
            QuoteSide::Bid => 0,
            QuoteSide::Ask => 1,
        };

        if !Self::in_allowed_session(ts, self.cfg.rth_utc_only) {
            self.sticky_anchors[side_idx] = None;
            return (None, false);
        }

        // In TrendAlignedOneSided mode, ONLY quote the pullback side aligned with intraday momentum!
        if self.cfg.exit_mode == RangeExitMode::TrendAlignedOneSided {
            if self.cfg.one_sided_trend_min_bps > 0.0 {
                let Some((t_blend, cur_1m)) = self.blended_trend_bps() else {
                    self.sticky_anchors[side_idx] = None;
                    return (None, false);
                };
                let vol_1m = self.mean_1m_range_bps();
                let eff_base = self.cfg.one_sided_trend_min_bps.max(1.35 * vol_1m);
                let anti_knife = (18.0_f64).max(1.8 * vol_1m);
                let min_tr = if has_live { 0.45 * eff_base } else { eff_base };
                let aligned = match side {
                    QuoteSide::Bid => t_blend >= min_tr && cur_1m > -anti_knife,
                    QuoteSide::Ask => t_blend <= -min_tr && cur_1m < anti_knife,
                };
                if !aligned {
                    self.sticky_anchors[side_idx] = None;
                    return (None, false);
                }
            } else {
                let Some(t15) = self.trend_15m_bps() else {
                    self.sticky_anchors[side_idx] = None;
                    return (None, false);
                };
                let min_tr = if has_live { 5.0 } else { 10.0 };
                let aligned = match side {
                    QuoteSide::Bid => t15 >= min_tr,
                    QuoteSide::Ask => t15 <= -min_tr,
                };
                if !aligned {
                    self.sticky_anchors[side_idx] = None;
                    return (None, false);
                }
            }
        }

        // Toxicity Cancel-First Veto!
        if self.cfg.filter_toxic_and_spoof {
            let max_tox = if has_live {
                self.cfg.max_toxicity_ratio + 0.08
            } else {
                self.cfg.max_toxicity_ratio
            };
            let side_tox_hit = match side {
                QuoteSide::Bid => sell_tox >= 0.30,
                QuoteSide::Ask => buy_tox >= 0.30,
            };
            if tox_ratio > max_tox || side_tox_hit {
                self.sticky_anchors[side_idx] = None;
                return (None, true);
            }
        }

        let quote_tick = if self.cfg.exit_mode == RangeExitMode::NaiveL1Bbo {
            match side {
                QuoteSide::Bid => bt,
                QuoteSide::Ask => at,
            }
        } else if self.cfg.exit_mode == RangeExitMode::QueueImbalanceScratch {
            let b_share = self.top3_bid_share();
            let ok = match side {
                QuoteSide::Bid => {
                    if has_live {
                        b_share >= 0.42
                    } else {
                        b_share >= 0.66
                    }
                }
                QuoteSide::Ask => {
                    if has_live {
                        b_share <= 0.58
                    } else {
                        b_share <= 0.34
                    }
                }
            };
            if !ok {
                return (None, has_live);
            }
            match side {
                QuoteSide::Bid => bt,
                QuoteSide::Ask => at,
            }
        } else if self.cfg.exit_mode == RangeExitMode::CrossVenueLeadBreakeven {
            let Some(fair) = self.lead_fair_bybit_mid() else {
                return (None, false);
            };
            let ret500 = self.lead_ret_500ms_bps();
            if (side == QuoteSide::Bid && ret500 <= -4.5)
                || (side == QuoteSide::Ask && ret500 >= 4.5)
            {
                return (None, true);
            }
            let cand_tick = if has_live {
                self.sides[side_idx]
                    .live
                    .map(|o| o.price_ticks)
                    .or_else(|| self.sides[side_idx].pending_place.map(|p| p.price_ticks))
                    .unwrap_or(match side {
                        QuoteSide::Bid => bt,
                        QuoteSide::Ask => at,
                    })
            } else {
                match side {
                    QuoteSide::Bid => bt,
                    QuoteSide::Ask => at,
                }
            };
            let cand_px = cand_tick as f64 * tick;
            let gross_edge_bps = match side {
                QuoteSide::Bid => (fair - cand_px) / cand_px * BPS,
                QuoteSide::Ask => (cand_px - fair) / cand_px * BPS,
            };
            let req_bps = if has_live {
                2.0 * self.cfg.maker_fee_bps + (self.cfg.min_lead_edge_over_fees_bps * 0.35 - 0.6)
            } else {
                2.0 * self.cfg.maker_fee_bps + self.cfg.min_lead_edge_over_fees_bps
            };
            if gross_edge_bps < req_bps {
                return (None, has_live);
            }
            cand_tick
        } else if self.cfg.exit_mode == RangeExitMode::LeadImpulseJoinBreakeven {
            if self.lead_ticks_seen < 15 {
                return (None, false);
            }
            // Hold resting order up to 5.0s TTL unless lead actively reverses against us!
            if let Some(live) = self.sides[side_idx].live {
                if ts.saturating_sub(live.live_since_ms) > 5_000 {
                    return (None, false);
                }
            }
            let lead_1500 = self.lead_ret_1500ms_bps();
            let own_1500 = self.own_ret_1500ms_bps();
            let lag_impulse = self.cfg.lead_beta * lead_1500 - own_1500;
            let scaled_500 = self.cfg.lead_beta * self.lead_ret_500ms_bps();
            let scaled_10s = self.cfg.lead_beta * self.lead_ret_10s_bps();
            let trig = self.cfg.min_lead_edge_over_fees_bps;
            let same_asset_fair = (self.cfg.lead_beta - 1.0).abs() <= 0.15;
            let fair_ok = if same_asset_fair {
                self.lead_fair_bybit_mid().is_some_and(|fair| match side {
                    QuoteSide::Bid => {
                        let px = bt as f64 * tick;
                        let edge = (fair - px) / px * BPS;
                        if has_live { edge >= 0.4 } else { edge >= 2.0 }
                    }
                    QuoteSide::Ask => {
                        let px = at as f64 * tick;
                        let edge = (px - fair) / px * BPS;
                        if has_live { edge >= 0.4 } else { edge >= 2.0 }
                    }
                })
            } else {
                true
            };
            let ok = fair_ok
                && match side {
                    QuoteSide::Bid => {
                        if has_live {
                            scaled_500 > -2.5 && scaled_10s >= 0.5
                        } else {
                            lag_impulse >= trig && scaled_500 >= 1.2 && scaled_10s >= 2.0
                        }
                    }
                    QuoteSide::Ask => {
                        if has_live {
                            scaled_500 < 2.5 && scaled_10s <= -0.5
                        } else {
                            lag_impulse <= -trig && scaled_500 <= -1.2 && scaled_10s <= -2.0
                        }
                    }
                };
            if !ok {
                return (None, has_live);
            }
            match side {
                QuoteSide::Bid => bt,
                QuoteSide::Ask => at,
            }
        } else if has_live {
            // Sticky Resting Quote: hold queue priority as price gently walks toward our support/resistance!
            let Some(anc) = self.sticky_anchors[side_idx] else {
                return (None, false);
            };
            // Cancel if aged > 90s unfilled or drifted > 24 bps away
            if ts.saturating_sub(anc.armed_at_ms) > 90_000 {
                self.sticky_anchors[side_idx] = None;
                return (None, false);
            }
            let dist_bps = match side {
                QuoteSide::Bid => ((bt - anc.quote_tick).max(0) as f64 * tick) / mid * BPS,
                QuoteSide::Ask => ((anc.quote_tick - at).max(0) as f64 * tick) / mid * BPS,
            };
            let eff_max_drift = (24.0_f64).max(5.0 * tick_bps);
            if dist_bps > eff_max_drift {
                self.sticky_anchors[side_idx] = None;
                return (None, false);
            }
            // Cancel if the backing liquidity wall collapsed (< 25% of initial depth) while still outside BBO
            if self.cfg.filter_toxic_and_spoof {
                let k_rad = ((mid * 1.2 / BPS) / tick).round().clamp(1.0, 3.0) as i64;
                let live_wall: f64 = match side {
                    QuoteSide::Bid if anc.zone_peak_tick < bt => self
                        .bids
                        .range((anc.zone_peak_tick - k_rad)..=(anc.zone_peak_tick + k_rad).min(bt))
                        .map(|(_, &q)| q)
                        .sum(),
                    QuoteSide::Ask if anc.zone_peak_tick > at => self
                        .asks
                        .range((anc.zone_peak_tick - k_rad).max(at)..=(anc.zone_peak_tick + k_rad))
                        .map(|(_, &q)| q)
                        .sum(),
                    _ => anc.initial_wall_qty,
                };
                if live_wall < 0.25 * anc.initial_wall_qty {
                    self.sticky_anchors[side_idx] = None;
                    return (None, true);
                }
            }
            anc.quote_tick
        } else if self.cfg.one_sided_trend_min_bps > 0.0 {
            let Some((peak, w_qty, qt)) = self.detect_one_sided_zone(ts, side) else {
                return (None, false);
            };
            let dist_bps = match side {
                QuoteSide::Bid => ((bt - qt).max(0) as f64 * tick) / mid * BPS,
                QuoteSide::Ask => ((qt - at).max(0) as f64 * tick) / mid * BPS,
            };
            let eff_max_rest = self.cfg.max_resting_dist_bps.max(3.5 * tick_bps);
            if dist_bps > eff_max_rest {
                return (None, false);
            }
            self.sticky_anchors[side_idx] = Some(StickySideAnchor {
                zone_peak_tick: peak,
                quote_tick: qt,
                opposite_peak_tick: peak,
                initial_wall_qty: w_qty,
                armed_at_ms: ts,
            });
            qt
        } else {
            let Some((s_tick, s_qty, r_tick, r_qty, b_q, a_q)) = self.detect_fresh_interior_box(ts) else {
                return (None, false);
            };
            let (qt, peak, opp_peak, w_qty) = match side {
                QuoteSide::Bid => (b_q, s_tick, r_tick, s_qty),
                QuoteSide::Ask => (a_q, r_tick, s_tick, r_qty),
            };
            let dist_bps = match side {
                QuoteSide::Bid => ((bt - qt).max(0) as f64 * tick) / mid * BPS,
                QuoteSide::Ask => ((qt - at).max(0) as f64 * tick) / mid * BPS,
            };
            let eff_max_rest = self.cfg.max_resting_dist_bps.max(3.5 * tick_bps);
            if dist_bps > eff_max_rest {
                return (None, false);
            }
            self.sticky_anchors[side_idx] = Some(StickySideAnchor {
                zone_peak_tick: peak,
                quote_tick: qt,
                opposite_peak_tick: opp_peak,
                initial_wall_qty: w_qty,
                armed_at_ms: ts,
            });
            qt
        };

        if quote_tick <= 0 {
            return (None, false);
        }
        let price = quote_tick as f64 * tick;

        if self.cfg.use_lead_shield && self.lead_ticks_seen >= 20 {
            let scaled_500 = self.cfg.lead_beta * self.lead_ret_500ms_bps();
            let scaled_10s = self.cfg.lead_beta * self.lead_ret_10s_bps();
            if (side == QuoteSide::Bid && scaled_500 <= -4.0)
                || (side == QuoteSide::Ask && scaled_500 >= 4.0)
            {
                self.sticky_anchors[side_idx] = None;
                return (None, true);
            }
            let same_asset_fair = (self.cfg.lead_beta - 1.0).abs() <= 0.15;
            if same_asset_fair {
                if let Some(fair) = self.lead_fair_bybit_mid() {
                    let edge_bps = match side {
                        QuoteSide::Bid => (fair - price) / price * BPS,
                        QuoteSide::Ask => (price - fair) / price * BPS,
                    };
                    let req = if has_live { -0.5 } else { self.cfg.min_lead_edge_over_fees_bps };
                    if edge_bps < req {
                        self.sticky_anchors[side_idx] = None;
                        return (None, has_live);
                    }
                }
            } else {
                let ok_10s = match side {
                    QuoteSide::Bid => {
                        if has_live { scaled_10s >= -3.0 } else { scaled_10s >= 0.5 }
                    }
                    QuoteSide::Ask => {
                        if has_live { scaled_10s <= 3.0 } else { scaled_10s <= -0.5 }
                    }
                };
                if !ok_10s {
                    self.sticky_anchors[side_idx] = None;
                    return (None, has_live);
                }
            }
        }

        if self.cfg.exit_mode == RangeExitMode::CrossVenueAbsorbBreakeven {
            let Some(fair) = self.lead_fair_bybit_mid() else {
                self.sticky_anchors[side_idx] = None;
                return (None, false);
            };
            let ret500 = self.lead_ret_500ms_bps();
            if (side == QuoteSide::Bid && ret500 <= -4.5)
                || (side == QuoteSide::Ask && ret500 >= 4.5)
            {
                self.sticky_anchors[side_idx] = None;
                return (None, true);
            }
            let gross_edge_bps = match side {
                QuoteSide::Bid => (fair - price) / price * BPS,
                QuoteSide::Ask => (price - fair) / price * BPS,
            };
            // On arming: require Binance fair >= quote by `min_lead_edge_over_fees_bps`;
            // While resting: keep queue priority UNLESS Binance fair breaks through our quote price!
            let req_bps = if has_live {
                0.2
            } else {
                self.cfg.min_lead_edge_over_fees_bps
            };
            if gross_edge_bps < req_bps {
                self.sticky_anchors[side_idx] = None;
                return (None, has_live);
            }
        }

        let usd = self.cfg.order_clip_usd.min(cap_rem);
        let qty = floor_div(usd / price, self.cfg.lot_size) as f64 * self.cfg.lot_size;
        if qty < self.cfg.min_order_qty || qty * price < self.cfg.min_notional_usd {
            return (None, false);
        }
        (Some((quote_tick, qty, false)), false)
    }

    fn refresh_quotes(&mut self, ts: u64) {
        if self.kill {
            return;
        }
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            let idx = if side == QuoteSide::Bid { 0 } else { 1 };
            let has_live = self.sides[idx].live.is_some() || self.sides[idx].pending_place.is_some();
            let (desired, toxic_veto) = self.compute_desired_order(side, ts, has_live);

            let Some(live) = self.sides[idx].live else {
                if let Some((pt, qty, ro)) = desired {
                    if self.sides[idx].pending_place.is_none() {
                        self.sides[idx].pending_place = Some(PendingPlace {
                            eff_ms: ts.saturating_add(self.cfg.simulated_order_latency_ms),
                            price_ticks: pt,
                            qty,
                            reduce_only: ro,
                        });
                    }
                } else if toxic_veto {
                    self.sides[idx].pending_place = None;
                }
                continue;
            };

            if self.sides[idx].pending_cancel.is_some() {
                continue;
            }

            match desired {
                None => {
                    self.sides[idx].pending_cancel = Some(PendingCancel {
                        eff_ms: ts.saturating_add(self.cfg.simulated_order_latency_ms),
                        order_id: live.id,
                        kind: if toxic_veto {
                            CancelKind::ToxicOrCollapse
                        } else {
                            CancelKind::Requote
                        },
                    });
                    self.cancels_sent += 1;
                }
                Some((pt, _qty, ro)) => {
                    let role_changed = ro != live.reduce_only;
                    let tick_diff = (pt - live.price_ticks).abs();
                    let rested_ms = ts.saturating_sub(live.live_since_ms);
                    let min_ticks_to_move = if ro
                        || matches!(
                            self.cfg.exit_mode,
                            RangeExitMode::QueueImbalanceScratch
                                | RangeExitMode::CrossVenueLeadBreakeven
                                | RangeExitMode::LeadImpulseJoinBreakeven
                        )
                    {
                        1
                    } else {
                        2
                    };
                    let min_life = if ro { 250 } else { self.cfg.min_quote_life_ms };
                    if role_changed || (tick_diff >= min_ticks_to_move && rested_ms >= min_life) {
                        self.sides[idx].pending_cancel = Some(PendingCancel {
                            eff_ms: ts.saturating_add(self.cfg.simulated_order_latency_ms),
                            order_id: live.id,
                            kind: CancelKind::Requote,
                        });
                        self.cancels_sent += 1;
                    }
                }
            }
        }
    }

    pub fn summary(&mut self, end_ts_ms: u64) -> AbsorptionRangeSummary {
        let ts = self.advance_clock(end_ts_ms);
        self.flush_matured_burst(ts.saturating_add(self.cfg.burst_coalesce_ms + 1));
        let gross = self.gross_pnl_usd();
        let net = gross - self.fees_paid_usd;
        let vol = self.total_volume_usd;
        let gross_bps = if vol > 0.0 { gross / vol * BPS } else { 0.0 };
        let net_bps = if vol > 0.0 { net / vol * BPS } else { 0.0 };
        let win_rate = if self.closed_round_trips > 0 {
            self.winning_round_trips as f64 / self.closed_round_trips as f64
        } else {
            0.0
        };
        let mo = |i: usize| {
            if self.markout_counts[i] > 0 {
                self.markout_sums[i] / self.markout_counts[i] as f64
            } else {
                0.0
            }
        };
        AbsorptionRangeSummary {
            arm_name: self.cfg.arm_name.clone(),
            symbol: self.cfg.symbol.clone(),
            book_updates: self.book_updates,
            public_trades: self.public_trades,
            clean_bursts: self.clean_bursts,
            toxic_bursts_filtered: self.toxic_bursts_filtered,
            toxic_cancel_saves: self.toxic_cancel_saves,
            quotes_placed: self.quotes_placed,
            cancels_sent: self.cancels_sent,
            maker_fills: self.maker_fills,
            taker_stop_fills: self.taker_stop_fills,
            closed_round_trips: self.closed_round_trips,
            winning_round_trips: self.winning_round_trips,
            win_rate,
            breakout_exits: self.breakout_exits,
            total_volume_usd: vol,
            gross_pnl_usd: gross,
            fees_paid_usd: self.fees_paid_usd,
            net_pnl_usd: net,
            gross_pnl_bps_per_vol: gross_bps,
            net_pnl_bps_per_vol: net_bps,
            max_drawdown_usd: self.max_drawdown_usd,
            ending_inventory_usd: self.inventory_usd(),
            kill_switch_triggered: self.kill,
            avg_markout_1s_bps: mo(0),
            avg_markout_5s_bps: mo(1),
            avg_markout_30s_bps: mo(2),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_toxic_multi_tick_sweeps_from_clean_absorbed_prints() {
        let cfg = AbsorptionRangeConfig::clean_half_range_100usd("1000PEPEUSDT", 0.000001, 100.0, 100.0, 5.0);
        let mut eng = AbsorptionRangeEngine::new(cfg);
        let bids: Vec<(i64, f64)> = (3690..=3700).map(|t| (t, 500_000.0)).collect();
        let asks: Vec<(i64, f64)> = (3701..=3711).map(|t| (t, 500_000.0)).collect();
        eng.on_tick_depth_update(1_000, true, &bids, &asks);

        // 1. Clean absorbed seller trades at single tick 3700 ($37 each)
        eng.on_public_trade(TargetPublicTrade {
            ts_ms: 1_010,
            price: 0.003700,
            qty: 10_000.0,
            is_buyer_maker: true,
        });
        eng.on_public_trade(TargetPublicTrade {
            ts_ms: 1_025,
            price: 0.003700,
            qty: 10_000.0,
            is_buyer_maker: true,
        });
        // Flush clean burst
        eng.on_tick_depth_update(1_100, false, &[], &[]);
        assert_eq!(eng.clean_bursts, 1);
        assert_eq!(eng.toxic_bursts_filtered, 0);
        assert!(eng.profile.get(&3700).unwrap().absorbed_sell_usd > 70.0);

        // 2. Toxic multi-tick sweep punching across 3700 -> 3697 within 20ms (~8.1 bps > 3.0 bps)
        eng.on_public_trade(TargetPublicTrade {
            ts_ms: 2_000,
            price: 0.003700,
            qty: 50_000.0,
            is_buyer_maker: true,
        });
        eng.on_public_trade(TargetPublicTrade {
            ts_ms: 2_015,
            price: 0.003697,
            qty: 50_000.0,
            is_buyer_maker: true,
        });
        eng.on_tick_depth_update(2_100, false, &[], &[]);
        assert_eq!(eng.clean_bursts, 1);
        assert_eq!(eng.toxic_bursts_filtered, 1);
        assert!(eng.toxic_sell_ema > 300.0);
        // Toxic print at 3697 was NOT added to support profile!
        assert!(eng.profile.get(&3697).is_none());
    }

    #[test]
    fn fleeting_spoof_walls_under_dwell_threshold_are_ignored() {
        let cfg = AbsorptionRangeConfig::clean_half_range_100usd("SOLUSDT", 0.01, 0.1, 0.1, 5.0);
        let mut eng = AbsorptionRangeEngine::new(cfg);
        // Normal book around 73.00 (7300 ticks)
        let bids: Vec<(i64, f64)> = (7285..=7300).map(|t| (t, 50.0)).collect();
        let asks: Vec<(i64, f64)> = (7301..=7316).map(|t| (t, 50.0)).collect();
        eng.on_tick_depth_update(1_000, true, &bids, &asks);

        // Flash a huge spoof wall at 7280 at t=1_200ms and pull it at t=1_900ms (< 1_500ms dwell)
        eng.on_tick_depth_update(1_300, false, &[(7280, 50_000.0)], &[]);
        eng.on_tick_depth_update(1_600, false, &[(7280, 50_000.0)], &[]);
        eng.on_tick_depth_update(1_900, false, &[(7280, 0.0)], &[]);
        assert_eq!(eng.score_at(7280, 1_900, true), 0.0);

        // Meanwhile persistent wall at 7292 stays >= 1_500ms -> accumulated!
        eng.on_tick_depth_update(2_800, false, &[(7292, 500.0)], &[]);
        assert!(eng.score_at(7292, 2_800, true) > 0.0);
    }

    #[test]
    fn instant_breakeven_exit_steps_down_single_tick_on_level_flip() {
        let mut cfg = AbsorptionRangeConfig::tick_flip_queue_scratch_100usd(
            "test_s1",
            "SOXLUSDT",
            0.01,
            0.01,
            0.01,
            5.0,
            0.0,
            false,
        );
        cfg.warmup_ms = 0;
        let mut eng = AbsorptionRangeEngine::new(cfg);

        // Heavy bid queue imbalance at 33.27 / 33.28 -> places Bid at 3327
        let bids = vec![(3325, 400.0), (3326, 400.0), (3327, 10.0)];
        let asks = vec![(3328, 100.0), (3329, 100.0), (3330, 100.0)];
        eng.on_tick_depth_update(1_000, true, &bids, &asks);
        eng.on_tick_depth_update(1_020, false, &[], &[]);
        assert_eq!(eng.sides[0].live.map(|o| o.price_ticks), Some(3327));

        // Seller sweeps 3327 Bid -> our Bid fills at 33.27; while 3327 holds, Ask sits at +1 tick (3328)
        eng.on_public_trade(TargetPublicTrade {
            ts_ms: 1_100,
            price: 33.27,
            qty: 20.0,
            is_buyer_maker: true,
        });
        eng.on_tick_depth_update(1_120, false, &[], &[]);
        assert!(eng.pos_qty > 0.0);
        assert_eq!(eng.sides[1].live.map(|o| o.price_ticks), Some(3328));

        // 300ms later, 3327 Bid flickers -> Stage 1 STILL preserves +1 tick (3328) rather than aborting profit;
        eng.on_tick_depth_update(1_450, false, &[(3327, 0.0)], &[(3327, 50.0)]);
        eng.on_tick_depth_update(1_490, false, &[], &[]);
        assert_eq!(eng.sides[1].live.map(|o| o.price_ticks), Some(3328));

        // Once Phase 1 (22_000ms) elapses without filling +1 tick, Stage 2 steps down 1 single tick to 3327 ($0.00 breakeven)!
        eng.on_tick_depth_update(23_500, false, &[], &[]);
        eng.on_tick_depth_update(23_530, false, &[], &[]);
        eng.on_tick_depth_update(23_550, false, &[], &[]);
        assert_eq!(eng.sides[1].live.map(|o| o.price_ticks), Some(3327));
    }
}
