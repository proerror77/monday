//! Polymarket PolyBolt WebSocket feeds for Chainlink 60-second TWAP and Pyth reference prices.
//!
//! Connects to `wss://ws-live-v2.polymarket.com/ws` over `tokio-tungstenite`, authenticates with
//! CLOB L2 API credentials (and `POLYMARKET_CHAINLINK_API_KEY` for Chainlink-served feeds),
//! subscribes with explicit `provider` filters, and uses JSON `{"op":"ping"}` + RFC 6455
//! ping/pong keepalive with bounded exponential reconnect backoff.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

use super::reference_prices::{
    infer_pyth_asset_class, market_symbol_to_chainlink_symbol,
    market_symbol_to_polybolt_crypto_symbol, normalize_reference_symbol, parse_chainlink_twap_price,
    polybolt_crypto_symbol_to_chainlink_symbol, prefer_full_accuracy_decimal, pyth_symbol,
    upsert_reference_price, ChainlinkTwapPrice, ReferenceAssetClass, ReferencePriceKey,
    ReferencePriceRegistry, ReferencePriceSnapshot, ReferencePriceSource,
    CHAINLINK_TWAP_WINDOW_SECS,
};
use super::types::MarketUpdate;

const POLYMARKET_POLYBOLT_WS_ENDPOINT: &str = "wss://ws-live-v2.polymarket.com/ws";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(45);
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_secs(1);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(30);
const POLYBOLT_MAX_SUBSCRIPTIONS_PER_CONN: usize = 64;

const POLYMARKET_API_KEY_ENV: &str = "POLYMARKET_API_KEY";
const POLYMARKET_API_SECRET_ENV: &str = "POLYMARKET_API_SECRET";
const POLYMARKET_API_PASSPHRASE_ENV: &str = "POLYMARKET_API_PASSPHRASE";
const POLYMARKET_CHAINLINK_API_KEY_ENV: &str = "POLYMARKET_CHAINLINK_API_KEY";

#[derive(Clone)]
pub(crate) struct PolyBoltCredentials {
    pub(crate) api_key: String,
    pub(crate) secret: String,
    pub(crate) passphrase: String,
    pub(crate) chainlink_api_key: Option<String>,
}

impl fmt::Debug for PolyBoltCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PolyBoltCredentials")
            .field("api_key", &"<redacted>")
            .field("secret", &"<redacted>")
            .field("passphrase", &"<redacted>")
            .field(
                "chainlink_api_key",
                &self.chainlink_api_key.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl PolyBoltCredentials {
    pub(crate) fn from_env(require_chainlink_key: bool) -> Result<Self, Vec<&'static str>> {
        let mut missing = Vec::new();
        let read_non_empty = |name: &'static str, missing: &mut Vec<&'static str>| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    missing.push(name);
                    None
                })
        };

        let api_key = read_non_empty(POLYMARKET_API_KEY_ENV, &mut missing);
        let secret = read_non_empty(POLYMARKET_API_SECRET_ENV, &mut missing);
        let passphrase = read_non_empty(POLYMARKET_API_PASSPHRASE_ENV, &mut missing);
        let chainlink_api_key = std::env::var(POLYMARKET_CHAINLINK_API_KEY_ENV)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if require_chainlink_key && chainlink_api_key.is_none() {
            missing.push(POLYMARKET_CHAINLINK_API_KEY_ENV);
        }

        if !missing.is_empty() {
            return Err(missing);
        }
        Ok(Self {
            api_key: api_key.expect("validated non-empty"),
            secret: secret.expect("validated non-empty"),
            passphrase: passphrase.expect("validated non-empty"),
            chainlink_api_key,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
struct PolyBoltClobAuth<'a> {
    #[serde(rename = "apiKey")]
    api_key: &'a str,
    secret: &'a str,
    passphrase: &'a str,
}

#[derive(Debug, Clone, Serialize)]
struct PolyBoltAuthRequest<'a> {
    op: &'static str,
    rid: &'a str,
    auth: PolyBoltClobAuth<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chainlink_api_key: Option<&'a str>,
}

