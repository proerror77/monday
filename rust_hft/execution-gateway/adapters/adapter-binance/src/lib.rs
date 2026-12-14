//! Binance 執行 adapter（實作 `ports::ExecutionClient`）
//! - 支援 Paper 模式（模擬 ACK/Fill）與 Live 模式（REST 下單 + 私有 WS 回報）
//! - 韌性機制：重試、熔斷器、告警通知

mod usdm;
mod ws_order;

pub use usdm::{
    BinanceUsdMExecutionClient, BinanceUsdMExecutionConfig, BinanceUsdmExecutionClient,
    BinanceUsdmExecutionConfig, WS_FAPI_LIVE_URL, WS_FAPI_TESTNET_URL,
};

use async_trait::async_trait;
use execution::{
    ensure_http_client, validate_cex_envelope_order_id, CircuitState, ExecutionAlert,
    ExecutionAlertType, ExecutorStats, VenueResilienceBridge,
};
// Re-export ExecutionMode for backwards compatibility
pub use execution::ExecutionMode;
use futures::{stream, SinkExt, StreamExt};
use hft_core::{AccountCapability, AssetClass, HftResult, OrderId, Price, ProductType, Quantity};
use integration::{
    http::{HttpClient, HttpClientConfig},
    signing::{BinanceCredentials, BinanceEd25519Signer, BinanceSigner},
};
use ports::{
    AccountBalance, BoxStream, ExecutionClient, ExecutionEvent, ExecutionSubmissionAttempt,
    OpenOrder, OrderIntentEnvelope, PrivateOrderEventKind,
};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};
use ws_order::{format_binance_ws_rpc, BinanceWsOrderClient, RawWsParam, StackFmtBuf};

#[derive(Debug, Clone)]
pub struct BinanceExecutionConfig {
    pub credentials: BinanceCredentials,
    pub rest_base_url: String,
    pub ws_base_url: String,
    pub timeout_ms: u64,
    pub mode: ExecutionMode,
    pub account_capability: AccountCapability,
}

pub struct BinanceExecutionClient {
    event_tx: Option<broadcast::Sender<ExecutionEvent>>,
    connected: bool,
    http_client: Option<HttpClient>,
    signer: Option<BinanceSigner>,
    rest_base_url: String,
    ws_base_url: String,
    ws_order_url: String,
    mode: ExecutionMode,
    account_capability: AccountCapability,
    timeout_ms: u64,
    // order_id -> symbol 快取，撤單時需要（Mutex 允許併發 &self 下單/撤單安全更新）
    order_symbol: std::sync::Mutex<HashMap<String, String>>,
    // listenKey 維護
    listen_key: Option<String>,
    private_stream_connected: Arc<AtomicBool>,
    last_heartbeat: Arc<AtomicU64>,
    // 韌性執行器 + 告警橋接
    resilience: VenueResilienceBridge,
    ws_order: Option<BinanceWsOrderClient>,
    ed25519_signer: Option<BinanceEd25519Signer>,
    ws_request_seq: AtomicU64,
    shutdown_tx: Option<watch::Sender<bool>>,
    last_submission_timing: Option<(Option<u64>, Option<u64>, Option<u64>)>,
}

fn uses_exchange_api(mode: ExecutionMode) -> bool {
    matches!(mode, ExecutionMode::Live | ExecutionMode::Testnet)
}

fn binance_ws_order_url(mode: ExecutionMode) -> &'static str {
    match mode {
        ExecutionMode::Testnet => "wss://ws-api.testnet.binance.vision:443/ws-api/v3",
        _ => "wss://ws-api.binance.com:443/ws-api/v3",
    }
}

fn build_binance_ws_order_request_raw(
    hmac_signer: Option<&BinanceSigner>,
    intent: &ports::OrderIntent,
    client_order_id: &str,
) -> String {
    let mut qty_buf = StackFmtBuf::new();
    let qty_str = qty_buf.format_display(intent.quantity.0);
    let mut price_buf = StackFmtBuf::new();
    let price_str = intent.price.map(|p| price_buf.format_display(p.0));

    let side_str = match intent.side {
        hft_core::Side::Buy => "BUY",
        hft_core::Side::Sell => "SELL",
    };
    let type_str = match intent.order_type {
        hft_core::OrderType::Market => "MARKET",
        hft_core::OrderType::Limit => "LIMIT",
    };

    let mut params = [RawWsParam {
        key: "",
        value: "",
        is_number: false,
    }; 10];
    let mut n = 0usize;
    let mut push = |key: &'static str, value: &'static str, is_number: bool| {
        params[n] = RawWsParam {
            key,
            value,
            is_number,
        };
        n += 1;
    };
    push("newOrderRespType", "ACK", false);
    push("recvWindow", "5000", true);
    push("side", side_str, false);
    push("type", type_str, false);
    if matches!(intent.order_type, hft_core::OrderType::Limit) {
        let tif = match intent.time_in_force {
            hft_core::TimeInForce::IOC => "IOC",
            hft_core::TimeInForce::FOK => "FOK",
            _ => "GTC",
        };
        push("timeInForce", tif, false);
    }
    params[n] = RawWsParam {
        key: "symbol",
        value: intent.symbol.as_str(),
        is_number: false,
    };
    n += 1;
    params[n] = RawWsParam {
        key: "quantity",
        value: qty_str,
        is_number: false,
    };
    n += 1;
    params[n] = RawWsParam {
        key: "newClientOrderId",
        value: client_order_id,
        is_number: false,
    };
    n += 1;
    if let Some(p) = price_str {
        params[n] = RawWsParam {
            key: "price",
            value: p,
            is_number: false,
        };
        n += 1;
    }

    format_binance_ws_rpc(
        client_order_id,
        "order.place",
        hmac_signer,
        BinanceSigner::current_timestamp(),
        &params[..n],
    )
}

#[cfg(test)]
fn build_binance_ws_order_request(
    signer: &BinanceSigner,
    intent: &ports::OrderIntent,
    client_order_id: &str,
) -> serde_json::Value {
    let raw = build_binance_ws_order_request_raw(Some(signer), intent, client_order_id);
    serde_json::from_str(&raw).expect("valid Binance Spot WS order.place JSON")
}

fn build_binance_ws_cancel_request_raw(
    hmac_signer: Option<&BinanceSigner>,
    request_id: &str,
    symbol: &str,
    order_id: &str,
) -> String {
    let is_numeric_id = order_id.parse::<u64>().is_ok();
    let params = [
        RawWsParam {
            key: if is_numeric_id {
                "orderId"
            } else {
                "origClientOrderId"
            },
            value: order_id,
            is_number: is_numeric_id,
        },
        RawWsParam {
            key: "recvWindow",
            value: "5000",
            is_number: true,
        },
        RawWsParam {
            key: "symbol",
            value: symbol,
            is_number: false,
        },
    ];
    format_binance_ws_rpc(
        request_id,
        "order.cancel",
        hmac_signer,
        BinanceSigner::current_timestamp(),
        &params,
    )
}

#[derive(serde::Deserialize)]
struct BinanceWsStatusOnly {
    #[serde(default)]
    status: Option<u64>,
}

#[derive(serde::Deserialize)]
struct BinanceWsCancelResultRef<'a> {
    #[serde(default, borrow)]
    symbol: Option<std::borrow::Cow<'a, str>>,
    #[serde(rename = "orderId", default)]
    order_id: Option<u64>,
    #[serde(rename = "origClientOrderId", default, borrow)]
    orig_client_order_id: Option<std::borrow::Cow<'a, str>>,
    #[serde(rename = "clientOrderId", default, borrow)]
    client_order_id: Option<std::borrow::Cow<'a, str>>,
}

#[derive(serde::Deserialize)]
struct BinanceWsCancelEnvelopeRef<'a> {
    #[serde(default)]
    status: Option<u64>,
    #[serde(default, borrow)]
    result: Option<BinanceWsCancelResultRef<'a>>,
}

#[derive(serde::Deserialize)]
struct BinanceWsOrderResultRef<'a> {
    #[serde(rename = "clientOrderId", default, borrow)]
    client_order_id: Option<std::borrow::Cow<'a, str>>,
}

#[derive(serde::Deserialize)]
struct BinanceWsOrderEnvelopeRef<'a> {
    #[serde(default)]
    status: Option<u64>,
    #[serde(default, borrow)]
    result: Option<BinanceWsOrderResultRef<'a>>,
}

fn classify_binance_ws_status_error(operation: &str, status: u64, raw: &str) -> hft_core::HftError {
    match status {
        418 | 429 => hft_core::HftError::RateLimit(raw.to_string()),
        401 | 403 => hft_core::HftError::Authentication(raw.to_string()),
        400..=499 => hft_core::HftError::Exchange(raw.to_string()),
        _ => hft_core::HftError::Network(format!("Binance WS {operation} outcome unknown: {raw}")),
    }
}

fn parse_binance_ws_cancel_response_raw(
    raw: &str,
    expected_symbol: &str,
    requested_order_id: &str,
) -> HftResult<()> {
    let envelope: BinanceWsCancelEnvelopeRef<'_> = match serde_json::from_str(raw) {
        Ok(env) => env,
        Err(error) => {
            if let Ok(hdr) = serde_json::from_str::<BinanceWsStatusOnly>(raw) {
                let status = hdr.status.unwrap_or(0);
                if status != 200 {
                    return Err(classify_binance_ws_status_error("cancel", status, raw));
                }
            }
            return Err(hft_core::HftError::Serialization(error.to_string()));
        }
    };
    let status = envelope.status.unwrap_or(0);
    if status != 200 {
        return Err(classify_binance_ws_status_error("cancel", status, raw));
    }
    let result = envelope.result.ok_or_else(|| {
        hft_core::HftError::Execution("Binance WS cancel response missing result".to_string())
    })?;
    let symbol = result.symbol.as_deref().unwrap_or_default();
    let returned_order_id = result.order_id.unwrap_or(0);
    let returned_client_id = result
        .orig_client_order_id
        .as_deref()
        .or(result.client_order_id.as_deref())
        .unwrap_or_default();
    let id_matches = if let Ok(requested_numeric) = requested_order_id.parse::<u64>() {
        returned_order_id == requested_numeric
    } else {
        returned_client_id == requested_order_id
    };
    if symbol != expected_symbol || !id_matches {
        return Err(hft_core::HftError::Execution(
            "Binance WS cancel response did not match the requested order".to_string(),
        ));
    }
    Ok(())
}

fn parse_binance_ws_order_response_raw(raw: &str, client_order_id: &str) -> HftResult<OrderId> {
    let envelope: BinanceWsOrderEnvelopeRef<'_> = match serde_json::from_str(raw) {
        Ok(env) => env,
        Err(error) => {
            if let Ok(hdr) = serde_json::from_str::<BinanceWsStatusOnly>(raw) {
                let status = hdr.status.unwrap_or(0);
                if status != 200 {
                    return Err(classify_binance_ws_status_error("order", status, raw));
                }
            }
            return Err(hft_core::HftError::Serialization(error.to_string()));
        }
    };
    let status = envelope.status.unwrap_or(0);
    if status != 200 {
        return Err(classify_binance_ws_status_error("order", status, raw));
    }
    let returned_client_id = envelope
        .result
        .as_ref()
        .and_then(|res| res.client_order_id.as_deref())
        .unwrap_or_default();
    if returned_client_id != client_order_id {
        return Err(hft_core::HftError::Execution(format!(
            "Binance WS order returned mismatched client id: {returned_client_id}"
        )));
    }
    Ok(OrderId(client_order_id.to_string()))
}

#[cfg(test)]
fn parse_binance_ws_order_response(
    response: serde_json::Value,
    client_order_id: &str,
) -> HftResult<OrderId> {
    parse_binance_ws_order_response_raw(&response.to_string(), client_order_id)
}

type BinancePrivateSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_binance_private_ws(
    http: &HttpClient,
    signer: &BinanceSigner,
    ws_base_url: &str,
) -> HftResult<(BinancePrivateSocket, String)> {
    let response = http
        .signed_request(
            reqwest::Method::POST,
            "/api/v3/userDataStream",
            Some(signer.generate_headers()),
            None,
        )
        .await
        .map_err(|error| hft_core::HftError::Network(error.to_string()))?;
    if !response.status().is_success() {
        let status = response.status();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response.text().await.unwrap_or_default();
        return Err(classify_binance_http_error(
            status,
            retry_after.as_deref(),
            &body,
        ));
    }
    #[derive(serde::Deserialize)]
    struct ListenKeyResponse {
        #[serde(rename = "listenKey")]
        listen_key: String,
    }
    let listen_key: ListenKeyResponse = HttpClient::parse_json(response)
        .await
        .map_err(|error| hft_core::HftError::Serialization(error.to_string()))?;
    let url = format!(
        "{}/{}",
        ws_base_url.trim_end_matches('/'),
        listen_key.listen_key
    );
    let (ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .map_err(|error| hft_core::HftError::Network(error.to_string()))?;
    integration::ws::set_ws_tcp_nodelay(ws.get_ref(), true)
        .map_err(|error| hft_core::HftError::Network(error.to_string()))?;
    Ok((ws, listen_key.listen_key))
}

const PRIVATE_WS_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Clone)]
struct PrivateStreamHealth {
    connected: Arc<AtomicBool>,
    last_heartbeat: Arc<AtomicU64>,
}

