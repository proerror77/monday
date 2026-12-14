//! WebSocket 基元 - 高性能 WebSocket 客戶端
//! 專為 HFT 場景優化：TCP_NODELAY + 禁用壓縮 + 持久連接 + 零拷貝消息接口
use crate::latency::WsMessageMetrics;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use socket2::{SockRef, TcpKeepalive};
use std::fmt;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        client::IntoClientRequest,
        http::header::{HeaderName, HeaderValue},
        protocol::WebSocketConfig,
        Message,
    },
    MaybeTlsStream, WebSocketStream,
};
use tracing::{debug, error, info, trace, warn};

/// Zero-copy WebSocket frame preserving Text vs Binary distinction (required for
/// binary wire protocols such as Binance SBE where text frames carry JSON control/errors).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsFrame {
    Text(Bytes),
    Binary(Bytes),
}

impl WsFrame {
    #[inline]
    pub fn into_bytes(self) -> Bytes {
        match self {
            Self::Text(bytes) | Self::Binary(bytes) => bytes,
        }
    }
}

#[derive(Clone)]
pub struct WsClientConfig {
    pub url: String,
    pub heartbeat_interval: Duration,
    pub reconnect_interval: Duration,
    pub max_reconnect_attempts: u32,
    /// 啟用 TCP_NODELAY（禁用 Nagle 算法）以降低延遲
    pub tcp_nodelay: bool,
    /// 禁用 WebSocket 壓縮以降低 CPU 開銷和延遲
    pub disable_compression: bool,
    /// WebSocket 消息大小限制（字節）
    pub max_message_size: usize,
    /// WebSocket 幀大小限制（字節）
    pub max_frame_size: usize,
    /// Optional text heartbeat payload for exchanges that require application-level ping.
    pub heartbeat_text: Option<String>,
    /// Optional HTTP upgrade headers (e.g. `X-MBX-APIKEY` for Binance SBE streams).
    /// Header values are redacted in `Debug` output so API keys never leak to logs.
    pub headers: Vec<(String, String)>,
}

impl fmt::Debug for WsClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsClientConfig")
            .field("url", &self.url)
            .field("heartbeat_interval", &self.heartbeat_interval)
            .field("reconnect_interval", &self.reconnect_interval)
            .field("max_reconnect_attempts", &self.max_reconnect_attempts)
            .field("tcp_nodelay", &self.tcp_nodelay)
            .field("disable_compression", &self.disable_compression)
            .field("max_message_size", &self.max_message_size)
            .field("max_frame_size", &self.max_frame_size)
            .field("heartbeat_text", &self.heartbeat_text)
            .field("headers_count", &self.headers.len())
            .finish()
    }
}

impl Default for WsClientConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            heartbeat_interval: Duration::from_secs(30),
            reconnect_interval: Duration::from_secs(5),
            max_reconnect_attempts: 10,
            tcp_nodelay: true,         // HFT 必須啟用
            disable_compression: true, // HFT 必須禁用壓縮
            // Bitget/多品種訂閱時，單條 books/trade 訊息可能 >64KB
            // 提升上限以避免 "Space limit exceeded" 斷線
            max_message_size: 512 * 1024, // 512KB 訊息上限
            max_frame_size: 256 * 1024,   // 256KB 幀上限
            heartbeat_text: None,
            headers: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct WsMetrics {
    pub messages_sent: u64,
    pub messages_received: u64,
    pub reconnect_count: u32,
    pub last_heartbeat: Option<Instant>,
}

pub type WsConnection = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Safe kernel socket tuning parameters applied to HFT WebSocket connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WsSocketTuning {
    /// Disable Nagle's algorithm (`TCP_NODELAY`).
    pub tcp_nodelay: bool,
    /// Optional Linux `SO_BUSY_POLL` window in microseconds (best-effort; requires `CAP_NET_ADMIN`).
    pub busy_poll_us: Option<u32>,
    /// Enable Linux `TCP_QUICKACK` immediately after connect/upgrade.
    pub tcp_quickack: bool,
    /// Optional kernel `SO_RCVBUF` size in bytes (reduces drops/window stalls on L2 depth bursts).
    pub recv_buffer_bytes: Option<usize>,
    /// Optional kernel `SO_SNDBUF` size in bytes.
    pub send_buffer_bytes: Option<usize>,
    /// Optional TCP keepalive idle + probe interval in seconds.
    pub keepalive_secs: Option<u64>,
}

