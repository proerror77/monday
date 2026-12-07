//! Shared WebSocket order request/response correlation transport for CEX
//! execution adapters (Binance WS API, Bybit WS Trade API).

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use hft_core::{HftError, HftResult};
use serde_json::Value;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};

pub type WsOrderSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Outcome and monotonic userspace/wire timing boundaries of one WS order attempt.
#[derive(Debug)]
pub struct WsOrderAttempt {
    pub outcome: HftResult<Value>,
    pub write_started_mono_us: Option<u64>,
    pub write_returned_mono_us: Option<u64>,
    pub decoded_response_mono_us: Option<u64>,
}

/// Venue-specific post-connect handshake (e.g., Bybit WS Trade `auth` frame).
#[async_trait]
pub trait WsOrderHandshake: Send + Sync + 'static {
    async fn on_connect(&self, socket: &mut WsOrderSocket) -> HftResult<()>;
}

/// No-op handshake for venues that authenticate per-request (e.g., Binance WS API).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopWsOrderHandshake;

#[async_trait]
impl WsOrderHandshake for NoopWsOrderHandshake {
    async fn on_connect(&self, _socket: &mut WsOrderSocket) -> HftResult<()> {
        Ok(())
    }
}

/// Configuration for [`WsOrderTransport`].
#[derive(Debug, Clone)]
pub struct WsOrderTransportConfig {
    pub venue_label: &'static str,
    pub correlation_field: &'static str,
    pub url: String,
    pub timeout: Duration,
    /// Optional periodic text heartbeat `(interval, payload_text)`.
    pub heartbeat: Option<(Duration, String)>,
}

struct Command {
    id: String,
    payload: Value,
    deadline: Instant,
    reply: oneshot::Sender<HftResult<WsOrderAttempt>>,
}

/// Reconnecting WebSocket request/response transport with strict deadline
/// enforcement and monotonic boundary timestamps.
#[derive(Clone)]
pub struct WsOrderTransport {
    venue_label: &'static str,
    tx: mpsc::Sender<Command>,
    timeout: Duration,
}

impl WsOrderTransport {
    pub async fn connect<H: WsOrderHandshake>(
        config: WsOrderTransportConfig,
        handshake: H,
    ) -> HftResult<Self> {
        let socket = connect_socket(&config, &handshake).await?;
        let venue_label = config.venue_label;
        let timeout = config.timeout;
        let (tx, rx) = mpsc::channel(1024);
        tokio::spawn(run(config, handshake, socket, rx));
        Ok(Self {
            venue_label,
            tx,
            timeout,
        })
    }

    pub async fn submit(&self, id: String, payload: Value) -> HftResult<WsOrderAttempt> {
        let (reply, response) = oneshot::channel();
        let deadline = Instant::now() + self.timeout;
        let venue = self.venue_label;
        tokio::time::timeout_at(
            deadline,
            self.tx.send(Command {
                id,
                payload,
                deadline,
                reply,
            }),
        )
        .await
        .map_err(|_| HftError::Timeout(format!("{venue} WS order expired before queueing")))?
        .map_err(|_| HftError::Network(format!("{venue} WS order channel stopped")))?;
        tokio::time::timeout_at(deadline + Duration::from_secs(1), response)
            .await
            .map_err(|_| HftError::Timeout(format!("{venue} WS order response timed out")))?
            .map_err(|_| HftError::Network(format!("{venue} WS order response dropped")))?
    }
}

async fn connect_socket<H: WsOrderHandshake>(
    config: &WsOrderTransportConfig,
    handshake: &H,
) -> HftResult<WsOrderSocket> {
    let venue = config.venue_label;
    let (mut socket, _) = tokio_tungstenite::connect_async(&config.url)
        .await
        .map_err(|error| HftError::Network(format!("{venue} WS order connect: {error}")))?;
    integration::ws::set_ws_tcp_nodelay(socket.get_ref(), true)
        .map_err(|error| HftError::Network(format!("{venue} WS order TCP_NODELAY: {error}")))?;
    handshake.on_connect(&mut socket).await?;
    Ok(socket)
}

