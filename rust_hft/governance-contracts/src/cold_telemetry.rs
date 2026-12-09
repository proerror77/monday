//! Frozen cold execution quality telemetry contract (`monday.execution_quality_rollup.v1`).
//!
//! Aligns byte-for-byte with `#/$defs/executionQualityRollup` in
//! `monday-foundry-solution/contracts/monday-cold-execution-telemetry.v1.schema.json`.
//! Strictly cold/offline: never imported into live order loops to perform Foundry calls
//! (ADR-0005, §7.3).

#![forbid(unsafe_code)]

use crate::attribution::AttributionMode;
use crate::runtime_bundle::{canonical_hash, digest, RuntimeBundleError};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

/// Pinned schema version tag for `executionQualityRollup` payloads.
pub const EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION: &str = "monday.execution_quality_rollup.v1";

/// Maximum character length for MondayV2 identifier strings in the frozen schema.
pub const MAX_IDENTIFIER_LEN: usize = 256;

/// Maximum character length for canonical instrument symbols in the frozen schema.
pub const MAX_SYMBOL_LEN: usize = 64;

/// Validation and digest errors for cold execution quality rollups.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum ColdTelemetryError {
    #[error(
        "unsupported schema_version '{0}'; expected '{EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION}'"
    )]
    InvalidSchemaVersion(String),
    #[error("{0} cannot be empty or whitespace")]
    EmptyField(&'static str),
    #[error("{field} exceeds maximum length of {max} characters")]
    FieldTooLong { field: &'static str, max: usize },
    #[error("rollup window is invalid: window_from must be <= window_to")]
    InvalidWindow,
    #[error("{0} must be finite")]
    NonFiniteMetric(&'static str),
    #[error("{0} must be non-negative")]
    NegativeMetric(&'static str),
    #[error("{0} must be within [0.0, 100.0]")]
    PercentageOutOfRange(&'static str),
    #[error("payload_digest must be a lowercase 64-hex SHA-256 string")]
    InvalidPayloadDigest,
    #[error("payload_digest does not match canonical rollup payload")]
    PayloadDigestMismatch,
    #[error("canonical cold telemetry serialization failed")]
    Serialization,
}

impl From<RuntimeBundleError> for ColdTelemetryError {
    fn from(_: RuntimeBundleError) -> Self {
        Self::Serialization
    }
}

/// Execution environment tier aligned with `#/$defs/executionEnvironment`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionEnvironment {
    Paper,
    Shadow,
    LiveSmall,
    Live,
}

impl ExecutionEnvironment {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Paper => "paper",
            Self::Shadow => "shadow",
            Self::LiveSmall => "live_small",
            Self::Live => "live",
        }
    }
}

impl fmt::Display for ExecutionEnvironment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<AttributionMode> for ExecutionEnvironment {
    fn from(mode: AttributionMode) -> Self {
        match mode {
            AttributionMode::Paper => Self::Paper,
            AttributionMode::Shadow => Self::Shadow,
            AttributionMode::LiveSmall => Self::LiveSmall,
        }
    }
}

/// Non-negative execution selectivity, queue, and latency diagnostic counters
/// aligned with `#/$defs/selectivityCounters` and PR #1493 `SimulatedExecutionTelemetry`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectivityCounters {
    pub post_only_reject_count: u64,
    pub cancel_race_fill_count: u64,
    pub partial_fill_count: u64,
    pub burst_latency_applied_count: u64,
    pub missed_touch_queue_count: u64,
}

/// Non-negative FeedValidityGate state-transition and cancel-all counters
/// aligned with `#/$defs/feedValidityTransitions`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedValidityTransitions {
    pub stale_count: u64,
    pub crossed_count: u64,
    pub gapped_count: u64,
    pub cancel_all_triggers: u64,
}

