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

/// Result of admitting a newly verified speculative head into [`ReorgRingBuffer`].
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
}

/// Bounded canonical-candidate block ring detecting forks, rollbacks, and skipped gaps.
#[derive(Debug, Clone)]
pub struct ReorgRingBuffer {
    capacity: usize,
    entries: VecDeque<TrackedBlockEntry>,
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

    pub fn get_by_number(&self, block_number: u64) -> Option<&TrackedBlockEntry> {
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.number == block_number)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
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
    /// ring history. Any hash or log-digest divergence forces a full resync fail-closed.
    pub fn verify_canonical(
        &mut self,
        canonical_header: &EvmBlockHeader,
        canonical_events_digest: B256,
    ) -> Result<(), ReorgCheckOutcome> {
        let Some(pos) = self
            .entries
            .iter()
            .rposition(|entry| entry.number == canonical_header.number)
        else {
            return Ok(());
        };

        let tracked = &self.entries[pos];
        if tracked.hash != canonical_header.hash || tracked.events_digest != canonical_events_digest
        {
            let old_tip_hash = self.entries.back().map_or(tracked.hash, |tip| tip.hash);
            let unwound: Vec<TrackedBlockEntry> = self.entries.drain(..).collect();
            return Err(ReorgCheckOutcome::Reorg {
                common_ancestor_block: None,
                old_tip_hash,
                new_tip_hash: canonical_header.hash,
                unwound_blocks: unwound,
                requires_resync: true,
            });
        }

        for idx in 0..=pos {
            self.entries[idx].finalized = true;
        }
        Ok(())
    }

    fn push_bounded(&mut self, entry: TrackedBlockEntry) {
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }
}
