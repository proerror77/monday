//! Shared configuration and clock-causality validation for [`super::SimulatedExecutionClient`].

#![forbid(unsafe_code)]

use std::collections::HashMap;

use hft_core::{HftError, HftResult, Symbol};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

pub(super) const DEFAULT_FILL_DELAY_MS: u64 = 50;
pub(super) const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 4096;
pub(super) const MAX_OPEN_ORDERS: usize = 4096;

/// Clock driver mode for [`super::SimulatedExecutionClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockMode {
    /// Production Paper / Tokyo soak default driven by wall-clock intervals.
    #[default]
    WallClock,
    /// Bit-reproducible lock-step virtual event-time clock (no background tasks or `Instant::now`).
    VirtualEventTime,
}

/// Timestamp axis used to drive virtual replay time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayClockSource {
    /// Host wire receive timestamp (`r * 1_000` us).
    #[default]
    Receive,
    /// Venue matching/event timestamp (Bybit `cts.or(ts)`, Binance USD-M `T.or(E)`).
    Venue,
}

/// Passive limit fill model for [`TradeThroughPaperConfig`].
///
/// Defaults to `Binary`, preserving bit-for-bit identical behavior to PR #1488.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TradeThroughFillModel {
    /// Fill the full remaining quantity immediately on the first trade-through print (PR #1488 default).
    #[default]
    Binary,
    /// FIFO queue-position partial fills: accumulate trade-through notional; once
    /// `cum_trade_through_notional_usd > queue_ahead_usd`, fill proportionally to excess notional.
    FifoPartial {
        #[serde(default = "default_queue_ahead_usd")]
        queue_ahead_usd: Decimal,
    },
    /// Deterministic cumulative fill fraction `f(V) = (V / (V + Q))^power`,
    /// calibrated against RSI-R11 (`Q = $5,000`, `power = 2`).
    PowerProbPartial {
        #[serde(default = "default_queue_ahead_usd")]
        queue_ahead_usd: Decimal,
        #[serde(default = "default_power_prob_exponent")]
        power: u32,
    },
}

fn default_queue_ahead_usd() -> Decimal {
    Decimal::from(5_000)
}

const fn default_power_prob_exponent() -> u32 {
    2
}

impl TradeThroughFillModel {
    /// RSI-R11 calibrated power-probability partial fill model (`Q = $5,000`, `power = 2`).
    pub fn rsi_r11_power_prob() -> Self {
        Self::PowerProbPartial {
            queue_ahead_usd: default_queue_ahead_usd(),
            power: default_power_prob_exponent(),
        }
    }

    /// FIFO partial fill model with clamped non-negative queue depth ahead in USD.
    pub fn fifo_partial(queue_ahead_usd: Decimal) -> Self {
        Self::FifoPartial {
            queue_ahead_usd: queue_ahead_usd.max(Decimal::ZERO),
        }
    }

    /// Power-probability partial fill model with clamped `queue_ahead_usd >= 0` and `power >= 1`.
    pub fn power_prob_partial(queue_ahead_usd: Decimal, power: u32) -> Self {
        Self::PowerProbPartial {
            queue_ahead_usd: queue_ahead_usd.max(Decimal::ZERO),
            power: power.max(1),
        }
    }

    pub(super) fn default_queue_ahead_usd(&self) -> Decimal {
        match self {
            Self::Binary => Decimal::ZERO,
            Self::FifoPartial { queue_ahead_usd }
            | Self::PowerProbPartial {
                queue_ahead_usd, ..
            } => (*queue_ahead_usd).max(Decimal::ZERO),
        }
    }
}

