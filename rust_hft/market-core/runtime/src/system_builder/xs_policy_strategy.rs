//! Deterministic multi-symbol cross-sectional cost-aware Paper/Shadow strategy runtime.

use super::GbdtWickSymbolPrecisionConfig;
use hft_core::{
    AssetClass, ComplianceContext, HftError, HftResult, OrderType, Price, ProductType, Quantity,
    Side, Symbol, TimeInForce, Timestamp, VenueId,
};
use hft_model_runtime::xs_policy::FrozenXsAllocatorPolicyV1;
use ports::{AccountView, ExecutionEvent, MarketEvent, OrderIntent, Strategy};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use std::collections::{HashMap, VecDeque};

const MAX_RETURN_RING_LEN: usize = 72;

#[derive(Debug, Clone)]
pub struct XsPolicyStrategyInit {
    pub name: String,
    pub policy: FrozenXsAllocatorPolicyV1,
    pub precisions: Vec<GbdtWickSymbolPrecisionConfig>,
    pub initial_equity_usd: f64,
    pub target_venue: VenueId,
    pub cross_spread: bool,
    pub max_order_notional: Decimal,
}

#[derive(Debug, Clone)]
struct SymbolMarketState {
    symbol: Symbol,
    precision: GbdtWickSymbolPrecisionConfig,
    bid: Option<f64>,
    ask: Option<f64>,
    mid: Option<f64>,
    last_bar_close: Option<f64>,
    return_bps_ring: VecDeque<f64>,
}

impl SymbolMarketState {
    fn new(precision: GbdtWickSymbolPrecisionConfig) -> Self {
        Self {
            symbol: Symbol::new(&precision.symbol),
            precision,
            bid: None,
            ask: None,
            mid: None,
            last_bar_close: None,
            return_bps_ring: VecDeque::with_capacity(MAX_RETURN_RING_LEN),
        }
    }

    fn record_quote(&mut self, bid: f64, ask: f64) {
        if bid.is_finite() && ask.is_finite() && bid > 0.0 && ask >= bid {
            self.bid = Some(bid);
            self.ask = Some(ask);
            self.mid = Some(0.5 * (bid + ask));
        }
    }

    fn record_price(&mut self, px: f64) {
        if !px.is_finite() || px <= 0.0 {
            return;
        }
        if let Some(prev) = self.last_bar_close {
            if prev > 0.0 {
                let ret_bps = 1e4 * (px - prev) / prev;
                if self.return_bps_ring.len() >= MAX_RETURN_RING_LEN {
                    self.return_bps_ring.pop_front();
                }
                self.return_bps_ring.push_back(ret_bps);
            }
        }
        self.last_bar_close = Some(px);
        self.mid = Some(px);
    }

    fn realized_vol_bps(&self) -> f64 {
        let n = self.return_bps_ring.len();
        if n < 2 {
            return 35.0;
        }
        let mean = self.return_bps_ring.iter().sum::<f64>() / (n as f64);
        let var = self
            .return_bps_ring
            .iter()
            .map(|r| {
                let d = *r - mean;
                d * d
            })
            .sum::<f64>()
            / ((n - 1) as f64);
        var.sqrt().max(12.0)
    }

    fn build_feature_vector(&self, dim: usize) -> Vec<f64> {
        let mut feats = vec![0.0_f64; dim];
        let n = self.return_bps_ring.len();
        if n == 0 {
            return feats;
        }
        let sum_all: f64 = self.return_bps_ring.iter().sum();
        let last_1 = *self.return_bps_ring.back().unwrap_or(&0.0);
        let tail_4: f64 = self.return_bps_ring.iter().rev().take(4).sum();
        let tail_12: f64 = self.return_bps_ring.iter().rev().take(12).sum();
        let rv = self.realized_vol_bps();
        let spread_bps = match (self.bid, self.ask, self.mid) {
            (Some(b), Some(a), Some(m)) if m > 0.0 && a >= b => 1e4 * (a - b) / m,
            _ => 0.0,
        };
        let basis = [
            last_1 / rv,
            tail_4 / rv,
            tail_12 / rv,
            sum_all / rv,
            spread_bps,
        ];
        for (i, slot) in feats.iter_mut().enumerate() {
            if i < basis.len() {
                *slot = basis[i].clamp(-4.0, 4.0);
            }
        }
        feats
    }
}

pub struct XsPolicyShadowStrategy {
    name: String,
    policy: FrozenXsAllocatorPolicyV1,
    states: Vec<SymbolMarketState>,
    index_by_symbol: HashMap<Symbol, usize>,
    initial_equity_usd: f64,
    target_venue: VenueId,
    cross_spread: bool,
    max_order_notional: f64,
    last_rebalance_ts_us: Option<Timestamp>,
}

