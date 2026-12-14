//! Bounded parent-hash reorg detection ring buffer for unfinalized EVM heads.

#![forbid(unsafe_code)]

use crate::types::{EvmBlockHeader, EvmFeedError};
use alloy_primitives::{Bloom, B256};
use std::collections::VecDeque;

/// Single block entry retained inside [`ReorgRingBuffer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedBlockEntry {
    pub number: u64,
    pub hash: B256,
    pub parent_hash: B256,
    pub logs_bloom: Bloom,
    pub events_digest: B256,
    pub finalized: bool,
}

/// Result of admitting a newly verified speculative head or checking canonical finality.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReorgCheckOutcome {
    Appended,
    Duplicate,
    Reorg {
        common_ancestor_block: Option<u64>,
        old_tip_hash: B256,
        new_tip_hash: B256,
        unwound_blocks: Vec<TrackedBlockEntry>,
        requires_resync: bool,
    },
    /// Canonical block could not be verified against speculative history (evicted unverified
    /// block or empty/untracked ring); fails closed and requires resync.
    HistoryEvicted {
        block_number: u64,
        canonical_hash: B256,
        old_tip_hash: B256,
        lowest_tracked_block: Option<u64>,
        highest_evicted_unverified_block: Option<u64>,
        requires_resync: bool,
    },
}

#[derive(Debug, Clone, Copy)]
struct VerifiedCanonicalAnchor {
    number: u64,
    hash: B256,
    events_digest: B256,
}

/// Bounded canonical-candidate block ring detecting forks, rollbacks, and skipped gaps.
#[derive(Debug, Clone)]
pub struct ReorgRingBuffer {
    capacity: usize,
    entries: VecDeque<TrackedBlockEntry>,
    highest_evicted_unverified_block: Option<u64>,
    last_verified_canonical: Option<VerifiedCanonicalAnchor>,
}

impl ReorgRingBuffer {
    pub fn new(capacity: usize) -> Result<Self, EvmFeedError> {
        if capacity == 0 {
            return Err(EvmFeedError::InvalidConfig(
                "ReorgRingBuffer capacity must be >= 1".to_string(),
            ));
        }
        Ok(Self {
            capacity,
            entries: VecDeque::with_capacity(capacity),
            highest_evicted_unverified_block: None,
            last_verified_canonical: None,
        })
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub fn tip(&self) -> Option<&TrackedBlockEntry> {
        self.entries.back()
    }

    #[inline]
    pub fn lowest_tracked_block(&self) -> Option<u64> {
        self.entries.front().map(|entry| entry.number)
    }

    #[inline]
    pub fn highest_evicted_unverified_block(&self) -> Option<u64> {
        self.highest_evicted_unverified_block
    }

    #[inline]
    pub fn last_verified_canonical_block(&self) -> Option<u64> {
        self.last_verified_canonical.map(|anchor| anchor.number)
    }

    pub fn get_by_number(&self, block_number: u64) -> Option<&TrackedBlockEntry> {
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.number == block_number)
    }

    pub(crate) fn unfinalized_before(&self, number: u64) -> Vec<u64> {
        self.entries
            .iter()
            .take_while(|entry| entry.number < number)
            .filter(|entry| !entry.finalized)
            .map(|entry| entry.number)
            .collect()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.highest_evicted_unverified_block = None;
        self.last_verified_canonical = None;
    }

    /// Admits a bloom-verified speculative block into the ring, detecting parent-hash forks,
    /// same-height replacements, rollbacks, and deeper-than-ring reorgs.
    pub fn ingest_speculative(&mut self, entry: TrackedBlockEntry) -> ReorgCheckOutcome {
        let Some(prev_tip) = self.entries.back().cloned() else {
            self.push_bounded(entry);
            return ReorgCheckOutcome::Appended;
        };

        // Ignore exact duplicate header already present in the ring.
        if self
            .entries
            .iter()
            .rev()
            .any(|existing| existing.number == entry.number && existing.hash == entry.hash)
        {
            return ReorgCheckOutcome::Duplicate;
        }

        // Contiguous happy path: strict parent_hash and block number continuity.
        if entry.number == prev_tip.number.saturating_add(1) && entry.parent_hash == prev_tip.hash {
            self.push_bounded(entry);
            return ReorgCheckOutcome::Appended;
        }

        // Fork, rollback, same-height replacement, or gap: search for common ancestor.
        let ancestor_pos = self.entries.iter().rposition(|existing| {
            existing.hash == entry.parent_hash && existing.number.saturating_add(1) == entry.number
        });

        match ancestor_pos {
            Some(pos) => {
                let ancestor_block = self.entries[pos].number;
                let unwound: Vec<TrackedBlockEntry> = self.entries.drain((pos + 1)..).collect();
                let crossed_finalized = unwound.iter().any(|block| block.finalized);
                if crossed_finalized {
                    self.entries.clear();
                    self.last_verified_canonical = None;
                    return ReorgCheckOutcome::Reorg {
                        common_ancestor_block: None,
                        old_tip_hash: prev_tip.hash,
                        new_tip_hash: entry.hash,
                        unwound_blocks: unwound,
                        requires_resync: true,
                    };
                }
                let new_tip_hash = entry.hash;
                self.push_bounded(entry);
                ReorgCheckOutcome::Reorg {
                    common_ancestor_block: Some(ancestor_block),
                    old_tip_hash: prev_tip.hash,
                    new_tip_hash,
                    unwound_blocks: unwound,
                    requires_resync: false,
                }
            }
            None => {
                self.last_verified_canonical = None;
                let unwound: Vec<TrackedBlockEntry> = self.entries.drain(..).collect();
                ReorgCheckOutcome::Reorg {
                    common_ancestor_block: None,
                    old_tip_hash: prev_tip.hash,
                    new_tip_hash: entry.hash,
                    unwound_blocks: unwound,
                    requires_resync: true,
                }
            }
        }
    }

