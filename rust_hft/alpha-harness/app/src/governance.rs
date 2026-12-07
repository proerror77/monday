use crate::cli::print_json;
use crate::cli::CandidateShowArgs;
use crate::cli::EnvelopeArgs;
use crate::cli::EvaluateArgs;
use crate::cli::FeedbackLogArgs;
use crate::cli::FeedbackPublicKeyArgs;
use crate::cli::FeedbackRecordArgs;
use crate::cli::JsonRecordArgs;
use crate::cli::MissionStatusArgs;
use crate::cli::PromoteArgs;
use crate::cli::RevokeApprovalArgs;
use crate::cli::SignDeploymentArgs;
use crate::data_mission;
use ::governance::attribution::{
    verify_runtime_attribution_event, SignedRuntimeAttributionEvent,
    VerifiedRuntimeAttributionEvent,
};
use ::governance::runtime_bundle::RuntimeOnnxModel as OnnxModelCandidate;
use ::governance::runtime_bundle::{RuntimeArtifact, RuntimeBundle};
use alpha_domain::canonical_json_hash;
use alpha_domain::CandidateArtifact;
use alpha_domain::IterationVerdict;
use alpha_domain::PromotionRecord;
use alpha_domain::SearchPolicyRevision;
use alpha_domain::StrategyBundle;
use alpha_domain::ONNX_SEALED_HOLDOUT_EVALUATOR_VERSION;
use alpha_domain::ONNX_WALK_FORWARD_EVALUATOR_VERSION;
use alpha_domain::SEALED_HOLDOUT_EVALUATOR_VERSION;
use alpha_engine::formula_evaluator::FormulaEvaluator;
use alpha_engine::formula_evaluator::WALK_FORWARD_EVALUATOR_VERSION;
use alpha_engine::CandidateEvaluation;
use alpha_store::AlphaStore;
use alpha_store::ApprovalRecord;
#[cfg(test)]
use alpha_store::EvaluationRecord;
use alpha_store::MissionLineage;
use alpha_store::RegistryRevision;
use alpha_store::StoreError;
use alpha_store::StoredCandidate;
use alpha_store::StoredEvaluation;
use anyhow::{bail, Context};
use chrono::{DateTime, Utc};
use ed25519_dalek::{SigningKey, VerifyingKey};
use governance::{deployment_scope_hash, sign_envelope, ApprovalClass, DeploymentEnvelope};
use hft_factor_dsl::validate_live_formula;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
#[cfg(test)]
use {
    alpha_domain::EngineKind, alpha_domain::MissionStatus, alpha_domain::ResearchIteration,
    alpha_domain::SearchBudgetUsage,
};

static NEXT_BUNDLE_STAGE_ID: AtomicU64 = AtomicU64::new(0);

pub fn candidate_list(args: MissionStatusArgs) -> anyhow::Result<()> {
    let store = AlphaStore::open(args.db)?;
    let lineage = store.mission_lineage(&args.mission_id)?;
    print_json(&serde_json::json!({
        "mission_id": args.mission_id,
        "candidates": lineage.candidates,
        "evaluations": lineage.evaluations,
    }))
}

pub fn candidate_show(args: CandidateShowArgs) -> anyhow::Result<()> {
    print_json(&candidate_show_report(&args)?)
}

pub(crate) fn candidate_show_report(args: &CandidateShowArgs) -> anyhow::Result<serde_json::Value> {
    let store = AlphaStore::open_read_only(&args.db)?;
    let lineage = store.mission_lineage(&args.mission_id)?;
    let candidate = lineage
        .candidates
        .iter()
        .find(|candidate| candidate.candidate_id == args.candidate_id)
        .with_context(|| {
            format!(
                "candidate {} does not belong to mission {}",
                args.candidate_id, args.mission_id
            )
        })?;
    let mut evaluations = Vec::new();
    for stored in lineage
        .evaluations
        .iter()
        .filter(|stored| stored.record.candidate_id == args.candidate_id)
    {
        evaluations.push(validated_evaluation_readback(stored)?);
    }
    let sealed_evaluation = canonical_sealed_evaluation_readback(&store, &lineage, candidate)?;
    Ok(serde_json::json!({
        "mission_id": args.mission_id,
        "candidate": candidate,
        "evaluations": evaluations,
        "sealed_evaluation": sealed_evaluation,
    }))
}

/// Validates a stored evaluation fail-closed, then renders the raw stored
/// payload so the report stays a direct readback of the record identified by
/// `content_hash` instead of a re-serialized typed view that would inject
/// defaults and drop unknown fields.
fn validated_evaluation_readback(stored: &StoredEvaluation) -> anyhow::Result<serde_json::Value> {
    let evaluation: CandidateEvaluation = serde_json::from_value(stored.record.payload.clone())
        .with_context(|| {
            format!(
                "evaluation {} payload is malformed",
                stored.record.evaluation_id
            )
        })?;
    evaluation
        .validate()
        .map_err(anyhow::Error::new)
        .with_context(|| {
            format!(
                "evaluation {} is not internally consistent evidence",
                stored.record.evaluation_id
            )
        })?;
    let (_, payload_protocol_hash) = evaluation
        .protocol_binding()
        .map_err(anyhow::Error::new)
        .with_context(|| {
            format!(
                "evaluation {} has no valid protocol binding",
                stored.record.evaluation_id
            )
        })?;
    if stored.record.evaluation_protocol_hash != payload_protocol_hash {
        bail!(
            "evaluation {} record protocol hash does not match its payload binding",
            stored.record.evaluation_id
        );
    }
    Ok(serde_json::json!({
        "evaluation_id": stored.record.evaluation_id,
        "content_hash": stored.content_hash,
        "dataset_manifest_id": stored.record.dataset_manifest_id,
        "evaluation_protocol_hash": stored.record.evaluation_protocol_hash,
        "created_at": stored.record.created_at,
        "evaluation": stored.record.payload,
    }))
}

