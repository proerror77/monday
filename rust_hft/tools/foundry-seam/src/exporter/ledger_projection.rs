//! Fail-closed cold `monday.account_ledger_projection.v1` directory ingester.
//!
//! Reads verified `AccountLedgerProjectionV1` JSON snapshots exported by the cold
//! `AccountLedger` projection path and maps them 1:1 into canonical `Portfolio`
//! (`Position`, `PortfolioSnapshot`, `TradingAccount`) and `Trading` (`Order`)
//! manifest records without any hot-path Foundry dependency.

use super::{
    canonical_order_id, mark_domains_incomplete, ExportLookupContext, MAX_INPUT_FILE_BYTES,
};
use crate::seam_schema::{sanitize_key_fragment, DomainManifest, DomainName};
use crate::SeamError;
use chrono::{DateTime, Utc};
use hft_fs_safety::{ensure_real_directory, read_bound_regular};
use hft_governance_contracts::account_ledger_projection::{
    AccountLedgerProjectionV1, LedgerOpenOrderStateV1, LedgerOrderSideV1, LedgerOrderTypeV1,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Best-effort read-only pre-scan populating `ExportLookupContext` with PIT
/// `(projected_at, sequence, portfolio_ref)` history across all valid ledger projections.
/// Full fail-closed validation and emission runs in `ingest_ledger_projections_dir`.
pub(crate) fn preindex_ledger_projections(dir: &Path, lookup: &mut ExportLookupContext) {
    if ensure_real_directory(dir).is_err() {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = read_bound_regular(&path, MAX_INPUT_FILE_BYTES) else {
            continue;
        };
        let Ok(proj) = serde_json::from_slice::<AccountLedgerProjectionV1>(&bytes) else {
            continue;
        };
        if proj.validate().is_err() {
            continue;
        }
        lookup.index_account_portfolio_at(
            &proj.account_id,
            &proj.venue_id,
            proj.projected_at,
            proj.ledger_sequence,
            &proj.monday_v2_refs.portfolio_ref,
        );
    }
}

/// Ingests all `*.json` `monday.account_ledger_projection.v1` files in `dir`
/// into `Portfolio` (`Position`, `PortfolioSnapshot`, `TradingAccount`) and
/// `Trading` (non-terminal open `Order`, merged onto unified `Order` keys) domain manifests.
pub(crate) fn ingest_ledger_projections_dir(
    dir: &Path,
    lookup: &ExportLookupContext,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) {
    let affected = [DomainName::Portfolio, DomainName::Trading];
    if let Err(error) = ensure_real_directory(dir) {
        mark_domains_incomplete(
            domains,
            &affected,
            &format!("ledger-projections-dir invalid: {error}"),
        );
        return;
    }

    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(error) => {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("failed to read ledger-projections-dir: {error}"),
            );
            return;
        }
    };

    let mut files: Vec<PathBuf> = Vec::new();
    for entry in entries {
        match entry {
            Ok(ent) => {
                let path = ent.path();
                if path.extension().and_then(|s| s.to_str()) == Some("json") {
                    files.push(path);
                }
            }
            Err(error) => {
                mark_domains_incomplete(
                    domains,
                    &affected,
                    &format!("failed to enumerate ledger-projections-dir: {error}"),
                );
                return;
            }
        }
    }
    files.sort();

    // Retain the single highest ledger_sequence per (account_id, venue_slug) matching the
    // Position primary-key scope so portfolio transfers never emit duplicate Position PKs.
    let mut latest_by_account: BTreeMap<(String, String), AccountLedgerProjectionV1> =
        BTreeMap::new();
    let mut all_projections: Vec<AccountLedgerProjectionV1> = Vec::new();

    for path in files {
        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("projection.json");
        let bytes = match read_bound_regular(&path, MAX_INPUT_FILE_BYTES) {
            Ok(b) => b,
            Err(error) => {
                mark_domains_incomplete(
                    domains,
                    &affected,
                    &format!("failed to read ledger projection '{fname}': {error}"),
                );
                return;
            }
        };
        let proj: AccountLedgerProjectionV1 = match serde_json::from_slice(&bytes) {
            Ok(p) => p,
            Err(error) => {
                mark_domains_incomplete(
                    domains,
                    &affected,
                    &format!("invalid ledger projection JSON '{fname}': {error}"),
                );
                return;
            }
        };
        if let Err(error) = proj.validate() {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("ledger projection '{fname}' failed validation: {error}"),
            );
            return;
        }

        let venue_slug = lookup
            .resolve_venue_slug(Some(&proj.venue_id), Some(&proj.account_id))
            .unwrap_or_else(|| sanitize_key_fragment(&proj.venue_id.to_ascii_lowercase()));
        let key = (proj.account_id.clone(), venue_slug);
        let replace = latest_by_account.get(&key).is_none_or(|prev| {
            (proj.ledger_sequence, proj.projected_at) >= (prev.ledger_sequence, prev.projected_at)
        });
        if replace {
            latest_by_account.insert(key, proj.clone());
        }
        all_projections.push(proj);
    }

    // Emit immutable PortfolioSnapshot records for every verified projection.
    for proj in &all_projections {
        if let Err(error) = emit_snapshot_record(proj, lookup, domains) {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("failed emitting ledger PortfolioSnapshot: {error}"),
            );
            return;
        }
    }

    // Emit standing TradingAccount, Position, and unified Order records
    // strictly from the latest verified sequence per (account, venue).
    for proj in latest_by_account.values() {
        if let Err(error) = emit_latest_ledger_records(proj, lookup, domains) {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("failed emitting ledger state records: {error}"),
            );
            return;
        }
    }
}