    /// Compares a newly finalized/canonical block hash and log digest against our speculative
    /// ring history. Any hash/digest divergence OR inability to verify against tracked history
    /// (evicted unverified block or empty/untracked ring) fails closed and requires resync.
    pub fn verify_canonical(
        &mut self,
        canonical_header: &EvmBlockHeader,
        canonical_events_digest: B256,
    ) -> Result<(), ReorgCheckOutcome> {
        // A matching anchor cannot prove the logs of an evicted ancestor.
        if self
            .highest_evicted_unverified_block
            .is_some_and(|number| number <= canonical_header.number)
        {
            return Err(self.history_evicted(canonical_header));
        }
        let Ok(pos) = self
            .entries
            .binary_search_by_key(&canonical_header.number, |entry| entry.number)
        else {
            // A later eviction can hide an earlier gap once the anchor leaves the ring.
            if let (Some(anchor), None) = (
                self.last_verified_canonical,
                self.highest_evicted_unverified_block,
            ) {
                if anchor.number == canonical_header.number {
                    if anchor.hash == canonical_header.hash
                        && anchor.events_digest == canonical_events_digest
                    {
                        return Ok(());
                    }
                    let old_tip_hash = self.entries.back().map_or(anchor.hash, |tip| tip.hash);
                    self.last_verified_canonical = None;
                    let unwound: Vec<TrackedBlockEntry> = self.entries.drain(..).collect();
                    return Err(ReorgCheckOutcome::Reorg {
                        common_ancestor_block: None,
                        old_tip_hash,
                        new_tip_hash: canonical_header.hash,
                        unwound_blocks: unwound,
                        requires_resync: true,
                    });
                }
            }
            return Err(self.history_evicted(canonical_header));
        };

        let tracked = &self.entries[pos];
        if tracked.hash != canonical_header.hash
            || tracked.parent_hash != canonical_header.parent_hash
            || tracked.logs_bloom != canonical_header.logs_bloom
            || tracked.events_digest != canonical_events_digest
        {
            let old_tip_hash = self.entries.back().map_or(tracked.hash, |tip| tip.hash);
            self.last_verified_canonical = None;
            let unwound: Vec<TrackedBlockEntry> = self.entries.drain(..).collect();
            return Err(ReorgCheckOutcome::Reorg {
                common_ancestor_block: None,
                old_tip_hash,
                new_tip_hash: canonical_header.hash,
                unwound_blocks: unwound,
                requires_resync: true,
            });
        }

        // A descendant's parent hash says nothing about the RPC logs of its ancestors.
        self.entries[pos].finalized = true;
        self.last_verified_canonical = Some(VerifiedCanonicalAnchor {
            number: canonical_header.number,
            hash: canonical_header.hash,
            events_digest: canonical_events_digest,
        });
        Ok(())
    }

    fn history_evicted(&self, header: &EvmBlockHeader) -> ReorgCheckOutcome {
        ReorgCheckOutcome::HistoryEvicted {
            block_number: header.number,
            canonical_hash: header.hash,
            old_tip_hash: self.tip().map_or(B256::ZERO, |tip| tip.hash),
            lowest_tracked_block: self.lowest_tracked_block(),
            highest_evicted_unverified_block: self.highest_evicted_unverified_block,
            requires_resync: true,
        }
    }

    fn push_bounded(&mut self, mut entry: TrackedBlockEntry) {
        entry.finalized = false;
        if self.entries.len() >= self.capacity {
            if let Some(evicted) = self.entries.pop_front() {
                if !evicted.finalized {
                    self.highest_evicted_unverified_block = Some(
                        self.highest_evicted_unverified_block
                            .map_or(evicted.number, |prev| prev.max(evicted.number)),
                    );
                }
            }
        }
        self.entries.push_back(entry);
    }
}
