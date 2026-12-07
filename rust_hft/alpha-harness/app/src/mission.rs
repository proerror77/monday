#[cfg(feature = "scientific")]
use crate::cli::DatasetArgs;
#[cfg(feature = "operator")]
use crate::cli::{print_json, MissionStatusArgs};
#[cfg(feature = "scientific")]
use crate::data_mission;
#[cfg(feature = "scientific")]
use alpha_domain::{
    canonical_json_hash, CexGpPolicyV1, CexResearchContentRefV1, MissionStatus, ResearchMission,
};
#[cfg(feature = "scientific")]
use alpha_engine::{
    engines::GeneticProgrammingEngine, evaluation::prepare_dataset,
    formula_evaluator::FormulaEvaluator, AutoResearchKernel, ProposalEngine, RunControl,
};
#[cfg(any(feature = "operator", feature = "scientific"))]
use alpha_store::AlphaStore;
#[cfg(feature = "operator")]
use alpha_store::StoreError;
#[cfg(any(feature = "scientific", test))]
use anyhow::bail;
#[cfg(test)]
use hft_factor_dsl::{validate_live_formula, FactorAst, FactorTerminal, LiveEventDomain};
#[cfg(feature = "scientific")]
use std::path::PathBuf;

#[cfg(feature = "scientific")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum EngineChoice {
    Gp,
}

#[cfg(feature = "scientific")]
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResearchEngineAuthority {
    CandidateResearchOnly,
}

#[cfg(feature = "scientific")]
#[derive(Debug, Clone)]
pub(crate) struct RunMissionArgs {
    pub(crate) db: PathBuf,
    pub(crate) mission_id: String,
    pub(crate) seed: u64,
    pub(crate) feature_fields: Vec<String>,
    pub(crate) max_new_iterations: Option<usize>,
    pub(crate) dataset: DatasetArgs,
}

#[cfg(feature = "scientific")]
#[derive(Debug, Clone, serde::Serialize)]
pub struct MissionRunReport {
    pub mission_id: String,
    pub status: MissionStatus,
    pub terminal_reason: Option<alpha_domain::MissionTerminalReason>,
    pub total_iterations: usize,
    pub new_iterations: usize,
    pub engine: EngineChoice,
    pub engine_authority: ResearchEngineAuthority,
    pub dataset_manifest_id: String,
    pub research_dataset: CexResearchContentRefV1,
    pub walk_forward_partition: CexResearchContentRefV1,
}

#[cfg(feature = "scientific")]
pub(crate) fn execute_governed_gp_mission(
    args: &RunMissionArgs,
    resume: bool,
    policy: &CexGpPolicyV1,
    candidate_namespace: &str,
) -> anyhow::Result<MissionRunReport> {
    if args.feature_fields.is_empty()
        || args
            .feature_fields
            .iter()
            .any(|field| field.trim().is_empty())
    {
        bail!("mission feature fields are required");
    }
    let mut store = AlphaStore::open(&args.db)?;
    let mission = store.get_mission(&args.mission_id)?;
    match (resume, &mission.status) {
        (false, MissionStatus::Pending | MissionStatus::Running) => {}
        (true, MissionStatus::Paused | MissionStatus::Running) => {}
        (false, _) => bail!("mission run requires a pending or running mission"),
        (true, _) => bail!("mission resume requires a paused or running mission"),
    }

    let manifest =
        data_mission::read_registered_research_dataset(&store, &args.dataset.dataset_manifest)?;
    let labels = manifest.evaluation_label_spec()?;
    let protocol = args.dataset.validation.evaluation_protocol(&labels)?;
    let owned_dataset = prepare_dataset(manifest.load_rows(&protocol.costs)?, &protocol)?;
    let dataset = &owned_dataset;
    let manifest_id = manifest.manifest_id().to_string();
    if mission.dataset_manifest_id.as_str() != manifest_id {
        bail!("mission dataset id does not match the supplied manifest");
    }
    let research_context = dataset.engine_context();
    let research_dataset_sha256 = canonical_json_hash(&research_context.rows())?;
    let research_dataset = CexResearchContentRefV1 {
        id: format!("cex-research-dataset-{research_dataset_sha256}"),
        content_sha256: research_dataset_sha256,
    };
    let walk_forward_partition_sha256 = canonical_json_hash(&serde_json::json!({
        "research_dataset": &research_dataset,
        "folds": research_context.folds(),
    }))?;
    let walk_forward_partition = CexResearchContentRefV1 {
        id: format!("cex-walk-forward-partition-{walk_forward_partition_sha256}"),
        content_sha256: walk_forward_partition_sha256,
    };
    let evaluator =
        FormulaEvaluator::for_governed_mission(&mission, policy).map_err(anyhow::Error::msg)?;
    let proposal_engine =
        build_governed_gp_engine(args, dataset, &mission, policy, candidate_namespace)?;
    let mut kernel = AutoResearchKernel::new(&mut store, proposal_engine, evaluator);
    let outcome = kernel.run(
        &args.mission_id,
        dataset,
        RunControl {
            max_new_iterations: args.max_new_iterations,
        },
    )?;
    Ok(MissionRunReport {
        mission_id: args.mission_id.clone(),
        status: outcome.status,
        terminal_reason: outcome.terminal_reason,
        total_iterations: outcome.total_iterations,
        new_iterations: outcome.new_iterations,
        engine: EngineChoice::Gp,
        engine_authority: ResearchEngineAuthority::CandidateResearchOnly,
        dataset_manifest_id: manifest_id,
        research_dataset,
        walk_forward_partition,
    })
}

