//! Historical read-only CEX replay snapshot and dataset manifest contracts (`V1..V4`).
//!
//! Active Campaign writers emit `CexReplaySnapshotV5` and `CexReplayDatasetManifestV5`.
//! These schemas remain strictly for immutable ledger and forensic evidence readback.

use crate::{
    pit_series_covers, snapshot_sha256, valid_cex_symbol, valid_evidence_set, valid_sha256,
    validate_snapshot_core, CexArtifactTripletV2, CexInstrumentRulesV2, CexPitSeriesEvidenceV2,
    SnapshotCoreValidation,
    CexReplaySegmentIdentity, ManifestError, CEX_MODALITY_AGGREGATE_TRADE, CEX_MODALITY_LOB,
    CEX_REPLAY_DATASET_KIND,
};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const CEX_REPLAY_SNAPSHOT_SCHEMA_V1: &str = "cex-replay-snapshot-v1";
pub const CEX_REPLAY_SNAPSHOT_SCHEMA_V2: &str = "cex-replay-snapshot-v2";
pub const CEX_REPLAY_SNAPSHOT_SCHEMA_V3: &str = "cex-replay-snapshot-v3";
pub const CEX_REPLAY_SNAPSHOT_SCHEMA_V4: &str = "cex-replay-snapshot-v4";
pub const CEX_REPLAY_DATASET_SCHEMA_V1: &str = "cex-replay-feature-dataset-v1";
pub const CEX_REPLAY_DATASET_SCHEMA_V2: &str = "cex-replay-feature-dataset-v2";
pub const CEX_REPLAY_DATASET_SCHEMA_V3: &str = "cex-replay-feature-dataset-v3";
pub const CEX_REPLAY_DATASET_SCHEMA_V4: &str = "cex-replay-feature-dataset-v4";
pub const BINANCE_LOB_PIT_MATERIALIZATION_SCHEMA_V2: &str = "binance-lob-pit-v2";
pub const BINANCE_LOB_PIT_MATERIALIZATION_SCHEMA_V3: &str = "binance-lob-pit-v3";
pub const BINANCE_LOB_PIT_MATERIALIZATION_SCHEMA_V4: &str = "binance-lob-pit-v4";
pub const BINANCE_LOB_PIT_MATERIALIZATION_SCHEMA_V5: &str = "binance-lob-pit-v5";
pub const BINANCE_LOB_PIT_MATERIALIZATION_SCHEMA_V6: &str = "binance-lob-pit-v6";
pub const CEX_MODALITY_FUNDING: &str = "funding";
pub const CEX_MODALITY_OPEN_INTEREST: &str = "open_interest";

/// Historical CEX replay snapshot. Kept for read-only evidence decoding; new writers use V5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexReplaySnapshotV1 {
    pub schema_version: String,
    pub venue: String,
    pub instrument_type: String,
    pub symbol: String,
    pub replay_clock: String,
    pub required_modalities: BTreeSet<String>,
    pub source_segments: Vec<CexReplaySegmentIdentity>,
    pub first_event_time: DateTime<Utc>,
    pub last_event_time: DateTime<Utc>,
    pub feature_artifact_sha256: String,
    pub feature_availability_policy: String,
    pub bucket_ms: u64,
    pub label_horizon_buckets: usize,
    pub top_depth: usize,
}

impl CexReplaySnapshotV1 {
    pub fn validate(&self) -> Result<(), ManifestError> {
        let expected_modalities = BTreeSet::from([
            CEX_MODALITY_LOB.to_string(),
            CEX_MODALITY_AGGREGATE_TRADE.to_string(),
        ]);
        validate_snapshot_core(SnapshotCoreValidation {
            schema_version: &self.schema_version,
            expected_schema: CEX_REPLAY_SNAPSHOT_SCHEMA_V1,
            venue: &self.venue,
            instrument_type: &self.instrument_type,
            symbol: &self.symbol,
            replay_clock: &self.replay_clock,
            required_modalities: &self.required_modalities,
            expected_modalities: &expected_modalities,
            source_segments: &self.source_segments,
            first_event_time: self.first_event_time,
            last_event_time: self.last_event_time,
            feature_artifact_sha256: &self.feature_artifact_sha256,
            feature_availability_policy: &self.feature_availability_policy,
            bucket_ms: self.bucket_ms,
            label_horizon_buckets: self.label_horizon_buckets,
            top_depth: self.top_depth,
        })
    }

