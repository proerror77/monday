use async_trait::async_trait;
use hmac::{Hmac, Mac};
use reqwest::redirect::Policy;
use reqwest::Client;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use url::Url;

use crate::envelope::{verify_envelope, LiveSmallEnvelope, VerifyEnvelopeParams};
use crate::spec::{DeepWickSpec, StrategyProfile};
use crate::strategy::{
    decimal_from_f64, format_quantized, format_quantized_decimal, quantize_down, quantize_up,
    Bar1m, InstrumentMeta,
};
use crate::{Clock, DeepWickError, DwResult, SystemClock};

type HmacSha256 = Hmac<Sha256>;

pub const ALLOWED_BYBIT_REST_HOSTS: [&str; 1] = ["api.bybit.com"];
pub const DEFAULT_BYBIT_REST_URL: &str = "https://api.bybit.com";
pub const DEFAULT_RECV_WINDOW_MS: u64 = 10_000;
pub const BYBIT_RET_TIMESTAMP_ERR: i64 = 10002;
pub const ENTRY_LINK_PREFIX: &str = "dw-ent-";
pub const TP_LINK_PREFIX: &str = "dw-tp-";
pub const EXIT_LINK_PREFIX: &str = "dw-ex-";

pub fn validate_rest_url(base_url: &str, allow_localhost_http: bool) -> DwResult<String> {
    let parsed = Url::parse(base_url).map_err(|err| {
        DeepWickError::Envelope(format!("invalid Bybit REST base_url {base_url:?}: {err}"))
    })?;
    let host = parsed.host_str().ok_or_else(|| {
        DeepWickError::Envelope(format!("disallowed Bybit REST base_url: {base_url:?}"))
    })?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost");
    if allow_localhost_http && parsed.scheme() == "http" && is_loopback {
        let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
        return Ok(format!("http://{host}{port}"));
    }
    if parsed.scheme() != "https" || !ALLOWED_BYBIT_REST_HOSTS.contains(&host) {
        return Err(DeepWickError::Envelope(format!(
            "disallowed Bybit REST base_url: {base_url:?}"
        )));
    }
    let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    Ok(format!("https://{host}{port}"))
}

fn build_http_client(timeout: Duration) -> DwResult<Client> {
    Client::builder()
        .timeout(timeout)
        .redirect(Policy::none())
        .user_agent("monday-deep-wick-live/1.0")
        .build()
        .map_err(|err| DeepWickError::Transport(format!("build HTTP client failed: {err}")))
}

