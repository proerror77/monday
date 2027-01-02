//! Validate frozen cold rollups before either writing an artifact or projecting V3 telemetry.

#![forbid(unsafe_code)]

use crate::exporter::{source_slug, MAX_INPUT_FILE_BYTES};
use crate::redact::{assert_no_secrets, redact_text};
use crate::seam_schema::{
    normalize_pipeline_record, reject_raw_holdout_fields, DomainManifest, DomainName,
};
use crate::telemetry::{ColdTelemetryRecord, ColdTelemetrySink, SinkFuture, SinkReceipt};
use crate::SeamError;
use hft_fs_safety::{ensure_real_directory, read_regular_at, write_atomic_replace, WritePolicy};
use hft_governance_contracts::cold_telemetry::ExecutionQualityRollup;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Redacts operator diagnostic notes prior to finalizing an [`ExecutionQualityRollup`].
pub fn sanitize_rollup_notes(notes: &str) -> String {
    redact_text(notes)
}

/// Map one validated rollup using the field names in solution-v3/integrations/seam-v3.mjs.
pub fn project_execution_telemetry(rollup: &ExecutionQualityRollup) -> Result<Value, SeamError> {
    rollup.validate()?;
    assert_no_secrets(&serde_json::to_value(rollup)?, "execution_quality_rollup")?;
    let mandate = format!("src:mandate:{}", source_slug(&rollup.strategy_version_id));
    let counters = &rollup.selectivity_counters;
    let mut record = json!({
        "telemetryId": format!("rollup:{}:{}", source_slug(&mandate), &rollup.payload_digest[..16]),
        "title": format!("Execution quality {} ({})", rollup.strategy_version_id, rollup.environment),
        "mandateRef": mandate,
        "environment": rollup.environment,
        "windowFrom": rollup.window_from,
        "windowTo": rollup.window_to,
        "knownAt": rollup.generated_at,
        "sourceSystem": "monday-cold-telemetry",
        "evidenceDigest": rollup.payload_digest,
        "performance": {
            "tradeCount": rollup.trade_count,
            "meanNetBps": rollup.mean_net_bps,
            "netReturnBps": rollup.mean_net_bps,
            "maxDrawdownPct": rollup.max_drawdown_pct,
            "realizedHalfSpreadP50Bps": rollup.realized_half_spread_p50_bps,
            "realizedHalfSpreadP90Bps": rollup.realized_half_spread_p90_bps,
        },
        "selectivity": {
            "evaluatedArmedSignals": rollup.evaluated_armed_signals.unwrap_or_default(),
            "submittedOrders": rollup.trade_count,
            "filledOrders": rollup.trade_count,
            "missedDeepWicksCount": rollup.missed_deep_wicks_count.unwrap_or(counters.missed_touch_queue_count),
            "cancelRaceFillCount": counters.cancel_race_fill_count,
            "fillSelectivityGapBps": rollup.fill_selectivity_gap_bps,
        },
    });
    if let Some(m) = &rollup.fill_markouts_bps {
        record["markouts"] = json!({
            "sampleCount": m.sample_count,
            "markout0sBps": m.h0s,
            "markout1sBps": m.h1s,
            "markout2sBps": m.h2s,
            "markout4sBps": m.h4s,
            "markout8sBps": m.h8s,
            "markout16sBps": m.h16s,
        });
    }
    if rollup.feed_validity_transitions.is_some()
        || rollup.oms_reject_escalation.is_some()
        || rollup.onchain_state_checks.is_some()
    {
        let feed = rollup.feed_validity_transitions.unwrap_or_default();
        let oms = rollup.oms_reject_escalation.unwrap_or_default();
        let reorgs = rollup
            .onchain_state_checks
            .iter()
            .flatten()
            .try_fold(0u64, |total, c| total.checked_add(c.reorg_resync_count))
            .ok_or_else(|| SeamError::Schema("onchain reorg count overflow".into()))?;
        record["feedHealth"] = json!({
            "staleTransitions": feed.stale_count,
            "crossedTransitions": feed.crossed_count,
            "cancelAllTriggers": feed.cancel_all_triggers,
            "omsExpectedRejects": oms.expected_reject_cooldowns,
            "omsFatalRejects": oms.fatal_reject_halts,
            "onchainReorgCount": reorgs,
        });
    }
    normalize_pipeline_record(DomainName::Trading, "ExecutionTelemetry", &record)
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

/// Configuration for [`RollupSink`].
#[derive(Debug, Clone)]
pub struct RollupConfig {
    pub out_dir: PathBuf,
}

impl RollupConfig {
    pub fn new(out_dir: impl Into<PathBuf>) -> Self {
        Self {
            out_dir: out_dir.into(),
        }
    }
}

/// Cold telemetry sink writing validated `monday.execution_quality_rollup.v1` JSON artifacts
/// atomically to `<out_dir>/rollups/<slug>.rollup.v1.json` for `monday-export-manifests`.
pub struct RollupSink {
    config: RollupConfig,
}

impl RollupSink {
    pub fn new(config: RollupConfig) -> Result<Self, SeamError> {
        if config.out_dir.as_os_str().is_empty() {
            return Err(SeamError::Validation(
                "RollupConfig.out_dir cannot be empty".to_string(),
            ));
        }
        Ok(Self { config })
    }

    /// Directory where validated `.rollup.v1.json` artifacts are persisted (`<out_dir>/rollups`).
    pub fn rollups_dir(&self) -> PathBuf {
        self.config.out_dir.join("rollups")
    }
}

impl ColdTelemetrySink for RollupSink {
    fn name(&self) -> &'static str {
        "monday-v3-rollup"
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
                // Validates schema + digest, enforces assert_no_secrets, and verifies MondayV3
                // single-writer normalization before any artifact hits disk.
                let _ = project_execution_telemetry(rollup)?;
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
    let trading = domains
        .get_mut(&DomainName::Trading)
        .expect("Trading domain");
    if let Err(error) = read_rollups(dir, trading) {
        trading.mark_incomplete(format!("execution rollup rejected: {error}"));
    }
}

fn read_rollups(dir: &Path, trading: &mut DomainManifest) -> Result<(), SeamError> {
    let (bound, files) = crate::exporter::json_files(dir)?;
    for file in files {
        let (bytes, _) = read_regular_at(&bound, &file, MAX_INPUT_FILE_BYTES)?;
        let raw: Value = serde_json::from_slice(&bytes)?;
        reject_raw_holdout_fields(&raw, "execution rollup")?;
        let rollup = serde_json::from_value(raw)?;
        let row = project_execution_telemetry(&rollup)?;
        trading
            .records
            .entry("ExecutionTelemetry".into())
            .or_default()
            .push(row);
    }
    Ok(())
}

#[cfg(test)]
#[path = "rollup_tests.rs"]
mod tests;
