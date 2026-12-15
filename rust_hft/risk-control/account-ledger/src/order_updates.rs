//! Cancel, reject, and modify lifecycle transition handlers
//! (`RequestCancel`, `CancelOrder`, `RejectOrder`, `ModifyOrder`) and replacement risk
//! validation for [`AccountLedger`].

use crate::accounting::{validate_reduce_only, ReduceOnlyCheck};
use crate::action::{LedgerTransition, LedgerTransitionKind, RejectionOrigin};
use crate::ledger::AccountLedger;
use crate::types::{LedgerError, LedgerOrderState};
use hft_core::{OrderId, Price, Quantity, Timestamp};
use ports::{ExecutionEvent, ReconciliationException};
use rust_decimal::Decimal;

impl AccountLedger {
    /// Validates whether a candidate order replacement (`new_quantity`, `new_price`)
    /// preserves the admitted execution price bound, conservative notional ceiling, and
    /// revision counter ceiling without mutating ledger state.
    pub fn validate_replacement_risk(
        &self,
        order_id: &OrderId,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
    ) -> Result<(), LedgerError> {
        let client_id = self
            .order_id_to_client
            .get(order_id)
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        let order = self.orders.get(client_id).expect("indexed order exists");
        if !order.has_approved_reservation {
            return Err(LedgerError::InvalidModification {
                order_id: order_id.0.clone(),
                reason: "replacement lacks approval-time risk valuation",
            });
        }
        if !order.state.is_open() {
            return Err(LedgerError::InvalidStateTransition {
                order_id: order_id.0.clone(),
                from: order.state,
                action: "validate_replacement_risk",
            });
        }
        if order.revision.checked_add(1).is_none_or(|r| r == u32::MAX) {
            return Err(LedgerError::ArithmeticOverflow("order revision"));
        }
        order.reservation.validate(order.side, order.original_qty)?;
        if new_quantity.is_none() && new_price.is_none() {
            return Err(LedgerError::InvalidModification {
                order_id: order_id.0.clone(),
                reason: "modify requires at least new_quantity or new_price",
            });
        }
        if let Some(qty) = new_quantity {
            if qty.0 <= Decimal::ZERO || qty.0 < order.filled_qty.0 || qty.0 > order.original_qty.0
            {
                return Err(LedgerError::InvalidModification {
                    order_id: order_id.0.clone(),
                    reason:
                        "replacement quantity must be positive, >= filled_qty, and <= original_qty",
                });
            }
        }
        if let Some(price) = new_price {
            if price.0 <= Decimal::ZERO {
                return Err(LedgerError::InvalidModification {
                    order_id: order_id.0.clone(),
                    reason: "replacement price must be strictly positive",
                });
            }
            if !order.reservation.permits_execution_price(order.side, price) {
                return Err(LedgerError::InvalidModification {
                    order_id: order_id.0.clone(),
                    reason: "replacement violates approved execution price bound",
                });
            }
        }
        let old_price = order.conservative_risk_price().0;
        let old_notional = order
            .remaining_qty
            .0
            .checked_mul(old_price)
            .ok_or(LedgerError::ArithmeticOverflow("existing order notional"))?;
        let next_qty = new_quantity.unwrap_or(order.original_qty);
        let next_remaining = next_qty.0 - order.filled_qty.0;
        let next_conservative_price = new_price.map_or(old_price, |p| p.0.max(old_price));
        let next_notional = next_remaining.checked_mul(next_conservative_price).ok_or(
            LedgerError::ArithmeticOverflow("replacement order notional"),
        )?;
        if next_notional > old_notional {
            return Err(LedgerError::InvalidModification {
                order_id: order_id.0.clone(),
                reason:
                    "replacement increases reserved notional; a new reviewed intent is required",
            });
        }
        Ok(())
    }

    /// Applies a venue-confirmed modification that exceeded its admitted risk reservation
    /// (e.g., quantity/price increase or revision saturation) so the ledger reflects actual
    /// venue exposure while revoking reservation approval and latching recovery.
    pub fn record_unapproved_venue_modification(
        &mut self,
        order_id: &OrderId,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
        timestamp_us: Timestamp,
        reason: String,
        event: Option<ExecutionEvent>,
    ) -> Result<(), LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        let client_id = self
            .order_id_to_client
            .get(order_id)
            .cloned()
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        let order = self.orders.get(&client_id).expect("indexed order exists");
        if !order.state.is_open() {
            return Err(LedgerError::InvalidStateTransition {
                order_id: order_id.0.clone(),
                from: order.state,
                action: "record_unapproved_venue_modification",
            });
        }
        let next_qty = new_quantity.unwrap_or(order.original_qty);
        if next_qty.0 <= Decimal::ZERO || next_qty.0 < order.filled_qty.0 {
            return Err(LedgerError::InvalidModification {
                order_id: order_id.0.clone(),
                reason: "venue modification quantity is below cumulative fill or non-positive",
            });
        }
        if new_price.is_some_and(|price| price.0 <= Decimal::ZERO) {
            return Err(LedgerError::InvalidModification {
                order_id: order_id.0.clone(),
                reason: "venue modification price must be strictly positive",
            });
        }