fn emit_snapshot_record(
    proj: &AccountLedgerProjectionV1,
    lookup: &ExportLookupContext,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) -> Result<(), SeamError> {
    let Some(portfolio) = domains.get_mut(&DomainName::Portfolio) else {
        return Ok(());
    };
    let short_digest = proj
        .payload_digest
        .get(..16)
        .unwrap_or(&proj.payload_digest);
    let reconciled = if proj.reconciliation.exchange_reconciled
        && proj.reconciliation.mismatch_count == 0
    {
        "yes"
    } else {
        "no"
    };
    let venue_slug = lookup
        .resolve_venue_slug(Some(&proj.venue_id), Some(&proj.account_id))
        .unwrap_or_else(|| sanitize_key_fragment(&proj.venue_id.to_ascii_lowercase()));
    // Always derive a content-addressed snapshot identity per projection rather than reusing
    // `latest_snapshot_ref`, which may point to a previously reconciled snapshot across sequences.
    let snapshot_id = format!(
        "src:ledger-snap:{}:{}:{}:{}",
        venue_slug,
        sanitize_key_fragment(&proj.account_id),
        proj.ledger_sequence,
        short_digest
    );
    portfolio.push_record(
        DomainName::Portfolio,
        "PortfolioSnapshot",
        json!({
            "snapshotId": snapshot_id,
            "title": format!(
                "Ledger snapshot {} seq {}",
                proj.portfolio_id, proj.ledger_sequence
            ),
            "portfolioRef": proj.monday_v2_refs.portfolio_ref,
            "revision": format!("ledger-seq:{}", proj.ledger_sequence),
            "takenAt": proj.projected_at.to_rfc3339(),
            "hash": proj.payload_digest,
            "reconciled": reconciled,
        }),
    )
}

