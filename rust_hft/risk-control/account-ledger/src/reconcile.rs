//! Exchange snapshot reconciliation logic for `LedgerAction::ReconcileSnapshot`.
//!
//! Validates the entire snapshot before committing any mutation, compares open
//! orders and positions against exchange truth, records reconciliation exceptions,
//! and releases `awaiting_final_readback` orders proven absent from exchange open orders.

use crate::accounting::{apply_planned_mark_to_market, plan_mark_to_market, MarkToMarketOverrides};
use crate::action::{LedgerTransition, LedgerTransitionKind};
use crate::ledger::AccountLedger;
use crate::types::{LedgerError, LedgerOrderState, LedgerPosition};
use hft_core::{OrderId, RoundingMode, Symbol, Timestamp};
use ports::{AccountView, OpenOrder, Position, ReconciliationException};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use tracing::{info, warn};

/// Bundled parameters for `ReconcileSnapshot` validation and commit.
pub(crate) struct ReconcileInput {
    pub exchange_orders: Vec<OpenOrder>,
    pub exchange_positions: Option<Vec<Position>>,
    pub exchange_cash_balance: Option<Decimal>,
    pub exchange_account_readback: Option<AccountView>,
    pub reconciled_at_us: Timestamp,
}

impl AccountLedger {
    pub(crate) fn apply_reconcile_snapshot(
        &mut self,
        input: ReconcileInput,
    ) -> Result<LedgerTransition, LedgerError> {
        // Validate every snapshot precondition before mutating any state.
        let next_seq = self
            .ledger_sequence
            .checked_add(1)
            .ok_or(LedgerError::SequenceOverflow)?;
        validate_exchange_orders(&input.exchange_orders)?;
        if let Some(ref positions) = input.exchange_positions {
            validate_exchange_positions(positions)?;
        }
        if let Some(ref readback) = input.exchange_account_readback {
            self.validate_account_readback_scope(readback)?;
        }

        let exchange_by_order_id: HashMap<&OrderId, &OpenOrder> = input
            .exchange_orders
            .iter()
            .map(|ord| (&ord.order_id, ord))
            .collect();
        let exchange_by_client_id: HashMap<&str, &OpenOrder> = input
            .exchange_orders
            .iter()
            .filter_map(|ord| ord.client_order_id.as_deref().map(|cid| (cid, ord)))
            .collect();

        let mut mismatch_count: u64 = 0;
        let mut new_exceptions: Vec<ReconciliationException> = Vec::new();
        let mut matched_exchange_ids: HashSet<&OrderId> = HashSet::new();
        let mut release_clients: Vec<String> = Vec::new();

        // 1. Inspect every local order for open mismatches and readback releases.
        for (client_id, order) in &self.orders {
            let matched = order
                .order_id
                .as_ref()
                .and_then(|oid| exchange_by_order_id.get(oid).copied())
                .or_else(|| exchange_by_client_id.get(client_id.as_str()).copied());
            if let Some(ex_order) = matched {
                matched_exchange_ids.insert(&ex_order.order_id);
            }

            if order.state.is_open() {
                if order.state == LedgerOrderState::PendingNew
                    && order.order_id.is_none()
                    && matched.is_none()
                {
                    mismatch_count = mismatch_count.saturating_add(1);
                    new_exceptions.push(ReconciliationException {
                        order_id: None,
                        reason: format!(
                            "reconcile: queued PendingNew intent '{client_id}' lacks exchange binding"
                        ),
                        event: None,
                    });
                    continue;
                }

                match matched {
                    Some(ex_order) => {
                        if ex_order.symbol != order.symbol
                            || ex_order.side != order.side
                            || ex_order.order_type != order.order_type
                            || ex_order.price != order.limit_price
                            || ex_order.filled_quantity != order.filled_qty
                            || ex_order.original_quantity != order.original_qty
                        {
                            mismatch_count = mismatch_count.saturating_add(1);
                            new_exceptions.push(ReconciliationException {
                                order_id: Some(ex_order.order_id.clone()),
                                reason: format!(
                                    "reconcile: order parameter mismatch (local symbol={}, side={:?}, type={:?}, price={:?}, filled={}, orig={}; exchange symbol={}, side={:?}, type={:?}, price={:?}, filled={}, orig={})",
                                    order.symbol,
                                    order.side,
                                    order.order_type,
                                    order.limit_price,
                                    order.filled_qty.0,
                                    order.original_qty.0,
                                    ex_order.symbol,
                                    ex_order.side,
                                    ex_order.order_type,
                                    ex_order.price,
                                    ex_order.filled_quantity.0,
                                    ex_order.original_quantity.0,
                                ),
                                event: None,
                            });
                        }
                    }
                    None => {
                        mismatch_count = mismatch_count.saturating_add(1);
                        new_exceptions.push(ReconciliationException {
                            order_id: order.order_id.clone(),
                            reason: format!(
                                "reconcile: local open order '{client_id}' absent from exchange open orders"
                            ),
                            event: None,
                        });
                    }
                }
            } else if order.reservation.awaiting_final_readback {
                if matched.is_some() {
                    mismatch_count = mismatch_count.saturating_add(1);
                    new_exceptions.push(ReconciliationException {
                        order_id: order.order_id.clone(),
                        reason: format!(
                            "reconcile: terminal order '{client_id}' awaiting final readback is still open on exchange"
                        ),
                        event: None,
                    });
                } else {
                    release_clients.push(client_id.clone());
                }
            } else if matched.is_some() {
                mismatch_count = mismatch_count.saturating_add(1);
                new_exceptions.push(ReconciliationException {
                    order_id: order.order_id.clone(),
                    reason: format!(
                        "reconcile: terminal order '{client_id}' is still open on exchange"
                    ),
                    event: None,
                });
            }
        }

        // 2. Detect exchange-only open orders unknown to local ledger.
        for ex_order in &input.exchange_orders {
            if matched_exchange_ids.contains(&ex_order.order_id) {
                continue;
            }
            let local_open = self
                .order_id_to_client
                .get(&ex_order.order_id)
                .and_then(|cid| self.orders.get(cid))
                .is_some_and(|ord| ord.state.is_open())
                || ex_order
                    .client_order_id
                    .as_deref()
                    .and_then(|cid| self.orders.get(cid))
                    .is_some_and(|ord| ord.state.is_open());
            if !local_open {
                mismatch_count = mismatch_count.saturating_add(1);
                new_exceptions.push(ReconciliationException {
                    order_id: Some(ex_order.order_id.clone()),
                    reason: format!(
                        "reconcile: exchange open order '{}' missing from local open orders",
                        ex_order.order_id.0
                    ),
                    event: None,
                });
            }
        }

        // 3. Compare exchange positions when supplied.
        if let Some(ref ex_positions) = input.exchange_positions {
            let mut ex_qty_by_symbol: HashMap<Symbol, Decimal> = HashMap::new();
            for pos in ex_positions {
                if pos.quantity.0 != Decimal::ZERO {
                    ex_qty_by_symbol.insert(pos.symbol.clone(), pos.quantity.0);
                }
            }
            for (symbol, local_pos) in &self.positions {
                let ex_qty = ex_qty_by_symbol
                    .get(symbol)
                    .copied()
                    .unwrap_or(Decimal::ZERO);
                if local_pos.quantity != ex_qty {
                    mismatch_count = mismatch_count.saturating_add(1);
                    new_exceptions.push(ReconciliationException {
                        order_id: None,
                        reason: format!(
                            "reconcile: position mismatch for {symbol} (local={}, exchange={ex_qty})",
                            local_pos.quantity
                        ),
                        event: None,
                    });
                }
            }
            for (symbol, ex_qty) in &ex_qty_by_symbol {
                if !self.positions.contains_key(symbol) {
                    mismatch_count = mismatch_count.saturating_add(1);
                    new_exceptions.push(ReconciliationException {
                        order_id: None,
                        reason: format!(
                            "reconcile: exchange-only position for {symbol} (exchange={ex_qty})"
                        ),
                        event: None,
                    });
                }
            }
        }

        // Precompute checked mark-to-market and drawdown BEFORE committing any mutation.
        let planned_readback = if let Some(readback) = input.exchange_account_readback {
            let synced_positions = self.build_readback_positions(&readback, input.reconciled_at_us);
            let hwm = self.account.high_water_mark.max(readback.high_water_mark);
            let max_dd = self.account.max_drawdown_pct.max(readback.max_drawdown_pct);
            let planned_mtm = plan_mark_to_market(
                &self.account,
                &synced_positions,
                &self.market_prices,
                MarkToMarketOverrides {
                    cash_balance: Some(readback.cash_balance),
                    high_water_mark: Some(hwm),
                    max_drawdown_pct: Some(max_dd),
                    ..MarkToMarketOverrides::default()
                },
            )?;
            Some(PlannedReconcileBalance::Readback {
                readback: Box::new(readback),
                synced_positions,
                planned_mtm,
            })
        } else if let Some(cash) = input.exchange_cash_balance {
            let planned_mtm = plan_mark_to_market(
                &self.account,
                &self.positions,
                &self.market_prices,
                MarkToMarketOverrides {
                    cash_balance: Some(cash),
                    ..MarkToMarketOverrides::default()
                },
            )?;
            Some(PlannedReconcileBalance::CashOnly { cash, planned_mtm })
        } else {
            None
        };

        // Commit all validated reconciliation updates atomically.
        let released_readback_count = release_clients.len();
        for client_id in &release_clients {
            if let Some(order) = self.orders.get_mut(client_id) {
                order.reservation.awaiting_final_readback = false;
            }
        }

        match planned_readback {
            Some(PlannedReconcileBalance::Readback {
                readback,
                synced_positions,
                planned_mtm,
            }) => {
                if self.account.account_id.is_none() {
                    self.account.account_id = readback.account_id;
                }
                self.account.cash_balance = readback.cash_balance;
                self.account.asset_inventory = readback.asset_inventory;
                self.account.tokenized_securities_attestations =
                    readback.tokenized_securities_attestations;
                if readback.session_start_us != 0 {
                    self.account.session_start_us = readback.session_start_us;
                }
                self.account.realized_pnl = readback.realized_pnl;
                self.positions = synced_positions;
                apply_planned_mark_to_market(&mut self.account, &mut self.positions, planned_mtm);
            }
            Some(PlannedReconcileBalance::CashOnly { cash, planned_mtm }) => {
                self.account.cash_balance = cash;
                apply_planned_mark_to_market(&mut self.account, &mut self.positions, planned_mtm);
            }
            None => {}
        }

        let exchange_reconciled = mismatch_count == 0;
        self.reconciliation.exchange_reconciled = exchange_reconciled;
        self.reconciliation.mismatch_count = mismatch_count;
        self.reconciliation.last_reconciled_at_us = input.reconciled_at_us;
        self.reconciliation.exceptions.extend(new_exceptions);
        if exchange_reconciled {
            self.reconciliation.recovery_required = false;
            info!(
                released_readback_count,
                reconciled_at_us = input.reconciled_at_us,
                "account ledger reconciled cleanly against exchange snapshot"
            );
        } else {
            warn!(
                mismatch_count,
                released_readback_count,
                reconciled_at_us = input.reconciled_at_us,
                "account ledger reconciliation recorded discrepancies"
            );
        }

        self.ledger_sequence = next_seq;
        self.rebuild_cached_view();
        self.dirty = true;

        Ok(LedgerTransition::Committed {
            sequence: self.ledger_sequence,
            kind: LedgerTransitionKind::Reconciled {
                exchange_reconciled,
                mismatch_count,
                released_readback_count,
            },
        })
    }

