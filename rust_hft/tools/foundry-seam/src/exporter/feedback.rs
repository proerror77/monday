//! Read-only signed `feedback.jsonl` verifier and ontology record mapper.

use super::{
    canonical_order_id, load_trusted_verifying_keys, mark_domains_incomplete, ExportLookupContext,
    MAX_INPUT_FILE_BYTES,
};
use crate::seam_schema::{sanitize_key_fragment, DomainManifest, DomainName};
use crate::SeamError;
use chrono::{DateTime, Utc};
use hft_fs_safety::{read_bound_regular, sha256_bytes};
use hft_governance_contracts::attribution::{
    verify_runtime_attribution_event, AttributionKind, AttributionMode, AttributionOutcome,
    RuntimeAttributionEvent, SignedRuntimeAttributionEvent,
};
use hft_governance_contracts::runtime_bundle::canonical_hash;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// Aggregated order state across multiple fills / cancel / reject events sharing one `orderId`.
/// Prevents duplicate-PK content-hash collisions when a single order receives multiple fills.
struct AggregatedOrder {
    order_id: String,
    external_order_id: String,
    first_observed_at: DateTime<Utc>,
    first_ledger_ref: String,
    latest_observed_at: DateTime<Utc>,
    latest_ledger_ref: String,
    latest_observed_iso: String,
    account_ref: Option<String>,
    instrument_ref: Option<String>,
    mode: &'static str,
    symbol: String,
    fill_count: usize,
    confirmed_zero_remaining: bool,
    saw_cancel: bool,
    saw_reject: bool,
    last_outcome: &'static str,
}

impl AggregatedOrder {
    fn derived_status(&self) -> &'static str {
        if self.saw_reject && self.fill_count == 0 {
            "rejected"
        } else if self.saw_cancel {
            "cancelled"
        } else if self.fill_count > 0 && self.confirmed_zero_remaining {
            "filled"
        } else if self.fill_count > 0 {
            // An attribution Fill event proves execution activity without guaranteeing zero
            // remaining quantity; never fabricate terminal `filled` without explicit proof.
            "partially_filled"
        } else {
            "open"
        }
    }

    fn to_record(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("orderId".into(), json!(self.order_id));
        obj.insert(
            "title".into(),
            json!(format!("Order summary {}", self.external_order_id)),
        );
        obj.insert("externalOrderId".into(), json!(self.external_order_id));
        obj.insert("orderStatus".into(), json!(self.derived_status()));
        obj.insert("knownAt".into(), json!(self.latest_observed_iso));
        obj.insert("ledgerRef".into(), json!(self.latest_ledger_ref));
        if let Some(ref account_ref) = self.account_ref {
            obj.insert("accountRef".into(), json!(account_ref));
        }
        if let Some(ref instrument_ref) = self.instrument_ref {
            obj.insert("instrumentRef".into(), json!(instrument_ref));
        }
        let summary = format!(
            "status={} fills={} mode={} outcome={} symbol={} first_ref={}",
            self.derived_status(),
            self.fill_count,
            self.mode,
            self.last_outcome,
            self.symbol,
            self.first_ledger_ref
        );
        obj.insert("summary".into(), json!(summary));
        Value::Object(obj)
    }
}

pub(crate) fn ingest_feedback_log(
    log_path: &Path,
    trusted_keys_path: Option<&Path>,
    lookup: &ExportLookupContext,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) {
    let affected = [
        DomainName::Trading,
        DomainName::Strategy,
        DomainName::Portfolio,
        DomainName::Risk,
    ];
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
    let log_sha = sha256_bytes(&bytes);
    let log_ref_prefix = format!("feedback-log:{}", &log_sha[..12]);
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

    let mut aggregated_orders: BTreeMap<String, AggregatedOrder> = BTreeMap::new();
    for (line_no, content_hash, event) in verified_events {
        if let Err(error) = emit_feedback_event_records(
            line_no,
            &log_ref_prefix,
            &content_hash,
            &event,
            lookup,
            &mut aggregated_orders,
            domains,
        ) {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("feedback log line {line_no} emission failed: {error}"),
            );
            return;
        }
    }

    if let Some(trading) = domains.get_mut(&DomainName::Trading) {
        for order in aggregated_orders.values() {
            if let Err(error) =
                trading.push_record(DomainName::Trading, "Order", order.to_record())
            {
                mark_domains_incomplete(
                    domains,
                    &affected,
                    &format!(
                        "feedback aggregated Order '{}' emission failed: {error}",
                        order.order_id
                    ),
                );
                return;
            }
        }
    }
}

