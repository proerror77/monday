//! Deterministic multi-symbol cross-sectional cost-aware Paper/Shadow strategy runtime.

use super::GbdtWickSymbolPrecisionConfig;
use hft_core::{
    AssetClass, ComplianceContext, HftError, HftResult, OrderId, OrderType, Price, ProductType,
    Quantity, Side, Symbol, TimeInForce, Timestamp, VenueId,
};
use hft_model_runtime::xs_policy::{FrozenXsAllocatorPolicyV1, XsRuntimeFeature};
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
    minute_closes: VecDeque<(u64, f64)>,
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
            minute_closes: VecDeque::with_capacity(128),
        })
    }

    fn mid_f64(&self) -> Option<f64> {
        self.mid
            .and_then(|d| d.to_f64())
            .filter(|v| v.is_finite() && *v > 0.0)
    }

    fn record_quote_decimal(&mut self, ts_us: Option<Timestamp>, bid: Decimal, ask: Decimal) {
        if bid > Decimal::ZERO && ask >= bid {
            self.bid = Some(bid);
            self.ask = Some(ask);
            let mid = (bid + ask) / Decimal::from(2);
            self.mid = Some(mid);
            if let (Some(ts), Some(mid_f)) = (ts_us, mid.to_f64()) {
                self.record_timed_price(ts, mid_f);
            }
        }
    }

    fn record_timed_price(&mut self, ts_us: Timestamp, px_dec_or_f64: f64) {
        if !px_dec_or_f64.is_finite() || px_dec_or_f64 <= 0.0 {
            return;
        }
        if let Some(d) = decimal_from_clean_f64(px_dec_or_f64) {
            self.mid = Some(d);
        }
        let min_bucket = ts_us / MINUTE_US;
        if let Some((last_bucket, last_px)) = self.minute_closes.back_mut() {
            if min_bucket == *last_bucket {
                *last_px = px_dec_or_f64;
                return;
            }
            if min_bucket < *last_bucket {
                return;
            }
        }
        if self.minute_closes.len() >= MAX_MINUTE_CLOSE_LEN {
            self.minute_closes.pop_front();
        }
        self.minute_closes.push_back((min_bucket, px_dec_or_f64));
    }

    fn current_fresh_price(&self, eval_min: Option<u64>) -> Option<(u64, f64)> {
        let &(cur_min, cur_px) = self.minute_closes.back()?;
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
        for &(b, px) in self.minute_closes.iter().rev() {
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
    last_rebalance_ts_us: Option<Timestamp>,
    open_orders: HashMap<OrderId, Symbol>,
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
            last_rebalance_ts_us: None,
            open_orders: HashMap::new(),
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
        if let Some(prev_ts) = self.last_rebalance_ts_us {
            if timestamp.saturating_sub(prev_ts) < interval_us {
                return Vec::new();
            }
        }

        let eval_min = Some(timestamp / MINUTE_US);
        if self.states.iter().any(|st| st.mid.is_none()) {
            for oid in self.open_orders.keys() {
                self.pending_cancels.push(oid.clone());
            }
            return Vec::new();
        }
        let mut rv_bps = Vec::with_capacity(self.states.len());
        for st in &self.states {
            let Some(rv) = st.realized_vol_bps(eval_min) else {
                for oid in self.open_orders.keys() {
                    self.pending_cancels.push(oid.clone());
                }
                return Vec::new();
            };
            rv_bps.push(rv);
        }
        let Some(features) = self.build_cross_sectional_features(eval_min, &rv_bps) else {
            for oid in self.open_orders.keys() {
                self.pending_cancels.push(oid.clone());
            }
            return Vec::new();
        };

        self.last_rebalance_ts_us = Some(timestamp);

        // Cancel any resting PostOnly orders from prior rebalances and withhold new orders on those
        // symbols until cancellation settles so stacked multi-round limit orders never over-fill.
        let mut busy_symbols: HashSet<Symbol> = HashSet::new();
        for (oid, sym) in &self.open_orders {
            self.pending_cancels.push(oid.clone());
            busy_symbols.insert(sym.clone());
        }
        if let Some(lview) = ledger {
            for st in &self.states {
                if lview.has_open_order_for_strategy_symbol(&self.name, &st.symbol) {
                    busy_symbols.insert(st.symbol.clone());
                }
            }
        }

        let equity_usd = self.effective_equity_usd(account);
        let mut current_weights = Vec::with_capacity(self.states.len());
        let mut current_notionals = Vec::with_capacity(self.states.len());

        for st in &self.states {
            let mid = st.mid_f64().unwrap_or(0.0);
            let pos_qty = account
                .positions
                .get(&st.symbol)
                .and_then(|p| p.quantity.0.to_f64())
                .unwrap_or(0.0);
            let cur_notional = if mid > 0.0 { pos_qty * mid } else { 0.0 };
            let cur_w = if equity_usd > 0.0 {
                cur_notional / equity_usd
            } else {
                0.0
            };
            current_weights.push(cur_w);
            current_notionals.push(cur_notional);
        }

        let Ok(scores) = self.policy.predict_blended_scores(&features) else {
            return Vec::new();
        };
        let Ok(decision) = self
            .policy
            .optimize_target_weights(&scores, &rv_bps, &current_weights)
        else {
            return Vec::new();
        };

        let mut intents = Vec::new();
        for (idx, st) in self.states.iter().enumerate() {
            if busy_symbols.contains(&st.symbol) {
                continue;
            }
            let Some(mid_dec) = st.mid.filter(|d| *d > Decimal::ZERO) else {
                continue;
            };
            // Clamp cumulative target single-symbol exposure to the signed envelope's max_symbol_exposure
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
            let raw_qty_dec = abs_delta_dec / limit_price.0;
            let dec_qty = Self::quantize_step_floor_decimal(raw_qty_dec, st.step_dec).normalize();
            let qty_f64 = dec_qty.to_f64().unwrap_or(0.0);
            let notional_f64 = (dec_qty * limit_price.0).to_f64().unwrap_or(0.0);
            if dec_qty <= Decimal::ZERO
                || qty_f64 < st.precision.min_order_qty
                || notional_f64 < st.precision.min_notional_value
            {
                continue;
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
                side: if is_buy { Side::Buy } else { Side::Sell },
                quantity: Quantity(dec_qty),
                order_type: OrderType::Limit,
                price: Some(limit_price),
                time_in_force: tif,
                strategy_id: self.name.clone(),
                target_venue: Some(self.target_venue),
            });
        }
        intents
    }
}

