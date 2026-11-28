//! Persistent, budgeted AutoResearch mission kernel.

pub mod label_precheck;

pub mod baselines;
pub mod campaign_diagnosis;
pub mod engines;
pub mod evaluation;
pub mod final_models;
pub mod formula_evaluator;
#[cfg(feature = "kernel")]
pub mod learning;
#[cfg(feature = "llm")]
pub mod llm;
pub mod market_encoder_study;
pub mod model_metrics;
pub mod prediction_diagnostics;
pub mod representation_plan;
pub mod sec_orderflow;
pub mod sequence_study;

#[cfg(feature = "kernel")]
use alpha_domain::{
    canonical_json_hash, IterationVerdict, MissionStatus, MissionTerminalReason, ResearchIteration,
    SearchBudgetLimit,
};
use alpha_domain::{CandidateArtifact, EngineKind};
pub use alpha_domain::{
    CandidateEvaluation, EvaluationMetrics, FoldEvaluationMetrics, FoldPredictiveMetrics,
    PredictiveMetrics,
};
#[cfg(feature = "kernel")]
use alpha_store::{AlphaStore, EvaluationRecord, MissionLineage, RunCheckpoint, StoreError};
#[cfg(feature = "kernel")]
use chrono::Utc;
#[cfg(feature = "kernel")]
use evaluation::PreparedDataset;
use evaluation::{EngineContext, ProposalContext};
use hft_factor_dsl::validate_live_formula;
use serde::{Deserialize, Serialize};
#[cfg(feature = "kernel")]
use thiserror::Error;

#[cfg(feature = "kernel")]
fn kernel_research_event(event: &str, details: serde_json::Value) {
    research_event("alpha-engine-kernel", event, details);
}

#[cfg(any(feature = "fitting", feature = "kernel"))]
pub(crate) fn research_event(component: &str, event: &str, details: serde_json::Value) {
    eprintln!(
        "{}",
        serde_json::json!({
            "schema_version": "monday.research_event.v1",
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "component": component,
            "event": event,
            "details": details,
        })
    );
}