fn scope_account_ref(
    event: &RuntimeAttributionEvent,
    lookup: &ExportLookupContext,
) -> Option<String> {
    let account = event.account_id.as_deref()?;
    let venue_slug = lookup.resolve_venue_slug(event.venue.as_deref(), Some(account));
    Some(match venue_slug {
        Some(v) => format!("src:account:{v}:{}", sanitize_key_fragment(account)),
        None => format!("src:account:{}", sanitize_key_fragment(account)),
    })
}

fn scope_instrument_ref(
    event: &RuntimeAttributionEvent,
    lookup: &ExportLookupContext,
) -> Option<String> {
    let symbol = event.symbol.as_deref()?;
    let venue_slug = lookup.resolve_venue_slug(event.venue.as_deref(), event.account_id.as_deref())?;
    Some(format!(
        "src:instrument:{}:{}",
        venue_slug,
        sanitize_key_fragment(symbol)
    ))
}

fn upsert_order_aggregate(
    orders: &mut BTreeMap<String, AggregatedOrder>,
    event: &RuntimeAttributionEvent,
    lookup: &ExportLookupContext,
    ledger_ref: &str,
    observed_iso: &str,
    mode_str: &'static str,
    outcome_str: &'static str,
) -> String {
    let ext_order_id = event
        .order_id
        .as_deref()
        .unwrap_or(&event.event_id)
        .to_string();
    let venue_slug = lookup.resolve_venue_slug(event.venue.as_deref(), event.account_id.as_deref());
    let order_id = canonical_order_id(
        venue_slug.as_deref(),
        event.account_id.as_deref(),
        &ext_order_id,
    );
    let account_ref = scope_account_ref(event, lookup);
    let instrument_ref = scope_instrument_ref(event, lookup);
    let symbol = event
        .symbol
        .as_deref()
        .unwrap_or("unknown")
        .to_string();

    let mut is_new = false;
    let entry = orders.entry(order_id.clone()).or_insert_with(|| {
        is_new = true;
        AggregatedOrder {
            order_id: order_id.clone(),
            external_order_id: ext_order_id,
            first_observed_at: event.observed_at,
            first_ledger_ref: ledger_ref.to_string(),
            latest_observed_at: event.observed_at,
            latest_ledger_ref: ledger_ref.to_string(),
            latest_observed_iso: observed_iso.to_string(),
            account_ref: account_ref.clone(),
            instrument_ref: instrument_ref.clone(),
            mode: mode_str,
            symbol: symbol.clone(),
            fill_count: 0,
            confirmed_zero_remaining: false,
            saw_cancel: false,
            saw_reject: false,
            last_outcome: outcome_str,
        }
    });

    if !is_new {
        if event.observed_at < entry.first_observed_at {
            entry.first_observed_at = event.observed_at;
            entry.first_ledger_ref = ledger_ref.to_string();
        }
        if event.observed_at >= entry.latest_observed_at {
            entry.latest_observed_at = event.observed_at;
            entry.latest_ledger_ref = ledger_ref.to_string();
            entry.latest_observed_iso = observed_iso.to_string();
            entry.last_outcome = outcome_str;
            entry.mode = mode_str;
            if event.symbol.is_some() {
                entry.symbol = symbol;
            }
        }
    }
    if entry.account_ref.is_none() {
        entry.account_ref = account_ref;
    }
    if entry.instrument_ref.is_none() {
        entry.instrument_ref = instrument_ref;
    }
    match event.kind {
        AttributionKind::Fill => {
            entry.fill_count += 1;
            if let Some(&rem) = event.metrics.get("remaining_qty") {
                if rem.is_finite() && rem <= 0.0 {
                    entry.confirmed_zero_remaining = true;
                }
            }
        }
        AttributionKind::Cancel => entry.saw_cancel = true,
        AttributionKind::Reject => entry.saw_reject = true,
        _ => {}
    }
    order_id
}

