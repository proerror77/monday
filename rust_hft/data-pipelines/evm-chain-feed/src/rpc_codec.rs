//! JSON-RPC 2.0 envelope, header, receipt, log, and WS `newHeads` frame decoders.

#![forbid(unsafe_code)]

use crate::types::{parse_hex_u64, EvmBlockHeader, EvmFeedError, EvmLog, EvmTransactionReceipt};
use alloy_primitives::{Address, Bloom, Bytes, B256};
use serde::Deserialize;
use serde_json::Value;

fn deserialize_present_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
pub(crate) struct JsonRpcResponse {
    #[serde(default)]
    pub(crate) id: Value,
    #[serde(default, deserialize_with = "deserialize_present_value")]
    pub(crate) result: Option<Value>,
    #[serde(default)]
    pub(crate) error: Option<JsonRpcError>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct JsonRpcError {
    pub(crate) code: i64,
    pub(crate) message: String,
}

pub(crate) fn extract_rpc_result(
    envelope: JsonRpcResponse,
    expected_id: u64,
    method: &str,
) -> Result<Value, EvmFeedError> {
    if let Some(error) = envelope.error {
        return Err(EvmFeedError::RpcRemote {
            code: error.code,
            message: error.message,
        });
    }
    if envelope.id.as_u64() != Some(expected_id) {
        return Err(EvmFeedError::RpcProtocol(format!(
            "{method} response id mismatch: expected {expected_id}, got {}",
            envelope.id
        )));
    }
    envelope
        .result
        .ok_or_else(|| EvmFeedError::RpcProtocol(format!("{method} missing result field")))
}

/// Parses a standard JSON-RPC `eth_subscription` `newHeads` WebSocket text frame.
pub fn parse_ws_new_head_frame(raw: &str) -> Result<Option<EvmBlockHeader>, EvmFeedError> {
    parse_ws_subscription_frame(raw, None)
}

/// Parses an `eth_subscription` `newHeads` frame, enforcing subscription ID match when supplied
/// and surfacing malformed `eth_subscription` payloads as errors rather than discarding them.
pub(crate) fn parse_ws_subscription_frame(
    raw: &str,
    expected_subscription: Option<&str>,
) -> Result<Option<EvmBlockHeader>, EvmFeedError> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|err| EvmFeedError::RpcProtocol(format!("WS JSON parse: {err}")))?;
    if val.get("method").and_then(Value::as_str) != Some("eth_subscription") {
        return Ok(None);
    }
    let params = val
        .get("params")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            EvmFeedError::RpcProtocol("WS eth_subscription missing params object".into())
        })?;
    if let Some(expected_sub) = expected_subscription {
        let actual_sub = params
            .get("subscription")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                EvmFeedError::RpcProtocol("WS eth_subscription missing subscription id".into())
            })?;
        if actual_sub != expected_sub {
            return Ok(None);
        }
    }
    let result = params.get("result").ok_or_else(|| {
        EvmFeedError::RpcProtocol("WS eth_subscription missing params.result".into())
    })?;
    parse_block_header_value(result).map(Some)
}

/// Parses the initial JSON-RPC response acknowledging `eth_subscribe("newHeads")`.
/// Returns `Ok(None)` for unrelated non-matching notifications while waiting for the ack,
/// `Ok(Some(subscription_id))` on valid subscription ack, and `Err(...)` on RPC error or
/// malformed response matching `expected_id`.
pub(crate) fn parse_ws_subscribe_ack(
    raw: &str,
    expected_id: u64,
) -> Result<Option<String>, EvmFeedError> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|err| EvmFeedError::RpcProtocol(format!("WS subscribe ack JSON parse: {err}")))?;
    if val.get("method").is_some() && val.get("id").is_none() {
        return Ok(None);
    }
    let envelope: JsonRpcResponse = serde_json::from_value(val)
        .map_err(|err| EvmFeedError::RpcProtocol(format!("WS subscribe ack envelope: {err}")))?;
    if envelope.id.as_u64() != Some(expected_id) {
        return Ok(None);
    }
    let result = extract_rpc_result(envelope, expected_id, "eth_subscribe")?;
    let sub_id = result
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            EvmFeedError::RpcProtocol(
                "eth_subscribe response expected non-empty subscription id string".into(),
            )
        })?;
    Ok(Some(sub_id.to_string()))
}

pub(crate) fn parse_block_header_value(val: &Value) -> Result<EvmBlockHeader, EvmFeedError> {
    let number = parse_hex_u64(require_str(val, "number")?)?;
    let hash = parse_b256_str(require_str(val, "hash")?, "block.hash")?;
    let parent_hash = parse_b256_str(require_str(val, "parentHash")?, "block.parentHash")?;
    let timestamp = parse_hex_u64(require_str(val, "timestamp")?)?;
    let logs_bloom = parse_bloom_str(require_str(val, "logsBloom")?)?;
    let transactions = match val.get("transactions") {
        None => None,
        Some(raw_txs) => {
            let arr = raw_txs.as_array().ok_or_else(|| {
                EvmFeedError::RpcProtocol("block.transactions expected array".into())
            })?;
            let mut hashes = Vec::with_capacity(arr.len());
            for entry in arr {
                let hash_str = if let Some(raw) = entry.as_str() {
                    raw
                } else if let Some(raw) = entry.get("hash").and_then(Value::as_str) {
                    raw
                } else {
                    return Err(EvmFeedError::RpcProtocol(
                        "block.transactions entry must be tx hash string or object with hash"
                            .into(),
                    ));
                };
                hashes.push(parse_b256_str(hash_str, "block.transactions[]")?);
            }
            Some(hashes)
        }
    };
    Ok(EvmBlockHeader {
        number,
        hash,
        parent_hash,
        timestamp,
        logs_bloom,
        transactions,
    })
}

