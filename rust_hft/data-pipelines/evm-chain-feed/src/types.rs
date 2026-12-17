//! Core wire types, error taxonomy, digest helpers, and lock-free atomic telemetry
//! counters for `hft-evm-chain-feed`.

#![forbid(unsafe_code)]

use crate::profile::BlockTag;
use alloy_primitives::{keccak256, Address, Bloom, BloomInput, Bytes, B256};
use hft_governance_contracts::cold_telemetry::OnchainStateCheck;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

/// Fail-closed error taxonomy for EVM RPC transport, verification, and backfill.
#[derive(Debug, Error)]
pub enum EvmFeedError {
    #[error("invalid EVM feed configuration: {0}")]
    InvalidConfig(String),
    #[error("unmapped Polymarket position {symbol} with quantity {qty}")]
    UnmappedPolymarketPosition {
        symbol: hft_core::Symbol,
        qty: hft_core::tick_lot::Decimal,
    },
    #[error("EVM RPC transport error: {0}")]
    RpcTransport(String),
    #[error("EVM RPC protocol error: {0}")]
    RpcProtocol(String),
    #[error("EVM RPC remote error {code}: {message}")]
    RpcRemote { code: i64, message: String },
    #[error("EVM chain_id mismatch: expected {expected}, got {actual}")]
    ChainIdMismatch { expected: u64, actual: u64 },
    #[error("contract {0} is not in the configured per-chain allowlist")]
    ContractNotAllowlisted(Address),
    #[error("contract {0} returned empty bytecode on eth_getCode")]
    EmptyContractCode(Address),
    #[error("contract {address} code_hash mismatch: expected {expected}, got {actual}")]
    CodeHashMismatch {
        address: Address,
        expected: B256,
        actual: B256,
    },
    #[error("ERC-20 {address} decimals invalid or mismatched: expected {expected}, got {actual}")]
    InvalidErc20Decimals {
        address: Address,
        expected: u8,
        actual: u64,
    },
    #[error("ERC-20 {address} symbol verification failed: {reason}")]
    InvalidErc20Symbol { address: Address, reason: String },
    #[error("receipt block_hash mismatch: expected {expected}, got {actual}")]
    ReceiptBlockHashMismatch { expected: B256, actual: B256 },
    #[error("receipt logsBloom mismatch at block {block_number} ({block_hash})")]
    BloomMismatch { block_number: u64, block_hash: B256 },
    #[error("backfill integrity failure at block {block_number}: {reason}")]
    BackfillIntegrity { block_number: u64, reason: String },
    #[error("RPC state lag retries exhausted: {0}")]
    StateLagExhausted(String),
    #[error("ABI decode error: {0}")]
    AbiDecode(String),
    #[error("backfill I/O error: {0}")]
    Io(String),
}

impl EvmFeedError {
    /// Returns `true` when this error looks like an RPC node lagging behind head state.
    pub fn is_state_lag(&self) -> bool {
        let msg = match self {
            Self::RpcRemote { message, .. }
            | Self::RpcTransport(message)
            | Self::RpcProtocol(message) => message.to_ascii_lowercase(),
            _ => return false,
        };
        [
            "missing trie node",
            "header not found",
            "block not found",
            "unknown block",
            "state not available",
            "beyond current head",
            "pruned",
            "distance to target block",
        ]
        .iter()
        .any(|needle| msg.contains(needle))
    }

    /// Returns `true` when `eth_getLogs` hit a response-size or block-range cap and should split.
    pub fn is_log_range_limit(&self) -> bool {
        let msg = match self {
            Self::RpcRemote { code, message } => {
                if *code == -32005 || *code == -32602 {
                    let lower = message.to_ascii_lowercase();
                    if lower.contains("limit")
                        || lower.contains("range")
                        || lower.contains("more than")
                        || lower.contains("too many")
                        || lower.contains("exceed")
                    {
                        return true;
                    }
                }
                message.to_ascii_lowercase()
            }
            _ => return false,
        };
        [
            "query returned more than",
            "log response size exceeded",
            "block range",
            "too many results",
            "exceed max",
            "max range",
        ]
        .iter()
        .any(|needle| msg.contains(needle))
    }
}

/// Minimal EVM block header fields required for finality, reorg, and bloom verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvmBlockHeader {
    pub number: u64,
    pub hash: B256,
    pub parent_hash: B256,
    pub timestamp: u64,
    pub logs_bloom: Bloom,
    /// Ordered transaction hashes from `eth_getBlockByNumber(tag, false)`; `None` on raw WS `newHeads`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transactions: Option<Vec<B256>>,
}

/// Single EVM event log emitted by a transaction receipt or `eth_getLogs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvmLog {
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Bytes,
    pub block_number: u64,
    pub block_hash: B256,
    pub transaction_hash: B256,
    pub transaction_index: u64,
    pub log_index: u64,
    #[serde(default)]
    pub removed: bool,
}