    pub fn sha256(&self) -> String {
        snapshot_sha256(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexFeeScheduleV2 {
    pub runtime_account_id: String,
    pub account_fingerprint: String,
    pub maker_buy_fee_bps: String,
    pub maker_sell_fee_bps: String,
    pub taker_buy_fee_bps: String,
    pub taker_sell_fee_bps: String,
    pub available_at: DateTime<Utc>,
    pub valid_through: DateTime<Utc>,
    pub evidence: Vec<CexArtifactTripletV2>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexDerivativesReferenceV2 {
    pub funding: CexPitSeriesEvidenceV2,
    pub open_interest: CexPitSeriesEvidenceV2,
    pub evaluation_funding_bps_per_bucket: String,
}

/// Historical snapshot with realized LiveSmall latency evidence. Read-only after V3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexLatencyCostV2 {
    pub method: String,
    pub venue: String,
    pub symbol: String,
    pub runtime_account_id: String,
    pub account_fingerprint: String,
    pub evidence: CexArtifactTripletV2,
    pub first_observed_at: DateTime<Utc>,
    pub last_observed_at: DateTime<Utc>,
    pub available_at: DateTime<Utc>,
    pub observations: u64,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub p50_cost_bps: String,
    pub p95_cost_bps: String,
    pub p99_cost_bps: String,
}

/// Historical CEX replay snapshot. Kept for immutable evidence readback; new writers use V5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexReplaySnapshotV2 {
    pub schema_version: String,
    pub venue: String,
    pub instrument_type: String,
    pub symbol: String,
    pub replay_clock: String,
    pub required_modalities: BTreeSet<String>,
    pub source_segments: Vec<CexReplaySegmentIdentity>,
    pub first_event_time: DateTime<Utc>,
    pub last_event_time: DateTime<Utc>,
    pub feature_artifact_sha256: String,
    pub feature_availability_policy: String,
    pub bucket_ms: u64,
    pub label_horizon_buckets: usize,
    pub top_depth: usize,
    pub instrument_rules: CexInstrumentRulesV2,
    pub fee_schedule: CexFeeScheduleV2,
    pub derivatives_reference: Option<CexDerivativesReferenceV2>,
    pub latency_cost: CexLatencyCostV2,
}

impl CexReplaySnapshotV2 {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if !valid_cex_symbol(&self.symbol) {
            return Err(ManifestError::InvalidCexReplaySnapshot(
                "symbol is not canonical",
            ));
        }
        let mut required = BTreeSet::from([
            CEX_MODALITY_LOB.to_string(),
            CEX_MODALITY_AGGREGATE_TRADE.to_string(),
        ]);
        if self.instrument_type == "usdm" {
            required.insert(CEX_MODALITY_FUNDING.to_string());
            required.insert(CEX_MODALITY_OPEN_INTEREST.to_string());
        }
        validate_snapshot_core(SnapshotCoreValidation {
            schema_version: &self.schema_version,
            expected_schema: CEX_REPLAY_SNAPSHOT_SCHEMA_V2,
            venue: &self.venue,
            instrument_type: &self.instrument_type,
            symbol: &self.symbol,
            replay_clock: &self.replay_clock,
            required_modalities: &self.required_modalities,
            expected_modalities: &required,
            source_segments: &self.source_segments,
            first_event_time: self.first_event_time,
            last_event_time: self.last_event_time,
            feature_artifact_sha256: &self.feature_artifact_sha256,
            feature_availability_policy: &self.feature_availability_policy,
            bucket_ms: self.bucket_ms,
            label_horizon_buckets: self.label_horizon_buckets,
            top_depth: self.top_depth,
        })?;
        let invalid = ManifestError::InvalidCexReplaySnapshot;
        let label_available_through = u64::try_from(self.label_horizon_buckets)
            .ok()
            .and_then(|horizon| self.bucket_ms.checked_mul(horizon))
            .and_then(|offset| i64::try_from(offset).ok())
            .and_then(chrono::TimeDelta::try_milliseconds)
            .and_then(|offset| self.last_event_time.checked_add_signed(offset))
            .ok_or_else(|| invalid("label availability time overflows"))?;
        self.instrument_rules.validate()?;
        if self.instrument_rules.available_at > self.first_event_time
            || self.instrument_rules.valid_through < label_available_through
            || !valid_runtime_account_id(&self.fee_schedule.runtime_account_id)
            || !valid_sha256(&self.fee_schedule.account_fingerprint)
            || !nonnegative_decimal(&self.fee_schedule.maker_buy_fee_bps)
            || !nonnegative_decimal(&self.fee_schedule.maker_sell_fee_bps)
            || !nonnegative_decimal(&self.fee_schedule.taker_buy_fee_bps)
            || !nonnegative_decimal(&self.fee_schedule.taker_sell_fee_bps)
            || !valid_evidence_set(&self.fee_schedule.evidence)
            || self.fee_schedule.available_at > self.first_event_time
            || self.fee_schedule.available_at > self.fee_schedule.valid_through
            || self.fee_schedule.valid_through < label_available_through
        {
            return Err(invalid("PIT rules or fee evidence is invalid"));
        }
        match (&self.instrument_type[..], &self.derivatives_reference) {
            ("usdm", Some(reference))
                if pit_series_covers(
                    &reference.funding,
                    self.first_event_time,
                    label_available_through,
                ) && pit_series_covers(
                    &reference.open_interest,
                    self.first_event_time,
                    label_available_through,
                ) && nonnegative_decimal(&reference.evaluation_funding_bps_per_bucket) => {}
            ("spot", None) => {}
            _ => return Err(invalid("derivatives reference evidence is invalid")),
        }
        if self.latency_cost.method != "verified_order_lifecycle_realized_slippage"
            || self.latency_cost.venue != self.venue
            || self.latency_cost.symbol != self.symbol
            || self.latency_cost.runtime_account_id != self.fee_schedule.runtime_account_id
            || self.latency_cost.account_fingerprint != self.fee_schedule.account_fingerprint
            || !self.latency_cost.evidence.valid()
            || self.latency_cost.first_observed_at > self.latency_cost.last_observed_at
            || self.latency_cost.last_observed_at > self.first_event_time
            || self.latency_cost.available_at < self.latency_cost.last_observed_at
            || self.latency_cost.available_at > self.first_event_time
            || self.latency_cost.observations == 0
            || self.latency_cost.p50_ns > self.latency_cost.p95_ns
            || self.latency_cost.p95_ns > self.latency_cost.p99_ns
            || !ordered_nonnegative_decimals([
                &self.latency_cost.p50_cost_bps,
                &self.latency_cost.p95_cost_bps,
                &self.latency_cost.p99_cost_bps,
            ])
            || (self.latency_cost.observations == 1
                && (self.latency_cost.p50_ns != self.latency_cost.p99_ns
                    || !equal_decimals(
                        &self.latency_cost.p50_cost_bps,
                        &self.latency_cost.p99_cost_bps,
                    )))
        {
            return Err(invalid("measured latency cost evidence is invalid"));
        }
        Ok(())
    }

    pub fn sha256(&self) -> String {
        snapshot_sha256(self)
    }
}

/// Historical account-bound snapshot. Kept for immutable evidence readback; new writers use V5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexReplaySnapshotV3 {
    pub schema_version: String,
    pub venue: String,
    pub instrument_type: String,
    pub symbol: String,
    pub replay_clock: String,
    pub required_modalities: BTreeSet<String>,
    pub source_segments: Vec<CexReplaySegmentIdentity>,
    pub first_event_time: DateTime<Utc>,
    pub last_event_time: DateTime<Utc>,
    pub feature_artifact_sha256: String,
    pub feature_availability_policy: String,
    pub bucket_ms: u64,
    pub label_horizon_buckets: usize,
    pub top_depth: usize,
    pub instrument_rules: CexInstrumentRulesV2,
    pub fee_schedule: CexFeeScheduleV2,
    pub derivatives_reference: Option<CexDerivativesReferenceV2>,
}