async fn run<H: WsOrderHandshake>(
    config: WsOrderTransportConfig,
    handshake: H,
    initial: WsOrderSocket,
    mut rx: mpsc::Receiver<Command>,
) {
    let mut socket = Some(initial);
    let mut backoff = Duration::from_millis(100);
    let mut heartbeat = config.heartbeat.as_ref().map(|(interval, payload)| {
        let mut ticker = tokio::time::interval(*interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        (ticker, payload.clone())
    });
    if let Some((ref mut ticker, _)) = heartbeat {
        ticker.tick().await;
    }

    loop {
        if socket.is_none() {
            match connect_socket(&config, &handshake).await {
                Ok(connected) => {
                    socket = Some(connected);
                    backoff = Duration::from_millis(100);
                }
                Err(error) => {
                    tracing::warn!(venue = config.venue_label, %error, "WS order reconnect failed");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
            }
        }

        let ws = socket.as_mut().expect("socket checked above");
        let venue = config.venue_label;
        let correlation_field = config.correlation_field;
        tokio::select! {
            command = rx.recv() => {
                let Some(command) = command else { return; };
                let remaining = command.deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = command.reply.send(Err(HftError::Timeout(format!(
                        "{venue} WS order expired before send"
                    ))));
                    continue;
                }
                let result = send_request(
                    ws,
                    venue,
                    correlation_field,
                    &command.id,
                    command.payload,
                    remaining,
                )
                .await;
                if result.outcome.is_err() {
                    socket = None;
                }
                let _ = command.reply.send(Ok(result));
            }
            payload = next_heartbeat(&mut heartbeat) => {
                if ws.send(Message::Text(payload.into())).await.is_err() {
                    socket = None;
                }
            }
            message = ws.next() => {
                match message {
                    Some(Ok(Message::Ping(payload))) => {
                        if ws.send(Message::Pong(payload)).await.is_err() {
                            socket = None;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => socket = None,
                    _ => {}
                }
            }
        }
    }
}

async fn next_heartbeat(heartbeat: &mut Option<(tokio::time::Interval, String)>) -> String {
    match heartbeat {
        Some((ticker, payload)) => {
            ticker.tick().await;
            payload.clone()
        }
        None => std::future::pending().await,
    }
}

async fn send_request(
    socket: &mut WsOrderSocket,
    venue: &'static str,
    correlation_field: &'static str,
    id: &str,
    payload: Value,
    timeout: Duration,
) -> WsOrderAttempt {
    let message = Message::Text(payload.to_string().into());
    let write_started_mono_us = hft_core::monotonic_micros();
    if let Err(error) = socket.send(message).await {
        return WsOrderAttempt {
            outcome: Err(HftError::Network(format!(
                "{venue} WS order send outcome unknown: {error}"
            ))),
            write_started_mono_us: Some(write_started_mono_us),
            write_returned_mono_us: None,
            decoded_response_mono_us: None,
        };
    }
    let write_returned_mono_us = hft_core::monotonic_micros();

    let response = tokio::time::timeout(timeout, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    let value: Value = match serde_json::from_str(&text) {
                        Ok(value) => value,
                        Err(error) => {
                            return (Err(HftError::Serialization(error.to_string())), None)
                        }
                    };
                    if value.get(correlation_field).and_then(Value::as_str) == Some(id) {
                        let response_received_mono_us = hft_core::monotonic_micros();
                        return (Ok(value), Some(response_received_mono_us));
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    if let Err(error) = socket.send(Message::Pong(payload)).await {
                        return (Err(HftError::Network(error.to_string())), None);
                    }
                }
                Some(Ok(Message::Close(_))) | None => {
                    return (
                        Err(HftError::Network(format!(
                            "{venue} WS order closed with outcome unknown"
                        ))),
                        None,
                    );
                }
                Some(Err(error)) => {
                    return (
                        Err(HftError::Network(format!(
                            "{venue} WS order read outcome unknown: {error}"
                        ))),
                        None,
                    );
                }
                _ => {}
            }
        }
    })
    .await;
    let (outcome, decoded_response_mono_us) = response.unwrap_or_else(|_| {
        (
            Err(HftError::Timeout(format!(
                "{venue} WS order outcome unknown"
            ))),
            None,
        )
    });
    WsOrderAttempt {
        outcome,
        write_started_mono_us: Some(write_started_mono_us),
        write_returned_mono_us: Some(write_returned_mono_us),
        decoded_response_mono_us,
    }
}