impl Default for WsSocketTuning {
    fn default() -> Self {
        Self {
            tcp_nodelay: true,
            busy_poll_us: None,
            tcp_quickack: true,
            recv_buffer_bytes: Some(2 * 1024 * 1024),
            send_buffer_bytes: Some(512 * 1024),
            keepalive_secs: Some(15),
        }
    }
}

impl WsSocketTuning {
    /// Builds default HFT socket tuning, optionally activating Linux `SO_BUSY_POLL` from
    /// `HFT_WS_BUSY_POLL_US` when set to a positive integer.
    pub fn from_env_with_nodelay(tcp_nodelay: bool) -> Self {
        let busy_poll_us = std::env::var("HFT_WS_BUSY_POLL_US")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|&us| us > 0);
        Self {
            tcp_nodelay,
            busy_poll_us,
            ..Self::default()
        }
    }
}

/// Applies low-latency socket tuning (`TCP_NODELAY`, RX/TX buffer sizes, fast TCP keepalive,
/// and best-effort Linux `TCP_QUICKACK` / `SO_BUSY_POLL`) directly on a `TcpStream`.
pub fn apply_tcp_socket_tuning(tcp: &TcpStream, tuning: WsSocketTuning) -> std::io::Result<()> {
    tcp.set_nodelay(tuning.tcp_nodelay)?;
    let sock = SockRef::from(tcp);
    if let Some(bytes) = tuning.recv_buffer_bytes {
        if let Err(error) = sock.set_recv_buffer_size(bytes) {
            debug!(bytes, %error, "best-effort SO_RCVBUF tuning skipped");
        }
    }
    if let Some(bytes) = tuning.send_buffer_bytes {
        if let Err(error) = sock.set_send_buffer_size(bytes) {
            debug!(bytes, %error, "best-effort SO_SNDBUF tuning skipped");
        }
    }
    if let Some(secs) = tuning.keepalive_secs.filter(|&s| s > 0) {
        let dur = Duration::from_secs(secs);
        let ka = TcpKeepalive::new().with_time(dur).with_interval(dur);
        if let Err(error) = sock.set_tcp_keepalive(&ka) {
            debug!(secs, %error, "best-effort TCP keepalive tuning skipped");
        }
    }
    #[cfg(target_os = "linux")]
    {
        if tuning.tcp_quickack {
            if let Err(error) = sock.set_tcp_quickack(true) {
                debug!(%error, "best-effort TCP_QUICKACK tuning skipped");
            }
        }
        if let Some(busy_poll_us) = tuning.busy_poll_us.filter(|&us| us > 0) {
            if let Err(error) = sock.set_busy_poll(busy_poll_us) {
                debug!(
                    busy_poll_us,
                    %error,
                    "best-effort SO_BUSY_POLL tuning skipped (requires CAP_NET_ADMIN)"
                );
            }
        }
    }
    Ok(())
}

/// Applies low-latency socket tuning through the TLS wrapper.
pub fn apply_ws_socket_tuning(
    stream: &MaybeTlsStream<TcpStream>,
    tuning: WsSocketTuning,
) -> std::io::Result<()> {
    match stream {
        MaybeTlsStream::Plain(tcp) => apply_tcp_socket_tuning(tcp, tuning),
        MaybeTlsStream::Rustls(tls) => apply_tcp_socket_tuning(tls.get_ref().0, tuning),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unsupported WebSocket TLS transport",
        )),
    }
}

/// Apply TCP_NODELAY and default low-latency socket tuning through the TLS wrapper.
pub fn set_ws_tcp_nodelay(
    stream: &MaybeTlsStream<TcpStream>,
    enabled: bool,
) -> std::io::Result<()> {
    apply_ws_socket_tuning(stream, WsSocketTuning::from_env_with_nodelay(enabled))
}