impl CexReplaySnapshotV3 {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if !valid_cex_symbol(&self.symbol) {
            return Err(ManifestError::InvalidCexReplaySnapshot(
                "symbol is not canonical",
            ));
        }
        let mut required = BTreeSet::from([
            CEX_MODALITY_LOB.to_string(),
            CEX_MODALITY_AGGREGATE_TRADE.to_string(),
        ]);
        if self.instrument_type == "usdm" {
            required.insert(CEX_MODALITY_FUNDING.to_string());
            required.insert(CEX_MODALITY_OPEN_INTEREST.to_string());
        }
        validate_snapshot_core(SnapshotCoreValidation {
            schema_version: &self.schema_version,
            expected_schema: CEX_REPLAY_SNAPSHOT_SCHEMA_V3,
            venue: &self.venue,
            instrument_type: &self.instrument_type,
            symbol: &self.symbol,
            replay_clock: &self.replay_clock,
            required_modalities: &self.required_modalities,
            expected_modalities: &required,
            source_segments: &self.source_segments,
            first_event_time: self.first_event_time,
            last_event_time: self.last_event_time,
            feature_artifact_sha256: &self.feature_artifact_sha256,
            feature_availability_policy: &self.feature_availability_policy,
            bucket_ms: self.bucket_ms,
            label_horizon_buckets: self.label_horizon_buckets,
            top_depth: self.top_depth,
        })?;
        let invalid = ManifestError::InvalidCexReplaySnapshot;
        let label_available_through = u64::try_from(self.label_horizon_buckets)
            .ok()
            .and_then(|horizon| self.bucket_ms.checked_mul(horizon))
            .and_then(|offset| i64::try_from(offset).ok())
            .and_then(chrono::TimeDelta::try_milliseconds)
            .and_then(|offset| self.last_event_time.checked_add_signed(offset))
            .ok_or_else(|| invalid("label availability time overflows"))?;
        self.instrument_rules.validate()?;
        if self.instrument_rules.available_at > self.first_event_time
            || self.instrument_rules.valid_through < label_available_through
            || !valid_runtime_account_id(&self.fee_schedule.runtime_account_id)
            || !valid_sha256(&self.fee_schedule.account_fingerprint)
            || !nonnegative_decimal(&self.fee_schedule.maker_buy_fee_bps)
            || !nonnegative_decimal(&self.fee_schedule.maker_sell_fee_bps)
            || !nonnegative_decimal(&self.fee_schedule.taker_buy_fee_bps)
            || !nonnegative_decimal(&self.fee_schedule.taker_sell_fee_bps)
            || !valid_evidence_set(&self.fee_schedule.evidence)
            || self.fee_schedule.available_at > self.first_event_time
            || self.fee_schedule.available_at > self.fee_schedule.valid_through
            || self.fee_schedule.valid_through < label_available_through
        {
            return Err(invalid("PIT rules or fee evidence is invalid"));
        }
        match (&self.instrument_type[..], &self.derivatives_reference) {
            ("usdm", Some(reference))
                if pit_series_covers(
                    &reference.funding,
                    self.first_event_time,
                    label_available_through,
                ) && pit_series_covers(
                    &reference.open_interest,
                    self.first_event_time,
                    label_available_through,
                ) && nonnegative_decimal(&reference.evaluation_funding_bps_per_bucket) => {}
            ("spot", None) => {}
            _ => return Err(invalid("derivatives reference evidence is invalid")),
        }
        Ok(())
    }

    pub fn sha256(&self) -> String {
        snapshot_sha256(self)
    }
}