/// Opt-in Bybit-faithful trade-through paper execution configuration (D2).
/// When unset (`None`), `SimulatedExecutionClient` preserves existing L2 `BookBudget` matching.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TradeThroughPaperConfig {
    #[serde(default = "default_trade_through_fill_delay_ms")]
    pub fill_delay_ms: u64,
    #[serde(default = "default_trade_through_cancel_delay_ms")]
    pub cancel_delay_ms: u64,
    /// Optional explicit order-modify latency (ms); defaults to `fill_delay_ms` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modify_delay_ms: Option<u64>,
    #[serde(default = "default_true")]
    pub post_only_reject_on_cross: bool,
    #[serde(default = "default_true")]
    pub strict_trade_through: bool,
    #[serde(default = "default_vip0_maker_fee_bps")]
    pub maker_fee_bps: Decimal,
    #[serde(default = "default_vip0_taker_fee_bps")]
    pub taker_fee_bps: Decimal,
    /// Opt-in passive fill model (`Binary` default preserves exact PR #1488 behavior).
    #[serde(default)]
    pub fill_model: TradeThroughFillModel,
    /// Optional separate queue depth ahead (USD) for `reduce_only` TP orders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tp_queue_ahead_usd: Option<Decimal>,
    /// Minimum incremental partial-fill notional (USD). `0` disables minimum slicing.
    #[serde(default)]
    pub min_partial_fill_notional_usd: Decimal,
    /// Per-symbol quantity step for partial-fill quantization (populated from `symbol_precisions`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub symbol_qty_steps: HashMap<Symbol, Decimal>,
    /// Extra delay (ms) added to placement, cancel, modify, and IOC activation under burst conditions (`0` = disabled).
    #[serde(default)]
    pub burst_extra_delay_ms: u64,
    /// Per-symbol 1-second monotonic `publicTrade` rate threshold triggering `burst_extra_delay_ms` (`0` = disabled).
    #[serde(default)]
    pub burst_trade_rate_per_sec: u32,
    /// Excess feed-lag threshold (ms above skew-proof rolling-min baseline) triggering `burst_extra_delay_ms` (`0` = disabled).
    #[serde(default)]
    pub burst_feed_lag_threshold_ms: u64,
    /// Excess feed-lag delay multiplier (`0.0` = disabled; adds `excess_lag_ms * multiplier`).
    #[serde(default)]
    pub feed_lag_delay_multiplier: f64,
    /// Hard upper bound (ms) on total computed burst extra delay.
    #[serde(default = "default_max_burst_extra_delay_ms")]
    pub max_burst_extra_delay_ms: u64,
    /// Execution clock mode (`WallClock` default preserves live/Tokyo Paper soak behavior).
    #[serde(default)]
    pub clock_mode: ClockMode,
    /// Virtual replay clock source (`Receive` default).
    #[serde(default)]
    pub replay_clock: ReplayClockSource,
    /// Private execution-report delivery delay (ms) from exchange event to engine visibility.
    #[serde(default)]
    pub response_latency_ms: u64,
    /// Signed private-fill vs public-MD arrival offset (ms). Negative values model private fills
    /// arriving before public MD under `ReplayClockSource::Receive` with strict causality checks.
    #[serde(default)]
    pub fill_delta_vs_md_ms: i64,
}

const fn default_trade_through_fill_delay_ms() -> u64 {
    250
}
const fn default_trade_through_cancel_delay_ms() -> u64 {
    250
}
pub(super) const fn default_max_burst_extra_delay_ms() -> u64 {
    2_000
}
const fn default_true() -> bool {
    true
}
fn default_vip0_maker_fee_bps() -> Decimal {
    Decimal::new(20, 1) // 2.0 bps
}
fn default_vip0_taker_fee_bps() -> Decimal {
    Decimal::new(55, 1) // 5.5 bps
}

impl Default for TradeThroughPaperConfig {
    fn default() -> Self {
        Self {
            fill_delay_ms: default_trade_through_fill_delay_ms(),
            cancel_delay_ms: default_trade_through_cancel_delay_ms(),
            modify_delay_ms: None,
            post_only_reject_on_cross: true,
            strict_trade_through: true,
            maker_fee_bps: default_vip0_maker_fee_bps(),
            taker_fee_bps: default_vip0_taker_fee_bps(),
            fill_model: TradeThroughFillModel::Binary,
            tp_queue_ahead_usd: None,
            min_partial_fill_notional_usd: Decimal::ZERO,
            symbol_qty_steps: HashMap::new(),
            burst_extra_delay_ms: 0,
            burst_trade_rate_per_sec: 0,
            burst_feed_lag_threshold_ms: 0,
            feed_lag_delay_multiplier: 0.0,
            max_burst_extra_delay_ms: default_max_burst_extra_delay_ms(),
            clock_mode: ClockMode::WallClock,
            replay_clock: ReplayClockSource::Receive,
            response_latency_ms: 0,
            fill_delta_vs_md_ms: 0,
        }
    }
}