/// Single EVM transaction receipt returned by `eth_getBlockReceipts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvmTransactionReceipt {
    pub transaction_hash: B256,
    pub transaction_index: u64,
    pub block_hash: B256,
    pub block_number: u64,
    pub status: bool,
    pub logs_bloom: Bloom,
    pub logs: Vec<EvmLog>,
}

/// Range filter for `eth_getLogs` (used for historical backfill, never unfinalized heads).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogFilter {
    pub from_block: u64,
    pub to_block: u64,
    pub addresses: Vec<Address>,
    pub topics: Vec<Option<Vec<B256>>>,
}

/// Batched read-only JSON-RPC state query used by window-boundary state self-checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchRpcRequest {
    EthCall {
        to: Address,
        data: Bytes,
        block: BlockTag,
    },
    EthGetStorageAt {
        address: Address,
        slot: B256,
        block: BlockTag,
    },
}

/// Typed result corresponding 1:1 with [`BatchRpcRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchRpcResponse {
    Bytes(Bytes),
    Storage(B256),
}

/// Events emitted by the speculative head processor and finality verifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainFeedEvent {
    SpeculativeBlock {
        chain_id: u64,
        header: Box<EvmBlockHeader>,
        receipts: Vec<EvmTransactionReceipt>,
        events_digest: B256,
    },
    CanonicalBlockVerified {
        chain_id: u64,
        block_number: u64,
        block_hash: B256,
    },
    ReorgDetected {
        chain_id: u64,
        common_ancestor_block: Option<u64>,
        old_tip_hash: B256,
        new_tip_hash: B256,
        requires_resync: bool,
    },
    BloomVerificationTimeout {
        chain_id: u64,
        block_number: u64,
        block_hash: B256,
    },
    StateDriftDetected {
        chain_id: u64,
        block_number: u64,
        reason: String,
    },
}

/// Fail-closed fault class translated into `FeedValidityGate` / `Engine` cancel-all escalation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnchainFeedFault {
    ReorgResyncRequired {
        chain_id: u64,
        common_ancestor_block: Option<u64>,
        old_tip_hash: B256,
        new_tip_hash: B256,
    },
    BloomVerificationTimeout {
        chain_id: u64,
        block_number: u64,
        block_hash: B256,
    },
    WindowStateDrift {
        chain_id: u64,
        block_number: u64,
        reason: String,
    },
}

impl OnchainFeedFault {
    /// Static reason label recorded for protective cancel-all diagnostics.
    pub const fn reason_label(&self) -> &'static str {
        match self {
            Self::ReorgResyncRequired { .. } => "onchain reorg resync required",
            Self::BloomVerificationTimeout { .. } => "onchain receipt bloom verification timeout",
            Self::WindowStateDrift { .. } => "onchain window state self-check drift",
        }
    }

    /// Extracts an escalation fault from a [`ChainFeedEvent`] when fail-closed gating is required.
    pub fn from_feed_event(event: &ChainFeedEvent) -> Option<Self> {
        match event {
            ChainFeedEvent::ReorgDetected {
                chain_id,
                common_ancestor_block,
                old_tip_hash,
                new_tip_hash,
                ..
            } => Some(Self::ReorgResyncRequired {
                chain_id: *chain_id,
                common_ancestor_block: *common_ancestor_block,
                old_tip_hash: *old_tip_hash,
                new_tip_hash: *new_tip_hash,
            }),
            ChainFeedEvent::BloomVerificationTimeout {
                chain_id,
                block_number,
                block_hash,
            } => Some(Self::BloomVerificationTimeout {
                chain_id: *chain_id,
                block_number: *block_number,
                block_hash: *block_hash,
            }),
            ChainFeedEvent::StateDriftDetected {
                chain_id,
                block_number,
                reason,
            } => Some(Self::WindowStateDrift {
                chain_id: *chain_id,
                block_number: *block_number,
                reason: reason.clone(),
            }),
            ChainFeedEvent::SpeculativeBlock { .. }
            | ChainFeedEvent::CanonicalBlockVerified { .. } => None,
        }
    }
}

/// Lock-free atomic counters backing `#/$defs/onchainStateCheck` cold telemetry snapshots.
#[derive(Debug, Default)]
pub struct OnchainFeedMetricsAtomic {
    reorg_resync_count: AtomicU64,
    window_drift_count: AtomicU64,
    bloom_retry_timeouts: AtomicU64,
    last_verified_block: AtomicU64,
}

