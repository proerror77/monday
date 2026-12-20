//! Pull-based out-of-band governance intent executor and durable receipt loop
//! for Monday Ontology V2 (`StrategyDeployment` intents -> allow-listed host commands
//! + readback -> local atomic receipt -> `RecordExecutionReceipt` + `RecordDeployment*`).

pub mod client;
mod readback;
pub mod types;
pub mod v3_mandate;

pub use self::client::{load_intent_file, resolve_bearer_token, FoundryHttpClient};
pub use self::types::{
    AllocationProposalRecord, CommandAllowlist, CommandTemplate, DeploymentConfirmationAction,
    DeploymentIntentBundle, DeploymentIntentKind, DeploymentReadiness, ExecuteIntentReport,
    ExecuteOptions, FoundryTargetConfig, PersistedExecutionReceipt, PortfolioSnapshotRecord,
    ReceiptEvidence, RecordExecutionReceiptInput, RiskApprovalRecord, RiskAssessmentRecord,
    StrategyDeploymentRecord, StrategyVersionRecord,
};
pub use self::v3_mandate::{
    execute_v3_mandate, fetch_v3_mandate_intent, heartbeat_v3_mandate, mandate_needs_heartbeat,
    poll_v3_actionable_mandates, poll_v3_active_governed_mandates,
    verify_v3_mandate_before_execution, MandateIntentKind, V3ExecuteMandateReport,
    V3ExecuteOptions, V3HeartbeatReport, V3MandateIntent,
};

use self::readback::submit_persisted_receipt;
use self::types::{validate_command_template, MAX_FILE_BYTES};
use crate::redact::{assert_no_secrets, redact_text};
use crate::seam_schema::{is_sha256_hex, is_valid_ontology_key, sanitize_key_fragment};
use crate::SeamError;
use chrono::{DateTime, Utc};
use hft_fs_safety::{
    ensure_real_directory, read_bound_regular, sha256_bytes, write_json_atomic, WritePolicy,
};
use serde_json::Value;
use std::path::Path;
use std::process::Command;

const RECEIPT_SCHEMA: &str = "monday-execution-receipt/v2";

/// Independently verifies every governance, digest, risk-assessment, approval-freshness,
/// and snapshot-reconciliation invariant BEFORE running any host command.
pub fn verify_intent_before_execution(
    bundle: &DeploymentIntentBundle,
    now: DateTime<Utc>,
) -> Result<DeploymentIntentKind, SeamError> {
    let dep = &bundle.deployment;
    if !is_valid_ontology_key(&dep.deployment_id) {
        return Err(SeamError::Validation(format!(
            "invalid deploymentId '{}'",
            redact_text(&dep.deployment_id)
        )));
    }
    readback::next_revision(&dep.revision)?;
    let kind = DeploymentIntentKind::from_state(&dep.state).ok_or_else(|| {
        SeamError::Validation(format!(
            "StrategyDeployment '{}' state '{}' is not an actionable executor intent",
            redact_text(&dep.deployment_id),
            redact_text(&dep.state)
        ))
    })?;

    if bundle.readiness.deployment_id != dep.deployment_id {
        return Err(SeamError::Validation(
            "InspectDeploymentReadiness deploymentId mismatch".to_string(),
        ));
    }
    if bundle.readiness.state != dep.state {
        return Err(SeamError::Validation(format!(
            "InspectDeploymentReadiness state '{}' disagrees with deployment state '{}'",
            redact_text(&bundle.readiness.state),
            redact_text(&dep.state)
        )));
    }
    if !bundle.readiness.governance_only {
        return Err(SeamError::Validation(
            "InspectDeploymentReadiness must confirm governanceOnly=true".to_string(),
        ));
    }
    if !is_sha256_hex(&dep.config_digest) {
        return Err(SeamError::Validation(
            "StrategyDeployment configDigest must be a valid 64-hex SHA-256".to_string(),
        ));
    }
    if bundle.strategy_version.version_id != dep.strategy_version_ref {
        return Err(SeamError::Validation(
            "StrategyVersion versionId does not match StrategyDeployment strategyVersionRef"
                .to_string(),
        ));
    }
    if !is_sha256_hex(&bundle.strategy_version.code_digest) {
        return Err(SeamError::Validation(
            "StrategyVersion codeDigest must be a valid 64-hex SHA-256".to_string(),
        ));
    }

    if kind == DeploymentIntentKind::Activating {
        if !is_valid_ontology_key(&dep.strategy_version_ref)
            || !is_valid_ontology_key(&dep.target_runtime_deployment_ref)
            || dep
                .external_deployment_id
                .as_deref()
                .is_some_and(|id| id.trim().is_empty())
            || bundle
                .strategy_version
                .model_digest
                .as_deref()
                .is_some_and(|digest| !is_sha256_hex(digest))
        {
            return Err(SeamError::Validation("invalid activation identity".into()));
        }
        verify_activation_readiness(bundle, now)?;
    }

    Ok(kind)
}