#[derive(Debug, Error)]
#[cfg(feature = "kernel")]
pub enum EngineError {
    #[error("control-plane store failed: {0}")]
    Store(#[from] StoreError),
    #[error("mission is already terminal")]
    TerminalMission,
    #[error("proposal engine failed: {0}")]
    Proposal(String),
    #[error("candidate evaluator failed: {0}")]
    Evaluation(String),
    #[error("engine checkpoint failed: {0}")]
    Checkpoint(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineProposal {
    pub candidate_id: String,
    pub hypothesis: String,
    pub artifact: CandidateArtifact,
    pub expansions: u64,
    pub tokens: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistoricalObservation {
    pub proposal: EngineProposal,
    pub evaluation: CandidateEvaluation,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalEngineCheckpoint {
    pub kind: EngineKind,
    pub version: u32,
    pub state: serde_json::Value,
}

pub trait ProposalEngine {
    fn kind(&self) -> EngineKind;
    fn propose(
        &mut self,
        mission_id: &str,
        iteration_index: usize,
        context: &ProposalContext<'_>,
        remaining: &RemainingBudget,
    ) -> Result<EngineProposal, String>;

    fn observe(&mut self, _proposal: &EngineProposal, _evaluation: &CandidateEvaluation) {}

    fn abandon(&mut self, _proposal: &EngineProposal) {}

    fn restore(&mut self, observations: &[HistoricalObservation]) -> Result<(), String> {
        for observation in observations {
            self.observe(&observation.proposal, &observation.evaluation);
        }
        Ok(())
    }

    fn checkpoint(&self) -> Result<ProposalEngineCheckpoint, String> {
        Ok(ProposalEngineCheckpoint {
            kind: self.kind(),
            version: 1,
            state: serde_json::json!({"mode": "history_replay"}),
        })
    }

    fn restore_checkpoint(
        &mut self,
        checkpoint: &ProposalEngineCheckpoint,
        observations: &[HistoricalObservation],
    ) -> Result<(), String> {
        if checkpoint.kind != self.kind()
            || checkpoint.version != 1
            || checkpoint
                .state
                .get("mode")
                .and_then(serde_json::Value::as_str)
                != Some("history_replay")
        {
            return Err("proposal engine checkpoint kind, version, or mode mismatch".to_string());
        }
        self.restore(observations)
    }
}

impl<T> ProposalEngine for Box<T>
where
    T: ProposalEngine + ?Sized,
{
    fn kind(&self) -> EngineKind {
        (**self).kind()
    }

    fn propose(
        &mut self,
        mission_id: &str,
        iteration_index: usize,
        context: &ProposalContext<'_>,
        remaining: &RemainingBudget,
    ) -> Result<EngineProposal, String> {
        (**self).propose(mission_id, iteration_index, context, remaining)
    }

    fn observe(&mut self, proposal: &EngineProposal, evaluation: &CandidateEvaluation) {
        (**self).observe(proposal, evaluation);
    }

    fn abandon(&mut self, proposal: &EngineProposal) {
        (**self).abandon(proposal);
    }

    fn restore(&mut self, observations: &[HistoricalObservation]) -> Result<(), String> {
        (**self).restore(observations)
    }

    fn checkpoint(&self) -> Result<ProposalEngineCheckpoint, String> {
        (**self).checkpoint()
    }

    fn restore_checkpoint(
        &mut self,
        checkpoint: &ProposalEngineCheckpoint,
        observations: &[HistoricalObservation],
    ) -> Result<(), String> {
        (**self).restore_checkpoint(checkpoint, observations)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemainingBudget {
    pub candidates: usize,
    pub expansions: u64,
    pub tokens: u64,
    pub milliseconds: u64,
}

pub trait CandidateEvaluator {
    fn validate_proposal(&self, proposal: &EngineProposal) -> Result<(), String> {
        match &proposal.artifact {
            CandidateArtifact::Formula(ast) => validate_live_formula(ast)
                .map(|_| ())
                .map_err(|error| error.to_string()),
            _ => Ok(()),
        }
    }

    fn evaluate(
        &self,
        proposal: &EngineProposal,
        context: &EngineContext<'_>,
    ) -> Result<CandidateEvaluation, String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg(feature = "kernel")]
pub struct RunControl {
    pub max_new_iterations: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(feature = "kernel")]
pub struct RunOutcome {
    pub status: MissionStatus,
    pub terminal_reason: Option<MissionTerminalReason>,
    pub total_iterations: usize,
    pub new_iterations: usize,
}

#[cfg(feature = "kernel")]
pub struct AutoResearchKernel<'a, P, E> {
    store: &'a mut AlphaStore,
    proposal_engine: P,
    evaluator: E,
}

#[cfg(feature = "kernel")]
impl<'a, P, E> AutoResearchKernel<'a, P, E>
where
    P: ProposalEngine,
    E: CandidateEvaluator,
{
    pub fn new(store: &'a mut AlphaStore, proposal_engine: P, evaluator: E) -> Self {
        Self {
            store,
            proposal_engine,
            evaluator,
        }
    }

    pub fn run(
        &mut self,
        mission_id: &str,
        dataset: &PreparedDataset,
        control: RunControl,
    ) -> Result<RunOutcome, EngineError> {
        let now = Utc::now();
        let mission = self.store.get_mission(mission_id)?;
        match mission.status {
            MissionStatus::Pending | MissionStatus::Paused | MissionStatus::Running => {}
            MissionStatus::Completed | MissionStatus::BudgetExhausted | MissionStatus::Failed => {
                return Err(EngineError::TerminalMission)
            }
        }

        let lineage = self.store.mission_lineage(mission_id)?;
        let checkpoint = match self.store.get_checkpoint(mission_id) {
            Ok(checkpoint) => Some(checkpoint),
            Err(StoreError::NotFound) => None,
            Err(error) => return Err(error.into()),
        };
        let evaluation_protocol_hash = dataset
            .protocol()
            .content_hash()
            .map_err(|error| EngineError::Evaluation(error.to_string()))?;
        if checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint.evaluation_protocol_hash.as_deref())
            .is_some_and(|hash| hash != evaluation_protocol_hash.as_str())
        {
            return Err(EngineError::Checkpoint(
                "checkpoint evaluation protocol does not match this run".to_string(),
            ));
        }
        let mut allow_legacy_checkpoint_upgrade = checkpoint
            .as_ref()
            .is_some_and(|checkpoint| checkpoint.evaluation_protocol_hash.is_none());
        let expected_last_iteration = lineage
            .iterations
            .last()
            .map(|iteration| iteration.iteration_id.as_str());
        if checkpoint.as_ref().is_some_and(|checkpoint| {
            checkpoint.last_iteration_id.as_deref() != expected_last_iteration
        }) || (checkpoint.is_none() && expected_last_iteration.is_some())
        {
            return Err(EngineError::Checkpoint(
                "checkpoint lineage does not match the persisted iterations".to_string(),
            ));
        }
        let mut usage = checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.budget_usage.clone())
            .unwrap_or_default();
        if lineage
            .iterations
            .last()
            .is_some_and(|iteration| iteration.budget_usage != usage)
        {
            return Err(EngineError::Checkpoint(
                "checkpoint budget does not match the last iteration".to_string(),
            ));
        }
        let mut total_iterations = lineage.iterations.len();
        let mut kept = lineage
            .iterations
            .iter()
            .filter(|iteration| iteration.verdict == IterationVerdict::Keep)
            .count();
        let historical = historical_observations(&lineage, &self.proposal_engine.kind())?;
        if let Some(checkpoint) = &checkpoint {
            self.proposal_engine
                .restore_checkpoint(
                    &ProposalEngineCheckpoint {
                        kind: checkpoint.engine_kind.clone(),
                        version: checkpoint.engine_version,
                        state: checkpoint.engine_state.clone(),
                    },
                    &historical,
                )
                .map_err(EngineError::Checkpoint)?;
        } else {
            self.proposal_engine
                .restore(&historical)
                .map_err(EngineError::Proposal)?;
        }
        self.store.bind_mission_evaluation_protocol(
            mission_id,
            !lineage.iterations.is_empty(),
            dataset.protocol(),
            now,
        )?;
        if matches!(
            mission.status,
            MissionStatus::Pending | MissionStatus::Paused
        ) {
            self.store
                .transition_mission(mission_id, MissionStatus::Running, now)?;
        }
        let mut seen_artifacts = lineage
            .candidates
            .iter()
            .map(|candidate| serde_json::to_string(&candidate.artifact))
            .collect::<Result<std::collections::BTreeSet<_>, _>>()
            .map_err(|error| EngineError::Evaluation(error.to_string()))?;
        let mut new_iterations = 0;
        let proposal_context = dataset.proposal_context_for_mission(&mission);
        let evaluation_context = dataset.engine_context();
        kernel_research_event(
            "factor_search_started",
            serde_json::json!({
                "mission_id": mission_id,
                "engine": self.proposal_engine.kind(),
                "existing_iterations": total_iterations,
                "max_new_iterations": control.max_new_iterations,
                "search_budget": &mission.search_budget,
                "dataset_rows": evaluation_context.rows().len(),
                "walk_forward_folds": evaluation_context.folds().len(),
            }),
        );

        if kept >= mission.completion_policy.min_kept_candidates {
            let reason = MissionTerminalReason::CompletionPolicySatisfied {
                kept_candidates: kept,
            };
            self.store
                .finish_mission(mission_id, reason.clone(), Utc::now())?;
            return Ok(RunOutcome {
                status: MissionStatus::Completed,
                terminal_reason: Some(reason),
                total_iterations,
                new_iterations,
            });
        }

        while !budget_exhausted(&mission.search_budget, &usage) {
            if control
                .max_new_iterations
                .is_some_and(|limit| new_iterations >= limit)
            {
                self.store
                    .transition_mission(mission_id, MissionStatus::Paused, Utc::now())?;
                return Ok(RunOutcome {
                    status: MissionStatus::Paused,
                    terminal_reason: None,
                    total_iterations,
                    new_iterations,
                });
            }

            let index = total_iterations + 1;
            let iteration_id = format!("{mission_id}-iteration-{index}");
            let created_at = Utc::now();
            let remaining = remaining_budget(&mission.search_budget, &usage);
            kernel_research_event(
                "factor_iteration_started",
                serde_json::json!({
                    "mission_id": mission_id,
                    "iteration_id": &iteration_id,
                    "iteration_index": index,
                    "remaining_budget": {
                        "candidates": remaining.candidates,
                        "expansions": remaining.expansions,
                        "tokens": remaining.tokens,
                        "milliseconds": remaining.milliseconds,
                    },
                }),
            );
            let started = std::time::Instant::now();
            let proposal =
                self.proposal_engine
                    .propose(mission_id, index, &proposal_context, &remaining);
            let (iteration, candidate, evaluation) = match proposal {
                Ok(mut proposal) => {
                    proposal.elapsed_ms = proposal
                        .elapsed_ms
                        .max(started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
                    usage.candidates += 1;
                    usage.expansions = usage.expansions.saturating_add(proposal.expansions);
                    usage.tokens = usage.tokens.saturating_add(proposal.tokens);
                    usage.elapsed_ms = usage.elapsed_ms.saturating_add(proposal.elapsed_ms);
                    let within_budget = proposal.expansions <= remaining.expansions
                        && proposal.tokens <= remaining.tokens
                        && proposal.elapsed_ms <= remaining.milliseconds;
                    let fingerprint = serde_json::to_string(&proposal.artifact)
                        .map_err(|error| EngineError::Evaluation(error.to_string()))?;
                    let is_novel = seen_artifacts.insert(fingerprint);
                    let evaluated = if !is_novel {
                        Err((
                            "duplicate_candidate",
                            "proposal duplicated an existing candidate artifact".to_string(),
                        ))
                    } else if within_budget {
                        match self.evaluator.validate_proposal(&proposal) {
                            Err(error) => Err(("live_capability_reject", error)),
                            Ok(()) => self
                                .evaluator
                                .evaluate(&proposal, &evaluation_context)
                                .map_err(|error| ("evaluation_error", error))
                                .and_then(|result| {
                                    result
                                        .validate()
                                        .map_err(|error| ("evaluation_error", error.to_string()))?;
                                    Ok(result)
                                }),
                        }
                    } else {
                        Err((
                            "evaluation_error",
                            "proposal exceeded remaining search budget".to_string(),
                        ))
                    };
                    match evaluated {
                        Ok(result) => {
                            self.proposal_engine.observe(&proposal, &result);
                            let evaluation_id = format!("{mission_id}-evaluation-{index}");
                            let evaluation = EvaluationRecord {
                                evaluation_id: evaluation_id.clone(),
                                mission_id: mission_id.to_string(),
                                candidate_id: proposal.candidate_id.clone(),
                                dataset_manifest_id: mission
                                    .dataset_manifest_id
                                    .as_str()
                                    .to_string(),
                                evaluation_protocol_hash: result
                                    .evaluation_protocol_hash
                                    .clone()
                                    .ok_or_else(|| {
                                    EngineError::Evaluation(
                                        "evaluation protocol binding is missing".to_string(),
                                    )
                                })?,
                                payload: serde_json::to_value(&result)
                                    .map_err(|error| EngineError::Evaluation(error.to_string()))?,
                                created_at,
                            };
                            let verdict = if result.passed {
                                kept += 1;
                                IterationVerdict::Keep
                            } else {
                                IterationVerdict::Discard
                            };
                            (
                                ResearchIteration {
                                    iteration_id,
                                    mission_id: mission_id.to_string(),
                                    parent_candidate_ids: vec![],
                                    engine: self.proposal_engine.kind(),
                                    hypothesis: proposal.hypothesis.clone(),
                                    candidate_artifact_id: Some(proposal.candidate_id.clone()),
                                    evaluation_artifact_id: Some(evaluation_id),
                                    budget_usage: usage.clone(),
                                    verdict,
                                    failure_class: None,
                                    failure_explanation: (!result.passed)
                                        .then(|| result.failure_reasons.join("; ")),
                                    created_at,
                                },
                                Some((proposal.candidate_id, proposal.artifact)),
                                Some(evaluation),
                            )
                        }
                        Err((failure_class, error)) => {
                            self.proposal_engine.abandon(&proposal);
                            let persist_candidate = (is_novel
                                && failure_class != "live_capability_reject")
                                || (failure_class == "duplicate_candidate"
                                    && self.proposal_engine.kind()
                                        == EngineKind::GeneticProgramming);
                            let candidate_id =
                                persist_candidate.then(|| proposal.candidate_id.clone());
                            let candidate = persist_candidate
                                .then_some((proposal.candidate_id, proposal.artifact));
                            (
                                ResearchIteration {
                                    iteration_id,
                                    mission_id: mission_id.to_string(),
                                    parent_candidate_ids: vec![],
                                    engine: self.proposal_engine.kind(),
                                    hypothesis: proposal.hypothesis.clone(),
                                    candidate_artifact_id: candidate_id,
                                    evaluation_artifact_id: None,
                                    budget_usage: usage.clone(),
                                    verdict: IterationVerdict::Crash,
                                    failure_class: Some(failure_class.to_string()),
                                    failure_explanation: Some(error),
                                    created_at,
                                },
                                candidate,
                                None,
                            )
                        }
                    }
                }
                Err(error) => {
                    usage.candidates += 1;
                    (
                        ResearchIteration {
                            iteration_id,
                            mission_id: mission_id.to_string(),
                            parent_candidate_ids: vec![],
                            engine: self.proposal_engine.kind(),
                            hypothesis: "proposal engine crashed".to_string(),
                            candidate_artifact_id: None,
                            evaluation_artifact_id: None,
                            budget_usage: usage.clone(),
                            verdict: IterationVerdict::Crash,
                            failure_class: Some("proposal_error".to_string()),
                            failure_explanation: Some(error),
                            created_at,
                        },
                        None,
                        None,
                    )
                }
            };

            let engine_checkpoint = self
                .proposal_engine
                .checkpoint()
                .map_err(EngineError::Checkpoint)?;
            if engine_checkpoint.kind != iteration.engine || engine_checkpoint.version == 0 {
                return Err(EngineError::Checkpoint(
                    "proposal engine returned an invalid checkpoint envelope".to_string(),
                ));
            }
            let checkpoint = RunCheckpoint {
                mission_id: mission_id.to_string(),
                last_iteration_id: Some(iteration.iteration_id.clone()),
                budget_usage: usage.clone(),
                evaluation_protocol_hash: Some(evaluation_protocol_hash.clone()),
                engine_kind: engine_checkpoint.kind,
                engine_version: engine_checkpoint.version,
                engine_state: engine_checkpoint.state,
                updated_at: created_at,
            };
            let candidate = candidate
                .as_ref()
                .map(|(candidate_id, artifact)| (candidate_id.as_str(), artifact));
            if allow_legacy_checkpoint_upgrade {
                self.store.append_iteration_with_legacy_checkpoint_upgrade(
                    &iteration,
                    candidate,
                    evaluation.as_ref(),
                    &checkpoint,
                )?;
                allow_legacy_checkpoint_upgrade = false;
            } else {
                self.store.append_iteration_with_checkpoint(
                    &iteration,
                    candidate,
                    evaluation.as_ref(),
                    &checkpoint,
                )?;
            }
            let evaluation_evidence = evaluation.as_ref().and_then(|record| {
                serde_json::from_value::<CandidateEvaluation>(record.payload.clone()).ok()
            });
            kernel_research_event(
                "factor_iteration_completed",
                serde_json::json!({
                    "mission_id": mission_id,
                    "iteration_id": &iteration.iteration_id,
                    "iteration_index": index,
                    "hypothesis": &iteration.hypothesis,
                    "candidate_id": &iteration.candidate_artifact_id,
                    "candidate": candidate.map(|(_, artifact)| artifact),
                    "verdict": &iteration.verdict,
                    "failure_class": &iteration.failure_class,
                    "failure_explanation": &iteration.failure_explanation,
                    "evaluation": evaluation_evidence,
                    "budget_usage": &iteration.budget_usage,
                }),
            );
            total_iterations += 1;
            new_iterations += 1;
            if kept >= mission.completion_policy.min_kept_candidates {
                let reason = MissionTerminalReason::CompletionPolicySatisfied {
                    kept_candidates: kept,
                };
                self.store
                    .finish_mission(mission_id, reason.clone(), Utc::now())?;
                return Ok(RunOutcome {
                    status: MissionStatus::Completed,
                    terminal_reason: Some(reason),
                    total_iterations,
                    new_iterations,
                });
            }
        }

        let reason = MissionTerminalReason::SearchBudgetExhausted {
            exhausted_limits: exhausted_budget_limits(&mission.search_budget, &usage),
        };
        self.store
            .finish_mission(mission_id, reason.clone(), Utc::now())?;
        Ok(RunOutcome {
            status: MissionStatus::BudgetExhausted,
            terminal_reason: Some(reason),
            total_iterations,
            new_iterations,
        })
    }
}

#[cfg(feature = "kernel")]
fn historical_observations(
    lineage: &MissionLineage,
    engine_kind: &EngineKind,
) -> Result<Vec<HistoricalObservation>, EngineError> {
    let mut observations = Vec::new();
    for iteration in lineage
        .iterations
        .iter()
        .filter(|iteration| &iteration.engine == engine_kind)
    {
        let (Some(candidate_id), Some(evaluation_id)) = (
            iteration.candidate_artifact_id.as_deref(),
            iteration.evaluation_artifact_id.as_deref(),
        ) else {
            continue;
        };
        let candidate = lineage
            .candidates
            .iter()
            .find(|candidate| candidate.candidate_id == candidate_id)
            .ok_or_else(|| {
                EngineError::Evaluation("historical candidate is missing".to_string())
            })?;
        let evaluation = lineage
            .evaluations
            .iter()
            .find(|evaluation| evaluation.record.evaluation_id == evaluation_id)
            .ok_or_else(|| {
                EngineError::Evaluation("historical evaluation is missing".to_string())
            })?;
        let evaluation =
            historical_evaluation(&evaluation.record.payload).map_err(EngineError::Evaluation)?;
        observations.push(HistoricalObservation {
            proposal: EngineProposal {
                candidate_id: candidate_id.to_string(),
                hypothesis: iteration.hypothesis.clone(),
                artifact: candidate.artifact.clone(),
                expansions: 0,
                tokens: 0,
                elapsed_ms: 0,
            },
            evaluation,
        });
    }
    Ok(observations)
}

#[cfg(feature = "kernel")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyEvaluationCostsV1 {
    fee_bps: f64,
    funding_bps: f64,
    latency_bps: f64,
    #[serde(default, skip_serializing_if = "legacy_zero_f64")]
    slippage_bps: f64,
    #[serde(default, skip_serializing_if = "legacy_false")]
    cross_spread: bool,
    #[serde(default, skip_serializing_if = "legacy_zero_f64")]
    position_notional_usd: f64,
    #[serde(default, skip_serializing_if = "legacy_zero_usize")]
    capacity_depth_levels: usize,
    #[serde(default, skip_serializing_if = "legacy_zero_f64")]
    max_book_depth_fraction: f64,
}

#[cfg(feature = "kernel")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyEvaluationProtocolV1 {
    version: String,
    walk_forward: alpha_domain::EvaluationWalkForwardV1,
    costs: LegacyEvaluationCostsV1,
    labels: alpha_domain::EvaluationLabelSpecV1,
    metrics: alpha_domain::EvaluationMetricDefinitionsV1,
}

#[cfg(feature = "kernel")]
fn legacy_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

#[cfg(feature = "kernel")]
fn legacy_false(value: &bool) -> bool {
    !*value
}

#[cfg(feature = "kernel")]
fn legacy_zero_usize(value: &usize) -> bool {
    *value == 0
}

#[cfg(feature = "kernel")]
fn legacy_protocol_hash(protocol: &serde_json::Value) -> Result<String, String> {
    let protocol: LegacyEvaluationProtocolV1 =
        serde_json::from_value(protocol.clone()).map_err(|error| error.to_string())?;
    canonical_json_hash(&protocol).map_err(|error| error.to_string())
}

#[cfg(feature = "kernel")]
fn historical_evaluation(payload: &serde_json::Value) -> Result<CandidateEvaluation, String> {
    let evaluator_version = payload
        .get("evaluator_version")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "historical evaluation version is missing".to_string())?;
    let legacy_walk_forward = matches!(
        evaluator_version,
        "purged-walk-forward-v2"
            | "purged-walk-forward-v3"
            | "onnx-purged-walk-forward-v1"
            | "onnx-purged-walk-forward-v2"
    );
    let mut replay_payload = payload.clone();
    if legacy_walk_forward {
        match (
            payload.get("evaluation_protocol"),
            payload
                .get("evaluation_protocol_hash")
                .and_then(serde_json::Value::as_str),
        ) {
            (Some(protocol), Some(protocol_hash)) if !protocol.is_null() => {
                if legacy_protocol_hash(protocol)? != protocol_hash {
                    return Err("historical evaluation protocol hash mismatch".to_string());
                }
            }
            (None | Some(serde_json::Value::Null), None) => {}
            _ => return Err("historical evaluation protocol binding is incomplete".to_string()),
        }
        replay_payload["evaluation_protocol"] = serde_json::Value::Null;
        replay_payload["evaluation_protocol_hash"] = serde_json::Value::Null;
    }
    let evaluation: CandidateEvaluation =
        serde_json::from_value(replay_payload).map_err(|error| error.to_string())?;
    // These exact prior-release schemas may be replayed for search state only.
    let pre_predictive_schema = matches!(
        evaluation.evaluator_version.as_str(),
        "purged-walk-forward-v2" | "onnx-purged-walk-forward-v1"
    );
    if !pre_predictive_schema {
        evaluation
            .validate_for_historical_search_replay()
            .map_err(|error| format!("historical evaluation is invalid: {error}"))?;
    }
    Ok(evaluation)
}

#[cfg(feature = "kernel")]
fn budget_exhausted(
    budget: &alpha_domain::SearchBudget,
    usage: &alpha_domain::SearchBudgetUsage,
) -> bool {
    usage.candidates >= budget.max_candidates
        || (budget.max_expansions > 0 && usage.expansions >= budget.max_expansions)
        || (budget.max_tokens > 0 && usage.tokens >= budget.max_tokens)
        || (budget.max_seconds > 0 && usage.elapsed_ms >= budget.max_seconds.saturating_mul(1_000))
}

#[cfg(feature = "kernel")]
fn exhausted_budget_limits(
    budget: &alpha_domain::SearchBudget,
    usage: &alpha_domain::SearchBudgetUsage,
) -> Vec<SearchBudgetLimit> {
    let mut limits = Vec::new();
    if usage.candidates >= budget.max_candidates {
        limits.push(SearchBudgetLimit::Candidates);
    }
    if budget.max_expansions > 0 && usage.expansions >= budget.max_expansions {
        limits.push(SearchBudgetLimit::Expansions);
    }
    if budget.max_tokens > 0 && usage.tokens >= budget.max_tokens {
        limits.push(SearchBudgetLimit::Tokens);
    }
    if budget.max_seconds > 0 && usage.elapsed_ms >= budget.max_seconds.saturating_mul(1_000) {
        limits.push(SearchBudgetLimit::Time);
    }
    limits
}

#[cfg(feature = "kernel")]
fn remaining_budget(
    budget: &alpha_domain::SearchBudget,
    usage: &alpha_domain::SearchBudgetUsage,
) -> RemainingBudget {
    RemainingBudget {
        candidates: budget.max_candidates.saturating_sub(usage.candidates),
        expansions: remaining_limit(budget.max_expansions, usage.expansions),
        tokens: remaining_limit(budget.max_tokens, usage.tokens),
        milliseconds: remaining_limit(budget.max_seconds.saturating_mul(1_000), usage.elapsed_ms),
    }
}

#[cfg(feature = "kernel")]
fn remaining_limit(limit: u64, used: u64) -> u64 {
    if limit == 0 {
        u64::MAX
    } else {
        limit.saturating_sub(used)
    }
}

#[cfg(all(test, feature = "kernel"))]
mod tests {
    use super::*;
    use crate::engines::{
        BayesianOptimizerEngine, GeneticProgrammingEngine, MctsEngine, OfflineRlEngine,
        OfflineTrace,
    };
    use crate::evaluation::{prepare_dataset, ResearchRow};
    use alpha_domain::{
        EvaluationCostsV1, EvaluationLabelSpecV1, EvaluationProtocolV1, EvaluationWalkForwardV1,
        MissionCompletionPolicy, ResearchMission, SearchBudget, ValidatorMode,
    };
    use chrono::Duration;
    use hft_core::Symbol;
    use hft_factor_dsl::{validate_live_formula, FactorAst, FactorOperator, FactorTerminal};
    use hft_research_manifest::ManifestId;
    use rust_decimal::Decimal;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use strategy_formula::{FormulaStrategy, FormulaStrategyConfig};

    struct CountingEngine {
        calls: Arc<AtomicUsize>,
        crash: bool,
    }

    impl ProposalEngine for CountingEngine {
        fn kind(&self) -> EngineKind {
            EngineKind::ManualSeed
        }

        fn propose(
            &mut self,
            mission_id: &str,
            iteration_index: usize,
            context: &ProposalContext<'_>,
            remaining: &RemainingBudget,
        ) -> Result<EngineProposal, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(context.row_count(), 40);
            assert_eq!(context.objective(), Some("find one candidate"));
            assert_eq!(context.hypothesis_scope(), Some("fixture"));
            assert_eq!(
                context
                    .mutable_scope()
                    .and_then(|scope| scope.first())
                    .map(String::as_str),
                Some("candidate")
            );
            assert!(remaining.candidates > 0);
            if self.crash {
                return Err("fixture crash".to_string());
            }
            Ok(EngineProposal {
                candidate_id: format!("{mission_id}-candidate-{iteration_index}"),
                hypothesis: "signal predicts label".to_string(),
                artifact: CandidateArtifact::Program(
                    serde_json::json!({"op": "identity", "iteration": iteration_index}),
                ),
                expansions: 1,
                tokens: 0,
                elapsed_ms: 1,
            })
        }
    }

    struct PassingEvaluator;

    impl CandidateEvaluator for PassingEvaluator {
        fn evaluate(
            &self,
            _proposal: &EngineProposal,
            context: &EngineContext<'_>,
        ) -> Result<CandidateEvaluation, String> {
            Ok(CandidateEvaluation {
                passed: context.folds().len() == 3,
                score: 1.0,
                failure_reasons: vec![],
                evaluator_version: "fixture-v1".to_string(),
                evaluator_config: serde_json::json!({"fixture": true}),
                evaluation_protocol: Some(context.protocol().clone()),
                evaluation_protocol_hash: Some(
                    context
                        .protocol()
                        .content_hash()
                        .map_err(|error| error.to_string())?,
                ),
                metrics: EvaluationMetrics {
                    predictive: PredictiveMetrics::from_folds(vec![FoldPredictiveMetrics {
                        fold_index: 1,
                        row_count: context.rows().len(),
                        time_series_ic: Some(1.0),
                        time_series_rank_ic: Some(1.0),
                    }]),
                    row_count: context.rows().len(),
                    trade_count: context.rows().len(),
                    total_turnover: context.rows().len() as f64,
                    mean_net_return: 1.0,
                    cumulative_net_return: context.rows().len() as f64,
                    max_drawdown: 0.0,
                    net_sharpe: 1.0,
                    raw_score: 1.0,
                    adjusted_score: 1.0,
                    folds: vec![FoldEvaluationMetrics {
                        fold_index: 1,
                        row_count: context.rows().len(),
                        trade_count: context.rows().len(),
                        total_turnover: context.rows().len() as f64,
                        mean_net_return: 1.0,
                        cumulative_net_return: context.rows().len() as f64,
                        max_drawdown: 0.0,
                        net_sharpe: 1.0,
                        raw_score: 1.0,
                        max_book_depth_fraction: None,
                    }],
                },
            })
        }
    }

    struct SecondCandidatePassingEvaluator;

    impl CandidateEvaluator for SecondCandidatePassingEvaluator {
        fn evaluate(
            &self,
            proposal: &EngineProposal,
            context: &EngineContext<'_>,
        ) -> Result<CandidateEvaluation, String> {
            let mut evaluation = PassingEvaluator.evaluate(proposal, context)?;
            if !proposal.candidate_id.ends_with("-2") {
                evaluation.passed = false;
                evaluation.failure_reasons = vec!["fixture rejection".to_string()];
            }
            Ok(evaluation)
        }
    }

    struct FixedFormulaEngine {
        ast: FactorAst,
        kind: EngineKind,
    }

    impl ProposalEngine for FixedFormulaEngine {
        fn kind(&self) -> EngineKind {
            self.kind.clone()
        }

        fn propose(
            &mut self,
            mission_id: &str,
            iteration_index: usize,
            _context: &ProposalContext<'_>,
            _remaining: &RemainingBudget,
        ) -> Result<EngineProposal, String> {
            Ok(EngineProposal {
                candidate_id: format!("{mission_id}-candidate-{iteration_index}"),
                hypothesis: "fixed formula".to_string(),
                artifact: CandidateArtifact::Formula(self.ast.clone()),
                expansions: 1,
                tokens: 0,
                elapsed_ms: 1,
            })
        }
    }

    struct CountingPassingEvaluator(Arc<AtomicUsize>);

    impl CandidateEvaluator for CountingPassingEvaluator {
        fn evaluate(
            &self,
            proposal: &EngineProposal,
            context: &EngineContext<'_>,
        ) -> Result<CandidateEvaluation, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            PassingEvaluator.evaluate(proposal, context)
        }
    }

