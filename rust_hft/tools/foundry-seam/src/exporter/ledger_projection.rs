//! Map frozen account-ledger v1 snapshots to Trading.MarginAccount and Trading.Position.
//! Keep exact decimal strings and the venue-scoped identifiers from integrations/seam-v3.mjs.

use super::{market_id, source_slug, ExportLookupContext, MAX_INPUT_FILE_BYTES};
use crate::seam_schema::{validate_pipeline_key, DomainManifest, DomainName};
use crate::SeamError;
use hft_fs_safety::{read_regular_at, sha256_bytes};
use hft_governance_contracts::account_ledger_projection::AccountLedgerProjectionV1;
use hft_governance_contracts::runtime_bundle::canonical_hash;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;

pub(crate) fn ingest_ledger_projections_dir(
    dir: &Path,
    lookup: &mut ExportLookupContext,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) -> Result<(), SeamError> {
    let (bound, files) = super::directories::json_files(dir)?;
    let mut latest: BTreeMap<(String, String), AccountLedgerProjectionV1> = BTreeMap::new();
    // Check every sequence, even when a newer file sorts before conflicting historical rows.
    let mut states = BTreeMap::new();
    for file in files {
        let (bytes, _) = read_regular_at(&bound, &file, MAX_INPUT_FILE_BYTES)?;
        let proj: AccountLedgerProjectionV1 = serde_json::from_slice(&bytes)?;
        proj.validate()
            .map_err(|e| SeamError::Validation(e.to_string()))?;
        validate_pipeline_key("Portfolio", &proj.monday_v2_refs.portfolio_ref)?;
        validate_pipeline_key("MarginAccount", &proj.monday_v2_refs.trading_account_ref)?;
        let key = (proj.venue_id.clone(), proj.account_id.clone());
        let digest = ledger_state_digest(&proj)?;
        if let Some(previous) = states.insert((key.clone(), proj.ledger_sequence), digest.clone()) {
            if previous != digest {
                return Err(SeamError::Validation("conflicting ledger sequence".into()));
            }
        }
        lookup.index_ledger_projection(&proj);
        if latest.get(&key).is_none_or(|prev| {
            (proj.ledger_sequence, proj.projected_at) > (prev.ledger_sequence, prev.projected_at)
        }) {
            latest.insert(key, proj);
        }
    }
    let trading = domains
        .get_mut(&DomainName::Trading)
        .expect("Trading domain");
    for proj in latest.values() {
        emit_latest(proj, trading)?;
    }
    Ok(())
}

// The verified wire digest includes the observation time. Keep all ledger state in this comparison.
fn ledger_state_digest(proj: &AccountLedgerProjectionV1) -> Result<String, SeamError> {
    let mut state = serde_json::to_value(proj)?;
    let fields = state
        .as_object_mut()
        .expect("ledger projection is a struct");
    fields.remove("projected_at");
    fields.remove("payload_digest");
    state.sort_all_objects();
    Ok(canonical_hash(&state)?)
}

fn emit_latest(
    proj: &AccountLedgerProjectionV1,
    trading: &mut DomainManifest,
) -> Result<(), SeamError> {
    let refs = &proj.monday_v2_refs;
    let status = if proj.reconciliation.mismatch_count > 0 {
        "mismatch"
    } else if proj.reconciliation.exchange_reconciled {
        "reconciled"
    } else {
        "pending"
    };
    let acct = source_slug(&proj.account_id);
    let native_source = format!("account-ledger:{acct}:seq:{}", proj.ledger_sequence);
    trading.push_record(
        DomainName::Trading,
        "MarginAccount",
        json!({
            "accountId": refs.trading_account_ref,
            "title": format!("Margin account {} ({})", proj.account_id, proj.venue_id),
            "portfolioRef": refs.portfolio_ref,
            "venueRef": refs.execution_venue_ref,
            "accountMode": proj.account_mode.as_str(),
            "marginMode": "cross_margin",
            "status": "active",
            "reconciliationStatus": status,
            "mismatchCount": proj.reconciliation.mismatch_count,
            "asOf": proj.projected_at,
            "nativeSource": native_source,
        }),
    )?;
    let venue_slug = source_slug(&proj.venue_id.to_ascii_lowercase());
    for pos in &proj.positions {
        let identity = serde_json::to_vec(&[&proj.venue_id, &proj.account_id, &pos.symbol])?;
        let hash = sha256_bytes(&identity);
        let symbol = source_slug(&pos.symbol);
        let id = format!(
            "ledger:pos:{:.28}:{:.24}:{:.28}:{}",
            acct,
            venue_slug,
            symbol,
            &hash[..12]
        );
        let side = if !pos
            .exact_decimal_qty
            .bytes()
            .any(|b| matches!(b, b'1'..=b'9'))
        {
            "flat"
        } else if pos.exact_decimal_qty.starts_with('-') {
            "short"
        } else {
            "long"
        };
        trading.push_record(
            DomainName::Trading,
            "Position",
            json!({
                "positionId": id,
                "title": format!("Position {} on {}", pos.symbol, proj.venue_id),
                "accountRef": refs.trading_account_ref,
                "marketRef": market_id(&venue_slug, &pos.symbol),
                "side": side,
                "quantity": pos.exact_decimal_qty,
                "vwapPrice": pos.vwap_price,
                "realizedPnl": {"assetId":"USD","amount":pos.realized_pnl_usd},
                "unrealizedPnl": {"assetId":"USD","amount":pos.unrealized_pnl_usd},
                "asOf": pos.updated_at,
                "nativeSource": native_source,
                "reconciliationStatus": status,
            }),
        )?;
    }
    Ok(())
}
