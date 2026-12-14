//! Atomic per-block `staging -> verify -> promote` historical/catch-up backfill coordinator.
//!
//! Stages block headers and receipts in isolation, verifies contiguous parent-hash linkage,
//! receipt `block_hash`/`block_number` binding, `logsBloom` integrity, and optional caller
//! boundary checks, and ONLY promotes upon 100% verification success (zero partial writes).

#![forbid(unsafe_code)]

use crate::profile::{BlockTag, ChainFinalityProfile};
use crate::rpc::{retry_on_state_lag, EvmRpcTransport};
use crate::speculative::receipts_match_header;
use crate::types::{
    compute_receipts_log_digest, EvmBlockHeader, EvmFeedError, EvmTransactionReceipt,
};
use alloy_primitives::{keccak256, B256};
use hft_fs_safety::{
    ensure_real_directory, read_bound_regular, sha256_bytes, write_atomic_noclobber, WritePolicy,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Default maximum blocks fetched and promoted per atomic backfill chunk.
pub const DEFAULT_MAX_BACKFILL_CHUNK_BLOCKS: u64 = 64;

/// Hard upper bound on a single atomic backfill chunk to prevent unbounded staging allocations.
pub const MAX_BACKFILL_CHUNK_BLOCKS: u64 = 10_000;

/// Single verified block inside a promoted [`BackfillBatch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedBackfillBlock {
    pub header: EvmBlockHeader,
    pub receipts: Vec<EvmTransactionReceipt>,
    pub events_digest: B256,
}

/// Atomically verified contiguous batch of EVM blocks promoted to consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillBatch {
    pub chain_id: u64,
    pub from_block: u64,
    pub to_block: u64,
    pub blocks: Vec<VerifiedBackfillBlock>,
}

/// Lightweight summary of one promoted [`BackfillBatch`] returned by
/// [`BlockBackfillCoordinator::backfill_range`] after transferring full batch ownership to
/// [`BackfillCommitSink::promote`] so coordinator memory stays bounded by `max_chunk_blocks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotedBatchSummary {
    pub chain_id: u64,
    pub from_block: u64,
    pub to_block: u64,
    pub block_count: usize,
    pub tip_hash: B256,
    pub events_digest: B256,
}

fn summarize_staged_batch(
    chain_id: u64,
    from_block: u64,
    to_block: u64,
    staged: &[VerifiedBackfillBlock],
) -> PromotedBatchSummary {
    let mut preimage = Vec::with_capacity(staged.len() * 72);
    for block in staged {
        preimage.extend_from_slice(&block.header.number.to_be_bytes());
        preimage.extend_from_slice(block.header.hash.as_slice());
        preimage.extend_from_slice(block.events_digest.as_slice());
    }
    let tip_hash = staged.last().map_or(B256::ZERO, |block| block.header.hash);
    PromotedBatchSummary {
        chain_id,
        from_block,
        to_block,
        block_count: staged.len(),
        tip_hash,
        events_digest: keccak256(&preimage),
    }
}

/// Destination sink receiving ONLY fully verified [`BackfillBatch`] promotions.
pub trait BackfillCommitSink: Send + Sync {
    fn promote(&self, batch: BackfillBatch) -> Result<(), EvmFeedError>;
}

/// In-memory atomic commit sink for deterministic testing and memory-backed pipelines.
#[derive(Debug, Default)]
pub struct InMemoryBackfillSink {
    committed: Mutex<Vec<BackfillBatch>>,
}

impl InMemoryBackfillSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn committed_batches(&self) -> Vec<BackfillBatch> {
        self.committed
            .lock()
            .expect("in-memory backfill sink lock poisoned")
            .clone()
    }

    pub fn committed_block_count(&self) -> usize {
        self.committed
            .lock()
            .expect("in-memory backfill sink lock poisoned")
            .iter()
            .map(|batch| batch.blocks.len())
            .sum()
    }
}

impl BackfillCommitSink for InMemoryBackfillSink {
    fn promote(&self, batch: BackfillBatch) -> Result<(), EvmFeedError> {
        let mut guard = self
            .committed
            .lock()
            .map_err(|_| EvmFeedError::Io("in-memory backfill sink mutex poisoned".into()))?;
        guard.push(batch);
        Ok(())
    }
}

/// Disk-backed atomic backfill sink using `hft-fs-safety` (`fsync` + atomic rename + dir sync).
#[derive(Debug, Clone)]
pub struct AtomicFileBackfillSink {
    output_dir: PathBuf,
}

impl AtomicFileBackfillSink {
    pub fn new(output_dir: impl Into<PathBuf>) -> Result<Self, EvmFeedError> {
        let output_dir = output_dir.into();
        if output_dir.as_os_str().is_empty() {
            return Err(EvmFeedError::InvalidConfig(
                "backfill output_dir cannot be empty".to_string(),
            ));
        }
        Ok(Self { output_dir })
    }

