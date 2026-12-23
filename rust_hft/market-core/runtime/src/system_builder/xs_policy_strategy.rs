//! Deterministic multi-symbol cross-sectional cost-aware Paper/Shadow strategy runtime.

use super::GbdtWickSymbolPrecisionConfig;
use hft_core::{
    AssetClass, ComplianceContext, HftError, HftResult, OrderId, OrderType, Price, ProductType,
    Quantity, Side, Symbol, TimeInForce, Timestamp, VenueId,
};
use hft_model_runtime::xs_policy::{
    FrozenXsAllocatorPolicyV1, XsRuntimeExposureCaps, XsRuntimeFeature,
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
const RV_WINDOW_HOURS: usize = 72;
const MAX_MINUTE_CLOSE_LEN: usize = RV_WINDOW_HOURS * 60 + 4;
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
    minute_closes: VecDeque<(u64, Timestamp, f64)>,
}

fn decimal_from_clean_f64(value: f64) -> Option<Decimal> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    Decimal::from_str(&format!("{value}")).ok()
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

    fn record_bar_close(&mut self, close_time_us: Timestamp, close_dec: Decimal) {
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
            self.record_timed_price(close_time_us, c);
        }
    }

    fn record_trade_price(&mut self, trade_ts_us: Timestamp, px_dec: Decimal) {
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
        if self.minute_closes.is_empty() {
            if let Some(px) = px_dec.to_f64() {
                self.record_timed_price(trade_ts_us, px);
            }
        }
    }

    fn record_timed_price(&mut self, ts_us: Timestamp, px_f64: f64) {
        if !px_f64.is_finite() || px_f64 <= 0.0 {
            return;
        }
        let min_bucket = ts_us / MINUTE_US;
        if let Some((last_bucket, last_ts, last_px)) = self.minute_closes.back_mut() {
            if min_bucket == *last_bucket {
                if ts_us >= *last_ts {
                    *last_ts = ts_us;
                    *last_px = px_f64;
                }
                return;
            }
            if min_bucket > *last_bucket {
                if self.minute_closes.len() >= MAX_MINUTE_CLOSE_LEN {
                    self.minute_closes.pop_front();
                }
                self.minute_closes.push_back((min_bucket, ts_us, px_f64));
                return;
            }
        } else {
            self.minute_closes.push_back((min_bucket, ts_us, px_f64));
            return;
        }

        // Out-of-order historical sample for an earlier minute bucket: update in-place only if newer
        // within that earlier minute, or insert in sorted bucket order without disturbing newer buckets.
        let mut insert_idx = self.minute_closes.len();
        for (idx, (b, sample_ts, sample_px)) in self.minute_closes.iter_mut().enumerate().rev() {
            if *b == min_bucket {
                if ts_us >= *sample_ts {
                    *sample_ts = ts_us;
                    *sample_px = px_f64;
                }
                return;
            }
            if *b < min_bucket {
                insert_idx = idx + 1;
                break;
            }
            insert_idx = idx;
        }
        if insert_idx == 0 && self.minute_closes.len() >= MAX_MINUTE_CLOSE_LEN {
            return;
        }
        self.minute_closes
            .insert(insert_idx, (min_bucket, ts_us, px_f64));
        while self.minute_closes.len() > MAX_MINUTE_CLOSE_LEN {
            self.minute_closes.pop_front();
        }
    }

    fn current_fresh_price(&self, eval_min: Option<u64>) -> Option<(u64, f64)> {
        let &(cur_min, _, cur_px) = self.minute_closes.back()?;
        if !cur_px.is_finite() || cur_px <= 0.0 {
            return None;
        }
        if let Some(ev) = eval_min {
            if ev < cur_min || ev.saturating_sub(cur_min) > MAX_BUCKET_STALENESS_MINS {
                return None;
            }
        }
        Some((cur_min, cur_px))
    }

    fn price_at_or_before_minute(&self, target_min: u64) -> Option<(u64, f64)> {
        for &(b, _, px) in self.minute_closes.iter().rev() {
            if b <= target_min {
                if target_min.saturating_sub(b) <= MAX_BUCKET_STALENESS_MINS
                    && px.is_finite()
                    && px > 0.0
                {
                    return Some((b, px));
                }
                return None;
            }
        }
        None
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
}

pub struct XsPolicyShadowStrategy {
    name: String,
    policy: FrozenXsAllocatorPolicyV1,
    parsed_features: Vec<XsRuntimeFeature>,
    states: Vec<SymbolMarketState>,
    index_by_symbol: HashMap<Symbol, usize>,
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
        init.policy
            .validate()
            .map_err(|err| HftError::Config(format!("invalid XsPolicy bundle: {err}")))?;
        let parsed_features = init
            .policy
            .parsed_features()
            .map_err(|err| HftError::Config(format!("unsupported XsPolicy feature: {err}")))?;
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
            parsed_features,
            states,
            index_by_symbol,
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

    fn effective_equity_usd(&self, account: &AccountView) -> f64 {
        let acct_eq = account.equity().to_f64().unwrap_or(0.0);
        if acct_eq.is_finite() && acct_eq > 1.0 {
            acct_eq
        } else {
            self.initial_equity_usd
        }
    }

    fn build_cross_sectional_features(
        &self,
        eval_min: Option<u64>,
        rv_bps: &[f64],
    ) -> Option<Vec<Vec<f64>>> {
        let n_syms = self.states.len();
        let n_feats = self.parsed_features.len();
        let mut matrix = vec![vec![0.0_f64; n_feats]; n_syms];

        for (fi, &spec) in self.parsed_features.iter().enumerate() {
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
            if let Some(&(_, ts, _)) = st.minute_closes.back() {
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

        let scores = self.policy.predict_blended_scores(&features).ok()?;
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
        let decision = self
            .policy
            .optimize_target_weights_with_caps(&scores, &rv_bps, &current_weights, runtime_caps)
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

    fn ingest_market_event(&mut self, event: &MarketEvent) -> Option<Timestamp> {
        match event {
            MarketEvent::Quote(q) => {
                if let Some(&idx) = self.index_by_symbol.get(&q.symbol) {
                    self.states[idx].record_quote_decimal(
                        Some(q.timestamp),
                        q.bid.price.0,
                        q.ask.price.0,
                    );
                }
                Some(q.timestamp)
            }
            MarketEvent::Bar(bar) => {
                if let Some(&idx) = self.index_by_symbol.get(&bar.symbol) {
                    self.states[idx].record_bar_close(bar.close_time, bar.close.0);
                }
                Some(bar.close_time)
            }
            MarketEvent::Trade(tr) => {
                if let Some(&idx) = self.index_by_symbol.get(&tr.symbol) {
                    self.states[idx].record_trade_price(tr.timestamp, tr.price.0);
                }
                Some(tr.timestamp)
            }
            MarketEvent::Snapshot(snap) => {
                if let Some(&idx) = self.index_by_symbol.get(&snap.symbol) {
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
                Some(snap.timestamp)
            }
            MarketEvent::Update(upd) => Some(upd.timestamp),
            MarketEvent::Disconnect { symbol, .. } => {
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
        }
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
            if let Some(book) = context.book {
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
}