    fn validate_account_readback_scope(&self, readback: &AccountView) -> Result<(), LedgerError> {
        if let Some(ref existing) = self.account.account_id {
            if readback.account_id.as_ref() != Some(existing) {
                return Err(LedgerError::InvalidReconciliationSnapshot(
                    "account readback identity disagrees with ledger account_id".to_string(),
                ));
            }
        }
        if !readback.max_drawdown_pct.is_finite() || readback.max_drawdown_pct < 0.0 {
            return Err(LedgerError::InvalidReconciliationSnapshot(
                "account readback max_drawdown_pct must be finite and non-negative".to_string(),
            ));
        }
        if !readback.drawdown_pct.is_finite() || readback.drawdown_pct < 0.0 {
            return Err(LedgerError::InvalidReconciliationSnapshot(
                "account readback drawdown_pct must be finite and non-negative".to_string(),
            ));
        }
        for (key, attestation) in &readback.tokenized_securities_attestations {
            let Some(ref account_id) = readback.account_id else {
                return Err(LedgerError::InvalidReconciliationSnapshot(
                    "tokenized securities attestation lacks account_id".to_string(),
                ));
            };
            if &attestation.account_id != account_id
                || key.venue != attestation.venue
                || key.product_type != attestation.product_type
                || key.symbol != attestation.symbol
            {
                return Err(LedgerError::InvalidReconciliationSnapshot(
                    "tokenized securities attestation disagrees with its map key".to_string(),
                ));
            }
        }
        for (asset, inventory) in &readback.asset_inventory {
            if asset != &inventory.asset {
                return Err(LedgerError::InvalidReconciliationSnapshot(
                    "asset inventory key disagrees with record asset".to_string(),
                ));
            }
            inventory.validate().map_err(|err| {
                LedgerError::InvalidReconciliationSnapshot(format!(
                    "invalid asset inventory readback: {err}"
                ))
            })?;
        }
        for (symbol, pos) in &readback.positions {
            if symbol != &pos.symbol {
                return Err(LedgerError::InvalidReconciliationSnapshot(
                    "account readback position key disagrees with position symbol".to_string(),
                ));
            }
            if pos.avg_price.0 < Decimal::ZERO {
                return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                    "account readback position for {symbol} has negative avg_price"
                )));
            }
        }
        Ok(())
    }

    fn build_readback_positions(
        &self,
        readback: &AccountView,
        reconciled_at_us: Timestamp,
    ) -> HashMap<Symbol, LedgerPosition> {
        let mut synced_positions = HashMap::new();
        for (symbol, pos) in &readback.positions {
            if pos.quantity.0 == Decimal::ZERO {
                continue;
            }
            let venue_symbol = self
                .instruments
                .get(symbol)
                .map(|inst| inst.venue_symbol.clone())
                .unwrap_or_else(|| symbol.as_str().to_string());
            let lot_qty = self
                .instruments
                .get(symbol)
                .and_then(|inst| inst.precision.as_ref())
                .and_then(|prec| prec.quantize_qty(pos.quantity.0, RoundingMode::Exact).ok());
            synced_positions.insert(
                symbol.clone(),
                LedgerPosition {
                    symbol: symbol.clone(),
                    venue_symbol,
                    quantity: pos.quantity.0,
                    lot_qty,
                    vwap_price: pos.avg_price.0,
                    realized_pnl: pos.realized_pnl,
                    unrealized_pnl: pos.unrealized_pnl,
                    updated_at_us: reconciled_at_us,
                },
            );
        }
        synced_positions
    }
}