/// Best-effort re-arm of Linux `TCP_QUICKACK` after reading a WebSocket frame.
///
/// Linux resets `TCP_QUICKACK` after sending an ACK; re-arming it on request/response order and
/// private execution sockets prevents 40 ms delayed-ACK tail latency spikes. No-op on non-Linux.
#[inline]
pub fn rearm_ws_quickack(stream: &MaybeTlsStream<TcpStream>) {
    #[cfg(target_os = "linux")]
    {
        let tcp = match stream {
            MaybeTlsStream::Plain(tcp) => tcp,
            MaybeTlsStream::Rustls(tls) => tls.get_ref().0,
            _ => return,
        };
        let _ = SockRef::from(tcp).set_tcp_quickack(true);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = stream;
}

#[derive(Debug)]
pub struct WsClient {
    pub cfg: WsClientConfig,
    pub metrics: WsMetrics,
    connection: Option<WsConnection>,
}

impl WsClient {
    pub fn new(cfg: WsClientConfig) -> Self {
        Self {
            cfg,
            metrics: WsMetrics::default(),
            connection: None,
        }
    }

    pub async fn connect(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        info!(
            "連接到 WebSocket: {} (TCP_NODELAY: {}, 禁用壓縮: {})",
            self.cfg.url, self.cfg.tcp_nodelay, self.cfg.disable_compression
        );

        // 配置專為 HFT 優化的 WebSocket 設置
        let mut ws_config = WebSocketConfig::default();
        // 消息和幀大小限制
        ws_config.max_message_size = Some(self.cfg.max_message_size);
        ws_config.max_frame_size = Some(self.cfg.max_frame_size);
        // 增大寫入緩衝區以提高批量寫入效率
        ws_config.write_buffer_size = self.cfg.max_frame_size;
        ws_config.max_write_buffer_size = self.cfg.max_message_size;
        // 不接受未遮罩幀（安全考慮）
        ws_config.accept_unmasked_frames = false;
        let ws_config = Some(ws_config);

        let mut request = self.cfg.url.as_str().into_client_request()?;
        for (name, value) in &self.cfg.headers {
            let header_name = HeaderName::from_bytes(name.as_bytes())?;
            let header_value = HeaderValue::from_str(value)?;
            request.headers_mut().insert(header_name, header_value);
        }

        match connect_async_with_config(request, ws_config, self.cfg.tcp_nodelay).await {
            Ok((ws_stream, response)) => {
                info!("WebSocket 連接成功，狀態碼: {}", response.status());

                // 如果配置啟用了 TCP_NODELAY，設置 TCP 選項
                if self.cfg.tcp_nodelay {
                    if let Err(e) = set_ws_tcp_nodelay(ws_stream.get_ref(), true) {
                        warn!("無法設置 TCP_NODELAY: {}", e);
                    } else {
                        debug!("已啟用 TCP_NODELAY 以降低延遲");
                    }
                }

                self.connection = Some(ws_stream);
                Ok(())
            }
            Err(e) => {
                error!("WebSocket 連接失敗: {}", e);
                Err(Box::new(e))
            }
        }
    }

    pub async fn disconnect(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(mut conn) = self.connection.take() {
            trace!("正在關閉 WebSocket 連接");
            let _ = conn.close(None).await;
        }
        Ok(())
    }

    pub async fn send_message(
        &mut self,
        message: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(conn) = &mut self.connection {
            conn.send(Message::Text(message.to_string().into())).await?;
            self.metrics.messages_sent += 1;
            trace!("發送消息: {}", message);
            Ok(())
        } else {
            Err("WebSocket 未連接".into())
        }
    }

    pub async fn receive_message(
        &mut self,
    ) -> Result<Option<(String, WsMessageMetrics)>, Box<dyn std::error::Error + Send + Sync>> {
        loop {
            if let Some(conn) = &mut self.connection {
                if let Some(msg) = conn.next().await {
                    if self.cfg.tcp_nodelay {
                        rearm_ws_quickack(conn.get_ref());
                    }
                    let message = msg?;
                    let metrics = WsMessageMetrics::record_receive();
                    match message {
                        Message::Text(text) => {
                            if self.cfg.heartbeat_text.is_some() && text == "pong" {
                                self.metrics.last_heartbeat = Some(Instant::now());
                                continue;
                            }
                            self.metrics.messages_received += 1;
                            trace!("接收到消息: {}", text);
                            return Ok(Some((text.to_string(), metrics)));
                        }
                        Message::Ping(payload) => {
                            // 自動回應 Ping
                            conn.send(Message::Pong(payload)).await?;
                            self.metrics.last_heartbeat = Some(Instant::now());
                            continue;
                        }
                        Message::Pong(_) => {
                            self.metrics.last_heartbeat = Some(Instant::now());
                            continue;
                        }
                        Message::Close(_) => {
                            warn!("WebSocket 連接被遠程關閉");
                            self.connection = None;
                            return Ok(None);
                        }
                        Message::Binary(data) => {
                            // 對於二進制數據，轉換為 UTF-8
                            match String::from_utf8(data.to_vec()) {
                                Ok(text) => {
                                    self.metrics.messages_received += 1;
                                    return Ok(Some((text, metrics)));
                                }
                                Err(_) => {
                                    warn!("收到無法解析的二進制數據");
                                    continue;
                                }
                            }
                        }
                        Message::Frame(_) => continue,
                    }
                } else {
                    // 連接已斷開
                    self.connection = None;
                    return Ok(None);
                }
            } else {
                return Err("WebSocket 未連接".into());
            }
        }
    }

    /// Zero-copy receive interface preserving `WsFrame::Text` vs `WsFrame::Binary`.
    pub async fn receive_message_frame(
        &mut self,
    ) -> Result<Option<(WsFrame, WsMessageMetrics)>, Box<dyn std::error::Error + Send + Sync>> {
        loop {
            if let Some(conn) = &mut self.connection {
                if let Some(msg) = conn.next().await {
                    if self.cfg.tcp_nodelay {
                        rearm_ws_quickack(conn.get_ref());
                    }
                    let message = msg?;
                    let metrics = WsMessageMetrics::record_receive();
                    match message {
                        Message::Text(text) => {
                            if self.cfg.heartbeat_text.is_some() && text == "pong" {
                                self.metrics.last_heartbeat = Some(Instant::now());
                                continue;
                            }
                            self.metrics.messages_received += 1;
                            trace!("接收到文本消息 (零拷貝)");
                            // Utf8Bytes and Bytes share the same backing storage in tungstenite.
                            return Ok(Some((WsFrame::Text(Bytes::from(text)), metrics)));
                        }
                        Message::Binary(data) => {
                            self.metrics.messages_received += 1;
                            trace!("接收到二進制消息 (零拷貝)");
                            return Ok(Some((WsFrame::Binary(data), metrics)));
                        }
                        Message::Ping(payload) => {
                            // 自動回應 Ping
                            conn.send(Message::Pong(payload)).await?;
                            self.metrics.last_heartbeat = Some(Instant::now());
                            continue;
                        }
                        Message::Pong(_) => {
                            self.metrics.last_heartbeat = Some(Instant::now());
                            continue;
                        }
                        Message::Close(_) => {
                            warn!("WebSocket 連接被遠程關閉");
                            self.connection = None;
                            return Ok(None);
                        }
                        Message::Frame(_) => continue,
                    }
                } else {
                    // 連接已斷開
                    self.connection = None;
                    return Ok(None);
                }
            } else {
                return Err("WebSocket 未連接".into());
            }
        }
    }

    /// 零拷貝消息接收接口 - 返回 Bytes 而非 String
    ///
    /// 相比 receive_message()，此接口避免了 String 分配和 UTF-8 驗證開銷。
    /// 適合需要直接在原始字節上進行 JSON 解析的高性能場景。
    ///
    /// # 性能特性
    /// - 零數據拷貝：直接返回 WebSocket message 的底層緩衝區
    /// - 延遲 UTF-8 驗證：由調用方決定何時進行字符串轉換
    /// - SIMD JSON 友好：可直接傳遞給 simd-json 進行解析
    pub async fn receive_message_bytes(
        &mut self,
    ) -> Result<Option<(Bytes, WsMessageMetrics)>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self
            .receive_message_frame()
            .await?
            .map(|(frame, metrics)| (frame.into_bytes(), metrics)))
    }

    pub fn is_connected(&self) -> bool {
        self.connection.is_some()
    }

    pub async fn send_ping(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(conn) = &mut self.connection {
            if let Some(text) = &self.cfg.heartbeat_text {
                conn.send(Message::Text(text.clone().into())).await?;
                trace!("發送文本心跳: {}", text);
            } else {
                conn.send(Message::Ping(Vec::new().into())).await?;
                trace!("發送心跳 ping");
            }
            Ok(())
        } else {
            Err("WebSocket 未連接".into())
        }
    }
}