fn verify_activation_readiness(
    bundle: &DeploymentIntentBundle,
    now: DateTime<Utc>,
) -> Result<(), SeamError> {
    let dep = &bundle.deployment;
    if !bundle.readiness.allocation_approved
        || !bundle.readiness.risk_passed
        || !bundle.readiness.approval_valid
    {
        return Err(SeamError::Validation(
            "InspectDeploymentReadiness reports incomplete allocation/risk/approval readiness"
                .to_string(),
        ));
    }

    let proposal = bundle.allocation_proposal.as_ref().ok_or_else(|| {
        SeamError::Validation("Activating intent missing AllocationProposal evidence".to_string())
    })?;
    if dep.allocation_proposal_ref.as_deref() != Some(proposal.proposal_id.as_str()) {
        return Err(SeamError::Validation(
            "AllocationProposal does not match deployment allocationProposalRef".to_string(),
        ));
    }
    if proposal.state != "Approved" {
        return Err(SeamError::Validation(format!(
            "AllocationProposal state must be Approved, got '{}'",
            redact_text(&proposal.state)
        )));
    }
    if proposal.version_ref != dep.strategy_version_ref
        || proposal.portfolio_ref != dep.target_portfolio_ref
    {
        return Err(SeamError::Validation(
            "AllocationProposal version/portfolio binding disagrees with StrategyDeployment"
                .to_string(),
        ));
    }
    if !proposal.amount.is_finite() || proposal.amount < 0.0 {
        return Err(SeamError::Validation(
            "AllocationProposal amount must be finite and non-negative".to_string(),
        ));
    }

    let assessment = bundle.risk_assessment.as_ref().ok_or_else(|| {
        SeamError::Validation("Activating intent missing RiskAssessment evidence".to_string())
    })?;
    if dep.risk_assessment_ref.as_deref() != Some(assessment.assessment_id.as_str()) {
        return Err(SeamError::Validation(
            "RiskAssessment does not match deployment riskAssessmentRef".to_string(),
        ));
    }
    if assessment.result != "pass" {
        return Err(SeamError::Validation(format!(
            "RiskAssessment result must be 'pass', got '{}'",
            redact_text(&assessment.result)
        )));
    }
    if assessment.valid_until <= now {
        return Err(SeamError::Validation(
            "RiskAssessment has expired".to_string(),
        ));
    }
    if assessment.strategy_version_ref != dep.strategy_version_ref
        || assessment.allocation_proposal_ref != proposal.proposal_id
    {
        return Err(SeamError::Validation(
            "RiskAssessment version or allocationProposal binding mismatch".to_string(),
        ));
    }

    let approval = bundle.risk_approval.as_ref().ok_or_else(|| {
        SeamError::Validation("Activating intent missing RiskApproval evidence".to_string())
    })?;
    if dep.approval_ref.as_deref() != Some(approval.approval_id.as_str()) {
        return Err(SeamError::Validation(
            "RiskApproval does not match deployment approvalRef".to_string(),
        ));
    }
    if approval.assessment_ref != assessment.assessment_id {
        return Err(SeamError::Validation(
            "RiskApproval assessmentRef does not match RiskAssessment".to_string(),
        ));
    }
    if approval.valid_until <= now {
        return Err(SeamError::Validation(
            "RiskApproval has expired".to_string(),
        ));
    }
    if approval.deployment_digest != dep.config_digest {
        return Err(SeamError::Validation(
            "RiskApproval deploymentDigest does not match StrategyDeployment configDigest"
                .to_string(),
        ));
    }
    if !approval.amount.is_finite() || approval.amount < proposal.amount {
        return Err(SeamError::Validation(format!(
            "RiskApproval approved amount ({}) is below approved allocation ({})",
            approval.amount, proposal.amount
        )));
    }

    let snapshot = bundle.portfolio_snapshot.as_ref().ok_or_else(|| {
        SeamError::Validation("Activating intent missing PortfolioSnapshot evidence".to_string())
    })?;
    if proposal.portfolio_snapshot_ref.as_deref() != Some(&snapshot.snapshot_id) {
        return Err(SeamError::Validation(
            "PortfolioSnapshot does not match AllocationProposal portfolioSnapshotRef".into(),
        ));
    }
    if snapshot.snapshot_id != assessment.portfolio_snapshot_ref {
        return Err(SeamError::Validation(
            "PortfolioSnapshot does not match RiskAssessment portfolioSnapshotRef".to_string(),
        ));
    }
    if snapshot.reconciled != "yes" {
        return Err(SeamError::Validation(format!(
            "PortfolioSnapshot must be reconciled='yes', got '{}'",
            redact_text(&snapshot.reconciled)
        )));
    }
    if snapshot.portfolio_ref != proposal.portfolio_ref {
        return Err(SeamError::Validation(
            "PortfolioSnapshot portfolioRef disagrees with AllocationProposal".to_string(),
        ));
    }
    if snapshot.revision.trim().is_empty()
        || approval.portfolio_revision.trim() != snapshot.revision.trim()
    {
        return Err(SeamError::Validation(
            "RiskApproval portfolioRevision does not match reconciled PortfolioSnapshot revision"
                .to_string(),
        ));
    }

    Ok(())
}

