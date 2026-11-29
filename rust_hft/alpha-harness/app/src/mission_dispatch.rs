use hft_research_artifacts::identity::validate_dns_label;
#[cfg(any(feature = "operator", test))]
use hft_research_dispatch_io::{
    ensure_kubectl_success, kubectl_binary, kubectl_json, kubectl_with_input,
    validate_cluster_target,
};
pub(crate) mod admission;
#[cfg(any(feature = "operator", test))]
pub(crate) mod controller;
pub(crate) mod final_admission;
#[cfg(any(feature = "operator", test))]
pub(crate) mod final_authority;
#[cfg(any(feature = "operator", test))]
pub(crate) mod platform_admission;
#[cfg(any(feature = "operator", test))]
pub(crate) mod platform_terminal;
pub(crate) mod sequence_admission;
#[cfg(any(feature = "operator", test))]
pub(crate) mod stage_controller;
#[cfg(any(feature = "operator", test))]
pub(crate) mod study_authority;
#[cfg(any(feature = "operator", test))]
mod terminal;

use crate::{
    cli::{print_json, MissionDispatchInspectArgs, MissionDispatchSubmitArgs},
    mission_campaign::{serialize_request, CampaignRequest},
};
use alpha_domain::{
    campaign_control::{verify_campaign_root_grant, SignedCampaignRootGrantV1},
    campaign_horizon::CampaignNextFamilyParentV1,
    research_accelerator::{cpu_research_container_resources, cpu_research_node_selector},
};
use alpha_store::campaign_ledger::{
    CampaignLedgerEventV1, CampaignStudyLedgerEventV1, CampaignStudySnapshotV1,
};
use alpha_store::AlphaStore;
use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

const MAX_SUBMISSION_BYTES: u64 = 1024 * 1024;
const ACTIVE_DEADLINE_SECONDS: u64 = 21_608;

#[derive(Debug)]
pub(crate) struct AuthenticatedCampaignParent {
    pub(crate) parent: CampaignNextFamilyParentV1,
    pub(crate) study_grant: alpha_domain::campaign_study::SignedCampaignStudyGrantV1,
    pub(crate) request: CampaignRequest,
    pub(crate) result_bytes: Vec<u8>,
}

/// Original settled dispatch identity. Caller JSON and hashes cannot construct it.
pub(crate) struct AuthenticatedSettledCampaignSource {
    store: AlphaStore,
    request: CampaignRequest,
    reservation: alpha_domain::campaign_control::CampaignAttemptReservationV1,
    settlement: alpha_domain::campaign_control::CampaignAttemptSettlementV1,
    result_sha256: String,
    result_bytes: Vec<u8>,
    family_receipt_sha256: String,
    terminal_job_uid: String,
    terminal_pod_uid: String,
}

impl AuthenticatedSettledCampaignSource {
    pub(crate) fn request(&self) -> &CampaignRequest {
        &self.request
    }
    pub(crate) fn request_sha256(&self) -> &str {
        &self.reservation.request_sha256
    }
    pub(crate) fn result_sha256(&self) -> &str {
        &self.result_sha256
    }
    pub(crate) fn result_bytes(&self) -> &[u8] {
        &self.result_bytes
    }
    pub(crate) fn is_negative(&self) -> bool {
        self.settlement.outcome
            == alpha_domain::campaign_control::CampaignAttemptOutcomeV1::NoCandidate
    }
}

