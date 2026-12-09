use super::reconcile_holdings::decimal_abs;
use super::{BalanceReconciliationReport, FillReconciliationReport};
use crate::execution_worker::WorkerReconcileSnapshot;
use hft_core::{OrderId, ProductType, VenueId};
use ports::{AccountReadbackState, AssetInventoryCapability, AssetInventoryRecord};
use rust_decimal::Decimal;

pub(super) fn reconcile_balances(
    snapshot: &WorkerReconcileSnapshot,
    local_equity_usd: Decimal,
    tolerance_usd: Decimal,
) -> BalanceReconciliationReport {
    let mut exchange_equity_usd = Decimal::ZERO;
    let mut missing_valuations = Vec::new();
    let mut client_errors = Vec::new();

    if snapshot.clients.is_empty() {
        client_errors.push("no execution clients returned balance snapshots".to_string());
    }

    for client in &snapshot.clients {
        match &client.balances {
            None => client_errors.push(format!(
                "client={} did not return a balance snapshot",
                client.client_index
            )),
            Some(Err(error)) => client_errors.push(format!(
                "client={} balance snapshot failed: {}",
                client.client_index, error
            )),
            Some(Ok(balances)) => {
                for balance in balances {
                    if let Some(value) = balance.usd_value {
                        exchange_equity_usd += value;
                    } else if balance.total != Decimal::ZERO
                        || balance.available != Decimal::ZERO
                        || balance.frozen != Decimal::ZERO
                    {
                        missing_valuations.push(format!(
                            "client={} asset={}",
                            client.client_index, balance.asset
                        ));
                    }
                }
            }
        }
    }

    let complete = client_errors.is_empty() && missing_valuations.is_empty();
    let difference_usd = complete.then(|| decimal_abs(local_equity_usd - exchange_equity_usd));
    let healthy = difference_usd.is_some_and(|difference| difference <= tolerance_usd);

    BalanceReconciliationReport {
        local_equity_usd,
        exchange_equity_usd: complete.then_some(exchange_equity_usd),
        difference_usd,
        tolerance_usd,
        missing_valuations,
        client_errors,
        complete,
        healthy,
    }
}

pub(super) fn reconcile_recent_fills(
    snapshot: &WorkerReconcileSnapshot,
    processed_fill_ids: &std::collections::HashMap<OrderId, std::collections::HashSet<String>>,
) -> FillReconciliationReport {
    let mut exchange_only_fill_ids = Vec::new();
    let mut client_errors = Vec::new();
    let mut observed = std::collections::HashSet::new();

    if snapshot.clients.is_empty() {
        client_errors.push("no execution clients returned recent-fill snapshots".to_string());
    }
    for client in &snapshot.clients {
        match &client.recent_fills {
            None => client_errors.push(format!(
                "client={} does not support authoritative recent fills",
                client.client_index
            )),
            Some(Err(error)) => client_errors.push(format!(
                "client={} recent-fill snapshot failed: {}",
                client.client_index, error
            )),
            Some(Ok(fills)) => {
                for fill in fills {
                    let identity = (fill.order_id.clone(), fill.fill_id.clone());
                    if fill.fill_id.is_empty() {
                        client_errors.push(format!(
                            "client={} returned a recent fill without fill_id",
                            client.client_index
                        ));
                        continue;
                    }
                    if !observed.insert(identity.clone()) {
                        client_errors.push(format!(
                            "duplicate authoritative fill identity order={} fill={}",
                            fill.order_id.0, fill.fill_id
                        ));
                        continue;
                    }
                    let locally_processed = processed_fill_ids
                        .get(&fill.order_id)
                        .is_some_and(|ids| ids.contains(&fill.fill_id));
                    if !locally_processed {
                        exchange_only_fill_ids
                            .push(format!("{}:{}", fill.order_id.0, fill.fill_id));
                    }
                }
            }
        }
    }
    exchange_only_fill_ids.sort();
    let complete = client_errors.is_empty();
    let healthy = complete && exchange_only_fill_ids.is_empty();
    FillReconciliationReport {
        exchange_only_fill_ids,
        client_errors,
        complete,
        healthy,
    }
}

/// Returns the local account value for exactly one, identity-matched Spot wallet.
///
/// A Spot asset inventory is a complete wallet representation, so adding the legacy
/// cash/derivatives value would double count it. Missing or malformed local inventory falls
/// back to the legacy comparison, while `reconcile_asset_inventory` still denies completeness.
pub(super) fn spot_inventory_account_value(
    snapshot: &WorkerReconcileSnapshot,
    account_view: &ports::AccountView,
) -> Option<Decimal> {
    let [client] = snapshot.clients.as_slice() else {
        return None;
    };
    if !matches!(
        WorkerReconcileSnapshot::resolved_asset_inventory_capability(client),
        AssetInventoryCapability::AuthoritativeAssetInventory {
            product_type: ProductType::Spot,
        }
    ) || account_view.account_id.is_none()
        || client.account_id.as_ref() != account_view.account_id.as_ref()
    {
        return None;
    }

    account_view
        .asset_inventory
        .values()
        .try_fold(Decimal::ZERO, |total, record| {
            record.validate().ok()?;
            Some(total + record.usd_value.unwrap_or(Decimal::ZERO))
        })
}