fn emit_feedback_event_records(
    line_no: usize,
    log_ref_prefix: &str,
    content_hash: &str,
    event: &RuntimeAttributionEvent,
    lookup: &ExportLookupContext,
    aggregated_orders: &mut BTreeMap<String, AggregatedOrder>,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) -> Result<(), SeamError> {
    let ev_slug = sanitize_key_fragment(&event.event_id);
    let ledger_ref = format!("{log_ref_prefix}#line:{line_no}");
    let observed_iso = event.observed_at.to_rfc3339();
    let mode_str = match event.mode {
        AttributionMode::Paper => "paper",
        AttributionMode::Shadow => "shadow",
        AttributionMode::LiveSmall => "live_small",
    };
    let outcome_str = match event.outcome {
        AttributionOutcome::Activated => "activated",
        AttributionOutcome::Healthy => "healthy",
        AttributionOutcome::Decayed => "decayed",
        AttributionOutcome::RolledBack => "rolled_back",
        AttributionOutcome::Failed => "failed",
    };

    match event.kind {
        AttributionKind::Activation => {
            if matches!(event.mode, AttributionMode::Paper | AttributionMode::Shadow) {
                if let Some(strategy) = domains.get_mut(&DomainName::Strategy) {
                    strategy.push_record(
                        DomainName::Strategy,
                        "TrialDeployment",
                        json!({
                            "trialId": format!("src:trial:{ev_slug}"),
                            "title": format!("{} trial {}", mode_str, event.deployment_id),
                            "environment": mode_str,
                            "windowFrom": observed_iso,
                        }),
                    )?;
                }
            }
            if let Some(trading) = domains.get_mut(&DomainName::Trading) {
                trading.push_record(
                    DomainName::Trading,
                    "ExecutionHealthObservation",
                    json!({
                        "observationId": format!("src:exec-health:{ev_slug}"),
                        "title": format!("Activation observation {}", event.deployment_id),
                        "connectionState": outcome_str,
                        "observedAt": observed_iso,
                        "source": ledger_ref,
                    }),
                )?;
            }
        }
        AttributionKind::Fill => {
            let order_id = upsert_order_aggregate(
                aggregated_orders,
                event,
                lookup,
                &ledger_ref,
                &observed_iso,
                mode_str,
                outcome_str,
            );
            let summary = format!(
                "mode={mode_str} outcome={outcome_str} symbol={}",
                event.symbol.as_deref().unwrap_or("unknown")
            );
            if let Some(trading) = domains.get_mut(&DomainName::Trading) {
                trading.push_record(
                    DomainName::Trading,
                    "Fill",
                    json!({
                        "fillId": format!("src:fill:{ev_slug}"),
                        "title": format!("Fill summary {}", event.event_id),
                        "orderRef": order_id,
                        "externalFillId": event.event_id,
                        "ledgerRef": ledger_ref,
                        "summary": summary,
                    }),
                )?;
            }
        }
        AttributionKind::Reject | AttributionKind::Cancel => {
            upsert_order_aggregate(
                aggregated_orders,
                event,
                lookup,
                &ledger_ref,
                &observed_iso,
                mode_str,
                outcome_str,
            );
            if event.kind == AttributionKind::Reject {
                if let Some(trading) = domains.get_mut(&DomainName::Trading) {
                    trading.push_record(
                        DomainName::Trading,
                        "ExecutionHealthObservation",
                        json!({
                            "observationId": format!("src:exec-health:{ev_slug}"),
                            "title": format!("Order reject {}", event.deployment_id),
                            "orderAnomalies": event.reason.as_deref().unwrap_or("order_rejected"),
                            "observedAt": observed_iso,
                            "source": ledger_ref,
                        }),
                    )?;
                }
            }
        }
        AttributionKind::StreamGap => {
            if let Some(trading) = domains.get_mut(&DomainName::Trading) {
                trading.push_record(
                    DomainName::Trading,
                    "ExecutionHealthObservation",
                    json!({
                        "observationId": format!("src:exec-health:{ev_slug}"),
                        "title": format!("Stream gap {}", event.deployment_id),
                        "marketDataState": "gap",
                        "orderAnomalies": event.reason.as_deref().unwrap_or("stream_gap"),
                        "observedAt": observed_iso,
                        "source": ledger_ref,
                    }),
                )?;
            }
        }
        AttributionKind::PortfolioSnapshot => {
            let reconciled = if event.outcome == AttributionOutcome::Healthy {
                "yes"
            } else {
                "no"
            };
            let portfolio_ref = lookup.resolve_portfolio_ref(
                event.venue.as_deref(),
                event.account_id.as_deref(),
                event.strategy_id.as_deref(),
                event.mission_id.as_deref(),
                event.observed_at,
            );
            if let Some(portfolio) = domains.get_mut(&DomainName::Portfolio) {
                let mut snap_obj = Map::new();
                snap_obj.insert("snapshotId".into(), json!(format!("src:psnap:{ev_slug}")));
                snap_obj.insert(
                    "title".into(),
                    json!(format!("Portfolio snapshot {}", event.deployment_id)),
                );
                if let Some(ref pf_ref) = portfolio_ref {
                    snap_obj.insert("portfolioRef".into(), json!(pf_ref));
                }
                snap_obj.insert("revision".into(), json!(format!("rev:{ev_slug}")));
                snap_obj.insert("takenAt".into(), json!(observed_iso));
                snap_obj.insert("hash".into(), json!(content_hash));
                snap_obj.insert("reconciled".into(), json!(reconciled));
                portfolio.push_record(
                    DomainName::Portfolio,
                    "PortfolioSnapshot",
                    Value::Object(snap_obj),
                )?;
            }
            if let Some(trading) = domains.get_mut(&DomainName::Trading) {
                let mut perf_obj = Map::new();
                perf_obj.insert("snapshotId".into(), json!(format!("src:perf:{ev_slug}")));
                perf_obj.insert(
                    "title".into(),
                    json!(format!("Trading performance {}", event.deployment_id)),
                );
                if let Some(ref pf_ref) = portfolio_ref {
                    perf_obj.insert("portfolioRef".into(), json!(pf_ref));
                }
                perf_obj.insert("windowFrom".into(), json!(observed_iso));
                perf_obj.insert("windowTo".into(), json!(observed_iso));
                perf_obj.insert(
                    "return".into(),
                    json!(event
                        .metrics
                        .get("net_pnl_usd")
                        .or_else(|| event.metrics.get("return"))),
                );
                perf_obj.insert(
                    "costs".into(),
                    json!(event
                        .metrics
                        .get("costs_usd")
                        .or_else(|| event.metrics.get("costs"))),
                );
                perf_obj.insert(
                    "volume".into(),
                    json!(event
                        .metrics
                        .get("volume_usd")
                        .or_else(|| event.metrics.get("volume"))),
                );
                perf_obj.insert(
                    "slippage".into(),
                    json!(event
                        .metrics
                        .get("slippage_bps")
                        .or_else(|| event.metrics.get("slippage"))),
                );
                perf_obj.insert("dataTime".into(), json!(observed_iso));
                perf_obj.insert("source".into(), json!(ledger_ref));
                trading.push_record(
                    DomainName::Trading,
                    "TradingPerformanceSnapshot",
                    Value::Object(perf_obj),
                )?;
            }
            if let Some(&drawdown) = event
                .metrics
                .get("drawdown_pct")
                .or_else(|| event.metrics.get("daily_loss_usd"))
            {
                if let Some(risk) = domains.get_mut(&DomainName::Risk) {
                    risk.push_record(
                        DomainName::Risk,
                        "RiskObservation",
                        json!({
                            "observationId": format!("src:risk-obs:{ev_slug}"),
                            "title": format!("Risk observation {}", event.deployment_id),
                            "portfolioRef": portfolio_ref,
                            "measure": if event.metrics.contains_key("drawdown_pct") { "drawdown_pct" } else { "daily_loss_usd" },
                            "value": drawdown,
                            "state": outcome_str,
                            "observedAt": observed_iso,
                            "source": ledger_ref,
                        }),
                    )?;
                }
            }
        }
    }
    Ok(())
}
