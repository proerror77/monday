use hft_core::{HftError, HftResult};
use std::collections::{HashSet, VecDeque};

pub(crate) const ACCOUNTING_EVENT_DEDUP_CAPACITY: usize = 200_000;

pub(crate) struct AccountingEventDeduper {
    pub(crate) ids: HashSet<(hft_core::OrderId, String)>,
    pub(crate) fifo: VecDeque<(hft_core::OrderId, String)>,
    pub(crate) capacity: usize,
}

impl AccountingEventDeduper {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            ids: HashSet::with_capacity(capacity),
            fifo: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub(crate) fn insert(&mut self, key: (hft_core::OrderId, String)) -> bool {
        if self.ids.contains(&key) {
            return false;
        }
        if self.ids.len() >= self.capacity {
            if let Some(expired) = self.fifo.pop_front() {
                self.ids.remove(&expired);
            }
        }
        self.fifo.push_back(key.clone());
        self.ids.insert(key)
    }

    pub(crate) fn contains(&self, key: &(hft_core::OrderId, String)) -> bool {
        self.ids.contains(key)
    }

    pub(crate) fn from_portfolio_state(
        state: &ports::PortfolioState,
        capacity: usize,
    ) -> HftResult<Self> {
        let capacity = capacity.max(1);
        let legacy_event_count = state
            .processed_fill_ids
            .values()
            .try_fold(0_usize, |count, ids| count.checked_add(ids.len()))
            .ok_or_else(|| {
                HftError::Execution(
                    "portfolio accounting replay state exceeds addressable capacity".to_string(),
                )
            })?;
        let mut deduper = Self::with_capacity(capacity);

        if !state.recent_accounting_event_ids.is_empty() {
            if legacy_event_count > capacity && state.recent_accounting_event_ids.len() < capacity {
                return Err(HftError::Execution(format!(
                    "portfolio accounting replay journal is incomplete: {} processed IDs but only {} ordered recent keys",
                    legacy_event_count,
                    state.recent_accounting_event_ids.len()
                )));
            }
            for (order_id, event_id) in &state.recent_accounting_event_ids {
                let valid = event_id
                    .strip_prefix("fill:")
                    .or_else(|| event_id.strip_prefix("fee:"))
                    .is_some_and(|fill_id| !fill_id.is_empty());
                if !valid {
                    return Err(HftError::Execution(format!(
                        "portfolio accounting replay journal contains invalid key {event_id:?}"
                    )));
                }
                deduper.insert((order_id.clone(), event_id.clone()));
            }
            return Ok(deduper);
        }

        if legacy_event_count > capacity {
            return Err(HftError::Execution(format!(
                "legacy portfolio state has {legacy_event_count} unordered accounting IDs, exceeding the deterministic replay capacity {capacity}"
            )));
        }

        // Legacy states below capacity retain every key, so deterministic sorting affects only
        // serialization stability and cannot evict a more recent event.
        let mut legacy_keys = Vec::with_capacity(legacy_event_count);
        for (order_id, event_ids) in &state.processed_fill_ids {
            for event_id in event_ids {
                if event_id.is_empty() {
                    continue;
                }
                let key = event_id.strip_prefix("fee:").map_or_else(
                    || format!("fill:{event_id}"),
                    |fill_id| format!("fee:{fill_id}"),
                );
                legacy_keys.push((order_id.clone(), key));
            }
        }
        legacy_keys.sort_by(|left, right| {
            left.0
                 .0
                .cmp(&right.0 .0)
                .then_with(|| left.1.cmp(&right.1))
        });
        for key in legacy_keys {
            deduper.insert(key);
        }
        Ok(deduper)
    }
}