impl PrivateStreamHealth {
    fn mark_connected(&self) {
        self.last_heartbeat
            .store(hft_core::now_micros(), Ordering::Release);
        self.connected.store(true, Ordering::Release);
    }

    fn mark_heartbeat(&self) {
        self.last_heartbeat
            .store(hft_core::now_micros(), Ordering::Release);
    }

    fn mark_disconnected(&self) {
        self.connected.store(false, Ordering::Release);
    }
}

struct BinancePrivateStreamContext {
    http: HttpClient,
    signer: BinanceSigner,
    ws_base_url: String,
    event_tx: broadcast::Sender<ExecutionEvent>,
    health: PrivateStreamHealth,
}

async fn run_binance_private_ws(
    ctx: BinancePrivateStreamContext,
    mut shutdown: watch::Receiver<bool>,
    initial: BinancePrivateSocket,
    initial_listen_key: String,
) {
    let mut ws = initial;
    let mut listen_key = initial_listen_key;
    let mut backoff = std::time::Duration::from_millis(100);
    loop {
        let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(30 * 60));
        keepalive.tick().await;
        let mut ping_interval = tokio::time::interval(PRIVATE_WS_PING_INTERVAL);
        ping_interval.tick().await;
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        ctx.health.mark_disconnected();
                        return;
                    }
                }
                _ = ping_interval.tick() => {
                    if ws
                        .send(tokio_tungstenite::tungstenite::Message::Ping(
                            Vec::new().into(),
                        ))
                        .await
                        .is_err()
                    {
                        warn!("Binance private WS ping failed; reconnecting private stream");
                        break;
                    }
                }
                _ = keepalive.tick() => {
                    let path = format!("/api/v3/userDataStream?listenKey={listen_key}");
                    let result = ctx.http.signed_request(
                        reqwest::Method::PUT,
                        &path,
                        Some(ctx.signer.generate_headers()),
                        None,
                    ).await;
                    if matches!(result, Ok(response) if response.status().is_success()) {
                        ctx.health.mark_heartbeat();
                    } else {
                        warn!("Binance listenKey keepalive failed; reconnecting private stream");
                        break;
                    }
                }
                message = ws.next() => match message {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                        let received_mono_us = hft_core::monotonic_micros();
                        integration::ws::rearm_ws_quickack(ws.get_ref());
                        if publish_binance_execution_report_text(&ctx.event_tx, &text, received_mono_us) {
                            ctx.health.mark_heartbeat();
                        }
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Ping(payload))) => {
                        integration::ws::rearm_ws_quickack(ws.get_ref());
                        if ws.send(tokio_tungstenite::tungstenite::Message::Pong(payload)).await.is_err() {
                            break;
                        }
                        ctx.health.mark_heartbeat();
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Pong(_))) => {
                        integration::ws::rearm_ws_quickack(ws.get_ref());
                        ctx.health.mark_heartbeat();
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None => break,
                    Some(Err(error)) => {
                        warn!(%error, "Binance private WS read failed");
                        break;
                    }
                    _ => {}
                }
            }
        }
        ctx.health.mark_disconnected();
        if *shutdown.borrow() {
            return;
        }
        let _ = ctx.event_tx.send(ExecutionEvent::ConnectionStatus {
            connected: false,
            timestamp: hft_core::now_micros(),
        });
        loop {
            if *shutdown.borrow() {
                return;
            }
            match connect_binance_private_ws(&ctx.http, &ctx.signer, &ctx.ws_base_url).await {
                Ok((connected, new_listen_key)) => {
                    ws = connected;
                    listen_key = new_listen_key;
                    backoff = std::time::Duration::from_millis(100);
                    ctx.health.mark_connected();
                    let _ = ctx.event_tx.send(ExecutionEvent::ConnectionStatus {
                        connected: true,
                        timestamp: hft_core::now_micros(),
                    });
                    break;
                }
                Err(error) => {
                    warn!(%error, "Binance private WS reconnect failed");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(std::time::Duration::from_secs(5));
                }
            }
        }
    }
}

fn classify_binance_http_error(
    status: reqwest::StatusCode,
    retry_after: Option<&str>,
    body: &str,
) -> hft_core::HftError {
    let retry = retry_after
        .filter(|value| !value.is_empty())
        .map(|value| format!("; retry-after={value}s"))
        .unwrap_or_default();
    let detail = format!("Binance HTTP {status}{retry}: {body}");
    match status.as_u16() {
        418 | 429 => hft_core::HftError::RateLimit(detail),
        401 | 403 => hft_core::HftError::Authentication(detail),
        400..=499 => hft_core::HftError::Exchange(detail),
        _ => hft_core::HftError::Network(detail),
    }
}

#[derive(serde::Deserialize)]
struct FastBinanceSpotExecReport<'a> {
    #[serde(default, borrow)]
    e: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    c: Option<std::borrow::Cow<'a, str>>,
    #[serde(default)]
    i: Option<i64>,
    #[serde(rename = "E", default)]
    event_time: Option<u64>,
    #[serde(rename = "X", default, borrow)]
    status: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    x: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    r: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    l: Option<std::borrow::Cow<'a, str>>,
    #[serde(rename = "L", default, borrow)]
    last_price: Option<std::borrow::Cow<'a, str>>,
    #[serde(default)]
    t: Option<i64>,
    #[serde(rename = "I", default)]
    execution_id: Option<i64>,
}

/// Zero-DOM single-pass Binance Spot private user-data stream parser.
///
/// Returns `true` when `text` is valid JSON, falling back to the DOM path only on unexpected
/// field shapes so heartbeat tracking and report handling stay 100% equivalent.
fn publish_binance_execution_report_text(
    tx: &broadcast::Sender<ExecutionEvent>,
    text: &str,
    received_mono_us: u64,
) -> bool {
    let report: FastBinanceSpotExecReport<'_> = match serde_json::from_str(text) {
        Ok(report) => report,
        Err(_) => {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                publish_binance_execution_report(tx, &value, received_mono_us);
                return true;
            }
            return false;
        }
    };
    if report.e.as_deref() != Some("executionReport") {
        return true;
    }
    let order_id = report
        .c
        .as_deref()
        .filter(|client_order_id| !client_order_id.is_empty())
        .map(|client_order_id| OrderId(client_order_id.to_string()))
        .or_else(|| {
            report
                .i
                .filter(|order_id| *order_id > 0)
                .map(|order_id| OrderId(order_id.to_string()))
        });
    let Some(order_id) = order_id else {
        return true;
    };
    let timestamp = report
        .event_time
        .unwrap_or_else(|| hft_core::now_micros() / 1000)
        .saturating_mul(1000);
    let status = report.status.as_deref().unwrap_or("");
    let execution_type = report.x.as_deref().unwrap_or("");
    let publish_timing = |kind| {
        let _ = tx.send(ExecutionEvent::PrivateOrderTiming {
            order_id: order_id.clone(),
            kind,
            received_mono_us,
        });
    };

    match (execution_type, status) {
        ("NEW", "NEW") => {
            publish_timing(PrivateOrderEventKind::Ack);
            let _ = tx.send(ExecutionEvent::OrderAck {
                order_id: order_id.clone(),
                timestamp,
            });
        }
        ("CANCELED", "CANCELED")
        | ("EXPIRED", "EXPIRED")
        | ("TRADE_PREVENTION", "EXPIRED_IN_MATCH") => {
            publish_timing(PrivateOrderEventKind::Report);
            let _ = tx.send(ExecutionEvent::OrderCanceled {
                order_id: order_id.clone(),
                timestamp,
            });
        }
        ("REJECTED", "REJECTED") => {
            let reason = report
                .r
                .as_deref()
                .filter(|reason| !reason.is_empty() && *reason != "NONE")
                .unwrap_or("Exchange rejected")
                .to_string();
            publish_timing(PrivateOrderEventKind::Report);
            let _ = tx.send(ExecutionEvent::OrderReject {
                order_id: order_id.clone(),
                reason,
                timestamp,
            });
        }
        ("TRADE", "PARTIALLY_FILLED" | "FILLED") => {
            let quantity = report
                .l
                .as_deref()
                .and_then(|value| Quantity::from_str(value).ok())
                .filter(|quantity| *quantity > Quantity::zero());
            let price = report
                .last_price
                .as_deref()
                .and_then(|value| Price::from_str(value).ok())
                .filter(|price| *price > Price::zero());
            let execution_id = report
                .t
                .filter(|trade_id| *trade_id >= 0)
                .map(|trade_id| trade_id.to_string())
                .or_else(|| report.execution_id.map(|id| id.to_string()));
            if let (Some(quantity), Some(price), Some(execution_id)) =
                (quantity, price, execution_id)
            {
                publish_timing(PrivateOrderEventKind::Report);
                let _ = tx.send(ExecutionEvent::Fill {
                    fill_id: format!("BNFILL-{}-{execution_id}", order_id.0),
                    order_id,
                    price,
                    quantity,
                    timestamp,
                });
            }
        }
        _ => {}
    }
    true
}

