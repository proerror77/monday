//! Pure-Rust EVM JSON-RPC 2.0 HTTP + WebSocket `newHeads` transport.
//!
//! Strictly uses workspace `reqwest 0.12`, `tokio-tungstenite 0.26`, `serde_json`,
//! and patched `alloy-primitives` — zero `alloy-provider` or `alloy-rpc-client`.

#![forbid(unsafe_code)]

use crate::profile::{BlockTag, DEFAULT_STATE_LAG_BACKOFF_MS};
pub use crate::rpc_codec::parse_ws_new_head_frame;
use crate::rpc_codec::{
    extract_rpc_result, parse_b256_value, parse_block_header_value, parse_bytes_value,
    parse_log_value, parse_receipt_value, JsonRpcResponse,
};
use crate::types::{
    format_hex_u64, parse_hex_u64, BatchRpcRequest, BatchRpcResponse, EvmBlockHeader, EvmFeedError,
    EvmLog, EvmTransactionReceipt, LogFilter,
};
use alloy_primitives::{Address, Bytes, B256};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use reqwest::redirect::Policy;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::warn;

/// Default RPC HTTP request timeout (10 seconds).
pub const DEFAULT_RPC_TIMEOUT_MS: u64 = 10_000;

/// Default maximum inclusive block span per `eth_getLogs` chunk request.
pub const DEFAULT_MAX_LOG_BLOCK_RANGE: u64 = 1_000;

/// Mockable EVM JSON-RPC transport boundary supporting single, batched, and log queries.
#[async_trait]
pub trait EvmRpcTransport: Send + Sync {
    async fn eth_chain_id(&self) -> Result<u64, EvmFeedError>;
    async fn eth_block_number(&self) -> Result<u64, EvmFeedError>;
    async fn eth_get_block_by_number(
        &self,
        block: BlockTag,
    ) -> Result<Option<EvmBlockHeader>, EvmFeedError>;
    async fn eth_get_block_receipts(
        &self,
        block_hash: B256,
    ) -> Result<Option<Vec<EvmTransactionReceipt>>, EvmFeedError>;
    async fn eth_get_logs(&self, filter: &LogFilter) -> Result<Vec<EvmLog>, EvmFeedError>;
    async fn eth_get_code(&self, address: Address, block: BlockTag) -> Result<Bytes, EvmFeedError>;
    async fn eth_call(
        &self,
        to: Address,
        data: Bytes,
        block: BlockTag,
    ) -> Result<Bytes, EvmFeedError>;
    async fn eth_get_storage_at(
        &self,
        address: Address,
        slot: B256,
        block: BlockTag,
    ) -> Result<B256, EvmFeedError>;

    /// Executes a batch of read-only `eth_call` / `eth_getStorageAt` queries in order.
    async fn batch_state_queries(
        &self,
        queries: &[BatchRpcRequest],
    ) -> Result<Vec<BatchRpcResponse>, EvmFeedError> {
        let mut out = Vec::with_capacity(queries.len());
        for query in queries {
            match query {
                BatchRpcRequest::EthCall { to, data, block } => {
                    let res = self.eth_call(*to, data.clone(), *block).await?;
                    out.push(BatchRpcResponse::Bytes(res));
                }
                BatchRpcRequest::EthGetStorageAt {
                    address,
                    slot,
                    block,
                } => {
                    let res = self.eth_get_storage_at(*address, *slot, *block).await?;
                    out.push(BatchRpcResponse::Storage(res));
                }
            }
        }
        Ok(out)
    }
}

/// Configuration for [`HttpEvmRpcClient`].
#[derive(Debug, Clone)]
pub struct HttpEvmRpcClientConfig {
    pub http_url: String,
    pub ws_url: Option<String>,
    pub timeout_ms: u64,
    pub max_log_block_range: u64,
    pub state_lag_backoff_ms: Vec<u64>,
}

impl HttpEvmRpcClientConfig {
    pub fn new(http_url: impl Into<String>) -> Self {
        Self {
            http_url: http_url.into(),
            ws_url: None,
            timeout_ms: DEFAULT_RPC_TIMEOUT_MS,
            max_log_block_range: DEFAULT_MAX_LOG_BLOCK_RANGE,
            state_lag_backoff_ms: DEFAULT_STATE_LAG_BACKOFF_MS.to_vec(),
        }
    }