#[derive(Debug, Clone, Serialize)]
struct PolyBoltSubscribeRequest<'a> {
    op: &'static str,
    rid: &'a str,
    subscriptions: &'a [PolyBoltSubscription],
}

#[derive(Debug, Clone, Serialize)]
struct PolyBoltPingRequest<'a> {
    op: &'static str,
    rid: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PolyBoltSubscription {
    pub(crate) channel: String,
    pub(crate) filter: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PolyBoltControlFrame {
    pub(crate) op: String,
    #[serde(default)]
    pub(crate) rid: Option<String>,
    #[serde(default)]
    pub(crate) code: Option<String>,
    #[serde(default)]
    pub(crate) status: Option<u16>,
    #[serde(default)]
    pub(crate) channel: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PolyBoltEnvelope {
    pub(crate) v: u64,
    pub(crate) channel: String,
    pub(crate) seq: u64,
    pub(crate) ts: i64,
    #[serde(default)]
    pub(crate) snapshot: bool,
    #[serde(default)]
    pub(crate) dropped: Option<u64>,
    pub(crate) payload: Value,
}

#[derive(Debug, Clone)]
pub(crate) enum PolyBoltFrame {
    Control(PolyBoltControlFrame),
    Data(PolyBoltEnvelope),
}

#[derive(Debug, Clone, Deserialize)]
struct PolyBoltBatchPoint {
    value: Decimal,
    #[serde(default)]
    full_accuracy_value: Option<String>,
    timestamp: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct PolyBoltTwapSnapshotPayload {
    symbol: String,
    source: String,
    window_seconds: u64,
    data: Vec<PolyBoltBatchPoint>,
}

#[derive(Debug, Clone, Deserialize)]
struct PolyBoltEquitySnapshotPayload {
    symbol: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    market_status: Option<String>,
    data: Vec<PolyBoltBatchPoint>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct EquityPriceTick {
    #[serde(default)]
    pub(crate) symbol: String,
    pub(crate) value: Decimal,
    #[serde(default)]
    pub(crate) full_accuracy_value: Option<String>,
    pub(crate) timestamp: i64,
    #[serde(default)]
    pub(crate) received_at: Option<i64>,
    #[serde(default)]
    pub(crate) is_carried_forward: bool,
    #[serde(default)]
    pub(crate) source: Option<String>,
    #[serde(default)]
    pub(crate) market_status: Option<String>,
}

pub(crate) fn polybolt_auth_payload(
    credentials: &PolyBoltCredentials,
    rid: &str,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&PolyBoltAuthRequest {
        op: "auth",
        rid,
        auth: PolyBoltClobAuth {
            api_key: &credentials.api_key,
            secret: &credentials.secret,
            passphrase: &credentials.passphrase,
        },
        chainlink_api_key: credentials.chainlink_api_key.as_deref(),
    })
}

pub(crate) fn crypto_twap_subscription(symbol: &str) -> PolyBoltSubscription {
    PolyBoltSubscription {
        channel: "price.crypto.twap".to_owned(),
        filter: json!({
            "symbol": market_symbol_to_polybolt_crypto_symbol(symbol),
            "window_seconds": CHAINLINK_TWAP_WINDOW_SECS,
            "provider": "chainlink",
        }),
    }
}

pub(crate) fn equity_price_subscription(symbol: &str) -> PolyBoltSubscription {
    PolyBoltSubscription {
        channel: "price.equity".to_owned(),
        filter: json!({
            "symbol": pyth_symbol(symbol),
            "provider": "pyth",
        }),
    }
}

pub(crate) fn parse_polybolt_frames(text: &str) -> Vec<PolyBoltFrame> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let values = match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Array(items)) => items,
        Ok(value) => vec![value],
        Err(_) => return Vec::new(),
    };
    let mut frames = Vec::with_capacity(values.len());
    for value in values {
        if value.get("op").is_some() {
            if let Ok(control) = serde_json::from_value::<PolyBoltControlFrame>(value) {
                frames.push(PolyBoltFrame::Control(control));
            }
        } else if value.get("channel").is_some() {
            if let Ok(envelope) = serde_json::from_value::<PolyBoltEnvelope>(value) {
                frames.push(PolyBoltFrame::Data(envelope));
            }
        }
    }
    frames
}

