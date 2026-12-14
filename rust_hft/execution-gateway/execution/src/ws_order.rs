//! Shared pipelined WebSocket order request/response correlation transport for CEX
//! execution adapters (Binance Spot/USD-M WS API, Bybit WS Trade API).
//!
//! Multiple orders and cancellations may be in flight concurrently on the same TCP/TLS
//! connection without head-of-line blocking, correlated by `correlation_field` (`"id"` or
//! `"reqId"`). Transport failures fail all in-flight requests closed as `outcome unknown`
//! without retrying.

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use hft_core::{HftError, HftResult};
use serde_json::Value;
use std::collections::HashMap;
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

/// Venue-specific post-connect handshake (e.g., Bybit WS Trade `auth`, Binance `session.logon`).
#[async_trait]
pub trait WsOrderHandshake: Send + Sync + 'static {
    async fn on_connect(&self, socket: &mut WsOrderSocket) -> HftResult<()>;
}

/// No-op handshake for venues that authenticate per-request (e.g., Binance HMAC WS API).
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
    raw_payload: String,
    deadline: Instant,
    reply: oneshot::Sender<HftResult<WsOrderAttempt>>,
}

struct InFlightRequest {
    deadline: Instant,
    write_started_mono_us: u64,
    write_returned_mono_us: u64,
    reply: oneshot::Sender<HftResult<WsOrderAttempt>>,
}

