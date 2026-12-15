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
use rustc_hash::FxHashMap;
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::borrow::Cow;
use std::fmt;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::{
    tungstenite::{Message, Utf8Bytes},
    MaybeTlsStream, WebSocketStream,
};

pub type WsOrderSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Outcome and monotonic userspace/wire timing boundaries of one WS order attempt.
#[derive(Debug)]
pub struct WsOrderAttempt {
    pub outcome: HftResult<Value>,
    pub write_started_mono_us: Option<u64>,
    pub write_returned_mono_us: Option<u64>,
    pub decoded_response_mono_us: Option<u64>,
}

/// Raw JSON text outcome and monotonic timing boundaries of one WS order attempt.
///
/// Uses `Utf8Bytes` (backed by `bytes::Bytes`) so responses move from the WS reader to the
/// venue parser with zero heap copy and no intermediate `serde_json::Value` DOM tree.
#[derive(Debug)]
pub struct WsOrderRawAttempt {
    pub outcome: HftResult<Utf8Bytes>,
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

enum ReplySink {
    Json(oneshot::Sender<HftResult<WsOrderAttempt>>),
    Raw(oneshot::Sender<HftResult<WsOrderRawAttempt>>),
}

impl ReplySink {
    fn send_pre_send_err(self, error: HftError) {
        match self {
            Self::Json(tx) => {
                let _ = tx.send(Err(error));
            }
            Self::Raw(tx) => {
                let _ = tx.send(Err(error));
            }
        }
    }

    fn send_attempt_err(
        self,
        error: HftError,
        write_started_mono_us: Option<u64>,
        write_returned_mono_us: Option<u64>,
    ) {
        match self {
            Self::Json(tx) => {
                let _ = tx.send(Ok(WsOrderAttempt {
                    outcome: Err(error),
                    write_started_mono_us,
                    write_returned_mono_us,
                    decoded_response_mono_us: None,
                }));
            }
            Self::Raw(tx) => {
                let _ = tx.send(Ok(WsOrderRawAttempt {
                    outcome: Err(error),
                    write_started_mono_us,
                    write_returned_mono_us,
                    decoded_response_mono_us: None,
                }));
            }
        }
    }

    fn send_raw_response(
        self,
        raw_text: Utf8Bytes,
        write_started_mono_us: u64,
        write_returned_mono_us: u64,
        decoded_response_mono_us: u64,
    ) {
        match self {
            Self::Raw(tx) => {
                let _ = tx.send(Ok(WsOrderRawAttempt {
                    outcome: Ok(raw_text),
                    write_started_mono_us: Some(write_started_mono_us),
                    write_returned_mono_us: Some(write_returned_mono_us),
                    decoded_response_mono_us: Some(decoded_response_mono_us),
                }));
            }
            Self::Json(tx) => {
                let outcome = serde_json::from_str::<Value>(&raw_text)
                    .map_err(|error| HftError::Serialization(error.to_string()));
                let _ = tx.send(Ok(WsOrderAttempt {
                    outcome,
                    write_started_mono_us: Some(write_started_mono_us),
                    write_returned_mono_us: Some(write_returned_mono_us),
                    decoded_response_mono_us: Some(decoded_response_mono_us),
                }));
            }
        }
    }
}

struct Command {
    id: String,
    raw_payload: String,
    deadline: Instant,
    reply: ReplySink,
}

struct InFlightRequest {
    deadline: Instant,
    write_started_mono_us: u64,
    write_returned_mono_us: u64,
    reply: ReplySink,
}

/// Pipelined, reconnecting WebSocket request/response transport with concurrent
/// correlation, strict per-request deadlines, opportunistic burst coalescing,
/// and monotonic boundary timestamps.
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

