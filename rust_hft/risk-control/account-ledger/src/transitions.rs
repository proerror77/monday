//! Order admission, acknowledgement, and external observation transition handlers
//! (`SubmitOrder`, `AckOrder`, `ObserveExternalOrder`, `ConfirmVenueAck`) for [`AccountLedger`].

use crate::accounting::{validate_reduce_only, ReduceOnlyCheck};
use crate::action::{LedgerTransition, LedgerTransitionKind};
use crate::ledger::AccountLedger;
use crate::types::{LedgerError, LedgerOrder, LedgerOrderState, LedgerReservation};
use hft_core::{
    AccountId, AssetClass, OrderId, OrderType, Price, ProductType, Quantity, Side, Symbol,
    TimeInForce, Timestamp, VenueId,
};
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

/// Bundled parameters for `LedgerAction::ObserveExternalOrder`.
pub(crate) struct ObserveExternalOrderParams {
    pub order_id: OrderId,
    pub client_order_id: Option<String>,
    pub account_id: Option<AccountId>,
    pub venue: Option<VenueId>,
    pub symbol: Symbol,
    pub side: Side,
    pub quantity: Quantity,
    pub requested_price: Option<Price>,
    pub strategy_id: String,
    pub timestamp_us: Timestamp,
}

impl AccountLedger {
    /// Zero-clone-envelope equivalent of `LedgerAction::SubmitOrder`, avoiding cloning
    /// unused lifecycle/price-reference metadata when callers retain ownership of `envelope`.
    pub fn submit_order_ref(
        &mut self,
        envelope: &OrderIntentEnvelope,
        strip_market_price: bool,
        timestamp_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        let reservation =
            LedgerReservation::from_envelope_with_options(envelope, strip_market_price)?;
        self.validate_submit_scope(envelope)?;
        if self.orders.contains_key(&envelope.client_order_id) {
            return Err(LedgerError::DuplicateClientOrderId(
                envelope.client_order_id.clone(),
            ));
        }
        if envelope.lifecycle.reduce_only {
            validate_reduce_only(
                ReduceOnlyCheck {
                    symbol: &envelope.intent.symbol,
                    side: envelope.intent.side,
                    requested_qty: envelope.intent.quantity.0,
                    incoming_tif: envelope.intent.time_in_force,
                    exclude_client_order_id: None,
                },
                &self.positions,
                &self.orders,
                &self.active_order_clients,
            )?;
        }

        let client_order_id = envelope.client_order_id.clone();
        let limit_price = if strip_market_price && envelope.intent.order_type == OrderType::Market {
            None
        } else {
            envelope.intent.price
        };
        let order = LedgerOrder {
            client_order_id: client_order_id.clone(),
            order_id: None,
            venue_order_id: None,
            venue_order_history: Vec::new(),
            strategy_id: envelope.intent.strategy_id.clone(),
            account_id: envelope.account_id.clone(),
            venue: envelope.intent.target_venue,
            symbol: envelope.intent.symbol.clone(),
            asset_class: envelope.intent.asset_class,
            product_type: envelope.intent.product_type,
            side: envelope.intent.side,
            order_type: envelope.intent.order_type,
            tif: envelope.intent.time_in_force,
            reduce_only: envelope.lifecycle.reduce_only,
            limit_price,
            original_qty: envelope.intent.quantity,
            filled_qty: Quantity::zero(),
            remaining_qty: envelope.intent.quantity,
            avg_fill_price: None,
            state: LedgerOrderState::PendingNew,
            revision: 0,
            state_changed_at_us: timestamp_us,
            rejection_reason: None,
            reservation,
            has_approved_reservation: true,
            external_client_id_absent: false,
            pending_fill_since_us: None,
            pending_fill_timeout_flagged: false,
        };

        let pending_exposure = crate::view_builder::order_to_pending_exposure(&order);
        self.orders.insert(client_order_id.clone(), order);
        self.active_order_clients.insert(client_order_id.clone());
        self.ledger_sequence = next_seq;
        self.invalidate_view_after_submit(pending_exposure);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::OrderSubmitted { client_order_id },
        })
    }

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
                ReduceOnlyCheck {
                    symbol: &envelope.intent.symbol,
                    side: envelope.intent.side,
                    requested_qty: envelope.intent.quantity.0,
                    incoming_tif: envelope.intent.time_in_force,
                    exclude_client_order_id: None,
                },
                &self.positions,
                &self.orders,
                &self.active_order_clients,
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
            has_approved_reservation: true,
            external_client_id_absent: false,
            pending_fill_since_us: None,
            pending_fill_timeout_flagged: false,
        };

        let pending_exposure = crate::view_builder::order_to_pending_exposure(&order);
        self.orders.insert(client_order_id.clone(), order);
        self.active_order_clients.insert(client_order_id.clone());
        self.ledger_sequence = next_seq;
        self.invalidate_view_after_submit(pending_exposure);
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
                let bound_order = self.orders.get(bound_cid);
                let bound_absent = bound_order.is_some_and(|ord| ord.external_client_id_absent);
                if bound_absent || bound_cid != req_cid {
                    return Err(LedgerError::DuplicateOrderId(params.order_id.0));
                }
                (bound_cid.clone(), false)
            }
            (Some(bound_cid), None) => (bound_cid.clone(), false),
            (None, Some(req_cid)) => {
                let order = self
                    .orders
                    .get(req_cid)
                    .filter(|ord| !ord.external_client_id_absent)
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

        self.sync_resting_book_client(&target_client_id);
        self.ledger_sequence = next_seq;
        self.invalidate_view(false);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::OrderAcknowledged {
                client_order_id: target_client_id,
                order_id: params.order_id,
                state: next_state,
            },
        })
    }

    pub(crate) fn apply_observe_external_order(
        &mut self,
        params: ObserveExternalOrderParams,
    ) -> Result<LedgerTransition, LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        if params.order_id.0.trim().is_empty() {
            return Err(LedgerError::InvalidOrderIntent(
                "external order_id must not be empty",
            ));
        }
        if params.quantity.0 <= Decimal::ZERO {
            return Err(LedgerError::InvalidOrderIntent(
                "external order quantity must be strictly positive",
            ));
        }
        if params
            .requested_price
            .is_some_and(|price| price.0 <= Decimal::ZERO)
        {
            return Err(LedgerError::InvalidOrderIntent(
                "external order price must be strictly positive",
            ));
        }
        if let Some(ref ledger_acct) = self.account.account_id {
            if params
                .account_id
                .as_ref()
                .is_some_and(|acct| acct != ledger_acct)
            {
                return Err(LedgerError::InvalidOrderIntent(
                    "external order account_id disagrees with ledger account scope",
                ));
            }
        }
        if let Some(ledger_venue) = self.account.venue {
            if params.venue.is_some_and(|venue| venue != ledger_venue) {
                return Err(LedgerError::InvalidOrderIntent(
                    "external order venue disagrees with ledger venue scope",
                ));
            }
        }
        if self.order_id_to_client.contains_key(&params.order_id) {
            return Err(LedgerError::DuplicateOrderId(params.order_id.0));
        }

        let (key, external_client_id_absent) =
            match params.client_order_id.filter(|cid| !cid.trim().is_empty()) {
                Some(cid) => (cid, false),
                None => (format!("__external__:{}", params.order_id.0), true),
            };
        if self.orders.contains_key(&key) {
            return Err(LedgerError::DuplicateClientOrderId(key));
        }

        let unit_price = params
            .requested_price
            .or_else(|| self.market_prices.get(&params.symbol).copied())
            .unwrap_or_else(Price::zero);
        let order_type = if params.requested_price.is_some() {
            OrderType::Limit
        } else {
            OrderType::Market
        };
        let (asset_class, product_type) = self
            .instruments
            .get(&params.symbol)
            .map_or((AssetClass::Crypto, ProductType::Spot), |inst| {
                (inst.asset_class, inst.product_type)
            });
        let order = LedgerOrder {
            client_order_id: key.clone(),
            order_id: Some(params.order_id.clone()),
            venue_order_id: Some(params.order_id.0.clone()),
            venue_order_history: Vec::new(),
            strategy_id: params.strategy_id,
            account_id: params.account_id,
            venue: params.venue,
            symbol: params.symbol,
            asset_class,
            product_type,
            side: params.side,
            order_type,
            tif: TimeInForce::GTC,
            reduce_only: false,
            limit_price: params.requested_price,
            original_qty: params.quantity,
            filled_qty: Quantity::zero(),
            remaining_qty: params.quantity,
            avg_fill_price: None,
            state: LedgerOrderState::PendingNew,
            revision: 0,
            state_changed_at_us: params.timestamp_us,
            rejection_reason: None,
            reservation: LedgerReservation {
                unit_price,
                execution_price_bound: unit_price,
                observed_unit_price: unit_price,
                is_passive_post_only: false,
                awaiting_final_readback: false,
                notional_contract: None,
            },
            has_approved_reservation: false,
            external_client_id_absent,
            pending_fill_since_us: None,
            pending_fill_timeout_flagged: false,
        };

        self.orders.insert(key.clone(), order);
        self.order_id_to_client
            .insert(params.order_id.clone(), key.clone());
        self.active_order_clients.insert(key.clone());
        self.sync_resting_book_client(&key);
        self.reconciliation.recovery_required = true;
        self.ledger_sequence = next_seq;
        self.invalidate_view(false);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::ExternalOrderObserved {
                order_id: params.order_id,
            },
        })
    }

    pub(crate) fn apply_confirm_venue_ack(
        &mut self,
        order_id: OrderId,
        timestamp_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        let client_id = self
            .order_id_to_client
            .get(&order_id)
            .cloned()
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        let order = self.orders.get(&client_id).expect("indexed order exists");
        if order.state.is_terminal() {
            return Err(LedgerError::InvalidStateTransition {
                order_id: order_id.0,
                from: order.state,
                action: "ConfirmVenueAck",
            });
        }
        if order.state != LedgerOrderState::PendingNew {
            return Ok(LedgerTransition::DuplicateIgnored {
                sequence: self.ledger_sequence,
                order_id,
                event_id: "ack".to_string(),
            });
        }
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        let order_mut = self.orders.get_mut(&client_id).expect("checked");
        order_mut.state = LedgerOrderState::Accepted;
        order_mut.state_changed_at_us = timestamp_us;
        self.sync_resting_book_client(&client_id);
        self.ledger_sequence = next_seq;
        self.invalidate_view(false);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::VenueAckConfirmed {
                order_id,
                state: LedgerOrderState::Accepted,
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