#[cfg(feature = "operator")]
pub fn mission_status(args: MissionStatusArgs) -> anyhow::Result<()> {
    let store = AlphaStore::open(&args.db)?;
    let lineage = store.mission_lineage(&args.mission_id)?;
    let checkpoint = match store.get_checkpoint(&args.mission_id) {
        Ok(checkpoint) => Some(checkpoint),
        Err(StoreError::NotFound) => None,
        Err(error) => return Err(error.into()),
    };
    print_json(&serde_json::json!({
        "mission": lineage.mission,
        "iteration_count": lineage.iterations.len(),
        "candidate_count": lineage.candidates.len(),
        "evaluation_count": lineage.evaluations.len(),
        "checkpoint": checkpoint,
    }))
}

#[cfg(feature = "scientific")]
fn build_governed_gp_engine(
    args: &RunMissionArgs,
    dataset: &alpha_engine::evaluation::PreparedDataset,
    mission: &ResearchMission,
    policy: &CexGpPolicyV1,
    candidate_namespace: &str,
) -> anyhow::Result<Box<dyn ProposalEngine>> {
    let fields = args
        .feature_fields
        .iter()
        .map(|field| field.trim().to_string())
        .collect::<std::collections::BTreeSet<_>>();
    if fields.is_empty()
        || fields.contains("")
        || fields
            .iter()
            .any(|field| !dataset.feature_names().contains(field))
    {
        bail!(
            "feature fields must be non-empty and registered by the prepared dataset: {:?}",
            dataset.feature_names()
        );
    }
    let fields = fields.into_iter().collect::<Vec<_>>();
    if fields != policy.admitted_fields
        || args.seed != policy.seed
        || mission.search_budget != policy.budget
    {
        bail!("mission GP execution drifted from its frozen policy");
    }
    Ok(Box::new(
        GeneticProgrammingEngine::new_governed(policy.clone(), candidate_namespace.to_string())
            .map_err(anyhow::Error::msg)?,
    ))
}

#[cfg(test)]
pub(crate) fn validate_live_feature_fields(fields: &[String]) -> anyhow::Result<()> {
    let mut event_domain = None;
    for field in fields {
        let field = field.trim();
        let capability = validate_live_formula(&FactorAst::Terminal(FactorTerminal::Field(
            field.to_string(),
        )))
        .map_err(|error| {
            anyhow::anyhow!("feature field {field} is not live executable: {error}")
        })?;
        if let Some(existing) = event_domain {
            if existing != capability.event_domain {
                bail!(
                    "feature fields span live event domains: {} and {}",
                    live_event_domain_name(existing),
                    live_event_domain_name(capability.event_domain)
                );
            }
        } else {
            event_domain = Some(capability.event_domain);
        }
    }
    Ok(())
}

