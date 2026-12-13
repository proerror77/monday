//! Bounded terminal-order retention and journal idempotency pruning for [`AccountLedger`].

use crate::journal::DEFAULT_MAX_JOURNAL_ID_ENTRIES;
use crate::ledger::AccountLedger;
use hft_core::{OrderId, Timestamp};

impl AccountLedger {
    /// Prunes oldest terminal orders above `max_retained_terminal` in FIFO order,
    /// NEVER evicting any order where `awaiting_final_readback == true` or non-terminal orders.
    /// Evicted orders retain their fill/fee idempotency entries until `min_retention_us` elapses
    /// or `DEFAULT_MAX_JOURNAL_ID_ENTRIES` is exceeded, at which point oldest pruned-order
    /// entries are evicted FIFO.
    /// Returns the evicted `client_order_id`s.
    pub fn prune_terminal_orders(&mut self, max_retained_terminal: usize) -> Vec<String> {
        self.prune_terminal_orders_inner(0, max_retained_terminal, 0)
            .0
    }

    /// Prunes oldest terminal orders above `max_retained_terminal` in FIFO order,
    /// returning evicted bound `OrderId`s so callers can clean auxiliary telemetry maps.
    pub fn prune_terminal_orders_returning_ids(
        &mut self,
        max_retained_terminal: usize,
    ) -> Vec<OrderId> {
        self.prune_terminal_orders_inner(0, max_retained_terminal, 0)
            .1
    }

    /// Market-time bounded terminal order retention:
    /// - Retains terminal orders younger than `min_retention_us` while under `max_retained_terminal`.
    /// - Evicts eligible terminal orders aged `>= min_retention_us` OR beyond `max_retained_terminal`.
    /// - Never evicts orders with `awaiting_final_readback == true` or non-terminal states
    ///   (including `PendingFill`).
    /// - Prunes `processed_fill_ids` and `processed_fee_ids` for evicted orders once aged
    ///   `>= min_retention_us` (or FIFO oldest pruned-order entries beyond `DEFAULT_MAX_JOURNAL_ID_ENTRIES`).
    pub fn prune_terminal_orders_at(
        &mut self,
        now_us: Timestamp,
        max_retained_terminal: usize,
        min_retention_us: u64,
    ) -> Vec<String> {
        self.prune_terminal_orders_inner(now_us, max_retained_terminal, min_retention_us)
            .0
    }

    /// Market-time bounded terminal order pruning returning evicted bound `OrderId`s.
    pub fn prune_terminal_orders_at_returning_ids(
        &mut self,
        now_us: Timestamp,
        max_retained_terminal: usize,
        min_retention_us: u64,
    ) -> Vec<OrderId> {
        self.prune_terminal_orders_inner(now_us, max_retained_terminal, min_retention_us)
            .1
    }

    fn prune_terminal_orders_inner(
        &mut self,
        now_us: Timestamp,
        max_retained_terminal: usize,
        min_retention_us: u64,
    ) -> (Vec<String>, Vec<OrderId>) {
        // First drain any previously pruned orders whose market-time idempotency window elapsed.
        self.journal
            .prune_expired_pruned_orders(now_us, min_retention_us);

        if self.terminal_order_count == 0 {
            return (Vec::new(), Vec::new());
        }
        // O(1) steady-state fast path when under hard cap and oldest entry is still within the
        // market-time retention window.
        if self.terminal_order_count <= max_retained_terminal {
            if min_retention_us == 0 || now_us == 0 {
                return (Vec::new(), Vec::new());
            }
            if let Some(front_cid) = self.journal.terminal_order_queue.front() {
                if let Some(front_order) = self.orders.get(front_cid) {
                    if front_order.state.is_terminal()
                        && !front_order.reservation.awaiting_final_readback
                        && now_us.saturating_sub(front_order.state_changed_at_us) < min_retention_us
                    {
                        return (Vec::new(), Vec::new());
                    }
                }
            }
        }

        let mut pruned_clients = Vec::new();
        let mut pruned_ids = Vec::new();
        let mut pinned = Vec::new();
        let scan_limit = self.journal.terminal_order_queue.len();
        for _ in 0..scan_limit {
            let over_cap = self.terminal_order_count > max_retained_terminal;
            let Some(client_id) = self.journal.terminal_order_queue.pop_front() else {
                break;
            };
            let Some(order) = self.orders.get(&client_id) else {
                continue;
            };
            if !order.state.is_terminal() {
                continue;
            }
            if order.reservation.awaiting_final_readback {
                pinned.push(client_id);
                continue;
            }
            let age_expired = min_retention_us > 0
                && now_us > 0
                && now_us.saturating_sub(order.state_changed_at_us) >= min_retention_us;
            if !over_cap && !age_expired {
                self.journal.terminal_order_queue.push_front(client_id);
                break;
            }
            if let Some(removed) = self.orders.remove(&client_id) {
                self.active_order_clients.remove(&client_id);
                self.resting_book_clients.remove(&client_id);
                let terminal_at_us = removed.state_changed_at_us;
                if let Some(oid) = removed.order_id {
                    self.order_id_to_client.remove(&oid);
                    self.journal.on_terminal_order_pruned(
                        &oid,
                        terminal_at_us,
                        now_us,
                        min_retention_us,
                        DEFAULT_MAX_JOURNAL_ID_ENTRIES,
                    );
                    pruned_ids.push(oid);
                }
                self.terminal_order_count = self.terminal_order_count.saturating_sub(1);
                pruned_clients.push(client_id);
            }
        }
        for client_id in pinned.into_iter().rev() {
            self.journal.terminal_order_queue.push_front(client_id);
        }
        (pruned_clients, pruned_ids)
    }
}
