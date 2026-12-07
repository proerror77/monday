//! `monday-foundry-seam/v1` manifest index and 7 Business Domain schemas matching
//! `monday-foundry-solution/solution-v2/resources/domains.mjs` and
//! `solution-v2/integrations/domain-collectors.mjs`.

use crate::redact::{assert_no_secrets, redact_text, sanitize_json_value};
use crate::SeamError;
use chrono::{DateTime, Utc};
use hft_fs_safety::{open_bound_dir, read_regular_at, sha256_bytes};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::Path;
use std::sync::OnceLock;

/// Canonical schema version verified by `verifyManifestIndex` in `domain-collectors.mjs`.
pub const MANIFEST_INDEX_SCHEMA_VERSION: &str = "monday-foundry-seam/v1";

/// Maximum manifest size accepted during bounded verification (32 MiB).
const MAX_MANIFEST_BYTES: u64 = 32 * 1024 * 1024;

/// Authoritative Business Domains fed by `monday-export-manifests`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DomainName {
    Research,
    Data,
    Strategy,
    Portfolio,
    Risk,
    Trading,
    Infrastructure,
}

impl DomainName {
    /// All 7 domains in MondayV2 declaration order (`DOMAIN_SOURCE_DOMAINS`).
    pub const ALL: [DomainName; 7] = [
        DomainName::Research,
        DomainName::Data,
        DomainName::Strategy,
        DomainName::Portfolio,
        DomainName::Risk,
        DomainName::Trading,
        DomainName::Infrastructure,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Research => "Research",
            Self::Data => "Data",
            Self::Strategy => "Strategy",
            Self::Portfolio => "Portfolio",
            Self::Risk => "Risk",
            Self::Trading => "Trading",
            Self::Infrastructure => "Infrastructure",
        }
    }

    pub const fn filename(self) -> &'static str {
        match self {
            Self::Research => "research.json",
            Self::Data => "data.json",
            Self::Strategy => "strategy.json",
            Self::Portfolio => "portfolio.json",
            Self::Risk => "risk.json",
            Self::Trading => "trading.json",
            Self::Infrastructure => "infrastructure.json",
        }
    }

    pub const fn source_name(self) -> &'static str {
        match self {
            Self::Research => "research-artifacts",
            Self::Data => "data-catalogue",
            Self::Strategy => "strategy-registry",
            Self::Portfolio => "portfolio-ledger",
            Self::Risk => "risk-engine",
            Self::Trading => "trading-ledger",
            Self::Infrastructure => "infrastructure-health",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "Research" => Some(Self::Research),
            "Data" => Some(Self::Data),
            "Strategy" => Some(Self::Strategy),
            "Portfolio" => Some(Self::Portfolio),
            "Risk" => Some(Self::Risk),
            "Trading" => Some(Self::Trading),
            "Infrastructure" => Some(Self::Infrastructure),
            _ => None,
        }
    }
}

/// Static specification of one of the 37 `*Source` object types in MondayV2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceTypeSpec {
    pub object_type: &'static str,
    pub domain: DomainName,
    pub primary_key: &'static str,
}