// Serialize cooperating writers from the occupancy check through the final
// atomic update. This is local to one directory, not a distributed lease.
struct ReceiptWriter(std::fs::File);

impl Drop for ReceiptWriter {
    fn drop(&mut self) {
        // A forked child can keep the open file description alive until exec.
        // End the lock with the transaction, even on early return or cancellation.
        let _ = self.0.unlock();
    }
}

fn lock_receipt_directory(dir: &Path) -> Result<ReceiptWriter, SeamError> {
    let file = std::fs::File::open(dir).map_err(|e| SeamError::Io(e.to_string()))?;
    file.try_lock().map_err(|e| {
        SeamError::SingleWriterViolation(format!("cannot lock receipt directory: {e}"))
    })?;
    Ok(ReceiptWriter(file))
}

fn require_vacant(path: &Path, message: &str) -> Result<(), SeamError> {
    match path.symlink_metadata() {
        Ok(_) => Err(SeamError::Validation(message.into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(SeamError::Io(e.to_string())),
    }
}

// A poll timestamp cannot authorize later work, especially across a slow host command.
#[expect(
    clippy::disallowed_methods,
    reason = "sample wall time at each executor authorization boundary"
)]
fn operation_time(is_fixture: bool, fixture_time: DateTime<Utc>) -> DateTime<Utc> {
    if is_fixture {
        fixture_time
    } else {
        Utc::now()
    }
}

