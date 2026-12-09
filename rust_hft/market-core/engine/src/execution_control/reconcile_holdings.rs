use super::{
    AssetInventoryAmountMismatch, AssetInventoryReconciliationReport, PositionQuantityMismatch,
    PositionReconciliationReport,
};
use crate::execution_worker::{CancelTarget, WorkerReconcileSnapshot};
use crate::Engine;
use hft_core::{ProductType, Quantity, Symbol, VenueId};
use ports::{AssetInventoryCapability, AssetInventoryRecord, OrderRecord, OrderStatus};
use rust_decimal::Decimal;
use std::collections::BTreeMap;

pub(super) fn reconcile_asset_inventory(
    snapshot: &WorkerReconcileSnapshot,
    account_view: &ports::AccountView,
) -> Option<AssetInventoryReconciliationReport> {
    let mut authoritative_clients = Vec::new();
    let mut client_errors = std::collections::BTreeSet::new();
    for client in &snapshot.clients {
        match WorkerReconcileSnapshot::resolved_asset_inventory_capability(client) {
            AssetInventoryCapability::AuthoritativeAssetInventory {
                product_type: ProductType::Spot,
            } => authoritative_clients.push(client),
            AssetInventoryCapability::AuthoritativeAssetInventory { .. } => {
                client_errors.insert(format!(
                    "client={} declared asset inventory outside the Spot product scope",
                    client.client_index
                ));
            }
            AssetInventoryCapability::PositionSnapshotRequired => {}
            AssetInventoryCapability::Unsupported => {
                client_errors.insert(format!(
                    "client={} has unsupported or unknown account-holdings capability",
                    client.client_index
                ));
            }
        }
    }

    if authoritative_clients.is_empty() && client_errors.is_empty() {
        return None;
    }
    if authoritative_clients.len() > 1 {
        client_errors.insert(
            "local asset inventory cannot be scoped across multiple authoritative venue/account clients"
                .to_string(),
        );
    }
    if account_view.account_id.is_none() {
        client_errors.insert("local asset inventory has no immutable account identity".to_string());
    }

    let mut exchange = BTreeMap::<String, AssetInventoryRecord>::new();
    for client in authoritative_clients {
        let venue = client
            .venue
            .map_or_else(|| "UNKNOWN".to_string(), |venue| venue.to_string());
        let account = client
            .account_id
            .as_ref()
            .map_or("UNKNOWN", |account| account.0.as_str());
        if client.venue.is_none() || client.account_id.is_none() {
            client_errors.insert(format!(
                "client={} asset inventory is missing immutable venue/product/account mapping (venue={} account={})",
                client.client_index, venue, account
            ));
        }
        if client.account_id.as_ref() != account_view.account_id.as_ref() {
            client_errors.insert(format!(
                "client={} asset inventory account identity does not match the local account",
                client.client_index
            ));
        }
        let Some(result) = client.asset_inventory.as_ref() else {
            client_errors.insert(format!(
                "client={} did not return an authoritative asset inventory",
                client.client_index
            ));
            continue;
        };
        let records = match result {
            Ok(records) => records,
            Err(error) => {
                client_errors.insert(format!(
                    "client={} asset inventory snapshot failed: {error}",
                    client.client_index
                ));
                continue;
            }
        };
        for record in records {
            if let Err(error) = record.validate() {
                client_errors.insert(format!(
                    "client={} malformed asset inventory {}: {error}",
                    client.client_index, record.asset
                ));
                continue;
            }
            if exchange
                .insert(record.asset.clone(), record.clone())
                .is_some()
            {
                client_errors.insert(format!(
                    "duplicate authoritative asset inventory identity asset={} client={}",
                    record.asset, client.client_index
                ));
            }
        }
    }

    for (key, record) in &account_view.asset_inventory {
        if key != &record.asset {
            client_errors.insert(format!(
                "local asset inventory key={} does not match asset identity {}",
                key, record.asset
            ));
        }
        if let Err(error) = record.validate() {
            client_errors.insert(format!(
                "local asset inventory {} is malformed: {error}",
                key
            ));
        }
    }

    let local = account_view
        .asset_inventory
        .iter()
        .map(|(asset, record)| (asset.clone(), record))
        .collect::<BTreeMap<_, _>>();
    let mut local_only = Vec::new();
    let mut exchange_only = Vec::new();
    let mut amount_mismatch = Vec::new();
    let mut assets = std::collections::BTreeSet::new();
    assets.extend(local.keys().cloned());
    assets.extend(exchange.keys().cloned());
    for asset in assets {
        match (local.get(&asset), exchange.get(&asset)) {
            (Some(_), None) => local_only.push(asset),
            (None, Some(_)) => exchange_only.push(asset),
            (Some(local), Some(exchange))
                if local.available != exchange.available
                    || local.locked != exchange.locked
                    || local.total != exchange.total
                    || local.usd_value != exchange.usd_value =>
            {
                amount_mismatch.push(AssetInventoryAmountMismatch {
                    asset,
                    local_available: local.available,
                    exchange_available: exchange.available,
                    local_locked: local.locked,
                    exchange_locked: exchange.locked,
                    local_total: local.total,
                    exchange_total: exchange.total,
                    local_usd_value: local.usd_value,
                    exchange_usd_value: exchange.usd_value,
                });
            }
            _ => {}
        }
    }

    local_only.sort();
    exchange_only.sort();
    let client_errors = client_errors.into_iter().collect::<Vec<_>>();
    let complete = client_errors.is_empty();
    let healthy =
        complete && local_only.is_empty() && exchange_only.is_empty() && amount_mismatch.is_empty();
    Some(AssetInventoryReconciliationReport {
        local_only,
        exchange_only,
        amount_mismatch,
        client_errors,
        complete,
        healthy,
    })
}

