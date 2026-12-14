//! WebSocket `eth_subscribe("newHeads")` handshake and reader loop for [`HttpEvmRpcClient`].

#![forbid(unsafe_code)]

use crate::rpc::HttpEvmRpcClient;
use crate::rpc_codec::{parse_ws_subscribe_ack, parse_ws_subscription_frame};
use crate::types::{EvmBlockHeader, EvmFeedError};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::warn;

impl HttpEvmRpcClient {
    /// Subscribes to standard Ethereum `eth_subscribe("newHeads")` over WebSocket, awaits and
    /// validates the initial JSON-RPC subscription acknowledgement (failing immediately on RPC
    /// error, malformed response, disconnect, or timeout), and streams parsed [`EvmBlockHeader`]
    /// notifications into the returned bounded channel.
    pub async fn subscribe_new_heads(
        &self,
        channel_capacity: usize,
    ) -> Result<(mpsc::Receiver<EvmBlockHeader>, tokio::task::JoinHandle<()>), EvmFeedError> {
        let ws_url = self.config().ws_url.as_deref().ok_or_else(|| {
            EvmFeedError::InvalidConfig("ws_url is required for newHeads subscription".to_string())
        })?;
        let timeout = Duration::from_millis(self.config().timeout_ms);
        let (mut ws_stream, _) =
            tokio::time::timeout(timeout, tokio_tungstenite::connect_async(ws_url))
                .await
                .map_err(|_| EvmFeedError::RpcTransport("WS connect timed out".to_string()))?
                .map_err(|err| EvmFeedError::RpcTransport(format!("WS connect failed: {err}")))?;

        let sub_id = self.next_request_id();
        let subscribe_msg = json!({
            "jsonrpc": "2.0",
            "id": sub_id,
            "method": "eth_subscribe",
            "params": ["newHeads"],
        })
        .to_string();
        ws_stream
            .send(Message::Text(subscribe_msg.into()))
            .await
            .map_err(|err| {
                EvmFeedError::RpcTransport(format!("WS subscribe send failed: {err}"))
            })?;

        let subscription_id = tokio::time::timeout(timeout, async {
            while let Some(frame) = ws_stream.next().await {
                let msg = frame.map_err(|err| {
                    EvmFeedError::RpcTransport(format!("WS subscribe handshake error: {err}"))
                })?;
                match msg {
                    Message::Text(text) => {
                        if let Some(ack_id) = parse_ws_subscribe_ack(text.as_str(), sub_id)? {
                            return Ok(ack_id);
                        }
                    }
                    Message::Ping(payload) => {
                        ws_stream
                            .send(Message::Pong(payload))
                            .await
                            .map_err(|err| {
                                EvmFeedError::RpcTransport(format!("WS pong failed: {err}"))
                            })?;
                    }
                    Message::Close(_) => {
                        return Err(EvmFeedError::RpcTransport(
                            "WS closed before eth_subscribe acknowledgement".to_string(),
                        ));
                    }
                    _ => {}
                }
            }
            Err(EvmFeedError::RpcTransport(
                "WS stream ended before eth_subscribe acknowledgement".to_string(),
            ))
        })
        .await
        .map_err(|_| {
            EvmFeedError::RpcTransport("WS eth_subscribe acknowledgement timed out".to_string())
        })??;

        let (tx, rx) = mpsc::channel(channel_capacity.max(1));
        let handle = tokio::spawn(async move {
            while let Some(frame) = ws_stream.next().await {
                let Ok(msg) = frame else {
                    warn!("EVM newHeads WS stream error; closing");
                    break;
                };
                match msg {
                    Message::Text(text) => {
                        match parse_ws_subscription_frame(text.as_str(), Some(&subscription_id)) {
                            Ok(Some(header)) => {
                                if tx.send(header).await.is_err() {
                                    break;
                                }
                            }
                            Ok(None) => {}
                            Err(err) => {
                                warn!(
                                    subscription_id = %subscription_id,
                                    error = %err,
                                    "malformed EVM eth_subscription newHeads frame; closing stream"
                                );
                                break;
                            }
                        }
                    }
                    Message::Ping(payload) => {
                        if ws_stream.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });
        Ok((rx, handle))
    }
}
