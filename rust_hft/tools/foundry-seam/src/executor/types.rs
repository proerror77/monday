//! Governance intent, command allowlist, Foundry target, and durable receipt contracts.

use crate::redact::{is_loopback_url, validate_foundry_url};
use crate::SeamError;
use chrono::{DateTime, Utc};
use hft_fs_safety::read_bound_regular;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use url::Url;

pub(crate) const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_ORG: &str = "monday";
const DEFAULT_ONTOLOGY: &str = "MondayV2";
const FORBIDDEN_SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "fish",
    "ksh",
    "csh",
    "tcsh",
    "cmd",
    "cmd.exe",
    "powershell",
    "pwsh",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeploymentIntentKind {
    Activating,
    SuspensionRequested,
    RetirementRequested,
}

impl DeploymentIntentKind {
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
            Self::Activating => "ActivateStrategy",
            Self::SuspensionRequested => "SuspendStrategy",
            Self::RetirementRequested => "RetireStrategy",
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

/// StrategyDeployment properties as exposed by MondayV2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StrategyDeploymentRecord {
    pub deployment_id: String,
    #[serde(default)]
    pub title: Option<String>,
    pub state: String,
    pub revision: String,
    pub strategy_version_ref: String,
    pub target_portfolio_ref: String,
    #[serde(default)]
    pub trading_account_ref: Option<String>,
    pub target_runtime_deployment_ref: String,
    #[serde(default)]
    pub environment_ref: Option<String>,
    #[serde(default)]
    pub allocation_proposal_ref: Option<String>,
    #[serde(default)]
    pub risk_assessment_ref: Option<String>,
    #[serde(default)]
    pub approval_ref: Option<String>,
    pub config_digest: String,
    #[serde(default)]
    pub external_deployment_id: Option<String>,
}