/// Credential-free USD-M research snapshot. Account-specific fees belong to runtime calibration;
/// reproducible research costs are declared by the content-hashed Mission evaluation policy.
/// Kept for immutable evidence readback; new writers use V5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexReplaySnapshotV4 {
    pub schema_version: String,
    pub venue: String,
    pub instrument_type: String,
    pub symbol: String,
    pub replay_clock: String,
    pub required_modalities: BTreeSet<String>,
    pub source_segments: Vec<CexReplaySegmentIdentity>,
    pub first_event_time: DateTime<Utc>,
    pub last_event_time: DateTime<Utc>,
    pub feature_artifact_sha256: String,
    pub feature_availability_policy: String,
    pub bucket_ms: u64,
    pub label_horizon_buckets: usize,
    pub top_depth: usize,
    pub instrument_rules: CexInstrumentRulesV2,
    pub derivatives_reference: Option<CexDerivativesReferenceV2>,
}

impl CexReplaySnapshotV4 {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if !valid_cex_symbol(&self.symbol) {
            return Err(ManifestError::InvalidCexReplaySnapshot(
                "symbol is not canonical",
            ));
        }
        if self.instrument_type != "usdm" {
            return Err(ManifestError::InvalidCexReplaySnapshot(
                "credential-free replay snapshot supports USD-M only",
            ));
        }
        let required = BTreeSet::from([
            CEX_MODALITY_LOB.to_string(),
            CEX_MODALITY_AGGREGATE_TRADE.to_string(),
            CEX_MODALITY_FUNDING.to_string(),
            CEX_MODALITY_OPEN_INTEREST.to_string(),
        ]);
        validate_snapshot_core(SnapshotCoreValidation {
            schema_version: &self.schema_version,
            expected_schema: CEX_REPLAY_SNAPSHOT_SCHEMA_V4,
            venue: &self.venue,
            instrument_type: &self.instrument_type,
            symbol: &self.symbol,
            replay_clock: &self.replay_clock,
            required_modalities: &self.required_modalities,
            expected_modalities: &required,
            source_segments: &self.source_segments,
            first_event_time: self.first_event_time,
            last_event_time: self.last_event_time,
            feature_artifact_sha256: &self.feature_artifact_sha256,
            feature_availability_policy: &self.feature_availability_policy,
            bucket_ms: self.bucket_ms,
            label_horizon_buckets: self.label_horizon_buckets,
            top_depth: self.top_depth,
        })?;
        let invalid = ManifestError::InvalidCexReplaySnapshot;
        let label_available_through = u64::try_from(self.label_horizon_buckets)
            .ok()
            .and_then(|horizon| self.bucket_ms.checked_mul(horizon))
            .and_then(|offset| i64::try_from(offset).ok())
            .and_then(chrono::TimeDelta::try_milliseconds)
            .and_then(|offset| self.last_event_time.checked_add_signed(offset))
            .ok_or_else(|| invalid("label availability time overflows"))?;
        self.instrument_rules.validate()?;
        if self.instrument_rules.available_at > self.first_event_time
            || self.instrument_rules.valid_through < label_available_through
        {
            return Err(invalid("PIT instrument rules evidence is invalid"));
        }
        match &self.derivatives_reference {
            Some(reference)
                if pit_series_covers(
                    &reference.funding,
                    self.first_event_time,
                    label_available_through,
                ) && pit_series_covers(
                    &reference.open_interest,
                    self.first_event_time,
                    label_available_through,
                ) && nonnegative_decimal(&reference.evaluation_funding_bps_per_bucket) => {}
            _ => return Err(invalid("derivatives reference evidence is invalid")),
        }
        Ok(())
    }

    pub fn sha256(&self) -> String {
        snapshot_sha256(self)
    }
}

