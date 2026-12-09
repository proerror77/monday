//! Order lifecycle transition handlers (`SubmitOrder`, `AckOrder`, `RequestCancel`,
//! `CancelOrder`, `RejectOrder`, `ModifyOrder`) for [`AccountLedger`].

use crate::accounting::validate_reduce_only;
use crate::action::{LedgerTransition, LedgerTransitionKind, RejectionOrigin};
use crate::ledger::AccountLedger;
use crate::types::{LedgerError, LedgerOrder, LedgerOrderState, LedgerReservation};
use hft_core::{AccountId, OrderId, Price, Quantity, Side, Symbol, Timestamp, VenueId};
use ports::OrderIntentEnvelope;
use rust_decimal::Decimal;

/// Bundled parameters for `LedgerAction::AckOrder`.
pub(crate) struct AckOrderParams {
    pub order_id: OrderId,
    pub client_order_id: Option<String>,
    pub account_id: Option<AccountId>,
    pub venue: Option<VenueId>,
    pub symbol: Symbol,
    pub side: Side,
    pub quantity: Quantity,
    pub requested_price: Option<Price>,
    pub strategy_id: String,
    pub is_venue_ack: bool,
    pub timestamp_us: Timestamp,
}

impl AccountLedger {
    pub(crate) fn apply_submit_order(
        &mut self,
        envelope: OrderIntentEnvelope,
        timestamp_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        let reservation = LedgerReservation::from_envelope(&envelope)?;
        if self.orders.contains_key(&envelope.client_order_id) {
            return Err(LedgerError::DuplicateClientOrderId(
                envelope.client_order_id,
            ));
        }
        if envelope.lifecycle.reduce_only {
            validate_reduce_only(
                &envelope.intent.symbol,
                envelope.intent.side,
                envelope.intent.quantity.0,
                &self.positions,
            )?;
        }

        let client_order_id = envelope.client_order_id;
        let order = LedgerOrder {
            client_order_id: client_order_id.clone(),
            order_id: None,
            venue_order_id: None,
            venue_order_history: Vec::new(),
            strategy_id: envelope.intent.strategy_id,
            account_id: envelope.account_id,
            venue: envelope.intent.target_venue,
            symbol: envelope.intent.symbol,
            asset_class: envelope.intent.asset_class,
            product_type: envelope.intent.product_type,
            side: envelope.intent.side,
            order_type: envelope.intent.order_type,
            tif: envelope.intent.time_in_force,
            reduce_only: envelope.lifecycle.reduce_only,
            limit_price: envelope.intent.price,
            original_qty: envelope.intent.quantity,
            filled_qty: Quantity::zero(),
            remaining_qty: envelope.intent.quantity,
            avg_fill_price: None,
            state: LedgerOrderState::PendingNew,
            revision: 0,
            state_changed_at_us: timestamp_us,
            rejection_reason: None,
            reservation,
        };

        self.orders.insert(client_order_id.clone(), order);
        self.ledger_sequence = next_seq;
        self.rebuild_cached_view();
        self.dirty = true;
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::OrderSubmitted { client_order_id },
        })
    }

    pub(crate) fn apply_ack_order(
        &mut self,
        params: AckOrderParams,
    ) -> Result<LedgerTransition, LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        if params.order_id.0.trim().is_empty() {
            return Err(LedgerError::InvalidOrderIntent(
                "ack order_id must not be empty",
            ));
        }
        if params.quantity.0 <= Decimal::ZERO {
            return Err(LedgerError::InvalidOrderIntent(
                "ack quantity must be strictly positive",
            ));
        }

        let existing_binding = self.order_id_to_client.get(&params.order_id).cloned();
        let (target_client_id, needs_bind) = match (&existing_binding, &params.client_order_id) {
            (Some(bound_cid), Some(req_cid)) => {
                if bound_cid != req_cid {
                    return Err(LedgerError::DuplicateOrderId(params.order_id.0));
                }
                (bound_cid.clone(), false)
            }
            (Some(bound_cid), None) => (bound_cid.clone(), false),
            (None, Some(req_cid)) => {
                let order = self
                    .orders
                    .get(req_cid)
                    .ok_or_else(|| LedgerError::UnknownClientOrderId(req_cid.clone()))?;
                if let Some(ref existing_oid) = order.order_id {
                    if existing_oid != &params.order_id {
                        return Err(LedgerError::AckPayloadMismatch {
                            client_order_id: req_cid.clone(),
                            reason: "client_order_id already bound to a different order_id",
                        });
                    }
                }
                (req_cid.clone(), order.order_id.is_none())
            }
            (None, None) => {
                return Err(self.fail_reconciliation(
                    Some(params.order_id),
                    "ack order lacks both existing order_id binding and client_order_id",
                ));
            }
        };

        let order = self
            .orders
            .get(&target_client_id)
            .ok_or_else(|| LedgerError::UnknownClientOrderId(target_client_id.clone()))?;
        if order.state.is_terminal() {
            return Err(LedgerError::InvalidStateTransition {
                order_id: params.order_id.0,
                from: order.state,
                action: "AckOrder",
            });
        }
        if needs_bind && order.revision != 0 {
            return Err(LedgerError::AckPayloadMismatch {
                client_order_id: target_client_id,
                reason: "initial order binding requires revision == 0",
            });
        }
        validate_ack_payload(order, &params)?;

        let next_state = if params.is_venue_ack && order.state == LedgerOrderState::PendingNew {
            LedgerOrderState::Accepted
        } else {
            order.state
        };

        let order = self.orders.get_mut(&target_client_id).expect("checked");
        if needs_bind {
            order.order_id = Some(params.order_id.clone());
            order.venue_order_id = Some(params.order_id.0.clone());
            self.order_id_to_client
                .insert(params.order_id.clone(), target_client_id.clone());
        }
        if order.account_id.is_none() {
            order.account_id = params.account_id;
        }
        if order.venue.is_none() {
            order.venue = params.venue;
        }
        if let Some(price) = params.requested_price {
            if order.limit_price.is_none() {
                order.limit_price = Some(price);
            }
        }
        order.state = next_state;
        order.state_changed_at_us = params.timestamp_us;

        self.ledger_sequence = next_seq;
        self.rebuild_cached_view();
        self.dirty = true;
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::OrderAcknowledged {
                client_order_id: target_client_id,
                order_id: params.order_id,
                state: next_state,
            },
        })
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
        if !order.state.is_open() {
            return Err(LedgerError::InvalidStateTransition {
                order_id: order_id.0,
                from: order.state,
                action: "RequestCancel",
            });
        }

        let order_mut = self.orders.get_mut(&client_id).expect("checked");
        order_mut.state = LedgerOrderState::CancelPending;
        order_mut.state_changed_at_us = timestamp_us;

        self.ledger_sequence = next_seq;
        self.rebuild_cached_view();
        self.dirty = true;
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
        let awaiting_final_readback =
            !(final_venue_proof || order.remaining_qty.0 == Decimal::ZERO);
        let order_mut = self.orders.get_mut(&client_id).expect("checked");
        order_mut.state = LedgerOrderState::Canceled;
        order_mut.state_changed_at_us = timestamp_us;
        order_mut.reservation.awaiting_final_readback = awaiting_final_readback;
        if was_open {
            self.track_terminal(client_id);
        }

        self.ledger_sequence = next_seq;
        self.rebuild_cached_view();
        self.dirty = true;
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
                self.track_terminal(client_id);

                self.ledger_sequence = next_seq;
                self.rebuild_cached_view();
                self.dirty = true;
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
                let awaiting_final_readback =
                    !(final_venue_proof || order.remaining_qty.0 == Decimal::ZERO);
                let order_mut = self.orders.get_mut(&client_id).expect("checked");
                order_mut.state = LedgerOrderState::Rejected;
                order_mut.rejection_reason = Some(reason);
                order_mut.state_changed_at_us = timestamp_us;
                order_mut.reservation.awaiting_final_readback = awaiting_final_readback;
                if was_open {
                    self.track_terminal(client_id);
                }

                self.ledger_sequence = next_seq;
                self.rebuild_cached_view();
                self.dirty = true;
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
                    reason: "new_price violates approved execution_price_bound",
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
            validate_reduce_only(&order.symbol, order.side, next_remaining, &self.positions)?;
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
        let became_filled = order_mut.filled_qty.0 >= order_mut.original_qty.0;
        if became_filled {
            order_mut.state = LedgerOrderState::Filled;
            order_mut.reservation.awaiting_final_readback = false;
        }
        let final_state = order_mut.state;
        if became_filled {
            self.track_terminal(client_id);
        }

        self.ledger_sequence = next_seq;
        self.rebuild_cached_view();
        self.dirty = true;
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