pub(crate) fn parse_crypto_twap_envelope(
    envelope: &PolyBoltEnvelope,
) -> Option<Vec<ChainlinkTwapPrice>> {
    if envelope.v != 1 || envelope.ts <= 0 || envelope.channel != "price.crypto.twap" {
        return None;
    }
    if envelope.snapshot {
        let batch: PolyBoltTwapSnapshotPayload =
            serde_json::from_value(envelope.payload.clone()).ok()?;
        if batch.window_seconds != CHAINLINK_TWAP_WINDOW_SECS
            || !batch.source.eq_ignore_ascii_case("chainlink")
        {
            return None;
        }
        return Some(
            batch
                .data
                .into_iter()
                .map(|point| {
                    let exact = prefer_full_accuracy_decimal(
                        point.value,
                        point.full_accuracy_value.as_deref(),
                    );
                    let full_accuracy_value = point
                        .full_accuracy_value
                        .unwrap_or_else(|| exact.to_string());
                    ChainlinkTwapPrice {
                        symbol: batch.symbol.clone(),
                        timestamp: point.timestamp,
                        value: exact,
                        full_accuracy_value,
                        window_seconds: batch.window_seconds,
                        source: Some(batch.source.clone()),
                    }
                })
                .collect(),
        );
    }
    parse_chainlink_twap_price(&envelope.payload).map(|price| vec![price])
}

pub(crate) fn parse_equity_price_envelope(
    envelope: &PolyBoltEnvelope,
) -> Option<Vec<EquityPriceTick>> {
    if envelope.v != 1 || envelope.ts <= 0 || envelope.channel != "price.equity" {
        return None;
    }
    if envelope.snapshot {
        let snapshot: PolyBoltEquitySnapshotPayload =
            serde_json::from_value(envelope.payload.clone()).ok()?;
        if snapshot
            .source
            .as_deref()
            .is_some_and(|source| !source.eq_ignore_ascii_case("pyth"))
        {
            return None;
        }
        return Some(
            snapshot
                .data
                .into_iter()
                .map(|point| {
                    let exact = prefer_full_accuracy_decimal(
                        point.value,
                        point.full_accuracy_value.as_deref(),
                    );
                    EquityPriceTick {
                        symbol: snapshot.symbol.clone(),
                        value: exact,
                        full_accuracy_value: point.full_accuracy_value,
                        timestamp: point.timestamp,
                        received_at: None,
                        is_carried_forward: false,
                        source: snapshot.source.clone(),
                        market_status: snapshot.market_status.clone(),
                    }
                })
                .collect(),
        );
    }
    let mut tick: EquityPriceTick = serde_json::from_value(envelope.payload.clone()).ok()?;
    if tick
        .source
        .as_deref()
        .is_some_and(|source| !source.eq_ignore_ascii_case("pyth"))
    {
        return None;
    }
    tick.value = prefer_full_accuracy_decimal(tick.value, tick.full_accuracy_value.as_deref());
    Some(vec![tick])
}

fn reference_price_update(snapshot: &ReferencePriceSnapshot) -> MarketUpdate {
    MarketUpdate::ReferencePrice {
        symbol: Arc::from(snapshot.key.symbol.as_str()),
        source: Arc::from(snapshot.key.source.as_str()),
        asset_class: Arc::from(snapshot.asset_class.as_str()),
        price: snapshot.value,
        full_accuracy_value: snapshot
            .full_accuracy_value
            .as_deref()
            .map(Arc::<str>::from),
        is_carried_forward: snapshot.is_carried_forward,
        received_at: Some(snapshot.received_at),
        ts: snapshot.source_timestamp,
    }
}

enum SessionControl {
    Continue,
    Stop,
}

enum AuthOutcome {
    Authed,
    RetryableFailure,
    CredentialFailure,
}