/// Historical CEX replay dataset. Kept for read-only evidence decoding; new writers use V5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexReplayDatasetManifestV1 {
    pub dataset_kind: String,
    pub schema_version: String,
    pub manifest_id: String,
    pub feature_manifest_id: String,
    pub snapshot: CexReplaySnapshotV1,
    pub snapshot_sha256: String,
}

impl CexReplayDatasetManifestV1 {
    pub fn validate(&self) -> Result<(), ManifestError> {
        let invalid = ManifestError::InvalidCexReplayDataset;
        self.snapshot.validate()?;
        if self.dataset_kind != CEX_REPLAY_DATASET_KIND
            || self.schema_version != CEX_REPLAY_DATASET_SCHEMA_V1
            || self.feature_manifest_id.trim().is_empty()
            || !valid_sha256(&self.snapshot_sha256)
            || self.snapshot_sha256 != self.snapshot.sha256()
            || self.manifest_id != format!("dataset-cex-replay-{}", self.snapshot_sha256)
        {
            return Err(invalid("metadata or digest is inconsistent"));
        }
        Ok(())
    }
}

/// Historical dataset manifest. Kept for immutable evidence readback; new writers use V5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexReplayDatasetManifestV2 {
    pub dataset_kind: String,
    pub schema_version: String,
    pub manifest_id: String,
    pub feature_manifest_id: String,
    pub snapshot: CexReplaySnapshotV2,
    pub snapshot_sha256: String,
}

impl CexReplayDatasetManifestV2 {
    pub fn validate(&self) -> Result<(), ManifestError> {
        let invalid = ManifestError::InvalidCexReplayDataset;
        self.snapshot.validate()?;
        if self.dataset_kind != CEX_REPLAY_DATASET_KIND
            || self.schema_version != CEX_REPLAY_DATASET_SCHEMA_V2
            || self.feature_manifest_id.trim().is_empty()
            || !valid_sha256(&self.snapshot_sha256)
            || self.snapshot_sha256 != self.snapshot.sha256()
            || self.manifest_id != format!("dataset-cex-replay-{}", self.snapshot_sha256)
        {
            return Err(invalid("metadata or digest is inconsistent"));
        }
        Ok(())
    }
}

/// Historical account-bound dataset. Kept for immutable evidence readback; new writers use V5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexReplayDatasetManifestV3 {
    pub dataset_kind: String,
    pub schema_version: String,
    pub manifest_id: String,
    pub feature_manifest_id: String,
    pub snapshot: CexReplaySnapshotV3,
    pub snapshot_sha256: String,
}

impl CexReplayDatasetManifestV3 {
    pub fn new(
        feature_manifest_id: impl Into<String>,
        snapshot: CexReplaySnapshotV3,
    ) -> Result<Self, ManifestError> {
        let snapshot_sha256 = snapshot.sha256();
        let manifest = Self {
            dataset_kind: CEX_REPLAY_DATASET_KIND.to_string(),
            schema_version: CEX_REPLAY_DATASET_SCHEMA_V3.to_string(),
            manifest_id: format!("dataset-cex-replay-{snapshot_sha256}"),
            feature_manifest_id: feature_manifest_id.into(),
            snapshot,
            snapshot_sha256,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        let invalid = ManifestError::InvalidCexReplayDataset;
        self.snapshot.validate()?;
        if self.dataset_kind != CEX_REPLAY_DATASET_KIND
            || self.schema_version != CEX_REPLAY_DATASET_SCHEMA_V3
            || self.feature_manifest_id.trim().is_empty()
            || !valid_sha256(&self.snapshot_sha256)
            || self.snapshot_sha256 != self.snapshot.sha256()
            || self.manifest_id != format!("dataset-cex-replay-{}", self.snapshot_sha256)
        {
            return Err(invalid("metadata or digest is inconsistent"));
        }
        Ok(())
    }
}

/// Historical credential-free USD-M dataset manifest. Kept for immutable evidence readback; new writers use V5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexReplayDatasetManifestV4 {
    pub dataset_kind: String,
    pub schema_version: String,
    pub manifest_id: String,
    pub feature_manifest_id: String,
    pub snapshot: CexReplaySnapshotV4,
    pub snapshot_sha256: String,
}