    async fn enqueue_command(&self, command: Command, deadline: Instant) -> HftResult<()> {
        let venue = self.venue_label;
        match self.tx.try_send(command) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(command)) => {
                tokio::time::timeout_at(deadline, self.tx.send(command))
                    .await
                    .map_err(|_| {
                        HftError::Timeout(format!("{venue} WS order expired before queueing"))
                    })?
                    .map_err(|_| HftError::Network(format!("{venue} WS order channel stopped")))?;
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(HftError::Network(format!(
                "{venue} WS order channel stopped"
            ))),
        }
    }

    /// Submits a pre-serialized JSON request frame and returns a parsed `serde_json::Value`.
    pub async fn submit_raw(&self, id: String, raw_payload: String) -> HftResult<WsOrderAttempt> {
        let (reply, response) = oneshot::channel();
        let deadline = Instant::now() + self.timeout;
        let venue = self.venue_label;
        self.enqueue_command(
            Command {
                id,
                raw_payload,
                deadline,
                reply: ReplySink::Json(reply),
            },
            deadline,
        )
        .await?;
        tokio::time::timeout_at(deadline + Duration::from_secs(1), response)
            .await
            .map_err(|_| HftError::Timeout(format!("{venue} WS order response timed out")))?
            .map_err(|_| HftError::Network(format!("{venue} WS order response dropped")))?
    }

    /// Submits a pre-serialized JSON request frame and returns the raw response JSON text without
    /// constructing an intermediate `serde_json::Value` DOM tree.
    pub async fn submit_raw_text(
        &self,
        id: String,
        raw_payload: String,
    ) -> HftResult<WsOrderRawAttempt> {
        let (reply, response) = oneshot::channel();
        let deadline = Instant::now() + self.timeout;
        let venue = self.venue_label;
        self.enqueue_command(
            Command {
                id,
                raw_payload,
                deadline,
                reply: ReplySink::Raw(reply),
            },
            deadline,
        )
        .await?;
        tokio::time::timeout_at(deadline + Duration::from_secs(1), response)
            .await
            .map_err(|_| HftError::Timeout(format!("{venue} WS order response timed out")))?
            .map_err(|_| HftError::Network(format!("{venue} WS order response dropped")))?
    }
}

/// Validates full RFC-8259 JSON syntax and extracts a top-level string `correlation_field`
/// in one zero-DOM pass without heap-allocating a `serde_json::Value` tree.
fn extract_correlation_id<'de>(
    text: &'de str,
    correlation_field: &str,
) -> Result<Option<Cow<'de, str>>, serde_json::Error> {
    struct OptionalStr;

    impl<'de> Visitor<'de> for OptionalStr {
        type Value = Option<Cow<'de, str>>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("any JSON value")
        }

        fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Borrowed(v)))
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v.to_owned())))
        }

        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }

    struct OptionalStrSeed;

    impl<'de> DeserializeSeed<'de> for OptionalStrSeed {
        type Value = Option<Cow<'de, str>>;

        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_any(OptionalStr)
        }
    }

    struct CorrelationExtractor<'a> {
        field: &'a str,
    }

    impl<'de> Visitor<'de> for CorrelationExtractor<'_> {
        type Value = Option<Cow<'de, str>>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON value")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut found: Option<Cow<'de, str>> = None;
            while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                if key.as_ref() == self.field {
                    found = map.next_value_seed(OptionalStrSeed)?;
                } else {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
            Ok(found)
        }

        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }

    let mut de = serde_json::Deserializer::from_str(text);
    let id = de.deserialize_any(CorrelationExtractor {
        field: correlation_field,
    })?;
    de.end()?;
    Ok(id)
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
    in_flight: &mut FxHashMap<String, InFlightRequest>,
    make_error: impl Fn() -> HftError,
) {
    for (_, pending) in in_flight.drain() {
        pending.reply.send_attempt_err(
            make_error(),
            Some(pending.write_started_mono_us),
            Some(pending.write_returned_mono_us),
        );
    }
}

fn earliest_in_flight_deadline(in_flight: &FxHashMap<String, InFlightRequest>) -> Option<Instant> {
    in_flight.values().map(|req| req.deadline).min()
}

