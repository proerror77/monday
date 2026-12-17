//! BSC (`eip155:56`) pinned-block batch RPC state reader, `QuoterV2` verifier,
//! and Binance Spot WebSocket `bookTicker` listener.

#![forbid(unsafe_code)]

use crate::clmm_quote::{spot_price_quote_per_base, PoolLiveState};
use crate::config::{DexKind, PoolConfig};
use alloy_primitives::aliases::U24;
use alloy_primitives::{Address, Bytes, B256, U256};
use alloy_sol_types::{sol, SolCall};
use futures_util::{SinkExt, StreamExt};
use hft_evm_chain_feed::{
    retry_on_state_lag, BlockTag, EvmBlockHeader, EvmFeedError, EvmRpcTransport, HttpEvmRpcClient,
    HttpEvmRpcClientConfig,
};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::sync::{mpsc, watch, RwLock};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

sol! {
    /// Unified `slot0()` ABI compatible with both PancakeSwap V3 (`uint32 feeProtocol`)
    /// and Uniswap V3 (`uint8 feeProtocol`, right-aligned in the same 32-byte ABI slot).
    interface IV3PoolState {
        function slot0() external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            uint32 feeProtocol,
            bool unlocked
        );

        function liquidity() external view returns (uint128);
    }

    interface IQuoterV2 {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            uint24 fee;
            uint160 sqrtPriceLimitX96;
        }

        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (
                uint256 amountOut,
                uint160 sqrtPriceX96After,
                uint32 initializedTicksCrossed,
                uint256 gasEstimate
            );
    }
}

#[derive(Debug, Error)]
pub enum FeedError {
    #[error("EVM RPC error: {0}")]
    Evm(#[from] EvmFeedError),
    #[error("HTTP error: {0}")]
    Http(String),
    #[error("ABI decode error: {0}")]
    Abi(String),
    #[error("unexpected batch response count: expected {expected}, got {actual}")]
    BatchLengthMismatch { expected: usize, actual: usize },
}

/// Live top-of-book quote from Binance Spot WebSocket `bookTicker`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CexTopOfBook {
    pub symbol: String,
    pub bid_price: f64,
    pub bid_qty: f64,
    pub ask_price: f64,
    pub ask_qty: f64,
    pub received_at_ms: u64,
}

/// Atomic single-block snapshot of all tracked BSC CLMM pools plus gas & BNB/USD reference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockSnapshot {
    pub block_number: u64,
    pub block_hash: B256,
    pub parent_hash: B256,
    pub block_timestamp_ms: u64,
    pub fetched_at_ms: u64,
    pub rpc_latency_ms: u64,
    pub gas_price_wei: u128,
    pub bnb_usd_price: f64,
    pub pools: HashMap<String, PoolLiveState>,
}

/// On-chain ground-truth output from `QuoterV2.quoteExactInputSingle` at a pinned block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoterV2Result {
    pub amount_out_raw: U256,
    pub sqrt_price_after: U256,
    pub initialized_ticks_crossed: u32,
    pub gas_estimate: u64,
}

/// Wall-clock UTC epoch milliseconds at the network I/O boundary.
#[expect(
    clippy::disallowed_methods,
    reason = "I/O boundary wall-clock timestamp for RPC latency and Binance quote freshness"
)]
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Encodes `slot0()` calldata (`0x3850c7bd`).
pub fn encode_slot0_call() -> Bytes {
    Bytes::from(IV3PoolState::slot0Call {}.abi_encode())
}

/// Encodes `liquidity()` calldata (`0x1a686502`).
pub fn encode_liquidity_call() -> Bytes {
    Bytes::from(IV3PoolState::liquidityCall {}.abi_encode())
}

/// Encodes `QuoterV2.quoteExactInputSingle` calldata (`0xc6a5026a`).
pub fn encode_quoter_v2_single_call(
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    fee_pips: u32,
) -> Bytes {
    let call = IQuoterV2::quoteExactInputSingleCall {
        params: IQuoterV2::QuoteExactInputSingleParams {
            tokenIn: token_in,
            tokenOut: token_out,
            amountIn: amount_in,
            fee: U24::from(fee_pips),
            sqrtPriceLimitX96: alloy_primitives::aliases::U160::ZERO,
        },
    };
    Bytes::from(call.abi_encode())
}