#[derive(Debug, Deserialize)]
struct SettlementReadback {
    status: String,
    operation_id: String,
    request_sha256: String,
    campaign_result_sha256: String,
    job_uid: Option<String>,
    pod_uid: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MissionDispatchSubmission {
    attempt_id: String,
    image: String,
    request: CampaignRequest,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SubmissionRenderReport {
    pub(crate) request_sha256: String,
    pub(crate) submission_identity_sha256: String,
    pub(crate) job_name: String,
    pub(crate) secret_name: String,
}

#[derive(Debug)]
struct ValidatedSubmission {
    submission: MissionDispatchSubmission,
    image_digest: String,
    request_sha256: String,
    request_json: String,
    submission_identity_sha256: String,
    job_name: String,
    secret_name: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SubmissionObjectState {
    #[default]
    Unknown,
    Created,
    Adopted,
}

#[cfg(any(feature = "operator", test))]
pub fn inspect(args: MissionDispatchInspectArgs) -> anyhow::Result<()> {
    if sequence_admission::is_study_submission(&args.submission)? {
        return sequence_admission::inspect(args);
    }
    if final_admission::is_final_submission(&args.submission)? {
        return final_admission::inspect(args);
    }
    let validated = validate_submission(load_submission(&args.submission)?)?;
    let manifest = match args.control.as_deref() {
        Some(path) => render_controlled_manifest(
            &validated,
            "monday-research",
            &admission::read_control(path)?,
        )?,
        None => render_manifest(&validated, "monday-research")?,
    };
    print_json(&admission::inspect_binding(
        &validated,
        &manifest,
        &args.materialization,
        &args.controller_image,
        args.attempt_ordinal,
    )?)
}

#[cfg(any(feature = "operator", test))]
pub fn status(args: crate::cli::MissionDispatchStatusArgs) -> anyhow::Result<()> {
    print_json(&status_report(&args)?)
}

#[cfg(any(feature = "operator", test))]
fn status_report(args: &crate::cli::MissionDispatchStatusArgs) -> anyhow::Result<Value> {
    validate_cluster_target(&args.context, &args.namespace)?;
    if sequence_admission::is_study_submission(&args.submission)? {
        return sequence_admission::status_report(args);
    }
    if final_admission::is_final_submission(&args.submission)? {
        bail!("Campaign workflow status is limited to pre-holdout dispatch");
    }
    let validated = validate_submission_for_readback(load_submission(&args.submission)?)?;
    let manifest = render_controlled_manifest(
        &validated,
        &args.namespace,
        &admission::read_control(&args.control)?,
    )?;
    // Historical authenticated admission remains readable after expiry or
    // revocation. This path never prepares, claims, submits or settles an attempt.
    let admission = admission::Admission::open_for_readback(
        &args.control,
        &validated,
        &manifest,
        &args.context,
        &args.namespace,
    )?;
    let record = admission.record()?;
    Ok(json!({
        "schema_version":"monday.campaign_dispatch_status.v1",
        "operation_id":record.reservation.operation_id()?,
        "request_sha256":validated.request_sha256,
        "campaign_id":validated.submission.request.campaign_id,
        "job_name":record.claim.target.job_name,
        "job_uid":record.claim.job_uid,
        "authority_deadline_epoch":record.root.grant().expires_at.timestamp(),
        "reserved_trials":record.reservation.declared_trials,
        "settlement":record.settlement,
        "accounting_changed":false,
    }))
}

#[cfg(any(feature = "operator", test))]
pub fn settle(args: MissionDispatchSubmitArgs) -> anyhow::Result<()> {
    if sequence_admission::is_study_submission(&args.submission)? {
        return sequence_admission::settle(args);
    }
    if final_admission::is_final_submission(&args.submission)? {
        if args.readback_cache.is_some() || args.model_report.is_some() {
            anyhow::bail!(
                "pre-holdout readback cache options do not apply to final evaluation settlement"
            );
        }
        return final_admission::settle(args);
    }
    terminal::settle(args)
}

#[cfg(any(feature = "operator", test))]
pub fn submit(args: MissionDispatchSubmitArgs) -> anyhow::Result<()> {
    if args.readback_cache.is_some() || args.model_report.is_some() {
        anyhow::bail!("readback cache and model report options are settlement-only");
    }
    if sequence_admission::is_study_submission(&args.submission)? {
        return sequence_admission::submit(args);
    }
    if final_admission::is_final_submission(&args.submission)? {
        return final_admission::submit(args);
    }
    validate_cluster_target(&args.context, &args.namespace)?;
    let submission = load_submission(&args.submission)?;
    let validated = validate_submission(submission)?;
    let job_name = validated.job_name.clone();
    let secret_name = validated.secret_name.clone();
    let campaign_id = validated.submission.request.campaign_id.clone();
    let request_sha256 = validated.request_sha256.clone();
    let request_json = validated.request_json.clone();
    let control = args
        .control
        .clone()
        .or_else(|| std::env::var_os("MONDAY_CAMPAIGN_CONTROL").map(Into::into))
        .context("Campaign dispatch requires --control or MONDAY_CAMPAIGN_CONTROL")?;
    let manifest = render_controlled_manifest(
        &validated,
        &args.namespace,
        &admission::read_control(&control)?,
    )?;
    let mut admission = admission::Admission::open(
        &control,
        &validated,
        &manifest,
        &args.context,
        &args.namespace,
    )?;
    submit_rendered_job(
        &args,
        RenderedDispatch {
            job_name: job_name.clone(),
            secret_name,
            request_sha256: request_sha256.clone(),
            request_json,
            manifest,
        },
        &mut admission,
    )?;

    let report = json!({
        "status": "submitted",
        "context": args.context,
        "namespace": args.namespace,
        "campaign_id": campaign_id,
        "request_sha256": request_sha256,
        "job_name": job_name,
        "operation_id": admission.reservation.operation_id()?,
        "reserved_trials": admission.reservation.declared_trials,
        "execution_scope": "pre_holdout",
    });
    crate::mission_runner::research_event(
        "alpha-harness",
        "campaign_dispatch_submitted",
        report.clone(),
    );
    print_json(&report)
}

/// Read back the parent terminal through the authenticated dispatch ledger.
/// Caller-provided hashes are only cross-checks; the family and Study receipts
/// are the source of truth for a next-family proposal.
#[cfg(any(feature = "operator", test))]
pub(crate) fn read_authenticated_settled_campaign_source(
    control_path: &Path,
    submission_path: &Path,
    result_path: &Path,
    settlement_path: &Path,
    namespace: &str,
) -> anyhow::Result<AuthenticatedSettledCampaignSource> {
    let control = admission::read_control(control_path)?;
    let submission = load_submission(submission_path)?;
    let validated = validate_submission_for_readback(submission)?;
    let manifest = render_controlled_manifest(&validated, namespace, &control)?;
    let inspection = admission::reconstruct_binding(
        &validated,
        &manifest,
        &control.materialization_path,
        &control.controller_image,
        control.attempt_ordinal,
    )?;
    let signed: SignedCampaignRootGrantV1 = admission::read_json(&control.signed_root_grant_path)?;
    // The parent is historical evidence.  Authenticate its signature at a
    // point inside the grant's own validity window, while the ledger record
    // below supplies the actual settled identity.  Current-time admission is
    // reserved for the target dispatch path.
    verify_campaign_root_grant(
        &signed,
        &admission::read_trusted_keys(&control.trusted_keys_path)?,
        signed.grant.expires_at - chrono::TimeDelta::seconds(1),
    )?;
    let store = AlphaStore::open_read_only(&control.ledger_path)?;
    let reservation = inspection
        .historical_reservation_for(&signed.content_sha256, &signed.grant.family.family_id);
    let operation_id = reservation.operation_id()?;
    let record = store.campaign_dispatch_record(&reservation.family_id, &operation_id)?;
    if record.root.signed_grant() != &signed || record.reservation != reservation {
        bail!("parent dispatch ledger differs from the finalized submission");
    }
    let settlement = record
        .settlement
        .clone()
        .context("parent dispatch has no durable settlement")?;
    let terminal_job_uid = record
        .claim
        .job_uid
        .clone()
        .context("parent dispatch has no durable Job UID")?;
    let terminal_pod_uid = record
        .terminal_pod_uid
        .clone()
        .context("parent dispatch has no independently read-back terminal Pod UID")?;
    let result_bytes = admission::read_bounded(result_path, MAX_SUBMISSION_BYTES)?;
    let result_sha256 = hex::encode(Sha256::digest(&result_bytes));
    if result_sha256 != settlement.evidence_sha256 {
        bail!("parent terminal result differs from the settled ledger evidence");
    }
    let readback: SettlementReadback = admission::read_json(settlement_path)?;
    if readback.status != "settled"
        || readback.operation_id != operation_id
        || readback.request_sha256 != reservation.request_sha256
        || readback.campaign_result_sha256 != result_sha256
        || readback.job_uid.as_deref() != Some(terminal_job_uid.as_str())
        || readback.pod_uid.as_deref() != Some(terminal_pod_uid.as_str())
    {
        bail!("parent settlement readback differs from the authenticated ledger");
    }
    let family_receipt_sha256 = store
        .campaign_family_receipts(&reservation.family_id)?
        .into_iter()
        .find_map(|receipt| match &receipt.receipt.event {
            CampaignLedgerEventV1::DispatchSettled { evidence }
                if evidence.settlement == settlement =>
            {
                Some(receipt.content_sha256)
            }
            CampaignLedgerEventV1::AttemptSettled {
                settlement: observed,
            } if observed == &settlement => Some(receipt.content_sha256),
            _ => None,
        })
        .context("parent settlement is missing from the authenticated family ledger")?;
    Ok(AuthenticatedSettledCampaignSource {
        store,
        request: validated.submission.request,
        reservation,
        settlement,
        result_sha256,
        result_bytes,
        family_receipt_sha256,
        terminal_job_uid,
        terminal_pod_uid,
    })
}

#[cfg(any(feature = "operator", test))]
pub(crate) fn read_authenticated_campaign_parent(
    control_path: &Path,
    submission_path: &Path,
    result_path: &Path,
    settlement_path: &Path,
    study_id: &str,
    namespace: &str,
) -> anyhow::Result<AuthenticatedCampaignParent> {
    let source = read_authenticated_settled_campaign_source(
        control_path,
        submission_path,
        result_path,
        settlement_path,
        namespace,
    )?;
    if !source.is_negative() {
        bail!("next-family proposal requires a settled no-candidate parent outcome");
    }
    let AuthenticatedSettledCampaignSource {
        store,
        request,
        reservation,
        settlement,
        result_sha256,
        result_bytes,
        family_receipt_sha256,
        terminal_job_uid,
        terminal_pod_uid,
    } = source;
    let study_snapshot: CampaignStudySnapshotV1 = store.campaign_study_snapshot(study_id)?;
    let study_grant = store
        .campaign_study_grant(study_id)?
        .context("parent family has no authenticated Study grant")?;
    let member = study_grant
        .grant
        .members
        .iter()
        .find(|member| {
            member.family_id == reservation.family_id
                && member.root_grant_sha256 == reservation.root_grant_sha256
        })
        .context("parent family is not a finite member of the authenticated Study")?;
    let study_receipt_sha256 = study_snapshot
        .receipts
        .iter()
        .find_map(|receipt| match &receipt.receipt.event {
            CampaignStudyLedgerEventV1::AttemptSettled {
                family_id,
                settlement: observed,
                family_receipt_sha256: linked_family_receipt_sha256,
            } if family_id == &reservation.family_id
                && observed == &settlement
                && linked_family_receipt_sha256 == &family_receipt_sha256 =>
            {
                Some(receipt.content_sha256.clone())
            }
            _ => None,
        })
        .context("parent settlement is missing from the authenticated Study ledger")?;
    if member.execution != reservation.execution {
        bail!("parent root execution input differs from its finite Study member");
    }
    let parent = CampaignNextFamilyParentV1 {
        campaign_id: reservation.campaign_id,
        family_id: reservation.family_id,
        root_grant_sha256: reservation.root_grant_sha256,
        request_sha256: reservation.request_sha256,
        campaign_inputs_sha256: request.campaign_inputs_sha256.clone(),
        campaign_result_sha256: result_sha256,
        family_settlement_receipt_sha256: family_receipt_sha256,
        study_settlement_receipt_sha256: study_receipt_sha256.clone(),
        study_snapshot_sha256: admission::study_prefix_identity(
            &study_snapshot,
            &study_receipt_sha256,
        )?,
        terminal_job_uid,
        terminal_pod_uid,
    };
    Ok(AuthenticatedCampaignParent {
        parent,
        study_grant,
        request,
        result_bytes,
    })
}

pub(super) trait DispatchAdmission {
    fn prepare(&mut self) -> anyhow::Result<()>;
    fn publish_receipts(&mut self) -> anyhow::Result<()>;
    fn claim(
        &mut self,
    ) -> anyhow::Result<(alpha_store::campaign_ledger::CampaignDispatchClaimV1, bool)>;
    fn bind_job(&mut self, uid: &str) -> anyhow::Result<()>;
    fn guarded<T>(
        &mut self,
        uid: Option<&str>,
        action: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T>;
}

impl DispatchAdmission for admission::Admission {
    fn prepare(&mut self) -> anyhow::Result<()> {
        admission::Admission::prepare(self)
    }
    fn publish_receipts(&mut self) -> anyhow::Result<()> {
        admission::Admission::publish_receipts(self)
    }
    fn claim(
        &mut self,
    ) -> anyhow::Result<(alpha_store::campaign_ledger::CampaignDispatchClaimV1, bool)> {
        admission::Admission::claim(self)
    }
    fn bind_job(&mut self, uid: &str) -> anyhow::Result<()> {
        admission::Admission::bind_job(self, uid)
    }
    fn guarded<T>(
        &mut self,
        uid: Option<&str>,
        action: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        admission::Admission::guarded(self, uid, action)
    }
}

pub(super) struct RenderedDispatch {
    pub job_name: String,
    pub secret_name: String,
    pub request_sha256: String,
    pub request_json: String,
    pub manifest: Value,
}

#[cfg(any(feature = "operator", test))]
fn submit_rendered_job<A: DispatchAdmission>(
    args: &MissionDispatchSubmitArgs,
    rendered: RenderedDispatch,
    admission: &mut A,
) -> anyhow::Result<()> {
    let RenderedDispatch {
        job_name,
        secret_name,
        request_sha256,
        request_json,
        manifest,
    } = rendered;
    admission.prepare()?;
    admission.publish_receipts()?;
    let (claim, first_create) = admission.claim()?;
    admission.publish_receipts()?;
    let kubectl = kubectl_binary();
    let mut job_state = SubmissionObjectState::Unknown;
    let mut secret_state = SubmissionObjectState::Unknown;

    let result = (|| -> anyhow::Result<()> {
        let expected_job = &manifest["items"][1];
        let job = admission.guarded(claim.job_uid.as_deref(), || {
            resolve_dispatch_job(
                &claim,
                first_create,
                expected_job,
                &request_sha256,
                || {
                    create_or_adopt_job(
                        &kubectl,
                        &args.context,
                        &args.namespace,
                        expected_job,
                        &job_name,
                        &request_sha256,
                        &mut job_state,
                    )
                },
                || {
                    kubectl_json(
                        &kubectl,
                        &args.context,
                        &args.namespace,
                        [
                            "--request-timeout=30s",
                            "get",
                            "job",
                            &job_name,
                            "-o",
                            "json",
                        ],
                        "read back claimed Campaign Job",
                    )
                },
            )
        })?;
        let job_uid = job["metadata"]["uid"]
            .as_str()
            .context("CEX Campaign Job readback is missing its UID")?;
        admission.bind_job(job_uid)?;
        admission.publish_receipts()?;
        let secret = secret_with_owner(&manifest["items"][0], &job_name, job_uid)?;
        let secret = admission.guarded(Some(job_uid), || {
            create_or_adopt_secret(
                &kubectl,
                &args.context,
                &args.namespace,
                &secret,
                &secret_name,
                &request_json,
                &job_name,
                job_uid,
                &mut secret_state,
            )
        })?;
        validate_secret_readback(
            &secret,
            &secret_name,
            &request_sha256,
            request_json.as_bytes(),
            &job_name,
            job_uid,
        )?;
        validate_complete_secret_payload(&secret, &manifest["items"][0])?;
        let release_patch_json = serde_json::to_string(&release_job_patch(&job)?)?;
        let release_output = admission.guarded(Some(job_uid), || {
            kubectl_with_input(
                &kubectl,
                &args.context,
                &args.namespace,
                [
                    "--request-timeout=30s",
                    "patch",
                    "job",
                    &job_name,
                    "--type=json",
                    "--patch",
                    &release_patch_json,
                    "-o",
                    "json",
                ],
                &[],
            )
        })?;
        let released_job = serde_json::from_slice(&ensure_kubectl_success(
            release_output,
            "release CEX Campaign Job after identity verification",
        )?)
        .context("parse kubectl output for release CEX Campaign Job after identity verification")?;
        validate_job_readback(
            &released_job,
            expected_job,
            &job_name,
            &request_sha256,
            false,
        )?;
        if released_job["metadata"]["uid"] != job_uid {
            bail!("released CEX Campaign Job readback does not match the created Job UID");
        }
        Ok(())
    })();
    if let Err(error) = result {
        return Err(error.context("Campaign dispatch claim and budget retained for reconciliation; no automatic recreation or refund"));
    }

    Ok(())
}

#[cfg(any(feature = "operator", test))]
fn resolve_dispatch_job(
    claim: &alpha_store::campaign_ledger::CampaignDispatchClaimV1,
    first_create: bool,
    expected_job: &Value,
    request_sha256: &str,
    create: impl FnOnce() -> anyhow::Result<Value>,
    get: impl FnOnce() -> anyhow::Result<Value>,
) -> anyhow::Result<Value> {
    let job = if first_create {
        create()?
    } else {
        get().context(
            "claimed Campaign Job is unavailable; retain the reservation, never recreate",
        )?
    };
    let mut observed_state = SubmissionObjectState::Unknown;
    adopt_existing_job(
        &job,
        expected_job,
        &claim.target.job_name,
        request_sha256,
        &mut observed_state,
    )?;
    if let Some(uid) = &claim.job_uid {
        if job["metadata"]["uid"] != *uid {
            bail!("claimed Campaign Job UID changed");
        }
    } else if job["spec"]["suspend"] != true {
        bail!("unbound Campaign Job is already running");
    }
    Ok(job)
}

#[cfg(any(feature = "operator", test))]
fn create_or_adopt_job(
    kubectl: &std::path::Path,
    context: &str,
    namespace: &str,
    expected_job: &Value,
    job_name: &str,
    request_sha256: &str,
    job_state: &mut SubmissionObjectState,
) -> anyhow::Result<Value> {
    let job_body = serde_json::to_vec(expected_job)?;
    match kubectl_with_input(
        kubectl,
        context,
        namespace,
        ["--request-timeout=30s", "create", "-f", "-"],
        &job_body,
    )
    .and_then(|output| {
        ensure_kubectl_success(output, "create immutable CEX Campaign Job").map(|_| ())
    }) {
        Ok(()) => {
            *job_state = SubmissionObjectState::Created;
            read_back_job(
                kubectl,
                context,
                namespace,
                expected_job,
                job_name,
                request_sha256,
            )
        }
        Err(error) if is_job_create_conflict(&error) => {
            let job = kubectl_json(
                kubectl,
                context,
                namespace,
                [
                    "--request-timeout=30s",
                    "get",
                    "job",
                    job_name,
                    "-o",
                    "json",
                ],
                "read back immutable CEX Campaign Job",
            )
            .context("read back conflicting immutable CEX Campaign Job")?;
            adopt_existing_job(&job, expected_job, job_name, request_sha256, job_state).context(
                "refuse to adopt non-matching suspended CEX Campaign Job after create conflict",
            )?;
            Ok(job)
        }
        Err(error) => Err(error),
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg(any(feature = "operator", test))]
fn create_or_adopt_secret(
    kubectl: &std::path::Path,
    context: &str,
    namespace: &str,
    expected_secret: &Value,
    secret_name: &str,
    request_json: &str,
    job_name: &str,
    job_uid: &str,
    secret_state: &mut SubmissionObjectState,
) -> anyhow::Result<Value> {
    let secret_body = serde_json::to_vec(expected_secret)?;
    match kubectl_with_input(
        kubectl,
        context,
        namespace,
        ["--request-timeout=30s", "create", "-f", "-"],
        &secret_body,
    )
    .and_then(|output| {
        ensure_kubectl_success(output, "create immutable CEX Campaign input Secret").map(|_| ())
    }) {
        Ok(()) => {
            *secret_state = SubmissionObjectState::Created;
            read_back_secret(
                kubectl,
                context,
                namespace,
                secret_name,
                request_json,
                job_name,
                job_uid,
            )
        }
        Err(error) if is_job_create_conflict(&error) => {
            let secret = read_back_secret(
                kubectl,
                context,
                namespace,
                secret_name,
                request_json,
                job_name,
                job_uid,
            )
            .context(
                "refuse to adopt non-matching CEX Campaign input Secret after create conflict",
            )?;
            *secret_state = SubmissionObjectState::Adopted;
            Ok(secret)
        }
        Err(error) => Err(error),
    }
}

#[cfg(any(feature = "operator", test))]
fn adopt_existing_job(
    job: &Value,
    expected_job: &Value,
    job_name: &str,
    request_sha256: &str,
    job_state: &mut SubmissionObjectState,
) -> anyhow::Result<()> {
    if validate_job_readback(job, expected_job, job_name, request_sha256, true).is_err() {
        validate_job_readback(job, expected_job, job_name, request_sha256, false)?;
    }
    *job_state = SubmissionObjectState::Adopted;
    Ok(())
}

#[cfg(any(feature = "operator", test))]
fn read_back_secret(
    kubectl: &std::path::Path,
    context: &str,
    namespace: &str,
    secret_name: &str,
    request_json: &str,
    job_name: &str,
    job_uid: &str,
) -> anyhow::Result<Value> {
    let secret = kubectl_json(
        kubectl,
        context,
        namespace,
        [
            "--request-timeout=30s",
            "get",
            "secret",
            secret_name,
            "-o",
            "json",
        ],
        "read back immutable CEX Campaign input Secret",
    )?;
    let request_sha256 = hex::encode(Sha256::digest(request_json.as_bytes()));
    validate_secret_readback(
        &secret,
        secret_name,
        &request_sha256,
        request_json.as_bytes(),
        job_name,
        job_uid,
    )?;
    Ok(secret)
}

#[cfg(any(feature = "operator", test))]
fn read_back_job(
    kubectl: &std::path::Path,
    context: &str,
    namespace: &str,
    expected_job: &Value,
    job_name: &str,
    request_sha256: &str,
) -> anyhow::Result<Value> {
    let job = kubectl_json(
        kubectl,
        context,
        namespace,
        [
            "--request-timeout=30s",
            "get",
            "job",
            job_name,
            "-o",
            "json",
        ],
        "read back immutable CEX Campaign Job",
    )?;
    validate_job_readback(&job, expected_job, job_name, request_sha256, true)?;
    Ok(job)
}

fn is_job_create_conflict(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("AlreadyExists")
}

fn job_owner_reference(job_name: &str, job_uid: &str) -> anyhow::Result<Value> {
    if job_uid.trim().is_empty() || job_uid.chars().any(char::is_control) {
        bail!("CEX Campaign Job UID is invalid");
    }
    Ok(json!([{
        "apiVersion": "batch/v1",
        "kind": "Job",
        "name": job_name,
        "uid": job_uid,
        "controller": false,
        "blockOwnerDeletion": false,
    }]))
}

fn secret_with_owner(secret: &Value, job_name: &str, job_uid: &str) -> anyhow::Result<Value> {
    let mut owned = secret.clone();
    owned["metadata"]["ownerReferences"] = job_owner_reference(job_name, job_uid)?;
    Ok(owned)
}

fn release_job_patch(job: &Value) -> anyhow::Result<Value> {
    let uid = job["metadata"]["uid"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .context("CEX Campaign Job release requires its verified UID")?;
    let version = job["metadata"]["resourceVersion"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .context("CEX Campaign Job release requires its verified resourceVersion")?;
    // Preconditions and release are one API mutation. A post-release UID check
    // alone is too late if the name has been reused since identity readback.
    // Treat resourceVersion as opaque and preserve its original bytes.
    Ok(json!([
        { "op": "test", "path": "/metadata/uid", "value": uid },
        { "op": "test", "path": "/metadata/resourceVersion", "value": version },
        { "op": "replace", "path": "/spec/suspend", "value": false }
    ]))
}

fn validate_job_readback(
    job: &Value,
    expected_job: &Value,
    job_name: &str,
    request_sha256: &str,
    suspended: bool,
) -> anyhow::Result<()> {
    if job["metadata"]["name"] != job_name
        || job["metadata"]["annotations"]["research.monday/request-sha256"] != request_sha256
        || job["spec"]["suspend"] != suspended
        || job_execution_projection(job) != job_execution_projection(expected_job)
    {
        bail!("CEX Campaign Job readback does not match the submitted identity");
    }
    Ok(())
}

fn job_execution_projection(job: &Value) -> Value {
    let pod = &job["spec"]["template"]["spec"];
    let containers = pod["containers"].as_array();
    let container = containers
        .and_then(|values| values.first())
        .unwrap_or(&Value::Null);
    let volumes = pod["volumes"].as_array();
    let volume_projection = volumes
        .into_iter()
        .flatten()
        .map(|volume| {
            json!({
                "name": volume["name"].clone(),
                "emptyDir": volume["emptyDir"].clone(),
                "secretName": volume["secret"]["secretName"].clone(),
                "secretItems": volume["secret"]["items"].clone(),
                "persistentVolumeClaim": volume["persistentVolumeClaim"].clone(),
                "otherSources": volume.as_object().into_iter().flatten().filter(|(key, _)|
                    !matches!(key.as_str(), "name" | "emptyDir" | "secret" | "persistentVolumeClaim"))
                    .map(|(key,value)| (key.clone(), value.clone())).collect::<serde_json::Map<String, Value>>(),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "spec": {
            "parallelism": job["spec"]["parallelism"].clone(),
            "completions": job["spec"]["completions"].clone(),
            "backoffLimit": job["spec"]["backoffLimit"].clone(),
            "activeDeadlineSeconds": job["spec"]["activeDeadlineSeconds"].clone(),
            "ttlSecondsAfterFinished": job["spec"]["ttlSecondsAfterFinished"].clone(),
            "template": {
                "spec": {
                    "restartPolicy": pod["restartPolicy"].clone(),
                    "automountServiceAccountToken": pod["automountServiceAccountToken"].clone(),
                    "serviceAccountName": pod["serviceAccountName"].as_str().unwrap_or("default"),
                    "hostNetwork": pod["hostNetwork"].as_bool().unwrap_or(false),
                    "hostPID": pod["hostPID"].as_bool().unwrap_or(false),
                    "hostIPC": pod["hostIPC"].as_bool().unwrap_or(false),
                    "shareProcessNamespace": pod["shareProcessNamespace"].as_bool().unwrap_or(false),
                    "nodeName": pod["nodeName"].as_str().unwrap_or(""),
                    "imagePullSecrets": pod["imagePullSecrets"].clone(),
                    "nodeSelector": pod["nodeSelector"].clone(),
                    "affinity": if container["env"].as_array().is_some_and(|items|items.iter().any(|item|item["name"]=="MONDAY_CAMPAIGN_POD_UID")) {pod["affinity"].clone()} else {Value::Null},
                    "securityContext": pod["securityContext"].clone(),
                    "initContainers": pod["initContainers"].clone(),
                    "containerCount": containers.map_or(0, Vec::len),
                    "container": {
                        "name": container["name"].clone(),
                        "image": container["image"].clone(),
                        "imagePullPolicy": container["imagePullPolicy"].clone(),
                        "command": container["command"].clone(),
                        "args": container["args"].clone(),
                        "resources": container["resources"].clone(),
                        "securityContext": container["securityContext"].clone(),
                        "volumeMounts": container["volumeMounts"].clone(),
                        "env": container["env"].clone(),
                        "envFrom": container["envFrom"].clone(),
                    },
                    "volumeCount": volumes.map_or(0, Vec::len),
                    "volumes": volume_projection,
                }
            }
        }
    })
}

fn validate_secret_readback(
    secret: &Value,
    secret_name: &str,
    request_sha256: &str,
    expected_request: &[u8],
    job_name: &str,
    job_uid: &str,
) -> anyhow::Result<()> {
    let owner = &secret["metadata"]["ownerReferences"][0];
    let encoded_request = secret["data"]["campaign.json"]
        .as_str()
        .context("CEX Campaign input Secret readback is missing campaign.json data")?;
    let decoded_request = decode_base64(encoded_request)?;
    if secret["metadata"]["name"] != secret_name
        || secret["immutable"] != true
        || secret["metadata"]["annotations"]["research.monday/request-sha256"] != request_sha256
        || decoded_request != expected_request
        || hex::encode(Sha256::digest(&decoded_request)) != request_sha256
        || owner["apiVersion"] != "batch/v1"
        || owner["kind"] != "Job"
        || owner["name"] != job_name
        || owner["uid"] != job_uid
    {
        bail!("CEX Campaign input Secret readback does not match the submitted identity");
    }
    Ok(())
}

fn validate_complete_secret_payload(observed: &Value, expected: &Value) -> anyhow::Result<()> {
    let expected = expected["stringData"]
        .as_object()
        .context("expected input Secret lacks stringData")?;
    let observed = observed["data"]
        .as_object()
        .context("input Secret lacks data")?;
    if expected.len() != observed.len() {
        bail!("input Secret has unexpected payload keys");
    }
    for (name, value) in expected {
        let bytes = value
            .as_str()
            .context("expected Secret input is not a string")?
            .as_bytes();
        let readback = observed
            .get(name)
            .and_then(Value::as_str)
            .context("input Secret key missing")?;
        if decode_base64(readback)? != bytes {
            bail!("input Secret payload differs for {name}");
        }
    }
    Ok(())
}

fn decode_base64(value: &str) -> anyhow::Result<Vec<u8>> {
    if value.is_empty() || !value.len().is_multiple_of(4) {
        bail!("CEX Campaign input Secret campaign.json is not valid base64");
    }
    let mut decoded = Vec::with_capacity(value.len() / 4 * 3);
    for chunk in value.as_bytes().as_chunks::<4>().0 {
        let mut quartet = [0u8; 4];
        let mut padding = 0usize;
        for (index, byte) in chunk.iter().copied().enumerate() {
            quartet[index] = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' => {
                    padding += 1;
                    0
                }
                _ => bail!("CEX Campaign input Secret campaign.json is not valid base64"),
            };
            if padding > 0 && byte != b'=' {
                bail!("CEX Campaign input Secret campaign.json is not valid base64");
            }
        }
        if padding > 2 || (padding > 0 && !chunk[(4 - padding)..].iter().all(|byte| *byte == b'='))
        {
            bail!("CEX Campaign input Secret campaign.json is not valid base64");
        }
        decoded.push((quartet[0] << 2) | (quartet[1] >> 4));
        if padding < 2 {
            decoded.push((quartet[1] << 4) | (quartet[2] >> 2));
        }
        if padding == 0 {
            decoded.push((quartet[2] << 6) | quartet[3]);
        }
    }
    Ok(decoded)
}

fn load_submission(path: &std::path::Path) -> anyhow::Result<MissionDispatchSubmission> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("open mission dispatch submission {}", path.display()))?;
    if file.metadata()?.len() > MAX_SUBMISSION_BYTES {
        bail!("mission dispatch submission exceeds {MAX_SUBMISSION_BYTES} bytes");
    }
    serde_json::from_reader(&mut file)
        .with_context(|| format!("parse mission dispatch submission {}", path.display()))
}

fn validate_submission(
    submission: MissionDispatchSubmission,
) -> anyhow::Result<ValidatedSubmission> {
    validate_submission_with_request_check(submission, |request| {
        // The canonical intake retains its production transport restrictions
        // when a unit fixture uses the worker's local-source test adapter.
        #[cfg(test)]
        crate::mission_campaign::validate_request(request)?;
        crate::mission_campaign::validate_request_for_execute(request)
    })
}

fn validate_submission_for_readback(
    submission: MissionDispatchSubmission,
) -> anyhow::Result<ValidatedSubmission> {
    // Historical records still require their exact immutable request and the
    // original source checks. This cannot admit or resume a new attempt.
    validate_submission_structure(
        submission,
        crate::mission_campaign::validate_request_for_source,
    )
}

fn validate_submission_with_request_check(
    submission: MissionDispatchSubmission,
    check: impl FnOnce(&CampaignRequest) -> anyhow::Result<()>,
) -> anyhow::Result<ValidatedSubmission> {
    let validated = validate_submission_structure(submission, check)?;
    crate::mission_campaign::validate_execution_readiness(&validated.submission.request)?;
    Ok(validated)
}

fn validate_submission_structure(
    submission: MissionDispatchSubmission,
    check: impl FnOnce(&CampaignRequest) -> anyhow::Result<()>,
) -> anyhow::Result<ValidatedSubmission> {
    validate_dns_label("attempt id", &submission.attempt_id)?;
    check(&submission.request)?;
    let image_digest = image_digest(&submission.image)?;
    if submission.request.image_identity != image_digest {
        bail!("campaign request image identity must match the pinned Job image digest");
    }
    let request_bytes = serialize_request(&submission.request)?;
    if request_bytes.len() as u64 > MAX_SUBMISSION_BYTES {
        bail!("campaign request exceeds {MAX_SUBMISSION_BYTES} bytes");
    }
    let request_sha256 = hex::encode(Sha256::digest(&request_bytes));
    let request_json = String::from_utf8(request_bytes)
        .context("campaign request must serialize as UTF-8 JSON")?;
    let submission_identity_sha256 = sha256_text(&format!(
        "{}:{}",
        submission.attempt_id, submission.request.campaign_id
    ));
    let submission_identity_label = submission_identity_sha256[..32].to_string();
    let job_name = format!("alpha-campaign-{submission_identity_label}");
    let secret_name = format!("{job_name}-inputs");
    Ok(ValidatedSubmission {
        submission,
        image_digest,
        request_sha256,
        request_json,
        submission_identity_sha256,
        job_name,
        secret_name,
    })
}

#[cfg(any(feature = "operator", test))]
pub(crate) fn write_submission(
    path: &Path,
    attempt_id: &str,
    image: &str,
    request: CampaignRequest,
) -> anyhow::Result<SubmissionRenderReport> {
    let validated = validate_submission(MissionDispatchSubmission {
        attempt_id: attempt_id.to_string(),
        image: image.to_string(),
        request,
    })?;
    hft_research_artifacts::write_json_atomic(path, &validated.submission)?;
    Ok(SubmissionRenderReport {
        request_sha256: validated.request_sha256,
        submission_identity_sha256: validated.submission_identity_sha256,
        job_name: validated.job_name,
        secret_name: validated.secret_name,
    })
}

struct DispatchManifestInput<'a> {
    attempt_id: &'a str,
    campaign_id: &'a str,
    job_name: &'a str,
    secret_name: &'a str,
    image: &'a str,
    image_digest: &'a str,
    request_sha256: &'a str,
    request_json: &'a str,
    submission_identity_sha256: &'a str,
    args: Vec<String>,
    active_deadline_seconds: u64,
    trusted_keys_json: Option<&'a str>,
}

fn render_manifest(validated: &ValidatedSubmission, namespace: &str) -> anyhow::Result<Value> {
    render_manifest_with_deadline(validated, namespace, ACTIVE_DEADLINE_SECONDS)
}

fn render_controlled_manifest(
    validated: &ValidatedSubmission,
    namespace: &str,
    control: &admission::DispatchControl,
) -> anyhow::Result<Value> {
    render_manifest_with_deadline(validated, namespace, admission::root_job_deadline(control)?)
}

fn render_manifest_with_deadline(
    validated: &ValidatedSubmission,
    namespace: &str,
    active_deadline_seconds: u64,
) -> anyhow::Result<Value> {
    render_campaign_manifest(
        DispatchManifestInput {
            attempt_id: &validated.submission.attempt_id,
            campaign_id: &validated.submission.request.campaign_id,
            job_name: &validated.job_name,
            secret_name: &validated.secret_name,
            image: &validated.submission.image,
            image_digest: &validated.image_digest,
            request_sha256: &validated.request_sha256,
            request_json: &validated.request_json,
            submission_identity_sha256: &validated.submission_identity_sha256,
            trusted_keys_json: None,
            active_deadline_seconds,
            args: vec![
                "mission".into(),
                "campaign-execute".into(),
                "--pre-holdout".into(),
                "--work-dir".into(),
                "/work".into(),
                "--campaign-id".into(),
                validated.submission.request.campaign_id.clone(),
                "--image-identity".into(),
                validated.image_digest.clone(),
                "--request".into(),
                "/inputs/campaign.json".into(),
                "--request-sha256".into(),
                validated.request_sha256.clone(),
            ],
        },
        namespace,
    )
}

fn render_campaign_manifest(
    input: DispatchManifestInput<'_>,
    namespace: &str,
) -> anyhow::Result<Value> {
    validate_dns_label("namespace", namespace)?;
    let attempt_id = input.attempt_id;
    let campaign_id = input.campaign_id;
    let labels = json!({
        "app.kubernetes.io/name": "monday-alpha-campaign",
        "app.kubernetes.io/part-of": "monday",
        "research.monday/campaign-id": &campaign_id,
    });
    let annotations = json!({
        "research.monday/attempt-id": &attempt_id,
        "research.monday/campaign-id": &campaign_id,
        "research.monday/request-sha256": &input.request_sha256,
        "research.monday/submission-identity-sha256": &input.submission_identity_sha256,
        "research.monday/image-digest": &input.image_digest,
        "research.monday/lane": "cex_research_campaign",
    });
    let mut manifest = json!({
        "apiVersion": "v1",
        "kind": "List",
        "items": [
            {
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {
                    "name": input.secret_name,
                    "namespace": namespace,
                    "labels": labels,
                    "annotations": {
                        "research.monday/attempt-id": &attempt_id,
                        "research.monday/campaign-id": &campaign_id,
                        "research.monday/request-sha256": &input.request_sha256,
                    }
                },
                "type": "Opaque",
                "immutable": true,
                "stringData": {
                    "campaign.json": input.request_json,
                },
            },
            {
                "apiVersion": "batch/v1",
                "kind": "Job",
                "metadata": {
                    "name": input.job_name,
                    "namespace": namespace,
                    "labels": labels,
                    "annotations": annotations,
                },
                "spec": {
                    "suspend": true,
                    "parallelism": 1,
                    "completions": 1,
                    "backoffLimit": 0,
                    "activeDeadlineSeconds": input.active_deadline_seconds,
                    "ttlSecondsAfterFinished": 86400,
                    "template": {
                        "metadata": { "labels": labels, "annotations": annotations },
                        "spec": {
                            "restartPolicy": "Never",
                            "automountServiceAccountToken": false,
                            "imagePullSecrets": [{ "name": "monday-acr" }],
                            "nodeSelector": cpu_research_node_selector(),
                            "securityContext": {
                                "runAsNonRoot": true,
                                "runAsUser": 1000,
                                "runAsGroup": 1000,
                                "fsGroup": 1000,
                                "seccompProfile": { "type": "RuntimeDefault" }
                            },
                            "containers": [{
                                "name": "alpha-campaign",
                                "image": input.image,
                                "imagePullPolicy": "IfNotPresent",
                                "command": ["/usr/local/bin/monday-cex-worker"],
                                "args": input.args,
                                "resources": cpu_research_container_resources(),
                                "securityContext": {
                                    "allowPrivilegeEscalation": false,
                                    "capabilities": { "drop": ["ALL"] },
                                    "readOnlyRootFilesystem": true
                                },
                                "volumeMounts": [
                                    { "name": "work", "mountPath": "/work" },
                                    { "name": "tmp", "mountPath": "/tmp" },
                                    { "name": "inputs", "mountPath": "/inputs", "readOnly": true }
                                ]
                            }],
                            "volumes": [
                                { "name": "work", "emptyDir": { "sizeLimit": "20Gi" } },
                                { "name": "tmp", "emptyDir": {} },
                                {
                                    "name": "inputs",
                                    "secret": {
                                        "secretName": input.secret_name,
                                        "items": [{ "key": "campaign.json", "path": "campaign.json" }]
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        ]
    });
    if let Some(keys) = input.trusted_keys_json {
        manifest["items"][0]["stringData"]["final-trusted-keys.json"] = Value::String(keys.into());
        manifest["items"][1]["spec"]["template"]["spec"]["volumes"][2]["secret"]["items"]
            .as_array_mut()
            .expect("input items")
            .push(json!({"key":"final-trusted-keys.json","path":"final-trusted-keys.json"}));
    }
    Ok(manifest)
}

pub(crate) fn image_digest(image: &str) -> anyhow::Result<String> {
    hft_research_manifest::canonical_image_digest(image).map_err(anyhow::Error::msg)
}

fn sha256_text(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mission_campaign::valid_request_for_tests;

    #[test]
    fn render_is_stable_for_the_same_campaign_identity() {
        let first = validate_submission(valid_submission()).unwrap();
        let second = validate_submission(valid_submission()).unwrap();

        assert_eq!(first.job_name, second.job_name);
        assert_eq!(first.secret_name, second.secret_name);
        assert_eq!(
            first.submission_identity_sha256,
            second.submission_identity_sha256
        );
    }

    #[test]
    fn render_rejects_unpinned_images() {
        let mut submission = valid_submission();
        submission.image = "registry/research-runner:latest".to_string();

        let error = validate_submission(submission).unwrap_err();
        assert!(format!("{error:#}").contains("@sha256 digest"));
    }

    #[test]
    fn render_job_disables_service_account_token() {
        let rendered =
            render_manifest(&validate_submission(valid_submission()).unwrap(), "monday").unwrap();
        let job = &rendered["items"][1];

        assert_eq!(job["spec"]["suspend"], true);
        assert_eq!(job["spec"]["parallelism"], 1);
        assert_eq!(job["spec"]["completions"], 1);
        assert_eq!(job["spec"]["backoffLimit"], 0);
        assert_eq!(job["spec"]["activeDeadlineSeconds"], 21_608);
        assert_eq!(
            job["spec"]["template"]["spec"]["automountServiceAccountToken"],
            false
        );
        assert_eq!(
            job["spec"]["template"]["spec"]["containers"][0]["args"][1],
            "campaign-execute"
        );
        let pod = &job["spec"]["template"]["spec"];
        assert_eq!(pod["nodeSelector"], cpu_research_node_selector());
        assert!(pod["nodeSelector"]
            .get("research.monday/accelerator")
            .is_none());
        assert!(pod["containers"][0]["resources"]["limits"]
            .get("nvidia.com/gpu")
            .is_none());
        assert!(pod["containers"][0]["resources"]["requests"]
            .get("nvidia.com/gpu")
            .is_none());
    }

    #[test]
    fn final_secret_readback_binds_every_input_including_trust_keys() {
        let expected = json!({"stringData":{"campaign.json":"{}","final-trusted-keys.json":"{}"}});
        let observed = json!({"data":{"campaign.json":"e30=","final-trusted-keys.json":"e30="}});
        validate_complete_secret_payload(&observed, &expected).unwrap();
        let mut changed = observed.clone();
        changed["data"]["final-trusted-keys.json"] = json!("bm8=");
        assert!(validate_complete_secret_payload(&changed, &expected).is_err());
        changed = observed.clone();
        changed["data"]["extra"] = json!("e30=");
        assert!(validate_complete_secret_payload(&changed, &expected).is_err());
        changed = observed;
        changed["data"]
            .as_object_mut()
            .unwrap()
            .remove("final-trusted-keys.json");
        assert!(validate_complete_secret_payload(&changed, &expected).is_err());
    }

    #[test]
    fn campaign_secret_is_owned_by_the_ttl_job() {
        let owner = job_owner_reference("alpha-campaign-test", "job-uid").unwrap();

        assert_eq!(owner[0]["name"], "alpha-campaign-test");
        assert_eq!(owner[0]["uid"], "job-uid");
    }

    #[test]
    fn campaign_secret_creation_inlines_job_owner_reference() {
        let rendered =
            render_manifest(&validate_submission(valid_submission()).unwrap(), "monday").unwrap();
        let secret =
            secret_with_owner(&rendered["items"][0], "alpha-campaign-test", "job-uid").unwrap();

        assert_eq!(
            secret["metadata"]["ownerReferences"][0]["name"],
            "alpha-campaign-test"
        );
        assert_eq!(secret["metadata"]["ownerReferences"][0]["uid"], "job-uid");
    }

    #[test]
    fn campaign_secret_readback_binds_request_and_job() {
        let request_sha256 = hex::encode(Sha256::digest(br#"{}"#));
        let secret = json!({
            "metadata": {
                "name": "alpha-campaign-test-inputs",
                "annotations": { "research.monday/request-sha256": request_sha256 },
                "ownerReferences": [{
                    "apiVersion": "batch/v1",
                    "kind": "Job",
                    "name": "alpha-campaign-test",
                    "uid": "job-uid",
                }],
            },
            "immutable": true,
            "data": { "campaign.json": "e30=" },
        });

        validate_secret_readback(
            &secret,
            "alpha-campaign-test-inputs",
            &request_sha256,
            b"{}",
            "alpha-campaign-test",
            "job-uid",
        )
        .unwrap();
    }

    #[test]
    fn campaign_secret_readback_rejects_request_byte_drift() {
        let request_sha256 = "44136fa355b3678a1146ad16f7e8649e94fb4fc21f1d4a1765e83105416dc9f9";
        let secret = json!({
            "metadata": {
                "name": "alpha-campaign-test-inputs",
                "annotations": { "research.monday/request-sha256": request_sha256 },
                "ownerReferences": [{
                    "apiVersion": "batch/v1",
                    "kind": "Job",
                    "name": "alpha-campaign-test",
                    "uid": "job-uid",
                }],
            },
            "immutable": true,
            "data": { "campaign.json": "eyJmb28iOiJiYXIifQ==" },
        });

        assert!(validate_secret_readback(
            &secret,
            "alpha-campaign-test-inputs",
            request_sha256,
            b"{}",
            "alpha-campaign-test",
            "job-uid",
        )
        .is_err());
    }

    // Model only the merge/test/replace operations used at this API boundary.
    // Apply to a copy: RFC 6902 failure must not persist partial changes.
    fn apply_release_patch(job: &mut Value, patch: &Value) -> anyhow::Result<()> {
        let mut updated = job.clone();
        if let Some(operations) = patch.as_array() {
            for operation in operations {
                let path = operation["path"].as_str().context("patch path")?;
                let target = updated.pointer_mut(path).context("patch target")?;
                match operation["op"].as_str() {
                    Some("test") if *target == operation["value"] => (),
                    Some("replace") => *target = operation["value"].clone(),
                    _ => bail!("patch precondition failed"),
                }
            }
        } else {
            updated["spec"]["suspend"] = patch["spec"]["suspend"].clone();
        }
        *job = updated;
        Ok(())
    }

    #[test]
    fn release_patch_preserves_replaced_or_changed_job() {
        let observed =
            json!({"metadata":{"uid":"original", "resourceVersion":"17"}, "spec":{"suspend":true}});
        let patch = release_job_patch(&observed).unwrap();
        let mut unchanged = observed.clone();
        apply_release_patch(&mut unchanged, &patch).unwrap();
        assert_eq!(unchanged["spec"]["suspend"], false);
        for (field, value) in [("uid", "replacement"), ("resourceVersion", "18")] {
            let mut changed = observed.clone();
            changed["metadata"][field] = value.into();
            let before = changed.clone();
            assert!(
                apply_release_patch(&mut changed, &patch).is_err(),
                "released changed {field}"
            );
            assert_eq!(changed, before);
        }
    }

    #[test]
    fn release_requires_observed_identity_and_allows_verified_retransmission() {
        let observed = json!({"metadata":{"uid":"original", "resourceVersion":"opaque-version"}, "spec":{"suspend":false}});
        for field in ["uid", "resourceVersion"] {
            for invalid in [Value::Null, json!(""), json!(" "), json!(17)] {
                let mut missing = observed.clone();
                missing["metadata"][field] = invalid;
                assert!(release_job_patch(&missing).is_err());
            }
        }
        let mut already_released = observed.clone();
        apply_release_patch(
            &mut already_released,
            &release_job_patch(&observed).unwrap(),
        )
        .unwrap();
        assert_eq!(already_released, observed);
    }

    #[test]
    fn job_readback_requires_expected_suspend_state() {
        let expected_job =
            render_manifest(&validate_submission(valid_submission()).unwrap(), "monday").unwrap();
        let job = json!({
            "metadata": {
                "name": expected_job["items"][1]["metadata"]["name"].clone(),
                "annotations": { "research.monday/request-sha256": "request-sha" },
            },
            "spec": {
                "suspend": true,
                "parallelism": 1,
                "completions": 1,
                "backoffLimit": 0,
                "activeDeadlineSeconds": ACTIVE_DEADLINE_SECONDS,
                "ttlSecondsAfterFinished": 86400,
                "template": expected_job["items"][1]["spec"]["template"].clone(),
            },
        });
        let mut job = job;
        job["spec"]["template"]["spec"]["dnsPolicy"] = json!("ClusterFirst");
        job["spec"]["template"]["spec"]["containers"][0]["terminationMessagePath"] =
            json!("/dev/termination-log");
        job["spec"]["template"]["spec"]["volumes"][2]["secret"]["defaultMode"] = json!(420);

        validate_job_readback(
            &job,
            &expected_job["items"][1],
            expected_job["items"][1]["metadata"]["name"]
                .as_str()
                .unwrap(),
            "request-sha",
            true,
        )
        .unwrap();
        assert!(validate_job_readback(
            &job,
            &expected_job["items"][1],
            expected_job["items"][1]["metadata"]["name"]
                .as_str()
                .unwrap(),
            "request-sha",
            false
        )
        .is_err());
    }

    #[test]
    fn job_readback_rejects_execution_template_drift() {
        let expected_job =
            render_manifest(&validate_submission(valid_submission()).unwrap(), "monday").unwrap();
        let mut job = expected_job["items"][1].clone();
        job["metadata"]["annotations"]["research.monday/request-sha256"] = json!("request-sha");
        job["spec"]["template"]["spec"]["containers"][0]["env"] =
            json!([{ "name": "INJECTED", "value": "1" }]);

        assert!(validate_job_readback(
            &job,
            &expected_job["items"][1],
            expected_job["items"][1]["metadata"]["name"]
                .as_str()
                .unwrap(),
            "request-sha",
            true
        )
        .is_err());

        let mut privileged_job = expected_job["items"][1].clone();
        privileged_job["metadata"]["annotations"]["research.monday/request-sha256"] =
            json!("request-sha");
        privileged_job["spec"]["template"]["spec"]["hostPID"] = json!(true);
        assert!(validate_job_readback(
            &privileged_job,
            &expected_job["items"][1],
            expected_job["items"][1]["metadata"]["name"]
                .as_str()
                .unwrap(),
            "request-sha",
            true
        )
        .is_err());
        for field in ["parallelism", "completions"] {
            let mut multiplied_job = expected_job["items"][1].clone();
            multiplied_job["metadata"]["annotations"]["research.monday/request-sha256"] =
                json!("request-sha");
            multiplied_job["spec"][field] = json!(2);
            assert!(
                validate_job_readback(
                    &multiplied_job,
                    &expected_job["items"][1],
                    expected_job["items"][1]["metadata"]["name"]
                        .as_str()
                        .unwrap(),
                    "request-sha",
                    true
                )
                .is_err(),
                "accepted multiplied Job {field}"
            );
        }
    }

    #[test]
    fn create_conflict_only_adopts_already_exists_jobs() {
        assert!(is_job_create_conflict(&anyhow::anyhow!(
            "kubectl failed to create immutable CEX Campaign Job: jobs.batch \"x\" AlreadyExists"
        )));
        assert!(!is_job_create_conflict(&anyhow::anyhow!(
            "kubectl failed to create immutable CEX Campaign Job: i/o timeout"
        )));
    }

    #[test]
    fn image_digest_rejects_non_canonical_repository_forms() {
        let digest = "1".repeat(64);
        for image in [
            format!("registry/research:latest@sha256:{digest}"),
            format!("Registry/research-runner@sha256:{digest}"),
            format!("registry/research-runner@@sha256:{digest}"),
            format!("registry/research runner@sha256:{digest}"),
        ] {
            assert!(image_digest(&image).is_err(), "{image}");
        }

        assert!(image_digest(&format!("localhost:5000/research/runner@sha256:{digest}")).is_ok());
    }

    #[test]
    fn only_matching_jobs_are_adopted() {
        let expected_job =
            render_manifest(&validate_submission(valid_submission()).unwrap(), "monday").unwrap();
        let job_name = expected_job["items"][1]["metadata"]["name"]
            .as_str()
            .unwrap();
        let request_sha256 = expected_job["items"][1]["metadata"]["annotations"]
            ["research.monday/request-sha256"]
            .as_str()
            .unwrap();

        let mut adopted_state = SubmissionObjectState::Unknown;
        adopt_existing_job(
            &expected_job["items"][1],
            &expected_job["items"][1],
            job_name,
            request_sha256,
            &mut adopted_state,
        )
        .unwrap();
        assert_eq!(adopted_state, SubmissionObjectState::Adopted);

        let mut mismatched_state = SubmissionObjectState::Unknown;
        let mut mismatched_job = expected_job["items"][1].clone();
        mismatched_job["metadata"]["annotations"]["research.monday/request-sha256"] =
            json!("other-request");
        assert!(adopt_existing_job(
            &mismatched_job,
            &expected_job["items"][1],
            job_name,
            request_sha256,
            &mut mismatched_state,
        )
        .is_err());
        assert_eq!(mismatched_state, SubmissionObjectState::Unknown);

        let mut mismatched_released_state = SubmissionObjectState::Unknown;
        let mut mismatched_released_job = expected_job["items"][1].clone();
        mismatched_released_job["spec"]["suspend"] = json!(false);
        mismatched_released_job["metadata"]["annotations"]["research.monday/request-sha256"] =
            json!("other-request");
        assert!(adopt_existing_job(
            &mismatched_released_job,
            &expected_job["items"][1],
            job_name,
            request_sha256,
            &mut mismatched_released_state,
        )
        .is_err());
        assert_eq!(mismatched_released_state, SubmissionObjectState::Unknown);
    }

    #[test]
    fn released_exact_job_is_adoptable_for_retry() {
        let expected_job =
            render_manifest(&validate_submission(valid_submission()).unwrap(), "monday").unwrap();
        let job_name = expected_job["items"][1]["metadata"]["name"]
            .as_str()
            .unwrap();
        let request_sha256 = expected_job["items"][1]["metadata"]["annotations"]
            ["research.monday/request-sha256"]
            .as_str()
            .unwrap();
        let mut released_job = expected_job["items"][1].clone();
        released_job["spec"]["suspend"] = json!(false);

        let mut released_state = SubmissionObjectState::Unknown;
        adopt_existing_job(
            &released_job,
            &expected_job["items"][1],
            job_name,
            request_sha256,
            &mut released_state,
        )
        .unwrap();
        assert_eq!(released_state, SubmissionObjectState::Adopted);
    }

    #[test]
    fn matching_secret_conflict_is_adoptable() {
        let request_sha256 = hex::encode(Sha256::digest(br#"{}"#));
        let secret = json!({
            "metadata": {
                "name": "alpha-campaign-test-inputs",
                "annotations": { "research.monday/request-sha256": request_sha256 },
                "ownerReferences": [{
                    "apiVersion": "batch/v1",
                    "kind": "Job",
                    "name": "alpha-campaign-test",
                    "uid": "job-uid",
                }],
            },
            "immutable": true,
            "data": { "campaign.json": "e30=" },
        });

        validate_secret_readback(
            &secret,
            "alpha-campaign-test-inputs",
            &request_sha256,
            b"{}",
            "alpha-campaign-test",
            "job-uid",
        )
        .unwrap();
    }

    #[test]
    fn claimed_job_retry_never_recreates_a_missing_or_replaced_job() {
        use alpha_store::campaign_ledger::{CampaignDispatchClaimV1, CampaignDispatchTargetV1};
        let validated = validate_submission(valid_submission()).unwrap();
        let manifest = render_manifest(&validated, "monday-research").unwrap();
        let mut job = manifest["items"][1].clone();
        job["metadata"]["uid"] = json!("original");
        job["metadata"]["resourceVersion"] = json!("1");
        let mut claim = CampaignDispatchClaimV1 {
            target: CampaignDispatchTargetV1 {
                context: "context".into(),
                namespace: "monday-research".into(),
                job_name: validated.job_name.clone(),
                manifest_sha256: "a".repeat(64),
                require_completion_authority: false,
            },
            job_uid: Some("original".into()),
            sequence: 4,
        };
        let mut created = false;
        assert!(resolve_dispatch_job(
            &claim,
            false,
            &manifest["items"][1],
            &validated.request_sha256,
            || {
                created = true;
                Ok(job.clone())
            },
            || anyhow::bail!("NotFound")
        )
        .is_err());
        assert!(!created);
        let mut replacement = job.clone();
        replacement["metadata"]["uid"] = json!("replacement");
        assert!(resolve_dispatch_job(
            &claim,
            false,
            &manifest["items"][1],
            &validated.request_sha256,
            || {
                created = true;
                Ok(job.clone())
            },
            || Ok(replacement)
        )
        .is_err());
        assert!(!created);
        resolve_dispatch_job(
            &claim,
            false,
            &manifest["items"][1],
            &validated.request_sha256,
            || {
                created = true;
                Ok(job.clone())
            },
            || Ok(job.clone()),
        )
        .unwrap();
        assert!(!created);
        claim.job_uid = None;
        let mut running = job.clone();
        running["spec"]["suspend"] = json!(false);
        assert!(
            resolve_dispatch_job(
                &claim,
                true,
                &manifest["items"][1],
                &validated.request_sha256,
                || Ok(running),
                || anyhow::bail!("must not read fallback")
            )
            .is_err(),
            "a first claim cannot adopt an already-running unbound Job"
        );
        resolve_dispatch_job(
            &claim,
            true,
            &manifest["items"][1],
            &validated.request_sha256,
            || {
                created = true;
                Ok(job.clone())
            },
            || anyhow::bail!("must not read fallback"),
        )
        .unwrap();
        assert!(created);
    }

    #[test]
    fn terminal_provenance_requires_the_bound_successful_job_pod_and_execution() {
        let validated = validate_submission(valid_submission()).unwrap();
        let manifest = render_manifest(&validated, "monday-research").unwrap();
        let expected_job = &manifest["items"][1];
        let mut job = expected_job.clone();
        job["metadata"]["uid"] = json!("bound-job");
        job["spec"]["suspend"] = json!(false);
        job["status"] = json!({"succeeded":1,"conditions":[{"type":"Complete","status":"True"}]});
        let pod = json!({
            "metadata":{"uid":"pod-1","annotations":expected_job["spec"]["template"]["metadata"]["annotations"],
                "ownerReferences":[{"kind":"Job","name":validated.job_name,"uid":"bound-job"}]},
            "spec":expected_job["spec"]["template"]["spec"],
            "status":{"phase":"Succeeded","containerStatuses":[{"name":"alpha-campaign",
                "imageID":validated.submission.image,"restartCount":0,"state":{"terminated":{"exitCode":0}}}]},
        });
        assert_eq!(
            terminal::validate_terminal_provenance(expected_job, &job, &pod, "bound-job").unwrap(),
            ("bound-job".into(), "pod-1".into())
        );
        for pointer in ["/metadata/uid", "/status/succeeded"] {
            let mut changed = job.clone();
            *changed.pointer_mut(pointer).unwrap() = json!("different");
            assert!(terminal::validate_terminal_provenance(
                expected_job,
                &changed,
                &pod,
                "bound-job"
            )
            .is_err());
        }
        for pointer in [
            "/metadata/ownerReferences/0/uid",
            "/status/containerStatuses/0/imageID",
            "/status/containerStatuses/0/restartCount",
            "/status/containerStatuses/0/state/terminated/exitCode",
            "/spec/containers/0/args",
            "/status/phase",
        ] {
            let mut changed = pod.clone();
            *changed.pointer_mut(pointer).unwrap() = json!("different");
            assert!(
                terminal::validate_terminal_provenance(expected_job, &job, &changed, "bound-job")
                    .is_err(),
                "accepted changed {pointer}"
            );
        }
        // Market completion authority uses the bound Kubernetes timestamps,
        // including the unique successful Pod; worker result times are unused.
        let mut timed = terminal::TerminalJobReadback {
            job_uid: "bound-job".into(),
            pod_uid: "pod-1".into(),
            job,
            pod,
        };
        timed.job["status"]["startTime"] = json!("2026-09-27T01:00:00Z");
        timed.job["status"]["completionTime"] = json!("2026-09-27T01:00:03Z");
        timed.pod["status"]["containerStatuses"][0]["state"]["terminated"]["startedAt"] =
            json!("2026-09-27T01:00:01Z");
        timed.pod["status"]["containerStatuses"][0]["state"]["terminated"]["finishedAt"] =
            json!("2026-09-27T01:00:02Z");
        let observed = "2026-09-27T01:00:04Z".parse().unwrap();
        timed.completion(observed).unwrap();
        for invalid in [
            Value::Null,
            json!("2026-09-27T00:59:59Z"),
            json!("2026-09-27T01:00:05Z"),
            json!("2026-09-27T01:00:01Z"),
        ] {
            timed.job["status"]["completionTime"] = invalid;
            assert!(timed.completion(observed).is_err());
        }
        timed.job["status"]["completionTime"] = json!("2026-09-27T01:00:03Z");
        timed.pod["metadata"]["uid"] = json!("replacement-pod");
        assert!(timed.completion(observed).is_err());
    }

    struct AdmissionFixture {
        inputs: crate::mission_render::tests::Fixture,
        control: std::path::PathBuf,
        validated: ValidatedSubmission,
        manifest: Value,
    }

    impl AdmissionFixture {
        fn new() -> Self {
            Self::with_job_budget(100_000, chrono::TimeDelta::hours(24))
        }

        fn with_job_budget(max_job_seconds: u64, valid_for: chrono::TimeDelta) -> Self {
            Self::with_job_budget_at(max_job_seconds, valid_for, chrono::Utc::now())
        }

        fn with_job_budget_at(
            max_job_seconds: u64,
            valid_for: chrono::TimeDelta,
            now: chrono::DateTime<chrono::Utc>,
        ) -> Self {
            Self::with_execution_source(
                max_job_seconds,
                valid_for,
                now,
                crate::cli::BUILD_SOURCE_REVISION,
            )
        }

        fn with_execution_source(
            max_job_seconds: u64,
            valid_for: chrono::TimeDelta,
            now: chrono::DateTime<chrono::Utc>,
            source_revision: &str,
        ) -> Self {
            Self::with_execution_source_inputs(
                max_job_seconds,
                valid_for,
                now,
                source_revision,
                crate::mission_render::tests::Fixture::canonical(),
            )
        }

        fn with_execution_source_inputs(
            max_job_seconds: u64,
            valid_for: chrono::TimeDelta,
            now: chrono::DateTime<chrono::Utc>,
            source_revision: &str,
            inputs: crate::mission_render::tests::Fixture,
        ) -> Self {
            use crate::mission_render::CexCampaignSearchPolicyRevisionV1;
            use alpha_domain::campaign_control::*;
            use alpha_domain::campaign_horizon::CampaignLabelHorizonV1;
            use alpha_domain::campaign_study::*;
            use alpha_store::{AlphaStore, ApprovalRecord};
            use chrono::TimeDelta;
            use ed25519_dalek::SigningKey;
            use std::collections::{BTreeMap, BTreeSet};
            let mut submission = valid_submission();
            submission.request = crate::mission_campaign::request_for_materialization_for_tests(
                &inputs.materialization_path,
            );
            submission.request.build_source_revision = source_revision.into();
            for round in &mut submission.request.rounds {
                round.identity.build_source_revision = source_revision.into();
            }
            let old_campaign_id = submission.request.campaign_id.clone();
            let materialization_metadata: Value =
                serde_json::from_slice(&std::fs::read(&inputs.materialization_path).unwrap())
                    .unwrap();
            let campaign_inputs_path = inputs._root.path().join("campaign-inputs.json");
            std::fs::write(
                &campaign_inputs_path,
                serde_json::to_vec(&json!({
                    "mission_id": materialization_metadata["mission_id"],
                    "output_prefix": "target",
                }))
                .unwrap(),
            )
            .unwrap();
            submission.request.campaign_inputs_sha256 =
                hft_research_artifacts::sha256_file(&campaign_inputs_path).unwrap();
            submission.request.research_plan.label_horizon =
                Some(alpha_domain::campaign_horizon::CampaignLabelHorizonV1::canonical());
            submission.request.campaign_id =
                crate::mission_campaign::expected_campaign_id(&submission.request).unwrap();
            for round in &mut submission.request.rounds {
                round.mission_put_url = round
                    .mission_put_url
                    .replace(&old_campaign_id, &submission.request.campaign_id);
                round.mission_readback_url = round
                    .mission_readback_url
                    .replace(&old_campaign_id, &submission.request.campaign_id);
                round.result_put_url = round
                    .result_put_url
                    .replace(&old_campaign_id, &submission.request.campaign_id);
                round.result_readback_url = round
                    .result_readback_url
                    .replace(&old_campaign_id, &submission.request.campaign_id);
            }
            submission.request.campaign_result_put_url = submission
                .request
                .campaign_result_put_url
                .replace(&old_campaign_id, &submission.request.campaign_id);
            submission.request.campaign_result_readback_url = submission
                .request
                .campaign_result_readback_url
                .replace(&old_campaign_id, &submission.request.campaign_id);
            let data_fingerprint = crate::mission_campaign::campaign_data_fingerprint_sha256(
                &submission.request.campaign_inputs_sha256,
                &submission.request.producer_source_revision,
                &submission.request.feature_sha256,
                &submission.request.materialization_sha256,
                &submission.request.replay_artifact_sha256,
                &submission.request.replay_manifest_sha256,
            )
            .unwrap();
            for round in &mut submission.request.rounds {
                round.identity.data_fingerprint_sha256 = data_fingerprint.clone();
            }
            let previous_campaign_id = submission.request.campaign_id.clone();
            submission.request.campaign_id =
                crate::mission_campaign::expected_campaign_id(&submission.request).unwrap();
            for round in &mut submission.request.rounds {
                round.mission_put_url = round
                    .mission_put_url
                    .replace(&previous_campaign_id, &submission.request.campaign_id);
                round.mission_readback_url = round
                    .mission_readback_url
                    .replace(&previous_campaign_id, &submission.request.campaign_id);
                round.result_put_url = round
                    .result_put_url
                    .replace(&previous_campaign_id, &submission.request.campaign_id);
                round.result_readback_url = round
                    .result_readback_url
                    .replace(&previous_campaign_id, &submission.request.campaign_id);
            }
            submission.request.campaign_result_put_url = submission
                .request
                .campaign_result_put_url
                .replace(&previous_campaign_id, &submission.request.campaign_id);
            submission.request.campaign_result_readback_url = submission
                .request
                .campaign_result_readback_url
                .replace(&previous_campaign_id, &submission.request.campaign_id);
            let validated = validate_submission(submission).unwrap();
            let manifest = render_manifest(&validated, "monday-research").unwrap();
            let controller_image = format!("registry/controller@sha256:{}", "e".repeat(64));
            let inspection = serde_json::to_value(
                admission::reconstruct_binding(
                    &validated,
                    &manifest,
                    &inputs.materialization_path,
                    &controller_image,
                    0,
                )
                .unwrap(),
            )
            .unwrap();
            let grant = CampaignRootGrantV1 {
                schema_version: ROOT_GRANT_SCHEMA.into(),
                root_id: "dispatch-root".into(),
                family: CampaignFamilyPolicyV1 {
                    family_id: "dispatch-study".into(),
                    definition_sha256: "a".repeat(64),
                    max_trials: 1000,
                },
                execution_scope: CampaignExecutionScope::PreHoldout,
                execution: serde_json::from_value(inspection["execution"].clone()).unwrap(),
                allowed_policy_revision_ids: BTreeSet::from([
                    inspection["policy_revision_id"].as_str().unwrap().into(),
                    format!("cex-search-policy-{}", "f".repeat(64)),
                ]),
                max_follow_ups: 1,
                budget: CampaignRootBudgetV1 {
                    max_trials: 1000,
                    max_job_attempts: 2,
                    max_job_seconds,
                    max_llm_tokens: 0,
                },
                valid_from: now - TimeDelta::minutes(1),
                expires_at: now + valid_for,
            };
            let signing_key = SigningKey::from_bytes(&[19; 32]);
            let signed = sign_campaign_root_grant(grant, "operator".into(), &signing_key).unwrap();
            let mut target_allowed_policy_revision_ids =
                signed.grant.allowed_policy_revision_ids.clone();
            target_allowed_policy_revision_ids.extend(
                CexCampaignSearchPolicyRevisionV1::bounded_allowlist()
                    .into_iter()
                    .map(|revision| revision.revision_id),
            );
            let target_grant = CampaignRootGrantV1 {
                schema_version: ROOT_GRANT_SCHEMA.into(),
                root_id: "dispatch-target-root".into(),
                family: CampaignFamilyPolicyV1 {
                    family_id: "dispatch-target".into(),
                    definition_sha256: "c".repeat(64),
                    max_trials: 1000,
                },
                execution_scope: signed.grant.execution_scope.clone(),
                execution: signed.grant.execution.clone(),
                allowed_policy_revision_ids: target_allowed_policy_revision_ids,
                max_follow_ups: 1,
                budget: signed.grant.budget.clone(),
                valid_from: signed.grant.valid_from,
                expires_at: signed.grant.expires_at,
            };
            let target_key = SigningKey::from_bytes(&[29; 32]);
            let signed_target =
                sign_campaign_root_grant(target_grant, "target-operator".into(), &target_key)
                    .unwrap();
            let root = inputs._root.path();
            std::fs::write(
                root.join("grant.json"),
                serde_json::to_vec(&signed).unwrap(),
            )
            .unwrap();
            std::fs::write(
                root.join("target-grant.json"),
                serde_json::to_vec(&signed_target).unwrap(),
            )
            .unwrap();
            std::fs::write(
                root.join("keys.json"),
                serde_json::to_vec(&json!({
                    "operator": hex::encode(signing_key.verifying_key().as_bytes()),
                    "target-operator": hex::encode(target_key.verifying_key().as_bytes()),
                }))
                .unwrap(),
            )
            .unwrap();
            let approval = ApprovalRecord {
                approval_id: "dispatch-approval".into(),
                approval_class: "campaign_root".into(),
                subject_id: signed.grant.root_id.clone(),
                payload: json!({"grant_sha256": signed.content_sha256, "family_id": signed.grant.family.family_id}),
                signer_id: Some("operator".into()),
                valid_from: Some(signed.grant.valid_from),
                expires_at: Some(signed.grant.expires_at),
                revoked_at: None,
                revoked_by: None,
                revocation_reason: None,
                created_at: signed.grant.valid_from,
            };
            let mut store = AlphaStore::open(root.join("ledger.duckdb")).unwrap();
            store.record_approval(&approval).unwrap();
            let verified_root = verify_campaign_root_grant(
                &signed,
                &BTreeMap::from([("operator".into(), signing_key.verifying_key())]),
                now,
            )
            .unwrap();
            store
                .register_campaign_root(&verified_root, &approval.approval_id, now)
                .unwrap();
            let target_approval = ApprovalRecord {
                approval_id: "dispatch-target-approval".into(),
                approval_class: "campaign_root".into(),
                subject_id: signed_target.grant.root_id.clone(),
                payload: json!({
                    "grant_sha256": signed_target.content_sha256,
                    "family_id": signed_target.grant.family.family_id,
                }),
                signer_id: Some("target-operator".into()),
                valid_from: Some(signed_target.grant.valid_from),
                expires_at: Some(signed_target.grant.expires_at),
                revoked_at: None,
                revoked_by: None,
                revocation_reason: None,
                created_at: signed_target.grant.valid_from,
            };
            store.record_approval(&target_approval).unwrap();
            let verified_target = verify_campaign_root_grant(
                &signed_target,
                &BTreeMap::from([("target-operator".into(), target_key.verifying_key())]),
                now,
            )
            .unwrap();
            store
                .register_campaign_root(&verified_target, &target_approval.approval_id, now)
                .unwrap();
            let study_id = "dispatch-study-budget".to_string();
            let target_horizon_sha256 = CampaignLabelHorizonV1::canonical().content_hash().unwrap();
            let study_grant = CampaignStudyGrantV1 {
                schema_version: STUDY_GRANT_SCHEMA.into(),
                study_id: study_id.clone(),
                members: vec![
                    CampaignStudyMemberV1 {
                        family_id: signed.grant.family.family_id.clone(),
                        root_grant_sha256: signed.content_sha256.clone(),
                        family_definition_sha256: signed.grant.family.definition_sha256.clone(),
                        family_max_trials: signed.grant.family.max_trials,
                        execution_scope: signed.grant.execution_scope.clone(),
                        execution: signed.grant.execution.clone(),
                        label_horizon_sha256: target_horizon_sha256.clone(),
                    },
                    CampaignStudyMemberV1 {
                        family_id: signed_target.grant.family.family_id.clone(),
                        root_grant_sha256: signed_target.content_sha256.clone(),
                        family_definition_sha256: signed_target
                            .grant
                            .family
                            .definition_sha256
                            .clone(),
                        family_max_trials: signed_target.grant.family.max_trials,
                        execution_scope: signed_target.grant.execution_scope.clone(),
                        execution: signed_target.grant.execution.clone(),
                        label_horizon_sha256: target_horizon_sha256,
                    },
                ],
                budget: CampaignStudyBudgetV1 {
                    max_trials: 1000,
                    max_job_attempts: 3,
                    max_job_seconds: 100_000,
                    max_llm_tokens: 0,
                },
                valid_from: signed.grant.valid_from,
                expires_at: signed.grant.expires_at,
            };
            let study_key = SigningKey::from_bytes(&[23; 32]);
            let signed_study =
                sign_campaign_study_grant(study_grant, "study-operator".into(), &study_key)
                    .unwrap();
            let verified_study = verify_campaign_study_grant(
                &signed_study,
                &BTreeMap::from([("study-operator".into(), study_key.verifying_key())]),
                now,
            )
            .unwrap();
            let study_approval = ApprovalRecord {
                approval_id: "dispatch-study-approval".into(),
                approval_class: "campaign_study".into(),
                subject_id: study_id.clone(),
                payload: json!({
                    "grant_sha256": verified_study.content_sha256(),
                    "study_id": study_id,
                }),
                signer_id: Some("study-operator".into()),
                valid_from: Some(signed.grant.valid_from),
                expires_at: Some(signed.grant.expires_at),
                revoked_at: None,
                revoked_by: None,
                revocation_reason: None,
                created_at: signed.grant.valid_from,
            };
            store.record_approval(&study_approval).unwrap();
            store
                .register_campaign_study(&verified_study, &study_approval.approval_id, now)
                .unwrap();
            drop(store);
            let origin =
                reqwest::Url::parse(&validated.submission.request.campaign_result_readback_url)
                    .unwrap()
                    .origin()
                    .ascii_serialization();
            let mut access = (1..=12).map(|sequence| {
                let key = format!("research/campaign-ledger/family-id=dispatch-study/sequence={sequence:020}/receipt.json");
                let url = format!("{origin}/{key}?signature=fixture-only");
                (key, json!({"put_url": url, "readback_url": url}))
            }).collect::<serde_json::Map<String, Value>>();
            for sequence in 1..=12 {
                let key = format!(
                    "research/campaign-ledger/study-id=dispatch-study-budget/sequence={sequence:020}/receipt.json"
                );
                let url = format!("{origin}/{key}?signature=fixture-only");
                access.insert(key, json!({"put_url": url, "readback_url": url}));
                let key = format!(
                    "research/campaign-ledger/family-id=dispatch-target/sequence={sequence:020}/receipt.json"
                );
                let url = format!("{origin}/{key}?signature=fixture-only");
                access.insert(key, json!({"put_url": url, "readback_url": url}));
            }
            let control = root.join("control.json");
            std::fs::write(&control, serde_json::to_vec(&json!({
                "schema_version": "monday.campaign_dispatch_control.v1",
                "ledger_path": "ledger.duckdb", "signed_root_grant_path": "grant.json",
                "trusted_keys_path": "keys.json", "materialization_path": "materialization.json",
                "approval_id": "dispatch-approval", "controller_image": controller_image,
                "attempt_ordinal": 0, "receipt_access": access,
            })).unwrap()).unwrap();
            let manifest = render_controlled_manifest(
                &validated,
                "monday-research",
                &admission::read_control(&control).unwrap(),
            )
            .unwrap();
            Self {
                inputs,
                control,
                validated,
                manifest,
            }
        }

        fn open(&self) -> admission::Admission {
            admission::Admission::open(
                &self.control,
                &self.validated,
                &self.manifest,
                "research-context",
                "monday-research",
            )
            .unwrap()
        }

        fn settle_learning_result(&self, bytes: &[u8]) -> crate::cli::CampaignLearnArgs {
            use alpha_domain::campaign_control::{
                CampaignAttemptOutcomeV1, CampaignAttemptSettlementV1,
            };
            use alpha_store::campaign_ledger::CampaignDispatchSettlementV1;
            let directory = self.control.parent().unwrap();
            let submission = directory.join("learning-submission.json");
            let request = directory.join("learning-request.json");
            let result = directory.join("learning-result.json");
            let settlement = directory.join("learning-settlement.json");
            let result_sha256 = hex::encode(Sha256::digest(bytes));
            let consumed_trials = serde_json::from_slice::<Value>(bytes).unwrap()
                ["consumed_trials"]
                .as_u64()
                .unwrap_or(20);
            std::fs::write(&result, bytes).unwrap();
            std::fs::write(
                &request,
                serialize_request(&self.validated.submission.request).unwrap(),
            )
            .unwrap();
            hft_research_artifacts::write_json_atomic(&submission, &self.validated.submission)
                .unwrap();
            let mut gate = self.open();
            gate.prepare().unwrap();
            gate.publish_receipts_with(|_, data| Ok(data.to_vec()))
                .unwrap();
            gate.claim().unwrap();
            gate.publish_receipts_with(|_, data| Ok(data.to_vec()))
                .unwrap();
            gate.bind_job("learning-job").unwrap();
            gate.publish_receipts_with(|_, data| Ok(data.to_vec()))
                .unwrap();
            let reservation = gate.reservation.clone();
            drop(gate);
            let mut gate = admission::Admission::open_for_settlement(
                &self.control,
                &self.validated,
                &self.manifest,
                "research-context",
                "monday-research",
            )
            .unwrap();
            gate.settle(&CampaignDispatchSettlementV1 {
                completion_provenance: None,
                job_uid: "learning-job".into(),
                pod_uid: "learning-pod".into(),
                settlement: CampaignAttemptSettlementV1 {
                    operation_id: reservation.operation_id().unwrap(),
                    reservation_sha256: reservation.content_hash().unwrap(),
                    evidence_sha256: result_sha256.clone(),
                    outcome: CampaignAttemptOutcomeV1::NoCandidate,
                    consumed_trials: Some(consumed_trials),
                },
            })
            .unwrap();
            gate.publish_receipts_with(|_, data| Ok(data.to_vec()))
                .unwrap();
            drop(gate);
            let report = json!({"status":"settled","operation_id":reservation.operation_id().unwrap(),
                "request_sha256":reservation.request_sha256,"campaign_result_sha256":result_sha256,
                "job_uid":"learning-job","pod_uid":"learning-pod"});
            hft_research_artifacts::write_json_atomic(&settlement, &report).unwrap();
            crate::cli::CampaignLearnArgs {
                control: self.control.clone(),
                submission,
                settlement,
                namespace: "monday-research".into(),
                request,
                result,
                result_sha256,
                output: directory.join("next-plan.json"),
            }
        }

        fn usage(&self) -> alpha_store::campaign_ledger::CampaignBudgetUsageV1 {
            alpha_store::AlphaStore::open(self.inputs._root.path().join("ledger.duckdb"))
                .unwrap()
                .campaign_family_usage("dispatch-study")
                .unwrap()
        }
    }

    #[test]
    fn platform_budget_preparation_reuses_actual_inspection_and_keeps_unknown_charge() {
        let fixture = AdmissionFixture::new();
        let mut source = fixture.open();
        assert!(source.platform_budget().is_err());
        source.prepare().unwrap();
        assert!(source.platform_budget().is_err());
        source
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        let before = source.store_usage_for_platform_test();
        let budget = source.platform_budget().unwrap();
        assert_eq!(budget.reservation(), &source.reservation);
        assert_eq!(
            budget.reservation().request_sha256,
            fixture.validated.request_sha256
        );
        let transfer = alpha_store::campaign_ledger::CampaignPlatformTransferV1 {
            operation_id: budget.reservation().operation_id().unwrap(),
            tenant: "fixture".into(),
            run_sha256: "a".repeat(64),
            request_sha256: "b".repeat(64),
        };
        source.transfer_to_platform(&transfer).unwrap();
        assert!(source.with_platform_export(&transfer, |_| Ok(())).is_err());
        source
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        let actual = source
            .with_platform_export(&transfer, |export| {
                Ok(export.transfer_receipt().content_sha256.clone())
            })
            .unwrap();
        assert!(source
            .with_platform_export(&transfer, |_| Err::<(), _>(anyhow::anyhow!(
                "unknown import"
            )))
            .is_err());
        assert_eq!(
            source
                .with_platform_export(&transfer, |export| Ok(export
                    .transfer_receipt()
                    .content_sha256
                    .clone()))
                .unwrap(),
            actual
        );
        assert_eq!(source.store_usage_for_platform_test(), before);
    }

    #[test]
    fn dispatch_inspection_uses_the_same_supported_materialization_scope_as_the_renderer() {
        let fixture = AdmissionFixture::new();
        let mut metadata: Value =
            serde_json::from_slice(&std::fs::read(&fixture.inputs.materialization_path).unwrap())
                .unwrap();
        metadata["label_horizon_buckets"] = json!(6);
        metadata["snapshot"]["label_horizon_buckets"] = json!(6);
        let snapshot: hft_research_manifest::CexReplaySnapshotV5 =
            serde_json::from_value(metadata["snapshot"].clone()).unwrap();
        metadata["snapshot_sha256"] = json!(snapshot.sha256());
        std::fs::write(
            &fixture.inputs.materialization_path,
            serde_json::to_vec(&metadata).unwrap(),
        )
        .unwrap();
        let mut submission = valid_submission();
        submission.request = crate::mission_campaign::request_for_materialization_for_tests(
            &fixture.inputs.materialization_path,
        );
        let validated = validate_submission(submission).unwrap();
        let manifest = render_manifest(&validated, "monday-research").unwrap();
        let error = admission::inspect_binding(
            &validated,
            &manifest,
            &fixture.inputs.materialization_path,
            &format!("registry/controller@sha256:{}", "e".repeat(64)),
            0,
        )
        .unwrap_err();
        assert!(error.to_string().contains(
            "noncanonical prediction horizons require a matching typed Campaign label horizon"
        ));
    }

    #[test]
    fn controller_handoff_binds_existing_volume_authority_and_read_only_cluster_access() {
        let fixture = AdmissionFixture::new();
        let root = fixture.inputs._root.path();
        let work_dir = root.join("cycles/study");
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::write(work_dir.join("controller-inputs.json"), serde_json::to_vec(&json!({
            "context":"monday-research-apne1", "namespace":"monday-research",
            "source_revision":fixture.validated.submission.request.build_source_revision,
            "image":fixture.validated.submission.image,
            "campaign_inputs_sha256":fixture.validated.submission.request.campaign_inputs_sha256,
        })).unwrap()).unwrap();
        let generation = work_dir.join(format!(
            "generation-{}",
            fixture
                .validated
                .submission
                .request
                .research_plan
                .generation
        ));
        std::fs::create_dir_all(&generation).unwrap();
        std::fs::write(generation.join("finalize-report.json"), serde_json::to_vec(&json!({
            "request_sha256":fixture.validated.request_sha256, "job_name":fixture.validated.job_name,
        })).unwrap()).unwrap();
        for marker in ["finalized", "dispatched"] {
            std::fs::write(generation.join(marker), b"").unwrap();
        }
        std::fs::write(
            generation.join("submission.json"),
            serde_json::to_vec(&fixture.validated.submission).unwrap(),
        )
        .unwrap();
        let args = crate::cli::CampaignControllerHandoffArgs {
            submission: root.join("submission.json"),
            control: fixture.control.clone(),
            volume_root: root.to_path_buf(),
            work_dir,
            pvc: "study-ledger".into(),
            service_account: "approved-oss-operator".into(),
            trusted_keys_configmap: "operator-trusted-keys".into(),
            campaign_pod: "worker-pod".into(),
            context: "monday-research-apne1".into(),
            namespace: "monday-research".into(),
            deadline_at: chrono::Utc::now() + chrono::TimeDelta::hours(12),
            output: root.join("handoff.json"),
        };
        std::fs::write(
            &args.submission,
            serde_json::to_vec(&fixture.validated.submission).unwrap(),
        )
        .unwrap();
        controller::render(args.clone()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&args.output)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let value: Value = serde_json::from_slice(&std::fs::read(&args.output).unwrap()).unwrap();
        let items = value["items"].as_array().unwrap();
        let secret = items.iter().find(|x| x["kind"] == "Secret").unwrap();
        let control: Value =
            serde_json::from_str(secret["stringData"]["control.json"].as_str().unwrap()).unwrap();
        assert_eq!(control["ledger_path"], "/campaign-root/ledger.duckdb");
        assert_eq!(
            control["materialization_path"],
            "/campaign-root/materialization.json"
        );
        assert_eq!(
            control["trusted_keys_path"],
            "/trusted-keys/root-public-keys.json"
        );
        let job = items.iter().find(|x| x["kind"] == "Job").unwrap();
        let signed_root: Value =
            serde_json::from_str(secret["stringData"]["root-grant.json"].as_str().unwrap())
                .unwrap();
        assert!(job["spec"]["activeDeadlineSeconds"].as_u64().unwrap() > 0);
        assert!(
            job["spec"]["activeDeadlineSeconds"].as_u64().unwrap()
                <= signed_root["grant"]["budget"]["max_job_seconds"]
                    .as_u64()
                    .unwrap()
                    .min(28_800)
        );
        let saved: Value = serde_json::from_slice(
            &std::fs::read(args.work_dir.join("controller-deadline.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            saved["deadline_at"],
            serde_json::to_value(args.deadline_at).unwrap()
        );
        assert!(
            secret["stringData"].get("root-public-keys.json").is_none(),
            "trusted keys must not be frozen into per-attempt authority"
        );
        let pod = &job["spec"]["template"]["spec"];
        assert_eq!(pod["serviceAccountName"], args.service_account);
        assert_eq!(
            pod["securityContext"]["fsGroupChangePolicy"],
            "OnRootMismatch"
        );
        assert_eq!(
            pod["containers"][0]["env"][0]["value"],
            "/authority/control.json"
        );
        assert!(pod["initContainers"][0]["command"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x == "prepare-controller"));
        let role = items.iter().find(|x| x["kind"] == "Role").unwrap();
        assert!(role["rules"].as_array().unwrap().iter().all(|x| x["verbs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| ["get", "watch", "list"].iter().any(|allowed| v == allowed))));
        assert!(
            controller::render(args.clone()).is_err(),
            "private output cannot be overwritten"
        );
        assert_eq!(
            fixture.usage().job_attempts,
            0,
            "rendering does not reserve a trial or Job"
        );
        let mut wrong_context = args.clone();
        wrong_context.context = "other-cluster".into();
        assert!(controller::render_value(&wrong_context, &fixture.validated).is_err());
        std::fs::remove_file(generation.join("dispatched")).unwrap();
        assert!(controller::render_value(&args, &fixture.validated)
            .unwrap_err()
            .to_string()
            .contains("finalized and dispatched"));
        std::fs::write(generation.join("dispatched"), b"").unwrap();
        let mut escaping = args;
        escaping.volume_root = escaping.work_dir.clone();
        assert!(controller::render_value(&escaping, &fixture.validated).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn controller_preparation_only_restricts_the_owned_integrity_key() {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let fixture = AdmissionFixture::new();
        let ledger = fixture.inputs._root.path().join("ledger.duckdb");
        let key = fixture
            .inputs
            ._root
            .path()
            .join("ledger.duckdb.integrity-key");
        let bytes = std::fs::read(&key).unwrap();
        let uid = std::fs::metadata(&key).unwrap().uid();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o660)).unwrap();
        assert!(controller::restrict_integrity_key(&ledger, uid + 1).is_err());
        assert_eq!(
            std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
            0o660
        );
        controller::restrict_integrity_key(&ledger, uid).unwrap();
        assert_eq!(
            std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read(&key).unwrap(), bytes);
        let linked_ledger = fixture.inputs._root.path().join("linked.duckdb");
        symlink(
            &key,
            fixture
                .inputs
                ._root
                .path()
                .join("linked.duckdb.integrity-key"),
        )
        .unwrap();
        assert!(controller::restrict_integrity_key(&linked_ledger, uid).is_err());
    }

    #[test]
    fn dispatch_native_sign_root_binds_the_finalized_request_and_budget() {
        use alpha_domain::campaign_control::SignedCampaignRootGrantV1;
        use std::os::unix::fs::PermissionsExt;

        let mut fixture = AdmissionFixture::with_job_budget(600, chrono::TimeDelta::hours(1));
        let control = admission::read_control(&fixture.control).unwrap();
        let signed: SignedCampaignRootGrantV1 =
            admission::read_json(&control.signed_root_grant_path).unwrap();
        let grant_path = fixture
            .inputs
            ._root
            .path()
            .join("native-unsigned-root.json");
        let key_path = fixture
            .inputs
            ._root
            .path()
            .join("native-public-fixture.key");
        std::fs::write(&grant_path, serde_json::to_vec(&signed.grant).unwrap()).unwrap();
        // The existing admission fixture uses this public deterministic test seed.
        std::fs::write(&key_path, [19_u8; 32]).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_file(&control.signed_root_grant_path).unwrap();
        study_authority::sign_root(study_authority::RootSignArgs {
            grant: grant_path,
            key_id: "operator".into(),
            signing_key: key_path,
            trusted_keys: control.trusted_keys_path.clone(),
            output: control.signed_root_grant_path.clone(),
        })
        .unwrap();
        assert_eq!(
            admission::read_json::<SignedCampaignRootGrantV1>(&control.signed_root_grant_path)
                .unwrap(),
            signed
        );
        let mut gate = fixture.open();
        assert_eq!(
            gate.reservation.request_sha256,
            fixture.validated.request_sha256
        );
        assert_eq!(gate.reservation.execution, signed.grant.execution);
        assert_eq!(gate.reservation.reserved_job_seconds, 600);
        gate.prepare().unwrap();
        gate.prepare().unwrap();
        drop(gate);
        assert_eq!(fixture.usage().job_attempts, 1);
        assert_eq!(fixture.usage().reserved_job_seconds, 600);

        // A new inspection changes the reservation bytes at the same operation
        // identity; the authenticated ledger must reject it without more spending.
        fixture.validated.request_sha256 = "f".repeat(64);
        let mut changed = fixture.open();
        assert!(changed.prepare().is_err());
        drop(changed);
        assert_eq!(fixture.usage().job_attempts, 1);
        assert_eq!(fixture.usage().reserved_job_seconds, 600);
    }
    #[test]
    fn dispatch_root_deadline_fits_short_authority_and_reserves_actual_job_seconds() {
        let fixture = AdmissionFixture::with_job_budget(600, chrono::TimeDelta::hours(1));
        let mut gate = fixture.open();
        assert_eq!(
            fixture.manifest["items"][1]["spec"]["activeDeadlineSeconds"],
            600
        );
        assert_eq!(gate.reservation.reserved_job_seconds, 600);
        gate.prepare().unwrap();
        drop(gate);
        assert_eq!(fixture.usage().reserved_job_seconds, 600);
        assert_eq!(fixture.usage().job_attempts, 1);
    }

    #[test]
    fn dispatch_root_deadline_is_stable_and_does_not_extend_an_expired_grant() {
        use chrono::{TimeDelta, Utc};

        let fixture = AdmissionFixture::with_job_budget_at(
            600,
            TimeDelta::hours(1),
            Utc::now() - TimeDelta::hours(2),
        );
        let control = admission::read_control(&fixture.control).unwrap();
        let historical =
            render_controlled_manifest(&fixture.validated, "monday-research", &control).unwrap();
        assert_eq!(historical, fixture.manifest);
        assert!(admission::Admission::open(
            &fixture.control,
            &fixture.validated,
            &historical,
            "research-context",
            "monday-research",
        )
        .is_err());
        assert_eq!(fixture.usage().job_attempts, 0);
    }

    #[test]
    fn dispatch_root_deadline_preserves_first_dispatch_registration() {
        use alpha_domain::campaign_control::{sign_campaign_root_grant, SignedCampaignRootGrantV1};
        use alpha_store::ApprovalRecord;
        use ed25519_dalek::SigningKey;

        let fixture = AdmissionFixture::with_job_budget(600, chrono::TimeDelta::hours(1));
        let mut control = admission::read_control(&fixture.control).unwrap();
        let existing: SignedCampaignRootGrantV1 =
            admission::read_json(&control.signed_root_grant_path).unwrap();
        let mut grant = existing.grant;
        grant.root_id = "unregistered-root".into();
        grant.family.family_id = "unregistered-family".into();
        let signed =
            sign_campaign_root_grant(grant, "operator".into(), &SigningKey::from_bytes(&[19; 32]))
                .unwrap();
        control.approval_id = "unregistered-approval".into();
        let approval = ApprovalRecord {
            approval_id: control.approval_id.clone(),
            approval_class: "campaign_root".into(),
            subject_id: signed.grant.root_id.clone(),
            payload: json!({"grant_sha256":signed.content_sha256, "family_id":signed.grant.family.family_id}),
            signer_id: Some("operator".into()),
            valid_from: Some(signed.grant.valid_from),
            expires_at: Some(signed.grant.expires_at),
            revoked_at: None,
            revoked_by: None,
            revocation_reason: None,
            created_at: signed.grant.valid_from,
        };
        let mut store = AlphaStore::open(&control.ledger_path).unwrap();
        store.record_approval(&approval).unwrap();
        assert!(store
            .campaign_family_receipts("unregistered-family")
            .unwrap()
            .is_empty());
        drop(store);
        std::fs::write(
            &control.signed_root_grant_path,
            serde_json::to_vec(&signed).unwrap(),
        )
        .unwrap();
        std::fs::write(&fixture.control, serde_json::to_vec(&control).unwrap()).unwrap();
        let manifest =
            render_controlled_manifest(&fixture.validated, "monday-research", &control).unwrap();
        assert_eq!(manifest["items"][1]["spec"]["activeDeadlineSeconds"], 600);
        let mut gate = admission::Admission::open(
            &fixture.control,
            &fixture.validated,
            &manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        gate.prepare().unwrap();
        drop(gate);
        let store = AlphaStore::open_read_only(&control.ledger_path).unwrap();
        assert_eq!(
            store
                .campaign_family_usage("unregistered-family")
                .unwrap()
                .reserved_job_seconds,
            600
        );
    }

    #[test]
    fn dispatch_root_deadline_rejects_unsigned_budget_changes() {
        let fixture = AdmissionFixture::new();
        let control = admission::read_control(&fixture.control).unwrap();
        let mut signed: Value = admission::read_json(&control.signed_root_grant_path).unwrap();
        signed["grant"]["budget"]["max_job_seconds"] = json!(600);
        std::fs::write(
            &control.signed_root_grant_path,
            serde_json::to_vec(&signed).unwrap(),
        )
        .unwrap();
        assert!(
            render_controlled_manifest(&fixture.validated, "monday-research", &control).is_err()
        );
        assert_eq!(fixture.usage().job_attempts, 0);
    }

    #[test]
    fn dispatch_status_reads_original_uid_and_charge_without_new_authority_or_spending() {
        let fixture = AdmissionFixture::new();
        let mut gate = fixture.open();
        gate.prepare().unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        gate.claim().unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        gate.bind_job("original-job-uid").unwrap();
        let expected = gate.record().unwrap();
        drop(gate);
        let submission = fixture.inputs._root.path().join("status-submission.json");
        std::fs::write(
            &submission,
            serde_json::to_vec(&fixture.validated.submission).unwrap(),
        )
        .unwrap();
        let args = crate::cli::MissionDispatchStatusArgs {
            control: fixture.control.clone(),
            submission,
            context: "research-context".into(),
            namespace: "monday-research".into(),
        };
        std::fs::remove_file(fixture.inputs._root.path().join("keys.json")).unwrap();
        let first = status_report(&args).unwrap();
        assert_eq!(first["job_uid"], "original-job-uid");
        assert_eq!(
            first["operation_id"],
            expected.reservation.operation_id().unwrap()
        );
        assert_eq!(
            first["reserved_trials"],
            expected.reservation.declared_trials
        );
        assert_eq!(first["accounting_changed"], false);
        assert_eq!(first, status_report(&args).unwrap());
        let mut changed = args;
        changed.namespace = "other-namespace".into();
        assert!(status_report(&changed).is_err());
    }

    #[test]
    fn dispatch_reserves_real_request_once_and_requires_independent_receipt_bytes_before_actions() {
        let fixture = AdmissionFixture::new();
        let mut gate = fixture.open();
        gate.prepare().unwrap();
        assert_eq!(
            gate.reservation.declared_trials,
            fixture.validated.submission.request.declared_total_trials as u64
        );
        assert_eq!(gate.reservation.execution.job_memory_mib, 12 * 1024);
        assert_eq!(gate.reservation.execution.job_cpu_millis, 3500);
        assert!(gate.reservation.execution.accelerator.is_cpu());
        assert_eq!(
            gate.reservation.reserved_job_seconds,
            ACTIVE_DEADLINE_SECONDS
        );
        assert_eq!(gate.reservation.reserved_llm_tokens, 0);
        assert_ne!(
            gate.reservation
                .execution
                .evaluation_views
                .search_view_sha256,
            gate.reservation
                .execution
                .evaluation_views
                .selection_view_sha256
        );
        assert!(
            gate.claim().is_err(),
            "reservation without archived receipts must not create a Job"
        );
        assert!(gate
            .publish_receipts_with(|_, bytes| {
                let mut corrupted = bytes.to_vec();
                corrupted.push(b' ');
                Ok(corrupted)
            })
            .is_err());
        assert!(gate.claim().is_err());
        let mut published_receipt_count = 0;
        gate.publish_receipts_with(|_, bytes| {
            published_receipt_count += 1;
            Ok(bytes.to_vec())
        })
        .unwrap();
        assert_eq!(published_receipt_count, 5);
        let (_, first) = gate.claim().unwrap();
        assert!(first);
        let mut called = false;
        assert!(gate
            .guarded(None, || {
                called = true;
                Ok(())
            })
            .is_err());
        assert!(
            !called,
            "dispatch claim itself must be independently archived"
        );
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        gate.guarded(None, || {
            called = true;
            Ok(())
        })
        .unwrap();
        assert!(called);
        gate.bind_job("job-uid-1").unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        drop(gate);
        let before = fixture.usage();
        let mut gate = fixture.open();
        gate.prepare().unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        let (claim, first) = gate.claim().unwrap();
        assert!(!first, "reopen must never permit a second create");
        assert_eq!(claim.job_uid.as_deref(), Some("job-uid-1"));
        gate.guarded(Some("job-uid-1"), || Ok(())).unwrap();
        drop(gate);
        assert_eq!(fixture.usage(), before);
    }

    #[test]
    fn dispatch_rejects_execution_drift_renamed_jobs_and_revoked_trust_without_spending_again() {
        let fixture = AdmissionFixture::new();
        let mut gate = fixture.open();
        gate.prepare().unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        gate.claim().unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        drop(gate);
        let before = fixture.usage();
        let mut changed = fixture.manifest.clone();
        changed["items"][1]["spec"]["template"]["spec"]["containers"][0]["resources"]["limits"]
            ["memory"] = json!("24Gi");
        assert!(admission::Admission::open(
            &fixture.control,
            &fixture.validated,
            &changed,
            "research-context",
            "monday-research"
        )
        .is_err());
        let mut changed = fixture.manifest.clone();
        changed["items"][1]["spec"]["template"]["spec"]["containers"][0]["resources"]["limits"]
            ["nvidia.com/gpu"] = json!("1");
        changed["items"][1]["spec"]["template"]["spec"]["containers"][0]["resources"]["requests"]
            ["nvidia.com/gpu"] = json!("1");
        changed["items"][1]["spec"]["template"]["spec"]["nodeSelector"]
            ["research.monday/accelerator"] = json!("cuda-gpu");
        assert!(admission::Admission::open(
            &fixture.control,
            &fixture.validated,
            &changed,
            "research-context",
            "monday-research"
        )
        .is_err());
        let mut changed = fixture.manifest.clone();
        changed["items"][1]["spec"]["template"]["spec"]["containers"][0]["args"]
            .as_array_mut()
            .unwrap()
            .retain(|arg| arg != "--pre-holdout");
        assert!(admission::Admission::open(
            &fixture.control,
            &fixture.validated,
            &changed,
            "research-context",
            "monday-research"
        )
        .is_err());
        let mut renamed = valid_submission();
        renamed.request = fixture.validated.submission.request.clone();
        renamed.attempt_id = "another-job-name".into();
        let renamed = validate_submission(renamed).unwrap();
        let manifest = render_manifest(&renamed, "monday-research").unwrap();
        let mut gate = admission::Admission::open(
            &fixture.control,
            &renamed,
            &manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        gate.prepare().unwrap();
        assert!(
            gate.claim().is_err(),
            "a second name must not bypass the original dispatch claim"
        );
        drop(gate);
        assert_eq!(fixture.usage(), before);
        let keys_path = fixture.inputs._root.path().join("keys.json");
        #[cfg(unix)]
        let original_keys = std::fs::read(&keys_path).unwrap();
        let mut gate = fixture.open();
        std::fs::write(&keys_path, b"{}").unwrap();
        let mut called = false;
        assert!(gate
            .guarded(None, || {
                called = true;
                Ok(())
            })
            .is_err());
        assert!(!called, "release must reread the current trusted key set");
        drop(gate);
        #[cfg(unix)]
        {
            // Projected Kubernetes files and operator key rotations can replace
            // a symlink while leaving the old key file available for audit.
            let old_keys = fixture.inputs._root.path().join("keys-old.json");
            let new_keys = fixture.inputs._root.path().join("keys-new.json");
            std::fs::write(&old_keys, original_keys).unwrap();
            std::fs::write(&new_keys, b"{}").unwrap();
            std::fs::remove_file(&keys_path).unwrap();
            std::os::unix::fs::symlink(&old_keys, &keys_path).unwrap();
            let mut gate = fixture.open();
            std::fs::remove_file(&keys_path).unwrap();
            std::os::unix::fs::symlink(&new_keys, &keys_path).unwrap();
            let mut called = false;
            assert!(
                gate.guarded(None, || {
                    called = true;
                    Ok(())
                })
                .is_err(),
                "a rotated trust symlink must not retain the old signing authority"
            );
            assert!(!called);
        }
    }

    #[test]
    fn dispatched_terminal_accounting_uses_registered_authority_after_trust_rotation() {
        use alpha_domain::campaign_control::{
            CampaignAttemptOutcomeV1, CampaignAttemptSettlementV1,
        };
        use alpha_store::campaign_ledger::CampaignDispatchSettlementV1;
        let fixture = AdmissionFixture::with_job_budget(600, chrono::TimeDelta::hours(1));
        let mut gate = fixture.open();
        gate.prepare().unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        gate.claim().unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        gate.bind_job("job-uid-1").unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        let attempt = gate.reservation.clone();
        drop(gate);
        std::fs::remove_file(fixture.inputs._root.path().join("keys.json")).unwrap();
        let historical = render_controlled_manifest(
            &fixture.validated,
            "monday-research",
            &admission::read_control(&fixture.control).unwrap(),
        )
        .unwrap();
        assert_eq!(historical, fixture.manifest);
        assert!(admission::Admission::open(
            &fixture.control,
            &fixture.validated,
            &fixture.manifest,
            "research-context",
            "monday-research"
        )
        .is_err());
        let mut gate = admission::Admission::open_for_settlement(
            &fixture.control,
            &fixture.validated,
            &fixture.manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        let evidence = CampaignDispatchSettlementV1 {
            completion_provenance: None,
            job_uid: "job-uid-1".into(),
            pod_uid: "pod-uid-1".into(),
            settlement: CampaignAttemptSettlementV1 {
                operation_id: attempt.operation_id().unwrap(),
                reservation_sha256: attempt.content_hash().unwrap(),
                evidence_sha256: "b".repeat(64),
                outcome: CampaignAttemptOutcomeV1::NoCandidate,
                consumed_trials: Some(20),
            },
        };
        assert!(
            terminal::report_before_settlement(&mut gate, &evidence, || {
                anyhow::bail!("report disk full")
            })
            .is_err()
        );
        assert!(gate.record().unwrap().settlement.is_none());
        terminal::report_before_settlement(&mut gate, &evidence, || Ok(json!({"report":"ready"})))
            .unwrap();
        assert!(gate
            .publish_receipts_with(|_, _| anyhow::bail!("lost PUT response"))
            .is_err());
        drop(gate);
        let mut gate = admission::Admission::open_for_settlement(
            &fixture.control,
            &fixture.validated,
            &fixture.manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        assert_eq!(
            gate.record().unwrap().terminal_pod_uid,
            Some("pod-uid-1".into())
        );
        drop(gate);
        assert_eq!(fixture.usage().consumed_trials, 20);
        assert_eq!(fixture.usage().job_attempts, 1);
    }

    #[test]
    fn historical_settlement_preserves_registered_execution_across_reader_upgrade() {
        use alpha_domain::campaign_control::{
            CampaignAttemptOutcomeV1, CampaignAttemptSettlementV1,
        };
        use alpha_store::campaign_ledger::{
            CampaignDispatchSettlementV1, CampaignDispatchTargetV1,
        };
        use ed25519_dalek::SigningKey;
        use std::collections::BTreeMap;

        let now = chrono::Utc::now();
        let source = "1".repeat(40);
        assert_ne!(source, crate::cli::BUILD_SOURCE_REVISION);
        let fixture =
            AdmissionFixture::with_execution_source(600, chrono::TimeDelta::hours(1), now, &source);
        let control = admission::read_control(&fixture.control).unwrap();
        assert!(admission::inspect_binding(
            &fixture.validated,
            &fixture.manifest,
            &control.materialization_path,
            &control.controller_image,
            0
        )
        .is_err());
        assert!(admission::Admission::open(
            &fixture.control,
            &fixture.validated,
            &fixture.manifest,
            "research-context",
            "monday-research"
        )
        .is_err());
        assert!(
            admission::Admission::open_for_settlement(
                &fixture.control,
                &fixture.validated,
                &fixture.manifest,
                "research-context",
                "monday-research"
            )
            .is_err(),
            "unclaimed historical input must not become settlement authority"
        );

        let signed: SignedCampaignRootGrantV1 =
            admission::read_json(&control.signed_root_grant_path).unwrap();
        let verified = verify_campaign_root_grant(
            &signed,
            &BTreeMap::from([(
                "operator".into(),
                SigningKey::from_bytes(&[19; 32]).verifying_key(),
            )]),
            now,
        )
        .unwrap();
        let inspection = admission::reconstruct_binding(
            &fixture.validated,
            &fixture.manifest,
            &control.materialization_path,
            &control.controller_image,
            0,
        )
        .unwrap();
        let reservation = inspection.reservation(&verified);
        let target = CampaignDispatchTargetV1 {
            context: "research-context".into(),
            namespace: "monday-research".into(),
            job_name: fixture.validated.job_name.clone(),
            manifest_sha256: alpha_domain::canonical_json_hash(&fixture.manifest).unwrap(),
            require_completion_authority: false,
        };
        let origin = reqwest::Url::parse(
            &fixture
                .validated
                .submission
                .request
                .campaign_result_readback_url,
        )
        .unwrap()
        .origin()
        .ascii_serialization();
        let publish = |store: &mut AlphaStore| {
            admission::publish_family_receipts_with(
                store,
                "dispatch-study",
                &origin,
                &control.receipt_access,
                |_, bytes| Ok(bytes.to_vec()),
            )
            .unwrap();
            admission::publish_study_receipts_with(
                store,
                "dispatch-study-budget",
                &origin,
                &control.receipt_access,
                |_, bytes| Ok(bytes.to_vec()),
            )
            .unwrap();
        };
        // Build the immutable record as the original dispatcher would, using
        // the authenticated native store rather than the upgraded reader.
        let mut store = AlphaStore::open(&control.ledger_path).unwrap();
        store
            .reserve_campaign_attempt(&verified, &reservation, now)
            .unwrap();
        publish(&mut store);
        store
            .claim_campaign_dispatch(&verified, &reservation, &target, now)
            .unwrap();
        publish(&mut store);
        store
            .bind_campaign_dispatch_job(&verified, &reservation, &target, "historical-job", now)
            .unwrap();
        publish(&mut store);
        drop(store);
        let before = fixture.usage();
        let mut gate = admission::Admission::open_for_settlement(
            &fixture.control,
            &fixture.validated,
            &fixture.manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        assert_eq!(gate.reservation.execution.source_revision, source);
        assert_eq!(gate.reservation, reservation);
        assert!(gate.prepare().is_err());
        assert!(gate.claim().is_err());
        assert!(gate.bind_job("another-job").is_err());
        gate.settle(&CampaignDispatchSettlementV1 {
            completion_provenance: None,
            job_uid: "historical-job".into(),
            pod_uid: "historical-pod".into(),
            settlement: CampaignAttemptSettlementV1 {
                operation_id: reservation.operation_id().unwrap(),
                reservation_sha256: reservation.content_hash().unwrap(),
                evidence_sha256: "b".repeat(64),
                outcome: CampaignAttemptOutcomeV1::NoCandidate,
                consumed_trials: Some(20),
            },
        })
        .unwrap();
        assert_eq!(
            gate.record().unwrap().terminal_pod_uid.as_deref(),
            Some("historical-pod")
        );
        drop(gate);
        let after = fixture.usage();
        assert_eq!(after.job_attempts, before.job_attempts);
        assert_eq!(after.reserved_job_seconds, before.reserved_job_seconds);
        assert_eq!(after.consumed_trials, 20);
        let mut changed = fixture.manifest.clone();
        changed["items"][1]["spec"]["template"]["spec"]["containers"][0]["resources"]["limits"]
            ["memory"] = json!("24Gi");
        assert!(admission::Admission::open_for_settlement(
            &fixture.control,
            &fixture.validated,
            &changed,
            "research-context",
            "monday-research"
        )
        .is_err());
    }

    #[test]
    fn study_admission_accepts_distinct_target_and_rejects_tampered_parent_evidence() {
        use alpha_domain::campaign_control::{
            CampaignAttemptOutcomeV1, CampaignAttemptSettlementV1,
        };
        use alpha_domain::campaign_horizon::{
            CampaignLabelHorizonV1, CampaignNextFamilyInputWindowV1, CampaignNextFamilyParentV1,
            CampaignNextFamilyProposalV1, CAMPAIGN_NEXT_FAMILY_PROPOSAL_SCHEMA_V1,
        };
        use alpha_store::campaign_ledger::CampaignDispatchSettlementV1;

        let fixture = AdmissionFixture::new();
        let mut gate = fixture.open();
        gate.prepare().unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        gate.claim().unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        gate.bind_job("job-uid-1").unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        let attempt = gate.reservation.clone();
        drop(gate);
        let mut gate = admission::Admission::open_for_settlement(
            &fixture.control,
            &fixture.validated,
            &fixture.manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        gate.settle(&CampaignDispatchSettlementV1 {
            completion_provenance: None,
            job_uid: "job-uid-1".into(),
            pod_uid: "pod-uid-1".into(),
            settlement: CampaignAttemptSettlementV1 {
                operation_id: attempt.operation_id().unwrap(),
                reservation_sha256: attempt.content_hash().unwrap(),
                evidence_sha256: "b".repeat(64),
                outcome: CampaignAttemptOutcomeV1::NoCandidate,
                consumed_trials: Some(20),
            },
        })
        .unwrap();
        gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        drop(gate);

        let control = admission::read_control(&fixture.control).unwrap();
        let signed_root: alpha_domain::campaign_control::SignedCampaignRootGrantV1 =
            admission::read_json(&control.signed_root_grant_path).unwrap();
        let store = alpha_store::AlphaStore::open(&control.ledger_path).unwrap();
        let family_receipt = store
            .campaign_family_receipts(&attempt.family_id)
            .unwrap()
            .into_iter()
            .find(|receipt| {
                matches!(
                    &receipt.receipt.event,
                    alpha_store::campaign_ledger::CampaignLedgerEventV1::DispatchSettled {
                        evidence
                    } if evidence.settlement == store
                        .campaign_dispatch_record(&attempt.family_id, &attempt.operation_id().unwrap())
                        .unwrap()
                        .settlement
                        .clone()
                        .unwrap()
                )
            })
            .unwrap();
        let study_snapshot = store
            .campaign_study_snapshot("dispatch-study-budget")
            .unwrap();
        let study_receipt = study_snapshot
            .receipts
            .iter()
            .find(|receipt| {
                matches!(
                    &receipt.receipt.event,
                    alpha_store::campaign_ledger::CampaignStudyLedgerEventV1::AttemptSettled {
                        family_id, settlement, ..
                    } if family_id == &attempt.family_id && settlement.operation_id == attempt.operation_id().unwrap()
                )
            })
            .unwrap();
        let signed_study = store
            .campaign_study_grant("dispatch-study-budget")
            .unwrap()
            .unwrap();
        let horizon = CampaignLabelHorizonV1::canonical();
        let parent = CampaignNextFamilyParentV1 {
            campaign_id: attempt.campaign_id.clone(),
            family_id: attempt.family_id.clone(),
            root_grant_sha256: signed_root.content_sha256.clone(),
            request_sha256: attempt.request_sha256.clone(),
            campaign_inputs_sha256: attempt.execution.campaign_inputs_sha256.clone(),
            campaign_result_sha256: "b".repeat(64),
            family_settlement_receipt_sha256: family_receipt.content_sha256.clone(),
            study_settlement_receipt_sha256: study_receipt.content_sha256.clone(),
            study_snapshot_sha256: admission::study_prefix_identity(
                &study_snapshot,
                &study_receipt.content_sha256,
            )
            .unwrap(),
            terminal_job_uid: "job-uid-1".into(),
            terminal_pod_uid: "pod-uid-1".into(),
        };
        let proposal = CampaignNextFamilyProposalV1 {
            schema_version: CAMPAIGN_NEXT_FAMILY_PROPOSAL_SCHEMA_V1.into(),
            study_id: "dispatch-study-budget".into(),
            study_grant_sha256: signed_study.content_sha256.clone(),
            parent,
            target_family_id: "target-family".into(),
            target_root_grant_sha256: "c".repeat(64),
            target_member_sha256: "d".repeat(64),
            target_execution: attempt.execution.clone(),
            target_horizon_sha256: horizon.content_hash().unwrap(),
            target_horizon: horizon,
            target_window: CampaignNextFamilyInputWindowV1 {
                mission_id: "target-mission".into(),
                output_prefix: "target".into(),
                start_received_at_ns: 1,
                end_received_at_ns: 2,
                bucket_ms: 1_000,
                top_depth: 5,
            },
            target_research_plan_sha256: "e".repeat(64),
        };
        assert_ne!(proposal.parent.family_id, proposal.target_family_id);
        admission::validate_parent_settlement_binding(&store, &signed_study, &proposal).unwrap();
        let parent_record = store
            .campaign_dispatch_record(&attempt.family_id, &attempt.operation_id().unwrap())
            .unwrap();
        drop(store);
        let mut advanced_store = alpha_store::AlphaStore::open(&control.ledger_path).unwrap();
        let mut target_attempt = attempt.clone();
        target_attempt.campaign_id = "target-campaign".into();
        target_attempt.generation = 1;
        target_attempt.parent_result_sha256 = Some("b".repeat(64));
        target_attempt.attempt_ordinal = 0;
        target_attempt.request_sha256 = "c".repeat(64);
        target_attempt.policy_revision_id = format!("cex-search-policy-{}", "f".repeat(64));
        advanced_store
            .reserve_campaign_attempt(&parent_record.root, &target_attempt, chrono::Utc::now())
            .unwrap();
        admission::validate_parent_settlement_binding(&advanced_store, &signed_study, &proposal)
            .unwrap();
        let mut substituted_root = proposal.clone();
        substituted_root.parent.root_grant_sha256 = "a".repeat(64);
        assert!(admission::validate_parent_settlement_binding(
            &advanced_store,
            &signed_study,
            &substituted_root,
        )
        .is_err());
        let mut tampered = proposal.clone();
        tampered.parent.campaign_result_sha256 = "c".repeat(64);
        assert!(admission::validate_parent_settlement_binding(
            &advanced_store,
            &signed_study,
            &tampered,
        )
        .is_err());
    }

    #[test]
    fn authenticated_negative_learning_source_freezes_settled_bytes_and_rejects_drift() {
        let fixture = AdmissionFixture::new();
        let bytes = br#"{"terminal":"original negative fixture"}"#.to_vec();
        let args = fixture.settle_learning_result(&bytes);
        let submission_path = args.submission;
        let result_path = args.result;
        let settlement_path = args.settlement;
        let report: Value =
            serde_json::from_slice(&std::fs::read(&settlement_path).unwrap()).unwrap();
        let source = read_authenticated_settled_campaign_source(
            &fixture.control,
            &submission_path,
            &result_path,
            &settlement_path,
            "monday-research",
        )
        .unwrap();
        assert!(source.is_negative());
        assert_eq!(source.request_sha256(), fixture.validated.request_sha256);
        assert_eq!(source.result_bytes(), bytes);
        let before = source
            .store
            .campaign_family_snapshot(&source.reservation.family_id)
            .unwrap();
        std::fs::write(&result_path, br#"{"terminal":"caller replacement"}"#).unwrap();
        assert_eq!(source.result_bytes(), bytes);
        assert_eq!(source.result_sha256(), hex::encode(Sha256::digest(&bytes)));
        assert!(read_authenticated_settled_campaign_source(
            &fixture.control,
            &submission_path,
            &result_path,
            &settlement_path,
            "monday-research"
        )
        .is_err());
        std::fs::write(&result_path, &bytes).unwrap();
        let mut changed = report;
        changed["pod_uid"] = json!("caller-pod");
        hft_research_artifacts::write_json_atomic(&settlement_path, &changed).unwrap();
        assert!(read_authenticated_settled_campaign_source(
            &fixture.control,
            &submission_path,
            &result_path,
            &settlement_path,
            "monday-research"
        )
        .is_err());
        assert_eq!(
            source
                .store
                .campaign_family_snapshot(&source.reservation.family_id)
                .unwrap(),
            before
        );
    }

    #[cfg(feature = "scientific")]
    #[test]
    fn qualified_cost_learning_from_authenticated_negative_source_creates_one_child() {
        // Source data is fixed before the factory derives and signs its Root.
        let inputs = crate::mission_render::tests::Fixture::canonical();
        let mut rows = crate::mission_render::tests::read_feature_rows(&inputs.feature_path);
        for (index, row) in rows.iter_mut().enumerate() {
            let high = index % 2 == 0;
            row.features
                .insert("book_imbalance".into(), if high { 0.1 } else { -0.1 });
            row.features
                .insert("mid_price".into(), if high { 60_000.0 } else { 60_006.0 });
            row.label = if high {
                60_006.0 / 60_000.0 - 1.0
            } else {
                60_000.0 / 60_006.0 - 1.0
            };
        }
        crate::mission_render::tests::rewrite_feature_rows(&inputs.feature_path, &rows);
        crate::mission_campaign::tests::rebind_materialization_feature_artifact(
            &inputs.materialization_path,
            &inputs.feature_path,
        );
        let fixture = AdmissionFixture::with_execution_source_inputs(
            100_000,
            chrono::TimeDelta::hours(24),
            chrono::Utc::now(),
            crate::cli::BUILD_SOURCE_REVISION,
            inputs,
        );
        let bytes = crate::mission_campaign::tests::qualified_cost_learning_result_bytes(
            &fixture.validated.submission.request,
            &fixture.inputs.feature_path,
            &fixture.inputs.materialization_path,
        );
        let args = fixture.settle_learning_result(&bytes);
        let before = fixture.usage();
        crate::mission_campaign::learn(args.clone()).unwrap();
        let first = std::fs::read(&args.output).unwrap();
        let plan: crate::mission_render::CexCampaignResearchPlanV1 =
            serde_json::from_slice(&first).unwrap();
        assert_eq!(plan.generation, 1);
        assert_eq!(
            plan.parent.as_ref().unwrap().request_sha256,
            fixture.validated.request_sha256
        );
        assert_eq!(
            plan.parent.as_ref().unwrap().campaign_result_sha256,
            args.result_sha256
        );
        assert_eq!(
            plan.learning_directive.as_ref().unwrap().failure_class,
            crate::mission_render::CexCampaignFailureClassV1::PositiveIcNegativeNet
        );
        assert!(plan.llm.is_none());
        crate::mission_campaign::learn(args.clone()).unwrap();
        assert_eq!(std::fs::read(&args.output).unwrap(), first);
        assert_eq!(fixture.usage(), before);
        // A caller hash cannot qualify another result as the settled parent.
        let mut changed = args;
        changed.output = changed.output.with_file_name("wrong-hash-plan.json");
        changed.result_sha256 = "f".repeat(64);
        assert!(crate::mission_campaign::learn(changed.clone()).is_err());
        assert!(!changed.output.exists());
        assert_eq!(fixture.usage(), before);
    }

    #[test]
    fn historical_parent_root_auth_accepts_expired_grants_but_rejects_signature_tamper() {
        use alpha_domain::campaign_control::{
            sign_campaign_root_grant, verify_campaign_root_grant, CampaignExecutionScope,
            CampaignFamilyPolicyV1, CampaignRootBudgetV1, CampaignRootGrantV1, ROOT_GRANT_SCHEMA,
        };
        use chrono::{Duration, Utc};
        use ed25519_dalek::SigningKey;
        use std::collections::BTreeSet;

        let now = Utc::now();
        let key = SigningKey::from_bytes(&[61; 32]);
        let grant = CampaignRootGrantV1 {
            schema_version: ROOT_GRANT_SCHEMA.into(),
            root_id: "expired-parent-root".into(),
            family: CampaignFamilyPolicyV1 {
                family_id: "expired-parent-family".into(),
                definition_sha256: "a".repeat(64),
                max_trials: 100,
            },
            execution_scope: CampaignExecutionScope::PreHoldout,
            execution: alpha_domain::campaign_control::CampaignExecutionBindingV1 {
                campaign_inputs_sha256: "b".repeat(64),
                evaluation_protocol_sha256: "c".repeat(64),
                evaluation_views: alpha_domain::campaign_control::CampaignEvaluationViewsV1 {
                    search_view_sha256: "d".repeat(64),
                    selection_view_sha256: "e".repeat(64),
                    selection_feedback:
                        alpha_domain::campaign_control::CampaignSelectionFeedbackV1::IndependentSelectionWithheld,
                },
                source_revision: "f".repeat(40),
                runner_image: format!("registry/runner@sha256:{}", "1".repeat(64)),
                controller_image: format!("registry/controller@sha256:{}", "2".repeat(64)),
                job_cpu_millis: 1,
                job_memory_mib: 1,
                accelerator: alpha_domain::research_accelerator::ResearchAcceleratorV1::Cpu,
            },
            allowed_policy_revision_ids: BTreeSet::from([format!(
                "cex-search-policy-{}",
                "3".repeat(64)
            )]),
            max_follow_ups: 1,
            budget: CampaignRootBudgetV1 {
                max_trials: 100,
                max_job_attempts: 1,
                max_job_seconds: 1,
                max_llm_tokens: 0,
            },
            valid_from: now - Duration::hours(2),
            expires_at: now - Duration::hours(1),
        };
        let signed = sign_campaign_root_grant(grant, "expired-operator".into(), &key).unwrap();
        let trusted =
            std::collections::BTreeMap::from([("expired-operator".into(), key.verifying_key())]);
        assert!(verify_campaign_root_grant(
            &signed,
            &trusted,
            signed.grant.expires_at - Duration::seconds(1),
        )
        .is_ok());
        let mut tampered = signed.clone();
        tampered.signature_hex = "00".into();
        assert!(verify_campaign_root_grant(
            &tampered,
            &trusted,
            tampered.grant.expires_at - Duration::seconds(1),
        )
        .is_err());
    }

    #[test]
    fn target_admission_accepts_distinct_study_member_and_rejects_parent_root_substitution() {
        use crate::mission_render::{
            CexCampaignFailureClassV1, CexCampaignLearningDirectiveV1, CexCampaignPositionPolicyV1,
            CexCampaignResearchDeltaV1, CexCampaignResearchEvidenceSignatureV2,
            CexCampaignResearchParentV1, CexCampaignSearchPolicyRevisionV1,
        };
        use alpha_domain::campaign_control::{
            CampaignAttemptOutcomeV1, CampaignAttemptSettlementV1,
        };
        use alpha_domain::campaign_horizon::{
            CampaignLabelHorizonV1, CampaignNextFamilyInputWindowV1, CampaignNextFamilyParentV1,
            CampaignNextFamilyProposalV1, CAMPAIGN_NEXT_FAMILY_PROPOSAL_SCHEMA_V1,
        };
        use alpha_store::campaign_ledger::CampaignDispatchSettlementV1;

        let fixture = AdmissionFixture::new();
        let mut parent_gate = fixture.open();
        parent_gate.prepare().unwrap();
        parent_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        parent_gate.claim().unwrap();
        parent_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        parent_gate.bind_job("parent-job").unwrap();
        parent_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        let parent_attempt = parent_gate.reservation.clone();
        drop(parent_gate);
        let mut parent_settlement = admission::Admission::open_for_settlement(
            &fixture.control,
            &fixture.validated,
            &fixture.manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        parent_settlement
            .settle(&CampaignDispatchSettlementV1 {
                completion_provenance: None,
                job_uid: "parent-job".into(),
                pod_uid: "parent-pod".into(),
                settlement: CampaignAttemptSettlementV1 {
                    operation_id: parent_attempt.operation_id().unwrap(),
                    reservation_sha256: parent_attempt.content_hash().unwrap(),
                    evidence_sha256: "b".repeat(64),
                    outcome: CampaignAttemptOutcomeV1::NoCandidate,
                    consumed_trials: Some(20),
                },
            })
            .unwrap();
        parent_settlement
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        drop(parent_settlement);

        let control = admission::read_control(&fixture.control).unwrap();
        let store = alpha_store::AlphaStore::open(&control.ledger_path).unwrap();
        let signed_root: alpha_domain::campaign_control::SignedCampaignRootGrantV1 =
            admission::read_json(&control.signed_root_grant_path).unwrap();
        let signed_study = store
            .campaign_study_grant("dispatch-study-budget")
            .unwrap()
            .unwrap();
        let target_member = signed_study
            .grant
            .members
            .iter()
            .find(|member| member.family_id == "dispatch-target")
            .unwrap();
        let parent_family_receipt = store
            .campaign_family_receipts(&parent_attempt.family_id)
            .unwrap()
            .into_iter()
            .find(|receipt| {
                matches!(
                    &receipt.receipt.event,
                    alpha_store::campaign_ledger::CampaignLedgerEventV1::DispatchSettled {
                        evidence
                    } if evidence.settlement.evidence_sha256 == "b".repeat(64)
                )
            })
            .unwrap();
        let snapshot = store
            .campaign_study_snapshot("dispatch-study-budget")
            .unwrap();
        let study_settlement = snapshot
            .receipts
            .iter()
            .find(|receipt| {
                matches!(
                    &receipt.receipt.event,
                    alpha_store::campaign_ledger::CampaignStudyLedgerEventV1::AttemptSettled {
                        family_id, ..
                    } if family_id == &parent_attempt.family_id
                )
            })
            .unwrap();
        let parent = CampaignNextFamilyParentV1 {
            campaign_id: parent_attempt.campaign_id.clone(),
            family_id: parent_attempt.family_id.clone(),
            root_grant_sha256: signed_root.content_sha256.clone(),
            request_sha256: parent_attempt.request_sha256.clone(),
            campaign_inputs_sha256: parent_attempt.execution.campaign_inputs_sha256.clone(),
            campaign_result_sha256: "b".repeat(64),
            family_settlement_receipt_sha256: parent_family_receipt.content_sha256.clone(),
            study_settlement_receipt_sha256: study_settlement.content_sha256.clone(),
            study_snapshot_sha256: admission::study_prefix_identity(
                &snapshot,
                &study_settlement.content_sha256,
            )
            .unwrap(),
            terminal_job_uid: "parent-job".into(),
            terminal_pod_uid: "parent-pod".into(),
        };
        let materialization: Value =
            serde_json::from_slice(&std::fs::read(&fixture.inputs.materialization_path).unwrap())
                .unwrap();
        let segments = materialization["source_segments"].as_array().unwrap();
        let target_window = CampaignNextFamilyInputWindowV1 {
            mission_id: materialization["mission_id"].as_str().unwrap().into(),
            output_prefix: "target".into(),
            start_received_at_ns: segments
                .iter()
                .filter_map(|segment| segment["start_received_at_ns"].as_u64())
                .min()
                .unwrap(),
            end_received_at_ns: segments
                .iter()
                .filter_map(|segment| segment["end_received_at_ns"].as_u64())
                .max()
                .unwrap(),
            bucket_ms: materialization["bucket_ms"].as_u64().unwrap(),
            top_depth: materialization["top_depth"].as_u64().unwrap() as usize,
        };
        let canonical_plan = fixture.validated.submission.request.research_plan.clone();
        let research_parent = CexCampaignResearchParentV1 {
            campaign_id: parent.campaign_id.clone(),
            request_sha256: parent.request_sha256.clone(),
            campaign_result_sha256: parent.campaign_result_sha256.clone(),
        };
        let target_revision = CexCampaignSearchPolicyRevisionV1::new_typed(
            Some(canonical_plan.search_policy_revision.revision_id.clone()),
            CexCampaignPositionPolicyV1::PredictionIdentity,
            CexCampaignResearchDeltaV1::canonical(),
        )
        .unwrap();
        let directive = CexCampaignLearningDirectiveV1::new(
            &research_parent,
            CexCampaignFailureClassV1::NoTradesAfterCosts,
            canonical_plan.search_policy_revision.revision_id.clone(),
            target_revision.revision_id.clone(),
        )
        .unwrap();
        let mut plan = canonical_plan.clone();
        plan.generation = 1;
        plan.search_policy_revision = target_revision;
        plan.attempted_search_policy_revision_ids = vec![
            canonical_plan.search_policy_revision.revision_id.clone(),
            directive.search_policy_revision_id.clone(),
        ];
        plan.parent_evidence_signature = Some(
            CexCampaignResearchEvidenceSignatureV2::new(
                parent.campaign_inputs_sha256.clone(),
                canonical_plan.search_policy_revision.revision_id.clone(),
                "1".repeat(64),
                "2".repeat(64),
                "3".repeat(64),
            )
            .unwrap(),
        );
        plan.parent = Some(research_parent);
        plan.learning_directive = Some(directive);
        plan.label_horizon = Some(CampaignLabelHorizonV1::canonical());
        plan.validate().unwrap();
        let horizon = plan.label_horizon.clone().unwrap();
        let proposal = CampaignNextFamilyProposalV1 {
            schema_version: CAMPAIGN_NEXT_FAMILY_PROPOSAL_SCHEMA_V1.into(),
            study_id: "dispatch-study-budget".into(),
            study_grant_sha256: signed_study.content_sha256.clone(),
            parent,
            target_family_id: target_member.family_id.clone(),
            target_root_grant_sha256: target_member.root_grant_sha256.clone(),
            target_member_sha256: target_member.content_hash().unwrap(),
            target_execution: target_member.execution.clone(),
            target_horizon_sha256: horizon.content_hash().unwrap(),
            target_horizon: horizon,
            target_window: target_window.clone(),
            target_research_plan_sha256: plan.content_hash().unwrap(),
        };
        proposal.validate().unwrap();
        let mut target_submission = fixture.validated.submission.clone();
        target_submission.request.research_plan = plan.clone();
        target_submission.request.study_proposal = Some(proposal.clone());
        let previous_target_campaign_id = target_submission.request.campaign_id.clone();
        target_submission.request.campaign_id =
            crate::mission_campaign::expected_campaign_id(&target_submission.request).unwrap();
        for round in &mut target_submission.request.rounds {
            round.mission_put_url = round.mission_put_url.replace(
                &previous_target_campaign_id,
                &target_submission.request.campaign_id,
            );
            round.mission_readback_url = round.mission_readback_url.replace(
                &previous_target_campaign_id,
                &target_submission.request.campaign_id,
            );
            round.result_put_url = round.result_put_url.replace(
                &previous_target_campaign_id,
                &target_submission.request.campaign_id,
            );
            round.result_readback_url = round.result_readback_url.replace(
                &previous_target_campaign_id,
                &target_submission.request.campaign_id,
            );
        }
        target_submission.request.campaign_result_put_url =
            target_submission.request.campaign_result_put_url.replace(
                &previous_target_campaign_id,
                &target_submission.request.campaign_id,
            );
        target_submission.request.campaign_result_readback_url = target_submission
            .request
            .campaign_result_readback_url
            .replace(
                &previous_target_campaign_id,
                &target_submission.request.campaign_id,
            );
        let target_validated = validate_submission(target_submission).unwrap();
        let target_manifest = render_manifest(&target_validated, "monday-research").unwrap();
        let mut target_control: Value =
            serde_json::from_slice(&std::fs::read(&fixture.control).unwrap()).unwrap();
        target_control["signed_root_grant_path"] = json!("target-grant.json");
        target_control["approval_id"] = json!("dispatch-target-approval");
        target_control["campaign_inputs_path"] = json!("campaign-inputs.json");
        let target_control_path = fixture.inputs._root.path().join("target-control.json");
        std::fs::write(
            &target_control_path,
            serde_json::to_vec(&target_control).unwrap(),
        )
        .unwrap();

        let target_parent_validated =
            validate_submission(fixture.validated.submission.clone()).unwrap();
        let target_parent_manifest =
            render_manifest(&target_parent_validated, "monday-research").unwrap();
        let mut target_parent_gate = admission::Admission::open(
            &target_control_path,
            &target_parent_validated,
            &target_parent_manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        target_parent_gate.prepare().unwrap();
        target_parent_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        target_parent_gate.claim().unwrap();
        target_parent_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        target_parent_gate.bind_job("target-parent-job").unwrap();
        target_parent_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        drop(target_parent_gate);
        let mut target_parent_settlement = admission::Admission::open_for_settlement(
            &target_control_path,
            &target_parent_validated,
            &target_parent_manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        target_parent_settlement
            .settle(&CampaignDispatchSettlementV1 {
                completion_provenance: None,
                job_uid: "target-parent-job".into(),
                pod_uid: "target-parent-pod".into(),
                settlement: CampaignAttemptSettlementV1 {
                    operation_id: target_parent_settlement.reservation.operation_id().unwrap(),
                    reservation_sha256: target_parent_settlement
                        .reservation
                        .content_hash()
                        .unwrap(),
                    evidence_sha256: "b".repeat(64),
                    outcome: CampaignAttemptOutcomeV1::NoCandidate,
                    consumed_trials: Some(20),
                },
            })
            .unwrap();
        target_parent_settlement
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        drop(target_parent_settlement);

        let previous_target_campaign_id = fixture.validated.submission.request.campaign_id;
        let target_campaign_id = target_validated.submission.request.campaign_id.clone();
        for access in target_control["receipt_access"]
            .as_object_mut()
            .unwrap()
            .values_mut()
        {
            for field in ["put_url", "readback_url"] {
                if let Some(url) = access[field].as_str() {
                    access[field] =
                        json!(url.replace(&previous_target_campaign_id, &target_campaign_id));
                }
            }
        }
        std::fs::write(
            &target_control_path,
            serde_json::to_vec(&target_control).unwrap(),
        )
        .unwrap();

        let mut out_of_bounds_submission = target_validated.submission.clone();
        out_of_bounds_submission
            .request
            .study_proposal
            .as_mut()
            .unwrap()
            .target_window
            .end_received_at_ns = target_window.end_received_at_ns.saturating_sub(1);
        out_of_bounds_submission.request.campaign_id =
            crate::mission_campaign::expected_campaign_id(&out_of_bounds_submission.request)
                .unwrap();
        let out_of_bounds_validated = validate_submission(out_of_bounds_submission).unwrap();
        let out_of_bounds_manifest =
            render_manifest(&out_of_bounds_validated, "monday-research").unwrap();
        assert!(admission::Admission::open(
            &target_control_path,
            &out_of_bounds_validated,
            &out_of_bounds_manifest,
            "research-context",
            "monday-research",
        )
        .is_err());

        let mut target_gate = admission::Admission::open(
            &target_control_path,
            &target_validated,
            &target_manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        target_gate.prepare().unwrap();
        target_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        target_gate.claim().unwrap();
        target_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        target_gate.bind_job("target-job").unwrap();
        target_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        drop(target_gate);
        let mut target_settlement = admission::Admission::open_for_settlement(
            &target_control_path,
            &target_validated,
            &target_manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        target_settlement
            .settle(&CampaignDispatchSettlementV1 {
                completion_provenance: None,
                job_uid: "target-job".into(),
                pod_uid: "target-pod".into(),
                settlement: CampaignAttemptSettlementV1 {
                    operation_id: target_settlement.reservation.operation_id().unwrap(),
                    reservation_sha256: target_settlement.reservation.content_hash().unwrap(),
                    evidence_sha256: "c".repeat(64),
                    outcome: CampaignAttemptOutcomeV1::NoCandidate,
                    consumed_trials: Some(20),
                },
            })
            .unwrap();
        target_settlement
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        drop(target_settlement);

        let tampered_control_path = fixture
            .inputs
            ._root
            .path()
            .join("tampered-target-control.json");
        let mut tampered_control = target_control.clone();
        tampered_control["campaign_inputs_path"] = json!("tampered-inputs.json");
        std::fs::write(
            &tampered_control_path,
            serde_json::to_vec(&tampered_control).unwrap(),
        )
        .unwrap();
        assert!(admission::Admission::open(
            &tampered_control_path,
            &target_validated,
            &target_manifest,
            "research-context",
            "monday-research",
        )
        .is_err());

        let mut tampered_submission = target_validated.submission.clone();
        tampered_submission
            .request
            .study_proposal
            .as_mut()
            .unwrap()
            .parent
            .root_grant_sha256 = target_member.root_grant_sha256.clone();
        let tampered_validated = validate_submission(tampered_submission).unwrap();
        let tampered_manifest = render_manifest(&tampered_validated, "monday-research").unwrap();
        assert!(admission::Admission::open(
            &target_control_path,
            &tampered_validated,
            &tampered_manifest,
            "research-context",
            "monday-research",
        )
        .is_err());
    }

    #[test]
    fn dispatch_receipt_transport_failure_and_wrong_object_do_not_acknowledge_or_start() {
        let fixture = AdmissionFixture::new();
        let mut gate = fixture.open();
        gate.prepare().unwrap();
        assert!(gate
            .publish_receipts_with(|_, _| anyhow::bail!("lost readback response"))
            .is_err());
        assert!(gate.claim().is_err());
        drop(gate);
        let mut control: Value =
            serde_json::from_slice(&std::fs::read(&fixture.control).unwrap()).unwrap();
        let first = control["receipt_access"]
            .as_object_mut()
            .unwrap()
            .values_mut()
            .next()
            .unwrap();
        first["readback_url"] =
            json!("https://other.oss-ap-northeast-1-internal.aliyuncs.com/receipt.json");
        std::fs::write(&fixture.control, serde_json::to_vec(&control).unwrap()).unwrap();
        let mut gate = fixture.open();
        let mut transferred = false;
        assert!(gate
            .publish_receipts_with(|_, bytes| {
                transferred = true;
                Ok(bytes.to_vec())
            })
            .is_err());
        assert!(
            !transferred,
            "foreign bucket/key must fail before any transport"
        );
        assert!(gate.claim().is_err());
    }

    #[test]
    fn study_receipt_publication_requires_exact_control_mapping() {
        let fixture = AdmissionFixture::new();
        let mut gate = fixture.open();
        gate.prepare().unwrap();
        let study_key = "research/campaign-ledger/study-id=dispatch-study-budget/sequence=00000000000000000001/receipt.json";
        let mut control: Value =
            serde_json::from_slice(&std::fs::read(&fixture.control).unwrap()).unwrap();
        control["receipt_access"]
            .as_object_mut()
            .unwrap()
            .remove(study_key)
            .expect("fixture must provide Study registration access");
        std::fs::write(&fixture.control, serde_json::to_vec(&control).unwrap()).unwrap();
        drop(gate);
        let mut gate = fixture.open();
        let mut transferred = 0;
        let error = gate
            .publish_receipts_with(|_, bytes| {
                transferred += 1;
                Ok(bytes.to_vec())
            })
            .expect_err("missing Study receipt access must retain the reservation");
        assert!(error.to_string().contains("Study receipt access"));
        assert_eq!(transferred, 3, "family receipts are published first");
        assert!(gate.claim().is_err());

        let fixture = AdmissionFixture::new();
        let mut gate = fixture.open();
        gate.prepare().unwrap();
        let mut control: Value =
            serde_json::from_slice(&std::fs::read(&fixture.control).unwrap()).unwrap();
        control["receipt_access"][study_key]["readback_url"] =
            json!("https://other.oss-ap-northeast-1-internal.aliyuncs.com/receipt.json");
        std::fs::write(&fixture.control, serde_json::to_vec(&control).unwrap()).unwrap();
        drop(gate);
        let mut gate = fixture.open();
        let mut transferred = 0;
        let error = gate
            .publish_receipts_with(|_, bytes| {
                transferred += 1;
                Ok(bytes.to_vec())
            })
            .expect_err("Study receipt URL drift must retain the reservation");
        assert!(error.to_string().contains("Campaign receipt URL"));
        assert_eq!(
            transferred, 3,
            "foreign Study URL is rejected before transport"
        );
        assert!(gate.claim().is_err());
    }

    #[test]
    fn propose_next_family_with_target_research_plan_admits_fresh_root_study_member() {
        use crate::mission_render::{
            CexCampaignFailureClassV1, CexCampaignLearningDirectiveV1, CexCampaignPositionPolicyV1,
            CexCampaignResearchDeltaV1, CexCampaignResearchEvidenceSignatureV2,
            CexCampaignResearchParentV1, CexCampaignResearchPlanV1,
            CexCampaignSearchPolicyRevisionV1,
        };
        use alpha_domain::campaign_control::{
            sign_campaign_root_grant, verify_campaign_root_grant, CampaignAttemptOutcomeV1,
            CampaignAttemptSettlementV1, CampaignExecutionScope, CampaignFamilyPolicyV1,
            CampaignRootBudgetV1, CampaignRootGrantV1, ROOT_GRANT_SCHEMA,
        };
        use alpha_domain::campaign_horizon::{
            CampaignLabelHorizonV1, CampaignNextFamilyProposalV1,
        };
        use alpha_domain::campaign_study::{
            sign_campaign_study_grant, verify_campaign_study_grant, CampaignStudyBudgetV1,
            CampaignStudyGrantV1, CampaignStudyMemberV1, STUDY_GRANT_SCHEMA,
        };
        use alpha_store::{
            campaign_ledger::CampaignDispatchSettlementV1, AlphaStore, ApprovalRecord,
        };
        use chrono::{Duration as ChronoDuration, TimeDelta, Utc};
        use ed25519_dalek::SigningKey;
        use std::collections::{BTreeMap, BTreeSet};

        const TEST_OSS_ROOT: &str =
            "https://monday-test.oss-ap-northeast-1-internal.aliyuncs.com/research";

        let now = Utc::now();
        let workspace = tempfile::tempdir().unwrap();
        let work = workspace.path();
        let controller_image = format!("registry/controller@sha256:{}", "e".repeat(64));
        let producer_image = format!("registry/producer@sha256:{}", "2".repeat(64));

        // 1. Build real 5s parent inputs (without H2 OFI) and real 30s H2 target inputs.
        let parent_fixture = crate::mission_render::tests::Fixture::canonical();
        let mut parent_rows =
            crate::mission_render::tests::read_feature_rows(&parent_fixture.feature_path);
        for row in &mut parent_rows {
            row.label = 0.0;
        }
        crate::mission_render::tests::rewrite_feature_rows(
            &parent_fixture.feature_path,
            &parent_rows,
        );
        crate::mission_campaign::test_support::rebind_materialization_feature_artifact(
            &parent_fixture.materialization_path,
            &parent_fixture.feature_path,
        );

        let target_fixture = crate::mission_render::tests::Fixture::new(25_470);
        let mut target_rows =
            crate::mission_render::tests::read_feature_rows(&target_fixture.feature_path);
        // Shift event clocks back by 25s so 30s labels stay <= original ingestion_time <= Utc::now().
        let shift = ChronoDuration::seconds(25);
        for row in &mut target_rows {
            row.event_time -= shift;
            row.feature_available_time -= shift;
            row.label_available_time = row.event_time + ChronoDuration::seconds(30);
            row.label = 0.0;
            row.features.insert("cont_ofi_lag60s".into(), 1.25);
        }
        crate::mission_render::tests::rewrite_feature_rows(
            &target_fixture.feature_path,
            &target_rows,
        );
        let first_event_time = target_rows.first().unwrap().event_time;
        let last_event_time = target_rows.last().unwrap().event_time;
        let first_available_at = first_event_time - ChronoDuration::seconds(1);
        let last_available_at = last_event_time + ChronoDuration::seconds(30);
        let target_source_start_ns =
            u64::try_from(first_available_at.timestamp_nanos_opt().unwrap()).unwrap();
        let mut target_mat_json: Value =
            serde_json::from_slice(&std::fs::read(&target_fixture.materialization_path).unwrap())
                .unwrap();
        target_mat_json["label_horizon_buckets"] = json!(30);
        target_mat_json["first_event_time"] = json!(first_event_time);
        target_mat_json["last_event_time"] = json!(last_event_time);
        target_mat_json["source_segments"][0]["start_received_at_ns"] =
            json!(target_source_start_ns);
        target_mat_json["snapshot"]["label_horizon_buckets"] = json!(30);
        target_mat_json["snapshot"]["first_event_time"] = json!(first_event_time);
        target_mat_json["snapshot"]["last_event_time"] = json!(last_event_time);
        target_mat_json["snapshot"]["source_segments"][0]["start_received_at_ns"] =
            json!(target_source_start_ns);
        target_mat_json["snapshot"]["instrument_rules"]["available_at"] = json!(first_available_at);
        target_mat_json["snapshot"]["instrument_rules"]["valid_through"] = json!(last_available_at);
        target_mat_json["snapshot"]["series"][0]["first_event_time"] = json!(first_event_time);
        target_mat_json["snapshot"]["series"][0]["last_event_time"] = json!(last_event_time);
        target_mat_json["snapshot"]["series"][0]["instrument_rules_coverage"]
            ["first_available_at"] = json!(first_available_at);
        target_mat_json["snapshot"]["series"][0]["instrument_rules_coverage"]
            ["last_available_at"] = json!(last_available_at);
        std::fs::write(
            &target_fixture.materialization_path,
            serde_json::to_vec_pretty(&target_mat_json).unwrap(),
        )
        .unwrap();
        crate::mission_campaign::test_support::rebind_materialization_feature_artifact(
            &target_fixture.materialization_path,
            &target_fixture.feature_path,
        );

        let write_receipt =
            |dir: &std::path::Path,
             prefix: &str,
             run_id: &str,
             fixture: &crate::mission_render::tests::Fixture| {
                let mat: Value =
                    serde_json::from_slice(&std::fs::read(&fixture.materialization_path).unwrap())
                        .unwrap();
                let feature_rel = "features.jsonl";
                let mat_rel = "materialization.json";
                std::fs::copy(&fixture.feature_path, dir.join(feature_rel)).unwrap();
                std::fs::copy(&fixture.materialization_path, dir.join(mat_rel)).unwrap();
                let (replay_path, replay_manifest_path) =
                    crate::mission_campaign::test_support::write_campaign_replay_fixture(
                        dir,
                        &dir.join(feature_rel),
                        &dir.join(mat_rel),
                        false,
                    );
                let replay_rel = replay_path
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string();
                let replay_manifest_rel = replay_manifest_path
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string();
                let item = |rel: &str| {
                    json!({
                        "relative_path": rel,
                        "object_url": format!("{TEST_OSS_ROOT}/{prefix}/{rel}"),
                        "sha256": hft_research_artifacts::sha256_file(&dir.join(rel)).unwrap(),
                    })
                };
                let receipt_path = dir.join("campaign-inputs.json");
                let receipt = json!({
                    "schema_version": "monday.cex_campaign_inputs.v1",
                    "run_id": run_id,
                    "source_revision": crate::cli::BUILD_SOURCE_REVISION,
                    "image_ref": producer_image,
                    "mission_id": mat["mission_id"],
                    "market": "usdm",
                    "symbol": "BTCUSDT",
                    "output_prefix": prefix,
                    "output_object_base_url": TEST_OSS_ROOT,
                    "readback_scope": "same-mounted-ossfs-prefix",
                    "feature": item(feature_rel),
                    "materialization": item(mat_rel),
                    "replay_artifact": item(&replay_rel),
                    "replay_manifest": item(&replay_manifest_rel),
                });
                std::fs::write(&receipt_path, serde_json::to_vec_pretty(&receipt).unwrap())
                    .unwrap();
                (
                    receipt_path.clone(),
                    hft_research_artifacts::sha256_file(&receipt_path).unwrap(),
                    mat,
                )
            };

        let executor_image = format!("registry/research-runner@sha256:{}", "1".repeat(64));
        let campaign_root = format!("{TEST_OSS_ROOT}/campaigns");
        let preparation_ledger = work.join("preparation.duckdb");
        drop(AlphaStore::open(&preparation_ledger).unwrap());

        let parent_input_root = work.join("parent-inputs");
        let target_input_root = work.join("target-inputs");
        std::fs::create_dir_all(&parent_input_root).unwrap();
        std::fs::create_dir_all(&target_input_root).unwrap();
        let (parent_raw_receipt_path, _parent_raw_sha, parent_mat) = write_receipt(
            &parent_input_root,
            "runs/parent",
            "study-parent-run",
            &parent_fixture,
        );
        let (target_raw_receipt_path, target_raw_sha, target_mat) = write_receipt(
            &target_input_root,
            "runs/target",
            "study-target-run",
            &target_fixture,
        );

        let horizon_5s = CampaignLabelHorizonV1::canonical();
        let horizon_30s = CampaignLabelHorizonV1::new(30, 1_000, 60, 30).unwrap();

        let mut parent_plan = CexCampaignResearchPlanV1::canonical();
        parent_plan.label_horizon = Some(horizon_5s.clone());
        parent_plan.validate().unwrap();
        let parent_plan_path = work.join("parent-plan.json");
        hft_research_artifacts::write_json_atomic(&parent_plan_path, &parent_plan).unwrap();

        let mut target_h2_plan = CexCampaignResearchPlanV1::h2();
        target_h2_plan.label_horizon = Some(horizon_30s.clone());
        target_h2_plan.holding = Some(hft_research_manifest::model::HorizonHoldingPolicyV1 {
            horizon_millis: 30_000,
        });
        target_h2_plan.supervised_model_scope = alpha_domain::CexSupervisedModelScopeV1::RidgeOnly;
        target_h2_plan.validate().unwrap();
        let target_plan_input_path = work.join("target-h2-30s-plan.json");
        hft_research_artifacts::write_json_atomic(&target_plan_input_path, &target_h2_plan)
            .unwrap();

        let sign_and_finalize =
            |freeze_path: &std::path::Path, input_root: &std::path::Path, tag: &str| {
                let frozen_json: Value =
                    serde_json::from_slice(&std::fs::read(freeze_path).unwrap()).unwrap();
                let mut signed = frozen_json["canonical_request"].clone();
                if let Some(prepared) = signed
                    .get_mut("prepared_inputs")
                    .and_then(Value::as_object_mut)
                {
                    if let Some(url) = prepared
                        .get("collection_url")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                    {
                        prepared.insert("collection_url".into(), json!(format!("{url}?sig=1")));
                    }
                    if let Some(blocks) = prepared
                        .get_mut("block_urls")
                        .and_then(Value::as_object_mut)
                    {
                        for value in blocks.values_mut() {
                            let url = value.as_str().unwrap().to_string();
                            *value = json!(format!("{url}?sig=1"));
                        }
                    }
                }
                for field in [
                    "holdout_claim_put_url",
                    "holdout_claim_readback_url",
                    "campaign_result_put_url",
                    "campaign_result_readback_url",
                ] {
                    let url = signed[field].as_str().unwrap().to_string();
                    signed[field] = json!(format!("{url}?sig=1"));
                }
                for round in signed["rounds"].as_array_mut().unwrap() {
                    for field in [
                        "mission_put_url",
                        "mission_readback_url",
                        "result_put_url",
                        "result_readback_url",
                    ] {
                        let url = round[field].as_str().unwrap().to_string();
                        round[field] = json!(format!("{url}?sig=1"));
                    }
                }
                let signed_request_path = work.join(format!("{tag}-signed-request.json"));
                let request_out = work.join(format!("{tag}-request.json"));
                let submission_out = work.join(format!("{tag}-submission.json"));
                let signed_req: crate::mission_campaign::CampaignRequest =
                    serde_json::from_value(signed).unwrap();
                std::fs::write(
                    &signed_request_path,
                    serialize_request(&signed_req).unwrap(),
                )
                .unwrap();
                crate::mission_campaign::test_support::finalize_with_local_prepared_readback(
                    crate::cli::CampaignFinalizeArgs {
                        freeze: freeze_path.to_path_buf(),
                        signed_request: signed_request_path,
                        attempt_id: format!("attempt-{tag}"),
                        image: executor_image.clone(),
                        request_out,
                        submission_out: submission_out.clone(),
                    },
                    input_root,
                )
                .unwrap();
                let submission = load_submission(&submission_out).unwrap();
                (submission_out, validate_submission(submission).unwrap())
            };

        // 1b. Run the real canonical campaign-freeze preparation for parent and target families.
        let parent_freeze_path = work.join("parent-prepared-freeze.json");
        crate::mission_campaign::freeze(crate::cli::CampaignFreezeArgs {
            stage_authority: None,
            preparation_ledger: Some(preparation_ledger.clone()),
            reuse: None,
            reuse_sha256: None,
            final_evaluation_control: None,
            campaign_inputs: parent_raw_receipt_path.clone(),
            input_root: parent_input_root.clone(),
            source_revision: crate::cli::BUILD_SOURCE_REVISION.into(),
            image: executor_image.clone(),
            campaign_root: campaign_root.clone(),
            seeds: vec![7, 11],
            research_plan: Some(parent_plan_path.clone()),
            study_proposal: None,
            output: parent_freeze_path.clone(),
        })
        .unwrap();
        let parent_frozen_json: Value =
            serde_json::from_slice(&std::fs::read(&parent_freeze_path).unwrap()).unwrap();
        let parent_inputs_sha = parent_frozen_json["campaign_inputs_sha256"]
            .as_str()
            .unwrap()
            .to_string();
        let parent_receipt_path =
            parent_input_root.join(format!("native-prepared/{parent_inputs_sha}.inputs.json"));
        let (parent_submission_path, parent_validated) =
            sign_and_finalize(&parent_freeze_path, &parent_input_root, "parent");
        let parent_manifest = render_manifest(&parent_validated, "monday-research").unwrap();
        let parent_inspection = admission::reconstruct_binding(
            &parent_validated,
            &parent_manifest,
            &parent_input_root.join("materialization.json"),
            &controller_image,
            0,
        )
        .unwrap();

        let target_prepared_freeze_path = work.join("target-prepared-freeze.json");
        crate::mission_campaign::freeze(crate::cli::CampaignFreezeArgs {
            stage_authority: None,
            preparation_ledger: Some(preparation_ledger.clone()),
            reuse: None,
            reuse_sha256: None,
            final_evaluation_control: None,
            campaign_inputs: target_raw_receipt_path.clone(),
            input_root: target_input_root.clone(),
            source_revision: crate::cli::BUILD_SOURCE_REVISION.into(),
            image: executor_image.clone(),
            campaign_root: campaign_root.clone(),
            seeds: vec![7, 11],
            research_plan: Some(target_plan_input_path.clone()),
            study_proposal: None,
            output: target_prepared_freeze_path.clone(),
        })
        .unwrap();
        let target_prepared_freeze_sha =
            hft_research_artifacts::sha256_file(&target_prepared_freeze_path).unwrap();
        let target_frozen_json: Value =
            serde_json::from_slice(&std::fs::read(&target_prepared_freeze_path).unwrap()).unwrap();
        let target_inputs_sha = target_frozen_json["campaign_inputs_sha256"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(target_inputs_sha, target_raw_sha);
        let target_receipt_path =
            target_input_root.join(format!("native-prepared/{target_inputs_sha}.inputs.json"));
        let target_probe_validated = validate_submission(MissionDispatchSubmission {
            attempt_id: "attempt-target-probe".into(),
            image: executor_image.clone(),
            request: serde_json::from_value(target_frozen_json["canonical_request"].clone())
                .unwrap(),
        })
        .unwrap();
        let target_probe_manifest =
            render_manifest(&target_probe_validated, "monday-research").unwrap();
        let target_inspection = admission::reconstruct_binding(
            &target_probe_validated,
            &target_probe_manifest,
            &target_input_root.join("materialization.json"),
            &controller_image,
            0,
        )
        .unwrap();

        let sign_root = |root_id: &str,
                         family_id: &str,
                         def_nibble: &str,
                         max_trials: u64,
                         max_follow_ups: u8,
                         execution: alpha_domain::campaign_control::CampaignExecutionBindingV1,
                         policy_id: String,
                         key_id: &str,
                         seed: u8| {
            let key = SigningKey::from_bytes(&[seed; 32]);
            let grant = CampaignRootGrantV1 {
                schema_version: ROOT_GRANT_SCHEMA.into(),
                root_id: root_id.into(),
                family: CampaignFamilyPolicyV1 {
                    family_id: family_id.into(),
                    definition_sha256: def_nibble.repeat(64),
                    max_trials,
                },
                execution_scope: CampaignExecutionScope::PreHoldout,
                execution,
                allowed_policy_revision_ids: BTreeSet::from([policy_id]),
                max_follow_ups,
                budget: CampaignRootBudgetV1 {
                    max_trials,
                    max_job_attempts: 2,
                    max_job_seconds: 100_000,
                    max_llm_tokens: 0,
                },
                valid_from: now - TimeDelta::minutes(1),
                expires_at: now + TimeDelta::hours(24),
            };
            let signed = sign_campaign_root_grant(grant, key_id.into(), &key).unwrap();
            (signed, key)
        };

        let (signed_parent, parent_key) = sign_root(
            "root-parent",
            "study-parent-5s",
            "a",
            1_000,
            0,
            parent_inspection.execution.clone(),
            parent_inspection.policy_revision_id.clone(),
            "parent-op",
            31,
        );
        let (signed_target, target_key) = sign_root(
            "root-target-30s",
            "study-target-h2-30s",
            "b",
            1_000,
            0,
            target_inspection.execution.clone(),
            target_inspection.policy_revision_id.clone(),
            "target-op",
            32,
        );
        let (signed_same_input, same_input_key) = sign_root(
            "root-same-input",
            "study-same-input-5s",
            "c",
            1_000,
            0,
            parent_inspection.execution.clone(),
            parent_inspection.policy_revision_id.clone(),
            "same-op",
            33,
        );
        let (signed_tiny, tiny_key) = sign_root(
            "root-tiny",
            "study-tiny-budget-30s",
            "d",
            10,
            0,
            target_inspection.execution.clone(),
            target_inspection.policy_revision_id.clone(),
            "tiny-op",
            34,
        );
        let mut raw_target_execution = target_inspection.execution.clone();
        raw_target_execution.campaign_inputs_sha256 = target_raw_sha.clone();
        let (signed_raw_target, raw_target_key) = sign_root(
            "root-raw-target",
            "study-raw-target-30s",
            "e",
            1_000,
            0,
            raw_target_execution,
            target_inspection.policy_revision_id.clone(),
            "raw-op",
            36,
        );

        let keys_path = work.join("keys.json");
        std::fs::write(
            &keys_path,
            serde_json::to_vec(&json!({
                "parent-op": hex::encode(parent_key.verifying_key().as_bytes()),
                "target-op": hex::encode(target_key.verifying_key().as_bytes()),
                "same-op": hex::encode(same_input_key.verifying_key().as_bytes()),
                "tiny-op": hex::encode(tiny_key.verifying_key().as_bytes()),
                "raw-op": hex::encode(raw_target_key.verifying_key().as_bytes()),
            }))
            .unwrap(),
        )
        .unwrap();
        let parent_grant_path = work.join("parent-grant.json");
        let target_grant_path = work.join("target-grant.json");
        std::fs::write(
            &parent_grant_path,
            serde_json::to_vec(&signed_parent).unwrap(),
        )
        .unwrap();
        std::fs::write(
            &target_grant_path,
            serde_json::to_vec(&signed_target).unwrap(),
        )
        .unwrap();

        let ledger_path = work.join("ledger.duckdb");
        let mut store = AlphaStore::open(&ledger_path).unwrap();
        let register_root = |store: &mut AlphaStore,
                             signed: &alpha_domain::campaign_control::SignedCampaignRootGrantV1,
                             key: &SigningKey,
                             approval_id: &str| {
            let approval = ApprovalRecord {
                approval_id: approval_id.into(),
                approval_class: "campaign_root".into(),
                subject_id: signed.grant.root_id.clone(),
                payload: json!({
                    "grant_sha256": signed.content_sha256,
                    "family_id": signed.grant.family.family_id,
                }),
                signer_id: Some(signed.key_id.clone()),
                valid_from: Some(signed.grant.valid_from),
                expires_at: Some(signed.grant.expires_at),
                revoked_at: None,
                revoked_by: None,
                revocation_reason: None,
                created_at: signed.grant.valid_from,
            };
            store.record_approval(&approval).unwrap();
            let verified = verify_campaign_root_grant(
                signed,
                &BTreeMap::from([(signed.key_id.clone(), key.verifying_key())]),
                now,
            )
            .unwrap();
            store
                .register_campaign_root(&verified, approval_id, now)
                .unwrap();
        };
        register_root(&mut store, &signed_parent, &parent_key, "approval-parent");
        register_root(&mut store, &signed_target, &target_key, "approval-target");
        register_root(
            &mut store,
            &signed_same_input,
            &same_input_key,
            "approval-same-input",
        );
        register_root(&mut store, &signed_tiny, &tiny_key, "approval-tiny");
        register_root(
            &mut store,
            &signed_raw_target,
            &raw_target_key,
            "approval-raw-target",
        );

        let study_id = "outer-loop-study".to_string();
        let horizon_5s_sha = horizon_5s.content_hash().unwrap();
        let horizon_30s_sha = horizon_30s.content_hash().unwrap();
        let member_for = |signed: &alpha_domain::campaign_control::SignedCampaignRootGrantV1,
                          h_sha: &str| {
            CampaignStudyMemberV1 {
                family_id: signed.grant.family.family_id.clone(),
                root_grant_sha256: signed.content_sha256.clone(),
                family_definition_sha256: signed.grant.family.definition_sha256.clone(),
                family_max_trials: signed.grant.family.max_trials,
                execution_scope: signed.grant.execution_scope.clone(),
                execution: signed.grant.execution.clone(),
                label_horizon_sha256: h_sha.into(),
            }
        };
        let study_grant = CampaignStudyGrantV1 {
            schema_version: STUDY_GRANT_SCHEMA.into(),
            study_id: study_id.clone(),
            members: vec![
                member_for(&signed_parent, &horizon_5s_sha),
                member_for(&signed_target, &horizon_30s_sha),
                member_for(&signed_same_input, &horizon_5s_sha),
                member_for(&signed_tiny, &horizon_30s_sha),
                member_for(&signed_raw_target, &horizon_30s_sha),
            ],
            budget: CampaignStudyBudgetV1 {
                max_trials: 2_000,
                max_job_attempts: 4,
                max_job_seconds: 200_000,
                max_llm_tokens: 0,
            },
            valid_from: signed_parent.grant.valid_from,
            expires_at: signed_parent.grant.expires_at,
        };
        let study_key = SigningKey::from_bytes(&[35; 32]);
        let signed_study =
            sign_campaign_study_grant(study_grant, "study-op".into(), &study_key).unwrap();
        let verified_study = verify_campaign_study_grant(
            &signed_study,
            &BTreeMap::from([("study-op".into(), study_key.verifying_key())]),
            now,
        )
        .unwrap();
        let study_approval = ApprovalRecord {
            approval_id: "approval-study".into(),
            approval_class: "campaign_study".into(),
            subject_id: study_id.clone(),
            payload: json!({
                "grant_sha256": verified_study.content_sha256(),
                "study_id": study_id,
            }),
            signer_id: Some("study-op".into()),
            valid_from: Some(signed_parent.grant.valid_from),
            expires_at: Some(signed_parent.grant.expires_at),
            revoked_at: None,
            revoked_by: None,
            revocation_reason: None,
            created_at: signed_parent.grant.valid_from,
        };
        store.record_approval(&study_approval).unwrap();
        store
            .register_campaign_study(&verified_study, "approval-study", now)
            .unwrap();
        drop(store);

        let origin = reqwest::Url::parse(
            &parent_validated
                .submission
                .request
                .campaign_result_readback_url,
        )
        .unwrap()
        .origin()
        .ascii_serialization();
        let mut receipt_access = serde_json::Map::new();
        for sequence in 1..=16 {
            for prefix in [
                "family-id=study-parent-5s",
                "family-id=study-target-h2-30s",
                "study-id=outer-loop-study",
            ] {
                let key = format!(
                    "research/campaign-ledger/{prefix}/sequence={sequence:020}/receipt.json"
                );
                let url = format!("{origin}/{key}?signature=fixture-only");
                receipt_access.insert(key, json!({"put_url": url, "readback_url": url}));
            }
        }

        let parent_control_path = work.join("parent-control.json");
        std::fs::write(
            &parent_control_path,
            serde_json::to_vec(&json!({
                "schema_version": "monday.campaign_dispatch_control.v1",
                "ledger_path": ledger_path,
                "signed_root_grant_path": parent_grant_path,
                "trusted_keys_path": keys_path,
                "materialization_path": parent_input_root.join("materialization.json"),
                "approval_id": "approval-parent",
                "controller_image": controller_image,
                "attempt_ordinal": 0,
                "receipt_access": receipt_access,
            }))
            .unwrap(),
        )
        .unwrap();
        let parent_controlled_manifest = render_controlled_manifest(
            &parent_validated,
            "monday-research",
            &admission::read_control(&parent_control_path).unwrap(),
        )
        .unwrap();

        // 2. Run and settle parent with an empty Factor Bank negative result.
        let parent_result_bytes =
            crate::mission_campaign::test_support::empty_factor_bank_negative_result_bytes(
                &parent_validated.submission.request,
            );
        let parent_result_sha = hex::encode(Sha256::digest(&parent_result_bytes));
        let parent_result_path = work.join("parent-result.json");
        let parent_settlement_path = work.join("parent-settlement.json");
        std::fs::write(&parent_result_path, &parent_result_bytes).unwrap();

        let mut parent_gate = admission::Admission::open(
            &parent_control_path,
            &parent_validated,
            &parent_controlled_manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        parent_gate.prepare().unwrap();
        parent_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        parent_gate.claim().unwrap();
        parent_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        parent_gate.bind_job("parent-job-uid").unwrap();
        parent_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        let parent_reservation = parent_gate.reservation.clone();
        drop(parent_gate);

        let mut parent_settlement = admission::Admission::open_for_settlement(
            &parent_control_path,
            &parent_validated,
            &parent_controlled_manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        let parent_operation_id = parent_reservation.operation_id().unwrap();
        parent_settlement
            .settle(&CampaignDispatchSettlementV1 {
                completion_provenance: None,
                job_uid: "parent-job-uid".into(),
                pod_uid: "parent-pod-uid".into(),
                settlement: CampaignAttemptSettlementV1 {
                    operation_id: parent_operation_id.clone(),
                    reservation_sha256: parent_reservation.content_hash().unwrap(),
                    evidence_sha256: parent_result_sha.clone(),
                    outcome: CampaignAttemptOutcomeV1::NoCandidate,
                    consumed_trials: Some(44),
                },
            })
            .unwrap();
        parent_settlement
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        drop(parent_settlement);
        hft_research_artifacts::write_json_atomic(
            &parent_settlement_path,
            &json!({
                "status": "settled",
                "operation_id": parent_operation_id,
                "request_sha256": parent_validated.request_sha256,
                "campaign_result_sha256": parent_result_sha,
                "job_uid": "parent-job-uid",
                "pod_uid": "parent-pod-uid",
            }),
        )
        .unwrap();

        let horizon_5s_path = work.join("horizon-5s.json");
        let horizon_30s_path = work.join("horizon-30s.json");
        hft_research_artifacts::write_json_atomic(&horizon_5s_path, &horizon_5s).unwrap();
        hft_research_artifacts::write_json_atomic(&horizon_30s_path, &horizon_30s).unwrap();

        let window_bounds = |mat: &Value| {
            let segments = mat["source_segments"].as_array().unwrap();
            let start = segments
                .iter()
                .filter_map(|s| s["start_received_at_ns"].as_u64())
                .min()
                .unwrap();
            let end = segments
                .iter()
                .filter_map(|s| s["end_received_at_ns"].as_u64())
                .max()
                .unwrap();
            (mat["mission_id"].as_str().unwrap().to_string(), start, end)
        };
        let (target_mission_id, target_start_ns, target_end_ns) = window_bounds(&target_mat);
        let (parent_mission_id, parent_start_ns, parent_end_ns) = window_bounds(&parent_mat);

        let base_args = |tag: &str| crate::cli::CampaignStudyProposeArgs {
            parent_submission: parent_submission_path.clone(),
            parent_result: parent_result_path.clone(),
            parent_settlement: parent_settlement_path.clone(),
            parent_control: parent_control_path.clone(),
            study_id: study_id.clone(),
            target_family_id: Some("study-target-h2-30s".into()),
            target_horizon: Some(horizon_30s_path.clone()),
            target_research_plan: None,
            target_campaign_inputs: Some(target_receipt_path.clone()),
            target_input_root: Some(target_input_root.clone()),
            target_seed: 7,
            target_start_received_at_ns: Some(target_start_ns),
            target_end_received_at_ns: Some(target_end_ns),
            target_mission_id: Some(target_mission_id.clone()),
            target_output_prefix: Some("runs/target".into()),
            target_bucket_ms: Some(1_000),
            target_top_depth: 5,
            parent_namespace: "monday-research".into(),
            output: work.join(format!("{tag}-proposal.json")),
            research_plan_output: work.join(format!("{tag}-plan.json")),
        };

        // 3a. Omitting --target-research-plan still fails on empty Factor Bank parents.
        assert!(crate::mission_campaign::propose_next_family(base_args("legacy-fail")).is_err());

        // 3b. Non-root (generation 1) plan passed to --target-research-plan yields needs_authority.
        let non_root_path = work.join("non-root-plan.json");
        let research_parent = CexCampaignResearchParentV1 {
            campaign_id: parent_validated.submission.request.campaign_id.clone(),
            request_sha256: parent_validated.request_sha256.clone(),
            campaign_result_sha256: parent_result_sha.clone(),
        };
        let child_rev = CexCampaignSearchPolicyRevisionV1::new_typed(
            Some(parent_plan.search_policy_revision.revision_id.clone()),
            CexCampaignPositionPolicyV1::PredictionIdentity,
            CexCampaignResearchDeltaV1::canonical(),
        )
        .unwrap();
        let directive = CexCampaignLearningDirectiveV1::new(
            &research_parent,
            CexCampaignFailureClassV1::NoTradesAfterCosts,
            parent_plan.search_policy_revision.revision_id.clone(),
            child_rev.revision_id.clone(),
        )
        .unwrap();
        let mut non_root_plan = parent_plan.clone();
        non_root_plan.generation = 1;
        non_root_plan.search_policy_revision = child_rev;
        non_root_plan.attempted_search_policy_revision_ids = vec![
            parent_plan.search_policy_revision.revision_id.clone(),
            directive.search_policy_revision_id.clone(),
        ];
        non_root_plan.parent_evidence_signature = Some(
            CexCampaignResearchEvidenceSignatureV2::new(
                parent_inputs_sha.clone(),
                parent_plan.search_policy_revision.revision_id.clone(),
                "1".repeat(64),
                "2".repeat(64),
                "3".repeat(64),
            )
            .unwrap(),
        );
        non_root_plan.parent = Some(research_parent);
        non_root_plan.learning_directive = Some(directive);
        non_root_plan.label_horizon = Some(horizon_30s.clone());
        non_root_plan.validate().unwrap();
        hft_research_artifacts::write_json_atomic(&non_root_path, &non_root_plan).unwrap();

        let mut args_non_root = base_args("non-root");
        args_non_root.target_research_plan = Some(non_root_path);
        crate::mission_campaign::propose_next_family(args_non_root.clone()).unwrap();
        let report: Value = serde_json::from_slice(
            &std::fs::read(args_non_root.output.with_extension("report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(report["status"], "needs_authority");
        assert_eq!(
            report["reason"],
            "target_research_plan_must_be_fresh_root_plan"
        );
        assert!(!args_non_root.output.exists());

        // 3c. Horizon mismatch yields needs_authority.
        let mut args_wrong_horizon = base_args("wrong-horizon");
        args_wrong_horizon.target_research_plan = Some(parent_plan_path.clone());
        crate::mission_campaign::propose_next_family(args_wrong_horizon.clone()).unwrap();
        let report: Value = serde_json::from_slice(
            &std::fs::read(args_wrong_horizon.output.with_extension("report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(report["status"], "needs_authority");
        assert_eq!(report["reason"], "target_research_plan_horizon_mismatch");

        // 3d. Holding horizon mismatch yields needs_authority.
        let mut wrong_holding_plan = target_h2_plan.clone();
        wrong_holding_plan.holding.as_mut().unwrap().horizon_millis = 5_000;
        let wrong_holding_path = work.join("wrong-holding-plan.json");
        hft_research_artifacts::write_json_atomic(&wrong_holding_path, &wrong_holding_plan)
            .unwrap();
        let mut args_wrong_holding = base_args("wrong-holding");
        args_wrong_holding.target_research_plan = Some(wrong_holding_path);
        crate::mission_campaign::propose_next_family(args_wrong_holding.clone()).unwrap();
        let report: Value = serde_json::from_slice(
            &std::fs::read(args_wrong_holding.output.with_extension("report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(report["status"], "needs_authority");
        assert_eq!(
            report["reason"],
            "target_research_plan_holding_horizon_mismatch"
        );

        // 3e. Unchanged plan on the same inputs yields needs_authority.
        let mut args_unchanged = base_args("unchanged");
        args_unchanged.target_family_id = Some("study-same-input-5s".into());
        args_unchanged.target_horizon = Some(horizon_5s_path.clone());
        args_unchanged.target_research_plan = Some(parent_plan_path);
        args_unchanged.target_campaign_inputs = Some(parent_receipt_path.clone());
        args_unchanged.target_input_root = Some(parent_input_root.clone());
        args_unchanged.target_start_received_at_ns = Some(parent_start_ns);
        args_unchanged.target_end_received_at_ns = Some(parent_end_ns);
        args_unchanged.target_mission_id = Some(parent_mission_id.clone());
        args_unchanged.target_output_prefix = Some("runs/parent".into());
        crate::mission_campaign::propose_next_family(args_unchanged.clone()).unwrap();
        let report: Value = serde_json::from_slice(
            &std::fs::read(args_unchanged.output.with_extension("report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(report["status"], "needs_authority");
        assert_eq!(
            report["reason"],
            "target_research_plan_unchanged_from_parent"
        );

        // 3f. H2 plan against materialization missing cont_ofi_lag60s yields needs_authority.
        let mut h2_5s_plan = CexCampaignResearchPlanV1::h2();
        h2_5s_plan.label_horizon = Some(horizon_5s.clone());
        let h2_5s_path = work.join("h2-5s-plan.json");
        hft_research_artifacts::write_json_atomic(&h2_5s_path, &h2_5s_plan).unwrap();
        let mut args_missing_h2 = args_unchanged.clone();
        args_missing_h2.output = work.join("missing-h2-proposal.json");
        args_missing_h2.research_plan_output = work.join("missing-h2-plan.json");
        args_missing_h2.target_research_plan = Some(h2_5s_path);
        crate::mission_campaign::propose_next_family(args_missing_h2.clone()).unwrap();
        let report: Value = serde_json::from_slice(
            &std::fs::read(args_missing_h2.output.with_extension("report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(report["status"], "needs_authority");
        assert!(report["reason"]
            .as_str()
            .unwrap()
            .contains("cont_ofi_lag60s"));

        // 3g. Plan exceeding Study member trial ceiling yields needs_authority.
        let mut args_tiny = base_args("tiny");
        args_tiny.target_family_id = Some("study-tiny-budget-30s".into());
        args_tiny.target_research_plan = Some(target_plan_input_path.clone());
        crate::mission_campaign::propose_next_family(args_tiny.clone()).unwrap();
        let report: Value = serde_json::from_slice(
            &std::fs::read(args_tiny.output.with_extension("report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(report["status"], "needs_authority");
        assert!(report["reason"].as_str().unwrap().contains("trial ceiling"));

        // 3h. Unprepared raw receipt yields needs_authority (canonical freeze requires prepared inputs).
        let mut args_raw = base_args("raw-receipt");
        args_raw.target_family_id = Some("study-raw-target-30s".into());
        args_raw.target_research_plan = Some(target_plan_input_path.clone());
        args_raw.target_campaign_inputs = Some(target_raw_receipt_path.clone());
        crate::mission_campaign::propose_next_family(args_raw.clone()).unwrap();
        let report: Value = serde_json::from_slice(
            &std::fs::read(args_raw.output.with_extension("report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(report["status"], "needs_authority");
        assert!(report["reason"]
            .as_str()
            .unwrap()
            .contains("prepared native receipt"));

        // 4. Valid fresh root 30s H2 holding plan produces a ready proposal and is idempotent.
        let mut args_ready = base_args("ready");
        args_ready.target_research_plan = Some(target_plan_input_path);
        crate::mission_campaign::propose_next_family(args_ready.clone()).unwrap();
        let emitted_proposal_bytes = std::fs::read(&args_ready.output).unwrap();
        let emitted_plan_bytes = std::fs::read(&args_ready.research_plan_output).unwrap();
        let ready_report: Value = serde_json::from_slice(
            &std::fs::read(args_ready.output.with_extension("report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(ready_report["status"], "ready");
        crate::mission_campaign::propose_next_family(args_ready.clone()).unwrap();
        assert_eq!(
            std::fs::read(&args_ready.output).unwrap(),
            emitted_proposal_bytes
        );
        assert_eq!(
            std::fs::read(&args_ready.research_plan_output).unwrap(),
            emitted_plan_bytes
        );

        let proposal: CampaignNextFamilyProposalV1 =
            serde_json::from_slice(&emitted_proposal_bytes).unwrap();
        let emitted_plan: CexCampaignResearchPlanV1 =
            serde_json::from_slice(&emitted_plan_bytes).unwrap();
        assert_eq!(emitted_plan.generation, 0);
        assert!(emitted_plan.parent.is_none());
        assert_eq!(proposal.target_family_id, "study-target-h2-30s");

        // 5. Real canonical campaign-freeze --study-proposal requires --reuse against the
        //    authenticated prepared freeze and attaches the proposal offline without raw mount.
        let target_freeze_direct = work.join("target-freeze-direct.json");
        let direct_err = crate::mission_campaign::freeze(crate::cli::CampaignFreezeArgs {
            stage_authority: None,
            preparation_ledger: Some(preparation_ledger.clone()),
            reuse: None,
            reuse_sha256: None,
            final_evaluation_control: None,
            campaign_inputs: target_raw_receipt_path.clone(),
            input_root: target_input_root.clone(),
            source_revision: crate::cli::BUILD_SOURCE_REVISION.into(),
            image: executor_image.clone(),
            campaign_root: campaign_root.clone(),
            seeds: vec![7, 11],
            research_plan: Some(args_ready.research_plan_output.clone()),
            study_proposal: Some(args_ready.output.clone()),
            output: target_freeze_direct,
        })
        .unwrap_err();
        assert!(direct_err.to_string().contains("--reuse"));

        // Move target_input_root offline to prove --reuse attaches --study-proposal without raw mount.
        let target_input_root_offline = work.join("target-inputs-offline");
        std::fs::rename(&target_input_root, &target_input_root_offline).unwrap();
        let target_raw_receipt_offline = target_input_root_offline.join("campaign-inputs.json");
        let target_freeze_reused = work.join("target-freeze-reused.json");
        let reuse_args = crate::cli::CampaignFreezeArgs {
            stage_authority: None,
            preparation_ledger: Some(preparation_ledger.clone()),
            reuse: Some(target_prepared_freeze_path.clone()),
            reuse_sha256: Some(target_prepared_freeze_sha.clone()),
            final_evaluation_control: None,
            campaign_inputs: target_raw_receipt_offline.clone(),
            input_root: target_input_root.clone(),
            source_revision: crate::cli::BUILD_SOURCE_REVISION.into(),
            image: executor_image.clone(),
            campaign_root: campaign_root.clone(),
            seeds: vec![7, 11],
            research_plan: Some(args_ready.research_plan_output.clone()),
            study_proposal: Some(args_ready.output.clone()),
            output: target_freeze_reused.clone(),
        };
        crate::mission_campaign::freeze(reuse_args.clone()).unwrap();
        let target_freeze_reused_bytes = std::fs::read(&target_freeze_reused).unwrap();
        let target_freeze_reused_sha =
            hft_research_artifacts::sha256_file(&target_freeze_reused).unwrap();

        // Reusing the already-attached freeze with the same --study-proposal is idempotent.
        let target_freeze_reused_again = work.join("target-freeze-reused-again.json");
        let mut idempotent_reuse = reuse_args.clone();
        idempotent_reuse.reuse = Some(target_freeze_reused.clone());
        idempotent_reuse.reuse_sha256 = Some(target_freeze_reused_sha.clone());
        idempotent_reuse.output = target_freeze_reused_again.clone();
        crate::mission_campaign::freeze(idempotent_reuse).unwrap();
        assert_eq!(
            std::fs::read(&target_freeze_reused_again).unwrap(),
            target_freeze_reused_bytes
        );

        // Fail-closed --reuse guards: refuse in-place overwrite, changed plan, and stripping proposal.
        let mut overwrite_reuse = reuse_args.clone();
        overwrite_reuse.output = target_prepared_freeze_path.clone();
        assert!(crate::mission_campaign::freeze(overwrite_reuse).is_err());

        let mut modified_plan = emitted_plan.clone();
        modified_plan.hypothesis.push_str(" Drift.");
        let modified_plan_path = work.join("modified-target-plan.json");
        hft_research_artifacts::write_json_atomic(&modified_plan_path, &modified_plan).unwrap();
        let mut drifted_reuse = reuse_args.clone();
        drifted_reuse.research_plan = Some(modified_plan_path);
        drifted_reuse.output = work.join("target-freeze-drifted.json");
        assert!(crate::mission_campaign::freeze(drifted_reuse).is_err());

        let mut stripped_proposal_reuse = reuse_args;
        stripped_proposal_reuse.reuse = Some(target_freeze_reused.clone());
        stripped_proposal_reuse.reuse_sha256 = Some(target_freeze_reused_sha);
        stripped_proposal_reuse.study_proposal = None;
        stripped_proposal_reuse.output = work.join("target-freeze-stripped.json");
        assert!(crate::mission_campaign::freeze(stripped_proposal_reuse).is_err());

        std::fs::rename(&target_input_root_offline, &target_input_root).unwrap();

        // 6. Real canonical campaign-finalize -> mission dispatch admission on the brand-new
        //    target family (max_follow_ups == 0, generation == 0, zero prior attempts).
        let (_target_submission_path, target_validated) =
            sign_and_finalize(&target_freeze_reused, &target_input_root, "target-handoff");
        assert_eq!(
            target_validated.submission.request.research_plan.generation,
            0
        );
        assert_eq!(
            target_validated.submission.request.study_proposal.as_ref(),
            Some(&proposal)
        );
        let target_control_path = work.join("target-control.json");
        std::fs::write(
            &target_control_path,
            serde_json::to_vec(&json!({
                "schema_version": "monday.campaign_dispatch_control.v1",
                "ledger_path": ledger_path,
                "signed_root_grant_path": target_grant_path,
                "trusted_keys_path": keys_path,
                "campaign_inputs_path": target_receipt_path,
                "materialization_path": target_input_root.join("materialization.json"),
                "approval_id": "approval-target",
                "controller_image": controller_image,
                "attempt_ordinal": 0,
                "receipt_access": receipt_access,
            }))
            .unwrap(),
        )
        .unwrap();
        let target_manifest = render_controlled_manifest(
            &target_validated,
            "monday-research",
            &admission::read_control(&target_control_path).unwrap(),
        )
        .unwrap();
        let mut target_gate = admission::Admission::open(
            &target_control_path,
            &target_validated,
            &target_manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        assert_eq!(target_gate.reservation.generation, 0);
        assert!(target_gate.reservation.parent_result_sha256.is_none());
        target_gate.prepare().unwrap();
        target_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        target_gate.claim().unwrap();
        target_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        target_gate.bind_job("target-job-uid").unwrap();
        target_gate
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
        let target_reservation = target_gate.reservation.clone();
        drop(target_gate);

        let mut target_settlement = admission::Admission::open_for_settlement(
            &target_control_path,
            &target_validated,
            &target_manifest,
            "research-context",
            "monday-research",
        )
        .unwrap();
        target_settlement
            .settle(&CampaignDispatchSettlementV1 {
                completion_provenance: None,
                job_uid: "target-job-uid".into(),
                pod_uid: "target-pod-uid".into(),
                settlement: CampaignAttemptSettlementV1 {
                    operation_id: target_reservation.operation_id().unwrap(),
                    reservation_sha256: target_reservation.content_hash().unwrap(),
                    evidence_sha256: "c".repeat(64),
                    outcome: CampaignAttemptOutcomeV1::NoCandidate,
                    consumed_trials: Some(46),
                },
            })
            .unwrap();
        target_settlement
            .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
            .unwrap();
    }

    #[test]
    fn study_next_family_rejects_non_negative_parent_outcome() {
        use alpha_domain::campaign_control::{
            CampaignAttemptOutcomeV1, CampaignAttemptSettlementV1,
        };
        use alpha_domain::campaign_horizon::{
            CampaignLabelHorizonV1, CampaignNextFamilyInputWindowV1, CampaignNextFamilyParentV1,
            CampaignNextFamilyProposalV1, CAMPAIGN_NEXT_FAMILY_PROPOSAL_SCHEMA_V1,
        };
        use alpha_store::campaign_ledger::CampaignDispatchSettlementV1;

        for outcome in [
            CampaignAttemptOutcomeV1::Failed,
            CampaignAttemptOutcomeV1::SelectedPreHoldout,
        ] {
            let fixture = AdmissionFixture::new();
            let dir = fixture.control.parent().unwrap();
            let submission_path = dir.join("submission.json");
            let result_path = dir.join("result.json");
            let settlement_path = dir.join("settlement.json");
            let result_bytes = br#"{"terminal":"non-negative"}"#;
            let result_sha = hex::encode(Sha256::digest(result_bytes));
            hft_research_artifacts::write_json_atomic(
                &submission_path,
                &fixture.validated.submission,
            )
            .unwrap();
            std::fs::write(&result_path, result_bytes).unwrap();

            let mut gate = fixture.open();
            gate.prepare().unwrap();
            gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
                .unwrap();
            gate.claim().unwrap();
            gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
                .unwrap();
            gate.bind_job("job-uid").unwrap();
            gate.publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
                .unwrap();
            let reservation = gate.reservation.clone();
            drop(gate);

            let operation_id = reservation.operation_id().unwrap();
            let mut settlement_gate = admission::Admission::open_for_settlement(
                &fixture.control,
                &fixture.validated,
                &fixture.manifest,
                "research-context",
                "monday-research",
            )
            .unwrap();
            settlement_gate
                .settle(&CampaignDispatchSettlementV1 {
                    completion_provenance: None,
                    job_uid: "job-uid".into(),
                    pod_uid: "pod-uid".into(),
                    settlement: CampaignAttemptSettlementV1 {
                        operation_id: operation_id.clone(),
                        reservation_sha256: reservation.content_hash().unwrap(),
                        evidence_sha256: result_sha.clone(),
                        outcome: outcome.clone(),
                        consumed_trials: Some(if outcome == CampaignAttemptOutcomeV1::Failed {
                            reservation.declared_trials
                        } else {
                            20
                        }),
                    },
                })
                .unwrap();
            settlement_gate
                .publish_receipts_with(|_, bytes| Ok(bytes.to_vec()))
                .unwrap();
            drop(settlement_gate);

            hft_research_artifacts::write_json_atomic(
                &settlement_path,
                &json!({
                    "status": "settled",
                    "operation_id": operation_id,
                    "request_sha256": fixture.validated.request_sha256,
                    "campaign_result_sha256": result_sha,
                    "job_uid": "job-uid",
                    "pod_uid": "pod-uid",
                }),
            )
            .unwrap();

            let Err(err) = read_authenticated_campaign_parent(
                &fixture.control,
                &submission_path,
                &result_path,
                &settlement_path,
                "dispatch-study-budget",
                "monday-research",
            ) else {
                panic!("non-negative parent must be rejected");
            };
            assert!(err.to_string().contains("no-candidate"));

            let control = admission::read_control(&fixture.control).unwrap();
            let store = alpha_store::AlphaStore::open_read_only(&control.ledger_path).unwrap();
            let signed_root: alpha_domain::campaign_control::SignedCampaignRootGrantV1 =
                admission::read_json(&control.signed_root_grant_path).unwrap();
            let signed_study = store
                .campaign_study_grant("dispatch-study-budget")
                .unwrap()
                .unwrap();
            let family_receipt = store
                .campaign_family_receipts(&reservation.family_id)
                .unwrap()
                .into_iter()
                .find(|receipt| {
                    matches!(
                        &receipt.receipt.event,
                        alpha_store::campaign_ledger::CampaignLedgerEventV1::DispatchSettled {
                            evidence
                        } if evidence.settlement.evidence_sha256 == result_sha
                    )
                })
                .unwrap();
            let snapshot = store
                .campaign_study_snapshot("dispatch-study-budget")
                .unwrap();
            let study_receipt = snapshot
                .receipts
                .iter()
                .find(|receipt| {
                    matches!(
                        &receipt.receipt.event,
                        alpha_store::campaign_ledger::CampaignStudyLedgerEventV1::AttemptSettled {
                            family_id, ..
                        } if family_id == &reservation.family_id
                    )
                })
                .unwrap();
            let horizon = CampaignLabelHorizonV1::canonical();
            let proposal = CampaignNextFamilyProposalV1 {
                schema_version: CAMPAIGN_NEXT_FAMILY_PROPOSAL_SCHEMA_V1.into(),
                study_id: "dispatch-study-budget".into(),
                study_grant_sha256: signed_study.content_sha256.clone(),
                parent: CampaignNextFamilyParentV1 {
                    campaign_id: reservation.campaign_id.clone(),
                    family_id: reservation.family_id.clone(),
                    root_grant_sha256: signed_root.content_sha256.clone(),
                    request_sha256: reservation.request_sha256.clone(),
                    campaign_inputs_sha256: reservation.execution.campaign_inputs_sha256.clone(),
                    campaign_result_sha256: result_sha,
                    family_settlement_receipt_sha256: family_receipt.content_sha256.clone(),
                    study_settlement_receipt_sha256: study_receipt.content_sha256.clone(),
                    study_snapshot_sha256: admission::study_prefix_identity(
                        &snapshot,
                        &study_receipt.content_sha256,
                    )
                    .unwrap(),
                    terminal_job_uid: "job-uid".into(),
                    terminal_pod_uid: "pod-uid".into(),
                },
                target_family_id: "dispatch-target".into(),
                target_root_grant_sha256: "c".repeat(64),
                target_member_sha256: "d".repeat(64),
                target_execution: reservation.execution.clone(),
                target_horizon_sha256: horizon.content_hash().unwrap(),
                target_horizon: horizon,
                target_window: CampaignNextFamilyInputWindowV1 {
                    mission_id: "target-mission".into(),
                    output_prefix: "target".into(),
                    start_received_at_ns: 1,
                    end_received_at_ns: 2,
                    bucket_ms: 1_000,
                    top_depth: 5,
                },
                target_research_plan_sha256: "e".repeat(64),
            };
            assert!(admission::validate_parent_settlement_binding(
                &store,
                &signed_study,
                &proposal
            )
            .is_err());
        }
    }

    fn valid_submission() -> MissionDispatchSubmission {
        MissionDispatchSubmission {
            attempt_id: "attempt1".to_string(),
            image: "registry/research-runner@sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            request: valid_request_for_tests(),
        }
    }
}
