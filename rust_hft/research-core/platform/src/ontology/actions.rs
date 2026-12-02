//! Phase 3 Kinetic Layer: declarative Ontology Action Types, fail-closed precondition
//! validation, optimistic revision fencing, idempotency, immutable action audits,
//! and human-gated pending proposals.
//!
//! Pure Rust with zero DB/network deps so all validation and security invariants
//! test deterministically offline and back the PostgreSQL adapter identically.
use crate::{
    identity,
    ontology::{
        projection::{project_runtime_twin_instance, OntologyStore, RuntimeTwinSnapshot},
        schema::{
            ActionType, ExperienceRecord, InterfaceKind, LinkRecord, LinkType, MandatoryMarking,
            MarkingSet, ObjectEnvelope, ObjectType, Plane, PrincipalClearance, PrincipalRole, Rid,
            SCHEMA_VERSION,
        },
    },
    valid_digest,
};
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_ACTION_REASON_LEN: usize = 1024;
pub const MAX_EXPECTED_REVISIONS: usize = 32;

fn valid_idempotency_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

fn valid_bounded_text(s: &str, max_len: usize) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty() && s.len() <= max_len
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionParams {
    SubmitResearchRun {
        request_sha256: String,
        run_rid: Rid,
        data_view_rid: Rid,
    },
    CancelComputeTask {
        task_rid: Rid,
        reason: String,
    },
    DistillExperienceRecord {
        record: ExperienceRecord,
    },
    ProposeCampaignFreeze {
        campaign_id: String,
        experiment_rid: Rid,
        data_view_rid: Rid,
        budget_trials: u32,
        rationale: String,
    },
    ProposePromotion {
        candidate_rid: Rid,
        evaluation_rid: Rid,
        rationale: String,
    },
    RecordRuntimeTwinSnapshot {
        snapshot: RuntimeTwinSnapshot,
    },
    RequestRuntimePause {
        runtime_instance_rid: Rid,
        reason: String,
    },
    RequestRuntimeResume {
        runtime_instance_rid: Rid,
        approval_receipt_sha256: String,
        reason: String,
    },
    RecordGateVerdict {
        release_unit_rid: Rid,
        gate_verdict_sha256: String,
        passed: bool,
        summary: String,
    },
}

impl ActionParams {
    pub const fn action_type(&self) -> ActionType {
        match self {
            Self::SubmitResearchRun { .. } => ActionType::SubmitResearchRun,
            Self::CancelComputeTask { .. } => ActionType::CancelComputeTask,
            Self::DistillExperienceRecord { .. } => ActionType::DistillExperienceRecord,
            Self::ProposeCampaignFreeze { .. } => ActionType::ProposeCampaignFreeze,
            Self::ProposePromotion { .. } => ActionType::ProposePromotion,
            Self::RecordRuntimeTwinSnapshot { .. } => ActionType::RecordRuntimeTwinSnapshot,
            Self::RequestRuntimePause { .. } => ActionType::RequestRuntimePause,
            Self::RequestRuntimeResume { .. } => ActionType::RequestRuntimeResume,
            Self::RecordGateVerdict { .. } => ActionType::RecordGateVerdict,
        }
    }

    pub const fn execution_mode(&self) -> ActionExecutionMode {
        match self {
            Self::ProposeCampaignFreeze { .. } | Self::ProposePromotion { .. } => {
                ActionExecutionMode::PendingApproval
            }
            _ => ActionExecutionMode::DirectApply,
        }
    }