/// Decodes `(sqrtPriceX96, tick)` from a PancakeSwap V3 or Uniswap V3 `slot0()` return buffer.
pub fn decode_slot0_return(raw: &[u8]) -> Result<(U256, i32), FeedError> {
    let decoded = IV3PoolState::slot0Call::abi_decode_returns(raw)
        .map_err(|err| FeedError::Abi(format!("slot0 decode: {err}")))?;
    Ok((U256::from(decoded.sqrtPriceX96), decoded.tick.as_i32()))
}

/// Decodes active liquidity `u128` from a V3 pool `liquidity()` return buffer.
pub fn decode_liquidity_return(raw: &[u8]) -> Result<u128, FeedError> {
    let decoded = IV3PoolState::liquidityCall::abi_decode_returns(raw)
        .map_err(|err| FeedError::Abi(format!("liquidity decode: {err}")))?;
    Ok(decoded)
}

/// Decodes `QuoterV2.quoteExactInputSingle` return tuple.
pub fn decode_quoter_v2_return(raw: &[u8]) -> Result<QuoterV2Result, FeedError> {
    let decoded = IQuoterV2::quoteExactInputSingleCall::abi_decode_returns(raw)
        .map_err(|err| FeedError::Abi(format!("QuoterV2 decode: {err}")))?;
    let gas_estimate = u64::try_from(decoded.gasEstimate).unwrap_or(u64::MAX);
    Ok(QuoterV2Result {
        amount_out_raw: decoded.amountOut,
        sqrt_price_after: U256::from(decoded.sqrtPriceX96After),
        initialized_ticks_crossed: decoded.initializedTicksCrossed,
        gas_estimate,
    })
}

/// Concrete BSC HTTP + WebSocket RPC client reusing `hft-evm-chain-feed`.
pub struct BscFeedClient {
    http_url: String,
    rpc: HttpEvmRpcClient,
    http: reqwest::Client,
    next_rpc_id: AtomicU64,
}

impl BscFeedClient {
    pub fn new(
        http_url: impl Into<String>,
        ws_url: Option<String>,
        timeout_ms: u64,
    ) -> Result<Self, FeedError> {
        let http_url = http_url.into();
        let mut cfg = HttpEvmRpcClientConfig::new(http_url.clone())
            .with_timeout_ms(timeout_ms)
            .with_state_lag_backoff_ms(vec![150, 350, 700]);
        if let Some(ws) = ws_url {
            cfg = cfg.with_ws_url(ws);
        }
        let rpc = HttpEvmRpcClient::new(cfg)?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .redirect(Policy::none())
            .build()
            .map_err(|err| FeedError::Http(format!("build HTTP client: {err}")))?;
        Ok(Self {
            http_url,
            rpc,
            http,
            next_rpc_id: AtomicU64::new(1),
        })
    }