/// Non-negative OMS cancel-rejection, `PendingFill`, and `SubmitRejectPolicy` escalation counters
/// aligned with `#/$defs/omsRejectEscalation`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OmsRejectEscalation {
    pub cancel_rejected_count: u64,
    pub pending_fill_transitions: u64,
    pub expected_reject_cooldowns: u64,
    pub fatal_reject_halts: u64,
}

/// Deserializes an optional field that must NOT accept explicit JSON `null`.
///
/// When the key is absent, `#[serde(default)]` yields `None` without invoking this function.
/// When the key is present with `null`, `T::deserialize` fails closed.
fn deserialize_non_null_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn normalize_zero(value: f64) -> f64 {
    if value == 0.0 {
        0.0
    } else {
        value
    }
}

fn validate_id(field: &'static str, value: &str, max: usize) -> Result<(), ColdTelemetryError> {
    if value.trim().is_empty() {
        return Err(ColdTelemetryError::EmptyField(field));
    }
    if value.chars().count() > max {
        return Err(ColdTelemetryError::FieldTooLong { field, max });
    }
    Ok(())
}

fn validate_finite(field: &'static str, value: f64) -> Result<(), ColdTelemetryError> {
    if !value.is_finite() {
        return Err(ColdTelemetryError::NonFiniteMetric(field));
    }
    Ok(())
}

fn validate_non_negative(field: &'static str, value: f64) -> Result<(), ColdTelemetryError> {
    validate_finite(field, value)?;
    if value < 0.0 {
        return Err(ColdTelemetryError::NegativeMetric(field));
    }
    Ok(())
}

fn validate_percentage(field: &'static str, value: f64) -> Result<(), ColdTelemetryError> {
    validate_finite(field, value)?;
    if !(0.0..=100.0).contains(&value) {
        return Err(ColdTelemetryError::PercentageOutOfRange(field));
    }
    Ok(())
}

/// Cold execution quality rollup payload aligned with `#/$defs/executionQualityRollup`
/// (`schema_version = "monday.execution_quality_rollup.v1"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionQualityRollup {
    pub schema_version: String,
    pub generated_at: DateTime<Utc>,
    pub strategy_version_id: String,
    pub account_id: String,
    pub venue_id: String,
    pub environment: ExecutionEnvironment,
    pub window_from: DateTime<Utc>,
    pub window_to: DateTime<Utc>,
    pub trade_count: u64,
    pub tp_hits: u64,
    pub sl_hits: u64,
    pub ttl_exits: u64,
    pub selectivity_counters: SelectivityCounters,
    pub realized_half_spread_p50_bps: f64,
    pub realized_half_spread_p90_bps: f64,
    pub mean_net_bps: f64,
    pub max_drawdown_pct: f64,
    pub payload_digest: String,
    /// Nullable optional field (`number | null`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_selectivity_gap_bps: Option<f64>,
    /// Non-nullable optional field (`integer >= 0`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_option"
    )]
    pub evaluated_armed_signals: Option<u64>,
    /// Non-nullable optional field (`integer >= 0`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_option"
    )]
    pub missed_deep_wicks_count: Option<u64>,
    /// Nullable optional field (`string(1..=64) | null`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_symbol: Option<String>,
    /// Nullable optional field (`number(0..=100) | null`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_symbol_share_pct: Option<f64>,
    /// Non-nullable optional field (`string(1..=256)`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_option"
    )]
    pub questdb_table_ref: Option<String>,
    /// Non-nullable optional field (`string(1..=256)`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_option"
    )]
    pub portfolio_snapshot_id: Option<String>,
    /// Non-nullable optional field (`array<string(1..=256)>`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_option"
    )]
    pub execution_receipt_ids: Option<Vec<String>>,
    /// Non-nullable optional field (`string`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_option"
    )]
    pub notes: Option<String>,
    /// Non-nullable optional field (`#/$defs/feedValidityTransitions`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_option"
    )]
    pub feed_validity_transitions: Option<FeedValidityTransitions>,
    /// Non-nullable optional field (`#/$defs/omsRejectEscalation`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_option"
    )]
    pub oms_reject_escalation: Option<OmsRejectEscalation>,
}