/// Exhaustive 37 `*Source` object types from `solution-v2/resources/domains.mjs`.
pub const DOMAIN_SOURCE_SPECS: &[SourceTypeSpec] = &[
    // Research (7)
    SourceTypeSpec { object_type: "Experiment", domain: DomainName::Research, primary_key: "experimentId" },
    SourceTypeSpec { object_type: "ExperimentRun", domain: DomainName::Research, primary_key: "runId" },
    SourceTypeSpec { object_type: "ResearchArtifact", domain: DomainName::Research, primary_key: "artifactId" },
    SourceTypeSpec { object_type: "BacktestReport", domain: DomainName::Research, primary_key: "reportId" },
    SourceTypeSpec { object_type: "Evidence", domain: DomainName::Research, primary_key: "evidenceId" },
    SourceTypeSpec { object_type: "Finding", domain: DomainName::Research, primary_key: "findingId" },
    SourceTypeSpec { object_type: "ResearchEvaluation", domain: DomainName::Research, primary_key: "evaluationId" },
    // Data (7)
    SourceTypeSpec { object_type: "DataSource", domain: DomainName::Data, primary_key: "dataSourceId" },
    SourceTypeSpec { object_type: "Dataset", domain: DomainName::Data, primary_key: "datasetId" },
    SourceTypeSpec { object_type: "DatasetVersion", domain: DomainName::Data, primary_key: "snapshotId" },
    SourceTypeSpec { object_type: "DataQualityReport", domain: DomainName::Data, primary_key: "reportId" },
    SourceTypeSpec { object_type: "DataUsagePolicy", domain: DomainName::Data, primary_key: "policyId" },
    SourceTypeSpec { object_type: "ValidationSplit", domain: DomainName::Data, primary_key: "splitId" },
    SourceTypeSpec { object_type: "DataExposureRecord", domain: DomainName::Data, primary_key: "exposureId" },
    // Strategy (5)
    SourceTypeSpec { object_type: "Strategy", domain: DomainName::Strategy, primary_key: "strategyId" },
    SourceTypeSpec { object_type: "StrategyVersion", domain: DomainName::Strategy, primary_key: "versionId" },
    SourceTypeSpec { object_type: "TrialDeployment", domain: DomainName::Strategy, primary_key: "trialId" },
    SourceTypeSpec { object_type: "PerformanceObservation", domain: DomainName::Strategy, primary_key: "observationId" },
    SourceTypeSpec { object_type: "TrialReport", domain: DomainName::Strategy, primary_key: "trialReportId" },
    // Portfolio (6)
    SourceTypeSpec { object_type: "Portfolio", domain: DomainName::Portfolio, primary_key: "portfolioId" },
    SourceTypeSpec { object_type: "TradingAccount", domain: DomainName::Portfolio, primary_key: "accountId" },
    SourceTypeSpec { object_type: "Position", domain: DomainName::Portfolio, primary_key: "positionId" },
    SourceTypeSpec { object_type: "Balance", domain: DomainName::Portfolio, primary_key: "balanceId" },
    SourceTypeSpec { object_type: "PortfolioSnapshot", domain: DomainName::Portfolio, primary_key: "snapshotId" },
    SourceTypeSpec { object_type: "CapitalAllocation", domain: DomainName::Portfolio, primary_key: "allocationId" },
    // Risk (4)
    SourceTypeSpec { object_type: "RiskPolicy", domain: DomainName::Risk, primary_key: "policyId" },
    SourceTypeSpec { object_type: "RiskLimit", domain: DomainName::Risk, primary_key: "limitId" },
    SourceTypeSpec { object_type: "RiskObservation", domain: DomainName::Risk, primary_key: "observationId" },
    SourceTypeSpec { object_type: "StressTestReport", domain: DomainName::Risk, primary_key: "reportId" },
    // Trading (7)
    SourceTypeSpec { object_type: "ExecutionVenue", domain: DomainName::Trading, primary_key: "venueId" },
    SourceTypeSpec { object_type: "Instrument", domain: DomainName::Trading, primary_key: "instrumentId" },
    SourceTypeSpec { object_type: "TradingRuntime", domain: DomainName::Trading, primary_key: "runtimeId" },
    SourceTypeSpec { object_type: "Order", domain: DomainName::Trading, primary_key: "orderId" },
    SourceTypeSpec { object_type: "Fill", domain: DomainName::Trading, primary_key: "fillId" },
    SourceTypeSpec { object_type: "TradingPerformanceSnapshot", domain: DomainName::Trading, primary_key: "snapshotId" },
    SourceTypeSpec { object_type: "ExecutionHealthObservation", domain: DomainName::Trading, primary_key: "observationId" },
    // Infrastructure (1 — 37th *Source)
    SourceTypeSpec { object_type: "ResourceHealthObservation", domain: DomainName::Infrastructure, primary_key: "observationId" },
];

/// Returns the V2 `*Source` metadata for `object_type`, if defined.
pub fn source_type_spec(object_type: &str) -> Option<SourceTypeSpec> {
    DOMAIN_SOURCE_SPECS
        .iter()
        .copied()
        .find(|spec| spec.object_type == object_type)
}

