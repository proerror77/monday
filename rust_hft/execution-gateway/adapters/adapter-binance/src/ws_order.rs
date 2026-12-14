use async_trait::async_trait;
#[cfg(test)]
use execution::ws_order::WsOrderAttempt;
use execution::ws_order::{
    NoopWsOrderHandshake, WsOrderHandshake, WsOrderRawAttempt, WsOrderSocket, WsOrderTransport,
    WsOrderTransportConfig,
};
use futures::{SinkExt, StreamExt};
use hft_core::{HftError, HftResult};
use integration::signing::{BinanceEd25519Signer, BinanceSigner};
use serde::Deserialize;
#[cfg(test)]
use serde_json::Value;
use std::borrow::Cow;
use std::fmt::Write as _;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

#[cfg(test)]
pub type BinanceWsOrderAttempt = WsOrderAttempt;

#[derive(Deserialize)]
struct BinanceSessionLogonResult {
    #[serde(rename = "authorizedSince", default)]
    authorized_since: Option<u64>,
}

#[derive(Deserialize)]
struct BinanceSessionLogonAck<'a> {
    #[serde(default, borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(default)]
    status: Option<u64>,
    #[serde(default)]
    result: Option<BinanceSessionLogonResult>,
}

/// Post-connect handshake that executes Binance WS API `session.logon` using an Ed25519 key
/// (`ws-api/v3` Spot and `ws-fapi/v1` USD-M). Once authenticated, subsequent `order.place` and
/// `order.cancel` frames on the connection omit per-order `apiKey` and `signature`.
struct BinanceSessionLogonHandshake {
    venue_label: &'static str,
    signer: BinanceEd25519Signer,
}

#[async_trait]
impl WsOrderHandshake for BinanceSessionLogonHandshake {
    async fn on_connect(&self, socket: &mut WsOrderSocket) -> HftResult<()> {
        const LOGON_ID: &str = "session-logon";
        let frame = self
            .signer
            .build_session_logon_json(LOGON_ID, BinanceSigner::current_timestamp());
        socket
            .send(Message::Text(frame.into()))
            .await
            .map_err(|error| {
                HftError::Network(format!(
                    "{} WS session.logon send: {error}",
                    self.venue_label
                ))
            })?;
        let (status, authorized_since, raw_text) =
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match socket.next().await {
                        Some(Ok(Message::Text(text))) => {
                            let ack: BinanceSessionLogonAck<'_> = serde_json::from_str(&text)
                                .map_err(|error| HftError::Serialization(error.to_string()))?;
                            if ack.id.as_deref() == Some(LOGON_ID) {
                                return Ok((
                                    ack.status.unwrap_or(0),
                                    ack.result.and_then(|r| r.authorized_since),
                                    text.to_string(),
                                ));
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => socket
                            .send(Message::Pong(payload))
                            .await
                            .map_err(|error| HftError::Network(error.to_string()))?,
                        Some(Ok(Message::Close(_))) | None => {
                            return Err(HftError::Network(format!(
                                "{} WS closed during session.logon",
                                self.venue_label
                            )));
                        }
                        Some(Err(error)) => return Err(HftError::Network(error.to_string())),
                        _ => {}
                    }
                }
            })
            .await
            .map_err(|_| {
                HftError::Timeout(format!("{} WS session.logon timed out", self.venue_label))
            })??;

        if status != 200 || authorized_since.is_none() {
            return Err(HftError::Authentication(format!(
                "{} WS session.logon rejected: {raw_text}",
                self.venue_label
            )));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct BinanceWsOrderClient {
    transport: WsOrderTransport,
    session_authenticated: bool,
}

impl BinanceWsOrderClient {
    pub async fn connect(url: String, timeout: Duration) -> HftResult<Self> {
        Self::connect_with_label("Binance", url, timeout).await
    }

    pub async fn connect_with_label(
        venue_label: &'static str,
        url: String,
        timeout: Duration,
    ) -> HftResult<Self> {
        let transport = WsOrderTransport::connect(
            WsOrderTransportConfig {
                venue_label,
                correlation_field: "id",
                url,
                timeout,
                heartbeat: None,
            },
            NoopWsOrderHandshake,
        )
        .await?;
        Ok(Self {
            transport,
            session_authenticated: false,
        })
    }

    pub async fn connect_with_session_logon(
        venue_label: &'static str,
        url: String,
        signer: BinanceEd25519Signer,
        timeout: Duration,
    ) -> HftResult<Self> {
        let transport = WsOrderTransport::connect(
            WsOrderTransportConfig {
                venue_label,
                correlation_field: "id",
                url,
                timeout,
                heartbeat: None,
            },
            BinanceSessionLogonHandshake {
                venue_label,
                signer,
            },
        )
        .await?;
        Ok(Self {
            transport,
            session_authenticated: true,
        })
    }

    #[inline]
    pub const fn is_session_authenticated(&self) -> bool {
        self.session_authenticated
    }

    #[cfg(test)]
    pub async fn submit(&self, id: String, payload: Value) -> HftResult<BinanceWsOrderAttempt> {
        self.transport.submit(id, payload).await
    }

    /// Submits a pre-serialized WS JSON-RPC frame and returns the raw response JSON text without
    /// constructing an intermediate `serde_json::Value` DOM tree.
    pub async fn submit_raw_text(
        &self,
        id: String,
        raw_payload: String,
    ) -> HftResult<WsOrderRawAttempt> {
        self.transport.submit_raw_text(id, raw_payload).await
    }
}

/// One parameter field for zero-Value Binance WS JSON-RPC serialization.
#[derive(Clone, Copy)]
pub(crate) struct RawWsParam<'a> {
    pub key: &'a str,
    pub value: &'a str,
    pub is_number: bool,
}

/// Stack-allocated buffer for formatting a `Decimal` or `u64` without heap allocation.
pub(crate) struct StackFmtBuf {
    buf: [u8; 64],
    len: usize,
}

impl StackFmtBuf {
    #[inline]
    pub const fn new() -> Self {
        Self {
            buf: [0u8; 64],
            len: 0,
        }
    }

