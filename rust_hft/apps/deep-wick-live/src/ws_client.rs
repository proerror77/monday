use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use url::Url;

use crate::{DeepWickError, DwResult};

pub const ALLOWED_BYBIT_WS_HOSTS: [&str; 1] = ["stream.bybit.com"];
pub const BYBIT_PUBLIC_LINEAR_WS_URL: &str = "wss://stream.bybit.com/v5/public/linear";

pub fn validate_ws_url(raw_url: &str, allowed_hosts: &[&str]) -> DwResult<Url> {
    let parsed = Url::parse(raw_url).map_err(|err| {
        DeepWickError::Transport(format!("invalid WebSocket URL {raw_url:?}: {err}"))
    })?;
    let scheme = parsed.scheme();
    if scheme != "wss" && scheme != "ws" {
        return Err(DeepWickError::Transport(format!(
            "unsupported WebSocket scheme: {scheme:?}"
        )));
    }
    let host = parsed.host_str().ok_or_else(|| {
        DeepWickError::Transport(format!("missing WebSocket hostname in {raw_url:?}"))
    })?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]");
    if scheme == "ws" && !is_loopback {
        return Err(DeepWickError::Transport(
            "plaintext ws:// is permitted only on localhost for tests".to_string(),
        ));
    }
    if !allowed_hosts.is_empty() && !allowed_hosts.contains(&host) {
        return Err(DeepWickError::Transport(format!(
            "disallowed WebSocket host: {host:?}"
        )));
    }
    Ok(parsed)
}

pub struct BybitPublicWsClient {
    stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl BybitPublicWsClient {
    pub async fn connect(
        raw_url: &str,
        allowed_hosts: &[&str],
        connect_timeout: Duration,
    ) -> DwResult<Self> {
        let url = validate_ws_url(raw_url, allowed_hosts)?;
        let (stream, _resp) = tokio::time::timeout(connect_timeout, connect_async(url.as_str()))
            .await
            .map_err(|_| DeepWickError::Transport(format!("WebSocket connect timeout for {url}")))?
            .map_err(|err| DeepWickError::Transport(format!("WebSocket connect error: {err}")))?;
        Ok(Self { stream })
    }

    pub async fn send_text(&mut self, text: String) -> DwResult<()> {
        self.stream
            .send(Message::Text(text.into()))
            .await
            .map_err(|err| DeepWickError::Transport(format!("WebSocket send error: {err}")))
    }

    pub async fn recv_text(&mut self, timeout: Duration) -> DwResult<Option<String>> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let rem = deadline - now;
            let next_opt = match tokio::time::timeout(rem, self.stream.next()).await {
                Ok(item) => item,
                Err(_) => return Ok(None),
            };
            let Some(msg_res) = next_opt else {
                return Err(DeepWickError::Transport(
                    "WebSocket stream closed unexpectedly (EOF)".to_string(),
                ));
            };
            let msg = msg_res
                .map_err(|err| DeepWickError::Transport(format!("WebSocket read error: {err}")))?;
            match msg {
                Message::Text(txt) => return Ok(Some(txt.to_string())),
                Message::Binary(bin) => {
                    return Ok(Some(String::from_utf8_lossy(&bin).into_owned()));
                }
                Message::Ping(payload) => {
                    self.stream
                        .send(Message::Pong(payload))
                        .await
                        .map_err(|err| {
                            DeepWickError::Transport(format!("WebSocket pong error: {err}"))
                        })?;
                }
                Message::Pong(_) | Message::Frame(_) => {}
                Message::Close(_) => {
                    return Err(DeepWickError::Transport(
                        "WebSocket closed by peer".to_string(),
                    ));
                }
            }
        }
    }

    pub async fn close(mut self) {
        let _ = self.stream.close(None).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_disallowed_host_and_remote_plaintext() {
        assert!(validate_ws_url(
            "wss://evil.example.com/v5/public/linear",
            &ALLOWED_BYBIT_WS_HOSTS
        )
        .is_err());
        assert!(validate_ws_url(
            "ws://stream.bybit.com/v5/public/linear",
            &ALLOWED_BYBIT_WS_HOSTS
        )
        .is_err());
        assert!(validate_ws_url(BYBIT_PUBLIC_LINEAR_WS_URL, &ALLOWED_BYBIT_WS_HOSTS).is_ok());
        assert!(validate_ws_url("ws://127.0.0.1:9999/ws", &["127.0.0.1"]).is_ok());
    }
}