fn expire_due_in_flight(
    in_flight: &mut FxHashMap<String, InFlightRequest>,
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
            pending.reply.send_attempt_err(
                HftError::Timeout(format!("{venue} WS order outcome unknown")),
                Some(pending.write_started_mono_us),
                Some(pending.write_returned_mono_us),
            );
        }
    }
    expired_count
}

const MAX_CONSECUTIVE_TIMEOUTS_BEFORE_RECONNECT: u32 = 2;
const MAX_COALESCED_WRITES: usize = 16;

struct FedCommand {
    id: String,
    deadline: Instant,
    write_started_mono_us: u64,
    reply: ReplySink,
}

struct BurstScratch {
    batch: Vec<Command>,
    fed: Vec<FedCommand>,
}

impl BurstScratch {
    fn new() -> Self {
        Self {
            batch: Vec::with_capacity(MAX_COALESCED_WRITES),
            fed: Vec::with_capacity(MAX_COALESCED_WRITES),
        }
    }
}

fn validate_command_pre_send(
    command: Command,
    now: Instant,
    venue: &'static str,
    in_flight: &FxHashMap<String, InFlightRequest>,
    batch: &[Command],
) -> Option<Command> {
    if command.deadline <= now {
        command.reply.send_pre_send_err(HftError::Timeout(format!(
            "{venue} WS order expired before send"
        )));
        return None;
    }
    if in_flight.contains_key(&command.id) || batch.iter().any(|queued| queued.id == command.id) {
        let id = command.id;
        command
            .reply
            .send_pre_send_err(HftError::InvalidOrder(format!(
                "{venue} WS order duplicate in-flight correlation id: {id}"
            )));
        return None;
    }
    Some(command)
}

async fn send_command_burst(
    ws: &mut WsOrderSocket,
    first: Command,
    rx: &mut mpsc::Receiver<Command>,
    in_flight: &mut FxHashMap<String, InFlightRequest>,
    scratch: &mut BurstScratch,
    venue: &'static str,
) -> Option<Box<dyn Fn() -> HftError + Send>> {
    // Fast single-command path: no burst staging when no second command is queued.
    let second = rx.try_recv().ok();
    let now = Instant::now();
    let Some(second) = second else {
        let command = validate_command_pre_send(first, now, venue, in_flight, &[])?;
        let write_started_mono_us = hft_core::monotonic_micros();
        return match ws.send(Message::Text(command.raw_payload.into())).await {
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
                None
            }
            Err(error) => {
                let err_msg = error.to_string();
                command.reply.send_attempt_err(
                    HftError::Network(format!("{venue} WS order send outcome unknown: {err_msg}")),
                    Some(write_started_mono_us),
                    None,
                );
                Some(Box::new(move || {
                    HftError::Network(format!(
                        "{venue} WS order closed after send failure with outcome unknown: {err_msg}"
                    ))
                }))
            }
        };
    };

    // Opportunistic zero-wait coalescing: reuse scratch buffers and flush once.
    scratch.batch.clear();
    scratch.fed.clear();
    if let Some(cmd) = validate_command_pre_send(first, now, venue, in_flight, &scratch.batch) {
        scratch.batch.push(cmd);
    }
    if let Some(cmd) = validate_command_pre_send(second, now, venue, in_flight, &scratch.batch) {
        scratch.batch.push(cmd);
    }
    while scratch.batch.len() < MAX_COALESCED_WRITES {
        match rx.try_recv() {
            Ok(cmd) => {
                if let Some(valid) =
                    validate_command_pre_send(cmd, now, venue, in_flight, &scratch.batch)
                {
                    scratch.batch.push(valid);
                }
            }
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {
                break;
            }
        }
    }
    if scratch.batch.is_empty() {
        return None;
    }

    let mut pending_iter = scratch.batch.drain(..);
    while let Some(command) = pending_iter.next() {
        if command.deadline <= Instant::now() {
            command.reply.send_pre_send_err(HftError::Timeout(format!(
                "{venue} WS order expired before send"
            )));
            continue;
        }
        let write_started_mono_us = hft_core::monotonic_micros();
        if let Err(error) = ws.feed(Message::Text(command.raw_payload.into())).await {
            let err_msg = error.to_string();
            command.reply.send_attempt_err(
                HftError::Network(format!("{venue} WS order send outcome unknown: {err_msg}")),
                Some(write_started_mono_us),
                None,
            );
            for prior in scratch.fed.drain(..) {
                prior.reply.send_attempt_err(
                    HftError::Network(format!(
                        "{venue} WS order closed after send failure with outcome unknown: {err_msg}"
                    )),
                    Some(prior.write_started_mono_us),
                    None,
                );
            }
            for unsent in pending_iter {
                unsent.reply.send_pre_send_err(HftError::Network(format!(
                    "{venue} WS order disconnected before send: {err_msg}"
                )));
            }
            return Some(Box::new(move || {
                HftError::Network(format!(
                    "{venue} WS order closed after send failure with outcome unknown: {err_msg}"
                ))
            }));
        }
        scratch.fed.push(FedCommand {
            id: command.id,
            deadline: command.deadline,
            write_started_mono_us,
            reply: command.reply,
        });
    }

    if scratch.fed.is_empty() {
        return None;
    }

    match ws.flush().await {
        Ok(()) => {
            let write_returned_mono_us = hft_core::monotonic_micros();
            for item in scratch.fed.drain(..) {
                in_flight.insert(
                    item.id,
                    InFlightRequest {
                        deadline: item.deadline,
                        write_started_mono_us: item.write_started_mono_us,
                        write_returned_mono_us,
                        reply: item.reply,
                    },
                );
            }
            None
        }
        Err(error) => {
            let err_msg = error.to_string();
            for item in scratch.fed.drain(..) {
                item.reply.send_attempt_err(
                    HftError::Network(format!("{venue} WS order flush outcome unknown: {err_msg}")),
                    Some(item.write_started_mono_us),
                    None,
                );
            }
            Some(Box::new(move || {
                HftError::Network(format!(
                    "{venue} WS order closed after flush failure with outcome unknown: {err_msg}"
                ))
            }))
        }
    }
}

