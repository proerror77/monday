//! Fill, fee, and mark-price settlement handlers (`ApplyFill`, `ApplyFee`, `MarkPrices`)
//! for [`AccountLedger`].

use crate::accounting::{
    apply_planned_mark_to_market, plan_fill_update, plan_mark_to_market, MarkToMarketOverrides,
};
use crate::action::{LedgerTransition, LedgerTransitionKind};
use crate::ledger::AccountLedger;
use crate::types::LedgerError;
use hft_core::{OrderId, Price, Quantity, Symbol, Timestamp};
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

        self.journal
            .processed_fill_ids
            .entry(order_id.clone())
            .or_default()
            .insert(fill_id.clone());
        self.journal
            .record_accounting_event(order_id.clone(), format!("fill:{fill_id}"));

        let order_mut = self.orders.get_mut(&client_id).expect("checked");
        order_mut.filled_qty = Quantity(planned.new_filled_qty);
        order_mut.remaining_qty = Quantity(planned.new_remaining_qty);
        order_mut.avg_fill_price = Some(planned.new_avg_fill_price);
        order_mut.state = planned.next_state;
        order_mut.state_changed_at_us = timestamp_us;
        if planned.clear_readback {
            order_mut.reservation.awaiting_final_readback = false;
        }
        if let (Some(contract), Some(next_notional)) = (
            order_mut.reservation.notional_contract.as_mut(),
            planned.new_notional_filled,
        ) {
            contract.filled_notional = next_notional;
        }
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
        self.rebuild_cached_view();
        self.dirty = true;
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

        self.journal
            .processed_fee_ids
            .entry(order_id.clone())
            .or_default()
            .insert(fee_id.clone());
        self.journal
            .record_accounting_event(order_id.clone(), format!("fee:{fee_id}"));
        self.account.cash_balance = new_cash;
        self.account.realized_pnl = new_realized;
        self.account.total_fees = new_total_fees;
        apply_planned_mark_to_market(&mut self.account, &mut self.positions, planned_mtm);

        self.ledger_sequence = next_seq;
        self.rebuild_cached_view();
        self.dirty = true;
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
        let planned_mtm = plan_mark_to_market(
            &self.account,
            &self.positions,
            &self.market_prices,
            MarkToMarketOverrides {
                prices: Some(&prices),
                ..MarkToMarketOverrides::default()
            },
        )?;
        let updated_symbols = prices.len();
        for (symbol, price) in prices {
            self.market_prices.insert(symbol.clone(), price);
            if let Some(pos) = self.positions.get_mut(&symbol) {
                pos.updated_at_us = timestamp_us;
            }
        }
        apply_planned_mark_to_market(&mut self.account, &mut self.positions, planned_mtm);

        self.ledger_sequence = next_seq;
        self.rebuild_cached_view();
        self.dirty = true;
        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::PricesMarked { updated_symbols },
        })
    }
}