    pub fn target_rids(&self) -> Vec<Rid> {
        match self {
            Self::SubmitResearchRun {
                run_rid,
                data_view_rid,
                ..
            } => vec![run_rid.clone(), data_view_rid.clone()],
            Self::CancelComputeTask { task_rid, .. } => vec![task_rid.clone()],
            Self::DistillExperienceRecord { record } => {
                vec![record.source_evaluation_rid.clone()]
            }
            Self::ProposeCampaignFreeze {
                experiment_rid,
                data_view_rid,
                ..
            } => vec![experiment_rid.clone(), data_view_rid.clone()],
            Self::ProposePromotion {
                candidate_rid,
                evaluation_rid,
                ..
            } => vec![candidate_rid.clone(), evaluation_rid.clone()],
            Self::RecordRuntimeTwinSnapshot { snapshot } => snapshot
                .deployment_envelope_id
                .as_deref()
                .and_then(|id| Rid::new(ObjectType::DeploymentEnvelope, id).ok())
                .into_iter()
                .collect(),
            Self::RequestRuntimePause {
                runtime_instance_rid,
                ..
            }
            | Self::RequestRuntimeResume {
                runtime_instance_rid,
                ..
            } => vec![runtime_instance_rid.clone()],
            Self::RecordGateVerdict {
                release_unit_rid, ..
            } => vec![release_unit_rid.clone()],
        }
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            Self::SubmitResearchRun {
                request_sha256,
                run_rid,
                data_view_rid,
            } => {
                ensure!(
                    valid_digest(request_sha256)
                        && run_rid.object_type() == ObjectType::ResearchRun
                        && matches!(
                            data_view_rid.object_type(),
                            ObjectType::CexDataView | ObjectType::PredictionCohort
                        ),
                    "invalid submit_research_run action parameters"
                );
            }
            Self::CancelComputeTask { task_rid, reason } => {
                ensure!(
                    task_rid.object_type() == ObjectType::ComputeTask
                        && valid_bounded_text(reason, MAX_ACTION_REASON_LEN),
                    "invalid cancel_compute_task action parameters"
                );
            }
            Self::DistillExperienceRecord { record } => {
                record.validate()?;
            }
            Self::ProposeCampaignFreeze {
                campaign_id,
                experiment_rid,
                data_view_rid,
                budget_trials,
                rationale,
            } => {
                ensure!(
                    valid_idempotency_key(campaign_id)
                        && experiment_rid.object_type() == ObjectType::Experiment
                        && matches!(
                            data_view_rid.object_type(),
                            ObjectType::CexDataView | ObjectType::PredictionCohort
                        )
                        && (1..=10_000).contains(budget_trials)
                        && valid_bounded_text(rationale, MAX_ACTION_REASON_LEN),
                    "invalid propose_campaign_freeze parameters"
                );
            }
            Self::ProposePromotion {
                candidate_rid,
                evaluation_rid,
                rationale,
            } => {
                ensure!(
                    candidate_rid.object_type() == ObjectType::Candidate
                        && evaluation_rid.object_type() == ObjectType::EvaluationRecord
                        && valid_bounded_text(rationale, MAX_ACTION_REASON_LEN),
                    "invalid propose_promotion parameters"
                );
            }
            Self::RecordRuntimeTwinSnapshot { snapshot } => {
                Rid::new(ObjectType::RuntimeInstance, &snapshot.instance_id)?;
                if let Some(env_id) = &snapshot.deployment_envelope_id {
                    Rid::new(ObjectType::DeploymentEnvelope, env_id)?;
                }
                ensure!(
                    matches!(
                        snapshot.mode.as_str(),
                        "quotes_only" | "paper" | "shadow" | "live_small"
                    ) && matches!(
                        snapshot.state.as_str(),
                        "active" | "degraded" | "paused" | "emergency"
                    ) && valid_digest(&snapshot.policy_hash)
                        && snapshot.revision >= 0
                        && snapshot.observed_at_ms >= 0,
                    "invalid record_runtime_twin_snapshot parameters"
                );
            }
            Self::RequestRuntimePause {
                runtime_instance_rid,
                reason,
            } => {
                ensure!(
                    runtime_instance_rid.object_type() == ObjectType::RuntimeInstance
                        && valid_bounded_text(reason, MAX_ACTION_REASON_LEN),
                    "invalid request_runtime_pause parameters"
                );
            }
            Self::RequestRuntimeResume {
                runtime_instance_rid,
                approval_receipt_sha256,
                reason,
            } => {
                ensure!(
                    runtime_instance_rid.object_type() == ObjectType::RuntimeInstance
                        && valid_digest(approval_receipt_sha256)
                        && valid_bounded_text(reason, MAX_ACTION_REASON_LEN),
                    "invalid request_runtime_resume parameters"
                );
            }
            Self::RecordGateVerdict {
                release_unit_rid,
                gate_verdict_sha256,
                summary,
                ..
            } => {
                ensure!(
                    matches!(
                        release_unit_rid.object_type(),
                        ObjectType::ReleaseUnit | ObjectType::BuildArtifact
                    ) && valid_digest(gate_verdict_sha256)
                        && valid_bounded_text(summary, MAX_ACTION_REASON_LEN),
                    "invalid record_gate_verdict parameters"
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionExecutionMode {
    DirectApply,
    PendingApproval,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Reserved,
    Applied,
    PendingApproval,
    Settled,
}

impl ActionStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Applied => "applied",
            Self::PendingApproval => "pending_approval",
            Self::Settled => "settled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionRequest {
    pub schema: u32,
    pub idempotency_key: String,
    #[serde(default)]
    pub expected_revisions: BTreeMap<Rid, i64>,
    pub params: ActionParams,
}

impl ActionRequest {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema == SCHEMA_VERSION,
            "unsupported action request schema"
        );
        ensure!(
            valid_idempotency_key(&self.idempotency_key),
            "invalid action idempotency_key"
        );
        ensure!(
            self.expected_revisions.len() <= MAX_EXPECTED_REVISIONS
                && self.expected_revisions.values().all(|rev| *rev >= 0),
            "invalid expected_revisions fence"
        );
        self.params.validate()
    }

    pub fn params_sha256(&self) -> Result<String> {
        self.validate()?;
        identity(&json!({
            "expected_revisions": self.expected_revisions,
            "params": self.params,
        }))
    }

    pub fn action_id(&self, tenant: &str, principal_id: &str) -> Result<String> {
        let params_sha = self.params_sha256()?;
        identity(&json!({
            "schema": self.schema,
            "tenant": tenant,
            "principal_id": principal_id,
            "action_type": self.params.action_type().as_str(),
            "idempotency_key": self.idempotency_key,
            "params_sha256": params_sha,
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionValidationVerdict {
    pub valid: bool,
    pub action_type: ActionType,
    pub mode: ActionExecutionMode,
    pub target_rids: Vec<Rid>,
    pub rejection_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionAuditRecord {
    pub schema: u32,
    pub tenant: String,
    pub action_id: String,
    pub action_type: ActionType,
    pub principal_id: String,
    pub principal_role: PrincipalRole,
    pub idempotency_key: String,
    pub params_sha256: String,
    pub status: ActionStatus,
    /// Effective mandatory markings covering the action descriptor and all target/fenced objects.
    pub markings: MarkingSet,
    pub target_rids: Vec<Rid>,
    pub affected_rids: Vec<Rid>,
    pub receipt_sha256: Option<String>,
    pub created_at_ms: i64,
    pub payload: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Pending,
    Approved,
    Rejected,
    Superseded,
}

impl ProposalStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Superseded => "superseded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingProposal {
    pub schema: u32,
    pub tenant: String,
    pub proposal_id: String,
    pub action_type: ActionType,
    pub proposer_principal_id: String,
    pub idempotency_key: String,
    pub target_rids: Vec<Rid>,
    /// Effective mandatory markings covering the action, target objects, and fenced objects.
    pub markings: MarkingSet,
    pub status: ProposalStatus,
    pub proposal_sha256: String,
    pub created_at_ms: i64,
    pub payload: Value,
}

/// Deterministic in-memory Kinetic Action Engine backing dry-run validation,
/// optimistic fencing, idempotent replay, immutable audits, and pending proposals.
#[derive(Debug, Default)]
pub struct ActionEngine {
    audits: BTreeMap<(String, ActionType, String), ActionAuditRecord>,
    proposals: BTreeMap<(String, ActionType, String), PendingProposal>,
}

impl ActionEngine {
    pub fn new() -> Self {
        Self::default()
    }

    fn check_authorization_and_targets(
        &self,
        store: &OntologyStore,
        clearance: &PrincipalClearance,
        request: &ActionRequest,
    ) -> Result<MarkingSet> {
        clearance.validate()?;
        request.validate()?;
        let action_type = request.params.action_type();
        let target_rids = request.params.target_rids();

        let mut combined_markings = MarkingSet::default();
        for rid in &target_rids {
            let Some(obj) = store.get_object(clearance, rid)? else {
                bail!("target object missing or unauthorized");
            };
            combined_markings = combined_markings.union(&obj.markings);
        }

        if combined_markings.is_empty() {
            combined_markings = MarkingSet::from_iter_markings(
                action_type.descriptor().required_markings.iter().copied(),
            );
        }

        ensure!(
            clearance.can_apply_action(action_type, &combined_markings),
            "principal {} is not authorized to apply action {}",
            clearance.principal_id,
            action_type.as_str()
        );

        match &request.params {
            ActionParams::DistillExperienceRecord { record } => {
                let Some(eval_obj) = store.get_object(clearance, &record.source_evaluation_rid)?
                else {
                    bail!("target object missing or unauthorized");
                };
                ensure!(
                    eval_obj.markings == MarkingSet::single(MandatoryMarking::DataDev),
                    "ACO distillation requires strictly M:DATA_DEV evaluation"
                );
            }
            ActionParams::ProposeCampaignFreeze { data_view_rid, .. } => {
                let Some(view_obj) = store.get_object(clearance, data_view_rid)? else {
                    bail!("target object missing or unauthorized");
                };
                ensure!(
                    view_obj.markings == MarkingSet::single(MandatoryMarking::DataDev),
                    "campaign freeze proposal requires M:DATA_DEV view"
                );
            }
            ActionParams::RequestRuntimeResume { .. } => {
                ensure!(
                    clearance.role == PrincipalRole::HumanOperator,
                    "runtime resume is strictly restricted to human_operator"
                );
            }
            _ => {}
        }

        Ok(combined_markings)
    }

    fn check_preconditions(
        &self,
        store: &OntologyStore,
        clearance: &PrincipalClearance,
        request: &ActionRequest,
    ) -> Result<MarkingSet> {
        let mut combined_markings =
            self.check_authorization_and_targets(store, clearance, request)?;
        let action_type = request.params.action_type();

        let idemp_key = (
            clearance.tenant.clone(),
            action_type,
            request.idempotency_key.clone(),
        );
        if let Some(existing) = self.audits.get(&idemp_key) {
            let params_sha = request.params_sha256()?;
            ensure!(
                existing.params_sha256 == params_sha
                    && existing.principal_id == clearance.principal_id
                    && clearance.can_read(&existing.markings),
                "idempotency key conflict or unauthorized replay for action {}",
                action_type.as_str()
            );
            return Ok(combined_markings);
        }

        // Optimistic revision fences apply to new (non-replayed) executions.
        for (rid, expected_rev) in &request.expected_revisions {
            let Some(obj) = store.get_object(clearance, rid)? else {
                bail!("fenced object missing or unauthorized");
            };
            ensure!(
                obj.revision == *expected_rev,
                "optimistic revision mismatch for {}: expected {}, actual {}",
                rid,
                expected_rev,
                obj.revision
            );
            combined_markings = combined_markings.union(&obj.markings);
        }

        ensure!(
            clearance.can_apply_action(action_type, &combined_markings),
            "principal {} is not authorized to apply action {}",
            clearance.principal_id,
            action_type.as_str()
        );

        if matches!(request.params, ActionParams::DistillExperienceRecord { .. }) {
            ensure!(
                combined_markings == MarkingSet::single(MandatoryMarking::DataDev),
                "ACO distillation requires effective markings to be strictly M:DATA_DEV"
            );
        }

        Ok(combined_markings)
    }

    /// Side-effect-free precondition check (`ontology.action.validate`).
    pub fn validate_action(
        &self,
        store: &OntologyStore,
        clearance: &PrincipalClearance,
        request: &ActionRequest,
    ) -> ActionValidationVerdict {
        let action_type = request.params.action_type();
        let mode = request.params.execution_mode();
        let target_rids = request.params.target_rids();
        match self.check_preconditions(store, clearance, request) {
            Ok(_) => ActionValidationVerdict {
                valid: true,
                action_type,
                mode,
                target_rids,
                rejection_reason: None,
            },
            Err(err) => ActionValidationVerdict {
                valid: false,
                action_type,
                mode,
                target_rids,
                rejection_reason: Some(err.to_string()),
            },
        }
    }

    /// Governed Action execution (`ontology.action.apply`) with idempotent replay,
    /// optimistic fencing, and immutable audit trail.
    pub fn apply_action(
        &mut self,
        store: &mut OntologyStore,
        clearance: &PrincipalClearance,
        request: &ActionRequest,
        now_ms: i64,
    ) -> Result<ActionAuditRecord> {
        ensure!(now_ms >= 0, "invalid negative timestamp");
        let action_type = request.params.action_type();
        let idemp_key = (
            clearance.tenant.clone(),
            action_type,
            request.idempotency_key.clone(),
        );

        // Verify clearance & preconditions BEFORE checking idempotent replay so a
        // revoked or unauthorized principal cannot read back a prior audit record.
        let effective_markings = self.check_preconditions(store, clearance, request)?;

        if let Some(existing) = self.audits.get(&idemp_key) {
            return Ok(existing.clone());
        }

        let params_sha256 = request.params_sha256()?;
        let action_id = request.action_id(&clearance.tenant, &clearance.principal_id)?;
        let target_rids = request.params.target_rids();
        let audit_markings = effective_markings.union(&MarkingSet::from_iter_markings(
            action_type.descriptor().required_markings.iter().copied(),
        ));
        let mut affected_rids = Vec::new();
        let mut receipt_sha256 = None;
        let status;

        match &request.params {
            ActionParams::DistillExperienceRecord { record } => {
                ensure!(
                    audit_markings == MarkingSet::single(MandatoryMarking::DataDev),
                    "ACO distillation requires effective markings to be strictly M:DATA_DEV"
                );
                let exp_rid = store.record_experience(clearance, record.clone(), now_ms)?;
                receipt_sha256 = Some(exp_rid.identity().to_string());
                affected_rids.push(exp_rid);
                status = ActionStatus::Settled;
            }
            ActionParams::RecordRuntimeTwinSnapshot { snapshot } => {
                let mut batch = project_runtime_twin_instance(&clearance.tenant, snapshot)?;
                for obj in &mut batch.objects {
                    obj.markings = obj.markings.union(&audit_markings);
                    affected_rids.push(obj.rid.clone());
                }
                for link in &mut batch.links {
                    link.markings = link.markings.union(&audit_markings);
                }
                store.apply_batch(batch)?;
                status = ActionStatus::Settled;
            }
            ActionParams::RecordGateVerdict {
                release_unit_rid,
                gate_verdict_sha256,
                passed,
                summary,
            } => {
                let gate_rid = Rid::new(ObjectType::GateVerdict, gate_verdict_sha256)?;
                let ops_marking = MarkingSet::single(MandatoryMarking::OpsRelease);
                let rel_obj = store
                    .get_object(clearance, release_unit_rid)?
                    .ok_or_else(|| anyhow::anyhow!("target object missing or unauthorized"))?;
                let gate_markings = audit_markings.union(&rel_obj.markings).union(&ops_marking);
                let gate_obj = ObjectEnvelope {
                    schema: SCHEMA_VERSION,
                    rid: gate_rid.clone(),
                    object_type: ObjectType::GateVerdict,
                    plane: Plane::Operations,
                    tenant: clearance.tenant.clone(),
                    interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
                    markings: gate_markings.clone(),
                    content_sha256: Some(gate_verdict_sha256.clone()),
                    revision: 0,
                    observed_at_ms: now_ms,
                    properties: json!({
                        "release_unit_rid": release_unit_rid.as_str(),
                        "gate_verdict_sha256": gate_verdict_sha256,
                        "passed": passed,
                        "summary": summary,
                    }),
                };
                store.upsert_object(gate_obj)?;
                let link = LinkRecord {
                    schema: SCHEMA_VERSION,
                    from_rid: release_unit_rid.clone(),
                    link_type: LinkType::CheckedBy,
                    to_rid: gate_rid.clone(),
                    tenant: clearance.tenant.clone(),
                    markings: gate_markings,
                    created_at_ms: now_ms,
                };
                store.upsert_link(link)?;
                receipt_sha256 = Some(gate_verdict_sha256.clone());
                affected_rids.push(gate_rid);
                status = ActionStatus::Settled;
            }
            ActionParams::ProposeCampaignFreeze { .. } | ActionParams::ProposePromotion { .. } => {
                let proposal_sha = params_sha256.clone();
                let proposal = PendingProposal {
                    schema: SCHEMA_VERSION,
                    tenant: clearance.tenant.clone(),
                    proposal_id: action_id.clone(),
                    action_type,
                    proposer_principal_id: clearance.principal_id.clone(),
                    idempotency_key: request.idempotency_key.clone(),
                    target_rids: target_rids.clone(),
                    markings: audit_markings.clone(),
                    status: ProposalStatus::Pending,
                    proposal_sha256: proposal_sha.clone(),
                    created_at_ms: now_ms,
                    payload: serde_json::to_value(&request.params)?,
                };
                self.proposals.insert(idemp_key.clone(), proposal);
                receipt_sha256 = Some(proposal_sha);
                status = ActionStatus::PendingApproval;
            }
            ActionParams::SubmitResearchRun { request_sha256, .. } => {
                // External PG admission + worker execution settles asynchronously.
                receipt_sha256 = Some(request_sha256.clone());
                affected_rids.extend(target_rids.iter().cloned());
                status = ActionStatus::Applied;
            }
            ActionParams::CancelComputeTask { task_rid, .. } => {
                affected_rids.push(task_rid.clone());
                status = ActionStatus::Applied;
            }
            ActionParams::RequestRuntimePause {
                runtime_instance_rid,
                ..
            } => {
                // Offline contract engine records a validated intent as `Reserved` (never
                // `Applied`); actual runtime dispatch requires Phase 4 runtime control bridge.
                affected_rids.push(runtime_instance_rid.clone());
                status = ActionStatus::Reserved;
            }
            ActionParams::RequestRuntimeResume {
                runtime_instance_rid,
                approval_receipt_sha256,
                ..
            } => {
                receipt_sha256 = Some(approval_receipt_sha256.clone());
                affected_rids.push(runtime_instance_rid.clone());
                status = ActionStatus::Reserved;
            }
        }

        let audit = ActionAuditRecord {
            schema: SCHEMA_VERSION,
            tenant: clearance.tenant.clone(),
            action_id,
            action_type,
            principal_id: clearance.principal_id.clone(),
            principal_role: clearance.role,
            idempotency_key: request.idempotency_key.clone(),
            params_sha256,
            status,
            markings: audit_markings,
            target_rids,
            affected_rids,
            receipt_sha256,
            created_at_ms: now_ms,
            payload: serde_json::to_value(&request.params)?,
        };
        self.audits.insert(idemp_key, audit.clone());
        Ok(audit)
    }

    pub fn list_pending_proposals(
        &self,
        store: &OntologyStore,
        clearance: &PrincipalClearance,
    ) -> Result<Vec<PendingProposal>> {
        clearance.validate()?;
        let mut out = Vec::new();
        for proposal in self.proposals.values() {
            if proposal.tenant != clearance.tenant
                || proposal.status != ProposalStatus::Pending
                || !clearance.can_read(&proposal.markings)
            {
                continue;
            }
            let mut all_targets_visible = true;
            for rid in &proposal.target_rids {
                if store.get_object(clearance, rid)?.is_none() {
                    all_targets_visible = false;
                    break;
                }
            }
            if all_targets_visible {
                out.push(proposal.clone());
            }
        }
        Ok(out)
    }

    pub fn list_audits(
        &self,
        store: &OntologyStore,
        clearance: &PrincipalClearance,
    ) -> Result<Vec<ActionAuditRecord>> {
        clearance.validate()?;
        let mut out = Vec::new();
        for audit in self.audits.values() {
            if audit.tenant != clearance.tenant || !clearance.can_read(&audit.markings) {
                continue;
            }
            let mut all_targets_visible = true;
            for rid in &audit.target_rids {
                if store.get_object(clearance, rid)?.is_none() {
                    all_targets_visible = false;
                    break;
                }
            }
            if all_targets_visible {
                out.push(audit.clone());
            }
        }
        Ok(out)
    }
}