enum PlannedReconcileBalance {
    Readback {
        readback: Box<AccountView>,
        synced_positions: HashMap<Symbol, LedgerPosition>,
        planned_mtm: crate::accounting::PlannedMarkToMarket,
    },
    CashOnly {
        cash: Decimal,
        planned_mtm: crate::accounting::PlannedMarkToMarket,
    },
}

fn validate_exchange_orders(orders: &[OpenOrder]) -> Result<(), LedgerError> {
    let mut seen_ids = HashSet::with_capacity(orders.len());
    for order in orders {
        if order.order_id.0.trim().is_empty() {
            return Err(LedgerError::InvalidReconciliationSnapshot(
                "exchange open order has empty order_id".to_string(),
            ));
        }
        if !seen_ids.insert(&order.order_id) {
            return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                "duplicate exchange open order '{}'",
                order.order_id.0
            )));
        }
        if order.original_quantity.0 <= Decimal::ZERO
            || order.filled_quantity.0 < Decimal::ZERO
            || order.remaining_quantity.0 < Decimal::ZERO
        {
            return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                "exchange open order '{}' has invalid quantities",
                order.order_id.0
            )));
        }
    }
    Ok(())
}

fn validate_exchange_positions(positions: &[Position]) -> Result<(), LedgerError> {
    let mut seen_symbols = HashSet::with_capacity(positions.len());
    for pos in positions {
        if pos.symbol.as_str().trim().is_empty() {
            return Err(LedgerError::InvalidReconciliationSnapshot(
                "exchange position has empty symbol".to_string(),
            ));
        }
        if !seen_symbols.insert(&pos.symbol) {
            return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                "duplicate exchange position for symbol '{}'",
                pos.symbol
            )));
        }
        if pos.avg_price.0 < Decimal::ZERO {
            return Err(LedgerError::InvalidReconciliationSnapshot(format!(
                "exchange position for '{}' has negative avg_price",
                pos.symbol
            )));
        }
    }
    Ok(())
}