fn parse_f64_field(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn parse_i64_field(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn parse_required_i64_field(v: Option<&Value>, field: &str, context: &str) -> DwResult<i64> {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .ok_or_else(|| DeepWickError::Transport(format!("{context}: non-integer {field} {n}"))),
        Some(Value::String(s)) => s.trim().parse::<i64>().map_err(|_| {
            DeepWickError::Transport(format!("{context}: invalid {field} string {s:?}"))
        }),
        Some(other) => Err(DeepWickError::Transport(format!(
            "{context}: invalid {field} {other}"
        ))),
        None => Err(DeepWickError::Transport(format!(
            "{context}: missing {field} in Bybit response"
        ))),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExchangePosition {
    pub signed_qty: f64,
    pub avg_entry_price: f64,
    pub mark_price: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExchangeOpenOrder {
    pub symbol: String,
    pub order_id: String,
    pub order_link_id: String,
    pub side: String,
    pub reduce_only: bool,
    pub qty: f64,
    pub leaves_qty: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderStatusSnapshot {
    pub order_id: String,
    pub status: String,
    pub exec_qty: f64,
    pub avg_price: f64,
}

#[derive(Debug, Clone)]
pub struct PostOnlyOrderRequest<'a> {
    pub symbol: &'a str,
    pub side: &'a str,
    pub qty: f64,
    pub price: f64,
    pub reduce_only: bool,
    pub order_link_id: &'a str,
    pub inst: &'a InstrumentMeta,
    pub nav_usd: f64,
}

#[derive(Debug, Clone)]
pub struct IocExitOrderRequest<'a> {
    pub symbol: &'a str,
    pub side: &'a str,
    pub qty: f64,
    pub bid1: f64,
    pub ask1: f64,
    pub inst: &'a InstrumentMeta,
    pub order_link_id: &'a str,
    pub nav_usd: f64,
}

#[async_trait]
pub trait PublicMarketApi: Send + Sync {
    async fn fetch_instruments_info(
        &self,
        symbols: &[String],
    ) -> DwResult<BTreeMap<String, InstrumentMeta>>;

    async fn fetch_tickers(
        &self,
        symbols: &[String],
    ) -> DwResult<BTreeMap<String, (f64, f64, f64)>>;

    async fn fetch_closed_1m_klines(
        &self,
        symbol: &str,
        now_ms: i64,
        limit: usize,
    ) -> DwResult<Vec<Bar1m>>;
}

#[async_trait]
pub trait PrivateExecutionApi: Send + Sync {
    async fn verify_account_and_envelope(
        &self,
        allow_nav_above_cap: bool,
    ) -> DwResult<(String, f64, f64)>;

    async fn fetch_wallet_equity(&self) -> DwResult<(f64, f64)>;

    async fn fetch_open_positions(&self) -> DwResult<BTreeMap<String, ExchangePosition>>;

    async fn fetch_open_orders(&self, symbol: Option<&str>) -> DwResult<Vec<ExchangeOpenOrder>>;

    async fn fetch_order_status(
        &self,
        symbol: &str,
        order_id: &str,
    ) -> DwResult<OrderStatusSnapshot>;

    async fn fetch_order_status_by_link_id(
        &self,
        symbol: &str,
        order_link_id: &str,
    ) -> DwResult<OrderStatusSnapshot>;

    async fn cancel_order(&self, symbol: &str, order_id: &str) -> DwResult<bool>;

    async fn cancel_all_open_orders(&self, entry_only: bool) -> DwResult<usize>;

    async fn place_post_only_limit(
        &self,
        req: &PostOnlyOrderRequest<'_>,
    ) -> DwResult<(String, String)>;

    async fn place_ioc_reduce_only(
        &self,
        req: &IocExitOrderRequest<'_>,
    ) -> DwResult<OrderStatusSnapshot>;
}

pub struct BybitV5PublicClient {
    base_url: String,
    http: Client,
}

impl BybitV5PublicClient {
    pub fn new(base_url: &str, timeout: Duration) -> DwResult<Self> {
        let validated = validate_rest_url(base_url, false)?;
        let http = build_http_client(timeout)?;
        Ok(Self {
            base_url: validated,
            http,
        })
    }

    #[cfg(test)]
    pub fn new_for_test(base_url: &str, timeout: Duration) -> DwResult<Self> {
        let validated = validate_rest_url(base_url, true)?;
        let http = build_http_client(timeout)?;
        Ok(Self {
            base_url: validated,
            http,
        })
    }

    async fn get_json(&self, path: &str, params: &[(&str, String)]) -> DwResult<Value> {
        let mut url = Url::parse(&format!("{}{path}", self.base_url))
            .map_err(|err| DeepWickError::Transport(format!("invalid URL: {err}")))?;
        {
            let mut pairs = url.query_pairs_mut();
            let mut sorted: Vec<(&str, &str)> =
                params.iter().map(|(k, v)| (*k, v.as_str())).collect();
            sorted.sort_by_key(|(k, _)| *k);
            for (k, v) in sorted {
                pairs.append_pair(k, v);
            }
        }
        let resp =
            self.http.get(url).send().await.map_err(|err| {
                DeepWickError::Transport(format!("Bybit public GET {path}: {err}"))
            })?;
        if resp.status().is_redirection() {
            return Err(DeepWickError::Transport(format!(
                "HTTP redirect rejected fail-closed (code={})",
                resp.status().as_u16()
            )));
        }
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|err| DeepWickError::Transport(format!("read response {path}: {err}")))?;
        if !status.is_success() {
            return Err(DeepWickError::Transport(format!(
                "Bybit public HTTP {} on {path}: {}",
                status.as_u16(),
                truncate_chars(&text, 200)
            )));
        }
        let out: Value = serde_json::from_str(&text)
            .map_err(|err| DeepWickError::Transport(format!("parse JSON {path}: {err}")))?;
        let ret_code = parse_required_i64_field(
            out.get("retCode"),
            "retCode",
            &format!("Bybit public {path}"),
        )?;
        if ret_code != 0 {
            return Err(DeepWickError::Transport(format!(
                "Bybit public error on {path}: {} {}",
                ret_code,
                out.get("retMsg").and_then(Value::as_str).unwrap_or("")
            )));
        }
        Ok(out)
    }
}

#[async_trait]
impl PublicMarketApi for BybitV5PublicClient {
    async fn fetch_instruments_info(
        &self,
        symbols: &[String],
    ) -> DwResult<BTreeMap<String, InstrumentMeta>> {
        let wanted: std::collections::BTreeSet<&str> = symbols.iter().map(String::as_str).collect();
        let mut out = BTreeMap::new();
        let mut cursor = String::new();
        loop {
            let mut params = vec![
                ("category", "linear".to_string()),
                ("limit", "1000".to_string()),
            ];
            if !cursor.is_empty() {
                params.push(("cursor", cursor.clone()));
            }
            let res = self
                .get_json("/v5/market/instruments-info", &params)
                .await?;
            let result = res.get("result").and_then(Value::as_object);
            if let Some(list) = result.and_then(|r| r.get("list")).and_then(Value::as_array) {
                for row in list {
                    let sym = row.get("symbol").and_then(Value::as_str).unwrap_or("");
                    if !wanted.contains(sym) {
                        continue;
                    }
                    if row.get("status").and_then(Value::as_str) != Some("Trading") {
                        continue;
                    }
                    let pf = row.get("priceFilter");
                    let lf = row.get("lotSizeFilter");
                    let tick_size = parse_f64_field(pf.and_then(|v| v.get("tickSize")));
                    let qty_step = parse_f64_field(lf.and_then(|v| v.get("qtyStep")));
                    let min_order_qty = parse_f64_field(lf.and_then(|v| v.get("minOrderQty")));
                    let min_notional = parse_f64_field(lf.and_then(|v| v.get("minNotionalValue")));
                    if tick_size > 0.0 && qty_step > 0.0 && min_order_qty > 0.0 {
                        out.insert(
                            sym.to_string(),
                            InstrumentMeta {
                                symbol: sym.to_string(),
                                tick_size,
                                qty_step,
                                min_order_qty,
                                min_notional_usd: min_notional.max(5.0),
                            },
                        );
                    }
                }
            }
            let next = result
                .and_then(|r| r.get("nextPageCursor"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if next.is_empty() || next == cursor {
                break;
            }
            cursor = next.to_string();
        }
        Ok(out)
    }

    async fn fetch_tickers(
        &self,
        symbols: &[String],
    ) -> DwResult<BTreeMap<String, (f64, f64, f64)>> {
        let wanted: std::collections::BTreeSet<&str> = symbols.iter().map(String::as_str).collect();
        let res = self
            .get_json("/v5/market/tickers", &[("category", "linear".to_string())])
            .await?;
        let mut out = BTreeMap::new();
        if let Some(list) = res
            .get("result")
            .and_then(|r| r.get("list"))
            .and_then(Value::as_array)
        {
            for row in list {
                let sym = row.get("symbol").and_then(Value::as_str).unwrap_or("");
                if !wanted.contains(sym) {
                    continue;
                }
                let bid1 = parse_f64_field(row.get("bid1Price"));
                let ask1 = parse_f64_field(row.get("ask1Price"));
                let last_px = parse_f64_field(row.get("lastPrice"));
                if bid1 > 0.0 && ask1 >= bid1 && last_px > 0.0 {
                    out.insert(sym.to_string(), (bid1, ask1, last_px));
                }
            }
        }
        Ok(out)
    }

    async fn fetch_closed_1m_klines(
        &self,
        symbol: &str,
        now_ms: i64,
        limit: usize,
    ) -> DwResult<Vec<Bar1m>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut by_ts: BTreeMap<i64, Bar1m> = BTreeMap::new();
        let mut cursor_end: Option<i64> = None;
        let max_pages = (limit / 900) + 2;

        for _page in 0..max_pages {
            let remaining = limit.saturating_sub(by_ts.len());
            if remaining == 0 {
                break;
            }
            let page_limit = remaining.min(1000);
            let mut params = vec![
                ("category", "linear".to_string()),
                ("interval", "1".to_string()),
                ("limit", page_limit.to_string()),
                ("symbol", symbol.to_string()),
            ];
            if let Some(end_ms) = cursor_end {
                params.push(("end", end_ms.to_string()));
            }
            let res = self.get_json("/v5/market/kline", &params).await?;
            let Some(list) = res
                .get("result")
                .and_then(|r| r.get("list"))
                .and_then(Value::as_array)
            else {
                break;
            };
            if list.is_empty() {
                break;
            }
            let mut earliest_ts: Option<i64> = None;
            let mut added_this_page = 0_usize;
            for row in list {
                let Some(arr) = row.as_array() else {
                    continue;
                };
                if arr.len() < 5 {
                    continue;
                }
                let ts_ms = parse_i64_field(arr.first());
                earliest_ts = Some(earliest_ts.map_or(ts_ms, |prev| prev.min(ts_ms)));
                if ts_ms + 60_000 > now_ms {
                    continue;
                }
                let bar = Bar1m {
                    ts_ms,
                    open: parse_f64_field(arr.get(1)),
                    high: parse_f64_field(arr.get(2)),
                    low: parse_f64_field(arr.get(3)),
                    close: parse_f64_field(arr.get(4)),
                    volume: parse_f64_field(arr.get(5)),
                    turnover: parse_f64_field(arr.get(6)),
                };
                if by_ts.insert(ts_ms, bar).is_none() {
                    added_this_page += 1;
                }
            }
            if by_ts.len() >= limit || list.len() < page_limit || added_this_page == 0 {
                break;
            }
            let Some(min_ts) = earliest_ts else {
                break;
            };
            if min_ts <= 60_000 {
                break;
            }
            cursor_end = Some(min_ts - 1);
        }

        let mut bars: Vec<Bar1m> = by_ts.into_values().collect();
        if bars.len() > limit {
            let drain_end = bars.len() - limit;
            bars.drain(0..drain_end);
        }
        Ok(bars)
    }
}

pub struct BybitPrivateCredentials {
    pub api_key: String,
    pub api_secret: String,
    pub envelope_hmac_key: String,
}

impl BybitPrivateCredentials {
    pub fn from_env() -> DwResult<Self> {
        let api_key = std::env::var("BYBIT_API_KEY")
            .unwrap_or_default()
            .trim()
            .to_string();
        let api_secret = std::env::var("BYBIT_API_SECRET")
            .unwrap_or_default()
            .trim()
            .to_string();
        let envelope_hmac_key = std::env::var("MONDAY_ENVELOPE_HMAC_KEY")
            .unwrap_or_default()
            .trim()
            .to_string();
        if api_key.is_empty() || api_secret.is_empty() {
            return Err(DeepWickError::Envelope(
                "missing BYBIT_API_KEY or BYBIT_API_SECRET".to_string(),
            ));
        }
        if envelope_hmac_key.is_empty() {
            return Err(DeepWickError::Envelope(
                "missing MONDAY_ENVELOPE_HMAC_KEY".to_string(),
            ));
        }
        Ok(Self {
            api_key,
            api_secret,
            envelope_hmac_key,
        })
    }
}

pub struct BybitPrivateClientConfig {
    pub envelope: LiveSmallEnvelope,
    pub profile: StrategyProfile,
    pub spec: DeepWickSpec,
    pub confirm_live_small: bool,
    pub base_url: String,
    pub recv_window_ms: u64,
    pub timeout: Duration,
    pub credentials: BybitPrivateCredentials,
    pub clock: Arc<dyn Clock>,
}

pub struct BybitV5PrivateClient {
    base_url: String,
    http: Client,
    envelope: LiveSmallEnvelope,
    profile: StrategyProfile,
    spec: DeepWickSpec,
    confirm_live_small: bool,
    recv_window_ms: u64,
    api_key: String,
    api_secret: String,
    hmac_key: String,
    clock: Arc<dyn Clock>,
    verified_account_id: RwLock<Option<String>>,
}

impl BybitV5PrivateClient {
    pub fn new(cfg: BybitPrivateClientConfig) -> DwResult<Self> {
        let validated = validate_rest_url(&cfg.base_url, false)?;
        Self::build_with_validated_url(validated, cfg)
    }

    #[cfg(test)]
    pub fn new_for_test(cfg: BybitPrivateClientConfig) -> DwResult<Self> {
        let validated = validate_rest_url(&cfg.base_url, true)?;
        Self::build_with_validated_url(validated, cfg)
    }

    fn build_with_validated_url(
        validated_url: String,
        cfg: BybitPrivateClientConfig,
    ) -> DwResult<Self> {
        if cfg.credentials.api_key.trim().is_empty() || cfg.credentials.api_secret.trim().is_empty()
        {
            return Err(DeepWickError::Envelope(
                "missing BYBIT_API_KEY or BYBIT_API_SECRET".to_string(),
            ));
        }
        if cfg.credentials.envelope_hmac_key.trim().is_empty() {
            return Err(DeepWickError::Envelope(
                "missing MONDAY_ENVELOPE_HMAC_KEY".to_string(),
            ));
        }
        let http = build_http_client(cfg.timeout)?;
        Ok(Self {
            base_url: validated_url,
            http,
            envelope: cfg.envelope,
            profile: cfg.profile,
            spec: cfg.spec,
            confirm_live_small: cfg.confirm_live_small,
            recv_window_ms: cfg.recv_window_ms,
            api_key: cfg.credentials.api_key.trim().to_string(),
            api_secret: cfg.credentials.api_secret.trim().to_string(),
            hmac_key: cfg.credentials.envelope_hmac_key.trim().to_string(),
            clock: cfg.clock,
            verified_account_id: RwLock::new(None),
        })
    }

    pub fn from_env(
        envelope: LiveSmallEnvelope,
        profile: StrategyProfile,
        spec: DeepWickSpec,
        confirm_live_small: bool,
    ) -> DwResult<Self> {
        Self::new(BybitPrivateClientConfig {
            envelope,
            profile,
            spec,
            confirm_live_small,
            base_url: DEFAULT_BYBIT_REST_URL.to_string(),
            recv_window_ms: DEFAULT_RECV_WINDOW_MS,
            timeout: Duration::from_secs(15),
            credentials: BybitPrivateCredentials::from_env()?,
            clock: Arc::new(SystemClock),
        })
    }

    fn require_envelope_valid(
        &self,
        nav_usd: Option<f64>,
        reduce_only: bool,
        require_confirm: bool,
    ) -> DwResult<()> {
        if require_confirm && !self.confirm_live_small {
            return Err(DeepWickError::Envelope(
                "live order submission requires confirm_live_small=true".to_string(),
            ));
        }
        let verified_acct = self
            .verified_account_id
            .read()
            .map_err(|_| DeepWickError::Runtime("account lock poisoned".to_string()))?
            .clone();
        verify_envelope(
            &self.envelope,
            &VerifyEnvelopeParams {
                expected_profile: self.profile,
                hmac_secret: &self.hmac_key,
                now_utc: self.clock.now_utc(),
                authenticated_account_id: verified_acct.as_deref(),
                nav_usd,
                allow_nav_above_cap_for_reduce_only: reduce_only,
                spec: Some(self.spec),
            },
        )
    }

    pub async fn signed_request(
        &self,
        method: &str,
        path: &str,
        body_or_query: &str,
    ) -> DwResult<Value> {
        let max_10002_retries: usize = if method == "GET" { 2 } else { 1 };
        let url = if method == "GET" && !body_or_query.is_empty() {
            format!("{}{path}?{body_or_query}", self.base_url)
        } else {
            format!("{}{path}", self.base_url)
        };

        for attempt in 0..=max_10002_retries {
            let ts_ms = self.clock.now_ms().to_string();
            let payload = format!(
                "{ts_ms}{}{}{body_or_query}",
                self.api_key, self.recv_window_ms
            );
            let mut mac = HmacSha256::new_from_slice(self.api_secret.as_bytes())
                .map_err(|err| DeepWickError::Transport(format!("HMAC init error: {err}")))?;
            mac.update(payload.as_bytes());
            let sig = hex::encode(mac.finalize().into_bytes());

            let req_builder = match method {
                "GET" => self.http.get(&url),
                "POST" => self.http.post(&url).body(body_or_query.to_string()),
                other => {
                    return Err(DeepWickError::Transport(format!(
                        "unsupported HTTP method {other}"
                    )))
                }
            };
            let resp = req_builder
                .header("X-BAPI-API-KEY", &self.api_key)
                .header("X-BAPI-SIGN", sig)
                .header("X-BAPI-TIMESTAMP", ts_ms)
                .header("X-BAPI-RECV-WINDOW", self.recv_window_ms.to_string())
                .header("Content-Type", "application/json")
                .send()
                .await
                .map_err(|err| {
                    DeepWickError::Transport(format!("Bybit private {method} {path}: {err}"))
                })?;

            if resp.status().is_redirection() {
                return Err(DeepWickError::Transport(format!(
                    "HTTP redirect rejected fail-closed (code={})",
                    resp.status().as_u16()
                )));
            }
            let status = resp.status();
            let raw = resp.text().await.map_err(|err| {
                DeepWickError::Transport(format!("read Bybit private response {path}: {err}"))
            })?;
            if !status.is_success() {
                return Err(DeepWickError::Transport(format!(
                    "Bybit private HTTP {} on {path}: {}",
                    status.as_u16(),
                    truncate_chars(&raw, 200)
                )));
            }
            let out: Value = serde_json::from_str(&raw).map_err(|err| {
                DeepWickError::Transport(format!("parse Bybit private JSON {path}: {err}"))
            })?;
            let ret_code = parse_required_i64_field(
                out.get("retCode"),
                "retCode",
                &format!("Bybit private {method} {path}"),
            )?;
            if ret_code == 0 {
                return Ok(out);
            }
            if ret_code == BYBIT_RET_TIMESTAMP_ERR && attempt < max_10002_retries {
                continue;
            }
            let ret_msg = out
                .get("retMsg")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(DeepWickError::Transport(format!(
                "Bybit V5 private error {ret_code}: {ret_msg}"
            )));
        }
        Err(DeepWickError::Transport(
            "Bybit V5 private request exhausted retries".to_string(),
        ))
    }

    async fn fetch_authenticated_account_id(&self) -> DwResult<String> {
        let res = self.signed_request("GET", "/v5/user/query-api", "").await?;
        let Some(result) = res.get("result").and_then(Value::as_object) else {
            return Err(DeepWickError::Envelope(
                "Bybit /v5/user/query-api returned invalid payload".to_string(),
            ));
        };
        let raw_id = result.get("userID").or_else(|| result.get("id"));
        let acct = match raw_id {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        if acct.is_empty() {
            return Err(DeepWickError::Envelope(
                "Bybit /v5/user/query-api returned empty userID".to_string(),
            ));
        }
        Ok(acct)
    }

    async fn verify_one_way_mode(&self, probe_symbol: &str) -> DwResult<()> {
        let q = format!("category=linear&symbol={}", encode_query_val(probe_symbol));
        let res = self.signed_request("GET", "/v5/position/list", &q).await?;
        let rows = res
            .get("result")
            .and_then(|r| r.get("list"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if rows.is_empty() {
            return Err(DeepWickError::Envelope(format!(
                "cannot verify One-Way Mode: empty position/list for {probe_symbol}"
            )));
        }
        let idxs: Vec<i64> = rows
            .iter()
            .map(|r| {
                parse_required_i64_field(
                    r.get("positionIdx"),
                    "positionIdx",
                    "Bybit verify_one_way_mode",
                )
            })
            .collect::<DwResult<Vec<i64>>>()?;
        if idxs != vec![0] {
            return Err(DeepWickError::Envelope(format!(
                "Bybit account is not One-Way Mode (positionIdx={idxs:?})"
            )));
        }
        Ok(())
    }
}

fn encode_query_val(val: &str) -> String {
    url::form_urlencoded::byte_serialize(val.as_bytes()).collect()
}

#[async_trait]
impl PrivateExecutionApi for BybitV5PrivateClient {
    async fn verify_account_and_envelope(
        &self,
        allow_nav_above_cap: bool,
    ) -> DwResult<(String, f64, f64)> {
        let acct_id = self.fetch_authenticated_account_id().await?;
        {
            let mut guard = self
                .verified_account_id
                .write()
                .map_err(|_| DeepWickError::Runtime("account lock poisoned".to_string()))?;
            *guard = Some(acct_id.clone());
        }
        self.verify_one_way_mode("BTCUSDT").await?;
        let (eq, avail) = self.fetch_wallet_equity().await?;
        self.require_envelope_valid(Some(eq), allow_nav_above_cap, false)?;
        Ok((acct_id, eq, avail))
    }

    async fn fetch_wallet_equity(&self) -> DwResult<(f64, f64)> {
        let res = self
            .signed_request("GET", "/v5/account/wallet-balance", "accountType=UNIFIED")
            .await?;
        let row = res
            .get("result")
            .and_then(|r| r.get("list"))
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .ok_or_else(|| {
                DeepWickError::Envelope("empty wallet-balance list from Bybit".to_string())
            })?;
        let eq = parse_f64_field(row.get("totalEquity"));
        let avail = parse_f64_field(row.get("totalAvailableBalance"));
        if !(eq.is_finite() && eq > 0.0) {
            return Err(DeepWickError::Envelope(format!(
                "invalid Bybit UTA totalEquity: {eq}"
            )));
        }
        Ok((eq, avail.max(0.0)))
    }

    async fn fetch_open_positions(&self) -> DwResult<BTreeMap<String, ExchangePosition>> {
        let mut positions = BTreeMap::new();
        let mut cursor = String::new();
        loop {
            let mut q = "category=linear&settleCoin=USDT&limit=200".to_string();
            if !cursor.is_empty() {
                q.push_str("&cursor=");
                q.push_str(&encode_query_val(&cursor));
            }
            let res = self.signed_request("GET", "/v5/position/list", &q).await?;
            let result = res.get("result").and_then(Value::as_object);
            let list = result
                .and_then(|r| r.get("list"))
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    DeepWickError::Transport(
                        "Bybit /v5/position/list missing result.list array".to_string(),
                    )
                })?;
            for row in list {
                let idx = parse_required_i64_field(
                    row.get("positionIdx"),
                    "positionIdx",
                    "Bybit /v5/position/list",
                )?;
                if idx != 0 {
                    let sym = row.get("symbol").and_then(Value::as_str).unwrap_or("");
                    return Err(DeepWickError::Envelope(format!(
                        "non-One-Way positionIdx={idx} on {sym}"
                    )));
                }
                let size = parse_f64_field(row.get("size"));
                if size <= 0.0 {
                    continue;
                }
                let side = row.get("side").and_then(Value::as_str).unwrap_or("");
                let signed_qty = if side == "Buy" { size } else { -size };
                let sym = row
                    .get("symbol")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let avg_entry_price = parse_f64_field(row.get("avgPrice"));
                let mark_raw = parse_f64_field(row.get("markPrice"));
                let mark_price = if mark_raw > 0.0 {
                    mark_raw
                } else {
                    avg_entry_price
                };
                positions.insert(
                    sym,
                    ExchangePosition {
                        signed_qty,
                        avg_entry_price,
                        mark_price,
                    },
                );
            }
            let nxt = result
                .and_then(|r| r.get("nextPageCursor"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if nxt.is_empty() || nxt == cursor {
                break;
            }
            cursor = nxt.to_string();
        }
        Ok(positions)
    }

    async fn fetch_open_orders(&self, symbol: Option<&str>) -> DwResult<Vec<ExchangeOpenOrder>> {
        let mut orders = Vec::new();
        let mut cursor = String::new();
        loop {
            let mut q = match symbol {
                Some(sym) => format!(
                    "category=linear&symbol={}&openOnly=0&limit=50",
                    encode_query_val(sym)
                ),
                None => "category=linear&settleCoin=USDT&openOnly=0&limit=50".to_string(),
            };
            if !cursor.is_empty() {
                q.push_str("&cursor=");
                q.push_str(&encode_query_val(&cursor));
            }
            let res = self.signed_request("GET", "/v5/order/realtime", &q).await?;
            let result = res.get("result").and_then(Value::as_object);
            let list = result
                .and_then(|r| r.get("list"))
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    DeepWickError::Transport(
                        "Bybit /v5/order/realtime missing result.list array".to_string(),
                    )
                })?;
            for row in list {
                let qty = parse_f64_field(row.get("qty"));
                let leaves_raw = parse_f64_field(row.get("leavesQty"));
                orders.push(ExchangeOpenOrder {
                    symbol: row
                        .get("symbol")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    order_id: row
                        .get("orderId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    order_link_id: row
                        .get("orderLinkId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    side: row
                        .get("side")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    reduce_only: row
                        .get("reduceOnly")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    qty,
                    leaves_qty: if leaves_raw > 0.0 { leaves_raw } else { qty },
                });
            }
            let nxt = result
                .and_then(|r| r.get("nextPageCursor"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if nxt.is_empty() || nxt == cursor {
                break;
            }
            cursor = nxt.to_string();
        }
        Ok(orders)
    }

    async fn fetch_order_status(
        &self,
        symbol: &str,
        order_id: &str,
    ) -> DwResult<OrderStatusSnapshot> {
        let q = format!(
            "category=linear&symbol={}&orderId={}",
            encode_query_val(symbol),
            encode_query_val(order_id)
        );
        for ep in ["/v5/order/realtime", "/v5/order/history"] {
            let res = self.signed_request("GET", ep, &q).await?;
            if let Some(it) = res
                .get("result")
                .and_then(|r| r.get("list"))
                .and_then(Value::as_array)
                .and_then(|a| a.first())
            {
                return Ok(OrderStatusSnapshot {
                    order_id: it
                        .get("orderId")
                        .and_then(Value::as_str)
                        .unwrap_or(order_id)
                        .to_string(),
                    status: it
                        .get("orderStatus")
                        .and_then(Value::as_str)
                        .unwrap_or("Unknown")
                        .to_string(),
                    exec_qty: parse_f64_field(it.get("cumExecQty")),
                    avg_price: parse_f64_field(it.get("avgPrice")),
                });
            }
        }
        Ok(OrderStatusSnapshot {
            order_id: order_id.to_string(),
            status: "Unknown".to_string(),
            exec_qty: 0.0,
            avg_price: 0.0,
        })
    }

    async fn fetch_order_status_by_link_id(
        &self,
        symbol: &str,
        order_link_id: &str,
    ) -> DwResult<OrderStatusSnapshot> {
        let q = format!(
            "category=linear&symbol={}&orderLinkId={}",
            encode_query_val(symbol),
            encode_query_val(order_link_id)
        );
        for ep in ["/v5/order/realtime", "/v5/order/history"] {
            let res = self.signed_request("GET", ep, &q).await?;
            if let Some(it) = res
                .get("result")
                .and_then(|r| r.get("list"))
                .and_then(Value::as_array)
                .and_then(|a| a.first())
            {
                return Ok(OrderStatusSnapshot {
                    order_id: it
                        .get("orderId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    status: it
                        .get("orderStatus")
                        .and_then(Value::as_str)
                        .unwrap_or("Unknown")
                        .to_string(),
                    exec_qty: parse_f64_field(it.get("cumExecQty")),
                    avg_price: parse_f64_field(it.get("avgPrice")),
                });
            }
        }
        Ok(OrderStatusSnapshot {
            order_id: String::new(),
            status: "NotFound".to_string(),
            exec_qty: 0.0,
            avg_price: 0.0,
        })
    }

    async fn cancel_order(&self, symbol: &str, order_id: &str) -> DwResult<bool> {
        let body = serde_json::to_string(&json!({
            "category": "linear",
            "symbol": symbol,
            "orderId": order_id,
        }))
        .map_err(|err| DeepWickError::Runtime(format!("serialize cancel body: {err}")))?;
        match self.signed_request("POST", "/v5/order/cancel", &body).await {
            Ok(_) => Ok(true),
            Err(DeepWickError::Transport(msg))
                if msg.contains("110001") || msg.contains("170213") =>
            {
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }

    async fn cancel_all_open_orders(&self, entry_only: bool) -> DwResult<usize> {
        let open_orders = self.fetch_open_orders(None).await?;
        if !entry_only {
            if !open_orders.is_empty() {
                let body = r#"{"category":"linear","settleCoin":"USDT"}"#;
                self.signed_request("POST", "/v5/order/cancel-all", body)
                    .await?;
            }
            let rem = self.fetch_open_orders(None).await?;
            if !rem.is_empty() {
                return Err(DeepWickError::Envelope(format!(
                    "failed to cancel all linear open orders ({} remaining)",
                    rem.len()
                )));
            }
            return Ok(open_orders.len());
        }

        let mut cancelled = 0_usize;
        for o in &open_orders {
            if (!o.reduce_only || o.order_link_id.starts_with(ENTRY_LINK_PREFIX))
                && self.cancel_order(&o.symbol, &o.order_id).await?
            {
                cancelled += 1;
            }
        }
        let rem_entries: Vec<ExchangeOpenOrder> = self
            .fetch_open_orders(None)
            .await?
            .into_iter()
            .filter(|o| !o.reduce_only || o.order_link_id.starts_with(ENTRY_LINK_PREFIX))
            .collect();
        if !rem_entries.is_empty() {
            return Err(DeepWickError::Envelope(format!(
                "failed to clear all entry open orders ({} remaining)",
                rem_entries.len()
            )));
        }
        Ok(cancelled)
    }

    async fn place_post_only_limit(
        &self,
        req: &PostOnlyOrderRequest<'_>,
    ) -> DwResult<(String, String)> {
        self.require_envelope_valid(Some(req.nav_usd), req.reduce_only, true)?;
        let q_qty = quantize_down(req.qty, req.inst.qty_step);
        let q_px = if req.side == "Buy" {
            quantize_down(req.price, req.inst.tick_size)
        } else {
            quantize_up(req.price, req.inst.tick_size)
        };
        if q_qty <= 0.0 || q_px <= 0.0 {
            return Err(DeepWickError::Envelope(format!(
                "invalid quantized order for {}: qty={q_qty}, px={q_px}",
                req.symbol
            )));
        }
        let notional = q_qty * q_px;
        if notional > self.envelope.max_order_usd {
            return Err(DeepWickError::Envelope(format!(
                "order notional {notional:.2} on {} (reduce_only={}) exceeds envelope max_order_usd {:.2}",
                req.symbol, req.reduce_only, self.envelope.max_order_usd
            )));
        }
        if !req.reduce_only
            && (q_qty < req.inst.min_order_qty || notional < req.inst.min_notional_usd)
        {
            return Err(DeepWickError::Envelope(format!(
                "entry below exchange minimum on {}: notional={notional:.2}",
                req.symbol
            )));
        }
        let link: String = req.order_link_id.chars().take(36).collect();
        let body = serde_json::to_string(&json!({
            "category": "linear",
            "symbol": req.symbol,
            "side": req.side,
            "orderType": "Limit",
            "qty": format_quantized(q_qty, req.inst.qty_step),
            "price": format_quantized(q_px, req.inst.tick_size),
            "timeInForce": "PostOnly",
            "reduceOnly": req.reduce_only,
            "positionIdx": 0,
            "orderLinkId": link,
        }))
        .map_err(|err| DeepWickError::Runtime(format!("serialize post-only order: {err}")))?;
        let res = self
            .signed_request("POST", "/v5/order/create", &body)
            .await?;
        let order_id = res
            .get("result")
            .and_then(|r| r.get("orderId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if order_id.is_empty() {
            return Err(DeepWickError::Envelope(format!(
                "Bybit /v5/order/create returned empty orderId for {}",
                req.symbol
            )));
        }
        match self.fetch_order_status(req.symbol, &order_id).await {
            Ok(snap) => Ok((order_id, snap.status)),
            Err(_) => Ok((order_id, "Unknown".to_string())),
        }
    }

    async fn place_ioc_reduce_only(
        &self,
        req: &IocExitOrderRequest<'_>,
    ) -> DwResult<OrderStatusSnapshot> {
        self.require_envelope_valid(Some(req.nav_usd), true, true)?;
        let q_qty = quantize_down(req.qty, req.inst.qty_step);
        if q_qty <= 0.0 {
            return Err(DeepWickError::Envelope(format!(
                "invalid reduce-only exit qty for {}: {}",
                req.symbol, req.qty
            )));
        }
        let eff_slip_bps = self
            .spec
            .max_slippage_bps
            .min(self.envelope.max_slippage_bps);
        let d_slip_bps = decimal_from_f64(eff_slip_bps).ok_or_else(|| {
            DeepWickError::Envelope(format!("invalid max_slippage_bps: {eff_slip_bps}"))
        })?;
        let d_tick = decimal_from_f64(req.inst.tick_size).ok_or_else(|| {
            DeepWickError::Envelope(format!(
                "invalid tick_size for {}: {}",
                req.symbol, req.inst.tick_size
            ))
        })?;
        if d_tick <= Decimal::ZERO {
            return Err(DeepWickError::Envelope(format!(
                "invalid tick_size for {}: {}",
                req.symbol, req.inst.tick_size
            )));
        }
        let ten_k = Decimal::from(10_000_u32);
        let (d_ref_bbo, d_q_px, actual_slip_bps) = if req.side == "Sell" {
            if !(req.bid1.is_finite() && req.bid1 > 0.0) {
                return Err(DeepWickError::Envelope(format!(
                    "missing bid1 for Sell exit on {}",
                    req.symbol
                )));
            }
            let d_bbo = decimal_from_f64(req.bid1).ok_or_else(|| {
                DeepWickError::Envelope(format!("invalid bid1 for {}", req.symbol))
            })?;
            let raw_floor = d_bbo * (Decimal::ONE - d_slip_bps / ten_k);
            let units =
                (raw_floor / d_tick).round_dp_with_strategy(0, RoundingStrategy::AwayFromZero);
            let q_px = units * d_tick;
            let slip = (d_bbo - q_px) / d_bbo * ten_k;
            (d_bbo, q_px, slip)
        } else {
            if !(req.ask1.is_finite() && req.ask1 > 0.0) {
                return Err(DeepWickError::Envelope(format!(
                    "missing ask1 for Buy exit on {}",
                    req.symbol
                )));
            }
            let d_bbo = decimal_from_f64(req.ask1).ok_or_else(|| {
                DeepWickError::Envelope(format!("invalid ask1 for {}", req.symbol))
            })?;
            let raw_ceil = d_bbo * (Decimal::ONE + d_slip_bps / ten_k);
            let units = (raw_ceil / d_tick).round_dp_with_strategy(0, RoundingStrategy::ToZero);
            let q_px = units * d_tick;
            let slip = (q_px - d_bbo) / d_bbo * ten_k;
            (d_bbo, q_px, slip)
        };
        let q_px_f64 = d_q_px.to_f64().unwrap_or(0.0);
        if d_q_px <= Decimal::ZERO || q_px_f64 <= 0.0 {
            return Err(DeepWickError::Envelope(format!(
                "invalid quantized IOC limit price for {}: {q_px_f64}",
                req.symbol
            )));
        }
        if actual_slip_bps > d_slip_bps {
            return Err(DeepWickError::Envelope(format!(
                "quantized IOC price {d_q_px} on {} ({}) breaches envelope max_slippage_bps {d_slip_bps} (actual={actual_slip_bps}bp)",
                req.symbol, req.side
            )));
        }
        let d_ref_px = d_q_px.max(d_ref_bbo);
        let d_q_qty = decimal_from_f64(q_qty)
            .ok_or_else(|| DeepWickError::Envelope("invalid quantized qty".to_string()))?;
        let d_max_order = decimal_from_f64(self.envelope.max_order_usd)
            .ok_or_else(|| DeepWickError::Envelope("invalid envelope max_order_usd".to_string()))?;
        let d_notional = d_q_qty * d_ref_px;
        if d_notional > d_max_order {
            return Err(DeepWickError::Envelope(format!(
                "reduce-only IOC notional {:.2} on {} exceeds envelope max_order_usd {:.2}; slice exit before submission",
                d_notional.to_f64().unwrap_or(0.0),
                req.symbol,
                self.envelope.max_order_usd
            )));
        }

        let link: String = req.order_link_id.chars().take(36).collect();
        let body = serde_json::to_string(&json!({
            "category": "linear",
            "symbol": req.symbol,
            "side": req.side,
            "orderType": "Limit",
            "qty": format_quantized(q_qty, req.inst.qty_step),
            "price": format_quantized_decimal(d_q_px, req.inst.tick_size),
            "timeInForce": "IOC",
            "reduceOnly": true,
            "positionIdx": 0,
            "orderLinkId": link,
        }))
        .map_err(|err| DeepWickError::Runtime(format!("serialize IOC order: {err}")))?;
        let res = self
            .signed_request("POST", "/v5/order/create", &body)
            .await?;
        let order_id = res
            .get("result")
            .and_then(|r| r.get("orderId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if order_id.is_empty() {
            return Err(DeepWickError::Envelope(format!(
                "Bybit IOC /v5/order/create returned empty orderId for {}",
                req.symbol
            )));
        }
        match self.fetch_order_status(req.symbol, &order_id).await {
            Ok(snap) => Ok(snap),
            Err(_) => Ok(OrderStatusSnapshot {
                order_id,
                status: "Unknown".to_string(),
                exec_qty: 0.0,
                avg_price: 0.0,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::{sign_envelope, SignEnvelopeRequest};
    use crate::spec::spec_for_profile;
    use axum::{extract::State, http::HeaderMap, routing::get, routing::post, Json, Router};
    use chrono::TimeZone;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    struct SteppingClock {
        now: AtomicI64,
    }

    impl Clock for SteppingClock {
        fn now_ms(&self) -> i64 {
            self.now.fetch_add(25, Ordering::SeqCst)
        }
    }

    struct MockBybitState {
        get_calls: AtomicUsize,
        post_calls: AtomicUsize,
        get_sigs: std::sync::Mutex<Vec<String>>,
        post_sigs: std::sync::Mutex<Vec<String>>,
        fail_code: AtomicI64,
    }

    #[tokio::test]
    async fn retries_10002_with_fresh_signature_and_no_retry_on_other_errors() {
        let state = Arc::new(MockBybitState {
            get_calls: AtomicUsize::new(0),
            post_calls: AtomicUsize::new(0),
            get_sigs: std::sync::Mutex::new(Vec::new()),
            post_sigs: std::sync::Mutex::new(Vec::new()),
            fail_code: AtomicI64::new(10002),
        });

        let app = Router::new()
            .route(
                "/v5/account/wallet-balance",
                get(|State(st): State<Arc<MockBybitState>>, headers: HeaderMap| async move {
                    let sig = headers
                        .get("x-bapi-sign")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    st.get_sigs.lock().unwrap().push(sig);
                    let n = st.get_calls.fetch_add(1, Ordering::SeqCst);
                    if n < 2 {
                        Json(json!({"retCode": st.fail_code.load(Ordering::SeqCst), "retMsg": "timestamp error"}))
                    } else {
                        Json(json!({"retCode": 0, "retMsg": "OK", "result": {"list": [{"totalEquity": "99.41", "totalAvailableBalance": "99.03"}]}}))
                    }
                }),
            )
            .route(
                "/v5/order/cancel",
                post(|State(st): State<Arc<MockBybitState>>, headers: HeaderMap| async move {
                    let sig = headers
                        .get("x-bapi-sign")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    st.post_sigs.lock().unwrap().push(sig);
                    let n = st.post_calls.fetch_add(1, Ordering::SeqCst);
                    let code = st.fail_code.load(Ordering::SeqCst);
                    if code == 10002 && n == 0 {
                        Json(json!({"retCode": 10002, "retMsg": "timestamp error"}))
                    } else if code != 10002 {
                        Json(json!({"retCode": code, "retMsg": "insufficient balance"}))
                    } else {
                        Json(json!({"retCode": 0, "retMsg": "OK", "result": {}}))
                    }
                }),
            )
            .with_state(Arc::clone(&state));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let now = chrono::Utc
            .with_ymd_and_hms(2026, 12, 20, 12, 0, 0)
            .unwrap();
        let env = sign_envelope(&SignEnvelopeRequest {
            account_id: "226708813".to_string(),
            profile: StrategyProfile::DeepWick1803xLev,
            max_nav_usd: 500.0,
            max_order_usd: 165.0,
            max_concurrent: 2,
            daily_new_entry_halt_usd: 10.0,
            max_slippage_bps: 35.0,
            valid_days: 30,
            hmac_secret: "test-hmac-secret".to_string(),
            now_utc: now,
            envelope_id: None,
        })
        .unwrap();

        let cli = BybitV5PrivateClient::new_for_test(BybitPrivateClientConfig {
            envelope: env,
            profile: StrategyProfile::DeepWick1803xLev,
            spec: spec_for_profile(StrategyProfile::DeepWick1803xLev),
            confirm_live_small: true,
            base_url: format!("http://{addr}"),
            recv_window_ms: DEFAULT_RECV_WINDOW_MS,
            timeout: Duration::from_secs(5),
            credentials: BybitPrivateCredentials {
                api_key: "key-1".to_string(),
                api_secret: "secret-1".to_string(),
                envelope_hmac_key: "test-hmac-secret".to_string(),
            },
            clock: Arc::new(SteppingClock {
                now: AtomicI64::new(now.timestamp_millis()),
            }),
        })
        .unwrap();

        let (eq, avail) = cli.fetch_wallet_equity().await.unwrap();
        assert!((eq - 99.41).abs() < 1e-6);
        assert!((avail - 99.03).abs() < 1e-6);
        assert_eq!(state.get_calls.load(Ordering::SeqCst), 3);
        let get_sigs = state.get_sigs.lock().unwrap().clone();
        assert_eq!(get_sigs.len(), 3);
        assert_ne!(get_sigs[0], get_sigs[1]);
        assert_ne!(get_sigs[1], get_sigs[2]);

        assert!(cli.cancel_order("SOLUSDT", "ord-1").await.unwrap());
        assert_eq!(state.post_calls.load(Ordering::SeqCst), 2);

        state.fail_code.store(110007, Ordering::SeqCst);
        let before = state.post_calls.load(Ordering::SeqCst);
        assert!(cli.cancel_order("SOLUSDT", "ord-2").await.is_err());
        assert_eq!(state.post_calls.load(Ordering::SeqCst), before + 1);
    }

    #[test]
    fn rest_url_rejects_disallowed_hosts() {
        assert!(validate_rest_url("https://evil.example.com", false).is_err());
        assert!(validate_rest_url("http://api.bybit.com", false).is_err());
        assert!(validate_rest_url("https://api.bybit.com", false).is_ok());
    }

    #[tokio::test]
    async fn rejects_missing_or_invalid_ret_code_and_truncates_utf8_http_errors_safely() {
        use axum::http::StatusCode;
        use axum::routing::get;
        use axum::{Json, Router};
        use tokio::net::TcpListener;

        let utf8_err_body = "错".repeat(100); // 300 bytes; byte 200 falls mid-character.
        let utf8_pub = utf8_err_body.clone();
        let utf8_priv = utf8_err_body.clone();

        let app = Router::new()
            .route("/v5/position/list", get(|| async move { Json(json!({})) }))
            .route(
                "/v5/order/realtime",
                get(|| async move { Json(json!({"retCode": null, "result": {"list": []}})) }),
            )
            .route(
                "/v5/account/wallet-balance",
                get(move || {
                    let body = utf8_priv.clone();
                    async move { (StatusCode::INTERNAL_SERVER_ERROR, body) }
                }),
            )
            .route("/v5/market/tickers", get(|| async move { Json(json!({})) }))
            .route(
                "/v5/market/kline",
                get(|| async move { Json(json!({"retCode": "not-an-int"})) }),
            )
            .route(
                "/v5/market/instruments-info",
                get(move || {
                    let body = utf8_pub.clone();
                    async move { (StatusCode::INTERNAL_SERVER_ERROR, body) }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let now = chrono::Utc
            .with_ymd_and_hms(2026, 12, 20, 12, 0, 0)
            .unwrap();
        let env = sign_envelope(&SignEnvelopeRequest {
            account_id: "226708813".to_string(),
            profile: StrategyProfile::DeepWick1803xLev,
            max_nav_usd: 500.0,
            max_order_usd: 165.0,
            max_concurrent: 2,
            daily_new_entry_halt_usd: 10.0,
            max_slippage_bps: 35.0,
            valid_days: 30,
            hmac_secret: "test-hmac-secret".to_string(),
            now_utc: now,
            envelope_id: None,
        })
        .unwrap();

        let priv_cli = BybitV5PrivateClient::new_for_test(BybitPrivateClientConfig {
            envelope: env,
            profile: StrategyProfile::DeepWick1803xLev,
            spec: spec_for_profile(StrategyProfile::DeepWick1803xLev),
            confirm_live_small: true,
            base_url: format!("http://{addr}"),
            recv_window_ms: DEFAULT_RECV_WINDOW_MS,
            timeout: Duration::from_secs(5),
            credentials: BybitPrivateCredentials {
                api_key: "key-1".to_string(),
                api_secret: "secret-1".to_string(),
                envelope_hmac_key: "test-hmac-secret".to_string(),
            },
            clock: Arc::new(SteppingClock {
                now: AtomicI64::new(now.timestamp_millis()),
            }),
        })
        .unwrap();

        let pub_cli =
            BybitV5PublicClient::new_for_test(&format!("http://{addr}"), Duration::from_secs(5))
                .unwrap();

        // Missing retCode on /v5/position/list MUST error (never masquerade as empty positions).
        let pos_err = priv_cli.fetch_open_positions().await.unwrap_err();
        assert!(pos_err.to_string().contains("missing retCode"));

        // Null retCode on /v5/order/realtime MUST error.
        let ord_err = priv_cli.fetch_open_orders(None).await.unwrap_err();
        assert!(ord_err.to_string().contains("invalid retCode"));

        // Multibyte UTF-8 HTTP 500 body on private API MUST NOT panic.
        let priv_http_err = priv_cli.fetch_wallet_equity().await.unwrap_err();
        assert!(priv_http_err.to_string().contains("HTTP 500"));

        // Missing & non-integer retCode on public API MUST error.
        let tick_err = pub_cli
            .fetch_tickers(&["BTCUSDT".to_string()])
            .await
            .unwrap_err();
        assert!(tick_err.to_string().contains("missing retCode"));
        let kline_err = pub_cli
            .fetch_closed_1m_klines("BTCUSDT", now.timestamp_millis(), 10)
            .await
            .unwrap_err();
        assert!(kline_err.to_string().contains("invalid retCode"));

        // Multibyte UTF-8 HTTP 500 body on public API MUST NOT panic.
        let pub_http_err = pub_cli
            .fetch_instruments_info(&["BTCUSDT".to_string()])
            .await
            .unwrap_err();
        assert!(pub_http_err.to_string().contains("HTTP 500"));
    }

    #[tokio::test]
    async fn fetch_closed_1m_klines_paginates_backward_and_parses_volume_turnover() {
        use axum::extract::Query;
        use axum::routing::get;
        use axum::{Json, Router};
        use std::collections::HashMap;
        use tokio::net::TcpListener;

        let base_ts = 1_766_000_040_000_i64;
        let total = 1_500_i64;
        let all_rows: Vec<(i64, Value)> = (0..total)
            .map(|i| {
                let ts = base_ts + i * 60_000;
                (
                    ts,
                    json!([
                        ts.to_string(),
                        "100.0",
                        "101.0",
                        "99.0",
                        "100.5",
                        "42.5",
                        "4271.25"
                    ]),
                )
            })
            .collect();

        let rows_arc = Arc::new(all_rows);
        let app = Router::new().route(
            "/v5/market/kline",
            get({
                let rows = rows_arc.clone();
                move |Query(params): Query<HashMap<String, String>>| {
                    let rows = rows.clone();
                    async move {
                        let limit = params
                            .get("limit")
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(200)
                            .min(1000);
                        let end_ms = params.get("end").and_then(|s| s.parse::<i64>().ok());
                        let mut filtered: Vec<Value> = rows
                            .iter()
                            .filter(|(ts, _)| end_ms.is_none_or(|e| *ts <= e))
                            .rev()
                            .take(limit)
                            .map(|(_, v)| v.clone())
                            .collect();
                        // Bybit returns newest-first order
                        filtered.shrink_to_fit();
                        Json(json!({"retCode": 0, "result": {"list": filtered}}))
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let pub_cli =
            BybitV5PublicClient::new_for_test(&format!("http://{addr}"), Duration::from_secs(5))
                .unwrap();
        let now_ms = base_ts + total * 60_000 + 5_000;
        let bars = pub_cli
            .fetch_closed_1m_klines("BTCUSDT", now_ms, 1_460)
            .await
            .unwrap();
        assert_eq!(bars.len(), 1_460);
        assert_eq!(bars.first().unwrap().ts_ms, base_ts + 40 * 60_000);
        assert_eq!(bars.last().unwrap().ts_ms, base_ts + (total - 1) * 60_000);
        assert!((bars[0].volume - 42.5).abs() < 1e-9);
        assert!((bars[0].turnover - 4271.25).abs() < 1e-9);
        for w in bars.windows(2) {
            assert_eq!(w[1].ts_ms - w[0].ts_ms, 60_000);
        }
    }
}
