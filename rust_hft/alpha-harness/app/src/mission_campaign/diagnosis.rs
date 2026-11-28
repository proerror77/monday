//! Read-only outer-loop diagnosis for authenticated settled negative Campaigns.
//!
//! Consumes verified Campaign artifacts and an optional Campaign evidence
//! report, checks cryptographic bindings fail-closed, and emits one immutable
//! diagnosis report without training, mutating ledgers, or granting authority.

use super::*;
use crate::cli::CampaignDiagnoseArgs;
use crate::mission_metrics::campaign::{CampaignEvidenceReport, MAX_WORKSTATION_REPORT_BYTES};
use alpha_engine::campaign_diagnosis::{
    diagnose_negative_campaign, CampaignDiagnosisInputV1, CampaignFeatureFamilyV1,
    CampaignRoundDiagnosisInputV1,
};

const MAX_EVIDENCE_REPORT_BYTES: u64 = (MAX_WORKSTATION_REPORT_BYTES as u64) * 4;

pub fn diagnose(args: CampaignDiagnoseArgs) -> anyhow::Result<()> {
    let source = mission_dispatch::read_authenticated_settled_campaign_source(
        &args.control,
        &args.submission,
        &args.result,
        &args.settlement,
        &args.namespace,
    )?;
    if !source.is_negative() {
        bail!("Campaign diagnosis requires an authenticated negative settled Campaign");
    }
    let loaded = load_request(&args.request)?;
    validate_request(&loaded.request)?;
    let result: CampaignResultV1 = serde_json::from_slice(source.result_bytes())?;
    let result_sha256 = source.result_sha256().to_string();
    if result_sha256 != normalized_sha256("parent Campaign result", &args.result_sha256)? {
        bail!("parent Campaign result SHA256 mismatch");
    }
    if source.request() != &loaded.request
        || source.request_sha256() != loaded.sha256
        || source.result_sha256() != result_sha256
    {
        bail!("diagnosis request/result differs from the authenticated settled source");
    }
    validate_negative_campaign_result(&loaded, &result, &result_sha256)?;

    let evidence_report = args
        .evidence_report
        .as_deref()
        .map(load_evidence_report)
        .transpose()?;

    let input = build_diagnosis_input(
        &loaded,
        &result,
        &result_sha256,
        evidence_report
            .as_ref()
            .map(|(report, sha)| (report, sha.as_str())),
    )?;
    let report = diagnose_negative_campaign(&input).map_err(anyhow::Error::msg)?;
    let bytes = serde_json::to_vec_pretty(&report)?;
    let reused_existing = crate::mission_metrics::existing_output_matches(&args.output, &bytes)?;
    if !reused_existing {
        crate::mission_metrics::persist_immutable_bytes(&args.output, &bytes)?;
    }
    research_event(
        "alpha-harness",
        "campaign_diagnosis_completed",
        serde_json::json!({
            "campaign_id": &report.campaign_id,
            "diagnosis_id": &report.diagnosis_id,
            "root_cause": &report.root_cause,
            "next_action": &report.next_action,
            "output": args.output.display().to_string(),
            "reused_existing": reused_existing,
        }),
    );
    print_json(&serde_json::json!({
        "diagnosis_id": &report.diagnosis_id,
        "campaign_id": &report.campaign_id,
        "root_cause": &report.root_cause,
        "next_action": &report.next_action,
        "output": args.output.display().to_string(),
        "report_sha256": hft_research_artifacts::sha256_file(&args.output)?,
        "reused_existing": reused_existing,
        "report": &report,
    }))
}