/// Returns all `*Source` object types owned by `domain`.
pub fn source_types_for_domain(domain: DomainName) -> Vec<SourceTypeSpec> {
    DOMAIN_SOURCE_SPECS
        .iter()
        .copied()
        .filter(|spec| spec.domain == domain)
        .collect()
}

fn governance_reserved_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:gov|claim|v1|auto-review|auto-risk|auto-infra):")
            .expect("valid governance reserved key regex")
    })
}

fn ontology_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:/-]{0,199}$").expect("valid ontology key regex")
    })
}

fn safe_manifest_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,120}\.json$")
            .expect("valid safe manifest filename regex")
    })
}

fn raw_holdout_field_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)^(raw[_-]?rows?|holdout[_-]?rows?|sealed[_-]?holdout[_-]?data|",
            r"orderbook[_-]?(?:rows|snapshots?)|market[_-]?ticks?|raw[_-]?ticks?|",
            r"raw[_-]?candles?|raw[_-]?bars?|feature[_-]?matrix|raw[_-]?holdout)$"
        ))
        .expect("valid raw holdout field regex")
    })
}

/// Validates that `value` is a 64-character lowercase hexadecimal SHA-256 string.
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Validates that `key` matches the MondayV2 key syntax.
pub fn is_valid_ontology_key(key: &str) -> bool {
    ontology_key_re().is_match(key)
}

/// Sanitizes a free-form identifier fragment into a valid MondayV2 key segment.
pub fn sanitize_key_fragment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/') {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "unknown".to_string()
    } else if trimmed.len() > 120 {
        trimmed[..120].to_string()
    } else {
        trimmed.to_string()
    }
}

/// Checks recursively that a record contains no raw holdout/tick/orderbook payload fields.
pub fn reject_raw_holdout_fields(value: &Value, context: &str) -> Result<(), SeamError> {
    match value {
        Value::Object(map) => {
            for (key, val) in map {
                if raw_holdout_field_re().is_match(key) {
                    return Err(SeamError::Validation(format!(
                        "forbidden raw market/holdout payload field '{key}' in {context}"
                    )));
                }
                reject_raw_holdout_fields(val, context)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                reject_raw_holdout_fields(item, context)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Normalizes and validates one read-only `*Source` record against V2 single-writer,
/// primary-key, title, holdout-isolation, and secret-redaction rules.
pub fn normalize_pipeline_record(
    domain: DomainName,
    object_type: &str,
    raw: &Value,
) -> Result<Value, SeamError> {
    let Some(spec) = source_type_spec(object_type) else {
        return Err(SeamError::Schema(format!(
            "unknown *Source object type: {object_type}"
        )));
    };
    if spec.domain != domain {
        return Err(SeamError::Schema(format!(
            "{object_type} belongs to domain {}, not {}",
            spec.domain.as_str(),
            domain.as_str()
        )));
    }
    if !raw.is_object() {
        return Err(SeamError::Schema(format!(
            "{object_type} record must be a JSON object"
        )));
    }
    reject_raw_holdout_fields(raw, object_type)?;
    let sanitized = sanitize_json_value(raw);
    let obj = sanitized
        .as_object()
        .ok_or_else(|| SeamError::Schema(format!("{object_type} record must be a JSON object")))?;

    let primary_key = obj
        .get(spec.primary_key)
        .and_then(Value::as_str)
        .ok_or_else(|| {
            SeamError::Schema(format!(
                "{object_type} record is missing required primary key '{}'",
                spec.primary_key
            ))
        })?;
    if !is_valid_ontology_key(primary_key) {
        return Err(SeamError::Schema(format!(
            "{object_type} primary key '{}' violates MondayV2 key syntax",
            redact_text(primary_key)
        )));
    }
    if governance_reserved_key_re().is_match(primary_key) {
        return Err(SeamError::SingleWriterViolation(format!(
            "{object_type} key '{}' is in a governance-reserved namespace",
            redact_text(primary_key)
        )));
    }
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            SeamError::Schema(format!("{object_type} record is missing required 'title'"))
        })?;
    if title.len() > 4000 {
        return Err(SeamError::Schema(format!(
            "{object_type} title exceeds maximum 4000 characters"
        )));
    }

    if object_type == "ValidationSplit" {
        if let Some(rule_str) = obj.get("rule").and_then(Value::as_str) {
            let trimmed = rule_str.trim();
            if trimmed.starts_with('{') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    let is_holdout_claim =
                        parsed.get("kind").and_then(Value::as_str) == Some("holdout_claim")
                            || parsed.get("v1Type").and_then(Value::as_str)
                                == Some("HoldoutClaim");
                    if is_holdout_claim {
                        return Err(SeamError::SingleWriterViolation(format!(
                            "ValidationSplit '{}' declares a governance holdout_claim",
                            redact_text(primary_key)
                        )));
                    }
                }
            }
        }
    }

    assert_no_secrets(&sanitized, object_type)?;
    Ok(sanitized)
}

