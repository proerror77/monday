//! Read-only directory ingesters for collector receipts, host health probes, and research metadata.

use super::MAX_INPUT_FILE_BYTES;
use crate::redact::{redact_all_ips, redact_text};
use crate::seam_schema::{
    is_sha256_hex, reject_raw_holdout_fields, sanitize_key_fragment, DomainManifest, DomainName,
};
use crate::SeamError;
use chrono::{DateTime, Utc};
use hft_fs_safety::{open_bound_dir, read_regular_at, sha256_bytes};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CollectorManifestFile {
    #[serde(default)]
    dataset_id: Option<String>,
    #[serde(default)]
    snapshot_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    venue: Option<String>,
    #[serde(default)]
    asset_class: Option<String>,
    #[serde(default)]
    granularity: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    hash: Option<String>,
    #[serde(default)]
    as_of: Option<DateTime<Utc>>,
    #[serde(default)]
    completeness: Option<String>,
    #[serde(default)]
    duplicates: Option<u64>,
    #[serde(default)]
    missing: Option<u64>,
    #[serde(default)]
    out_of_order: Option<u64>,
    #[serde(default)]
    result: Option<String>,
}

fn list_sorted_entries(dir: &Path) -> Result<Vec<String>, SeamError> {
    let mut names = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|error| {
        SeamError::Io(format!("read directory {}: {error}", dir.display()))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            SeamError::Io(format!("iterate directory {}: {error}", dir.display()))
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        names.push(name);
    }
    names.sort();
    Ok(names)
}