/// Deterministic pre-digest projection containing every field except `payload_digest`.
#[derive(Serialize)]
struct ExecutionQualityRollupDigestInput<'a> {
    schema_version: &'a str,
    generated_at: DateTime<Utc>,
    strategy_version_id: &'a str,
    account_id: &'a str,
    venue_id: &'a str,
    environment: ExecutionEnvironment,
    window_from: DateTime<Utc>,
    window_to: DateTime<Utc>,
    trade_count: u64,
    tp_hits: u64,
    sl_hits: u64,
    ttl_exits: u64,
    selectivity_counters: SelectivityCounters,
    realized_half_spread_p50_bps: f64,
    realized_half_spread_p90_bps: f64,
    mean_net_bps: f64,
    max_drawdown_pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    fill_selectivity_gap_bps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evaluated_armed_signals: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    missed_deep_wicks_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_symbol: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_symbol_share_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    questdb_table_ref: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    portfolio_snapshot_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution_receipt_ids: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    notes: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    feed_validity_transitions: Option<FeedValidityTransitions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    oms_reject_escalation: Option<OmsRejectEscalation>,
}

impl ExecutionQualityRollup {
    /// Validates all fields except `payload_digest`.
    pub fn validate_fields(&self) -> Result<(), ColdTelemetryError> {
        if self.schema_version != EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION {
            return Err(ColdTelemetryError::InvalidSchemaVersion(
                self.schema_version.clone(),
            ));
        }
        validate_id(
            "strategy_version_id",
            &self.strategy_version_id,
            MAX_IDENTIFIER_LEN,
        )?;
        validate_id("account_id", &self.account_id, MAX_IDENTIFIER_LEN)?;
        validate_id("venue_id", &self.venue_id, MAX_IDENTIFIER_LEN)?;
        if self.window_from > self.window_to {
            return Err(ColdTelemetryError::InvalidWindow);
        }
        validate_non_negative(
            "realized_half_spread_p50_bps",
            self.realized_half_spread_p50_bps,
        )?;
        validate_non_negative(
            "realized_half_spread_p90_bps",
            self.realized_half_spread_p90_bps,
        )?;
        validate_finite("mean_net_bps", self.mean_net_bps)?;
        validate_non_negative("max_drawdown_pct", self.max_drawdown_pct)?;

        if let Some(gap) = self.fill_selectivity_gap_bps {
            validate_finite("fill_selectivity_gap_bps", gap)?;
        }
        if let Some(ref symbol) = self.top_symbol {
            validate_id("top_symbol", symbol, MAX_SYMBOL_LEN)?;
        }
        if let Some(share) = self.top_symbol_share_pct {
            validate_percentage("top_symbol_share_pct", share)?;
        }
        if let Some(ref table_ref) = self.questdb_table_ref {
            validate_id("questdb_table_ref", table_ref, MAX_IDENTIFIER_LEN)?;
        }
        if let Some(ref snapshot_id) = self.portfolio_snapshot_id {
            validate_id("portfolio_snapshot_id", snapshot_id, MAX_IDENTIFIER_LEN)?;
        }
        if let Some(ref receipt_ids) = self.execution_receipt_ids {
            for receipt_id in receipt_ids {
                validate_id("execution_receipt_ids", receipt_id, MAX_IDENTIFIER_LEN)?;
            }
        }
        Ok(())
    }

