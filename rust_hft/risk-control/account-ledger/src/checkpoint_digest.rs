//! Deterministic zero-dependency SHA-256 digest computation for [`crate::LedgerCheckpoint`].

use crate::checkpoint::LedgerCheckpoint;
use crate::types::{LedgerAccount, LedgerInstrument, LedgerOrder, LedgerPosition};
use hft_core::{InstrumentPrecision, LotQty, OrderType, Price, Side, TimeInForce};
use ports::{
    AssetInventoryRecord, NotionalFillContract, ReconciliationException,
    TokenizedSecuritiesRuntimeAttestation,
};
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Computes a deterministic lowercase 64-hex SHA-256 digest over all canonical fields
/// of `checkpoint` (excluding `canonical_state_digest`).
pub(crate) fn compute_checkpoint_digest(checkpoint: &LedgerCheckpoint) -> String {
    let mut hasher = Sha256::new();
    hasher.update(checkpoint.schema.to_le_bytes());
    hasher.update(checkpoint.ledger_sequence.to_le_bytes());

    let instruments: BTreeMap<&str, &LedgerInstrument> = checkpoint
        .instruments
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    update_len(&mut hasher, instruments.len());
    for (k, inst) in instruments {
        update_str(&mut hasher, k);
        update_str(&mut hasher, inst.symbol.as_str());
        update_str(&mut hasher, &inst.venue_symbol);
        hasher.update(inst.venue.0.to_le_bytes());
        hasher.update([inst.asset_class as u8, inst.product_type as u8]);
        update_opt_precision(&mut hasher, inst.precision.as_ref());
    }

    hash_account(&mut hasher, &checkpoint.account);

    let positions: BTreeMap<&str, &LedgerPosition> = checkpoint
        .positions
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    update_len(&mut hasher, positions.len());
    for (k, pos) in positions {
        update_str(&mut hasher, k);
        update_str(&mut hasher, pos.symbol.as_str());
        update_str(&mut hasher, &pos.venue_symbol);
        update_decimal(&mut hasher, pos.quantity);
        update_opt_i64(&mut hasher, pos.lot_qty.map(LotQty::lots));
        update_decimal(&mut hasher, pos.vwap_price);
        update_decimal(&mut hasher, pos.realized_pnl);
        update_decimal(&mut hasher, pos.unrealized_pnl);
        hasher.update(pos.updated_at_us.to_le_bytes());
    }

    let orders: BTreeMap<&str, &LedgerOrder> = checkpoint
        .orders
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    update_len(&mut hasher, orders.len());
    for (k, order) in orders {
        update_str(&mut hasher, k);
        hash_order(&mut hasher, order);
    }

    let prices: BTreeMap<&str, Price> = checkpoint
        .market_prices
        .iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    update_len(&mut hasher, prices.len());
    for (k, price) in prices {
        update_str(&mut hasher, k);
        update_decimal(&mut hasher, price.0);
    }

    let fills: BTreeMap<&str, Vec<&str>> = checkpoint
        .journal
        .processed_fill_ids
        .iter()
        .map(|(oid, ids)| {
            let mut sorted: Vec<&str> = ids.iter().map(String::as_str).collect();
            sorted.sort_unstable();
            (oid.0.as_str(), sorted)
        })
        .collect();
    update_len(&mut hasher, fills.len());
    for (oid, ids) in fills {
        update_str(&mut hasher, oid);
        update_len(&mut hasher, ids.len());
        for id in ids {
            update_str(&mut hasher, id);
        }
    }

    let fees: BTreeMap<&str, Vec<&str>> = checkpoint
        .journal
        .processed_fee_ids
        .iter()
        .map(|(oid, ids)| {
            let mut sorted: Vec<&str> = ids.iter().map(String::as_str).collect();
            sorted.sort_unstable();
            (oid.0.as_str(), sorted)
        })
        .collect();
    update_len(&mut hasher, fees.len());
    for (oid, ids) in fees {
        update_str(&mut hasher, oid);
        update_len(&mut hasher, ids.len());
        for id in ids {
            update_str(&mut hasher, id);
        }
    }

    update_len(
        &mut hasher,
        checkpoint.journal.recent_accounting_event_ids.len(),
    );
    for (oid, key) in &checkpoint.journal.recent_accounting_event_ids {
        update_str(&mut hasher, &oid.0);
        update_str(&mut hasher, key);
    }

    update_len(&mut hasher, checkpoint.journal.terminal_order_queue.len());
    for cid in &checkpoint.journal.terminal_order_queue {
        update_str(&mut hasher, cid);
    }

    update_len(&mut hasher, checkpoint.reconciliation_exceptions.len());
    for exc in &checkpoint.reconciliation_exceptions {
        hash_exception(&mut hasher, exc);
    }

    hex::encode(hasher.finalize())
}