impl CexReplayDatasetManifestV4 {
    pub fn new(
        feature_manifest_id: impl Into<String>,
        snapshot: CexReplaySnapshotV4,
    ) -> Result<Self, ManifestError> {
        let snapshot_sha256 = snapshot.sha256();
        let manifest = Self {
            dataset_kind: CEX_REPLAY_DATASET_KIND.to_string(),
            schema_version: CEX_REPLAY_DATASET_SCHEMA_V4.to_string(),
            manifest_id: format!("dataset-cex-replay-{snapshot_sha256}"),
            feature_manifest_id: feature_manifest_id.into(),
            snapshot,
            snapshot_sha256,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        let invalid = ManifestError::InvalidCexReplayDataset;
        self.snapshot.validate()?;
        if self.dataset_kind != CEX_REPLAY_DATASET_KIND
            || self.schema_version != CEX_REPLAY_DATASET_SCHEMA_V4
            || self.feature_manifest_id.trim().is_empty()
            || !valid_sha256(&self.snapshot_sha256)
            || self.snapshot_sha256 != self.snapshot.sha256()
            || self.manifest_id != format!("dataset-cex-replay-{}", self.snapshot_sha256)
        {
            return Err(invalid("metadata or digest is inconsistent"));
        }
        Ok(())
    }
}

fn valid_runtime_account_id(value: &str) -> bool {
    !value.trim().is_empty()
}

fn nonnegative_decimal(value: &str) -> bool {
    !value.starts_with('-')
        && value
            .parse::<Decimal>()
            .is_ok_and(|value| value >= Decimal::ZERO)
}

fn ordered_nonnegative_decimals(values: [&str; 3]) -> bool {
    let parsed = values.map(|value| value.parse::<Decimal>().ok());
    matches!(parsed, [Some(p50), Some(p95), Some(p99)]
        if values.iter().all(|value| !value.starts_with('-'))
            && p50 >= Decimal::ZERO
            && p50 <= p95
            && p95 <= p99)
}

fn equal_decimals(left: &str, right: &str) -> bool {
    left.parse::<Decimal>().ok() == right.parse::<Decimal>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CEX_DERIVATIVES_MAX_GAP_NS, CEX_FEATURE_AVAILABILITY_POLICY,
        CEX_REPLAY_CLOCK_RECEIVED_AT_NS,
    };

    fn triplet(byte: char) -> CexArtifactTripletV2 {
        CexArtifactTripletV2 {
            data_sha256: byte.to_string().repeat(64),
            manifest_sha256: byte.to_string().repeat(64),
            success_sha256: byte.to_string().repeat(64),
        }
    }

    fn cex_snapshot_v4() -> CexReplaySnapshotV4 {
        CexReplaySnapshotV4 {
            schema_version: CEX_REPLAY_SNAPSHOT_SCHEMA_V4.to_string(),
            venue: "binance".to_string(),
            instrument_type: "usdm".to_string(),
            symbol: "BTCUSDT".to_string(),
            replay_clock: CEX_REPLAY_CLOCK_RECEIVED_AT_NS.to_string(),
            required_modalities: BTreeSet::from([
                CEX_MODALITY_LOB.to_string(),
                CEX_MODALITY_AGGREGATE_TRADE.to_string(),
                CEX_MODALITY_FUNDING.to_string(),
                CEX_MODALITY_OPEN_INTEREST.to_string(),
            ]),
            source_segments: vec![CexReplaySegmentIdentity {
                content_sha256: "1".repeat(64),
                manifest_sha256: "2".repeat(64),
                start_received_at_ns: 1_783_987_200_000_000_000,
                end_received_at_ns: 1_783_987_210_000_000_000,
                events: 100,
            }],
            first_event_time: DateTime::parse_from_rfc3339("2026-07-14T00:00:02Z")
                .unwrap()
                .with_timezone(&Utc),
            last_event_time: DateTime::parse_from_rfc3339("2026-07-14T00:00:04Z")
                .unwrap()
                .with_timezone(&Utc),
            feature_artifact_sha256: "3".repeat(64),
            feature_availability_policy: CEX_FEATURE_AVAILABILITY_POLICY.to_string(),
            bucket_ms: 1_000,
            label_horizon_buckets: 5,
            top_depth: 5,
            instrument_rules: CexInstrumentRulesV2 {
                tick_size: "0.1".to_string(),
                step_size: "0.001".to_string(),
                min_notional: "5".to_string(),
                available_at: DateTime::parse_from_rfc3339("2026-07-14T00:00:01Z")
                    .unwrap()
                    .with_timezone(&Utc),
                valid_through: DateTime::parse_from_rfc3339("2026-07-14T00:00:09Z")
                    .unwrap()
                    .with_timezone(&Utc),
                evidence: vec![triplet('4')],
            },
            derivatives_reference: Some(CexDerivativesReferenceV2 {
                funding: CexPitSeriesEvidenceV2 {
                    evidence: vec![triplet('6'), triplet('a')],
                    first_available_at: DateTime::parse_from_rfc3339("2026-07-14T00:00:01Z")
                        .unwrap()
                        .with_timezone(&Utc),
                    last_available_at: DateTime::parse_from_rfc3339("2026-07-14T00:00:09Z")
                        .unwrap()
                        .with_timezone(&Utc),
                    observations: 2,
                    max_gap_ns: 8_000_000_000,
                },
                open_interest: CexPitSeriesEvidenceV2 {
                    evidence: vec![triplet('7'), triplet('b')],
                    first_available_at: DateTime::parse_from_rfc3339("2026-07-14T00:00:01Z")
                        .unwrap()
                        .with_timezone(&Utc),
                    last_available_at: DateTime::parse_from_rfc3339("2026-07-14T00:00:09Z")
                        .unwrap()
                        .with_timezone(&Utc),
                    observations: 2,
                    max_gap_ns: 8_000_000_000,
                },
                evaluation_funding_bps_per_bucket: "0".to_string(),
            }),
        }
    }