fn load_evidence_report(path: &Path) -> anyhow::Result<(CampaignEvidenceReport, String)> {
    let file = File::open(path)
        .with_context(|| format!("open Campaign evidence report {}", path.display()))?;
    if file.metadata()?.len() > MAX_EVIDENCE_REPORT_BYTES {
        bail!("Campaign evidence report exceeds {MAX_EVIDENCE_REPORT_BYTES} bytes");
    }
    let mut bytes = Vec::new();
    file.take(MAX_EVIDENCE_REPORT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_EVIDENCE_REPORT_BYTES {
        bail!("Campaign evidence report grew beyond {MAX_EVIDENCE_REPORT_BYTES} bytes");
    }
    let sha256 = hex::encode(Sha256::digest(&bytes));
    let report: CampaignEvidenceReport = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse Campaign evidence report {}", path.display()))?;
    report.validate_identity()?;
    Ok((report, sha256))
}

fn build_diagnosis_input(
    loaded: &LoadedRequest,
    result: &CampaignResultV1,
    result_sha256: &str,
    evidence_report: Option<(&CampaignEvidenceReport, &str)>,
) -> anyhow::Result<CampaignDiagnosisInputV1> {
    let plan = &loaded.request.research_plan;
    let horizon_millis = match &plan.label_horizon {
        Some(horizon) => horizon
            .labels
            .observation_frequency_millis
            .checked_mul(u64::try_from(horizon.labels.horizon_buckets)?)
            .context("Campaign horizon milliseconds overflowed")?,
        None => 5_000,
    };
    if let Some(holding) = &plan.holding {
        if holding.horizon_millis != horizon_millis {
            bail!("Campaign holding horizon differs from its label horizon");
        }
    }

    let feature_family =
        if plan.feature_fields == CexCampaignResearchPlanV1::canonical().feature_fields {
            CampaignFeatureFamilyV1::H1Snapshot
        } else if plan.feature_fields == CexCampaignResearchPlanV1::h2().feature_fields {
            CampaignFeatureFamilyV1::H2LaggedContOfi
        } else {
            CampaignFeatureFamilyV1::Custom {
                fields: plan.feature_fields.clone(),
            }
        };

    if let Some((evidence, _)) = evidence_report {
        if evidence.campaign_id != loaded.request.campaign_id
            || evidence.request_sha256 != loaded.sha256
            || evidence.campaign_result_sha256 != result_sha256
            || evidence.rounds.len() != result.rounds.len()
        {
            bail!("Campaign evidence report does not match the settled Campaign identity");
        }
    }

    let request_precheck = plan
        .development_precheck
        .as_ref()
        .map(|receipt| receipt.report.clone());

    let mut rounds = Vec::with_capacity(result.rounds.len());
    for (index, round) in result.rounds.iter().enumerate() {
        let round_evidence = evidence_report.map(|(evidence, _)| &evidence.rounds[index]);
        if let Some(ev) = round_evidence {
            if ev.round_id != round.round_id
                || ev.seed != round.seed
                || ev.mission_id != round.mission_id
                || ev.result_bundle_sha256 != round.result_bundle_sha256
            {
                bail!("Campaign evidence report round does not match the settled Campaign round");
            }
        }

        let (
            coverage_passed,
            predictive_passed,
            selected_passed,
            selected_time_series_ic,
            selected_time_series_rank_ic,
            selected_trade_count,
            selected_cumulative_net_return,
            selected_net_sharpe,
            selected_capacity_breached,
        ) = match (
            selected_supervised_feedback(&round.feedback),
            round.feedback.supervised_selected_evaluation_proof.as_ref(),
        ) {
            (Some(selected), Some(proof)) => {
                let facts = proof.screening_facts(selected)?;
                (
                    facts.coverage_passed,
                    facts.predictive_passed,
                    selected.passed,
                    selected.time_series_ic,
                    selected.time_series_rank_ic,
                    selected.trade_count,
                    selected.cumulative_net_return,
                    selected.net_sharpe,
                    selected.capacity_breached,
                )
            }
            (Some(_), None) => {
                bail!("Campaign diagnosis requires complete selected evaluation proof")
            }
            (None, Some(_)) => {
                bail!("Campaign round contains an unbound selected evaluation proof")
            }
            (None, None) => {
                let coverage_passed = !round.feedback.factors.is_empty()
                    && round.feedback.factors.iter().all(|factor| {
                        !factor
                            .rejection_codes
                            .contains(&CexFactorRejectionCodeV1::CoverageGateFailed)
                    });
                let predictive_passed = round.feedback.accepted_factors > 0;
                (
                    coverage_passed,
                    predictive_passed,
                    false,
                    None,
                    None,
                    0,
                    0.0,
                    0.0,
                    false,
                )
            }
        };

        let label_space_precheck = round_evidence
            .and_then(|ev| ev.label_space_precheck.clone())
            .or_else(|| request_precheck.clone());

        rounds.push(CampaignRoundDiagnosisInputV1 {
            round_id: round.round_id.clone(),
            seed: round.seed,
            termination_reason: round.termination_reason.clone(),
            coverage_passed,
            predictive_passed,
            selected_passed,
            selected_time_series_ic,
            selected_time_series_rank_ic,
            selected_trade_count,
            selected_cumulative_net_return,
            selected_net_sharpe,
            selected_capacity_breached,
            replay_passed: round.feedback.supervised_replay.as_ref().map(|r| r.passed),
            label_space_precheck,
            calendar_validation: round_evidence.and_then(|ev| ev.calendar_validation.clone()),
            calendar_prediction_diagnostics: round_evidence
                .and_then(|ev| ev.calendar_prediction_diagnostics.clone()),
        });
    }

    Ok(CampaignDiagnosisInputV1 {
        campaign_id: loaded.request.campaign_id.clone(),
        request_sha256: loaded.sha256.clone(),
        campaign_result_sha256: result_sha256.to_string(),
        evidence_report_sha256: evidence_report.map(|(_, sha)| sha.to_string()),
        termination_reason: result.termination_reason.clone(),
        feature_family,
        horizon_millis,
        holding_enabled: plan.holding.is_some(),
        calendar_enabled: plan.calendar.is_some(),
        supervised_model_scope: plan.supervised_model_scope,
        rounds,
    })
}

#[cfg(test)]
fn diagnose_loaded_for_test(
    loaded: &LoadedRequest,
    result: &CampaignResultV1,
    result_sha256: &str,
    evidence_report: Option<(&CampaignEvidenceReport, &str)>,
) -> anyhow::Result<alpha_engine::campaign_diagnosis::CampaignDiagnosisReportV1> {
    let input = build_diagnosis_input(loaded, result, result_sha256, evidence_report)?;
    diagnose_negative_campaign(&input).map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mission_metrics::campaign::RoundEvidenceReport;
    use alpha_domain::{
        EvaluationCostsV1, EvaluationLabelSpecV1, EvaluationMetrics, EvaluationProtocolV1,
        EvaluationWalkForwardV1, FoldEvaluationMetrics, FoldPredictiveMetrics,
        FormulaEvaluatorConfig, PredictiveMetrics, CEX_BASELINE_WALK_FORWARD_EVALUATOR_VERSION,
    };
    use alpha_engine::{
        campaign_diagnosis::{CampaignRootCauseV1, NextHypothesisActionV1},
        label_precheck::LabelSpacePrecheckV1,
    };

    fn test_loaded_request() -> LoadedRequest {
        let request = super::super::test_support::valid_request();
        let sha256 = hex::encode(Sha256::digest(serialize_request(&request).unwrap()));
        LoadedRequest { request, sha256 }
    }

    fn zero_trade_evaluation() -> CandidateEvaluation {
        let config = FormulaEvaluatorConfig::for_trials(2).unwrap();
        let protocol = EvaluationProtocolV1::new(
            EvaluationWalkForwardV1 {
                initial_train_rows: 100,
                validation_rows: 50,
                fold_count: 2,
                purge_rows: 10,
                embargo_rows: 5,
                sealed_holdout_rows: 50,
            },
            EvaluationCostsV1 {
                fee_bps: 2.0,
                rebate_bps: 0.0,
                funding_bps: 0.0,
                latency_bps: 0.5,
                slippage_bps: 0.0,
                cross_spread: true,
                position_notional_usd: 1_000.0,
                capacity_depth_levels: 5,
                max_book_depth_fraction: 0.05,
            },
            EvaluationLabelSpecV1 {
                horizon_buckets: 5,
                observation_frequency_millis: 1_000,
            },
        )
        .unwrap();
        let protocol_hash = protocol.content_hash().unwrap();
        let predictive = PredictiveMetrics::from_folds(vec![
            FoldPredictiveMetrics {
                fold_index: 1,
                row_count: 50,
                time_series_ic: Some(0.08),
                time_series_rank_ic: Some(0.07),
            },
            FoldPredictiveMetrics {
                fold_index: 2,
                row_count: 50,
                time_series_ic: Some(0.09),
                time_series_rank_ic: Some(0.08),
            },
        ]);
        let folds = vec![
            FoldEvaluationMetrics {
                fold_index: 1,
                row_count: 50,
                trade_count: 0,
                total_turnover: 0.0,
                mean_net_return: 0.0,
                cumulative_net_return: 0.0,
                max_drawdown: 0.0,
                net_sharpe: 0.0,
                raw_score: 0.0,
                max_book_depth_fraction: Some(0.0),
            },
            FoldEvaluationMetrics {
                fold_index: 2,
                row_count: 50,
                trade_count: 0,
                total_turnover: 0.0,
                mean_net_return: 0.0,
                cumulative_net_return: 0.0,
                max_drawdown: 0.0,
                net_sharpe: 0.0,
                raw_score: 0.0,
                max_book_depth_fraction: Some(0.0),
            },
        ];
        let adjusted_score = config.adjusted_score(0.0).unwrap();
        CandidateEvaluation {
            passed: false,
            score: adjusted_score,
            failure_reasons: vec![
                "fold 1 trade count 0 is below 5".into(),
                "fold 2 trade count 0 is below 5".into(),
            ],
            evaluator_version: CEX_BASELINE_WALK_FORWARD_EVALUATOR_VERSION.into(),
            evaluator_config: serde_json::to_value(&config).unwrap(),
            evaluation_protocol: Some(protocol),
            evaluation_protocol_hash: Some(protocol_hash),
            metrics: EvaluationMetrics {
                predictive,
                row_count: 100,
                trade_count: 0,
                total_turnover: 0.0,
                mean_net_return: 0.0,
                cumulative_net_return: 0.0,
                max_drawdown: 0.0,
                net_sharpe: 0.0,
                raw_score: 0.0,
                adjusted_score,
                folds,
            },
        }
    }

    fn negative_result_fixture(loaded: &LoadedRequest) -> CampaignResultV1 {
        let evaluation = zero_trade_evaluation();
        let summary = campaign_evaluation_feedback(&evaluation);
        let proof = CampaignSelectedEvaluationProofV1::from_evaluation(&evaluation).unwrap();
        let factor_attempts = loaded.request.research_plan.max_candidates().unwrap();
        let consumed_per_round = factor_attempts + 3;
        CampaignResultV1 {
            schema_version: CAMPAIGN_RESULT_SCHEMA_V9.into(),
            campaign_id: loaded.request.campaign_id.clone(),
            request_sha256: loaded.sha256.clone(),
            build_source_revision: loaded.request.build_source_revision.clone(),
            image_identity: loaded.request.image_identity.clone(),
            campaign_inputs_sha256: loaded.request.campaign_inputs_sha256.clone(),
            producer_source_revision: loaded.request.producer_source_revision.clone(),
            producer_image_identity: loaded.request.producer_image_identity.clone(),
            research_plan_sha256: loaded.request.research_plan.content_hash().unwrap(),
            learning_directive: None,
            learning_directive_sha256: None,
            search_policy_revision: Some(
                loaded.request.research_plan.search_policy_revision.clone(),
            ),
            holdout_id: loaded.request.holdout_id.clone(),
            declared_total_trials: loaded.request.declared_total_trials,
            consumed_trials: consumed_per_round * loaded.request.rounds.len(),
            stop_rule: STOP_RULE_V2.into(),
            termination_reason: "campaign_no_candidate".into(),
            rounds: loaded
                .request
                .rounds
                .iter()
                .map(|round| CampaignMissionLedgerV1 {
                    round_id: round.round_id.clone(),
                    seed: round.seed,
                    identity: round.identity.clone(),
                    mission_id: format!("mission-{}", round.round_id),
                    mission_sha256: "5".repeat(64),
                    request_sha256: Some(loaded.sha256.clone()),
                    result_bundle_sha256: "6".repeat(64),
                    result_readback_bundle_sha256: "6".repeat(64),
                    replay_receipt_id: None,
                    replay_gate_passed: Some(false),
                    supervised_candidate_id: Some("selected-ridge".into()),
                    supervised_replay_receipt_id: None,
                    supervised_replay_gate_passed: None,
                    final_precommit_id: None,
                    sealed_receipt_id: None,
                    sealed_passed: None,
                    strategy_bundle_id: None,
                    promotion_id: None,
                    selected_candidate_id: None,
                    selected_candidate_content_hash: None,
                    selected_score: None,
                    consumed_trials: consumed_per_round,
                    termination_reason: "no_passing_supervised_model".into(),
                    feedback: CampaignRoundFeedbackV1 {
                        calendar_validation: None,
                        factor_attempts,
                        model_attempts: Some(3),
                        accepted_factors: 1,
                        factors: (0..factor_attempts)
                            .map(|index| CampaignFactorFeedbackV1 {
                                factor_signature_sha256: format!("{index:064x}"),
                                source_features: vec!["book_imbalance".into()],
                                rejection_codes: if index == 0 {
                                    Vec::new()
                                } else {
                                    vec![CexFactorRejectionCodeV1::EvaluationFailed]
                                },
                                evaluation: (index == 0).then(|| summary.clone()),
                            })
                            .collect(),
                        baseline_gate_passed: false,
                        baseline_failure_codes: vec![
                            CexBaselineFailureCodeV1::InsufficientEvidence,
                        ],
                        ridge: Some(summary.clone()),
                        cart: Some(summary.clone()),
                        burn: Some(summary.clone()),
                        supervised_ridge: Some(summary.clone()),
                        supervised_cart: Some(summary.clone()),
                        supervised_burn: Some(summary.clone()),
                        supervised_selected: Some(summary.clone()),
                        supervised_selected_evaluation_proof: Some(proof.clone()),
                        supervised_selected_candidate_id: Some("selected-ridge".into()),
                        supervised_replay: None,
                    },
                })
                .collect(),
            selected_round_id: None,
            selected_candidate_id: None,
            selected_candidate_content_hash: None,
            finalization: None,
        }
    }

    #[test]
    fn diagnoses_negative_campaign_from_settled_result_and_evidence_report() {
        let loaded = test_loaded_request();
        let result = negative_result_fixture(&loaded);
        let result_sha256 = "9".repeat(64);

        let precheck = LabelSpacePrecheckV1 {
            schema_version: "cex-label-space-precheck-v1".into(),
            scope: "search_visible_development_and_validation_overlapping_labels".into(),
            horizon_millis: 5_000,
            observations: 10_795,
            excluded_unmatured_labels: 5,
            absolute_p50_bps: Some(0.25),
            absolute_p95_bps: Some(0.93),
            absolute_max_bps: Some(6.1),
            entry_cost_min_bps: Some(5.01),
            entry_cost_max_bps: Some(5.2),
            entry_cost_median_bps: Some(5.05),
            median_spread_bps: Some(0.05),
            observations_above_cost: 10,
            fraction_above_cost: Some(10.0 / 10_795.0),
            cancels_experiment: false,
        };
        let evidence_rounds = result
            .rounds
            .iter()
            .map(|round| RoundEvidenceReport {
                round_id: round.round_id.clone(),
                seed: round.seed,
                mission_id: round.mission_id.clone(),
                result_bundle_sha256: round.result_bundle_sha256.clone(),
                model_metrics: None,
                mlp_folds: vec![],
                label_space_precheck: Some(precheck.clone()),
                calendar_validation: None,
                calendar_prediction_diagnostics: None,
                calendar_replay: None,
            })
            .collect();
        let evidence = CampaignEvidenceReport::new(
            loaded.request.campaign_id.clone(),
            loaded.sha256.clone(),
            result_sha256.clone(),
            loaded.request.build_source_revision.clone(),
            result.termination_reason.clone(),
            result.consumed_trials,
            evidence_rounds,
        )
        .unwrap();
        let evidence_sha = "8".repeat(64);

        let report = diagnose_loaded_for_test(
            &loaded,
            &result,
            &result_sha256,
            Some((&evidence, &evidence_sha)),
        )
        .unwrap();
        assert_eq!(
            report.root_cause,
            CampaignRootCauseV1::InsufficientLabelMassAboveCost
        );
        assert_eq!(
            report.next_action,
            NextHypothesisActionV1::ExtendLabelHorizon {
                from_seconds: 5,
                suggested_seconds: 30,
                purge_rows: 60,
                embargo_rows: 30,
                requires_horizon_registration: false,
            }
        );

        // Tampered evidence report binding must fail closed.
        let mut tampered = evidence.clone();
        tampered.campaign_result_sha256 = "0".repeat(64);
        assert!(diagnose_loaded_for_test(
            &loaded,
            &result,
            &result_sha256,
            Some((&tampered, &evidence_sha)),
        )
        .is_err());
    }

    #[test]
    fn diagnoses_empty_factor_bank_as_weak_predictive_instead_of_bailing() {
        let loaded = test_loaded_request();
        let mut result = negative_result_fixture(&loaded);
        let result_sha256 = "7".repeat(64);
        for round in &mut result.rounds {
            round.feedback.accepted_factors = 0;
            round.feedback.supervised_selected = None;
            round.feedback.supervised_selected_evaluation_proof = None;
            round.feedback.supervised_selected_candidate_id = None;
        }
        let report = diagnose_loaded_for_test(&loaded, &result, &result_sha256, None).unwrap();
        assert_eq!(report.root_cause, CampaignRootCauseV1::WeakPredictiveSignal);
        assert_eq!(
            report.next_action,
            NextHypothesisActionV1::SwitchRepresentation {
                from_family: "h1_snapshot".into(),
                suggested_family: "h2_lagged_ofi".into(),
                requires_new_materialization: true,
            }
        );
    }

    #[test]
    fn diagnose_command_fails_closed_without_authenticated_settlement_and_checks_report_hash() {
        let loaded = test_loaded_request();
        let result = negative_result_fixture(&loaded);
        let root = tempfile::tempdir().unwrap();
        let request_path = root.path().join("request.json");
        let result_path = root.path().join("result.json");
        let output_path = root.path().join("diagnosis.json");
        std::fs::write(
            &request_path,
            super::super::serialize_request(&loaded.request).unwrap(),
        )
        .unwrap();
        hft_research_artifacts::write_json_atomic(&result_path, &result).unwrap();
        let args = CampaignDiagnoseArgs {
            control: root.path().join("missing-control.json"),
            submission: root.path().join("missing-submission.json"),
            settlement: root.path().join("missing-settlement.json"),
            namespace: "monday-research".into(),
            request: request_path,
            result_sha256: hft_research_artifacts::sha256_file(&result_path).unwrap(),
            result: result_path,
            evidence_report: None,
            output: output_path.clone(),
        };
        assert!(diagnose(args).is_err());
        assert!(!output_path.exists());

        let evidence = CampaignEvidenceReport::new(
            loaded.request.campaign_id.clone(),
            loaded.sha256.clone(),
            "9".repeat(64),
            loaded.request.build_source_revision.clone(),
            result.termination_reason.clone(),
            result.consumed_trials,
            vec![],
        )
        .unwrap();
        let evidence_path = root.path().join("evidence.json");
        hft_research_artifacts::write_json_atomic(&evidence_path, &evidence).unwrap();
        assert!(load_evidence_report(&evidence_path).is_ok());

        let mut tampered = evidence;
        tampered.consumed_trials += 1;
        let tampered_path = root.path().join("tampered-evidence.json");
        hft_research_artifacts::write_json_atomic(&tampered_path, &tampered).unwrap();
        assert!(load_evidence_report(&tampered_path).is_err());
    }
}