/// Pipelined, reconnecting WebSocket request/response transport with concurrent
/// correlation, strict per-request deadlines, and monotonic boundary timestamps.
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
        self.submit_raw(id, payload.to_string()).await
    }

    /// Submits a pre-serialized JSON request frame without allocating a `serde_json::Value` tree.
    pub async fn submit_raw(&self, id: String, raw_payload: String) -> HftResult<WsOrderAttempt> {
        let (reply, response) = oneshot::channel();
        let deadline = Instant::now() + self.timeout;
        let venue = self.venue_label;
        tokio::time::timeout_at(
            deadline,
            self.tx.send(Command {
                id,
                raw_payload,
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

fn fail_all_in_flight(
    in_flight: &mut HashMap<String, InFlightRequest>,
    make_error: impl Fn() -> HftError,
) {
    for (_, pending) in in_flight.drain() {
        let _ = pending.reply.send(Ok(WsOrderAttempt {
            outcome: Err(make_error()),
            write_started_mono_us: Some(pending.write_started_mono_us),
            write_returned_mono_us: Some(pending.write_returned_mono_us),
            decoded_response_mono_us: None,
        }));
    }
}

async fn next_in_flight_deadline(in_flight: &HashMap<String, InFlightRequest>) {
    match in_flight.values().map(|req| req.deadline).min() {
        Some(earliest) => tokio::time::sleep_until(earliest).await,
        None => std::future::pending().await,
    }
}

fn expire_due_in_flight(
    in_flight: &mut HashMap<String, InFlightRequest>,
    venue: &'static str,
) -> usize {
    let now = Instant::now();
    let expired_ids: Vec<String> = in_flight
        .iter()
        .filter(|(_, req)| req.deadline <= now)
        .map(|(id, _)| id.clone())
        .collect();
    let mut expired_count = 0usize;
    for id in expired_ids {
        if let Some(pending) = in_flight.remove(&id) {
            expired_count += 1;
            let _ = pending.reply.send(Ok(WsOrderAttempt {
                outcome: Err(HftError::Timeout(format!(
                    "{venue} WS order outcome unknown"
                ))),
                write_started_mono_us: Some(pending.write_started_mono_us),
                write_returned_mono_us: Some(pending.write_returned_mono_us),
                decoded_response_mono_us: None,
            }));
        }
    }
    expired_count
}

const MAX_CONSECUTIVE_TIMEOUTS_BEFORE_RECONNECT: u32 = 2;

async fn run<H: WsOrderHandshake>(
    config: WsOrderTransportConfig,
    handshake: H,
    initial: WsOrderSocket,
    mut rx: mpsc::Receiver<Command>,
) {
    let mut socket = Some(initial);
    let mut in_flight: HashMap<String, InFlightRequest> = HashMap::with_capacity(64);
    let mut consecutive_timeouts: u32 = 0;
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
            debug_assert!(
                in_flight.is_empty(),
                "all in-flight requests must be failed closed before reconnecting"
            );
            match connect_socket(&config, &handshake).await {
                Ok(connected) => {
                    socket = Some(connected);
                    consecutive_timeouts = 0;
                    backoff = Duration::from_millis(100);
                }
                Err(error) => {
                    tracing::warn!(venue = config.venue_label, %error, "WS order reconnect failed");
                    let sleep = tokio::time::sleep(backoff);
                    tokio::pin!(sleep);
                    loop {
                        tokio::select! {
                            () = &mut sleep => break,
                            command = rx.recv() => {
                                let Some(command) = command else { return; };
                                let _ = command.reply.send(Err(HftError::Network(format!(
                                    "{} WS order disconnected before send: {error}",
                                    config.venue_label
                                ))));
                            }
                        }
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
            }
        }

        let ws = socket.as_mut().expect("socket checked above");
        let venue = config.venue_label;
        let correlation_field = config.correlation_field;
        let mut disconnect_reason: Option<Box<dyn Fn() -> HftError + Send>> = None;

        tokio::select! {
            command = rx.recv() => {
                let Some(command) = command else {
                    fail_all_in_flight(&mut in_flight, || {
                        HftError::Network(format!("{venue} WS order channel closed with outcome unknown"))
                    });
                    return;
                };
                if command.deadline <= Instant::now() {
                    let _ = command.reply.send(Err(HftError::Timeout(format!(
                        "{venue} WS order expired before send"
                    ))));
                    continue;
                }
                if in_flight.contains_key(&command.id) {
                    let _ = command.reply.send(Err(HftError::InvalidOrder(format!(
                        "{venue} WS order duplicate in-flight correlation id: {}",
                        command.id
                    ))));
                    continue;
                }
                let write_started_mono_us = hft_core::monotonic_micros();
                match ws.send(Message::Text(command.raw_payload.into())).await {
                    Ok(()) => {
                        let write_returned_mono_us = hft_core::monotonic_micros();
                        in_flight.insert(
                            command.id,
                            InFlightRequest {
                                deadline: command.deadline,
                                write_started_mono_us,
                                write_returned_mono_us,
                                reply: command.reply,
                            },
                        );
                    }
                    Err(error) => {
                        let err_msg = error.to_string();
                        let _ = command.reply.send(Ok(WsOrderAttempt {
                            outcome: Err(HftError::Network(format!(
                                "{venue} WS order send outcome unknown: {err_msg}"
                            ))),
                            write_started_mono_us: Some(write_started_mono_us),
                            write_returned_mono_us: None,
                            decoded_response_mono_us: None,
                        }));
                        disconnect_reason = Some(Box::new(move || {
                            HftError::Network(format!(
                                "{venue} WS order closed after send failure with outcome unknown: {err_msg}"
                            ))
                        }));
                    }
                }
            }
            () = next_in_flight_deadline(&in_flight) => {
                let expired = expire_due_in_flight(&mut in_flight, venue);
                if expired > 0 {
                    consecutive_timeouts = consecutive_timeouts.saturating_add(expired as u32);
                    // Reconnect silently unresponsive / half-open sockets once no healthy
                    // concurrent requests remain in flight or back-to-back timeouts accumulate
                    // with zero intervening peer frames.
                    if in_flight.is_empty()
                        || consecutive_timeouts >= MAX_CONSECUTIVE_TIMEOUTS_BEFORE_RECONNECT
                    {
                        disconnect_reason = Some(Box::new(move || {
                            HftError::Timeout(format!(
                                "{venue} WS order connection unresponsive; reconnecting with outcome unknown"
                            ))
                        }));
                    }
                }
            }
            payload = next_heartbeat(&mut heartbeat) => {
                if let Err(error) = ws.send(Message::Text(payload.into())).await {
                    let err_msg = error.to_string();
                    disconnect_reason = Some(Box::new(move || {
                        HftError::Network(format!(
                            "{venue} WS order heartbeat failed with outcome unknown: {err_msg}"
                        ))
                    }));
                }
            }
            message = ws.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        consecutive_timeouts = 0;
                        match serde_json::from_str::<Value>(&text) {
                            Ok(value) => {
                                if let Some(id) = value.get(correlation_field).and_then(Value::as_str) {
                                    if let Some(pending) = in_flight.remove(id) {
                                        let response_received_mono_us = hft_core::monotonic_micros();
                                        let _ = pending.reply.send(Ok(WsOrderAttempt {
                                            outcome: Ok(value),
                                            write_started_mono_us: Some(pending.write_started_mono_us),
                                            write_returned_mono_us: Some(pending.write_returned_mono_us),
                                            decoded_response_mono_us: Some(response_received_mono_us),
                                        }));
                                    }
                                }
                            }
                            Err(error) => {
                                let err_msg = error.to_string();
                                disconnect_reason = Some(Box::new(move || {
                                    HftError::Serialization(err_msg.clone())
                                }));
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        consecutive_timeouts = 0;
                        if let Err(error) = ws.send(Message::Pong(payload)).await {
                            let err_msg = error.to_string();
                            disconnect_reason = Some(Box::new(move || {
                                HftError::Network(format!(
                                    "{venue} WS order pong failed with outcome unknown: {err_msg}"
                                ))
                            }));
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        consecutive_timeouts = 0;
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        disconnect_reason = Some(Box::new(move || {
                            HftError::Network(format!(
                                "{venue} WS order closed with outcome unknown"
                            ))
                        }));
                    }
                    Some(Err(error)) => {
                        let err_msg = error.to_string();
                        disconnect_reason = Some(Box::new(move || {
                            HftError::Network(format!(
                                "{venue} WS order read outcome unknown: {err_msg}"
                            ))
                        }));
                    }
                    _ => {}
                }
            }
        }

        if let Some(make_error) = disconnect_reason {
            fail_all_in_flight(&mut in_flight, make_error);
            consecutive_timeouts = 0;
            socket = None;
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    #[tokio::test]
    async fn pipelined_requests_complete_out_of_order_without_head_of_line_blocking() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();

            // Read BOTH requests before answering either — proves the client did not block on A.
            let Message::Text(req1_text) = socket.next().await.unwrap().unwrap() else {
                panic!("expected text frame for req1");
            };
            let Message::Text(req2_text) = socket.next().await.unwrap().unwrap() else {
                panic!("expected text frame for req2");
            };
            let req1: Value = serde_json::from_str(&req1_text).unwrap();
            let req2: Value = serde_json::from_str(&req2_text).unwrap();

            // Answer req2 FIRST (immediately), then req1 after a delay.
            socket
                .send(Message::Text(
                    serde_json::json!({"id": req2["id"], "status": 200, "order": 2})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(35)).await;
            socket
                .send(Message::Text(
                    serde_json::json!({"id": req1["id"], "status": 200, "order": 1})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        });

        let transport = WsOrderTransport::connect(
            WsOrderTransportConfig {
                venue_label: "Test",
                correlation_field: "id",
                url: format!("ws://{address}"),
                timeout: Duration::from_millis(500),
                heartbeat: None,
            },
            NoopWsOrderHandshake,
        )
        .await
        .unwrap();

        let t1 = transport.clone();
        let t2 = transport.clone();
        let f1 = tokio::spawn(async move {
            t1.submit_raw(
                "slow-1".to_string(),
                r#"{"id":"slow-1","method":"order.place"}"#.to_string(),
            )
            .await
            .unwrap()
        });
        let f2 = tokio::spawn(async move {
            t2.submit_raw(
                "fast-2".to_string(),
                r#"{"id":"fast-2","method":"order.cancel"}"#.to_string(),
            )
            .await
            .unwrap()
        });

        let (r1, r2) = tokio::join!(f1, f2);
        let r1 = r1.unwrap();
        let r2 = r2.unwrap();
        assert_eq!(r1.outcome.unwrap()["order"], 1);
        assert_eq!(r2.outcome.unwrap()["order"], 2);
        assert!(
            r2.decoded_response_mono_us.unwrap() < r1.decoded_response_mono_us.unwrap(),
            "fast request must finish before delayed head-of-line request"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn per_request_timeout_evicts_only_the_expired_order_without_breaking_healthy_sibling() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let _ = socket.next().await.unwrap().unwrap();
            let Message::Text(req2_text) = socket.next().await.unwrap().unwrap() else {
                panic!("expected req2");
            };
            let req2: Value = serde_json::from_str(&req2_text).unwrap();
            // Answer only req2; let req1 time out.
            socket
                .send(Message::Text(
                    serde_json::json!({"id": req2["id"], "status": 200})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(120)).await;
        });

        let transport = WsOrderTransport::connect(
            WsOrderTransportConfig {
                venue_label: "Test",
                correlation_field: "id",
                url: format!("ws://{address}"),
                timeout: Duration::from_millis(60),
                heartbeat: None,
            },
            NoopWsOrderHandshake,
        )
        .await
        .unwrap();

        let t1 = transport.clone();
        let t2 = transport.clone();
        let f1 = tokio::spawn(async move {
            t1.submit_raw("hang-1".to_string(), r#"{"id":"hang-1"}"#.to_string())
                .await
                .unwrap()
        });
        let f2 = tokio::spawn(async move {
            t2.submit_raw("ok-2".to_string(), r#"{"id":"ok-2"}"#.to_string())
                .await
                .unwrap()
        });

        let (r1, r2) = tokio::join!(f1, f2);
        let r1 = r1.unwrap();
        let r2 = r2.unwrap();
        assert!(matches!(r1.outcome, Err(HftError::Timeout(_))));
        assert!(r1.decoded_response_mono_us.is_none());
        assert_eq!(r2.outcome.unwrap()["status"], 200);
        assert!(r2.decoded_response_mono_us.is_some());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn socket_close_fails_all_in_flight_requests_closed_as_outcome_unknown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let _ = socket.next().await.unwrap().unwrap();
            let _ = socket.next().await.unwrap().unwrap();
            let _ = socket.close(None).await;
        });

        let transport = WsOrderTransport::connect(
            WsOrderTransportConfig {
                venue_label: "Test",
                correlation_field: "id",
                url: format!("ws://{address}"),
                timeout: Duration::from_millis(500),
                heartbeat: None,
            },
            NoopWsOrderHandshake,
        )
        .await
        .unwrap();

        let t1 = transport.clone();
        let t2 = transport.clone();
        let f1 = tokio::spawn(async move {
            t1.submit_raw("c1".to_string(), r#"{"id":"c1"}"#.to_string())
                .await
                .unwrap()
        });
        let f2 = tokio::spawn(async move {
            t2.submit_raw("c2".to_string(), r#"{"id":"c2"}"#.to_string())
                .await
                .unwrap()
        });

        let (r1, r2) = tokio::join!(f1, f2);
        for attempt in [r1.unwrap(), r2.unwrap()] {
            assert!(
                matches!(attempt.outcome, Err(HftError::Network(ref m)) if m.contains("outcome unknown"))
            );
            assert!(attempt.write_started_mono_us.is_some());
            assert!(attempt.write_returned_mono_us.is_some());
            assert!(attempt.decoded_response_mono_us.is_none());
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn unresponsive_socket_reconnects_after_timeout_and_recovers_on_fresh_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Connection 1: accepts write but stays silent without closing (half-open black hole).
            let (stream1, _) = listener.accept().await.unwrap();
            let mut ws1 = accept_async(stream1).await.unwrap();
            let _ = ws1.next().await.unwrap().unwrap();

            // Connection 2: transport must reconnect and succeed on the fresh socket.
            let (stream2, _) = listener.accept().await.unwrap();
            let mut ws2 = accept_async(stream2).await.unwrap();
            let Message::Text(text) = ws2.next().await.unwrap().unwrap() else {
                panic!("expected text frame on fresh connection");
            };
            let req: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(req["id"], "recovered-2");
            ws2.send(Message::Text(r#"{"id":"recovered-2","status":200}"#.into()))
                .await
                .unwrap();
            drop(ws1);
        });

        let transport = WsOrderTransport::connect(
            WsOrderTransportConfig {
                venue_label: "Test",
                correlation_field: "id",
                url: format!("ws://{address}"),
                timeout: Duration::from_millis(80),
                heartbeat: None,
            },
            NoopWsOrderHandshake,
        )
        .await
        .unwrap();

        let stalled = transport
            .submit_raw("stalled-1".to_string(), r#"{"id":"stalled-1"}"#.to_string())
            .await
            .unwrap();
        assert!(matches!(stalled.outcome, Err(HftError::Timeout(_))));

        let recovered = transport
            .submit_raw(
                "recovered-2".to_string(),
                r#"{"id":"recovered-2"}"#.to_string(),
            )
            .await
            .unwrap();
        assert_eq!(recovered.outcome.unwrap()["status"], 200);
        server.await.unwrap();
    }
}
