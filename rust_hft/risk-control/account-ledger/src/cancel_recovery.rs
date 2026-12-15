//! Cancel-rejection recovery (`CancelRejected` -> `PendingFill` or rollback) and
//! bounded `PendingFill` timeout reconciliation flagging for [`AccountLedger`].

use crate::action::{LedgerTransition, LedgerTransitionKind};
use crate::ledger::AccountLedger;
use crate::types::{LedgerError, LedgerOrderState};
use hft_core::{OrderId, Timestamp};
use ports::CancelRejectKind;
use rust_decimal::Decimal;
use tracing::warn;

impl AccountLedger {
    /// Returns `true` when at least one open order is currently in [`LedgerOrderState::PendingFill`].
    #[inline]
    pub const fn has_pending_fill_orders(&self) -> bool {
        self.pending_fill_count > 0
    }

    /// Number of open orders currently in [`LedgerOrderState::PendingFill`].
    #[inline]
    pub const fn pending_fill_count(&self) -> usize {
        self.pending_fill_count
    }

    pub(crate) fn apply_cancel_rejected(
        &mut self,
        order_id: OrderId,
        kind: CancelRejectKind,
        _reason: String,
        timestamp_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        let Some(client_id) = self.order_id_to_client.get(&order_id).cloned() else {
            return Err(LedgerError::UnknownOrderId(order_id.0));
        };
        let order = self.orders.get(&client_id).expect("indexed order exists");
        if order.state.is_terminal() {
            return Ok(LedgerTransition::DuplicateIgnored {
                sequence: self.ledger_sequence,
                order_id,
                event_id: "cancel_rejected_terminal".to_string(),
            });
        }

        match kind {
            CancelRejectKind::AlreadyFilledOrUnknown => {
                if order.state == LedgerOrderState::PendingFill {
                    return Ok(LedgerTransition::DuplicateIgnored {
                        sequence: self.ledger_sequence,
                        order_id,
                        event_id: "cancel_rejected_pending_fill".to_string(),
                    });
                }
                let next_seq = self
                    .ledger_sequence
                    .checked_add(1)
                    .ok_or(LedgerError::SequenceOverflow)?;
                let order_mut = self.orders.get_mut(&client_id).expect("checked");
                order_mut.state = LedgerOrderState::PendingFill;
                order_mut.pending_fill_since_us.get_or_insert(timestamp_us);
                order_mut.pending_fill_timeout_flagged = false;
                order_mut.state_changed_at_us = timestamp_us;
                self.pending_fill_count = self.pending_fill_count.saturating_add(1);
                self.resting_book_clients.remove(&client_id);
                self.active_order_clients.insert(client_id);
                self.ledger_sequence = next_seq;
                self.invalidate_view(false);
                Ok(LedgerTransition::Committed {
                    sequence: self.ledger_sequence,
                    kind: LedgerTransitionKind::CancelRejected {
                        order_id,
                        state: LedgerOrderState::PendingFill,
                        kind,
                    },
                })
            }
            CancelRejectKind::TransientOrRateLimit | CancelRejectKind::Other => {
                if order.state != LedgerOrderState::CancelPending {
                    return Ok(LedgerTransition::DuplicateIgnored {
                        sequence: self.ledger_sequence,
                        order_id,
                        event_id: "cancel_rejected_not_cancel_pending".to_string(),
                    });
                }
                let next_seq = self
                    .ledger_sequence
                    .checked_add(1)
                    .ok_or(LedgerError::SequenceOverflow)?;
                let rolled_back_state = if order.filled_qty.0 > Decimal::ZERO {
                    LedgerOrderState::PartiallyFilled
                } else {
                    LedgerOrderState::Accepted
                };
                let order_mut = self.orders.get_mut(&client_id).expect("checked");
                order_mut.state = rolled_back_state;
                order_mut.pending_fill_since_us = None;
                order_mut.pending_fill_timeout_flagged = false;
                order_mut.state_changed_at_us = timestamp_us;
                self.sync_resting_book_client(&client_id);
                self.ledger_sequence = next_seq;
                self.refresh_cancel_flag(&client_id);
                Ok(LedgerTransition::Committed {
                    sequence: self.ledger_sequence,
                    kind: LedgerTransitionKind::CancelRejected {
                        order_id,
                        state: rolled_back_state,
                        kind,
                    },
                })
            }
        }
    }

    /// Flags any `PendingFill` order whose dwell time exceeds `timeout_us` for reconciliation
    /// without dropping its open risk reservation. O(1) no-op when `pending_fill_count == 0`.
    pub fn expire_stale_pending_fills(
        &mut self,
        now_us: Timestamp,
        timeout_us: u64,
    ) -> Vec<OrderId> {
        if self.pending_fill_count == 0 {
            return Vec::new();
        }
        let mut expired_clients: Vec<(String, OrderId, Timestamp)> = Vec::new();
        for client_id in &self.active_order_clients {
            let Some(order) = self.orders.get(client_id) else {
                continue;
            };
            if order.state != LedgerOrderState::PendingFill || order.pending_fill_timeout_flagged {
                continue;
            }
            let since = order
                .pending_fill_since_us
                .unwrap_or(order.state_changed_at_us);
            if now_us.saturating_sub(since) >= timeout_us {
                if let Some(oid) = order.order_id.clone() {
                    expired_clients.push((client_id.clone(), oid, since));
                }
            }
        }
        if expired_clients.is_empty() {
            return Vec::new();
        }
        let mut flagged_ids = Vec::with_capacity(expired_clients.len());
        for (client_id, oid, since) in expired_clients {
            if let Some(order_mut) = self.orders.get_mut(&client_id) {
                order_mut.pending_fill_timeout_flagged = true;
            }
            let elapsed_us = now_us.saturating_sub(since);
            let reason = format!(
                "order remained in PendingFill for {elapsed_us}us (>= {timeout_us}us timeout) without fill or cancel; reconciliation required"
            );
            warn!(order_id = %oid.0, elapsed_us, timeout_us, "PendingFill timeout latched reconciliation");
            self.reconciliation.recovery_required = true;
            self.reconciliation
                .record_exception(Some(oid.clone()), reason);
            flagged_ids.push(oid);
        }
        self.invalidate_view(false);
        flagged_ids
    }
}
