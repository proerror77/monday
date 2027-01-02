//! Project signed attribution events as point observations. Orders and fills stay in the ledger.

use super::{
    load_trusted_verifying_keys, mark_domains_incomplete, market_id, ExportLookupContext,
    MAX_INPUT_FILE_BYTES,
};
use crate::seam_schema::{
    reject_raw_holdout_fields, sanitize_key_fragment, DomainManifest, DomainName,
};
use crate::SeamError;
use hft_fs_safety::read_bound_regular;
use hft_governance_contracts::attribution::{
    verify_runtime_attribution_event, AttributionKind, RuntimeAttributionEvent,
    SignedRuntimeAttributionEvent,
};
use hft_governance_contracts::cold_telemetry::ExecutionEnvironment;
use hft_governance_contracts::runtime_bundle::canonical_hash;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;

pub(crate) fn ingest_feedback_log(
    log_path: &Path,
    trusted_keys_path: Option<&Path>,
    lookup: &ExportLookupContext,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) {
    let affected = [DomainName::Trading];
    let trusted_keys = match trusted_keys_path {
        Some(path) => match load_trusted_verifying_keys(path) {
            Ok(keys) => Some(keys),
            Err(error) => {
                mark_domains_incomplete(
                    domains,
                    &affected,
                    &format!("failed to load trusted keys for feedback log: {error}"),
                );
                return;
            }
        },
        None => None,
    };

    let bytes = match read_bound_regular(log_path, MAX_INPUT_FILE_BYTES) {
        Ok(b) => b,
        Err(error) => {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("failed to read feedback log: {error}"),
            );
            return;
        }
    };
    let content = match std::str::from_utf8(&bytes) {
        Ok(s) => s,
        Err(error) => {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("feedback log is not valid UTF-8: {error}"),
            );
            return;
        }
    };

    let mut verified_events: Vec<(usize, String, RuntimeAttributionEvent)> = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line_no = idx + 1;
        let signed: SignedRuntimeAttributionEvent = match serde_json::from_str(trimmed) {
            Ok(ev) => ev,
            Err(error) => {
                mark_domains_incomplete(
                    domains,
                    &affected,
                    &format!("feedback log line {line_no} is invalid JSON: {error}"),
                );
                return;
            }
        };
        if let Some(ref keys) = trusted_keys {
            match verify_runtime_attribution_event(&signed, keys) {
                Ok(verified) => {
                    verified_events.push((line_no, signed.content_hash, verified.into_event()));
                }
                Err(error) => {
                    mark_domains_incomplete(
                        domains,
                        &affected,
                        &format!(
                            "feedback log line {line_no} failed Ed25519 signature verification: {error}"
                        ),
                    );
                    return;
                }
            }
        } else {
            if let Err(error) = signed.event.validate() {
                mark_domains_incomplete(
                    domains,
                    &affected,
                    &format!("feedback log line {line_no} failed event validation: {error}"),
                );
                return;
            }
            match canonical_hash(&signed.event) {
                Ok(expected) if expected == signed.content_hash => {
                    verified_events.push((line_no, signed.content_hash, signed.event));
                }
                _ => {
                    mark_domains_incomplete(
                        domains,
                        &affected,
                        &format!("feedback log line {line_no} content hash mismatch"),
                    );
                    return;
                }
            }
        }
    }

    let trading = domains
        .get_mut(&DomainName::Trading)
        .expect("Trading domain");
    for (line, digest, event) in verified_events {
        if let Err(error) = emit_event(&event, &digest, lookup, trading) {
            trading.mark_incomplete(format!("feedback log line {line} rejected: {error}"));
            return;
        }
    }
}

fn emit_event(
    event: &RuntimeAttributionEvent,
    digest: &str,
    lookup: &ExportLookupContext,
    trading: &mut DomainManifest,
) -> Result<(), SeamError> {
    reject_raw_holdout_fields(&serde_json::to_value(event)?, "feedback")?;
    let observed = event.observed_at.to_rfc3339();
    let venue = lookup.resolve_venue_slug(event.venue.as_deref(), event.account_id.as_deref())?;
    let portfolio = lookup.resolve_portfolio_ref(
        event.venue.as_deref(),
        venue.as_deref(),
        event.account_id.as_deref(),
        event.strategy_id.as_deref(),
        event.mission_id.as_deref(),
        event.observed_at,
    );
    let market = venue
        .zip(event.symbol.as_ref())
        .map(|(v, symbol)| market_id(&v, symbol));
    // The count covers only this signed event. A partial fill never proves an order is complete.
    let fills = u64::from(event.kind == AttributionKind::Fill);
    trading.push_record(
        DomainName::Trading,
        "ExecutionTelemetry",
        json!({
            "telemetryId": format!("src:feedback:{}", sanitize_key_fragment(&event.event_id)),
            "title": format!("{:?} {:?} {}", event.kind, event.outcome, event.event_id),
            "mandateRef": event.deployment_id,
            "portfolioRef": portfolio,
            "marketRef": market,
            "environment": ExecutionEnvironment::from(event.mode.clone()).as_str(),
            "windowFrom": observed,
            "windowTo": observed,
            "knownAt": observed,
            "performance": {
                "tradeCount": fills,
                "meanNetBps": event.metrics.get("mean_net_bps"),
                "maxDrawdownPct": event.metrics.get("drawdown_pct"),
            },
            "sourceSystem": "monday-runtime-attribution",
            "evidenceDigest": digest,
        }),
    )
}