/// Reads the canonical sealed-holdout evaluation registry revision for a
/// candidate, validating its identity and evidence fail-closed before
/// including it in the report. Returns `None` when the candidate has not been
/// sealed yet.
fn canonical_sealed_evaluation_readback(
    store: &AlphaStore,
    lineage: &MissionLineage,
    candidate: &StoredCandidate,
) -> anyhow::Result<Option<serde_json::Value>> {
    let evaluator_version = match &candidate.artifact {
        CandidateArtifact::Formula(_) | CandidateArtifact::CexFourStage(_) => {
            SEALED_HOLDOUT_EVALUATOR_VERSION
        }
        CandidateArtifact::OnnxModel(_) => ONNX_SEALED_HOLDOUT_EVALUATOR_VERSION,
        _ => return Ok(None),
    };
    let revision_id = sealed_evaluation_revision_id(&candidate.candidate_id, evaluator_version);
    let revision = match store.get_registry_revision(&revision_id) {
        Ok(revision) => revision,
        Err(StoreError::NotFound) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if revision.registry_kind != "sealed_evaluation" || revision.asset_id != candidate.candidate_id
    {
        bail!("sealed evaluation revision {revision_id} is not canonical for this candidate");
    }
    let payload = &revision.payload;
    let sealed_evaluation = payload
        .get("evaluation")
        .cloned()
        .context("sealed evaluation payload is incomplete")?;
    let evaluation: CandidateEvaluation = serde_json::from_value(sealed_evaluation)
        .with_context(|| format!("sealed evaluation revision {revision_id} is malformed"))?;
    evaluation
        .validate()
        .map_err(anyhow::Error::new)
        .with_context(|| {
            format!("sealed evaluation revision {revision_id} is not consistent evidence")
        })?;
    let (_, payload_protocol_hash) = evaluation
        .protocol_binding()
        .map_err(anyhow::Error::new)
        .with_context(|| {
            format!("sealed evaluation revision {revision_id} has no valid protocol binding")
        })?;
    let payload_field = |field: &str| payload.get(field).and_then(serde_json::Value::as_str);
    if evaluation.evaluator_version != evaluator_version
        || payload_field("evaluation_protocol_hash") != Some(payload_protocol_hash)
        || payload_field("mission_id") != Some(lineage.mission.mission_id.as_str())
        || payload_field("candidate_content_hash") != Some(candidate.content_hash.as_str())
        || payload_field("dataset_manifest_id")
            != Some(lineage.mission.dataset_manifest_id.as_str())
    {
        bail!("sealed evaluation revision {revision_id} does not match candidate identity");
    }
    Ok(Some(serde_json::json!({
        "revision_id": revision.revision_id,
        "registry_kind": revision.registry_kind,
        "asset_id": revision.asset_id,
        "created_at": revision.created_at,
        "payload": revision.payload,
    })))
}

#[cfg(test)]
fn validated_walk_forward_candidates_in_lineage(
    lineage: &MissionLineage,
) -> anyhow::Result<Vec<String>> {
    Ok(validated_walk_forward_evidence_in_lineage(lineage)?
        .into_iter()
        .map(|(candidate_id, _)| candidate_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect())
}

fn selected_walk_forward_candidate_in_lineage(
    lineage: &MissionLineage,
) -> anyhow::Result<Option<(String, String)>> {
    let evidence = validated_walk_forward_evidence_in_lineage(lineage)?;
    match evidence.as_slice() {
        [] => Ok(None),
        [selected] => Ok(Some(selected.clone())),
        _ => bail!("holdout evaluation requires exactly one canonical walk-forward candidate"),
    }
}

fn validated_walk_forward_evidence_in_lineage(
    lineage: &MissionLineage,
) -> anyhow::Result<Vec<(String, String)>> {
    let expected_config = FormulaEvaluator::for_mission(&lineage.mission)
        .map_err(anyhow::Error::msg)?
        .config_evidence()
        .map_err(anyhow::Error::msg)?;
    let mut candidates = Vec::new();
    for iteration in &lineage.iterations {
        if iteration.verdict != IterationVerdict::Keep {
            continue;
        }
        let (Some(candidate_id), Some(evaluation_id)) = (
            iteration.candidate_artifact_id.as_deref(),
            iteration.evaluation_artifact_id.as_deref(),
        ) else {
            continue;
        };
        let Some(stored) = lineage.evaluations.iter().find(|stored| {
            stored.record.evaluation_id == evaluation_id
                && stored.record.candidate_id == candidate_id
        }) else {
            continue;
        };
        let evaluator_version = stored
            .record
            .payload
            .get("evaluator_version")
            .and_then(serde_json::Value::as_str);
        if !matches!(
            evaluator_version,
            Some(WALK_FORWARD_EVALUATOR_VERSION | ONNX_WALK_FORWARD_EVALUATOR_VERSION)
        ) {
            continue;
        }
        let Some(candidate) = lineage
            .candidates
            .iter()
            .find(|candidate| candidate.candidate_id == candidate_id)
        else {
            continue;
        };
        if !matches!(
            (&candidate.artifact, evaluator_version),
            (
                CandidateArtifact::Formula(_),
                Some(WALK_FORWARD_EVALUATOR_VERSION)
            ) | (
                CandidateArtifact::OnnxModel(_),
                Some(ONNX_WALK_FORWARD_EVALUATOR_VERSION)
            )
        ) {
            continue;
        }
        if let CandidateArtifact::Formula(ast) = &candidate.artifact {
            if validate_live_formula(ast).is_err() {
                continue;
            }
        }
        let evaluation: CandidateEvaluation = serde_json::from_value(stored.record.payload.clone())
            .with_context(|| format!("walk-forward evaluation {evaluation_id} is malformed"))?;
        evaluation
            .validate()
            .map_err(anyhow::Error::new)
            .with_context(|| format!("walk-forward evaluation {evaluation_id} is invalid"))?;
        if evaluation.passed && evaluation.evaluator_config == expected_config {
            let (_, protocol_hash) = evaluation
                .protocol_binding()
                .map_err(anyhow::Error::new)
                .with_context(|| {
                    format!("walk-forward evaluation {evaluation_id} has no bound protocol")
                })?;
            if stored.record.dataset_manifest_id != lineage.mission.dataset_manifest_id.as_str()
                || stored.record.evaluation_protocol_hash != protocol_hash
            {
                continue;
            }
            candidates.push((candidate_id.to_string(), protocol_hash.to_string()));
        }
    }
    candidates.sort();
    candidates.dedup();
    Ok(candidates)
}

pub fn evaluate(args: EvaluateArgs) -> anyhow::Result<()> {
    print_json(&execute_evaluate(args)?)
}

pub(crate) fn execute_evaluate(args: EvaluateArgs) -> anyhow::Result<RegistryRevision> {
    let store = AlphaStore::open_read_only(&args.db)?;
    let lineage = store.mission_lineage(&args.mission_id)?;
    let manifest =
        data_mission::read_registered_research_dataset(&store, &args.dataset.dataset_manifest)?;
    if lineage.mission.dataset_manifest_id.as_str() != manifest.manifest_id() {
        bail!("mission dataset id does not match the supplied manifest");
    }
    let labels = manifest.evaluation_label_spec()?;
    let requested_protocol = args.dataset.validation.evaluation_protocol(&labels)?;
    let requested_protocol_hash = requested_protocol.content_hash()?;
    let Some((selected_candidate_id, selected_protocol_hash)) =
        selected_walk_forward_candidate_in_lineage(&lineage)?
    else {
        bail!("candidate lacks canonical walk-forward evidence for this evaluation protocol");
    };
    if selected_candidate_id != args.candidate_id
        || selected_protocol_hash != requested_protocol_hash
    {
        bail!("only the selected canonical walk-forward candidate can access holdout");
    }
    let candidate = lineage
        .candidates
        .iter()
        .find(|candidate| candidate.candidate_id == args.candidate_id)
        .context("candidate does not belong to mission")?;
    let iteration = lineage
        .iterations
        .iter()
        .find(|iteration| {
            iteration.candidate_artifact_id.as_deref() == Some(args.candidate_id.as_str())
        })
        .context("candidate iteration is missing")?;
    if iteration.verdict != IterationVerdict::Keep {
        bail!("only a candidate that passed walk-forward evaluation can access holdout");
    }
    if iteration.engine == alpha_domain::EngineKind::OfflineReinforcementLearning {
        bail!("offline RL candidates are lab search-policy output and cannot access holdout");
    }
    let expected_sealed_version = sealed_evaluator_version(&candidate.artifact)?;
    let revision_id = sealed_evaluation_revision_id(&args.candidate_id, expected_sealed_version);
    let existing = match store.get_registry_revision(&revision_id) {
        Ok(existing) => Some(existing),
        Err(StoreError::NotFound) => None,
        Err(error) => return Err(error.into()),
    };

    if let Some(existing) = existing {
        let existing_evaluation: CandidateEvaluation = serde_json::from_value(
            existing
                .payload
                .get("evaluation")
                .cloned()
                .context("existing sealed evaluation payload is incomplete")?,
        )
        .context("existing sealed evaluation is legacy or malformed")?;
        existing_evaluation
            .validate()
            .map_err(anyhow::Error::new)
            .context("existing sealed evaluation is invalid")?;
        let expected_config = FormulaEvaluator::for_mission(&lineage.mission)
            .map_err(anyhow::Error::msg)?
            .config_evidence()
            .map_err(anyhow::Error::msg)?;
        if existing.registry_kind != "sealed_evaluation"
            || existing.asset_id != candidate.candidate_id
            || existing
                .payload
                .get("mission_id")
                .and_then(serde_json::Value::as_str)
                != Some(args.mission_id.as_str())
            || existing
                .payload
                .get("candidate_content_hash")
                .and_then(serde_json::Value::as_str)
                != Some(candidate.content_hash.as_str())
            || existing
                .payload
                .get("dataset_manifest_id")
                .and_then(serde_json::Value::as_str)
                != Some(lineage.mission.dataset_manifest_id.as_str())
            || existing_evaluation.evaluator_version != expected_sealed_version
            || existing_evaluation.evaluator_config != expected_config
            || existing
                .payload
                .get("evaluation_protocol_hash")
                .and_then(serde_json::Value::as_str)
                != Some(requested_protocol_hash.as_str())
            || existing_evaluation
                .protocol_binding()
                .map(|(_, hash)| hash)
                .ok()
                != Some(requested_protocol_hash.as_str())
        {
            bail!("existing sealed evaluation is not canonical evidence for this protocol");
        }
        store.require_mission_evaluation_protocol(
            &lineage.mission.mission_id,
            &requested_protocol,
        )?;
        return Ok(existing);
    }

    bail!("public evaluate cannot read sealed holdout without the global create-once claim")
}

fn sealed_evaluator_version(artifact: &CandidateArtifact) -> anyhow::Result<&'static str> {
    match artifact {
        CandidateArtifact::Formula(ast) => {
            validate_live_formula(ast).map_err(anyhow::Error::new)?;
            Ok(SEALED_HOLDOUT_EVALUATOR_VERSION)
        }
        CandidateArtifact::OnnxModel(_) => Ok(ONNX_SEALED_HOLDOUT_EVALUATOR_VERSION),
        _ => bail!("candidate artifact has no governed sealed evaluator"),
    }
}

pub(crate) fn sealed_evaluation_revision_id(candidate_id: &str, evaluator_version: &str) -> String {
    format!("sealed-evaluation:{evaluator_version}:{candidate_id}")
}

fn verified_model_path(model: &OnnxModelCandidate, root: &Path) -> anyhow::Result<PathBuf> {
    let uri = model.artifact.uri.as_str();
    let relative = Path::new(uri);
    if uri.contains("://")
        || relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        bail!("ONNX artifact path must remain inside the model root");
    }
    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("failed to resolve model root {}", root.display()))?;
    let path = canonical_root
        .join(relative)
        .canonicalize()
        .with_context(|| format!("failed to resolve ONNX artifact {}", relative.display()))?;
    if !path.starts_with(&canonical_root) || !path.is_file() {
        bail!("ONNX artifact escapes the model root or is not a regular file");
    }
    let bytes = std::fs::read(&path)?;
    let checksum = hex::encode(Sha256::digest(&bytes));
    if bytes.len() as u64 != model.byte_len
        || model.artifact.checksum.as_deref() != Some(checksum.as_str())
    {
        bail!("ONNX artifact size or checksum does not match candidate metadata");
    }
    Ok(path)
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy research harness wall-clock boundary"
)]
pub fn promote(args: PromoteArgs) -> anyhow::Result<()> {
    let bundle_out = args.bundle_out.clone();
    let model_root = args.model_root.clone();
    let mut store = AlphaStore::open(&args.db)?;
    let lineage = store.mission_lineage(&args.mission_id)?;
    data_mission::require_promotable_research_dataset(
        &store,
        lineage.mission.dataset_manifest_id.as_str(),
    )?;
    let candidate = lineage
        .candidates
        .iter()
        .find(|candidate| candidate.candidate_id == args.candidate_id)
        .context("candidate does not belong to mission")?;
    let walk_forward_protocol_hashes = validated_walk_forward_evidence_in_lineage(&lineage)?
        .into_iter()
        .filter_map(|(candidate_id, protocol_hash)| {
            (candidate_id == args.candidate_id).then_some(protocol_hash)
        })
        .collect::<BTreeSet<_>>();
    let Some(walk_forward_protocol_hash) = walk_forward_protocol_hashes
        .iter()
        .next()
        .filter(|_| walk_forward_protocol_hashes.len() == 1)
    else {
        bail!("candidate lacks a unique canonical walk-forward protocol binding");
    };
    let expected_sealed_version = sealed_evaluator_version(&candidate.artifact)?;
    let sealed_id = sealed_evaluation_revision_id(&args.candidate_id, expected_sealed_version);
    let sealed = store.get_registry_revision(&sealed_id)?;
    let sealed_evaluation = sealed
        .payload
        .get("evaluation")
        .cloned()
        .context("sealed evaluation payload is incomplete")?;
    let evaluation: CandidateEvaluation = serde_json::from_value(sealed_evaluation.clone())?;
    evaluation.validate().map_err(anyhow::Error::new)?;
    if evaluation.evaluator_version != expected_sealed_version {
        bail!("candidate sealed evaluation uses the wrong evaluator version");
    }
    if !evaluation.passed {
        bail!("candidate failed sealed holdout and cannot be promoted");
    }
    let (sealed_protocol, sealed_protocol_hash) = evaluation
        .protocol_binding()
        .map_err(anyhow::Error::new)
        .context("sealed evaluation has no valid protocol binding")?;
    let evaluation_protocol_hash = sealed_protocol_hash.to_string();
    store.require_mission_evaluation_protocol(&lineage.mission.mission_id, sealed_protocol)?;
    if sealed.asset_id != candidate.candidate_id
        || sealed
            .payload
            .get("mission_id")
            .and_then(serde_json::Value::as_str)
            != Some(args.mission_id.as_str())
        || sealed
            .payload
            .get("candidate_content_hash")
            .and_then(serde_json::Value::as_str)
            != Some(candidate.content_hash.as_str())
        || sealed
            .payload
            .get("dataset_manifest_id")
            .and_then(serde_json::Value::as_str)
            != Some(lineage.mission.dataset_manifest_id.as_str())
        || sealed
            .payload
            .get("evaluation_protocol_hash")
            .and_then(serde_json::Value::as_str)
            != Some(sealed_protocol_hash)
        || sealed_protocol_hash != walk_forward_protocol_hash.as_str()
    {
        bail!("sealed evaluation binding does not match candidate and mission");
    }
    let promotion_id = args
        .promotion_id
        .unwrap_or_else(|| format!("promotion:{}", args.candidate_id));
    let existing = match store.get_promotion(&promotion_id) {
        Ok(existing) => Some(existing),
        Err(StoreError::NotFound) => None,
        Err(error) => return Err(error.into()),
    };
    let now = existing
        .as_ref()
        .map(|existing| existing.record.created_at)
        .unwrap_or_else(Utc::now);
    let evaluator_config_hash = canonical_json_hash(
        sealed_evaluation
            .get("evaluator_config")
            .context("sealed evaluator config is missing")?,
    )?;
    let evaluation_metrics_hash = canonical_json_hash(
        sealed_evaluation
            .get("metrics")
            .context("sealed evaluation metrics are missing")?,
    )?;
    let sealed_evaluation_hash = canonical_json_hash(&sealed_evaluation)?;
    let bundle = StrategyBundle::new(
        format!("bundle:{}", candidate.candidate_id),
        candidate.candidate_id.clone(),
        candidate.content_hash.clone(),
        lineage.mission.dataset_manifest_id.clone(),
        evaluation.evaluator_version.clone(),
        evaluation_protocol_hash.clone(),
        evaluator_config_hash.clone(),
        evaluation_metrics_hash.clone(),
        sealed_evaluation_hash.clone(),
        candidate.artifact.to_governed_strategy_bundle_artifact()?,
        now,
    )?;
    let promotion = PromotionRecord {
        promotion_id,
        mission_id: args.mission_id,
        candidate_id: candidate.candidate_id.clone(),
        candidate_content_hash: candidate.content_hash.clone(),
        dataset_manifest_id: lineage.mission.dataset_manifest_id.clone(),
        evaluator_version: evaluation.evaluator_version,
        evaluation_protocol_hash,
        evaluator_config_hash,
        evaluation_metrics_hash,
        sealed_evaluation_id: sealed_id,
        sealed_evaluation_hash,
        bundle_id: bundle.bundle_id.clone(),
        bundle_hash: bundle.bundle_hash.clone(),
        created_at: now,
    };
    if let Some(existing) = existing {
        let stored_bundle = store.get_strategy_bundle(&existing.record.bundle_id)?;
        ensure_exact_promotion_replay(&existing.record, &stored_bundle, &promotion, &bundle)?;
        materialize_bundle(&stored_bundle, bundle_out.as_deref(), model_root.as_deref())?;
        return print_json(&serde_json::json!({
            "promotion": existing,
            "bundle": stored_bundle.to_runtime_bundle()?,
            "scientific_bundle": stored_bundle,
        }));
    }
    let staged = stage_bundle(&bundle, bundle_out.as_deref(), model_root.as_deref())?;
    let stored = store.promote_candidate(&bundle, &promotion)?;
    staged.publish()?;
    print_json(&serde_json::json!({
        "promotion": stored,
        "bundle": bundle.to_runtime_bundle()?,
        "scientific_bundle": bundle,
    }))
}

fn materialize_bundle(
    bundle: &StrategyBundle,
    bundle_out: Option<&Path>,
    model_root: Option<&Path>,
) -> anyhow::Result<()> {
    stage_bundle(bundle, bundle_out, model_root)?.publish()
}

struct StagedBundle {
    staging_dir: Option<PathBuf>,
    created_dirs: Vec<PathBuf>,
    bundle_out: Option<PathBuf>,
    staged_bundle: Option<PathBuf>,
    model_target: Option<PathBuf>,
    staged_model: Option<PathBuf>,
    model: Option<OnnxModelCandidate>,
}

