//! Native MondayV3 `TradingMandate` pull-based governance executor and durable receipt loop.
//!
//! Polls Foundry (`MondayV3`) for `TradingMandate` objects in actionable states
//! (`Activating`, `SuspensionRequested`, `RetirementRequested`), independently verifies
//! `InspectMandateReadiness` + `CompileMandateToRustBundle`, materializes the compiled
//! `monday.runtime_bundle.v1` contract atomically on host disk, runs allow-listed host
//! activation/readback commands (no shell interpolation), persists a durable local receipt
//! BEFORE posting, and closes the loop via `RecordExecutionReceipt` + `RecordMandate*`.

#![forbid(unsafe_code)]

mod receipt;
pub use receipt::replay_v3_receipt;

use super::client::FoundryHttpClient;
use super::types::{
    validate_command_template, CommandAllowlist, CommandTemplate, FoundryTargetConfig,
};
use super::{lock_receipt_directory, require_vacant};
use crate::redact::{assert_no_secrets, redact_text, sanitize_json_value};
use crate::seam_schema::{is_sha256_hex, is_valid_ontology_key, sanitize_key_fragment};
use crate::SeamError;
use chrono::{DateTime, Utc};
use hft_fs_safety::{
    ensure_real_directory, read_bound_regular, sha256_bytes, write_atomic_noclobber,
    write_json_atomic, WritePolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const V3_RECEIPT_SCHEMA: &str = "monday-v3-mandate-receipt/v1";
const V3_HEARTBEAT_EVIDENCE_SCHEMA: &str = "monday-v3-mandate-heartbeat-evidence/v1";
const V3_HEARTBEAT_OPERATION_ID: &str = "monday-executor:HeartbeatMandate";
const MAX_HEARTBEAT_EVIDENCE_BYTES: u64 = 256 * 1024;

pub fn is_source_mirror_key(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    lower.starts_with("src:")
        || lower.starts_with("sync:")
        || lower.starts_with("ledger:")
        || lower.starts_with("rollup:")
        || lower.starts_with("mirror:")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MandateIntentKind {
    Activating,
    SuspensionRequested,
    RetirementRequested,
}

impl MandateIntentKind {
    pub fn from_state(state: &str) -> Option<Self> {
        match state {
            "Activating" => Some(Self::Activating),
            "SuspensionRequested" => Some(Self::SuspensionRequested),
            "RetirementRequested" => Some(Self::RetirementRequested),
            _ => None,
        }
    }

    pub const fn state_str(self) -> &'static str {
        match self {
            Self::Activating => "Activating",
            Self::SuspensionRequested => "SuspensionRequested",
            Self::RetirementRequested => "RetirementRequested",
        }
    }

    pub const fn operation_name(self) -> &'static str {
        match self {
            Self::Activating => "ActivateMandate",
            Self::SuspensionRequested => "SuspendMandate",
            Self::RetirementRequested => "RetireMandate",
        }
    }

    pub const fn slug(self) -> &'static str {
        match self {
            Self::Activating => "activate",
            Self::SuspensionRequested => "suspend",
            Self::RetirementRequested => "retire",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TradingMandateRecord {
    pub mandate_id: String,
    #[serde(default)]
    pub title: Option<String>,
    pub state: String,
    pub revision: String,
    pub program_ref: String,
    pub portfolio_ref: String,
    pub risk_policy_ref: String,
    #[serde(default)]
    pub compute_endpoint_resource_id: Option<String>,
    pub environment: String,
    #[serde(default)]
    pub desired_state: Option<String>,
    #[serde(default)]
    pub observed_state: Option<String>,
    #[serde(default)]
    pub observed_at: Option<String>,
    pub config_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MandateReadiness {
    pub mandate_id: String,
    pub state: String,
    pub upstream_healthy: bool,
    pub risk_policy_valid: bool,
    pub ledger_reconciled: bool,
    pub blocking_review_count: u64,
    #[serde(default)]
    pub blocking_venue_api_notice_count: u64,
    #[serde(default)]
    pub drift_free: bool,
    #[serde(default)]
    pub heartbeat_stale: bool,
    #[serde(default)]
    pub live_eligible: bool,
    pub promotion_velocity_locked: Option<bool>,
    #[serde(default)]
    pub has_sealed_evaluation: bool,
    pub governance_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledHardRiskEnvelope {
    pub allow_live_execution: bool,
    #[serde(default)]
    pub max_order_notional_usd: Option<f64>,
    #[serde(default)]
    pub max_slippage_bps: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledMandateBundle {
    pub schema_version: String,
    pub mandate_id: String,
    pub program_id: String,
    pub environment: String,
    pub rust_execution_archetype: String,
    pub compatible: bool,
    #[serde(default)]
    pub compatibility_issues: Vec<String>,
    pub config_digest: String,
    pub hard_risk_envelope: CompiledHardRiskEnvelope,
}

#[derive(Debug, Clone)]
pub struct V3MandateIntent {
    pub mandate: TradingMandateRecord,
    pub readiness: MandateReadiness,
    pub compiled: CompiledMandateBundle,
    pub compiled_raw: Value,
}

#[derive(Debug, Clone)]
pub struct V3ExecuteOptions {
    pub receipt_dir: PathBuf,
    pub bundle_dir: PathBuf,
    pub executor_id: String,
    pub provider_ref: String,
    pub allowlist: CommandAllowlist,
    pub foundry: FoundryTargetConfig,
    pub allow_live: bool,
    pub dry_run: bool,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V3ExecuteMandateReport {
    pub mandate_id: String,
    pub revision: String,
    pub environment: String,
    pub operation_id: String,
    pub receipt_id: String,
    pub config_digest: String,
    pub bundle_path: PathBuf,
    pub receipt_path: PathBuf,
    pub status: String,
    pub observed_state: String,
    pub confirmation_action: String,
    pub submitted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V3HeartbeatReport {
    pub mandate_id: String,
    pub revision: String,
    pub operation_id: String,
    pub observed_state: String,
    pub observed_digest: Option<String>,
    pub observed_at: String,
    pub evidence_digest: String,
    pub evidence_path: PathBuf,
    pub submitted: bool,
}

// A missing field can select a wire format. An explicit null must not do so.
fn present_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct HostReadbackFields {
    #[serde(rename = "mandateId", default, deserialize_with = "present_string")]
    mandate_id: Option<String>,
    #[serde(rename = "observedState", default, deserialize_with = "present_string")]
    observed_state: Option<String>,
    #[serde(rename = "configDigest", default, deserialize_with = "present_string")]
    config_digest: Option<String>,
    #[serde(rename = "externalId")]
    external_id: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    schema: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    result: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    bundle_hash: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    mode: Option<String>,
    nonce_consumed: Option<bool>,
    audit_activated: Option<bool>,
    activation_feedback_signature_present: Option<bool>,
    service_enabled: Option<bool>,
    automatic_restart_enabled: Option<bool>,
    live_small_enabled: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostState {
    Active,
    Suspended,
    // An explicit stop can confirm either stop intent. A pause cannot confirm retirement.
    Stopped,
    Retired,
    Unknown,
}

impl HostState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspended | Self::Stopped => "suspended",
            Self::Retired => "retired",
            Self::Unknown => "unknown",
        }
    }
}

struct HostReadbackObservation {
    observed_state: HostState,
    config_digest: String,
    external_id: Option<String>,
}

impl HostReadbackObservation {
    fn parse(
        stdout: &str,
        mandate_id: &str,
        expected_digest: &str,
        environment: &str,
    ) -> Result<Self, SeamError> {
        let invalid = || SeamError::Validation("missing matching V3 host observation".into());
        let fields: HostReadbackFields = serde_json::from_str(stdout).map_err(|_| invalid())?;
        if fields
            .mandate_id
            .as_deref()
            .is_some_and(|id| id != mandate_id)
        {
            return Err(invalid());
        }
        let state = fields
            .observed_state
            .map(|s| match s.to_ascii_lowercase().as_str() {
                "active" | "running" | "ok" => HostState::Active,
                "suspended" | "paused" => HostState::Suspended,
                "stopped" => HostState::Stopped,
                "retired" | "absent" => HostState::Retired,
                _ => HostState::Unknown,
            });
        let (observed_state, config_digest) = match fields.schema.as_deref() {
            Some("monday.hft_trading_ecs_readback.v1") => {
                let digest = fields.bundle_hash.ok_or_else(invalid)?;
                // readback_cutover emits only governed Paper or Shadow activation evidence.
                if fields.result.as_deref() != Some("active_governed")
                    || !matches!(
                        (environment, fields.mode.as_deref()),
                        ("paper", Some("Paper")) | ("shadow", Some("Shadow"))
                    )
                    || fields.nonce_consumed != Some(true)
                    || fields.audit_activated != Some(true)
                    || fields.activation_feedback_signature_present != Some(true)
                    || fields.service_enabled != Some(false)
                    || fields.automatic_restart_enabled != Some(false)
                    || fields.live_small_enabled != Some(false)
                    || !is_sha256_hex(&digest)
                    || digest != expected_digest
                    || state.is_some_and(|s| s != HostState::Active)
                    || fields.config_digest.is_some_and(|d| d != digest)
                {
                    return Err(invalid());
                }
                (HostState::Active, digest)
            }
            None if fields.bundle_hash.is_none() && fields.result.is_none() => {
                let state = state.ok_or_else(invalid)?;
                let digest = fields
                    .config_digest
                    .filter(|d| is_sha256_hex(d))
                    .ok_or_else(|| {
                        SeamError::Validation("missing or invalid observed configDigest".into())
                    })?;
                // A two-field observation has only the digest to identify its target.
                // An explicit mandateId can also report drift, including during a stop.
                if fields.mandate_id.is_none() && digest != expected_digest {
                    return Err(invalid());
                }
                (state, digest)
            }
            _ => return Err(invalid()),
        };
        Ok(Self {
            observed_state,
            config_digest,
            external_id: fields.external_id,
        })
    }
}

fn parse_mandate(item: Value) -> Result<TradingMandateRecord, SeamError> {
    let mut props = item
        .get("properties")
        .cloned()
        .unwrap_or_else(|| item.clone());
    let id = props["mandateId"].as_str().unwrap_or_default();
    if id.trim().is_empty()
        || item
            .get("ref")
            .is_some_and(|r| r["type"] != "TradingMandate" || r["id"] != id)
    {
        return Err(SeamError::Validation(
            "TradingMandate identity mismatch".into(),
        ));
    }
    let rev = item
        .get("revision")
        .or_else(|| props.get("revision"))
        .and_then(|v| match v {
            Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
            Value::Number(n) if n.is_u64() => Some(n.to_string()),
            _ => None,
        })
        .ok_or_else(|| SeamError::Validation("missing TradingMandate revision".into()))?;
    props["revision"] = Value::String(rev);
    Ok(serde_json::from_value(props)?)
}

fn v3_receipt_id(mandate_id: &str, revision: &str, kind: MandateIntentKind) -> String {
    let digest = sha256_bytes(format!("{mandate_id}\0{revision}\0{}", kind.slug()).as_bytes());
    format!("rcpt:v3:{}", &digest[..32])
}

fn v3_external_id(mandate_id: &str, revision: &str) -> String {
    let digest = sha256_bytes(format!("{mandate_id}\0{revision}").as_bytes());
    format!("monday:v3:{}", &digest[..24])
}

fn v3_heartbeat_idempotency_key(mandate_id: &str, now: DateTime<Utc>) -> String {
    let digest = sha256_bytes(mandate_id.as_bytes());
    format!("exec:v3:hb:{}:{}", &digest[..24], now.timestamp())
}

/// Independently verifies every MondayV3 governance, compiler compatibility, digest,
/// and live-execution gate BEFORE writing any bundle or spawning any host command.
pub fn verify_v3_mandate_before_execution(
    intent: &V3MandateIntent,
    allow_live: bool,
) -> Result<MandateIntentKind, SeamError> {
    let m = &intent.mandate;
    receipt::sequence(&m.revision)?;
    if !is_valid_ontology_key(&m.mandate_id)
        || is_source_mirror_key(&m.mandate_id)
        || m.mandate_id.contains('/')
    {
        return Err(SeamError::Validation(format!(
            "invalid mandateId '{}'",
            redact_text(&m.mandate_id)
        )));
    }
    if !is_sha256_hex(&m.config_digest) {
        return Err(SeamError::Validation(
            "TradingMandate configDigest must be a valid 64-hex SHA-256".into(),
        ));
    }
    let kind = MandateIntentKind::from_state(&m.state).ok_or_else(|| {
        SeamError::Validation(format!(
            "TradingMandate '{}' state '{}' is not actionable",
            redact_text(&m.mandate_id),
            redact_text(&m.state)
        ))
    })?;

    if intent.readiness.mandate_id != m.mandate_id || intent.readiness.state != m.state {
        return Err(SeamError::Validation(
            "InspectMandateReadiness disagrees with TradingMandate identity or state".into(),
        ));
    }
    if !intent.readiness.governance_only {
        return Err(SeamError::Validation(
            "InspectMandateReadiness must confirm governanceOnly=true".into(),
        ));
    }

    if kind == MandateIntentKind::Activating {
        if intent.readiness.promotion_velocity_locked != Some(false) {
            return Err(SeamError::Validation(
                "activation requires explicit promotionVelocityLocked=false".into(),
            ));
        }
        if !matches!(
            m.environment.as_str(),
            "shadow" | "paper" | "live" | "live_small"
        ) {
            return Err(SeamError::Validation(
                "unknown activation environment".into(),
            ));
        }
        if !intent.readiness.risk_policy_valid
            || !intent.readiness.ledger_reconciled
            || intent.readiness.blocking_review_count > 0
            || intent.readiness.blocking_venue_api_notice_count > 0
            || !intent.readiness.upstream_healthy
            || !intent.readiness.drift_free
            || intent.readiness.heartbeat_stale
        {
            return Err(SeamError::Validation(format!(
                "Mandate '{}' blocked by readiness gate (risk={}, ledger={}, reviews={}, venue_api={}, upstream={}, drift_free={}, heartbeat_stale={})",
                redact_text(&m.mandate_id),
                intent.readiness.risk_policy_valid,
                intent.readiness.ledger_reconciled,
                intent.readiness.blocking_review_count,
                intent.readiness.blocking_venue_api_notice_count,
                intent.readiness.upstream_healthy,
                intent.readiness.drift_free,
                intent.readiness.heartbeat_stale
            )));
        }
        if !intent.compiled.compatible || !intent.compiled.compatibility_issues.is_empty() {
            return Err(SeamError::Validation(format!(
                "CompileMandateToRustBundle reported incompatible mandate: {:?}",
                intent.compiled.compatibility_issues
            )));
        }
        if intent.compiled.mandate_id != m.mandate_id
            || intent.compiled.config_digest != m.config_digest
            || intent.compiled.environment != m.environment
        {
            return Err(SeamError::Validation(
                "CompileMandateToRustBundle mandateId, environment, or configDigest mismatch"
                    .into(),
            ));
        }
        let is_live_env = matches!(m.environment.as_str(), "live" | "live_small");
        let requests_live = is_live_env || intent.compiled.hard_risk_envelope.allow_live_execution;
        if requests_live && !intent.readiness.has_sealed_evaluation {
            return Err(SeamError::Validation(
                "live activation requires hasSealedEvaluation=true".into(),
            ));
        }
        if requests_live && (!allow_live || !intent.readiness.live_eligible) {
            return Err(SeamError::Validation(
                "Fail-closed: live/live_small execution refused without explicit --allow-live and liveEligible=true".into(),
            ));
        }
        if is_live_env && !intent.compiled.hard_risk_envelope.allow_live_execution {
            return Err(SeamError::Validation(
                "Fail-closed: live/live_small mandate requires hardRiskEnvelope.allowLiveExecution=true".into(),
            ));
        }
    }

    Ok(kind)
}

pub async fn fetch_v3_mandate_intent(
    client: &FoundryHttpClient,
    mandate_id: &str,
) -> Result<V3MandateIntent, SeamError> {
    let raw = client
        .fetch_object("TradingMandate", "mandateId", mandate_id)
        .await?;
    hydrate_v3_mandate_intent(client, parse_mandate(raw)?).await
}

pub async fn poll_v3_actionable_mandates(
    client: &FoundryHttpClient,
) -> Result<Vec<V3MandateIntent>, SeamError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for state in [
        MandateIntentKind::Activating.state_str(),
        MandateIntentKind::SuspensionRequested.state_str(),
        MandateIntentKind::RetirementRequested.state_str(),
    ] {
        let items = client
            .query_objects(json!({
                "type": "TradingMandate",
                "where": { "state": state }
            }))
            .await?;
        for item in items {
            let mandate = parse_mandate(item)?;
            if mandate.state != state {
                return Err(SeamError::Validation(
                    "TradingMandate state differs from query".into(),
                ));
            }
            if !seen.insert(mandate.mandate_id.clone()) {
                return Err(SeamError::Validation(
                    "duplicate mandateId in V3 poll".into(),
                ));
            }
            out.push(hydrate_v3_mandate_intent(client, mandate).await?);
        }
    }
    Ok(out)
}

/// Returns true when an active governed (`gov:`) TradingMandate needs a periodic read-only host readback heartbeat.
pub fn mandate_needs_heartbeat(
    mandate: &TradingMandateRecord,
    now: DateTime<Utc>,
    heartbeat_interval_secs: u64,
) -> bool {
    if heartbeat_interval_secs == 0 || is_source_mirror_key(&mandate.mandate_id) {
        return false;
    }
    if mandate.desired_state.as_deref() != Some("active") {
        return false;
    }
    if !matches!(
        mandate.state.as_str(),
        "ShadowProbing" | "PaperSimulating" | "LiveGuarded"
    ) {
        return false;
    }
    let Some(raw_obs) = mandate.observed_at.as_deref() else {
        return true;
    };
    let Ok(parsed) = DateTime::parse_from_rfc3339(raw_obs) else {
        return true;
    };
    let age_secs = now
        .signed_duration_since(parsed.with_timezone(&Utc))
        .num_seconds();
    age_secs >= i64::try_from(heartbeat_interval_secs).unwrap_or(i64::MAX)
}

/// Polls Foundry for active governed (`gov:`) TradingMandates eligible for read-only readback heartbeats.
/// Read-only source pipeline mandates (`src:/sync:/ledger:/rollup:/mirror:`) are strictly excluded.
pub async fn poll_v3_active_governed_mandates(
    client: &FoundryHttpClient,
) -> Result<Vec<TradingMandateRecord>, SeamError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for state in ["ShadowProbing", "PaperSimulating", "LiveGuarded"] {
        let items = client
            .query_objects(json!({
                "type": "TradingMandate",
                "where": { "state": state, "desiredState": "active" }
            }))
            .await?;
        for item in items {
            let mandate = parse_mandate(item)?;
            if mandate.state != state {
                return Err(SeamError::Validation(
                    "TradingMandate state differs from active heartbeat query".into(),
                ));
            }
            if is_source_mirror_key(&mandate.mandate_id) {
                continue;
            }
            if !seen.insert(mandate.mandate_id.clone()) {
                return Err(SeamError::Validation(
                    "duplicate mandateId in V3 active heartbeat poll".into(),
                ));
            }
            out.push(mandate);
        }
    }
    Ok(out)
}

/// Performs a strictly read-only host readback on an active governed TradingMandate,
/// persists the redacted readback evidence content-addressed under
/// `<receipt_dir>/heartbeats/<evidence_digest>.json` before submitting, and posts
/// `RecordMandateHeartbeat` to refresh `observedState`, `observedAt`, `observedDigest`,
/// and `syncDriftStatus`. Never invokes `activate`, `suspend`, or `retire`, and never
/// mutates runtime strategy bundles or creates extra `ExecutionReceipt` rows.
pub async fn heartbeat_v3_mandate(
    client: &FoundryHttpClient,
    mandate: &TradingMandateRecord,
    opts: &V3ExecuteOptions,
) -> Result<V3HeartbeatReport, SeamError> {
    if !is_valid_ontology_key(&mandate.mandate_id) || is_source_mirror_key(&mandate.mandate_id) {
        return Err(SeamError::Validation(format!(
            "cannot heartbeat non-governed or invalid mandateId '{}'",
            redact_text(&mandate.mandate_id)
        )));
    }
    if mandate.desired_state.as_deref() != Some("active")
        || !matches!(
            mandate.state.as_str(),
            "ShadowProbing" | "PaperSimulating" | "LiveGuarded"
        )
    {
        return Err(SeamError::Validation(format!(
            "cannot heartbeat mandate '{}' in state '{}' with desiredState {:?}",
            redact_text(&mandate.mandate_id),
            redact_text(&mandate.state),
            mandate.desired_state.as_deref()
        )));
    }
    if opts.executor_id.trim().is_empty() {
        return Err(SeamError::Validation("executor_id cannot be empty".into()));
    }

    let bundle_path = opts.bundle_dir.join(format!(
        "{}.bundle.json",
        sanitize_key_fragment(&mandate.mandate_id)
    ));
    let external_id = v3_external_id(&mandate.mandate_id, &mandate.revision);
    let idempotency_key = v3_heartbeat_idempotency_key(&mandate.mandate_id, opts.now);

    let readback = run_v3_allowlisted(
        &opts.allowlist.readback,
        mandate,
        &bundle_path,
        &external_id,
        &idempotency_key,
        "",
    )?;

    let rb_code = readback.status.code().unwrap_or(-1);
    let rb_stdout = String::from_utf8_lossy(&readback.stdout);
    let rb_stderr = String::from_utf8_lossy(&readback.stderr);
    let parsed_rb = if rb_code == 0 {
        HostReadbackObservation::parse(
            &rb_stdout,
            &mandate.mandate_id,
            &mandate.config_digest,
            &mandate.environment,
        )
        .ok()
    } else {
        None
    };

    let (observed_state, observed_digest) = match parsed_rb {
        Some(o) if o.observed_state != HostState::Unknown => {
            (o.observed_state.as_str().to_owned(), Some(o.config_digest))
        }
        _ => (HostState::Unknown.as_str().to_owned(), None),
    };

    let observed_at = opts.now.to_rfc3339();
    let evidence_doc = json!({
        "schemaVersion": V3_HEARTBEAT_EVIDENCE_SCHEMA,
        "mandateId": mandate.mandate_id,
        "revision": mandate.revision,
        "operationId": V3_HEARTBEAT_OPERATION_ID,
        "idempotencyKey": idempotency_key,
        "readbackExitCode": rb_code,
        "readbackStdout": redact_host_output(rb_stdout.trim()),
        "readbackStderr": redact_host_output(rb_stderr.trim()),
        "observedState": observed_state,
        "observedDigest": observed_digest,
        "observedAt": observed_at,
    });
    assert_no_secrets(&evidence_doc, "V3 RecordMandateHeartbeat evidence")?;
    let mut evidence_bytes = serde_json::to_vec(&evidence_doc)?;
    evidence_bytes.push(b'\n');
    let evidence_digest = sha256_bytes(&evidence_bytes);
    let evidence_dir = opts.receipt_dir.join("heartbeats");
    let evidence_path = evidence_dir.join(format!("{evidence_digest}.json"));

    let verified_source = format!(
        "monday-executor:{}",
        sanitize_key_fragment(&opts.executor_id)
    );
    let mut action_input = json!({
        "mandate": { "type": "TradingMandate", "id": mandate.mandate_id },
        "operationId": V3_HEARTBEAT_OPERATION_ID,
        "observedState": observed_state,
        "observedAt": observed_at,
        "evidenceDigest": evidence_digest,
        "verifiedSource": verified_source,
    });
    if let Some(ref digest) = observed_digest {
        action_input["observedDigest"] = json!(digest);
    }
    assert_no_secrets(&action_input, "V3 RecordMandateHeartbeat input")?;

    let submitted = if opts.dry_run {
        false
    } else {
        ensure_real_directory(&opts.receipt_dir)?;
        ensure_real_directory(&evidence_dir)?;
        let evidence_write = WritePolicy::default()
            .with_mode(0o600)
            .with_create_parent(true)
            .with_sync_parent(true);
        match write_atomic_noclobber(&evidence_path, &evidence_bytes, evidence_write) {
            Ok(()) => {}
            Err(err) if err.is_already_exists() => {
                let existing = read_bound_regular(&evidence_path, MAX_HEARTBEAT_EVIDENCE_BYTES)?;
                if sha256_bytes(&existing) != evidence_digest {
                    return Err(SeamError::Validation(format!(
                        "content-addressed heartbeat evidence digest mismatch at '{}'",
                        evidence_path.display()
                    )));
                }
            }
            Err(err) => return Err(err.into()),
        }
        client
            .apply_action("RecordMandateHeartbeat", action_input, &idempotency_key)
            .await?;
        true
    };

    Ok(V3HeartbeatReport {
        mandate_id: mandate.mandate_id.clone(),
        revision: mandate.revision.clone(),
        operation_id: V3_HEARTBEAT_OPERATION_ID.to_string(),
        observed_state,
        observed_digest,
        observed_at,
        evidence_digest,
        evidence_path,
        submitted,
    })
}

async fn hydrate_v3_mandate_intent(
    client: &FoundryHttpClient,
    mandate: TradingMandateRecord,
) -> Result<V3MandateIntent, SeamError> {
    let mandate_ref = json!({ "type": "TradingMandate", "id": mandate.mandate_id });
    let (readiness_resp, compiled_resp) = tokio::try_join!(
        client.call_function("InspectMandateReadiness", json!({ "mandate": mandate_ref })),
        client.call_function(
            "CompileMandateToRustBundle",
            json!({ "mandate": mandate_ref })
        ),
    )?;
    let readiness_val = readiness_resp
        .get("result")
        .cloned()
        .unwrap_or(readiness_resp);
    let compiled_raw = compiled_resp
        .get("result")
        .cloned()
        .unwrap_or(compiled_resp);
    let readiness: MandateReadiness = serde_json::from_value(readiness_val)?;
    let compiled: CompiledMandateBundle = serde_json::from_value(compiled_raw.clone())?;
    Ok(V3MandateIntent {
        mandate,
        readiness,
        compiled,
        compiled_raw,
    })
}

// Host commands can return JSON with arbitrary credentials under otherwise ordinary fields.
fn redact_host_output(output: &str) -> String {
    match serde_json::from_str::<Value>(output.trim()) {
        Ok(value) => sanitize_json_value(&value).to_string(),
        Err(_) => redact_text(output),
    }
}

fn run_v3_allowlisted(
    tpl: &CommandTemplate,
    mandate: &TradingMandateRecord,
    bundle_path: &Path,
    external_id: &str,
    idempotency_key: &str,
    archetype: &str,
) -> Result<Output, SeamError> {
    validate_command_template("v3-runtime", tpl)?;
    let bundle_str = bundle_path.to_string_lossy();
    let args: Vec<String> = tpl
        .args
        .iter()
        .map(|arg| {
            arg.replace("{mandate_id}", &mandate.mandate_id)
                .replace("{deployment_id}", &mandate.mandate_id)
                .replace("{revision}", &mandate.revision)
                .replace("{environment}", &mandate.environment)
                .replace("{config_digest}", &mandate.config_digest)
                .replace("{program_ref}", &mandate.program_ref)
                .replace("{portfolio_ref}", &mandate.portfolio_ref)
                .replace("{bundle_path}", &bundle_str)
                .replace("{external_id}", external_id)
                .replace("{idempotency_key}", idempotency_key)
                .replace("{archetype}", archetype)
        })
        .collect();

    Command::new(&tpl.program)
        .args(&args)
        .output()
        .map_err(|error| {
            SeamError::Executor(format!(
                "failed to spawn allowlisted command '{}': {error}",
                redact_text(&tpl.program)
            ))
        })
}

pub async fn execute_v3_mandate(
    intent: &V3MandateIntent,
    opts: &V3ExecuteOptions,
) -> Result<V3ExecuteMandateReport, SeamError> {
    let kind = verify_v3_mandate_before_execution(intent, opts.allow_live)?;
    let m = &intent.mandate;
    let receipt_id = v3_receipt_id(&m.mandate_id, &m.revision, kind);
    let external_id = v3_external_id(&m.mandate_id, &m.revision);
    let operation_id = format!("monday-executor:{}", kind.operation_name());
    let bundle_path = opts.bundle_dir.join(format!(
        "{}.bundle.json",
        sanitize_key_fragment(&m.mandate_id)
    ));
    let receipt_path = opts
        .receipt_dir
        .join(format!("{}.json", sanitize_key_fragment(&receipt_id)));

    if opts.dry_run {
        return Ok(V3ExecuteMandateReport {
            mandate_id: m.mandate_id.clone(),
            revision: m.revision.clone(),
            environment: m.environment.clone(),
            operation_id,
            receipt_id,
            config_digest: m.config_digest.clone(),
            bundle_path,
            receipt_path,
            status: "dry_run_verified".to_string(),
            observed_state: "dry_run".to_string(),
            confirmation_action: "none".to_string(),
            submitted: false,
        });
    }

    opts.allowlist.validate()?;
    if opts.executor_id.trim().is_empty() || opts.provider_ref.trim().is_empty() {
        return Err(SeamError::Validation(
            "missing V3 executor or provider identity".into(),
        ));
    }
    ensure_real_directory(&opts.receipt_dir)?;
    let _writer = lock_receipt_directory(&opts.receipt_dir)?;
    require_vacant(
        &receipt_path,
        "V3 receipt path occupied. Verify it with replay-v3-receipt",
    )?;
    let pending = receipt_path.with_extension("pending");
    require_vacant(
        &pending,
        "unresolved V3 host execution. Reconcile it before retrying",
    )?;
    let client = FoundryHttpClient::new(opts.foundry.clone())?;
    if client.find_receipt_properties(&receipt_id).await?.is_some() {
        return Err(SeamError::Validation(
            "Foundry already has this V3 execution receipt".into(),
        ));
    }

    // Re-read current mandate from Foundry before mutating host state (fail-closed on drift).
    let fresh = fetch_v3_mandate_intent(&client, &m.mandate_id).await?;
    if fresh.mandate != *m {
        return Err(SeamError::Validation(
            "TradingMandate changed before host execution".into(),
        ));
    }
    verify_v3_mandate_before_execution(&fresh, opts.allow_live)?;

    // Use the freshly verified compiler response for both the file and host argv.
    ensure_real_directory(&opts.bundle_dir)?;
    let bundle_write = WritePolicy::default()
        .with_mode(0o640)
        .with_create_parent(true)
        .with_sync_parent(true);
    let bundle_doc = json!({
        "materializedAt": opts.now.to_rfc3339(),
        "executorId": opts.executor_id,
        "providerRef": opts.provider_ref,
        "mandateId": m.mandate_id,
        "revision": m.revision,
        "configDigest": m.config_digest,
        "compiledBundle": fresh.compiled_raw,
    });
    assert_no_secrets(&bundle_doc, "materialized V3 runtime bundle")?;
    write_json_atomic(&bundle_path, &bundle_doc, bundle_write)?;

    let action_tpl = match kind {
        MandateIntentKind::Activating => &opts.allowlist.activate,
        MandateIntentKind::SuspensionRequested => &opts.allowlist.suspend,
        MandateIntentKind::RetirementRequested => &opts.allowlist.retire,
    };

    // A crash after host mutation but before the final receipt must not authorize a second run.
    let receipt_write = WritePolicy::default()
        .with_mode(0o600)
        .with_sync_parent(true);
    write_atomic_noclobber(&pending, receipt_id.as_bytes(), receipt_write)?;
    let command = run_v3_allowlisted(
        action_tpl,
        m,
        &bundle_path,
        &external_id,
        &receipt_id,
        &fresh.compiled.rust_execution_archetype,
    )?;
    let readback = run_v3_allowlisted(
        &opts.allowlist.readback,
        m,
        &bundle_path,
        &external_id,
        &receipt_id,
        &fresh.compiled.rust_execution_archetype,
    );
    let rb = readback.as_ref().ok();
    let mut diagnostics = receipt::Diagnostics::default();
    let evidence = receipt::Evidence {
        mandate_id: m.mandate_id.clone(),
        revision: m.revision.clone(),
        kind,
        environment: m.environment.clone(),
        config_digest: m.config_digest.clone(),
        target_digest: receipt::target_digest(&opts.foundry),
        provider_ref: opts.provider_ref.clone(),
        compute_endpoint_resource_id: m
            .compute_endpoint_resource_id
            .clone()
            .unwrap_or_else(|| opts.provider_ref.clone()),
        verified_source: format!(
            "monday-executor:{}",
            sanitize_key_fragment(&opts.executor_id)
        ),
        observed_at: opts.now.to_rfc3339(),
        bundle_path,
        command_exit_code: command.status.code().unwrap_or(-1),
        command_stdout: diagnostics.capture("commandStdout", &command.stdout),
        command_stderr: diagnostics.capture("commandStderr", &command.stderr),
        readback_exit_code: rb.map(|o| o.status.code().unwrap_or(-1)),
        readback_stdout: rb
            .map(|o| diagnostics.capture("readbackStdout", &o.stdout))
            .unwrap_or_default(),
        readback_stderr: rb
            .map(|o| diagnostics.capture("readbackStderr", &o.stderr))
            .unwrap_or_default(),
    };
    let receipt = receipt::Receipt::persist(
        evidence,
        &pending,
        &receipt_path,
        receipt_write,
        diagnostics,
        readback.map(|output| output.stdout),
    )?;
    receipt
        .submit(&client, &receipt_path, opts.allow_live)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecs_readback_requires_an_unambiguous_paper_or_shadow_bundle() {
        let digest = "a".repeat(64);
        let mut doc = json!({
            "schema":"monday.hft_trading_ecs_readback.v1", "result":"active_governed",
            "bundle_hash":digest, "mode":"Paper", "nonce_consumed":true, "audit_activated":true,
            "activation_feedback_signature_present":true, "service_enabled":false,
            "automatic_restart_enabled":false, "live_small_enabled":false
        });
        let parse = |text: &str, expected: &str, env: &str| {
            HostReadbackObservation::parse(text, "gov:m", expected, env)
        };
        let text = doc.to_string();
        assert_eq!(
            parse(&text, &digest, "paper").unwrap().observed_state,
            HostState::Active
        );
        assert!(parse(&text, &digest, "live").is_err());
        let duplicate = text.replacen('{', r#"{"result":"unexpected","#, 1);
        assert!(parse(&duplicate, &digest, "paper").is_err());
        doc["configDigest"] = Value::Null;
        assert!(parse(&doc.to_string(), &digest, "paper").is_err());
        doc.as_object_mut().unwrap().remove("configDigest");
        for malformed in ["a".repeat(63), "A".repeat(64), "g".repeat(64)] {
            doc["bundle_hash"] = json!(malformed);
            assert!(parse(&doc.to_string(), &malformed, "paper").is_err());
        }
    }

    fn sample_intent(env: &str, allow_live_exec: bool, compatible: bool) -> V3MandateIntent {
        let digest = "a".repeat(64);
        V3MandateIntent {
            mandate: TradingMandateRecord {
                mandate_id: "gov:mandate:shadow-funding-1".into(),
                title: Some("Shadow Funding Mandate".into()),
                state: "Activating".into(),
                revision: "3".into(),
                program_ref: "src:program:funding-arb".into(),
                portfolio_ref: "src:portfolio:shadow".into(),
                risk_policy_ref: "gov:risk:shadow".into(),
                compute_endpoint_resource_id: Some("gcp-monday-funding-scorer".into()),
                environment: env.into(),
                desired_state: Some("active".into()),
                observed_state: Some("unknown".into()),
                observed_at: None,
                config_digest: digest.clone(),
            },
            readiness: MandateReadiness {
                mandate_id: "gov:mandate:shadow-funding-1".into(),
                state: "Activating".into(),
                upstream_healthy: true,
                risk_policy_valid: true,
                ledger_reconciled: true,
                blocking_review_count: 0,
                blocking_venue_api_notice_count: 0,
                drift_free: true,
                heartbeat_stale: false,
                live_eligible: false,
                promotion_velocity_locked: Some(false),
                has_sealed_evaluation: true,
                governance_only: true,
            },
            compiled: CompiledMandateBundle {
                schema_version: "monday.ontology_compiled_bundle.v3_1".into(),
                mandate_id: "gov:mandate:shadow-funding-1".into(),
                program_id: "src:program:funding-arb".into(),
                environment: env.into(),
                rust_execution_archetype: "MultiLegArb".into(),
                compatible,
                compatibility_issues: if compatible {
                    vec![]
                } else {
                    vec!["transfer_corridor_paused".into()]
                },
                config_digest: digest,
                hard_risk_envelope: CompiledHardRiskEnvelope {
                    allow_live_execution: allow_live_exec,
                    max_order_notional_usd: Some(500.0),
                    max_slippage_bps: Some(10.0),
                },
            },
            compiled_raw: json!({"schemaVersion": "monday.ontology_compiled_bundle.v3_1"}),
        }
    }

    #[test]
    fn activation_enforces_promotion_velocity_and_sealed_evaluation() {
        let mut intent = sample_intent("shadow", false, true);
        let mut raw = serde_json::to_value(&intent.readiness).unwrap();
        raw.as_object_mut()
            .unwrap()
            .remove("promotionVelocityLocked");
        intent.readiness = serde_json::from_value(raw.clone()).unwrap();
        assert!(verify_v3_mandate_before_execution(&intent, false).is_err());
        raw["promotionVelocityLocked"] = json!(true);
        intent.readiness = serde_json::from_value(raw.clone()).unwrap();
        assert!(verify_v3_mandate_before_execution(&intent, false).is_err());

        let mut live = sample_intent("live_small", true, true);
        raw["promotionVelocityLocked"] = json!(false);
        raw["liveEligible"] = json!(true);
        raw.as_object_mut().unwrap().remove("hasSealedEvaluation");
        live.readiness = serde_json::from_value(raw.clone()).unwrap();
        assert!(verify_v3_mandate_before_execution(&live, true).is_err());
        raw["hasSealedEvaluation"] = json!(true);
        live.readiness = serde_json::from_value(raw).unwrap();
        assert!(verify_v3_mandate_before_execution(&live, true).is_ok());
    }

    #[test]
    fn v3_mandate_verifier_allows_compatible_shadow_and_blocks_live_or_incompatible() {
        let shadow_ok = sample_intent("shadow", false, true);
        assert_eq!(
            verify_v3_mandate_before_execution(&shadow_ok, false).unwrap(),
            MandateIntentKind::Activating
        );

        let incompat = sample_intent("shadow", false, false);
        assert!(verify_v3_mandate_before_execution(&incompat, false).is_err());

        let live_blocked = sample_intent("live", false, true);
        assert!(verify_v3_mandate_before_execution(&live_blocked, false).is_err());

        let live_envelope_blocked = sample_intent("shadow", true, true);
        assert!(verify_v3_mandate_before_execution(&live_envelope_blocked, false).is_err());

        // live_small must fail closed without --allow-live, without live_eligible, or without allow_live_execution
        let mut live_small_no_flag = sample_intent("live_small", false, true);
        assert!(verify_v3_mandate_before_execution(&live_small_no_flag, false).is_err());

        live_small_no_flag.readiness.live_eligible = true;
        assert!(verify_v3_mandate_before_execution(&live_small_no_flag, true).is_err());

        let mut live_small_ok = sample_intent("live_small", true, true);
        assert!(verify_v3_mandate_before_execution(&live_small_ok, true).is_err());
        live_small_ok.readiness.live_eligible = true;
        assert!(verify_v3_mandate_before_execution(&live_small_ok, false).is_err());
        assert_eq!(
            verify_v3_mandate_before_execution(&live_small_ok, true).unwrap(),
            MandateIntentKind::Activating
        );

        // Drift, stale heartbeat, blocking venue API notice, and environment mismatch must fail closed on Activating
        let mut drifted = sample_intent("shadow", false, true);
        drifted.readiness.drift_free = false;
        assert!(verify_v3_mandate_before_execution(&drifted, false).is_err());

        let mut stale = sample_intent("shadow", false, true);
        stale.readiness.heartbeat_stale = true;
        assert!(verify_v3_mandate_before_execution(&stale, false).is_err());

        let mut venue_api_blocked = sample_intent("shadow", false, true);
        venue_api_blocked.readiness.blocking_venue_api_notice_count = 1;
        assert!(verify_v3_mandate_before_execution(&venue_api_blocked, false).is_err());

        let mut env_mismatch = sample_intent("shadow", false, true);
        env_mismatch.compiled.environment = "live_small".into();
        assert!(verify_v3_mandate_before_execution(&env_mismatch, false).is_err());

        // Suspend and retire intents must remain allowed even when drifted, stale, or blocked
        let mut suspend_drifted = sample_intent("live_small", true, false);
        suspend_drifted.mandate.state = "SuspensionRequested".into();
        suspend_drifted.readiness.state = "SuspensionRequested".into();
        suspend_drifted.readiness.drift_free = false;
        suspend_drifted.readiness.heartbeat_stale = true;
        suspend_drifted.readiness.promotion_velocity_locked = Some(true);
        suspend_drifted.readiness.has_sealed_evaluation = false;
        suspend_drifted.readiness.blocking_review_count = 2;
        assert_eq!(
            verify_v3_mandate_before_execution(&suspend_drifted, false).unwrap(),
            MandateIntentKind::SuspensionRequested
        );
    }

    #[test]
    fn mandate_needs_heartbeat_respects_scope_state_interval_and_staleness() {
        let now = DateTime::parse_from_rfc3339("2026-12-20T16:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut m = sample_intent("shadow", false, true).mandate;
        m.state = "ShadowProbing".into();
        m.desired_state = Some("active".into());
        m.observed_at = None;

        // Missing observedAt needs immediate heartbeat unless disabled (0)
        assert!(mandate_needs_heartbeat(&m, now, 60));
        assert!(!mandate_needs_heartbeat(&m, now, 0));

        // Fresh observedAt (< 60s) does not trigger; stale (>= 60s) triggers
        m.observed_at = Some("2026-12-20T16:29:30Z".into());
        assert!(!mandate_needs_heartbeat(&m, now, 60));
        m.observed_at = Some("2026-12-20T16:29:00Z".into());
        assert!(mandate_needs_heartbeat(&m, now, 60));

        // Non-governed src: mandate or non-active state must never heartbeat via executor
        let mut src_m = m.clone();
        src_m.mandate_id = "src:mandate:xs-multi-alpha-shadow-gcp".into();
        assert!(!mandate_needs_heartbeat(&src_m, now, 60));

        let mut retired = m.clone();
        retired.state = "Retired".into();
        assert!(!mandate_needs_heartbeat(&retired, now, 60));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn heartbeat_v3_mandate_dry_run_reads_host_and_fails_closed_on_mismatch() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hostctl.sh");
        let digest = "a".repeat(64);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho '{{\"observedState\":\"active\",\"mandateId\":\"gov:mandate:shadow-funding-1\",\"configDigest\":\"{digest}\"}}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fail_script = dir.path().join("fail_hostctl.sh");
        std::fs::write(&fail_script, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&fail_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let tampered_script = dir.path().join("tampered_hostctl.sh");
        std::fs::write(
            &tampered_script,
            format!(
                "#!/bin/sh\necho '{{\"observedState\":\"unknown\",\"mandateId\":\"gov:mandate:shadow-funding-1\",\"configDigest\":\"{digest}\"}}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&tampered_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let allowlist = CommandAllowlist {
            activate: CommandTemplate {
                program: fail_script.to_string_lossy().to_string(),
                args: vec![],
            },
            suspend: CommandTemplate {
                program: fail_script.to_string_lossy().to_string(),
                args: vec![],
            },
            retire: CommandTemplate {
                program: fail_script.to_string_lossy().to_string(),
                args: vec![],
            },
            readback: CommandTemplate {
                program: script.to_string_lossy().to_string(),
                args: vec!["readback".into(), "{mandate_id}".into()],
            },
        };
        let foundry = FoundryTargetConfig::new(
            "http://127.0.0.1:4780",
            Some("monday".into()),
            Some("MondayV3".into()),
            "test-token".into(),
            true,
        )
        .unwrap();
        let client = FoundryHttpClient::new(foundry.clone()).unwrap();
        let opts = V3ExecuteOptions {
            receipt_dir: dir.path().join("receipts"),
            bundle_dir: dir.path().join("bundles"),
            executor_id: "gcp-rust-v3-executor".into(),
            provider_ref: "gcp-monday-control-plane".into(),
            allowlist,
            foundry,
            allow_live: false,
            dry_run: true,
            now: DateTime::parse_from_rfc3339("2026-12-20T16:30:00Z")
                .unwrap()
                .with_timezone(&Utc),
        };
        let mut m = sample_intent("shadow", false, true).mandate;
        m.state = "ShadowProbing".into();

        let rep = heartbeat_v3_mandate(&client, &m, &opts).await.unwrap();
        assert_eq!(rep.observed_state, "active");
        assert_eq!(rep.observed_digest.as_deref(), Some(digest.as_str()));
        assert_eq!(rep.operation_id, V3_HEARTBEAT_OPERATION_ID);
        assert!(is_sha256_hex(&rep.evidence_digest));
        assert!(!rep.submitted);

        // Failing readback must fail closed to observed_state = "unknown" and observed_digest = None
        let mut bad_opts = opts.clone();
        bad_opts.allowlist.readback.program = fail_script.to_string_lossy().to_string();
        let bad_rep = heartbeat_v3_mandate(&client, &m, &bad_opts).await.unwrap();
        assert_eq!(bad_rep.observed_state, "unknown");
        assert_eq!(bad_rep.observed_digest, None);

        // Tampered host readback reporting unknown state must drop observed_digest even if printed
        let mut tampered_opts = opts.clone();
        tampered_opts.allowlist.readback.program = tampered_script.to_string_lossy().to_string();
        let tampered_rep = heartbeat_v3_mandate(&client, &m, &tampered_opts)
            .await
            .unwrap();
        assert_eq!(tampered_rep.observed_state, "unknown");
        assert_eq!(tampered_rep.observed_digest, None);

        // Source-owned src: mandate or non-active state must be rejected outright
        let mut src_m = m.clone();
        src_m.mandate_id = "src:mandate:tokyo-1".into();
        assert!(heartbeat_v3_mandate(&client, &src_m, &opts).await.is_err());

        let mut retired_m = m.clone();
        retired_m.state = "Retired".into();
        assert!(heartbeat_v3_mandate(&client, &retired_m, &opts)
            .await
            .is_err());

        // Distinct unsanitized mandate IDs that share sanitized filenames must produce distinct idempotency keys
        assert_ne!(
            v3_heartbeat_idempotency_key("gov:mandate:a:b", opts.now),
            v3_heartbeat_idempotency_key("gov:mandate:a-b", opts.now)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn heartbeat_v3_mandate_persists_content_addressed_evidence_before_submission() {
        use axum::{extract::State, routing::post, Json, Router};
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hostctl.sh");
        let digest = "b".repeat(64);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho '{{\"observedState\":\"active\",\"mandateId\":\"gov:mandate:shadow-funding-1\",\"configDigest\":\"{digest}\"}}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        type SeenRequests = Arc<Mutex<Vec<(Value, bool)>>>;
        let receipt_dir = dir.path().join("receipts");
        let seen: SeenRequests = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let receipt_dir_clone = receipt_dir.clone();

        let app = Router::new()
            .route(
                "/ontology/actions",
                post(
                    move |State((seen_state, rdir)): State<(SeenRequests, PathBuf)>,
                          Json(body): Json<Value>| async move {
                        let ev_digest =
                            body["input"]["evidenceDigest"].as_str().unwrap_or_default();
                        let ev_path = rdir.join("heartbeats").join(format!("{ev_digest}.json"));
                        let existed_before_submit = ev_path.is_file();
                        seen_state
                            .lock()
                            .unwrap()
                            .push((body, existed_before_submit));
                        Json(json!({ "ok": true }))
                    },
                ),
            )
            .with_state((seen_clone, receipt_dir_clone));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let allowlist = CommandAllowlist {
            activate: CommandTemplate {
                program: script.to_string_lossy().to_string(),
                args: vec![],
            },
            suspend: CommandTemplate {
                program: script.to_string_lossy().to_string(),
                args: vec![],
            },
            retire: CommandTemplate {
                program: script.to_string_lossy().to_string(),
                args: vec![],
            },
            readback: CommandTemplate {
                program: script.to_string_lossy().to_string(),
                args: vec!["readback".into(), "{mandate_id}".into()],
            },
        };
        let foundry = FoundryTargetConfig::new(
            &format!("http://{addr}"),
            Some("monday".into()),
            Some("MondayV3".into()),
            "test-token".into(),
            true,
        )
        .unwrap();
        let client = FoundryHttpClient::new(foundry.clone()).unwrap();
        let now = DateTime::parse_from_rfc3339("2026-12-20T16:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let opts = V3ExecuteOptions {
            receipt_dir: receipt_dir.clone(),
            bundle_dir: dir.path().join("bundles"),
            executor_id: "gcp-rust-v3-executor".into(),
            provider_ref: "gcp-monday-control-plane".into(),
            allowlist,
            foundry,
            allow_live: false,
            dry_run: false,
            now,
        };
        let mut m = sample_intent("shadow", false, true).mandate;
        m.state = "ShadowProbing".into();

        let rep = heartbeat_v3_mandate(&client, &m, &opts).await.unwrap();
        assert!(rep.submitted);
        assert!(rep.evidence_path.is_file());
        let persisted_bytes = std::fs::read(&rep.evidence_path).unwrap();
        assert_eq!(sha256_bytes(&persisted_bytes), rep.evidence_digest);
        let persisted_json: Value = serde_json::from_slice(&persisted_bytes).unwrap();
        assert_eq!(persisted_json["readbackExitCode"], 0);
        assert_eq!(persisted_json["observedState"], "active");
        assert_eq!(persisted_json["observedDigest"], digest);

        {
            let recorded = seen.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert!(
                recorded[0].1,
                "content-addressed evidence file must be persisted BEFORE submitting RecordMandateHeartbeat"
            );
            assert_eq!(recorded[0].0["action"], "RecordMandateHeartbeat");
            assert_eq!(
                recorded[0].0["input"]["evidenceDigest"],
                rep.evidence_digest
            );
            assert_eq!(
                recorded[0].0["requestId"],
                v3_heartbeat_idempotency_key(&m.mandate_id, now)
            );
        }

        // Re-running with identical timestamp/evidence succeeds idempotently via digest match
        let rep2 = heartbeat_v3_mandate(&client, &m, &opts).await.unwrap();
        assert_eq!(rep2.evidence_digest, rep.evidence_digest);
        assert_eq!(rep2.evidence_path, rep.evidence_path);

        server.abort();
    }
}
