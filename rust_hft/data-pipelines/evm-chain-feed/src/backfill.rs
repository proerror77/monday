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
use alloy_primitives::B256;
use hft_fs_safety::{ensure_real_directory, write_atomic_replace, WritePolicy};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Default maximum blocks fetched and promoted per atomic backfill chunk.
pub const DEFAULT_MAX_BACKFILL_CHUNK_BLOCKS: u64 = 64;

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

    /// Deterministic filename for one promoted block batch.
    pub fn batch_filename(chain_id: u64, from_block: u64, to_block: u64) -> String {
        format!("chain_{chain_id}_blocks_{from_block}_{to_block}.json")
    }
}

impl BackfillCommitSink for AtomicFileBackfillSink {
    fn promote(&self, batch: BackfillBatch) -> Result<(), EvmFeedError> {
        ensure_real_directory(&self.output_dir)
            .map_err(|err| EvmFeedError::Io(format!("ensure backfill dir failed: {err}")))?;
        let filename = Self::batch_filename(batch.chain_id, batch.from_block, batch.to_block);
        let target = self.output_dir.join(filename);
        let mut bytes = serde_json::to_vec_pretty(&batch)
            .map_err(|err| EvmFeedError::Io(format!("serialize backfill batch failed: {err}")))?;
        bytes.push(b'\n');
        let policy = WritePolicy::default()
            .with_mode(0o644)
            .with_create_parent(true)
            .with_sync_parent(true);
        write_atomic_replace(&target, &bytes, policy)
            .map_err(|err| EvmFeedError::Io(format!("atomic backfill promote failed: {err}")))?;
        Ok(())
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
        if max_chunk_blocks == 0 {
            return Err(EvmFeedError::InvalidConfig(
                "max_chunk_blocks must be >= 1".to_string(),
            ));
        }
        Ok(Self {
            profile,
            transport,
            max_chunk_blocks,
        })
    }

    /// Fetches, stages, verifies, and atomically promotes `[from_block, to_block]` in bounded
    /// chunks. Any missing block, broken `parent_hash` link, receipt `logsBloom` mismatch, or
    /// boundary callback failure rolls back staging with zero partial writes to `sink`.
    pub async fn backfill_range<S, V>(
        &self,
        from_block: u64,
        to_block: u64,
        expected_anchor_parent_hash: Option<B256>,
        sink: &S,
        mut boundary_verifier: V,
    ) -> Result<Vec<BackfillBatch>, EvmFeedError>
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
            let batch = BackfillBatch {
                chain_id: self.profile.chain_id,
                from_block: cursor,
                to_block: chunk_end,
                blocks: staged,
            };
            sink.promote(batch.clone())?;
            promoted.push(batch);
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
        let count = usize::try_from(to_block - from_block + 1).map_err(|_| {
            EvmFeedError::InvalidConfig("backfill chunk size exceeds usize".to_string())
        })?;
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

fn verify_staged_chunk(
    from_block: u64,
    to_block: u64,
    expected_anchor_parent_hash: Option<B256>,
    staged: &[VerifiedBackfillBlock],
) -> Result<(), EvmFeedError> {
    let expected_len = (to_block - from_block + 1) as usize;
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
        let expected_num = from_block + idx as u64;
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