fn emit_latest_ledger_records(
    proj: &AccountLedgerProjectionV1,
    lookup: &ExportLookupContext,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) -> Result<(), SeamError> {
    let recon_status = if proj.reconciliation.exchange_reconciled
        && proj.reconciliation.mismatch_count == 0
    {
        "reconciled"
    } else if proj.reconciliation.mismatch_count > 0 {
        "mismatch"
    } else {
        "pending"
    };
    let venue_slug = lookup
        .resolve_venue_slug(Some(&proj.venue_id), Some(&proj.account_id))
        .unwrap_or_else(|| sanitize_key_fragment(&proj.venue_id.to_ascii_lowercase()));
    let acct_slug = sanitize_key_fragment(&proj.account_id);
    let native_source = format!("account-ledger:{}:seq:{}", acct_slug, proj.ledger_sequence);

    if let Some(portfolio) = domains.get_mut(&DomainName::Portfolio) {
        let acct_id = proj.monday_v2_refs.trading_account_ref.as_str();
        if let Some(existing) = portfolio.records.get_mut("TradingAccount") {
            existing.retain(|row| row.get("accountId").and_then(Value::as_str) != Some(acct_id));
        }
        portfolio.push_record(
            DomainName::Portfolio,
            "TradingAccount",
            json!({
                "accountId": acct_id,
                "title": format!("Trading Account {} ({})", proj.account_id, proj.venue_id),
                "venueRef": proj.monday_v2_refs.execution_venue_ref,
                "accountMode": proj.account_mode.as_str(),
            }),
        )?;

        for pos in &proj.positions {
            let sym_slug = sanitize_key_fragment(&pos.symbol);
            let qty_num = pos.exact_decimal_qty.parse::<f64>().unwrap_or(0.0);
            let vwap_num = pos.vwap_price.parse::<f64>().unwrap_or(0.0);
            let instrument_ref = format!("src:instrument:{venue_slug}:{sym_slug}");
            portfolio.push_record(
                DomainName::Portfolio,
                "Position",
                json!({
                    "positionId": format!("src:position:{acct_slug}:{venue_slug}:{sym_slug}"),
                    "title": format!("Position {} on {}", pos.symbol, proj.venue_id),
                    "accountRef": proj.monday_v2_refs.trading_account_ref,
                    "instrumentRef": instrument_ref,
                    "quantity": qty_num,
                    "price": vwap_num,
                    "asOf": pos.updated_at.to_rfc3339(),
                    "nativeSource": native_source,
                    "reconciliationStatus": recon_status,
                }),
            )?;
        }
    }

    if let Some(trading) = domains.get_mut(&DomainName::Trading) {
        for order in &proj.open_orders {
            let sym_slug = sanitize_key_fragment(&order.symbol);
            let instrument_ref = format!("src:instrument:{venue_slug}:{sym_slug}");
            let side = match order.side {
                LedgerOrderSideV1::Buy => "buy",
                LedgerOrderSideV1::Sell => "sell",
            };
            let order_type = match order.order_type {
                LedgerOrderTypeV1::Limit => "limit",
                LedgerOrderTypeV1::Market => "market",
            };
            let status = match order.state {
                LedgerOpenOrderStateV1::PendingNew => "pending",
                LedgerOpenOrderStateV1::Accepted | LedgerOpenOrderStateV1::CancelPending => "open",
                LedgerOpenOrderStateV1::PartiallyFilled => "partially_filled",
            };
            let order_id =
                canonical_order_id(Some(&venue_slug), Some(&proj.account_id), &order.order_id);
            let ledger_summary = format!(
                "cid={} side={} type={} qty={} filled={} remaining={} reduce_only={}",
                order.client_order_id,
                side,
                order_type,
                order.original_qty,
                order.filled_qty,
                order.remaining_qty,
                order.reduce_only
            );

            // Compare evidence timestamps before merging onto an existing feedback-aggregated Order:
            // if feedback is strictly newer than `proj.projected_at`, preserve the newer feedback
            // orderStatus/knownAt/ledgerRef and enrich only non-conflicting ledger metadata.
            let prior_feedback = trading.records.get_mut("Order").and_then(|rows| {
                let pos = rows
                    .iter()
                    .position(|r| r.get("orderId").and_then(Value::as_str) == Some(&order_id))?;
                Some(rows.remove(pos))
            });
            let feedback_is_newer = prior_feedback
                .as_ref()
                .and_then(|prev| prev.get("knownAt").and_then(Value::as_str))
                .and_then(|iso| DateTime::parse_from_rfc3339(iso).ok())
                .is_some_and(|dt| dt.with_timezone(&Utc) > proj.projected_at);

            let mut obj = Map::new();
            obj.insert("orderId".into(), json!(order_id));
            obj.insert(
                "title".into(),
                json!(format!("Open order {} ({})", order.order_id, order.symbol)),
            );
            obj.insert("side".into(), json!(side));
            obj.insert("orderType".into(), json!(order_type));
            obj.insert(
                "accountRef".into(),
                json!(proj.monday_v2_refs.trading_account_ref),
            );
            obj.insert("instrumentRef".into(), json!(instrument_ref));
            obj.insert("externalOrderId".into(), json!(order.order_id));

            if feedback_is_newer {
                let prev = prior_feedback.as_ref().expect("feedback_is_newer implies Some");
                obj.insert(
                    "orderStatus".into(),
                    prev.get("orderStatus").cloned().unwrap_or_else(|| json!(status)),
                );
                obj.insert(
                    "knownAt".into(),
                    prev.get("knownAt")
                        .cloned()
                        .unwrap_or_else(|| json!(proj.projected_at.to_rfc3339())),
                );
                obj.insert(
                    "ledgerRef".into(),
                    prev.get("ledgerRef")
                        .cloned()
                        .unwrap_or_else(|| json!(native_source)),
                );
                let prev_summary = prev.get("summary").and_then(Value::as_str).unwrap_or("");
                obj.insert(
                    "summary".into(),
                    json!(format!("{prev_summary} | prior_ledger=({ledger_summary})")),
                );
            } else {
                let merged_summary = match prior_feedback
                    .as_ref()
                    .and_then(|p| p.get("summary").and_then(Value::as_str))
                {
                    Some(prev) => format!("{ledger_summary} | feedback=({prev})"),
                    None => ledger_summary,
                };
                obj.insert("orderStatus".into(), json!(status));
                obj.insert("knownAt".into(), json!(proj.projected_at.to_rfc3339()));
                obj.insert("ledgerRef".into(), json!(native_source));
                obj.insert("summary".into(), json!(merged_summary));
            }
            trading.push_record(DomainName::Trading, "Order", Value::Object(obj))?;
        }
    }

    Ok(())
}
