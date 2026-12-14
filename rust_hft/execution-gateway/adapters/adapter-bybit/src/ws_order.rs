use async_trait::async_trait;
use execution::ws_order::{
    WsOrderHandshake, WsOrderSocket, WsOrderTransport, WsOrderTransportConfig,
};
use futures::{SinkExt, StreamExt};
use hft_core::{HftError, HftResult};
use hmac::{Hmac, Mac};
use integration::signing::{BybitCredentials, BybitSigner};
use serde_json::Value;
use sha2::Sha256;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

type HmacSha256 = Hmac<Sha256>;

struct BybitAuthHandshake {
    credentials: BybitCredentials,
}

#[async_trait]
impl WsOrderHandshake for BybitAuthHandshake {
    async fn on_connect(&self, socket: &mut WsOrderSocket) -> HftResult<()> {
        socket
            .send(Message::Text(
                auth_payload(&self.credentials).to_string().into(),
            ))
            .await
            .map_err(|error| HftError::Network(format!("Bybit WS order auth send: {error}")))?;
        let value =
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match socket.next().await {
                        Some(Ok(Message::Text(text))) => {
                            let value: Value = serde_json::from_str(&text)
                                .map_err(|error| HftError::Serialization(error.to_string()))?;
                            if value.get("op").and_then(Value::as_str) == Some("auth") {
                                return Ok(value);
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
        if value.get("retCode").and_then(Value::as_i64) != Some(0) {
            return Err(HftError::Authentication(format!(
                "Bybit WS order auth rejected: {value}"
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
                heartbeat: Some((
                    Duration::from_secs(20),
                    serde_json::json!({"op": "ping"}).to_string(),
                )),
            },
            BybitAuthHandshake { credentials },
        )
        .await?;
        Ok(Self { transport })
    }

    pub async fn submit_raw(&self, id: String, raw_payload: String) -> HftResult<Value> {
        self.transport.submit_raw(id, raw_payload).await?.outcome
    }
}

fn auth_payload(credentials: &BybitCredentials) -> Value {
    let expires = BybitSigner::current_timestamp().saturating_add(1_000);
    let mut mac = HmacSha256::new_from_slice(credentials.secret_key.as_bytes())
        .expect("HMAC accepts any key length");
    mac.update(format!("GET/realtime{expires}").as_bytes());
    let signature = hex::encode(mac.finalize().into_bytes());
    serde_json::json!({
        "op": "auth",
        "args": [credentials.api_key, expires, signature],
    })
}
