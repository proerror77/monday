//! Cold `ExecutionQualityRollup` atomic writer and MondayV2 `DomainManifest` projector.
//!
//! Strictly out-of-band inside leaf-only `hft-foundry-seam` (ADR-0005 / §7.3):
//! validates every `monday.execution_quality_rollup.v1` payload, checks secret redaction,
//! persists atomic `.rollup.v1.json` artifacts (`0o644`), and projects Ontology-SQL-ready
//! `TradingPerformanceSnapshot`, `PerformanceObservation`, and conditional
//! `ExecutionHealthObservation` records through `normalize_pipeline_record()`.

#![forbid(unsafe_code)]

use crate::exporter::{mark_domains_incomplete, MAX_INPUT_FILE_BYTES};
use crate::redact::{assert_no_secrets, redact_text};
use crate::seam_schema::{
    normalize_pipeline_record, reject_raw_holdout_fields, DomainManifest, DomainName,
};
use crate::telemetry::{ColdTelemetryRecord, ColdTelemetrySink, SinkFuture, SinkReceipt};
use crate::SeamError;
use hft_fs_safety::{
    ensure_real_directory, open_bound_dir, read_regular_at, write_atomic_replace, WritePolicy,
};
use hft_governance_contracts::cold_telemetry::ExecutionQualityRollup;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Redacts operator diagnostic notes prior to finalizing an [`ExecutionQualityRollup`].
pub fn sanitize_rollup_notes(notes: &str) -> String {
    redact_text(notes)
}

/// Returns `true` when the rollup records execution selectivity or latency anomalies that
/// warrant an `ExecutionHealthObservation` in the `Trading` Business Domain.
pub fn has_execution_health_anomaly(rollup: &ExecutionQualityRollup) -> bool {
    let sc = &rollup.selectivity_counters;
    sc.post_only_reject_count > 0
        || sc.cancel_race_fill_count > 0
        || sc.burst_latency_applied_count > 0
        || sc.missed_touch_queue_count > 0
        || rollup.missed_deep_wicks_count.unwrap_or(0) > 0
        || rollup
            .feed_validity_transitions
            .is_some_and(|fvt| fvt.cancel_all_triggers > 0)
        || rollup.oms_reject_escalation.is_some_and(|oms| {
            oms.cancel_rejected_count > 0
                || oms.pending_fill_transitions > 0
                || oms.expected_reject_cooldowns > 0
                || oms.fatal_reject_halts > 0
        })
        || rollup.onchain_state_checks.as_ref().is_some_and(|checks| {
            checks.iter().any(|c| {
                c.reorg_resync_count > 0 || c.window_drift_count > 0 || c.bloom_retry_timeouts > 0
            })
        })
}

/// Normalized MondayV2 `*Source` records projected from one validated [`ExecutionQualityRollup`].
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedRollupRecords {
    pub trading_performance_snapshot: Value,
    pub performance_observation: Value,
    pub execution_health_observation: Option<Value>,
}

