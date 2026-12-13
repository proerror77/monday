//! Dual-channel speculative head processor using `eth_getBlockReceipts` + `logsBloom`
//! integrity verification and parent-hash reorg tracking.
//!
//! Strictly NEVER relies on `eth_getLogs` for unfinalized speculative head blocks.

#![forbid(unsafe_code)]

use crate::profile::{BlockTag, ChainFinalityProfile};
use crate::reorg::{ReorgCheckOutcome, ReorgRingBuffer, TrackedBlockEntry};
use crate::rpc::EvmRpcTransport;
use crate::types::{
    combine_receipt_blooms, compute_receipts_log_digest, ChainFeedEvent, EvmBlockHeader,
    EvmFeedError, EvmTransactionReceipt, OnchainFeedMetricsAtomic,
};
use std::sync::Arc;
use std::time::Duration;

/// Processes incoming speculative `newHeads` headers and periodic canonical finality checks.
#[derive(Debug)]
pub struct SpeculativeHeadProcessor<T: EvmRpcTransport> {
    profile: ChainFinalityProfile,
    transport: Arc<T>,
    reorg_ring: ReorgRingBuffer,
    metrics: Arc<OnchainFeedMetricsAtomic>,
}

impl<T: EvmRpcTransport> SpeculativeHeadProcessor<T> {
    pub fn new(
        profile: ChainFinalityProfile,
        transport: Arc<T>,
        metrics: Arc<OnchainFeedMetricsAtomic>,
    ) -> Result<Self, EvmFeedError> {
        profile.validate()?;
        let reorg_ring = ReorgRingBuffer::new(profile.reorg_ring_capacity)?;
        Ok(Self {
            profile,
            transport,
            reorg_ring,
            metrics,
        })
    }

    pub fn profile(&self) -> &ChainFinalityProfile {
        &self.profile
    }

    pub fn reorg_ring(&self) -> &ReorgRingBuffer {
        &self.reorg_ring
    }

    pub fn metrics(&self) -> &Arc<OnchainFeedMetricsAtomic> {
        &self.metrics
    }

    /// Processes a single unfinalized speculative block header:
    /// 1. Polls `eth_getBlockReceipts(header.hash)` until all receipts match `header.hash`
    ///    and bitwise-OR of receipt blooms equals `header.logs_bloom` (fail-closed on timeout).
    /// 2. Checks parent-hash continuity in [`ReorgRingBuffer`], emitting `ReorgDetected` on
    ///    forks/rollbacks/gaps and incrementing `reorg_resync_count`.
    /// 3. Emits `SpeculativeBlock` only when receipts and `logsBloom` verify cleanly.
    pub async fn process_new_head(
        &mut self,
        header: EvmBlockHeader,
    ) -> Result<Vec<ChainFeedEvent>, EvmFeedError> {
        let Some(receipts) = self.fetch_bloom_verified_receipts(&header).await? else {
            self.metrics.record_bloom_retry_timeout();
            return Ok(vec![ChainFeedEvent::BloomVerificationTimeout {
                chain_id: self.profile.chain_id,
                block_number: header.number,
                block_hash: header.hash,
            }]);
        };

        let events_digest = compute_receipts_log_digest(&receipts);
        let tracked = TrackedBlockEntry {
            number: header.number,
            hash: header.hash,
            parent_hash: header.parent_hash,
            logs_bloom: header.logs_bloom,
            events_digest,
            finalized: false,
        };

        let mut events = Vec::new();
        match self.reorg_ring.ingest_speculative(tracked) {
            ReorgCheckOutcome::Duplicate => {}
            ReorgCheckOutcome::Appended => {
                events.push(ChainFeedEvent::SpeculativeBlock {
                    chain_id: self.profile.chain_id,
                    header: Box::new(header),
                    receipts,
                    events_digest,
                });
            }
            ReorgCheckOutcome::Reorg {
                common_ancestor_block,
                old_tip_hash,
                new_tip_hash,
                requires_resync,
                ..
            } => {
                self.metrics.record_reorg_resync();
                events.push(ChainFeedEvent::ReorgDetected {
                    chain_id: self.profile.chain_id,
                    common_ancestor_block,
                    old_tip_hash,
                    new_tip_hash,
                    requires_resync,
                });
                if !requires_resync {
                    events.push(ChainFeedEvent::SpeculativeBlock {
                        chain_id: self.profile.chain_id,
                        header: Box::new(header),
                        receipts,
                        events_digest,
                    });
                }
            }
        }
        Ok(events)
    }