/// Validates and executes a single governance intent:
/// 1. Independently verifies all governance/readiness/digest/approval invariants
/// 2. Runs the allow-listed host command + independent live readback (direct argv, no shell)
/// 3. Computes redacted canonical SHA-256 `payloadDigest`
/// 4. Atomically persists the verified receipt to `opts.receipt_dir` BEFORE any Foundry POST
/// 5. Submits `RecordExecutionReceipt` + `RecordDeployment*` if a Foundry target is configured
pub async fn execute_intent(
    bundle: &DeploymentIntentBundle,
    opts: &ExecuteOptions,
) -> Result<ExecuteIntentReport, SeamError> {
    opts.allowlist.validate()?;
    let executor_id = opts.executor_id.trim();
    if executor_id.is_empty() {
        return Err(SeamError::Validation(
            "executor_id cannot be empty".to_string(),
        ));
    }
    if let Some(ref foundry) = opts.foundry {
        foundry.verify_fixture_post_allowed(opts.is_fixture)?;
    }

    let kind = verify_intent_before_execution(bundle, operation_time(opts.is_fixture, opts.now))?;
    let dep = &bundle.deployment;
    let receipt_id = readback::receipt_id(&dep.deployment_id, &dep.revision, kind);
    let idempotency_key = receipt_id.clone();
    let external_id = readback::external_id(dep);

    let receipt_filename = format!("{receipt_id}.json");
    let receipt_path = opts.receipt_dir.join(receipt_filename);

    if opts.dry_run {
        return Ok(ExecuteIntentReport {
            deployment_id: dep.deployment_id.clone(),
            revision: dep.revision.clone(),
            idempotency_key,
            receipt_id,
            payload_digest: String::new(),
            receipt_path,
            status: "dry_run_verified".to_string(),
            confirmation_action: "none".to_string(),
            submitted: false,
        });
    }

    ensure_real_directory(&opts.receipt_dir)?;
    let _writer = lock_receipt_directory(&opts.receipt_dir)?;
    require_vacant(
        &receipt_path,
        "receipt path already occupied. Verify identity and use replay-receipt",
    )?;
    let legacy_id = readback::legacy_receipt_id(dep, kind);
    let legacy_path = opts
        .receipt_dir
        .join(format!("{}.json", sanitize_key_fragment(&legacy_id)));
    require_vacant(
        &legacy_path,
        "legacy receipt path occupied. Reconcile pending v1 receipts before cutover. Do not rerun host commands.",
    )?;
    let client = opts
        .foundry
        .clone()
        .map(FoundryHttpClient::new)
        .transpose()?;
    let snapshot_id = if !opts.is_fixture && kind == DeploymentIntentKind::Activating {
        bundle
            .portfolio_snapshot
            .as_ref()
            .map(|snapshot| snapshot.snapshot_id.as_str())
    } else {
        None
    };
    if !opts.is_fixture {
        let client = client.as_ref().ok_or_else(|| {
            SeamError::Validation("non-fixture execution requires current Foundry evidence".into())
        })?;
        let (current, ()) = tokio::try_join!(
            client.fetch_object("StrategyDeployment", "deploymentId", &dep.deployment_id),
            client.require_absent_receipts(&receipt_id, &legacy_id),
        )?;
        let current = client::parse_deployment(current)?;
        if &current != dep {
            return Err(SeamError::Validation(
                "intent changed before execution".into(),
            ));
        }
        let fresh = client
            .hydrate_deployment_intent(current, snapshot_id, None)
            .await?;
        if fresh.strategy_version != bundle.strategy_version {
            return Err(SeamError::Validation("strategy identity changed".into()));
        }
        verify_intent_before_execution(&fresh, operation_time(false, opts.now))?;
    }

    let model_digest = bundle
        .strategy_version
        .model_digest
        .as_deref()
        .unwrap_or("");
    let vars = CommandVars {
        deployment_id: &dep.deployment_id,
        revision: &dep.revision,
        config_digest: &dep.config_digest,
        code_digest: &bundle.strategy_version.code_digest,
        model_digest,
        strategy_version_ref: &dep.strategy_version_ref,
        target_portfolio_ref: &dep.target_portfolio_ref,
        trading_account_ref: dep.trading_account_ref.as_deref().unwrap_or(""),
        external_deployment_id: &external_id,
        target_runtime: &dep.target_runtime_deployment_ref,
        idempotency_key: &idempotency_key,
    };

    let action_tpl = opts.allowlist.for_intent(kind);
    let action_out = run_allowlisted_command(action_tpl, &vars)?;
    let readback_out = run_allowlisted_command(&opts.allowlist.readback, &vars)?;

    let (observed_state, observed_ext_id) = parse_readback_output(&readback_out.stdout);
    // A mismatched observation cannot redirect an activation receipt.
    if kind != DeploymentIntentKind::Activating
        && observed_ext_id.is_some_and(|id| id != external_id)
    {
        return Err(SeamError::Validation(
            "stop readback external ID mismatch".into(),
        ));
    }
    let final_external_id = external_id;

    let (status, confirmation_action) = match kind {
        DeploymentIntentKind::Activating => {
            if action_out.exit_code == 0
                && readback_out.exit_code == 0
                && readback::matches_activation(
                    &readback_out.stdout,
                    dep,
                    &bundle.strategy_version,
                    &final_external_id,
                )
            {
                (
                    "activated".to_string(),
                    DeploymentConfirmationAction::RecordDeploymentActivated {
                        deployment_id: dep.deployment_id.clone(),
                        receipt_id: receipt_id.clone(),
                        external_deployment_id: final_external_id.clone(),
                    },
                )
            } else {
                (
                    "activation_failed".to_string(),
                    DeploymentConfirmationAction::RecordDeploymentActivationFailed {
                        deployment_id: dep.deployment_id.clone(),
                        receipt_id: receipt_id.clone(),
                    },
                )
            }
        }
        DeploymentIntentKind::SuspensionRequested => {
            if action_out.exit_code == 0
                && readback_out.exit_code == 0
                && matches!(observed_state.as_str(), "suspended" | "paused" | "stopped")
            {
                (
                    "suspended".to_string(),
                    DeploymentConfirmationAction::RecordDeploymentSuspended {
                        deployment_id: dep.deployment_id.clone(),
                        receipt_id: receipt_id.clone(),
                    },
                )
            } else {
                return Err(SeamError::Executor(format!(
                    "suspend command or readback did not confirm suspended state (cmd={}, readback={}, observed='{}')",
                    action_out.exit_code, readback_out.exit_code, observed_state
                )));
            }
        }
        DeploymentIntentKind::RetirementRequested => {
            if action_out.exit_code == 0
                && readback_out.exit_code == 0
                && matches!(observed_state.as_str(), "retired" | "stopped" | "absent")
            {
                (
                    "retired".to_string(),
                    DeploymentConfirmationAction::RecordDeploymentRetired {
                        deployment_id: dep.deployment_id.clone(),
                        receipt_id: receipt_id.clone(),
                    },
                )
            } else {
                return Err(SeamError::Executor(format!(
                    "retire command or readback did not confirm retired state (cmd={}, readback={}, observed='{}')",
                    action_out.exit_code, readback_out.exit_code, observed_state
                )));
            }
        }
    };

    let operation_id = format!("monday-executor:{}", kind.operation_name());
    let observed_at = operation_time(opts.is_fixture, opts.now);
    let verified_source = format!("monday-executor:{}", sanitize_key_fragment(executor_id));
    let evidence = ReceiptEvidence {
        verified_source: verified_source.clone(),
        requested_deployment: dep.clone(),
        model_digest: bundle.strategy_version.model_digest.clone(),
        is_fixture: opts.is_fixture,
        deployment_id: dep.deployment_id.clone(),
        revision: dep.revision.clone(),
        idempotency_key: idempotency_key.clone(),
        operation_id: operation_id.clone(),
        external_id: final_external_id.clone(),
        code_digest: bundle.strategy_version.code_digest.clone(),
        config_digest: dep.config_digest.clone(),
        command_program: redact_text(&action_tpl.program),
        command_exit_code: action_out.exit_code,
        command_stdout: redact_text(&action_out.stdout),
        command_stderr: redact_text(&action_out.stderr),
        readback_program: redact_text(&opts.allowlist.readback.program),
        readback_exit_code: readback_out.exit_code,
        readback_stdout: redact_text(&readback_out.stdout),
        readback_stderr: redact_text(&readback_out.stderr),
        observed_state,
        status: status.clone(),
        observed_at,
    };
    let evidence_val = serde_json::to_value(&evidence)?;
    assert_no_secrets(&evidence_val, "ExecutionReceipt evidence")?;
    let payload_digest = sha256_bytes(&serde_json::to_vec(&evidence)?);

    let receipt_input = RecordExecutionReceiptInput {
        receipt_id: receipt_id.clone(),
        title: format!(
            "{} receipt for {} ({})",
            kind.operation_name(),
            dep.deployment_id,
            status
        ),
        operation_id,
        external_id: final_external_id,
        provider_ref: "monday-runtime".to_string(),
        status: status.clone(),
        sequence: 1,
        observed_at,
        payload_digest: payload_digest.clone(),
        verified_source,
    };
    assert_no_secrets(
        &serde_json::to_value(&receipt_input)?,
        "RecordExecutionReceipt input",
    )?;

    let mut persisted = PersistedExecutionReceipt {
        schema_version: RECEIPT_SCHEMA.to_string(),
        deployment_id: dep.deployment_id.clone(),
        revision: dep.revision.clone(),
        idempotency_key: idempotency_key.clone(),
        is_fixture: opts.is_fixture,
        evidence,
        receipt_input,
        confirmation_action: confirmation_action.clone(),
        submitted: false,
        submitted_at: None,
        last_error: None,
    };

    // Persist verified receipt atomically BEFORE attempting Foundry HTTP upload.
    let write_policy = WritePolicy::default()
        .with_mode(0o600)
        .with_create_parent(true)
        .with_sync_parent(true);
    write_json_atomic(&receipt_path, &persisted, write_policy)?;

    if let Some(client) = client {
        if let Err(error) =
            submit_persisted_receipt(&client, &persisted, opts.now, snapshot_id).await
        {
            persisted.last_error = Some(redact_text(&error.to_string()));
            let _ = write_json_atomic(&receipt_path, &persisted, write_policy);
            return Err(error);
        }
        persisted.submitted = true;
        persisted.submitted_at = Some(operation_time(opts.is_fixture, opts.now));
        persisted.last_error = None;
        write_json_atomic(&receipt_path, &persisted, write_policy)?;
    }

    Ok(ExecuteIntentReport {
        deployment_id: dep.deployment_id.clone(),
        revision: dep.revision.clone(),
        idempotency_key,
        receipt_id,
        payload_digest,
        receipt_path,
        status,
        confirmation_action: confirmation_action.action_name().to_string(),
        submitted: persisted.submitted,
    })
}

