//! Polymarket RTDS WebSocket feeds for Chainlink 60-second TWAP and Pyth reference prices.
//!
//! Connects directly to `wss://ws-live-data.polymarket.com` over `tokio-tungstenite`
//! with a 15s PING / 45s PONG heartbeat watchdog and bounded exponential reconnect backoff.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

use super::reference_prices::{
    infer_pyth_asset_class, normalize_reference_symbol, parse_chainlink_twap_price, pyth_symbol,
    upsert_reference_price, ReferenceAssetClass, ReferencePriceKey, ReferencePriceRegistry,
    ReferencePriceSnapshot, ReferencePriceSource,
};
use super::types::MarketUpdate;

const POLYMARKET_RTDS_WS_ENDPOINT: &str = "wss://ws-live-data.polymarket.com";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(45);
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_secs(1);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize)]
struct RtdsSubscribeRequest {
    action: &'static str,
    subscriptions: Vec<RtdsSubscription>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RtdsSubscription {
    pub(crate) topic: String,
    #[serde(rename = "type")]
    pub(crate) msg_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) filters: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RtdsMessage {
    pub(crate) topic: String,
    #[serde(rename = "type")]
    pub(crate) msg_type: String,
    pub(crate) timestamp: i64,
    pub(crate) payload: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct EquityPriceTick {
    #[serde(default)]
    pub(crate) symbol: String,
    pub(crate) value: Decimal,
    pub(crate) full_accuracy_value: Option<String>,
    pub(crate) timestamp: i64,
    pub(crate) received_at: Option<i64>,
    #[serde(default)]
    pub(crate) is_carried_forward: bool,
}

#[derive(Debug, Deserialize)]
struct EquityPriceSnapshotPayload {
    symbol: String,
    data: Vec<EquityPriceTick>,
}

pub(crate) fn parse_rtds_messages(text: &str) -> Vec<RtdsMessage> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<RtdsMessage>>(trimmed).unwrap_or_default()
    } else {
        serde_json::from_str::<RtdsMessage>(trimmed)
            .map(|message| vec![message])
            .unwrap_or_default()
    }
}

pub(crate) fn equity_price_subscription(symbol: &str) -> RtdsSubscription {
    RtdsSubscription {
        topic: "equity_prices".to_owned(),
        msg_type: "*".to_owned(),
        filters: Some(serde_json::json!({"symbol": symbol}).to_string()),
    }
}