pub(super) fn reconcile_positions(
    snapshot: &WorkerReconcileSnapshot,
    local_positions: &std::collections::HashMap<Symbol, ports::Position>,
) -> Option<PositionReconciliationReport> {
    #[derive(Default)]
    struct VenuePositions {
        quantities: BTreeMap<String, Decimal>,
        blockers: Vec<String>,
    }

    let mut by_venue = BTreeMap::<Option<VenueId>, VenuePositions>::new();
    let mut client_errors = std::collections::BTreeSet::new();
    for client in &snapshot.clients {
        let venue = client
            .venue
            .map_or_else(|| "UNKNOWN".to_string(), |venue| venue.to_string());
        let account = client
            .account_id
            .as_ref()
            .map_or("default", |account| account.0.as_str());
        let scope = format!(
            "client={} venue={} account={}",
            client.client_index, venue, account
        );
        let capability = WorkerReconcileSnapshot::resolved_asset_inventory_capability(client);
        if matches!(
            capability,
            AssetInventoryCapability::AuthoritativeAssetInventory {
                product_type: ProductType::Spot,
            }
        ) {
            continue;
        }
        let venue_positions = by_venue.entry(client.venue).or_default();
        match &client.positions {
            None => {
                let error = format!("{scope} does not support authoritative position snapshots");
                venue_positions.blockers.push(error.clone());
                client_errors.insert(error);
            }
            Some(Err(error)) => {
                let error = format!("{scope} position snapshot failed: {error}");
                venue_positions.blockers.push(error.clone());
                client_errors.insert(error);
            }
            Some(Ok(positions)) => {
                for position in positions {
                    *venue_positions
                        .quantities
                        .entry(position.symbol.as_str().to_string())
                        .or_default() += position.quantity.0;
                }
            }
        }
    }

    let local = local_positions
        .iter()
        .map(|(symbol, position)| (symbol.as_str().to_string(), position.quantity.0))
        .collect::<BTreeMap<_, _>>();
    let mut symbols = local
        .keys()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    for venue in by_venue.values() {
        symbols.extend(venue.quantities.keys().cloned());
    }

    let tolerance = Decimal::new(1, 6);
    let mut local_only = Vec::new();
    let mut exchange_only = Vec::new();
    let mut quantity_mismatch = Vec::new();

    for symbol in symbols {
        let local_quantity = local.get(&symbol).copied().unwrap_or(Decimal::ZERO);
        let polymarket_scoped = is_polymarket_token_symbol(&symbol)
            && by_venue.contains_key(&Some(VenueId::POLYMARKET));
        let mut exchange_quantity = Decimal::ZERO;
        let mut scoped = false;
        let mut blocked = false;
        for (venue, positions) in &by_venue {
            // Outcome token IDs are globally stable Monday symbols, so unrelated venues cannot
            // hide a Polymarket discrepancy. Unknown venues remain in scope because they cannot
            // be safely attributed.
            if polymarket_scoped
                && !matches!(venue, Some(value) if *value == VenueId::POLYMARKET)
                && venue.is_some()
            {
                continue;
            }
            scoped = true;
            if positions.blockers.is_empty() {
                exchange_quantity += positions
                    .quantities
                    .get(&symbol)
                    .copied()
                    .unwrap_or(Decimal::ZERO);
            } else {
                blocked = true;
                client_errors.extend(positions.blockers.iter().cloned());
            }
        }
        if !scoped || blocked {
            client_errors.insert(format!(
                "cannot safely attribute position symbol={symbol} to a complete venue/account snapshot"
            ));
            continue;
        }

        let local_nonzero = local_quantity != Decimal::ZERO;
        let exchange_nonzero = exchange_quantity != Decimal::ZERO;
        match (local_nonzero, exchange_nonzero) {
            (true, false) => local_only.push(Symbol::new(&symbol)),
            (false, true) => exchange_only.push(Symbol::new(&symbol)),
            (true, true) if decimal_abs(local_quantity - exchange_quantity) > tolerance => {
                quantity_mismatch.push(PositionQuantityMismatch {
                    symbol: Symbol::new(&symbol),
                    local_quantity: Quantity(local_quantity),
                    exchange_quantity: Quantity(exchange_quantity),
                });
            }
            _ => {}
        }
    }

    let client_errors = client_errors.into_iter().collect::<Vec<_>>();
    let complete = client_errors.is_empty();
    let healthy = complete
        && local_only.is_empty()
        && exchange_only.is_empty()
        && quantity_mismatch.is_empty();
    Some(PositionReconciliationReport {
        local_only,
        exchange_only,
        quantity_mismatch,
        client_errors,
        complete,
        healthy,
    })
}

