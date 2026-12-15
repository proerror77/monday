//! Correlate independently observed runtime identity with the approved deployment.
//! A state string alone cannot distinguish an old process from the requested revision.
use super::{
    verify_intent_before_execution, DeploymentConfirmationAction, DeploymentIntentKind,
    FoundryHttpClient, PersistedExecutionReceipt, StrategyDeploymentRecord, StrategyVersionRecord,
};
use crate::seam_schema::sanitize_key_fragment;
use crate::SeamError;
use chrono::{DateTime, Utc};
use serde::Deserialize;

fn identity_digest(deployment_id: &str, revision: &str, kind: DeploymentIntentKind) -> String {
    // Valid deployment keys and decimal revisions cannot contain NUL.
    let identity = format!("{deployment_id}\0{revision}\0{}", kind.slug());
    hft_fs_safety::sha256_bytes(identity.as_bytes())
}

pub(super) fn receipt_id(
    deployment_id: &str,
    revision: &str,
    kind: DeploymentIntentKind,
) -> String {
    format!(
        "rcpt:exec:v2:{}",
        identity_digest(deployment_id, revision, kind)
    )
}

// Only probe the old path. Never synthesize missing identity for a v1 receipt.
pub(super) fn legacy_filename(
    dep: &StrategyDeploymentRecord,
    kind: DeploymentIntentKind,
) -> String {
    let legacy = format!(
        "rcpt:exec:{}:{}:{}",
        sanitize_key_fragment(&dep.deployment_id),
        sanitize_key_fragment(&dep.revision),
        kind.slug()
    );
    format!("{}.json", sanitize_key_fragment(&legacy))
}

pub(super) fn next_revision(raw: &str) -> Result<u64, SeamError> {
    raw.parse::<u64>()
        .ok()
        .filter(|value| value.to_string() == raw)
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| {
            SeamError::Validation(
                "deployment revision must be a canonical u64 with a successor".into(),
            )
        })
}

pub(super) fn external_id(dep: &StrategyDeploymentRecord) -> String {
    dep.external_deployment_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            format!(
                "monday:v2:{}",
                identity_digest(
                    &dep.deployment_id,
                    &dep.revision,
                    DeploymentIntentKind::Activating
                )
            )
        })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ActivationObservation {
    observed_state: String,
    deployment_id: String,
    revision: String,
    external_deployment_id: String,
    target_runtime_deployment_ref: String,
    strategy_version_ref: String,
    code_digest: String,
    config_digest: String,
    model_digest: Option<String>,
}

pub(super) fn matches_activation(
    stdout: &str,
    dep: &StrategyDeploymentRecord,
    version: &StrategyVersionRecord,
    expected_id: &str,
) -> bool {
    let Ok(actual) = serde_json::from_str::<ActivationObservation>(stdout) else {
        return false;
    };
    actual.observed_state == "active"
        && actual.deployment_id == dep.deployment_id
        && actual.revision == dep.revision
        && actual.external_deployment_id == expected_id
        && actual.target_runtime_deployment_ref == dep.target_runtime_deployment_ref
        && actual.strategy_version_ref == dep.strategy_version_ref
        && actual.code_digest == version.code_digest
        && actual.config_digest == dep.config_digest
        && actual.model_digest == version.model_digest
}