/// Replays a previously persisted verified receipt to Foundry WITHOUT re-running any host
/// command. Re-verifies `payloadDigest` over the persisted evidence and refuses to post
/// fixture receipts to non-test targets.
pub async fn replay_receipt_file(
    receipt_path: &Path,
    foundry: &FoundryTargetConfig,
    now: DateTime<Utc>,
) -> Result<ExecuteIntentReport, SeamError> {
    let dir = receipt_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let _writer = lock_receipt_directory(dir)?;
    let bytes = read_bound_regular(receipt_path, MAX_FILE_BYTES)?;
    // Read the version first. A genuine v1 file lacks the deployment binding,
    // so decoding it as v2 would hide the cutover error behind a missing field.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ReceiptHeader {
        schema_version: String,
    }
    let header: ReceiptHeader = serde_json::from_slice(&bytes)?;
    match header.schema_version.as_str() {
        RECEIPT_SCHEMA => {}
        "monday-execution-receipt/v1" => {
            return Err(SeamError::Validation(
                "v1 receipt cannot be replayed by v2. Inventory pending v1 receipts before cutover. Preserve the originals. Do not backfill fields or rerun host commands.".into(),
            ));
        }
        _ => {
            return Err(SeamError::Validation(
                "unsupported execution receipt schema".into(),
            ))
        }
    }
    let mut persisted: PersistedExecutionReceipt = serde_json::from_slice(&bytes)?;
    foundry.verify_fixture_post_allowed(persisted.is_fixture)?;

    let evidence_val = serde_json::to_value(&persisted.evidence)?;
    assert_no_secrets(&evidence_val, "replayed ExecutionReceipt evidence")?;
    let expected_digest = sha256_bytes(&serde_json::to_vec(&persisted.evidence)?);
    if expected_digest != persisted.receipt_input.payload_digest {
        return Err(SeamError::Validation(format!(
            "persisted receipt payloadDigest mismatch: expected {expected_digest}, found {}",
            persisted.receipt_input.payload_digest
        )));
    }
    assert_no_secrets(
        &serde_json::to_value(&persisted.receipt_input)?,
        "replayed RecordExecutionReceipt input",
    )?;

    let client = FoundryHttpClient::new(foundry.clone())?;
    let write_policy = WritePolicy::default()
        .with_mode(0o600)
        .with_create_parent(false)
        .with_sync_parent(true);

    if let Err(error) = submit_persisted_receipt(&client, &persisted, now, None).await {
        persisted.last_error = Some(redact_text(&error.to_string()));
        let _ = write_json_atomic(receipt_path, &persisted, write_policy);
        return Err(error);
    }
    persisted.submitted = true;
    persisted.submitted_at = Some(operation_time(persisted.is_fixture, now));
    persisted.last_error = None;
    write_json_atomic(receipt_path, &persisted, write_policy)?;

    Ok(ExecuteIntentReport {
        deployment_id: persisted.deployment_id,
        revision: persisted.revision,
        idempotency_key: persisted.idempotency_key,
        receipt_id: persisted.receipt_input.receipt_id,
        payload_digest: persisted.receipt_input.payload_digest,
        receipt_path: receipt_path.to_path_buf(),
        status: persisted.receipt_input.status,
        confirmation_action: persisted.confirmation_action.action_name().to_string(),
        submitted: true,
    })
}