impl Strategy for XsPolicyShadowStrategy {
    fn drain_cancel_requests(&mut self) -> Vec<OrderId> {
        std::mem::take(&mut self.pending_cancels)
    }

    fn on_market_event(&mut self, event: &MarketEvent, _account: &AccountView) -> Vec<OrderIntent> {
        match event {
            MarketEvent::Quote(q) => {
                if let Some(&idx) = self.index_by_symbol.get(&q.symbol) {
                    self.states[idx].record_quote_decimal(
                        Some(q.timestamp),
                        q.bid.price.0,
                        q.ask.price.0,
                    );
                }
            }
            MarketEvent::Bar(bar) => {
                if let Some(&idx) = self.index_by_symbol.get(&bar.symbol) {
                    self.states[idx].mid = Some(bar.close.0);
                    if let Some(c) = bar.close.0.to_f64() {
                        self.states[idx].record_timed_price(bar.close_time, c);
                    }
                }
            }
            MarketEvent::Trade(tr) => {
                if let Some(&idx) = self.index_by_symbol.get(&tr.symbol) {
                    if self.states[idx].mid.is_none() {
                        self.states[idx].mid = Some(tr.price.0);
                        if let Some(px) = tr.price.0.to_f64() {
                            self.states[idx].record_timed_price(tr.timestamp, px);
                        }
                    }
                }
            }
            MarketEvent::Snapshot(snap) => {
                if let Some(&idx) = self.index_by_symbol.get(&snap.symbol) {
                    if let (Some(best_b), Some(best_a)) = (snap.bids.first(), snap.asks.first()) {
                        self.states[idx].record_quote_decimal(
                            Some(snap.timestamp),
                            best_b.price.0,
                            best_a.price.0,
                        );
                    }
                }
            }
            MarketEvent::Disconnect { symbol, .. } => {
                if let Some(sym) = symbol {
                    if let Some(&idx) = self.index_by_symbol.get(sym) {
                        self.states[idx].bid = None;
                        self.states[idx].ask = None;
                        self.states[idx].mid = None;
                    }
                } else {
                    for st in &mut self.states {
                        st.bid = None;
                        st.ask = None;
                        st.mid = None;
                    }
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn on_market_event_with_context(
        &mut self,
        event: &MarketEvent,
        context: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        // Update canonical BBO from the engine-maintained L2 book on Snapshot and incremental Update events
        if let Some(book) = context.book {
            if let Some(&idx) = self.index_by_symbol.get(book.symbol) {
                if let (Some(best_b), Some(best_a)) =
                    (book.bid_prices.first(), book.ask_prices.first())
                {
                    self.states[idx].record_quote_decimal(Some(book.timestamp), best_b.0, best_a.0);
                }
            }
        }
        self.on_market_event(event, context.account)
    }

    fn clock_interval_micros(&self) -> Option<u64> {
        Some(
            self.policy
                .optimizer
                .rebalance_interval_millis
                .saturating_mul(1_000),
        )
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
        _account: &AccountView,
    ) -> Vec<OrderIntent> {
        match event {
            ExecutionEvent::OrderNew {
                order_id,
                symbol,
                strategy_id,
                ..
            } if strategy_id == &self.name => {
                self.open_orders.insert(order_id.clone(), symbol.clone());
            }
            ExecutionEvent::OrderCompleted { order_id, .. }
            | ExecutionEvent::OrderCanceled { order_id, .. }
            | ExecutionEvent::OrderReject { order_id, .. } => {
                self.open_orders.remove(order_id);
            }
            _ => {}
        }
        Vec::new()
    }

    fn observe_execution_state(&mut self, event: &ExecutionEvent, account: &AccountView) {
        let _ = self.on_execution_event(event, account);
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
        // - BTCUSDT already holds $108 >= $100 max_symbol_exposure -> MUST NOT buy more BTCUSDT!
        // - ETHUSDT has resting order ord-eth-resting-1 -> queues cancel and withholds duplicate ETH order!
        let intents_r2 = strat.on_clock(r2_ts + 1_000, &acct_after_btc_fill);
        let cancels = strat.drain_cancel_requests();
        assert_eq!(cancels, vec![OrderId("ord-eth-resting-1".to_string())]);
        assert!(
            intents_r2
                .iter()
                .all(|i| !(i.symbol.as_str() == "BTCUSDT" && i.side == Side::Buy)),
            "cumulative max_symbol_exposure exceeded on round 2: {intents_r2:?}"
        );
        assert!(
            intents_r2.iter().all(|i| i.symbol.as_str() != "ETHUSDT"),
            "submitted duplicate order while resting order cancellation pending: {intents_r2:?}"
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
}
