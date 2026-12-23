//! Deterministic multi-symbol cross-sectional cost-aware Paper/Shadow strategy runtime.

use super::GbdtWickSymbolPrecisionConfig;
use hft_core::{
    AssetClass, ComplianceContext, HftError, HftResult, OrderId, OrderType, Price, ProductType,
    Quantity, Side, Symbol, TimeInForce, Timestamp, VenueId,
};
use hft_model_runtime::xs_policy::{
    cross_sectional_robust_z_slice, FrozenXsAllocatorPolicyV1, PreparedXsAllocatorPolicyV1,
    XsFactorSignal, XsFeatureNorm, XsRuntimeExposureCaps, XsRuntimeFeature,
    XsRuntimeMarketFriction, XS_FACTOR_SIGNAL_COUNT,
};
use ports::{
    AccountView, ExecutionEvent, LedgerReadView, MarketEvent, OrderIntent, Strategy,
    StrategyContext,
};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet, VecDeque};
use std::str::FromStr;

const MINUTE_US: u64 = 60_000_000;
const HOUR_MINS: u64 = 60;
const RV_WINDOW_HOURS: usize = 72;
const TS_Z_WINDOW_HOURS: usize = 168;
const MAX_MINUTE_CLOSE_LEN: usize = (TS_Z_WINDOW_HOURS + 4) * 60 + 8;
const MAX_HOURLY_META_LEN: usize = TS_Z_WINDOW_HOURS + RV_WINDOW_HOURS + 8;
const MAX_BUCKET_STALENESS_MINS: u64 = 15;
const DEFERRED_CANCEL_POLL_US: u64 = 1_000_000;

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

#[derive(Debug, Clone)]
pub struct XsPolicyStrategyInit {
    pub name: String,
    pub policy: FrozenXsAllocatorPolicyV1,
    pub precisions: Vec<GbdtWickSymbolPrecisionConfig>,
    pub initial_equity_usd: f64,
    pub target_venue: VenueId,
    pub cross_spread: bool,
    pub max_symbol_exposure: Decimal,
    pub max_order_notional: Decimal,
    pub max_portfolio_notional: Option<Decimal>,
    pub max_order_quantity: Option<Decimal>,
    pub max_position_quantity: Option<Decimal>,
}

#[derive(Debug, Clone, Copy)]
struct TimedOhlcvSample {
    ts_us: Timestamp,
    high_f64: f64,
    low_f64: f64,
    close_f64: f64,
    bar_turnover_usd: Option<f64>,
    trade_turnover_usd: f64,
    update_close: bool,
}

#[derive(Debug, Clone, Copy)]
struct MinuteSample {
    bucket: u64,
    ts_us: Timestamp,
    high: f64,
    low: f64,
    close: Option<f64>,
    bar_turnover_usd: Option<f64>,
    trade_turnover_usd: f64,
}

impl MinuteSample {
    #[inline]
    fn effective_turnover_usd(&self) -> f64 {
        self.bar_turnover_usd
            .unwrap_or(self.trade_turnover_usd)
            .max(0.0)
    }
}

#[derive(Debug, Clone, Default)]
struct PeerVenueReferenceState {
    mid: Option<(Timestamp, f64)>,
    spread_bps: Option<f64>,
    spot_mid: Option<(Timestamp, f64)>,
    funding_bps_per_hour: Option<(Timestamp, f64)>,
    funding_interval_hours: Option<f64>,
    last_next_funding_time_ms: Option<u64>,
    turnover_24h_usd: Option<(Timestamp, f64)>,
    minute_closes: VecDeque<(u64, f64)>,
}

impl PeerVenueReferenceState {
    fn clear_live_quotes(&mut self, is_spot: Option<bool>) {
        match is_spot {
            Some(true) => {
                self.spot_mid = None;
            }
            Some(false) => {
                self.mid = None;
                self.spread_bps = None;
            }
            None => {
                self.mid = None;
                self.spot_mid = None;
                self.spread_bps = None;
            }
        }
    }

    fn fresh_mid(&self, cur_min: u64) -> Option<f64> {
        let (ts_us, px) = self.mid?;
        let b = ts_us / MINUTE_US;
        if cur_min >= b && cur_min.saturating_sub(b) <= MAX_BUCKET_STALENESS_MINS && px > 0.0 {
            Some(px)
        } else {
            None
        }
    }

    fn fresh_spot_mid(&self, cur_min: u64) -> Option<f64> {
        let (ts_us, px) = self.spot_mid?;
        let b = ts_us / MINUTE_US;
        if cur_min >= b && cur_min.saturating_sub(b) <= MAX_BUCKET_STALENESS_MINS && px > 0.0 {
            Some(px)
        } else {
            None
        }
    }

    fn fresh_funding_bps_per_hour(&self, cur_hour: u64) -> Option<f64> {
        let (ts_us, val) = self.funding_bps_per_hour?;
        let h = (ts_us / MINUTE_US) / HOUR_MINS;
        if cur_hour >= h && cur_hour.saturating_sub(h) <= 12 {
            Some(val)
        } else {
            None
        }
    }

    fn fresh_turnover_24h_usd(&self, cur_hour: u64) -> Option<f64> {
        let (ts_us, val) = self.turnover_24h_usd?;
        let h = (ts_us / MINUTE_US) / HOUR_MINS;
        if cur_hour >= h && cur_hour.saturating_sub(h) <= 12 && val >= 0.0 {
            Some(val)
        } else {
            None
        }
    }

    fn record_price(&mut self, ts_us: Timestamp, px: f64, spread_bps: Option<f64>, is_spot: bool) {
        if !px.is_finite() || px <= 0.0 {
            return;
        }
        if is_spot {
            if self.spot_mid.is_none_or(|(prev_ts, _)| ts_us >= prev_ts) {
                self.spot_mid = Some((ts_us, px));
            }
            return;
        }
        if self.mid.is_none_or(|(prev_ts, _)| ts_us >= prev_ts) {
            self.mid = Some((ts_us, px));
            if let Some(sp) = spread_bps.filter(|v| v.is_finite() && *v >= 0.0) {
                self.spread_bps = Some(sp);
            }
        }
        let bucket = ts_us / MINUTE_US;
        if let Some((last_b, last_px)) = self.minute_closes.back_mut() {
            if *last_b == bucket {
                *last_px = px;
                return;
            }
            if bucket > *last_b {
                if self.minute_closes.len() >= MAX_MINUTE_CLOSE_LEN {
                    self.minute_closes.pop_front();
                }
                self.minute_closes.push_back((bucket, px));
            }
        } else {
            self.minute_closes.push_back((bucket, px));
        }
    }

    fn return_bps(&self, cur_min: u64, hours_back: u64) -> Option<f64> {
        let &(b_now, p_now) = self.minute_closes.back()?;
        if cur_min < b_now
            || cur_min.saturating_sub(b_now) > MAX_BUCKET_STALENESS_MINS
            || p_now <= 0.0
        {
            return None;
        }
        let target = b_now.checked_sub(hours_back.saturating_mul(HOUR_MINS))?;
        for &(b, px) in self.minute_closes.iter().rev() {
            if b <= target {
                if target.saturating_sub(b) <= MAX_BUCKET_STALENESS_MINS && px > 0.0 {
                    return Some((1e4 * (p_now / px).ln()).clamp(-2_500.0, 2_500.0));
                }
                return None;
            }
        }
        None
    }
}

#[derive(Debug, Clone)]
struct SymbolMarketState {
    symbol: Symbol,
    precision: GbdtWickSymbolPrecisionConfig,
    tick_dec: Decimal,
    step_dec: Decimal,
    bid: Option<Decimal>,
    ask: Option<Decimal>,
    mid: Option<Decimal>,
    last_bbo_ts_us: Option<Timestamp>,
    last_mid_ts_us: Option<Timestamp>,
    minute_closes: VecDeque<MinuteSample>,
    hourly_oi_usd: VecDeque<(u64, f64)>,
    hourly_prem_bps: VecDeque<(u64, f64)>,
    hourly_funding: VecDeque<(u64, f64, f64)>,
    funding_interval_hours: f64,
    has_explicit_funding_interval: bool,
    last_mark_px: Option<f64>,
    last_index_px: Option<f64>,
    last_prem_ts_us: Option<Timestamp>,
    premium_contiguous_since_hour: Option<u64>,
    last_funding_bps: Option<f64>,
    last_funding_ts_us: Option<Timestamp>,
    last_next_funding_time_ms: Option<u64>,
    funding_contiguous_since_hour: Option<u64>,
    hourly_factor_history: VecDeque<(u64, [f64; XS_FACTOR_SIGNAL_COUNT])>,
    peer_venue: PeerVenueReferenceState,
}

fn decimal_from_clean_f64(value: f64) -> Option<Decimal> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    Decimal::from_str(&format!("{value}")).ok()
}

fn upsert_hourly_scalar(buf: &mut VecDeque<(u64, f64)>, hour_bucket: u64, val: f64) {
    if !val.is_finite() {
        return;
    }
    if let Some((last_h, last_v)) = buf.back_mut() {
        if *last_h == hour_bucket {
            *last_v = val;
            return;
        }
        if hour_bucket > *last_h {
            if buf.len() >= MAX_HOURLY_META_LEN {
                buf.pop_front();
            }
            buf.push_back((hour_bucket, val));
            return;
        }
    } else {
        buf.push_back((hour_bucket, val));
        return;
    }
    for (h, v) in buf.iter_mut().rev() {
        if *h == hour_bucket {
            *v = val;
            return;
        }
    }
}

fn lookup_hourly_fresh_at_or_before(
    buf: &VecDeque<(u64, f64)>,
    target_hour: u64,
    max_age_hours: u64,
) -> Option<f64> {
    for &(h, v) in buf.iter().rev() {
        if h <= target_hour {
            return (target_hour.saturating_sub(h) <= max_age_hours).then_some(v);
        }
    }
    None
}

impl SymbolMarketState {
    fn new(precision: GbdtWickSymbolPrecisionConfig) -> HftResult<Self> {
        let tick_dec = decimal_from_clean_f64(precision.tick_size)
            .ok_or_else(|| HftError::Config("invalid XsPolicy tick_size".to_string()))?;
        let step_dec = decimal_from_clean_f64(precision.qty_step)
            .ok_or_else(|| HftError::Config("invalid XsPolicy qty_step".to_string()))?;
        Ok(Self {
            symbol: Symbol::new(&precision.symbol),
            precision,
            tick_dec,
            step_dec,
            bid: None,
            ask: None,
            mid: None,
            last_bbo_ts_us: None,
            last_mid_ts_us: None,
            minute_closes: VecDeque::with_capacity(128),
            hourly_oi_usd: VecDeque::with_capacity(64),
            hourly_prem_bps: VecDeque::with_capacity(64),
            hourly_funding: VecDeque::with_capacity(64),
            funding_interval_hours: 8.0,
            has_explicit_funding_interval: false,
            last_mark_px: None,
            last_index_px: None,
            last_prem_ts_us: None,
            premium_contiguous_since_hour: None,
            last_funding_bps: None,
            last_funding_ts_us: None,
            last_next_funding_time_ms: None,
            funding_contiguous_since_hour: None,
            hourly_factor_history: VecDeque::with_capacity(172),
            peer_venue: PeerVenueReferenceState::default(),
        })
    }

    fn mid_f64(&self) -> Option<f64> {
        self.mid
            .and_then(|d| d.to_f64())
            .filter(|v| v.is_finite() && *v > 0.0)
    }

    fn clear_live_quotes(&mut self) {
        self.bid = None;
        self.ask = None;
        self.mid = None;
        self.last_bbo_ts_us = None;
        self.last_mid_ts_us = None;
    }

    fn clear_bbo_if_not_older(&mut self, ts_us: Option<Timestamp>) {
        if let (Some(ts), Some(prev)) = (ts_us, self.last_bbo_ts_us) {
            if ts < prev {
                return;
            }
        }
        self.bid = None;
        self.ask = None;
        self.mid = None;
        if let Some(ts) = ts_us {
            self.last_bbo_ts_us = Some(ts);
            self.last_mid_ts_us = Some(ts);
        }
    }

    fn record_quote_decimal(&mut self, ts_us: Option<Timestamp>, bid: Decimal, ask: Decimal) {
        if bid <= Decimal::ZERO || ask < bid {
            return;
        }
        if let (Some(ts), Some(prev_bbo)) = (ts_us, self.last_bbo_ts_us) {
            if ts < prev_bbo {
                return;
            }
        }
        let mid = (bid + ask) / Decimal::from(2);
        self.bid = Some(bid);
        self.ask = Some(ask);
        if let Some(ts) = ts_us {
            self.last_bbo_ts_us = Some(ts);
            if self.last_mid_ts_us.is_none_or(|prev| ts >= prev) {
                self.mid = Some(mid);
                self.last_mid_ts_us = Some(ts);
            }
            if let Some(mid_f) = mid.to_f64() {
                self.record_timed_price(ts, mid_f);
            }
        } else {
            self.mid = Some(mid);
        }
    }

    #[cfg(test)]
    fn record_bar_close(&mut self, close_time_us: Timestamp, close_dec: Decimal) {
        self.record_bar_ohlcv(
            close_time_us.saturating_sub(MINUTE_US),
            close_time_us,
            close_dec,
            close_dec,
            close_dec,
            None,
        );
    }

    fn record_bar_ohlcv(
        &mut self,
        open_time_us: Timestamp,
        close_time_us: Timestamp,
        high_dec: Decimal,
        low_dec: Decimal,
        close_dec: Decimal,
        bar_turnover_usd: Option<f64>,
    ) {
        if close_dec <= Decimal::ZERO {
            return;
        }
        // Historical or late-emitted bars never overwrite an active two-sided BBO or a newer mid.
        let has_live_bbo = self.bid.is_some() && self.ask.is_some();
        if !has_live_bbo && self.last_mid_ts_us.is_none_or(|prev| close_time_us >= prev) {
            self.mid = Some(close_dec);
            self.last_mid_ts_us = Some(close_time_us);
        }
        if let Some(c) = close_dec.to_f64() {
            let h = high_dec
                .to_f64()
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(c)
                .max(c);
            let l = low_dec
                .to_f64()
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(c)
                .min(c);
            let clean_bar_tv = bar_turnover_usd.filter(|v| v.is_finite() && *v >= 0.0);
            if open_time_us > 0
                && open_time_us < close_time_us
                && (open_time_us / MINUTE_US) < (close_time_us / MINUTE_US)
            {
                // Attribute the confirmed kline's OHLC range and authoritative turnover to its
                // actual `[open_time, close_time)` interval bucket (deduplicating intra-minute trades),
                // and record the PIT-observed close price at `close_time` without duplicating turnover.
                self.record_timed_ohlcv(TimedOhlcvSample {
                    ts_us: open_time_us,
                    high_f64: h,
                    low_f64: l,
                    close_f64: c,
                    bar_turnover_usd: clean_bar_tv,
                    trade_turnover_usd: 0.0,
                    update_close: false,
                });
                self.record_timed_ohlcv(TimedOhlcvSample {
                    ts_us: close_time_us,
                    high_f64: c,
                    low_f64: c,
                    close_f64: c,
                    bar_turnover_usd: None,
                    trade_turnover_usd: 0.0,
                    update_close: true,
                });
            } else {
                self.record_timed_ohlcv(TimedOhlcvSample {
                    ts_us: close_time_us,
                    high_f64: h,
                    low_f64: l,
                    close_f64: c,
                    bar_turnover_usd: clean_bar_tv,
                    trade_turnover_usd: 0.0,
                    update_close: true,
                });
            }
        }
    }

    fn record_trade_price_and_qty(
        &mut self,
        trade_ts_us: Timestamp,
        px_dec: Decimal,
        qty_dec: Decimal,
    ) {
        if px_dec <= Decimal::ZERO {
            return;
        }
        let has_live_bbo = self.bid.is_some() && self.ask.is_some();
        if !has_live_bbo
            && self.mid.is_none()
            && self.last_mid_ts_us.is_none_or(|prev| trade_ts_us >= prev)
        {
            self.mid = Some(px_dec);
            self.last_mid_ts_us = Some(trade_ts_us);
        }
        if let Some(px) = px_dec.to_f64() {
            let qty = qty_dec
                .to_f64()
                .filter(|q| q.is_finite() && *q > 0.0)
                .unwrap_or(0.0);
            let trade_notional = px * qty;
            if self.minute_closes.is_empty() {
                self.record_timed_ohlcv(TimedOhlcvSample {
                    ts_us: trade_ts_us,
                    high_f64: px,
                    low_f64: px,
                    close_f64: px,
                    bar_turnover_usd: None,
                    trade_turnover_usd: trade_notional,
                    update_close: true,
                });
            } else if trade_notional > 0.0 {
                self.record_timed_ohlcv(TimedOhlcvSample {
                    ts_us: trade_ts_us,
                    high_f64: px,
                    low_f64: px,
                    close_f64: px,
                    bar_turnover_usd: None,
                    trade_turnover_usd: trade_notional,
                    update_close: false,
                });
            }
        }
    }

    fn record_timed_price(&mut self, ts_us: Timestamp, px_f64: f64) {
        self.record_timed_ohlcv(TimedOhlcvSample {
            ts_us,
            high_f64: px_f64,
            low_f64: px_f64,
            close_f64: px_f64,
            bar_turnover_usd: None,
            trade_turnover_usd: 0.0,
            update_close: true,
        });
    }

    fn record_timed_ohlcv(&mut self, obs: TimedOhlcvSample) {
        let TimedOhlcvSample {
            ts_us,
            high_f64,
            low_f64,
            close_f64,
            bar_turnover_usd,
            trade_turnover_usd,
            update_close,
        } = obs;
        if !close_f64.is_finite() || close_f64 <= 0.0 {
            return;
        }
        let hi = if high_f64.is_finite() && high_f64 > 0.0 {
            high_f64.max(close_f64)
        } else {
            close_f64
        };
        let lo = if low_f64.is_finite() && low_f64 > 0.0 {
            low_f64.min(close_f64)
        } else {
            close_f64
        };
        let clean_bar_tv = bar_turnover_usd.filter(|v| v.is_finite() && *v >= 0.0);
        let clean_trade_tv = if trade_turnover_usd.is_finite() && trade_turnover_usd > 0.0 {
            trade_turnover_usd
        } else {
            0.0
        };
        let min_bucket = ts_us / MINUTE_US;
        if let Some(last) = self.minute_closes.back_mut() {
            if min_bucket == last.bucket {
                last.high = last.high.max(hi);
                last.low = last.low.min(lo);
                if let Some(btv) = clean_bar_tv {
                    last.bar_turnover_usd = Some(btv);
                }
                last.trade_turnover_usd += clean_trade_tv;
                if update_close && (last.close.is_none() || ts_us >= last.ts_us) {
                    last.ts_us = ts_us;
                    last.close = Some(close_f64);
                }
                return;
            }
            if min_bucket > last.bucket {
                if self.minute_closes.len() >= MAX_MINUTE_CLOSE_LEN {
                    self.minute_closes.pop_front();
                }
                self.minute_closes.push_back(MinuteSample {
                    bucket: min_bucket,
                    ts_us,
                    high: hi,
                    low: lo,
                    close: update_close.then_some(close_f64),
                    bar_turnover_usd: clean_bar_tv,
                    trade_turnover_usd: clean_trade_tv,
                });
                return;
            }
        } else {
            self.minute_closes.push_back(MinuteSample {
                bucket: min_bucket,
                ts_us,
                high: hi,
                low: lo,
                close: update_close.then_some(close_f64),
                bar_turnover_usd: clean_bar_tv,
                trade_turnover_usd: clean_trade_tv,
            });
            return;
        }

        // Out-of-order historical sample for an earlier minute bucket: update in-place only if newer
        // within that earlier minute, or insert in sorted bucket order without disturbing newer buckets.
        let mut insert_idx = self.minute_closes.len();
        for (idx, sample) in self.minute_closes.iter_mut().enumerate().rev() {
            if sample.bucket == min_bucket {
                sample.high = sample.high.max(hi);
                sample.low = sample.low.min(lo);
                if let Some(btv) = clean_bar_tv {
                    sample.bar_turnover_usd = Some(btv);
                }
                sample.trade_turnover_usd += clean_trade_tv;
                if update_close && (sample.close.is_none() || ts_us >= sample.ts_us) {
                    sample.ts_us = ts_us;
                    sample.close = Some(close_f64);
                }
                return;
            }
            if sample.bucket < min_bucket {
                insert_idx = idx + 1;
                break;
            }
            insert_idx = idx;
        }
        if insert_idx == 0 && self.minute_closes.len() >= MAX_MINUTE_CLOSE_LEN {
            return;
        }
        self.minute_closes.insert(
            insert_idx,
            MinuteSample {
                bucket: min_bucket,
                ts_us,
                high: hi,
                low: lo,
                close: update_close.then_some(close_f64),
                bar_turnover_usd: clean_bar_tv,
                trade_turnover_usd: clean_trade_tv,
            },
        );
        while self.minute_closes.len() > MAX_MINUTE_CLOSE_LEN {
            self.minute_closes.pop_front();
        }
    }