impl OnchainFeedMetricsAtomic {
    pub const fn new() -> Self {
        Self {
            reorg_resync_count: AtomicU64::new(0),
            window_drift_count: AtomicU64::new(0),
            bloom_retry_timeouts: AtomicU64::new(0),
            last_verified_block: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn record_reorg_resync(&self) {
        self.reorg_resync_count.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_window_drift(&self) {
        self.window_drift_count.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_bloom_retry_timeout(&self) {
        self.bloom_retry_timeouts.fetch_add(1, Ordering::Relaxed);
    }

    /// Monotonically advances `last_verified_block` via lock-free `fetch_max`.
    #[inline]
    pub fn record_verified_block(&self, block_number: u64) {
        self.last_verified_block
            .fetch_max(block_number, Ordering::Release);
    }

    #[inline]
    pub fn reorg_resync_count(&self) -> u64 {
        self.reorg_resync_count.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn window_drift_count(&self) -> u64 {
        self.window_drift_count.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn bloom_retry_timeouts(&self) -> u64 {
        self.bloom_retry_timeouts.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn last_verified_block(&self) -> u64 {
        self.last_verified_block.load(Ordering::Acquire)
    }

    /// Captures a frozen `#/$defs/onchainStateCheck` snapshot for cold rollup emission.
    ///
    /// Loads `last_verified_block` (`Acquire`) before fault counters so any counter updates
    /// preceding `record_verified_block` (`Release`) are observed consistently.
    pub fn snapshot(&self, chain_id: u64, venue: impl Into<String>) -> OnchainStateCheck {
        let last_verified_block = self.last_verified_block();
        OnchainStateCheck {
            chain_id,
            venue: venue.into(),
            reorg_resync_count: self.reorg_resync_count(),
            window_drift_count: self.window_drift_count(),
            bloom_retry_timeouts: self.bloom_retry_timeouts(),
            last_verified_block,
            chain_ref: None,
        }
    }
}

/// Formats a `u64` quantity into canonical lowercase `0x`-prefixed JSON-RPC hex.
pub fn format_hex_u64(value: u64) -> String {
    format!("0x{value:x}")
}

/// Strictly parses a `0x`-prefixed JSON-RPC hex quantity into `u64`.
pub fn parse_hex_u64(raw: &str) -> Result<u64, EvmFeedError> {
    let trimmed = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .ok_or_else(|| {
            EvmFeedError::RpcProtocol(format!("expected 0x hex quantity, got '{raw}'"))
        })?;
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(EvmFeedError::RpcProtocol(format!(
            "invalid hex quantity '{raw}'"
        )));
    }
    u64::from_str_radix(trimmed, 16)
        .map_err(|err| EvmFeedError::RpcProtocol(format!("invalid hex quantity '{raw}': {err}")))
}

/// Recomputes an Ethereum EIP-1 / yellow-paper `logsBloom` directly from `logs`.
pub fn compute_logs_bloom(logs: &[EvmLog]) -> Bloom {
    let mut bloom = Bloom::ZERO;
    for log in logs {
        bloom.accrue(BloomInput::Raw(log.address.as_slice()));
        for topic in &log.topics {
            bloom.accrue(BloomInput::Raw(topic.as_slice()));
        }
    }
    bloom
}

/// Computes the exact bitwise-OR of all transaction receipt `logs_bloom` filters.
pub fn combine_receipt_blooms(receipts: &[EvmTransactionReceipt]) -> Bloom {
    let mut combined = Bloom::ZERO;
    for receipt in receipts {
        for (dst, src) in combined.0.iter_mut().zip(receipt.logs_bloom.0.iter()) {
            *dst |= *src;
        }
    }
    combined
}

/// Computes a deterministic `keccak256` digest over ordered non-removed logs.
pub fn compute_logs_digest(logs: &[EvmLog]) -> B256 {
    let mut buf = Vec::new();
    for log in logs {
        if log.removed {
            continue;
        }
        buf.extend_from_slice(log.address.as_slice());
        buf.extend_from_slice(&log.block_number.to_be_bytes());
        buf.extend_from_slice(&log.transaction_index.to_be_bytes());
        buf.extend_from_slice(&log.log_index.to_be_bytes());
        buf.extend_from_slice(&(log.topics.len() as u32).to_be_bytes());
        for topic in &log.topics {
            buf.extend_from_slice(topic.as_slice());
        }
        buf.extend_from_slice(&(log.data.len() as u32).to_be_bytes());
        buf.extend_from_slice(log.data.as_ref());
    }
    keccak256(&buf)
}

/// Computes a deterministic `keccak256` digest over all logs across ordered transaction receipts.
pub fn compute_receipts_log_digest(receipts: &[EvmTransactionReceipt]) -> B256 {
    let mut all_logs = Vec::new();
    for receipt in receipts {
        all_logs.extend(receipt.logs.iter().cloned());
    }
    all_logs.sort_by_key(|log| (log.transaction_index, log.log_index));
    compute_logs_digest(&all_logs)
}