pub(crate) fn parse_receipt_value(val: &Value) -> Result<EvmTransactionReceipt, EvmFeedError> {
    let transaction_hash = parse_b256_str(
        require_str(val, "transactionHash")?,
        "receipt.transactionHash",
    )?;
    let transaction_index = parse_hex_u64(require_str(val, "transactionIndex")?)?;
    let block_hash = parse_b256_str(require_str(val, "blockHash")?, "receipt.blockHash")?;
    let block_number = parse_hex_u64(require_str(val, "blockNumber")?)?;
    let status = match val.get("status").and_then(Value::as_str) {
        Some(raw) => parse_hex_u64(raw)? != 0,
        None => true,
    };
    let logs_bloom = parse_bloom_str(require_str(val, "logsBloom")?)?;
    let logs_arr = val
        .get("logs")
        .and_then(Value::as_array)
        .ok_or_else(|| EvmFeedError::RpcProtocol("receipt missing logs array".into()))?;
    let mut logs = Vec::with_capacity(logs_arr.len());
    for entry in logs_arr {
        logs.push(parse_log_value(entry)?);
    }
    Ok(EvmTransactionReceipt {
        transaction_hash,
        transaction_index,
        block_hash,
        block_number,
        status,
        logs_bloom,
        logs,
    })
}

pub(crate) fn parse_log_value(val: &Value) -> Result<EvmLog, EvmFeedError> {
    let address: Address = require_str(val, "address")?
        .parse()
        .map_err(|err| EvmFeedError::RpcProtocol(format!("invalid log.address: {err}")))?;
    let topics_arr = val
        .get("topics")
        .and_then(Value::as_array)
        .ok_or_else(|| EvmFeedError::RpcProtocol("log missing topics array".into()))?;
    let mut topics = Vec::with_capacity(topics_arr.len());
    for entry in topics_arr {
        let raw = entry
            .as_str()
            .ok_or_else(|| EvmFeedError::RpcProtocol("log topic must be hex string".into()))?;
        topics.push(parse_b256_str(raw, "log.topic")?);
    }
    let data = parse_bytes_str(require_str(val, "data")?, "log.data")?;
    let block_number = parse_hex_u64(require_str(val, "blockNumber")?)?;
    let block_hash = parse_b256_str(require_str(val, "blockHash")?, "log.blockHash")?;
    let transaction_hash =
        parse_b256_str(require_str(val, "transactionHash")?, "log.transactionHash")?;
    let transaction_index = parse_hex_u64(require_str(val, "transactionIndex")?)?;
    let log_index = parse_hex_u64(require_str(val, "logIndex")?)?;
    let removed = match val.get("removed") {
        None => false,
        Some(Value::Bool(removed)) => *removed,
        Some(_) => {
            return Err(EvmFeedError::RpcProtocol(
                "log.removed must be boolean".into(),
            ))
        }
    };
    Ok(EvmLog {
        address,
        topics,
        data,
        block_number,
        block_hash,
        transaction_hash,
        transaction_index,
        log_index,
        removed,
    })
}

fn require_str<'a>(val: &'a Value, field: &str) -> Result<&'a str, EvmFeedError> {
    val.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| EvmFeedError::RpcProtocol(format!("missing string field '{field}'")))
}

pub(crate) fn parse_b256_value(val: &Value, field: &str) -> Result<B256, EvmFeedError> {
    let raw = val
        .as_str()
        .ok_or_else(|| EvmFeedError::RpcProtocol(format!("{field} expected 32-byte hex string")))?;
    parse_b256_str(raw, field)
}

fn parse_b256_str(raw: &str, field: &str) -> Result<B256, EvmFeedError> {
    raw.parse::<B256>()
        .map_err(|err| EvmFeedError::RpcProtocol(format!("invalid {field} '{raw}': {err}")))
}

fn parse_bloom_str(raw: &str) -> Result<Bloom, EvmFeedError> {
    raw.parse::<Bloom>()
        .map_err(|err| EvmFeedError::RpcProtocol(format!("invalid logsBloom '{raw}': {err}")))
}

pub(crate) fn parse_bytes_value(val: &Value, field: &str) -> Result<Bytes, EvmFeedError> {
    let raw = val
        .as_str()
        .ok_or_else(|| EvmFeedError::RpcProtocol(format!("{field} expected hex bytes string")))?;
    parse_bytes_str(raw, field)
}

fn parse_bytes_str(raw: &str, field: &str) -> Result<Bytes, EvmFeedError> {
    raw.parse::<Bytes>()
        .map_err(|err| EvmFeedError::RpcProtocol(format!("invalid {field} hex bytes: {err}")))
}