async fn authenticate_polybolt_stream<S, R>(
    write: &mut S,
    read: &mut R,
    credentials: &PolyBoltCredentials,
    label: &str,
) -> AuthOutcome
where
    S: futures::Sink<Message> + Unpin,
    S::Error: fmt::Display,
    R: futures::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let auth_payload = match polybolt_auth_payload(credentials, "auth-1") {
        Ok(payload) => payload,
        Err(error) => {
            warn!(label, error = %error, "Could not serialize PolyBolt auth request");
            return AuthOutcome::CredentialFailure;
        }
    };
    if let Err(error) = write.send(Message::Text(auth_payload.into())).await {
        warn!(label, error = %error, "PolyBolt auth send failed; reconnecting");
        return AuthOutcome::RetryableFailure;
    }

    let deadline = tokio::time::Instant::now() + AUTH_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            warn!(label, "PolyBolt auth handshake timed out; reconnecting");
            return AuthOutcome::RetryableFailure;
        }
        match tokio::time::timeout(remaining, read.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                for frame in parse_polybolt_frames(text.as_str()) {
                    if let PolyBoltFrame::Control(control) = frame {
                        match control.op.as_str() {
                            "authed" => return AuthOutcome::Authed,
                            "error" => {
                                let code = control.code.as_deref().unwrap_or("unknown");
                                warn!(
                                    label,
                                    code,
                                    status = control.status,
                                    rid = control.rid.as_deref(),
                                    "PolyBolt auth rejected"
                                );
                                return if matches!(code, "auth_invalid" | "auth_attempts" | "bad_op")
                                {
                                    AuthOutcome::CredentialFailure
                                } else {
                                    AuthOutcome::RetryableFailure
                                };
                            }
                            _ => {}
                        }
                    }
                }
            }
            Ok(Some(Ok(Message::Ping(bytes)))) => {
                if write.send(Message::Pong(bytes)).await.is_err() {
                    return AuthOutcome::RetryableFailure;
                }
            }
            Ok(Some(Ok(Message::Close(frame)))) => {
                let code = frame.as_ref().map(|close| u16::from(close.code));
                warn!(label, close_code = code, "PolyBolt closed during auth");
                return if matches!(code, Some(4001 | 1008)) {
                    AuthOutcome::CredentialFailure
                } else {
                    AuthOutcome::RetryableFailure
                };
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(error))) => {
                warn!(label, error = %error, "PolyBolt receive error during auth");
                return AuthOutcome::RetryableFailure;
            }
            Ok(None) => {
                warn!(label, "PolyBolt stream ended during auth");
                return AuthOutcome::RetryableFailure;
            }
            Err(_) => {
                warn!(label, "PolyBolt auth handshake timed out; reconnecting");
                return AuthOutcome::RetryableFailure;
            }
        }
    }
}