pub(crate) fn parse_equity_price_payload(value: &Value) -> Option<Vec<EquityPriceTick>> {
    if value.get("topic")?.as_str()? != "equity_prices" {
        return None;
    }
    let message_type = value.get("type")?.as_str()?;
    let payload = value.get("payload")?.clone();
    if matches!(message_type, "subscribe" | "snapshot") {
        let snapshot: EquityPriceSnapshotPayload = serde_json::from_value(payload).ok()?;
        return Some(
            snapshot
                .data
                .into_iter()
                .map(|mut point| {
                    point.symbol.clone_from(&snapshot.symbol);
                    point
                })
                .collect(),
        );
    }
    if message_type == "update" {
        return serde_json::from_value(payload).ok().map(|tick| vec![tick]);
    }
    None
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

async fn run_rtds_session<F, Fut>(
    endpoint: &str,
    subscription: &RtdsSubscription,
    label: &str,
    mut on_message: F,
) where
    F: FnMut(RtdsMessage) -> Fut,
    Fut: std::future::Future<Output = SessionControl>,
{
    let mut backoff = INITIAL_RECONNECT_BACKOFF;
    loop {
        let stream = match connect_async(endpoint).await {
            Ok((stream, _)) => stream,
            Err(error) => {
                warn!(label, error = %error, "RTDS WebSocket connect failed; retrying");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                continue;
            }
        };
        let (mut write, mut read) = stream.split();
        let request = RtdsSubscribeRequest {
            action: "subscribe",
            subscriptions: vec![subscription.clone()],
        };
        let payload = match serde_json::to_string(&request) {
            Ok(payload) => payload,
            Err(error) => {
                warn!(label, error = %error, "Could not serialize RTDS subscribe request");
                return;
            }
        };
        if let Err(error) = write.send(Message::Text(payload.into())).await {
            warn!(label, error = %error, "RTDS subscribe send failed; reconnecting");
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
            continue;
        }
        backoff = INITIAL_RECONNECT_BACKOFF;

        let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        heartbeat.tick().await;
        let mut last_activity = Instant::now();

        loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    if last_activity.elapsed() >= HEARTBEAT_TIMEOUT {
                        warn!(label, "RTDS heartbeat timeout; reconnecting");
                        break;
                    }
                    if let Err(error) = write.send(Message::Text("PING".into())).await {
                        warn!(label, error = %error, "RTDS PING send failed; reconnecting");
                        break;
                    }
                }
                frame = read.next() => {
                    match frame {
                        Some(Ok(Message::Text(text))) => {
                            last_activity = Instant::now();
                            if text.as_str() == "PONG" {
                                continue;
                            }
                            for message in parse_rtds_messages(text.as_str()) {
                                let matches_topic = message.topic == subscription.topic;
                                let matches_type = subscription.msg_type == "*"
                                    || message.msg_type == subscription.msg_type;
                                if matches_topic
                                    && matches_type
                                    && matches!(on_message(message).await, SessionControl::Stop)
                                {
                                    return;
                                }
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
                        Some(Ok(Message::Close(_))) | None => {
                            warn!(label, "RTDS WebSocket closed; reconnecting");
                            break;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(error)) => {
                            warn!(label, error = %error, "RTDS WebSocket receive error; reconnecting");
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

/// Subscribe to Chainlink 60-second TWAP prices via Polymarket RTDS WebSocket.
pub fn spawn_chainlink_feed(
    tx: Arc<broadcast::Sender<MarketUpdate>>,
    reference_prices: ReferencePriceRegistry,
    symbols: Vec<String>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut logged_chainlink_symbols = HashSet::new();
        let symbols_chainlink: Vec<String> = symbols
            .iter()
            .map(|symbol| {
                let base = symbol.trim_end_matches("USDT").to_lowercase();
                format!("{base}/usd")
            })
            .collect();
        info!(symbols = ?symbols_chainlink, "Starting RTDS Chainlink price feed");

        let subscription = RtdsSubscription {
            topic: "crypto_prices_twap_sixty".to_owned(),
            msg_type: "update".to_owned(),
            filters: None,
        };
        let mut price_count = 0_u64;

        run_rtds_session(
            POLYMARKET_RTDS_WS_ENDPOINT,
            &subscription,
            "chainlink_twap_60",
            |message| {
                let tx = Arc::clone(&tx);
                let reference_prices = Arc::clone(&reference_prices);
                let symbols_chainlink = symbols_chainlink.clone();
                let should_log_new = message
                    .payload
                    .get("symbol")
                    .and_then(Value::as_str)
                    .map(|symbol| logged_chainlink_symbols.insert(symbol.to_owned()))
                    .unwrap_or(false);
                price_count += 1;
                let current_count = price_count;
                let tracked_symbols = logged_chainlink_symbols.len();
                async move {
                    let Some(chainlink_price) = parse_chainlink_twap_price(&message.payload) else {
                        warn!(topic = %message.topic, "Invalid Chainlink 60-second TWAP payload");
                        return SessionControl::Continue;
                    };
                    if !symbols_chainlink.contains(&chainlink_price.symbol) {
                        return SessionControl::Continue;
                    }
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "live RTDS Chainlink feed stamps fallback/receive wall clock"
                    )]
                    let (ts, received_at) = (
                        DateTime::from_timestamp_millis(chainlink_price.timestamp)
                            .unwrap_or_else(Utc::now),
                        Utc::now(),
                    );
                    let normalized = normalize_reference_symbol(&chainlink_price.symbol);

                    upsert_reference_price(
                        &reference_prices,
                        ReferencePriceSnapshot {
                            key: ReferencePriceKey {
                                source: ReferencePriceSource::Chainlink,
                                symbol: normalized.clone(),
                            },
                            asset_class: ReferenceAssetClass::Crypto,
                            value: chainlink_price.value,
                            full_accuracy_value: Some(chainlink_price.full_accuracy_value.clone()),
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
                        warn!("Broadcast channel closed; stopping RTDS Chainlink feed");
                        return SessionControl::Stop;
                    }
                    if should_log_new {
                        info!(
                            symbol = %chainlink_price.symbol,
                            price = %chainlink_price.value,
                            receivers = tx.receiver_count(),
                            "First Chainlink price received and cached"
                        );
                    } else if current_count.is_multiple_of(100) {
                        debug!(
                            prices = current_count,
                            tracked_symbols,
                            receivers = tx.receiver_count(),
                            "Chainlink prices cached"
                        );
                    }
                    SessionControl::Continue
                }
            },
        )
        .await;
    })
}

/// Subscribe to optional RTDS Pyth reference-price streams.
pub fn spawn_pyth_reference_feed(
    tx: Arc<broadcast::Sender<MarketUpdate>>,
    reference_prices: ReferencePriceRegistry,
    symbols: Vec<String>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if symbols.is_empty() {
            info!("No Pyth symbols configured; skipping equity_prices feed");
            return;
        }
        let mut join_set = JoinSet::new();
        for subscribe_symbol in symbols {
            let tx = Arc::clone(&tx);
            let registry = Arc::clone(&reference_prices);
            join_set.spawn(async move {
                run_pyth_reference_worker(tx, registry, subscribe_symbol).await;
            });
        }
        while let Some(result) = join_set.join_next().await {
            if let Err(error) = result {
                warn!(error = %error, "A Pyth reference-price worker exited");
            }
        }
    })
}

async fn run_pyth_reference_worker(
    tx: Arc<broadcast::Sender<MarketUpdate>>,
    registry: ReferencePriceRegistry,
    subscribe_symbol: String,
) {
    let normalized_symbol = pyth_symbol(&subscribe_symbol);
    let asset_class = infer_pyth_asset_class(&subscribe_symbol);
    let subscription = equity_price_subscription(&subscribe_symbol);
    let mut message_count = 0_u64;

    run_rtds_session(
        POLYMARKET_RTDS_WS_ENDPOINT,
        &subscription,
        &subscribe_symbol,
        |message| {
            let tx = Arc::clone(&tx);
            let registry = Arc::clone(&registry);
            let normalized_symbol = normalized_symbol.clone();
            let envelope = serde_json::json!({
                "topic": message.topic,
                "type": message.msg_type,
                "timestamp": message.timestamp,
                "payload": message.payload,
            });
            message_count += 1;
            let current_count = message_count;
            async move {
                let Some(ticks) = parse_equity_price_payload(&envelope) else {
                    return SessionControl::Continue;
                };
                for tick in ticks {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "live RTDS Pyth feed stamps fallback/receive wall clock"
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
                            symbol: normalize_reference_symbol(&tick.symbol),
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
                            symbol = %normalized_symbol,
                            source = %ReferencePriceSource::Pyth.as_str(),
                            asset_class = %asset_class.as_str(),
                            carried_forward = snapshot.is_carried_forward,
                            count = current_count,
                            "Pyth reference prices captured"
                        );
                    }
                }
                SessionControl::Continue
            }
        },
    )
    .await;
}