fn validate_ack_payload(order: &LedgerOrder, params: &AckOrderParams) -> Result<(), LedgerError> {
    let cid = || order.client_order_id.clone();
    if order
        .account_id
        .as_ref()
        .is_some_and(|expected| params.account_id.as_ref() != Some(expected))
    {
        return Err(LedgerError::AckPayloadMismatch {
            client_order_id: cid(),
            reason: "account_id mismatch",
        });
    }
    if order
        .venue
        .is_some_and(|expected| params.venue != Some(expected))
    {
        return Err(LedgerError::AckPayloadMismatch {
            client_order_id: cid(),
            reason: "venue mismatch",
        });
    }
    if order.strategy_id != params.strategy_id {
        return Err(LedgerError::AckPayloadMismatch {
            client_order_id: cid(),
            reason: "strategy_id mismatch",
        });
    }
    if order.symbol != params.symbol {
        return Err(LedgerError::AckPayloadMismatch {
            client_order_id: cid(),
            reason: "symbol mismatch",
        });
    }
    if order.side != params.side {
        return Err(LedgerError::AckPayloadMismatch {
            client_order_id: cid(),
            reason: "side mismatch",
        });
    }
    if order.original_qty != params.quantity {
        return Err(LedgerError::AckPayloadMismatch {
            client_order_id: cid(),
            reason: "quantity mismatch",
        });
    }
    if let Some(price) = params.requested_price {
        if !order.reservation.permits_execution_price(order.side, price)
            || price.0 > order.reservation.unit_price.0
        {
            return Err(LedgerError::AckPayloadMismatch {
                client_order_id: cid(),
                reason: "requested_price violates admitted execution_price_bound",
            });
        }
    }
    Ok(())
}