async fn run_polybolt_session<F, Fut>(
    endpoint: &str,
    credentials: &PolyBoltCredentials,
    subscriptions: &[PolyBoltSubscription],
    label: &str,
    mut on_envelope: F,
) where
    F: FnMut(PolyBoltEnvelope) -> Fut,
    Fut: std::future::Future<Output = SessionControl>,
{
    let mut backoff = INITIAL_RECONNECT_BACKOFF;
    loop {
        let stream = match connect_async(endpoint).await {
            Ok((stream, _)) => stream,
            Err(error) => {
                warn!(label, error = %error, "PolyBolt WebSocket connect failed; retrying");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                continue;
            }
        };
        let (mut write, mut read) = stream.split();
        match authenticate_polybolt_stream(&mut write, &mut read, credentials, label).await {
            AuthOutcome::Authed => {}
            AuthOutcome::RetryableFailure => {
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                continue;
            }
            AuthOutcome::CredentialFailure => {
                backoff = MAX_RECONNECT_BACKOFF;
                tokio::time::sleep(backoff).await;
                continue;
            }
        }

        let subscribe_payload = match serde_json::to_string(&PolyBoltSubscribeRequest {
            op: "subscribe",
            rid: "sub-1",
            subscriptions,
        }) {
            Ok(payload) => payload,
            Err(error) => {
                warn!(label, error = %error, "Could not serialize PolyBolt subscribe request");
                return;
            }
        };
        if let Err(error) = write.send(Message::Text(subscribe_payload.into())).await {
            warn!(label, error = %error, "PolyBolt subscribe send failed; reconnecting");
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
            continue;
        }
        backoff = INITIAL_RECONNECT_BACKOFF;

        let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        heartbeat.tick().await;
        let mut last_activity = Instant::now();
        let mut ping_seq = 0_u64;

        loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    if last_activity.elapsed() >= HEARTBEAT_TIMEOUT {
                        warn!(label, "PolyBolt heartbeat timeout; reconnecting");
                        break;
                    }
                    ping_seq = ping_seq.wrapping_add(1);
                    let rid = format!("ping-{ping_seq}");
                    let ping_json = serde_json::to_string(&PolyBoltPingRequest {
                        op: "ping",
                        rid: &rid,
                    })
                    .expect("ping request serializes");
                    if let Err(error) = write.send(Message::Text(ping_json.into())).await {
                        warn!(label, error = %error, "PolyBolt JSON ping send failed; reconnecting");
                        break;
                    }
                }
                frame = read.next() => {
                    match frame {
                        Some(Ok(Message::Text(text))) => {
                            last_activity = Instant::now();
                            let mut reconnect = false;
                            for parsed in parse_polybolt_frames(text.as_str()) {
                                match parsed {
                                    PolyBoltFrame::Control(control) => {
                                        if control.op == "error" {
                                            let code = control.code.as_deref().unwrap_or("unknown");
                                            warn!(
                                                label,
                                                code,
                                                status = control.status,
                                                channel = control.channel.as_deref(),
                                                rid = control.rid.as_deref(),
                                                "PolyBolt error frame received"
                                            );
                                            if matches!(code, "auth_required" | "auth_expired" | "auth_invalid") {
                                                reconnect = true;
                                                break;
                                            }
                                        }
                                    }
                                    PolyBoltFrame::Data(envelope) => {
                                        if let Some(dropped) = envelope.dropped.filter(|count| *count > 0) {
                                            warn!(
                                                label,
                                                channel = %envelope.channel,
                                                seq = envelope.seq,
                                                dropped,
                                                "PolyBolt reported dropped frames"
                                            );
                                        }
                                        if matches!(on_envelope(envelope).await, SessionControl::Stop) {
                                            return;
                                        }
                                    }
                                }
                            }
                            if reconnect {
                                break;
                            }
                        }
                        Some(Ok(Message::Ping(bytes))) => {
                            last_activity = Instant::now();
                            if write.send(Message::Pong(bytes)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {
                            last_activity = Instant::now();
                        }
                        Some(Ok(Message::Close(frame))) => {
                            let code = frame.as_ref().map(|close| u16::from(close.code));
                            warn!(label, close_code = code, "PolyBolt WebSocket closed; reconnecting");
                            if matches!(code, Some(4001 | 1008)) {
                                backoff = MAX_RECONNECT_BACKOFF;
                            }
                            break;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(error)) => {
                            warn!(label, error = %error, "PolyBolt WebSocket receive error; reconnecting");
                            break;
                        }
                        None => {
                            warn!(label, "PolyBolt WebSocket stream ended; reconnecting");
                            break;
                        }
                    }
                }
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
    }
}

/// Subscribe to Chainlink 60-second TWAP prices via Polymarket PolyBolt WebSocket.
pub fn spawn_chainlink_feed(
    tx: Arc<broadcast::Sender<MarketUpdate>>,
    reference_prices: ReferencePriceRegistry,
    symbols: Vec<String>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if symbols.is_empty() {
            info!("No crypto symbols configured; skipping PolyBolt Chainlink TWAP feed");
            return;
        }
        let credentials = match PolyBoltCredentials::from_env(true) {
            Ok(credentials) => credentials,
            Err(missing) => {
                warn!(
                    missing_env = ?missing,
                    "Skipping PolyBolt Chainlink TWAP feed because required credentials are unset"
                );
                return;
            }
        };

        let mut logged_chainlink_symbols = HashSet::new();
        let allowed_chainlink_symbols: HashSet<String> = symbols
            .iter()
            .map(|symbol| market_symbol_to_chainlink_symbol(symbol))
            .collect();
        let subscriptions: Vec<PolyBoltSubscription> = symbols
            .iter()
            .map(|symbol| crypto_twap_subscription(symbol))
            .collect();
        info!(
            symbols = ?allowed_chainlink_symbols,
            endpoint = POLYMARKET_POLYBOLT_WS_ENDPOINT,
            "Starting PolyBolt Chainlink 60-second TWAP price feed"
        );

        let mut price_count = 0_u64;
        run_polybolt_session(
            POLYMARKET_POLYBOLT_WS_ENDPOINT,
            &credentials,
            &subscriptions,
            "chainlink_twap_60",
            |envelope| {
                let tx = Arc::clone(&tx);
                let reference_prices = Arc::clone(&reference_prices);
                let allowed_chainlink_symbols = allowed_chainlink_symbols.clone();
                let points = parse_crypto_twap_envelope(&envelope).unwrap_or_default();
                let mut newly_logged = Vec::new();
                for point in &points {
                    let canonical = polybolt_crypto_symbol_to_chainlink_symbol(&point.symbol);
                    if allowed_chainlink_symbols.contains(&canonical)
                        && logged_chainlink_symbols.insert(canonical.clone())
                    {
                        newly_logged.push((canonical, point.value));
                    }
                }
                price_count = price_count.saturating_add(points.len() as u64);
                let current_count = price_count;
                let tracked_symbols = logged_chainlink_symbols.len();
                async move {
                    if points.is_empty() {
                        return SessionControl::Continue;
                    }
                    for chainlink_price in points {
                        let normalized =
                            polybolt_crypto_symbol_to_chainlink_symbol(&chainlink_price.symbol);
                        if !allowed_chainlink_symbols.contains(&normalized) {
                            continue;
                        }
                        #[expect(
                            clippy::disallowed_methods,
                            reason = "live PolyBolt Chainlink feed stamps fallback/receive wall clock"
                        )]
                        let (ts, received_at) = (
                            DateTime::from_timestamp_millis(chainlink_price.timestamp)
                                .unwrap_or_else(Utc::now),
                            Utc::now(),
                        );

                        upsert_reference_price(
                            &reference_prices,
                            ReferencePriceSnapshot {
                                key: ReferencePriceKey {
                                    source: ReferencePriceSource::Chainlink,
                                    symbol: normalized.clone(),
                                },
                                asset_class: ReferenceAssetClass::Crypto,
                                value: chainlink_price.value,
                                full_accuracy_value: Some(
                                    chainlink_price.full_accuracy_value.clone(),
                                ),
                                source_timestamp: ts,
                                received_at,
                                is_carried_forward: false,
                            },
                        )
                        .await;

                        let update = MarketUpdate::ReferencePrice {
                            symbol: Arc::from(normalized.as_str()),
                            source: Arc::from(ReferencePriceSource::Chainlink.as_str()),
                            asset_class: Arc::from(ReferenceAssetClass::Crypto.as_str()),
                            price: chainlink_price.value,
                            full_accuracy_value: Some(Arc::from(
                                chainlink_price.full_accuracy_value.as_str(),
                            )),
                            is_carried_forward: false,
                            received_at: Some(received_at),
                            ts,
                        };
                        if tx.send(update).is_err() {
                            warn!("Broadcast channel closed; stopping PolyBolt Chainlink feed");
                            return SessionControl::Stop;
                        }
                    }
                    for (symbol, price) in newly_logged {
                        info!(
                            symbol = %symbol,
                            price = %price,
                            receivers = tx.receiver_count(),
                            "First PolyBolt Chainlink TWAP price received and cached"
                        );
                    }
                    if current_count > 0 && current_count.is_multiple_of(100) {
                        debug!(
                            prices = current_count,
                            tracked_symbols,
                            receivers = tx.receiver_count(),
                            "PolyBolt Chainlink prices cached"
                        );
                    }
                    SessionControl::Continue
                }
            },
        )
        .await;
    })
}