    /// Computes the canonical lowercase 64-hex SHA-256 `payload_digest` with `-0.0`
    /// normalized to `0.0`.
    pub fn calculated_payload_digest(&self) -> Result<String, ColdTelemetryError> {
        self.validate_fields()?;
        let input = ExecutionQualityRollupDigestInput {
            schema_version: &self.schema_version,
            generated_at: self.generated_at,
            strategy_version_id: &self.strategy_version_id,
            account_id: &self.account_id,
            venue_id: &self.venue_id,
            environment: self.environment,
            window_from: self.window_from,
            window_to: self.window_to,
            trade_count: self.trade_count,
            tp_hits: self.tp_hits,
            sl_hits: self.sl_hits,
            ttl_exits: self.ttl_exits,
            selectivity_counters: self.selectivity_counters,
            realized_half_spread_p50_bps: normalize_zero(self.realized_half_spread_p50_bps),
            realized_half_spread_p90_bps: normalize_zero(self.realized_half_spread_p90_bps),
            mean_net_bps: normalize_zero(self.mean_net_bps),
            max_drawdown_pct: normalize_zero(self.max_drawdown_pct),
            fill_selectivity_gap_bps: self.fill_selectivity_gap_bps.map(normalize_zero),
            evaluated_armed_signals: self.evaluated_armed_signals,
            missed_deep_wicks_count: self.missed_deep_wicks_count,
            top_symbol: self.top_symbol.as_deref(),
            top_symbol_share_pct: self.top_symbol_share_pct.map(normalize_zero),
            questdb_table_ref: self.questdb_table_ref.as_deref(),
            portfolio_snapshot_id: self.portfolio_snapshot_id.as_deref(),
            execution_receipt_ids: self.execution_receipt_ids.as_deref(),
            notes: self.notes.as_deref(),
            feed_validity_transitions: self.feed_validity_transitions,
            oms_reject_escalation: self.oms_reject_escalation,
        };
        Ok(canonical_hash(&input)?)
    }

    /// Normalizes signed zero floats, validates all fields, and populates `payload_digest`.
    pub fn finalize(mut self) -> Result<Self, ColdTelemetryError> {
        self.realized_half_spread_p50_bps = normalize_zero(self.realized_half_spread_p50_bps);
        self.realized_half_spread_p90_bps = normalize_zero(self.realized_half_spread_p90_bps);
        self.mean_net_bps = normalize_zero(self.mean_net_bps);
        self.max_drawdown_pct = normalize_zero(self.max_drawdown_pct);
        self.fill_selectivity_gap_bps = self.fill_selectivity_gap_bps.map(normalize_zero);
        self.top_symbol_share_pct = self.top_symbol_share_pct.map(normalize_zero);
        self.payload_digest = self.calculated_payload_digest()?;
        Ok(self)
    }