    /// Queries the chain's canonical (`finalized`/`safe`/milestone) block, verifies its
    /// receipts and `logsBloom`, and cross-checks both block hash and log digest against
    /// speculative emissions in [`ReorgRingBuffer`].
    pub async fn verify_canonical_head(&mut self) -> Result<Vec<ChainFeedEvent>, EvmFeedError> {
        let canonical_header = match self
            .transport
            .eth_get_block_by_number(self.profile.canonical_tag)
            .await
        {
            Ok(Some(header)) => header,
            Ok(None) | Err(_) if self.profile.confirmations_fallback > 0 => {
                let head_num = self.transport.eth_block_number().await?;
                let target_num = head_num.saturating_sub(self.profile.confirmations_fallback);
                let Some(header) = self
                    .transport
                    .eth_get_block_by_number(BlockTag::Number(target_num))
                    .await?
                else {
                    return Ok(Vec::new());
                };
                header
            }
            Ok(None) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };

        let Some(receipts) = self
            .fetch_bloom_verified_receipts(&canonical_header)
            .await?
        else {
            self.metrics.record_bloom_retry_timeout();
            return Ok(vec![ChainFeedEvent::BloomVerificationTimeout {
                chain_id: self.profile.chain_id,
                block_number: canonical_header.number,
                block_hash: canonical_header.hash,
            }]);
        };
        let canonical_digest = compute_receipts_log_digest(&receipts);

        match self
            .reorg_ring
            .verify_canonical(&canonical_header, canonical_digest)
        {
            Ok(()) => Ok(vec![ChainFeedEvent::CanonicalBlockVerified {
                chain_id: self.profile.chain_id,
                block_number: canonical_header.number,
                block_hash: canonical_header.hash,
            }]),
            Err(ReorgCheckOutcome::Reorg {
                common_ancestor_block,
                old_tip_hash,
                new_tip_hash,
                requires_resync,
                ..
            }) => {
                self.metrics.record_reorg_resync();
                Ok(vec![ChainFeedEvent::ReorgDetected {
                    chain_id: self.profile.chain_id,
                    common_ancestor_block,
                    old_tip_hash,
                    new_tip_hash,
                    requires_resync,
                }])
            }
            Err(_) => Ok(Vec::new()),
        }
    }

    async fn fetch_bloom_verified_receipts(
        &self,
        header: &EvmBlockHeader,
    ) -> Result<Option<Vec<EvmTransactionReceipt>>, EvmFeedError> {
        let max_attempts = self.profile.bloom_retry_max_attempts.max(1);
        for attempt in 0..max_attempts {
            match self.transport.eth_get_block_receipts(header.hash).await {
                Ok(Some(receipts)) if receipts_match_header(header, &receipts) => {
                    return Ok(Some(receipts));
                }
                Ok(_) => {}
                Err(err) if err.is_state_lag() => {}
                Err(err) => return Err(err),
            }
            if attempt + 1 < max_attempts && self.profile.bloom_retry_interval_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.profile.bloom_retry_interval_ms))
                    .await;
            }
        }
        Ok(None)
    }
}

/// Validates receipt hash/number binding and bitwise-OR `logsBloom` equality against `header`.
pub fn receipts_match_header(header: &EvmBlockHeader, receipts: &[EvmTransactionReceipt]) -> bool {
    if !receipts
        .iter()
        .all(|receipt| receipt.block_hash == header.hash && receipt.block_number == header.number)
    {
        return false;
    }
    combine_receipt_blooms(receipts) == header.logs_bloom
}
