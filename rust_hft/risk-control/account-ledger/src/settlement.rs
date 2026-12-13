//! Fill, fee, mark-price, cash-balance, and account-readback settlement handlers
//! (`ApplyFill`, `ApplyFee`, `MarkPrices`, `UpdateCashBalance`, `PublishAccountReadback`)
//! for [`AccountLedger`].

use crate::accounting::{
    apply_planned_mark_to_market, plan_fill_update, plan_mark_to_market, MarkToMarketOverrides,
};
use crate::action::{LedgerTransition, LedgerTransitionKind};
use crate::ledger::AccountLedger;
use crate::types::{LedgerError, LedgerOrderState, DEFAULT_MAX_JOURNAL_ID_ENTRIES};
use hft_core::{OrderId, OrderType, Price, Quantity, Side, Symbol, Timestamp};
use ports::{AccountView, NotionalFillContract};
use rust_decimal::Decimal;
use std::collections::HashMap;
use tracing::debug;

impl AccountLedger {
    pub(crate) fn apply_fill(
        &mut self,
        order_id: OrderId,
        fill_id: String,
        price: Price,
        quantity: Quantity,
        timestamp_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        if fill_id.trim().is_empty() {
            return Err(self
                .fail_reconciliation(Some(order_id), "fill is missing venue execution identity"));
        }
        if self.journal.has_fill(&order_id, &fill_id) {
            debug!(order_id = %order_id.0, fill_id = %fill_id, "duplicate fill ignored");
            return Ok(LedgerTransition::DuplicateIgnored {
                sequence: self.ledger_sequence,
                order_id,
                event_id: fill_id,
            });
        }
        if quantity.0 <= Decimal::ZERO {
            return Err(self.fail_reconciliation(Some(order_id), "fill has non-positive quantity"));
        }
        if price.0 <= Decimal::ZERO {
            return Err(self.fail_reconciliation(Some(order_id), "fill has non-positive price"));
        }
        let Some(client_id) = self.order_id_to_client.get(&order_id).cloned() else {
            return Err(
                self.fail_reconciliation(Some(order_id), "fill references an unknown order")
            );
        };
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;

        let order = self.orders.get(&client_id).expect("indexed order exists");
        let existing_pos = self.positions.get(&order.symbol);
        let instrument = self.instruments.get(&order.symbol);
        let planned = match plan_fill_update(
            &self.account,
            order,
            existing_pos,
            instrument,
            price,
            quantity,
            timestamp_us,
        ) {
            Ok(plan) => plan,
            Err(LedgerError::ReconciliationRequired { reason, .. }) => {
                return Err(self.fail_reconciliation(Some(order_id), reason));
            }
            Err(other) => return Err(other),
        };

        let symbol = order.symbol.clone();
        let planned_mtm = plan_mark_to_market(
            &self.account,
            &self.positions,
            &self.market_prices,
            MarkToMarketOverrides {
                single_price: Some((&symbol, price)),
                single_position: Some((&symbol, planned.new_position.as_ref())),
                cash_balance: Some(planned.new_cash_balance),
                ..MarkToMarketOverrides::default()
            },
        )?;

        self.journal.insert_fill(
            order_id.clone(),
            fill_id.clone(),
            DEFAULT_MAX_JOURNAL_ID_ENTRIES,
        );
        self.journal
            .record_accounting_event(order_id.clone(), format!("fill:{fill_id}"));

        let order_mut = self.orders.get_mut(&client_id).expect("checked");
        let was_pending_fill = order_mut.state == LedgerOrderState::PendingFill;
        order_mut.filled_qty = Quantity(planned.new_filled_qty);
        order_mut.remaining_qty = Quantity(planned.new_remaining_qty);
        order_mut.avg_fill_price = Some(planned.new_avg_fill_price);
        order_mut.state = planned.next_state;
        order_mut.state_changed_at_us = timestamp_us;
        if planned.became_terminal {
            order_mut.pending_fill_since_us = None;
            order_mut.pending_fill_timeout_flagged = false;
        }
        if planned.clear_readback {
            order_mut.reservation.awaiting_final_readback = false;
        }
        if let (Some(contract), Some(next_notional)) = (
            order_mut.reservation.notional_contract.as_mut(),
            planned.new_notional_filled,
        ) {
            contract.filled_notional = next_notional;
        }
        let still_active = order_mut.has_active_reservation();
        if was_pending_fill && planned.next_state != LedgerOrderState::PendingFill {
            self.pending_fill_count = self.pending_fill_count.saturating_sub(1);
        }
        if !still_active {
            self.active_order_clients.remove(&client_id);
        }
        self.sync_resting_book_client(&client_id);
        if planned.became_terminal {
            self.track_terminal(client_id);
        }

        let position_closed = planned.new_position.is_none();
        if let Some(pos) = planned.new_position {
            self.positions.insert(symbol.clone(), pos);
        } else {
            self.positions.remove(&symbol);
        }

        self.account.cash_balance = planned.new_cash_balance;
        self.account.realized_pnl = planned.new_account_realized_pnl;
        self.market_prices.insert(symbol, price);
        apply_planned_mark_to_market(&mut self.account, &mut self.positions, planned_mtm);

        self.ledger_sequence = next_seq;
        self.invalidate_view(true);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::FillApplied {
                order_id,
                fill_id,
                order_state: planned.next_state,
                realized_pnl_delta: planned.realized_pnl_delta,
                position_closed,
            },
        })
    }

    pub(crate) fn apply_fee(
        &mut self,
        order_id: OrderId,
        fee_id: String,
        amount: Decimal,
        _timestamp_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        if fee_id.trim().is_empty() {
            return Err(
                self.fail_reconciliation(Some(order_id), "fee is missing venue execution identity")
            );
        }
        if self.journal.has_fee(&order_id, &fee_id) {
            debug!(order_id = %order_id.0, fee_id = %fee_id, "duplicate fee ignored");
            return Ok(LedgerTransition::DuplicateIgnored {
                sequence: self.ledger_sequence,
                order_id,
                event_id: fee_id,
            });
        }
        if amount < Decimal::ZERO {
            return Err(self.fail_reconciliation(Some(order_id), "fee amount is negative"));
        }
        if !self.order_id_to_client.contains_key(&order_id) {
            return Err(self.fail_reconciliation(Some(order_id), "fee references an unknown order"));
        }
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        let new_cash = self
            .account
            .cash_balance
            .checked_sub(amount)
            .ok_or(LedgerError::ArithmeticOverflow("fee cash balance"))?;
        let new_realized = self
            .account
            .realized_pnl
            .checked_sub(amount)
            .ok_or(LedgerError::ArithmeticOverflow("fee realized pnl"))?;
        let new_total_fees = self
            .account
            .total_fees
            .checked_add(amount)
            .ok_or(LedgerError::ArithmeticOverflow("total fees"))?;
        let planned_mtm = plan_mark_to_market(
            &self.account,
            &self.positions,
            &self.market_prices,
            MarkToMarketOverrides {
                cash_balance: Some(new_cash),
                ..MarkToMarketOverrides::default()
            },
        )?;

        self.journal.insert_fee(
            order_id.clone(),
            fee_id.clone(),
            DEFAULT_MAX_JOURNAL_ID_ENTRIES,
        );
        self.journal
            .record_accounting_event(order_id.clone(), format!("fee:{fee_id}"));
        self.account.cash_balance = new_cash;
        self.account.realized_pnl = new_realized;
        self.account.total_fees = new_total_fees;
        apply_planned_mark_to_market(&mut self.account, &mut self.positions, planned_mtm);

        self.ledger_sequence = next_seq;
        self.invalidate_view(true);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::FeeApplied {
                order_id,
                fee_id,
                amount,
            },
        })
    }

    pub(crate) fn apply_mark_prices(
        &mut self,
        prices: HashMap<Symbol, Price>,
        timestamp_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        for (symbol, price) in &prices {
            if price.0 <= Decimal::ZERO {
                return Err(LedgerError::InvalidMarkPrice {
                    symbol: symbol.clone(),
                    price: price.0,
                });
            }
        }
        let updated_symbols = prices.len();
        let affects_positions = !self.positions.is_empty()
            && prices
                .keys()
                .any(|symbol| self.positions.contains_key(symbol));
        if !affects_positions {
            for (symbol, price) in prices {
                self.market_prices.insert(symbol, price);
            }
            self.ledger_sequence = next_seq;
            self.invalidate_view_after_mark_prices(false);
            return Ok(LedgerTransition::Committed {
                sequence: self.ledger_sequence,
                kind: LedgerTransitionKind::PricesMarked { updated_symbols },
            });
        }

        let planned_mtm = plan_mark_to_market(
            &self.account,
            &self.positions,
            &self.market_prices,
            MarkToMarketOverrides {
                prices: Some(&prices),
                ..MarkToMarketOverrides::default()
            },
        )?;
        for (symbol, price) in prices {
            self.market_prices.insert(symbol.clone(), price);
            if let Some(pos) = self.positions.get_mut(&symbol) {
                pos.updated_at_us = timestamp_us;
            }
        }
        apply_planned_mark_to_market(&mut self.account, &mut self.positions, planned_mtm);

        self.ledger_sequence = next_seq;
        self.invalidate_view_after_mark_prices(true);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::PricesMarked { updated_symbols },
        })
    }

    /// Zero-map-allocation hot-path equivalent of `LedgerAction::MarkPrices` for borrowed
    /// `(Symbol, Price)` slices. Preserves `cached_pending_exposures` and skips `AccountView`
    /// invalidation and MTM recomputation when no updated symbol has an open position.
    pub fn apply_mark_prices_slice(
        &mut self,
        prices: &[(Symbol, Price)],
        timestamp_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        let mut affects_positions = false;
        for (symbol, price) in prices {
            if price.0 <= Decimal::ZERO {
                return Err(LedgerError::InvalidMarkPrice {
                    symbol: symbol.clone(),
                    price: price.0,
                });
            }
            if !affects_positions && self.positions.contains_key(symbol) {
                affects_positions = true;
            }
        }
        let updated_symbols = prices.len();
        if !affects_positions {
            for (symbol, price) in prices {
                if let Some(slot) = self.market_prices.get_mut(symbol) {
                    *slot = *price;
                } else {
                    self.market_prices.insert(symbol.clone(), *price);
                }
            }
            self.ledger_sequence = next_seq;
            self.invalidate_view_after_mark_prices(false);
            return Ok(LedgerTransition::Committed {
                sequence: self.ledger_sequence,
                kind: LedgerTransitionKind::PricesMarked { updated_symbols },
            });
        }

        let mut pos_overrides = HashMap::with_capacity(self.positions.len());
        for (symbol, price) in prices {
            if self.positions.contains_key(symbol) {
                pos_overrides.insert(symbol.clone(), *price);
            }
        }
        let planned_mtm = plan_mark_to_market(
            &self.account,
            &self.positions,
            &self.market_prices,
            MarkToMarketOverrides {
                prices: Some(&pos_overrides),
                ..MarkToMarketOverrides::default()
            },
        )?;
        for (symbol, price) in prices {
            if let Some(slot) = self.market_prices.get_mut(symbol) {
                *slot = *price;
            } else {
                self.market_prices.insert(symbol.clone(), *price);
            }
            if let Some(pos) = self.positions.get_mut(symbol) {
                pos.updated_at_us = timestamp_us;
            }
        }
        apply_planned_mark_to_market(&mut self.account, &mut self.positions, planned_mtm);

        self.ledger_sequence = next_seq;
        self.invalidate_view_after_mark_prices(true);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::PricesMarked { updated_symbols },
        })
    }

    pub(crate) fn apply_update_cash_balance(
        &mut self,
        cash_balance: Decimal,
    ) -> Result<LedgerTransition, LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        let planned_mtm = plan_mark_to_market(
            &self.account,
            &self.positions,
            &self.market_prices,
            MarkToMarketOverrides {
                cash_balance: Some(cash_balance),
                ..MarkToMarketOverrides::default()
            },
        )?;
        self.account.cash_balance = cash_balance;
        apply_planned_mark_to_market(&mut self.account, &mut self.positions, planned_mtm);
        self.ledger_sequence = next_seq;
        self.invalidate_view(true);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::CashBalanceUpdated { cash_balance },
        })
    }

    pub(crate) fn apply_publish_account_readback(
        &mut self,
        account_view: AccountView,
        observed_at_us: Timestamp,
    ) -> Result<LedgerTransition, LedgerError> {
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        self.validate_account_readback_scope(&account_view)?;
        let synced_positions = self.build_readback_positions(&account_view, observed_at_us);
        if self.account.account_id.is_none() {
            self.account.account_id = account_view.account_id;
        }
        self.account.cash_balance = account_view.cash_balance;
        self.account.asset_inventory = account_view.asset_inventory;
        self.account.tokenized_securities_attestations =
            account_view.tokenized_securities_attestations;
        self.account.realized_pnl = account_view.realized_pnl;
        self.account.unrealized_pnl = account_view.unrealized_pnl;
        self.account.high_water_mark = account_view.high_water_mark;
        self.account.drawdown_pct = account_view.drawdown_pct;
        self.account.max_drawdown_pct = account_view.max_drawdown_pct;
        if account_view.session_start_us != 0 {
            self.account.session_start_us = account_view.session_start_us;
        }
        self.positions = synced_positions;
        self.ledger_sequence = next_seq;
        self.invalidate_view(true);
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::AccountReadbackPublished,
        })
    }

    /// Updates the current venue order identity for a bound order, preserving prior IDs in history.
    pub fn replace_venue_order_id(
        &mut self,
        order_id: &OrderId,
        new_venue_order_id: String,
    ) -> Result<(), LedgerError> {
        if new_venue_order_id.trim().is_empty() {
            return Err(LedgerError::InvalidOrderIntent(
                "venue_order_id must not be empty",
            ));
        }
        let client_id = self
            .order_id_to_client
            .get(order_id)
            .cloned()
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        let order = self
            .orders
            .get_mut(&client_id)
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        if order.venue_order_id.as_deref() != Some(new_venue_order_id.as_str()) {
            if let Some(previous) = order.venue_order_id.replace(new_venue_order_id) {
                order.venue_order_history.push(previous);
            }
            self.invalidate_view(false);
        }
        Ok(())
    }

    /// Enables the canonical notional-fill exception for a non-reduce BUY order.
    pub fn register_notional_fill_contract(
        &mut self,
        order_id: &OrderId,
        limit_price: Price,
    ) -> Result<(), LedgerError> {
        if limit_price.0 <= Decimal::ZERO {
            return Err(LedgerError::InvalidOrderIntent(
                "notional fill contract requires a strictly positive limit price",
            ));
        }
        let client_id = self
            .order_id_to_client
            .get(order_id)
            .cloned()
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        let order = self
            .orders
            .get_mut(&client_id)
            .ok_or_else(|| LedgerError::UnknownOrderId(order_id.0.clone()))?;
        if let Some(existing) = &order.reservation.notional_contract {
            if existing.limit_price == limit_price
                && existing.approved_quantity == order.original_qty
                && order.filled_qty.0 == Decimal::ZERO
                && existing.filled_notional == Decimal::ZERO
            {
                return Ok(());
            }
            return Err(LedgerError::InvalidOrderIntent(
                "notional fill contract already registered for this order",
            ));
        }
        if !order.state.is_open() {
            return Err(LedgerError::InvalidStateTransition {
                order_id: order_id.0.clone(),
                from: order.state,
                action: "register_notional_fill_contract",
            });
        }
        if order.filled_qty.0 > Decimal::ZERO {
            return Err(LedgerError::InvalidOrderIntent(
                "cannot register notional fill contract on a partially filled order",
            ));
        }
        if order.order_type != OrderType::Limit {
            return Err(LedgerError::InvalidOrderIntent(
                "notional fill contract is only valid for Limit orders",
            ));
        }
        if order.side != Side::Buy || order.reduce_only {
            return Err(LedgerError::InvalidOrderIntent(
                "notional fill contract is only valid for non-reduce BUY orders",
            ));
        }
        if !order
            .reservation
            .permits_execution_price(order.side, limit_price)
            || limit_price.0 > order.reservation.unit_price.0
        {
            return Err(LedgerError::InvalidOrderIntent(
                "notional fill contract price violates admitted execution_price_bound",
            ));
        }
        if let Some(existing) = order.limit_price {
            if existing != limit_price {
                return Err(LedgerError::InvalidOrderIntent(
                    "notional fill contract price disagrees with order limit price",
                ));
            }
        }
        let requested_notional = order
            .original_qty
            .0
            .checked_mul(limit_price.0)
            .ok_or(LedgerError::ArithmeticOverflow("notional contract"))?;
        let conservative_price = limit_price.0.max(order.reservation.observed_unit_price.0);
        order
            .remaining_qty
            .0
            .checked_mul(conservative_price)
            .ok_or(LedgerError::ArithmeticOverflow(
                "notional contract risk exposure",
            ))?;
        let limit_changed = order.limit_price != Some(limit_price);
        order.limit_price = Some(limit_price);
        order.reservation.notional_contract = Some(NotionalFillContract {
            requested_notional,
            limit_price,
            filled_notional: Decimal::ZERO,
            reduce_only: order.reduce_only,
            approved_quantity: order.original_qty,
            approved_limit_price: limit_price,
            approved_filled_quantity: order.filled_qty,
            approved_filled_notional: Decimal::ZERO,
        });
        if limit_changed {
            self.invalidate_view(false);
        }
        Ok(())
    }
}