    #[inline]
    pub fn format_display(&mut self, value: impl std::fmt::Display) -> &str {
        self.len = 0;
        let _ = write!(self, "{value}");
        self.as_str()
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        // Only valid UTF-8 bytes are written via `fmt::Write::write_str`.
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or_default()
    }
}

impl std::fmt::Write for StackFmtBuf {
    #[inline]
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        let avail = self.buf.len().saturating_sub(self.len);
        if bytes.len() > avail {
            return Err(std::fmt::Error);
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }
}

/// Appends a JSON-quoted string to `out`, taking a zero-scan fast path for plain ASCII tokens.
#[inline]
pub(crate) fn push_json_quoted(out: &mut String, s: &str) {
    out.push('"');
    if s.bytes().all(|b| b >= 0x20 && b != b'"' && b != b'\\') {
        out.push_str(s);
    } else {
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => {
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
    }
    out.push('"');
}

/// Serializes a Binance WS JSON-RPC request directly into one pre-sized `String` without
/// `HashMap` or `serde_json::Value` allocations.
///
/// - When `hmac_signer` is `Some`, injects `apiKey` + `timestamp`, sorts all parameter pairs
///   on the stack, streams them directly into HMAC-SHA256, and appends `signature`.
/// - When `hmac_signer` is `None` (`session.logon` authenticated), injects `timestamp` only
///   and omits `apiKey` and `signature`.
pub(crate) fn format_binance_ws_rpc(
    id: &str,
    method: &str,
    hmac_signer: Option<&BinanceSigner>,
    timestamp_ms: u64,
    extra_params: &[RawWsParam<'_>],
) -> String {
    const MAX_PARAMS: usize = 16;
    debug_assert!(extra_params.len() + 2 <= MAX_PARAMS);

    let mut ts_buf = StackFmtBuf::new();
    let ts_str = ts_buf.format_display(timestamp_ms);

    let mut entries = [RawWsParam {
        key: "",
        value: "",
        is_number: false,
    }; MAX_PARAMS];
    let mut count = 0usize;
    for &p in extra_params {
        entries[count] = p;
        count += 1;
    }
    if let Some(signer) = hmac_signer {
        entries[count] = RawWsParam {
            key: "apiKey",
            value: signer.api_key(),
            is_number: false,
        };
        count += 1;
    }
    entries[count] = RawWsParam {
        key: "timestamp",
        value: ts_str,
        is_number: true,
    };
    count += 1;

    // Insertion sort on <= 16 stack entries (zero allocation, ~20 ns).
    for i in 1..count {
        let mut j = i;
        while j > 0 && entries[j - 1].key > entries[j].key {
            entries.swap(j - 1, j);
            j -= 1;
        }
    }

    let sig = hmac_signer.map(|signer| {
        let mut pairs = [("", ""); MAX_PARAMS];
        for i in 0..count {
            pairs[i] = (entries[i].key, entries[i].value);
        }
        signer.sign_sorted_pairs(&pairs[..count])
    });

    let mut out = String::with_capacity(if sig.is_some() { 384 } else { 256 });
    out.push_str("{\"id\":");
    push_json_quoted(&mut out, id);
    out.push_str(",\"method\":");
    push_json_quoted(&mut out, method);
    out.push_str(",\"params\":{");

    for (idx, param) in entries[..count].iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        push_json_quoted(&mut out, param.key);
        out.push(':');
        if param.is_number {
            out.push_str(param.value);
        } else {
            push_json_quoted(&mut out, param.value);
        }
    }
    if let Some(ref sig_val) = sig {
        if count > 0 {
            out.push(',');
        }
        out.push_str("\"signature\":\"");
        out.push_str(sig_val.as_str());
        out.push('"');
    }
    out.push_str("}}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use hft_core::HftError;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    #[tokio::test]
    async fn delayed_response_is_separate_from_userspace_write_return() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let request = socket.next().await.unwrap().unwrap();
            let Message::Text(text) = request else {
                panic!("expected text request");
            };
            let request: Value = serde_json::from_str(&text).unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            socket
                .send(Message::Text(
                    serde_json::json!({"id": request["id"], "status": 200})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        });

        let client =
            BinanceWsOrderClient::connect(format!("ws://{address}"), Duration::from_millis(200))
                .await
                .unwrap();
        let receipt = client
            .submit(
                "client-42".to_string(),
                serde_json::json!({"id": "client-42"}),
            )
            .await
            .unwrap();

        assert!(receipt.outcome.is_ok());
        let write_started = receipt.write_started_mono_us.unwrap();
        let write_returned = receipt.write_returned_mono_us.unwrap();
        let response_received = receipt.decoded_response_mono_us.unwrap();
        assert!(write_started <= write_returned);
        assert!(write_returned < response_received);
        assert!(
            response_received - write_returned >= 10_000,
            "delayed venue response must not be folded into userspace write"
        );
    }

    #[tokio::test]
    async fn timeout_after_write_preserves_userspace_boundaries() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let _request = socket.next().await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        });