pub(crate) fn ingest_collector_receipts_dir(
    dir: &Path,
    generated_at: DateTime<Utc>,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) {
    let Some(data_manifest) = domains.get_mut(&DomainName::Data) else {
        return;
    };
    let canonical = match std::fs::canonicalize(dir) {
        Ok(c) => c,
        Err(error) => {
            data_manifest.mark_incomplete(format!("collector-receipts-dir unreadable: {error}"));
            return;
        }
    };
    let bound = match open_bound_dir(&canonical) {
        Ok(b) => b,
        Err(error) => {
            data_manifest.mark_incomplete(format!("collector-receipts-dir unsafe: {error}"));
            return;
        }
    };
    let names = match list_sorted_entries(&canonical) {
        Ok(n) => n,
        Err(error) => {
            data_manifest.mark_incomplete(format!("collector-receipts-dir listing failed: {error}"));
            return;
        }
    };

    for name in names {
        let (bytes, _) = match read_regular_at(&bound, OsStr::new(&name), MAX_INPUT_FILE_BYTES) {
            Ok(data) => data,
            Err(error) => {
                data_manifest.mark_incomplete(format!(
                    "collector receipt '{name}' rejected: {error}"
                ));
                continue;
            }
        };

        if name.ends_with(".sha256") {
            let text = match std::str::from_utf8(&bytes) {
                Ok(t) => t,
                Err(error) => {
                    data_manifest.mark_incomplete(format!(
                        "collector checksum '{name}' is not UTF-8: {error}"
                    ));
                    continue;
                }
            };
            let mut valid_entries = Vec::new();
            let mut failed = false;
            for (idx, line) in text.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let mut parts = trimmed.split_whitespace();
                let Some(hash) = parts.next() else {
                    failed = true;
                    break;
                };
                let Some(file_label) = parts.next() else {
                    failed = true;
                    break;
                };
                if parts.next().is_some() || !is_sha256_hex(hash) {
                    data_manifest.mark_incomplete(format!(
                        "collector checksum '{name}' line {} is malformed",
                        idx + 1
                    ));
                    failed = true;
                    break;
                }
                valid_entries.push((hash.to_string(), file_label.to_string()));
            }
            if failed {
                continue;
            }
            let stem = sanitize_key_fragment(name.trim_end_matches(".sha256"));
            let dataset_id = format!("src:dataset:{stem}");
            if let Err(error) = data_manifest.push_record(
                DomainName::Data,
                "Dataset",
                json!({
                    "datasetId": dataset_id,
                    "title": format!("Collector dataset {stem}"),
                    "maintainer": "hft-collector",
                }),
            ) {
                data_manifest.mark_incomplete(format!("collector dataset '{name}': {error}"));
                continue;
            }
            for (hash, file_label) in valid_entries {
                let snap_slug = sanitize_key_fragment(&format!("{stem}:{file_label}"));
                if let Err(error) = data_manifest.push_record(
                    DomainName::Data,
                    "DatasetVersion",
                    json!({
                        "snapshotId": format!("src:dver:{snap_slug}"),
                        "title": format!("Collector artifact {file_label}"),
                        "datasetRef": dataset_id,
                        "asOf": generated_at.to_rfc3339(),
                        "version": &hash[..12],
                        "hash": hash,
                        "lineage": format!("collector-receipt:{name}"),
                    }),
                ) {
                    data_manifest.mark_incomplete(format!("collector version '{name}': {error}"));
                }
            }
        } else if name.ends_with(".json") {
            let raw_val: Value = match serde_json::from_slice(&bytes) {
                Ok(v) => v,
                Err(error) => {
                    data_manifest.mark_incomplete(format!(
                        "collector manifest '{name}' is invalid JSON: {error}"
                    ));
                    continue;
                }
            };
            if let Err(error) = reject_raw_holdout_fields(&raw_val, &name) {
                data_manifest.mark_incomplete(format!("collector manifest '{name}': {error}"));
                continue;
            }
            let parsed: CollectorManifestFile = match serde_json::from_value(raw_val) {
                Ok(p) => p,
                Err(error) => {
                    data_manifest.mark_incomplete(format!(
                        "collector manifest '{name}' schema mismatch: {error}"
                    ));
                    continue;
                }
            };
            let stem = sanitize_key_fragment(name.trim_end_matches(".json"));
            let dataset_id = parsed
                .dataset_id
                .map(|id| ensure_src_prefix(&id, "dataset"))
                .unwrap_or_else(|| format!("src:dataset:{stem}"));
            let snapshot_id = parsed
                .snapshot_id
                .map(|id| ensure_src_prefix(&id, "dver"))
                .unwrap_or_else(|| format!("src:dver:{stem}"));
            let hash = match parsed.hash {
                Some(h) if is_sha256_hex(&h) => h,
                Some(_) => {
                    data_manifest.mark_incomplete(format!(
                        "collector manifest '{name}' has invalid SHA-256 hash"
                    ));
                    continue;
                }
                None => sha256_bytes(&bytes),
            };
            let as_of = parsed.as_of.unwrap_or(generated_at).to_rfc3339();
            let title = parsed
                .title
                .unwrap_or_else(|| format!("Collector dataset {stem}"));
            if let Err(error) = data_manifest.push_record(
                DomainName::Data,
                "Dataset",
                json!({
                    "datasetId": dataset_id,
                    "title": title,
                    "assetClass": parsed.asset_class,
                    "venue": parsed.venue,
                    "granularity": parsed.granularity,
                    "maintainer": "hft-collector",
                }),
            ) {
                data_manifest.mark_incomplete(format!("collector dataset '{name}': {error}"));
                continue;
            }
            if let Err(error) = data_manifest.push_record(
                DomainName::Data,
                "DatasetVersion",
                json!({
                    "snapshotId": snapshot_id,
                    "title": format!("Snapshot {stem}"),
                    "datasetRef": dataset_id,
                    "asOf": as_of,
                    "version": parsed.version.unwrap_or_else(|| hash[..12].to_string()),
                    "hash": hash,
                    "lineage": format!("collector-manifest:{name}"),
                }),
            ) {
                data_manifest.mark_incomplete(format!("collector version '{name}': {error}"));
                continue;
            }
            if let Some(result) = parsed.result {
                if result != "pass" && result != "fail" {
                    data_manifest.mark_incomplete(format!(
                        "collector manifest '{name}' has invalid quality result '{result}'"
                    ));
                    continue;
                }
                if let Err(error) = data_manifest.push_record(
                    DomainName::Data,
                    "DataQualityReport",
                    json!({
                        "reportId": format!("src:dqr:{stem}"),
                        "title": format!("Quality report {stem}"),
                        "datasetVersionRef": snapshot_id,
                        "completeness": parsed.completeness,
                        "duplicates": parsed.duplicates,
                        "missing": parsed.missing,
                        "outOfOrder": parsed.out_of_order,
                        "result": result,
                    }),
                ) {
                    data_manifest.mark_incomplete(format!(
                        "collector quality report '{name}': {error}"
                    ));
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostHealthSnapshot {
    #[serde(default)]
    observation_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    resource_ref: Option<String>,
    status: String,
    #[serde(default)]
    observed_at: Option<DateTime<Utc>>,
    source: String,
    #[serde(default)]
    failure_reason: Option<String>,
    #[serde(default)]
    freshness_ttl: Option<u64>,
}

pub(crate) fn ingest_host_health_dir(
    dir: &Path,
    generated_at: DateTime<Utc>,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) {
    let Some(infra) = domains.get_mut(&DomainName::Infrastructure) else {
        return;
    };
    let canonical = match std::fs::canonicalize(dir) {
        Ok(c) => c,
        Err(error) => {
            infra.mark_incomplete(format!("host-health-dir unreadable: {error}"));
            return;
        }
    };
    let bound = match open_bound_dir(&canonical) {
        Ok(b) => b,
        Err(error) => {
            infra.mark_incomplete(format!("host-health-dir unsafe: {error}"));
            return;
        }
    };
    let names = match list_sorted_entries(&canonical) {
        Ok(n) => n,
        Err(error) => {
            infra.mark_incomplete(format!("host-health-dir listing failed: {error}"));
            return;
        }
    };

    for name in names {
        if !name.ends_with(".json") {
            continue;
        }
        let (bytes, _) = match read_regular_at(&bound, OsStr::new(&name), MAX_INPUT_FILE_BYTES) {
            Ok(data) => data,
            Err(error) => {
                infra.mark_incomplete(format!("host health file '{name}' rejected: {error}"));
                continue;
            }
        };
        let raw_val: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(error) => {
                infra.mark_incomplete(format!(
                    "host health file '{name}' is invalid JSON: {error}"
                ));
                continue;
            }
        };
        let parsed: HostHealthSnapshot = match serde_json::from_value(raw_val) {
            Ok(p) => p,
            Err(error) => {
                infra.mark_incomplete(format!(
                    "host health file '{name}' schema mismatch: {error}"
                ));
                continue;
            }
        };
        if !matches!(
            parsed.status.as_str(),
            "healthy" | "degraded" | "unhealthy" | "unreachable" | "unknown"
        ) {
            infra.mark_incomplete(format!(
                "host health file '{name}' has invalid status '{}'",
                redact_text(&parsed.status)
            ));
            continue;
        }
        let stem = sanitize_key_fragment(name.trim_end_matches(".json"));
        let obs_id = parsed
            .observation_id
            .map(|id| ensure_src_prefix(&id, "health"))
            .unwrap_or_else(|| format!("src:health:{stem}"));
        let title = redact_all_ips(
            parsed
                .title
                .as_deref()
                .unwrap_or(&format!("Host health observation {stem}")),
        );
        let source = redact_all_ips(&parsed.source);
        let failure_reason = parsed.failure_reason.as_deref().map(redact_all_ips);
        let observed_at = parsed.observed_at.unwrap_or(generated_at).to_rfc3339();
        if let Err(error) = infra.push_record(
            DomainName::Infrastructure,
            "ResourceHealthObservation",
            json!({
                "observationId": obs_id,
                "title": title,
                "resourceRef": parsed.resource_ref,
                "status": parsed.status,
                "observedAt": observed_at,
                "source": source,
                "failureReason": failure_reason,
                "freshnessTTL": parsed.freshness_ttl,
            }),
        ) {
            infra.mark_incomplete(format!("host health file '{name}' rejected: {error}"));
        }
    }
}

pub(crate) fn ingest_research_dir(dir: &Path, domains: &mut BTreeMap<DomainName, DomainManifest>) {
    let Some(research) = domains.get_mut(&DomainName::Research) else {
        return;
    };
    let canonical = match std::fs::canonicalize(dir) {
        Ok(c) => c,
        Err(error) => {
            research.mark_incomplete(format!("research-dir unreadable: {error}"));
            return;
        }
    };
    let bound = match open_bound_dir(&canonical) {
        Ok(b) => b,
        Err(error) => {
            research.mark_incomplete(format!("research-dir unsafe: {error}"));
            return;
        }
    };
    let names = match list_sorted_entries(&canonical) {
        Ok(n) => n,
        Err(error) => {
            research.mark_incomplete(format!("research-dir listing failed: {error}"));
            return;
        }
    };

    for name in names {
        if !name.ends_with(".json") {
            continue;
        }
        let (bytes, _) = match read_regular_at(&bound, OsStr::new(&name), MAX_INPUT_FILE_BYTES) {
            Ok(data) => data,
            Err(error) => {
                research.mark_incomplete(format!("research file '{name}' rejected: {error}"));
                continue;
            }
        };
        let raw: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(error) => {
                research.mark_incomplete(format!(
                    "research file '{name}' is invalid JSON: {error}"
                ));
                continue;
            }
        };
        if let Err(error) = reject_raw_holdout_fields(&raw, &name) {
            research.mark_incomplete(format!("research file '{name}': {error}"));
            continue;
        }
        let Some(records_obj) = raw.get("records").and_then(Value::as_object) else {
            research.mark_incomplete(format!(
                "research file '{name}' missing 'records' object"
            ));
            continue;
        };
        let mut staged = Vec::new();
        let mut file_ok = true;
        for (object_type, list_val) in records_obj {
            let Some(list) = list_val.as_array() else {
                research.mark_incomplete(format!(
                    "research file '{name}' section '{object_type}' must be an array"
                ));
                file_ok = false;
                break;
            };
            for item in list {
                match crate::seam_schema::normalize_pipeline_record(
                    DomainName::Research,
                    object_type,
                    item,
                ) {
                    Ok(norm) => staged.push((object_type.clone(), norm)),
                    Err(error) => {
                        research.mark_incomplete(format!(
                            "research file '{name}' {object_type} rejected: {error}"
                        ));
                        file_ok = false;
                        break;
                    }
                }
            }
            if !file_ok {
                break;
            }
        }
        if file_ok {
            for (object_type, norm) in staged {
                research.records.entry(object_type).or_default().push(norm);
            }
        }
    }
}

fn ensure_src_prefix(id: &str, kind: &str) -> String {
    let trimmed = id.trim();
    if trimmed.starts_with("src:")
        || trimmed.starts_with("sync:")
        || trimmed.starts_with("duckdb:")
        || trimmed.starts_with("mirror:")
    {
        trimmed.to_string()
    } else {
        format!("src:{kind}:{}", sanitize_key_fragment(trimmed))
    }
}