    pub fn output_dir(&self) -> &Path {
        &self.output_dir
    }

    /// Deterministic content-addressed filename for one promoted block batch.
    pub fn batch_filename(
        chain_id: u64,
        from_block: u64,
        to_block: u64,
        sha256_prefix: &str,
    ) -> String {
        format!("chain_{chain_id}_blocks_{from_block}_{to_block}_{sha256_prefix}.json")
    }

    /// Serializes `batch` canonically and derives its content-addressed filename and SHA-256 hex.
    pub fn serialize_batch(
        batch: &BackfillBatch,
    ) -> Result<(String, Vec<u8>, String), EvmFeedError> {
        let mut bytes = serde_json::to_vec_pretty(batch)
            .map_err(|err| EvmFeedError::Io(format!("serialize backfill batch failed: {err}")))?;
        bytes.push(b'\n');
        let digest = sha256_bytes(&bytes);
        let prefix = &digest[..12];
        let filename =
            Self::batch_filename(batch.chain_id, batch.from_block, batch.to_block, prefix);
        Ok((filename, bytes, digest))
    }
}

impl BackfillCommitSink for AtomicFileBackfillSink {
    fn promote(&self, batch: BackfillBatch) -> Result<(), EvmFeedError> {
        ensure_real_directory(&self.output_dir)
            .map_err(|err| EvmFeedError::Io(format!("ensure backfill dir failed: {err}")))?;
        let (filename, bytes, _) = Self::serialize_batch(&batch)?;
        let target = self.output_dir.join(filename);
        let policy = WritePolicy::default()
            .with_mode(0o644)
            .with_create_parent(true)
            .with_sync_parent(true);
        match write_atomic_noclobber(&target, &bytes, policy) {
            Ok(()) => Ok(()),
            Err(err) if err.is_already_exists() => {
                let max_bytes = (bytes.len() as u64).saturating_add(1);
                let existing = read_bound_regular(&target, max_bytes).map_err(|read_err| {
                    EvmFeedError::Io(format!(
                        "existing backfill artifact {} unreadable for no-clobber check: {read_err}",
                        target.display()
                    ))
                })?;
                if existing == bytes {
                    Ok(())
                } else {
                    Err(EvmFeedError::Io(format!(
                        "refusing to clobber existing backfill artifact {}: content mismatch",
                        target.display()
                    )))
                }
            }
            Err(err) => Err(EvmFeedError::Io(format!(
                "atomic backfill promote failed: {err}"
            ))),
        }
    }
}

/// Coordinates bounded `staging -> verify -> promote` historical block backfill.
pub struct BlockBackfillCoordinator<T: EvmRpcTransport> {
    profile: ChainFinalityProfile,
    transport: Arc<T>,
    max_chunk_blocks: u64,
}

impl<T: EvmRpcTransport> BlockBackfillCoordinator<T> {
    pub fn new(
        profile: ChainFinalityProfile,
        transport: Arc<T>,
        max_chunk_blocks: u64,
    ) -> Result<Self, EvmFeedError> {
        profile.validate()?;
        if max_chunk_blocks == 0 || max_chunk_blocks > MAX_BACKFILL_CHUNK_BLOCKS {
            return Err(EvmFeedError::InvalidConfig(format!(
                "max_chunk_blocks must be in 1..={MAX_BACKFILL_CHUNK_BLOCKS}, got {max_chunk_blocks}"
            )));
        }
        Ok(Self {
            profile,
            transport,
            max_chunk_blocks,
        })
    }

    /// Fetches, stages, verifies, and atomically promotes `[from_block, to_block]` in bounded
    /// chunks. Passes each owned [`BackfillBatch`] directly to `sink.promote(batch)` and retains
    /// only lightweight [`PromotedBatchSummary`] metadata so memory stays bounded by
    /// `max_chunk_blocks` rather than the total requested range.
    pub async fn backfill_range<S, V>(
        &self,
        from_block: u64,
        to_block: u64,
        expected_anchor_parent_hash: Option<B256>,
        sink: &S,
        mut boundary_verifier: V,
    ) -> Result<Vec<PromotedBatchSummary>, EvmFeedError>
    where
        S: BackfillCommitSink + ?Sized,
        V: FnMut(&[VerifiedBackfillBlock]) -> Result<(), String>,
    {
        if from_block > to_block {
            return Err(EvmFeedError::InvalidConfig(format!(
                "backfill from_block ({from_block}) > to_block ({to_block})"
            )));
        }

        let mut promoted = Vec::new();
        let mut cursor = from_block;
        let mut anchor_parent = expected_anchor_parent_hash;

        while cursor <= to_block {
            let chunk_end = cursor
                .saturating_add(self.max_chunk_blocks.saturating_sub(1))
                .min(to_block);
            let staged = self.stage_chunk(cursor, chunk_end).await?;
            verify_staged_chunk(cursor, chunk_end, anchor_parent, &staged)?;
            if let Err(reason) = boundary_verifier(&staged) {
                return Err(EvmFeedError::BackfillIntegrity {
                    block_number: chunk_end,
                    reason: format!("boundary verifier rejected batch: {reason}"),
                });
            }
            anchor_parent = staged.last().map(|block| block.header.hash);
            let summary = summarize_staged_batch(self.profile.chain_id, cursor, chunk_end, &staged);
            let batch = BackfillBatch {
                chain_id: self.profile.chain_id,
                from_block: cursor,
                to_block: chunk_end,
                blocks: staged,
            };
            sink.promote(batch)?;
            promoted.push(summary);
            if chunk_end == u64::MAX {
                break;
            }
            cursor = chunk_end + 1;
        }
        Ok(promoted)
    }

