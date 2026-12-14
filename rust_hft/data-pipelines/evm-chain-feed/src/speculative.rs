//! Dual-channel speculative head processor using `eth_getBlockReceipts` + `logsBloom`
//! integrity verification and parent-hash reorg tracking.
//!
//! Strictly NEVER relies on `eth_getLogs` for unfinalized speculative head blocks.

#![forbid(unsafe_code)]

use crate::profile::{BlockTag, ChainFinalityProfile};
use crate::reorg::{ReorgCheckOutcome, ReorgRingBuffer, TrackedBlockEntry};
use crate::rpc::EvmRpcTransport;
use crate::types::{
    combine_receipt_blooms, compute_logs_bloom, compute_receipts_log_digest, ChainFeedEvent,
    EvmBlockHeader, EvmFeedError, EvmTransactionReceipt, OnchainFeedMetricsAtomic,
};
use alloy_primitives::B256;
use std::collections::HashSet;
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
        mut header: EvmBlockHeader,
    ) -> Result<Vec<ChainFeedEvent>, EvmFeedError> {
        let Some(receipts) = self.fetch_bloom_verified_receipts(&mut header).await? else {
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
            ReorgCheckOutcome::HistoryEvicted {
                canonical_hash,
                old_tip_hash,
                requires_resync,
                ..
            } => {
                self.metrics.record_reorg_resync();
                events.push(ChainFeedEvent::ReorgDetected {
                    chain_id: self.profile.chain_id,
                    common_ancestor_block: None,
                    old_tip_hash,
                    new_tip_hash: canonical_hash,
                    requires_resync,
                });
            }
        }
        Ok(events)
    }

    /// Queries the chain's canonical (`finalized`/`safe`/milestone) block, verifies its
    /// receipts and `logsBloom`, and cross-checks both block hash and log digest against
    /// speculative emissions in [`ReorgRingBuffer`].
    pub async fn verify_canonical_head(&mut self) -> Result<Vec<ChainFeedEvent>, EvmFeedError> {
        let old_tip_hash = self.reorg_ring.tip().map_or(B256::ZERO, |tip| tip.hash);
        let canonical_header = match self
            .transport
            .eth_get_block_by_number(self.profile.canonical_tag)
            .await
        {
            Ok(Some(header)) => {
                if matches!(self.profile.canonical_tag, BlockTag::Number(expected) if header.number != expected)
                {
                    return Ok(self.canonical_resync(old_tip_hash, header.hash));
                }
                header
            }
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
                if header.number != target_num {
                    return Ok(self.canonical_resync(old_tip_hash, header.hash));
                }
                header
            }
            Ok(None) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };

        // The tagged header is already available. Fetch only earlier pending heights.
        for number in self.reorg_ring.unfinalized_before(canonical_header.number) {
            let Some(header) = self
                .transport
                .eth_get_block_by_number(BlockTag::Number(number))
                .await?
            else {
                return Ok(self.canonical_resync(old_tip_hash, canonical_header.hash));
            };
            if header.number != number || !self.verify_canonical_block(&header).await? {
                return Ok(self.canonical_resync(old_tip_hash, header.hash));
            }
        }
        if !self.verify_canonical_block(&canonical_header).await? {
            return Ok(self.canonical_resync(old_tip_hash, canonical_header.hash));
        }
        Ok(vec![ChainFeedEvent::CanonicalBlockVerified {
            chain_id: self.profile.chain_id,
            block_number: canonical_header.number,
            block_hash: canonical_header.hash,
        }])
    }

    pub(crate) async fn verify_canonical_block(
        &mut self,
        header: &EvmBlockHeader,
    ) -> Result<bool, EvmFeedError> {
        if header.transactions.is_none() {
            return Ok(false);
        }
        let Some(receipts) = self.transport.eth_get_block_receipts(header.hash).await? else {
            return Ok(false);
        };
        if !receipts_match_header(header, &receipts) {
            return Ok(false);
        }
        Ok(self
            .reorg_ring
            .verify_canonical(header, compute_receipts_log_digest(&receipts))
            .is_ok())
    }

    fn canonical_resync(&mut self, old_tip_hash: B256, new_tip_hash: B256) -> Vec<ChainFeedEvent> {
        self.reorg_ring.clear();
        self.metrics.record_reorg_resync();
        vec![ChainFeedEvent::ReorgDetected {
            chain_id: self.profile.chain_id,
            common_ancestor_block: None,
            old_tip_hash,
            new_tip_hash,
            requires_resync: true,
        }]
    }

    async fn fetch_bloom_verified_receipts(
        &self,
        header: &mut EvmBlockHeader,
    ) -> Result<Option<Vec<EvmTransactionReceipt>>, EvmFeedError> {
        let max_attempts = self.profile.bloom_retry_max_attempts.max(1);
        for attempt in 0..max_attempts {
            if header.transactions.is_none() {
                match self
                    .transport
                    .eth_get_block_by_number(BlockTag::Number(header.number))
                    .await
                {
                    Ok(Some(fetched))
                        if fetched.number == header.number
                            && fetched.hash == header.hash
                            && fetched.parent_hash == header.parent_hash
                            && fetched.logs_bloom == header.logs_bloom
                            && fetched.transactions.is_some() =>
                    {
                        header.transactions = fetched.transactions;
                    }
                    Ok(_) => {}
                    Err(err) if err.is_state_lag() => {}
                    Err(err) => return Err(err),
                }
            }
            if header.transactions.is_some() {
                match self.transport.eth_get_block_receipts(header.hash).await {
                    Ok(Some(receipts)) if receipts_match_header(header, &receipts) => {
                        return Ok(Some(receipts));
                    }
                    Ok(_) => {}
                    Err(err) if err.is_state_lag() => {}
                    Err(err) => return Err(err),
                }
            }
            if attempt + 1 < max_attempts && self.profile.bloom_retry_interval_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.profile.bloom_retry_interval_ms))
                    .await;
            }
        }
        Ok(None)
    }
}