// The evidence digest does not cover the enclosing receipt or its proposed action.
// Rebind both before any write. A positive activation also needs current authorization.
fn verify_envelope(saved: &PersistedExecutionReceipt) -> Result<(), SeamError> {
    use DeploymentConfirmationAction::*;
    use DeploymentIntentKind::*;
    let evidence = &saved.evidence;
    let input = &saved.receipt_input;
    let (kind, status, id, receipt) = match &saved.confirmation_action {
        RecordDeploymentActivated {
            deployment_id,
            receipt_id,
            external_deployment_id,
        } => {
            if external_deployment_id != &evidence.external_id {
                return Err(SeamError::Validation(
                    "activation external ID mismatch".into(),
                ));
            }
            (Activating, "activated", deployment_id, receipt_id)
        }
        RecordDeploymentActivationFailed {
            deployment_id,
            receipt_id,
        } => (Activating, "activation_failed", deployment_id, receipt_id),
        RecordDeploymentSuspended {
            deployment_id,
            receipt_id,
        } => (SuspensionRequested, "suspended", deployment_id, receipt_id),
        RecordDeploymentRetired {
            deployment_id,
            receipt_id,
        } => (RetirementRequested, "retired", deployment_id, receipt_id),
    };
    next_revision(&saved.revision)?;
    if saved.schema_version != super::RECEIPT_SCHEMA
        || *id != saved.deployment_id
        || *id != evidence.deployment_id
        || saved.revision != evidence.revision
        || saved.idempotency_key != *receipt
        || saved.idempotency_key != evidence.idempotency_key
        || *receipt != receipt_id(id, &saved.revision, kind)
        || *receipt != input.receipt_id
        || input.operation_id != format!("monday-executor:{}", kind.operation_name())
        || input.operation_id != evidence.operation_id
        || input.status != status
        || evidence.status != status
        || input.external_id != evidence.external_id
        || input.observed_at != evidence.observed_at
    {
        return Err(SeamError::Validation(
            "receipt does not match execution evidence".into(),
        ));
    }
    let requested = &evidence.requested_deployment;
    if requested.deployment_id != *id
        || requested.revision != saved.revision
        || DeploymentIntentKind::from_state(&requested.state) != Some(kind)
        || requested.config_digest != evidence.config_digest
        || external_id(requested) != evidence.external_id
        || evidence.is_fixture != saved.is_fixture
        || input.verified_source != evidence.verified_source
        || input.provider_ref != "monday-runtime"
        || input.sequence != 1
    {
        return Err(SeamError::Validation(
            "receipt request identity mismatch".into(),
        ));
    }
    let success = evidence.command_exit_code == 0 && evidence.readback_exit_code == 0;
    let (state, _) = super::parse_readback_output(&evidence.readback_stdout);
    let matches = match kind {
        Activating => {
            success
                && matches_activation(
                    &evidence.readback_stdout,
                    requested,
                    &expected_version(saved),
                    &evidence.external_id,
                )
        }
        SuspensionRequested => {
            success && matches!(state.as_str(), "suspended" | "paused" | "stopped")
        }
        RetirementRequested => {
            success && matches!(state.as_str(), "retired" | "stopped" | "absent")
        }
    };
    if matches != (status != "activation_failed") || state != evidence.observed_state {
        return Err(SeamError::Validation(
            "receipt conflicts with host observation".into(),
        ));
    }
    Ok(())
}

fn expected_version(saved: &PersistedExecutionReceipt) -> StrategyVersionRecord {
    let e = &saved.evidence;
    StrategyVersionRecord {
        version_id: e.requested_deployment.strategy_version_ref.clone(),
        code_digest: e.code_digest.clone(),
        model_digest: e.model_digest.clone(),
    }
}

#[derive(PartialEq)]
enum Stage {
    MissingReceipt,
    AwaitingConfirmation,
    Confirmed,
}