    async fn stage_chunk(
        &self,
        from_block: u64,
        to_block: u64,
    ) -> Result<Vec<VerifiedBackfillBlock>, EvmFeedError> {
        let count = checked_block_span(from_block, to_block)?;
        let mut staged = Vec::with_capacity(count);
        for block_num in from_block..=to_block {
            let header = retry_on_state_lag(&self.profile.state_lag_backoff_ms, || async {
                self.transport
                    .eth_get_block_by_number(BlockTag::Number(block_num))
                    .await
            })
            .await?
            .ok_or_else(|| EvmFeedError::BackfillIntegrity {
                block_number: block_num,
                reason: "RPC returned null block header during backfill staging".to_string(),
            })?;

            let receipts = retry_on_state_lag(&self.profile.state_lag_backoff_ms, || async {
                self.transport.eth_get_block_receipts(header.hash).await
            })
            .await?
            .ok_or_else(|| EvmFeedError::BackfillIntegrity {
                block_number: block_num,
                reason: format!(
                    "RPC returned null receipts for block {block_num} ({})",
                    header.hash
                ),
            })?;

            let events_digest = compute_receipts_log_digest(&receipts);
            staged.push(VerifiedBackfillBlock {
                header,
                receipts,
                events_digest,
            });
        }
        Ok(staged)
    }
}

/// Computes the inclusive block count `to_block - from_block + 1` using checked arithmetic.
pub fn checked_block_span(from_block: u64, to_block: u64) -> Result<usize, EvmFeedError> {
    let diff = to_block.checked_sub(from_block).ok_or_else(|| {
        EvmFeedError::InvalidConfig(format!(
            "backfill from_block ({from_block}) > to_block ({to_block})"
        ))
    })?;
    let span = diff.checked_add(1).ok_or_else(|| {
        EvmFeedError::InvalidConfig("backfill chunk span overflows u64".to_string())
    })?;
    usize::try_from(span)
        .map_err(|_| EvmFeedError::InvalidConfig("backfill chunk size exceeds usize".to_string()))
}

fn verify_staged_chunk(
    from_block: u64,
    to_block: u64,
    expected_anchor_parent_hash: Option<B256>,
    staged: &[VerifiedBackfillBlock],
) -> Result<(), EvmFeedError> {
    let expected_len = checked_block_span(from_block, to_block)?;
    if staged.len() != expected_len {
        return Err(EvmFeedError::BackfillIntegrity {
            block_number: from_block,
            reason: format!(
                "staged block count {} != expected {}",
                staged.len(),
                expected_len
            ),
        });
    }

    let mut prev_hash = expected_anchor_parent_hash;
    for (idx, block) in staged.iter().enumerate() {
        let expected_num =
            from_block
                .checked_add(idx as u64)
                .ok_or_else(|| EvmFeedError::BackfillIntegrity {
                    block_number: from_block,
                    reason: "block number overflow during backfill verification".to_string(),
                })?;
        if block.header.number != expected_num {
            return Err(EvmFeedError::BackfillIntegrity {
                block_number: expected_num,
                reason: format!(
                    "header number {} != expected {}",
                    block.header.number, expected_num
                ),
            });
        }
        if let Some(expected_parent) = prev_hash {
            if block.header.parent_hash != expected_parent {
                return Err(EvmFeedError::BackfillIntegrity {
                    block_number: expected_num,
                    reason: format!(
                        "parent_hash mismatch: expected {expected_parent}, got {}",
                        block.header.parent_hash
                    ),
                });
            }
        }
        if block.header.transactions.is_none() {
            return Err(EvmFeedError::BackfillIntegrity {
                block_number: expected_num,
                reason: format!(
                    "block header missing transactions list at block {expected_num} ({})",
                    block.header.hash
                ),
            });
        }
        if !receipts_match_header(&block.header, &block.receipts) {
            return Err(EvmFeedError::BackfillIntegrity {
                block_number: expected_num,
                reason: format!(
                    "receipt hash/number or logsBloom mismatch at block {expected_num} ({})",
                    block.header.hash
                ),
            });
        }
        prev_hash = Some(block.header.hash);
    }
    Ok(())
}