    pub fn with_ws_url(mut self, ws_url: impl Into<String>) -> Self {
        self.ws_url = Some(ws_url.into());
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    pub fn with_max_log_block_range(mut self, max_range: u64) -> Self {
        self.max_log_block_range = max_range;
        self
    }

    pub fn with_state_lag_backoff_ms(mut self, schedule_ms: Vec<u64>) -> Self {
        self.state_lag_backoff_ms = schedule_ms;
        self
    }
}

/// Concrete pure-Rust JSON-RPC 2.0 HTTP + WebSocket client.
#[derive(Debug)]
pub struct HttpEvmRpcClient {
    config: HttpEvmRpcClientConfig,
    http: reqwest::Client,
    next_id: AtomicU64,
}

impl HttpEvmRpcClient {
    pub fn new(config: HttpEvmRpcClientConfig) -> Result<Self, EvmFeedError> {
        if config.http_url.trim().is_empty() {
            return Err(EvmFeedError::InvalidConfig(
                "http_url cannot be empty".to_string(),
            ));
        }
        if config.timeout_ms == 0 {
            return Err(EvmFeedError::InvalidConfig(
                "timeout_ms must be > 0".to_string(),
            ));
        }
        if config.max_log_block_range == 0 {
            return Err(EvmFeedError::InvalidConfig(
                "max_log_block_range must be >= 1".to_string(),
            ));
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(config.timeout_ms))
            .redirect(Policy::none())
            .build()
            .map_err(|err| EvmFeedError::RpcTransport(format!("build HTTP client: {err}")))?;
        Ok(Self {
            config,
            http,
            next_id: AtomicU64::new(1),
        })
    }

    pub fn config(&self) -> &HttpEvmRpcClientConfig {
        &self.config
    }

    fn next_request_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn rpc_call(&self, method: &str, params: Value) -> Result<Value, EvmFeedError> {
        let id = self.next_request_id();
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let resp = self
            .http
            .post(&self.config.http_url)
            .json(&body)
            .send()
            .await
            .map_err(|err| EvmFeedError::RpcTransport(format!("{method} HTTP failed: {err}")))?;
        if !resp.status().is_success() {
            return Err(EvmFeedError::RpcTransport(format!(
                "{method} HTTP status {}",
                resp.status().as_u16()
            )));
        }
        let envelope: JsonRpcResponse = resp
            .json()
            .await
            .map_err(|err| EvmFeedError::RpcProtocol(format!("{method} JSON parse: {err}")))?;
        extract_rpc_result(envelope, id, method)
    }

    /// Subscribes to standard Ethereum `eth_subscribe("newHeads")` over WebSocket and
    /// streams parsed [`EvmBlockHeader`] values into the returned bounded channel.
    pub async fn subscribe_new_heads(
        &self,
        channel_capacity: usize,
    ) -> Result<(mpsc::Receiver<EvmBlockHeader>, tokio::task::JoinHandle<()>), EvmFeedError> {
        let ws_url = self.config.ws_url.as_deref().ok_or_else(|| {
            EvmFeedError::InvalidConfig("ws_url is required for newHeads subscription".to_string())
        })?;
        let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_url)
            .await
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

