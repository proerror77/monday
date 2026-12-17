//! Frozen cold execution quality telemetry contract (`monday.execution_quality_rollup.v1`).
//!
//! Aligns byte-for-byte with `#/$defs/executionQualityRollup` in
//! `monday-foundry-solution/contracts/monday-cold-execution-telemetry.v1.schema.json`.
//! Strictly cold/offline: never imported into live order loops to perform Foundry calls
//! (ADR-0005, §7.3).

#![forbid(unsafe_code)]

use crate::account_ledger_projection::is_valid_signed_decimal_str;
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

/// Maximum character length for on-chain venue identifiers in `#/$defs/onchainStateCheck`.
pub const MAX_ONCHAIN_VENUE_LEN: usize = 128;

/// Maximum character length for CAIP-2 `chain_ref` identifiers in `#/$defs/onchainStateCheck`.
pub const MAX_CHAIN_REF_LEN: usize = 80;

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
    #[error("{field} must be a canonical signed decimal string, got '{value}'")]
    InvalidSignedDecimal { field: &'static str, value: String },
    #[error("onchain_state_checks.chain_id must be >= 1")]
    InvalidOnchainChainId,
    #[error("onchain_state_checks.chain_ref is invalid or conflicts with chain_id: '{0}'")]
    InvalidOnchainChainRef(String),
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

/// Exact-decimal multi-horizon fill markouts (net of fees, vs own-order-excluded Top-16
/// microprice) aligned with `#/$defs/fillMarkoutsBps`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillMarkoutsBps {
    pub h0s: String,
    pub h1s: String,
    pub h2s: String,
    pub h4s: String,
    pub h8s: String,
    pub h16s: String,
    pub sample_count: u64,
}

impl FillMarkoutsBps {
    /// Validates all 6 horizon strings against `#/$defs/signedDecimalString`.
    pub fn validate(&self) -> Result<(), ColdTelemetryError> {
        for (field, value) in [
            ("fill_markouts_bps.h0s", self.h0s.as_str()),
            ("fill_markouts_bps.h1s", self.h1s.as_str()),
            ("fill_markouts_bps.h2s", self.h2s.as_str()),
            ("fill_markouts_bps.h4s", self.h4s.as_str()),
            ("fill_markouts_bps.h8s", self.h8s.as_str()),
            ("fill_markouts_bps.h16s", self.h16s.as_str()),
        ] {
            if !is_valid_signed_decimal_str(value) {
                return Err(ColdTelemetryError::InvalidSignedDecimal {
                    field,
                    value: value.to_string(),
                });
            }
        }
        Ok(())
    }
}

/// Per-chain on-chain feed finality, reorg resync, windowed RPC state self-check drift,
/// and bloom retry counters aligned with `#/$defs/onchainStateCheck`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnchainStateCheck {
    pub chain_id: u64,
    pub venue: String,
    pub reorg_resync_count: u64,
    pub window_drift_count: u64,
    pub bloom_retry_timeouts: u64,
    pub last_verified_block: u64,
    /// Optional CAIP-2 namespaced chain identity (e.g. `solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp`,
    /// `solana:mainnet`, `eip155:1`). Required when `chain_id == 0` for non-EVM chains.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_option"
    )]
    pub chain_ref: Option<String>,
}

impl OnchainStateCheck {
    /// Constructs a non-EVM Solana `OnchainStateCheck` (`chain_id = 0`) anchored by a CAIP-2 `chain_ref`.
    pub fn solana(
        chain_ref: impl Into<String>,
        venue: impl Into<String>,
        reorg_resync_count: u64,
        window_drift_count: u64,
        bloom_retry_timeouts: u64,
        last_verified_slot: u64,
    ) -> Self {
        Self {
            chain_id: 0,
            venue: venue.into(),
            reorg_resync_count,
            window_drift_count,
            bloom_retry_timeouts,
            last_verified_block: last_verified_slot,
            chain_ref: Some(chain_ref.into()),
        }
    }

    /// Validates chain identity (`chain_id >= 1` for EVM or validated CAIP-2 `chain_ref` for non-EVM)
    /// and canonical `venue` length `[1..=128]`.
    pub fn validate(&self) -> Result<(), ColdTelemetryError> {
        match self.chain_ref.as_deref() {
            None => {
                if self.chain_id < 1 {
                    return Err(ColdTelemetryError::InvalidOnchainChainId);
                }
            }
            Some(chain_ref) => validate_caip2_chain_ref(self.chain_id, chain_ref)?,
        }
        validate_id(
            "onchain_state_checks.venue",
            &self.venue,
            MAX_ONCHAIN_VENUE_LEN,
        )
    }
}

fn is_base58_char(byte: u8) -> bool {
    matches!(
        byte,
        b'1'..=b'9' | b'A'..=b'H' | b'J'..=b'N' | b'P'..=b'Z' | b'a'..=b'k' | b'm'..=b'z'
    )
}

fn validate_caip2_chain_ref(chain_id: u64, chain_ref: &str) -> Result<(), ColdTelemetryError> {
    let invalid = || ColdTelemetryError::InvalidOnchainChainRef(chain_ref.to_string());
    if chain_ref.is_empty() || chain_ref.len() > MAX_CHAIN_REF_LEN {
        return Err(invalid());
    }
    let Some((namespace, reference)) = chain_ref.split_once(':') else {
        return Err(invalid());
    };
    if reference.contains(':') || namespace.is_empty() || reference.is_empty() {
        return Err(invalid());
    }
    let ns_bytes = namespace.as_bytes();
    if !(ns_bytes[0].is_ascii_lowercase() || ns_bytes[0].is_ascii_digit())
        || !ns_bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(invalid());
    }
    if !reference
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(invalid());
    }
    match namespace {
        "eip155" => {
            if reference.starts_with('0') {
                return Err(invalid());
            }
            let parsed: u64 = reference.parse().map_err(|_| invalid())?;
            if parsed < 1 || chain_id != parsed {
                return Err(invalid());
            }
        }
        "solana" => {
            if chain_id != 0 {
                return Err(invalid());
            }
            let named = matches!(reference, "mainnet" | "devnet" | "testnet");
            let genesis_b58 = (32..=44).contains(&reference.len())
                && reference.bytes().all(is_base58_char);
            if !named && !genesis_b58 {
                return Err(invalid());
            }
        }
        _ => {
            if chain_id != 0 {
                return Err(invalid());
            }
        }
    }
    Ok(())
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
    /// Non-nullable optional field (`#/$defs/fillMarkoutsBps`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_option"
    )]
    pub fill_markouts_bps: Option<FillMarkoutsBps>,
    /// Non-nullable optional field (`array<#/$defs/onchainStateCheck>`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_option"
    )]
    pub onchain_state_checks: Option<Vec<OnchainStateCheck>>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    fill_markouts_bps: Option<&'a FillMarkoutsBps>,
    #[serde(skip_serializing_if = "Option::is_none")]
    onchain_state_checks: Option<&'a [OnchainStateCheck]>,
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
        if let Some(ref markouts) = self.fill_markouts_bps {
            markouts.validate()?;
        }
        if let Some(ref checks) = self.onchain_state_checks {
            for check in checks {
                check.validate()?;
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
            fill_markouts_bps: self.fill_markouts_bps.as_ref(),
            onchain_state_checks: self.onchain_state_checks.as_deref(),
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
#[path = "cold_telemetry_tests.rs"]
mod tests;