pub(super) fn is_polymarket_token_symbol(symbol: &str) -> bool {
    !symbol.is_empty()
        && symbol.as_bytes().iter().all(u8::is_ascii_digit)
        && symbol != "0"
        && !symbol.starts_with('0')
}

pub(super) fn decimal_abs(value: Decimal) -> Decimal {
    if value < Decimal::ZERO {
        -value
    } else {
        value
    }
}

pub(super) fn collect_open_targets(
    engine: &Engine,
    symbol: Option<&Symbol>,
    venue: Option<VenueId>,
    strategy_id: Option<&str>,
) -> Vec<CancelTarget> {
    engine
        .export_oms_state()
        .values()
        .filter(|record| is_open(record.status))
        .filter(|record| symbol.is_none_or(|value| &record.symbol == value))
        .filter(|record| venue.is_none_or(|value| record.venue == Some(value)))
        .filter(|record| {
            strategy_id.is_none_or(|value| record.strategy_id.as_deref() == Some(value))
        })
        .map(|record| cancel_target(engine, record))
        .collect()
}

pub(super) fn cancel_target(engine: &Engine, record: &OrderRecord) -> CancelTarget {
    CancelTarget {
        order_id: record.order_id.clone(),
        symbol: record.symbol.clone(),
        venue: record.venue,
        account_id: engine.get_account_for_order(&record.order_id),
    }
}

pub(super) fn is_open(status: OrderStatus) -> bool {
    matches!(
        status,
        OrderStatus::New
            | OrderStatus::Acknowledged
            | OrderStatus::Accepted
            | OrderStatus::PartiallyFilled
    )
}