    fn alloc_id(&self) -> u64 {
        self.next_rpc_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Executes an EIP-1898 `{"blockHash": "0x..."}` pinned JSON-RPC batch of `eth_call` queries
    /// so every call executes against the exact block hash (never silently drifting across forks).
    async fn batch_eth_call_at_block_hash(
        &self,
        block_hash: B256,
        calls: &[(Address, Bytes)],
    ) -> Result<Vec<Bytes>, EvmFeedError> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::with_capacity(calls.len());
        let mut payload = Vec::with_capacity(calls.len());
        for (to, data) in calls {
            let id = self.alloc_id();
            ids.push(id);
            payload.push(build_eip1898_eth_call_request(id, *to, data, block_hash));
        }
        let resp = self
            .http
            .post(&self.http_url)
            .json(&payload)
            .send()
            .await
            .map_err(|err| EvmFeedError::RpcTransport(format!("batch eth_call HTTP: {err}")))?;
        if !resp.status().is_success() {
            return Err(EvmFeedError::RpcTransport(format!(
                "batch eth_call HTTP status {}",
                resp.status().as_u16()
            )));
        }
        let envelopes: Vec<Value> = resp
            .json()
            .await
            .map_err(|err| EvmFeedError::RpcProtocol(format!("batch eth_call JSON: {err}")))?;
        if envelopes.len() != calls.len() {
            return Err(EvmFeedError::RpcProtocol(format!(
                "batch eth_call count mismatch: expected {}, got {}",
                calls.len(),
                envelopes.len()
            )));
        }
        let expected_ids: HashSet<u64> = ids.iter().copied().collect();
        let mut by_id: HashMap<u64, Value> = HashMap::with_capacity(envelopes.len());
        for env in envelopes {
            let id = env
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| EvmFeedError::RpcProtocol("batch eth_call missing u64 id".into()))?;
            if !expected_ids.contains(&id) {
                return Err(EvmFeedError::RpcProtocol(format!(
                    "batch eth_call unexpected id {id}"
                )));
            }
            if by_id.insert(id, env).is_some() {
                return Err(EvmFeedError::RpcProtocol(format!(
                    "batch eth_call duplicate id {id}"
                )));
            }
        }
        let mut out = Vec::with_capacity(calls.len());
        for id in ids {
            let env = by_id.remove(&id).ok_or_else(|| {
                EvmFeedError::RpcProtocol(format!("batch eth_call missing id {id}"))
            })?;
            if let Some(err_obj) = env.get("error").filter(|v| !v.is_null()) {
                let code = err_obj
                    .get("code")
                    .and_then(Value::as_i64)
                    .unwrap_or(-32000);
                let message = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown RPC error")
                    .to_string();
                return Err(EvmFeedError::RpcRemote { code, message });
            }
            let hex_str = env
                .get("result")
                .and_then(Value::as_str)
                .ok_or_else(|| EvmFeedError::RpcProtocol("eth_call missing hex result".into()))?;
            let stripped = hex_str
                .strip_prefix("0x")
                .or_else(|| hex_str.strip_prefix("0X"))
                .unwrap_or(hex_str);
            let raw = hex::decode(stripped).map_err(|err| {
                EvmFeedError::RpcProtocol(format!("eth_call invalid hex result: {err}"))
            })?;
            out.push(Bytes::from(raw));
        }
        Ok(out)
    }

    pub async fn verify_chain_id(&self, expected: u64) -> Result<u64, FeedError> {
        let actual = self.rpc.eth_chain_id().await?;
        if actual != expected {
            return Err(FeedError::Evm(EvmFeedError::ChainIdMismatch {
                expected,
                actual,
            }));
        }
        Ok(actual)
    }

    pub async fn latest_header(&self) -> Result<Option<EvmBlockHeader>, FeedError> {
        Ok(self.rpc.eth_get_block_by_number(BlockTag::Latest).await?)
    }

    pub async fn subscribe_new_heads(
        &self,
        capacity: usize,
    ) -> Result<(mpsc::Receiver<EvmBlockHeader>, tokio::task::JoinHandle<()>), FeedError> {
        Ok(self.rpc.subscribe_new_heads(capacity).await?)
    }

    /// Queries `eth_gasPrice` in wei.
    pub async fn fetch_gas_price_wei(&self) -> Result<u128, FeedError> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_gasPrice",
            "params": [],
        });
        let resp = self
            .http
            .post(&self.http_url)
            .json(&body)
            .send()
            .await
            .map_err(|err| FeedError::Http(format!("eth_gasPrice HTTP: {err}")))?;
        if !resp.status().is_success() {
            return Err(FeedError::Http(format!(
                "eth_gasPrice status {}",
                resp.status().as_u16()
            )));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|err| FeedError::Http(format!("eth_gasPrice JSON: {err}")))?;
        let hex_str = val
            .get("result")
            .and_then(Value::as_str)
            .ok_or_else(|| FeedError::Http(format!("eth_gasPrice missing result: {val}")))?;
        let trimmed = hex_str
            .strip_prefix("0x")
            .or_else(|| hex_str.strip_prefix("0X"))
            .unwrap_or(hex_str);
        u128::from_str_radix(trimmed, 16)
            .map_err(|err| FeedError::Http(format!("eth_gasPrice hex parse {hex_str}: {err}")))
    }

    /// Fetches `slot0()` and `liquidity()` for every pool pinned to exact `header.hash`
    /// (EIP-1898 `{"blockHash": "0x..."}`) in ONE atomic JSON-RPC batch call so HTTP state
    /// can never silently diverge from the WebSocket header across a reorg or load-balanced fork.
    /// Fails closed if no live `WBNB/USDT` pool price is decoded in the block snapshot.
    pub async fn fetch_block_snapshot(
        &self,
        header: &EvmBlockHeader,
        pools: &[PoolConfig],
        gas_price_wei: u128,
    ) -> Result<BlockSnapshot, FeedError> {
        let started = Instant::now();
        let slot0_data = encode_slot0_call();
        let liq_data = encode_liquidity_call();

        let mut calls = Vec::with_capacity(pools.len() * 2);
        for pool in pools {
            calls.push((pool.address, slot0_data.clone()));
            calls.push((pool.address, liq_data.clone()));
        }

        let responses = retry_on_state_lag(&[150, 350, 700], || {
            self.batch_eth_call_at_block_hash(header.hash, &calls)
        })
        .await?;

        if responses.len() != calls.len() {
            return Err(FeedError::BatchLengthMismatch {
                expected: calls.len(),
                actual: responses.len(),
            });
        }

        let mut pool_states = HashMap::with_capacity(pools.len());
        let mut best_bnb_usd: Option<(u128, f64)> = None;

        for (idx, pool) in pools.iter().enumerate() {
            let slot0_bytes = &responses[idx * 2];
            let liq_bytes = &responses[idx * 2 + 1];
            let (sqrt_price_x96, tick) = match decode_slot0_return(slot0_bytes) {
                Ok(v) => v,
                Err(err) => {
                    warn!(pool_id = %pool.id, block = header.number, error = %err, "skipping pool slot0 decode failure");
                    continue;
                }
            };
            let liquidity = match decode_liquidity_return(liq_bytes) {
                Ok(v) => v,
                Err(err) => {
                    warn!(pool_id = %pool.id, block = header.number, error = %err, "skipping pool liquidity decode failure");
                    continue;
                }
            };
            let Some(spot) = spot_price_quote_per_base(pool, sqrt_price_x96) else {
                continue;
            };
            if pool.pair == "WBNB/USDT" && liquidity > 0 {
                match best_bnb_usd {
                    Some((prev_l, _)) if prev_l >= liquidity => {}
                    _ => best_bnb_usd = Some((liquidity, spot)),
                }
            }
            pool_states.insert(
                pool.id.clone(),
                PoolLiveState {
                    pool_id: pool.id.clone(),
                    sqrt_price_x96,
                    tick,
                    liquidity,
                    spot_price_quote_per_base: spot,
                },
            );
        }

        let Some((_, bnb_usd_price)) = best_bnb_usd else {
            return Err(FeedError::Http(format!(
                "missing live WBNB/USDT pool price at block {} ({:#x})",
                header.number, header.hash
            )));
        };
        let rpc_latency_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let fetched_at_ms = now_epoch_ms();

        Ok(BlockSnapshot {
            block_number: header.number,
            block_hash: header.hash,
            parent_hash: header.parent_hash,
            block_timestamp_ms: header.timestamp.saturating_mul(1_000),
            fetched_at_ms,
            rpc_latency_ms,
            gas_price_wei,
            bnb_usd_price,
            pools: pool_states,
        })
    }

    /// Executes an on-chain read-only `QuoterV2.quoteExactInputSingle` call pinned to exact
    /// `block_hash` (EIP-1898 `{"blockHash": "0x..."}`) so Stage 2 verification is cryptographically
    /// bound to the same block state as the initial pool snapshot.
    pub async fn verify_quoter_v2_single(
        &self,
        dex: DexKind,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        fee_pips: u32,
        block_hash: B256,
    ) -> Result<QuoterV2Result, FeedError> {
        let calldata = encode_quoter_v2_single_call(token_in, token_out, amount_in, fee_pips);
        let calls = [(dex.quoter_v2_address(), calldata)];
        let results = retry_on_state_lag(&[100, 250], || {
            self.batch_eth_call_at_block_hash(block_hash, &calls)
        })
        .await?;
        let raw = results.first().ok_or(FeedError::BatchLengthMismatch {
            expected: 1,
            actual: 0,
        })?;
        decode_quoter_v2_return(raw)
    }
}

