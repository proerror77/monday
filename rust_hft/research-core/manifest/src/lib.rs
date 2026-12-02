//! Manifest contracts for reproducible research, evaluation, promotion, and live rollout.

pub mod binance;
pub mod legacy_cex_replay;
pub mod source;

pub mod market_encoder;
pub mod mlp_training;
pub mod model;
pub mod portable_market;
pub mod portable_network;
pub mod portable_sequence;
pub mod prediction_probability;
pub mod prepared_market;
pub mod sec_orderflow;
pub mod sequence;

pub use legacy_cex_replay::*;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

pub const CEX_REPLAY_SNAPSHOT_SCHEMA_V5: &str = "cex-replay-snapshot-v5";
pub const CEX_REPLAY_DATASET_KIND: &str = "cex_replay_feature_dataset";
pub const CEX_REPLAY_DATASET_SCHEMA_V5: &str = "cex-replay-feature-dataset-v5";
pub const BINANCE_LOB_PIT_MATERIALIZATION_SCHEMA_V7: &str = "binance-lob-pit-v7";
pub const CEX_REPLAY_CLOCK_RECEIVED_AT_NS: &str = "received_at_ns";
pub const CEX_FEATURE_AVAILABILITY_POLICY: &str = "feature_available_time_equals_event_time";
pub const CEX_MODALITY_LOB: &str = "lob";
pub const CEX_MODALITY_AGGREGATE_TRADE: &str = "aggregate_trade";
pub const CEX_DERIVATIVES_MAX_GAP_NS: u64 = 90_000_000_000;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ManifestError {
    #[error("manifest id cannot be empty")]
    EmptyId,
    #[error("manifest reference kind cannot be empty")]
    EmptyKind,
    #[error("CEX replay snapshot identity is invalid: {0}")]
    InvalidCexReplaySnapshot(&'static str),
    #[error("CEX replay dataset identity is invalid: {0}")]
    InvalidCexReplayDataset(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexReplaySegmentIdentity {
    pub content_sha256: String,
    pub manifest_sha256: String,
    pub start_received_at_ns: u64,
    pub end_received_at_ns: u64,
    pub events: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexArtifactTripletV2 {
    pub data_sha256: String,
    pub manifest_sha256: String,
    pub success_sha256: String,
}

impl CexArtifactTripletV2 {
    pub(crate) fn valid(&self) -> bool {
        valid_sha256(&self.data_sha256)
            && valid_sha256(&self.manifest_sha256)
            && valid_sha256(&self.success_sha256)
            && self.success_sha256 == self.data_sha256
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexInstrumentRulesV2 {
    pub tick_size: String,
    pub step_size: String,
    pub min_notional: String,
    pub available_at: DateTime<Utc>,
    pub valid_through: DateTime<Utc>,
    pub evidence: Vec<CexArtifactTripletV2>,
}

/// Full public Binance Spot exchangeInfo rules bound to a PIT replay.
///
/// The generic `CexInstrumentRulesV2` projection remains useful for common
/// research metadata, but Spot market-order replay also needs the distinct
/// MARKET_LOT_SIZE and NOTIONAL application flags. Decimal values stay as
/// canonical strings so this contract preserves the source precision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexSpotPriceFilterV1 {
    pub min_price: String,
    pub max_price: String,
    pub tick_size: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexSpotQuantityFilterV1 {
    pub min_quantity: String,
    pub max_quantity: String,
    pub step_size: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexSpotNotionalFilterV1 {
    pub filter_type: String,
    pub min_notional: String,
    pub max_notional: Option<String>,
    pub apply_min_to_market: bool,
    pub apply_max_to_market: Option<bool>,
    pub avg_price_mins: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexSpotInstrumentRulesV1 {
    pub schema: String,
    pub venue: String,
    pub market: String,
    pub symbol: String,
    pub base_asset: String,
    pub quote_asset: String,
    pub status: String,
    pub is_spot_trading_allowed: bool,
    pub base_asset_precision: u64,
    pub quote_asset_precision: u64,
    pub price_filter: CexSpotPriceFilterV1,
    pub lot_size_filter: CexSpotQuantityFilterV1,
    pub market_lot_size_filter: Option<CexSpotQuantityFilterV1>,
    pub notional_filter: CexSpotNotionalFilterV1,
    pub source_time_ms: u64,
    pub source_clock_received_at_ns: u64,
    pub received_at_ns: u64,
    pub source_endpoint: String,
    pub source_clock_endpoint: String,
}

impl CexSpotInstrumentRulesV1 {
    pub fn validate(&self) -> Result<(), ManifestError> {
        let invalid = ManifestError::InvalidCexReplaySnapshot;
        let valid_asset = |value: &str| {
            !value.is_empty()
                && value.len() <= 32
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        };
        let valid_quantity_filter = |filter: &CexSpotQuantityFilterV1, allow_disabled: bool| {
            let min = filter.min_quantity.parse::<Decimal>().ok();
            let max = filter.max_quantity.parse::<Decimal>().ok();
            let step = filter.step_size.parse::<Decimal>().ok();
            min.is_some_and(|value| value >= Decimal::ZERO)
                && max.is_some_and(|value| value >= Decimal::ZERO)
                && step.is_some_and(|value| value >= Decimal::ZERO)
                && (allow_disabled
                    || (min != Some(Decimal::ZERO)
                        && max != Some(Decimal::ZERO)
                        && step != Some(Decimal::ZERO)))
                && !(min.is_some_and(|value| value > Decimal::ZERO)
                    && max.is_some_and(|value| value > Decimal::ZERO)
                    && min > max)
        };
        let price_min = self.price_filter.min_price.parse::<Decimal>().ok();
        let price_max = self.price_filter.max_price.parse::<Decimal>().ok();
        let price_tick = self.price_filter.tick_size.parse::<Decimal>().ok();
        let notional_min = self.notional_filter.min_notional.parse::<Decimal>().ok();
        let notional_max_result = self
            .notional_filter
            .max_notional
            .as_deref()
            .map(str::parse::<Decimal>)
            .transpose();
        let notional_max = notional_max_result.as_ref().ok().and_then(|value| *value);
        let notional_shape = match self.notional_filter.filter_type.as_str() {
            "MIN_NOTIONAL" => {
                self.notional_filter.max_notional.is_none()
                    && self.notional_filter.apply_max_to_market.is_none()
            }
            "NOTIONAL" => {
                self.notional_filter.max_notional.is_some()
                    && self.notional_filter.apply_max_to_market.is_some()
            }
            _ => false,
        };
        if self.schema != "binance.spot_reference.v1"
            || self.venue != "binance"
            || self.market != "spot"
            || !valid_cex_symbol(&self.symbol)
            || !valid_asset(&self.base_asset)
            || !valid_asset(&self.quote_asset)
            || self.status != "TRADING"
            || !self.is_spot_trading_allowed
            || price_min.is_none_or(|value| value < Decimal::ZERO)
            || price_max.is_none_or(|value| value < Decimal::ZERO)
            || price_tick.is_none_or(|value| value < Decimal::ZERO)
            || (price_min.is_some_and(|value| value > Decimal::ZERO)
                && price_max.is_some_and(|value| value > Decimal::ZERO)
                && price_max < price_min)
            || !valid_quantity_filter(&self.lot_size_filter, false)
            || self
                .market_lot_size_filter
                .as_ref()
                .is_some_and(|filter| !valid_quantity_filter(filter, true))
            || !notional_shape
            || !notional_min.is_some_and(|value| value > Decimal::ZERO)
            || notional_max_result.is_err()
            || notional_max.is_some_and(|value| {
                value <= Decimal::ZERO || notional_min.is_some_and(|minimum| value < minimum)
            })
            || self.source_time_ms == 0
            || self.source_clock_received_at_ns == 0
            || self.received_at_ns == 0
            || self.source_clock_received_at_ns > self.received_at_ns
            || self.source_endpoint != "/api/v3/exchangeInfo"
            || self.source_clock_endpoint != "/api/v3/time"
        {
            return Err(invalid("full Spot instrument rules are invalid"));
        }
        Ok(())
    }
}

impl CexInstrumentRulesV2 {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if !positive_decimal(&self.tick_size)
            || !positive_decimal(&self.step_size)
            || !positive_decimal(&self.min_notional)
            || self.available_at > self.valid_through
            || !valid_evidence_set(&self.evidence)
        {
            return Err(ManifestError::InvalidCexReplaySnapshot(
                "instrument rules are invalid",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexPitSeriesEvidenceV2 {
    pub evidence: Vec<CexArtifactTripletV2>,
    pub first_available_at: DateTime<Utc>,
    pub last_available_at: DateTime<Utc>,
    pub observations: u64,
    pub max_gap_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexReplaySeriesV1 {
    pub series_id: u32,
    pub first_event_time: DateTime<Utc>,
    pub last_event_time: DateTime<Utc>,
    pub instrument_rules_coverage: CexPitSeriesEvidenceV2,
}

/// Current Binance CEX research snapshot. PIT rules stay bound to the snapshot
/// identity; aggregate trades are optional because the production Top-100 tape
/// is LOB-only. Spot uses this same evidence shape while explicitly excluding
/// derivatives-only funding and open-interest modalities. Spot snapshots also
/// carry the complete exchangeInfo rule set used by market-order replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexReplaySnapshotV5 {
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
    /// Full Spot exchangeInfo rules are required for Spot replay. USD-M
    /// snapshots must leave this absent because the profile is Spot-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spot_instrument_rules: Option<CexSpotInstrumentRulesV1>,
    pub series: Vec<CexReplaySeriesV1>,
}

impl CexReplaySnapshotV5 {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if !valid_cex_symbol(&self.symbol) {
            return Err(ManifestError::InvalidCexReplaySnapshot(
                "symbol is not canonical",
            ));
        }
        let lob_only = BTreeSet::from([CEX_MODALITY_LOB.to_string()]);
        let required = if self.required_modalities == lob_only {
            lob_only
        } else {
            BTreeSet::from([
                CEX_MODALITY_LOB.to_string(),
                CEX_MODALITY_AGGREGATE_TRADE.to_string(),
            ])
        };
        validate_snapshot_core(
            &self.schema_version,
            CEX_REPLAY_SNAPSHOT_SCHEMA_V5,
            &self.venue,
            &self.instrument_type,
            &self.symbol,
            &self.replay_clock,
            &self.required_modalities,
            &required,
            &self.source_segments,
            self.first_event_time,
            self.last_event_time,
            &self.feature_artifact_sha256,
            &self.feature_availability_policy,
            self.bucket_ms,
            self.label_horizon_buckets,
            self.top_depth,
        )?;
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
        match self.instrument_type.as_str() {
            "spot" => {
                let rules = self
                    .spot_instrument_rules
                    .as_ref()
                    .ok_or_else(|| invalid("full Spot instrument rules are missing"))?;
                rules.validate()?;
                if rules.symbol != self.symbol {
                    return Err(invalid("full Spot instrument rules symbol does not match"));
                }
                if self.instrument_rules.tick_size != rules.price_filter.tick_size
                    || self.instrument_rules.step_size != rules.lot_size_filter.step_size
                    || self.instrument_rules.min_notional != rules.notional_filter.min_notional
                {
                    return Err(invalid(
                        "generic Spot instrument rules do not match full Spot instrument rules",
                    ));
                }
            }
            "usdm" if self.spot_instrument_rules.is_some() => {
                return Err(invalid("USD-M snapshot contains Spot instrument rules"));
            }
            _ => {}
        }
        if self.series.is_empty() {
            return Err(invalid("series coverage is invalid"));
        }
        if self.series[0].series_id != 1
            || self.series[0].first_event_time != self.first_event_time
            || self
                .series
                .last()
                .expect("non-empty series has a last element")
                .last_event_time
                != self.last_event_time
        {
            return Err(invalid("series coverage is invalid"));
        }
        for (index, series) in self.series.iter().enumerate() {
            let expected_id =
                u32::try_from(index + 1).map_err(|_| invalid("series coverage is invalid"))?;
            if series.series_id != expected_id || series.first_event_time > series.last_event_time {
                return Err(invalid("series coverage is invalid"));
            }
            if index > 0 && self.series[index - 1].last_event_time >= series.first_event_time {
                return Err(invalid("series coverage is invalid"));
            }
            let series_label_available_through = u64::try_from(self.label_horizon_buckets)
                .ok()
                .and_then(|horizon| self.bucket_ms.checked_mul(horizon))
                .and_then(|offset| i64::try_from(offset).ok())
                .and_then(chrono::TimeDelta::try_milliseconds)
                .and_then(|offset| series.last_event_time.checked_add_signed(offset))
                .ok_or_else(|| invalid("label availability time overflows"))?;
            if !series
                .instrument_rules_coverage
                .evidence
                .iter()
                .all(|triplet| self.instrument_rules.evidence.contains(triplet))
            {
                return Err(invalid("PIT instrument rules evidence is invalid"));
            }
            if !pit_series_covers(
                &series.instrument_rules_coverage,
                series.first_event_time,
                series_label_available_through,
            ) {
                return Err(invalid("PIT instrument rules evidence is invalid"));
            }
        }
        Ok(())
    }

    pub fn sha256(&self) -> String {
        snapshot_sha256(self)
    }
}

pub(crate) fn pit_series_covers(
    evidence: &CexPitSeriesEvidenceV2,
    first_event_time: DateTime<Utc>,
    required_through: DateTime<Utc>,
) -> bool {
    let span_ns = evidence
        .last_available_at
        .signed_duration_since(evidence.first_available_at)
        .num_nanoseconds()
        .and_then(|span| u64::try_from(span).ok());
    valid_evidence_set(&evidence.evidence)
        && evidence.observations > 0
        && usize::try_from(evidence.observations).ok() == Some(evidence.evidence.len())
        && evidence.max_gap_ns <= CEX_DERIVATIVES_MAX_GAP_NS
        && evidence.first_available_at <= first_event_time
        && evidence.first_available_at <= evidence.last_available_at
        && evidence.last_available_at >= required_through
        && span_ns.is_some_and(|span| {
            evidence
                .max_gap_ns
                .checked_mul(evidence.observations - 1)
                .is_some_and(|covered| span <= covered)
        })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_snapshot_core(
    schema_version: &str,
    expected_schema: &str,
    venue: &str,
    instrument_type: &str,
    symbol: &str,
    replay_clock: &str,
    required_modalities: &BTreeSet<String>,
    expected_modalities: &BTreeSet<String>,
    source_segments: &[CexReplaySegmentIdentity],
    first_event_time: DateTime<Utc>,
    last_event_time: DateTime<Utc>,
    feature_artifact_sha256: &str,
    feature_availability_policy: &str,
    bucket_ms: u64,
    label_horizon_buckets: usize,
    top_depth: usize,
) -> Result<(), ManifestError> {
    let invalid = ManifestError::InvalidCexReplaySnapshot;
    if schema_version != expected_schema
        || venue != "binance"
        || !matches!(instrument_type, "spot" | "usdm")
        || symbol.trim().is_empty()
        || symbol != symbol.to_ascii_uppercase()
        || replay_clock != CEX_REPLAY_CLOCK_RECEIVED_AT_NS
        || feature_availability_policy != CEX_FEATURE_AVAILABILITY_POLICY
        || bucket_ms == 0
        || label_horizon_buckets == 0
        || top_depth == 0
        || first_event_time > last_event_time
        || !valid_sha256(feature_artifact_sha256)
        || source_segments.is_empty()
    {
        return Err(invalid("metadata is incomplete"));
    }
    if required_modalities != expected_modalities {
        return Err(invalid("required modalities do not match the schema"));
    }
    let mut identities = BTreeSet::new();
    for segment in source_segments {
        if !valid_sha256(&segment.content_sha256)
            || !valid_sha256(&segment.manifest_sha256)
            || segment.start_received_at_ns > segment.end_received_at_ns
            || segment.events == 0
            || !identities.insert((
                segment.content_sha256.as_str(),
                segment.manifest_sha256.as_str(),
            ))
        {
            return Err(invalid("source segment identity is invalid"));
        }
    }
    if source_segments
        .windows(2)
        .any(|pair| pair[0].end_received_at_ns > pair[1].start_received_at_ns)
    {
        return Err(invalid("source segments are out of order or overlap"));
    }
    let first_event_ns = u64::try_from(
        first_event_time
            .timestamp_nanos_opt()
            .ok_or_else(|| invalid("event time is out of range"))?,
    )
    .map_err(|_| invalid("event time is out of range"))?;
    let last_event_ns = u64::try_from(
        last_event_time
            .timestamp_nanos_opt()
            .ok_or_else(|| invalid("event time is out of range"))?,
    )
    .map_err(|_| invalid("event time is out of range"))?;
    let final_segment_end_ns = source_segments
        .last()
        .expect("non-empty source segments have a last segment")
        .end_received_at_ns;
    if first_event_ns < source_segments[0].start_received_at_ns
        || last_event_ns > final_segment_end_ns
    {
        return Err(invalid("event range is outside source segments"));
    }
    let horizon_buckets = u64::try_from(label_horizon_buckets)
        .map_err(|_| invalid("label horizon is out of range"))?;
    let last_label_available_ns = bucket_ms
        .checked_mul(1_000_000)
        .and_then(|bucket_ns| bucket_ns.checked_mul(horizon_buckets))
        .and_then(|horizon_ns| last_event_ns.checked_add(horizon_ns))
        .ok_or_else(|| invalid("label horizon is out of range"))?;
    if last_label_available_ns > final_segment_end_ns {
        return Err(invalid("label availability is outside source segments"));
    }
    Ok(())
}

pub(crate) fn snapshot_sha256<T: Serialize>(snapshot: &T) -> String {
    let bytes = serde_json::to_vec(snapshot).expect("CEX replay snapshot must serialize");
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CexReplayDatasetManifestV5 {
    pub dataset_kind: String,
    pub schema_version: String,
    pub manifest_id: String,
    pub feature_manifest_id: String,
    pub snapshot: CexReplaySnapshotV5,
    pub snapshot_sha256: String,
}

impl CexReplayDatasetManifestV5 {
    pub fn new(
        feature_manifest_id: impl Into<String>,
        snapshot: CexReplaySnapshotV5,
    ) -> Result<Self, ManifestError> {
        let snapshot_sha256 = snapshot.sha256();
        let manifest = Self {
            dataset_kind: CEX_REPLAY_DATASET_KIND.to_string(),
            schema_version: CEX_REPLAY_DATASET_SCHEMA_V5.to_string(),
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
            || self.schema_version != CEX_REPLAY_DATASET_SCHEMA_V5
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

pub(crate) fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        && value == value.to_ascii_lowercase()
}

pub(crate) fn valid_evidence_set(evidence: &[CexArtifactTripletV2]) -> bool {
    !evidence.is_empty()
        && evidence.iter().all(CexArtifactTripletV2::valid)
        && evidence
            .iter()
            .enumerate()
            .all(|(index, item)| !evidence[..index].contains(item))
}

pub(crate) fn valid_cex_symbol(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}

fn positive_decimal(value: &str) -> bool {
    value
        .parse::<Decimal>()
        .is_ok_and(|value| value > Decimal::ZERO)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ManifestId(String);

impl ManifestId {
    pub fn new(value: impl Into<String>) -> Result<Self, ManifestError> {
        let value = value.into();
        let id = Self(value);
        id.validate()?;
        Ok(id)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.0.trim().is_empty() {
            return Err(ManifestError::EmptyId);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestRef {
    pub id: ManifestId,
    pub kind: String,
}

impl ManifestRef {
    pub fn new(id: ManifestId, kind: impl Into<String>) -> Result<Self, ManifestError> {
        let kind = kind.into();
        let reference = Self { id, kind };
        reference.validate()?;
        Ok(reference)
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        self.id.validate()?;
        if self.kind.trim().is_empty() {
            return Err(ManifestError::EmptyKind);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeRange {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub uri: String,
    pub content_type: String,
    pub checksum: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DataManifest {
    pub id: ManifestId,
    pub sources: Vec<String>,
    pub symbols: Vec<String>,
    pub time_range: TimeRange,
    pub artifact_refs: Vec<ArtifactRef>,
    pub schema_versions: BTreeMap<String, String>,
    pub quality_summary: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeatureManifest {
    pub id: ManifestId,
    pub data_manifest: ManifestRef,
    pub feature_set_id: String,
    pub operators: Vec<String>,
    pub windows: Vec<String>,
    pub normalization: String,
    pub availability_policy: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LabelManifest {
    pub id: ManifestId,
    pub feature_manifest: ManifestRef,
    pub horizon: String,
    pub barrier_config: BTreeMap<String, f64>,
    pub fee_bps: f64,
    pub slippage_bps: f64,
    pub funding_cost_bps: f64,
    pub label_version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchManifest {
    pub id: ManifestId,
    pub engine: String,
    pub seed: Option<u64>,
    pub model_or_prompt_version: Option<String>,
    pub search_space: BTreeMap<String, String>,
    pub parent_run_ids: Vec<ManifestId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluationManifest {
    pub id: ManifestId,
    pub search_manifest: ManifestRef,
    pub evaluator_version: String,
    pub metrics: BTreeMap<String, f64>,
    pub costs: BTreeMap<String, f64>,
    pub walk_forward_split: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromotionManifest {
    pub id: ManifestId,
    pub asset_id: String,
    pub evaluation_manifest: ManifestRef,
    pub gate_results: BTreeMap<String, bool>,
    pub approval_mode: String,
    pub rollout_limits: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveRolloutManifest {
    pub id: ManifestId,
    pub promotion_manifest: ManifestRef,
    pub runtime_config_ref: String,
    pub risk_policy_ref: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub attribution: BTreeMap<String, f64>,
    pub rollback_result: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HarnessManifest {
    pub id: ManifestId,
    pub harness_version: String,
    pub agents: Vec<String>,
    pub prompt_versions: BTreeMap<String, String>,
    pub tool_permissions: BTreeMap<String, Vec<String>>,
    pub evaluator_versions: BTreeMap<String, String>,
    pub memory_snapshot_ref: Option<String>,
}

impl DataManifest {
    pub fn validate(&self) -> Result<(), ManifestError> {
        self.id.validate()
    }
}

impl FeatureManifest {
    pub fn validate(&self) -> Result<(), ManifestError> {
        self.id.validate()?;
        self.data_manifest.validate()
    }
}

impl LabelManifest {
    pub fn validate(&self) -> Result<(), ManifestError> {
        self.id.validate()?;
        self.feature_manifest.validate()
    }
}

impl SearchManifest {
    pub fn validate(&self) -> Result<(), ManifestError> {
        self.id.validate()?;
        self.parent_run_ids
            .iter()
            .try_for_each(ManifestId::validate)
    }
}

impl EvaluationManifest {
    pub fn validate(&self) -> Result<(), ManifestError> {
        self.id.validate()?;
        self.search_manifest.validate()
    }
}

impl PromotionManifest {
    pub fn validate(&self) -> Result<(), ManifestError> {
        self.id.validate()?;
        self.evaluation_manifest.validate()
    }
}

impl LiveRolloutManifest {
    pub fn validate(&self) -> Result<(), ManifestError> {
        self.id.validate()?;
        self.promotion_manifest.validate()
    }
}

impl HarnessManifest {
    pub fn validate(&self) -> Result<(), ManifestError> {
        self.id.validate()
    }
}

/// Canonical pinned OCI identity shared by inventory producers and dispatch.
pub fn canonical_image_digest(image: &str) -> Result<String, &'static str> {
    if image != image.trim() || image.chars().any(char::is_control) {
        return Err("mission image must not contain surrounding whitespace or control characters");
    }
    let (repository, digest) = image
        .split_once('@')
        .ok_or("mission image must be pinned by @sha256 digest")?;
    if digest.is_empty() || digest.contains('@') {
        return Err("mission image must be pinned by a canonical @sha256 digest");
    }
    let digest = digest
        .strip_prefix("sha256:")
        .ok_or("mission image must be pinned by @sha256 digest")?;
    validate_image_repository(repository)?;
    let digest = digest.trim().to_ascii_lowercase();
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("mission image SHA256 is invalid");
    }
    Ok(digest)
}

fn validate_image_repository(repository: &str) -> Result<(), &'static str> {
    if repository.is_empty()
        || repository.starts_with('/')
        || repository.ends_with('/')
        || repository.contains("//")
        || repository.chars().any(char::is_whitespace)
        || repository.chars().any(|ch| ch.is_ascii_uppercase())
    {
        return Err("mission image repository must be a canonical OCI reference");
    }
    let segments = repository.split('/').collect::<Vec<_>>();
    if segments.iter().any(|segment| segment.is_empty()) {
        return Err("mission image repository must be a canonical OCI reference");
    }
    let host_prefix = segments.len() > 1
        && (segments[0].contains('.') || segments[0].contains(':') || segments[0] == "localhost");
    if host_prefix && !segments[0].chars().all(is_registry_host_char) {
        return Err("mission image repository must be a canonical OCI reference");
    }
    let name_segments = if host_prefix {
        &segments[1..]
    } else {
        &segments[..]
    };
    if name_segments.is_empty()
        || name_segments
            .iter()
            .any(|segment| !is_repository_segment(segment))
    {
        return Err("mission image repository must be a canonical OCI reference");
    }
    Ok(())
}

fn is_registry_host_char(ch: char) -> bool {
    ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | ':' | '-')
}

fn is_repository_segment(segment: &str) -> bool {
    !segment.is_empty()
        && !segment.starts_with(['.', '-', '_'])
        && !segment.ends_with(['.', '-', '_'])
        && segment.chars().all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triplet(byte: char) -> CexArtifactTripletV2 {
        CexArtifactTripletV2 {
            data_sha256: byte.to_string().repeat(64),
            manifest_sha256: byte.to_string().repeat(64),
            success_sha256: byte.to_string().repeat(64),
        }
    }

    fn cex_snapshot_v5() -> CexReplaySnapshotV5 {
        CexReplaySnapshotV5 {
            schema_version: CEX_REPLAY_SNAPSHOT_SCHEMA_V5.to_string(),
            venue: "binance".to_string(),
            instrument_type: "usdm".to_string(),
            symbol: "BTCUSDT".to_string(),
            replay_clock: CEX_REPLAY_CLOCK_RECEIVED_AT_NS.to_string(),
            required_modalities: BTreeSet::from([
                CEX_MODALITY_LOB.to_string(),
                CEX_MODALITY_AGGREGATE_TRADE.to_string(),
            ]),
            source_segments: vec![
                CexReplaySegmentIdentity {
                    content_sha256: "1".repeat(64),
                    manifest_sha256: "2".repeat(64),
                    start_received_at_ns: 1_783_987_200_000_000_000,
                    end_received_at_ns: 1_783_987_210_000_000_000,
                    events: 100,
                },
                CexReplaySegmentIdentity {
                    content_sha256: "a".repeat(64),
                    manifest_sha256: "b".repeat(64),
                    start_received_at_ns: 1_784_000_200_000_000_000,
                    end_received_at_ns: 1_784_000_210_000_000_000,
                    events: 100,
                },
            ],
            first_event_time: DateTime::parse_from_rfc3339("2026-07-14T00:00:02Z")
                .unwrap()
                .with_timezone(&Utc),
            last_event_time: DateTime::parse_from_rfc3339("2026-07-14T03:36:44Z")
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
                valid_through: DateTime::parse_from_rfc3339("2026-07-14T03:36:49Z")
                    .unwrap()
                    .with_timezone(&Utc),
                evidence: vec![triplet('c'), triplet('d'), triplet('e'), triplet('f')],
            },
            spot_instrument_rules: None,
            series: vec![
                CexReplaySeriesV1 {
                    series_id: 1,
                    first_event_time: DateTime::parse_from_rfc3339("2026-07-14T00:00:02Z")
                        .unwrap()
                        .with_timezone(&Utc),
                    last_event_time: DateTime::parse_from_rfc3339("2026-07-14T00:00:04Z")
                        .unwrap()
                        .with_timezone(&Utc),
                    instrument_rules_coverage: CexPitSeriesEvidenceV2 {
                        evidence: vec![triplet('c'), triplet('d')],
                        first_available_at: DateTime::parse_from_rfc3339("2026-07-14T00:00:01Z")
                            .unwrap()
                            .with_timezone(&Utc),
                        last_available_at: DateTime::parse_from_rfc3339("2026-07-14T00:00:09Z")
                            .unwrap()
                            .with_timezone(&Utc),
                        observations: 2,
                        max_gap_ns: 8_000_000_000,
                    },
                },
                CexReplaySeriesV1 {
                    series_id: 2,
                    first_event_time: DateTime::parse_from_rfc3339("2026-07-14T03:36:42Z")
                        .unwrap()
                        .with_timezone(&Utc),
                    last_event_time: DateTime::parse_from_rfc3339("2026-07-14T03:36:44Z")
                        .unwrap()
                        .with_timezone(&Utc),
                    instrument_rules_coverage: CexPitSeriesEvidenceV2 {
                        evidence: vec![triplet('e'), triplet('f')],
                        first_available_at: DateTime::parse_from_rfc3339("2026-07-14T03:36:41Z")
                            .unwrap()
                            .with_timezone(&Utc),
                        last_available_at: DateTime::parse_from_rfc3339("2026-07-14T03:36:49Z")
                            .unwrap()
                            .with_timezone(&Utc),
                        observations: 2,
                        max_gap_ns: 8_000_000_000,
                    },
                },
            ],
        }
    }

    #[test]
    fn l2_only_snapshot_v5_and_dataset_validate() {
        let snapshot = cex_snapshot_v5();
        snapshot.validate().unwrap();
        let manifest =
            CexReplayDatasetManifestV5::new("dataset-feature-sha", snapshot.clone()).unwrap();

        manifest.validate().unwrap();
        assert_eq!(manifest.snapshot_sha256, snapshot.sha256());
    }

    #[test]
    fn usd_m_v5_hash_is_stable_when_decoding_pre_spot_rules_records() {
        let snapshot = cex_snapshot_v5();
        let mut legacy_value = serde_json::to_value(&snapshot).unwrap();
        assert!(legacy_value
            .as_object_mut()
            .unwrap()
            .remove("spot_instrument_rules")
            .is_none());
        let decoded: CexReplaySnapshotV5 = serde_json::from_value(legacy_value).unwrap();

        assert_eq!(snapshot.sha256(), decoded.sha256());
        assert!(serde_json::to_value(&decoded)
            .unwrap()
            .get("spot_instrument_rules")
            .is_none());
    }

    #[test]
    fn spot_snapshot_v5_accepts_lob_only_without_derivatives_modalities() {
        let mut snapshot = cex_snapshot_v5();
        snapshot.instrument_type = "spot".to_string();
        snapshot.required_modalities = BTreeSet::from([CEX_MODALITY_LOB.to_string()]);
        snapshot.spot_instrument_rules = Some(CexSpotInstrumentRulesV1 {
            schema: "binance.spot_reference.v1".to_string(),
            venue: "binance".to_string(),
            market: "spot".to_string(),
            symbol: "BTCUSDT".to_string(),
            base_asset: "BTC".to_string(),
            quote_asset: "USDT".to_string(),
            status: "TRADING".to_string(),
            is_spot_trading_allowed: true,
            base_asset_precision: 8,
            quote_asset_precision: 8,
            price_filter: CexSpotPriceFilterV1 {
                min_price: "0".to_string(),
                max_price: "0".to_string(),
                tick_size: "0.1".to_string(),
            },
            lot_size_filter: CexSpotQuantityFilterV1 {
                min_quantity: "0.001".to_string(),
                max_quantity: "100".to_string(),
                step_size: "0.001".to_string(),
            },
            market_lot_size_filter: None,
            notional_filter: CexSpotNotionalFilterV1 {
                filter_type: "MIN_NOTIONAL".to_string(),
                min_notional: "5".to_string(),
                max_notional: None,
                apply_min_to_market: true,
                apply_max_to_market: None,
                avg_price_mins: 0,
            },
            source_time_ms: 1,
            source_clock_received_at_ns: 1_000_000,
            received_at_ns: 1_000_000,
            source_endpoint: "/api/v3/exchangeInfo".to_string(),
            source_clock_endpoint: "/api/v3/time".to_string(),
        });

        snapshot.validate().unwrap();

        snapshot.instrument_rules.tick_size = "0.2".to_string();
        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot(
                "generic Spot instrument rules do not match full Spot instrument rules"
            )
        );
    }

    #[test]
    fn spot_snapshot_v5_rejects_missing_full_instrument_rules() {
        let mut snapshot = cex_snapshot_v5();
        snapshot.instrument_type = "spot".to_string();
        snapshot.required_modalities = BTreeSet::from([CEX_MODALITY_LOB.to_string()]);

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("full Spot instrument rules are missing")
        );
    }

    #[test]
    fn lob_only_snapshot_v5_and_dataset_validate_without_aggregate_trades() {
        let mut snapshot = cex_snapshot_v5();
        snapshot.required_modalities = BTreeSet::from([CEX_MODALITY_LOB.to_string()]);

        snapshot.validate().unwrap();
        CexReplayDatasetManifestV5::new("dataset-feature-sha", snapshot).unwrap();
    }

    #[test]
    fn l2_snapshot_v5_rejects_aggregate_trades_without_lob() {
        let mut snapshot = cex_snapshot_v5();
        snapshot.required_modalities = BTreeSet::from([CEX_MODALITY_AGGREGATE_TRADE.to_string()]);

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("required modalities do not match the schema")
        );
    }

    #[test]
    fn l2_only_snapshot_v5_rejects_funding_or_open_interest_modalities() {
        let mut snapshot = cex_snapshot_v5();
        snapshot
            .required_modalities
            .insert(CEX_MODALITY_FUNDING.to_string());

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("required modalities do not match the schema")
        );
    }

    #[test]
    fn l2_only_snapshot_v5_rejects_rules_gap_over_limit() {
        let mut snapshot = cex_snapshot_v5();
        snapshot.series[0].instrument_rules_coverage.max_gap_ns = CEX_DERIVATIVES_MAX_GAP_NS + 1;

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("PIT instrument rules evidence is invalid")
        );
    }

    #[test]
    fn l2_only_snapshot_v5_rejects_impossible_rules_coverage() {
        let mut snapshot = cex_snapshot_v5();
        snapshot.series[0].instrument_rules_coverage.observations = 1;

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("PIT instrument rules evidence is invalid")
        );
    }

    #[test]
    fn l2_only_snapshot_v5_rejects_rules_coverage_outside_global_evidence() {
        let mut snapshot = cex_snapshot_v5();
        snapshot.series[0].instrument_rules_coverage.evidence[1] = triplet('9');

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("PIT instrument rules evidence is invalid")
        );
    }

    #[test]
    fn l2_only_snapshot_v5_allows_large_gap_between_series() {
        let snapshot = cex_snapshot_v5();

        snapshot.validate().unwrap();
        assert_eq!(snapshot.series.len(), 2);
    }

    #[test]
    fn l2_only_snapshot_v5_rejects_series_id_or_boundary_drift() {
        let mut snapshot = cex_snapshot_v5();
        snapshot.series[1].series_id = 3;

        assert_eq!(
            snapshot.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("series coverage is invalid")
        );

        let mut boundary_drift = cex_snapshot_v5();
        boundary_drift.series[0].first_event_time =
            DateTime::parse_from_rfc3339("2026-07-14T00:00:03Z")
                .unwrap()
                .with_timezone(&Utc);

        assert_eq!(
            boundary_drift.validate().unwrap_err(),
            ManifestError::InvalidCexReplaySnapshot("series coverage is invalid")
        );
    }

    #[test]
    fn rejects_empty_manifest_id() {
        assert_eq!(ManifestId::new("  ").unwrap_err(), ManifestError::EmptyId);
    }

    #[test]
    fn builds_manifest_ref() {
        let id = ManifestId::new("data-20260708").unwrap();
        let reference = ManifestRef::new(id, "data_manifest").unwrap();
        assert_eq!(reference.kind, "data_manifest");
        assert_eq!(reference.id.as_str(), "data-20260708");
    }

    #[test]
    fn validate_rejects_deserialized_empty_manifest_id() {
        let id = ManifestId(" ".to_string());
        assert_eq!(id.validate().unwrap_err(), ManifestError::EmptyId);
    }

    #[test]
    fn validate_rejects_deserialized_empty_manifest_ref_kind() {
        let reference = ManifestRef {
            id: ManifestId::new("data-1").unwrap(),
            kind: " ".to_string(),
        };

        assert_eq!(reference.validate().unwrap_err(), ManifestError::EmptyKind);
    }

    #[test]
    fn validate_rejects_nested_manifest_ref() {
        let manifest = FeatureManifest {
            id: ManifestId::new("feature-1").unwrap(),
            data_manifest: ManifestRef {
                id: ManifestId::new("data-1").unwrap(),
                kind: " ".to_string(),
            },
            feature_set_id: "features".to_string(),
            operators: vec![],
            windows: vec![],
            normalization: "none".to_string(),
            availability_policy: "close".to_string(),
        };

        assert_eq!(manifest.validate().unwrap_err(), ManifestError::EmptyKind);
    }
}
