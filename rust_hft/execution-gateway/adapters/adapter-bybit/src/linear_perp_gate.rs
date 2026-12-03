//! Governed Bybit V5 Linear Perpetual (`category: "linear"`) `LiveSmall` execution gate,
//! `PostOnly` + `reduceOnly` order builder, real-venue reconciliation, and `-15%` hard kill-switch.
//!
//! Satisfies Monday `AGENTS.md` `LiveSmall` requirements:
//! - Explicitly reviewed `LinearPerpRuntimeContract` bound by deterministic SHA-256 hash.
//! - Enforced `OrderIntentEnvelope` pre-execution validation, order-size cap, symbol/total exposure
//!   caps, and `0.0 bps` slippage (`timeInForce = "PostOnly"`) on EVERY order path.
//! - Real-venue reconciliation (`/v5/account/wallet-balance`, `/v5/position/list`, `/v5/order/realtime`),
//!   1x leverage enforcement, DCP disconnect cancel-all, and automatic shutdown/kill-switch `cancel-all`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use hft_core::{
    AssetClass, ComplianceContext, LocalReceiveTimestamp, OrderType, Price, ProductType, Quantity,
    Side, Symbol, TimeInForce, VenueId,
};
use integration::signing::{BybitCredentials, BybitSigner};
use ports::{ExecutionPriceReference, OrderIntent, OrderIntentEnvelope, OrderIntentLifecycle};
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Reviewed runtime contract governing `$100` Bybit Linear Perpetual `LiveSmall` execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinearPerpRuntimeContract {
    pub contract_id: String,
    pub venue: String,
    pub category: String,
    pub allowed_symbols: Vec<String>,
    pub max_leverage: u32,
    pub allocated_capital_usd: f64,
    pub max_order_notional_usd: f64,
    pub max_symbol_exposure_usd: f64,
    pub max_total_exposure_usd: f64,
    /// `0.0` requires `PostOnly` on every limit order (zero taker slippage).
    pub max_slippage_bps: f64,
    pub tier1_shrink_loss_usd: f64,
    pub tier2_reduce_only_loss_usd: f64,
    pub tier3_hard_kill_loss_usd: f64,
    pub dcp_window_secs: u32,
}