impl StagedBundle {
    fn publish(mut self) -> anyhow::Result<()> {
        let mut published_model = None;
        let result = (|| {
            if let Some(staged_model) = self.staged_model.take() {
                let model_target = self
                    .model_target
                    .clone()
                    .context("staged ONNX artifact has no target path")?;
                let model = self
                    .model
                    .clone()
                    .context("staged ONNX artifact has no model metadata")?;
                let target_parent = model_target
                    .parent()
                    .context("ONNX bundle target has no parent directory")?;
                let bundle_dir = self
                    .bundle_out
                    .as_ref()
                    .and_then(|path| path.parent())
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."))
                    .canonicalize()?;
                if !target_parent.canonicalize()?.starts_with(&bundle_dir) {
                    bail!("ONNX bundle target escapes the bundle directory");
                }
                if model_target.exists() {
                    verify_onnx_file(&model_target, &model, "existing ONNX bundle artifact")?;
                    std::fs::remove_file(staged_model)?;
                } else {
                    match std::fs::hard_link(&staged_model, &model_target) {
                        Ok(()) => published_model = Some((model_target, model.clone())),
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                            verify_onnx_file(
                                &model_target,
                                &model,
                                "concurrently published ONNX bundle artifact",
                            )?;
                            std::fs::remove_file(staged_model)?;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            if let Some(staged_bundle) = self.staged_bundle.take() {
                let bundle_out = self
                    .bundle_out
                    .clone()
                    .context("staged strategy bundle has no output path")?;
                if bundle_out.exists() {
                    let existing: RuntimeBundle =
                        serde_json::from_slice(&std::fs::read(&bundle_out)?)?;
                    let requested: RuntimeBundle =
                        serde_json::from_slice(&std::fs::read(&staged_bundle)?)?;
                    if existing != requested {
                        bail!("existing strategy bundle has different content");
                    }
                    std::fs::remove_file(staged_bundle)?;
                } else {
                    match std::fs::hard_link(&staged_bundle, &bundle_out) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                            let existing: RuntimeBundle =
                                serde_json::from_slice(&std::fs::read(&bundle_out)?)?;
                            let requested: RuntimeBundle =
                                serde_json::from_slice(&std::fs::read(&staged_bundle)?)?;
                            if existing != requested {
                                bail!(
                                    "concurrently published strategy bundle has different content"
                                );
                            }
                            std::fs::remove_file(staged_bundle)?;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            if let Some((path, model)) = published_model {
                let published_bundle_uses_model = self
                    .bundle_out
                    .as_deref()
                    .and_then(|bundle_out| std::fs::read(bundle_out).ok())
                    .and_then(|bytes| serde_json::from_slice::<RuntimeBundle>(&bytes).ok())
                    .is_some_and(|bundle| {
                        matches!(
                            bundle.artifact,
                            RuntimeArtifact::Onnx {
                                model: published_model
                            } if published_model == model
                        )
                    });
                if !published_bundle_uses_model {
                    let _ = std::fs::remove_file(path);
                }
            }
            let _ = self.cleanup();
            return Err(error);
        }
        self.cleanup_staging()?;
        self.created_dirs.clear();
        Ok(())
    }

    fn cleanup_staging(&mut self) -> anyhow::Result<()> {
        if let Some(staging_dir) = self.staging_dir.take() {
            if staging_dir.exists() {
                std::fs::remove_dir_all(staging_dir)?;
            }
        }
        Ok(())
    }

    fn cleanup(&mut self) -> anyhow::Result<()> {
        self.cleanup_staging()?;
        for path in self.created_dirs.iter().rev() {
            if path.exists() && std::fs::read_dir(path)?.next().is_none() {
                match std::fs::remove_dir(path) {
                    Ok(()) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                        ) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        self.created_dirs.clear();
        Ok(())
    }
}

impl Drop for StagedBundle {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

fn stage_bundle(
    bundle: &StrategyBundle,
    bundle_out: Option<&Path>,
    model_root: Option<&Path>,
) -> anyhow::Result<StagedBundle> {
    let Some(bundle_out) = bundle_out else {
        if matches!(
            &bundle.artifact,
            alpha_domain::StrategyBundleArtifact::Onnx { .. }
        ) {
            bail!("ONNX promotion requires --bundle-out and --model-root");
        }
        return Ok(StagedBundle {
            staging_dir: None,
            created_dirs: Vec::new(),
            bundle_out: None,
            staged_bundle: None,
            model_target: None,
            staged_model: None,
            model: None,
        });
    };
    let bundle_dir = bundle_out
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let created_dirs = create_dir_all_tracked(bundle_dir)?;
    let mut staged = StagedBundle {
        staging_dir: None,
        created_dirs,
        bundle_out: Some(bundle_out.to_path_buf()),
        staged_bundle: None,
        model_target: None,
        staged_model: None,
        model: None,
    };
    let canonical_bundle_dir = bundle_dir.canonicalize()?;
    let canonical_bundle_out = canonical_bundle_dir.join(
        bundle_out
            .file_name()
            .context("strategy bundle output has no file name")?,
    );
    staged.bundle_out = Some(canonical_bundle_out.clone());
    let staging_dir = canonical_bundle_dir.join(format!(
        ".alpha-bundle-{}-{}-{}-staging",
        std::process::id(),
        &bundle.bundle_hash[..16],
        NEXT_BUNDLE_STAGE_ID.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&staging_dir)?;
    staged.staging_dir = Some(staging_dir.clone());
    let runtime_bundle = bundle.to_runtime_bundle()?;
    let staged_bundle = staging_dir.join("bundle.json");
    std::fs::write(&staged_bundle, serde_json::to_vec_pretty(&runtime_bundle)?)?;
    std::fs::File::open(&staged_bundle)?.sync_all()?;
    staged.staged_bundle = Some(staged_bundle);
    if canonical_bundle_out.exists() {
        let existing: RuntimeBundle =
            serde_json::from_slice(&std::fs::read(&canonical_bundle_out)?)?;
        if existing != runtime_bundle {
            bail!("existing strategy bundle has different content");
        }
    }
    if let alpha_domain::StrategyBundleArtifact::Onnx { model } = &bundle.artifact {
        let source = verified_model_path(
            model,
            model_root.context("ONNX promotion requires --model-root")?,
        )?;
        let relative = Path::new(&model.artifact.uri);
        let target = canonical_bundle_dir.join(relative);
        if target == canonical_bundle_out {
            bail!("strategy bundle JSON and ONNX artifact cannot share a path");
        }
        let target_parent = target
            .parent()
            .context("ONNX bundle target has no parent directory")?;
        staged
            .created_dirs
            .extend(create_dir_all_tracked(target_parent)?);
        let canonical_target_parent = target_parent.canonicalize()?;
        if !canonical_target_parent.starts_with(&canonical_bundle_dir) {
            bail!("ONNX bundle target escapes the bundle directory");
        }
        if target.exists() {
            verify_onnx_file(&target, model, "existing ONNX bundle artifact")?;
        } else {
            let staged_model = staging_dir.join("model.onnx");
            std::fs::copy(&source, &staged_model)?;
            std::fs::File::open(&staged_model)?.sync_all()?;
            verify_onnx_file(&staged_model, model, "staged ONNX bundle artifact")?;
            staged.model_target = Some(target);
            staged.staged_model = Some(staged_model);
            staged.model = Some(model.clone());
        }
    }
    Ok(staged)
}

fn verify_onnx_file(
    path: &Path,
    model: &OnnxModelCandidate,
    description: &str,
) -> anyhow::Result<()> {
    let bytes = std::fs::read(path)?;
    let checksum = hex::encode(Sha256::digest(&bytes));
    if bytes.len() as u64 != model.byte_len
        || model.artifact.checksum.as_deref() != Some(checksum.as_str())
    {
        bail!("{description} has different content");
    }
    Ok(())
}

fn create_dir_all_tracked(path: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut missing = Vec::new();
    let mut current = path;
    while !current.exists() {
        missing.push(current.to_path_buf());
        current = current
            .parent()
            .context("directory path has no existing ancestor")?;
    }
    missing.reverse();
    let mut created = Vec::new();
    for directory in missing {
        match std::fs::create_dir(&directory) {
            Ok(()) => created.push(directory),
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists && directory.is_dir() => {}
            Err(error) => {
                for created_directory in created.iter().rev() {
                    let _ = std::fs::remove_dir(created_directory);
                }
                return Err(error.into());
            }
        }
    }
    Ok(created)
}

fn ensure_exact_promotion_replay(
    existing: &PromotionRecord,
    existing_bundle: &StrategyBundle,
    requested: &PromotionRecord,
    requested_bundle: &StrategyBundle,
) -> anyhow::Result<()> {
    if existing != requested || existing_bundle != requested_bundle {
        bail!(
            "promotion_id {} is already bound to a different mission, candidate, evaluation, or bundle",
            requested.promotion_id
        );
    }
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy research harness wall-clock boundary"
)]
pub fn sign_deployment(args: SignDeploymentArgs) -> anyhow::Result<()> {
    let envelope: DeploymentEnvelope = serde_json::from_slice(
        &std::fs::read(&args.envelope)
            .with_context(|| format!("failed to read envelope {}", args.envelope.display()))?,
    )?;
    let mut store = AlphaStore::open(args.db)?;
    let (_, bundle) = store.validate_deployment_binding(&envelope)?;
    data_mission::require_promotable_research_dataset(&store, bundle.dataset_manifest_id.as_str())?;
    enforce_deployment_approvals(&store, &envelope, Utc::now())?;
    let key_hex = std::fs::read_to_string(&args.signing_key)
        .with_context(|| format!("failed to read signing key {}", args.signing_key.display()))?;
    let key_bytes = hex::decode(key_hex.trim()).context("signing key must be hex encoded")?;
    let key_array: [u8; 32] = key_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("signing key must contain exactly 32 bytes"))?;
    let signing_key = SigningKey::from_bytes(&key_array);
    let verifying_key_hex = hex::encode(signing_key.verifying_key().to_bytes());
    let signed = sign_envelope(envelope, args.key_id, &signing_key)?;
    store.store_deployment(&signed, Utc::now())?;
    hft_research_artifacts::write_json_atomic(&args.output, &signed)?;
    print_json(&serde_json::json!({
        "deployment_id": signed.envelope.deployment_id,
        "signed_envelope_path": args.output,
        "key_id": signed.key_id,
        "verifying_key_hex": verifying_key_hex,
    }))
}

pub fn print_deployment_scope(args: EnvelopeArgs) -> anyhow::Result<()> {
    let envelope: DeploymentEnvelope = read_record(&args.envelope)?;
    print_json(&serde_json::json!({
        "scope_hash": deployment_scope_hash(&envelope)?,
        "asset_revision_id": envelope.asset_revision_id,
    }))
}

pub fn ingest_feedback(args: FeedbackRecordArgs) -> anyhow::Result<()> {
    let signed: SignedRuntimeAttributionEvent = read_record(&args.record)?;
    let trusted_keys = read_trusted_attribution_keys(&args.trusted_keys)?;
    let event = verify_runtime_attribution_event(&signed, &trusted_keys)
        .context("runtime feedback signature verification failed")?;
    let mut store = AlphaStore::open(args.db)?;
    let inserted = store.ingest_runtime_attribution(event.clone())?;
    let stored = store.get_runtime_attribution(&event.event_id)?;
    print_json(&serde_json::json!({
        "inserted": inserted,
        "event": stored,
    }))
}

pub fn ingest_feedback_log(args: FeedbackLogArgs) -> anyhow::Result<()> {
    let contents = std::fs::read_to_string(&args.log)
        .with_context(|| format!("failed to read feedback log {}", args.log.display()))?;
    let trusted_keys = read_trusted_attribution_keys(&args.trusted_keys)?;
    let events = parse_runtime_attribution_log(&contents, &trusted_keys)?;
    let records = events.len();
    let mut store = AlphaStore::open(args.db)?;
    let inserted = store.ingest_runtime_attributions(events)?;
    print_json(&serde_json::json!({
        "records": records,
        "inserted": inserted,
        "duplicates": records - inserted,
    }))
}

pub fn print_feedback_public_key(args: FeedbackPublicKeyArgs) -> anyhow::Result<()> {
    let encoded = std::fs::read_to_string(&args.signing_key).with_context(|| {
        format!(
            "failed to read feedback signing key {}",
            args.signing_key.display()
        )
    })?;
    println!("{}", feedback_public_key_json(&args.key_id, &encoded)?);
    Ok(())
}

pub(crate) fn feedback_public_key_json(
    key_id: &str,
    encoded_private_key: &str,
) -> anyhow::Result<String> {
    if key_id.trim().is_empty() {
        bail!("feedback key id cannot be empty");
    }
    let bytes = hex::decode(encoded_private_key.trim())
        .map_err(|_| anyhow::anyhow!("feedback signing key must be hex encoded"))?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("feedback signing key must contain exactly 32 bytes"))?;
    let key = SigningKey::from_bytes(&bytes);
    serde_json::to_string_pretty(&BTreeMap::from([(
        key_id.to_string(),
        hex::encode(key.verifying_key().to_bytes()),
    )]))
    .map_err(Into::into)
}

fn parse_runtime_attribution_log(
    contents: &str,
    trusted_keys: &BTreeMap<String, VerifyingKey>,
) -> anyhow::Result<Vec<VerifiedRuntimeAttributionEvent>> {
    let mut events = Vec::new();
    for (index, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let signed: SignedRuntimeAttributionEvent = serde_json::from_str(line)
            .with_context(|| format!("feedback log line {} is invalid JSON", index + 1))?;
        let event = verify_runtime_attribution_event(&signed, trusted_keys)
            .with_context(|| format!("feedback log line {} failed verification", index + 1))?;
        events.push(event);
    }
    if events.is_empty() {
        bail!("feedback log contains no attribution events");
    }
    Ok(events)
}

pub fn propose_policy(args: JsonRecordArgs) -> anyhow::Result<()> {
    let revision: SearchPolicyRevision = read_record(&args.record)?;
    let mut store = AlphaStore::open(args.db)?;
    print_json(&store.put_search_policy_revision(revision)?)
}

pub fn record_approval(args: JsonRecordArgs) -> anyhow::Result<()> {
    let approval: ApprovalRecord = read_record(&args.record)?;
    let mut store = AlphaStore::open(args.db)?;
    store.record_approval(&approval)?;
    print_json(&approval)
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy research harness wall-clock boundary"
)]
pub fn revoke_approval(args: RevokeApprovalArgs) -> anyhow::Result<()> {
    let mut store = AlphaStore::open(args.db)?;
    let approval = store.revoke_approval(
        &args.approval_id,
        &args.revoked_by,
        &args.reason,
        Utc::now(),
    )?;
    print_json(&approval)
}

fn enforce_deployment_approvals(
    store: &AlphaStore,
    envelope: &DeploymentEnvelope,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    if envelope.approval_class == ApprovalClass::SameClassAutoLiveSmall {
        bail!("same-class automatic live-small approval is disabled");
    }
    let scope_hash = deployment_scope_hash(envelope)?;
    let mut approved = false;
    for approval_id in &envelope.approval_signatures {
        let approval = store
            .get_approval(approval_id)
            .with_context(|| format!("referenced approval {approval_id} is not persisted"))?;
        if !approval.is_active_at(now) {
            bail!("referenced approval {approval_id} is expired, revoked, or not yet valid");
        }
        let scope_matches = approval
            .payload
            .get("scope_hash")
            .and_then(serde_json::Value::as_str)
            == Some(scope_hash.as_str());
        let class_matches = match envelope.approval_class {
            ApprovalClass::Paper => approval.approval_class == "paper",
            ApprovalClass::Shadow => approval.approval_class == "shadow",
            ApprovalClass::HumanApprovedLiveSmall => approval.approval_class == "human_live_small",
            ApprovalClass::SameClassAutoLiveSmall => false,
        };
        let subject_matches = approval.subject_id == envelope.promotion_id;
        approved |= scope_matches && class_matches && subject_matches;
    }
    if !approved {
        bail!("deployment has no active approval matching class, subject, and scope");
    }
    Ok(())
}

fn read_record<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> anyhow::Result<T> {
    serde_json::from_slice(
        &std::fs::read(path)
            .with_context(|| format!("failed to read record {}", path.display()))?,
    )
    .with_context(|| format!("record {} is invalid JSON", path.display()))
}

fn read_trusted_attribution_keys(
    path: &std::path::Path,
) -> anyhow::Result<BTreeMap<String, VerifyingKey>> {
    let encoded: BTreeMap<String, String> = read_record(path)?;
    encoded
        .into_iter()
        .map(|(key_id, value)| {
            let bytes = hex::decode(value)
                .with_context(|| format!("runtime feedback key {key_id} is not hex"))?;
            let bytes: [u8; 32] = bytes.try_into().map_err(|_| {
                anyhow::anyhow!("runtime feedback key {key_id} must contain exactly 32 bytes")
            })?;
            let key = VerifyingKey::from_bytes(&bytes)
                .with_context(|| format!("runtime feedback key {key_id} is invalid"))?;
            Ok((key_id, key))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::governance::attribution::{sign_runtime_attribution_event, RuntimeAttributionEvent};
    use ::governance::runtime_bundle::{
        TensorElementType, TensorSpec, LOB_ONNX_PREPROCESSING_VERSION,
    };
    use alpha_domain::{
        EvaluationCostsV1, EvaluationLabelSpecV1, EvaluationProtocolV1, EvaluationWalkForwardV1,
        MissionCompletionPolicy, ResearchMission, SearchBudget, ValidatorMode,
    };
    use alpha_engine::evaluation::ResearchRow;
    use alpha_store::{StoredCandidate, StoredEvaluation};
    use chrono::Duration;
    use governance::AllowedIntentType;
    use std::sync::{Arc, Barrier};

    fn evaluation_protocol() -> EvaluationProtocolV1 {
        EvaluationProtocolV1::new(
            EvaluationWalkForwardV1 {
                initial_train_rows: 1,
                validation_rows: 32,
                fold_count: 2,
                purge_rows: 1,
                embargo_rows: 0,
                sealed_holdout_rows: 1,
            },
            EvaluationCostsV1 {
                fee_bps: 0.0,
                rebate_bps: 0.0,
                funding_bps: 0.0,
                latency_bps: 0.0,
                slippage_bps: 0.0,
                cross_spread: false,
                position_notional_usd: 0.0,
                capacity_depth_levels: 0,
                max_book_depth_fraction: 0.0,
            },
            EvaluationLabelSpecV1 {
                horizon_buckets: 1,
                observation_frequency_millis: 1_000,
            },
        )
        .unwrap()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn live_small_envelope() -> DeploymentEnvelope {
        let now = Utc::now();
        DeploymentEnvelope {
            deployment_id: "deployment-live-small".to_string(),
            asset_revision_id: "factor-1@2".to_string(),
            promotion_id: "promotion-1".to_string(),
            promotion_manifest_hash: "a".repeat(64),
            bundle_id: "bundle-1".to_string(),
            bundle_hash: "b".repeat(64),
            runtime_config_hash: "c".repeat(64),
            risk_policy_hash: "d".repeat(64),
            account_id: "account-1".to_string(),
            venue: "binance".to_string(),
            instruments: vec!["BTCUSDT".to_string()],
            allowed_intent_types: vec![AllowedIntentType::StartLiveSmall],
            max_notional: 100.0,
            max_symbol_exposure: 50.0,
            max_order_size: 10.0,
            max_slippage_bps: 2.0,
            valid_from: now - Duration::minutes(1),
            expires_at: now + Duration::minutes(5),
            nonce: "nonce-live-small".to_string(),
            approval_class: ApprovalClass::HumanApprovedLiveSmall,
            approval_signatures: vec!["approval-1".to_string()],
            payload_hash: String::new(),
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn promotion_fixture() -> (PromotionRecord, StrategyBundle) {
        let now = Utc::now();
        let mut bundle: StrategyBundle = serde_json::from_value(serde_json::json!({
            "bundle_id": "bundle-1",
            "candidate_id": "candidate-1",
            "candidate_content_hash": "1".repeat(64),
            "dataset_manifest_id": "dataset-1",
            "evaluator_version": SEALED_HOLDOUT_EVALUATOR_VERSION,
            "evaluation_protocol_hash": "5".repeat(64),
            "evaluator_config_hash": "2".repeat(64),
            "evaluation_metrics_hash": "3".repeat(64),
            "sealed_evaluation_hash": "4".repeat(64),
            "artifact": {
                "Formula": {"ast": {"Terminal": {"Field": "mid_price"}}}
            },
            "bundle_hash": "",
            "created_at": now,
        }))
        .unwrap();
        bundle.bundle_hash = bundle.calculated_hash().unwrap();
        let promotion = PromotionRecord {
            promotion_id: "promotion-1".to_string(),
            mission_id: "mission-1".to_string(),
            candidate_id: bundle.candidate_id.clone(),
            candidate_content_hash: bundle.candidate_content_hash.clone(),
            dataset_manifest_id: bundle.dataset_manifest_id.clone(),
            evaluator_version: bundle.evaluator_version.clone(),
            evaluation_protocol_hash: bundle.evaluation_protocol_hash.clone(),
            evaluator_config_hash: bundle.evaluator_config_hash.clone(),
            evaluation_metrics_hash: bundle.evaluation_metrics_hash.clone(),
            sealed_evaluation_id: sealed_evaluation_revision_id(
                "candidate-1",
                SEALED_HOLDOUT_EVALUATOR_VERSION,
            ),
            sealed_evaluation_hash: bundle.sealed_evaluation_hash.clone(),
            bundle_id: bundle.bundle_id.clone(),
            bundle_hash: bundle.bundle_hash.clone(),
            created_at: now,
        };
        (promotion, bundle)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn research_mission() -> ResearchMission {
        let now = Utc::now();
        ResearchMission {
            mission_id: "mission-1".to_string(),
            objective: "validate ONNX governance".to_string(),
            hypothesis_scope: "LOB flow".to_string(),
            mutable_scope: vec!["model".to_string()],
            dataset_manifest_id: serde_json::from_value(serde_json::json!("dataset-1")).unwrap(),
            baseline_artifact_id: None,
            validation_mode: ValidatorMode::MissionValidator,
            validator_spec: serde_json::json!({}),
            search_budget: SearchBudget {
                max_candidates: 1,
                max_expansions: 1,
                max_tokens: 0,
                max_seconds: 30,
            },
            completion_policy: MissionCompletionPolicy::default(),
            prompt_snapshot_id: None,
            search_policy_snapshot_id: "policy-1".to_string(),
            status: MissionStatus::Pending,
            terminal_reason: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn onnx_candidate() -> CandidateArtifact {
        CandidateArtifact::OnnxModel(OnnxModelCandidate {
            artifact: serde_json::from_value(serde_json::json!({
                "uri": "model.onnx",
                "content_type": "application/onnx",
                "checksum": "a".repeat(64),
            }))
            .unwrap(),
            byte_len: 1,
            opset: 17,
            preprocessing_version: LOB_ONNX_PREPROCESSING_VERSION.to_string(),
            inputs: vec![TensorSpec {
                name: "lob".to_string(),
                element_type: TensorElementType::Float32,
                dimensions: vec![Some(1), Some(4), Some(1), Some(1)],
            }],
            output: TensorSpec {
                name: "signal".to_string(),
                element_type: TensorElementType::Float32,
                dimensions: vec![Some(1), Some(1)],
            },
        })
    }

    fn conflicting_onnx_bundles_for_shared_model(
        model_bytes: &[u8],
    ) -> (StrategyBundle, StrategyBundle) {
        let mut model = match onnx_candidate() {
            CandidateArtifact::OnnxModel(model) => model,
            _ => unreachable!("ONNX fixture must contain an ONNX model"),
        };
        model.byte_len = model_bytes.len() as u64;
        model.artifact.checksum = Some(hex::encode(Sha256::digest(model_bytes)));

        let (_, mut first) = promotion_fixture();
        first.artifact = CandidateArtifact::OnnxModel(model)
            .to_governed_strategy_bundle_artifact()
            .unwrap();
        first.bundle_hash = first.calculated_hash().unwrap();
        let mut second = first.clone();
        second.candidate_content_hash = "f".repeat(64);
        second.bundle_hash = second.calculated_hash().unwrap();
        (first, second)
    }

    #[test]
    fn promotion_idempotency_requires_an_exact_replay_binding() {
        let (promotion, bundle) = promotion_fixture();
        ensure_exact_promotion_replay(&promotion, &bundle, &promotion, &bundle).unwrap();

        let mut different_mission = promotion.clone();
        different_mission.mission_id = "mission-2".to_string();
        assert!(
            ensure_exact_promotion_replay(&promotion, &bundle, &different_mission, &bundle)
                .is_err()
        );

        let mut different_candidate = promotion.clone();
        different_candidate.candidate_id = "candidate-2".to_string();
        assert!(
            ensure_exact_promotion_replay(&promotion, &bundle, &different_candidate, &bundle)
                .is_err()
        );

        let mut different_bundle = bundle.clone();
        different_bundle.bundle_hash = "f".repeat(64);
        assert!(
            ensure_exact_promotion_replay(&promotion, &bundle, &promotion, &different_bundle)
                .is_err()
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn bundle_staging_cleans_up_on_persistence_failure_without_partial_output() {
        let (promotion, bundle) = promotion_fixture();
        let directory = std::env::temp_dir().join(format!(
            "alpha-bundle-stage-failure-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let bundle_out = directory.join("bundle.json");
        let staged = stage_bundle(&bundle, Some(&bundle_out), None).unwrap();
        assert!(!bundle_out.exists());
        let mut store = AlphaStore::open_in_memory().unwrap();
        assert!(store.promote_candidate(&bundle, &promotion).is_err());

        drop(staged);

        assert!(!bundle_out.exists());
        assert!(!directory.exists());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn conflicting_bundle_output_is_rejected_before_any_overwrite() {
        let (_, bundle) = promotion_fixture();
        let directory = std::env::temp_dir().join(format!(
            "alpha-bundle-conflict-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let bundle_out = directory.join("bundle.json");
        let sentinel = b"pre-existing different content";
        std::fs::write(&bundle_out, sentinel).unwrap();

        assert!(stage_bundle(&bundle, Some(&bundle_out), None).is_err());
        assert_eq!(std::fs::read(&bundle_out).unwrap(), sentinel);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn concurrent_bundle_publish_is_atomic_and_never_clobbers() {
        let (_, first) = promotion_fixture();
        let mut second = first.clone();
        second.candidate_content_hash = "f".repeat(64);
        second.bundle_hash = second.calculated_hash().unwrap();
        let directory = std::env::temp_dir().join(format!(
            "alpha-bundle-concurrent-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let bundle_out = directory.join("bundle.json");
        let first_staged = stage_bundle(&first, Some(&bundle_out), None).unwrap();
        let second_staged = stage_bundle(&second, Some(&bundle_out), None).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let first_barrier = barrier.clone();
        let first_publish = std::thread::spawn(move || {
            first_barrier.wait();
            first_staged.publish()
        });
        let second_barrier = barrier.clone();
        let second_publish = std::thread::spawn(move || {
            second_barrier.wait();
            second_staged.publish()
        });
        barrier.wait();
        let results = [
            first_publish.join().unwrap(),
            second_publish.join().unwrap(),
        ];

        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
        let published: RuntimeBundle =
            serde_json::from_slice(&std::fs::read(&bundle_out).unwrap()).unwrap();
        assert!(
            published == first.to_runtime_bundle().unwrap()
                || published == second.to_runtime_bundle().unwrap()
        );
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn concurrent_onnx_bundle_publish_preserves_the_winners_shared_model() {
        let model_bytes = b"shared-onnx-model";
        let (first, second) = conflicting_onnx_bundles_for_shared_model(model_bytes);

        let directory = std::env::temp_dir().join(format!(
            "alpha-onnx-bundle-concurrent-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let model_root = directory.join("source");
        let output = directory.join("output");
        std::fs::create_dir_all(&model_root).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(model_root.join("model.onnx"), model_bytes).unwrap();
        let bundle_out = output.join("bundle.json");
        let first_staged = stage_bundle(&first, Some(&bundle_out), Some(&model_root)).unwrap();
        let second_staged = stage_bundle(&second, Some(&bundle_out), Some(&model_root)).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let first_barrier = barrier.clone();
        let first_publish = std::thread::spawn(move || {
            first_barrier.wait();
            first_staged.publish()
        });
        let second_barrier = barrier.clone();
        let second_publish = std::thread::spawn(move || {
            second_barrier.wait();
            second_staged.publish()
        });
        barrier.wait();
        let results = [
            first_publish.join().unwrap(),
            second_publish.join().unwrap(),
        ];

        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
        let published: RuntimeBundle =
            serde_json::from_slice(&std::fs::read(&bundle_out).unwrap()).unwrap();
        assert!(
            published == first.to_runtime_bundle().unwrap()
                || published == second.to_runtime_bundle().unwrap()
        );
        assert_eq!(
            std::fs::read(output.join("model.onnx")).unwrap(),
            model_bytes.to_vec()
        );
        assert_eq!(std::fs::read_dir(&output).unwrap().count(), 2);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn bundle_conflict_keeps_a_shared_model_referenced_by_the_winner() {
        let model_bytes = b"shared-onnx-model";
        let (first, second) = conflicting_onnx_bundles_for_shared_model(model_bytes);
        let directory = std::env::temp_dir().join(format!(
            "alpha-onnx-bundle-shared-model-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let model_root = directory.join("source");
        let output = directory.join("output");
        std::fs::create_dir_all(&model_root).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(model_root.join("model.onnx"), model_bytes).unwrap();
        let bundle_out = output.join("bundle.json");
        let first_staged = stage_bundle(&first, Some(&bundle_out), Some(&model_root)).unwrap();

        std::fs::write(
            &bundle_out,
            serde_json::to_vec_pretty(&second.to_runtime_bundle().unwrap()).unwrap(),
        )
        .unwrap();
        assert!(first_staged.publish().is_err());

        let published: RuntimeBundle =
            serde_json::from_slice(&std::fs::read(&bundle_out).unwrap()).unwrap();
        assert_eq!(published, second.to_runtime_bundle().unwrap());
        assert_eq!(
            std::fs::read(output.join("model.onnx")).unwrap(),
            model_bytes.to_vec()
        );
        assert_eq!(std::fs::read_dir(&output).unwrap().count(), 2);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn sealed_and_promotion_entrypoint_rejects_non_live_formula() {
        let ast = hft_factor_dsl::FactorAst::call(
            hft_factor_dsl::FactorOperator::Mean,
            vec![
                hft_factor_dsl::FactorAst::Terminal(hft_factor_dsl::FactorTerminal::Field(
                    "mid_price".to_string(),
                )),
                hft_factor_dsl::FactorAst::Terminal(hft_factor_dsl::FactorTerminal::Constant(
                    "20".to_string(),
                )),
            ],
        )
        .unwrap();

        assert_eq!(
            sealed_evaluator_version(&CandidateArtifact::Formula(ast))
                .unwrap_err()
                .to_string(),
            "unsupported live operator: mean"
        );
    }

    #[test]
    fn sealed_revision_id_is_bound_to_evaluator_version() {
        assert_eq!(
            sealed_evaluation_revision_id("candidate-1", SEALED_HOLDOUT_EVALUATOR_VERSION),
            "sealed-evaluation:sealed-holdout-v5:candidate-1"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn canonical_onnx_walk_forward_candidate_reaches_governance() {
        let mission = research_mission();
        let start = Utc::now();
        let rows = (0..64)
            .map(|index| ResearchRow {
                series_id: 1,
                available_time: start + Duration::seconds(index),
                label_available_time: start
                    + Duration::seconds(index)
                    + chrono::Duration::seconds(1),
                signal: if index % 2 == 0 { 1.0 } else { -1.0 },
                features: BTreeMap::new(),
                label: if index % 2 == 0 { 0.01 } else { -0.01 },
                fee_bps: 0.0,
                funding_bps: 0.0,
                pit_funding: false,
                latency_bps: 0.0,
            })
            .collect::<Vec<_>>();
        let signals = rows.iter().map(|row| row.signal).collect::<Vec<_>>();
        let evaluation = FormulaEvaluator::for_mission(&mission)
            .unwrap()
            .evaluate_onnx_signals(
                &rows,
                &signals,
                [0..32, 32..64],
                false,
                &evaluation_protocol(),
            )
            .unwrap();
        assert!(evaluation.passed);
        let created_at = Utc::now();
        let dataset_manifest_id = mission.dataset_manifest_id.as_str().to_string();
        let lineage = MissionLineage {
            mission,
            iterations: vec![ResearchIteration {
                iteration_id: "iteration-1".to_string(),
                mission_id: "mission-1".to_string(),
                parent_candidate_ids: vec![],
                engine: EngineKind::ManualSeed,
                hypothesis: "ONNX model predicts next return".to_string(),
                candidate_artifact_id: Some("candidate-1".to_string()),
                evaluation_artifact_id: Some("evaluation-1".to_string()),
                budget_usage: SearchBudgetUsage {
                    candidates: 1,
                    expansions: 1,
                    tokens: 0,
                    elapsed_ms: 1,
                },
                verdict: IterationVerdict::Keep,
                failure_class: None,
                failure_explanation: None,
                created_at,
            }],
            candidates: vec![StoredCandidate {
                candidate_id: "candidate-1".to_string(),
                mission_id: "mission-1".to_string(),
                iteration_id: "iteration-1".to_string(),
                artifact: onnx_candidate(),
                content_hash: "a".repeat(64),
                created_at,
            }],
            evaluations: vec![StoredEvaluation {
                record: EvaluationRecord {
                    evaluation_id: "evaluation-1".to_string(),
                    mission_id: "mission-1".to_string(),
                    candidate_id: "candidate-1".to_string(),
                    dataset_manifest_id,
                    evaluation_protocol_hash: evaluation_protocol().content_hash().unwrap(),
                    payload: serde_json::to_value(evaluation).unwrap(),
                    created_at,
                },
                content_hash: "b".repeat(64),
            }],
        };

        assert_eq!(
            validated_walk_forward_candidates_in_lineage(&lineage).unwrap(),
            vec!["candidate-1".to_string()]
        );
        assert_eq!(
            selected_walk_forward_candidate_in_lineage(&lineage)
                .unwrap()
                .unwrap()
                .0,
            "candidate-1"
        );

        let mut ambiguous = lineage.clone();
        let mut second_iteration = ambiguous.iterations[0].clone();
        second_iteration.iteration_id = "iteration-2".to_string();
        second_iteration.candidate_artifact_id = Some("candidate-2".to_string());
        second_iteration.evaluation_artifact_id = Some("evaluation-2".to_string());
        ambiguous.iterations.push(second_iteration);
        let mut second_candidate = ambiguous.candidates[0].clone();
        second_candidate.candidate_id = "candidate-2".to_string();
        second_candidate.iteration_id = "iteration-2".to_string();
        ambiguous.candidates.push(second_candidate);
        let mut second_evaluation = ambiguous.evaluations[0].clone();
        second_evaluation.record.evaluation_id = "evaluation-2".to_string();
        second_evaluation.record.candidate_id = "candidate-2".to_string();
        ambiguous.evaluations.push(second_evaluation);

        assert!(selected_walk_forward_candidate_in_lineage(&ambiguous)
            .unwrap_err()
            .to_string()
            .contains("exactly one canonical walk-forward candidate"));

        let mut wrong_dataset = lineage.clone();
        wrong_dataset.evaluations[0].record.dataset_manifest_id = "other-dataset".to_string();
        assert!(validated_walk_forward_candidates_in_lineage(&wrong_dataset)
            .unwrap()
            .is_empty());
        let mut wrong_protocol = lineage.clone();
        wrong_protocol.evaluations[0]
            .record
            .evaluation_protocol_hash = "f".repeat(64);
        assert!(
            validated_walk_forward_candidates_in_lineage(&wrong_protocol)
                .unwrap()
                .is_empty()
        );

        let mut legacy_formula_lineage = lineage.clone();
        legacy_formula_lineage.candidates[0].artifact = CandidateArtifact::Formula(
            hft_factor_dsl::FactorAst::call(
                hft_factor_dsl::FactorOperator::Rank,
                vec![hft_factor_dsl::FactorAst::Terminal(
                    hft_factor_dsl::FactorTerminal::Field("mid_price".to_string()),
                )],
            )
            .unwrap(),
        );
        let mut legacy_evaluation: CandidateEvaluation =
            serde_json::from_value(legacy_formula_lineage.evaluations[0].record.payload.clone())
                .unwrap();
        legacy_evaluation.evaluator_version = WALK_FORWARD_EVALUATOR_VERSION.to_string();
        assert!(legacy_evaluation.validate().is_ok());
        legacy_formula_lineage.evaluations[0].record.payload =
            serde_json::to_value(legacy_evaluation).unwrap();

        assert!(
            validated_walk_forward_candidates_in_lineage(&legacy_formula_lineage)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn live_small_requires_a_persisted_human_approval_for_the_same_scope() {
        let mut store = AlphaStore::open_in_memory().unwrap();
        let mut envelope = live_small_envelope();
        let now = Utc::now();
        let mut automatic = envelope.clone();
        automatic.approval_class = ApprovalClass::SameClassAutoLiveSmall;
        assert!(enforce_deployment_approvals(&store, &automatic, now).is_err());
        assert!(
            enforce_deployment_approvals(&store, &envelope, now + Duration::seconds(1)).is_err()
        );
        store
            .record_approval(&ApprovalRecord {
                approval_id: "approval-1".to_string(),
                approval_class: "human_live_small".to_string(),
                subject_id: "earlier-factor@1".to_string(),
                payload: serde_json::json!({
                    "scope_hash": deployment_scope_hash(&envelope).unwrap(),
                }),
                signer_id: Some("risk-officer-1".to_string()),
                valid_from: Some(now),
                expires_at: Some(now + Duration::minutes(10)),
                revoked_at: None,
                revoked_by: None,
                revocation_reason: None,
                created_at: now,
            })
            .unwrap();
        assert!(enforce_deployment_approvals(&store, &envelope, now).is_err());
        store
            .record_approval(&ApprovalRecord {
                approval_id: "approval-2".to_string(),
                approval_class: "human_live_small".to_string(),
                subject_id: envelope.promotion_id.clone(),
                payload: serde_json::json!({
                    "scope_hash": deployment_scope_hash(&envelope).unwrap(),
                }),
                signer_id: Some("risk-officer-2".to_string()),
                valid_from: Some(now),
                expires_at: Some(now + Duration::minutes(10)),
                revoked_at: None,
                revoked_by: None,
                revocation_reason: None,
                created_at: now,
            })
            .unwrap();
        envelope.approval_signatures = vec!["approval-2".to_string()];
        assert!(enforce_deployment_approvals(&store, &envelope, now).is_ok());

        store
            .revoke_approval(
                "approval-2",
                "risk-officer-2",
                "risk posture changed",
                now + Duration::seconds(1),
            )
            .unwrap();
        assert!(
            enforce_deployment_approvals(&store, &envelope, now + Duration::seconds(1)).is_err()
        );
    }

    #[test]
    fn deployment_scope_hash_normalizes_instrument_and_intent_sets() {
        let mut first = live_small_envelope();
        first.instruments = vec!["ETHUSDT".to_string(), "BTCUSDT".to_string()];
        first.allowed_intent_types = vec![
            AllowedIntentType::StartLiveSmall,
            AllowedIntentType::LoadFactor,
        ];
        let mut second = first.clone();
        second.instruments = vec![
            "BTCUSDT".to_string(),
            "ETHUSDT".to_string(),
            "BTCUSDT".to_string(),
        ];
        second.allowed_intent_types = vec![
            AllowedIntentType::LoadFactor,
            AllowedIntentType::StartLiveSmall,
            AllowedIntentType::LoadFactor,
        ];

        assert_eq!(
            deployment_scope_hash(&first).unwrap(),
            deployment_scope_hash(&second).unwrap()
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn feedback_log_parser_validates_every_line_before_ingestion() {
        let key = SigningKey::from_bytes(&[9_u8; 32]);
        let trusted = BTreeMap::from([("feedback-1".to_string(), key.verifying_key())]);
        let event = RuntimeAttributionEvent {
            event_id: "activation-1".to_string(),
            deployment_id: "deployment-1".to_string(),
            asset_revision_id: "candidate-1".to_string(),
            mission_id: None,
            mode: governance::attribution::AttributionMode::Paper,
            outcome: governance::attribution::AttributionOutcome::Activated,
            kind: governance::attribution::AttributionKind::Activation,
            strategy_id: None,
            order_id: None,
            account_id: None,
            venue: None,
            symbol: None,
            metrics: std::collections::BTreeMap::new(),
            reason: None,
            observed_at: Utc::now(),
        };
        let signed = sign_runtime_attribution_event(event.clone(), "feedback-1", &key).unwrap();
        let valid = serde_json::to_string(&signed).unwrap();
        assert_eq!(
            parse_runtime_attribution_log(&valid, &trusted)
                .unwrap()
                .into_iter()
                .map(VerifiedRuntimeAttributionEvent::into_event)
                .collect::<Vec<_>>(),
            vec![event.clone()]
        );
        assert!(
            parse_runtime_attribution_log(&format!("{valid}\n{{bad"), &trusted)
                .unwrap_err()
                .to_string()
                .contains("line 2")
        );
        assert!(
            parse_runtime_attribution_log(&serde_json::to_string(&event).unwrap(), &trusted)
                .unwrap_err()
                .to_string()
                .contains("line 1")
        );

        let mut tampered = signed;
        tampered.event.asset_revision_id = "candidate-forged".to_string();
        assert!(parse_runtime_attribution_log(
            &serde_json::to_string(&tampered).unwrap(),
            &trusted
        )
        .unwrap_err()
        .to_string()
        .contains("failed verification"));
    }

    fn sealed_evaluation_protocol() -> EvaluationProtocolV1 {
        let mut protocol = evaluation_protocol();
        protocol.walk_forward.sealed_holdout_rows = 32;
        protocol
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn candidate_show_rows(correlated: bool) -> (Vec<ResearchRow>, Vec<f64>) {
        let start = Utc::now();
        let rows = (0..64)
            .map(|index| ResearchRow {
                series_id: 1,
                available_time: start + Duration::seconds(index),
                label_available_time: start
                    + Duration::seconds(index)
                    + chrono::Duration::seconds(1),
                signal: if index % 2 == 0 { 1.0 } else { -1.0 },
                features: BTreeMap::new(),
                label: if index % 2 == 0 { 0.01 } else { -0.01 },
                fee_bps: 0.0,
                funding_bps: 0.0,
                pit_funding: false,
                latency_bps: 0.0,
            })
            .collect::<Vec<_>>();
        let signals = rows
            .iter()
            .map(|row| if correlated { row.signal } else { -row.signal })
            .collect::<Vec<_>>();
        (rows, signals)
    }

    /// Produces evaluator-generated walk-forward evidence that passes the
    /// domain `CandidateEvaluation::validate` contract, together with the
    /// protocol hash the store record must carry.
    fn candidate_show_evaluation_payload(correlated: bool) -> (serde_json::Value, String) {
        let (rows, signals) = candidate_show_rows(correlated);
        let evaluation = FormulaEvaluator::for_mission(&research_mission())
            .unwrap()
            .evaluate_onnx_signals(
                &rows,
                &signals,
                [0..32, 32..64],
                false,
                &evaluation_protocol(),
            )
            .unwrap();
        evaluation.validate().unwrap();
        let protocol_hash = evaluation.evaluation_protocol_hash.clone().unwrap();
        (serde_json::to_value(evaluation).unwrap(), protocol_hash)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn seed_candidate_show_store(
        db: &Path,
        evaluation_payload: serde_json::Value,
        record_protocol_hash: String,
    ) {
        let now = Utc::now();
        let evaluation = EvaluationRecord {
            evaluation_id: "evaluation-1".to_string(),
            mission_id: "mission-1".to_string(),
            candidate_id: "candidate-1".to_string(),
            dataset_manifest_id: "dataset-1".to_string(),
            evaluation_protocol_hash: record_protocol_hash,
            payload: evaluation_payload,
            created_at: now,
        };
        let iteration = ResearchIteration {
            iteration_id: "iteration-1".to_string(),
            mission_id: "mission-1".to_string(),
            parent_candidate_ids: vec![],
            engine: EngineKind::ManualSeed,
            hypothesis: "candidate show fixture".to_string(),
            candidate_artifact_id: Some("candidate-1".to_string()),
            evaluation_artifact_id: Some("evaluation-1".to_string()),
            budget_usage: SearchBudgetUsage {
                candidates: 1,
                ..SearchBudgetUsage::default()
            },
            verdict: IterationVerdict::Discard,
            failure_class: None,
            failure_explanation: None,
            created_at: now,
        };
        let mut store = AlphaStore::open(db).unwrap();
        store.create_mission(&research_mission()).unwrap();
        store
            .append_iteration(
                &iteration,
                Some(("candidate-1", &onnx_candidate())),
                Some(&evaluation),
            )
            .unwrap();
    }

    fn candidate_show_args(db: &Path) -> CandidateShowArgs {
        CandidateShowArgs {
            db: db.to_path_buf(),
            mission_id: "mission-1".to_string(),
            candidate_id: "candidate-1".to_string(),
        }
    }

    #[test]
    fn candidate_show_returns_raw_payload_readback_with_folds_and_failure_reasons() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("alpha.duckdb");
        let (mut payload, protocol_hash) = candidate_show_evaluation_payload(false);
        payload["out_of_band_provenance"] = serde_json::json!("kept verbatim");
        seed_candidate_show_store(&db, payload.clone(), protocol_hash);

        let report = candidate_show_report(&candidate_show_args(&db)).unwrap();

        assert_eq!(report["mission_id"], "mission-1");
        assert_eq!(report["candidate"]["candidate_id"], "candidate-1");
        let evaluations = report["evaluations"].as_array().unwrap();
        assert_eq!(evaluations.len(), 1);
        let shown = &evaluations[0];
        assert_eq!(shown["evaluation_id"], "evaluation-1");
        assert_eq!(shown["content_hash"].as_str().unwrap().len(), 64);
        assert_eq!(shown["dataset_manifest_id"], "dataset-1");
        // The rendered evaluation is the exact stored payload: no injected
        // defaults and no dropped unknown fields, so it stays the evidence
        // identified by the record content hash.
        assert_eq!(shown["evaluation"], payload);
        let shown_evaluation = &shown["evaluation"];
        assert_eq!(shown_evaluation["passed"], false);
        assert!(!shown_evaluation["failure_reasons"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(
            shown_evaluation["metrics"]["folds"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(report["sealed_evaluation"], serde_json::Value::Null);

        assert!(candidate_show_report(&CandidateShowArgs {
            db: db.clone(),
            mission_id: "mission-1".to_string(),
            candidate_id: "candidate-unknown".to_string(),
        })
        .unwrap_err()
        .to_string()
        .contains("does not belong to mission"));
        assert!(candidate_show_report(&CandidateShowArgs {
            db,
            mission_id: "mission-unknown".to_string(),
            candidate_id: "candidate-1".to_string(),
        })
        .is_err());
    }

    #[test]
    fn candidate_show_rejects_internally_inconsistent_evaluation_evidence() {
        let root = tempfile::tempdir().unwrap();

        // Structurally valid but semantically impossible: passed with failure reasons.
        let forged = root.path().join("forged.duckdb");
        let (mut payload, protocol_hash) = candidate_show_evaluation_payload(true);
        assert_eq!(payload["passed"], true);
        payload["failure_reasons"] = serde_json::json!(["forged failure"]);
        seed_candidate_show_store(&forged, payload, protocol_hash);
        assert!(candidate_show_report(&candidate_show_args(&forged))
            .unwrap_err()
            .to_string()
            .contains("not internally consistent"));

        // Record-level protocol hash disagrees with the payload binding.
        let drifted = root.path().join("drifted.duckdb");
        let (payload, _) = candidate_show_evaluation_payload(true);
        seed_candidate_show_store(&drifted, payload, "0".repeat(64));
        assert!(candidate_show_report(&candidate_show_args(&drifted))
            .unwrap_err()
            .to_string()
            .contains("record protocol hash does not match"));
    }

    #[test]
    fn candidate_show_requires_an_existing_database_without_write_side_effects() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("missing").join("alpha.duckdb");
        let error = candidate_show_report(&candidate_show_args(&db)).unwrap_err();
        assert!(error.to_string().contains("does not exist"));
        assert!(!db.exists());
        assert!(!db.parent().unwrap().exists());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn candidate_show_includes_the_validated_canonical_sealed_evaluation() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("alpha.duckdb");
        let (payload, protocol_hash) = candidate_show_evaluation_payload(true);
        seed_candidate_show_store(&db, payload, protocol_hash);

        let (rows, signals) = candidate_show_rows(true);
        let sealed = FormulaEvaluator::for_mission(&research_mission())
            .unwrap()
            .evaluate_onnx_signals(
                &rows,
                &signals,
                std::iter::once(0..32),
                true,
                &sealed_evaluation_protocol(),
            )
            .unwrap();
        sealed.validate().unwrap();
        let sealed_revision_id =
            sealed_evaluation_revision_id("candidate-1", ONNX_SEALED_HOLDOUT_EVALUATOR_VERSION);
        let candidate_hash = {
            let mut store = AlphaStore::open(&db).unwrap();
            let lineage = store.mission_lineage("mission-1").unwrap();
            let candidate_hash = lineage.candidates[0].content_hash.clone();
            let sealed_payload = |candidate_hash: &str| {
                serde_json::json!({
                    "mission_id": "mission-1",
                    "candidate_content_hash": candidate_hash,
                    "dataset_manifest_id": "dataset-1",
                    "evaluation_protocol_hash": sealed.evaluation_protocol_hash.clone(),
                    "evaluation": sealed.clone(),
                })
            };
            store
                .put_registry_revision(&RegistryRevision {
                    revision_id: sealed_revision_id.clone(),
                    registry_kind: "sealed_evaluation".to_string(),
                    asset_id: "candidate-1".to_string(),
                    parent_revision_id: None,
                    payload: sealed_payload(&candidate_hash),
                    created_at: Utc::now(),
                })
                .unwrap();
            candidate_hash
        };

        let report = candidate_show_report(&candidate_show_args(&db)).unwrap();
        let shown_sealed = &report["sealed_evaluation"];
        assert_eq!(shown_sealed["revision_id"], sealed_revision_id);
        assert_eq!(shown_sealed["registry_kind"], "sealed_evaluation");
        assert_eq!(
            shown_sealed["payload"]["candidate_content_hash"],
            candidate_hash
        );
        assert_eq!(
            shown_sealed["payload"]["evaluation"],
            serde_json::to_value(&sealed).unwrap()
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn candidate_show_rejects_a_sealed_evaluation_bound_to_another_identity() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("alpha.duckdb");
        let (payload, protocol_hash) = candidate_show_evaluation_payload(true);
        seed_candidate_show_store(&db, payload, protocol_hash);

        let (rows, signals) = candidate_show_rows(true);
        let sealed = FormulaEvaluator::for_mission(&research_mission())
            .unwrap()
            .evaluate_onnx_signals(
                &rows,
                &signals,
                std::iter::once(0..32),
                true,
                &sealed_evaluation_protocol(),
            )
            .unwrap();
        let mut store = AlphaStore::open(&db).unwrap();
        store
            .put_registry_revision(&RegistryRevision {
                revision_id: sealed_evaluation_revision_id(
                    "candidate-1",
                    ONNX_SEALED_HOLDOUT_EVALUATOR_VERSION,
                ),
                registry_kind: "sealed_evaluation".to_string(),
                asset_id: "candidate-1".to_string(),
                parent_revision_id: None,
                payload: serde_json::json!({
                    "mission_id": "mission-1",
                    "candidate_content_hash": "0".repeat(64),
                    "dataset_manifest_id": "dataset-1",
                    "evaluation_protocol_hash": sealed.evaluation_protocol_hash.clone(),
                    "evaluation": sealed,
                }),
                created_at: Utc::now(),
            })
            .unwrap();
        drop(store);

        assert!(candidate_show_report(&candidate_show_args(&db))
            .unwrap_err()
            .to_string()
            .contains("does not match candidate identity"));
    }

    #[test]
    fn derives_the_feedback_public_key_without_exposing_private_material() {
        let private = hex::encode([7_u8; 32]);
        let output = feedback_public_key_json("runtime-feedback-1", &private).unwrap();
        let parsed: BTreeMap<String, String> = serde_json::from_str(&output).unwrap();
        let expected = SigningKey::from_bytes(&[7_u8; 32]).verifying_key();

        assert_eq!(
            parsed.get("runtime-feedback-1"),
            Some(&hex::encode(expected.to_bytes()))
        );
        assert!(!output.contains(&private));
    }

    #[test]
    fn rejects_invalid_feedback_key_inputs() {
        assert!(feedback_public_key_json("", &hex::encode([7_u8; 32])).is_err());
        assert!(feedback_public_key_json("runtime-feedback-1", "not-hex").is_err());
        assert!(feedback_public_key_json("runtime-feedback-1", "00").is_err());
    }

    mod e2e_governance_tests {
        use super::*;
        use crate::{
            cli::{DatasetArgs, ValidationArgs},
            data_mission,
        };
        use ::governance::attribution::{AttributionKind, AttributionMode, AttributionOutcome};
        use ::governance::LiveSmallEligibilityEvidence;
        use alpha_domain::{
            runtime_stage_is_healthy, CandidateArtifact, EngineKind, IterationVerdict,
            MissionStatus, MissionTerminalReason, ResearchIteration, SearchBudgetUsage,
            SEALED_HOLDOUT_EVALUATOR_VERSION,
        };
        use alpha_engine::{
            evaluation::prepare_dataset,
            formula_evaluator::{FormulaEvaluator, WALK_FORWARD_EVALUATOR_VERSION},
            CandidateEvaluation, CandidateEvaluator, EngineProposal, EvaluationMetrics,
            FoldEvaluationMetrics, FoldPredictiveMetrics, PredictiveMetrics,
        };
        use alpha_store::{ApprovalRecord, EvaluationRecord, RegistryRevision};
        use hft_cex_research_input::ohlcv::{
            CandleInterval, DatasetManifest, DatasetTimeBounds, OhlcvTraceRow, QualityReport,
        };

        #[expect(
            clippy::disallowed_methods,
            reason = "legacy research harness wall-clock boundary"
        )]
        fn temp_db_path(name: &str) -> PathBuf {
            std::env::temp_dir().join(format!(
                "{name}-{}-{}.duckdb",
                std::process::id(),
                Utc::now().timestamp_nanos_opt().unwrap()
            ))
        }

        fn default_validation_args() -> ValidationArgs {
            ValidationArgs {
                initial_train_rows: 1,
                validation_rows: 30,
                fold_count: 2,
                purge_rows: 1,
                embargo_rows: 0,
                sealed_holdout_rows: 30,
                independent_selection_rows: None,
                calendar_binding_json: None,
                fee_bps: 1.0,
                rebate_bps: 0.0,
                funding_bps: 0.0,
                latency_bps: 0.5,
                slippage_bps: 0.0,
                cross_spread: false,
                position_notional_usd: 0.0,
                capacity_depth_levels: 0,
                max_book_depth_fraction: 0.0,
                label_horizon_buckets: 1,
                observation_frequency_millis: 60_000,
            }
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "legacy research harness wall-clock boundary"
        )]
        fn governed_dataset_fixture(mission_id: &str) -> (PathBuf, PathBuf, DatasetManifest) {
            let directory = std::env::temp_dir().join(format!(
                "alpha-governance-e2e-{}-{}",
                std::process::id(),
                Utc::now().timestamp_nanos_opt().unwrap()
            ));
            std::fs::create_dir_all(&directory).unwrap();
            let created_at = Utc::now();
            let start = created_at - Duration::minutes(500);
            let rows = (0..500)
                .scan(100.0_f64, |close, index| {
                    let return_rate = if (index / 3) % 2 == 0 { 0.01 } else { -0.01 };
                    *close *= 1.0 + return_rate;
                    let close = *close;
                    let open = close / (1.0 + return_rate);
                    let event_time = start + Duration::minutes(i64::from(index));
                    let available_time = event_time + Duration::minutes(1);
                    Some(OhlcvTraceRow {
                        event_time,
                        exchange_time: available_time - Duration::milliseconds(1),
                        receive_time: created_at,
                        available_time,
                        ingestion_time: created_at,
                        source: "binance-public".to_string(),
                        schema_version: "binance-kline-v2".to_string(),
                        quality_flags: vec![],
                        symbol: "BTCUSDT".to_string(),
                        interval: CandleInterval::OneMinute,
                        open,
                        high: open.max(close) * 1.001,
                        low: open.min(close) * 0.999,
                        close,
                        volume: 1.0,
                    })
                })
                .collect::<Vec<_>>();
            let mut bytes = Vec::new();
            for row in &rows {
                serde_json::to_writer(&mut bytes, row).unwrap();
                bytes.push(b'\n');
            }
            let artifact_sha256 = hex::encode(Sha256::digest(&bytes));
            let artifact_path = directory.join(format!("{artifact_sha256}.jsonl"));
            std::fs::write(&artifact_path, bytes).unwrap();
            let manifest = DatasetManifest {
                manifest_id: format!("dataset-{artifact_sha256}"),
                mission_id: mission_id.to_string(),
                source_id: "binance-public".to_string(),
                symbol: "BTCUSDT".to_string(),
                schema_version: "binance-kline-v2".to_string(),
                interval: CandleInterval::OneMinute,
                time_bounds: DatasetTimeBounds {
                    first_event_time: rows.first().unwrap().event_time,
                    last_event_time: rows.last().unwrap().event_time,
                    last_exchange_time: rows.last().unwrap().exchange_time,
                    first_receive_time: rows.first().unwrap().receive_time,
                    last_receive_time: rows.last().unwrap().receive_time,
                    first_available_time: rows.first().unwrap().available_time,
                    last_available_time: rows.last().unwrap().available_time,
                    first_ingestion_time: rows.first().unwrap().ingestion_time,
                    last_ingestion_time: rows.last().unwrap().ingestion_time,
                },
                artifact_path,
                artifact_sha256,
                quality: QualityReport {
                    rows: rows.len(),
                    parse_failures: 0,
                    non_monotonic_events: 0,
                    non_finite_values: 0,
                    duplicate_timestamps: 0,
                    interval_gaps: 0,
                    open_or_partial_candles: 0,
                    point_in_time_violations: 0,
                    invalid_ohlc_rows: 0,
                    non_positive_price_rows: 0,
                    negative_volume_rows: 0,
                    latest_candle_age_millis: 1,
                    max_staleness_millis: 120_000,
                    stale: false,
                },
                created_at,
            };
            let manifest_path = directory.join("manifest.json");
            hft_research_artifacts::write_json_atomic(&manifest_path, &manifest).unwrap();
            (directory, manifest_path, manifest)
        }

        fn mission_fixture(now: DateTime<Utc>, mission_id: &str) -> ResearchMission {
            serde_json::from_value(serde_json::json!({
                "mission_id": mission_id,
                "objective": "verify governed handoff",
                "hypothesis_scope": "fixture",
                "mutable_scope": ["factor_ast"],
                "dataset_manifest_id": "dataset-governed",
                "baseline_artifact_id": null,
                "validation_mode": "MissionValidator",
                "validator_spec": {},
                "search_budget": {
                    "max_candidates": 1,
                    "max_expansions": 1,
                    "max_tokens": 0,
                    "max_seconds": 1
                },
                "completion_policy": {"min_kept_candidates": 1},
                "prompt_snapshot_id": null,
                "search_policy_snapshot_id": "policy-1",
                "status": "Pending",
                "terminal_reason": null,
                "created_at": now,
                "updated_at": now
            }))
            .unwrap()
        }

        fn canonical_evaluation(version: &str, max_candidates: usize) -> CandidateEvaluation {
            let evaluator = FormulaEvaluator::for_trials(max_candidates).unwrap();
            let fold_count = if version == WALK_FORWARD_EVALUATOR_VERSION {
                2
            } else {
                1
            };
            let folds = (1..=fold_count)
                .map(|fold_index| FoldEvaluationMetrics {
                    fold_index,
                    row_count: 30,
                    trade_count: 30,
                    total_turnover: 30.0,
                    mean_net_return: 0.001,
                    cumulative_net_return: 0.03,
                    max_drawdown: 0.01,
                    net_sharpe: 1.0,
                    raw_score: 2.0,
                    max_book_depth_fraction: None,
                })
                .collect::<Vec<_>>();
            let predictive = PredictiveMetrics::from_folds(
                (1..=fold_count)
                    .map(|fold_index| FoldPredictiveMetrics {
                        fold_index,
                        row_count: 30,
                        time_series_ic: Some(0.1),
                        time_series_rank_ic: Some(0.1),
                    })
                    .collect(),
            );
            let protocol = EvaluationProtocolV1::new(
                EvaluationWalkForwardV1 {
                    initial_train_rows: 1,
                    validation_rows: 30,
                    fold_count: 2,
                    purge_rows: 1,
                    embargo_rows: 0,
                    sealed_holdout_rows: 30,
                },
                EvaluationCostsV1 {
                    fee_bps: 1.0,
                    rebate_bps: 0.0,
                    funding_bps: 0.0,
                    latency_bps: 0.5,
                    slippage_bps: 0.0,
                    cross_spread: false,
                    position_notional_usd: 0.0,
                    capacity_depth_levels: 0,
                    max_book_depth_fraction: 0.0,
                },
                EvaluationLabelSpecV1 {
                    horizon_buckets: 1,
                    observation_frequency_millis: 60_000,
                },
            )
            .unwrap();
            let protocol_hash = protocol.content_hash().unwrap();
            CandidateEvaluation {
                passed: true,
                score: 2.0,
                failure_reasons: vec![],
                evaluator_version: version.to_string(),
                evaluator_config: evaluator.config_evidence().unwrap(),
                evaluation_protocol: Some(protocol),
                evaluation_protocol_hash: Some(protocol_hash),
                metrics: EvaluationMetrics {
                    predictive,
                    row_count: 30 * fold_count,
                    trade_count: 30 * fold_count,
                    total_turnover: 30.0 * fold_count as f64,
                    mean_net_return: 0.001,
                    cumulative_net_return: 0.03 * fold_count as f64,
                    max_drawdown: 0.01,
                    net_sharpe: 1.0,
                    raw_score: 2.0,
                    adjusted_score: 2.0,
                    folds,
                },
            }
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "legacy research harness wall-clock boundary"
        )]
        fn create_completed_mission_with_engine_and_dataset(
            db: &Path,
            mission_id: &str,
            candidate_id: &str,
            engine: EngineKind,
            dataset: &DatasetManifest,
        ) {
            let now = Utc::now();
            let mut store = AlphaStore::open(db).unwrap();
            let mut mission = mission_fixture(now, mission_id);
            mission.dataset_manifest_id =
                serde_json::from_value(serde_json::json!(dataset.manifest_id)).unwrap();
            store.create_mission(&mission).unwrap();
            store
                .put_registry_revision(&RegistryRevision {
                    revision_id: dataset.manifest_id.clone(),
                    registry_kind: "dataset".to_string(),
                    asset_id: dataset.symbol.clone(),
                    parent_revision_id: None,
                    payload: serde_json::to_value(dataset).unwrap(),
                    created_at: dataset.created_at,
                })
                .unwrap();
            let evaluation_id = format!("evaluation-{mission_id}");
            let iteration = ResearchIteration {
                iteration_id: format!("iteration-{mission_id}"),
                mission_id: mission_id.to_string(),
                parent_candidate_ids: vec![],
                engine,
                hypothesis: "fixture candidate".to_string(),
                candidate_artifact_id: Some(candidate_id.to_string()),
                evaluation_artifact_id: Some(evaluation_id.clone()),
                budget_usage: SearchBudgetUsage::default(),
                verdict: IterationVerdict::Keep,
                failure_class: None,
                failure_explanation: None,
                created_at: now,
            };
            let candidate: CandidateArtifact = serde_json::from_value(serde_json::json!({
                "Formula": {"Terminal": {"Field": "mid_price"}}
            }))
            .unwrap();
            let evaluation = canonical_evaluation(
                WALK_FORWARD_EVALUATOR_VERSION,
                mission.search_budget.max_candidates,
            );
            let evaluation = EvaluationRecord {
                evaluation_id,
                mission_id: mission_id.to_string(),
                candidate_id: candidate_id.to_string(),
                dataset_manifest_id: mission.dataset_manifest_id.as_str().to_string(),
                evaluation_protocol_hash: evaluation.evaluation_protocol_hash.clone().unwrap(),
                payload: serde_json::to_value(evaluation).unwrap(),
                created_at: now,
            };
            store
                .append_iteration(
                    &iteration,
                    Some((candidate_id, &candidate)),
                    Some(&evaluation),
                )
                .unwrap();
            store
                .transition_mission(mission_id, MissionStatus::Running, now)
                .unwrap();
            store
                .finish_mission(
                    mission_id,
                    MissionTerminalReason::CompletionPolicySatisfied { kept_candidates: 1 },
                    now,
                )
                .unwrap();
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "legacy research harness wall-clock boundary"
        )]
        fn add_sealed_holdout_pass(db: &Path, mission_id: &str, candidate_id: &str) {
            let mut store = AlphaStore::open(db).unwrap();
            let dataset_manifest_id = store
                .get_mission(mission_id)
                .unwrap()
                .dataset_manifest_id
                .as_str()
                .to_string();
            let candidate_hash = store
                .mission_lineage(mission_id)
                .unwrap()
                .candidates
                .into_iter()
                .find(|candidate| candidate.candidate_id == candidate_id)
                .unwrap()
                .content_hash;
            let evaluation = canonical_evaluation(SEALED_HOLDOUT_EVALUATOR_VERSION, 1);
            let evaluation_protocol_hash = evaluation
                .evaluation_protocol_hash
                .as_deref()
                .unwrap()
                .to_string();
            store
                .put_registry_revision(&RegistryRevision {
                    revision_id: sealed_evaluation_revision_id(
                        candidate_id,
                        SEALED_HOLDOUT_EVALUATOR_VERSION,
                    ),
                    registry_kind: "sealed_evaluation".to_string(),
                    asset_id: candidate_id.to_string(),
                    parent_revision_id: None,
                    payload: serde_json::json!({
                        "mission_id": mission_id,
                        "candidate_content_hash": candidate_hash,
                        "dataset_manifest_id": dataset_manifest_id,
                        "evaluation_protocol_hash": evaluation_protocol_hash,
                        "evaluation": evaluation,
                    }),
                    created_at: Utc::now(),
                })
                .unwrap();
        }

        fn persist_governed_runtime_deployment(
            db: &Path,
            directory: &Path,
            candidate_id: &str,
            mode: AttributionMode,
            now: DateTime<Utc>,
        ) -> (String, String) {
            let mut store = AlphaStore::open(db).unwrap();
            let promotion = store
                .get_promotion(&format!("promotion:{candidate_id}"))
                .unwrap();
            let bundle = store
                .get_strategy_bundle(&promotion.record.bundle_id)
                .unwrap();
            let (suffix, intent, approval_class) = match mode {
                AttributionMode::Paper => {
                    ("paper", AllowedIntentType::StartPaper, ApprovalClass::Paper)
                }
                AttributionMode::Shadow => (
                    "shadow",
                    AllowedIntentType::StartShadow,
                    ApprovalClass::Shadow,
                ),
                AttributionMode::LiveSmall => panic!("test does not activate live-small"),
            };
            let deployment_id = format!("deployment-{candidate_id}-{suffix}");
            let approval_id = format!("approval-{suffix}");
            let envelope = DeploymentEnvelope {
                deployment_id: deployment_id.clone(),
                asset_revision_id: candidate_id.to_string(),
                promotion_id: promotion.record.promotion_id.clone(),
                promotion_manifest_hash: promotion.content_hash,
                bundle_id: bundle.bundle_id.clone(),
                bundle_hash: bundle.to_runtime_bundle().unwrap().bundle_hash,
                runtime_config_hash: "d".repeat(64),
                risk_policy_hash: "e".repeat(64),
                account_id: "account-e2e".to_string(),
                venue: "binance".to_string(),
                instruments: vec!["BTCUSDT".to_string()],
                allowed_intent_types: vec![intent],
                max_notional: 100.0,
                max_symbol_exposure: 50.0,
                max_order_size: 10.0,
                max_slippage_bps: 2.0,
                valid_from: now - Duration::minutes(1),
                expires_at: now + Duration::minutes(30),
                nonce: format!("nonce-{candidate_id}-{suffix}"),
                approval_class,
                approval_signatures: vec![approval_id.clone()],
                payload_hash: String::new(),
            };
            store
                .record_approval(&ApprovalRecord {
                    approval_id,
                    approval_class: suffix.to_string(),
                    subject_id: promotion.record.promotion_id,
                    payload: serde_json::json!({
                        "scope_hash": deployment_scope_hash(&envelope).unwrap(),
                    }),
                    signer_id: Some(format!("risk-officer-{suffix}")),
                    valid_from: Some(now - Duration::minutes(1)),
                    expires_at: Some(now + Duration::minutes(30)),
                    revoked_at: None,
                    revoked_by: None,
                    revocation_reason: None,
                    created_at: now - Duration::minutes(1),
                })
                .unwrap();
            drop(store);

            let envelope_path = directory.join(format!("{suffix}-envelope.json"));
            let signing_key_path = directory.join(format!("{suffix}-signing-key.hex"));
            let signed_path = directory.join(format!("{suffix}-signed.json"));
            hft_research_artifacts::write_json_atomic(&envelope_path, &envelope).unwrap();
            std::fs::write(&signing_key_path, hex::encode([9_u8; 32])).unwrap();
            sign_deployment(SignDeploymentArgs {
                db: db.to_path_buf(),
                envelope: envelope_path,
                signing_key: signing_key_path,
                key_id: "test-key".to_string(),
                output: signed_path,
            })
            .unwrap();
            (deployment_id, bundle.bundle_id)
        }

        fn runtime_health_events(
            deployment_id: &str,
            candidate_id: &str,
            strategy_id: &str,
            mode: AttributionMode,
            now: DateTime<Utc>,
        ) -> Vec<RuntimeAttributionEvent> {
            vec![
                RuntimeAttributionEvent {
                    event_id: format!("{deployment_id}:activation"),
                    deployment_id: deployment_id.to_string(),
                    asset_revision_id: candidate_id.to_string(),
                    mission_id: None,
                    mode: mode.clone(),
                    outcome: AttributionOutcome::Activated,
                    kind: AttributionKind::Activation,
                    strategy_id: None,
                    order_id: None,
                    account_id: None,
                    venue: None,
                    symbol: None,
                    metrics: BTreeMap::from([(
                        "sealed_execution_cost_coverage_required".to_string(),
                        1.0,
                    )]),
                    reason: None,
                    observed_at: now,
                },
                RuntimeAttributionEvent {
                    event_id: format!("{deployment_id}:portfolio"),
                    deployment_id: deployment_id.to_string(),
                    asset_revision_id: candidate_id.to_string(),
                    mission_id: None,
                    mode: mode.clone(),
                    outcome: AttributionOutcome::Healthy,
                    kind: AttributionKind::PortfolioSnapshot,
                    strategy_id: Some(strategy_id.to_string()),
                    order_id: None,
                    account_id: Some("account-e2e".to_string()),
                    venue: Some("binance".to_string()),
                    symbol: Some("BTCUSDT".to_string()),
                    metrics: BTreeMap::from([
                        ("gross_pnl_coverage_complete".to_string(), 1.0),
                        ("fee_coverage_complete".to_string(), 1.0),
                        ("execution_cost_coverage_complete".to_string(), 1.0),
                        ("mark_coverage_complete".to_string(), 1.0),
                    ]),
                    reason: None,
                    observed_at: now + Duration::seconds(1),
                },
                RuntimeAttributionEvent {
                    event_id: format!("{deployment_id}:fill"),
                    deployment_id: deployment_id.to_string(),
                    asset_revision_id: candidate_id.to_string(),
                    mission_id: None,
                    mode,
                    outcome: AttributionOutcome::Healthy,
                    kind: AttributionKind::Fill,
                    strategy_id: Some(strategy_id.to_string()),
                    order_id: Some(format!("order-{deployment_id}")),
                    account_id: Some("account-e2e".to_string()),
                    venue: Some("binance".to_string()),
                    symbol: Some("BTCUSDT".to_string()),
                    metrics: BTreeMap::from([("fill_quantity".to_string(), 1.0)]),
                    reason: None,
                    observed_at: now + Duration::seconds(2),
                },
            ]
        }

        #[test]
        #[expect(
            clippy::disallowed_methods,
            reason = "legacy research harness wall-clock boundary"
        )]
        fn legacy_sealed_record_is_not_reported_as_an_idempotent_current_evaluation() {
            let db = temp_db_path("alpha-governance-legacy-sealed");
            let mission_id = "mission-governed";
            let candidate_id = "candidate-1";
            let (directory, manifest_path, manifest) = governed_dataset_fixture(mission_id);
            create_completed_mission_with_engine_and_dataset(
                &db,
                mission_id,
                candidate_id,
                EngineKind::ManualSeed,
                &manifest,
            );
            let mut store = AlphaStore::open(&db).unwrap();
            let candidate_hash = store.mission_lineage(mission_id).unwrap().candidates[0]
                .content_hash
                .clone();
            store
                .put_registry_revision(&RegistryRevision {
                    revision_id: sealed_evaluation_revision_id(
                        candidate_id,
                        SEALED_HOLDOUT_EVALUATOR_VERSION,
                    ),
                    registry_kind: "sealed_evaluation".to_string(),
                    asset_id: candidate_id.to_string(),
                    parent_revision_id: None,
                    payload: serde_json::json!({
                        "mission_id": mission_id,
                        "candidate_content_hash": candidate_hash,
                        "dataset_manifest_id": manifest.manifest_id,
                        "evaluation": {
                            "passed": true,
                            "score": 1.0,
                            "failure_reasons": [],
                            "evaluator_version": "sealed-holdout-v1"
                        }
                    }),
                    created_at: Utc::now(),
                })
                .unwrap();
            drop(store);

            let error = evaluate(EvaluateArgs {
                db: db.clone(),
                mission_id: mission_id.to_string(),
                candidate_id: candidate_id.to_string(),
                model_root: None,
                dataset: DatasetArgs {
                    dataset_manifest: manifest_path,
                    validation: default_validation_args(),
                },
            })
            .unwrap_err();
            assert!(
                format!("{error:#}").contains("legacy or malformed"),
                "unexpected error: {error:#}"
            );
            let store = AlphaStore::open_read_only(&db).unwrap();
            assert!(
                matches!(
                    store.get_registry_revision(&format!(
                        "mission-evaluation-protocol:{mission_id}"
                    )),
                    Err(StoreError::NotFound)
                ),
                "rejecting a legacy sealed record must not bind an evaluation protocol"
            );
            drop(store);
            let _ = std::fs::remove_file(db);
            let _ = std::fs::remove_dir_all(directory);
        }

        #[test]
        fn public_evaluate_cannot_read_sealed_holdout_without_a_global_claim() {
            let db = temp_db_path("alpha-evaluate-no-claim");
            let mission_id = "mission-governed";
            let candidate_id = "candidate-1";
            let (directory, manifest_path, manifest) = governed_dataset_fixture(mission_id);
            create_completed_mission_with_engine_and_dataset(
                &db,
                mission_id,
                candidate_id,
                EngineKind::ManualSeed,
                &manifest,
            );
            let error = evaluate(EvaluateArgs {
                db: db.clone(),
                mission_id: mission_id.to_string(),
                candidate_id: candidate_id.to_string(),
                model_root: None,
                dataset: DatasetArgs {
                    dataset_manifest: manifest_path,
                    validation: default_validation_args(),
                },
            })
            .unwrap_err();
            assert!(
                format!("{error:#}").contains("global create-once claim"),
                "unexpected error: {error:#}"
            );
            let store = AlphaStore::open_read_only(&db).unwrap();
            assert!(
                matches!(
                    store.get_registry_revision(&format!(
                        "mission-evaluation-protocol:{mission_id}"
                    )),
                    Err(StoreError::NotFound)
                ),
                "failed public evaluate must not bind an evaluation protocol"
            );
            drop(store);
            let _ = std::fs::remove_file(db);
            let _ = std::fs::remove_dir_all(directory);
        }

        #[test]
        fn offline_rl_candidate_remains_lab_only_with_sealed_evidence_present() {
            let db = temp_db_path("alpha-governance-offline-rl-lab");
            let mission_id = "mission-governed";
            let candidate_id = "candidate-rl";
            let (directory, manifest_path, manifest) = governed_dataset_fixture(mission_id);
            create_completed_mission_with_engine_and_dataset(
                &db,
                mission_id,
                candidate_id,
                EngineKind::OfflineReinforcementLearning,
                &manifest,
            );
            add_sealed_holdout_pass(&db, mission_id, candidate_id);
            assert_eq!(
                AlphaStore::open_read_only(&db)
                    .unwrap()
                    .sealed_passed_candidate_for_mission(mission_id)
                    .unwrap(),
                None
            );

            let error = evaluate(EvaluateArgs {
                db: db.clone(),
                mission_id: mission_id.to_string(),
                candidate_id: candidate_id.to_string(),
                model_root: None,
                dataset: DatasetArgs {
                    dataset_manifest: manifest_path,
                    validation: default_validation_args(),
                },
            })
            .unwrap_err();
            assert!(format!("{error:#}").contains("lab search-policy output"));
            let _ = std::fs::remove_file(db);
            let _ = std::fs::remove_dir_all(directory);
        }

        #[test]
        #[expect(
            clippy::disallowed_methods,
            reason = "legacy research harness wall-clock boundary"
        )]
        fn governed_evidence_reaches_live_small_eligibility_without_live_activation() {
            let candidate_id = "candidate-e2e";
            let mission_id = "mission-e2e";
            let db = temp_db_path("alpha-governance-e2e");
            let (directory, manifest_path, manifest) = governed_dataset_fixture(mission_id);
            let now = Utc::now();
            let mut research_mission = mission_fixture(now, mission_id);
            research_mission.dataset_manifest_id =
                serde_json::from_value(serde_json::json!(manifest.manifest_id)).unwrap();
            let candidate: CandidateArtifact = serde_json::from_value(serde_json::json!({
                "Formula": {"Terminal": {"Field": "bar_return"}}
            }))
            .unwrap();
            let dataset_args = DatasetArgs {
                dataset_manifest: manifest_path,
                validation: ValidationArgs {
                    initial_train_rows: 100,
                    validation_rows: 96,
                    fold_count: 3,
                    purge_rows: 1,
                    embargo_rows: 1,
                    sealed_holdout_rows: 96,
                    independent_selection_rows: None,
                    calendar_binding_json: None,
                    fee_bps: 0.0,
                    rebate_bps: 0.0,
                    funding_bps: 0.0,
                    latency_bps: 0.0,
                    slippage_bps: 0.0,
                    cross_spread: false,
                    position_notional_usd: 0.0,
                    capacity_depth_levels: 0,
                    max_book_depth_fraction: 0.0,
                    label_horizon_buckets: 1,
                    observation_frequency_millis: 60_000,
                },
            };
            let research_rows = data_mission::load_research_rows(&manifest, 0.0, 0.0, 0.0).unwrap();
            let prepared = prepare_dataset(
                research_rows,
                &dataset_args
                    .validation
                    .evaluation_protocol(&EvaluationLabelSpecV1 {
                        horizon_buckets: 1,
                        observation_frequency_millis: 60_000,
                    })
                    .unwrap(),
            )
            .unwrap();
            let walk_forward_evaluation =
                FormulaEvaluator::for_trials(research_mission.search_budget.max_candidates)
                    .unwrap()
                    .evaluate(
                        &EngineProposal {
                            candidate_id: candidate_id.to_string(),
                            hypothesis: "positive momentum persists".to_string(),
                            artifact: candidate.clone(),
                            expansions: 0,
                            tokens: 0,
                            elapsed_ms: 0,
                        },
                        &prepared.engine_context(),
                    )
                    .unwrap();
            assert!(walk_forward_evaluation.passed);
            let evaluation_id = "evaluation-e2e".to_string();
            let iteration = ResearchIteration {
                iteration_id: "iteration-e2e".to_string(),
                mission_id: mission_id.to_string(),
                parent_candidate_ids: vec![],
                engine: EngineKind::ManualSeed,
                hypothesis: "positive momentum persists".to_string(),
                candidate_artifact_id: Some(candidate_id.to_string()),
                evaluation_artifact_id: Some(evaluation_id.clone()),
                budget_usage: SearchBudgetUsage::default(),
                verdict: IterationVerdict::Keep,
                failure_class: None,
                failure_explanation: None,
                created_at: now,
            };
            let evaluation = EvaluationRecord {
                evaluation_id,
                mission_id: mission_id.to_string(),
                candidate_id: candidate_id.to_string(),
                dataset_manifest_id: research_mission.dataset_manifest_id.as_str().to_string(),
                evaluation_protocol_hash: walk_forward_evaluation
                    .evaluation_protocol_hash
                    .clone()
                    .unwrap(),
                payload: serde_json::to_value(walk_forward_evaluation).unwrap(),
                created_at: now,
            };
            let walk_forward_protocol_hash = evaluation.evaluation_protocol_hash.clone();
            {
                let mut store = AlphaStore::open(&db).unwrap();
                store
                    .put_registry_revision(&RegistryRevision {
                        revision_id: manifest.manifest_id.clone(),
                        registry_kind: "dataset".to_string(),
                        asset_id: manifest.symbol.clone(),
                        parent_revision_id: None,
                        payload: serde_json::to_value(&manifest).unwrap(),
                        created_at: manifest.created_at,
                    })
                    .unwrap();
                store.create_mission(&research_mission).unwrap();
                store
                    .append_iteration(
                        &iteration,
                        Some((candidate_id, &candidate)),
                        Some(&evaluation),
                    )
                    .unwrap();
                store
                    .transition_mission(mission_id, MissionStatus::Running, now)
                    .unwrap();
                store
                    .finish_mission(
                        mission_id,
                        MissionTerminalReason::CompletionPolicySatisfied { kept_candidates: 1 },
                        now,
                    )
                    .unwrap();
            }

            let error = evaluate(EvaluateArgs {
                db: db.clone(),
                mission_id: mission_id.to_string(),
                candidate_id: candidate_id.to_string(),
                model_root: None,
                dataset: dataset_args.clone(),
            })
            .unwrap_err();
            assert!(
                format!("{error:#}").contains("global create-once claim"),
                "unexpected error: {error:#}"
            );
            let sealed_evaluation = FormulaEvaluator::for_mission(&research_mission)
                .unwrap()
                .evaluate_sealed(
                    &EngineProposal {
                        candidate_id: candidate_id.to_string(),
                        hypothesis: "positive momentum persists".to_string(),
                        artifact: candidate.clone(),
                        expansions: 0,
                        tokens: 0,
                        elapsed_ms: 0,
                    },
                    &prepared,
                )
                .unwrap();
            let candidate_hash = AlphaStore::open(&db)
                .unwrap()
                .mission_lineage(mission_id)
                .unwrap()
                .candidates
                .into_iter()
                .find(|stored| stored.candidate_id == candidate_id)
                .unwrap()
                .content_hash;
            {
                let mut store = AlphaStore::open(&db).unwrap();
                store
                    .bind_mission_evaluation_protocol(
                        mission_id,
                        true,
                        &dataset_args
                            .validation
                            .evaluation_protocol(&EvaluationLabelSpecV1 {
                                horizon_buckets: 1,
                                observation_frequency_millis: 60_000,
                            })
                            .unwrap(),
                        Utc::now(),
                    )
                    .unwrap();
                store
                    .put_registry_revision(&RegistryRevision {
                        revision_id: sealed_evaluation_revision_id(
                            candidate_id,
                            SEALED_HOLDOUT_EVALUATOR_VERSION,
                        ),
                        registry_kind: "sealed_evaluation".to_string(),
                        asset_id: candidate_id.to_string(),
                        parent_revision_id: None,
                        payload: serde_json::json!({
                            "mission_id": mission_id,
                            "candidate_content_hash": candidate_hash,
                            "dataset_manifest_id": research_mission.dataset_manifest_id.as_str(),
                            "evaluation_protocol_hash": walk_forward_protocol_hash,
                            "evaluation": sealed_evaluation,
                        }),
                        created_at: Utc::now(),
                    })
                    .unwrap();
            }
            evaluate(EvaluateArgs {
                db: db.clone(),
                mission_id: mission_id.to_string(),
                candidate_id: candidate_id.to_string(),
                model_root: None,
                dataset: dataset_args,
            })
            .expect("the same evaluation protocol must reuse sealed evidence idempotently");
            promote(PromoteArgs {
                db: db.clone(),
                mission_id: mission_id.to_string(),
                candidate_id: candidate_id.to_string(),
                promotion_id: None,
                bundle_out: None,
                model_root: None,
            })
            .unwrap();
            promote(PromoteArgs {
                db: db.clone(),
                mission_id: mission_id.to_string(),
                candidate_id: candidate_id.to_string(),
                promotion_id: None,
                bundle_out: None,
                model_root: None,
            })
            .expect("an exact promotion replay must be idempotent");
            {
                let store = AlphaStore::open(&db).unwrap();
                let promotion = store
                    .get_promotion(&format!("promotion:{candidate_id}"))
                    .unwrap();
                let bundle = store
                    .get_strategy_bundle(&promotion.record.bundle_id)
                    .unwrap();
                let sealed = store
                    .get_registry_revision(&promotion.record.sealed_evaluation_id)
                    .unwrap();
                let evaluation = sealed.payload.get("evaluation").unwrap();
                let typed: CandidateEvaluation =
                    serde_json::from_value(evaluation.clone()).unwrap();
                typed.validate().unwrap();
                let (_, protocol_hash) = typed.protocol_binding().unwrap();
                assert_eq!(
                    sealed
                        .payload
                        .get("evaluation_protocol_hash")
                        .and_then(serde_json::Value::as_str),
                    Some(protocol_hash)
                );
                assert_eq!(bundle.evaluation_protocol_hash, protocol_hash);
                assert_eq!(
                    promotion.record.evaluation_protocol_hash,
                    bundle.evaluation_protocol_hash
                );
                assert_eq!(
                    bundle.evaluator_config_hash,
                    alpha_domain::canonical_json_hash(evaluation.get("evaluator_config").unwrap())
                        .unwrap()
                );
                assert_eq!(
                    bundle.evaluation_metrics_hash,
                    alpha_domain::canonical_json_hash(evaluation.get("metrics").unwrap()).unwrap()
                );
                assert_eq!(
                    promotion.record.evaluator_config_hash,
                    bundle.evaluator_config_hash
                );
                assert_eq!(
                    promotion.record.evaluation_metrics_hash,
                    bundle.evaluation_metrics_hash
                );
            }

            let mut events = Vec::new();
            let bundle_id;
            {
                let (paper_id, paper_bundle_id) = persist_governed_runtime_deployment(
                    &db,
                    &directory,
                    candidate_id,
                    AttributionMode::Paper,
                    now,
                );
                let (shadow_id, shadow_bundle_id) = persist_governed_runtime_deployment(
                    &db,
                    &directory,
                    candidate_id,
                    AttributionMode::Shadow,
                    now,
                );
                assert_eq!(paper_bundle_id, shadow_bundle_id);
                bundle_id = paper_bundle_id;
                let strategy_id = format!("{bundle_id}:BTCUSDT");
                events.extend(runtime_health_events(
                    &paper_id,
                    candidate_id,
                    &strategy_id,
                    AttributionMode::Paper,
                    now,
                ));
                events.extend(runtime_health_events(
                    &shadow_id,
                    candidate_id,
                    &strategy_id,
                    AttributionMode::Shadow,
                    now,
                ));
            }
            let feedback_path = directory.join("runtime-feedback.jsonl");
            let trusted_keys_path = directory.join("runtime-feedback-trusted-keys.json");
            let feedback_key = SigningKey::from_bytes(&[11_u8; 32]);
            let mut feedback = Vec::new();
            for event in &events {
                let signed = sign_runtime_attribution_event(
                    event.clone(),
                    "runtime-feedback-1",
                    &feedback_key,
                )
                .unwrap();
                serde_json::to_writer(&mut feedback, &signed).unwrap();
                feedback.push(b'\n');
            }
            std::fs::write(&feedback_path, feedback).unwrap();
            std::fs::write(
                &trusted_keys_path,
                serde_json::to_vec(&BTreeMap::from([(
                    "runtime-feedback-1".to_string(),
                    hex::encode(feedback_key.verifying_key().to_bytes()),
                )]))
                .unwrap(),
            )
            .unwrap();
            ingest_feedback_log(FeedbackLogArgs {
                db: db.clone(),
                log: feedback_path,
                trusted_keys: trusted_keys_path,
            })
            .unwrap();

            let mut store = AlphaStore::open(&db).unwrap();
            let promotion = store
                .get_promotion(&format!("promotion:{candidate_id}"))
                .unwrap();
            let evidence = LiveSmallEligibilityEvidence {
                candidate_id: candidate_id.to_string(),
                bundle_id: bundle_id.clone(),
                reconciliation_evidence_sha256: "a".repeat(64),
                reduce_only_exit_evidence_sha256: "b".repeat(64),
                shadow_soak_evidence_sha256: "c".repeat(64),
            };
            store
                .record_approval(&ApprovalRecord {
                    approval_id: "live-eligibility-e2e".to_string(),
                    approval_class: "human_live_small".to_string(),
                    subject_id: promotion.record.promotion_id,
                    payload: serde_json::json!({"eligibility": evidence}),
                    signer_id: Some("risk-officer-e2e".to_string()),
                    valid_from: Some(now),
                    expires_at: Some(now + Duration::minutes(30)),
                    revoked_at: None,
                    revoked_by: None,
                    revocation_reason: None,
                    created_at: now,
                })
                .unwrap();

            let attributions = store.runtime_attributions_for_mission(mission_id).unwrap();
            assert!(runtime_stage_is_healthy(
                &attributions,
                candidate_id,
                AttributionMode::Paper
            ));
            assert!(runtime_stage_is_healthy(
                &attributions,
                candidate_id,
                AttributionMode::Shadow
            ));
            assert!(attributions
                .iter()
                .all(|event| event.mode != AttributionMode::LiveSmall));
            assert_eq!(
                store
                    .sealed_passed_candidate_for_mission(mission_id)
                    .unwrap()
                    .as_deref(),
                Some(candidate_id)
            );
            assert_eq!(
                store
                    .live_small_eligibility_approval(
                        mission_id,
                        candidate_id,
                        now + Duration::seconds(5)
                    )
                    .unwrap()
                    .as_deref(),
                Some("live-eligibility-e2e")
            );
            drop(store);
            std::fs::remove_dir_all(directory).unwrap();
            let _ = std::fs::remove_file(&db);
            let _ = std::fs::remove_file(format!("{}.integrity-key", db.display()));
        }

        #[test]
        #[expect(
            clippy::disallowed_methods,
            reason = "legacy research harness wall-clock boundary"
        )]
        fn runtime_health_requires_one_deployment_to_carry_all_signals() {
            let now = Utc::now();
            let events = vec![
                RuntimeAttributionEvent {
                    event_id: "activation-1".to_string(),
                    deployment_id: "deployment-a".to_string(),
                    asset_revision_id: "candidate-1".to_string(),
                    mission_id: Some("mission-1".to_string()),
                    mode: AttributionMode::Paper,
                    outcome: AttributionOutcome::Activated,
                    kind: AttributionKind::Activation,
                    strategy_id: None,
                    order_id: None,
                    account_id: None,
                    venue: None,
                    symbol: None,
                    metrics: BTreeMap::new(),
                    reason: None,
                    observed_at: now,
                },
                RuntimeAttributionEvent {
                    event_id: "snapshot-1".to_string(),
                    deployment_id: "deployment-b".to_string(),
                    asset_revision_id: "candidate-1".to_string(),
                    mission_id: Some("mission-1".to_string()),
                    mode: AttributionMode::Paper,
                    outcome: AttributionOutcome::Healthy,
                    kind: AttributionKind::PortfolioSnapshot,
                    strategy_id: Some("strategy-1".to_string()),
                    order_id: None,
                    account_id: Some("account-1".to_string()),
                    venue: Some("binance".to_string()),
                    symbol: None,
                    metrics: BTreeMap::new(),
                    reason: None,
                    observed_at: now,
                },
                RuntimeAttributionEvent {
                    event_id: "fill-1".to_string(),
                    deployment_id: "deployment-b".to_string(),
                    asset_revision_id: "candidate-1".to_string(),
                    mission_id: Some("mission-1".to_string()),
                    mode: AttributionMode::Paper,
                    outcome: AttributionOutcome::Healthy,
                    kind: AttributionKind::Fill,
                    strategy_id: Some("strategy-1".to_string()),
                    order_id: Some("order-1".to_string()),
                    account_id: Some("account-1".to_string()),
                    venue: Some("binance".to_string()),
                    symbol: Some("BTCUSDT".to_string()),
                    metrics: BTreeMap::new(),
                    reason: None,
                    observed_at: now,
                },
            ];

            assert!(!runtime_stage_is_healthy(
                &events,
                "candidate-1",
                AttributionMode::Paper
            ));

            let mut same_deployment = events;
            same_deployment[0].deployment_id = "deployment-b".to_string();
            same_deployment[2].strategy_id = Some("strategy-2".to_string());
            assert!(!runtime_stage_is_healthy(
                &same_deployment,
                "candidate-1",
                AttributionMode::Paper
            ));
            same_deployment[2].strategy_id = Some("strategy-1".to_string());
            assert!(runtime_stage_is_healthy(
                &same_deployment,
                "candidate-1",
                AttributionMode::Paper
            ));
        }
    }
}
