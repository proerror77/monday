//! Deterministic burst-latency tracker and shared position/partial-fill math
//! used by both `WallClock` and `VirtualEventTime` execution paths.

#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};

use hft_core::{Price, Side, Symbol, Timestamp};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::{Decimal, RoundingStrategy};
use tokio::time::Instant;

use super::types::{
    default_max_burst_extra_delay_ms, TradeThroughFillModel, TradeThroughPaperConfig,
};

const TRADE_RATE_WINDOW_US: u64 = 1_000_000;
const LAG_BASELINE_WINDOW_US: u64 = 60_000_000;
const LAG_FRESHNESS_WINDOW_US: u64 = 2_000_000;
const MAX_TRACKED_TRADES_PER_SYMBOL: usize = 4096;
const MAX_LAG_SAMPLES: usize = 512;
const POWER_PROB_SNAP_FULL_FRAC: f64 = 0.99;
const WALL_ORIGIN_BIAS_US: u64 = 1_000_000_000_000;

/// Map a monotonic `Instant` relative to `origin` into deterministic biased microseconds
/// for `WallClock` mode without touching wall-clock APIs inside `SymbolBurstState`.
#[inline]
pub(super) fn instant_to_clock_us(origin: Instant, instant: Instant) -> Timestamp {
    if instant >= origin {
        WALL_ORIGIN_BIAS_US.saturating_add(instant.duration_since(origin).as_micros() as u64)
    } else {
        WALL_ORIGIN_BIAS_US.saturating_sub(origin.duration_since(instant).as_micros() as u64)
    }
}

/// Dynamic 1s trade-rate and skew-proof 60s rolling-min excess feed-lag tracker
/// operating purely on injected microsecond timestamps (zero `Instant::now()`).
#[derive(Default, Clone)]
pub(super) struct SymbolBurstState {
    trade_times_us: VecDeque<Timestamp>,
    lag_samples_us: VecDeque<(Timestamp, i64)>,
    last_excess_lag: Option<(Timestamp, u64)>,
}

impl SymbolBurstState {
    pub(super) fn observe_trade(
        &mut self,
        trade: &ports::Trade,
        clock_us: Timestamp,
        now_us: Timestamp,
    ) {
        while self
            .trade_times_us
            .front()
            .is_some_and(|t| clock_us.saturating_sub(*t) > TRADE_RATE_WINDOW_US)
        {
            self.trade_times_us.pop_front();
        }
        if self.trade_times_us.len() >= MAX_TRACKED_TRADES_PER_SYMBOL {
            self.trade_times_us.pop_front();
        }
        self.trade_times_us.push_back(clock_us);

        let local_us = trade
            .timestamps
            .local_receive
            .map_or(now_us, |ts| ts.as_micros());
        let raw_lag_ms = ((i128::from(local_us) - i128::from(trade.timestamp)) / 1_000)
            .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;

        while self
            .lag_samples_us
            .front()
            .is_some_and(|(t, _)| clock_us.saturating_sub(*t) > LAG_BASELINE_WINDOW_US)
        {
            self.lag_samples_us.pop_front();
        }
        if self.lag_samples_us.len() >= MAX_LAG_SAMPLES {
            self.lag_samples_us.pop_front();
        }
        self.lag_samples_us.push_back((clock_us, raw_lag_ms));

        let baseline_min_lag_ms = self
            .lag_samples_us
            .iter()
            .map(|(_, lag)| *lag)
            .min()
            .unwrap_or(raw_lag_ms);
        let excess_lag_ms = raw_lag_ms.saturating_sub(baseline_min_lag_ms).max(0) as u64;
        self.last_excess_lag = Some((clock_us, excess_lag_ms));
    }

    pub(super) fn compute_burst_extra_delay_ms(
        &mut self,
        cfg: &TradeThroughPaperConfig,
        clock_us: Timestamp,
    ) -> u64 {
        while self
            .trade_times_us
            .front()
            .is_some_and(|t| clock_us.saturating_sub(*t) > TRADE_RATE_WINDOW_US)
        {
            self.trade_times_us.pop_front();
        }
        let trade_rate = self.trade_times_us.len() as u32;
        let excess_lag_ms = self
            .last_excess_lag
            .filter(|(t, _)| clock_us.saturating_sub(*t) <= LAG_FRESHNESS_WINDOW_US)
            .map_or(0, |(_, lag)| lag);

        let mut extra = 0_u64;
        let rate_triggered =
            cfg.burst_trade_rate_per_sec > 0 && trade_rate >= cfg.burst_trade_rate_per_sec;
        let lag_triggered =
            cfg.burst_feed_lag_threshold_ms > 0 && excess_lag_ms >= cfg.burst_feed_lag_threshold_ms;
        if (rate_triggered || lag_triggered) && cfg.burst_extra_delay_ms > 0 {
            extra = extra.saturating_add(cfg.burst_extra_delay_ms);
        }
        if cfg.feed_lag_delay_multiplier.is_finite()
            && cfg.feed_lag_delay_multiplier > 0.0
            && excess_lag_ms > 0
        {
            let scaled = ((excess_lag_ms as f64) * cfg.feed_lag_delay_multiplier).round();
            if scaled.is_finite() && scaled > 0.0 {
                extra = extra.saturating_add(scaled.min(u64::MAX as f64) as u64);
            }
        }
        if extra == 0 {
            return 0;
        }
        let cap = if cfg.max_burst_extra_delay_ms > 0 {
            cfg.max_burst_extra_delay_ms
        } else {
            default_max_burst_extra_delay_ms()
        };
        extra.min(cap)
    }
}