/// Projects one validated `monday.execution_quality_rollup.v1` payload into normalized
/// `monday-foundry-seam/v1` domain records (`Trading` + `Strategy`), enforcing V2 key
/// syntax, single-writer namespace boundaries, raw-holdout rejection, and secret redaction.
pub fn project_rollup_to_domain_records(
    rollup: &ExecutionQualityRollup,
) -> Result<ProjectedRollupRecords, SeamError> {
    rollup.validate()?;
    let rollup_value = serde_json::to_value(rollup)?;
    assert_no_secrets(&rollup_value, "execution_quality_rollup")?;

    let digest_prefix = &rollup.payload_digest[..16];
    let source_ref = format!("rollup:{digest_prefix}");
    let window_from_iso = rollup.window_from.to_rfc3339();
    let window_to_iso = rollup.window_to.to_rfc3339();
    let generated_at_iso = rollup.generated_at.to_rfc3339();

    let trading_perf_raw = json!({
        "snapshotId": format!("src:exec-rollup:{digest_prefix}"),
        "title": format!(
            "Execution quality rollup {} ({})",
            rollup.strategy_version_id,
            rollup.environment.as_str()
        ),
        "windowFrom": window_from_iso,
        "windowTo": window_to_iso,
        "return": rollup.mean_net_bps,
        "slippage": rollup.realized_half_spread_p50_bps,
        "dataTime": generated_at_iso,
        "source": source_ref,
    });
    let trading_performance_snapshot = normalize_pipeline_record(
        DomainName::Trading,
        "TradingPerformanceSnapshot",
        &trading_perf_raw,
    )?;

    let sc = &rollup.selectivity_counters;
    let return_summary = format!(
        "mean_net_bps={:.4} trades={} tp={} sl={} ttl={}",
        rollup.mean_net_bps, rollup.trade_count, rollup.tp_hits, rollup.sl_hits, rollup.ttl_exits
    );
    let risk_summary = format!("max_drawdown_pct={:.4}", rollup.max_drawdown_pct);
    let volume_summary = match (&rollup.top_symbol, rollup.top_symbol_share_pct) {
        (Some(sym), Some(pct)) => format!(
            "trades={} top_symbol={}({:.2}%)",
            rollup.trade_count, sym, pct
        ),
        (Some(sym), None) => format!("trades={} top_symbol={}", rollup.trade_count, sym),
        _ => format!("trades={}", rollup.trade_count),
    };
    let cost_summary = format!(
        "half_spread_p50_bps={:.4} half_spread_p90_bps={:.4}",
        rollup.realized_half_spread_p50_bps, rollup.realized_half_spread_p90_bps
    );
    let mut exec_quality = format!(
        "sv={} acct={} venue={} env={} post_only_reject={} cancel_race_fill={} partial_fill={} burst_latency={} missed_touch_queue={} digest={}",
        rollup.strategy_version_id,
        rollup.account_id,
        rollup.venue_id,
        rollup.environment.as_str(),
        sc.post_only_reject_count,
        sc.cancel_race_fill_count,
        sc.partial_fill_count,
        sc.burst_latency_applied_count,
        sc.missed_touch_queue_count,
        rollup.payload_digest,
    );
    if let Some(gap) = rollup.fill_selectivity_gap_bps {
        exec_quality.push_str(&format!(" fill_selectivity_gap_bps={gap:.4}"));
    }
    if let Some(ref table_ref) = rollup.questdb_table_ref {
        exec_quality.push_str(&format!(" questdb={table_ref}"));
    }
    if let Some(ref markouts) = rollup.fill_markouts_bps {
        exec_quality.push_str(&format!(
            " markout_bps=[0s:{},1s:{},2s:{},4s:{},8s:{},16s:{},n={}]",
            markouts.h0s,
            markouts.h1s,
            markouts.h2s,
            markouts.h4s,
            markouts.h8s,
            markouts.h16s,
            markouts.sample_count,
        ));
    }
    if let Some(ref checks) = rollup.onchain_state_checks {
        exec_quality.push_str(&format!(" onchain_checks={}", checks.len()));
    }

    let mut perf_obs_raw = json!({
        "observationId": format!("src:perf-obs:{digest_prefix}"),
        "title": format!(
            "Performance observation {} ({})",
            rollup.strategy_version_id,
            rollup.environment.as_str()
        ),
        "windowFrom": window_from_iso,
        "windowTo": window_to_iso,
        "returnSummary": return_summary,
        "riskSummary": risk_summary,
        "volumeSummary": volume_summary,
        "costSummary": cost_summary,
        "executionQuality": exec_quality,
        "source": source_ref,
        "strategyVersionRef": rollup.strategy_version_id,
        "environment": rollup.environment.as_str(),
        "tradeCount": rollup.trade_count,
        "meanNetBps": rollup.mean_net_bps,
        "maxDrawdownPct": rollup.max_drawdown_pct,
        "selectivityCounters": rollup.selectivity_counters,
        "payloadDigest": rollup.payload_digest,
    });
    if let Some(ref markouts) = rollup.fill_markouts_bps {
        if let Some(obj) = perf_obs_raw.as_object_mut() {
            obj.insert(
                "fillMarkoutsBps".to_string(),
                serde_json::to_value(markouts)?,
            );
        }
    }
    if let Some(ref checks) = rollup.onchain_state_checks {
        if let Some(obj) = perf_obs_raw.as_object_mut() {
            obj.insert(
                "onchainStateChecks".to_string(),
                serde_json::to_value(checks)?,
            );
        }
    }
    let performance_observation = normalize_pipeline_record(
        DomainName::Strategy,
        "PerformanceObservation",
        &perf_obs_raw,
    )?;

    let execution_health_observation = if has_execution_health_anomaly(rollup) {
        let mut anomalies = Vec::new();
        for (name, count) in [
            ("post_only_reject_count", sc.post_only_reject_count),
            ("cancel_race_fill_count", sc.cancel_race_fill_count),
            (
                "burst_latency_applied_count",
                sc.burst_latency_applied_count,
            ),
            ("missed_touch_queue_count", sc.missed_touch_queue_count),
            (
                "missed_deep_wicks_count",
                rollup.missed_deep_wicks_count.unwrap_or(0),
            ),
            (
                "feed_cancel_all_triggers",
                rollup
                    .feed_validity_transitions
                    .map_or(0, |fvt| fvt.cancel_all_triggers),
            ),
            (
                "cancel_rejected_count",
                rollup
                    .oms_reject_escalation
                    .map_or(0, |oms| oms.cancel_rejected_count),
            ),
            (
                "pending_fill_transitions",
                rollup
                    .oms_reject_escalation
                    .map_or(0, |oms| oms.pending_fill_transitions),
            ),
            (
                "expected_reject_cooldowns",
                rollup
                    .oms_reject_escalation
                    .map_or(0, |oms| oms.expected_reject_cooldowns),
            ),
            (
                "fatal_reject_halts",
                rollup
                    .oms_reject_escalation
                    .map_or(0, |oms| oms.fatal_reject_halts),
            ),
            (
                "onchain_reorg_resync_count",
                rollup.onchain_state_checks.as_ref().map_or(0, |checks| {
                    checks
                        .iter()
                        .fold(0u64, |acc, c| acc.saturating_add(c.reorg_resync_count))
                }),
            ),
            (
                "onchain_window_drift_count",
                rollup.onchain_state_checks.as_ref().map_or(0, |checks| {
                    checks
                        .iter()
                        .fold(0u64, |acc, c| acc.saturating_add(c.window_drift_count))
                }),
            ),
            (
                "onchain_bloom_retry_timeouts",
                rollup.onchain_state_checks.as_ref().map_or(0, |checks| {
                    checks
                        .iter()
                        .fold(0u64, |acc, c| acc.saturating_add(c.bloom_retry_timeouts))
                }),
            ),
        ] {
            if count > 0 {
                anomalies.push(format!("{name}={count}"));
            }
        }
        let denom = rollup.trade_count.saturating_add(sc.post_only_reject_count);
        let rejection_rate = if denom > 0 {
            Some(sc.post_only_reject_count as f64 / denom as f64)
        } else {
            None
        };
        let exec_health_raw = json!({
            "observationId": format!("src:exec-health-rollup:{digest_prefix}"),
            "title": format!(
                "Execution health anomalies {} ({})",
                rollup.strategy_version_id,
                rollup.environment.as_str()
            ),
            "rejectionRate": rejection_rate,
            "orderAnomalies": anomalies.join(", "),
            "observedAt": generated_at_iso,
            "source": source_ref,
        });
        Some(normalize_pipeline_record(
            DomainName::Trading,
            "ExecutionHealthObservation",
            &exec_health_raw,
        )?)
    } else {
        None
    };

    Ok(ProjectedRollupRecords {
        trading_performance_snapshot,
        performance_observation,
        execution_health_observation,
    })
}