#[cfg(test)]
fn live_event_domain_name(domain: LiveEventDomain) -> &'static str {
    match domain {
        LiveEventDomain::Snapshot => "snapshot",
        LiveEventDomain::Bar => "bar",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "scientific")]
    use alpha_domain::{MissionCompletionPolicy, SearchBudget, ValidatorMode};
    #[cfg(feature = "scientific")]
    use chrono::Utc;
    #[cfg(feature = "scientific")]
    use hft_research_manifest::ManifestId;

    #[test]
    #[cfg(feature = "scientific")]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy research harness wall-clock boundary"
    )]
    fn native_search_driver_rejects_scope_drift_without_spending_trials() -> anyhow::Result<()> {
        let fixture = crate::mission_campaign::tests::native_prepared_fixture_for_tests();
        let protocol: alpha_domain::EvaluationProtocolV1 =
            serde_json::from_str(&fixture.inputs.prepared().original_metadata().protocol_json)?;
        let dataset = alpha_engine::evaluation::prepare_native_campaign_dataset(
            fixture.inputs.prepared(),
            &protocol,
        )?;
        let fields = vec!["book_imbalance".to_owned()];
        let budget = SearchBudget {
            max_candidates: 2,
            max_expansions: 2,
            max_tokens: 0,
            max_seconds: 0,
        };
        let policy =
            CexGpPolicyV1::controlled_v1("native-policy-denial", fields.clone(), 7, &budget)?;
        let mut store = AlphaStore::open_in_memory()?;
        let mission = ResearchMission {
            mission_id: "native-driver-denial".into(),
            objective: "test rejection".into(),
            hypothesis_scope: "genuine development rows".into(),
            mutable_scope: vec!["factor_ast".into()],
            dataset_manifest_id: ManifestId::new("native-driver-dataset")?,
            baseline_artifact_id: None,
            validation_mode: ValidatorMode::MissionValidator,
            validator_spec: serde_json::json!({}),
            search_budget: budget,
            completion_policy: MissionCompletionPolicy::default(),
            prompt_snapshot_id: None,
            search_policy_snapshot_id: policy.policy_id.clone(),
            status: MissionStatus::Pending,
            terminal_reason: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        store.create_mission(&mission)?;
        let invoke = |store: &mut AlphaStore,
                      data: &alpha_engine::evaluation::PreparedDataset,
                      expected: &alpha_domain::EvaluationProtocolV1,
                      selected: &CexGpPolicyV1,
                      seed| {
            hft_cex_search_driver::run(
                store,
                hft_cex_search_driver::NativeGpRequest {
                    mission_id: &mission.mission_id,
                    resume: false,
                    dataset: data,
                    original_manifest_id: mission.dataset_manifest_id.as_str(),
                    expected_protocol: expected,
                    feature_fields: &fields,
                    seed,
                    policy: selected,
                    candidate_namespace: "native-denial",
                    max_new_iterations: Some(1),
                },
            )
        };
        let mut wrong_protocol = protocol.clone();
        wrong_protocol.costs.fee_bps += 1.0;
        assert!(invoke(&mut store, &dataset, &wrong_protocol, &policy, 7)
            .unwrap_err()
            .to_string()
            .contains("protocol"));
        assert!(invoke(&mut store, &dataset, &protocol, &policy, 8)
            .unwrap_err()
            .to_string()
            .contains("frozen policy"));
        let mut wrong_budget = policy.clone();
        wrong_budget.budget.max_candidates += 1;
        assert!(invoke(&mut store, &dataset, &protocol, &wrong_budget, 7)
            .unwrap_err()
            .to_string()
            .contains("frozen policy"));
        let mut generic_protocol = protocol.clone();
        generic_protocol.walk_forward.initial_train_rows = 20;
        generic_protocol.walk_forward.validation_rows = 5;
        generic_protocol.walk_forward.fold_count = 1;
        generic_protocol.walk_forward.purge_rows = 20;
        generic_protocol.walk_forward.embargo_rows = 1;
        generic_protocol.walk_forward.sealed_holdout_rows = 10;
        let generic =
            prepare_dataset(fixture.inputs.prepared().rows().to_vec(), &generic_protocol)?;
        assert!(invoke(&mut store, &generic, &protocol, &policy, 7)
            .unwrap_err()
            .to_string()
            .contains("metadata-only withheld"));
        let lineage = store.mission_lineage(&mission.mission_id)?;
        assert!(lineage.iterations.is_empty());
        assert!(lineage.candidates.is_empty());
        assert!(lineage.evaluations.is_empty());
        assert_eq!(lineage.mission.status, MissionStatus::Pending);
        Ok(())
    }

    #[test]
    fn live_feature_fields_reject_mixed_event_domains() {
        let error =
            validate_live_feature_fields(&["best_bid".to_string(), "bar_return".to_string()])
                .unwrap_err();

        assert_eq!(
            error.to_string(),
            "feature fields span live event domains: snapshot and bar"
        );
    }

    #[test]
    fn live_feature_fields_reject_campaign_only_trade_flow() {
        let error = validate_live_feature_fields(&[
            alpha_domain::CEX_RESEARCH_AGGREGATE_TRADE_FLOW_IMBALANCE_FIELD.to_string(),
        ])
        .unwrap_err();

        assert!(error
            .to_string()
            .contains("aggregate_trade_flow_imbalance is not live executable"));
    }

    #[test]
    fn live_feature_fields_reject_lagged_cont_ofi() {
        let error = validate_live_feature_fields(&[
            alpha_domain::CEX_RESEARCH_CONT_OFI_LAG60S_FIELD.to_string(),
        ])
        .unwrap_err();

        assert!(error
            .to_string()
            .contains("cont_ofi_lag60s is not live executable"));
    }
}