struct CommandVars<'a> {
    deployment_id: &'a str,
    revision: &'a str,
    config_digest: &'a str,
    code_digest: &'a str,
    model_digest: &'a str,
    strategy_version_ref: &'a str,
    target_portfolio_ref: &'a str,
    trading_account_ref: &'a str,
    external_deployment_id: &'a str,
    target_runtime: &'a str,
    idempotency_key: &'a str,
}

struct CommandOutcome {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

fn resolve_template_args(tpl: &CommandTemplate, vars: &CommandVars<'_>) -> Vec<String> {
    tpl.args
        .iter()
        .map(|arg| {
            arg.replace("{deployment_id}", vars.deployment_id)
                .replace("{revision}", vars.revision)
                .replace("{config_digest}", vars.config_digest)
                .replace("{code_digest}", vars.code_digest)
                .replace("{model_digest}", vars.model_digest)
                .replace("{strategy_version_ref}", vars.strategy_version_ref)
                .replace("{target_portfolio_ref}", vars.target_portfolio_ref)
                .replace("{trading_account_ref}", vars.trading_account_ref)
                .replace("{external_deployment_id}", vars.external_deployment_id)
                .replace("{target_runtime}", vars.target_runtime)
                .replace("{idempotency_key}", vars.idempotency_key)
        })
        .collect()
}

fn run_allowlisted_command(
    tpl: &CommandTemplate,
    vars: &CommandVars<'_>,
) -> Result<CommandOutcome, SeamError> {
    validate_command_template("runtime", tpl)?;
    let resolved_args = resolve_template_args(tpl, vars);

    let output = Command::new(&tpl.program)
        .args(&resolved_args)
        .output()
        .map_err(|error| {
            SeamError::Executor(format!(
                "failed to spawn allowlisted command '{}': {error}",
                redact_text(&tpl.program)
            ))
        })?;

    Ok(CommandOutcome {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    })
}

fn parse_readback_output(stdout: &str) -> (String, Option<String>) {
    let trimmed = stdout.trim();
    if trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            let state = val
                .get("observedState")
                .or_else(|| val.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .trim()
                .to_ascii_lowercase();
            let ext_id = val
                .get("externalDeploymentId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            return (state, ext_id);
        }
    }
    let word = trimmed
        .lines()
        .last()
        .unwrap_or("unknown")
        .trim()
        .to_ascii_lowercase();
    if word.is_empty() {
        ("unknown".to_string(), None)
    } else {
        (word, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_writer_releases_lock_even_with_inherited_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let writer = lock_receipt_directory(dir.path()).unwrap();
        // Like a child between fork and exec, this descriptor shares the lock.
        let inherited = writer.0.try_clone().unwrap();
        assert!(matches!(
            lock_receipt_directory(dir.path()),
            Err(SeamError::SingleWriterViolation(_))
        ));
        drop(writer);
        let next = lock_receipt_directory(dir.path()).expect("previous transaction has ended");
        drop(inherited);
        assert!(matches!(
            lock_receipt_directory(dir.path()),
            Err(SeamError::SingleWriterViolation(_))
        ));
        drop(next);
    }

    #[test]
    fn template_substitution_resolves_all_activation_identity_vars() {
        let tpl = CommandTemplate {
            program: "/usr/local/bin/monday-activate".to_string(),
            args: vec![
                "--dep={deployment_id}".to_string(),
                "--rev={revision}".to_string(),
                "--cfg={config_digest}".to_string(),
                "--code={code_digest}".to_string(),
                "--model={model_digest}".to_string(),
                "--ver={strategy_version_ref}".to_string(),
                "--pf={target_portfolio_ref}".to_string(),
                "--acct={trading_account_ref}".to_string(),
                "--ext={external_deployment_id}".to_string(),
                "--rt={target_runtime}".to_string(),
                "--idem={idempotency_key}".to_string(),
            ],
        };
        let vars = CommandVars {
            deployment_id: "dep-1",
            revision: "3",
            config_digest: "aaa",
            code_digest: "bbb",
            model_digest: "ccc",
            strategy_version_ref: "ver-1",
            target_portfolio_ref: "pf-1",
            trading_account_ref: "acct-1",
            external_deployment_id: "ext-1",
            target_runtime: "rt-1",
            idempotency_key: "idem-1",
        };
        let args = resolve_template_args(&tpl, &vars);
        assert_eq!(
            args,
            vec![
                "--dep=dep-1",
                "--rev=3",
                "--cfg=aaa",
                "--code=bbb",
                "--model=ccc",
                "--ver=ver-1",
                "--pf=pf-1",
                "--acct=acct-1",
                "--ext=ext-1",
                "--rt=rt-1",
                "--idem=idem-1",
            ]
        );
    }
}