/// Subscribe to optional PolyBolt Pyth reference-price streams.
pub fn spawn_pyth_reference_feed(
    tx: Arc<broadcast::Sender<MarketUpdate>>,
    reference_prices: ReferencePriceRegistry,
    symbols: Vec<String>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if symbols.is_empty() {
            info!("No Pyth symbols configured; skipping PolyBolt price.equity feed");
            return;
        }
        let credentials = match PolyBoltCredentials::from_env(false) {
            Ok(credentials) => credentials,
            Err(missing) => {
                warn!(
                    missing_env = ?missing,
                    "Skipping PolyBolt Pyth reference feed because required CLOB credentials are unset"
                );
                return;
            }
        };

        let mut join_set = JoinSet::new();
        for (chunk_index, chunk) in symbols
            .chunks(POLYBOLT_MAX_SUBSCRIPTIONS_PER_CONN)
            .enumerate()
        {
            let tx = Arc::clone(&tx);
            let registry = Arc::clone(&reference_prices);
            let credentials = credentials.clone();
            let chunk_symbols = chunk.to_vec();
            join_set.spawn(async move {
                run_pyth_reference_worker(tx, registry, credentials, chunk_symbols, chunk_index)
                    .await;
            });
        }
        while let Some(result) = join_set.join_next().await {
            if let Err(error) = result {
                warn!(error = %error, "A PolyBolt Pyth reference-price worker exited");
            }
        }
    })
}