// A successful HTTP response is only an acknowledgement. Query both ledger objects
// even on retries, so a lost response never duplicates a landed write.
async fn read_stage(
    client: &FoundryHttpClient,
    saved: &PersistedExecutionReceipt,
    fixture_time: DateTime<Utc>,
) -> Result<Stage, SeamError> {
    use super::client::{extract_properties, parse_deployment};
    let input = &saved.receipt_input;
    let (raw, receipt) = tokio::try_join!(
        client.fetch_object("StrategyDeployment", "deploymentId", &saved.deployment_id),
        client.find_receipt(&input.receipt_id),
    )?;
    if receipt.as_ref().is_some_and(|actual| actual != input) {
        return Err(SeamError::Validation(
            "execution receipt readback mismatch".into(),
        ));
    }
    let current = parse_deployment(raw.clone())?;
    let requested = &saved.evidence.requested_deployment;
    let expected = expected_version(saved);
    let pending = &current == requested;
    if pending && input.status == "activated" {
        let intent = client.hydrate_deployment_intent(raw).await?;
        if intent.strategy_version != expected {
            return Err(SeamError::Validation(
                "activation strategy identity changed".into(),
            ));
        }
        verify_intent_before_execution(
            &intent,
            super::operation_time(saved.is_fixture, fixture_time),
        )?;
    } else {
        // Failures and stops require the same deployment and artifact identity.
        // They must remain reportable after activation approval expires.
        let version = client
            .fetch_object("StrategyVersion", "versionId", &expected.version_id)
            .await?;
        if serde_json::from_value::<StrategyVersionRecord>(extract_properties(version))? != expected
        {
            return Err(SeamError::Validation("strategy identity changed".into()));
        }
        if !pending {
            verify_confirmation(saved, current, extract_properties(raw))?;
            if receipt.is_none() {
                return Err(SeamError::Validation(
                    "confirmation lacks execution receipt".into(),
                ));
            }
            return Ok(Stage::Confirmed);
        }
    }
    Ok(if receipt.is_some() {
        Stage::AwaitingConfirmation
    } else {
        Stage::MissingReceipt
    })
}

fn verify_confirmation(
    saved: &PersistedExecutionReceipt,
    current: StrategyDeploymentRecord,
    properties: serde_json::Value,
) -> Result<(), SeamError> {
    use DeploymentConfirmationAction::*;
    let mut expected = saved.evidence.requested_deployment.clone();
    let (state, observed) = match saved.confirmation_action {
        RecordDeploymentActivated { .. } => {
            expected.external_deployment_id = Some(saved.evidence.external_id.clone());
            ("Active", "active")
        }
        RecordDeploymentActivationFailed { .. } => ("ActivationFailed", "unknown"),
        RecordDeploymentSuspended { .. } => ("Suspended", "suspended"),
        RecordDeploymentRetired { .. } => ("Retired", "retired"),
    };
    expected.state = state.into();
    expected.revision = next_revision(&expected.revision)?.to_string();
    if current != expected
        || properties["lastReceiptRef"] != saved.receipt_input.receipt_id
        || properties["observedState"] != observed
        || serde_json::from_value::<DateTime<Utc>>(properties["observedAt"].clone())?
            != saved.receipt_input.observed_at
    {
        return Err(SeamError::Validation(
            "deployment confirmation does not match execution receipt".into(),
        ));
    }
    Ok(())
}

pub(super) async fn submit_persisted_receipt(
    client: &FoundryHttpClient,
    saved: &PersistedExecutionReceipt,
    fixture_time: DateTime<Utc>,
) -> Result<(), SeamError> {
    verify_envelope(saved)?;
    let mut stage = read_stage(client, saved, fixture_time).await?;
    if stage == Stage::MissingReceipt {
        client
            .apply_action(
                "RecordExecutionReceipt",
                serde_json::to_value(&saved.receipt_input)?,
                &format!("{}:receipt", saved.idempotency_key),
            )
            .await?;
        stage = read_stage(client, saved, fixture_time).await?;
    }
    if stage == Stage::AwaitingConfirmation {
        client
            .apply_action(
                saved.confirmation_action.action_name(),
                saved.confirmation_action.to_foundry_input(),
                &format!("{}:confirm", saved.idempotency_key),
            )
            .await?;
        stage = read_stage(client, saved, fixture_time).await?;
    }
    if stage != Stage::Confirmed {
        return Err(SeamError::Validation(
            "deployment or receipt write pending independent confirmation".into(),
        ));
    }
    Ok(())
}