/// Per-domain manifest JSON (`<domain>.json`) matching `domain-collectors.mjs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainManifest {
    pub scope: String,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    pub records: BTreeMap<String, Vec<Value>>,
}

impl DomainManifest {
    pub fn new(scope: impl Into<String>) -> Self {
        Self {
            scope: redact_text(&scope.into()),
            complete: true,
            errors: Vec::new(),
            records: BTreeMap::new(),
        }
    }

    /// Marks this domain manifest incomplete with a redacted error reason.
    pub fn mark_incomplete(&mut self, error: impl AsRef<str>) {
        self.complete = false;
        self.errors.push(redact_text(error.as_ref()));
    }

    /// Computes total records across all object-type arrays, matching `manifestStats`.
    pub fn record_count(&self) -> usize {
        self.records.values().map(Vec::len).sum()
    }

    /// Effective completeness matching `manifestStats` in `domain-collectors.mjs`.
    pub fn effective_complete(&self) -> bool {
        self.complete && self.errors.is_empty()
    }

    /// Inserts a record after full V2 normalization & single-writer verification.
    pub fn push_record(
        &mut self,
        domain: DomainName,
        object_type: &str,
        raw: Value,
    ) -> Result<(), SeamError> {
        let normalized = normalize_pipeline_record(domain, object_type, &raw)?;
        self.records
            .entry(object_type.to_string())
            .or_default()
            .push(normalized);
        Ok(())
    }

    /// Deduplicates records by `(object_type, primary_key)` and sorts deterministically.
    pub fn finalize_records(&mut self, domain: DomainName) -> Result<(), SeamError> {
        for (object_type, list) in &mut self.records {
            let Some(spec) = source_type_spec(object_type) else {
                return Err(SeamError::Schema(format!(
                    "unknown object type {object_type} in domain {}",
                    domain.as_str()
                )));
            };
            let mut by_key: BTreeMap<String, (String, Value)> = BTreeMap::new();
            for item in std::mem::take(list) {
                let key = item
                    .get(spec.primary_key)
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        SeamError::Schema(format!(
                            "{object_type} record missing primary key {}",
                            spec.primary_key
                        ))
                    })?
                    .to_string();
                let digest = sha256_bytes(&serde_json::to_vec(&item)?);
                if let Some((prev_digest, _)) = by_key.get(&key) {
                    if prev_digest != &digest {
                        return Err(SeamError::Schema(format!(
                            "conflicting duplicate records for {object_type} {key}"
                        )));
                    }
                    continue;
                }
                by_key.insert(key, (digest, item));
            }
            *list = by_key.into_values().map(|(_, v)| v).collect();
        }
        self.records.retain(|_, list| !list.is_empty());
        if !self.errors.is_empty() {
            self.complete = false;
        }
        Ok(())
    }
}

/// Entry inside `manifest-index.json` matching `verifyManifestIndex` in `domain-collectors.mjs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainIndexEntry {
    pub file: String,
    pub sha256: String,
    pub record_count: usize,
    pub complete: bool,
}