    fn mission() -> ResearchMission {
        let now = Utc::now();
        ResearchMission {
            mission_id: "mission-1".to_string(),
            objective: "find one candidate".to_string(),
            hypothesis_scope: "fixture".to_string(),
            mutable_scope: vec!["candidate".to_string()],
            dataset_manifest_id: ManifestId::new("dataset-1").unwrap(),
            baseline_artifact_id: None,
            validation_mode: ValidatorMode::MissionValidator,
            validator_spec: serde_json::json!({"score": 1.0}),
            search_budget: SearchBudget {
                max_candidates: 3,
                max_expansions: 10,
                max_tokens: 0,
                max_seconds: 30,
            },
            completion_policy: MissionCompletionPolicy {
                min_kept_candidates: 3,
            },
            prompt_snapshot_id: None,
            search_policy_snapshot_id: "policy-1".to_string(),
            status: MissionStatus::Pending,
            terminal_reason: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn dataset() -> PreparedDataset {
        dataset_with_frequency(1_000)
    }

    fn dataset_with_frequency(observation_frequency_millis: u64) -> PreparedDataset {
        dataset_with_holdout_mutation(observation_frequency_millis, false)
    }

    fn dataset_with_holdout_mutation(
        observation_frequency_millis: u64,
        mutate_holdout: bool,
    ) -> PreparedDataset {
        let start = chrono::DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let rows = (0..50)
            .map(|index| {
                let direction = if mutate_holdout && index >= 40 {
                    -1.0
                } else {
                    1.0
                };
                ResearchRow {
                    series_id: 1,
                    available_time: start
                        + Duration::milliseconds(index * observation_frequency_millis as i64),
                    label_available_time: start
                        + Duration::milliseconds(index * observation_frequency_millis as i64)
                        + chrono::Duration::milliseconds(observation_frequency_millis as i64),
                    signal: direction * index as f64,
                    features: std::collections::BTreeMap::new(),
                    label: direction * index as f64 * 0.01,
                    fee_bps: 1.0,
                    funding_bps: 0.1,
                    pit_funding: false,
                    latency_bps: 0.2,
                }
            })
            .collect();
        prepare_dataset(
            rows,
            &EvaluationProtocolV1::new(
                EvaluationWalkForwardV1 {
                    initial_train_rows: 20,
                    validation_rows: 5,
                    fold_count: 3,
                    purge_rows: 2,
                    embargo_rows: 1,
                    sealed_holdout_rows: 10,
                },
                EvaluationCostsV1 {
                    fee_bps: 1.0,
                    rebate_bps: 0.0,
                    funding_bps: 0.1,
                    latency_bps: 0.2,
                    slippage_bps: 0.0,
                    cross_spread: false,
                    position_notional_usd: 0.0,
                    capacity_depth_levels: 0,
                    max_book_depth_fraction: 0.0,
                },
                EvaluationLabelSpecV1 {
                    horizon_buckets: 1,
                    observation_frequency_millis,
                },
            )
            .unwrap(),
        )
        .unwrap()
    }

    fn live_contract_dataset() -> PreparedDataset {
        let start = Utc::now();
        let rows = (0..500)
            .map(|index| {
                let signal = if index % 2 == 0 { 1.0 } else { -1.0 };
                ResearchRow {
                    series_id: 1,
                    available_time: start + Duration::seconds(index),
                    label_available_time: start
                        + Duration::seconds(index)
                        + chrono::Duration::seconds(1),
                    signal,
                    features: std::collections::BTreeMap::from([(
                        "book_imbalance".to_string(),
                        signal,
                    )]),
                    label: signal * 0.01,
                    fee_bps: 0.0,
                    funding_bps: 0.0,
                    pit_funding: false,
                    latency_bps: 0.0,
                }
            })
            .collect();
        prepare_dataset(
            rows,
            &EvaluationProtocolV1::new(
                EvaluationWalkForwardV1 {
                    initial_train_rows: 200,
                    validation_rows: 64,
                    fold_count: 3,
                    purge_rows: 1,
                    embargo_rows: 1,
                    sealed_holdout_rows: 64,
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
            .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn historical_evaluation_compatibility_is_limited_to_pre_predictive_versions() {
        fn remove_predictive_fields(payload: &mut serde_json::Value) {
            let metrics = payload["metrics"].as_object_mut().unwrap();
            metrics.remove("predictive");
            metrics.remove("net_sharpe");
            for fold in metrics["folds"].as_array_mut().unwrap() {
                fold.as_object_mut().unwrap().remove("net_sharpe");
            }
        }

        let input = dataset();
        let evaluation = PassingEvaluator
            .evaluate(
                &EngineProposal {
                    candidate_id: "candidate-1".to_string(),
                    hypothesis: "fixture".to_string(),
                    artifact: CandidateArtifact::Program(serde_json::json!({"op": "identity"})),
                    expansions: 1,
                    tokens: 0,
                    elapsed_ms: 1,
                },
                &input.engine_context(),
            )
            .unwrap();
        let mut malformed_current = serde_json::to_value(&evaluation).unwrap();
        remove_predictive_fields(&mut malformed_current);
        assert!(historical_evaluation(&malformed_current).is_err());

        let mut legacy = malformed_current;
        legacy["evaluator_version"] = serde_json::json!("purged-walk-forward-v2");
        legacy["evaluation_protocol"] = serde_json::Value::Null;
        legacy["evaluation_protocol_hash"] = serde_json::Value::Null;
        let restored = historical_evaluation(&legacy).unwrap();
        assert_eq!(restored.score, evaluation.score);
        assert!(restored.metrics.net_sharpe.is_nan());
        assert!(restored.validate().is_err());

        let mut unbound_current = evaluation;
        unbound_current.evaluator_version =
            alpha_domain::WALK_FORWARD_EVALUATOR_VERSION.to_string();
        unbound_current.evaluator_config =
            serde_json::to_value(alpha_domain::FormulaEvaluatorConfig::for_trials(1).unwrap())
                .unwrap();
        unbound_current.evaluation_protocol = None;
        unbound_current.evaluation_protocol_hash = None;
        unbound_current.passed = false;
        unbound_current.failure_reasons = vec!["legacy walk-forward evidence".to_string()];
        let restored =
            historical_evaluation(&serde_json::to_value(&unbound_current).unwrap()).unwrap();
        assert!(restored.validate().is_err());
        assert!(restored.validate_for_historical_search_replay().is_ok());
    }

    #[test]
    fn previous_walk_forward_cost_schema_replays_after_raw_hash_validation() {
        let input = dataset();
        let proposal = EngineProposal {
            candidate_id: "candidate-1".to_string(),
            hypothesis: "fixture".to_string(),
            artifact: CandidateArtifact::Program(serde_json::json!({"op": "identity"})),
            expansions: 1,
            tokens: 0,
            elapsed_ms: 1,
        };
        let mut evaluation = PassingEvaluator
            .evaluate(&proposal, &input.engine_context())
            .unwrap();
        evaluation.evaluator_version = "purged-walk-forward-v3".to_string();
        let mut legacy = serde_json::to_value(evaluation).unwrap();
        for field in [
            "rebate_bps",
            "slippage_bps",
            "cross_spread",
            "position_notional_usd",
            "capacity_depth_levels",
            "max_book_depth_fraction",
        ] {
            legacy["evaluation_protocol"]["costs"]
                .as_object_mut()
                .unwrap()
                .remove(field);
        }
        legacy["metrics"]
            .as_object_mut()
            .unwrap()
            .remove("total_turnover");
        for fold in legacy["metrics"]["folds"].as_array_mut().unwrap() {
            fold.as_object_mut().unwrap().remove("total_turnover");
        }
        legacy["evaluation_protocol_hash"] =
            serde_json::json!(legacy_protocol_hash(&legacy["evaluation_protocol"]).unwrap());

        let restored = historical_evaluation(&legacy).unwrap();
        assert_eq!(restored.evaluator_version, "purged-walk-forward-v3");
        assert!(restored.evaluation_protocol.is_none());
        assert!(restored.evaluation_protocol_hash.is_none());
        assert_eq!(restored.metrics.total_turnover, 0.0);

        legacy["evaluation_protocol"]["costs"]["fee_bps"] = serde_json::json!(2.0);
        assert!(historical_evaluation(&legacy)
            .unwrap_err()
            .contains("protocol hash mismatch"));
    }

    #[test]
    fn resume_skips_completed_iterations() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut store = AlphaStore::open_in_memory().unwrap();
        store.create_mission(&mission()).unwrap();
        {
            let engine = CountingEngine {
                calls: calls.clone(),
                crash: false,
            };
            let mut kernel = AutoResearchKernel::new(&mut store, engine, PassingEvaluator);
            let outcome = kernel
                .run(
                    "mission-1",
                    &dataset(),
                    RunControl {
                        max_new_iterations: Some(2),
                    },
                )
                .unwrap();
            assert_eq!(outcome.status, MissionStatus::Paused);
        }
        {
            let engine = CountingEngine {
                calls: calls.clone(),
                crash: false,
            };
            let mut kernel = AutoResearchKernel::new(&mut store, engine, PassingEvaluator);
            let outcome = kernel
                .run("mission-1", &dataset(), RunControl::default())
                .unwrap();
            assert_eq!(outcome.status, MissionStatus::Completed);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let lineage = store.mission_lineage("mission-1").unwrap();
        assert_eq!(lineage.iterations.len(), 3);
        assert_eq!(lineage.evaluations.len(), 3);
    }

    #[test]
    fn holdout_mutation_cannot_change_kernel_comparison_or_selection() {
        fn run(dataset: &PreparedDataset) -> (MissionLineage, RunCheckpoint) {
            let mut store = AlphaStore::open_in_memory().unwrap();
            let mut research_mission = mission();
            research_mission.completion_policy.min_kept_candidates = 1;
            store.create_mission(&research_mission).unwrap();
            let mut kernel = AutoResearchKernel::new(
                &mut store,
                CountingEngine {
                    calls: Arc::new(AtomicUsize::new(0)),
                    crash: false,
                },
                SecondCandidatePassingEvaluator,
            );
            kernel
                .run("mission-1", dataset, RunControl::default())
                .unwrap();
            (
                store.mission_lineage("mission-1").unwrap(),
                store.get_checkpoint("mission-1").unwrap(),
            )
        }

        let (original, original_checkpoint) = run(&dataset_with_holdout_mutation(1_000, false));
        let (mutated, mutated_checkpoint) = run(&dataset_with_holdout_mutation(1_000, true));
        let stable_lineage = |lineage: &MissionLineage| {
            (
                lineage
                    .candidates
                    .iter()
                    .map(|candidate| (candidate.candidate_id.clone(), candidate.artifact.clone()))
                    .collect::<Vec<_>>(),
                lineage
                    .evaluations
                    .iter()
                    .map(|evaluation| evaluation.record.payload.clone())
                    .collect::<Vec<_>>(),
                lineage
                    .iterations
                    .iter()
                    .map(|iteration| {
                        (
                            iteration.verdict.clone(),
                            iteration.candidate_artifact_id.clone(),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        };

        assert_eq!(stable_lineage(&original), stable_lineage(&mutated));
        assert_eq!(
            original_checkpoint.engine_state,
            mutated_checkpoint.engine_state
        );
        assert_eq!(
            original
                .iterations
                .iter()
                .find(|iteration| iteration.verdict == IterationVerdict::Keep)
                .and_then(|iteration| iteration.candidate_artifact_id.as_deref()),
            Some("mission-1-candidate-2")
        );
    }

    #[test]
    fn resume_replays_unbound_current_history_without_making_it_governance_evidence() {
        let input = dataset();
        let proposal = EngineProposal {
            candidate_id: "mission-1-candidate-0".to_string(),
            hypothesis: "legacy current-version fixture".to_string(),
            artifact: CandidateArtifact::Program(serde_json::json!({"op": "identity"})),
            expansions: 1,
            tokens: 0,
            elapsed_ms: 1,
        };
        let mut legacy = PassingEvaluator
            .evaluate(&proposal, &input.engine_context())
            .unwrap();
        legacy.evaluator_version = alpha_domain::WALK_FORWARD_EVALUATOR_VERSION.to_string();
        legacy.evaluator_config =
            serde_json::to_value(alpha_domain::FormulaEvaluatorConfig::for_trials(1).unwrap())
                .unwrap();
        legacy.evaluation_protocol = None;
        legacy.evaluation_protocol_hash = None;
        legacy.passed = false;
        legacy.failure_reasons = vec!["legacy protocol was not persisted".to_string()];
        assert!(legacy.validate().is_err());

        let mut store = AlphaStore::open_in_memory().unwrap();
        store.create_mission(&mission()).unwrap();
        let created_at = Utc::now();
        store
            .transition_mission("mission-1", MissionStatus::Running, created_at)
            .unwrap();
        let iteration = ResearchIteration {
            iteration_id: "mission-1-iteration-0".to_string(),
            mission_id: "mission-1".to_string(),
            parent_candidate_ids: vec![],
            engine: EngineKind::ManualSeed,
            hypothesis: proposal.hypothesis.clone(),
            candidate_artifact_id: Some(proposal.candidate_id.clone()),
            evaluation_artifact_id: Some("mission-1-evaluation-0".to_string()),
            budget_usage: alpha_domain::SearchBudgetUsage {
                candidates: 1,
                expansions: 1,
                tokens: 0,
                elapsed_ms: 1,
            },
            verdict: IterationVerdict::Discard,
            failure_class: None,
            failure_explanation: Some(legacy.failure_reasons.join("; ")),
            created_at,
        };
        let evaluation = EvaluationRecord {
            evaluation_id: "mission-1-evaluation-0".to_string(),
            mission_id: "mission-1".to_string(),
            candidate_id: proposal.candidate_id.clone(),
            dataset_manifest_id: String::new(),
            evaluation_protocol_hash: String::new(),
            payload: serde_json::to_value(&legacy).unwrap(),
            created_at,
        };
        let checkpoint = RunCheckpoint {
            mission_id: "mission-1".to_string(),
            last_iteration_id: Some(iteration.iteration_id.clone()),
            budget_usage: iteration.budget_usage.clone(),
            evaluation_protocol_hash: Some(input.protocol().content_hash().unwrap()),
            engine_kind: EngineKind::ManualSeed,
            engine_version: 1,
            engine_state: serde_json::json!({"mode": "history_replay"}),
            updated_at: created_at,
        };
        store
            .bind_mission_evaluation_protocol("mission-1", true, input.protocol(), created_at)
            .unwrap();
        store
            .append_iteration_with_checkpoint(
                &iteration,
                Some((&proposal.candidate_id, &proposal.artifact)),
                Some(&evaluation),
                &checkpoint,
            )
            .unwrap();
        store
            .rewrite_checkpoint_as_legacy_unbound_test_fixture("mission-1")
            .unwrap();
        assert!(store
            .get_checkpoint("mission-1")
            .unwrap()
            .evaluation_protocol_hash
            .is_none());

        let outcome = AutoResearchKernel::new(
            &mut store,
            CountingEngine {
                calls: Arc::new(AtomicUsize::new(0)),
                crash: false,
            },
            PassingEvaluator,
        )
        .run(
            "mission-1",
            &input,
            RunControl {
                max_new_iterations: Some(1),
            },
        )
        .unwrap();

        assert_eq!(outcome.new_iterations, 1);
        assert!(legacy.validate().is_err());
        assert_eq!(
            store
                .get_checkpoint("mission-1")
                .unwrap()
                .evaluation_protocol_hash,
            Some(input.protocol().content_hash().unwrap())
        );
    }

    #[test]
    fn resume_rejects_checkpoint_protocol_drift_before_running_the_engine() {
        let input = dataset();
        let mut store = AlphaStore::open_in_memory().unwrap();
        store.create_mission(&mission()).unwrap();
        AutoResearchKernel::new(
            &mut store,
            CountingEngine {
                calls: Arc::new(AtomicUsize::new(0)),
                crash: false,
            },
            PassingEvaluator,
        )
        .run(
            "mission-1",
            &input,
            RunControl {
                max_new_iterations: Some(1),
            },
        )
        .unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let error = AutoResearchKernel::new(
            &mut store,
            CountingEngine {
                calls: calls.clone(),
                crash: false,
            },
            PassingEvaluator,
        )
        .run(
            "mission-1",
            &dataset_with_frequency(2_000),
            RunControl {
                max_new_iterations: Some(1),
            },
        )
        .unwrap_err();

        assert!(matches!(error, EngineError::Checkpoint(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn completion_policy_stops_search_before_budget_exhaustion() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut store = AlphaStore::open_in_memory().unwrap();
        let mut mission = mission();
        mission.completion_policy.min_kept_candidates = 1;
        store.create_mission(&mission).unwrap();
        let outcome = AutoResearchKernel::new(
            &mut store,
            CountingEngine {
                calls: calls.clone(),
                crash: false,
            },
            PassingEvaluator,
        )
        .run("mission-1", &dataset(), RunControl::default())
        .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.status, MissionStatus::Completed);
        assert_eq!(
            outcome.terminal_reason,
            Some(MissionTerminalReason::CompletionPolicySatisfied { kept_candidates: 1 })
        );
        assert_eq!(
            store.get_mission("mission-1").unwrap().terminal_reason,
            outcome.terminal_reason
        );
    }

    #[test]
    fn live_capability_rejection_happens_before_evaluation_or_keep() {
        let evaluator_calls = Arc::new(AtomicUsize::new(0));
        let mut store = AlphaStore::open_in_memory().unwrap();
        let mut mission = mission();
        mission.search_budget.max_candidates = 1;
        mission.completion_policy.min_kept_candidates = 1;
        store.create_mission(&mission).unwrap();
        let ast = FactorAst::call(
            FactorOperator::Rank,
            vec![FactorAst::Terminal(FactorTerminal::Field(
                "mid_price".to_string(),
            ))],
        )
        .unwrap();

        let outcome = AutoResearchKernel::new(
            &mut store,
            FixedFormulaEngine {
                ast,
                kind: EngineKind::ManualSeed,
            },
            CountingPassingEvaluator(evaluator_calls.clone()),
        )
        .run("mission-1", &dataset(), RunControl::default())
        .unwrap();

        assert_eq!(outcome.status, MissionStatus::BudgetExhausted);
        assert_eq!(evaluator_calls.load(Ordering::SeqCst), 0);
        let lineage = store.mission_lineage("mission-1").unwrap();
        assert!(lineage.candidates.is_empty());
        assert!(lineage.iterations[0].candidate_artifact_id.is_none());
        assert_eq!(lineage.evaluations.len(), 0);
        assert_eq!(lineage.iterations[0].verdict, IterationVerdict::Crash);
        assert_eq!(
            lineage.iterations[0].failure_class.as_deref(),
            Some("live_capability_reject")
        );
        assert_eq!(
            lineage.iterations[0].failure_explanation.as_deref(),
            Some("unsupported live operator: rank")
        );
    }

    #[test]
    fn rejected_gp_duplicates_remain_queryable() {
        let mut store = AlphaStore::open_in_memory().unwrap();
        let mut mission = mission();
        mission.search_budget.max_candidates = 2;
        mission.completion_policy.min_kept_candidates = 2;
        store.create_mission(&mission).unwrap();
        let ast = FactorAst::call(
            FactorOperator::Add,
            vec![
                FactorAst::Terminal(FactorTerminal::Field("book_imbalance".to_string())),
                FactorAst::Terminal(FactorTerminal::Field("book_imbalance".to_string())),
            ],
        )
        .unwrap();

        AutoResearchKernel::new(
            &mut store,
            FixedFormulaEngine {
                ast,
                kind: EngineKind::GeneticProgramming,
            },
            PassingEvaluator,
        )
        .run("mission-1", &dataset(), RunControl::default())
        .unwrap();

        let lineage = store.mission_lineage("mission-1").unwrap();
        assert_eq!(lineage.candidates.len(), 2);
        assert_eq!(
            lineage.iterations[1].failure_class.as_deref(),
            Some("duplicate_candidate")
        );
        assert_eq!(
            lineage.iterations[1].candidate_artifact_id.as_deref(),
            Some("mission-1-candidate-2")
        );
    }

    #[test]
    fn resume_rejects_engine_kind_change_before_mission_state_transition() {
        let mut store = AlphaStore::open_in_memory().unwrap();
        store.create_mission(&mission()).unwrap();
        AutoResearchKernel::new(
            &mut store,
            CountingEngine {
                calls: Arc::new(AtomicUsize::new(0)),
                crash: false,
            },
            PassingEvaluator,
        )
        .run(
            "mission-1",
            &dataset(),
            RunControl {
                max_new_iterations: Some(1),
            },
        )
        .unwrap();

        let error = AutoResearchKernel::new(
            &mut store,
            GeneticProgrammingEngine::new(7, vec!["signal".to_string()], 4, 3).unwrap(),
            PassingEvaluator,
        )
        .run("mission-1", &dataset(), RunControl::default())
        .unwrap_err();
        assert!(matches!(error, EngineError::Checkpoint(_)));
        assert_eq!(
            store.get_mission("mission-1").unwrap().status,
            MissionStatus::Paused
        );
    }

    #[test]
    fn proposal_crashes_remain_queryable() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut store = AlphaStore::open_in_memory().unwrap();
        store.create_mission(&mission()).unwrap();
        let engine = CountingEngine { calls, crash: true };
        let mut kernel = AutoResearchKernel::new(&mut store, engine, PassingEvaluator);
        let outcome = kernel
            .run("mission-1", &dataset(), RunControl::default())
            .unwrap();
        assert_eq!(outcome.status, MissionStatus::BudgetExhausted);
        assert!(store
            .mission_lineage("mission-1")
            .unwrap()
            .iterations
            .iter()
            .all(|iteration| iteration.verdict == IterationVerdict::Crash));
    }

    #[test]
    fn gp_resume_restores_history_and_keeps_candidate_artifacts_unique() {
        let mut store = AlphaStore::open_in_memory().unwrap();
        let mut mission = mission();
        mission.search_budget.max_candidates = 4;
        mission.search_budget.max_expansions = 50;
        mission.completion_policy.min_kept_candidates = 4;
        store.create_mission(&mission).unwrap();
        {
            let engine =
                GeneticProgrammingEngine::new(7, vec!["book_imbalance".to_string()], 8, 5).unwrap();
            AutoResearchKernel::new(&mut store, engine, PassingEvaluator)
                .run(
                    "mission-1",
                    &dataset(),
                    RunControl {
                        max_new_iterations: Some(2),
                    },
                )
                .unwrap();
        }
        {
            let engine =
                GeneticProgrammingEngine::new(7, vec!["book_imbalance".to_string()], 8, 5).unwrap();
            AutoResearchKernel::new(&mut store, engine, PassingEvaluator)
                .run("mission-1", &dataset(), RunControl::default())
                .unwrap();
        }
        let lineage = store.mission_lineage("mission-1").unwrap();
        let unique = lineage
            .candidates
            .iter()
            .map(|candidate| serde_json::to_string(&candidate.artifact).unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        // A non-live proposal is intentionally recorded only as a crash, not as a
        // candidate artifact. Resuming must preserve the accepted GP history and
        // never duplicate one of those artifacts.
        assert_eq!(lineage.iterations.len(), 4);
        assert_eq!(lineage.candidates.len(), unique.len());
        assert!(lineage.candidates.iter().all(|candidate| {
            matches!(
                &candidate.artifact,
                CandidateArtifact::Formula(ast) if validate_live_formula(ast).is_ok()
            )
        }));
    }

    #[test]
    fn expansion_budget_stops_additional_proposals() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut store = AlphaStore::open_in_memory().unwrap();
        let mut mission = mission();
        mission.search_budget.max_expansions = 2;
        store.create_mission(&mission).unwrap();
        let engine = CountingEngine {
            calls: calls.clone(),
            crash: false,
        };
        let mut kernel = AutoResearchKernel::new(&mut store, engine, PassingEvaluator);
        kernel
            .run("mission-1", &dataset(), RunControl::default())
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn real_engines_run_through_persistent_kernel() {
        let fields = vec!["best_bid".to_string(), "best_ask".to_string()];
        let gp_left =
            run_single_engine(GeneticProgrammingEngine::new(3, fields.clone(), 4, 4).unwrap());
        let gp_right = run_single_engine(GeneticProgrammingEngine::new(3, fields, 4, 4).unwrap());
        assert_eq!(gp_left, gp_right);
        assert!(gp_left.is_some());

        let mcts_left =
            run_single_engine(MctsEngine::new_live(9, "best_bid", "best_ask", 1.4, 3).unwrap());
        let mcts_right =
            run_single_engine(MctsEngine::new_live(9, "best_bid", "best_ask", 1.4, 3).unwrap());
        assert_eq!(mcts_left, mcts_right);
        assert!(mcts_left.is_some());

        assert!(run_single_engine(
            BayesianOptimizerEngine::new("oi", 5.0, 60.0, 12, 1e-6, 10.0, 0.01).unwrap()
        )
        .is_none());

        let traces = vec![
            OfflineTrace {
                state: "positive".to_string(),
                action: "rank".to_string(),
                reward: 1.0,
                next_state: "positive".to_string(),
                terminal: false,
            },
            OfflineTrace {
                state: "positive".to_string(),
                action: "mean".to_string(),
                reward: -1.0,
                next_state: "flat".to_string(),
                terminal: true,
            },
            OfflineTrace {
                state: "flat".to_string(),
                action: "rank".to_string(),
                reward: 0.2,
                next_state: "positive".to_string(),
                terminal: false,
            },
        ];
        assert!(run_single_engine(
            OfflineRlEngine::train("oi", "policy-1", &traces, 3, 0.2, 0.9, 20).unwrap()
        )
        .is_none());
    }

    #[test]
    fn deterministic_search_engines_obey_the_evaluation_to_live_contract() {
        fn check<P: ProposalEngine>(engine: P, expected_live: bool) {
            let dataset = live_contract_dataset();
            let mut store = AlphaStore::open_in_memory().unwrap();
            let mut mission = mission();
            mission.search_budget.max_candidates = 1;
            mission.search_budget.max_expansions = 256;
            mission.completion_policy.min_kept_candidates = 1;
            store.create_mission(&mission).unwrap();
            let evaluator = crate::formula_evaluator::FormulaEvaluator::new(
                alpha_domain::FormulaEvaluatorConfig::default(),
            )
            .unwrap();
            AutoResearchKernel::new(&mut store, engine, evaluator)
                .run("mission-1", &dataset, RunControl::default())
                .unwrap();

            let lineage = store.mission_lineage("mission-1").unwrap();
            let iteration = &lineage.iterations[0];
            if expected_live {
                let candidate = lineage
                    .candidates
                    .first()
                    .expect("live-capable engine should persist its candidate");
                let CandidateArtifact::Formula(ast) = &candidate.artifact else {
                    panic!("search engine did not produce a formula")
                };
                let proposal = EngineProposal {
                    candidate_id: candidate.candidate_id.clone(),
                    hypothesis: iteration.hypothesis.clone(),
                    artifact: candidate.artifact.clone(),
                    expansions: 0,
                    tokens: 0,
                    elapsed_ms: 0,
                };
                let sealed = crate::formula_evaluator::FormulaEvaluator::new(
                    alpha_domain::FormulaEvaluatorConfig::default(),
                )
                .unwrap()
                .evaluate_sealed(&proposal, &dataset);
                let promotion_artifact = candidate.artifact.to_governed_strategy_bundle_artifact();
                let strategy = FormulaStrategy::new(FormulaStrategyConfig {
                    name: "live-contract".to_string(),
                    symbol: Symbol::from("BTCUSDT"),
                    program: strategy_formula::FormulaProgram::Formula(ast.clone()),
                    max_order_notional: Decimal::ONE,
                    signal_threshold: 0.0,
                    target_position: false,
                    evaluation_interval_millis: None,
                    target_venue: None,
                    venue_spec: None,
                    cross_spread: None,
                });
                assert_eq!(iteration.verdict, IterationVerdict::Keep);
                assert!(validate_live_formula(ast).is_ok());
                assert!(sealed.unwrap().passed);
                assert!(promotion_artifact.is_ok());
                assert!(strategy.is_ok());
            } else {
                assert_eq!(iteration.verdict, IterationVerdict::Crash);
                assert_eq!(
                    iteration.failure_class.as_deref(),
                    Some("live_capability_reject")
                );
                assert!(lineage.candidates.is_empty());
                assert!(iteration.candidate_artifact_id.is_none());
                assert!(lineage.evaluations.is_empty());
            }
        }

        check(
            GeneticProgrammingEngine::new(3, vec!["book_imbalance".to_string()], 4, 4).unwrap(),
            true,
        );
        check(
            MctsEngine::new_live(4, "book_imbalance", "book_imbalance", 1.4, 3).unwrap(),
            true,
        );
        check(
            BayesianOptimizerEngine::new("book_imbalance", 5.0, 60.0, 12, 1e-6, 10.0, 0.01)
                .unwrap(),
            false,
        );
        let traces = vec![
            OfflineTrace {
                state: "negative".to_string(),
                action: "rank".to_string(),
                reward: 1.0,
                next_state: "negative".to_string(),
                terminal: false,
            },
            OfflineTrace {
                state: "negative".to_string(),
                action: "mean".to_string(),
                reward: -1.0,
                next_state: "flat".to_string(),
                terminal: true,
            },
            OfflineTrace {
                state: "flat".to_string(),
                action: "rank".to_string(),
                reward: 0.2,
                next_state: "negative".to_string(),
                terminal: false,
            },
        ];
        check(
            OfflineRlEngine::train("book_imbalance", "policy-1", &traces, 3, 0.2, 0.9, 20).unwrap(),
            false,
        );
    }

    #[test]
    fn mcts_kernel_resume_matches_uninterrupted_run() {
        fn candidates(split_after: Option<usize>) -> Vec<String> {
            let mut store = AlphaStore::open_in_memory().unwrap();
            let mut mission = mission();
            mission.search_budget.max_candidates = 4;
            mission.search_budget.max_expansions = 100;
            mission.completion_policy.min_kept_candidates = 4;
            store.create_mission(&mission).unwrap();
            if let Some(limit) = split_after {
                AutoResearchKernel::new(
                    &mut store,
                    MctsEngine::new(9, "signal", "signal", 1.4, 4).unwrap(),
                    PassingEvaluator,
                )
                .run(
                    "mission-1",
                    &dataset(),
                    RunControl {
                        max_new_iterations: Some(limit),
                    },
                )
                .unwrap();
            }
            AutoResearchKernel::new(
                &mut store,
                MctsEngine::new(9, "signal", "signal", 1.4, 4).unwrap(),
                PassingEvaluator,
            )
            .run("mission-1", &dataset(), RunControl::default())
            .unwrap();
            store
                .mission_lineage("mission-1")
                .unwrap()
                .candidates
                .into_iter()
                .map(|candidate| serde_json::to_string(&candidate.artifact).unwrap())
                .collect()
        }

        assert_eq!(candidates(Some(2)), candidates(None));
    }

    fn run_single_engine<P: ProposalEngine>(engine: P) -> Option<String> {
        let mut store = AlphaStore::open_in_memory().unwrap();
        let mut mission = mission();
        mission.search_budget.max_candidates = 1;
        store.create_mission(&mission).unwrap();
        AutoResearchKernel::new(&mut store, engine, PassingEvaluator)
            .run("mission-1", &dataset(), RunControl::default())
            .unwrap();
        store
            .mission_lineage("mission-1")
            .unwrap()
            .candidates
            .first()
            .map(|candidate| match &candidate.artifact {
                CandidateArtifact::Formula(ast) => ast.to_string(),
                other => panic!("expected formula candidate, got {other:?}"),
            })
    }
}