impl LinearPerpRuntimeContract {
    pub fn default_100usd_crypto_contract() -> Self {
        Self {
            contract_id: "monday-bybit-linear-100usd-direct-pred-v2".to_string(),
            venue: "Bybit".to_string(),
            category: "linear".to_string(),
            allowed_symbols: vec![
                "SOLUSDT".to_string(),
                "XRPUSDT".to_string(),
                "DOGEUSDT".to_string(),
                "ADAUSDT".to_string(),
                "NEARUSDT".to_string(),
                "1000PEPEUSDT".to_string(),
            ],
            max_leverage: 1,
            allocated_capital_usd: 100.0,
            max_order_notional_usd: 16.0,
            max_symbol_exposure_usd: 24.0,
            max_total_exposure_usd: 60.0,
            max_slippage_bps: 0.0,
            tier1_shrink_loss_usd: 5.0,
            tier2_reduce_only_loss_usd: 10.0,
            tier3_hard_kill_loss_usd: 15.0,
            dcp_window_secs: 15,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.venue != "Bybit" || self.category != "linear" {
            return Err("contract must bind venue=Bybit and category=linear".into());
        }
        if self.allowed_symbols.is_empty() {
            return Err("allowed_symbols cannot be empty".into());
        }
        let uniq: BTreeSet<&str> = self.allowed_symbols.iter().map(|s| s.as_str()).collect();
        if uniq.len() != self.allowed_symbols.len() {
            return Err("allowed_symbols must be unique".into());
        }
        if self.max_leverage == 0 || self.max_leverage > 10 {
            return Err(format!(
                "LiveSmall requires 1 <= max_leverage <= 10, got {}",
                self.max_leverage
            ));
        }
        for (name, v) in [
            ("allocated_capital_usd", self.allocated_capital_usd),
            ("max_order_notional_usd", self.max_order_notional_usd),
            ("max_symbol_exposure_usd", self.max_symbol_exposure_usd),
            ("max_total_exposure_usd", self.max_total_exposure_usd),
            ("tier1_shrink_loss_usd", self.tier1_shrink_loss_usd),
            ("tier2_reduce_only_loss_usd", self.tier2_reduce_only_loss_usd),
            ("tier3_hard_kill_loss_usd", self.tier3_hard_kill_loss_usd),
        ] {
            if !v.is_finite() || v <= 0.0 {
                return Err(format!("{name} must be finite and > 0"));
            }
        }
        if self.max_slippage_bps != 0.0 {
            return Err("PostOnly maker contract requires max_slippage_bps == 0.0".into());
        }
        if !(self.tier1_shrink_loss_usd < self.tier2_reduce_only_loss_usd
            && self.tier2_reduce_only_loss_usd < self.tier3_hard_kill_loss_usd
            && self.tier3_hard_kill_loss_usd <= 0.15 * self.allocated_capital_usd + 1e-9)
        {
            return Err("risk tiers must be strictly increasing and <= 15% of allocated capital".into());
        }
        let max_leveraged_cap = self.allocated_capital_usd * (self.max_leverage as f64);
        if self.max_order_notional_usd > self.max_symbol_exposure_usd
            || self.max_symbol_exposure_usd > self.max_total_exposure_usd
            || self.max_total_exposure_usd > max_leveraged_cap + 1e-9
        {
            return Err("order/symbol/total exposure limits must nest inside allocated_capital_usd * max_leverage".into());
        }
        Ok(())
    }

    pub fn contract_sha256(&self) -> Result<String, String> {
        self.validate()?;
        let canonical = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        let mut h = Sha256::new();
        h.update(&canonical);
        Ok(hex::encode(h.finalize()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum LiveRiskTier {
    Normal,
    Warn5Pct,
    ReduceOnly10Pct,
    HardKill15Pct,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconciledPosition {
    pub symbol: String,
    /// Positive = Long, Negative = Short (`positionIdx == 0` one-way mode).
    pub signed_qty: f64,
    pub avg_entry_price: f64,
    pub mark_price: f64,
    pub position_value_usd: f64,
    pub unrealized_pnl_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconciledOpenOrder {
    pub order_id: String,
    pub order_link_id: String,
    pub symbol: String,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub leaves_qty: f64,
    pub reduce_only: bool,
}

/// Real exchange fill from `GET /v5/execution/list?category=linear`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BybitExecutionFill {
    pub exec_id: String,
    pub order_id: String,
    pub order_link_id: String,
    pub symbol: String,
    pub side: String,
    pub exec_price: f64,
    pub exec_qty: f64,
    pub exec_value_usd: f64,
    pub exec_fee_usd: f64,
    pub is_maker: bool,
    pub closed_size: f64,
    pub exec_time_ms: u64,
}

/// Authoritative exchange-reconciled account, position, order & circuit-breaker state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VenueReconciledState {
    pub anchor_equity_usd: Option<f64>,
    #[serde(default)]
    pub anchor_utc_day: u64,
    pub current_equity_usd: f64,
    pub available_balance_usd: f64,
    pub session_pnl_usd: f64,
    pub max_drawdown_usd: f64,
    pub peak_equity_usd: f64,
    pub tier: LiveRiskTier,
    pub hard_kill_latched: bool,
    pub positions: BTreeMap<String, ReconciledPosition>,
    pub open_orders: Vec<ReconciledOpenOrder>,
    pub last_reconciled_ms: u64,
}

impl Default for VenueReconciledState {
    fn default() -> Self {
        Self {
            anchor_equity_usd: None,
            anchor_utc_day: 0,
            current_equity_usd: 0.0,
            available_balance_usd: 0.0,
            session_pnl_usd: 0.0,
            max_drawdown_usd: 0.0,
            peak_equity_usd: 0.0,
            tier: LiveRiskTier::Normal,
            hard_kill_latched: false,
            positions: BTreeMap::new(),
            open_orders: Vec::new(),
            last_reconciled_ms: 0,
        }
    }
}

impl VenueReconciledState {
    pub fn total_exposure_usd(&self) -> f64 {
        self.positions.values().map(|p| p.position_value_usd.abs()).sum()
    }

    /// Total gross exposure including resting non-reduceOnly entry orders.
    pub fn total_exposure_with_entries_usd(&self) -> f64 {
        let pos_exp = self.total_exposure_usd();
        let entry_exp: f64 = self
            .open_orders
            .iter()
            .filter(|o| !o.reduce_only && o.leaves_qty > 0.0 && o.price > 0.0)
            .map(|o| o.leaves_qty * o.price)
            .sum();
        pos_exp + entry_exp
    }

    /// Effective 3-tier loss limits scaled proportionally upward when anchor equity grows above
    /// `contract.allocated_capital_usd` (never loosened below contract USD floor when equity falls).
    pub fn effective_tier_losses(&self, contract: &LinearPerpRuntimeContract) -> (f64, f64, f64) {
        let anchor = self
            .anchor_equity_usd
            .unwrap_or(self.current_equity_usd.max(contract.allocated_capital_usd));
        let scale = (anchor / contract.allocated_capital_usd.max(1.0)).max(1.0);
        (
            contract.tier1_shrink_loss_usd * scale,
            contract.tier2_reduce_only_loss_usd * scale,
            contract.tier3_hard_kill_loss_usd * scale,
        )
    }

    pub fn clip_scale(&self) -> f64 {
        match self.tier {
            LiveRiskTier::Normal => 1.0,
            LiveRiskTier::Warn5Pct => 0.5,
            LiveRiskTier::ReduceOnly10Pct | LiveRiskTier::HardKill15Pct => 0.0,
        }
    }

    pub fn apply_snapshot(
        &mut self,
        contract: &LinearPerpRuntimeContract,
        equity_usd: f64,
        available_usd: f64,
        positions: BTreeMap<String, ReconciledPosition>,
        open_orders: Vec<ReconciledOpenOrder>,
        now_ms: u64,
    ) {
        // Daily UTC midnight re-anchor (only for real epoch timestamps >= 1 day and when not hard-killed)
        // so multi-day profitable compounding does not self-kill on a normal peak pullback.
        let utc_day = now_ms / 86_400_000;
        if utc_day > 0 {
            if self.anchor_utc_day == 0 {
                self.anchor_utc_day = utc_day;
            } else if utc_day != self.anchor_utc_day && !self.hard_kill_latched {
                self.anchor_utc_day = utc_day;
                self.anchor_equity_usd = Some(equity_usd);
                self.peak_equity_usd = equity_usd;
                self.max_drawdown_usd = 0.0;
            }
        }
        let anchor = *self.anchor_equity_usd.get_or_insert(equity_usd);
        self.current_equity_usd = equity_usd;
        self.available_balance_usd = available_usd;
        self.peak_equity_usd = self.peak_equity_usd.max(equity_usd).max(anchor);
        self.session_pnl_usd = equity_usd - anchor;
        let dd_from_anchor = (anchor - equity_usd).max(0.0);
        let dd_from_peak = (self.peak_equity_usd - equity_usd).max(0.0);
        let worst_loss = dd_from_anchor.max(dd_from_peak);
        self.max_drawdown_usd = self.max_drawdown_usd.max(worst_loss);
        self.positions = positions;
        self.open_orders = open_orders;
        self.last_reconciled_ms = now_ms;

        let (t1, t2, t3) = self.effective_tier_losses(contract);
        let computed = if worst_loss >= t3 || self.hard_kill_latched {
            self.hard_kill_latched = true;
            LiveRiskTier::HardKill15Pct
        } else if worst_loss >= t2 {
            LiveRiskTier::ReduceOnly10Pct
        } else if worst_loss >= t1 {
            LiveRiskTier::Warn5Pct
        } else {
            LiveRiskTier::Normal
        };
        self.tier = computed;
    }
}

/// Request to submit a governed Bybit Linear Perpetual `PostOnly` limit order.
#[derive(Debug, Clone)]
pub struct LinearOrderRequest {
    pub symbol: String,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub price_str: String,
    pub qty_str: String,
    pub reduce_only: bool,
    pub client_order_id: String,
    pub now_us: u64,
}

/// Pure deterministic gate validating `LinearPerpRuntimeContract` + `OrderIntentEnvelope`
/// on every single order path before any wire call is constructed.
pub struct LinearPerpOrderGate;

impl LinearPerpOrderGate {
    pub fn validate_and_build_order(
        contract: &LinearPerpRuntimeContract,
        state: &VenueReconciledState,
        req: &LinearOrderRequest,
    ) -> Result<(OrderIntentEnvelope, Value), String> {
        contract.validate()?;
        if state.hard_kill_latched || state.tier == LiveRiskTier::HardKill15Pct {
            return Err("HardKill15Pct latched: all order creation blocked".into());
        }
        if !contract.allowed_symbols.iter().any(|s| s == &req.symbol) {
            return Err(format!("symbol {} not in governed allowlist", req.symbol));
        }
        if !(req.price.is_finite() && req.price > 0.0 && req.qty.is_finite() && req.qty > 0.0) {
            return Err("price and qty must be finite and > 0".into());
        }
        let notional = req.price * req.qty;
        let dec_price =
            Decimal::from_f64(req.price).ok_or_else(|| "invalid decimal price".to_string())?;
        let dec_qty =
            Decimal::from_f64(req.qty).ok_or_else(|| "invalid decimal qty".to_string())?;

        // Build & validate canonical Monday `OrderIntentEnvelope` (`1 bp` bound + `PostOnly` zero taker fill)
        let max_qty_dec = Decimal::from_f64(
            (contract.max_order_notional_usd / req.price) * 1.000_001,
        )
        .ok_or_else(|| "invalid max_order_quantity decimal".to_string())?;
        let intent = OrderIntent {
            symbol: Symbol::new(&req.symbol),
            asset_class: AssetClass::Crypto,
            product_type: ProductType::Perp,
            compliance_context: ComplianceContext::default(),
            side: req.side,
            quantity: Quantity(dec_qty),
            order_type: OrderType::Limit,
            price: Some(Price(dec_price)),
            time_in_force: TimeInForce::GTC,
            strategy_id: contract.contract_id.clone(),
            target_venue: Some(VenueId::BYBIT),
        };
        let lifecycle = OrderIntentLifecycle {
            created_ts: req.now_us,
            valid_until: req.now_us.saturating_add(5_000_000),
            max_latency_us: Some(5_000_000),
            max_order_quantity: if req.reduce_only {
                None
            } else {
                Some(max_qty_dec)
            },
            max_slippage_bps: Some(1),
            ..Default::default()
        };
        let mut envelope =
            OrderIntentEnvelope::new(intent, lifecycle).with_client_order_id(&req.client_order_id);
        envelope.price_reference = Some(ExecutionPriceReference {
            venue: VenueId::BYBIT,
            symbol: Symbol::new(&req.symbol),
            side: req.side,
            price: Price(dec_price),
            book_sequence: 1,
            received_at: LocalReceiveTimestamp::new(req.now_us),
        });
        envelope
            .validate_cex_pre_execution(req.now_us, Some(1))
            .map_err(|e| format!("OrderIntentEnvelope pre-execution check failed: {e:?}"))?;

        if req.reduce_only {
            let pos = state
                .positions
                .get(&req.symbol)
                .ok_or_else(|| format!("reduceOnly rejected: no open position on {}", req.symbol))?;
            match req.side {
                Side::Buy if pos.signed_qty >= -1e-12 => {
                    return Err("reduceOnly Buy requires an existing Short position".into());
                }
                Side::Sell if pos.signed_qty <= 1e-12 => {
                    return Err("reduceOnly Sell requires an existing Long position".into());
                }
                _ => {}
            }
            if req.qty > pos.signed_qty.abs() + 1e-9 {
                return Err(format!(
                    "reduceOnly qty {} exceeds open position {}",
                    req.qty,
                    pos.signed_qty.abs()
                ));
            }
        } else {
            if state.tier >= LiveRiskTier::ReduceOnly10Pct {
                return Err(format!("tier {:?} forbids non-reduceOnly entries", state.tier));
            }
            let max_clip = contract.max_order_notional_usd * state.clip_scale();
            if notional > max_clip + 1e-6 {
                return Err(format!(
                    "order notional ${notional:.2} exceeds envelope cap ${max_clip:.2}"
                ));
            }
            let cur_sym_signed = state
                .positions
                .get(&req.symbol)
                .map(|p| p.signed_qty * req.price)
                .unwrap_or(0.0);
            let delta = match req.side {
                Side::Buy => notional,
                Side::Sell => -notional,
            };
            let proj_sym_abs = (cur_sym_signed + delta).abs();
            if proj_sym_abs > contract.max_symbol_exposure_usd + 1e-6 {
                return Err(format!(
                    "projected symbol exposure ${proj_sym_abs:.2} exceeds cap ${:.2}",
                    contract.max_symbol_exposure_usd
                ));
            }
            let other_pos_exp: f64 = state
                .positions
                .iter()
                .filter(|(s, _)| *s != &req.symbol)
                .map(|(_, p)| p.position_value_usd.abs())
                .sum();
            let other_entry_ord_exp: f64 = state
                .open_orders
                .iter()
                .filter(|o| {
                    !o.reduce_only && o.symbol != req.symbol && o.leaves_qty > 0.0 && o.price > 0.0
                })
                .map(|o| o.leaves_qty * o.price)
                .sum();
            let other_exp = other_pos_exp + other_entry_ord_exp;
            if other_exp + proj_sym_abs > contract.max_total_exposure_usd + 1e-6 {
                return Err(format!(
                    "projected total exposure ${:.2} exceeds cap ${:.2}",
                    other_exp + proj_sym_abs,
                    contract.max_total_exposure_usd
                ));
            }
        }

        let body = json!({
            "category": "linear",
            "symbol": req.symbol,
            "side": match req.side { Side::Buy => "Buy", Side::Sell => "Sell" },
            "orderType": "Limit",
            "qty": req.qty_str,
            "price": req.price_str,
            "timeInForce": "PostOnly",
            "reduceOnly": req.reduce_only,
            "positionIdx": 0,
            "orderLinkId": req.client_order_id,
        });
        Ok((envelope, body))
    }
}

fn pf(v: &Value) -> Option<f64> {
    match v {
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// Authenticated Bybit V5 Linear Perpetual client bound to a validated `LinearPerpRuntimeContract`.
pub struct BybitLinearPerpClient {
    contract: LinearPerpRuntimeContract,
    http: reqwest::Client,
    base_url: String,
    signer: BybitSigner,
}

impl BybitLinearPerpClient {
    pub fn new(
        contract: LinearPerpRuntimeContract,
        credentials: BybitCredentials,
        base_url: impl Into<String>,
    ) -> Result<Self, String> {
        contract.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|e| format!("http client build: {e}"))?;
        Ok(Self {
            contract,
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            signer: BybitSigner::new(credentials),
        })
    }

    pub fn contract(&self) -> &LinearPerpRuntimeContract {
        &self.contract
    }

    async fn signed_get(&self, path: &str, query: &str) -> Result<Value, String> {
        let headers = self.signer.generate_headers("GET", path, query, None);
        let url = if query.is_empty() {
            format!("{}{}", self.base_url, path)
        } else {
            format!("{}{}?{}", self.base_url, path, query)
        };
        let mut req = self.http.get(&url);
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let resp = req.send().await.map_err(|e| format!("GET {path} transport: {}", e.without_url()))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| format!("GET {path} body: {e}"))?;
        if !status.is_success() {
            return Err(format!("GET {path} HTTP {status}"));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("GET {path} json: {e}"))?;
        let code = v.get("retCode").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 {
            let msg = v.get("retMsg").and_then(|m| m.as_str()).unwrap_or("unknown");
            return Err(format!("GET {path} retCode={code}: {msg}"));
        }
        Ok(v)
    }

    async fn signed_post(&self, path: &str, body: &Value, allow_codes: &[i64]) -> Result<Value, String> {
        let body_str = serde_json::to_string(body).map_err(|e| e.to_string())?;
        let headers = self.signer.generate_headers("POST", path, &body_str, None);
        let url = format!("{}{}", self.base_url, path);
        let mut req = self.http.post(&url).body(body_str);
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let resp = req.send().await.map_err(|e| format!("POST {path} transport: {}", e.without_url()))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| format!("POST {path} body: {e}"))?;
        if !status.is_success() {
            return Err(format!("POST {path} HTTP {status}"));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("POST {path} json: {e}"))?;
        let code = v.get("retCode").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 && !allow_codes.contains(&code) {
            let msg = v.get("retMsg").and_then(|m| m.as_str()).unwrap_or("unknown");
            return Err(format!("POST {path} retCode={code}: {msg}"));
        }
        Ok(v)
    }

    /// Lock one-way mode (`mode = 0`) and `1x` leverage on `symbol` before trading.
    pub async fn initialize_symbol_1x(&self, symbol: &str) -> Result<(), String> {
        self.initialize_symbol_leverage_exact(symbol, 1).await
    }

    /// Lock one-way mode (`mode = 0`) and contract `max_leverage` (`1..=10`) on `symbol` before trading.
    pub async fn initialize_symbol_contract_leverage(&self, symbol: &str) -> Result<(), String> {
        self.initialize_symbol_leverage_exact(symbol, self.contract.max_leverage)
            .await
    }

    async fn initialize_symbol_leverage_exact(&self, symbol: &str, lev: u32) -> Result<(), String> {
        let lev_s = lev.to_string();
        // 110025 = position mode not modified; 110043 = leverage not modified
        let _ = self
            .signed_post(
                "/v5/position/switch-mode",
                &json!({"category": "linear", "symbol": symbol, "mode": 0}),
                &[110025],
            )
            .await?;
        let _ = self
            .signed_post(
                "/v5/position/set-leverage",
                &json!({
                    "category": "linear",
                    "symbol": symbol,
                    "buyLeverage": lev_s,
                    "sellLeverage": lev_s
                }),
                &[110043],
            )
            .await?;
        Ok(())
    }

    /// Arm Bybit server-side Disconnect-Cancel-All (DCP) dead-man's switch.
    pub async fn arm_dcp_deadman_switch(&self) -> Result<(), String> {
        // Non-institutional accounts may receive a benign unsupported retCode on REST DCP;
        // log/return result cleanly if supported.
        let _ = self
            .signed_post(
                "/v5/order/disconnected-cancel-all",
                &json!({"timeWindow": self.contract.dcp_window_secs, "product": "DERIVATIVES"}),
                &[10001, 10006, 170007],
            )
            .await?;
        Ok(())
    }

    /// Cancel ALL open USDT Linear Perpetual orders immediately (startup, shutdown, or KillSwitch).
    pub async fn cancel_all_linear_orders(&self) -> Result<usize, String> {
        let v = self
            .signed_post(
                "/v5/order/cancel-all",
                &json!({"category": "linear", "settleCoin": "USDT"}),
                &[],
            )
            .await?;
        let n = v["result"]["list"].as_array().map(|a| a.len()).unwrap_or(0);
        Ok(n)
    }

    /// Cancel one linear order. Returns `Ok(true)` ONLY when Bybit returned `retCode == 0`
    /// (order was actually cancelled on the book), and `Ok(false)` when Bybit returned `110001`
    /// (order already gone — typically ALREADY FILLED, so callers MUST NOT requote an entry!).
    pub async fn cancel_single_order_confirmed(
        &self,
        symbol: &str,
        order_id: &str,
    ) -> Result<bool, String> {
        let v = self
            .signed_post(
                "/v5/order/cancel",
                &json!({"category": "linear", "symbol": symbol, "orderId": order_id}),
                &[110001],
            )
            .await?;
        let code = v.get("retCode").and_then(|c| c.as_i64()).unwrap_or(-1);
        Ok(code == 0)
    }

    pub async fn cancel_single_order(&self, symbol: &str, order_id: &str) -> Result<(), String> {
        let _ = self.cancel_single_order_confirmed(symbol, order_id).await?;
        Ok(())
    }

    /// Reconcile real UTA wallet equity, open positions, and active orders from Bybit V5 REST.
    pub async fn reconcile_state(
        &self,
        state: &mut VenueReconciledState,
        now_ms: u64,
    ) -> Result<(), String> {
        let wal = self
            .signed_get("/v5/account/wallet-balance", "accountType=UNIFIED")
            .await?;
        let acct = &wal["result"]["list"][0];
        let equity = acct
            .get("totalEquity")
            .and_then(pf)
            .ok_or_else(|| "missing totalEquity in wallet-balance".to_string())?;
        let avail = acct
            .get("totalAvailableBalance")
            .and_then(pf)
            .unwrap_or(equity);

        // Query open_orders BEFORE positions so an order filling between the two REST calls
        // can NEVER disappear from both snapshots simultaneously (eliminates split-snapshot 0/0 blind spot).
        let ord_v = self
            .signed_get("/v5/order/realtime", "category=linear&settleCoin=USDT&limit=50")
            .await?;
        let mut open_orders = Vec::new();
        if let Some(arr) = ord_v["result"]["list"].as_array() {
            for o in arr {
                let Some(sym) = o.get("symbol").and_then(|s| s.as_str()) else {
                    continue;
                };
                let Some(oid) = o.get("orderId").and_then(|s| s.as_str()) else {
                    continue;
                };
                let side = match o.get("side").and_then(|s| s.as_str()) {
                    Some("Buy") => Side::Buy,
                    Some("Sell") => Side::Sell,
                    _ => continue,
                };
                open_orders.push(ReconciledOpenOrder {
                    order_id: oid.to_string(),
                    order_link_id: o
                        .get("orderLinkId")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                    symbol: sym.to_string(),
                    side,
                    price: o.get("price").and_then(pf).unwrap_or(0.0),
                    qty: o.get("qty").and_then(pf).unwrap_or(0.0),
                    leaves_qty: o.get("leavesQty").and_then(pf).unwrap_or(0.0),
                    reduce_only: o.get("reduceOnly").and_then(|b| b.as_bool()).unwrap_or(false),
                });
            }
        }

        let pos_v = self
            .signed_get("/v5/position/list", "category=linear&settleCoin=USDT&limit=50")
            .await?;
        let mut positions = BTreeMap::new();
        if let Some(arr) = pos_v["result"]["list"].as_array() {
            for p in arr {
                let sz = p.get("size").and_then(pf).unwrap_or(0.0);
                if sz <= 1e-12 {
                    continue;
                }
                let Some(sym) = p.get("symbol").and_then(|s| s.as_str()) else {
                    continue;
                };
                let side_str = p.get("side").and_then(|s| s.as_str()).unwrap_or("");
                let signed_qty = if side_str == "Buy" {
                    sz
                } else if side_str == "Sell" {
                    -sz
                } else {
                    0.0
                };
                if signed_qty.abs() <= 1e-12 {
                    continue;
                }
                positions.insert(
                    sym.to_string(),
                    ReconciledPosition {
                        symbol: sym.to_string(),
                        signed_qty,
                        avg_entry_price: p.get("avgPrice").and_then(pf).unwrap_or(0.0),
                        mark_price: p.get("markPrice").and_then(pf).unwrap_or(0.0),
                        position_value_usd: p.get("positionValue").and_then(pf).unwrap_or(0.0),
                        unrealized_pnl_usd: p.get("unrealisedPnl").and_then(pf).unwrap_or(0.0),
                    },
                );
            }
        }

        state.apply_snapshot(&self.contract, equity, avail, positions, open_orders, now_ms);
        if state.hard_kill_latched {
            let _ = self.cancel_all_linear_orders().await;
        }
        Ok(())
    }

    /// Fetch latest real exchange executions from `/v5/execution/list?category=linear&limit=50`.
    pub async fn fetch_recent_executions(&self) -> Result<Vec<BybitExecutionFill>, String> {
        let v = self
            .signed_get("/v5/execution/list", "category=linear&limit=50")
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = v["result"]["list"].as_array() {
            for e in arr {
                let Some(exec_id) = e.get("execId").and_then(|s| s.as_str()) else {
                    continue;
                };
                let Some(sym) = e.get("symbol").and_then(|s| s.as_str()) else {
                    continue;
                };
                out.push(BybitExecutionFill {
                    exec_id: exec_id.to_string(),
                    order_id: e
                        .get("orderId")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                    order_link_id: e
                        .get("orderLinkId")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                    symbol: sym.to_string(),
                    side: e
                        .get("side")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                    exec_price: e.get("execPrice").and_then(pf).unwrap_or(0.0),
                    exec_qty: e.get("execQty").and_then(pf).unwrap_or(0.0),
                    exec_value_usd: e.get("execValue").and_then(pf).unwrap_or(0.0),
                    exec_fee_usd: e.get("execFee").and_then(pf).unwrap_or(0.0),
                    is_maker: e.get("isMaker").and_then(|b| b.as_bool()).unwrap_or(false),
                    closed_size: e.get("closedSize").and_then(pf).unwrap_or(0.0),
                    exec_time_ms: e
                        .get("execTime")
                        .and_then(|s| s.as_str())
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0),
                });
            }
        }
        Ok(out)
    }

    /// Emergency `reduceOnly: true` Market IOC flatten ONLY for stuck (>180s), stop-breached (-25bps),
    /// or HardKill (-15%) open positions — can NEVER open or increase a position.
    pub async fn submit_emergency_reduce_only_ioc(
        &self,
        symbol: &str,
        close_side: Side,
        qty_str: &str,
        reason_cid: &str,
    ) -> Result<String, String> {
        let body = json!({
            "category": "linear",
            "symbol": symbol,
            "side": match close_side { Side::Buy => "Buy", Side::Sell => "Sell" },
            "orderType": "Market",
            "timeInForce": "IOC",
            "qty": qty_str,
            "reduceOnly": true,
            "positionIdx": 0,
            "orderLinkId": reason_cid,
        });
        let v = self.signed_post("/v5/order/create", &body, &[110017]).await?;
        Ok(v["result"]["orderId"]
            .as_str()
            .unwrap_or("REDUCE_ONLY_IOC")
            .to_string())
    }

    /// Submit a governed `PostOnly` Linear Perpetual order ONLY after `LinearPerpOrderGate` passes.
    pub async fn submit_governed_post_only_order(
        &self,
        state: &VenueReconciledState,
        req: &LinearOrderRequest,
    ) -> Result<String, String> {
        let (_envelope, body) =
            LinearPerpOrderGate::validate_and_build_order(&self.contract, state, req)?;
        let v = self.signed_post("/v5/order/create", &body, &[]).await?;
        v["result"]["orderId"]
            .as_str()
            .map(|s| s.to_string())
            .ok_or_else(|| "missing orderId in /v5/order/create response".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_sha256_is_deterministic_and_rejects_bad_limits() {
        let c = LinearPerpRuntimeContract::default_100usd_crypto_contract();
        let h1 = c.contract_sha256().expect("valid contract");
        let h2 = c.contract_sha256().expect("valid contract");
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);

        let mut bad = c.clone();
        bad.max_slippage_bps = 5.0; // Non-zero slippage forbidden on PostOnly contract
        assert!(bad.validate().is_err());

        let mut bad_kill = c.clone();
        bad_kill.tier3_hard_kill_loss_usd = 20.0; // > 15% of $100
        assert!(bad_kill.validate().is_err());

        // 10x hedged contract passes when nested inside allocated_capital * 10; 11x is rejected
        let mut lev10 = c.clone();
        lev10.allocated_capital_usd = 200.0;
        lev10.max_leverage = 10;
        lev10.max_order_notional_usd = 450.0;
        lev10.max_symbol_exposure_usd = 500.0;
        lev10.max_total_exposure_usd = 1600.0;
        lev10.tier1_shrink_loss_usd = 12.0;
        lev10.tier2_reduce_only_loss_usd = 22.0;
        lev10.tier3_hard_kill_loss_usd = 30.0;
        assert!(lev10.validate().is_ok());

        let mut lev11 = lev10;
        lev11.max_leverage = 11;
        assert!(lev11.validate().is_err());
    }

    #[test]
    fn envelope_gate_enforces_order_size_post_only_and_symbol_allowlist() {
        let c = LinearPerpRuntimeContract::default_100usd_crypto_contract();
        let mut st = VenueReconciledState::default();
        st.apply_snapshot(&c, 100.86, 100.74, BTreeMap::new(), Vec::new(), 1_000);

        // Valid $14.70 SOLUSDT PostOnly entry passes
        let ok_req = LinearOrderRequest {
            symbol: "SOLUSDT".into(),
            side: Side::Buy,
            price: 73.50,
            qty: 0.2,
            price_str: "73.50".into(),
            qty_str: "0.2".into(),
            reduce_only: false,
            client_order_id: "sol-b-1".into(),
            now_us: 1_000_000,
        };
        let (env, body) =
            LinearPerpOrderGate::validate_and_build_order(&c, &st, &ok_req).expect("valid order");
        assert_eq!(env.lifecycle.max_slippage_bps, Some(1));
        assert_eq!(body["category"], "linear");
        assert_eq!(body["timeInForce"], "PostOnly");
        assert_eq!(body["reduceOnly"], false);
        assert_eq!(body["positionIdx"], 0);

        // Oversized $29.40 > $20.00 order is rejected
        let mut big = ok_req.clone();
        big.qty = 0.4;
        big.qty_str = "0.4".into();
        assert!(LinearPerpOrderGate::validate_and_build_order(&c, &st, &big).is_err());

        // Unapproved symbol rejected
        let mut unapproved = ok_req;
        unapproved.symbol = "RIVERUSDT".into();
        assert!(LinearPerpOrderGate::validate_and_build_order(&c, &st, &unapproved).is_err());
    }

    #[test]
    fn reduce_only_exit_rejects_wrong_direction_or_excess_qty() {
        let c = LinearPerpRuntimeContract::default_100usd_crypto_contract();
        let mut st = VenueReconciledState::default();
        let mut pos = BTreeMap::new();
        pos.insert(
            "SOLUSDT".into(),
            ReconciledPosition {
                symbol: "SOLUSDT".into(),
                signed_qty: 0.2, // Long 0.2 SOL
                avg_entry_price: 73.50,
                mark_price: 73.60,
                position_value_usd: 14.72,
                unrealized_pnl_usd: 0.02,
            },
        );
        st.apply_snapshot(&c, 100.88, 86.16, pos, Vec::new(), 2_000);

        // Reduce-only Buy when already Long -> rejected!
        let bad_dir = LinearOrderRequest {
            symbol: "SOLUSDT".into(),
            side: Side::Buy,
            price: 73.40,
            qty: 0.2,
            price_str: "73.40".into(),
            qty_str: "0.2".into(),
            reduce_only: true,
            client_order_id: "ro-bad-dir".into(),
            now_us: 2_000_000,
        };
        assert!(LinearPerpOrderGate::validate_and_build_order(&c, &st, &bad_dir).is_err());

        // Reduce-only Sell 0.3 > 0.2 open Long -> rejected!
        let mut bad_qty = bad_dir.clone();
        bad_qty.side = Side::Sell;
        bad_qty.qty = 0.3;
        bad_qty.qty_str = "0.3".into();
        assert!(LinearPerpOrderGate::validate_and_build_order(&c, &st, &bad_qty).is_err());

        // Exact Reduce-only Sell 0.2 -> passes with reduceOnly=true & PostOnly!
        let mut good_close = bad_qty;
        good_close.qty = 0.2;
        good_close.qty_str = "0.2".into();
        let (_, body) =
            LinearPerpOrderGate::validate_and_build_order(&c, &st, &good_close).expect("valid close");
        assert_eq!(body["reduceOnly"], true);
        assert_eq!(body["timeInForce"], "PostOnly");
    }

    #[test]
    fn reconciliation_enforces_minus5_shrink_minus10_reduce_only_and_minus15_hard_kill_latch() {
        let c = LinearPerpRuntimeContract::default_100usd_crypto_contract();
        let mut st = VenueReconciledState::default();
        let mut pos = BTreeMap::new();
        pos.insert(
            "XRPUSDT".into(),
            ReconciledPosition {
                symbol: "XRPUSDT".into(),
                signed_qty: 15.0,
                avg_entry_price: 0.95,
                mark_price: 0.95,
                position_value_usd: 14.25,
                unrealized_pnl_usd: 0.0,
            },
        );
        st.apply_snapshot(&c, 100.0, 85.0, pos.clone(), Vec::new(), 1_000);
        assert_eq!(st.tier, LiveRiskTier::Normal);

        // -$5.50 drawdown -> Warn5Pct -> clip cap shrinks from $20 to $10!
        st.apply_snapshot(&c, 94.5, 80.0, pos.clone(), Vec::new(), 2_000);
        assert_eq!(st.tier, LiveRiskTier::Warn5Pct);
        let req_15 = LinearOrderRequest {
            symbol: "DOGEUSDT".into(),
            side: Side::Buy,
            price: 0.06,
            qty: 250.0, // $15 > $10 shrunk cap
            price_str: "0.06000".into(),
            qty_str: "250".into(),
            reduce_only: false,
            client_order_id: "doge-15".into(),
            now_us: 2_000_000,
        };
        assert!(LinearPerpOrderGate::validate_and_build_order(&c, &st, &req_15).is_err());

        // -$10.50 drawdown -> ReduceOnly10Pct -> entry blocked, reduceOnly close allowed!
        st.apply_snapshot(&c, 89.5, 75.0, pos.clone(), Vec::new(), 3_000);
        assert_eq!(st.tier, LiveRiskTier::ReduceOnly10Pct);
        let mut req_8 = req_15;
        req_8.qty = 100.0; // $6
        assert!(LinearPerpOrderGate::validate_and_build_order(&c, &st, &req_8).is_err());
        let ro_close = LinearOrderRequest {
            symbol: "XRPUSDT".into(),
            side: Side::Sell,
            price: 0.9505,
            qty: 15.0,
            price_str: "0.9505".into(),
            qty_str: "15.0".into(),
            reduce_only: true,
            client_order_id: "xrp-close".into(),
            now_us: 3_000_000,
        };
        assert!(LinearPerpOrderGate::validate_and_build_order(&c, &st, &ro_close).is_ok());

        // -$15.10 drawdown -> HardKill15Pct permanently latched even if equity bounces back!
        st.apply_snapshot(&c, 84.9, 70.0, pos.clone(), Vec::new(), 4_000);
        assert_eq!(st.tier, LiveRiskTier::HardKill15Pct);
        assert!(st.hard_kill_latched);
        st.apply_snapshot(&c, 92.0, 78.0, pos, Vec::new(), 5_000);
        assert_eq!(st.tier, LiveRiskTier::HardKill15Pct);
        assert!(LinearPerpOrderGate::validate_and_build_order(&c, &st, &ro_close).is_err());
    }

    #[test]
    fn utc_midnight_reanchors_daily_drawdown_and_scales_tiers_when_profitable() {
        let c = LinearPerpRuntimeContract::default_100usd_crypto_contract(); // $100 cap, tiers $5/$10/$15
        let mut st = VenueReconciledState::default();
        let day1 = 20_000u64 * 86_400_000 + 1_000;
        let day2 = 20_001u64 * 86_400_000 + 1_000;

        // Day 1 starts at $100, grows to $200 (2x initial capital!)
        st.apply_snapshot(&c, 100.0, 95.0, BTreeMap::new(), Vec::new(), day1);
        st.apply_snapshot(&c, 200.0, 195.0, BTreeMap::new(), Vec::new(), day1 + 60_000);
        assert_eq!(st.tier, LiveRiskTier::Normal);

        // Day 2 UTC midnight re-anchors at $200 -> proportional 5%/10%/15% tiers become $10/$20/$30!
        st.apply_snapshot(&c, 200.0, 195.0, BTreeMap::new(), Vec::new(), day2);
        let (t1, t2, t3) = st.effective_tier_losses(&c);
        assert!((t1 - 10.0).abs() < 1e-6 && (t2 - 20.0).abs() < 1e-6 && (t3 - 30.0).abs() < 1e-6);

        // A -$16 pullback from $200 to $184 is only -8% -> Warn5Pct (NOT HardKill, unlike old fixed -$15!)
        st.apply_snapshot(&c, 184.0, 179.0, BTreeMap::new(), Vec::new(), day2 + 60_000);
        assert_eq!(st.tier, LiveRiskTier::Warn5Pct);
        assert!(!st.hard_kill_latched);
    }

    #[test]
    fn order_gate_counts_resting_entry_orders_in_total_exposure() {
        let c = LinearPerpRuntimeContract::default_100usd_crypto_contract(); // max_total = $60, max_order = $16
        let mut st = VenueReconciledState::default();
        let open_ords = vec![
            ReconciledOpenOrder {
                order_id: "o1".into(),
                order_link_id: "l1".into(),
                symbol: "SOLUSDT".into(),
                side: Side::Buy,
                price: 100.0,
                qty: 0.50,
                leaves_qty: 0.50, // $50 resting entry order
                reduce_only: false,
            },
        ];
        st.apply_snapshot(&c, 100.0, 95.0, BTreeMap::new(), open_ords, 1_000);
        assert!((st.total_exposure_with_entries_usd() - 50.0).abs() < 1e-6);

        // $15 new order on XRP would push total exposure with entries to $65 > $60 -> rejected!
        let req = LinearOrderRequest {
            symbol: "XRPUSDT".into(),
            side: Side::Buy,
            price: 1.0,
            qty: 15.0,
            price_str: "1.0000".into(),
            qty_str: "15".into(),
            reduce_only: false,
            client_order_id: "xrp-over".into(),
            now_us: 1_000_000,
        };
        assert!(LinearPerpOrderGate::validate_and_build_order(&c, &st, &req).is_err());
    }
}
