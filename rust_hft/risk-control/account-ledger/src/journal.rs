//! Bounded fill/fee idempotency journal and terminal retention queue for [`crate::AccountLedger`].

use hft_core::{OrderId, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

/// Bounded FIFO replay capacity for recent accounting event keys.
pub const ACCOUNTING_EVENT_REPLAY_CAPACITY: usize = 200_000;

/// Default maximum number of terminal orders retained before FIFO pruning.
pub const DEFAULT_MAX_RETAINED_TERMINAL_ORDERS: usize = 4_096;

/// Minimum market-time window (300s) for retaining terminal orders while under the hard cap.
pub const DEFAULT_MIN_TERMINAL_RETENTION_US: u64 = 300_000_000;

/// Maximum combined entries across `processed_fill_ids` and `processed_fee_ids`.
pub const DEFAULT_MAX_JOURNAL_ID_ENTRIES: usize = 16_384;

/// Maximum time (30s) an order may stay in `PendingFill` without a fill or cancel before
/// flagging reconciliation.
pub const DEFAULT_PENDING_FILL_TIMEOUT_US: u64 = 30_000_000;

/// Separate fill and fee idempotency namespaces plus bounded replay and terminal queues.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LedgerFillJournal {
    pub processed_fill_ids: HashMap<OrderId, HashSet<String>>,
    pub processed_fee_ids: HashMap<OrderId, HashSet<String>>,
    pub recent_accounting_event_ids: VecDeque<(OrderId, String)>,
    pub terminal_order_queue: VecDeque<String>,
    /// FIFO queue of pruned terminal `(order_id, terminal_at_us)` whose fill/fee entries
    /// are temporarily retained up to `DEFAULT_MIN_TERMINAL_RETENTION_US` while under
    /// `DEFAULT_MAX_JOURNAL_ID_ENTRIES`, and evicted first once over cap or expired.
    #[serde(skip)]
    pub(crate) pruned_order_journal_queue: VecDeque<(OrderId, Timestamp)>,
    /// FIFO log of `(is_fee, order_id, event_id)` used as a fallback cap when retained or
    /// active orders alone exceed `DEFAULT_MAX_JOURNAL_ID_ENTRIES`.
    #[serde(skip)]
    pub(crate) id_entry_fifo: VecDeque<(bool, OrderId, String)>,
    /// Tracked count of entries across `processed_fill_ids` and `processed_fee_ids`.
    #[serde(skip)]
    pub(crate) total_id_entries: usize,
}

impl LedgerFillJournal {
    pub(crate) fn record_accounting_event(&mut self, order_id: OrderId, event_key: String) {
        if self.recent_accounting_event_ids.len() >= ACCOUNTING_EVENT_REPLAY_CAPACITY {
            self.recent_accounting_event_ids.pop_front();
        }
        self.recent_accounting_event_ids
            .push_back((order_id, event_key));
    }

    pub(crate) fn has_fill(&self, order_id: &OrderId, fill_id: &str) -> bool {
        self.processed_fill_ids
            .get(order_id)
            .is_some_and(|ids| ids.contains(fill_id))
    }

    pub(crate) fn has_fee(&self, order_id: &OrderId, fee_id: &str) -> bool {
        self.processed_fee_ids
            .get(order_id)
            .is_some_and(|ids| ids.contains(fee_id))
    }

    /// Total number of idempotency entries currently retained across fills and fees.
    pub fn total_id_entries(&self) -> usize {
        let fill_entries: usize = self.processed_fill_ids.values().map(HashSet::len).sum();
        let fee_entries: usize = self.processed_fee_ids.values().map(HashSet::len).sum();
        fill_entries.saturating_add(fee_entries)
    }

    pub(crate) fn insert_fill(&mut self, order_id: OrderId, fill_id: String, max_entries: usize) {
        let inserted = self
            .processed_fill_ids
            .entry(order_id.clone())
            .or_default()
            .insert(fill_id.clone());
        if inserted {
            self.total_id_entries = self.total_id_entries.saturating_add(1);
            self.id_entry_fifo.push_back((false, order_id, fill_id));
            self.enforce_entry_cap(max_entries);
        }
    }

    pub(crate) fn insert_fee(&mut self, order_id: OrderId, fee_id: String, max_entries: usize) {
        let inserted = self
            .processed_fee_ids
            .entry(order_id.clone())
            .or_default()
            .insert(fee_id.clone());
        if inserted {
            self.total_id_entries = self.total_id_entries.saturating_add(1);
            self.id_entry_fifo.push_back((true, order_id, fee_id));
            self.enforce_entry_cap(max_entries);
        }
    }

