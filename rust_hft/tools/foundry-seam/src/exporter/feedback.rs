//! Read-only signed `feedback.jsonl` verifier and ontology record mapper.

use super::{load_trusted_verifying_keys, mark_domains_incomplete, MAX_INPUT_FILE_BYTES};
use crate::seam_schema::{sanitize_key_fragment, DomainManifest, DomainName};
use crate::SeamError;
use hft_fs_safety::{read_bound_regular, sha256_bytes};
use hft_governance_contracts::attribution::{
    verify_runtime_attribution_event, AttributionKind, AttributionMode, AttributionOutcome,
    RuntimeAttributionEvent, SignedRuntimeAttributionEvent,
};
use hft_governance_contracts::runtime_bundle::canonical_hash;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;

pub(crate) fn ingest_feedback_log(
    log_path: &Path,
    trusted_keys_path: Option<&Path>,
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

    for (line_no, content_hash, event) in verified_events {
        if let Err(error) =
            emit_feedback_event_records(line_no, &log_ref_prefix, &content_hash, &event, domains)
        {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("feedback log line {line_no} emission failed: {error}"),
            );
            return;
        }
    }
}

fn emit_feedback_event_records(
    line_no: usize,
    log_ref_prefix: &str,
    content_hash: &str,
    event: &RuntimeAttributionEvent,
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
            let ext_order_id = event
                .order_id
                .as_deref()
                .unwrap_or(&event.event_id)
                .to_string();
            let order_id = format!("src:order:{}", sanitize_key_fragment(&ext_order_id));
            let summary = format!(
                "mode={mode_str} outcome={outcome_str} symbol={}",
                event.symbol.as_deref().unwrap_or("unknown")
            );
            if let Some(trading) = domains.get_mut(&DomainName::Trading) {
                trading.push_record(
                    DomainName::Trading,
                    "Order",
                    json!({
                        "orderId": order_id,
                        "title": format!("Order summary {ext_order_id}"),
                        "externalOrderId": ext_order_id,
                        "ledgerRef": ledger_ref,
                        "summary": summary,
                    }),
                )?;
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
            let ext_order_id = event
                .order_id
                .as_deref()
                .unwrap_or(&event.event_id)
                .to_string();
            let order_id = format!("src:order:{}", sanitize_key_fragment(&ext_order_id));
            let kind_label = if event.kind == AttributionKind::Reject {
                "reject"
            } else {
                "cancel"
            };
            let summary = format!(
                "kind={kind_label} mode={mode_str} outcome={outcome_str} symbol={}",
                event.symbol.as_deref().unwrap_or("unknown")
            );
            if let Some(trading) = domains.get_mut(&DomainName::Trading) {
                trading.push_record(
                    DomainName::Trading,
                    "Order",
                    json!({
                        "orderId": order_id,
                        "title": format!("Order summary {ext_order_id}"),
                        "externalOrderId": ext_order_id,
                        "ledgerRef": ledger_ref,
                        "summary": summary,
                    }),
                )?;
                if event.kind == AttributionKind::Reject {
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
            if let Some(portfolio) = domains.get_mut(&DomainName::Portfolio) {
                portfolio.push_record(
                    DomainName::Portfolio,
                    "PortfolioSnapshot",
                    json!({
                        "snapshotId": format!("src:psnap:{ev_slug}"),
                        "title": format!("Portfolio snapshot {}", event.deployment_id),
                        "revision": format!("rev:{ev_slug}"),
                        "takenAt": observed_iso,
                        "hash": content_hash,
                        "reconciled": reconciled,
                    }),
                )?;
            }
            if let Some(trading) = domains.get_mut(&DomainName::Trading) {
                trading.push_record(
                    DomainName::Trading,
                    "TradingPerformanceSnapshot",
                    json!({
                        "snapshotId": format!("src:perf:{ev_slug}"),
                        "title": format!("Trading performance {}", event.deployment_id),
                        "windowFrom": observed_iso,
                        "windowTo": observed_iso,
                        "return": event.metrics.get("net_pnl_usd").or_else(|| event.metrics.get("return")),
                        "costs": event.metrics.get("costs_usd").or_else(|| event.metrics.get("costs")),
                        "volume": event.metrics.get("volume_usd").or_else(|| event.metrics.get("volume")),
                        "slippage": event.metrics.get("slippage_bps").or_else(|| event.metrics.get("slippage")),
                        "dataTime": observed_iso,
                        "source": ledger_ref,
                    }),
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