/// Strictly validates receipt completeness, transaction hash/index binding, per-log integrity,
/// per-receipt log-to-bloom recomputation, and bitwise-OR `logsBloom` equality against `header`.
pub fn receipts_match_header(header: &EvmBlockHeader, receipts: &[EvmTransactionReceipt]) -> bool {
    if let Some(expected_txs) = header.transactions.as_deref() {
        if receipts.len() != expected_txs.len() {
            return false;
        }
    }

    let mut ordered = vec![None; receipts.len()];
    let mut seen_tx_hashes: HashSet<B256> = HashSet::with_capacity(receipts.len());
    let mut expected_log_index = 0u64;

    for receipt in receipts {
        if receipt.block_hash != header.hash || receipt.block_number != header.number {
            return false;
        }
        let Ok(tx_idx) = usize::try_from(receipt.transaction_index) else {
            return false;
        };
        if tx_idx >= receipts.len() || ordered[tx_idx].replace(receipt).is_some() {
            return false;
        }

        if !seen_tx_hashes.insert(receipt.transaction_hash) {
            return false;
        }
        if let Some(expected_txs) = header.transactions.as_deref() {
            if expected_txs[tx_idx] != receipt.transaction_hash {
                return false;
            }
        }
    }

    // One unique in-range index per receipt fills every position, even for shuffled RPC replies.
    for receipt in ordered.into_iter().flatten() {
        for log in &receipt.logs {
            if log.removed
                || log.block_hash != header.hash
                || log.block_number != header.number
                || log.transaction_hash != receipt.transaction_hash
                || log.transaction_index != receipt.transaction_index
                || log.log_index != expected_log_index
            {
                return false;
            }
            expected_log_index += 1;
        }

        if compute_logs_bloom(&receipt.logs) != receipt.logs_bloom {
            return false;
        }
    }

    combine_receipt_blooms(receipts) == header.logs_bloom
}