impl XsPolicyShadowStrategy {
    pub fn new(init: XsPolicyStrategyInit) -> HftResult<Self> {
        init.policy
            .validate()
            .map_err(|err| HftError::Config(format!("invalid XsPolicy bundle: {err}")))?;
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
            states.push(SymbolMarketState::new(prec));
        }
        let max_order_notional = init
            .max_order_notional
            .to_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(init.initial_equity_usd);
        Ok(Self {
            name: init.name,
            policy: init.policy,
            states,
            index_by_symbol,
            initial_equity_usd: init.initial_equity_usd.max(1.0),
            target_venue: init.target_venue,
            cross_spread: init.cross_spread,
            max_order_notional,
            last_rebalance_ts_us: None,
        })
    }

    fn effective_equity_usd(&self, account: &AccountView) -> f64 {
        let cash = account.cash_balance.to_f64().unwrap_or(0.0);
        let upnl = account.unrealized_pnl.to_f64().unwrap_or(0.0);
        let acct_eq = cash + upnl;
        if acct_eq.is_finite() && acct_eq > 1.0 {
            acct_eq
        } else {
            self.initial_equity_usd
        }
    }

    fn quantize_step_floor(raw: f64, step: f64) -> f64 {
        if !raw.is_finite() || raw <= 0.0 || !step.is_finite() || step <= 0.0 {
            return 0.0;
        }
        (raw / step).floor() * step
    }

    fn quantize_price(raw_px: f64, tick: f64, is_buy: bool) -> Option<Price> {
        if !raw_px.is_finite() || raw_px <= 0.0 || !tick.is_finite() || tick <= 0.0 {
            return None;
        }
        let ticks = if is_buy {
            (raw_px / tick).floor()
        } else {
            (raw_px / tick).ceil()
        };
        let px = (ticks * tick).max(tick);
        Decimal::from_f64(px)
            .filter(|d| *d > Decimal::ZERO)
            .map(Price)
    }

    pub fn evaluate_rebalance(
        &mut self,
        timestamp: Timestamp,
        account: &AccountView,
    ) -> Vec<OrderIntent> {
        if self.states.iter().any(|st| st.mid.is_none()) {
            return Vec::new();
        }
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
        self.last_rebalance_ts_us = Some(timestamp);

        let equity_usd = self.effective_equity_usd(account);
        let feat_dim = self.policy.feature_names.len();
        let mut features = Vec::with_capacity(self.states.len());
        let mut rv_bps = Vec::with_capacity(self.states.len());
        let mut current_weights = Vec::with_capacity(self.states.len());

        for st in &self.states {
            let mid = st.mid.unwrap_or(0.0);
            let pos_qty = account
                .positions
                .get(&st.symbol)
                .and_then(|p| p.quantity.0.to_f64())
                .unwrap_or(0.0);
            let cur_w = if equity_usd > 0.0 && mid > 0.0 {
                (pos_qty * mid) / equity_usd
            } else {
                0.0
            };
            features.push(st.build_feature_vector(feat_dim));
            rv_bps.push(st.realized_vol_bps());
            current_weights.push(cur_w);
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
            let mid = st.mid.unwrap_or(0.0);
            if mid <= 0.0 {
                continue;
            }
            let delta_w = decision.weights[idx] - current_weights[idx];
            let delta_usd =
                (delta_w * equity_usd).clamp(-self.max_order_notional, self.max_order_notional);
            if delta_usd.abs() < st.precision.min_notional_value {
                continue;
            }
            let is_buy = delta_usd > 0.0;
            let ref_px = if self.cross_spread {
                if is_buy {
                    st.ask.unwrap_or(mid)
                } else {
                    st.bid.unwrap_or(mid)
                }
            } else if is_buy {
                st.bid.unwrap_or(mid)
            } else {
                st.ask.unwrap_or(mid)
            };
            let Some(limit_price) = Self::quantize_price(ref_px, st.precision.tick_size, is_buy)
            else {
                continue;
            };
            let raw_qty = delta_usd.abs() / ref_px.max(1e-12);
            let q_qty = Self::quantize_step_floor(raw_qty, st.precision.qty_step);
            if q_qty < st.precision.min_order_qty
                || (q_qty * ref_px) < st.precision.min_notional_value
            {
                continue;
            }
            let Some(dec_qty) = Decimal::from_f64(q_qty).filter(|d| *d > Decimal::ZERO) else {
                continue;
            };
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
    fn on_market_event(&mut self, event: &MarketEvent, _account: &AccountView) -> Vec<OrderIntent> {
        match event {
            MarketEvent::Quote(q) => {
                if let Some(&idx) = self.index_by_symbol.get(&q.symbol) {
                    if let (Some(b), Some(a)) = (q.bid.price.0.to_f64(), q.ask.price.0.to_f64()) {
                        self.states[idx].record_quote(b, a);
                    }
                }
            }
            MarketEvent::Bar(bar) => {
                if let Some(&idx) = self.index_by_symbol.get(&bar.symbol) {
                    if let Some(c) = bar.close.0.to_f64() {
                        self.states[idx].record_price(c);
                    }
                }
            }
            MarketEvent::Trade(tr) => {
                if let Some(&idx) = self.index_by_symbol.get(&tr.symbol) {
                    if let Some(px) = tr.price.0.to_f64() {
                        if self.states[idx].mid.is_none() {
                            self.states[idx].mid = Some(px);
                        }
                    }
                }
            }
            MarketEvent::Snapshot(snap) => {
                if let Some(&idx) = self.index_by_symbol.get(&snap.symbol) {
                    if let (Some(best_b), Some(best_a)) = (snap.bids.first(), snap.asks.first()) {
                        if let (Some(b), Some(a)) =
                            (best_b.price.0.to_f64(), best_a.price.0.to_f64())
                        {
                            self.states[idx].record_quote(b, a);
                        }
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

    fn clock_interval_micros(&self) -> Option<u64> {
        Some(
            self.policy
                .optimizer
                .rebalance_interval_millis
                .saturating_mul(1_000),
        )
    }

    fn on_clock(&mut self, timestamp: Timestamp, account: &AccountView) -> Vec<OrderIntent> {
        self.evaluate_rebalance(timestamp, account)
    }

    fn on_execution_event(
        &mut self,
        _event: &ExecutionEvent,
        _account: &AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