/// WebSocket 消息處理器特質（String 接口 - 向後兼容）
pub trait MessageHandler: Send + Sync {
    fn handle_message(
        &mut self,
        message: String,
        metrics: WsMessageMetrics,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
    fn handle_disconnect(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// 連接建立後調用，可用於發送訂閱消息
    fn handle_connected(
        &mut self,
        client: &mut WsClient,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let _ = client; // 默認實現不做任何事
        Ok(())
    }

    /// 連接建立後的異步初始化，可用於發送訂閱消息
    #[allow(clippy::type_complexity)]
    fn handle_connected_async<'a>(
        &'a mut self,
        client: &'a mut WsClient,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            // 默認調用同步版本
            self.handle_connected(client)
        })
    }
}

/// 零拷貝 WebSocket 消息處理器特質（Bytes 接口 - 高性能）
///
/// 此接口直接處理原始字節，避免 String 分配和 UTF-8 驗證開銷。
/// 適合需要在熱路徑上進行 JSON 解析的高頻交易場景。
pub trait BytesMessageHandler: Send + Sync {
    fn handle_message_bytes(
        &mut self,
        message: Bytes,
        metrics: WsMessageMetrics,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
    fn handle_disconnect(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// 連接建立後調用，可用於發送訂閱消息
    fn handle_connected(
        &mut self,
        client: &mut WsClient,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let _ = client; // 默認實現不做任何事
        Ok(())
    }

    /// 連接建立後的異步初始化，可用於發送訂閱消息
    #[allow(clippy::type_complexity)]
    fn handle_connected_async<'a>(
        &'a mut self,
        client: &'a mut WsClient,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            // 默認調用同步版本
            self.handle_connected(client)
        })
    }
}