    fn historical_cex_snapshot_v3() -> CexReplaySnapshotV3 {
        let mut value = serde_json::to_value(cex_snapshot_v4()).unwrap();
        value["schema_version"] = serde_json::json!(CEX_REPLAY_SNAPSHOT_SCHEMA_V3);
        value["fee_schedule"] = serde_json::json!({
            "runtime_account_id": "desk/main",
            "account_fingerprint": "9".repeat(64),
            "maker_buy_fee_bps": "2",
            "maker_sell_fee_bps": "2",
            "taker_buy_fee_bps": "5",
            "taker_sell_fee_bps": "5",
            "available_at": "2026-07-14T00:00:01Z",
            "valid_through": "2026-07-14T00:00:09Z",
            "evidence": [triplet('5')]
        });
        serde_json::from_value(value).unwrap()
    }

    fn historical_cex_snapshot_v2() -> CexReplaySnapshotV2 {
        let mut value = serde_json::to_value(historical_cex_snapshot_v3()).unwrap();
        value["schema_version"] = serde_json::json!(CEX_REPLAY_SNAPSHOT_SCHEMA_V2);
        value["latency_cost"] = serde_json::json!({
            "method": "verified_order_lifecycle_realized_slippage",
            "venue": "binance",
            "symbol": "BTCUSDT",
            "runtime_account_id": "desk/main",
            "account_fingerprint": "9".repeat(64),
            "evidence": triplet('8'),
            "first_observed_at": "2026-07-14T00:00:00Z",
            "last_observed_at": "2026-07-14T00:00:01Z",
            "available_at": "2026-07-14T00:00:01Z",
            "observations": 100,
            "p50_ns": 1_000_000,
            "p95_ns": 2_000_000,
            "p99_ns": 3_000_000,
            "p50_cost_bps": "0.1",
            "p95_cost_bps": "0.2",
            "p99_cost_bps": "0.3"
        });
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn historical_v2_snapshot_and_dataset_remain_readable() {
        let snapshot = historical_cex_snapshot_v2();
        snapshot.validate().unwrap();
        let snapshot_sha256 = snapshot.sha256();
        let manifest = CexReplayDatasetManifestV2 {
            dataset_kind: CEX_REPLAY_DATASET_KIND.to_string(),
            schema_version: CEX_REPLAY_DATASET_SCHEMA_V2.to_string(),
            manifest_id: format!("dataset-cex-replay-{snapshot_sha256}"),
            feature_manifest_id: "dataset-feature-sha".to_string(),
            snapshot,
            snapshot_sha256,
        };

        manifest.validate().unwrap();
        let decoded: CexReplayDatasetManifestV2 =
            serde_json::from_value(serde_json::to_value(&manifest).unwrap()).unwrap();
        decoded.validate().unwrap();
    }

    #[test]
    fn cex_replay_snapshot_digest_is_deterministic_and_identity_sensitive() {
        let snapshot = cex_snapshot_v4();
        snapshot.validate().unwrap();

        assert_eq!(snapshot.sha256(), snapshot.clone().sha256());
        assert_eq!(snapshot.sha256().len(), 64);
        let mut other_symbol = snapshot.clone();
        other_symbol.symbol = "SOLUSDT".to_string();
        other_symbol.validate().unwrap();
        assert_ne!(snapshot.sha256(), other_symbol.sha256());
    }

    #[test]
    fn credential_free_snapshot_has_no_account_identity_or_fee_schedule() {
        let value = serde_json::to_value(cex_snapshot_v4()).unwrap();

        assert!(value.get("fee_schedule").is_none());
        let encoded = serde_json::to_string(&value).unwrap();
        assert!(!encoded.contains("runtime_account_id"));
        assert!(!encoded.contains("account_fingerprint"));
    }

    #[test]
    fn credential_free_snapshot_rejects_spot() {
        let mut snapshot = cex_snapshot_v4();
        snapshot.instrument_type = "spot".to_string();
        snapshot.required_modalities = BTreeSet::from([
            CEX_MODALITY_LOB.to_string(),
            CEX_MODALITY_AGGREGATE_TRADE.to_string(),
        ]);
        snapshot.derivatives_reference = None;

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot(
                "credential-free replay snapshot supports USD-M only"
            )
        );
    }