/// Projects and inserts one validated rollup into the `Trading` and `Strategy` domain manifests.
pub fn push_rollup_to_domains(
    rollup: &ExecutionQualityRollup,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) -> Result<(), SeamError> {
    let projected = project_rollup_to_domain_records(rollup)?;
    if let Some(trading) = domains.get_mut(&DomainName::Trading) {
        trading
            .records
            .entry("TradingPerformanceSnapshot".to_string())
            .or_default()
            .push(projected.trading_performance_snapshot);
        if let Some(health_obs) = projected.execution_health_observation {
            trading
                .records
                .entry("ExecutionHealthObservation".to_string())
                .or_default()
                .push(health_obs);
        }
    }
    if let Some(strategy) = domains.get_mut(&DomainName::Strategy) {
        strategy
            .records
            .entry("PerformanceObservation".to_string())
            .or_default()
            .push(projected.performance_observation);
    }
    Ok(())
}

/// Deterministic safe filename (`<slug>.rollup.v1.json`) for one validated rollup artifact.
pub fn rollup_artifact_filename(rollup: &ExecutionQualityRollup) -> String {
    let sv_slug = sanitize_filename_slug(&rollup.strategy_version_id);
    let epoch = rollup.window_to.timestamp();
    let digest_prefix: String = rollup.payload_digest.chars().take(12).collect();
    format!("{sv_slug}-{epoch}-{digest_prefix}.rollup.v1.json")
}

