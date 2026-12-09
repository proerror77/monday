//! Pluggable off-hot-path cold telemetry sinks (`QuestDbIlpSink` and `MondayV2RollupSink`).
//!
//! Strictly external to live execution crates per ADR-0005 and §7.3:
//! `hft-foundry-seam` is leaf-only and never imported by `hft-engine`, `hft-runtime`,
//! or `hft-live`.

#![forbid(unsafe_code)]

pub mod monday_v2_rollup;
pub mod questdb_ilp;

pub use monday_v2_rollup::{
    has_execution_health_anomaly, project_rollup_to_domain_records, push_rollup_to_domains,
    rollup_artifact_filename, sanitize_rollup_notes, MondayV2RollupConfig, MondayV2RollupSink,
    ProjectedRollupRecords,
};
pub use questdb_ilp::{
    encode_ilp_line, encode_ilp_record, IlpFieldValue, QuestDbIlpConfig, QuestDbIlpSink,
    QuestDbIlpTransport, QuestDbTableNames,
};

use crate::SeamError;
use hft_governance_contracts::cold_telemetry::{ExecutionEnvironment, ExecutionQualityRollup};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;

/// Environment flag set on live trading VPS hosts; off-box QuestDB ILP sinks fail closed when active.
pub const LIVE_TRADING_VPS_ENV_VAR: &str = "HFT_LIVE_TRADING_VPS";

/// Verifies the current process is NOT running on a live trading VPS host.
pub fn ensure_off_box_environment() -> Result<(), SeamError> {
    let raw = std::env::var(LIVE_TRADING_VPS_ENV_VAR).ok();
    check_off_box_env_value(raw.as_deref())
}

pub(crate) fn check_off_box_env_value(value: Option<&str>) -> Result<(), SeamError> {
    if let Some(raw) = value {
        let trimmed = raw.trim();
        if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
            return Err(SeamError::Validation(format!(
                "refusing off-box cold telemetry ingestion because {LIVE_TRADING_VPS_ENV_VAR} is set (ADR-0005 / §7.3)"
            )));
        }
    }
    Ok(())
}

/// Cold top-of-book tick event for off-box QuestDB microsecond `ASOF JOIN` queries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColdTickEvent {
    pub venue_id: String,
    pub symbol: String,
    pub environment: ExecutionEnvironment,
    pub ts_us: i64,
    pub bid_px: f64,
    pub ask_px: f64,
    pub mid_px: f64,
    pub spread_bps: f64,
    pub seq: u64,
}

/// Cold order lifecycle event for off-box QuestDB execution latency attribution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColdOrderEvent {
    pub venue_id: String,
    pub account_id: String,
    pub strategy_version_id: String,
    pub symbol: String,
    pub side: String,
    pub event_type: String,
    pub environment: ExecutionEnvironment,
    pub ts_us: i64,
    pub order_id: String,
    pub price: f64,
    pub qty: f64,
    pub latency_us: u64,
}

/// Cold fill event for off-box QuestDB slippage and adverse-selection `ASOF JOIN` SQL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColdFillEvent {
    pub venue_id: String,
    pub account_id: String,
    pub strategy_version_id: String,
    pub symbol: String,
    pub side: String,
    pub exit_reason: String,
    pub environment: ExecutionEnvironment,
    pub ts_us: i64,
    pub order_id: String,
    pub fill_id: String,
    pub fill_px: f64,
    pub mid_px: f64,
    pub qty: f64,
    pub realized_half_spread_bps: f64,
    pub net_bps: f64,
    pub fee_bps: f64,
    pub is_partial: bool,
}

/// Tagged cold telemetry record accepted by [`ColdTelemetrySink`] implementations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ColdTelemetryRecord {
    Tick(ColdTickEvent),
    Order(Box<ColdOrderEvent>),
    Fill(Box<ColdFillEvent>),
    Rollup(Box<ExecutionQualityRollup>),
}

impl ColdTelemetryRecord {
    pub fn tick(event: ColdTickEvent) -> Self {
        Self::Tick(event)
    }

    pub fn order(event: ColdOrderEvent) -> Self {
        Self::Order(Box::new(event))
    }

    pub fn fill(event: ColdFillEvent) -> Self {
        Self::Fill(Box::new(event))
    }

    pub fn rollup(rollup: ExecutionQualityRollup) -> Self {
        Self::Rollup(Box::new(rollup))
    }
}

impl From<ColdTickEvent> for ColdTelemetryRecord {
    fn from(value: ColdTickEvent) -> Self {
        Self::Tick(value)
    }
}

impl From<ColdOrderEvent> for ColdTelemetryRecord {
    fn from(value: ColdOrderEvent) -> Self {
        Self::Order(Box::new(value))
    }
}

impl From<ColdFillEvent> for ColdTelemetryRecord {
    fn from(value: ColdFillEvent) -> Self {
        Self::Fill(Box::new(value))
    }
}

impl From<ExecutionQualityRollup> for ColdTelemetryRecord {
    fn from(value: ExecutionQualityRollup) -> Self {
        Self::Rollup(Box::new(value))
    }
}

/// Receipt returned by a [`ColdTelemetrySink`] after a fail-closed batch flush.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SinkReceipt {
    pub sink_name: String,
    pub accepted_records: usize,
    pub skipped_records: usize,
    pub batches_flushed: usize,
    pub bytes_written: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub payload_digests: Vec<String>,
}

/// Boxed future returned by [`ColdTelemetrySink::emit_batch`] without requiring `async-trait`.
pub type SinkFuture<'a> = Pin<Box<dyn Future<Output = Result<SinkReceipt, SeamError>> + Send + 'a>>;

/// Off-hot-path cold telemetry destination.
pub trait ColdTelemetrySink: Send + Sync {
    fn name(&self) -> &'static str;
    fn emit_batch<'a>(&'a self, records: &'a [ColdTelemetryRecord]) -> SinkFuture<'a>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_box_guard_rejects_truthy_live_vps_flag_and_allows_unset_or_zero() {
        check_off_box_env_value(None).expect("unset allowed");
        check_off_box_env_value(Some("")).expect("empty allowed");
        check_off_box_env_value(Some("0")).expect("0 allowed");
        check_off_box_env_value(Some("false")).expect("false allowed");

        for active in ["1", " 1 ", "true", "TRUE", "True"] {
            let err = check_off_box_env_value(Some(active))
                .expect_err("live trading VPS flag must fail closed");
            assert!(err.to_string().contains(LIVE_TRADING_VPS_ENV_VAR));
        }
    }
}