/// Output of `InspectDeploymentReadiness` from `solution-v2/ontology/governance.mjs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentReadiness {
    pub deployment_id: String,
    pub state: String,
    #[serde(default)]
    pub desired_state: Option<String>,
    #[serde(default)]
    pub observed_state: Option<String>,
    pub allocation_approved: bool,
    pub risk_passed: bool,
    pub approval_valid: bool,
    pub has_external_receipt: bool,
    pub governance_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StrategyVersionRecord {
    pub version_id: String,
    pub code_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_digest: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllocationProposalRecord {
    pub proposal_id: String,
    pub version_ref: String,
    pub portfolio_ref: String,
    #[serde(default)]
    pub portfolio_snapshot_ref: Option<String>,
    pub amount: f64,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RiskAssessmentRecord {
    pub assessment_id: String,
    pub portfolio_snapshot_ref: String,
    pub strategy_version_ref: String,
    pub allocation_proposal_ref: String,
    pub result: String,
    pub valid_until: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RiskApprovalRecord {
    pub approval_id: String,
    pub assessment_ref: String,
    pub approver: String,
    pub portfolio_revision: String,
    pub deployment_digest: String,
    pub amount: f64,
    pub valid_until: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortfolioSnapshotRecord {
    pub snapshot_id: String,
    pub portfolio_ref: String,
    pub revision: String,
    pub reconciled: String,
}

/// Complete self-contained intent bundle (loaded from Foundry or offline fixture file).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentIntentBundle {
    pub deployment: StrategyDeploymentRecord,
    pub readiness: DeploymentReadiness,
    pub strategy_version: StrategyVersionRecord,
    #[serde(default)]
    pub allocation_proposal: Option<AllocationProposalRecord>,
    #[serde(default)]
    pub risk_assessment: Option<RiskAssessmentRecord>,
    #[serde(default)]
    pub risk_approval: Option<RiskApprovalRecord>,
    #[serde(default)]
    pub portfolio_snapshot: Option<PortfolioSnapshotRecord>,
}

/// Single allow-listed host command executed directly via `Command::new` (no shell).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandTemplate {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// Explicit allowlist of deterministic host commands for activate/suspend/retire/readback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandAllowlist {
    pub activate: CommandTemplate,
    pub suspend: CommandTemplate,
    pub retire: CommandTemplate,
    pub readback: CommandTemplate,
}

impl CommandAllowlist {
    pub fn load(path: &Path) -> Result<Self, SeamError> {
        let bytes = read_bound_regular(path, MAX_FILE_BYTES)?;
        let list: Self = serde_json::from_slice(&bytes)?;
        list.validate()?;
        Ok(list)
    }

    pub fn validate(&self) -> Result<(), SeamError> {
        for (name, tpl) in [
            ("activate", &self.activate),
            ("suspend", &self.suspend),
            ("retire", &self.retire),
            ("readback", &self.readback),
        ] {
            validate_command_template(name, tpl)?;
        }
        Ok(())
    }

    pub(crate) fn for_intent(&self, kind: DeploymentIntentKind) -> &CommandTemplate {
        match kind {
            DeploymentIntentKind::Activating => &self.activate,
            DeploymentIntentKind::SuspensionRequested => &self.suspend,
            DeploymentIntentKind::RetirementRequested => &self.retire,
        }
    }
}

pub(crate) fn validate_command_template(
    label: &str,
    tpl: &CommandTemplate,
) -> Result<(), SeamError> {
    let prog = tpl.program.trim();
    if prog.is_empty() || prog.contains('\0') || prog.chars().any(char::is_whitespace) {
        return Err(SeamError::Validation(format!(
            "allowlist command '{label}' has invalid program path"
        )));
    }
    let basename = Path::new(prog)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(prog)
        .to_ascii_lowercase();
    if FORBIDDEN_SHELLS.contains(&basename.as_str()) {
        return Err(SeamError::Validation(format!(
            "allowlist command '{label}' forbids shell interpreter '{basename}'"
        )));
    }
    for arg in &tpl.args {
        if arg.contains('\0') {
            return Err(SeamError::Validation(format!(
                "allowlist command '{label}' argument contains NUL byte"
            )));
        }
    }
    Ok(())
}

/// Target configuration for connecting to MDN Foundry over HTTP.
#[derive(Debug, Clone)]
pub struct FoundryTargetConfig {
    pub base_url: Url,
    pub organization: String,
    pub ontology: String,
    pub bearer_token: String,
    pub allow_test_target: bool,
}

impl FoundryTargetConfig {
    pub fn new(
        raw_url: &str,
        organization: Option<String>,
        ontology: Option<String>,
        bearer_token: String,
        allow_test_target: bool,
    ) -> Result<Self, SeamError> {
        let base_url = validate_foundry_url(raw_url)?;
        let token = bearer_token.trim().to_string();
        if token.is_empty() {
            return Err(SeamError::Validation(
                "Foundry target requires a non-empty bearer token".to_string(),
            ));
        }
        Ok(Self {
            base_url,
            organization: organization.unwrap_or_else(|| DEFAULT_ORG.to_string()),
            ontology: ontology.unwrap_or_else(|| DEFAULT_ONTOLOGY.to_string()),
            bearer_token: token,
            allow_test_target,
        })
    }

    pub(crate) fn verify_fixture_post_allowed(&self, is_fixture: bool) -> Result<(), SeamError> {
        if !is_fixture {
            return Ok(());
        }
        if !self.allow_test_target || !is_loopback_url(&self.base_url) {
            return Err(SeamError::Validation(
                "refusing to post fixture-originated receipt to a non-test or non-loopback Foundry target"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// Input payload matching `RecordExecutionReceipt` in `solution-v2/ontology/governance.mjs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordExecutionReceiptInput {
    pub receipt_id: String,
    pub title: String,
    pub operation_id: String,
    pub external_id: String,
    pub provider_ref: String,
    pub status: String,
    pub sequence: u64,
    pub observed_at: DateTime<Utc>,
    pub payload_digest: String,
    pub verified_source: String,
}

/// Deployment confirmation action submitted after `RecordExecutionReceipt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "PascalCase")]
pub enum DeploymentConfirmationAction {
    RecordDeploymentActivated {
        deployment_id: String,
        receipt_id: String,
        external_deployment_id: String,
    },
    RecordDeploymentActivationFailed {
        deployment_id: String,
        receipt_id: String,
    },
    RecordDeploymentSuspended {
        deployment_id: String,
        receipt_id: String,
    },
    RecordDeploymentRetired {
        deployment_id: String,
        receipt_id: String,
    },
}

impl DeploymentConfirmationAction {
    pub fn action_name(&self) -> &'static str {
        match self {
            Self::RecordDeploymentActivated { .. } => "RecordDeploymentActivated",
            Self::RecordDeploymentActivationFailed { .. } => "RecordDeploymentActivationFailed",
            Self::RecordDeploymentSuspended { .. } => "RecordDeploymentSuspended",
            Self::RecordDeploymentRetired { .. } => "RecordDeploymentRetired",
        }
    }

    pub fn to_foundry_input(&self) -> Value {
        match self {
            Self::RecordDeploymentActivated {
                deployment_id,
                receipt_id,
                external_deployment_id,
            } => json!({
                "deployment": { "type": "StrategyDeployment", "id": deployment_id },
                "receipt": { "type": "ExecutionReceipt", "id": receipt_id },
                "externalDeploymentId": external_deployment_id,
            }),
            Self::RecordDeploymentActivationFailed {
                deployment_id,
                receipt_id,
            }
            | Self::RecordDeploymentSuspended {
                deployment_id,
                receipt_id,
            }
            | Self::RecordDeploymentRetired {
                deployment_id,
                receipt_id,
            } => json!({
                "deployment": { "type": "StrategyDeployment", "id": deployment_id },
                "receipt": { "type": "ExecutionReceipt", "id": receipt_id },
            }),
        }
    }
}

/// Redacted execution + readback evidence hashed to produce `payloadDigest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiptEvidence {
    /// Bind even failed activations and stop receipts to the original target.
    pub requested_deployment: StrategyDeploymentRecord,
    pub verified_source: String,
    pub model_digest: Option<String>,
    pub is_fixture: bool,
    pub deployment_id: String,
    pub revision: String,
    pub idempotency_key: String,
    pub operation_id: String,
    pub external_id: String,
    pub code_digest: String,
    pub config_digest: String,
    pub command_program: String,
    pub command_exit_code: i32,
    pub command_stdout: String,
    pub command_stderr: String,
    pub readback_program: String,
    pub readback_exit_code: i32,
    pub readback_stdout: String,
    pub readback_stderr: String,
    pub observed_state: String,
    pub status: String,
    pub observed_at: DateTime<Utc>,
}

/// Durable local receipt persisted atomically BEFORE Foundry submission so network
/// failures never lose stop/activation evidence and `replay-receipt` can retry safely.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedExecutionReceipt {
    pub schema_version: String,
    pub deployment_id: String,
    pub revision: String,
    pub idempotency_key: String,
    pub is_fixture: bool,
    pub evidence: ReceiptEvidence,
    pub receipt_input: RecordExecutionReceiptInput,
    pub confirmation_action: DeploymentConfirmationAction,
    pub submitted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Outcome of executing one governance intent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteIntentReport {
    pub deployment_id: String,
    pub revision: String,
    pub idempotency_key: String,
    pub receipt_id: String,
    pub payload_digest: String,
    pub receipt_path: PathBuf,
    pub status: String,
    pub confirmation_action: String,
    pub submitted: bool,
}

/// Runtime options for executing a governance intent.
#[derive(Debug, Clone)]
pub struct ExecuteOptions {
    pub receipt_dir: PathBuf,
    pub executor_id: String,
    pub allowlist: CommandAllowlist,
    pub foundry: Option<FoundryTargetConfig>,
    pub is_fixture: bool,
    pub dry_run: bool,
    pub now: DateTime<Utc>,
}