        let order_mut = self.orders.get_mut(&client_id).expect("checked");
        order_mut.original_qty = next_qty;
        order_mut.remaining_qty =
            Quantity((next_qty.0 - order_mut.filled_qty.0).max(Decimal::ZERO));
        if let Some(price) = new_price {
            order_mut.limit_price = Some(price);
            order_mut.reservation.observed_unit_price =
                Price(order_mut.reservation.observed_unit_price.0.max(price.0));
        }
        order_mut.revision = order_mut.revision.saturating_add(1);
        order_mut.state_changed_at_us = timestamp_us;
        order_mut.has_approved_reservation = false;
        let was_pending_fill = order_mut.state == LedgerOrderState::PendingFill;
        let became_filled = order_mut.filled_qty.0 >= order_mut.original_qty.0;
        if became_filled {
            order_mut.state = LedgerOrderState::Filled;
            order_mut.reservation.awaiting_final_readback = false;
            order_mut.pending_fill_since_us = None;
            order_mut.pending_fill_timeout_flagged = false;
        }
        if became_filled {
            if was_pending_fill {
                self.pending_fill_count = self.pending_fill_count.saturating_sub(1);
            }
            self.active_order_clients.remove(&client_id);
            self.resting_book_clients.remove(&client_id);
            self.track_terminal(client_id);
        } else {
            self.sync_resting_book_client(&client_id);
        }