    /// Marks an evicted terminal order for deferred journal pruning (retaining its fill/fee
    /// idempotency entries for `>= min_retention_us` while under `max_entries`, or pruning
    /// immediately if already past `min_retention_us`).
    pub(crate) fn on_terminal_order_pruned(
        &mut self,
        order_id: &OrderId,
        terminal_at_us: Timestamp,
        now_us: Timestamp,
        min_retention_us: u64,
        max_entries: usize,
    ) {
        let has_entries = self.processed_fill_ids.contains_key(order_id)
            || self.processed_fee_ids.contains_key(order_id);
        if !has_entries {
            return;
        }
        let already_expired = min_retention_us > 0
            && now_us > 0
            && now_us.saturating_sub(terminal_at_us) >= min_retention_us;
        if already_expired {
            self.prune_order_entries(order_id);
        } else {
            self.pruned_order_journal_queue
                .push_back((order_id.clone(), terminal_at_us));
            if self.pruned_order_journal_queue.len() > max_entries {
                if let Some((oldest_oid, _)) = self.pruned_order_journal_queue.pop_front() {
                    self.prune_order_entries(&oldest_oid);
                }
            }
        }
        self.enforce_entry_cap(max_entries);
    }

    /// Evicts deferred pruned-order journal entries whose age reached `min_retention_us`.
    pub(crate) fn prune_expired_pruned_orders(&mut self, now_us: Timestamp, min_retention_us: u64) {
        if now_us == 0 || min_retention_us == 0 || self.pruned_order_journal_queue.is_empty() {
            return;
        }
        while let Some((_, terminal_at_us)) = self.pruned_order_journal_queue.front() {
            if now_us.saturating_sub(*terminal_at_us) < min_retention_us {
                break;
            }
            if let Some((oid, _)) = self.pruned_order_journal_queue.pop_front() {
                self.prune_order_entries(&oid);
            }
        }
    }

    pub(crate) fn prune_order_entries(&mut self, order_id: &OrderId) {
        if let Some(removed) = self.processed_fill_ids.remove(order_id) {
            self.total_id_entries = self.total_id_entries.saturating_sub(removed.len());
        }
        if let Some(removed) = self.processed_fee_ids.remove(order_id) {
            self.total_id_entries = self.total_id_entries.saturating_sub(removed.len());
        }
        if self.id_entry_fifo.len() > DEFAULT_MAX_JOURNAL_ID_ENTRIES.saturating_mul(2) {
            self.compact_id_entry_fifo();
        }
    }

    pub(crate) fn enforce_entry_cap(&mut self, max_entries: usize) {
        // First evict oldest already-pruned orders so active/retained orders keep their
        // idempotency window as long as possible.
        while self.total_id_entries > max_entries {
            let Some((oid, _)) = self.pruned_order_journal_queue.pop_front() else {
                break;
            };
            self.prune_order_entries(&oid);
        }
        // Fallback: FIFO evict oldest individual entries if active/retained orders alone exceed cap.
        while self.total_id_entries > max_entries {
            let Some((is_fee, oid, eid)) = self.id_entry_fifo.pop_front() else {
                self.rebuild_entry_index();
                if self.total_id_entries <= max_entries || self.id_entry_fifo.is_empty() {
                    break;
                }
                continue;
            };
            let map = if is_fee {
                &mut self.processed_fee_ids
            } else {
                &mut self.processed_fill_ids
            };
            if let Some(ids) = map.get_mut(&oid) {
                if ids.remove(&eid) {
                    self.total_id_entries = self.total_id_entries.saturating_sub(1);
                }
                if ids.is_empty() {
                    map.remove(&oid);
                }
            }
        }
    }

    pub(crate) fn compact_id_entry_fifo(&mut self) {
        let fills = &self.processed_fill_ids;
        let fees = &self.processed_fee_ids;
        self.id_entry_fifo.retain(|(is_fee, oid, eid)| {
            if *is_fee {
                fees.get(oid).is_some_and(|ids| ids.contains(eid))
            } else {
                fills.get(oid).is_some_and(|ids| ids.contains(eid))
            }
        });
    }

    pub(crate) fn rebuild_entry_index(&mut self) {
        self.id_entry_fifo.clear();
        let mut fill_keys: Vec<(&OrderId, Vec<&String>)> = self
            .processed_fill_ids
            .iter()
            .map(|(oid, ids)| {
                let mut sorted: Vec<&String> = ids.iter().collect();
                sorted.sort_unstable();
                (oid, sorted)
            })
            .collect();
        fill_keys.sort_unstable_by(|a, b| a.0 .0.cmp(&b.0 .0));
        for (oid, ids) in fill_keys {
            for id in ids {
                self.id_entry_fifo
                    .push_back((false, oid.clone(), id.clone()));
            }
        }
        let mut fee_keys: Vec<(&OrderId, Vec<&String>)> = self
            .processed_fee_ids
            .iter()
            .map(|(oid, ids)| {
                let mut sorted: Vec<&String> = ids.iter().collect();
                sorted.sort_unstable();
                (oid, sorted)
            })
            .collect();
        fee_keys.sort_unstable_by(|a, b| a.0 .0.cmp(&b.0 .0));
        for (oid, ids) in fee_keys {
            for id in ids {
                self.id_entry_fifo
                    .push_back((true, oid.clone(), id.clone()));
            }
        }
        self.total_id_entries = self.id_entry_fifo.len();
    }
}