fn sanitize_filename_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "rollup".to_string()
    } else if trimmed.len() > 64 {
        trimmed[..64].trim_end_matches('-').to_string()
    } else {
        trimmed.to_string()
    }
}

/// Configuration for [`MondayV2RollupSink`].
#[derive(Debug, Clone)]
pub struct MondayV2RollupConfig {
    pub out_dir: PathBuf,
}

impl MondayV2RollupConfig {
    pub fn new(out_dir: impl Into<PathBuf>) -> Self {
        Self {
            out_dir: out_dir.into(),
        }
    }
}

/// Cold telemetry sink writing validated `monday.execution_quality_rollup.v1` JSON artifacts
/// atomically to `<out_dir>/rollups/<slug>.rollup.v1.json` for `monday-export-manifests`.
pub struct MondayV2RollupSink {
    config: MondayV2RollupConfig,
}

impl MondayV2RollupSink {
    pub fn new(config: MondayV2RollupConfig) -> Result<Self, SeamError> {
        if config.out_dir.as_os_str().is_empty() {
            return Err(SeamError::Validation(
                "MondayV2RollupConfig.out_dir cannot be empty".to_string(),
            ));
        }
        Ok(Self { config })
    }

    /// Directory where validated `.rollup.v1.json` artifacts are persisted (`<out_dir>/rollups`).
    pub fn rollups_dir(&self) -> PathBuf {
        self.config.out_dir.join("rollups")
    }
}

