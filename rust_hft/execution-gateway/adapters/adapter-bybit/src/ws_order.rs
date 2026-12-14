use async_trait::async_trait;
use execution::ws_order::{
    WsOrderHandshake, WsOrderRawAttempt, WsOrderSocket, WsOrderTransport, WsOrderTransportConfig,
};
use futures::{SinkExt, StreamExt};
use hft_core::{HftError, HftResult};
use hmac::{Hmac, Mac};
use integration::signing::{BybitCredentials, BybitSigner};
use serde::Deserialize;
use sha2::Sha256;
use std::borrow::Cow;
use std::fmt::Write as _;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

type HmacSha256 = Hmac<Sha256>;

const BYBIT_WS_PING_PAYLOAD: &str = r#"{"op":"ping"}"#;

#[derive(Deserialize)]
struct BybitWsAuthAck<'a> {
    #[serde(default, borrow)]
    op: Option<Cow<'a, str>>,
    #[serde(rename = "retCode", default)]
    ret_code: Option<i64>,
}

struct BybitAuthHandshake {
    credentials: BybitCredentials,
}

#[async_trait]
impl WsOrderHandshake for BybitAuthHandshake {
    async fn on_connect(&self, socket: &mut WsOrderSocket) -> HftResult<()> {
        socket
            .send(Message::Text(auth_payload_raw(&self.credentials).into()))
            .await
            .map_err(|error| HftError::Network(format!("Bybit WS order auth send: {error}")))?;
        let (ret_code, raw_text) =
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match socket.next().await {
                        Some(Ok(Message::Text(text))) => {
                            let ack: BybitWsAuthAck<'_> = serde_json::from_str(&text)
                                .map_err(|error| HftError::Serialization(error.to_string()))?;
                            if ack.op.as_deref() == Some("auth") {
                                return Ok((ack.ret_code, text.to_string()));
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => socket
                            .send(Message::Pong(payload))
                            .await
                            .map_err(|error| HftError::Network(error.to_string()))?,
                        Some(Ok(Message::Close(_))) | None => {
                            return Err(HftError::Network(
                                "Bybit WS order closed during auth".to_string(),
                            ));
                        }
                        Some(Err(error)) => return Err(HftError::Network(error.to_string())),
                        _ => {}
                    }
                }
            })
            .await
            .map_err(|_| HftError::Timeout("Bybit WS order auth timed out".to_string()))??;
        if ret_code != Some(0) {
            return Err(HftError::Authentication(format!(
                "Bybit WS order auth rejected: {raw_text}"
            )));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct BybitWsOrderClient {
    transport: WsOrderTransport,
}

impl BybitWsOrderClient {
    pub async fn connect(
        url: String,
        credentials: BybitCredentials,
        timeout: Duration,
    ) -> HftResult<Self> {
        let transport = WsOrderTransport::connect(
            WsOrderTransportConfig {
                venue_label: "Bybit",
                correlation_field: "reqId",
                url,
                timeout,
                heartbeat: Some((Duration::from_secs(20), BYBIT_WS_PING_PAYLOAD.to_string())),
            },
            BybitAuthHandshake { credentials },
        )
        .await?;
        Ok(Self { transport })
    }

    pub async fn submit_raw_traced(
        &self,
        id: String,
        raw_payload: String,
    ) -> HftResult<WsOrderRawAttempt> {
        self.transport.submit_raw_text(id, raw_payload).await
    }
}

fn auth_payload_raw(credentials: &BybitCredentials) -> String {
    let expires = BybitSigner::current_timestamp().saturating_add(1_000);
    let mut mac = HmacSha256::new_from_slice(credentials.secret_key.as_bytes())
        .expect("HMAC accepts any key length");
    let mut sign_buf = String::with_capacity(32);
    let _ = write!(sign_buf, "GET/realtime{expires}");
    mac.update(sign_buf.as_bytes());
    let signature = hex::encode(mac.finalize().into_bytes());
    let mut out = String::with_capacity(credentials.api_key.len() + signature.len() + 64);
    out.push_str("{\"op\":\"auth\",\"args\":[");
    crate::push_bybit_json_quoted(&mut out, &credentials.api_key);
    let _ = write!(out, ",{expires},\"{signature}\"]}}");
    out
}