        self.reconciliation.recovery_required = true;
        self.reconciliation
            .exceptions
            .push(ReconciliationException {
                order_id: Some(order_id.clone()),
                reason,
                event,
            });
        self.ledger_sequence = next_seq;
        self.invalidate_view(false);
        Ok(())
    }

    pub(crate) fn apply_request_cancel(
        &mut self,
        order_id: OrderId,
        timestamp_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        let client_id = self
            .order_id_to_client
            .get(&order_id)
            .cloned()
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        let order = self.orders.get(&client_id).expect("indexed order exists");
        if !order.state.is_open()
            || matches!(
                order.state,
                LedgerOrderState::CancelPending | LedgerOrderState::PendingFill
            )
        {
            return Err(LedgerError::InvalidStateTransition {
                order_id: order_id.0,
                from: order.state,
                action: "RequestCancel",
            });
        }

        let order_mut = self.orders.get_mut(&client_id).expect("checked");
        order_mut.state = LedgerOrderState::CancelPending;
        order_mut.state_changed_at_us = timestamp_us;

        self.sync_resting_book_client(&client_id);
        self.ledger_sequence = next_seq;
        self.refresh_cancel_flag(&client_id);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::CancelRequested { order_id },
        })
    }

    pub(crate) fn apply_cancel_order(
        &mut self,
        order_id: OrderId,
        final_venue_proof: bool,
        timestamp_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        let client_id = self
            .order_id_to_client
            .get(&order_id)
            .cloned()
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        let order = self.orders.get(&client_id).expect("indexed order exists");
        let can_upgrade_proof = order.state == LedgerOrderState::Canceled
            && final_venue_proof
            && order.reservation.awaiting_final_readback;
        if !order.state.is_open() && !can_upgrade_proof {
            return Err(LedgerError::InvalidStateTransition {
                order_id: order_id.0,
                from: order.state,
                action: "CancelOrder",
            });
        }

        let was_open = order.state.is_open();
        let was_pending_fill = order.state == LedgerOrderState::PendingFill;
        let awaiting_final_readback =
            !(final_venue_proof || order.remaining_qty.0 == Decimal::ZERO);
        let order_mut = self.orders.get_mut(&client_id).expect("checked");
        order_mut.state = LedgerOrderState::Canceled;
        order_mut.state_changed_at_us = timestamp_us;
        order_mut.reservation.awaiting_final_readback = awaiting_final_readback;
        order_mut.pending_fill_since_us = None;
        order_mut.pending_fill_timeout_flagged = false;
        if was_pending_fill {
            self.pending_fill_count = self.pending_fill_count.saturating_sub(1);
        }
        if !awaiting_final_readback {
            self.active_order_clients.remove(&client_id);
        }
        self.resting_book_clients.remove(&client_id);
        if was_open {
            self.track_terminal(client_id);
        }

        self.ledger_sequence = next_seq;
        self.invalidate_view(false);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::OrderCanceled {
                order_id,
                awaiting_final_readback,
            },
        })
    }

    pub(crate) fn apply_reject_order(
        &mut self,
        order_id: OrderId,
        origin: RejectionOrigin,
        reason: String,
        final_venue_proof: bool,
        timestamp_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;

        match origin {
            RejectionOrigin::UnsubmittedIntent => {
                let client_id = order_id.0.clone();
                let order = self
                    .orders
                    .get(&client_id)
                    .filter(|ord| !ord.external_client_id_absent)
                    .ok_or_else(|| LedgerError::UnknownClientOrderId(client_id.clone()))?;
                if order.state != LedgerOrderState::PendingNew || order.order_id.is_some() {
                    return Err(LedgerError::InvalidStateTransition {
                        order_id: client_id,
                        from: order.state,
                        action: "RejectOrder(UnsubmittedIntent)",
                    });
                }
                let order_mut = self.orders.get_mut(&client_id).expect("checked");
                order_mut.state = LedgerOrderState::Rejected;
                order_mut.rejection_reason = Some(reason);
                order_mut.state_changed_at_us = timestamp_us;
                order_mut.reservation.awaiting_final_readback = false;
                self.active_order_clients.remove(&client_id);
                self.resting_book_clients.remove(&client_id);
                self.track_terminal(client_id);

                self.ledger_sequence = next_seq;
                self.invalidate_view(false);
                Ok(LedgerTransition::Committed {
                    sequence: self.ledger_sequence,
                    kind: LedgerTransitionKind::OrderRejected {
                        order_id,
                        origin,
                        awaiting_final_readback: false,
                    },
                })
            }
            RejectionOrigin::VenueReport => {
                let Some(client_id) = self.order_id_to_client.get(&order_id).cloned() else {
                    return Err(self.fail_reconciliation(
                        Some(order_id),
                        "venue rejection references an unknown order",
                    ));
                };
                let order = self.orders.get(&client_id).expect("indexed order exists");
                let can_upgrade_proof = order.state == LedgerOrderState::Rejected
                    && final_venue_proof
                    && order.reservation.awaiting_final_readback;
                if !order.state.is_open() && !can_upgrade_proof {
                    return Err(LedgerError::InvalidStateTransition {
                        order_id: order_id.0,
                        from: order.state,
                        action: "RejectOrder(VenueReport)",
                    });
                }
                let was_open = order.state.is_open();
                let was_pending_fill = order.state == LedgerOrderState::PendingFill;
                let awaiting_final_readback =
                    !(final_venue_proof || order.remaining_qty.0 == Decimal::ZERO);
                let order_mut = self.orders.get_mut(&client_id).expect("checked");
                order_mut.state = LedgerOrderState::Rejected;
                order_mut.rejection_reason = Some(reason);
                order_mut.state_changed_at_us = timestamp_us;
                order_mut.reservation.awaiting_final_readback = awaiting_final_readback;
                order_mut.pending_fill_since_us = None;
                order_mut.pending_fill_timeout_flagged = false;
                if was_pending_fill {
                    self.pending_fill_count = self.pending_fill_count.saturating_sub(1);
                }
                if !awaiting_final_readback {
                    self.active_order_clients.remove(&client_id);
                }
                self.resting_book_clients.remove(&client_id);
                if was_open {
                    self.track_terminal(client_id);
                }

                self.ledger_sequence = next_seq;
                self.invalidate_view(false);
                Ok(LedgerTransition::Committed {
                    sequence: self.ledger_sequence,
                    kind: LedgerTransitionKind::OrderRejected {
                        order_id,
                        origin,
                        awaiting_final_readback,
                    },
                })
            }
        }
    }

    pub(crate) fn apply_modify_order(
        &mut self,
        order_id: OrderId,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
        timestamp_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        if new_quantity.is_none() && new_price.is_none() {
            return Err(LedgerError::InvalidModification {
                order_id: order_id.0,
                reason: "modify requires at least new_quantity or new_price",
            });
        }
        let client_id = self
            .order_id_to_client
            .get(&order_id)
            .cloned()
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        let order = self.orders.get(&client_id).expect("indexed order exists");
        if !order.state.is_open() {
            return Err(LedgerError::InvalidStateTransition {
                order_id: order_id.0,
                from: order.state,
                action: "ModifyOrder",
            });
        }
        let next_revision = order
            .revision
            .checked_add(1)
            .filter(|&rev| rev < u32::MAX)
            .ok_or(LedgerError::ArithmeticOverflow("order revision"))?;

        let next_qty = new_quantity.unwrap_or(order.original_qty);
        if next_qty.0 <= Decimal::ZERO || next_qty.0 < order.filled_qty.0 {
            return Err(LedgerError::InvalidModification {
                order_id: order_id.0,
                reason: "new_quantity must be positive and >= filled_qty",
            });
        }
        if let Some(price) = new_price {
            if !order.reservation.permits_execution_price(order.side, price) {
                return Err(LedgerError::InvalidModification {
                    order_id: order_id.0,
                    reason: "new_price violates approved execution price bound",
                });
            }
        }

        let old_price = order.conservative_risk_price().0;
        let old_notional = order
            .remaining_qty
            .0
            .checked_mul(old_price)
            .ok_or(LedgerError::ArithmeticOverflow("existing order notional"))?;
        let next_remaining = next_qty.0 - order.filled_qty.0;
        if order.reduce_only && next_remaining > Decimal::ZERO {
            validate_reduce_only(
                ReduceOnlyCheck {
                    symbol: &order.symbol,
                    side: order.side,
                    requested_qty: next_remaining,
                    incoming_tif: order.tif,
                    exclude_client_order_id: Some(order.client_order_id.as_str()),
                },
                &self.positions,
                &self.orders,
                &self.active_order_clients,
            )?;
        }
        let next_conservative_price = new_price.map_or(old_price, |p| p.0.max(old_price));
        let next_notional = next_remaining
            .checked_mul(next_conservative_price)
            .ok_or(LedgerError::ArithmeticOverflow("modified order notional"))?;
        if next_notional > old_notional {
            return Err(LedgerError::InvalidModification {
                order_id: order_id.0,
                reason: "modified notional exceeds existing reserved notional",
            });
        }

        let next_contract_notional = if let Some(ref contract) = order.reservation.notional_contract
        {
            let Some(limit) = new_price.or(order.limit_price) else {
                return Err(LedgerError::InvalidModification {
                    order_id: order_id.0,
                    reason: "notional contract order requires a limit price",
                });
            };
            let rem_notional = next_remaining
                .checked_mul(limit.0)
                .ok_or(LedgerError::ArithmeticOverflow("contract modify notional"))?;
            let total = contract
                .filled_notional
                .checked_add(rem_notional)
                .ok_or(LedgerError::ArithmeticOverflow("contract total notional"))?;
            Some((limit, total))
        } else {
            None
        };

        let order_mut = self.orders.get_mut(&client_id).expect("checked");
        order_mut.original_qty = next_qty;
        order_mut.remaining_qty = Quantity(next_remaining);
        if let Some(price) = new_price {
            order_mut.limit_price = Some(price);
            order_mut.reservation.observed_unit_price =
                Price(order_mut.reservation.observed_unit_price.0.max(price.0));
        }
        if let (Some(contract), Some((limit, requested_notional))) = (
            order_mut.reservation.notional_contract.as_mut(),
            next_contract_notional,
        ) {
            contract.limit_price = limit;
            contract.requested_notional = requested_notional;
            contract.approved_quantity = next_qty;
            contract.approved_limit_price = limit;
            contract.approved_filled_quantity = order_mut.filled_qty;
            contract.approved_filled_notional = contract.filled_notional;
        }
        order_mut.revision = next_revision;
        order_mut.state_changed_at_us = timestamp_us;
        let was_pending_fill = order_mut.state == LedgerOrderState::PendingFill;
        let became_filled = order_mut.filled_qty.0 >= order_mut.original_qty.0;
        if became_filled {
            order_mut.state = LedgerOrderState::Filled;
            order_mut.reservation.awaiting_final_readback = false;
            order_mut.pending_fill_since_us = None;
            order_mut.pending_fill_timeout_flagged = false;
        }
        let final_state = order_mut.state;
        if became_filled {
            if was_pending_fill {
                self.pending_fill_count = self.pending_fill_count.saturating_sub(1);
            }
            self.active_order_clients.remove(&client_id);
            self.resting_book_clients.remove(&client_id);
            self.track_terminal(client_id);
        } else {
            self.sync_resting_book_client(&client_id);
        }

        self.ledger_sequence = next_seq;
        self.invalidate_view(false);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::OrderModified {
                order_id,
                revision: next_revision,
                state: final_state,
            },
        })
    }
}