    fn record_ticker_meta_event(&mut self, meta: &ports::TickerMetaEvent) {
        let ts_us = meta.timestamp;
        let hour_bucket = (ts_us / MINUTE_US) / HOUR_MINS;
        if let Some(oi) = meta.open_interest_usd.filter(|v| v.is_finite() && *v > 0.0) {
            upsert_hourly_scalar(&mut self.hourly_oi_usd, hour_bucket, oi);
        }
        if let Some(mk) = meta
            .mark_price
            .and_then(|p| p.0.to_f64())
            .filter(|v| v.is_finite() && *v > 0.0)
        {
            self.last_mark_px = Some(mk);
        }
        if let Some(ix) = meta
            .index_price
            .and_then(|p| p.0.to_f64())
            .filter(|v| v.is_finite() && *v > 0.0)
        {
            self.last_index_px = Some(ix);
        }
        if meta.mark_price.is_some() || meta.index_price.is_some() {
            if let (Some(mk), Some(ix)) = (self.last_mark_px, self.last_index_px) {
                if ix > 0.0 {
                    let prem_blackout = self.last_prem_ts_us.is_some_and(|prev_ts| {
                        ts_us > prev_ts && ts_us.saturating_sub(prev_ts) > 75 * MINUTE_US
                    });
                    if prem_blackout || self.premium_contiguous_since_hour.is_none() {
                        self.premium_contiguous_since_hour = Some(hour_bucket);
                    }
                    if self.last_prem_ts_us.is_none_or(|prev_ts| ts_us >= prev_ts) {
                        self.last_prem_ts_us = Some(ts_us);
                    }
                    let prem = (1e4 * (mk - ix) / ix).clamp(-150.0, 150.0);
                    upsert_hourly_scalar(&mut self.hourly_prem_bps, hour_bucket, prem);
                }
            }
        }

        if let Some(ih) = meta
            .funding_interval_hours
            .filter(|v| v.is_finite() && *v > 0.0 && *v <= 24.0)
        {
            self.funding_interval_hours = ih;
            self.has_explicit_funding_interval = true;
        }
        let new_fl_bps = meta
            .funding_rate
            .filter(|v| v.is_finite())
            .map(|fr| (fr * 1e4).clamp(-50.0, 50.0));
        let obs_blackout = self.last_funding_ts_us.is_some_and(|prev_ts| {
            ts_us > prev_ts && ts_us.saturating_sub(prev_ts) > 75 * MINUTE_US
        });
        let has_any_rate = self.last_funding_bps.is_some() || new_fl_bps.is_some();
        let ts_ms = ts_us / 1_000;
        let mut settled_bps = 0.0_f64;
        if let Some(nft) = meta.next_funding_time_ms.filter(|&v| v > 0) {
            if let Some(prev_nft) = self.last_next_funding_time_ms {
                if nft > prev_nft {
                    let dt_h = ((nft - prev_nft) as f64) / 3_600_000.0;
                    let single_contiguous_settlement = if self.has_explicit_funding_interval {
                        !obs_blackout && (dt_h - self.funding_interval_hours).abs() <= 0.25
                    } else {
                        !obs_blackout && (1.0..=24.0).contains(&dt_h)
                    };
                    if single_contiguous_settlement {
                        if !self.has_explicit_funding_interval {
                            self.funding_interval_hours = dt_h;
                            self.has_explicit_funding_interval = true;
                        }
                        settled_bps = self.last_funding_bps.or(new_fl_bps).unwrap_or(0.0);
                        if self.funding_contiguous_since_hour.is_none() && has_any_rate {
                            self.funding_contiguous_since_hour = Some(hour_bucket);
                        }
                    } else {
                        // Missed one or more intermediate settlements or reconnected across a gap:
                        // never fabricate missing settlements; restart the contiguous cumulative window here.
                        self.funding_contiguous_since_hour = has_any_rate.then_some(hour_bucket);
                    }
                    self.last_next_funding_time_ms = Some(nft);
                } else if ts_ms > prev_nft.saturating_add(15 * 60_000) {
                    self.funding_contiguous_since_hour = None;
                } else if obs_blackout {
                    self.funding_contiguous_since_hour = has_any_rate.then_some(hour_bucket);
                } else if self.funding_contiguous_since_hour.is_none() && has_any_rate {
                    self.funding_contiguous_since_hour = Some(hour_bucket);
                }
            } else {
                self.last_next_funding_time_ms = Some(nft);
                if has_any_rate && ts_ms <= nft.saturating_add(15 * 60_000) {
                    self.funding_contiguous_since_hour = Some(hour_bucket);
                }
            }
        } else if new_fl_bps.is_some() {
            if let Some(prev_nft) = self.last_next_funding_time_ms {
                if ts_ms > prev_nft.saturating_add(15 * 60_000) {
                    // Scheduled settlement passed without any new nextFundingTime update
                    self.funding_contiguous_since_hour = None;
                } else if obs_blackout {
                    self.funding_contiguous_since_hour = Some(hour_bucket);
                }
                // Otherwise: incremental partial delta updating `fundingRate` while previously
                // observed `nextFundingTime` remains valid and in the future -> preserve continuity.
            } else {
                self.funding_contiguous_since_hour = None;
            }
        }
        if (new_fl_bps.is_some() || meta.next_funding_time_ms.is_some())
            && self
                .last_funding_ts_us
                .is_none_or(|prev_ts| ts_us >= prev_ts)
        {
            self.last_funding_ts_us = Some(ts_us);
        }
        if let Some(fl_bps) = new_fl_bps {
            self.last_funding_bps = Some(fl_bps);
            self.record_funding(ts_us, fl_bps, settled_bps);
        } else if settled_bps != 0.0 {
            if let Some(prev_fl) = self.last_funding_bps {
                self.record_funding(ts_us, prev_fl, settled_bps);
            }
        }
    }

    fn record_funding(
        &mut self,
        ts_us: Timestamp,
        funding_last_bps: f64,
        settled_funding_bps: f64,
    ) {
        if !funding_last_bps.is_finite() {
            return;
        }
        let hour_bucket = (ts_us / MINUTE_US) / HOUR_MINS;
        let last_clamped = funding_last_bps.clamp(-50.0, 50.0);
        self.last_funding_bps = Some(last_clamped);
        let settled_clean = if settled_funding_bps.is_finite() {
            settled_funding_bps.clamp(-50.0, 50.0)
        } else {
            0.0
        };
        if let Some((last_h, fl, fb)) = self.hourly_funding.back_mut() {
            if *last_h == hour_bucket {
                *fl = last_clamped;
                *fb += settled_clean;
            } else if hour_bucket > *last_h {
                if self.hourly_funding.len() >= MAX_HOURLY_META_LEN {
                    self.hourly_funding.pop_front();
                }
                self.hourly_funding
                    .push_back((hour_bucket, last_clamped, settled_clean));
            }
        } else {
            self.hourly_funding
                .push_back((hour_bucket, last_clamped, settled_clean));
        }
    }

    fn current_fresh_price(&self, eval_min: Option<u64>) -> Option<(u64, f64)> {
        let (bucket, px) = self.minute_closes.iter().rev().find_map(|s| {
            let c = s.close?;
            (c.is_finite() && c > 0.0).then_some((s.bucket, c))
        })?;
        if let Some(ev) = eval_min {
            if ev < bucket || ev.saturating_sub(bucket) > MAX_BUCKET_STALENESS_MINS {
                return None;
            }
        }
        Some((bucket, px))
    }

    fn price_at_or_before_minute(&self, target_min: u64) -> Option<(u64, f64)> {
        for sample in self.minute_closes.iter().rev() {
            if sample.bucket <= target_min {
                let Some(px) = sample.close else {
                    continue;
                };
                if target_min.saturating_sub(sample.bucket) <= MAX_BUCKET_STALENESS_MINS
                    && px.is_finite()
                    && px > 0.0
                {
                    return Some((sample.bucket, px));
                }
                return None;
            }
        }
        None
    }

    fn log_return_bps(&self, eval_min: Option<u64>, hours_back: u64, clip_bps: f64) -> Option<f64> {
        let (cur_min, cur_px) = self.current_fresh_price(eval_min)?;
        let target_min = cur_min.checked_sub(hours_back.saturating_mul(HOUR_MINS))?;
        let (_, p0) = self.price_at_or_before_minute(target_min)?;
        if p0 <= 0.0 {
            return None;
        }
        Some((1e4 * (cur_px / p0).ln()).clamp(-clip_bps, clip_bps))
    }

    fn hourly_return_series(&self, eval_min: Option<u64>, window_hours: usize) -> Option<Vec<f64>> {
        let (cur_min, _) = self.current_fresh_price(eval_min)?;
        let mut hourly_pts = Vec::with_capacity(window_hours + 1);
        for step in 0..=(window_hours as u64) {
            let mins_back = step.saturating_mul(HOUR_MINS);
            let target_min = cur_min.checked_sub(mins_back)?;
            let (b, px) = self.price_at_or_before_minute(target_min)?;
            if hourly_pts.last().is_some_and(|&(prev_b, _)| b >= prev_b) {
                return None;
            }
            hourly_pts.push((b, px));
        }
        hourly_pts.reverse();
        let mut rets = Vec::with_capacity(window_hours);
        for pair in hourly_pts.windows(2) {
            let (b0, p0) = pair[0];
            let (b1, p1) = pair[1];
            let dt_hr = ((b1.saturating_sub(b0)).max(1) as f64) / 60.0;
            if p0 <= 0.0 || dt_hr <= 0.0 {
                return None;
            }
            rets.push((1e4 * (p1 - p0) / p0) / dt_hr.sqrt());
        }
        (rets.len() == window_hours).then_some(rets)
    }

    fn window_hi_lo_turnover(&self, cur_min: u64, hours_back: u64) -> (f64, f64, f64) {
        let lo_min = cur_min.saturating_sub(hours_back.saturating_mul(HOUR_MINS));
        let mut hi = f64::NEG_INFINITY;
        let mut lo = f64::INFINITY;
        let mut tv = 0.0_f64;
        for s in self.minute_closes.iter().rev() {
            if s.bucket > cur_min {
                continue;
            }
            if s.bucket < lo_min {
                break;
            }
            hi = hi.max(s.high);
            lo = lo.min(s.low);
            if s.bucket < cur_min {
                tv += s.effective_turnover_usd();
            }
        }
        (hi, lo, tv)
    }