/// Materialize local Bybit Spot inventory only from the unified runtime admission record. The
/// reconciliation snapshot remains the independent venue readback used to compare that state.
pub(super) fn apply_bybit_spot_admission_backed_inventory(
    snapshot: &WorkerReconcileSnapshot,
    account_view: &mut ports::AccountView,
    now_us: u64,
) -> Result<bool, String> {
    let mut authoritative_clients = snapshot.clients.iter().filter(|client| {
        client.venue == Some(VenueId::BYBIT)
            && matches!(
                WorkerReconcileSnapshot::resolved_asset_inventory_capability(client),
                AssetInventoryCapability::AuthoritativeAssetInventory {
                    product_type: ProductType::Spot,
                }
            )
    });
    let Some(client) = authoritative_clients.next() else {
        return Ok(false);
    };
    if authoritative_clients.next().is_some() {
        return Err(
            "local asset inventory cannot be written from multiple authoritative Spot clients"
                .to_string(),
        );
    }

    let account_id = client.account_id.as_ref().ok_or_else(|| {
        "authoritative Spot inventory has no canonical account identity".to_string()
    })?;
    if snapshot.account_id().as_ref() != Some(account_id) {
        return Err(
            "authoritative Bybit Spot inventory has no single canonical account scope".to_string(),
        );
    }
    let venue = client.venue.ok_or_else(|| {
        "authoritative Spot inventory has no canonical venue identity".to_string()
    })?;
    let environment = client
        .account_environment
        .ok_or_else(|| "authoritative Spot inventory has no canonical environment".to_string())?;
    let admission = client.account_admission.as_ref().ok_or_else(|| {
        "authoritative Spot inventory has no runtime account admission evidence".to_string()
    })?;

    if admission.account_id != *account_id {
        return Err(
            "account admission identity does not match authoritative Spot inventory".to_string(),
        );
    }
    if admission.venue != venue {
        return Err(
            "account admission venue does not match authoritative Spot inventory".to_string(),
        );
    }
    if admission.product_type != ProductType::Spot {
        return Err(
            "account admission product does not match authoritative Spot inventory".to_string(),
        );
    }
    if admission.environment != environment {
        return Err(
            "account admission environment does not match authoritative Spot inventory".to_string(),
        );
    }
    if account_view
        .account_id
        .as_ref()
        .is_some_and(|existing| existing != account_id)
    {
        return Err(
            "authoritative Spot inventory would rebind the local account identity".to_string(),
        );
    }
    if !admission.ready || admission.kill_switch_active {
        return Err(
            "account admission is not ready to publish authoritative Spot inventory".to_string(),
        );
    }
    if admission.credential_reference.trim().is_empty() {
        return Err("account admission has no opaque credential reference".to_string());
    }
    if admission.readback.state != AccountReadbackState::Enabled {
        return Err("account admission readback is not enabled".to_string());
    }
    if admission
        .readback
        .regional_compliance_attestation_id
        .trim()
        .is_empty()
        || admission.readback.receipt_id.trim().is_empty()
        || admission.readback.evidence_digest.trim().is_empty()
    {
        return Err("account admission has incomplete readback evidence".to_string());
    }
    if admission.readback.validated_at == 0
        || admission.readback.validated_at > now_us
        || admission.readback.valid_until < admission.readback.validated_at
        || now_us > admission.readback.valid_until
    {
        return Err("account admission readback is stale or invalid".to_string());
    }
    if !admission.readback.capability.can_trade_crypto_spot {
        return Err("account admission capability does not permit crypto Spot".to_string());
    }
    if admission.max_order_notional <= Decimal::ZERO || admission.max_open_orders == 0 {
        return Err("account admission limits are not positive".to_string());
    }
    if admission.readback.balances.is_empty() {
        return Err("account admission has no authoritative Spot assets".to_string());
    }

    let mut inventory = std::collections::HashMap::new();
    for balance in &admission.readback.balances {
        let record = AssetInventoryRecord::try_from(balance.clone())
            .map_err(|error| format!("account admission asset inventory is malformed: {error}"))?;
        if inventory.insert(record.asset.clone(), record).is_some() {
            return Err("account admission has duplicate authoritative Spot assets".to_string());
        }
    }

    account_view.account_id = Some(account_id.clone());
    account_view.asset_inventory = inventory;
    Ok(true)
}