/// Builds a JSON-RPC 2.0 `eth_call` request pinned to an exact EIP-1898 `blockHash`.
pub fn build_eip1898_eth_call_request(
    id: u64,
    to: Address,
    data: &Bytes,
    block_hash: B256,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "eth_call",
        "params": [
            {
                "to": format!("{to:#x}"),
                "data": format!("0x{}", hex::encode(data)),
            },
            {
                "blockHash": format!("{block_hash:#x}"),
            }
        ],
    })
}

/// Parses either a combined Binance stream frame (`{"stream":...,"data":{...}}`)
/// or a direct `bookTicker` payload into [`CexTopOfBook`].
pub fn parse_binance_book_ticker_frame(text: &str, received_at_ms: u64) -> Option<CexTopOfBook> {
    let val: Value = serde_json::from_str(text).ok()?;
    let data = val.get("data").unwrap_or(&val);
    let symbol = data.get("s")?.as_str()?.to_string();
    let bid_price: f64 = data.get("b")?.as_str()?.parse().ok()?;
    let bid_qty: f64 = data.get("B")?.as_str()?.parse().ok()?;
    let ask_price: f64 = data.get("a")?.as_str()?.parse().ok()?;
    let ask_qty: f64 = data.get("A")?.as_str()?.parse().ok()?;
    if !(bid_price.is_finite()
        && ask_price.is_finite()
        && bid_price > 0.0
        && ask_price > 0.0
        && bid_price <= ask_price)
    {
        return None;
    }
    Some(CexTopOfBook {
        symbol,
        bid_price,
        bid_qty,
        ask_price,
        ask_qty,
        received_at_ms,
    })
}