async fn run<H: WsOrderHandshake>(
    config: WsOrderTransportConfig,
    handshake: H,
    initial: WsOrderSocket,
    mut rx: mpsc::Receiver<Command>,
) {
    let mut socket = Some(initial);
    let mut in_flight: FxHashMap<String, InFlightRequest> =
        FxHashMap::with_capacity_and_hasher(64, Default::default());
    let mut scratch = BurstScratch::new();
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
    let deadline_sleep = tokio::time::sleep(Duration::from_secs(86_400));
    tokio::pin!(deadline_sleep);
    let mut armed_deadline: Option<Instant> = None;

    loop {
        if socket.is_none() {
            debug_assert!(
                in_flight.is_empty(),
                "all in-flight requests must be failed closed before reconnecting"
            );
            armed_deadline = None;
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
                                command.reply.send_pre_send_err(HftError::Network(format!(
                                    "{} WS order disconnected before send: {error}",
                                    config.venue_label
                                )));
                            }
                        }
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
            }
        }

        let desired_deadline = earliest_in_flight_deadline(&in_flight);
        let has_in_flight = if let Some(deadline) = desired_deadline {
            let needs_rearm = match armed_deadline {
                None => true,
                Some(armed) => {
                    deadline < armed || deadline.saturating_duration_since(armed) >= config.timeout
                }
            };
            if needs_rearm {
                deadline_sleep.as_mut().reset(deadline);
                armed_deadline = Some(deadline);
            }
            true
        } else {
            false
        };

        let ws = socket.as_mut().expect("socket checked above");
        let venue = config.venue_label;
        let correlation_field = config.correlation_field;
        let mut disconnect_reason: Option<Box<dyn Fn() -> HftError + Send>> = None;

        tokio::select! {
            biased;
            command = rx.recv() => {
                let Some(command) = command else {
                    fail_all_in_flight(&mut in_flight, || {
                        HftError::Network(format!("{venue} WS order channel closed with outcome unknown"))
                    });
                    return;
                };
                disconnect_reason =
                    send_command_burst(ws, command, &mut rx, &mut in_flight, &mut scratch, venue)
                        .await;
            }
            message = ws.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        consecutive_timeouts = 0;
                        integration::ws::rearm_ws_quickack(ws.get_ref());
                        match extract_correlation_id(&text, correlation_field) {
                            Ok(Some(id)) => {
                                if let Some(pending) = in_flight.remove(id.as_ref()) {
                                    let response_received_mono_us = hft_core::monotonic_micros();
                                    pending.reply.send_raw_response(
                                        text,
                                        pending.write_started_mono_us,
                                        pending.write_returned_mono_us,
                                        response_received_mono_us,
                                    );
                                }
                            }
                            Ok(None) => {}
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
                        integration::ws::rearm_ws_quickack(ws.get_ref());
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
                        integration::ws::rearm_ws_quickack(ws.get_ref());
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
            () = &mut deadline_sleep, if has_in_flight => {
                armed_deadline = None;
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

    #[test]
    fn extract_correlation_id_handles_borrowed_escaped_non_string_and_malformed_json() {
        assert_eq!(
            extract_correlation_id(
                r#"{"retCode":0,"reqId":"bb-1","data":{"orderId":"42"}}"#,
                "reqId"
            )
            .unwrap()
            .as_deref(),
            Some("bb-1")
        );
        assert_eq!(
            extract_correlation_id(r#"{"reqId":"a\"b","ok":true}"#, "reqId")
                .unwrap()
                .as_deref(),
            Some("a\"b")
        );
        assert_eq!(
            extract_correlation_id(r#"{"reqId":123,"op":"pong"}"#, "reqId").unwrap(),
            None
        );
        assert_eq!(
            extract_correlation_id(r#"{"op":"pong"}"#, "reqId").unwrap(),
            None
        );
        assert!(extract_correlation_id(r#"{"reqId":"ok"} trailing"#, "reqId").is_err());
        assert!(extract_correlation_id(r#"{"reqId":"ok","broken":"#, "reqId").is_err());
    }

    #[tokio::test]
    async fn submit_raw_text_and_burst_coalescing_deliver_exact_responses() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            for _ in 0..4 {
                let Message::Text(text) = socket.next().await.unwrap().unwrap() else {
                    panic!("expected text frame");
                };
                let req: Value = serde_json::from_str(&text).unwrap();
                let req_id = req["reqId"].as_str().unwrap().to_string();
                socket
                    .send(Message::Text(
                        serde_json::json!({"reqId": req_id, "retCode": 0, "data": {"orderId": "1"}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
        });

        let transport = WsOrderTransport::connect(
            WsOrderTransportConfig {
                venue_label: "Bybit",
                correlation_field: "reqId",
                url: format!("ws://{address}"),
                timeout: Duration::from_millis(500),
                heartbeat: None,
            },
            NoopWsOrderHandshake,
        )
        .await
        .unwrap();

        let mut handles = Vec::new();
        for idx in 0..4 {
            let t = transport.clone();
            handles.push(tokio::spawn(async move {
                let id = format!("burst-{idx}");
                let payload = format!(r#"{{"reqId":"{id}","op":"order.create"}}"#);
                t.submit_raw_text(id, payload).await.unwrap()
            }));
        }
        for (idx, handle) in handles.into_iter().enumerate() {
            let attempt = handle.await.unwrap();
            let raw = attempt.outcome.unwrap();
            assert!(raw.contains(&format!(r#""reqId":"burst-{idx}""#)));
            assert!(attempt.write_started_mono_us.is_some());
            assert!(attempt.write_returned_mono_us.is_some());
            assert!(attempt.decoded_response_mono_us.is_some());
            assert!(
                attempt.write_started_mono_us.unwrap() <= attempt.write_returned_mono_us.unwrap()
            );
            assert!(
                attempt.write_returned_mono_us.unwrap()
                    <= attempt.decoded_response_mono_us.unwrap()
            );
        }
        server.await.unwrap();
    }
}