        let client =
            BinanceWsOrderClient::connect(format!("ws://{address}"), Duration::from_millis(20))
                .await
                .unwrap();
        let attempt = client
            .submit(
                "client-timeout".to_string(),
                serde_json::json!({"id": "client-timeout"}),
            )
            .await
            .unwrap();

        assert!(matches!(attempt.outcome, Err(HftError::Timeout(_))));
        assert!(attempt.write_started_mono_us.is_some());
        assert!(attempt.write_returned_mono_us.is_some());
        assert!(attempt.decoded_response_mono_us.is_none());
    }

    #[tokio::test]
    async fn malformed_response_is_not_a_validated_response_boundary() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let _request = socket.next().await.unwrap().unwrap();
            socket.send(Message::Text("not-json".into())).await.unwrap();
        });

        let client =
            BinanceWsOrderClient::connect(format!("ws://{address}"), Duration::from_millis(200))
                .await
                .unwrap();
        let attempt = client
            .submit(
                "client-malformed".to_string(),
                serde_json::json!({"id": "client-malformed"}),
            )
            .await
            .unwrap();

        assert!(matches!(attempt.outcome, Err(HftError::Serialization(_))));
        assert!(attempt.write_started_mono_us.is_some());
        assert!(attempt.write_returned_mono_us.is_some());
        assert!(attempt.decoded_response_mono_us.is_none());
    }

    #[tokio::test]
    async fn ed25519_session_logon_authenticates_connection_and_rejects_failed_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Connection 1: accept session.logon
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            let Message::Text(logon_text) = ws.next().await.unwrap().unwrap() else {
                panic!("expected session.logon text");
            };
            let logon: Value = serde_json::from_str(&logon_text).unwrap();
            assert_eq!(logon["method"], "session.logon");
            assert_eq!(logon["params"]["apiKey"], "ed-api-key");
            assert!(logon["params"]["timestamp"].is_u64());
            assert!(logon["params"]["signature"].is_string());
            ws.send(Message::Text(
                serde_json::json!({
                    "id": logon["id"],
                    "status": 200,
                    "result": {
                        "apiKey": "ed-api-key",
                        "authorizedSince": 1_770_736_694_138_u64,
                        "connectedSince": 1_770_736_694_100_u64,
                        "returnRateLimits": true,
                        "serverTime": 1_770_736_694_138_u64
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // Connection 2: reject session.logon with 401
            let (stream2, _) = listener.accept().await.unwrap();
            let mut ws2 = accept_async(stream2).await.unwrap();
            let Message::Text(logon2_text) = ws2.next().await.unwrap().unwrap() else {
                panic!("expected second session.logon text");
            };
            let logon2: Value = serde_json::from_str(&logon2_text).unwrap();
            ws2.send(Message::Text(
                serde_json::json!({
                    "id": logon2["id"],
                    "status": 401,
                    "error": {"code": -2015, "msg": "Invalid API-key"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        });

        let signer = BinanceEd25519Signer::from_seed_bytes("ed-api-key".into(), [9u8; 32]).unwrap();
        let client = BinanceWsOrderClient::connect_with_session_logon(
            "Binance",
            format!("ws://{address}"),
            signer.clone(),
            Duration::from_millis(500),
        )
        .await
        .unwrap();
        assert!(client.is_session_authenticated());

        let rejected = BinanceWsOrderClient::connect_with_session_logon(
            "Binance",
            format!("ws://{address}"),
            signer,
            Duration::from_millis(500),
        )
        .await;
        assert!(matches!(rejected, Err(HftError::Authentication(_))));
        server.await.unwrap();
    }
}