impl ColdTelemetrySink for MondayV2RollupSink {
    fn name(&self) -> &'static str {
        "monday-v2-rollup"
    }

    fn emit_batch<'a>(&'a self, records: &'a [ColdTelemetryRecord]) -> SinkFuture<'a> {
        Box::pin(async move {
            // Fail-closed: validate, secret-check, and dry-project every rollup before writing disk.
            let mut staged: Vec<(String, Vec<u8>, String)> = Vec::new();
            let mut skipped_records = 0;

            for record in records {
                let ColdTelemetryRecord::Rollup(rollup) = record else {
                    skipped_records += 1;
                    continue;
                };
                // Validates schema + digest, enforces assert_no_secrets, and verifies MondayV2
                // single-writer normalization before any artifact hits disk.
                let _ = project_rollup_to_domain_records(rollup)?;
                let filename = rollup_artifact_filename(rollup);
                let mut bytes = serde_json::to_vec_pretty(rollup.as_ref())?;
                bytes.push(b'\n');
                staged.push((filename, bytes, rollup.payload_digest.clone()));
            }

            if staged.is_empty() {
                return Ok(SinkReceipt {
                    sink_name: self.name().to_string(),
                    accepted_records: 0,
                    skipped_records,
                    batches_flushed: 0,
                    bytes_written: 0,
                    artifact_paths: Vec::new(),
                    payload_digests: Vec::new(),
                });
            }

            let rollups_dir = self.rollups_dir();
            ensure_real_directory(&rollups_dir)?;
            let write_policy = WritePolicy::default()
                .with_mode(0o644)
                .with_create_parent(true)
                .with_sync_parent(true);

            let mut bytes_written = 0;
            let mut artifact_paths = Vec::with_capacity(staged.len());
            let mut payload_digests = Vec::with_capacity(staged.len());

            for (filename, bytes, digest) in staged {
                let target = rollups_dir.join(&filename);
                write_atomic_replace(&target, &bytes, write_policy)?;
                bytes_written += bytes.len();
                artifact_paths.push(target.display().to_string());
                payload_digests.push(digest);
            }

            Ok(SinkReceipt {
                sink_name: self.name().to_string(),
                accepted_records: artifact_paths.len(),
                skipped_records,
                batches_flushed: 1,
                bytes_written,
                artifact_paths,
                payload_digests,
            })
        })
    }
}

/// Read-only directory ingester called by `monday-export-manifests --execution-rollups-dir`.
pub(crate) fn ingest_execution_rollups_dir(
    dir: &Path,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) {
    let affected = [DomainName::Trading, DomainName::Strategy];
    let canonical = match std::fs::canonicalize(dir) {
        Ok(c) => c,
        Err(error) => {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("execution-rollups-dir unreadable: {error}"),
            );
            return;
        }
    };
    let bound = match open_bound_dir(&canonical) {
        Ok(b) => b,
        Err(error) => {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("execution-rollups-dir unsafe: {error}"),
            );
            return;
        }
    };
    let mut names = Vec::new();
    let entries = match std::fs::read_dir(&canonical) {
        Ok(e) => e,
        Err(error) => {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("execution-rollups-dir listing failed: {error}"),
            );
            return;
        }
    };
    for entry in entries {
        match entry {
            Ok(e) => {
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.starts_with('.') && name.ends_with(".json") {
                    names.push(name);
                }
            }
            Err(error) => {
                mark_domains_incomplete(
                    domains,
                    &affected,
                    &format!("execution-rollups-dir iteration failed: {error}"),
                );
                return;
            }
        }
    }
    names.sort();

    for name in names {
        let (bytes, _) = match read_regular_at(&bound, OsStr::new(&name), MAX_INPUT_FILE_BYTES) {
            Ok(data) => data,
            Err(error) => {
                mark_domains_incomplete(
                    domains,
                    &affected,
                    &format!("execution rollup '{name}' rejected: {error}"),
                );
                continue;
            }
        };
        let raw_val: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(error) => {
                mark_domains_incomplete(
                    domains,
                    &affected,
                    &format!("execution rollup '{name}' is invalid JSON: {error}"),
                );
                continue;
            }
        };
        if let Err(error) = reject_raw_holdout_fields(&raw_val, &name) {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("execution rollup '{name}': {error}"),
            );
            continue;
        }
        let rollup: ExecutionQualityRollup = match serde_json::from_value(raw_val) {
            Ok(r) => r,
            Err(error) => {
                mark_domains_incomplete(
                    domains,
                    &affected,
                    &format!("execution rollup '{name}' schema mismatch: {error}"),
                );
                continue;
            }
        };
        if let Err(error) = push_rollup_to_domains(&rollup, domains) {
            mark_domains_incomplete(
                domains,
                &affected,
                &format!("execution rollup '{name}' rejected: {error}"),
            );
        }
    }
}

#[cfg(test)]
#[path = "monday_v2_rollup_tests.rs"]
mod tests;