    fn compute_r28_and_relational_raw_factors(
        &self,
        eval_min: Option<u64>,
        btc_r4: f64,
        btc_r24: f64,
        btc_r72: f64,
    ) -> Option<(u64, [f64; XS_FACTOR_SIGNAL_COUNT])> {
        let (cur_min, cur_px) = self.current_fresh_price(eval_min)?;
        let cur_hour = cur_min / HOUR_MINS;

        let r1 = self.log_return_bps(eval_min, 1, 1_000.0)?;
        let r4 = self.log_return_bps(eval_min, 4, 1_500.0)?;
        let r12 = self.log_return_bps(eval_min, 12, 2_000.0)?;
        let r24 = self.log_return_bps(eval_min, 24, 2_500.0)?;
        let r72 = self.log_return_bps(eval_min, 72, 3_500.0)?;
        let r168 = self.log_return_bps(eval_min, 168, 5_000.0).unwrap_or(r72);

        let rel_btc_4 = r4 - btc_r4;
        let rel_btc_24 = r24 - btc_r24;
        let rel_btc_72 = r72 - btc_r72;

        let rets72 = self.hourly_return_series(eval_min, RV_WINDOW_HOURS)?;
        let rv12 = (rets72[RV_WINDOW_HOURS - 12..]
            .iter()
            .map(|r| *r * *r)
            .sum::<f64>()
            / 12.0
            + 1e-6)
            .sqrt();
        let rv72 =
            (rets72.iter().map(|r| *r * *r).sum::<f64>() / (RV_WINDOW_HOURS as f64) + 1e-6).sqrt();
        let vol_ratio = (rv12 / rv72.max(1.0)).clamp(0.1, 5.0);

        let (hi4, lo4, tv4) = self.window_hi_lo_turnover(cur_min, 4);
        let hl_range_4 = if hi4.is_finite() && lo4.is_finite() && hi4 >= lo4 {
            (1e4 * (hi4 - lo4) / cur_px.max(1e-12)).clamp(0.0, 2_000.0)
        } else {
            0.0
        };
        let (hi24, lo24, tv24) = self.window_hi_lo_turnover(cur_min, 24);
        let close_pos_24 = if hi24.is_finite() && lo24.is_finite() && (hi24 - lo24) > 1e-12 {
            (2.0 * (cur_px - lo24) / (hi24 - lo24) - 1.0).clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let (_, _, tv72) = self.window_hi_lo_turnover(cur_min, 72);
        let log_tv24 = (1.0 + tv24.max(0.0)).ln();
        let tv_4_mean = tv4 / 4.0;
        let tv_72_mean = tv72 / 72.0;
        let tv_surge = (((tv_4_mean + 1.0) / (tv_72_mean + 1.0)).ln()).clamp(-4.0, 4.0);

        let fund_last_bps = self
            .hourly_funding
            .back()
            .map_or(0.0, |&(_, fl, _)| fl)
            .clamp(-50.0, 50.0);
        let mut fund_cum_24 = 0.0_f64;
        let mut fund_cum_72 = 0.0_f64;
        for &(h, _, fb) in self.hourly_funding.iter().rev() {
            if h > cur_hour {
                continue;
            }
            let age = cur_hour.saturating_sub(h);
            if age < 24 {
                fund_cum_24 += fb;
            }
            if age < 72 {
                fund_cum_72 += fb;
            } else {
                break;
            }
        }
        fund_cum_24 = fund_cum_24.clamp(-150.0, 150.0);
        fund_cum_72 = fund_cum_72.clamp(-400.0, 400.0);

        let prem_bps = lookup_hourly_fresh_at_or_before(&self.hourly_prem_bps, cur_hour, 12)
            .unwrap_or(0.0)
            .clamp(-150.0, 150.0);
        let mut prem_sum = 0.0_f64;
        let mut prem_cnt = 0_usize;
        for &(h, p) in self.hourly_prem_bps.iter().rev() {
            if h <= cur_hour && cur_hour.saturating_sub(h) < 24 {
                prem_sum += p;
                prem_cnt += 1;
            }
        }
        let prem_ma24 = if prem_cnt > 0 {
            prem_sum / (prem_cnt as f64)
        } else {
            prem_bps
        };
        let prem_diff24 = prem_bps - prem_ma24;

        let oi_now = lookup_hourly_fresh_at_or_before(&self.hourly_oi_usd, cur_hour, 1);
        let oi_log_ret = |hrs: u64, clip: f64| -> f64 {
            match (
                oi_now,
                cur_hour
                    .checked_sub(hrs)
                    .and_then(|th| lookup_hourly_fresh_at_or_before(&self.hourly_oi_usd, th, 1)),
            ) {
                (Some(o1), Some(o0)) if o1 > 0.0 && o0 > 0.0 => {
                    (1e4 * (o1 / o0).ln()).clamp(-clip, clip)
                }
                _ => 0.0,
            }
        };
        let oi_r4 = oi_log_ret(4, 1_500.0);
        let oi_r24 = oi_log_ret(24, 2_500.0);
        let oi_r72 = oi_log_ret(72, 3_500.0);
        let oi_x_ret24 =
            oi_r24.signum() * (1.0 + oi_r24.abs()).ln() * r24.signum() * (1.0 + r24.abs()).ln();

        // Cross-venue relational signals with strict 15-minute / 12-hour staleness checks
        let own_fund_h = fund_last_bps / self.funding_interval_hours.max(1.0);
        let xvenue_fund_spread = self
            .peer_venue
            .fresh_funding_bps_per_hour(cur_hour)
            .map_or(0.0, |pf| (own_fund_h - pf).clamp(-50.0, 50.0));
        let xvenue_price_dev = self
            .peer_venue
            .fresh_mid(cur_min)
            .map_or(0.0, |pm| (1e4 * (cur_px - pm) / pm).clamp(-200.0, 200.0));
        let spot_perp_basis = self
            .peer_venue
            .fresh_spot_mid(cur_min)
            .map_or(prem_bps, |sm| {
                (1e4 * (cur_px - sm) / sm).clamp(-300.0, 300.0)
            });
        let xvenue_lead_lag = self
            .peer_venue
            .return_bps(cur_min, 1)
            .map_or(0.0, |pr1| (pr1 - r1).clamp(-200.0, 200.0));
        let xvenue_liq_imb = self
            .peer_venue
            .fresh_turnover_24h_usd(cur_hour)
            .filter(|&ptv| (tv24 + ptv) > 1.0)
            .map_or(0.0, |ptv| ((tv24 - ptv) / (tv24 + ptv)).clamp(-1.0, 1.0));
        let fund_interval_mismatch = self.peer_venue.funding_interval_hours.map_or(0.0, |pih| {
            (self.funding_interval_hours - pih).abs().clamp(0.0, 24.0)
        });

        let mut out = [0.0_f64; XS_FACTOR_SIGNAL_COUNT];
        out[XsFactorSignal::LogRet1h.slot()] = r1;
        out[XsFactorSignal::LogRet4h.slot()] = r4;
        out[XsFactorSignal::LogRet12h.slot()] = r12;
        out[XsFactorSignal::LogRet24h.slot()] = r24;
        out[XsFactorSignal::LogRet72h.slot()] = r72;
        out[XsFactorSignal::LogRet168h.slot()] = r168;
        out[XsFactorSignal::RelBtc4h.slot()] = rel_btc_4;
        out[XsFactorSignal::RelBtc24h.slot()] = rel_btc_24;
        out[XsFactorSignal::RelBtc72h.slot()] = rel_btc_72;
        out[XsFactorSignal::Rv12h.slot()] = rv12;
        out[XsFactorSignal::Rv72h.slot()] = rv72;
        out[XsFactorSignal::VolRatio12To72.slot()] = vol_ratio;
        out[XsFactorSignal::HlRange4h.slot()] = hl_range_4;
        out[XsFactorSignal::ClosePos24h.slot()] = close_pos_24;
        out[XsFactorSignal::FundLastBps.slot()] = fund_last_bps;
        out[XsFactorSignal::FundCum24h.slot()] = fund_cum_24;
        out[XsFactorSignal::FundCum72h.slot()] = fund_cum_72;
        out[XsFactorSignal::PremBps.slot()] = prem_bps;
        out[XsFactorSignal::PremMa24h.slot()] = prem_ma24;
        out[XsFactorSignal::PremDiff24h.slot()] = prem_diff24;
        out[XsFactorSignal::OiRet4h.slot()] = oi_r4;
        out[XsFactorSignal::OiRet24h.slot()] = oi_r24;
        out[XsFactorSignal::OiRet72h.slot()] = oi_r72;
        out[XsFactorSignal::OiXRet24h.slot()] = oi_x_ret24;
        out[XsFactorSignal::LogTurnover24h.slot()] = log_tv24;
        out[XsFactorSignal::TurnoverSurge4To72.slot()] = tv_surge;
        out[XsFactorSignal::XVenueFundingSpreadBps.slot()] = xvenue_fund_spread;
        out[XsFactorSignal::XVenuePriceDevBps.slot()] = xvenue_price_dev;
        out[XsFactorSignal::SpotPerpBasisBps.slot()] = spot_perp_basis;
        out[XsFactorSignal::XVenueLeadLagBps.slot()] = xvenue_lead_lag;
        out[XsFactorSignal::XVenueLiqImbalance.slot()] = xvenue_liq_imb;
        out[XsFactorSignal::FundingIntervalMismatchHours.slot()] = fund_interval_mismatch;
        Some((cur_hour, out))
    }

    fn record_factor_snapshot(&mut self, hour_bucket: u64, snap: [f64; XS_FACTOR_SIGNAL_COUNT]) {
        if let Some((last_h, last_s)) = self.hourly_factor_history.back_mut() {
            if *last_h == hour_bucket {
                *last_s = snap;
            } else if hour_bucket > *last_h {
                self.hourly_factor_history.push_back((hour_bucket, snap));
            }
        } else {
            self.hourly_factor_history.push_back((hour_bucket, snap));
        }
        while self
            .hourly_factor_history
            .front()
            .is_some_and(|&(h, _)| hour_bucket.saturating_sub(h) > (TS_Z_WINDOW_HOURS as u64))
        {
            self.hourly_factor_history.pop_front();
        }
    }

    fn time_series_z_168h(&self, slot: usize, cur_hour: u64, current_val: f64) -> Option<f64> {
        if !current_val.is_finite() {
            return None;
        }
        let prior_needed = TS_Z_WINDOW_HOURS.saturating_sub(1);
        let min_prior_hour = cur_hour.checked_sub(prior_needed as u64)?;
        let mut prior_cnt = 0_usize;
        let mut sum = current_val;
        for &(h, ref arr) in &self.hourly_factor_history {
            if h >= min_prior_hour && h < cur_hour {
                let v = arr[slot];
                if !v.is_finite() {
                    return None;
                }
                sum += v;
                prior_cnt += 1;
            }
        }
        if prior_cnt < prior_needed {
            return None;
        }
        let total_cnt = TS_Z_WINDOW_HOURS as f64;
        let mean = sum / total_cnt;
        let d_cur = current_val - mean;
        let mut var_sum = d_cur * d_cur;
        for &(h, ref arr) in &self.hourly_factor_history {
            if h >= min_prior_hour && h < cur_hour {
                let d = arr[slot] - mean;
                var_sum += d * d;
            }
        }
        let sd = (var_sum / total_cnt).sqrt();
        Some(((current_val - mean) / sd.max(1e-4)).clamp(-4.0, 4.0))
    }

    fn horizon_return_bps(&self, eval_min: Option<u64>, hours_back: u64) -> Option<f64> {
        let (cur_min, cur_px) = self.current_fresh_price(eval_min)?;
        let required_mins = hours_back.saturating_mul(60);
        let target_min = cur_min.checked_sub(required_mins)?;
        let (_, p0) = self.price_at_or_before_minute(target_min)?;
        Some(1e4 * (cur_px - p0) / p0)
    }

    fn realized_vol_bps(&self, eval_min: Option<u64>) -> Option<f64> {
        let (cur_min, _) = self.current_fresh_price(eval_min)?;
        let mut hourly_pts = Vec::with_capacity(RV_WINDOW_HOURS + 1);
        for step in 0..=(RV_WINDOW_HOURS as u64) {
            let mins_back = step.saturating_mul(60);
            let target_min = cur_min.checked_sub(mins_back)?;
            let (b, px) = self.price_at_or_before_minute(target_min)?;
            if hourly_pts.last().is_some_and(|&(prev_b, _)| b >= prev_b) {
                return None;
            }
            hourly_pts.push((b, px));
        }
        hourly_pts.reverse();
        let mut rets = Vec::with_capacity(RV_WINDOW_HOURS);
        for pair in hourly_pts.windows(2) {
            let (b0, p0) = pair[0];
            let (b1, p1) = pair[1];
            let dt_hr = ((b1.saturating_sub(b0)).max(1) as f64) / 60.0;
            if p0 <= 0.0 || dt_hr <= 0.0 {
                return None;
            }
            rets.push((1e4 * (p1 - p0) / p0) / dt_hr.sqrt());
        }
        if rets.len() < RV_WINDOW_HOURS {
            return None;
        }
        let mean = rets.iter().sum::<f64>() / (rets.len() as f64);
        let var = rets
            .iter()
            .map(|r| {
                let d = *r - mean;
                d * d
            })
            .sum::<f64>()
            / ((rets.len() - 1) as f64);
        Some(var.sqrt().max(12.0))
    }

    fn spread_bps(&self) -> Option<f64> {
        match (self.bid, self.ask, self.mid) {
            (Some(b), Some(a), Some(m)) if b > Decimal::ZERO && m > Decimal::ZERO && a >= b => {
                Some(((a - b) / m).to_f64()? * 1e4)
            }
            _ => None,
        }
    }

    fn has_fresh_oi_lookback(&self, cur_hour: u64, hours_back: u64) -> bool {
        let fresh_now = lookup_hourly_fresh_at_or_before(&self.hourly_oi_usd, cur_hour, 1)
            .is_some_and(|o| o > 0.0);
        let has_past = cur_hour
            .checked_sub(hours_back)
            .and_then(|th| lookup_hourly_fresh_at_or_before(&self.hourly_oi_usd, th, 1))
            .is_some_and(|o0| o0 > 0.0);
        fresh_now && has_past
    }

    fn has_fresh_funding_lookback(&self, cur_hour: u64, hours_back: u64) -> bool {
        let max_tail_age_hours = if hours_back == 0 { 12 } else { 1 };
        let fresh_now = self.hourly_funding.back().is_some_and(|&(h, _, _)| {
            cur_hour >= h && cur_hour.saturating_sub(h) <= max_tail_age_hours
        });
        let has_window = hours_back == 0
            || (cur_hour.checked_sub(hours_back).is_some_and(|th| {
                self.hourly_funding
                    .front()
                    .is_some_and(|&(h0, _, _)| h0 <= th)
            }) && self.funding_contiguous_since_hour.is_some_and(|start_h| {
                cur_hour >= start_h && cur_hour.saturating_sub(start_h) >= hours_back
            }));
        fresh_now && has_window
    }

    fn has_fresh_premium_lookback(&self, cur_hour: u64, hours_back: u64) -> bool {
        let max_tail_age_hours = if hours_back == 0 { 12 } else { 1 };
        let fresh_now = self.hourly_prem_bps.back().is_some_and(|&(h, _)| {
            cur_hour >= h && cur_hour.saturating_sub(h) <= max_tail_age_hours
        });
        let has_window = hours_back == 0
            || (cur_hour.checked_sub(hours_back).is_some_and(|th| {
                self.hourly_prem_bps
                    .front()
                    .is_some_and(|&(h0, _)| h0 <= th)
            }) && self.premium_contiguous_since_hour.is_some_and(|start_h| {
                cur_hour >= start_h && cur_hour.saturating_sub(start_h) >= hours_back
            }));
        fresh_now && has_window
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct XsFeatureStreamRequirements {
    ret_168h: bool,
    btc_benchmark: bool,
    oi_ret_4h: bool,
    oi_ret_24h: bool,
    oi_ret_72h: bool,
    funding_max_lookback_hours: Option<u64>,
    premium_max_lookback_hours: Option<u64>,
    peer_price: bool,
    peer_spot: bool,
    peer_funding: bool,
    peer_lead_lag: bool,
    peer_liquidity: bool,
    peer_interval: bool,
}

impl XsFeatureStreamRequirements {
    fn from_features(features: &[XsRuntimeFeature]) -> Self {
        let mut reqs = Self::default();
        for f in features {
            if let XsRuntimeFeature::Factor { signal, .. } = f {
                match signal {
                    XsFactorSignal::LogRet168h => reqs.ret_168h = true,
                    XsFactorSignal::RelBtc4h
                    | XsFactorSignal::RelBtc24h
                    | XsFactorSignal::RelBtc72h => reqs.btc_benchmark = true,
                    XsFactorSignal::OiRet4h => reqs.oi_ret_4h = true,
                    XsFactorSignal::OiRet24h | XsFactorSignal::OiXRet24h => reqs.oi_ret_24h = true,
                    XsFactorSignal::OiRet72h => reqs.oi_ret_72h = true,
                    XsFactorSignal::FundLastBps => {
                        reqs.funding_max_lookback_hours =
                            Some(reqs.funding_max_lookback_hours.unwrap_or(0));
                    }
                    XsFactorSignal::FundCum24h => {
                        reqs.funding_max_lookback_hours =
                            Some(reqs.funding_max_lookback_hours.unwrap_or(0).max(24));
                    }
                    XsFactorSignal::FundCum72h => {
                        reqs.funding_max_lookback_hours =
                            Some(reqs.funding_max_lookback_hours.unwrap_or(0).max(72));
                    }
                    XsFactorSignal::PremBps => {
                        reqs.premium_max_lookback_hours =
                            Some(reqs.premium_max_lookback_hours.unwrap_or(0));
                    }
                    XsFactorSignal::PremMa24h | XsFactorSignal::PremDiff24h => {
                        reqs.premium_max_lookback_hours =
                            Some(reqs.premium_max_lookback_hours.unwrap_or(0).max(24));
                    }
                    XsFactorSignal::XVenueFundingSpreadBps => {
                        reqs.funding_max_lookback_hours =
                            Some(reqs.funding_max_lookback_hours.unwrap_or(0));
                        reqs.peer_funding = true;
                    }
                    XsFactorSignal::XVenuePriceDevBps => reqs.peer_price = true,
                    XsFactorSignal::SpotPerpBasisBps => reqs.peer_spot = true,
                    XsFactorSignal::XVenueLeadLagBps => reqs.peer_lead_lag = true,
                    XsFactorSignal::XVenueLiqImbalance => reqs.peer_liquidity = true,
                    XsFactorSignal::FundingIntervalMismatchHours => reqs.peer_interval = true,
                    _ => {}
                }
            }
        }
        reqs
    }
}

pub struct XsPolicyShadowStrategy {
    name: String,
    policy: FrozenXsAllocatorPolicyV1,
    prepared_policy: PreparedXsAllocatorPolicyV1,
    parsed_features: Vec<XsRuntimeFeature>,
    uses_extended_factors: bool,
    stream_reqs: XsFeatureStreamRequirements,
    last_factor_snapshot_hour: Option<u64>,
    last_factor_snapshot_min: Option<u64>,
    states: Vec<SymbolMarketState>,
    index_by_symbol: HashMap<Symbol, usize>,
    btc_index: Option<usize>,
    initial_equity_usd: f64,
    target_venue: VenueId,
    cross_spread: bool,
    max_symbol_exposure: f64,
    max_order_notional: f64,
    max_portfolio_notional: Option<f64>,
    max_order_quantity: Option<Decimal>,
    max_position_quantity: Option<Decimal>,
    last_rebalance_ts_us: Option<Timestamp>,
    open_orders: HashMap<OrderId, Symbol>,
    canceling_orders: HashSet<OrderId>,
    rebalance_awaiting_cancels: bool,
    capacity_release_pending: Option<(Timestamp, Decimal, Decimal)>,
    last_reduce_only_intents: HashSet<(Symbol, bool, Decimal)>,
    pending_cancels: Vec<OrderId>,
}

impl XsPolicyShadowStrategy {
    pub fn new(init: XsPolicyStrategyInit) -> HftResult<Self> {
        let prepared_policy = init
            .policy
            .prepare()
            .map_err(|err| HftError::Config(format!("invalid XsPolicy bundle: {err}")))?;
        let parsed_features = prepared_policy.parsed_features().to_vec();
        let uses_extended_factors = parsed_features
            .iter()
            .any(|f| matches!(f, XsRuntimeFeature::Factor { .. }));
        let stream_reqs = XsFeatureStreamRequirements::from_features(&parsed_features);
        if init.precisions.len() < 2 {
            return Err(HftError::Config(
                "XsPolicy requires at least 2 symbols".to_string(),
            ));
        }
        let mut index_by_symbol = HashMap::with_capacity(init.precisions.len());
        let mut states = Vec::with_capacity(init.precisions.len());
        for (idx, prec) in init.precisions.into_iter().enumerate() {
            let sym = Symbol::new(&prec.symbol);
            if index_by_symbol.insert(sym, idx).is_some() {
                return Err(HftError::Config(
                    "duplicate symbol in XsPolicy precisions".to_string(),
                ));
            }
            states.push(SymbolMarketState::new(prec)?);
        }
        let btc_index = index_by_symbol.get(&Symbol::new("BTCUSDT")).copied();
        let needs_btc = stream_reqs.btc_benchmark
            || init
                .policy
                .optimizer
                .btc_beta_risk_multiplier
                .is_some_and(|m| m > 0.0);
        if needs_btc && btc_index.is_none() {
            return Err(HftError::Config(
                "XsPolicy requesting BTC-relative features or BTC-beta covariance requires BTCUSDT in universe"
                    .to_string(),
            ));
        }
        let fallback_eq = init.initial_equity_usd.max(1.0);
        let max_symbol_exposure = init
            .max_symbol_exposure
            .to_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(fallback_eq);
        let max_order_notional = init
            .max_order_notional
            .to_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(max_symbol_exposure);
        let max_portfolio_notional = match init.max_portfolio_notional {
            Some(cap) => {
                let val = cap
                    .to_f64()
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .ok_or_else(|| {
                        HftError::Config("invalid XsPolicy max_portfolio_notional".to_string())
                    })?;
                Some(val)
            }
            None => None,
        };
        let max_order_quantity = match init.max_order_quantity {
            Some(qty_cap) => {
                if qty_cap <= Decimal::ZERO {
                    return Err(HftError::Config(
                        "invalid XsPolicy max_order_quantity".to_string(),
                    ));
                }
                Some(qty_cap)
            }
            None => None,
        };
        let max_position_quantity = match init.max_position_quantity {
            Some(pos_cap) if pos_cap > Decimal::ZERO => Some(pos_cap),
            Some(_) => {
                return Err(HftError::Config(
                    "invalid XsPolicy max_position_quantity".to_string(),
                ));
            }
            None => None,
        };
        Ok(Self {
            name: init.name,
            policy: init.policy,
            prepared_policy,
            parsed_features,
            uses_extended_factors,
            stream_reqs,
            last_factor_snapshot_hour: None,
            last_factor_snapshot_min: None,
            states,
            index_by_symbol,
            btc_index,
            initial_equity_usd: fallback_eq,
            target_venue: init.target_venue,
            cross_spread: init.cross_spread,
            max_symbol_exposure,
            max_order_notional,
            max_portfolio_notional,
            max_order_quantity,
            max_position_quantity,
            last_rebalance_ts_us: None,
            open_orders: HashMap::new(),
            canceling_orders: HashSet::new(),
            rebalance_awaiting_cancels: false,
            capacity_release_pending: None,
            last_reduce_only_intents: HashSet::new(),
            pending_cancels: Vec::new(),
        })
    }

    fn are_required_streams_ready(&self, eval_min: Option<u64>) -> bool {
        let reqs = self.stream_reqs;
        if reqs.btc_benchmark {
            let Some(bi) = self.btc_index else {
                return false;
            };
            if self.states[bi]
                .log_return_bps(eval_min, 4, 1_500.0)
                .is_none()
                || self.states[bi]
                    .log_return_bps(eval_min, 24, 2_500.0)
                    .is_none()
                || self.states[bi]
                    .log_return_bps(eval_min, 72, 3_500.0)
                    .is_none()
            {
                return false;
            }
        }
        for st in &self.states {
            let Some((cur_min, _)) = st.current_fresh_price(eval_min) else {
                return false;
            };
            let cur_hour = cur_min / HOUR_MINS;
            if reqs.ret_168h && st.log_return_bps(eval_min, 168, 5_000.0).is_none() {
                return false;
            }
            if reqs.oi_ret_4h && !st.has_fresh_oi_lookback(cur_hour, 4) {
                return false;
            }
            if reqs.oi_ret_24h && !st.has_fresh_oi_lookback(cur_hour, 24) {
                return false;
            }
            if reqs.oi_ret_72h && !st.has_fresh_oi_lookback(cur_hour, 72) {
                return false;
            }
            if reqs
                .funding_max_lookback_hours
                .is_some_and(|fund_hrs| !st.has_fresh_funding_lookback(cur_hour, fund_hrs))
            {
                return false;
            }
            if reqs
                .premium_max_lookback_hours
                .is_some_and(|prem_hrs| !st.has_fresh_premium_lookback(cur_hour, prem_hrs))
            {
                return false;
            }
            if reqs.peer_price && st.peer_venue.fresh_mid(cur_min).is_none() {
                return false;
            }
            if reqs.peer_spot && st.peer_venue.fresh_spot_mid(cur_min).is_none() {
                return false;
            }
            if reqs.peer_funding
                && (!st.has_explicit_funding_interval
                    || st.peer_venue.fresh_funding_bps_per_hour(cur_hour).is_none())
            {
                return false;
            }
            if reqs.peer_lead_lag && st.peer_venue.return_bps(cur_min, 1).is_none() {
                return false;
            }
            if reqs.peer_liquidity && st.peer_venue.fresh_turnover_24h_usd(cur_hour).is_none() {
                return false;
            }
            if reqs.peer_interval
                && (!st.has_explicit_funding_interval
                    || st.peer_venue.funding_interval_hours.is_none())
            {
                return false;
            }
        }
        true
    }

    fn maybe_refresh_hourly_factor_snapshots(
        &mut self,
        eval_min: u64,
        allow_same_min_refresh: bool,
    ) {
        if !self.uses_extended_factors {
            return;
        }
        if self
            .last_factor_snapshot_min
            .is_some_and(|prev| eval_min < prev)
        {
            return;
        }
        let target_hour = eval_min / HOUR_MINS;
        let is_new_hour = self
            .last_factor_snapshot_hour
            .is_none_or(|prev_h| target_hour > prev_h);
        let is_same_min_update = allow_same_min_refresh
            && self.last_factor_snapshot_hour == Some(target_hour)
            && self.last_factor_snapshot_min == Some(eval_min);
        if !is_new_hour && !is_same_min_update {
            return;
        }
        if !self.states.iter().all(|st| {
            st.current_fresh_price(Some(eval_min))
                .is_some_and(|(cm, _)| cm / HOUR_MINS == target_hour)
        }) {
            return;
        }
        if !self.are_required_streams_ready(Some(eval_min)) {
            return;
        }
        let (btc_r4, btc_r24, btc_r72) = match self.btc_index {
            Some(bi) => {
                let (Some(r4), Some(r24), Some(r72)) = (
                    self.states[bi].log_return_bps(Some(eval_min), 4, 1_500.0),
                    self.states[bi].log_return_bps(Some(eval_min), 24, 2_500.0),
                    self.states[bi].log_return_bps(Some(eval_min), 72, 3_500.0),
                ) else {
                    return;
                };
                (r4, r24, r72)
            }
            None => (0.0, 0.0, 0.0),
        };
        let mut snaps = Vec::with_capacity(self.states.len());
        for st in &self.states {
            let Some((cur_hour, snap)) =
                st.compute_r28_and_relational_raw_factors(Some(eval_min), btc_r4, btc_r24, btc_r72)
            else {
                return;
            };
            if cur_hour != target_hour {
                return;
            }
            snaps.push((cur_hour, snap));
        }
        for (st, (cur_hour, snap)) in self.states.iter_mut().zip(snaps) {
            st.record_factor_snapshot(cur_hour, snap);
        }
        self.last_factor_snapshot_hour = Some(target_hour);
        self.last_factor_snapshot_min = Some(eval_min);
    }

    fn compute_rolling_btc_betas(&self, eval_min: Option<u64>) -> Vec<f64> {
        let n_syms = self.states.len();
        let Some(btc_idx) = self.btc_index else {
            return vec![1.0; n_syms];
        };
        let Some(btc_rets) = self.states[btc_idx].hourly_return_series(eval_min, RV_WINDOW_HOURS)
        else {
            return vec![1.0; n_syms];
        };
        let m = btc_rets.len() as f64;
        let btc_mean = btc_rets.iter().sum::<f64>() / m;
        let btc_var = btc_rets
            .iter()
            .map(|r| {
                let d = *r - btc_mean;
                d * d
            })
            .sum::<f64>()
            / m;
        if btc_var <= 1e-9 {
            return vec![1.0; n_syms];
        }
        let mut betas = Vec::with_capacity(n_syms);
        for (si, st) in self.states.iter().enumerate() {
            if si == btc_idx {
                betas.push(1.0);
                continue;
            }
            if let Some(rets) = st.hourly_return_series(eval_min, RV_WINDOW_HOURS) {
                let mean = rets.iter().sum::<f64>() / m;
                let cov = rets
                    .iter()
                    .zip(btc_rets.iter())
                    .map(|(r, br)| (*r - mean) * (*br - btc_mean))
                    .sum::<f64>()
                    / m;
                betas.push((cov / btc_var).clamp(-3.0, 3.0));
            } else {
                betas.push(1.0);
            }
        }
        betas
    }

    fn effective_equity_usd(&self, account: &AccountView) -> f64 {
        let acct_eq = account.equity().to_f64().unwrap_or(0.0);
        if acct_eq.is_finite() && acct_eq > 1.0 {
            acct_eq
        } else {
            self.initial_equity_usd
        }
    }

    fn build_cross_sectional_features(
        &mut self,
        eval_min: Option<u64>,
        rv_bps: &[f64],
    ) -> Option<Vec<Vec<f64>>> {
        let n_syms = self.states.len();
        let n_feats = self.parsed_features.len();
        let mut matrix = vec![vec![0.0_f64; n_feats]; n_syms];

        let mut ext_raw_by_sym: Vec<[f64; XS_FACTOR_SIGNAL_COUNT]> = Vec::new();
        let mut ext_hours_by_sym: Vec<u64> = Vec::new();
        if self.uses_extended_factors {
            if !self.are_required_streams_ready(eval_min) {
                return None;
            }
            let (btc_r4, btc_r24, btc_r72) = match self.btc_index {
                Some(bi) => (
                    self.states[bi].log_return_bps(eval_min, 4, 1_500.0)?,
                    self.states[bi].log_return_bps(eval_min, 24, 2_500.0)?,
                    self.states[bi].log_return_bps(eval_min, 72, 3_500.0)?,
                ),
                None => (0.0, 0.0, 0.0),
            };
            ext_raw_by_sym.reserve(n_syms);
            ext_hours_by_sym.reserve(n_syms);
            for st in &self.states {
                let (cur_hour, snap) =
                    st.compute_r28_and_relational_raw_factors(eval_min, btc_r4, btc_r24, btc_r72)?;
                ext_hours_by_sym.push(cur_hour);
                ext_raw_by_sym.push(snap);
            }
        }

        for (fi, &spec) in self.parsed_features.iter().enumerate() {
            if let XsRuntimeFeature::Factor { norm, signal } = spec {
                let slot = signal.slot();
                let raw_col: Vec<f64> = ext_raw_by_sym.iter().map(|arr| arr[slot]).collect();
                match norm {
                    XsFeatureNorm::CrossSectionalRobustZ => {
                        let zs = cross_sectional_robust_z_slice(&raw_col);
                        for (si, &z) in zs.iter().enumerate() {
                            matrix[si][fi] = z;
                        }
                    }
                    XsFeatureNorm::TimeSeriesZ168h => {
                        for (si, st) in self.states.iter().enumerate() {
                            matrix[si][fi] =
                                st.time_series_z_168h(slot, ext_hours_by_sym[si], raw_col[si])?;
                        }
                    }
                    XsFeatureNorm::RawClipped => {
                        for (si, &v) in raw_col.iter().enumerate() {
                            matrix[si][fi] = if v.is_finite() {
                                v.clamp(-10_000.0, 10_000.0)
                            } else {
                                0.0
                            };
                        }
                    }
                }
                continue;
            }
            let mut raw_col = vec![0.0_f64; n_syms];
            let is_cs = matches!(
                spec,
                XsRuntimeFeature::CsRet1h
                    | XsRuntimeFeature::CsRet4h
                    | XsRuntimeFeature::CsRet12h
                    | XsRuntimeFeature::CsRet24h
                    | XsRuntimeFeature::CsRet72h
            );
            for (si, st) in self.states.iter().enumerate() {
                let rv = rv_bps[si].max(12.0);
                raw_col[si] = match spec {
                    XsRuntimeFeature::CsRet1h | XsRuntimeFeature::TsRet1h => {
                        st.horizon_return_bps(eval_min, 1)? / rv
                    }
                    XsRuntimeFeature::CsRet4h | XsRuntimeFeature::TsRet4h => {
                        st.horizon_return_bps(eval_min, 4)? / rv
                    }
                    XsRuntimeFeature::CsRet12h | XsRuntimeFeature::TsRet12h => {
                        st.horizon_return_bps(eval_min, 12)? / rv
                    }
                    XsRuntimeFeature::CsRet24h | XsRuntimeFeature::TsRet24h => {
                        st.horizon_return_bps(eval_min, 24)? / rv
                    }
                    XsRuntimeFeature::CsRet72h | XsRuntimeFeature::TsRet72h => {
                        st.horizon_return_bps(eval_min, 72)? / rv
                    }
                    XsRuntimeFeature::Rv72hBps => rv,
                    XsRuntimeFeature::SpreadBps => st.spread_bps()?,
                    XsRuntimeFeature::Factor { .. } => 0.0,
                };
            }
            if is_cs && n_syms > 1 {
                let mean = raw_col.iter().sum::<f64>() / (n_syms as f64);
                let var = raw_col
                    .iter()
                    .map(|v| {
                        let d = *v - mean;
                        d * d
                    })
                    .sum::<f64>()
                    / (n_syms as f64);
                let sd = var.sqrt();
                for (si, &v) in raw_col.iter().enumerate() {
                    let z = if sd > 1e-6 { (v - mean) / sd } else { 0.0 };
                    matrix[si][fi] = z.clamp(-4.0, 4.0);
                }
            } else if matches!(
                spec,
                XsRuntimeFeature::Rv72hBps | XsRuntimeFeature::SpreadBps
            ) {
                for (si, &v) in raw_col.iter().enumerate() {
                    matrix[si][fi] = v.clamp(0.0, 10_000.0);
                }
            } else {
                for (si, &v) in raw_col.iter().enumerate() {
                    matrix[si][fi] = v.clamp(-4.0, 4.0);
                }
            }
        }
        Some(matrix)
    }

    fn quantize_step_floor_decimal(raw_qty: Decimal, step: Decimal) -> Decimal {
        if raw_qty <= Decimal::ZERO || step <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        (raw_qty / step).floor() * step
    }

    fn quantize_price_decimal(
        raw_px: Decimal,
        tick: Decimal,
        is_buy: bool,
        cross_spread: bool,
    ) -> Option<Price> {
        if raw_px <= Decimal::ZERO || tick <= Decimal::ZERO {
            return None;
        }
        let round_down = if cross_spread { !is_buy } else { is_buy };
        let ticks = if round_down {
            (raw_px / tick).floor()
        } else {
            (raw_px / tick).ceil()
        };
        let px = (ticks * tick).max(tick);
        Some(Price(px.normalize()))
    }

    fn queue_all_open_order_cancels(&mut self) {
        for oid in self.open_orders.keys() {
            if self.canceling_orders.insert(oid.clone()) {
                self.pending_cancels.push(oid.clone());
            }
        }
    }

    fn active_busy_symbols(&self, ledger: Option<&dyn LedgerReadView>) -> HashSet<Symbol> {
        let mut busy: HashSet<Symbol> = self.open_orders.values().cloned().collect();
        if let Some(lview) = ledger {
            for st in &self.states {
                if lview.has_open_order_for_strategy_symbol(&self.name, &st.symbol) {
                    busy.insert(st.symbol.clone());
                }
            }
        }
        busy
    }

    fn latest_known_timestamp(&self) -> Option<Timestamp> {
        let mut latest: Option<Timestamp> = self.last_rebalance_ts_us;
        for st in &self.states {
            if let Some(ts) = st.last_mid_ts_us {
                latest = Some(latest.map_or(ts, |cur| cur.max(ts)));
            }
            if let Some(ts) = st
                .minute_closes
                .iter()
                .rev()
                .find_map(|s| s.close.map(|_| s.ts_us))
            {
                latest = Some(latest.map_or(ts, |cur| cur.max(ts)));
            }
        }
        latest
    }

    fn compute_full_portfolio_orders(
        &mut self,
        eval_min: Option<u64>,
        account: &AccountView,
    ) -> Option<Vec<OrderIntent>> {
        if self.states.iter().any(|st| st.mid.is_none()) {
            return None;
        }
        let mut rv_bps = Vec::with_capacity(self.states.len());
        for st in &self.states {
            rv_bps.push(st.realized_vol_bps(eval_min)?);
        }
        let features = self.build_cross_sectional_features(eval_min, &rv_bps)?;

        let equity_usd = self.effective_equity_usd(account);
        let mut current_weights = Vec::with_capacity(self.states.len());
        let mut current_notionals = Vec::with_capacity(self.states.len());
        let mut per_sym_qty_weight_caps = Vec::with_capacity(self.states.len());
        let mut per_sym_pos_weight_bounds = Vec::with_capacity(self.states.len());

        for st in &self.states {
            let mid_dec = st.mid.filter(|d| *d > Decimal::ZERO)?;
            let mid = st.mid_f64()?;
            let pos_qty_dec = account
                .positions
                .get(&st.symbol)
                .map(|p| p.quantity.0)
                .unwrap_or(Decimal::ZERO);
            let pos_qty = pos_qty_dec.to_f64().unwrap_or(0.0);
            let cur_notional = pos_qty * mid;
            let cur_w = if equity_usd > 0.0 {
                cur_notional / equity_usd
            } else {
                0.0
            };
            current_weights.push(cur_w);
            current_notionals.push(cur_notional);

            let buy_ref = if self.cross_spread {
                st.ask.unwrap_or(mid_dec)
            } else {
                st.bid.unwrap_or(mid_dec)
            };
            let sell_ref = if self.cross_spread {
                st.bid.unwrap_or(mid_dec)
            } else {
                st.ask.unwrap_or(mid_dec)
            };
            let buy_px =
                Self::quantize_price_decimal(buy_ref, st.tick_dec, true, self.cross_spread)
                    .map(|p| p.0)
                    .unwrap_or(mid_dec);
            let sell_px =
                Self::quantize_price_decimal(sell_ref, st.tick_dec, false, self.cross_spread)
                    .map(|p| p.0)
                    .unwrap_or(mid_dec);
            let min_exec_px = buy_px.min(sell_px);

            if let (Some(max_qty), true) = (self.max_order_quantity, equity_usd > 0.0) {
                let max_notional_from_qty = (max_qty * min_exec_px)
                    .to_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or(0.0);
                per_sym_qty_weight_caps.push(max_notional_from_qty / equity_usd);
            }
            if let (Some(max_pos_qty), true) = (self.max_position_quantity, equity_usd > 0.0) {
                let ub_notional = if pos_qty_dec > max_pos_qty {
                    (max_pos_qty * mid_dec).to_f64().unwrap_or(0.0)
                } else if pos_qty_dec >= Decimal::ZERO {
                    cur_notional
                        + ((max_pos_qty - pos_qty_dec) * buy_px)
                            .to_f64()
                            .unwrap_or(0.0)
                } else {
                    (max_pos_qty * buy_px).to_f64().unwrap_or(0.0)
                };
                let lb_notional = if pos_qty_dec < -max_pos_qty {
                    -(max_pos_qty * mid_dec).to_f64().unwrap_or(0.0)
                } else if pos_qty_dec <= Decimal::ZERO {
                    cur_notional
                        - ((max_pos_qty - pos_qty_dec.abs()) * sell_px)
                            .to_f64()
                            .unwrap_or(0.0)
                } else {
                    -(max_pos_qty * sell_px).to_f64().unwrap_or(0.0)
                };
                per_sym_pos_weight_bounds
                    .push((lb_notional / equity_usd, ub_notional / equity_usd));
            }
        }

        let scores = self
            .prepared_policy
            .predict_blended_scores(&features)
            .ok()?;
        let runtime_caps = (equity_usd > 0.0).then(|| XsRuntimeExposureCaps {
            max_symbol_weight_cap: self.max_symbol_exposure / equity_usd,
            max_order_weight_delta_cap: self.max_order_notional / equity_usd,
            max_gross_leverage_cap: self
                .max_portfolio_notional
                .map_or(self.policy.optimizer.max_gross_leverage, |cap| {
                    cap / equity_usd
                }),
            per_symbol_order_weight_delta_caps: self
                .max_order_quantity
                .is_some()
                .then_some(per_sym_qty_weight_caps.as_slice()),
            per_symbol_weight_bounds: self
                .max_position_quantity
                .is_some()
                .then_some(per_sym_pos_weight_bounds.as_slice()),
        });
        let uses_friction = self.policy.optimizer.btc_beta_risk_multiplier.is_some()
            || self.policy.optimizer.spread_cost_multiplier.is_some()
            || self.policy.optimizer.impact_bps_at_unit_turnover.is_some();
        let live_spreads: Vec<f64> = if uses_friction {
            self.states
                .iter()
                .map(|st| st.spread_bps().unwrap_or(0.0))
                .collect()
        } else {
            Vec::new()
        };
        let live_betas: Vec<f64> = if self
            .policy
            .optimizer
            .btc_beta_risk_multiplier
            .is_some_and(|m| m > 0.0)
        {
            self.compute_rolling_btc_betas(eval_min)
        } else {
            Vec::new()
        };
        let market_rv = self.btc_index.and_then(|bi| rv_bps.get(bi).copied());
        let friction_ctx = uses_friction.then(|| XsRuntimeMarketFriction {
            symbol_spread_bps: (!live_spreads.is_empty()).then_some(live_spreads.as_slice()),
            symbol_btc_betas: (!live_betas.is_empty()).then_some(live_betas.as_slice()),
            market_rv_bps: market_rv,
        });
        let decision = self
            .policy
            .optimize_target_weights_with_market_context(
                &scores,
                &rv_bps,
                &current_weights,
                runtime_caps,
                friction_ctx,
            )
            .ok()?;

        self.last_reduce_only_intents.clear();
        let mut intents = Vec::new();
        for (idx, st) in self.states.iter().enumerate() {
            let Some(mid_dec) = st.mid.filter(|d| *d > Decimal::ZERO) else {
                continue;
            };
            // Jointly enforced inside optimize_target_weights_with_caps; clamp trims only f64 ULP dust.
            let target_notional = (decision.weights[idx] * equity_usd)
                .clamp(-self.max_symbol_exposure, self.max_symbol_exposure);
            let delta_usd = (target_notional - current_notionals[idx])
                .clamp(-self.max_order_notional, self.max_order_notional);
            if delta_usd.abs() < st.precision.min_notional_value {
                continue;
            }
            let Some(abs_delta_dec) = decimal_from_clean_f64(delta_usd.abs()) else {
                continue;
            };
            let is_buy = delta_usd > 0.0;
            let ref_px_dec = if self.cross_spread {
                if is_buy {
                    st.ask.unwrap_or(mid_dec)
                } else {
                    st.bid.unwrap_or(mid_dec)
                }
            } else if is_buy {
                st.bid.unwrap_or(mid_dec)
            } else {
                st.ask.unwrap_or(mid_dec)
            };
            let Some(limit_price) =
                Self::quantize_price_decimal(ref_px_dec, st.tick_dec, is_buy, self.cross_spread)
            else {
                continue;
            };
            let mut raw_qty_dec = abs_delta_dec / limit_price.0;
            if let Some(max_qty) = self.max_order_quantity {
                raw_qty_dec = raw_qty_dec.min(max_qty);
            }
            let cur_qty_dec = account
                .positions
                .get(&st.symbol)
                .map(|p| p.quantity.0)
                .unwrap_or(Decimal::ZERO);
            if let Some(max_pos_qty) = self.max_position_quantity {
                let adds_same_side = (cur_qty_dec > Decimal::ZERO && is_buy)
                    || (cur_qty_dec < Decimal::ZERO && !is_buy)
                    || cur_qty_dec == Decimal::ZERO;
                if adds_same_side {
                    raw_qty_dec =
                        raw_qty_dec.min((max_pos_qty - cur_qty_dec.abs()).max(Decimal::ZERO));
                }
            }
            let dec_qty = Self::quantize_step_floor_decimal(raw_qty_dec, st.step_dec).normalize();
            let qty_f64 = dec_qty.to_f64().unwrap_or(0.0);
            let notional_f64 = (dec_qty * limit_price.0).to_f64().unwrap_or(0.0);
            if dec_qty <= Decimal::ZERO
                || qty_f64 < st.precision.min_order_qty
                || notional_f64 < st.precision.min_notional_value
            {
                continue;
            }
            let side = if is_buy { Side::Buy } else { Side::Sell };
            let strictly_reduces =
                (cur_qty_dec > Decimal::ZERO && side == Side::Sell && dec_qty <= cur_qty_dec)
                    || (cur_qty_dec < Decimal::ZERO
                        && side == Side::Buy
                        && dec_qty <= cur_qty_dec.abs());
            if strictly_reduces {
                self.last_reduce_only_intents
                    .insert((st.symbol.clone(), is_buy, dec_qty));
            }
            let tif = if self.cross_spread {
                TimeInForce::IOC
            } else {
                TimeInForce::PostOnly
            };
            intents.push(OrderIntent {
                symbol: st.symbol.clone(),
                asset_class: AssetClass::Crypto,
                product_type: ProductType::Perp,
                compliance_context: ComplianceContext::default(),
                side,
                quantity: Quantity(dec_qty),
                order_type: OrderType::Limit,
                price: Some(limit_price),
                time_in_force: tif,
                strategy_id: self.name.clone(),
                target_venue: Some(self.target_venue),
            });
        }
        Some(intents)
    }

    fn has_pending_round(&self) -> bool {
        self.rebalance_awaiting_cancels || self.capacity_release_pending.is_some()
    }

    fn current_portfolio_gross_exposure_decimal(&self, account: &AccountView) -> Decimal {
        let mut total = Decimal::ZERO;
        for (sym, pos) in &account.positions {
            let book_val = (pos.avg_price.0 * pos.quantity.0 + pos.unrealized_pnl).abs();
            let mid_val = self
                .index_by_symbol
                .get(sym)
                .and_then(|&idx| self.states[idx].mid)
                .filter(|m| *m > Decimal::ZERO)
                .map_or(Decimal::ZERO, |m| pos.quantity.0.abs() * m);
            total += book_val.max(mid_val);
        }
        total
    }

    fn solve_and_stage_rebalance_orders(
        &mut self,
        timestamp: Timestamp,
        account: &AccountView,
    ) -> Option<Vec<OrderIntent>> {
        let eval_min = Some(timestamp / MINUTE_US);
        let mut intents = self.compute_full_portfolio_orders(eval_min, account)?;

        let existing_gross_dec = self.current_portfolio_gross_exposure_decimal(account);
        let non_reduce_notional: Decimal = intents
            .iter()
            .filter(|i| !self.intent_is_reduce_only(i))
            .map(|i| i.quantity.0 * i.price.map_or(Decimal::ZERO, |p| p.0))
            .sum();
        let port_cap_opt = self.max_portfolio_notional.and_then(decimal_from_clean_f64);
        let breaches_port_cap = port_cap_opt.is_some_and(|port_cap_dec| {
            non_reduce_notional > Decimal::ZERO
                && existing_gross_dec + non_reduce_notional > port_cap_dec
        });
        let breaches_flip_pos_cap = self.max_position_quantity.is_some_and(|max_pos_qty| {
            intents.iter().any(|intent| {
                if self.intent_is_reduce_only(intent) {
                    return false;
                }
                let cur_qty = account
                    .positions
                    .get(&intent.symbol)
                    .map(|p| p.quantity.0)
                    .unwrap_or(Decimal::ZERO);
                cur_qty != Decimal::ZERO && cur_qty.abs() + intent.quantity.0 > max_pos_qty
            })
        });

        if breaches_port_cap || breaches_flip_pos_cap {
            let mut phase1_reduce = Vec::new();
            let mut phase1_keys = HashSet::new();
            for intent in &intents {
                let is_buy = matches!(intent.side, Side::Buy);
                if self.intent_is_reduce_only(intent) {
                    phase1_keys.insert((intent.symbol.clone(), is_buy, intent.quantity.0));
                    phase1_reduce.push(intent.clone());
                    continue;
                }
                // If an intent flips an existing position across zero, slice its strictly
                // position-closing portion as Phase 1 reduce-only to free portfolio/position capacity.
                let cur_qty_dec = account
                    .positions
                    .get(&intent.symbol)
                    .map(|p| p.quantity.0)
                    .unwrap_or(Decimal::ZERO);
                let flips_across_zero = (cur_qty_dec > Decimal::ZERO
                    && intent.side == Side::Sell
                    && intent.quantity.0 > cur_qty_dec)
                    || (cur_qty_dec < Decimal::ZERO
                        && intent.side == Side::Buy
                        && intent.quantity.0 > cur_qty_dec.abs());
                if flips_across_zero {
                    if let (Some(&idx), Some(limit_px)) = (
                        self.index_by_symbol.get(&intent.symbol),
                        intent.price.map(|p| p.0),
                    ) {
                        let st = &self.states[idx];
                        let mut close_raw = cur_qty_dec.abs();
                        if let Some(max_qty) = self.max_order_quantity {
                            close_raw = close_raw.min(max_qty);
                        }
                        let close_qty =
                            Self::quantize_step_floor_decimal(close_raw, st.step_dec).normalize();
                        let qty_f64 = close_qty.to_f64().unwrap_or(0.0);
                        let notional_f64 = (close_qty * limit_px).to_f64().unwrap_or(0.0);
                        if close_qty > Decimal::ZERO
                            && qty_f64 >= st.precision.min_order_qty
                            && notional_f64 >= st.precision.min_notional_value
                        {
                            let mut close_intent = intent.clone();
                            close_intent.quantity = Quantity(close_qty);
                            phase1_keys.insert((intent.symbol.clone(), is_buy, close_qty));
                            phase1_reduce.push(close_intent);
                        }
                    }
                }
            }
            if !phase1_reduce.is_empty() {
                let total_abs_qty: Decimal =
                    account.positions.values().map(|p| p.quantity.0.abs()).sum();
                self.last_reduce_only_intents = phase1_keys;
                self.capacity_release_pending =
                    Some((timestamp, existing_gross_dec, total_abs_qty));
                return Some(phase1_reduce);
            }

            if let Some(port_cap_dec) = port_cap_opt.filter(|_| breaches_port_cap) {
                // When no trim order meets min_notional (e.g. $0.90 mark-to-market drift above cap),
                // scale non-reduce orders into remaining portfolio headroom so none get rejected.
                let headroom = (port_cap_dec - existing_gross_dec).max(Decimal::ZERO);
                let scale = headroom / non_reduce_notional;
                let mut scaled_intents = Vec::with_capacity(intents.len());
                for mut intent in intents {
                    if self.intent_is_reduce_only(&intent) {
                        scaled_intents.push(intent);
                        continue;
                    }
                    let Some(&idx) = self.index_by_symbol.get(&intent.symbol) else {
                        continue;
                    };
                    let st = &self.states[idx];
                    let Some(px) = intent.price.map(|p| p.0) else {
                        continue;
                    };
                    let q =
                        Self::quantize_step_floor_decimal(intent.quantity.0 * scale, st.step_dec)
                            .normalize();
                    let q_f64 = q.to_f64().unwrap_or(0.0);
                    let n_f64 = (q * px).to_f64().unwrap_or(0.0);
                    if q > Decimal::ZERO
                        && q_f64 >= st.precision.min_order_qty
                        && n_f64 >= st.precision.min_notional_value
                    {
                        intent.quantity = Quantity(q);
                        scaled_intents.push(intent);
                    }
                }
                intents = scaled_intents;
            }
        }

        self.capacity_release_pending = None;
        self.last_rebalance_ts_us = Some(timestamp);
        Some(intents)
    }

    fn flush_pending_round(
        &mut self,
        timestamp: Timestamp,
        account: &AccountView,
        ledger: Option<&dyn LedgerReadView>,
    ) -> Vec<OrderIntent> {
        if self.rebalance_awaiting_cancels {
            if !self.active_busy_symbols(ledger).is_empty() {
                self.queue_all_open_order_cancels();
                return Vec::new();
            }
            self.rebalance_awaiting_cancels = false;
            return self
                .solve_and_stage_rebalance_orders(timestamp, account)
                .unwrap_or_default();
        }
        if let Some((started_ts, prev_gross_dec, prev_abs_qty)) = self.capacity_release_pending {
            let interval_us = self
                .policy
                .optimizer
                .rebalance_interval_millis
                .saturating_mul(1_000);
            if !self.active_busy_symbols(ledger).is_empty() {
                if timestamp.saturating_sub(started_ts) >= interval_us {
                    self.capacity_release_pending = None;
                    self.queue_all_open_order_cancels();
                    self.rebalance_awaiting_cancels = true;
                }
                return Vec::new();
            }
            let now_gross_dec = self.current_portfolio_gross_exposure_decimal(account);
            let now_abs_qty: Decimal = account.positions.values().map(|p| p.quantity.0.abs()).sum();
            if now_gross_dec < prev_gross_dec || now_abs_qty < prev_abs_qty {
                self.capacity_release_pending = None;
                return self
                    .solve_and_stage_rebalance_orders(timestamp, account)
                    .unwrap_or_default();
            }
            self.capacity_release_pending = None;
            self.last_rebalance_ts_us = Some(timestamp);
        }
        Vec::new()
    }

    pub fn evaluate_rebalance_with_ledger(
        &mut self,
        timestamp: Timestamp,
        account: &AccountView,
        ledger: Option<&dyn LedgerReadView>,
    ) -> Vec<OrderIntent> {
        self.maybe_refresh_hourly_factor_snapshots(timestamp / MINUTE_US, false);
        let interval_us = self
            .policy
            .optimizer
            .rebalance_interval_millis
            .saturating_mul(1_000);
        if self.has_pending_round() {
            return self.flush_pending_round(timestamp, account, ledger);
        }
        if let Some(prev_ts) = self.last_rebalance_ts_us {
            if timestamp.saturating_sub(prev_ts) < interval_us {
                return Vec::new();
            }
        }

        // Wait for all resting orders from the previous round to settle cancellation before solving
        // the next round so the entire portfolio is optimized atomically on true settled positions.
        if !self.active_busy_symbols(ledger).is_empty() {
            self.queue_all_open_order_cancels();
            self.rebalance_awaiting_cancels = true;
            return Vec::new();
        }

        self.solve_and_stage_rebalance_orders(timestamp, account)
            .unwrap_or_default()
    }

    fn record_execution_event(&mut self, event: &ExecutionEvent) -> Option<Timestamp> {
        match event {
            ExecutionEvent::OrderNew {
                order_id,
                symbol,
                strategy_id,
                timestamp,
                ..
            } if strategy_id == &self.name => {
                self.open_orders.insert(order_id.clone(), symbol.clone());
                Some(*timestamp)
            }
            ExecutionEvent::OrderCompleted {
                order_id,
                timestamp,
                ..
            }
            | ExecutionEvent::OrderCanceled {
                order_id,
                timestamp,
                ..
            }
            | ExecutionEvent::OrderReject {
                order_id,
                timestamp,
                ..
            } => {
                self.open_orders.remove(order_id);
                self.canceling_orders.remove(order_id);
                Some(*timestamp)
            }
            ExecutionEvent::CancelRejected {
                order_id,
                timestamp,
                ..
            } => {
                self.canceling_orders.remove(order_id);
                Some(*timestamp)
            }
            _ => None,
        }
    }

    fn same_exec_venue(a: VenueId, b: VenueId) -> bool {
        a == b
            || matches!(
                (a, b),
                (VenueId::BYBIT, VenueId::BYBIT_LINEAR)
                    | (VenueId::BYBIT_LINEAR, VenueId::BYBIT)
                    | (VenueId::BINANCE, VenueId::BINANCE_FUTURES)
                    | (VenueId::BINANCE_FUTURES, VenueId::BINANCE)
            )
    }

    fn is_peer_venue(&self, source_venue: Option<VenueId>) -> bool {
        source_venue.is_some_and(|v| !Self::same_exec_venue(v, self.target_venue))
    }

    fn ingest_market_event(&mut self, event: &MarketEvent) -> Option<Timestamp> {
        let ev_ts = match event {
            MarketEvent::Quote(q) => {
                let is_peer = self.is_peer_venue(q.source_venue);
                if let Some(&idx) = self.index_by_symbol.get(&q.symbol) {
                    if is_peer {
                        if let (Some(b), Some(a)) = (q.bid.price.0.to_f64(), q.ask.price.0.to_f64())
                        {
                            if b > 0.0 && a >= b {
                                let m = 0.5 * (b + a);
                                let sp = 1e4 * (a - b) / m;
                                let is_spot = matches!(q.source_venue, Some(VenueId::BINANCE_SPOT));
                                self.states[idx].peer_venue.record_price(
                                    q.timestamp,
                                    m,
                                    Some(sp),
                                    is_spot,
                                );
                            }
                        }
                    } else {
                        self.states[idx].record_quote_decimal(
                            Some(q.timestamp),
                            q.bid.price.0,
                            q.ask.price.0,
                        );
                    }
                }
                Some(q.timestamp)
            }
            MarketEvent::Bar(bar) => {
                let is_peer = self.is_peer_venue(bar.source_venue);
                if let Some(&idx) = self.index_by_symbol.get(&bar.symbol) {
                    if is_peer {
                        if let Some(c) = bar.close.0.to_f64() {
                            let is_spot = matches!(bar.source_venue, Some(VenueId::BINANCE_SPOT));
                            self.states[idx].peer_venue.record_price(
                                bar.close_time,
                                c,
                                None,
                                is_spot,
                            );
                        }
                    } else {
                        let tv = bar
                            .quote_volume
                            .and_then(|qv| qv.to_f64())
                            .or_else(|| Some(bar.close.0.to_f64()? * bar.volume.0.to_f64()?));
                        self.states[idx].record_bar_ohlcv(
                            bar.open_time,
                            bar.close_time,
                            bar.high.0,
                            bar.low.0,
                            bar.close.0,
                            tv,
                        );
                    }
                }
                Some(bar.close_time)
            }
            MarketEvent::Trade(tr) => {
                let is_peer = self.is_peer_venue(tr.source_venue);
                if let Some(&idx) = self.index_by_symbol.get(&tr.symbol) {
                    if is_peer {
                        if let Some(px) = tr.price.0.to_f64() {
                            let is_spot = matches!(tr.source_venue, Some(VenueId::BINANCE_SPOT));
                            self.states[idx].peer_venue.record_price(
                                tr.timestamp,
                                px,
                                None,
                                is_spot,
                            );
                        }
                    } else {
                        self.states[idx].record_trade_price_and_qty(
                            tr.timestamp,
                            tr.price.0,
                            tr.quantity.0,
                        );
                    }
                }
                Some(tr.timestamp)
            }
            MarketEvent::TickerMeta(meta) => {
                let is_peer = self.is_peer_venue(meta.source_venue);
                if let Some(&idx) = self.index_by_symbol.get(&meta.symbol) {
                    if !is_peer {
                        self.states[idx].record_ticker_meta_event(meta);
                    } else {
                        let is_spot = matches!(meta.source_venue, Some(VenueId::BINANCE_SPOT));
                        let pv = &mut self.states[idx].peer_venue;
                        if is_spot {
                            if let Some(px) = meta
                                .mark_price
                                .or(meta.index_price)
                                .and_then(|p| p.0.to_f64())
                                .filter(|v| v.is_finite() && *v > 0.0)
                            {
                                pv.record_price(meta.timestamp, px, None, true);
                            }
                        } else {
                            if let Some(px) = meta
                                .mark_price
                                .and_then(|p| p.0.to_f64())
                                .filter(|v| v.is_finite() && *v > 0.0)
                            {
                                pv.record_price(meta.timestamp, px, None, false);
                            }
                            if let Some(pih) = meta
                                .funding_interval_hours
                                .filter(|v| v.is_finite() && *v > 0.0 && *v <= 24.0)
                            {
                                pv.funding_interval_hours = Some(pih);
                            } else if let Some(nft) = meta.next_funding_time_ms.filter(|&v| v > 0) {
                                if let Some(prev_nft) = pv.last_next_funding_time_ms {
                                    if nft > prev_nft {
                                        let dt_h = ((nft - prev_nft) as f64) / 3_600_000.0;
                                        if pv.funding_interval_hours.is_none()
                                            && (1.0..=24.0).contains(&dt_h)
                                        {
                                            pv.funding_interval_hours = Some(dt_h);
                                        }
                                        pv.last_next_funding_time_ms = Some(nft);
                                    }
                                } else {
                                    pv.last_next_funding_time_ms = Some(nft);
                                }
                            }
                            if let (Some(fr), Some(interval)) = (
                                meta.funding_rate.filter(|v| v.is_finite()),
                                pv.funding_interval_hours,
                            ) {
                                pv.funding_bps_per_hour = Some((
                                    meta.timestamp,
                                    ((fr * 1e4) / interval.max(1.0)).clamp(-50.0, 50.0),
                                ));
                            }
                        }
                        if let Some(tv) =
                            meta.turnover_24h_usd.filter(|v| v.is_finite() && *v >= 0.0)
                        {
                            pv.turnover_24h_usd = Some((meta.timestamp, tv));
                        }
                    }
                }
                Some(meta.timestamp)
            }
            MarketEvent::Snapshot(snap) => {
                let is_peer = self.is_peer_venue(snap.source_venue);
                if let Some(&idx) = self.index_by_symbol.get(&snap.symbol) {
                    if is_peer {
                        let is_spot = matches!(snap.source_venue, Some(VenueId::BINANCE_SPOT));
                        match (snap.bids.first(), snap.asks.first()) {
                            (Some(best_b), Some(best_a)) => {
                                if let (Some(b), Some(a)) =
                                    (best_b.price.0.to_f64(), best_a.price.0.to_f64())
                                {
                                    if b > 0.0 && a >= b {
                                        let m = 0.5 * (b + a);
                                        let sp = 1e4 * (a - b) / m;
                                        self.states[idx].peer_venue.record_price(
                                            snap.timestamp,
                                            m,
                                            Some(sp),
                                            is_spot,
                                        );
                                    }
                                }
                            }
                            _ => {
                                self.states[idx].peer_venue.clear_live_quotes(Some(is_spot));
                            }
                        }
                    } else {
                        match (snap.bids.first(), snap.asks.first()) {
                            (Some(best_b), Some(best_a)) => {
                                self.states[idx].record_quote_decimal(
                                    Some(snap.timestamp),
                                    best_b.price.0,
                                    best_a.price.0,
                                );
                            }
                            _ => {
                                self.states[idx].clear_bbo_if_not_older(Some(snap.timestamp));
                            }
                        }
                    }
                }
                Some(snap.timestamp)
            }
            MarketEvent::Update(upd) => Some(upd.timestamp),
            MarketEvent::Disconnect {
                symbol,
                source_venue,
                ..
            } => {
                if self.is_peer_venue(*source_venue) {
                    let spot_scope = source_venue.map(|v| v == VenueId::BINANCE_SPOT);
                    if let Some(sym) = symbol {
                        if let Some(&idx) = self.index_by_symbol.get(sym) {
                            self.states[idx].peer_venue.clear_live_quotes(spot_scope);
                        }
                    } else {
                        for st in &mut self.states {
                            st.peer_venue.clear_live_quotes(spot_scope);
                        }
                    }
                    return None;
                }
                if let Some(sym) = symbol {
                    if let Some(&idx) = self.index_by_symbol.get(sym) {
                        self.states[idx].clear_live_quotes();
                    }
                    let matching_oids: Vec<OrderId> = self
                        .open_orders
                        .iter()
                        .filter(|(_, s)| *s == sym)
                        .map(|(oid, _)| oid.clone())
                        .collect();
                    for oid in matching_oids {
                        if self.canceling_orders.insert(oid.clone()) {
                            self.pending_cancels.push(oid);
                        }
                    }
                } else {
                    for st in &mut self.states {
                        st.clear_live_quotes();
                    }
                    self.queue_all_open_order_cancels();
                }
                None
            }
            _ => None,
        };
        let allow_same_min_refresh =
            matches!(event, MarketEvent::Bar(_) | MarketEvent::TickerMeta(_));
        if let Some(ts) = ev_ts {
            self.maybe_refresh_hourly_factor_snapshots(ts / MINUTE_US, allow_same_min_refresh);
        }
        ev_ts
    }
}

impl Strategy for XsPolicyShadowStrategy {
    fn intent_is_reduce_only(&self, intent: &OrderIntent) -> bool {
        self.last_reduce_only_intents.contains(&(
            intent.symbol.clone(),
            matches!(intent.side, Side::Buy),
            intent.quantity.0,
        ))
    }

    fn drain_cancel_requests(&mut self) -> Vec<OrderId> {
        std::mem::take(&mut self.pending_cancels)
    }

    fn on_market_event(&mut self, event: &MarketEvent, account: &AccountView) -> Vec<OrderIntent> {
        let ev_ts = self.ingest_market_event(event);
        if !self.has_pending_round() {
            return Vec::new();
        }
        let Some(ts) = ev_ts.or_else(|| self.latest_known_timestamp()) else {
            return Vec::new();
        };
        self.flush_pending_round(ts, account, None)
    }

    fn on_market_event_with_context(
        &mut self,
        event: &MarketEvent,
        context: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        // Update canonical BBO from the engine-maintained L2 book on Snapshot and incremental Update events
        if !matches!(event, MarketEvent::Disconnect { .. }) {
            if let Some(book) = context
                .book
                .filter(|b| Self::same_exec_venue(b.venue, self.target_venue))
            {
                if let Some(&idx) = self.index_by_symbol.get(book.symbol) {
                    match (book.bid_prices.first(), book.ask_prices.first()) {
                        (Some(best_b), Some(best_a)) => {
                            self.states[idx].record_quote_decimal(
                                Some(book.timestamp),
                                best_b.0,
                                best_a.0,
                            );
                        }
                        _ => {
                            self.states[idx].clear_bbo_if_not_older(Some(book.timestamp));
                        }
                    }
                }
            }
        }
        let ev_ts = self.ingest_market_event(event);
        if !self.has_pending_round() {
            return Vec::new();
        }
        let Some(ts) = ev_ts
            .or_else(|| context.book.map(|b| b.timestamp))
            .or_else(|| self.latest_known_timestamp())
        else {
            return Vec::new();
        };
        self.flush_pending_round(ts, context.account, context.ledger)
    }

    fn clock_interval_micros(&self) -> Option<u64> {
        let interval_us = self
            .policy
            .optimizer
            .rebalance_interval_millis
            .saturating_mul(1_000)
            .max(1);
        Some(gcd_u64(interval_us, DEFERRED_CANCEL_POLL_US))
    }

    fn on_clock(&mut self, timestamp: Timestamp, account: &AccountView) -> Vec<OrderIntent> {
        self.evaluate_rebalance_with_ledger(timestamp, account, None)
    }

    fn on_clock_with_ledger(
        &mut self,
        timestamp: Timestamp,
        ledger: &dyn LedgerReadView,
    ) -> Vec<OrderIntent> {
        self.evaluate_rebalance_with_ledger(timestamp, ledger.account(), Some(ledger))
    }

    fn on_execution_event(
        &mut self,
        event: &ExecutionEvent,
        account: &AccountView,
    ) -> Vec<OrderIntent> {
        let ev_ts = self.record_execution_event(event);
        if !self.has_pending_round() {
            return Vec::new();
        }
        let Some(ts) = ev_ts.or_else(|| self.latest_known_timestamp()) else {
            return Vec::new();
        };
        self.flush_pending_round(ts, account, None)
    }

    fn observe_execution_state(&mut self, event: &ExecutionEvent, _account: &AccountView) {
        let _ = self.record_execution_event(event);
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hft_core::MarketDataTimestamps;
    use hft_model_runtime::xs_policy::{
        XsCostAwareOptimizerConfigV1, XsReturnCalibratorV1, XS_ALLOCATOR_POLICY_SCHEMA_V1,
    };
    use ports::{AggregatedBar, BookLevel, BookUpdate, L2BookView, Position};

    use rust_decimal::prelude::FromPrimitive;

    fn test_policy() -> FrozenXsAllocatorPolicyV1 {
        FrozenXsAllocatorPolicyV1 {
            schema_version: XS_ALLOCATOR_POLICY_SCHEMA_V1.to_string(),
            policy_id: "xs-test-v1".to_string(),
            policy_sha256: "a".repeat(64),
            feature_names: vec![
                "cs_ret_1h".to_string(),
                "cs_ret_4h".to_string(),
                "rv_72h_bps".to_string(),
                "spread_bps".to_string(),
            ],
            horizons_hours: vec![4, 12],
            horizon_blend_weights: vec![0.4, 0.6],
            linear_weights: vec![
                vec![15.0, 25.0],
                vec![20.0, 35.0],
                vec![0.05, 0.05],
                vec![-0.1, -0.1],
            ],
            lgbm_models_by_horizon: None,
            lgbm_blend_weight: None,
            calibrator: XsReturnCalibratorV1 {
                effective_slope_step_bps: 2.0,
                residual_mad_bps: 10.0,
                max_abs_mu_bps: 200.0,
                funding_already_deducted_in_target: true,
            },
            optimizer: XsCostAwareOptimizerConfigV1 {
                rebalance_interval_millis: 3_600_000,
                one_way_cost_bps: 2.0,
                risk_aversion: 0.002,
                uncertainty_aversion: 0.1,
                turnover_amortization: 0.5,
                max_symbol_weight: 0.30,
                max_gross_leverage: 1.0,
                no_trade_deadband: 0.001,
                btc_beta_risk_multiplier: None,
                spread_cost_multiplier: None,
                impact_bps_at_unit_turnover: None,
            },
        }
    }

    fn test_precisions() -> Vec<GbdtWickSymbolPrecisionConfig> {
        vec![
            GbdtWickSymbolPrecisionConfig {
                symbol: "BTCUSDT".to_string(),
                tick_size: 0.1,
                qty_step: 0.01,
                min_order_qty: 0.01,
                min_notional_value: 5.0,
            },
            GbdtWickSymbolPrecisionConfig {
                symbol: "ETHUSDT".to_string(),
                tick_size: 0.1,
                qty_step: 0.01,
                min_order_qty: 0.01,
                min_notional_value: 5.0,
            },
        ]
    }

    fn feed_minute_bar(
        strat: &mut XsPolicyShadowStrategy,
        acct: &AccountView,
        ts: u64,
        btc_px: f64,
        eth_px: f64,
    ) {
        for (sym, px) in [("BTCUSDT", btc_px), ("ETHUSDT", eth_px)] {
            let p = Price(Decimal::from_f64(px).unwrap());
            let bar = MarketEvent::Bar(AggregatedBar {
                symbol: Symbol::new(sym),
                interval_ms: 60_000,
                open_time: ts.saturating_sub(60_000_000),
                close_time: ts,
                open: p,
                high: p,
                low: p,
                close: p,
                volume: Quantity(Decimal::ONE),
                quote_volume: None,
                trade_count: 1,
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: MarketDataTimestamps::default(),
            });
            strat.on_market_event(&bar, acct);
        }
    }

    fn feed_l2_bbo(
        strat: &mut XsPolicyShadowStrategy,
        acct: &AccountView,
        ts: u64,
        btc_bbo: (f64, f64),
        eth_bbo: (f64, f64),
    ) {
        for (sym, (b_px, a_px)) in [("BTCUSDT", btc_bbo), ("ETHUSDT", eth_bbo)] {
            let sym_obj = Symbol::new(sym);
            let bids = [Price(Decimal::from_f64(b_px).unwrap())];
            let asks = [Price(Decimal::from_f64(a_px).unwrap())];
            let qtys = [Quantity(Decimal::TEN)];
            let book = L2BookView {
                symbol: &sym_obj,
                venue: VenueId::BYBIT_LINEAR,
                timestamp: ts,
                sequence: 1,
                bid_prices: &bids,
                bid_quantities: &qtys,
                ask_prices: &asks,
                ask_quantities: &qtys,
                is_synthetic: false,
            };
            let upd = MarketEvent::Update(BookUpdate {
                symbol: sym_obj.clone(),
                timestamp: ts,
                bids: vec![BookLevel {
                    price: bids[0],
                    quantity: qtys[0],
                }],
                asks: vec![BookLevel {
                    price: asks[0],
                    quantity: qtys[0],
                }],
                first_sequence: Some(1),
                sequence: 1,
                is_snapshot: false,
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: MarketDataTimestamps::default(),
                is_synthetic: false,
            });
            let ctx = StrategyContext {
                account: acct,
                book: Some(book),
                ledger: None,
            };
            strat.on_market_event_with_context(&upd, &ctx);
        }
    }

    #[test]
    fn hourly_buckets_canonical_l2_bbo_equity_cap_and_resting_cancel_invariants_hold() {
        let mut policy = test_policy();
        policy.feature_names = vec![
            "cs_ret_1h".to_string(),
            "cs_ret_72h".to_string(),
            "rv_72h_bps".to_string(),
            "spread_bps".to_string(),
        ];
        let mut strat = XsPolicyShadowStrategy::new(XsPolicyStrategyInit {
            name: "xs-shadow-test".to_string(),
            policy,
            precisions: test_precisions(),
            initial_equity_usd: 1000.0,
            target_venue: VenueId::BYBIT_LINEAR,
            cross_spread: false,
            max_symbol_exposure: Decimal::from(100),
            max_order_notional: Decimal::from(100),
            max_portfolio_notional: Some(Decimal::from(200)),
            max_order_quantity: None,
            max_position_quantity: None,
        })
        .unwrap();

        let acct_initial = AccountView {
            cash_balance: Decimal::from(1000),
            ..AccountView::default()
        };

        let base_ts = 1_765_000_000_000_000_u64;
        let full_72h_mins = 72 * 60_u64;

        // Cold-start readiness check: feed 1 hour and 71 hours of bars + BBO -> rebalance MUST pause
        for min_i in 0..=full_72h_mins {
            let ts = base_ts + min_i * MINUTE_US;
            let btc_px = 100.0 * (1.0 + 0.08 * (min_i as f64 / (full_72h_mins as f64)));
            let eth_px = 100.0 * (1.0 - 0.08 * (min_i as f64 / (full_72h_mins as f64)));
            feed_minute_bar(&mut strat, &acct_initial, ts, btc_px, eth_px);

            if min_i == 60 || min_i == 71 * 60 {
                feed_l2_bbo(
                    &mut strat,
                    &acct_initial,
                    ts,
                    (btc_px - 0.1, btc_px + 0.1),
                    (eth_px - 0.1, eth_px + 0.1),
                );
                let cold_intents = strat.on_clock(ts, &acct_initial);
                assert!(
                    cold_intents.is_empty(),
                    "emitted orders before 72h feature & volatility warmup completed at min {min_i}"
                );
                assert!(strat.last_rebalance_ts_us.is_none());
            }
        }

        // Verify canonical L2 book update via on_market_event_with_context updates BBO at 72h
        let end_ts = base_ts + full_72h_mins * MINUTE_US;
        feed_l2_bbo(
            &mut strat,
            &acct_initial,
            end_ts,
            (107.9, 108.1),
            (91.9, 92.1),
        );

        let eval_min = Some(end_ts / MINUTE_US);
        // Verify rv_72h_bps preserves raw bps (>= 12.0) without magic 35.0 fallback or 4.0 clamp
        let rv_vec: Vec<f64> = strat
            .states
            .iter()
            .map(|s| s.realized_vol_bps(eval_min).unwrap())
            .collect();
        let feat_mat = strat
            .build_cross_sectional_features(eval_min, &rv_vec)
            .unwrap();
        assert!(feat_mat[0][2] >= 12.0 && feat_mat[1][2] >= 12.0);

        // Round 1 rebalance emits PostOnly orders bounded by max_symbol_exposure = $100
        let intents_r1 = strat.on_clock(end_ts, &acct_initial);
        assert_eq!(intents_r1.len(), 2);
        let btc_intent = intents_r1
            .iter()
            .find(|i| i.symbol.as_str() == "BTCUSDT")
            .unwrap();
        assert_eq!(btc_intent.side, Side::Buy);
        assert_eq!(
            btc_intent.price,
            Some(Price(Decimal::from_f64(107.9).unwrap()))
        );
        let notional_r1 =
            btc_intent.quantity.0.to_f64().unwrap() * btc_intent.price.unwrap().0.to_f64().unwrap();
        assert!(notional_r1 <= 100.0 + 1e-6);

        // Register unfilled resting PostOnly order on ETHUSDT, while BTCUSDT already filled $100 position
        // (cash drops from 1000 -> 892, position cost = 108 -> AccountView::equity() == 1000!)
        strat.observe_execution_state(
            &ExecutionEvent::OrderNew {
                order_id: OrderId("ord-eth-resting-1".to_string()),
                client_order_id: None,
                account_id: None,
                symbol: Symbol::new("ETHUSDT"),
                side: Side::Sell,
                quantity: Quantity(Decimal::ONE),
                requested_price: Some(Price(Decimal::from_f64(92.1).unwrap())),
                arrival_price: None,
                timestamp: end_ts + 1000,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "xs-shadow-test".to_string(),
            },
            &acct_initial,
        );

        let mut acct_after_btc_fill = AccountView {
            cash_balance: Decimal::from(892),
            ..AccountView::default()
        };
        acct_after_btc_fill.positions.insert(
            Symbol::new("BTCUSDT"),
            Position {
                symbol: Symbol::new("BTCUSDT"),
                quantity: Quantity(Decimal::ONE),
                avg_price: Price(Decimal::from(108)),
                unrealized_pnl: Decimal::ZERO,
                realized_pnl: Decimal::ZERO,
            },
        );
        assert!((strat.effective_equity_usd(&acct_after_btc_fill) - 1000.0).abs() < 1e-6);

        // Advance market history by +1h (minutes 4321..=4380) so Round 2 has fresh 73h history
        for extra_min in 1..=60_u64 {
            let ts = end_ts + extra_min * MINUTE_US;
            feed_minute_bar(&mut strat, &acct_after_btc_fill, ts, 108.5, 91.5);
        }
        let r2_ts = end_ts + 60 * MINUTE_US;
        feed_l2_bbo(
            &mut strat,
            &acct_after_btc_fill,
            r2_ts,
            (108.4, 108.6),
            (91.4, 91.6),
        );

        // Round 2 (+1h):
        // - ETHUSDT has resting order ord-eth-resting-1 -> queues cancel and withholds the entire
        //   portfolio rebalance until cancel confirmation so no partial subset drifts non-neutral!
        let intents_r2 = strat.on_clock(r2_ts + 1_000, &acct_after_btc_fill);
        let cancels = strat.drain_cancel_requests();
        assert_eq!(cancels, vec![OrderId("ord-eth-resting-1".to_string())]);
        assert!(
            intents_r2.is_empty(),
            "emitted partial subset orders while resting order cancellation pending: {intents_r2:?}"
        );

        // 5ms later (within the same 1h rebalance window!), ord-eth-resting-1 confirms OrderCanceled
        // via observe_execution_state (Engine hook) followed by the next market event:
        // strategy MUST atomically solve & emit the full post-cancel portfolio rebalance immediately.
        let cancel_ack_ts = r2_ts + 5_000;
        strat.observe_execution_state(
            &ExecutionEvent::OrderCanceled {
                order_id: OrderId("ord-eth-resting-1".to_string()),
                timestamp: cancel_ack_ts,
            },
            &acct_after_btc_fill,
        );
        let eth_sym = Symbol::new("ETHUSDT");
        let eth_bids = [Price(Decimal::from_f64(91.4).unwrap())];
        let eth_asks = [Price(Decimal::from_f64(91.6).unwrap())];
        let eth_qtys = [Quantity(Decimal::TEN)];
        let post_cancel_book = L2BookView {
            symbol: &eth_sym,
            venue: VenueId::BYBIT_LINEAR,
            timestamp: cancel_ack_ts + 100,
            sequence: 2,
            bid_prices: &eth_bids,
            bid_quantities: &eth_qtys,
            ask_prices: &eth_asks,
            ask_quantities: &eth_qtys,
            is_synthetic: false,
        };
        let post_cancel_upd = MarketEvent::Update(BookUpdate {
            symbol: eth_sym.clone(),
            timestamp: cancel_ack_ts + 100,
            bids: vec![BookLevel {
                price: eth_bids[0],
                quantity: eth_qtys[0],
            }],
            asks: vec![BookLevel {
                price: eth_asks[0],
                quantity: eth_qtys[0],
            }],
            first_sequence: Some(2),
            sequence: 2,
            is_snapshot: false,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: MarketDataTimestamps::default(),
            is_synthetic: false,
        });
        let post_cancel_ctx = StrategyContext {
            account: &acct_after_btc_fill,
            book: Some(post_cancel_book),
            ledger: None,
        };
        let deferred_phase1 =
            strat.on_market_event_with_context(&post_cancel_upd, &post_cancel_ctx);
        // Because BTCUSDT appreciated to $108.5 while max_portfolio_notional=$200, Phase 1 first
        // emits the reduce-only BTCUSDT Sell trim order before opening ETHUSDT ($108.5+$99.8>$200).
        assert_eq!(deferred_phase1.len(), 1, "{deferred_phase1:?}");
        assert_eq!(deferred_phase1[0].symbol.as_str(), "BTCUSDT");
        assert_eq!(deferred_phase1[0].side, Side::Sell);
        assert!(strat.intent_is_reduce_only(&deferred_phase1[0]));

        // Settle the BTCUSDT reduce-only trim (1.0 -> 0.93 BTC) -> Phase 2 immediately emits ETHUSDT Sell
        // sized within remaining portfolio headroom ($100.905 + $98.928 <= $200.0)!
        strat.observe_execution_state(
            &ExecutionEvent::OrderNew {
                order_id: OrderId("ord-btc-trim-1".to_string()),
                client_order_id: None,
                account_id: None,
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Sell,
                quantity: deferred_phase1[0].quantity,
                requested_price: deferred_phase1[0].price,
                arrival_price: None,
                timestamp: cancel_ack_ts + 200,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "xs-shadow-test".to_string(),
            },
            &acct_after_btc_fill,
        );
        acct_after_btc_fill
            .positions
            .get_mut(&Symbol::new("BTCUSDT"))
            .unwrap()
            .quantity = Quantity(Decimal::ONE - deferred_phase1[0].quantity.0);
        strat.observe_execution_state(
            &ExecutionEvent::OrderCompleted {
                order_id: OrderId("ord-btc-trim-1".to_string()),
                final_price: Price(Decimal::from_str("108.6").unwrap()),
                total_filled: deferred_phase1[0].quantity,
                timestamp: cancel_ack_ts + 300,
            },
            &acct_after_btc_fill,
        );
        let post_trim_book = L2BookView {
            symbol: &eth_sym,
            venue: VenueId::BYBIT_LINEAR,
            timestamp: cancel_ack_ts + 400,
            sequence: 3,
            bid_prices: &eth_bids,
            bid_quantities: &eth_qtys,
            ask_prices: &eth_asks,
            ask_quantities: &eth_qtys,
            is_synthetic: false,
        };
        let post_trim_ctx = StrategyContext {
            account: &acct_after_btc_fill,
            book: Some(post_trim_book),
            ledger: None,
        };
        let deferred_phase2 = strat.on_market_event_with_context(&post_cancel_upd, &post_trim_ctx);
        assert_eq!(deferred_phase2.len(), 1, "{deferred_phase2:?}");
        assert_eq!(deferred_phase2[0].symbol.as_str(), "ETHUSDT");
        assert_eq!(deferred_phase2[0].side, Side::Sell);
        // Subsequent tick in the same round must NOT emit another duplicate order
        let repeat_intents = strat.on_market_event_with_context(&post_cancel_upd, &post_trim_ctx);
        assert!(repeat_intents.is_empty(), "{repeat_intents:?}");

        // Delayed Bar check: a newer Quote at 13:00:10 (mid 110.0) must NEVER be regressed by a
        // late-emitted Bar with close_time 13:00:00 (close 100.0), nor by an earlier-minute Bar.
        let mut st_order = SymbolMarketState::new(GbdtWickSymbolPrecisionConfig {
            symbol: "BTCUSDT".to_string(),
            tick_size: 0.1,
            qty_step: 0.01,
            min_order_qty: 0.01,
            min_notional_value: 5.0,
        })
        .unwrap();
        let t_1300 = 1_765_026_000_000_000_u64;
        st_order.record_quote_decimal(
            Some(t_1300 + 10_000_000),
            Decimal::from_str("109.9").unwrap(),
            Decimal::from_str("110.1").unwrap(),
        );
        st_order.record_bar_close(t_1300, Decimal::from(100));
        st_order.record_bar_close(t_1300 - MINUTE_US, Decimal::from(105));
        assert_eq!(st_order.mid, Some(Decimal::from(110)));
        assert_eq!(st_order.bid, Some(Decimal::from_str("109.9").unwrap()));
        assert_eq!(st_order.ask, Some(Decimal::from_str("110.1").unwrap()));
        assert!((st_order.current_fresh_price(None).unwrap().1 - 110.0).abs() < 1e-9);
        assert!(
            (st_order
                .price_at_or_before_minute((t_1300 - MINUTE_US) / MINUTE_US)
                .unwrap()
                .1
                - 105.0)
                .abs()
                < 1e-9
        );

        // Exact full 60-minute window return check (12:30 -> 90, 12:59 -> 100, 13:30 -> 110 => +2222.22 bps, NOT +1000 bps)
        let mut st_win = SymbolMarketState::new(GbdtWickSymbolPrecisionConfig {
            symbol: "BTCUSDT".to_string(),
            tick_size: 0.1,
            qty_step: 0.01,
            min_order_qty: 0.01,
            min_notional_value: 5.0,
        })
        .unwrap();
        let t_1200 = 1_765_022_400_000_000_u64;
        st_win.record_timed_price(t_1200 + 30 * MINUTE_US, 90.0);
        st_win.record_timed_price(t_1200 + 59 * MINUTE_US, 100.0);
        st_win.record_timed_price(t_1200 + 90 * MINUTE_US, 110.0);
        assert_eq!(st_win.horizon_return_bps(None, 72), None);
        assert!((st_win.horizon_return_bps(None, 1).unwrap() - 2222.222222).abs() < 1e-3);

        // Exact Decimal tick quantization preserves aligned 100.1 on tick 0.1 without IEEE-754 drift to 100.0
        let ask_100_1 = Decimal::from_str("100.1").unwrap();
        let tick_0_1 = Decimal::from_str("0.1").unwrap();
        let q_ioc_buy =
            XsPolicyShadowStrategy::quantize_price_decimal(ask_100_1, tick_0_1, true, true)
                .unwrap();
        let q_post_buy =
            XsPolicyShadowStrategy::quantize_price_decimal(ask_100_1, tick_0_1, true, false)
                .unwrap();
        assert_eq!(q_ioc_buy.0, ask_100_1);
        assert_eq!(q_post_buy.0, ask_100_1);
    }

    #[test]
    fn ioc_portfolio_notional_cap_scales_both_legs_jointly_within_global_limit() {
        let mut strat = XsPolicyShadowStrategy::new(XsPolicyStrategyInit {
            name: "xs-ioc-cap-test".to_string(),
            policy: test_policy(),
            precisions: test_precisions(),
            initial_equity_usd: 1000.0,
            target_venue: VenueId::BYBIT_LINEAR,
            cross_spread: true,
            max_symbol_exposure: Decimal::from(100),
            max_order_notional: Decimal::from(100),
            max_portfolio_notional: Some(Decimal::from(100)),
            max_order_quantity: Some(Decimal::from_str("0.60").unwrap()),
            max_position_quantity: Some(Decimal::from_str("0.55").unwrap()),
        })
        .unwrap();
        let acct = AccountView {
            cash_balance: Decimal::from(1000),
            ..AccountView::default()
        };
        let base_ts = 1_765_100_000_000_000_u64;
        let full_72h_mins = 72 * 60_u64;
        for min_i in 0..=full_72h_mins {
            let ts = base_ts + min_i * MINUTE_US;
            let btc_px = 100.0 * (1.0 + 0.08 * (min_i as f64 / (full_72h_mins as f64)));
            let eth_px = 100.0 * (1.0 - 0.08 * (min_i as f64 / (full_72h_mins as f64)));
            feed_minute_bar(&mut strat, &acct, ts, btc_px, eth_px);
        }
        let end_ts = base_ts + full_72h_mins * MINUTE_US;
        feed_l2_bbo(&mut strat, &acct, end_ts, (107.9, 108.1), (91.9, 92.1));

        let intents = strat.on_clock(end_ts, &acct);
        assert_eq!(intents.len(), 2, "{intents:?}");
        let total_gross_notional: Decimal = intents
            .iter()
            .map(|i| i.quantity.0 * i.price.unwrap().0)
            .sum();
        assert!(
            total_gross_notional <= Decimal::from(100),
            "summed IOC legs exceeded max_portfolio_notional=$100: {total_gross_notional} ({intents:?})"
        );
    }

    #[test]
    fn two_phase_portfolio_rotation_releases_reduce_only_capacity_before_opening_new_leg() {
        let precisions = vec![
            GbdtWickSymbolPrecisionConfig {
                symbol: "BTCUSDT".to_string(),
                tick_size: 0.1,
                qty_step: 0.01,
                min_order_qty: 0.01,
                min_notional_value: 5.0,
            },
            GbdtWickSymbolPrecisionConfig {
                symbol: "ETHUSDT".to_string(),
                tick_size: 0.1,
                qty_step: 0.01,
                min_order_qty: 0.01,
                min_notional_value: 5.0,
            },
            GbdtWickSymbolPrecisionConfig {
                symbol: "SOLUSDT".to_string(),
                tick_size: 0.1,
                qty_step: 0.01,
                min_order_qty: 0.01,
                min_notional_value: 5.0,
            },
        ];
        let mut strat = XsPolicyShadowStrategy::new(XsPolicyStrategyInit {
            name: "xs-rotation-test".to_string(),
            policy: test_policy(),
            precisions,
            initial_equity_usd: 1000.0,
            target_venue: VenueId::BYBIT_LINEAR,
            cross_spread: true,
            max_symbol_exposure: Decimal::from(100),
            max_order_notional: Decimal::from(100),
            max_portfolio_notional: Some(Decimal::from(200)),
            max_order_quantity: None,
            max_position_quantity: None,
        })
        .unwrap();

        // Current portfolio is at 100% of $200 gross cap: BTC +$100, ETH -$100, SOL $0.
        // Alpha rotates long leg from BTC (flat 100) to SOL (+12%), keeping ETH (-12%) short,
        // so target is [0, -100, +100].
        let mut acct = AccountView {
            cash_balance: Decimal::from(1000),
            ..AccountView::default()
        };
        acct.positions.insert(
            Symbol::new("BTCUSDT"),
            Position {
                symbol: Symbol::new("BTCUSDT"),
                quantity: Quantity(Decimal::ONE),
                avg_price: Price(Decimal::from(100)),
                unrealized_pnl: Decimal::ZERO,
                realized_pnl: Decimal::ZERO,
            },
        );
        acct.positions.insert(
            Symbol::new("ETHUSDT"),
            Position {
                symbol: Symbol::new("ETHUSDT"),
                quantity: Quantity(Decimal::from(-1)),
                avg_price: Price(Decimal::from(100)),
                unrealized_pnl: Decimal::ZERO,
                realized_pnl: Decimal::ZERO,
            },
        );

        let base_ts = 1_765_200_000_000_000_u64;
        let full_72h_mins = 72 * 60_u64;
        for min_i in 0..=full_72h_mins {
            let ts = base_ts + min_i * MINUTE_US;
            let frac = min_i as f64 / (full_72h_mins as f64);
            let btc_px = 100.0 + 0.05 * ((min_i % 2) as f64);
            let eth_px = 100.0 * (1.0 - 0.12 * frac);
            let sol_px = 100.0 * (1.0 + 0.12 * frac);
            for (sym, px) in [
                ("BTCUSDT", btc_px),
                ("ETHUSDT", eth_px),
                ("SOLUSDT", sol_px),
            ] {
                let p = Price(Decimal::from_f64(px).unwrap());
                let bar = MarketEvent::Bar(AggregatedBar {
                    symbol: Symbol::new(sym),
                    interval_ms: 60_000,
                    open_time: ts.saturating_sub(MINUTE_US),
                    close_time: ts,
                    open: p,
                    high: p,
                    low: p,
                    close: p,
                    volume: Quantity(Decimal::ONE),
                    quote_volume: None,
                    trade_count: 1,
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: MarketDataTimestamps::default(),
                });
                strat.on_market_event(&bar, &acct);
            }
        }
        let end_ts = base_ts + full_72h_mins * MINUTE_US;
        for (sym, b, a) in [
            ("BTCUSDT", 99.9, 100.1),
            ("ETHUSDT", 87.9, 88.1),
            ("SOLUSDT", 111.9, 112.1),
        ] {
            let q = MarketEvent::Quote(ports::TopOfBook {
                symbol: Symbol::new(sym),
                timestamp: end_ts,
                bid: BookLevel {
                    price: Price(Decimal::from_f64(b).unwrap()),
                    quantity: Quantity(Decimal::TEN),
                },
                ask: BookLevel {
                    price: Price(Decimal::from_f64(a).unwrap()),
                    quantity: Quantity(Decimal::TEN),
                },
                sequence: 1,
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: MarketDataTimestamps::default(),
            });
            strat.on_market_event(&q, &acct);
        }

        // Phase 1: only reduce-only closing/trimming leg(s) emit while gross=$200 is at the $200 cap
        let phase1 = strat.on_clock(end_ts, &acct);
        assert!(!phase1.is_empty(), "expected Phase 1 reduce-only order");
        assert!(
            phase1.iter().all(|i| strat.intent_is_reduce_only(i)),
            "Phase 1 emitted non-reduce-only expansion leg before capacity release: {phase1:?}"
        );
        assert!(
            phase1.iter().all(|i| i.symbol.as_str() != "SOLUSDT"),
            "SOLUSDT opening leg must wait for BTCUSDT reduction to fill: {phase1:?}"
        );

        // Register & complete BTCUSDT reduce-only fill -> gross drops from $200 to ~$88
        strat.observe_execution_state(
            &ExecutionEvent::OrderNew {
                order_id: OrderId("ord-btc-reduce-1".to_string()),
                client_order_id: None,
                account_id: None,
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Sell,
                quantity: phase1[0].quantity,
                requested_price: phase1[0].price,
                arrival_price: None,
                timestamp: end_ts + 500,
                venue: Some(VenueId::BYBIT_LINEAR),
                strategy_id: "xs-rotation-test".to_string(),
            },
            &acct,
        );
        acct.positions.remove(&Symbol::new("BTCUSDT"));
        strat.observe_execution_state(
            &ExecutionEvent::OrderCompleted {
                order_id: OrderId("ord-btc-reduce-1".to_string()),
                final_price: Price(Decimal::from_str("99.9").unwrap()),
                total_filled: phase1[0].quantity,
                timestamp: end_ts + 1_500,
            },
            &acct,
        );

        // Phase 2 immediately triggers on the next market tick (without waiting 1h) and opens SOLUSDT Buy!
        let tick = MarketEvent::Quote(ports::TopOfBook {
            symbol: Symbol::new("SOLUSDT"),
            timestamp: end_ts + 2_000,
            bid: BookLevel {
                price: Price(Decimal::from_str("111.9").unwrap()),
                quantity: Quantity(Decimal::TEN),
            },
            ask: BookLevel {
                price: Price(Decimal::from_str("112.1").unwrap()),
                quantity: Quantity(Decimal::TEN),
            },
            sequence: 2,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: MarketDataTimestamps::default(),
        });
        let phase2 = strat.on_market_event(&tick, &acct);
        assert!(
            phase2
                .iter()
                .any(|i| i.symbol.as_str() == "SOLUSDT" && i.side == Side::Buy),
            "expected Phase 2 SOLUSDT opening Buy leg after capacity release: {phase2:?}"
        );
    }

    #[test]
    fn cumulative_position_limit_via_strategy_factory_neutralizes_btc_eth_legs() {
        let precisions = vec![
            GbdtWickSymbolPrecisionConfig {
                symbol: "BTCUSDT".to_string(),
                tick_size: 0.1,
                qty_step: 0.0001,
                min_order_qty: 0.0001,
                min_notional_value: 5.0,
            },
            GbdtWickSymbolPrecisionConfig {
                symbol: "ETHUSDT".to_string(),
                tick_size: 0.1,
                qty_step: 0.001,
                min_order_qty: 0.001,
                min_notional_value: 5.0,
            },
        ];
        let risk_cfg = crate::system_builder::RiskConfig {
            global_notional_limit: Decimal::from(500),
            global_position_limit: Decimal::from_str("0.01").unwrap(),
            ..Default::default()
        };

        let strat_cfg = crate::system_builder::RuntimeStrategyConfig {
            name: "xs-pos-cap-test".to_string(),
            strategy_type: crate::system_builder::StrategyType::XsPolicy,
            symbols: vec![Symbol::new("BTCUSDT"), Symbol::new("ETHUSDT")],
            risk_limits: crate::system_builder::StrategyRiskLimits {
                max_notional: Decimal::from(500),
                max_position: Decimal::from_str("0.01").unwrap(),
                daily_loss_limit: Decimal::from(100),
                cooldown_ms: 100,
            },
            params: crate::system_builder::StrategyParams::XsPolicy {
                policy: Box::new(test_policy()),
                precisions,
                initial_equity_usd: 1000.0,
                target_venue: VenueId::BYBIT_LINEAR,
                cross_spread: true,
                max_symbol_exposure: Decimal::from(100),
                max_order_notional: Decimal::from(100),
                max_portfolio_notional: Some(Decimal::from(500)),
                max_order_quantity: Some(Decimal::from_str("0.1").unwrap()),
                max_position_quantity: None,
            },
        };
        let mut instances =
            super::super::strategy_factory::create_strategy_instances_from_config_with_risk(
                &strat_cfg,
                Some(&risk_cfg),
            )
            .unwrap();
        let strat = instances[0]
            .as_any()
            .downcast_ref::<XsPolicyShadowStrategy>()
            .unwrap();
        assert_eq!(
            strat.max_position_quantity,
            Some(Decimal::from_str("0.01").unwrap())
        );

        let dyn_strat = &mut *instances[0];
        let acct = AccountView {
            cash_balance: Decimal::from(1000),
            ..AccountView::default()
        };
        let base_ts = 1_765_300_000_000_000_u64;
        let full_72h_mins = 72 * 60_u64;
        for min_i in 0..=full_72h_mins {
            let ts = base_ts + min_i * MINUTE_US;
            let frac = min_i as f64 / (full_72h_mins as f64);
            let btc_px = 46_000.0 + 4_000.0 * frac; // ~50,000 (+8.7%)
            let eth_px = 2_200.0 - 200.0 * frac; // ~2,000 (-9.1%)
            for (sym, px) in [("BTCUSDT", btc_px), ("ETHUSDT", eth_px)] {
                let p = Price(Decimal::from_f64(px).unwrap());
                let bar = MarketEvent::Bar(AggregatedBar {
                    symbol: Symbol::new(sym),
                    interval_ms: 60_000,
                    open_time: ts.saturating_sub(MINUTE_US),
                    close_time: ts,
                    open: p,
                    high: p,
                    low: p,
                    close: p,
                    volume: Quantity(Decimal::ONE),
                    quote_volume: None,
                    trade_count: 1,
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: MarketDataTimestamps::default(),
                });
                dyn_strat.on_market_event(&bar, &acct);
            }
        }
        let end_ts = base_ts + full_72h_mins * MINUTE_US;
        for (sym, b, a) in [
            ("BTCUSDT", 49_999.9, 50_000.1),
            ("ETHUSDT", 1_999.9, 2_000.1),
        ] {
            let q = MarketEvent::Quote(ports::TopOfBook {
                symbol: Symbol::new(sym),
                timestamp: end_ts,
                bid: BookLevel {
                    price: Price(Decimal::from_f64(b).unwrap()),
                    quantity: Quantity(Decimal::TEN),
                },
                ask: BookLevel {
                    price: Price(Decimal::from_f64(a).unwrap()),
                    quantity: Quantity(Decimal::TEN),
                },
                sequence: 1,
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: MarketDataTimestamps::default(),
            });
            dyn_strat.on_market_event(&q, &acct);
        }

        let intents = dyn_strat.on_clock(end_ts, &acct);
        assert_eq!(intents.len(), 2, "{intents:?}");
        for intent in &intents {
            assert!(
                intent.quantity.0 <= Decimal::from_str("0.01").unwrap(),
                "exceeded global_position_limit=0.01: {intent:?}"
            );
        }
        let signed_notional_sum: f64 = intents
            .iter()
            .map(|i| {
                let n = (i.quantity.0 * i.price.unwrap().0).to_f64().unwrap();
                if i.side == Side::Buy {
                    n
                } else {
                    -n
                }
            })
            .sum();
        // Both legs are ~$20 (+0.0004 BTC = +$20, -0.010 ETH = -$19.999), dollar-neutral within 1 lot
        assert!(
            signed_notional_sum.abs() <= 5.0,
            "broken dollar neutrality under cumulative position limit: {signed_notional_sum} ({intents:?})"
        );
    }

    #[test]
    fn full_r28_oi_funding_basis_relational_features_and_lgbm_policy_execute_without_peer_bbo_contamination(
    ) {
        let lgbm_txt = [
            "tree",
            "version=v4",
            "num_class=1",
            "num_tree_per_iteration=1",
            "max_feature_idx=3",
            "objective=huber",
            "Tree=0",
            "num_leaves=2",
            "num_cat=0",
            "split_feature=0",
            "split_gain=1.0",
            "threshold=0.0",
            "decision_type=2",
            "left_child=-1",
            "right_child=-2",
            "leaf_value=-25.0 25.0",
            "end of trees",
            "",
        ]
        .join("\n");

        let mut policy = test_policy();
        policy.feature_names = vec![
            "cs_r28_oi_ret_24h".to_string(),
            "cs_r28_fund_last_bps".to_string(),
            "cs_r28_prem_bps".to_string(),
            "cs_xvenue_price_dev_bps".to_string(),
        ];
        policy.linear_weights = vec![vec![0.0, 0.0]; 4];
        policy.lgbm_models_by_horizon = Some(vec![vec![lgbm_txt.clone()], vec![lgbm_txt]]);
        policy.lgbm_blend_weight = Some(1.0);
        policy.optimizer.btc_beta_risk_multiplier = Some(2.0);
        policy.optimizer.spread_cost_multiplier = Some(0.5);
        policy.optimizer.impact_bps_at_unit_turnover = Some(4.0);

        let real_px_precisions = vec![
            GbdtWickSymbolPrecisionConfig {
                symbol: "BTCUSDT".to_string(),
                tick_size: 0.1,
                qty_step: 0.0001,
                min_order_qty: 0.0001,
                min_notional_value: 5.0,
            },
            GbdtWickSymbolPrecisionConfig {
                symbol: "ETHUSDT".to_string(),
                tick_size: 0.01,
                qty_step: 0.001,
                min_order_qty: 0.001,
                min_notional_value: 5.0,
            },
        ];
        let mut strat: Box<dyn Strategy> = Box::new(
            XsPolicyShadowStrategy::new(XsPolicyStrategyInit {
                name: "xs_r28_lgbm_full".to_string(),
                policy,
                precisions: real_px_precisions.clone(),
                initial_equity_usd: 1_000.0,
                target_venue: VenueId::BYBIT_LINEAR,
                cross_spread: false,
                max_symbol_exposure: Decimal::from(300),
                max_order_notional: Decimal::from(300),
                max_portfolio_notional: Some(Decimal::from(1_000)),
                max_order_quantity: None,
                max_position_quantity: None,
            })
            .expect("init R28 LightGBM XsPolicy strategy"),
        );

        let acct = AccountView::default();
        let base_ts = 1_780_000_000_000_000_u64;
        for m in 0..=(72 * 60_u64) {
            let ts = base_ts + m * MINUTE_US;
            let btc_px = 50_000.0 + 15.0 * ((m as f64) * 0.03).sin();
            let eth_px = 2_500.0 + 2.5 * ((m as f64) * 0.03).cos();
            for (sym, px) in [("BTCUSDT", btc_px), ("ETHUSDT", eth_px)] {
                let p = Price(Decimal::from_f64(px).unwrap());
                strat.on_market_event(
                    &MarketEvent::Bar(AggregatedBar {
                        symbol: Symbol::new(sym),
                        interval_ms: 60_000,
                        open_time: ts.saturating_sub(60_000_000),
                        close_time: ts,
                        open: p,
                        high: p,
                        low: p,
                        close: p,
                        volume: Quantity(Decimal::ONE),
                        quote_volume: None,
                        trade_count: 1,
                        source_venue: Some(VenueId::BYBIT_LINEAR),
                        timestamps: MarketDataTimestamps::default(),
                    }),
                    &acct,
                );
            }
            if m % 60 == 0 {
                let hr = m / 60;
                let btc_oi = 1.0e8 * (1.0 + 0.004 * (hr as f64));
                let eth_oi = 5.0e7 * (1.0 - 0.002 * (hr as f64));
                let next_fund_ms = 1_780_028_800_000 + (hr / 8) * 28_800_000;
                for (sym, oi, mk, ix, fl_bps) in [
                    ("BTCUSDT", btc_oi, btc_px * 1.0005, btc_px, 1.5),
                    ("ETHUSDT", eth_oi, eth_px * 0.9995, eth_px, -1.0),
                ] {
                    strat.on_market_event(
                        &MarketEvent::TickerMeta(ports::TickerMetaEvent {
                            symbol: Symbol::new(sym),
                            timestamp: ts,
                            open_interest_usd: Some(oi),
                            mark_price: Some(Price(Decimal::from_f64(mk).unwrap())),
                            index_price: Some(Price(Decimal::from_f64(ix).unwrap())),
                            funding_rate: Some(fl_bps * 1e-4),
                            next_funding_time_ms: Some(next_fund_ms),
                            funding_interval_hours: Some(8.0),
                            turnover_24h_usd: Some(1.5e8),
                            source_venue: Some(VenueId::BYBIT_LINEAR),
                            timestamps: MarketDataTimestamps::default(),
                        }),
                        &acct,
                    );
                    strat.on_market_event(
                        &MarketEvent::TickerMeta(ports::TickerMetaEvent {
                            symbol: Symbol::new(sym),
                            timestamp: ts,
                            open_interest_usd: None,
                            mark_price: Some(Price(Decimal::from_f64(ix * 1.0002).unwrap())),
                            index_price: Some(Price(Decimal::from_f64(ix).unwrap())),
                            funding_rate: Some(0.8e-4),
                            next_funding_time_ms: Some(next_fund_ms),
                            funding_interval_hours: Some(8.0),
                            turnover_24h_usd: Some(2.0e8),
                            source_venue: Some(VenueId::BINANCE_FUTURES),
                            timestamps: MarketDataTimestamps::default(),
                        }),
                        &acct,
                    );
                }
            }
        }
        let end_ts = base_ts + 72 * 60 * MINUTE_US;
        for (sym, b_px, a_px) in [
            ("BTCUSDT", 49_999.0, 50_001.0),
            ("ETHUSDT", 2_499.5, 2_500.5),
        ] {
            strat.on_market_event(
                &MarketEvent::Quote(ports::TopOfBook {
                    symbol: Symbol::new(sym),
                    timestamp: end_ts,
                    sequence: 10,
                    bid: BookLevel {
                        price: Price(Decimal::from_f64(b_px).unwrap()),
                        quantity: Quantity(Decimal::TEN),
                    },
                    ask: BookLevel {
                        price: Price(Decimal::from_f64(a_px).unwrap()),
                        quantity: Quantity(Decimal::TEN),
                    },
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: MarketDataTimestamps::default(),
                }),
                &acct,
            );
        }
        // Feed fresh peer Binance quote on BOTH symbols ($60,000 BTC, $2,500 ETH): populates relational
        // xvenue_price_dev_bps WITHOUT contaminating Bybit target limit order pricing ($49,999)!
        for (sym, b_px, a_px) in [
            ("BTCUSDT", 59_990.0, 60_010.0),
            ("ETHUSDT", 2_499.0, 2_501.0),
        ] {
            strat.on_market_event(
                &MarketEvent::Quote(ports::TopOfBook {
                    symbol: Symbol::new(sym),
                    timestamp: end_ts,
                    sequence: 99,
                    bid: BookLevel {
                        price: Price(Decimal::from_f64(b_px).unwrap()),
                        quantity: Quantity(Decimal::TEN),
                    },
                    ask: BookLevel {
                        price: Price(Decimal::from_f64(a_px).unwrap()),
                        quantity: Quantity(Decimal::TEN),
                    },
                    source_venue: Some(VenueId::BINANCE_FUTURES),
                    timestamps: MarketDataTimestamps::default(),
                }),
                &acct,
            );
        }

        let intents = strat.on_clock(end_ts, &acct);
        assert_eq!(
            intents.len(),
            2,
            "expected 2 dollar-neutral legs: {intents:?}"
        );
        let btc_intent = intents
            .iter()
            .find(|i| i.symbol == Symbol::new("BTCUSDT"))
            .expect("btc leg");
        assert_eq!(btc_intent.side, Side::Buy);
        assert_eq!(
            btc_intent.price.unwrap().0,
            Decimal::from_str("49999").unwrap(),
            "peer Binance quote must never overwrite Bybit target limit price"
        );

        // Peer Disconnect MUST invalidate peer reference quotes and block cross-venue rebalance fail-closed
        strat.on_market_event(
            &MarketEvent::Disconnect {
                symbol: Some(Symbol::new("BTCUSDT")),
                source_venue: Some(VenueId::BINANCE_FUTURES),
                reason: "peer_ws_closed".to_string(),
                connection_started_at: None,
            },
            &acct,
        );
        let disconnect_ts = end_ts + 60 * MINUTE_US;
        for (sym, b_px, a_px) in [
            ("BTCUSDT", 49_999.0, 50_001.0),
            ("ETHUSDT", 2_499.5, 2_500.5),
        ] {
            let mid = 0.5 * (b_px + a_px);
            let p = Price(Decimal::from_f64(mid).unwrap());
            strat.on_market_event(
                &MarketEvent::Bar(AggregatedBar {
                    symbol: Symbol::new(sym),
                    interval_ms: 60_000,
                    open_time: disconnect_ts.saturating_sub(60_000_000),
                    close_time: disconnect_ts,
                    open: p,
                    high: p,
                    low: p,
                    close: p,
                    volume: Quantity(Decimal::ONE),
                    quote_volume: None,
                    trade_count: 1,
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: MarketDataTimestamps::default(),
                }),
                &acct,
            );
            strat.on_market_event(
                &MarketEvent::Quote(ports::TopOfBook {
                    symbol: Symbol::new(sym),
                    timestamp: disconnect_ts,
                    sequence: 101,
                    bid: BookLevel {
                        price: Price(Decimal::from_f64(b_px).unwrap()),
                        quantity: Quantity(Decimal::TEN),
                    },
                    ask: BookLevel {
                        price: Price(Decimal::from_f64(a_px).unwrap()),
                        quantity: Quantity(Decimal::TEN),
                    },
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: MarketDataTimestamps::default(),
                }),
                &acct,
            );
        }
        let blocked_after_disconnect = strat.on_clock(disconnect_ts, &acct);
        assert!(
            blocked_after_disconnect.is_empty(),
            "peer Disconnect must fail-closed block cs_xvenue_price_dev_bps policy: {blocked_after_disconnect:?}"
        );
    }

    #[test]
    fn hourly_ts_zscore_168h_is_invariant_across_rebalance_cadences_and_missing_funding_fails_closed(
    ) {
        let mut pol_1h = test_policy();
        pol_1h.feature_names = vec![
            "ts_r28_ret_4h".to_string(),
            "ts_r28_fund_last_bps".to_string(),
        ];
        pol_1h.linear_weights = vec![vec![30.0, 30.0], vec![20.0, 20.0]];
        pol_1h.optimizer.rebalance_interval_millis = 3_600_000;

        let mut pol_8h = pol_1h.clone();
        pol_8h.optimizer.rebalance_interval_millis = 8 * 3_600_000;

        let mk_strat = |policy: FrozenXsAllocatorPolicyV1| {
            XsPolicyShadowStrategy::new(XsPolicyStrategyInit {
                name: "xs_ts_cadence".to_string(),
                policy,
                precisions: test_precisions(),
                initial_equity_usd: 1_000.0,
                target_venue: VenueId::BYBIT_LINEAR,
                cross_spread: false,
                max_symbol_exposure: Decimal::from(300),
                max_order_notional: Decimal::from(300),
                max_portfolio_notional: Some(Decimal::from(1_000)),
                max_order_quantity: None,
                max_position_quantity: None,
            })
            .unwrap()
        };

        let mut strat_no_fund = mk_strat(pol_1h.clone());
        let mut strat_1h = mk_strat(pol_1h);
        let mut strat_8h = mk_strat(pol_8h);
        let acct = AccountView::default();
        // Exact UTC hour boundary (`494_444 * 3_600_000_000` us).
        let base_ts = 1_779_998_400_000_000_u64;
        let rv = vec![30.0, 35.0];

        for m in 0..=(240 * 60_u64) {
            let ts = base_ts + m * MINUTE_US;
            let btc_px = 50_000.0 + 40.0 * ((m as f64) * 0.015).sin() + 0.25 * (m as f64);
            let eth_px = 2_000.0 + 8.0 * ((m as f64) * 0.021).cos() - 0.02 * (m as f64);
            feed_minute_bar(&mut strat_no_fund, &acct, ts, btc_px, eth_px);
            feed_minute_bar(&mut strat_1h, &acct, ts, btc_px, eth_px);
            feed_minute_bar(&mut strat_8h, &acct, ts, btc_px, eth_px);
            if m % 60 == 0 {
                let hr = m / 60;
                for (sym, px, fl_bps) in [
                    ("BTCUSDT", btc_px, 1.0 + 0.2 * ((hr as f64) * 0.3).sin()),
                    ("ETHUSDT", eth_px, -1.0 - 0.2 * ((hr as f64) * 0.3).cos()),
                ] {
                    let ev = MarketEvent::TickerMeta(ports::TickerMetaEvent {
                        symbol: Symbol::new(sym),
                        timestamp: ts,
                        open_interest_usd: Some(1.0e8),
                        mark_price: Some(Price(Decimal::from_f64(px).unwrap())),
                        index_price: Some(Price(Decimal::from_f64(px).unwrap())),
                        funding_rate: Some(fl_bps * 1e-4),
                        next_funding_time_ms: Some(1_780_027_200_000 + (hr / 8) * 28_800_000),
                        funding_interval_hours: Some(8.0),
                        turnover_24h_usd: Some(1.0e8),
                        source_venue: Some(VenueId::BYBIT_LINEAR),
                        timestamps: MarketDataTimestamps::default(),
                    });
                    strat_1h.on_market_event(&ev, &acct);
                    strat_8h.on_market_event(&ev, &acct);
                }
                if hr == 72 || hr == 150 {
                    // Partial `< 168h` TS standardization history must block solving fail-closed
                    // rather than emitting 0.0 or short-window z-scores.
                    assert!(
                        strat_1h
                            .build_cross_sectional_features(Some(ts / MINUTE_US), &rv)
                            .is_none(),
                        "partial TS history at hour {hr} (< 239h) must fail closed"
                    );
                }
                if (72..240).contains(&hr) {
                    // Poll 1h strategy every hour (including mid-hour at `:19` on even hours) while 8h only polls every 8h.
                    let _ = strat_1h.on_clock(ts, &acct);
                    if hr % 8 == 0 {
                        let _ = strat_8h.on_clock(ts, &acct);
                    }
                }
            }
            if m > 72 * 60 && m % 60 == 19 {
                let _ = strat_1h.on_clock(ts, &acct);
            }
        }
        let eval_min = (base_ts + 240 * 60 * MINUTE_US) / MINUTE_US;
        assert!(
            strat_no_fund
                .build_cross_sectional_features(Some(eval_min), &rv)
                .is_none(),
            "policy requesting ts_r28_fund_last_bps must fail closed when TickerMeta funding stream is absent"
        );
        let f_1h = strat_1h
            .build_cross_sectional_features(Some(eval_min), &rv)
            .expect("1h features after full 168h TS window");
        let f_8h = strat_8h
            .build_cross_sectional_features(Some(eval_min), &rv)
            .expect("8h features after full 168h TS window");
        assert_eq!(
            f_1h, f_8h,
            "168h time-series z-scores must not depend on rebalance cadence"
        );
    }

    #[test]
    fn kline_warmup_14405_bars_produces_startup_time_invariant_ts_zscore_at_mid_hour() {
        let mut pol = test_policy();
        pol.feature_names = vec![
            "ts_r28_ret_4h".to_string(),
            "ts_r28_rv_12h".to_string(),
            "ts_r28_log_tv24".to_string(),
        ];
        pol.linear_weights = vec![vec![25.0, 25.0], vec![-10.0, -10.0], vec![15.0, 15.0]];
        pol.optimizer.rebalance_interval_millis = 3_600_000;

        let mk_strat = || {
            XsPolicyShadowStrategy::new(XsPolicyStrategyInit {
                name: "xs_ts_warmup_invariance".to_string(),
                policy: pol.clone(),
                precisions: test_precisions(),
                initial_equity_usd: 1_000.0,
                target_venue: VenueId::BYBIT_LINEAR,
                cross_spread: false,
                max_symbol_exposure: Decimal::from(300),
                max_order_notional: Decimal::from(300),
                max_portfolio_notional: Some(Decimal::from(1_000)),
                max_order_quantity: None,
                max_position_quantity: None,
            })
            .unwrap()
        };

        let mut strat_long_running = mk_strat();
        let mut strat_restarted_14405 = mk_strat();
        let mut strat_underwarmed_4325 = mk_strat();
        let acct = AccountView::default();
        let base_ts = 1_779_998_400_000_000_u64; // Exact UTC hour boundary
        let end_m = 250 * 60 + 37_u64; // Mid-hour evaluation at 10:37 UTC
        let start_14405 = end_m - 14_405 + 1;
        let start_4325 = end_m - 4_325 + 1;

        for m in 0..=end_m {
            let ts = base_ts + m * MINUTE_US;
            let btc_px = 50_000.0 + 55.0 * ((m as f64) * 0.013).sin() + 0.18 * (m as f64);
            let eth_px = 2_400.0 + 11.0 * ((m as f64) * 0.019).cos() - 0.01 * (m as f64);
            feed_minute_bar(&mut strat_long_running, &acct, ts, btc_px, eth_px);
            if m >= 72 * 60 && m % 60 == 23 {
                let _ = strat_long_running.on_clock(ts, &acct);
            }
            if m >= start_14405 {
                feed_minute_bar(&mut strat_restarted_14405, &acct, ts, btc_px, eth_px);
            }
            if m >= start_4325 {
                feed_minute_bar(&mut strat_underwarmed_4325, &acct, ts, btc_px, eth_px);
            }
        }

        let eval_min = (base_ts + end_m * MINUTE_US) / MINUTE_US;
        let rv = vec![28.0, 34.0];
        assert!(
            strat_underwarmed_4325
                .build_cross_sectional_features(Some(eval_min), &rv)
                .is_none(),
            "4325 warmup bars (< 240h) must fail closed for ts_r28_* policies"
        );
        let f_long = strat_long_running
            .build_cross_sectional_features(Some(eval_min), &rv)
            .expect("long-running TS features");
        let f_restart = strat_restarted_14405
            .build_cross_sectional_features(Some(eval_min), &rv)
            .expect("14405-bar warmed TS features");
        assert_eq!(
            f_long, f_restart,
            "14405-bar kline warmup must produce startup-time-invariant 168h TS z-scores at mid-hour evaluation"
        );
    }

    #[test]
    fn confirmed_kline_deduplicates_trade_turnover_and_infers_4h_funding_interval_without_8h_latch()
    {
        let mut pol = test_policy();
        pol.feature_names = vec![
            "raw_r28_log_tv24".to_string(),
            "raw_r28_tv_surge".to_string(),
            "raw_funding_interval_mismatch_h".to_string(),
            "raw_xvenue_funding_spread_bps".to_string(),
        ];
        pol.linear_weights = vec![vec![1.0, 1.0]; 4];

        let mk_strat = || {
            XsPolicyShadowStrategy::new(XsPolicyStrategyInit {
                name: "xs_tv_fund_dedup".to_string(),
                policy: pol.clone(),
                precisions: test_precisions(),
                initial_equity_usd: 1_000.0,
                target_venue: VenueId::BYBIT_LINEAR,
                cross_spread: false,
                max_symbol_exposure: Decimal::from(300),
                max_order_notional: Decimal::from(300),
                max_portfolio_notional: Some(Decimal::from(1_000)),
                max_order_quantity: None,
                max_position_quantity: None,
            })
            .unwrap()
        };

        let mut strat_bars_only = mk_strat();
        let mut strat_bars_and_trades = mk_strat();
        let acct = AccountView::default();
        let base_ts = 1_780_000_000_000_000_u64;

        for m in 0..=(72 * 60_u64) {
            let close_ts = base_ts + m * MINUTE_US;
            let open_ts = close_ts.saturating_sub(MINUTE_US);
            let btc_px = 50_000.0 + 25.0 * ((m as f64) * 0.02).sin();
            let eth_px = 2_500.0 + 4.0 * ((m as f64) * 0.02).cos();
            for (sym, px, tv_usd) in [
                ("BTCUSDT", btc_px, 100_000.0),
                ("ETHUSDT", eth_px, 40_000.0),
            ] {
                let p = Price(Decimal::from_f64(px).unwrap());
                let qv = Decimal::from_f64(tv_usd).unwrap();
                if m > 0 {
                    // Emit intra-minute publicTrade in [open_ts, close_ts) BEFORE the confirmed 1m Bar closes
                    let tr_qty = Decimal::from_f64(tv_usd / px).unwrap();
                    strat_bars_and_trades.on_market_event(
                        &MarketEvent::Trade(ports::Trade {
                            symbol: Symbol::new(sym),
                            timestamp: open_ts + 20_000_000,
                            price: p,
                            quantity: Quantity(tr_qty),
                            side: Side::Buy,
                            trade_id: format!("t-{sym}-{m}"),
                            source_venue: Some(VenueId::BYBIT_LINEAR),
                            timestamps: MarketDataTimestamps::default(),
                            aggregate: None,
                        }),
                        &acct,
                    );
                }
                let bar = MarketEvent::Bar(AggregatedBar {
                    symbol: Symbol::new(sym),
                    interval_ms: 60_000,
                    open_time: open_ts,
                    close_time: close_ts,
                    open: p,
                    high: p,
                    low: p,
                    close: p,
                    volume: Quantity(Decimal::ONE),
                    quote_volume: Some(qv),
                    trade_count: 10,
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: MarketDataTimestamps::default(),
                });
                strat_bars_only.on_market_event(&bar, &acct);
                strat_bars_and_trades.on_market_event(&bar, &acct);
            }

            if m % 60 == 0 {
                let hr = m / 60;
                // Omit `funding_interval_hours` (`None`), advancing `next_funding_time_ms` every 4 hours!
                let next_4h_ms = 1_780_014_400_000 + (hr / 4) * (4 * 3_600_000);
                let next_8h_ms = 1_780_028_800_000 + (hr / 8) * (8 * 3_600_000);
                for (sym, px) in [("BTCUSDT", btc_px), ("ETHUSDT", eth_px)] {
                    let target_meta = MarketEvent::TickerMeta(ports::TickerMetaEvent {
                        symbol: Symbol::new(sym),
                        timestamp: close_ts,
                        open_interest_usd: Some(1.0e8),
                        mark_price: Some(Price(Decimal::from_f64(px).unwrap())),
                        index_price: Some(Price(Decimal::from_f64(px).unwrap())),
                        funding_rate: Some(2.0e-4), // 2.0 bps per 4h -> 0.50 bps/h
                        next_funding_time_ms: Some(next_4h_ms),
                        funding_interval_hours: None,
                        turnover_24h_usd: None,
                        source_venue: Some(VenueId::BYBIT_LINEAR),
                        timestamps: MarketDataTimestamps::default(),
                    });
                    let peer_meta = MarketEvent::TickerMeta(ports::TickerMetaEvent {
                        symbol: Symbol::new(sym),
                        timestamp: close_ts,
                        open_interest_usd: None,
                        mark_price: Some(Price(Decimal::from_f64(px).unwrap())),
                        index_price: Some(Price(Decimal::from_f64(px).unwrap())),
                        funding_rate: Some(1.6e-4), // 1.6 bps per 8h -> 0.20 bps/h
                        next_funding_time_ms: Some(next_8h_ms),
                        funding_interval_hours: None,
                        turnover_24h_usd: None,
                        source_venue: Some(VenueId::BINANCE_FUTURES),
                        timestamps: MarketDataTimestamps::default(),
                    });
                    for s in [&mut strat_bars_only, &mut strat_bars_and_trades] {
                        s.on_market_event(&target_meta, &acct);
                        s.on_market_event(&peer_meta, &acct);
                    }
                }
                if hr == 0 {
                    // Before the first settlement rollover, interval is NOT yet confirmed -> must NOT latch 8h!
                    assert!(!strat_bars_only.states[0].has_explicit_funding_interval);
                }
            }
        }

        let eval_min = (base_ts + 72 * 60 * MINUTE_US) / MINUTE_US;
        let rv = vec![25.0, 30.0];
        let f_bars = strat_bars_only
            .build_cross_sectional_features(Some(eval_min), &rv)
            .expect("bars-only features");
        let f_both = strat_bars_and_trades
            .build_cross_sectional_features(Some(eval_min), &rv)
            .expect("bars+trades features");
        assert_eq!(
            f_bars, f_both,
            "confirmed kline turnover must deduplicate intra-minute trade turnover"
        );
        // BTC 24h turnover = 24 * 60 * $100,000 = $144,000,000 -> ln(1 + 144_000_000) ~= 18.7853
        assert!(
            (f_both[0][0] - (1.0_f64 + 144_000_000.0).ln()).abs() < 1e-6,
            "unexpected 24h log turnover: {}",
            f_both[0][0]
        );
        // Inferred 4h target vs 8h peer -> mismatch == 4.0h, hourly funding spread == 0.50 - 0.20 == 0.30 bps/h
        assert!(
            (f_both[0][2] - 4.0).abs() < 1e-6,
            "expected 4.0h mismatch, got {}",
            f_both[0][2]
        );
        assert!(
            (f_both[0][3] - 0.30).abs() < 1e-6,
            "expected 0.30 bps/h spread, got {}",
            f_both[0][3]
        );

        // Trade-only volume updates after Quotes/Bars freeze (> 15m) MUST NOT extend stale close freshness!
        let stale_ts = base_ts + (72 * 60 + 20) * MINUTE_US;
        for (sym, px) in [("BTCUSDT", 50_000.0), ("ETHUSDT", 2_500.0)] {
            let p = Price(Decimal::from_f64(px).unwrap());
            strat_bars_and_trades.on_market_event(
                &MarketEvent::Trade(ports::Trade {
                    symbol: Symbol::new(sym),
                    timestamp: stale_ts,
                    price: p,
                    quantity: Quantity(Decimal::ONE),
                    side: Side::Buy,
                    trade_id: format!("stale-tr-{sym}"),
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: MarketDataTimestamps::default(),
                    aggregate: None,
                }),
                &acct,
            );
        }
        assert!(
            strat_bars_and_trades
                .build_cross_sectional_features(Some(stale_ts / MINUTE_US), &rv)
                .is_none(),
            "volume-only Trade events must not refresh stale close prices when Quote/Bar stops"
        );

        // Cold-start partial funding history (< 24h) MUST fail closed for `r28_fund_cum_24h`!
        let mut pol_cum24 = test_policy();
        pol_cum24.feature_names = vec!["raw_r28_fund_cum_24h".to_string()];
        pol_cum24.linear_weights = vec![vec![1.0, 1.0]];
        let mut strat_cum24 = XsPolicyShadowStrategy::new(XsPolicyStrategyInit {
            name: "xs_cum24_coldstart".to_string(),
            policy: pol_cum24,
            precisions: test_precisions(),
            initial_equity_usd: 1_000.0,
            target_venue: VenueId::BYBIT_LINEAR,
            cross_spread: false,
            max_symbol_exposure: Decimal::from(300),
            max_order_notional: Decimal::from(300),
            max_portfolio_notional: Some(Decimal::from(1_000)),
            max_order_quantity: None,
            max_position_quantity: None,
        })
        .unwrap();
        for m in 0..=(72 * 60_u64) {
            let ts = base_ts + m * MINUTE_US;
            feed_minute_bar(&mut strat_cum24, &acct, ts, 50_000.0, 2_500.0);
        }
        // Only 1 hour of funding arrives after 72h kline warmup -> insufficient for 24h cumulative funding!
        let end_72_ts = base_ts + 72 * 60 * MINUTE_US;
        for (sym, px) in [("BTCUSDT", 50_000.0), ("ETHUSDT", 2_500.0)] {
            strat_cum24.on_market_event(
                &MarketEvent::TickerMeta(ports::TickerMetaEvent {
                    symbol: Symbol::new(sym),
                    timestamp: end_72_ts,
                    open_interest_usd: Some(1.0e8),
                    mark_price: Some(Price(Decimal::from_f64(px).unwrap())),
                    index_price: Some(Price(Decimal::from_f64(px).unwrap())),
                    funding_rate: Some(1.0e-4),
                    next_funding_time_ms: Some(1_780_028_800_000),
                    funding_interval_hours: Some(8.0),
                    turnover_24h_usd: Some(1.0e8),
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: MarketDataTimestamps::default(),
                }),
                &acct,
            );
        }
        assert!(
            strat_cum24
                .build_cross_sectional_features(Some(end_72_ts / MINUTE_US), &rv)
                .is_none(),
            "single post-warmup funding tick must fail closed when policy requires 24h cumulative funding"
        );

        // Once 72h of contiguous 8h settlements exist, a 16h ticker blackout that skips 2 settlements
        // MUST block `r28_fund_cum_24h` until a fresh 24h contiguous window ages out the gap!
        let mut pol_gap24 = test_policy();
        pol_gap24.feature_names = vec!["raw_r28_fund_cum_24h".to_string()];
        pol_gap24.linear_weights = vec![vec![1.0, 1.0]];
        let mut strat_gap24 = XsPolicyShadowStrategy::new(XsPolicyStrategyInit {
            name: "xs_cum24_gap".to_string(),
            policy: pol_gap24,
            precisions: test_precisions(),
            initial_equity_usd: 1_000.0,
            target_venue: VenueId::BYBIT_LINEAR,
            cross_spread: false,
            max_symbol_exposure: Decimal::from(300),
            max_order_notional: Decimal::from(300),
            max_portfolio_notional: Some(Decimal::from(1_000)),
            max_order_quantity: None,
            max_position_quantity: None,
        })
        .unwrap();
        for m in 0..=(113 * 60_u64) {
            let ts = base_ts + m * MINUTE_US;
            feed_minute_bar(&mut strat_gap24, &acct, ts, 50_000.0, 2_500.0);
            if m % 15 == 0 && m % 60 != 0 {
                let hr_cur = m / 60;
                // Emit realistic Bybit partial-delta tickers carrying ONLY `funding_rate` (`next_funding_time_ms: None`)
                // outside the blackout window: must preserve cumulative funding continuity!
                if !(73..=88).contains(&hr_cur) {
                    for sym in ["BTCUSDT", "ETHUSDT"] {
                        strat_gap24.on_market_event(
                            &MarketEvent::TickerMeta(ports::TickerMetaEvent {
                                symbol: Symbol::new(sym),
                                timestamp: ts,
                                open_interest_usd: None,
                                mark_price: None,
                                index_price: None,
                                funding_rate: Some(1.0e-4),
                                next_funding_time_ms: None,
                                funding_interval_hours: None,
                                turnover_24h_usd: None,
                                source_venue: Some(VenueId::BYBIT_LINEAR),
                                timestamps: MarketDataTimestamps::default(),
                            }),
                            &acct,
                        );
                    }
                }
            }
            if m % 60 == 0 {
                let hr = m / 60;
                // Simulate a 16h funding ticker blackout across hr = 73..=88 (missing hr=80 and hr=88 settlements!)
                if !(73..=88).contains(&hr) {
                    let nft = 1_780_028_800_000 + (hr / 8) * 28_800_000;
                    for (sym, px) in [("BTCUSDT", 50_000.0), ("ETHUSDT", 2_500.0)] {
                        strat_gap24.on_market_event(
                            &MarketEvent::TickerMeta(ports::TickerMetaEvent {
                                symbol: Symbol::new(sym),
                                timestamp: ts,
                                open_interest_usd: Some(1.0e8),
                                mark_price: Some(Price(Decimal::from_f64(px).unwrap())),
                                index_price: Some(Price(Decimal::from_f64(px).unwrap())),
                                funding_rate: Some(1.0e-4),
                                next_funding_time_ms: Some(nft),
                                funding_interval_hours: Some(8.0),
                                turnover_24h_usd: Some(1.0e8),
                                source_venue: Some(VenueId::BYBIT_LINEAR),
                                timestamps: MarketDataTimestamps::default(),
                            }),
                            &acct,
                        );
                    }
                }
                if hr == 72 {
                    assert!(
                        strat_gap24
                            .build_cross_sectional_features(Some(ts / MINUTE_US), &rv)
                            .is_some(),
                        "contiguous 72h funding history should be ready at hr=72"
                    );
                } else if hr == 89 || hr == 112 {
                    assert!(
                        strat_gap24
                            .build_cross_sectional_features(Some(ts / MINUTE_US), &rv)
                            .is_none(),
                        "missed settlements in trailing 24h must block r28_fund_cum_24h at hr={hr}"
                    );
                } else if hr == 113 {
                    let recovered = strat_gap24
                        .build_cross_sectional_features(Some(ts / MINUTE_US), &rv)
                        .expect(
                            "24 contiguous hours after hr=89 reconnect should recover at hr=113",
                        );
                    // In [90..=113] (24 hours), settlements occurred at hr=96, 104, 112 -> 3 * 1.0 bps = 3.0 bps!
                    assert!(
                        (recovered[0][0] - 3.0).abs() < 1e-6,
                        "expected exact 3.0 bps settled over recovered 24h window, got {}",
                        recovered[0][0]
                    );
                }
            }
        }

        // BTC-relative features (`ts_r28_rel_btc_4h`) without `BTCUSDT` in universe MUST fail closed at init!
        let mut pol_no_btc = test_policy();
        pol_no_btc.feature_names = vec!["ts_r28_rel_btc_4h".to_string()];
        pol_no_btc.linear_weights = vec![vec![1.0, 1.0]];
        let eth_sol_precs = vec![
            GbdtWickSymbolPrecisionConfig {
                symbol: "ETHUSDT".to_string(),
                tick_size: 0.1,
                qty_step: 0.01,
                min_order_qty: 0.01,
                min_notional_value: 5.0,
            },
            GbdtWickSymbolPrecisionConfig {
                symbol: "SOLUSDT".to_string(),
                tick_size: 0.01,
                qty_step: 0.1,
                min_order_qty: 0.1,
                min_notional_value: 5.0,
            },
        ];
        assert!(
            XsPolicyShadowStrategy::new(XsPolicyStrategyInit {
                name: "xs_missing_btc".to_string(),
                policy: pol_no_btc,
                precisions: eth_sol_precs,
                initial_equity_usd: 1_000.0,
                target_venue: VenueId::BYBIT_LINEAR,
                cross_spread: false,
                max_symbol_exposure: Decimal::from(300),
                max_order_notional: Decimal::from(300),
                max_portfolio_notional: Some(Decimal::from(1_000)),
                max_order_quantity: None,
                max_position_quantity: None,
            })
            .is_err(),
            "BTC-relative feature policy without BTCUSDT benchmark must fail closed"
        );

        // OI lookback endpoint older than 1h (e.g. only hour 0 and hour 100 observed for `r28_oi_ret_4h`)
        // MUST fail closed instead of forward-filling a 100-hour OI change into `r28_oi_ret_4h`!
        let mut pol_oi4 = test_policy();
        pol_oi4.feature_names = vec!["raw_r28_oi_ret_4h".to_string()];
        pol_oi4.linear_weights = vec![vec![1.0, 1.0]];
        let mut strat_oi4 = XsPolicyShadowStrategy::new(XsPolicyStrategyInit {
            name: "xs_oi4_stale_endpoint".to_string(),
            policy: pol_oi4,
            precisions: test_precisions(),
            initial_equity_usd: 1_000.0,
            target_venue: VenueId::BYBIT_LINEAR,
            cross_spread: false,
            max_symbol_exposure: Decimal::from(300),
            max_order_notional: Decimal::from(300),
            max_portfolio_notional: Some(Decimal::from(1_000)),
            max_order_quantity: None,
            max_position_quantity: None,
        })
        .unwrap();
        for m in 0..=(100 * 60_u64) {
            let ts = base_ts + m * MINUTE_US;
            feed_minute_bar(&mut strat_oi4, &acct, ts, 50_000.0, 2_500.0);
            if m == 0 || m == 100 * 60 {
                for (sym, px) in [("BTCUSDT", 50_000.0), ("ETHUSDT", 2_500.0)] {
                    strat_oi4.on_market_event(
                        &MarketEvent::TickerMeta(ports::TickerMetaEvent {
                            symbol: Symbol::new(sym),
                            timestamp: ts,
                            open_interest_usd: Some(if m == 0 { 1.0e8 } else { 1.2e8 }),
                            mark_price: Some(Price(Decimal::from_f64(px).unwrap())),
                            index_price: Some(Price(Decimal::from_f64(px).unwrap())),
                            funding_rate: Some(1.0e-4),
                            next_funding_time_ms: Some(1_780_400_000_000),
                            funding_interval_hours: Some(8.0),
                            turnover_24h_usd: Some(1.0e8),
                            source_venue: Some(VenueId::BYBIT_LINEAR),
                            timestamps: MarketDataTimestamps::default(),
                        }),
                        &acct,
                    );
                }
            }
        }
        assert!(
            strat_oi4
                .build_cross_sectional_features(
                    Some((base_ts + 100 * 60 * MINUTE_US) / MINUTE_US),
                    &rv
                )
                .is_none(),
            "stale 100h-old OI endpoint must not satisfy 4h OI return lookback"
        );
    }
}