    /// Validates every field constraint and verifies `payload_digest` fail-closed.
    pub fn validate(&self) -> Result<(), ColdTelemetryError> {
        self.validate_fields()?;
        if !digest(&self.payload_digest) {
            return Err(ColdTelemetryError::InvalidPayloadDigest);
        }
        let expected = self.calculated_payload_digest()?;
        if self.payload_digest != expected {
            return Err(ColdTelemetryError::PayloadDigestMismatch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn ts(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .expect("valid RFC-3339 timestamp")
            .with_timezone(&Utc)
    }

    fn minimal_rollup() -> ExecutionQualityRollup {
        ExecutionQualityRollup {
            schema_version: EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION.to_string(),
            generated_at: ts("2026-12-09T04:00:00Z"),
            strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
            account_id: "acct:paper-bybit-tokyo-v2".to_string(),
            venue_id: "venue:bybit-usdt-perps".to_string(),
            environment: ExecutionEnvironment::Paper,
            window_from: ts("2026-12-08T04:00:00Z"),
            window_to: ts("2026-12-09T04:00:00Z"),
            trade_count: 18,
            tp_hits: 12,
            sl_hits: 2,
            ttl_exits: 4,
            selectivity_counters: SelectivityCounters {
                post_only_reject_count: 5,
                cancel_race_fill_count: 1,
                partial_fill_count: 3,
                burst_latency_applied_count: 2,
                missed_touch_queue_count: 7,
            },
            realized_half_spread_p50_bps: 1.8,
            realized_half_spread_p90_bps: 4.2,
            mean_net_bps: -2.35,
            max_drawdown_pct: 1.45,
            payload_digest: String::new(),
            fill_selectivity_gap_bps: None,
            evaluated_armed_signals: None,
            missed_deep_wicks_count: None,
            top_symbol: None,
            top_symbol_share_pct: None,
            questdb_table_ref: None,
            portfolio_snapshot_id: None,
            execution_receipt_ids: None,
            notes: None,
            feed_validity_transitions: None,
            oms_reject_escalation: None,
        }
    }

    #[test]
    fn minimal_rollup_finalizes_validates_and_omits_none_optional_fields() {
        let finalized = minimal_rollup().finalize().expect("finalize minimal");
        finalized.validate().expect("validate minimal");
        assert!(digest(&finalized.payload_digest));

        let serialized: Value = serde_json::to_value(&finalized).expect("serialize");
        let obj = serialized.as_object().expect("json object");
        assert_eq!(
            obj.len(),
            18,
            "minimal rollup must emit exactly 18 required fields"
        );
        for omitted in [
            "fill_selectivity_gap_bps",
            "evaluated_armed_signals",
            "missed_deep_wicks_count",
            "top_symbol",
            "top_symbol_share_pct",
            "questdb_table_ref",
            "portfolio_snapshot_id",
            "execution_receipt_ids",
            "notes",
            "feed_validity_transitions",
            "oms_reject_escalation",
        ] {
            assert!(
                !obj.contains_key(omitted),
                "None optional field '{omitted}' must be omitted, never emitted as null"
            );
        }

        let roundtrip: ExecutionQualityRollup =
            serde_json::from_value(serialized).expect("roundtrip deserialize");
        assert_eq!(roundtrip, finalized);
        roundtrip.validate().expect("roundtrip validates");
    }

    #[test]
    fn full_rollup_roundtrips_and_validates_all_environments() {
        for env in [
            ExecutionEnvironment::Paper,
            ExecutionEnvironment::Shadow,
            ExecutionEnvironment::LiveSmall,
            ExecutionEnvironment::Live,
        ] {
            let mut rollup = minimal_rollup();
            rollup.venue_id = "venue:binance-usdm-perps".to_string();
            rollup.environment = env;
            rollup.mean_net_bps = 14.8;
            rollup.fill_selectivity_gap_bps = Some(-3.2);
            rollup.evaluated_armed_signals = Some(142);
            rollup.missed_deep_wicks_count = Some(9);
            rollup.top_symbol = Some("SOLUSDT".to_string());
            rollup.top_symbol_share_pct = Some(22.2);
            rollup.questdb_table_ref =
                Some("questdb:monday_exec_telemetry.exec_fills_us_v1".to_string());
            rollup.portfolio_snapshot_id = Some("snap:paper-b-v2-20261209T0400".to_string());
            rollup.execution_receipt_ids =
                Some(vec!["rcpt:exec:dep-001:rev-3:activate".to_string()]);
            rollup.notes =
                Some("24h cold rollup synced to QuestDB and MondayV2 Ontology SQL.".to_string());
            rollup.feed_validity_transitions = Some(FeedValidityTransitions {
                stale_count: 2,
                crossed_count: 1,
                gapped_count: 3,
                cancel_all_triggers: 4,
            });
            rollup.oms_reject_escalation = Some(OmsRejectEscalation {
                cancel_rejected_count: 3,
                pending_fill_transitions: 1,
                expected_reject_cooldowns: 2,
                fatal_reject_halts: 0,
            });

            let finalized = rollup.finalize().expect("finalize full");
            finalized.validate().expect("validate full");
            let json_str = serde_json::to_string(&finalized).expect("json");
            let parsed: ExecutionQualityRollup = serde_json::from_str(&json_str).expect("parse");
            assert_eq!(parsed, finalized);
            parsed.validate().expect("parsed full validates");
        }
    }

    #[test]
    fn zero_trade_rollup_accepts_explicit_null_only_for_nullable_optional_fields() {
        let mut zero_trade = minimal_rollup();
        zero_trade.trade_count = 0;
        zero_trade.tp_hits = 0;
        zero_trade.sl_hits = 0;
        zero_trade.ttl_exits = 0;
        zero_trade.realized_half_spread_p50_bps = 0.0;
        zero_trade.realized_half_spread_p90_bps = 0.0;
        zero_trade.mean_net_bps = 0.0;
        zero_trade.max_drawdown_pct = 0.0;
        let finalized = zero_trade.finalize().expect("finalize zero trade");

        let mut val = serde_json::to_value(&finalized).expect("to_value");
        let obj = val.as_object_mut().expect("object");
        obj.insert("fill_selectivity_gap_bps".to_string(), Value::Null);
        obj.insert("top_symbol".to_string(), Value::Null);
        obj.insert("top_symbol_share_pct".to_string(), Value::Null);

        let parsed: ExecutionQualityRollup =
            serde_json::from_value(val).expect("nullable fields accept explicit null");
        assert_eq!(parsed.fill_selectivity_gap_bps, None);
        assert_eq!(parsed.top_symbol, None);
        assert_eq!(parsed.top_symbol_share_pct, None);
        parsed.validate().expect("zero-trade rollup validates");

        // All 7 non-nullable optional fields MUST reject explicit null on deserialization.
        for non_nullable in [
            "evaluated_armed_signals",
            "missed_deep_wicks_count",
            "questdb_table_ref",
            "portfolio_snapshot_id",
            "execution_receipt_ids",
            "notes",
            "feed_validity_transitions",
            "oms_reject_escalation",
        ] {
            let mut bad = serde_json::to_value(&finalized).expect("to_value");
            bad.as_object_mut()
                .expect("object")
                .insert(non_nullable.to_string(), Value::Null);
            let err = serde_json::from_value::<ExecutionQualityRollup>(bad)
                .expect_err("non-nullable optional field must reject explicit null");
            assert!(
                err.to_string().contains("null") || err.to_string().contains("invalid type"),
                "unexpected error for {non_nullable}: {err}"
            );
        }
    }

    #[test]
    fn negative_zero_normalizes_to_positive_zero_for_canonical_digest() {
        let mut with_pos_zero = minimal_rollup();
        with_pos_zero.realized_half_spread_p50_bps = 0.0;
        with_pos_zero.realized_half_spread_p90_bps = 0.0;
        with_pos_zero.mean_net_bps = 0.0;
        with_pos_zero.max_drawdown_pct = 0.0;
        with_pos_zero.fill_selectivity_gap_bps = Some(0.0);
        with_pos_zero.top_symbol_share_pct = Some(0.0);

        let mut with_neg_zero = with_pos_zero.clone();
        with_neg_zero.realized_half_spread_p50_bps = -0.0;
        with_neg_zero.realized_half_spread_p90_bps = -0.0;
        with_neg_zero.mean_net_bps = -0.0;
        with_neg_zero.max_drawdown_pct = -0.0;
        with_neg_zero.fill_selectivity_gap_bps = Some(-0.0);
        with_neg_zero.top_symbol_share_pct = Some(-0.0);

        let digest_pos = with_pos_zero
            .calculated_payload_digest()
            .expect("pos digest");
        let digest_neg = with_neg_zero
            .calculated_payload_digest()
            .expect("neg digest");
        assert_eq!(digest_pos, digest_neg);

        let finalized_neg = with_neg_zero.finalize().expect("finalize neg zero");
        assert!(finalized_neg.mean_net_bps.is_sign_positive());
        assert_eq!(finalized_neg.payload_digest, digest_pos);
    }

    #[test]
    fn rejects_invalid_metrics_bounds_windows_ids_and_tampered_digest() {
        // Negative non-negative metrics
        let mut bad = minimal_rollup();
        bad.realized_half_spread_p50_bps = -0.1;
        assert_eq!(
            bad.finalize().unwrap_err(),
            ColdTelemetryError::NegativeMetric("realized_half_spread_p50_bps")
        );

        let mut bad = minimal_rollup();
        bad.realized_half_spread_p90_bps = -0.01;
        assert_eq!(
            bad.finalize().unwrap_err(),
            ColdTelemetryError::NegativeMetric("realized_half_spread_p90_bps")
        );

        let mut bad = minimal_rollup();
        bad.max_drawdown_pct = -1.0;
        assert_eq!(
            bad.finalize().unwrap_err(),
            ColdTelemetryError::NegativeMetric("max_drawdown_pct")
        );

        // NaN / Inf rejection
        for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut bad = minimal_rollup();
            bad.mean_net_bps = non_finite;
            assert_eq!(
                bad.finalize().unwrap_err(),
                ColdTelemetryError::NonFiniteMetric("mean_net_bps")
            );

            let mut bad_gap = minimal_rollup();
            bad_gap.fill_selectivity_gap_bps = Some(non_finite);
            assert_eq!(
                bad_gap.finalize().unwrap_err(),
                ColdTelemetryError::NonFiniteMetric("fill_selectivity_gap_bps")
            );
        }

        // Percentage bounds [0..=100]
        for out_of_range in [-0.1, 100.1] {
            let mut bad = minimal_rollup();
            bad.top_symbol_share_pct = Some(out_of_range);
            assert_eq!(
                bad.finalize().unwrap_err(),
                ColdTelemetryError::PercentageOutOfRange("top_symbol_share_pct")
            );
        }

        // Window ordering
        let mut bad = minimal_rollup();
        bad.window_from = ts("2026-12-10T04:00:00Z");
        bad.window_to = ts("2026-12-09T04:00:00Z");
        assert_eq!(
            bad.finalize().unwrap_err(),
            ColdTelemetryError::InvalidWindow
        );

        // Unsupported schema_version
        let mut bad = minimal_rollup();
        bad.schema_version = "monday.execution_quality_rollup.v2".to_string();
        assert!(matches!(
            bad.finalize().unwrap_err(),
            ColdTelemetryError::InvalidSchemaVersion(_)
        ));

        // Empty / oversized identifiers
        let mut bad = minimal_rollup();
        bad.questdb_table_ref = Some("   ".to_string());
        assert_eq!(
            bad.finalize().unwrap_err(),
            ColdTelemetryError::EmptyField("questdb_table_ref")
        );

        let mut bad = minimal_rollup();
        bad.top_symbol = Some("X".repeat(65));
        assert_eq!(
            bad.finalize().unwrap_err(),
            ColdTelemetryError::FieldTooLong {
                field: "top_symbol",
                max: 64
            }
        );

        let mut bad = minimal_rollup();
        bad.strategy_version_id = "s".repeat(257);
        assert_eq!(
            bad.finalize().unwrap_err(),
            ColdTelemetryError::FieldTooLong {
                field: "strategy_version_id",
                max: 256
            }
        );

        let mut bad = minimal_rollup();
        bad.execution_receipt_ids = Some(vec!["rcpt:exec:ok".to_string(), "".to_string()]);
        assert_eq!(
            bad.finalize().unwrap_err(),
            ColdTelemetryError::EmptyField("execution_receipt_ids")
        );

        // Invalid digest format & tampered digest
        let finalized = minimal_rollup().finalize().expect("finalize");
        for bad_digest in [
            "abc".to_string(),
            "A".repeat(64),
            "g".repeat(64),
            format!("{}0", finalized.payload_digest),
        ] {
            let mut tampered = finalized.clone();
            tampered.payload_digest = bad_digest;
            assert_eq!(
                tampered.validate().unwrap_err(),
                ColdTelemetryError::InvalidPayloadDigest
            );
        }

        let mut tampered_metric = finalized.clone();
        tampered_metric.mean_net_bps += 0.5;
        assert_eq!(
            tampered_metric.validate().unwrap_err(),
            ColdTelemetryError::PayloadDigestMismatch
        );
    }

    #[test]
    fn rejects_unknown_fields_and_invalid_enum_or_counters_on_deserialize() {
        let finalized = minimal_rollup().finalize().expect("finalize");
        let base = serde_json::to_value(&finalized).expect("to_value");

        // Unknown top-level field
        let mut extra_top = base.clone();
        extra_top
            .as_object_mut()
            .expect("object")
            .insert("extra_top_level_field".to_string(), json!(true));
        assert!(serde_json::from_value::<ExecutionQualityRollup>(extra_top).is_err());

        // Unknown selectivity_counters field
        let mut extra_counter = base.clone();
        extra_counter["selectivity_counters"]
            .as_object_mut()
            .expect("object")
            .insert("extra_counter".to_string(), json!(0));
        assert!(serde_json::from_value::<ExecutionQualityRollup>(extra_counter).is_err());

        // Negative selectivity counter
        let mut neg_counter = base.clone();
        neg_counter["selectivity_counters"]["post_only_reject_count"] = json!(-1);
        assert!(serde_json::from_value::<ExecutionQualityRollup>(neg_counter).is_err());

        // Non-integer selectivity counter
        let mut float_counter = base.clone();
        float_counter["selectivity_counters"]["partial_fill_count"] = json!(1.5);
        assert!(serde_json::from_value::<ExecutionQualityRollup>(float_counter).is_err());

        // Missing selectivity counter key
        let mut missing_counter = base.clone();
        missing_counter["selectivity_counters"]
            .as_object_mut()
            .expect("object")
            .remove("missed_touch_queue_count");
        assert!(serde_json::from_value::<ExecutionQualityRollup>(missing_counter).is_err());

        // Invalid environment enum
        let mut bad_env = base.clone();
        bad_env["environment"] = json!("testnet");
        assert!(serde_json::from_value::<ExecutionQualityRollup>(bad_env).is_err());

        // Non-RFC3339 timestamp
        let mut bad_ts = base.clone();
        bad_ts["window_from"] = json!("2026-12-08");
        assert!(serde_json::from_value::<ExecutionQualityRollup>(bad_ts).is_err());

        // Unknown subfield or negative count inside feed_validity_transitions fails closed.
        let mut extra_fvt = base.clone();
        extra_fvt.as_object_mut().expect("object").insert(
            "feed_validity_transitions".to_string(),
            json!({
                "stale_count": 1,
                "crossed_count": 0,
                "gapped_count": 2,
                "cancel_all_triggers": 3,
                "extra": 0
            }),
        );
        assert!(serde_json::from_value::<ExecutionQualityRollup>(extra_fvt).is_err());

        let mut neg_fvt = base.clone();
        neg_fvt.as_object_mut().expect("object").insert(
            "feed_validity_transitions".to_string(),
            json!({
                "stale_count": -1,
                "crossed_count": 0,
                "gapped_count": 0,
                "cancel_all_triggers": 0
            }),
        );
        assert!(serde_json::from_value::<ExecutionQualityRollup>(neg_fvt).is_err());

        // Unknown subfield or negative count inside oms_reject_escalation fails closed.
        let mut extra_oms = base.clone();
        extra_oms.as_object_mut().expect("object").insert(
            "oms_reject_escalation".to_string(),
            json!({
                "cancel_rejected_count": 1,
                "pending_fill_transitions": 0,
                "expected_reject_cooldowns": 2,
                "fatal_reject_halts": 0,
                "extra": 0
            }),
        );
        assert!(serde_json::from_value::<ExecutionQualityRollup>(extra_oms).is_err());

        let mut neg_oms = base;
        neg_oms.as_object_mut().expect("object").insert(
            "oms_reject_escalation".to_string(),
            json!({
                "cancel_rejected_count": -1,
                "pending_fill_transitions": 0,
                "expected_reject_cooldowns": 0,
                "fatal_reject_halts": 0
            }),
        );
        assert!(serde_json::from_value::<ExecutionQualityRollup>(neg_oms).is_err());
    }
}