/// Root `manifest-index.json` for `monday-foundry-seam/v1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestIndex {
    pub schema_version: String,
    pub generated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monday_commit: Option<String>,
    pub domains: BTreeMap<String, DomainIndexEntry>,
}

/// Verifies an exported `monday-foundry-seam/v1` directory using the same fail-closed
/// checks as `verifyManifestIndex` in `domain-collectors.mjs`:
/// - Symlink confinement via `open_bound_dir` + `read_regular_at`
/// - `schemaVersion == "monday-foundry-seam/v1"`
/// - Exact 64-hex SHA-256 digest of every listed domain manifest's raw bytes
/// - Matching `recordCount` and `complete` flags
/// - Secret redaction and single-writer validation of every record
pub fn verify_manifest_bundle(dir: &Path) -> Result<ManifestIndex, SeamError> {
    let canonical = std::fs::canonicalize(dir).map_err(|error| {
        SeamError::Io(format!(
            "canonicalize manifest dir {}: {error}",
            dir.display()
        ))
    })?;
    let bound_dir = open_bound_dir(&canonical)?;
    let (index_bytes, _) =
        read_regular_at(&bound_dir, OsStr::new("manifest-index.json"), MAX_MANIFEST_BYTES)?;
    let index: ManifestIndex = serde_json::from_slice(&index_bytes)?;

    if index.schema_version != MANIFEST_INDEX_SCHEMA_VERSION {
        return Err(SeamError::Schema(format!(
            "unsupported schemaVersion '{}'; expected '{MANIFEST_INDEX_SCHEMA_VERSION}'",
            redact_text(&index.schema_version)
        )));
    }
    if index.domains.is_empty() {
        return Err(SeamError::Schema(
            "manifest-index.json must declare at least one domain entry".to_string(),
        ));
    }

    let mut seen_files = BTreeSet::new();
    for (domain_key, entry) in &index.domains {
        let Some(domain) = DomainName::parse(domain_key) else {
            return Err(SeamError::Schema(format!(
                "manifest-index.json lists unknown Business Domain '{}'",
                redact_text(domain_key)
            )));
        };
        if !safe_manifest_file_re().is_match(&entry.file) {
            return Err(SeamError::Schema(format!(
                "unsafe manifest filename '{}' for {}",
                redact_text(&entry.file),
                domain.as_str()
            )));
        }
        if !seen_files.insert(entry.file.clone()) {
            return Err(SeamError::Schema(format!(
                "duplicate manifest filename '{}' in manifest-index.json",
                entry.file
            )));
        }
        if !is_sha256_hex(&entry.sha256) {
            return Err(SeamError::Schema(format!(
                "invalid sha256 digest for domain {}",
                domain.as_str()
            )));
        }
        let (bytes, _) =
            read_regular_at(&bound_dir, OsStr::new(&entry.file), MAX_MANIFEST_BYTES)?;
        let actual_sha = sha256_bytes(&bytes);
        if actual_sha != entry.sha256 {
            return Err(SeamError::Schema(format!(
                "SHA-256 mismatch for {} ({}): expected {}, got {actual_sha}",
                domain.as_str(),
                entry.file,
                entry.sha256
            )));
        }
        let manifest: DomainManifest = serde_json::from_slice(&bytes)?;
        let raw_value: Value = serde_json::from_slice(&bytes)?;
        assert_no_secrets(&raw_value, domain.as_str())?;

        if manifest.record_count() != entry.record_count {
            return Err(SeamError::Schema(format!(
                "recordCount mismatch for {}: expected {}, got {}",
                domain.as_str(),
                entry.record_count,
                manifest.record_count()
            )));
        }
        if manifest.effective_complete() != entry.complete {
            return Err(SeamError::Schema(format!(
                "complete flag mismatch for {}: expected {}, got {}",
                domain.as_str(),
                entry.complete,
                manifest.effective_complete()
            )));
        }
        for (object_type, records) in &manifest.records {
            for record in records {
                normalize_pipeline_record(domain, object_type, record)?;
            }
        }
    }

    Ok(index)
}