pub(super) fn apply_position_fill(
    positions: &mut HashMap<Symbol, Decimal>,
    symbol: &Symbol,
    side: Side,
    qty: Decimal,
) {
    if qty <= Decimal::ZERO {
        return;
    }
    let delta = match side {
        Side::Buy => qty,
        Side::Sell => -qty,
    };
    let next = positions.get(symbol).copied().unwrap_or(Decimal::ZERO) + delta;
    if next.is_zero() {
        positions.remove(symbol);
    } else {
        positions.insert(symbol.clone(), next);
    }
}

pub(super) fn reduce_only_allowed_qty(
    positions: &HashMap<Symbol, Decimal>,
    symbol: &Symbol,
    side: Side,
    requested: Decimal,
) -> Decimal {
    if requested <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let current = positions.get(symbol).copied().unwrap_or(Decimal::ZERO);
    if current > Decimal::ZERO && side == Side::Sell {
        requested.min(current)
    } else if current < Decimal::ZERO && side == Side::Buy {
        requested.min(current.abs())
    } else {
        Decimal::ZERO
    }
}

pub(super) fn compute_fee_usd(notional: Decimal, fee_bps: Decimal) -> Decimal {
    if notional <= Decimal::ZERO || fee_bps <= Decimal::ZERO {
        Decimal::ZERO
    } else {
        notional * fee_bps / Decimal::from(10_000)
    }
}

pub(super) struct PartialFillInput<'a> {
    pub symbol: &'a Symbol,
    pub original_qty: Decimal,
    pub filled_qty: Decimal,
    pub remaining_qty: Decimal,
    pub queue_ahead_usd: Decimal,
    pub limit_px: Price,
    pub cum_trade_through_notional_usd: Decimal,
}

pub(super) fn compute_partial_fill_delta_from_input(
    input: &PartialFillInput<'_>,
    cfg: &TradeThroughPaperConfig,
) -> Decimal {
    let remaining = input.remaining_qty;
    if remaining <= Decimal::ZERO || input.limit_px.0 <= Decimal::ZERO {
        return Decimal::ZERO;
    }

    let raw_target_cum = match &cfg.fill_model {
        TradeThroughFillModel::Binary => return remaining,
        TradeThroughFillModel::L2Queue(_) => return Decimal::ZERO,
        TradeThroughFillModel::FifoPartial { .. } => {
            let queue_ahead = input.queue_ahead_usd.max(Decimal::ZERO);
            if input.cum_trade_through_notional_usd <= queue_ahead {
                return Decimal::ZERO;
            }
            let excess = input.cum_trade_through_notional_usd - queue_ahead;
            (excess / input.limit_px.0).min(input.original_qty)
        }
        TradeThroughFillModel::PowerProbPartial { power, .. } => {
            let queue_ahead = input.queue_ahead_usd.max(Decimal::ZERO);
            if input.cum_trade_through_notional_usd <= Decimal::ZERO {
                return Decimal::ZERO;
            }
            if queue_ahead <= Decimal::ZERO {
                return remaining;
            }
            let v_f = input
                .cum_trade_through_notional_usd
                .to_f64()
                .unwrap_or(0.0)
                .max(0.0);
            let q_f = queue_ahead.to_f64().unwrap_or(0.0).max(0.0);
            if q_f <= 0.0 || !v_f.is_finite() || !q_f.is_finite() {
                return remaining;
            }
            let base = (v_f / (v_f + q_f)).clamp(0.0, 1.0);
            let exp = (*power).clamp(1, 100) as i32;
            let frac = base.powi(exp).clamp(0.0, 1.0);
            if frac >= POWER_PROB_SNAP_FULL_FRAC {
                return remaining;
            }
            let frac_dec = Decimal::from_f64(frac)
                .unwrap_or(Decimal::ZERO)
                .clamp(Decimal::ZERO, Decimal::ONE);
            (input.original_qty * frac_dec).min(input.original_qty)
        }
    };

    let qty_step = cfg
        .symbol_qty_steps
        .get(input.symbol)
        .copied()
        .filter(|s| *s > Decimal::ZERO);
    let quantized_target_cum = if let Some(step) = qty_step {
        (raw_target_cum / step).floor() * step
    } else {
        raw_target_cum.round_dp_with_strategy(8, RoundingStrategy::ToZero)
    }
    .min(input.original_qty);

    let mut delta = (quantized_target_cum - input.filled_qty)
        .max(Decimal::ZERO)
        .min(remaining);
    if delta <= Decimal::ZERO {
        return Decimal::ZERO;
    }

    let min_notional = cfg.min_partial_fill_notional_usd.max(Decimal::ZERO);
    let remaining_after = remaining - delta;
    let snap_to_full = remaining_after > Decimal::ZERO
        && (qty_step.is_some_and(|step| remaining_after < step)
            || (min_notional > Decimal::ZERO && remaining_after * input.limit_px.0 < min_notional));
    if snap_to_full {
        delta = remaining;
    }

    if delta < remaining && min_notional > Decimal::ZERO && delta * input.limit_px.0 < min_notional
    {
        return Decimal::ZERO;
    }

    delta.normalize()
}
