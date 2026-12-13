use execution::ws_order::{
    NoopWsOrderHandshake, WsOrderAttempt, WsOrderTransport, WsOrderTransportConfig,
};
use hft_core::HftResult;
use serde_json::Value;
use std::time::Duration;

pub type BinanceWsOrderAttempt = WsOrderAttempt;

#[derive(Clone)]
pub struct BinanceWsOrderClient {
    transport: WsOrderTransport,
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
        Ok(Self { transport })
    }

    pub async fn submit(&self, id: String, payload: Value) -> HftResult<BinanceWsOrderAttempt> {
        self.transport.submit(id, payload).await
    }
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
}