fn hash_account(hasher: &mut Sha256, account: &LedgerAccount) {
    update_opt_str(hasher, account.account_id.as_ref().map(|id| id.0.as_str()));
    update_opt_u16(hasher, account.venue.map(|v| v.0));
    update_decimal(hasher, account.cash_balance);
    update_decimal(hasher, account.total_fees);
    update_decimal(hasher, account.realized_pnl);
    update_decimal(hasher, account.unrealized_pnl);
    update_decimal(hasher, account.high_water_mark);
    update_f64(hasher, account.drawdown_pct);
    update_f64(hasher, account.max_drawdown_pct);
    hasher.update(account.session_start_us.to_le_bytes());

    let inventory: BTreeMap<&str, &AssetInventoryRecord> = account
        .asset_inventory
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    update_len(hasher, inventory.len());
    for (k, rec) in inventory {
        update_str(hasher, k);
        update_str(hasher, &rec.asset);
        update_decimal(hasher, rec.available);
        update_decimal(hasher, rec.locked);
        update_decimal(hasher, rec.total);
        update_opt_decimal(hasher, rec.usd_value);
    }

    let attestations: BTreeMap<(u16, u8, &str), &TokenizedSecuritiesRuntimeAttestation> = account
        .tokenized_securities_attestations
        .iter()
        .map(|(k, v)| ((k.venue.0, k.product_type as u8, k.symbol.as_str()), v))
        .collect();
    update_len(hasher, attestations.len());
    for ((venue, pt, sym), att) in attestations {
        hasher.update(venue.to_le_bytes());
        hasher.update([pt]);
        update_str(hasher, sym);
        update_str(hasher, &att.account_id.0);
        hasher.update(att.venue.0.to_le_bytes());
        hasher.update([att.product_type as u8]);
        update_str(hasher, att.symbol.as_str());
        update_str(hasher, &att.source_id);
        hasher.update(att.observed_at.to_le_bytes());
        update_opt_str(hasher, att.jurisdiction.as_deref());
        hasher.update([
            u8::from(att.account_eligible),
            u8::from(att.corporate_action_active),
            u8::from(att.account_capability.can_trade_tokenized_securities),
        ]);
        update_opt_str(hasher, att.account_capability.jurisdiction.as_deref());
        update_opt_str(hasher, att.account_capability.kyc_level.as_deref());
        update_decimal(hasher, att.account_symbol_notional);
        update_decimal(hasher, att.account_asset_class_notional);
        update_decimal(hasher, att.top_depth_usd);
        update_decimal(hasher, att.spread_bps);
    }
}

fn hash_order(hasher: &mut Sha256, order: &LedgerOrder) {
    update_str(hasher, &order.client_order_id);
    update_opt_str(hasher, order.order_id.as_ref().map(|id| id.0.as_str()));
    update_opt_str(hasher, order.venue_order_id.as_deref());
    update_len(hasher, order.venue_order_history.len());
    for prev in &order.venue_order_history {
        update_str(hasher, prev);
    }
    update_str(hasher, &order.strategy_id);
    update_opt_str(hasher, order.account_id.as_ref().map(|id| id.0.as_str()));
    update_opt_u16(hasher, order.venue.map(|v| v.0));
    update_str(hasher, order.symbol.as_str());
    hasher.update([
        order.asset_class as u8,
        order.product_type as u8,
        side_tag(order.side),
        order_type_tag(order.order_type),
        tif_tag(order.tif),
        u8::from(order.reduce_only),
        order.state as u8,
        u8::from(order.reservation.is_passive_post_only),
        u8::from(order.reservation.awaiting_final_readback),
        u8::from(order.has_approved_reservation),
        u8::from(order.external_client_id_absent),
        u8::from(order.pending_fill_timeout_flagged),
    ]);
    update_opt_u64(hasher, order.pending_fill_since_us);
    update_opt_decimal(hasher, order.limit_price.map(|p| p.0));
    update_decimal(hasher, order.original_qty.0);
    update_decimal(hasher, order.filled_qty.0);
    update_decimal(hasher, order.remaining_qty.0);
    update_opt_decimal(hasher, order.avg_fill_price.map(|p| p.0));
    hasher.update(order.revision.to_le_bytes());
    hasher.update(order.state_changed_at_us.to_le_bytes());
    update_opt_str(hasher, order.rejection_reason.as_deref());
    update_decimal(hasher, order.reservation.unit_price.0);
    update_decimal(hasher, order.reservation.execution_price_bound.0);
    update_decimal(hasher, order.reservation.observed_unit_price.0);
    match &order.reservation.notional_contract {
        Some(contract) => {
            hasher.update([1u8]);
            hash_notional_contract(hasher, contract);
        }
        None => hasher.update([0u8]),
    }
}