        let (tx, rx) = mpsc::channel(channel_capacity.max(1));
        let handle = tokio::spawn(async move {
            while let Some(frame) = ws_stream.next().await {
                let Ok(msg) = frame else {
                    warn!("EVM newHeads WS stream error; closing");
                    break;
                };
                match msg {
                    Message::Text(text) => {
                        if let Ok(Some(header)) = parse_ws_new_head_frame(text.as_str()) {
                            if tx.send(header).await.is_err() {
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

#[async_trait]
impl EvmRpcTransport for HttpEvmRpcClient {
    async fn eth_chain_id(&self) -> Result<u64, EvmFeedError> {
        let val = self.rpc_call("eth_chainId", json!([])).await?;
        let raw = val
            .as_str()
            .ok_or_else(|| EvmFeedError::RpcProtocol("eth_chainId expected hex string".into()))?;
        parse_hex_u64(raw)
    }

    async fn eth_block_number(&self) -> Result<u64, EvmFeedError> {
        let val = self.rpc_call("eth_blockNumber", json!([])).await?;
        let raw = val.as_str().ok_or_else(|| {
            EvmFeedError::RpcProtocol("eth_blockNumber expected hex string".into())
        })?;
        parse_hex_u64(raw)
    }

    async fn eth_get_block_by_number(
        &self,
        block: BlockTag,
    ) -> Result<Option<EvmBlockHeader>, EvmFeedError> {
        let val = self
            .rpc_call("eth_getBlockByNumber", json!([block.to_rpc_param(), false]))
            .await?;
        if val.is_null() {
            return Ok(None);
        }
        parse_block_header_value(&val).map(Some)
    }

    async fn eth_get_block_receipts(
        &self,
        block_hash: B256,
    ) -> Result<Option<Vec<EvmTransactionReceipt>>, EvmFeedError> {
        let val = self
            .rpc_call("eth_getBlockReceipts", json!([format!("{block_hash:#x}")]))
            .await?;
        if val.is_null() {
            return Ok(None);
        }
        let arr = val.as_array().ok_or_else(|| {
            EvmFeedError::RpcProtocol("eth_getBlockReceipts expected array or null".into())
        })?;
        let mut receipts = Vec::with_capacity(arr.len());
        for entry in arr {
            receipts.push(parse_receipt_value(entry)?);
        }
        Ok(Some(receipts))
    }

    async fn eth_get_logs(&self, filter: &LogFilter) -> Result<Vec<EvmLog>, EvmFeedError> {
        let mut obj = serde_json::Map::new();
        obj.insert(
            "fromBlock".to_string(),
            Value::String(format_hex_u64(filter.from_block)),
        );
        obj.insert(
            "toBlock".to_string(),
            Value::String(format_hex_u64(filter.to_block)),
        );
        if filter.addresses.len() == 1 {
            obj.insert(
                "address".to_string(),
                Value::String(format!("{:#x}", filter.addresses[0])),
            );
        } else if !filter.addresses.is_empty() {
            obj.insert(
                "address".to_string(),
                Value::Array(
                    filter
                        .addresses
                        .iter()
                        .map(|addr| Value::String(format!("{addr:#x}")))
                        .collect(),
                ),
            );
        }
        if !filter.topics.is_empty() {
            let topics = filter
                .topics
                .iter()
                .map(|slot| match slot {
                    None => Value::Null,
                    Some(list) if list.len() == 1 => Value::String(format!("{:#x}", list[0])),
                    Some(list) => Value::Array(
                        list.iter()
                            .map(|topic| Value::String(format!("{topic:#x}")))
                            .collect(),
                    ),
                })
                .collect();
            obj.insert("topics".to_string(), Value::Array(topics));
        }
        let val = self
            .rpc_call("eth_getLogs", json!([Value::Object(obj)]))
            .await?;
        let arr = val
            .as_array()
            .ok_or_else(|| EvmFeedError::RpcProtocol("eth_getLogs expected array".into()))?;
        let mut logs = Vec::with_capacity(arr.len());
        for item in arr {
            logs.push(parse_log_value(item)?);
        }
        Ok(logs)
    }

    async fn eth_get_code(&self, address: Address, block: BlockTag) -> Result<Bytes, EvmFeedError> {
        let val = self
            .rpc_call(
                "eth_getCode",
                json!([format!("{address:#x}"), block.to_rpc_param()]),
            )
            .await?;
        parse_bytes_value(&val, "eth_getCode")
    }

    async fn eth_call(
        &self,
        to: Address,
        data: Bytes,
        block: BlockTag,
    ) -> Result<Bytes, EvmFeedError> {
        let val = self
            .rpc_call(
                "eth_call",
                json!([{ "to": format!("{to:#x}"), "data": format!("{data:#x}") }, block.to_rpc_param()]),
            )
            .await?;
        parse_bytes_value(&val, "eth_call")
    }

    async fn eth_get_storage_at(
        &self,
        address: Address,
        slot: B256,
        block: BlockTag,
    ) -> Result<B256, EvmFeedError> {
        let val = self
            .rpc_call(
                "eth_getStorageAt",
                json!([
                    format!("{address:#x}"),
                    format!("{slot:#x}"),
                    block.to_rpc_param()
                ]),
            )
            .await?;
        parse_b256_value(&val, "eth_getStorageAt")
    }

    async fn batch_state_queries(
        &self,
        queries: &[BatchRpcRequest],
    ) -> Result<Vec<BatchRpcResponse>, EvmFeedError> {
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        let mut payload = Vec::with_capacity(queries.len());
        let mut ids = Vec::with_capacity(queries.len());
        for query in queries {
            let id = self.next_request_id();
            ids.push(id);
            let req = match query {
                BatchRpcRequest::EthCall { to, data, block } => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "eth_call",
                    "params": [{ "to": format!("{to:#x}"), "data": format!("{data:#x}") }, block.to_rpc_param()],
                }),
                BatchRpcRequest::EthGetStorageAt {
                    address,
                    slot,
                    block,
                } => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "eth_getStorageAt",
                    "params": [format!("{address:#x}"), format!("{slot:#x}"), block.to_rpc_param()],
                }),
            };
            payload.push(req);
        }
        let resp = self
            .http
            .post(&self.config.http_url)
            .json(&payload)
            .send()
            .await
            .map_err(|err| EvmFeedError::RpcTransport(format!("batch RPC HTTP failed: {err}")))?;
        if !resp.status().is_success() {
            return Err(EvmFeedError::RpcTransport(format!(
                "batch RPC HTTP status {}",
                resp.status().as_u16()
            )));
        }
        let envelopes: Vec<JsonRpcResponse> = resp
            .json()
            .await
            .map_err(|err| EvmFeedError::RpcProtocol(format!("batch RPC JSON parse: {err}")))?;
        let mut by_id: HashMap<u64, JsonRpcResponse> = HashMap::with_capacity(envelopes.len());
        for env in envelopes {
            if let Some(id) = env.id.as_u64() {
                by_id.insert(id, env);
            }
        }
        let mut results = Vec::with_capacity(queries.len());
        for (query, id) in queries.iter().zip(ids) {
            let env = by_id.remove(&id).ok_or_else(|| {
                EvmFeedError::RpcProtocol(format!("batch RPC missing response for id {id}"))
            })?;
            let value = extract_rpc_result(env, id, "batch_state_queries")?;
            match query {
                BatchRpcRequest::EthCall { .. } => {
                    results.push(BatchRpcResponse::Bytes(parse_bytes_value(
                        &value, "eth_call",
                    )?));
                }
                BatchRpcRequest::EthGetStorageAt { .. } => {
                    results.push(BatchRpcResponse::Storage(parse_b256_value(
                        &value,
                        "eth_getStorageAt",
                    )?));
                }
            }
        }
        Ok(results)
    }
}

/// Executes `eth_getLogs` over `[filter.from_block, filter.to_block]` with bounded range
/// chunking and automatic binary split-on-limit when an RPC node caps log result sizes.
pub async fn eth_get_logs_chunked<T: EvmRpcTransport + ?Sized>(
    transport: &T,
    filter: &LogFilter,
    max_block_range: u64,
) -> Result<Vec<EvmLog>, EvmFeedError> {
    if filter.from_block > filter.to_block {
        return Err(EvmFeedError::InvalidConfig(format!(
            "eth_getLogs from_block ({}) > to_block ({})",
            filter.from_block, filter.to_block
        )));
    }
    let chunk_span = max_block_range.max(1);
    let mut stack: Vec<(u64, u64)> = Vec::new();
    let mut cursor = filter.from_block;
    while cursor <= filter.to_block {
        let end = cursor
            .saturating_add(chunk_span.saturating_sub(1))
            .min(filter.to_block);
        stack.push((cursor, end));
        if end == u64::MAX {
            break;
        }
        cursor = end + 1;
    }
    stack.reverse();

    let mut collected = Vec::new();
    while let Some((from, to)) = stack.pop() {
        let sub_filter = LogFilter {
            from_block: from,
            to_block: to,
            addresses: filter.addresses.clone(),
            topics: filter.topics.clone(),
        };
        match transport.eth_get_logs(&sub_filter).await {
            Ok(mut logs) => collected.append(&mut logs),
            Err(err) if err.is_log_range_limit() && from < to => {
                let mid = from + (to - from) / 2;
                stack.push((mid + 1, to));
                stack.push((from, mid));
            }
            Err(err) => return Err(err),
        }
    }
    Ok(collected)
}

/// Retries an async RPC operation on transient state-lag errors using `backoff_ms`.
pub async fn retry_on_state_lag<T, F, Fut>(backoff_ms: &[u64], mut op: F) -> Result<T, EvmFeedError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, EvmFeedError>>,
{
    let mut attempt = 0usize;
    loop {
        match op().await {
            Ok(value) => return Ok(value),
            Err(err) if err.is_state_lag() => {
                if attempt >= backoff_ms.len() {
                    return Err(EvmFeedError::StateLagExhausted(err.to_string()));
                }
                let delay = backoff_ms[attempt];
                attempt += 1;
                if delay > 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
            }
            Err(err) => return Err(err),
        }
    }
}
