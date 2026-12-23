//! External one-way/pull-based operational seam bridging Monday to Monday Ontology V2.
//!
//! Strictly out-of-band: never imported by `hft-live` or live hot-path crates, never
//! touches the order path, and never accepts push webhooks from Foundry (ADR-0005, §7.3).

#![forbid(unsafe_code)]

pub mod bundle_sign;
pub mod executor;
pub mod exporter;
pub mod mev_bundle;
pub mod redact;
pub mod seam_schema;
pub mod telemetry;
pub mod xs_policy_bundle;

use thiserror::Error;

/// Top-level error returned by `hft-foundry-seam` operations.
#[derive(Debug, Error)]
pub enum SeamError {
    #[error("filesystem safety error: {0}")]
    Fs(#[from] hft_fs_safety::FsSafetyError),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("governance contract error: {0}")]
    Governance(#[from] hft_governance_contracts::GovernanceError),
    #[error("runtime bundle error: {0}")]
    RuntimeBundle(#[from] hft_governance_contracts::runtime_bundle::RuntimeBundleError),
    #[error("attribution verification error: {0}")]
    Attribution(#[from] hft_governance_contracts::attribution::AttributionError),
    #[error("cold telemetry contract error: {0}")]
    ColdTelemetry(#[from] hft_governance_contracts::cold_telemetry::ColdTelemetryError),
    #[error("redaction violation: {0}")]
    RedactionViolation(String),
    #[error("single-writer hygiene violation: {0}")]
    SingleWriterViolation(String),
    #[error("manifest schema error: {0}")]
    Schema(String),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("executor error: {0}")]
    Executor(String),
    #[error("Foundry HTTP error: {0}")]
    Http(String),
    #[error("I/O error: {0}")]
    Io(String),
}