fn publish_binance_execution_report(
    tx: &broadcast::Sender<ExecutionEvent>,
    value: &serde_json::Value,
    received_mono_us: u64,
) {
    if value.get("e").and_then(|entry| entry.as_str()) != Some("executionReport") {
        return;
    }
    let order_id = value
        .get("c")
        .and_then(|entry| entry.as_str())
        .filter(|client_order_id| !client_order_id.is_empty())
        .map(|client_order_id| OrderId(client_order_id.to_string()))
        .or_else(|| {
            value
                .get("i")
                .and_then(|entry| entry.as_i64())
                .filter(|order_id| *order_id > 0)
                .map(|order_id| OrderId(order_id.to_string()))
        });
    let Some(order_id) = order_id else {
        return;
    };
    let timestamp = value
        .get("E")
        .and_then(|entry| entry.as_u64())
        .unwrap_or_else(|| hft_core::now_micros() / 1000)
        .saturating_mul(1000);
    let status = value
        .get("X")
        .and_then(|entry| entry.as_str())
        .unwrap_or("");
    let execution_type = value
        .get("x")
        .and_then(|entry| entry.as_str())
        .unwrap_or("");
    let publish_timing = |kind| {
        let _ = tx.send(ExecutionEvent::PrivateOrderTiming {
            order_id: order_id.clone(),
            kind,
            received_mono_us,
        });
    };

    match (execution_type, status) {
        ("NEW", "NEW") => {
            publish_timing(PrivateOrderEventKind::Ack);
            let _ = tx.send(ExecutionEvent::OrderAck {
                order_id: order_id.clone(),
                timestamp,
            });
        }
        ("CANCELED", "CANCELED")
        | ("EXPIRED", "EXPIRED")
        | ("TRADE_PREVENTION", "EXPIRED_IN_MATCH") => {
            publish_timing(PrivateOrderEventKind::Report);
            let _ = tx.send(ExecutionEvent::OrderCanceled {
                order_id: order_id.clone(),
                timestamp,
            });
        }
        ("REJECTED", "REJECTED") => {
            let reason = value
                .get("r")
                .and_then(|entry| entry.as_str())
                .filter(|reason| !reason.is_empty() && *reason != "NONE")
                .unwrap_or("Exchange rejected")
                .to_string();
            publish_timing(PrivateOrderEventKind::Report);
            let _ = tx.send(ExecutionEvent::OrderReject {
                order_id: order_id.clone(),
                reason,
                timestamp,
            });
        }
        ("TRADE", "PARTIALLY_FILLED" | "FILLED") => {
            let quantity = value
                .get("l")
                .and_then(|entry| entry.as_str())
                .and_then(|value| Quantity::from_str(value).ok())
                .filter(|quantity| *quantity > Quantity::zero());
            let price = value
                .get("L")
                .and_then(|entry| entry.as_str())
                .and_then(|value| Price::from_str(value).ok())
                .filter(|price| *price > Price::zero());
            let execution_id = value
                .get("t")
                .and_then(|entry| entry.as_i64())
                .filter(|trade_id| *trade_id >= 0)
                .map(|trade_id| trade_id.to_string())
                .or_else(|| {
                    value
                        .get("I")
                        .and_then(|entry| entry.as_i64())
                        .map(|execution_id| execution_id.to_string())
                });
            if let (Some(quantity), Some(price), Some(execution_id)) =
                (quantity, price, execution_id)
            {
                publish_timing(PrivateOrderEventKind::Report);
                let _ = tx.send(ExecutionEvent::Fill {
                    fill_id: format!("BNFILL-{}-{execution_id}", order_id.0),
                    order_id,
                    price,
                    quantity,
                    timestamp,
                });
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
#[allow(dead_code)]
struct BinanceOrder {
    symbol: String,
    #[serde(rename = "orderId")]
    order_id: u64,
    #[serde(rename = "clientOrderId")]
    client_order_id: String,
    price: String,
    #[serde(rename = "origQty")]
    orig_qty: String,
    #[serde(rename = "executedQty")]
    executed_qty: String,
    status: String,
    time: u64,
    #[serde(rename = "updateTime")]
    update_time: u64,
    side: String,
    r#type: String,
}

#[derive(serde::Deserialize)]
struct BinanceBalance {
    asset: String,
    free: String,
    locked: String,
}

#[derive(serde::Deserialize)]
struct BinanceAccountResponse {
    balances: Vec<BinanceBalance>,
}

#[derive(serde::Deserialize)]
#[allow(non_snake_case)]
struct BinanceSymbolInfo {
    symbol: String,
    status: String,
    baseAsset: String,
    quoteAsset: String,
}

#[derive(serde::Deserialize)]
struct BinanceExchangeInfo {
    symbols: Vec<BinanceSymbolInfo>,
}

#[derive(serde::Deserialize)]
struct BinanceTickerPrice {
    symbol: String,
    price: String,
}

fn binance_usd_rate(
    asset: &str,
    graph: &HashMap<String, Vec<(String, Decimal)>>,
) -> Option<Decimal> {
    const USD_ASSETS: &[&str] = &["USD", "USDT", "USDC", "FDUSD", "BUSD", "TUSD", "DAI"];
    if USD_ASSETS.contains(&asset) {
        return Some(Decimal::ONE);
    }
    let mut queue = VecDeque::from([(asset.to_string(), Decimal::ONE)]);
    let mut visited = HashSet::from([asset.to_string()]);
    while let Some((current, rate)) = queue.pop_front() {
        for (next, edge_rate) in graph.get(&current).into_iter().flatten() {
            let next_rate = rate * *edge_rate;
            if USD_ASSETS.contains(&next.as_str()) {
                return Some(next_rate);
            }
            if visited.insert(next.clone()) {
                queue.push_back((next.clone(), next_rate));
            }
        }
    }
    None
}

fn value_binance_balances(
    account: BinanceAccountResponse,
    exchange: BinanceExchangeInfo,
    tickers: Vec<BinanceTickerPrice>,
) -> HftResult<Vec<AccountBalance>> {
    let ticker_prices = tickers
        .into_iter()
        .filter_map(|ticker| {
            ticker
                .price
                .parse::<Decimal>()
                .ok()
                .filter(|price| *price > Decimal::ZERO)
                .map(|price| (ticker.symbol, price))
        })
        .collect::<HashMap<_, _>>();
    let mut graph: HashMap<String, Vec<(String, Decimal)>> = HashMap::new();
    for symbol in exchange
        .symbols
        .into_iter()
        .filter(|symbol| symbol.status == "TRADING")
    {
        let Some(price) = ticker_prices.get(&symbol.symbol).copied() else {
            continue;
        };
        graph
            .entry(symbol.baseAsset.clone())
            .or_default()
            .push((symbol.quoteAsset.clone(), price));
        graph
            .entry(symbol.quoteAsset)
            .or_default()
            .push((symbol.baseAsset, Decimal::ONE / price));
    }

    account
        .balances
        .into_iter()
        .map(|balance| {
            let available = balance.free.parse::<Decimal>().map_err(|error| {
                hft_core::HftError::Parse(format!(
                    "Binance {} free balance: {error}",
                    balance.asset
                ))
            })?;
            let frozen = balance.locked.parse::<Decimal>().map_err(|error| {
                hft_core::HftError::Parse(format!(
                    "Binance {} locked balance: {error}",
                    balance.asset
                ))
            })?;
            let total = available + frozen;
            Ok(AccountBalance {
                usd_value: binance_usd_rate(&balance.asset, &graph).map(|rate| total * rate),
                asset: balance.asset,
                available,
                frozen,
                total,
            })
        })
        .collect()
}

fn parse_binance_open_order(order: BinanceOrder) -> HftResult<OpenOrder> {
    if order.order_id == 0 || order.symbol.is_empty() || order.client_order_id.is_empty() {
        return Err(hft_core::HftError::Parse(
            "Binance open order is missing an identifier or symbol".to_string(),
        ));
    }

    let side = match order.side.as_str() {
        "BUY" => hft_core::Side::Buy,
        "SELL" => hft_core::Side::Sell,
        value => {
            return Err(hft_core::HftError::Parse(format!(
                "Binance open order {} has unknown side {value}",
                order.order_id
            )))
        }
    };
    let order_type = match order.r#type.as_str() {
        "MARKET" => hft_core::OrderType::Market,
        "LIMIT" => hft_core::OrderType::Limit,
        value => {
            return Err(hft_core::HftError::Parse(format!(
                "Binance open order {} has unsupported order type {value}",
                order.order_id
            )))
        }
    };
    let original = order.orig_qty.parse::<Decimal>().map_err(|error| {
        hft_core::HftError::Parse(format!(
            "Binance open order {} has invalid origQty: {error}",
            order.order_id
        ))
    })?;
    let filled = order.executed_qty.parse::<Decimal>().map_err(|error| {
        hft_core::HftError::Parse(format!(
            "Binance open order {} has invalid executedQty: {error}",
            order.order_id
        ))
    })?;
    if original <= Decimal::ZERO || filled < Decimal::ZERO || filled > original {
        return Err(hft_core::HftError::Parse(format!(
            "Binance open order {} has inconsistent quantities",
            order.order_id
        )));
    }

    let price = match order_type {
        hft_core::OrderType::Market => None,
        hft_core::OrderType::Limit => Some(Price::from_str(&order.price).map_err(|error| {
            hft_core::HftError::Parse(format!(
                "Binance open order {} has invalid price: {error}",
                order.order_id
            ))
        })?),
    };
    let status = match order.status.as_str() {
        "NEW" => ports::OrderStatus::New,
        "PARTIALLY_FILLED" => ports::OrderStatus::PartiallyFilled,
        "FILLED" => ports::OrderStatus::Filled,
        "CANCELED" => ports::OrderStatus::Canceled,
        "REJECTED" => ports::OrderStatus::Rejected,
        "EXPIRED" => ports::OrderStatus::Expired,
        value => {
            return Err(hft_core::HftError::Parse(format!(
                "Binance open order {} has unknown status {value}",
                order.order_id
            )))
        }
    };
    let created_at = order.time.checked_mul(1_000).ok_or_else(|| {
        hft_core::HftError::Parse(format!(
            "Binance open order {} creation timestamp overflow",
            order.order_id
        ))
    })?;
    let updated_at = order.update_time.checked_mul(1_000).ok_or_else(|| {
        hft_core::HftError::Parse(format!(
            "Binance open order {} update timestamp overflow",
            order.order_id
        ))
    })?;
    if created_at == 0 || updated_at < created_at {
        return Err(hft_core::HftError::Parse(format!(
            "Binance open order {} has invalid timestamps",
            order.order_id
        )));
    }

    Ok(OpenOrder {
        order_id: hft_core::OrderId(order.order_id.to_string()),
        client_order_id: Some(order.client_order_id),
        symbol: hft_core::Symbol::from(order.symbol),
        side,
        order_type,
        original_quantity: Quantity(original),
        remaining_quantity: Quantity(original - filled),
        filled_quantity: Quantity(filled),
        price,
        status,
        created_at,
        updated_at,
    })
}

impl BinanceExecutionClient {
    pub fn new(cfg: BinanceExecutionConfig) -> Self {
        let signer =
            if !cfg.credentials.api_key.is_empty() && !cfg.credentials.secret_key.is_empty() {
                Some(BinanceSigner::new(cfg.credentials.clone()))
            } else {
                None
            };

        let ws_order_url = binance_ws_order_url(cfg.mode).to_string();
        Self {
            event_tx: None,
            connected: false,
            http_client: None,
            signer,
            rest_base_url: cfg.rest_base_url,
            ws_base_url: cfg.ws_base_url,
            ws_order_url,
            mode: cfg.mode,
            account_capability: cfg.account_capability,
            timeout_ms: cfg.timeout_ms,
            order_symbol: std::sync::Mutex::new(HashMap::new()),
            listen_key: None,
            private_stream_connected: Arc::new(AtomicBool::new(false)),
            last_heartbeat: Arc::new(AtomicU64::new(0)),
            resilience: VenueResilienceBridge::new("binance"),
            ws_order: None,
            ed25519_signer: None,
            ws_request_seq: AtomicU64::new(1),
            shutdown_tx: None,
            last_submission_timing: None,
        }
    }

    /// Overrides the Binance Spot WebSocket API (`ws-api/v3`) order entry URL.
    pub fn with_ws_order_url(mut self, url: impl Into<String>) -> Self {
        self.ws_order_url = url.into();
        self
    }

    /// Configures Ed25519 `session.logon` connection-level authentication on the Spot WS order
    /// channel so subsequent `order.place` and `order.cancel` requests skip per-order signing,
    /// and switches REST reconciliation signing (`account`, `openOrders`, etc.) to the same
    /// Ed25519 key instead of HMAC-SHA256.
    pub fn with_ed25519_session_auth(mut self, signer: BinanceEd25519Signer) -> Self {
        self.signer = Some(BinanceSigner::from_ed25519(&signer));
        self.ed25519_signer = Some(signer);
        self
    }

    /// 設置告警回調
    pub fn with_alert_callback<F>(mut self, callback: F) -> Self
    where
        F: Fn(ExecutionAlert) + Send + Sync + 'static,
    {
        self.resilience.set_alert_callback(callback);
        self
    }

    /// 獲取韌性執行器統計信息
    pub fn resilience_stats(&self) -> Option<ExecutorStats> {
        self.resilience.stats()
    }

    /// 獲取熔斷器狀態
    pub async fn circuit_state(&self) -> Option<CircuitState> {
        self.resilience.circuit_state().await
    }

    /// 強制重置熔斷器
    pub async fn reset_circuit_breaker(&self) {
        self.resilience.reset_circuit_breaker().await;
    }

    fn ensure_http(&mut self) -> hft_core::HftResult<()> {
        ensure_http_client(
            &mut self.http_client,
            &self.rest_base_url,
            5000,
            "hft-binance-exec/1.0",
        )
    }

    /// 獲取 HTTP 客戶端引用
    #[inline]
    fn get_http(&self) -> HftResult<&HttpClient> {
        self.http_client
            .as_ref()
            .ok_or_else(|| hft_core::HftError::Execution("HTTP client not initialized".to_string()))
    }

    /// 獲取 Signer 引用
    #[inline]
    fn get_signer(&self) -> HftResult<&BinanceSigner> {
        self.signer.as_ref().ok_or_else(|| {
            hft_core::HftError::Execution(
                "Signer not initialized - missing credentials".to_string(),
            )
        })
    }

    /// 執行帶韌性保護的操作
    async fn execute_with_resilience<T, F, Fut>(&self, operation: F) -> HftResult<T>
    where
        F: FnMut() -> Fut + Clone,
        Fut: std::future::Future<Output = HftResult<T>>,
    {
        self.resilience.execute(operation).await
    }

    fn validate_product_gate(&self, intent: &ports::OrderIntent) -> HftResult<()> {
        match intent.product_type {
            ProductType::Spot => {
                if self.account_capability.can_trade_crypto_spot {
                    Ok(())
                } else {
                    Err(hft_core::HftError::Execution(
                        "Binance account is not enabled for crypto spot trading".to_string(),
                    ))
                }
            }
            ProductType::TokenizedSecuritySpot => {
                let ctx = &intent.compliance_context;
                if intent.asset_class != AssetClass::TokenizedSecurity {
                    return Err(hft_core::HftError::Execution(
                        "Binance tokenized security order must set asset_class=TokenizedSecurity"
                            .to_string(),
                    ));
                }
                if !ctx.allow_tokenized_securities || !ctx.eligibility_confirmed {
                    return Err(hft_core::HftError::Execution(
                        "Binance tokenized securities require explicit account eligibility and allow_tokenized_securities=true".to_string(),
                    ));
                }
                if !self.account_capability.can_trade_tokenized_securities {
                    return Err(hft_core::HftError::Execution(
                        "Binance account is not enabled for tokenized securities".to_string(),
                    ));
                }
                Ok(())
            }
            ProductType::Futures | ProductType::Perp => Err(hft_core::HftError::Execution(
                "Binance futures/perp orders must use a dedicated derivatives adapter, not /api/v3/order"
                    .to_string(),
            )),
            ProductType::BrokerageEquity => Err(hft_core::HftError::Execution(
                "Binance brokerage equities must use a dedicated equities adapter, not /api/v3/order"
                    .to_string(),
            )),
            ProductType::PredictionMarket => Err(hft_core::HftError::Execution(
                "Binance prediction-market orders must use the dedicated W3W Prediction adapter"
                    .to_string(),
            )),
        }
    }

    fn remember_order_symbol(&self, order_id: String, symbol: String) {
        self.order_symbol
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(order_id, symbol);
    }

    fn lookup_order_symbol(&self, order_id: &str) -> Option<String> {
        self.order_symbol
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(order_id)
            .cloned()
    }

    fn remove_order_symbol(&self, order_id: &str) {
        self.order_symbol
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(order_id);
    }

    async fn place_order_envelope_traced_shared(
        &self,
        envelope: &OrderIntentEnvelope,
    ) -> ExecutionSubmissionAttempt {
        let intent = &envelope.intent;
        let caps = self.execution_capabilities();
        if !caps.supports_tif(intent.time_in_force) {
            return ExecutionSubmissionAttempt::without_transport_timing(Err(
                hft_core::HftError::InvalidOrder(format!(
                    "Binance does not support time_in_force {:?}",
                    intent.time_in_force
                )),
            ));
        }
        if let Err(err) = self.validate_product_gate(intent) {
            return ExecutionSubmissionAttempt::without_transport_timing(Err(err));
        }
        let client_order_id = match validate_cex_envelope_order_id(
            envelope,
            b"-_.:/",
            "Binance client order id must be 1-36 ASCII characters [A-Za-z0-9-_.:/]",
        ) {
            Ok(id) => id,
            Err(err) => return ExecutionSubmissionAttempt::without_transport_timing(Err(err)),
        };

        // Live/Testnet 模式都必須有 signer，不能靜默退回 Paper。
        if uses_exchange_api(self.mode) && self.signer.is_none() {
            return ExecutionSubmissionAttempt::without_transport_timing(Err(
                hft_core::HftError::Authentication(
                    "Binance live/testnet order requires API credentials".to_string(),
                ),
            ));
        }

        if uses_exchange_api(self.mode) {
            self.remember_order_symbol(client_order_id.clone(), intent.symbol.as_str().to_string());
            let Some(ws_order) = self.ws_order.clone() else {
                return ExecutionSubmissionAttempt::without_transport_timing(Err(
                    hft_core::HftError::Network(
                        "Binance WS order channel is not connected".to_string(),
                    ),
                ));
            };
            let hmac_signer = match (!ws_order.is_session_authenticated())
                .then(|| self.get_signer())
                .transpose()
            {
                Ok(signer) => signer,
                Err(err) => return ExecutionSubmissionAttempt::without_transport_timing(Err(err)),
            };
            let payload = build_binance_ws_order_request_raw(hmac_signer, intent, &client_order_id);
            let receipt = match ws_order
                .submit_raw_text(client_order_id.clone(), payload)
                .await
            {
                Ok(receipt) => receipt,
                Err(err) => return ExecutionSubmissionAttempt::without_transport_timing(Err(err)),
            };
            let response = match receipt.outcome {
                Ok(response) => response,
                Err(error) => {
                    return ExecutionSubmissionAttempt {
                        outcome: Err(error),
                        userspace_write_started_mono_us: receipt.write_started_mono_us,
                        userspace_write_returned_mono_us: receipt.write_returned_mono_us,
                        response_received_mono_us: None,
                    };
                }
            };
            let outcome = parse_binance_ws_order_response_raw(&response, &client_order_id);
            // Preserve the decoded-message boundary, but expose it only after semantic validation.
            let response_received_mono_us = (receipt.decoded_response_mono_us.is_some()
                && matches!(
                    &outcome,
                    Ok(_)
                        | Err(hft_core::HftError::RateLimit(_))
                        | Err(hft_core::HftError::Authentication(_))
                        | Err(hft_core::HftError::Exchange(_))
                ))
            .then_some(receipt.decoded_response_mono_us)
            .flatten();
            return ExecutionSubmissionAttempt {
                outcome,
                userspace_write_started_mono_us: receipt.write_started_mono_us,
                userspace_write_returned_mono_us: receipt.write_returned_mono_us,
                response_received_mono_us,
            };
        }

        // Paper: 立即回傳訂單ID並廣播 ACK/Fill
        let order_id = OrderId(client_order_id);
        info!(
            "Binance 模擬下單: {} {} {} @ {:?}",
            intent.symbol.as_str(),
            match intent.side {
                hft_core::Side::Buy => "buy",
                hft_core::Side::Sell => "sell",
            },
            intent.quantity.0,
            intent.price.map(|p| p.0)
        );

        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(ExecutionEvent::OrderAck {
                order_id: order_id.clone(),
                timestamp: hft_core::now_micros(),
            });
            let tx2 = tx.clone();
            let q = intent.quantity;
            let maybe_p = intent.price;
            let oid = order_id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                if let Some(p) = maybe_p {
                    let _ = tx2.send(ExecutionEvent::Fill {
                        order_id: oid,
                        price: p,
                        quantity: q,
                        timestamp: hft_core::now_micros(),
                        fill_id: format!("BN_FILL_{}", hft_core::now_micros()),
                    });
                } else {
                    tracing::warn!("Binance Paper 模式跳過 Fill：缺少價格 (請讓引擎補全頂檔價格)");
                }
            });
        }

        ExecutionSubmissionAttempt::without_transport_timing(Ok(order_id))
    }

    async fn cancel_order_ws_shared(&self, order_id: &OrderId, symbol: &str) -> HftResult<()> {
        let ws_order = self.ws_order.clone().ok_or_else(|| {
            hft_core::HftError::Network("Binance WS order channel is not connected".to_string())
        })?;
        let seq = self.ws_request_seq.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("bn-cancel-{seq}");
        let hmac_signer = (!ws_order.is_session_authenticated())
            .then(|| self.get_signer())
            .transpose()?;
        let payload =
            build_binance_ws_cancel_request_raw(hmac_signer, &request_id, symbol, &order_id.0);
        let receipt = ws_order.submit_raw_text(request_id, payload).await?;
        let response = receipt.outcome?;
        parse_binance_ws_cancel_response_raw(&response, symbol, &order_id.0)?;
        self.remove_order_symbol(&order_id.0);
        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(ExecutionEvent::OrderCanceled {
                order_id: order_id.clone(),
                timestamp: hft_core::now_micros(),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl ExecutionClient for BinanceExecutionClient {
    fn execution_capabilities(&self) -> ports::VenueExecutionCapabilities {
        ports::VenueExecutionCapabilities::for_venue(hft_core::VenueId::BINANCE)
    }

    async fn place_order(&mut self, intent: ports::OrderIntent) -> HftResult<OrderId> {
        self.place_order_envelope(&OrderIntentEnvelope::new(intent, Default::default()))
            .await
    }

    async fn place_order_envelope(&mut self, envelope: &OrderIntentEnvelope) -> HftResult<OrderId> {
        self.last_submission_timing = None;
        let attempt = self.place_order_envelope_traced_shared(envelope).await;
        if attempt.userspace_write_started_mono_us.is_some()
            || attempt.userspace_write_returned_mono_us.is_some()
            || attempt.response_received_mono_us.is_some()
        {
            self.last_submission_timing = Some((
                attempt.userspace_write_started_mono_us,
                attempt.userspace_write_returned_mono_us,
                attempt.response_received_mono_us,
            ));
        }
        attempt.outcome
    }

    async fn place_order_envelope_traced(
        &mut self,
        envelope: &OrderIntentEnvelope,
    ) -> ExecutionSubmissionAttempt {
        self.last_submission_timing = None;
        self.place_order_envelope_traced_shared(envelope).await
    }

    fn supports_concurrent_dispatch(&self) -> bool {
        uses_exchange_api(self.mode) && self.ws_order.is_some()
    }

    async fn place_order_envelope_traced_concurrent(
        &self,
        envelope: &OrderIntentEnvelope,
    ) -> ExecutionSubmissionAttempt {
        self.place_order_envelope_traced_shared(envelope).await
    }

    async fn cancel_order_concurrent(&self, order_id: &OrderId) -> HftResult<()> {
        if !uses_exchange_api(self.mode) {
            return Err(hft_core::HftError::Config(
                "Binance concurrent cancel requires live/testnet WS transport".to_string(),
            ));
        }
        if self.signer.is_none() {
            return Err(hft_core::HftError::Authentication(
                "Binance live/testnet cancel requires API credentials".to_string(),
            ));
        }
        let symbol = self.lookup_order_symbol(&order_id.0).ok_or_else(|| {
            hft_core::HftError::OrderNotFound(format!(
                "Binance cancel requires known symbol metadata for order {}",
                order_id.0
            ))
        })?;
        self.cancel_order_ws_shared(order_id, &symbol).await
    }

    async fn cancel_order(&mut self, order_id: &OrderId) -> HftResult<()> {
        if uses_exchange_api(self.mode) {
            if self.signer.is_none() {
                return Err(hft_core::HftError::Authentication(
                    "Binance live/testnet cancel requires API credentials".to_string(),
                ));
            }
            let symbol = self.lookup_order_symbol(&order_id.0).ok_or_else(|| {
                hft_core::HftError::OrderNotFound(format!(
                    "Binance cancel requires known symbol metadata for order {}",
                    order_id.0
                ))
            })?;
            if self.ws_order.is_some() {
                return self.cancel_order_ws_shared(order_id, &symbol).await;
            }
            if self.http_client.is_none() {
                self.ensure_http()?;
            }
            let signer = self
                .signer
                .as_ref()
                .ok_or_else(|| hft_core::HftError::Authentication("缺少API憑證".to_string()))?;
            let http_client = self.get_http()?.clone();
            let order_id_str = order_id.0.clone();
            let signer_clone = signer.clone();

            let result = self
                .execute_with_resilience(|| {
                    let http = http_client.clone();
                    let sym = symbol.clone();
                    let oid = order_id_str.clone();
                    let sig = signer_clone.clone();
                    async move {
                        let mut params: HashMap<String, String> = HashMap::new();
                        params.insert("symbol".to_string(), sym.clone());
                        if oid.parse::<u64>().is_ok() {
                            params.insert("orderId".to_string(), oid.clone());
                        } else {
                            params.insert("origClientOrderId".to_string(), oid.clone());
                        }
                        params.insert("recvWindow".to_string(), "5000".to_string());
                        let signed_query = sig.sign_request(&mut params);
                        let path = format!("/api/v3/order?{}", signed_query);
                        let headers = sig.generate_headers();
                        let response = http
                            .signed_request(reqwest::Method::DELETE, &path, Some(headers), None)
                            .await
                            .map_err(|e| hft_core::HftError::Network(e.to_string()))?;
                        if !response.status().is_success() {
                            let status = response.status();
                            let retry_after = response
                                .headers()
                                .get(reqwest::header::RETRY_AFTER)
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_owned);
                            let body = response.text().await.unwrap_or_default();
                            return Err(classify_binance_http_error(
                                status,
                                retry_after.as_deref(),
                                &body,
                            ));
                        }
                        #[derive(serde::Deserialize)]
                        struct CancelResponse {
                            symbol: String,
                            #[serde(rename = "orderId")]
                            order_id: u64,
                            #[serde(rename = "clientOrderId")]
                            client_order_id: String,
                        }
                        let response: CancelResponse =
                            HttpClient::parse_json(response).await.map_err(|error| {
                                hft_core::HftError::Execution(format!(
                                    "Binance cancel response could not be decoded: {error}"
                                ))
                            })?;
                        let identifier_matches = if oid.parse::<u64>().is_ok() {
                            response.order_id.to_string() == oid
                        } else {
                            response.client_order_id == oid
                        };
                        if response.symbol != sym || !identifier_matches {
                            return Err(hft_core::HftError::Execution(
                                "Binance cancel response did not match the requested order"
                                    .to_string(),
                            ));
                        }
                        Ok(())
                    }
                })
                .await;

            // 如果熔斷器開啟，發送告警
            if let Err(ref e) = result {
                self.resilience
                    .alert_if_circuit_open(
                        ExecutionAlertType::CircuitOpen,
                        "cancel_order",
                        format!("撤單失敗且熔斷器已開啟 (order_id={}): {}", order_id.0, e),
                        e,
                    )
                    .await;
            }

            if result.is_ok() {
                self.remove_order_symbol(&order_id.0);
                if let Some(ref tx) = self.event_tx {
                    let _ = tx.send(ExecutionEvent::OrderCanceled {
                        order_id: order_id.clone(),
                        timestamp: hft_core::now_micros(),
                    });
                }
            }
            return result;
        }
        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(ExecutionEvent::OrderCanceled {
                order_id: order_id.clone(),
                timestamp: hft_core::now_micros(),
            });
        }
        Ok(())
    }

    async fn modify_order(
        &mut self,
        order_id: &OrderId,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
    ) -> HftResult<OrderId> {
        if uses_exchange_api(self.mode) {
            if new_quantity.is_none() && new_price.is_none() {
                return Ok(order_id.clone());
            }
            return Err(hft_core::HftError::Config(format!(
                "Binance live modify is disabled for order {}; use an explicit cancel-then-new intent",
                order_id.0
            )));
        }
        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(ExecutionEvent::OrderModified {
                order_id: order_id.clone(),
                new_quantity,
                new_price,
                timestamp: hft_core::now_micros(),
            });
        }
        Ok(order_id.clone())
    }

    async fn execution_stream(&self) -> HftResult<BoxStream<ExecutionEvent>> {
        if let Some(ref tx) = self.event_tx {
            let rx = tx.subscribe();
            let stream =
                tokio_stream::wrappers::BroadcastStream::new(rx).filter_map(|result| async move {
                    match result {
                        Ok(event) => Some(Ok(event)),
                        Err(e) => Some(Ok(ExecutionEvent::ReconciliationRequired {
                            reason: format!(
                                "Binance private execution stream lagged and has no in-process watermark recovery; restart is required: {e}"
                            ),
                            timestamp: hft_core::now_micros(),
                        })),
                    }
                });
            Ok(Box::pin(stream))
        } else {
            Ok(Box::pin(stream::empty()))
        }
    }

    async fn get_balance(&self) -> HftResult<Vec<AccountBalance>> {
        if !uses_exchange_api(self.mode) {
            return Err(hft_core::HftError::Config(
                "Binance authoritative balances require live/testnet mode".to_string(),
            ));
        }
        let signer = self.get_signer()?;
        let http = self.get_http()?;
        let mut params = HashMap::from([
            ("omitZeroBalances".to_string(), "true".to_string()),
            ("recvWindow".to_string(), "5000".to_string()),
        ]);
        let account_path = format!("/api/v3/account?{}", signer.sign_request(&mut params));
        let account_response = http
            .get(&account_path, Some(signer.generate_headers()))
            .await
            .map_err(|error| hft_core::HftError::Network(error.to_string()))?;
        if !account_response.status().is_success() {
            let status = account_response.status();
            let retry_after = account_response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = account_response.text().await.unwrap_or_default();
            return Err(classify_binance_http_error(
                status,
                retry_after.as_deref(),
                &body,
            ));
        }
        let account: BinanceAccountResponse = HttpClient::parse_json(account_response)
            .await
            .map_err(|error| {
                hft_core::HftError::Parse(format!("Binance account response: {error}"))
            })?;

        let exchange_response = http
            .get("/api/v3/exchangeInfo", None)
            .await
            .map_err(|error| hft_core::HftError::Network(error.to_string()))?;
        if !exchange_response.status().is_success() {
            let status = exchange_response.status();
            let body = exchange_response.text().await.unwrap_or_default();
            return Err(classify_binance_http_error(status, None, &body));
        }
        let exchange: BinanceExchangeInfo = HttpClient::parse_json(exchange_response)
            .await
            .map_err(|error| {
                hft_core::HftError::Parse(format!("Binance exchangeInfo response: {error}"))
            })?;

        let ticker_response = http
            .get("/api/v3/ticker/price", None)
            .await
            .map_err(|error| hft_core::HftError::Network(error.to_string()))?;
        if !ticker_response.status().is_success() {
            let status = ticker_response.status();
            let body = ticker_response.text().await.unwrap_or_default();
            return Err(classify_binance_http_error(status, None, &body));
        }
        let tickers: Vec<BinanceTickerPrice> = HttpClient::parse_json(ticker_response)
            .await
            .map_err(|error| {
                hft_core::HftError::Parse(format!("Binance ticker response: {error}"))
            })?;
        value_binance_balances(account, exchange, tickers)
    }

    async fn connect(&mut self) -> HftResult<()> {
        self.resilience.init_default_executor(true);

        let (tx, _rx) = broadcast::channel(1000);
        self.event_tx = Some(tx.clone());
        self.connected = true;
        // 惰性初始化 HTTP 客戶端
        let _ = self.ensure_http();

        info!("[Binance] 執行客戶端連接成功");

        // 啟動私有 WS（Live/Testnet）
        if uses_exchange_api(self.mode) {
            let timeout = std::time::Duration::from_millis(self.timeout_ms);
            let ws_order = if let Some(ref ed25519) = self.ed25519_signer {
                BinanceWsOrderClient::connect_with_session_logon(
                    "Binance",
                    self.ws_order_url.clone(),
                    ed25519.clone(),
                    timeout,
                )
                .await?
            } else {
                BinanceWsOrderClient::connect(self.ws_order_url.clone(), timeout).await?
            };
            let http = self.get_http()?.clone();
            let signer = self.get_signer()?.clone();
            let (ws, listen_key) =
                connect_binance_private_ws(&http, &signer, &self.ws_base_url).await?;
            self.ws_order = Some(ws_order);
            self.listen_key = Some(listen_key.clone());
            let stream_health = PrivateStreamHealth {
                connected: Arc::clone(&self.private_stream_connected),
                last_heartbeat: Arc::clone(&self.last_heartbeat),
            };
            stream_health.mark_connected();
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            self.shutdown_tx = Some(shutdown_tx);
            tokio::spawn(run_binance_private_ws(
                BinancePrivateStreamContext {
                    http,
                    signer,
                    ws_base_url: self.ws_base_url.clone(),
                    event_tx: tx.clone(),
                    health: stream_health,
                },
                shutdown_rx,
                ws,
                listen_key,
            ));
        } else {
            self.last_heartbeat
                .store(hft_core::now_micros(), Ordering::Release);
            warn!("Binance Paper mode: 跳過私有 WS 建立");
        }

        Ok(())
    }

    async fn disconnect(&mut self) -> HftResult<()> {
        if let Some(shutdown) = self.shutdown_tx.take() {
            let _ = shutdown.send(true);
        }
        self.private_stream_connected
            .store(false, Ordering::Release);
        self.last_heartbeat.store(0, Ordering::Release);
        self.ws_order = None;
        self.event_tx = None;
        self.connected = false;
        Ok(())
    }

    async fn health(&self) -> ports::ConnectionHealth {
        ports::ConnectionHealth {
            connected: self.connected
                && (!uses_exchange_api(self.mode)
                    || self.private_stream_connected.load(Ordering::Acquire)),
            latency_ms: Some(1.0),
            last_heartbeat: self.last_heartbeat.load(Ordering::Acquire),
        }
    }

    async fn list_open_orders(&self) -> HftResult<Vec<OpenOrder>> {
        if !uses_exchange_api(self.mode) {
            return Err(hft_core::HftError::Execution(
                "Binance list_open_orders is only supported in Live or Testnet mode".to_string(),
            ));
        }
        let signer = self.signer.as_ref().ok_or_else(|| {
            hft_core::HftError::Authentication(
                "Binance live/testnet list_open_orders requires API credentials".to_string(),
            )
        })?;

        // 確保存在 HTTP 客戶端，然後以借用方式使用
        // 注意：此方法簽名為 &self，因此不要移動所有權
        let http_local;
        let http: &HttpClient = if let Some(http0) = &self.http_client {
            http0
        } else {
            let cfg = HttpClientConfig {
                base_url: self.rest_base_url.clone(),
                timeout_ms: 5000,
                user_agent: "hft-binance-exec/1.0".to_string(),
            };
            http_local =
                HttpClient::new(cfg).map_err(|e| hft_core::HftError::Network(e.to_string()))?;
            // 使用臨時本地客戶端的引用
            &http_local
        };

        // 構建簽名查詢
        let mut params: HashMap<String, String> = HashMap::new();
        // 可選：加上 recvWindow 以提升容錯
        params.insert("recvWindow".to_string(), "5000".to_string());
        let signed_query = signer.sign_request(&mut params); // 會自動加入 timestamp 並返回 "query&signature=..."
        let path = format!("/api/v3/openOrders?{}", signed_query);
        let headers = signer.generate_headers();

        let resp = http
            .get(&path, Some(headers))
            .await
            .map_err(|e| hft_core::HftError::Network(e.to_string()))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = resp.text().await.unwrap_or_default();
            return Err(classify_binance_http_error(
                status,
                retry_after.as_deref(),
                &body,
            ));
        }

        let items: Vec<BinanceOrder> = HttpClient::parse_json(resp)
            .await
            .map_err(|e| hft_core::HftError::Serialization(e.to_string()))?;

        // 映射到統一 OpenOrder
        let mut out = Vec::new();
        for item in items {
            out.push(parse_binance_open_order(item)?);
        }

        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cex_bounded_envelope(mut intent: OrderIntent) -> OrderIntentEnvelope {
        let now = hft_core::now_micros();
        let venue = *intent
            .target_venue
            .get_or_insert(hft_core::VenueId::BINANCE_SPOT);
        let mut envelope = OrderIntentEnvelope::new(
            intent.clone(),
            ports::OrderIntentLifecycle {
                created_ts: now,
                max_slippage_bps: Some(25),
                max_order_notional: Some(rust_decimal::Decimal::from(1_000_000)),
                max_order_quantity: Some(rust_decimal::Decimal::from(10)),
                max_latency_us: Some(60_000_000),
                ..Default::default()
            },
        );
        envelope.price_reference = Some(ports::ExecutionPriceReference {
            venue,
            symbol: intent.symbol,
            side: intent.side,
            price: intent.price.expect("bounded test intent has a price"),
            book_sequence: 1,
            received_at: hft_core::LocalReceiveTimestamp::new(now),
        });
        envelope
    }

    #[tokio::test]
    async fn cex_envelope_limits_reject_bare_and_unbounded_orders_before_submission() {
        let intent = OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity::from_f64(0.001).unwrap(),
                order_type: OrderType::Limit,
                price: Some(Price::from_f64(50_000.0).unwrap()),
                time_in_force: TimeInForce::GTC,
                strategy_id: "envelope-limits".to_string(),
            },
            Some(hft_core::VenueId::BINANCE_SPOT),
        );
        for mode in [
            ExecutionMode::Paper,
            ExecutionMode::Live,
            ExecutionMode::Testnet,
        ] {
            let mut client = BinanceExecutionClient::new(make_test_config(mode));
            let (tx, mut rx) = broadcast::channel(8);
            client.event_tx = Some(tx);
            let error = client.place_order(intent.clone()).await.unwrap_err();
            assert!(
                matches!(error, hft_core::HftError::Execution(message) if message.contains("MissingMaxSlippage"))
            );
            for missing in [
                "MissingMaxSlippage",
                "MissingMaxOrderNotional",
                "MissingMaxOrderQuantity",
            ] {
                let mut envelope = cex_bounded_envelope(intent.clone());
                match missing {
                    "MissingMaxSlippage" => envelope.lifecycle.max_slippage_bps = None,
                    "MissingMaxOrderNotional" => envelope.lifecycle.max_order_notional = None,
                    _ => envelope.lifecycle.max_order_quantity = None,
                }
                let error = client.place_order_envelope(&envelope).await.unwrap_err();
                assert!(
                    matches!(error, hft_core::HftError::Execution(message) if message.contains(missing))
                );
                client.last_submission_timing = Some((Some(1), Some(2), Some(3)));
                let attempt = client.place_order_envelope_traced(&envelope).await;
                assert!(
                    matches!(attempt.outcome, Err(hft_core::HftError::Execution(message)) if message.contains(missing))
                );
                assert!(attempt.userspace_write_started_mono_us.is_none());
                assert!(attempt.userspace_write_returned_mono_us.is_none());
                assert!(attempt.response_received_mono_us.is_none());
            }
            assert!(matches!(
                rx.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
        }
    }

    #[tokio::test]
    async fn signed_slippage_is_checked_before_both_adapter_entrypoints() {
        let mut client = BinanceExecutionClient::new(make_test_config(ExecutionMode::Paper));
        let lifecycle = ports::OrderIntentLifecycle {
            max_slippage_bps: Some(25),
            max_order_notional: Some(rust_decimal::Decimal::from(10_000)),
            max_order_quantity: Some(rust_decimal::Decimal::from(10)),
            ..Default::default()
        };
        let envelope = OrderIntentEnvelope::new(
            OrderIntent::crypto_spot(
                ports::OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity::from_f64(0.001).unwrap(),
                    order_type: OrderType::Limit,
                    price: Some(Price::from_f64(100.0).unwrap()),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "bounded".to_string(),
                },
                Some(hft_core::VenueId::BINANCE_SPOT),
            ),
            lifecycle,
        );
        assert!(client
            .place_order_envelope(&envelope)
            .await
            .unwrap_err()
            .to_string()
            .contains("MissingSlippageReference"));
        assert!(client
            .place_order_envelope_traced(&envelope)
            .await
            .outcome
            .unwrap_err()
            .to_string()
            .contains("MissingSlippageReference"));
    }
    use hft_core::{OrderType, Side, Symbol, TimeInForce};
    use integration::signing::BinanceCredentials;
    use ports::{ExecutionClient, OrderIntent};

    fn make_test_config(mode: ExecutionMode) -> BinanceExecutionConfig {
        BinanceExecutionConfig {
            credentials: BinanceCredentials {
                api_key: String::new(),
                secret_key: String::new(),
            },
            rest_base_url: "https://api.binance.com".to_string(),
            ws_base_url: "wss://stream.binance.com:9443/ws".to_string(),
            timeout_ms: 5000,
            mode,
            account_capability: AccountCapability::default(),
        }
    }

    #[test]
    fn http_rate_limits_are_known_rejections_with_retry_after() {
        let error = classify_binance_http_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            Some("7"),
            r#"{"code":-1003,"msg":"Too many requests"}"#,
        );

        assert!(
            matches!(error, hft_core::HftError::RateLimit(message) if message.contains("retry-after=7s"))
        );
        assert!(matches!(
            classify_binance_http_error(reqwest::StatusCode::IM_A_TEAPOT, None, "IP banned"),
            hft_core::HftError::RateLimit(_)
        ));
    }

    #[test]
    fn private_fills_use_exchange_trade_id_and_expiry_is_terminal() {
        let (tx, mut rx) = broadcast::channel(8);
        for trade_id in [41, 42] {
            publish_binance_execution_report(
                &tx,
                &serde_json::json!({
                    "e": "executionReport",
                    "E": 123,
                    "x": "TRADE",
                    "X": "PARTIALLY_FILLED",
                    "i": 7,
                    "t": trade_id,
                    "l": "0.1",
                    "L": "100"
                }),
                hft_core::monotonic_micros(),
            );
        }
        assert!(matches!(
            rx.try_recv().expect("first private timing"),
            ExecutionEvent::PrivateOrderTiming {
                kind: PrivateOrderEventKind::Report,
                ..
            }
        ));
        let first = rx.try_recv().expect("first fill");
        assert!(matches!(
            rx.try_recv().expect("second private timing"),
            ExecutionEvent::PrivateOrderTiming {
                kind: PrivateOrderEventKind::Report,
                ..
            }
        ));
        let second = rx.try_recv().expect("second fill");
        let (
            ExecutionEvent::Fill { fill_id: first, .. },
            ExecutionEvent::Fill {
                fill_id: second, ..
            },
        ) = (first, second)
        else {
            panic!("expected two fills");
        };
        assert_ne!(first, second);
        assert!(first.ends_with("-41"));
        assert!(second.ends_with("-42"));

        publish_binance_execution_report(
            &tx,
            &serde_json::json!({
                "e": "executionReport",
                "E": 124,
                "x": "EXPIRED",
                "X": "EXPIRED",
                "i": 7,
                "t": -1,
                "l": "0",
                "L": "0"
            }),
            hft_core::monotonic_micros(),
        );
        assert!(matches!(
            rx.try_recv().expect("expiry timing"),
            ExecutionEvent::PrivateOrderTiming {
                kind: PrivateOrderEventKind::Report,
                ..
            }
        ));
        assert!(matches!(
            rx.try_recv().expect("expiry event"),
            ExecutionEvent::OrderCanceled { .. }
        ));
    }

    #[test]
    fn private_reports_prefer_the_stable_client_order_id() {
        let (tx, mut rx) = broadcast::channel(2);
        publish_binance_execution_report(
            &tx,
            &serde_json::json!({
                "e": "executionReport",
                "E": 123,
                "x": "NEW",
                "X": "NEW",
                "i": 7,
                "c": "client-42"
            }),
            42,
        );

        assert!(matches!(
            rx.try_recv().expect("ack timing"),
            ExecutionEvent::PrivateOrderTiming {
                order_id,
                kind: PrivateOrderEventKind::Ack,
                received_mono_us: 42,
            } if order_id == OrderId("client-42".to_string())
        ));
        assert!(matches!(
            rx.try_recv().expect("ack event"),
            ExecutionEvent::OrderAck { order_id, .. }
                if order_id == OrderId("client-42".to_string())
        ));
    }

    #[test]
    fn malformed_private_reports_do_not_publish_authoritative_timing() {
        let (tx, mut rx) = broadcast::channel(4);
        for report in [
            serde_json::json!({
                "e": "executionReport",
                "x": "TRADE",
                "X": "PARTIALLY_FILLED",
                "i": 7,
                "t": 41,
                "l": "0",
                "L": "100"
            }),
            serde_json::json!({
                "e": "executionReport",
                "x": "UNKNOWN",
                "X": "UNKNOWN",
                "i": 7
            }),
            serde_json::json!({
                "e": "executionReport",
                "x": "TRADE",
                "X": "NEW",
                "i": 7,
                "t": 42,
                "l": "0.1",
                "L": "100"
            }),
            serde_json::json!({
                "e": "executionReport",
                "x": "TRADE",
                "X": "CANCELED",
                "i": 7,
                "t": 43,
                "l": "0.1",
                "L": "100"
            }),
        ] {
            publish_binance_execution_report(&tx, &report, 42);
        }

        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn websocket_order_request_is_signed_and_correlated_by_client_id() {
        let signer = BinanceSigner::new(BinanceCredentials::new(
            "api-key".to_string(),
            "secret".to_string(),
        ));
        let intent = OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: ProductType::Spot,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from_f64(0.01).unwrap(),
            price: Some(Price::from_f64(100.0).unwrap()),
            time_in_force: TimeInForce::GTC,
            strategy_id: "test".to_string(),
            target_venue: None,
        };
        let request = build_binance_ws_order_request(&signer, &intent, "client-42");

        assert_eq!(request["method"], "order.place");
        assert_eq!(request["id"], "client-42");
        assert_eq!(request["params"]["newClientOrderId"], "client-42");
        assert_eq!(request["params"]["apiKey"], "api-key");
        assert_eq!(
            request["params"]["signature"].as_str().map(str::len),
            Some(64)
        );
        assert_eq!(
            parse_binance_ws_order_response(
                serde_json::json!({
                    "status": 200,
                    "result": {"clientOrderId": "client-42", "orderId": 7}
                }),
                "client-42"
            )
            .unwrap(),
            OrderId("client-42".to_string())
        );
    }

    #[test]
    fn balance_valuation_uses_multi_hop_exchange_prices() {
        let balances = value_binance_balances(
            BinanceAccountResponse {
                balances: vec![BinanceBalance {
                    asset: "ETH".to_string(),
                    free: "2".to_string(),
                    locked: "0.5".to_string(),
                }],
            },
            BinanceExchangeInfo {
                symbols: vec![
                    BinanceSymbolInfo {
                        symbol: "ETHBTC".to_string(),
                        status: "TRADING".to_string(),
                        baseAsset: "ETH".to_string(),
                        quoteAsset: "BTC".to_string(),
                    },
                    BinanceSymbolInfo {
                        symbol: "BTCUSDT".to_string(),
                        status: "TRADING".to_string(),
                        baseAsset: "BTC".to_string(),
                        quoteAsset: "USDT".to_string(),
                    },
                ],
            },
            vec![
                BinanceTickerPrice {
                    symbol: "ETHBTC".to_string(),
                    price: "0.05".to_string(),
                },
                BinanceTickerPrice {
                    symbol: "BTCUSDT".to_string(),
                    price: "60000".to_string(),
                },
            ],
        )
        .unwrap();

        assert_eq!(balances[0].total, Decimal::new(25, 1));
        assert_eq!(balances[0].usd_value, Some(Decimal::new(7500, 0)));
    }

    #[test]
    fn test_config_creation() {
        let config = make_test_config(ExecutionMode::Paper);
        assert_eq!(config.rest_base_url, "https://api.binance.com");
        assert_eq!(config.ws_base_url, "wss://stream.binance.com:9443/ws");
        assert_eq!(config.timeout_ms, 5000);
        assert_eq!(config.mode, ExecutionMode::Paper);
    }

    #[test]
    fn test_config_clone() {
        let config = make_test_config(ExecutionMode::Live);
        let cloned = config.clone();
        assert_eq!(cloned.rest_base_url, config.rest_base_url);
        assert_eq!(cloned.mode, config.mode);
    }

    #[test]
    fn test_config_debug() {
        let config = make_test_config(ExecutionMode::Paper);
        let debug_str = format!("{:?}", config);
        assert!(debug_str.contains("BinanceExecutionConfig"));
    }

    #[test]
    fn test_client_creation() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BinanceExecutionClient::new(config);
        assert!(!client.connected);
        assert!(client.event_tx.is_none());
        assert!(client.http_client.is_none());
    }

    #[test]
    fn test_client_creation_with_empty_credentials() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BinanceExecutionClient::new(config);
        // Empty credentials should result in None signer
        assert!(client.signer.is_none());
    }

    #[test]
    fn test_client_creation_with_credentials() {
        let config = BinanceExecutionConfig {
            credentials: BinanceCredentials {
                api_key: "test_key".to_string(),
                secret_key: "test_secret".to_string(),
            },
            rest_base_url: "https://api.binance.com".to_string(),
            ws_base_url: "wss://stream.binance.com:9443/ws".to_string(),
            timeout_ms: 5000,
            mode: ExecutionMode::Paper,
            account_capability: AccountCapability::default(),
        };
        let client = BinanceExecutionClient::new(config);
        // With credentials, signer should be Some
        assert!(client.signer.is_some());
    }

    #[test]
    fn test_execution_mode_reexport() {
        // Verify ExecutionMode is properly re-exported
        let paper = ExecutionMode::Paper;
        let live = ExecutionMode::Live;
        let testnet = ExecutionMode::Testnet;
        assert_eq!(paper, ExecutionMode::Paper);
        assert_eq!(live, ExecutionMode::Live);
        assert_eq!(testnet, ExecutionMode::Testnet);
    }

    #[test]
    fn test_resilience_stats_none_before_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BinanceExecutionClient::new(config);
        assert!(client.resilience_stats().is_none());
    }

    #[test]
    fn test_with_alert_callback() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let config = make_test_config(ExecutionMode::Paper);
        let called = Arc::new(AtomicBool::new(false));
        let called_clone = Arc::clone(&called);

        let client = BinanceExecutionClient::new(config).with_alert_callback(move |_alert| {
            called_clone.store(true, Ordering::SeqCst);
        });

        // Alert callback should be set
        assert!(client.resilience.has_alert_callback());
    }

    #[tokio::test]
    async fn test_health_check_initial() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BinanceExecutionClient::new(config);
        let health = client.health().await;

        assert!(!health.connected);
        assert!(health.latency_ms.is_some());
        assert_eq!(health.last_heartbeat, 0);
    }

    #[tokio::test]
    async fn test_connect_paper_mode() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);

        let result = client.connect().await;
        assert!(result.is_ok());
        assert!(client.connected);
        assert!(client.event_tx.is_some());
        assert!(client.resilience.has_executor());
    }

    #[tokio::test]
    async fn test_disconnect() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);

        // Connect first
        client.connect().await.unwrap();
        assert!(client.connected);

        // Disconnect
        let result = client.disconnect().await;
        assert!(result.is_ok());
        assert!(!client.connected);
        assert!(client.event_tx.is_none());
    }

    #[tokio::test]
    async fn test_health_check_after_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);

        client.connect().await.unwrap();
        let health = client.health().await;

        assert!(health.connected);
    }

    #[tokio::test]
    async fn test_paper_mode_place_order_envelope() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);
        client.connect().await.unwrap();

        let intent = OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Spot,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from_f64(0.001).unwrap(),
            price: Some(Price::from_f64(50000.0).unwrap()),
            time_in_force: TimeInForce::GTC,
            strategy_id: "test_strategy".to_string(),
            target_venue: None,
        };

        let envelope = cex_bounded_envelope(intent);
        let result = client.place_order_envelope(&envelope).await;
        assert!(result.is_ok());

        let order_id = result.unwrap();
        assert_eq!(order_id.0, envelope.client_order_id);
    }

    #[tokio::test]
    async fn live_mode_without_credentials_rejects_order_instead_of_paper_fallback() {
        let config = make_test_config(ExecutionMode::Live);
        let mut client = BinanceExecutionClient::new(config);

        let intent = OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Spot,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from_f64(0.001).unwrap(),
            price: Some(Price::from_f64(50000.0).unwrap()),
            time_in_force: TimeInForce::GTC,
            strategy_id: "test_strategy".to_string(),
            target_venue: None,
        };

        let err = client
            .place_order_envelope(&cex_bounded_envelope(intent))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("requires API credentials"));
    }

    #[tokio::test]
    async fn testnet_without_credentials_rejects_order_instead_of_paper_fallback() {
        let config = make_test_config(ExecutionMode::Testnet);
        let mut client = BinanceExecutionClient::new(config);
        let intent = OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Spot,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from_f64(0.001).unwrap(),
            price: Some(Price::from_f64(50000.0).unwrap()),
            time_in_force: TimeInForce::GTC,
            strategy_id: "test_strategy".to_string(),
            target_venue: None,
        };

        let err = client
            .place_order_envelope(&cex_bounded_envelope(intent))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("requires API credentials"));
    }

    #[tokio::test]
    async fn list_open_orders_requires_live_mode() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BinanceExecutionClient::new(config);

        let err = client.list_open_orders().await.unwrap_err();
        assert!(err
            .to_string()
            .contains("only supported in Live or Testnet mode"));
    }

    #[tokio::test]
    async fn list_open_orders_requires_live_credentials() {
        let config = make_test_config(ExecutionMode::Live);
        let client = BinanceExecutionClient::new(config);

        let err = client.list_open_orders().await.unwrap_err();
        assert!(err.to_string().contains("requires API credentials"));
    }

    #[test]
    fn open_order_parser_rejects_unknown_side_and_invalid_quantities() {
        let mut order = BinanceOrder {
            symbol: "BTCUSDT".to_string(),
            order_id: 42,
            client_order_id: "client-42".to_string(),
            price: "50000".to_string(),
            orig_qty: "1".to_string(),
            executed_qty: "0".to_string(),
            status: "NEW".to_string(),
            time: 1,
            update_time: 2,
            side: "UNKNOWN".to_string(),
            r#type: "LIMIT".to_string(),
        };
        assert!(parse_binance_open_order(order.clone()).is_err());

        order.side = "BUY".to_string();
        order.executed_qty = "2".to_string();
        assert!(parse_binance_open_order(order).is_err());
    }

    #[test]
    fn open_order_parser_rejects_unknown_status_and_order_type() {
        let mut order = BinanceOrder {
            symbol: "BTCUSDT".to_string(),
            order_id: 42,
            client_order_id: "client-42".to_string(),
            price: "50000".to_string(),
            orig_qty: "1".to_string(),
            executed_qty: "0".to_string(),
            status: "MYSTERY".to_string(),
            time: 1,
            update_time: 2,
            side: "BUY".to_string(),
            r#type: "LIMIT".to_string(),
        };
        assert!(parse_binance_open_order(order.clone()).is_err());

        order.status = "NEW".to_string();
        order.r#type = "STOP_LOSS_LIMIT".to_string();
        assert!(parse_binance_open_order(order).is_err());
    }

    #[test]
    fn open_order_deserialization_rejects_missing_required_fields() {
        let value = serde_json::json!({
            "symbol": "BTCUSDT",
            "orderId": 42,
            "clientOrderId": "client-42"
        });

        assert!(serde_json::from_value::<BinanceOrder>(value).is_err());
    }

    #[tokio::test]
    async fn tokenized_security_requires_explicit_eligibility() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);
        client.connect().await.unwrap();

        let intent = OrderIntent {
            symbol: Symbol::new("TSLABUSDT"),
            asset_class: hft_core::AssetClass::TokenizedSecurity,
            product_type: hft_core::ProductType::TokenizedSecuritySpot,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from_f64(1.0).unwrap(),
            price: Some(Price::from_f64(250.0).unwrap()),
            time_in_force: TimeInForce::GTC,
            strategy_id: "test_strategy".to_string(),
            target_venue: Some(hft_core::VenueId::BINANCE_TOKENIZED_SECURITIES),
        };

        let err = client.place_order(intent).await.unwrap_err();
        assert!(err.to_string().contains("explicit account eligibility"));
    }

    #[tokio::test]
    async fn tokenized_security_requires_account_capability() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);
        client.connect().await.unwrap();

        let intent = OrderIntent {
            symbol: Symbol::new("TSLABUSDT"),
            asset_class: hft_core::AssetClass::TokenizedSecurity,
            product_type: hft_core::ProductType::TokenizedSecuritySpot,
            compliance_context: hft_core::ComplianceContext {
                eligibility_confirmed: true,
                allow_tokenized_securities: true,
                ..Default::default()
            },
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from_f64(1.0).unwrap(),
            price: Some(Price::from_f64(250.0).unwrap()),
            time_in_force: TimeInForce::GTC,
            strategy_id: "test_strategy".to_string(),
            target_venue: Some(hft_core::VenueId::BINANCE_TOKENIZED_SECURITIES),
        };

        let err = client.place_order(intent).await.unwrap_err();
        assert!(err
            .to_string()
            .contains("account is not enabled for tokenized securities"));
    }

    #[tokio::test]
    async fn tokenized_security_allowed_when_order_and_account_are_enabled() {
        let mut config = make_test_config(ExecutionMode::Paper);
        config.account_capability.can_trade_tokenized_securities = true;
        let mut client = BinanceExecutionClient::new(config);
        client.connect().await.unwrap();

        let intent = OrderIntent {
            symbol: Symbol::new("TSLABUSDT"),
            asset_class: hft_core::AssetClass::TokenizedSecurity,
            product_type: hft_core::ProductType::TokenizedSecuritySpot,
            compliance_context: hft_core::ComplianceContext {
                eligibility_confirmed: true,
                allow_tokenized_securities: true,
                ..Default::default()
            },
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from_f64(1.0).unwrap(),
            price: Some(Price::from_f64(250.0).unwrap()),
            time_in_force: TimeInForce::GTC,
            strategy_id: "test_strategy".to_string(),
            target_venue: Some(hft_core::VenueId::BINANCE_TOKENIZED_SECURITIES),
        };

        assert!(client
            .place_order_envelope(&cex_bounded_envelope(intent))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn brokerage_equity_cannot_use_spot_order_api() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);
        client.connect().await.unwrap();

        let intent = OrderIntent {
            symbol: Symbol::new("AAPL"),
            asset_class: hft_core::AssetClass::Equity,
            product_type: hft_core::ProductType::BrokerageEquity,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            order_type: OrderType::Market,
            quantity: Quantity::from_f64(1.0).unwrap(),
            price: None,
            time_in_force: TimeInForce::GTC,
            strategy_id: "test_strategy".to_string(),
            target_venue: Some(hft_core::VenueId::BINANCE_BROKERAGE_EQUITIES),
        };

        let err = client.place_order(intent).await.unwrap_err();
        assert!(err.to_string().contains("dedicated equities adapter"));
    }

    #[tokio::test]
    async fn derivatives_cannot_use_spot_order_api() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);
        client.connect().await.unwrap();

        let intent = OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Perp,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            order_type: OrderType::Market,
            quantity: Quantity::from_f64(0.001).unwrap(),
            price: None,
            time_in_force: TimeInForce::GTC,
            strategy_id: "test_strategy".to_string(),
            target_venue: Some(hft_core::VenueId::BINANCE_FUTURES),
        };

        let err = client.place_order(intent).await.unwrap_err();
        assert!(err.to_string().contains("dedicated derivatives adapter"));
    }

    #[tokio::test]
    async fn test_paper_mode_cancel_order() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);
        client.connect().await.unwrap();

        let order_id = OrderId("test_order_123".to_string());
        let result = client.cancel_order(&order_id).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn live_cancel_never_falls_back_to_paper_without_credentials() {
        let mut client = BinanceExecutionClient::new(make_test_config(ExecutionMode::Live));

        let error = client
            .cancel_order(&OrderId("1".to_string()))
            .await
            .unwrap_err();

        assert!(matches!(error, hft_core::HftError::Authentication(_)));
    }

    #[tokio::test]
    async fn live_cancel_rejects_unknown_symbol_instead_of_defaulting_to_btc() {
        let mut config = make_test_config(ExecutionMode::Live);
        config.credentials = BinanceCredentials::new("key".to_string(), "secret".to_string());
        let mut client = BinanceExecutionClient::new(config);

        let error = client
            .cancel_order(&OrderId("1".to_string()))
            .await
            .unwrap_err();

        assert!(matches!(error, hft_core::HftError::OrderNotFound(_)));
    }

    #[tokio::test]
    async fn live_modify_is_rejected_before_canceling_the_original_order() {
        let mut client = BinanceExecutionClient::new(make_test_config(ExecutionMode::Live));

        let error = client
            .modify_order(
                &OrderId("1".to_string()),
                None,
                Some(Price::from_f64(100.0).unwrap()),
            )
            .await
            .unwrap_err();

        assert!(matches!(error, hft_core::HftError::Config(_)));
    }

    #[tokio::test]
    async fn test_paper_mode_modify_order() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);
        client.connect().await.unwrap();

        let order_id = OrderId("test_order_123".to_string());
        let result = client
            .modify_order(
                &order_id,
                Some(Quantity::from_f64(0.002).unwrap()),
                Some(Price::from_f64(51000.0).unwrap()),
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_execution_stream_before_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BinanceExecutionClient::new(config);

        let result = client.execution_stream().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_execution_stream_after_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);
        client.connect().await.unwrap();

        let result = client.execution_stream().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_circuit_state_before_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let client = BinanceExecutionClient::new(config);
        let state = client.circuit_state().await;
        assert!(state.is_none());
    }

    #[tokio::test]
    async fn test_circuit_state_after_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);
        client.connect().await.unwrap();

        let state = client.circuit_state().await;
        assert!(state.is_some());
        assert_eq!(state.unwrap(), CircuitState::Closed);
    }

    #[tokio::test]
    async fn test_reset_circuit_breaker() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);
        client.connect().await.unwrap();

        // Should not panic
        client.reset_circuit_breaker().await;

        // State should still be closed
        let state = client.circuit_state().await;
        assert_eq!(state.unwrap(), CircuitState::Closed);
    }

    #[tokio::test]
    async fn test_resilience_stats_after_connect() {
        let config = make_test_config(ExecutionMode::Paper);
        let mut client = BinanceExecutionClient::new(config);
        client.connect().await.unwrap();

        let stats = client.resilience_stats();
        assert!(stats.is_some());
        let stats = stats.unwrap();
        assert_eq!(stats.total_calls, 0);
        assert_eq!(stats.failed_calls, 0);
    }

    #[tokio::test]
    async fn test_health_reports_real_private_stream_heartbeat_and_does_not_fabricate() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Ping(
                vec![1, 2, 3].into(),
            ))
            .await
            .unwrap();
            let pong = ws.next().await.unwrap().unwrap();
            assert!(matches!(
                pong,
                tokio_tungstenite::tungstenite::Message::Pong(payload) if payload.as_ref() == [1, 2, 3]
            ));
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"e":"outboundAccountPosition","E":1700000000000,"B":[]}"#.into(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        });

        let (ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let http = HttpClient::new(HttpClientConfig {
            base_url: "http://127.0.0.1:1".to_string(),
            timeout_ms: 500,
            user_agent: "binance-hb-test".to_string(),
        })
        .unwrap();
        let signer = BinanceSigner::new(BinanceCredentials::new("k".to_string(), "s".to_string()));
        let (event_tx, _) = broadcast::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let mut client = BinanceExecutionClient::new(make_test_config(ExecutionMode::Testnet));
        client.connected = true;
        client
            .private_stream_connected
            .store(true, Ordering::Release);
        client.last_heartbeat.store(100, Ordering::Release);

        // Without private-stream activity, repeated health() queries never fabricate now_micros().
        let before = client.health().await;
        assert!(before.connected);
        assert_eq!(before.last_heartbeat, 100);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        assert_eq!(client.health().await.last_heartbeat, 100);

        let task = tokio::spawn(run_binance_private_ws(
            BinancePrivateStreamContext {
                http,
                signer,
                ws_base_url: format!("ws://{addr}"),
                event_tx,
                health: PrivateStreamHealth {
                    connected: Arc::clone(&client.private_stream_connected),
                    last_heartbeat: Arc::clone(&client.last_heartbeat),
                },
            },
            shutdown_rx,
            ws_stream,
            "listen-key".to_string(),
        ));

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while client.health().await.last_heartbeat == 100 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("private WS frame must advance last_heartbeat");

        let updated = client.health().await;
        assert!(updated.connected);
        assert!(updated.last_heartbeat > 100);

        let _ = shutdown_tx.send(true);
        let _ = task.await;
        server.await.unwrap();
        assert!(!client.health().await.connected);
    }

    #[tokio::test]
    async fn spot_ws_session_logon_places_and_cancels_without_per_order_signature_or_rest() {
        use futures::{SinkExt, StreamExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            let mut seen = Vec::new();

            // 1. session.logon
            let Message::Text(t) = ws.next().await.unwrap().unwrap() else {
                panic!("expected session.logon");
            };
            let logon: serde_json::Value = serde_json::from_str(&t).unwrap();
            seen.push(logon.clone());
            ws.send(Message::Text(
                serde_json::json!({
                    "id": logon["id"],
                    "status": 200,
                    "result": {"apiKey": "ed-spot-key", "authorizedSince": 1_770_736_694_138_u64}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 2. order.place (must omit apiKey & signature!)
            let Message::Text(t) = ws.next().await.unwrap().unwrap() else {
                panic!("expected order.place");
            };
            let place: serde_json::Value = serde_json::from_str(&t).unwrap();
            seen.push(place.clone());
            ws.send(Message::Text(
                serde_json::json!({
                    "id": place["id"],
                    "status": 200,
                    "result": {"symbol": "BTCUSDT", "orderId": 4242, "clientOrderId": "spot-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 3. order.cancel over WS (must omit apiKey & signature!)
            let Message::Text(t) = ws.next().await.unwrap().unwrap() else {
                panic!("expected order.cancel");
            };
            let cancel: serde_json::Value = serde_json::from_str(&t).unwrap();
            seen.push(cancel.clone());
            ws.send(Message::Text(
                serde_json::json!({
                    "id": cancel["id"],
                    "status": 200,
                    "result": {"symbol": "BTCUSDT", "orderId": 4242, "origClientOrderId": "spot-cid-1"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 4. order.cancel 500 -> fail closed without REST fallback
            let Message::Text(t) = ws.next().await.unwrap().unwrap() else {
                panic!("expected failing order.cancel");
            };
            let cancel_err: serde_json::Value = serde_json::from_str(&t).unwrap();
            ws.send(Message::Text(
                serde_json::json!({
                    "id": cancel_err["id"],
                    "status": 500,
                    "error": {"code": -1000, "msg": "internal"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            seen
        });

        let ed_signer =
            BinanceEd25519Signer::from_seed_bytes("ed-spot-key".into(), [11u8; 32]).unwrap();
        let cfg = BinanceExecutionConfig {
            credentials: BinanceCredentials::new("ed-spot-key".into(), "unused-hmac".into()),
            rest_base_url: "http://127.0.0.1:1".to_string(),
            ws_base_url: "ws://127.0.0.1:1".to_string(),
            timeout_ms: 500,
            mode: ExecutionMode::Testnet,
            account_capability: AccountCapability::default(),
        };
        let mut client = BinanceExecutionClient::new(cfg)
            .with_ws_order_url(format!("ws://{addr}"))
            .with_ed25519_session_auth(ed_signer.clone());
        // Verify REST signer switched to Ed25519 (percent-encoded Base64, not 64-char HMAC hex).
        let rest_sig = client
            .get_signer()
            .unwrap()
            .sign_query("timestamp=1700000000000");
        assert!(rest_sig.len() > 64);
        assert!(!rest_sig.contains('+'));
        assert!(!rest_sig.contains('/'));
        assert!(!rest_sig.contains('='));
        client.ws_order = Some(
            BinanceWsOrderClient::connect_with_session_logon(
                "Binance",
                format!("ws://{addr}"),
                ed_signer,
                std::time::Duration::from_millis(500),
            )
            .await
            .unwrap(),
        );
        let (tx, mut rx) = broadcast::channel(16);
        client.event_tx = Some(tx);

        let intent = ports::OrderIntent {
            symbol: hft_core::Symbol::new("BTCUSDT"),
            asset_class: AssetClass::Crypto,
            product_type: ProductType::Spot,
            compliance_context: Default::default(),
            side: hft_core::Side::Buy,
            order_type: hft_core::OrderType::Limit,
            quantity: Quantity::from_f64(0.01).unwrap(),
            price: Some(Price::from_f64(50_000.0).unwrap()),
            time_in_force: hft_core::TimeInForce::GTC,
            strategy_id: "test".to_string(),
            target_venue: Some(hft_core::VenueId::BINANCE),
        };
        let now = hft_core::now_micros();
        let mut envelope = OrderIntentEnvelope::new(
            intent.clone(),
            ports::OrderIntentLifecycle {
                created_ts: now,
                max_slippage_bps: Some(25),
                max_order_notional: Some(Decimal::from(1_000_000)),
                max_order_quantity: Some(Decimal::from(10)),
                max_latency_us: Some(60_000_000),
                ..Default::default()
            },
        )
        .with_client_order_id("spot-cid-1");
        envelope.price_reference = Some(ports::ExecutionPriceReference {
            venue: hft_core::VenueId::BINANCE,
            symbol: intent.symbol.clone(),
            side: intent.side,
            price: intent.price.unwrap(),
            book_sequence: 1,
            received_at: hft_core::LocalReceiveTimestamp::new(now),
        });

        let oid = client.place_order_envelope(&envelope).await.unwrap();
        assert_eq!(oid, OrderId("spot-cid-1".to_string()));

        client.cancel_order(&oid).await.unwrap();
        assert!(matches!(
            rx.recv().await.unwrap(),
            ExecutionEvent::OrderCanceled { order_id, .. } if order_id == oid
        ));

        // Re-seed symbol and verify 500 cancel fails closed as outcome unknown without REST.
        client.remember_order_symbol("4242".to_string(), "BTCUSDT".to_string());
        let err = client
            .cancel_order(&OrderId("4242".to_string()))
            .await
            .unwrap_err();
        assert!(matches!(err, hft_core::HftError::Network(ref m) if m.contains("outcome unknown")));

        let seen = server.await.unwrap();
        assert_eq!(seen[0]["method"], "session.logon");
        assert_eq!(seen[1]["method"], "order.place");
        assert!(seen[1]["params"].get("apiKey").is_none());
        assert!(seen[1]["params"].get("signature").is_none());
        assert!(seen[1]["params"]["timestamp"].is_u64());
        assert_eq!(seen[2]["method"], "order.cancel");
        assert!(seen[2]["params"].get("apiKey").is_none());
        assert!(seen[2]["params"].get("signature").is_none());
        assert_eq!(seen[2]["params"]["origClientOrderId"], "spot-cid-1");
    }

    #[test]
    fn spot_zero_dom_private_and_ws_parsers_match_dom_semantics() {
        let (tx, mut rx) = broadcast::channel(16);

        // Non-execution event returns true (valid JSON heartbeat) without emitting events.
        assert!(publish_binance_execution_report_text(
            &tx,
            r#"{"e":"outboundAccountPosition","E":1700000000100,"B":[]}"#,
            10
        ));
        assert!(rx.try_recv().is_err());

        // Malformed JSON returns false.
        assert!(!publish_binance_execution_report_text(
            &tx,
            r#"{"e":"executionReport""#,
            10
        ));

        // Fill report (fast zero-DOM path):
        assert!(publish_binance_execution_report_text(
            &tx,
            r#"{"e":"executionReport","E":1700000000200,"s":"BTCUSDT","c":"cid-9","i":42,"x":"TRADE","X":"FILLED","l":"0.25","L":"65000.5","t":777}"#,
            55
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::PrivateOrderTiming {
                order_id,
                kind: PrivateOrderEventKind::Report,
                received_mono_us: 55
            } if order_id == OrderId("cid-9".to_string())
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Fill {
                order_id,
                price,
                quantity,
                timestamp: 1_700_000_000_200_000,
                fill_id,
            } if order_id == OrderId("cid-9".to_string())
                && price == Price::from_str("65000.5").unwrap()
                && quantity == Quantity::from_str("0.25").unwrap()
                && fill_id == "BNFILL-cid-9-777"
        ));

        // Non-200 WS error classification without Value DOM:
        assert!(matches!(
            parse_binance_ws_order_response_raw(
                r#"{"id":"1","status":429,"error":{"code":-1003,"msg":"rate limit"}}"#,
                "cid-9"
            ),
            Err(hft_core::HftError::RateLimit(_))
        ));
        assert!(matches!(
            parse_binance_ws_cancel_response_raw(
                r#"{"id":"2","status":200,"result":{"symbol":"BTCUSDT","orderId":42,"origClientOrderId":"cid-9"}}"#,
                "BTCUSDT",
                "cid-9"
            ),
            Ok(())
        ));
    }

    #[tokio::test]
    async fn binance_ws_adapter_supports_concurrent_place_and_cancel_out_of_order() {
        use futures::{SinkExt, StreamExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            // Receive two concurrent order.place frames, then reply in reverse order.
            let mut places = Vec::new();
            for _ in 0..2 {
                let Message::Text(t) = ws.next().await.unwrap().unwrap() else {
                    panic!("expected order.place");
                };
                places.push(serde_json::from_str::<serde_json::Value>(&t).unwrap());
            }
            for (idx, req) in places.into_iter().rev().enumerate() {
                let cid = req["params"]["newClientOrderId"].as_str().unwrap();
                ws.send(Message::Text(
                    serde_json::json!({
                        "id": req["id"],
                        "status": 200,
                        "result": {"symbol": "BTCUSDT", "orderId": 7000 + idx, "clientOrderId": cid}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            }

            // Receive two concurrent order.cancel frames, then reply in reverse order.
            let mut cancels = Vec::new();
            for _ in 0..2 {
                let Message::Text(t) = ws.next().await.unwrap().unwrap() else {
                    panic!("expected order.cancel");
                };
                cancels.push(serde_json::from_str::<serde_json::Value>(&t).unwrap());
            }
            for (idx, req) in cancels.into_iter().rev().enumerate() {
                let cid = req["params"]["origClientOrderId"].as_str().unwrap();
                ws.send(Message::Text(
                    serde_json::json!({
                        "id": req["id"],
                        "status": 200,
                        "result": {"symbol": "BTCUSDT", "orderId": 7000 + idx, "origClientOrderId": cid}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            }
        });

        let mut client = BinanceExecutionClient::new(BinanceExecutionConfig {
            credentials: BinanceCredentials {
                api_key: "test-key".to_string(),
                secret_key: "test-secret".to_string(),
            },
            rest_base_url: "http://127.0.0.1:1".to_string(),
            ws_base_url: "ws://127.0.0.1:1".to_string(),
            timeout_ms: 2_000,
            mode: ExecutionMode::Testnet,
            account_capability: AccountCapability::default(),
        });
        assert!(!client.supports_concurrent_dispatch());

        let ws_order = BinanceWsOrderClient::connect(
            format!("ws://{addr}"),
            std::time::Duration::from_secs(2),
        )
        .await
        .unwrap();
        client.ws_order = Some(ws_order);
        assert!(client.supports_concurrent_dispatch());

        let make_env = |cid: &str| {
            let now = hft_core::now_micros();
            let intent = ports::OrderIntent {
                symbol: Symbol::new("BTCUSDT"),
                side: hft_core::Side::Buy,
                quantity: Quantity::from_f64(0.01).unwrap(),
                order_type: hft_core::OrderType::Limit,
                price: Some(Price::from_f64(50000.0).unwrap()),
                time_in_force: hft_core::TimeInForce::GTC,
                strategy_id: "conc".to_string(),
                target_venue: Some(hft_core::VenueId::BINANCE),
                product_type: ProductType::Spot,
                asset_class: hft_core::AssetClass::Crypto,
                compliance_context: Default::default(),
            };
            let mut env = OrderIntentEnvelope::new(
                intent.clone(),
                ports::OrderIntentLifecycle {
                    created_ts: now,
                    max_slippage_bps: Some(25),
                    max_order_notional: Some(Decimal::from(1_000_000)),
                    max_order_quantity: Some(Decimal::from(10)),
                    max_latency_us: Some(60_000_000),
                    ..Default::default()
                },
            )
            .with_client_order_id(cid);
            env.price_reference = Some(ports::ExecutionPriceReference {
                venue: hft_core::VenueId::BINANCE,
                symbol: intent.symbol,
                side: intent.side,
                price: intent.price.unwrap(),
                book_sequence: 1,
                received_at: hft_core::LocalReceiveTimestamp::new(now),
            });
            env
        };

        let env_a = make_env("bn-conc-a");
        let env_b = make_env("bn-conc-b");
        let (res_a, res_b) = futures::future::join(
            client.place_order_envelope_traced_concurrent(&env_a),
            client.place_order_envelope_traced_concurrent(&env_b),
        )
        .await;
        let oid_a = res_a.outcome.unwrap();
        let oid_b = res_b.outcome.unwrap();
        assert_eq!(oid_a, OrderId("bn-conc-a".to_string()));
        assert_eq!(oid_b, OrderId("bn-conc-b".to_string()));
        assert!(res_a.userspace_write_started_mono_us.is_some());
        assert!(res_b.userspace_write_started_mono_us.is_some());

        let (cancel_a, cancel_b) = futures::future::join(
            client.cancel_order_concurrent(&oid_a),
            client.cancel_order_concurrent(&oid_b),
        )
        .await;
        cancel_a.unwrap();
        cancel_b.unwrap();

        server.await.unwrap();
    }
}