/// 帶重連的 WebSocket 客戶端
pub struct ReconnectingWsClient {
    pub client: WsClient,
    reconnect_attempts: u32,
}

impl ReconnectingWsClient {
    pub fn new(config: WsClientConfig) -> Self {
        Self {
            client: WsClient::new(config),
            reconnect_attempts: 0,
        }
    }

    pub async fn connect_with_retry(
        &mut self,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        loop {
            match self.client.connect().await {
                Ok(()) => {
                    self.reconnect_attempts = 0;
                    return Ok(());
                }
                Err(e) => {
                    self.reconnect_attempts += 1;
                    self.client.metrics.reconnect_count += 1;

                    if self.reconnect_attempts >= self.client.cfg.max_reconnect_attempts {
                        error!(
                            "達到最大重連次數 ({}), 放棄連接",
                            self.client.cfg.max_reconnect_attempts
                        );
                        return Err(e);
                    }

                    warn!(
                        "連接失敗，{}秒後重試 (第 {} 次)",
                        self.client.cfg.reconnect_interval.as_secs(),
                        self.reconnect_attempts
                    );

                    tokio::time::sleep(self.client.cfg.reconnect_interval).await;
                }
            }
        }
    }

    pub async fn run_with_handler<H>(
        &mut self,
        mut handler: H,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    where
        H: MessageHandler + 'static,
    {
        self.connect_with_retry().await?;

        // 連接成功後調用處理器的異步初始化方法
        if let Err(e) = handler.handle_connected_async(&mut self.client).await {
            error!("處理器初始化失敗: {}", e);
            return Err(e);
        }

        // 創建心跳任務
        let (heartbeat_tx, mut heartbeat_rx) = mpsc::channel(1);
        let heartbeat_interval = self.client.cfg.heartbeat_interval;

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(heartbeat_interval);
            loop {
                interval.tick().await;
                if heartbeat_tx.send(()).await.is_err() {
                    break;
                }
            }
        });