/// Spawns a background Binance Spot WebSocket `bookTicker` reader with automatic reconnect.
pub fn spawn_binance_book_ticker(
    ws_url: String,
    book: Arc<RwLock<HashMap<String, CexTopOfBook>>>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff_ms = 500u64;
        loop {
            if *shutdown.borrow() {
                break;
            }
            match tokio::time::timeout(
                Duration::from_secs(10),
                tokio_tungstenite::connect_async(&ws_url),
            )
            .await
            {
                Ok(Ok((mut ws_stream, _))) => {
                    info!(ws_url = %ws_url, "connected to Binance bookTicker WebSocket");
                    backoff_ms = 500;
                    loop {
                        tokio::select! {
                            _ = shutdown.changed() => {
                                if *shutdown.borrow() {
                                    let _ = ws_stream.close(None).await;
                                    return;
                                }
                            }
                            frame_res = tokio::time::timeout(Duration::from_secs(15), ws_stream.next()) => {
                                let frame = match frame_res {
                                    Ok(f) => f,
                                    Err(_) => {
                                        warn!("Binance bookTicker WS idle timeout elapsed; reconnecting");
                                        let _ = ws_stream.close(None).await;
                                        break;
                                    }
                                };
                                match frame {
                                    Some(Ok(Message::Text(text))) => {
                                        let ts = now_epoch_ms();
                                        if let Some(quote) = parse_binance_book_ticker_frame(text.as_str(), ts) {
                                            let mut guard = book.write().await;
                                            guard.insert(quote.symbol.clone(), quote);
                                        }
                                    }
                                    Some(Ok(Message::Ping(payload))) => {
                                        if ws_stream.send(Message::Pong(payload)).await.is_err() {
                                            break;
                                        }
                                    }
                                    Some(Ok(Message::Close(_))) | None => {
                                        warn!("Binance bookTicker WS closed; reconnecting");
                                        break;
                                    }
                                    Some(Err(err)) => {
                                        warn!(error = %err, "Binance bookTicker WS read error; reconnecting");
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                Ok(Err(err)) => {
                    warn!(error = %err, backoff_ms, "Binance bookTicker WS connect failed");
                }
                Err(_) => {
                    warn!(backoff_ms, "Binance bookTicker WS connect timed out");
                }
            }
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
            }
            backoff_ms = (backoff_ms.saturating_mul(2)).min(15_000);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BSC_USDT, BSC_WBNB};
    use alloy_primitives::aliases::{I24, U160};
    use alloy_sol_types::SolValue;

    #[test]
    fn slot0_decodes_both_pancake_uint32_and_uniswap_uint8_fee_protocol() {
        sol! {
            interface IUniswapV3Slot0 {
                function slot0() external view returns (
                    uint160 sqrtPriceX96,
                    int24 tick,
                    uint16 observationIndex,
                    uint16 observationCardinality,
                    uint16 observationCardinalityNext,
                    uint8 feeProtocol,
                    bool unlocked
                );
            }
        }
        let sqrt_p = U160::from(3_801_549_470_123_456_789_012_345_678u128);
        let tick = I24::try_from(-60_738i32).expect("i24");
        // PancakeSwap V3 packs 16-bit protocol fees into uint32 (> 255).
        let pancake_encoded =
            IV3PoolState::slot0Call::abi_encode_returns(&IV3PoolState::slot0Return {
                sqrtPriceX96: sqrt_p,
                tick,
                observationIndex: 12,
                observationCardinality: 100,
                observationCardinalityNext: 100,
                feeProtocol: 6_553_600,
                unlocked: true,
            });
        let (p_sqrt, p_tick) = decode_slot0_return(&pancake_encoded).expect("pancake decode");
        assert_eq!(p_sqrt, U256::from(sqrt_p));
        assert_eq!(p_tick, -60_738);

        // Uniswap V3 uses uint8 feeProtocol (<= 255) in the exact same 32-byte word.
        let uni_encoded =
            IUniswapV3Slot0::slot0Call::abi_encode_returns(&IUniswapV3Slot0::slot0Return {
                sqrtPriceX96: sqrt_p,
                tick,
                observationIndex: 4,
                observationCardinality: 50,
                observationCardinalityNext: 50,
                feeProtocol: 0,
                unlocked: true,
            });
        let (u_sqrt, u_tick) = decode_slot0_return(&uni_encoded).expect("uniswap decode");
        assert_eq!(u_sqrt, U256::from(sqrt_p));
        assert_eq!(u_tick, -60_738);
    }

    #[test]
    fn quoter_v2_selector_and_return_decoding() {
        let data = encode_quoter_v2_single_call(BSC_USDT, BSC_WBNB, U256::from(1_000u64), 100);
        assert_eq!(&data[..4], &[0xc6, 0xa5, 0x02, 0x6a]);

        let ret = (
            U256::from(2_305_130_000_000_000_000u128),
            U160::from(3_800_000_000_000_000_000_000_000_000u128),
            2u32,
            U256::from(115_000u64),
        )
            .abi_encode();
        let parsed = decode_quoter_v2_return(&ret).expect("decode quoter return");
        assert_eq!(parsed.initialized_ticks_crossed, 2);
        assert_eq!(parsed.gas_estimate, 115_000);
    }

    #[test]
    fn parses_binance_combined_book_ticker() {
        let raw = r#"{"stream":"bnbusdt@bookTicker","data":{"u":123,"s":"BNBUSDT","b":"434.25","B":"12.5","a":"434.26","A":"8.1"}}"#;
        let q = parse_binance_book_ticker_frame(raw, 1_700_000_000_000).expect("valid ticker");
        assert_eq!(q.symbol, "BNBUSDT");
        assert!((q.bid_price - 434.25).abs() < 1e-9);
        assert!((q.ask_price - 434.26).abs() < 1e-9);
        assert_eq!(q.received_at_ms, 1_700_000_000_000);
    }

    #[test]
    fn eip1898_eth_call_request_pins_exact_block_hash() {
        let hash = B256::repeat_byte(0x42);
        let data = encode_slot0_call();
        let req = build_eip1898_eth_call_request(7, BSC_USDT, &data, hash);
        assert_eq!(req["method"], "eth_call");
        assert_eq!(req["id"], 7);
        assert_eq!(req["params"][0]["data"], "0x3850c7bd");
        assert_eq!(req["params"][1]["blockHash"], format!("{hash:#x}"));
    }
}