async fn run_pyth_reference_worker(
    tx: Arc<broadcast::Sender<MarketUpdate>>,
    registry: ReferencePriceRegistry,
    credentials: PolyBoltCredentials,
    subscribe_symbols: Vec<String>,
    chunk_index: usize,
) {
    let asset_classes: HashMap<String, ReferenceAssetClass> = subscribe_symbols
        .iter()
        .map(|symbol| (pyth_symbol(symbol), infer_pyth_asset_class(symbol)))
        .collect();
    let subscriptions: Vec<PolyBoltSubscription> = subscribe_symbols
        .iter()
        .map(|symbol| equity_price_subscription(symbol))
        .collect();
    let label = format!("polybolt_pyth_{chunk_index}");
    let mut message_count = 0_u64;

    run_polybolt_session(
        POLYMARKET_POLYBOLT_WS_ENDPOINT,
        &credentials,
        &subscriptions,
        &label,
        |envelope| {
            let tx = Arc::clone(&tx);
            let registry = Arc::clone(&registry);
            let asset_classes = asset_classes.clone();
            message_count = message_count.saturating_add(1);
            let current_count = message_count;
            async move {
                let Some(ticks) = parse_equity_price_envelope(&envelope) else {
                    return SessionControl::Continue;
                };
                for tick in ticks {
                    let normalized = normalize_reference_symbol(&tick.symbol);
                    let asset_class = asset_classes
                        .get(&normalized)
                        .copied()
                        .unwrap_or_else(|| infer_pyth_asset_class(&normalized));
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "live PolyBolt Pyth feed stamps fallback/receive wall clock"
                    )]
                    let (source_timestamp, received_at) = (
                        DateTime::from_timestamp_millis(tick.timestamp).unwrap_or_else(Utc::now),
                        tick.received_at
                            .and_then(DateTime::from_timestamp_millis)
                            .unwrap_or_else(Utc::now),
                    );
                    let snapshot = ReferencePriceSnapshot {
                        key: ReferencePriceKey {
                            source: ReferencePriceSource::Pyth,
                            symbol: normalized.clone(),
                        },
                        asset_class,
                        value: tick.value,
                        full_accuracy_value: tick.full_accuracy_value,
                        source_timestamp,
                        received_at,
                        is_carried_forward: tick.is_carried_forward,
                    };
                    upsert_reference_price(&registry, snapshot.clone()).await;
                    if tx.send(reference_price_update(&snapshot)).is_err() {
                        return SessionControl::Stop;
                    }
                    if current_count == 1 || current_count.is_multiple_of(100) {
                        info!(
                            symbol = %normalized,
                            source = %ReferencePriceSource::Pyth.as_str(),
                            asset_class = %asset_class.as_str(),
                            carried_forward = snapshot.is_carried_forward,
                            market_status = tick.market_status.as_deref(),
                            count = current_count,
                            "PolyBolt Pyth reference prices captured"
                        );
                    }
                }
                SessionControl::Continue
            }
        },
    )
    .await;
}
