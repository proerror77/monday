//! Order admission and acknowledgement transition handlers (`SubmitOrder`, `AckOrder`)
//! for [`AccountLedger`].

use crate::accounting::validate_reduce_only;
use crate::action::{LedgerTransition, LedgerTransitionKind};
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
        self.validate_submit_scope(&envelope)?;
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
                &self.orders,
                None,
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
        validate_ack_payload(
            order,
            &params,
            self.account.account_id.as_ref(),
            self.account.venue,
        )?;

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

    fn validate_submit_scope(&self, envelope: &OrderIntentEnvelope) -> Result<(), LedgerError> {
        if let Some(ref ledger_acct) = self.account.account_id {
            if envelope
                .account_id
                .as_ref()
                .is_some_and(|env_acct| env_acct != ledger_acct)
            {
                return Err(LedgerError::InvalidOrderIntent(
                    "order account_id disagrees with ledger account scope",
                ));
            }
        }
        if let Some(ledger_venue) = self.account.venue {
            if envelope
                .intent
                .target_venue
                .is_some_and(|env_venue| env_venue != ledger_venue)
            {
                return Err(LedgerError::InvalidOrderIntent(
                    "order target_venue disagrees with ledger venue scope",
                ));
            }
        }
        Ok(())
    }
}

fn validate_ack_payload(
    order: &LedgerOrder,
    params: &AckOrderParams,
    ledger_account_id: Option<&AccountId>,
    ledger_venue: Option<VenueId>,
) -> Result<(), LedgerError> {
    let cid = || order.client_order_id.clone();
    if let Some(expected_ledger_acct) = ledger_account_id {
        if params
            .account_id
            .as_ref()
            .is_some_and(|ack_acct| ack_acct != expected_ledger_acct)
        {
            return Err(LedgerError::AckPayloadMismatch {
                client_order_id: cid(),
                reason: "account_id disagrees with ledger account scope",
            });
        }
    }
    if let Some(expected_ledger_venue) = ledger_venue {
        if params
            .venue
            .is_some_and(|ack_venue| ack_venue != expected_ledger_venue)
        {
            return Err(LedgerError::AckPayloadMismatch {
                client_order_id: cid(),
                reason: "venue disagrees with ledger venue scope",
            });
        }
    }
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
        let max_price = price.0.max(order.reservation.observed_unit_price.0);
        order
            .remaining_qty
            .0
            .checked_mul(max_price)
            .ok_or(LedgerError::ArithmeticOverflow(
                "ack requested_price notional",
            ))?;
    }
    Ok(())
}