fn hash_notional_contract(hasher: &mut Sha256, contract: &NotionalFillContract) {
    update_decimal(hasher, contract.requested_notional);
    update_decimal(hasher, contract.limit_price.0);
    update_decimal(hasher, contract.filled_notional);
    hasher.update([u8::from(contract.reduce_only)]);
    update_decimal(hasher, contract.approved_quantity.0);
    update_decimal(hasher, contract.approved_limit_price.0);
    update_decimal(hasher, contract.approved_filled_quantity.0);
    update_decimal(hasher, contract.approved_filled_notional);
}

fn hash_exception(hasher: &mut Sha256, exc: &ReconciliationException) {
    update_opt_str(hasher, exc.order_id.as_ref().map(|id| id.0.as_str()));
    update_str(hasher, &exc.reason);
    match &exc.event {
        Some(ev) => {
            hasher.update([1u8]);
            update_str(hasher, &format!("{ev:?}"));
        }
        None => hasher.update([0u8]),
    }
}

fn update_opt_precision(hasher: &mut Sha256, prec: Option<&InstrumentPrecision>) {
    match prec {
        Some(p) => {
            hasher.update([1u8]);
            update_decimal(hasher, p.tick_size.exact());
            update_decimal(hasher, p.lot_size.exact());
        }
        None => hasher.update([0u8]),
    }
}

fn update_len(hasher: &mut Sha256, len: usize) {
    hasher.update((len as u64).to_le_bytes());
}

fn update_str(hasher: &mut Sha256, value: &str) {
    update_len(hasher, value.len());
    hasher.update(value.as_bytes());
}

fn update_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(s) => {
            hasher.update([1u8]);
            update_str(hasher, s);
        }
        None => hasher.update([0u8]),
    }
}

fn update_opt_u16(hasher: &mut Sha256, value: Option<u16>) {
    match value {
        Some(v) => {
            hasher.update([1u8]);
            hasher.update(v.to_le_bytes());
        }
        None => hasher.update([0u8]),
    }
}

fn update_opt_u64(hasher: &mut Sha256, value: Option<u64>) {
    match value {
        Some(v) => {
            hasher.update([1u8]);
            hasher.update(v.to_le_bytes());
        }
        None => hasher.update([0u8]),
    }
}

fn update_opt_i64(hasher: &mut Sha256, value: Option<i64>) {
    match value {
        Some(v) => {
            hasher.update([1u8]);
            hasher.update(v.to_le_bytes());
        }
        None => hasher.update([0u8]),
    }
}

fn update_f64(hasher: &mut Sha256, value: f64) {
    let normalized = if value == 0.0 { 0.0 } else { value };
    hasher.update(normalized.to_le_bytes());
}

fn update_decimal(hasher: &mut Sha256, value: Decimal) {
    let normalized = if value.is_zero() {
        Decimal::ZERO
    } else {
        value.normalize()
    };
    hasher.update(normalized.serialize());
}

fn update_opt_decimal(hasher: &mut Sha256, value: Option<Decimal>) {
    match value {
        Some(d) => {
            hasher.update([1u8]);
            update_decimal(hasher, d);
        }
        None => hasher.update([0u8]),
    }
}

const fn side_tag(side: Side) -> u8 {
    match side {
        Side::Buy => 0,
        Side::Sell => 1,
    }
}

const fn order_type_tag(order_type: OrderType) -> u8 {
    match order_type {
        OrderType::Market => 0,
        OrderType::Limit => 1,
    }
}

const fn tif_tag(tif: TimeInForce) -> u8 {
    match tif {
        TimeInForce::GTC => 0,
        TimeInForce::IOC => 1,
        TimeInForce::FOK => 2,
        TimeInForce::PostOnly => 3,
    }
}