        loop {
            tokio::select! {
                // 處理心跳
                _ = heartbeat_rx.recv() => {
                    if self.client.is_connected() {
                        if let Err(e) = self.client.send_ping().await {
                            warn!("發送心跳失敗: {}", e);
                            if let Err(e) = handler.handle_disconnect() {
                                error!("處理斷線事件失敗: {}", e);
                            }
                            self.connect_with_retry().await?;
                            if let Err(e) = handler.handle_connected_async(&mut self.client).await {
                                error!("重連後處理器初始化失敗: {}", e);
                                return Err(e);
                            }
                        }
                    }
                }

                // 處理消息
                msg_result = self.client.receive_message() => {
                    match msg_result {
                        Ok(Some((message, metrics))) => {
                            if let Err(e) = handler.handle_message(message, metrics) {
                                error!("處理消息失敗: {}", e);
                            }
                        }
                        Ok(None) => {
                            // 連接斷開或收到非文本消息
                            if !self.client.is_connected() {
                                warn!("WebSocket 連接已斷開，嘗試重連");
                                if let Err(e) = handler.handle_disconnect() {
                                    error!("處理斷線事件失敗: {}", e);
                                }
                                self.connect_with_retry().await?;
                                if let Err(e) = handler.handle_connected_async(&mut self.client).await {
                                    error!("重連後處理器初始化失敗: {}", e);
                                    return Err(e);
                                }
                            }
                        }
                        Err(e) => {
                            error!("接收消息失敗: {}", e);
                            if let Err(e) = handler.handle_disconnect() {
                                error!("處理斷線事件失敗: {}", e);
                            }
                            self.connect_with_retry().await?;
                            if let Err(e) = handler.handle_connected_async(&mut self.client).await {
                                error!("重連後處理器初始化失敗: {}", e);
                                return Err(e);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    #[tokio::test]
    async fn protocol_ping_is_consumed_internally_not_reported_as_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            socket
                .send(Message::Ping(b"heartbeat".to_vec().into()))
                .await
                .unwrap();
            socket
                .send(Message::Text("market-data".into()))
                .await
                .unwrap();
        });

        let mut client = WsClient::new(WsClientConfig {
            url: format!("ws://{address}"),
            ..Default::default()
        });
        client.connect().await.unwrap();
        let (payload, _) =
            tokio::time::timeout(Duration::from_secs(2), client.receive_message_bytes())
                .await
                .expect("client receive timeout")
                .expect("client receive error")
                .expect("connection closed after protocol ping");

        assert_eq!(payload.as_ref(), b"market-data");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn tcp_nodelay_reaches_the_underlying_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { listener.accept().await.unwrap().0 });
        let client = TcpStream::connect(address).await.unwrap();
        let _server = server.await.unwrap();
        let stream = MaybeTlsStream::Plain(client);

        set_ws_tcp_nodelay(&stream, true).unwrap();

        match stream {
            MaybeTlsStream::Plain(stream) => assert!(stream.nodelay().unwrap()),
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn custom_headers_are_redacted_in_debug_and_sent_on_upgrade_with_binary_frame_distinction(
    ) {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (hdr_tx, hdr_rx) = tokio::sync::oneshot::channel::<Option<String>>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut tx = Some(hdr_tx);
            #[allow(clippy::result_large_err)]
            let mut socket = tokio_tungstenite::accept_hdr_async(
                stream,
                move |req: &Request, response: Response| {
                    let key = req
                        .headers()
                        .get("x-mbx-apikey")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    if let Some(sender) = tx.take() {
                        let _ = sender.send(key);
                    }
                    Ok(response)
                },
            )
            .await
            .unwrap();
            socket
                .send(Message::Binary(vec![1, 2, 3, 4].into()))
                .await
                .unwrap();
            socket
                .send(Message::Text("{\"result\":null,\"id\":1}".into()))
                .await
                .unwrap();
        });

        let cfg = WsClientConfig {
            url: format!("ws://{address}"),
            headers: vec![(
                "X-MBX-APIKEY".to_string(),
                "super-secret-ed25519-key".to_string(),
            )],
            ..Default::default()
        };
        let debug_repr = format!("{cfg:?}");
        assert!(
            !debug_repr.contains("super-secret-ed25519-key"),
            "WsClientConfig Debug must redact header values: {debug_repr}"
        );
        assert!(debug_repr.contains("headers_count: 1"));

        let mut client = WsClient::new(cfg);
        client.connect().await.unwrap();
        assert_eq!(
            hdr_rx.await.unwrap().as_deref(),
            Some("super-secret-ed25519-key")
        );

        let (frame1, _) = client.receive_message_frame().await.unwrap().unwrap();
        assert_eq!(frame1, WsFrame::Binary(Bytes::from_static(&[1, 2, 3, 4])));
        let (frame2, _) = client.receive_message_frame().await.unwrap().unwrap();
        assert_eq!(
            frame2,
            WsFrame::Text(Bytes::from_static(b"{\"result\":null,\"id\":1}"))
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn socket_tuning_applies_nodelay_buffers_and_keepalive_safely() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let tuning = WsSocketTuning {
            tcp_nodelay: true,
            busy_poll_us: Some(50),
            tcp_quickack: true,
            recv_buffer_bytes: Some(256 * 1024),
            send_buffer_bytes: Some(256 * 1024),
            keepalive_secs: Some(15),
        };
        apply_tcp_socket_tuning(&stream, tuning).unwrap();
        assert!(stream.nodelay().unwrap());
        let sock = SockRef::from(&stream);
        assert!(sock.recv_buffer_size().unwrap() >= 64 * 1024);
        assert!(sock.send_buffer_size().unwrap() >= 64 * 1024);
        assert!(sock.keepalive().unwrap());
        accept.await.unwrap();
    }
}