impl TradeThroughPaperConfig {
    #[inline]
    pub const fn effective_modify_delay_ms(&self) -> u64 {
        match self.modify_delay_ms {
            Some(v) => v,
            None => self.fill_delay_ms,
        }
    }

    pub fn validate_replay_clock(&self) -> HftResult<()> {
        validate_replay_clock_config(
            self.replay_clock,
            self.fill_delay_ms,
            self.cancel_delay_ms,
            self.effective_modify_delay_ms(),
            self.fill_delta_vs_md_ms,
        )
    }
}

/// Unified configuration for [`super::SimulatedExecutionClient`] supporting both
/// `WallClock` and `VirtualEventTime` execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimulatedExecutionConfig {
    #[serde(default)]
    pub clock_mode: ClockMode,
    #[serde(default)]
    pub replay_clock: ReplayClockSource,
    #[serde(default = "default_sim_submit_latency_ms")]
    pub submit_latency_ms: u64,
    #[serde(default)]
    pub cancel_latency_ms: u64,
    #[serde(default = "default_sim_submit_latency_ms")]
    pub modify_latency_ms: u64,
    #[serde(default)]
    pub response_latency_ms: u64,
    #[serde(default)]
    pub fill_delta_vs_md_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trade_through: Option<TradeThroughPaperConfig>,
}

const fn default_sim_submit_latency_ms() -> u64 {
    DEFAULT_FILL_DELAY_MS
}

impl Default for SimulatedExecutionConfig {
    fn default() -> Self {
        Self {
            clock_mode: ClockMode::WallClock,
            replay_clock: ReplayClockSource::Receive,
            submit_latency_ms: DEFAULT_FILL_DELAY_MS,
            cancel_latency_ms: 0,
            modify_latency_ms: DEFAULT_FILL_DELAY_MS,
            response_latency_ms: 0,
            fill_delta_vs_md_ms: 0,
            trade_through: None,
        }
    }
}

impl SimulatedExecutionConfig {
    pub fn from_trade_through(cfg: TradeThroughPaperConfig) -> Self {
        Self {
            clock_mode: cfg.clock_mode,
            replay_clock: cfg.replay_clock,
            submit_latency_ms: cfg.fill_delay_ms,
            cancel_latency_ms: cfg.cancel_delay_ms,
            modify_latency_ms: cfg.effective_modify_delay_ms(),
            response_latency_ms: cfg.response_latency_ms,
            fill_delta_vs_md_ms: cfg.fill_delta_vs_md_ms,
            trade_through: Some(cfg),
        }
    }

    pub fn validate(&self) -> HftResult<()> {
        validate_replay_clock_config(
            self.replay_clock,
            self.submit_latency_ms,
            self.cancel_latency_ms,
            self.modify_latency_ms,
            self.fill_delta_vs_md_ms,
        )?;
        if let Some(tt) = &self.trade_through {
            tt.validate_replay_clock()?;
        }
        Ok(())
    }
}

/// Fail-closed causality validation for replay clock and negative `fill_delta_vs_md_ms`.
pub fn validate_replay_clock_config(
    replay_clock: ReplayClockSource,
    submit_latency_ms: u64,
    cancel_latency_ms: u64,
    modify_latency_ms: u64,
    fill_delta_vs_md_ms: i64,
) -> HftResult<()> {
    if fill_delta_vs_md_ms < 0 {
        if replay_clock != ReplayClockSource::Receive {
            return Err(HftError::Config(format!(
                "negative fill_delta_vs_md_ms ({fill_delta_vs_md_ms}) is only valid with ReplayClockSource::Receive, got {replay_clock:?}"
            )));
        }
        let abs_delta = fill_delta_vs_md_ms.unsigned_abs();
        if submit_latency_ms < abs_delta {
            return Err(HftError::Config(format!(
                "causality violation: submit_latency_ms ({submit_latency_ms}) < |fill_delta_vs_md_ms| ({abs_delta})"
            )));
        }
        if cancel_latency_ms < abs_delta {
            return Err(HftError::Config(format!(
                "causality violation: cancel_latency_ms ({cancel_latency_ms}) < |fill_delta_vs_md_ms| ({abs_delta})"
            )));
        }
        if modify_latency_ms < abs_delta {
            return Err(HftError::Config(format!(
                "causality violation: modify_latency_ms ({modify_latency_ms}) < |fill_delta_vs_md_ms| ({abs_delta})"
            )));
        }
    }
    Ok(())
}