    #[test]
    fn cex_replay_snapshot_rejects_overlapping_segments() {
        let mut snapshot = cex_snapshot_v4();
        snapshot.source_segments.push(CexReplaySegmentIdentity {
            content_sha256: "4".repeat(64),
            manifest_sha256: "5".repeat(64),
            start_received_at_ns: 1_783_987_209_000_000_000,
            end_received_at_ns: 1_783_987_211_000_000_000,
            events: 10,
        });

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("source segments are out of order or overlap")
        );
    }

    #[test]
    fn cex_replay_snapshot_rejects_label_horizon_past_authenticated_tape() {
        let mut snapshot = cex_snapshot_v4();
        snapshot.source_segments[0].end_received_at_ns = 1_783_987_208_000_000_000;

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot(
                "label availability is outside source segments"
            )
        );
    }

    #[test]
    fn cex_replay_dataset_identity_binds_snapshot_digest() {
        let snapshot = cex_snapshot_v4();
        let manifest =
            CexReplayDatasetManifestV4::new("dataset-feature-sha", snapshot.clone()).unwrap();
        let mut different_tape = snapshot;
        different_tape.source_segments[0].manifest_sha256 = "4".repeat(64);
        let different =
            CexReplayDatasetManifestV4::new("dataset-feature-sha", different_tape).unwrap();

        assert_ne!(manifest.manifest_id, different.manifest_id);
        manifest.validate().unwrap();
    }

    #[test]
    fn cex_replay_snapshot_rejects_stale_open_interest_tail() {
        let mut snapshot = cex_snapshot_v4();
        snapshot
            .derivatives_reference
            .as_mut()
            .unwrap()
            .open_interest
            .last_available_at = DateTime::parse_from_rfc3339("2026-07-14T00:00:08Z")
            .unwrap()
            .with_timezone(&Utc);

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("derivatives reference evidence is invalid")
        );
    }

    #[test]
    fn cex_replay_snapshot_rejects_derivatives_gap_over_limit() {
        let mut snapshot = cex_snapshot_v4();
        snapshot
            .derivatives_reference
            .as_mut()
            .unwrap()
            .funding
            .max_gap_ns = CEX_DERIVATIVES_MAX_GAP_NS + 1;

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("derivatives reference evidence is invalid")
        );
    }

    #[test]
    fn cex_replay_snapshot_rejects_empty_evidence_set() {
        let mut snapshot = cex_snapshot_v4();
        snapshot.instrument_rules.evidence.clear();

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("instrument rules are invalid")
        );
    }

    #[test]
    fn cex_replay_snapshot_rejects_unbound_success_marker() {
        let mut snapshot = cex_snapshot_v4();
        snapshot.instrument_rules.evidence[0].success_sha256 = "9".repeat(64);

        assert!(snapshot.validate().is_err());
    }

    #[test]
    fn cex_replay_snapshot_rejects_noncanonical_symbol() {
        let mut snapshot = cex_snapshot_v4();
        snapshot.symbol = "BTC-USDT".to_string();

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("symbol is not canonical")
        );
    }

    #[test]
    fn cex_replay_snapshot_rejects_duplicate_series_evidence() {
        let mut snapshot = cex_snapshot_v4();
        let funding = &mut snapshot.derivatives_reference.as_mut().unwrap().funding;
        funding.evidence[1] = funding.evidence[0].clone();

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("derivatives reference evidence is invalid")
        );
    }

    #[test]
    fn cex_replay_snapshot_rejects_fee_expiry_before_last_label() {
        let mut snapshot = historical_cex_snapshot_v3();
        snapshot.fee_schedule.valid_through = snapshot.last_event_time;

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("PIT rules or fee evidence is invalid")
        );
    }

    #[test]
    fn cex_replay_snapshot_rejects_impossible_series_coverage() {
        let mut snapshot = cex_snapshot_v4();
        let funding = &mut snapshot.derivatives_reference.as_mut().unwrap().funding;
        funding.observations = 1;

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("derivatives reference evidence is invalid")
        );
    }

    #[test]
    fn cex_replay_snapshot_rejects_negative_decimal_underflow() {
        let mut snapshot = historical_cex_snapshot_v3();
        snapshot.fee_schedule.maker_buy_fee_bps = "-1e-400".to_string();

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("PIT rules or fee evidence is invalid")
        );
    }

    #[test]
    fn v4_snapshot_remains_valid_with_stable_hash() {
        let snapshot = cex_snapshot_v4();

        snapshot.validate().unwrap();
        assert_eq!(
            snapshot.sha256(),
            "a2c07c1b18426a7443364bb250b0c39e6b7e592fad597782fed29eced1dd29b5"
        );
    }
}
