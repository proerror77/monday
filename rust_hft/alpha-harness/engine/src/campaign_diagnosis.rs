//! Deterministic, zero-fit outer-loop attribution for negative CEX Campaigns.
//!
//! This module maps verified negative Campaign evidence onto one explicit root
//! cause and bounded next-hypothesis action. It never trains models, relaxes
//! costs, opens holdout, or grants compute/deployment authority.

use crate::{
    final_models::CalendarValidationSummaryV1, label_precheck::LabelSpacePrecheckV1,
    prediction_diagnostics::CalendarPredictionDiagnosticsV1,
};
use alpha_domain::{canonical_json_hash, CexSupervisedModelScopeV1};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const CAMPAIGN_DIAGNOSIS_SCHEMA_V1: &str = "monday.cex_campaign_diagnosis.v1";

/// Minimum development fraction of overlapping labels exceeding frozen entry
/// costs before a zero-trade run is attributed to model/representation limits
/// instead of a thin label-to-cost horizon.
pub const MIN_VIABLE_LABEL_FRACTION_ABOVE_COST: f64 = 0.01;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CampaignFeatureFamilyV1 {
    H1Snapshot,
    H2LaggedContOfi,
    Custom { fields: Vec<String> },
}

impl CampaignFeatureFamilyV1 {
    fn label(&self) -> String {
        match self {
            Self::H1Snapshot => "h1_snapshot".into(),
            Self::H2LaggedContOfi => "h2_lagged_ofi".into(),
            Self::Custom { .. } => "custom".into(),
        }
    }

    fn validate(&self) -> Result<(), String> {
        if let Self::Custom { fields } = self {
            if fields.is_empty() || fields.iter().any(|field| field.trim().is_empty()) {
                return Err("custom feature family requires non-empty field names".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignStageMetricsV1 {
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predictive_passed: Option<bool>,
    pub time_series_ic: Option<f64>,
    pub time_series_rank_ic: Option<f64>,
    pub trade_count: usize,
    pub cumulative_net_return: f64,
    pub net_sharpe: f64,
    pub capacity_breached: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignRoundDiagnosisInputV1 {
    pub round_id: String,
    pub seed: u64,
    pub termination_reason: String,
    pub round_passed: bool,
    pub coverage_passed: bool,
    pub predictive_passed: bool,
    pub selected_passed: bool,
    pub selected_time_series_ic: Option<f64>,
    pub selected_time_series_rank_ic: Option<f64>,
    pub selected_trade_count: usize,
    pub selected_cumulative_net_return: f64,
    pub selected_net_sharpe: f64,
    pub selected_capacity_breached: bool,
    pub replay_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replay_failures: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar_validation_metrics: Option<CampaignStageMetricsV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar_replay_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calendar_replay_failures: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_space_precheck: Option<LabelSpacePrecheckV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar_validation: Option<CalendarValidationSummaryV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar_prediction_diagnostics: Option<CalendarPredictionDiagnosticsV1>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignDiagnosisInputV1 {
    pub campaign_id: String,
    pub request_sha256: String,
    pub campaign_result_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_report_sha256: Option<String>,
    pub termination_reason: String,
    pub feature_family: CampaignFeatureFamilyV1,
    pub horizon_millis: u64,
    pub holding_enabled: bool,
    pub calendar_enabled: bool,
    pub supervised_model_scope: CexSupervisedModelScopeV1,
    pub rounds: Vec<CampaignRoundDiagnosisInputV1>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignRootCauseV1 {
    DataOrCoverageFailure,
    MissingZeroFitAttribution,
    InsufficientLabelMassAboveCost,
    WeakPredictiveSignal,
    DirectionOrPolicyConstrainedEntries,
    ForecastBelowCostDespiteTailLabels,
    TurnoverOrCapacityDrag,
    NegativeNetWithoutPositiveIc,
    MixedRoundOutcomes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum NextHypothesisActionV1 {
    FixDataReadiness,
    RunZeroFitAttribution,
    ExtendLabelHorizon {
        from_seconds: u64,
        suggested_seconds: u64,
        purge_rows: usize,
        embargo_rows: usize,
        requires_horizon_registration: bool,
    },
    SwitchRepresentation {
        from_family: String,
        suggested_family: String,
        requires_new_materialization: bool,
    },
    TestNonlinearModelFamily {
        from_scope: CexSupervisedModelScopeV1,
        suggested_scope: CexSupervisedModelScopeV1,
    },
    TightenTurnoverControl {
        policy: String,
    },
    RetainNegativeAndStop {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignDiagnosisEvidenceV1 {
    pub diagnosed_stage: String,
    pub round_count: usize,
    pub all_rounds_coverage_passed: bool,
    pub all_rounds_predictive_passed: bool,
    pub total_selected_trades: usize,
    pub any_capacity_breached: bool,
    pub min_selected_ic: Option<f64>,
    pub max_selected_ic: Option<f64>,
    pub min_selected_net_return: f64,
    pub min_selected_net_sharpe: f64,
    pub precheck_observations: Option<usize>,
    pub precheck_observations_above_cost: Option<usize>,
    pub precheck_fraction_above_cost: Option<f64>,
    pub precheck_absolute_p95_bps: Option<f64>,
    pub precheck_entry_cost_min_bps: Option<f64>,
    pub validation_max_prediction_bps: Option<f64>,
    pub validation_mse_over_zero: Option<f64>,
    pub validation_calibration_slope: Option<f64>,
    pub validation_eligible_labels_above_cost: Option<usize>,
    pub validation_eligible_predictions_above_cost: Option<usize>,
    pub validation_eligible_signals_blocked_by_direction: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignDiagnosisBoundariesV1 {
    pub training_performed: bool,
    pub sealed_holdout_opened: bool,
    pub costs_unchanged: bool,
    pub grant_authority: bool,
    pub deployment_authority: bool,
}

impl CampaignDiagnosisBoundariesV1 {
    fn strict() -> Self {
        Self {
            training_performed: false,
            sealed_holdout_opened: false,
            costs_unchanged: true,
            grant_authority: false,
            deployment_authority: false,
        }
    }

    fn is_strict(&self) -> bool {
        !self.training_performed
            && !self.sealed_holdout_opened
            && self.costs_unchanged
            && !self.grant_authority
            && !self.deployment_authority
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignDiagnosisReportV1 {
    pub schema_version: String,
    pub diagnosis_id: String,
    pub campaign_id: String,
    pub request_sha256: String,
    pub campaign_result_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_report_sha256: Option<String>,
    pub root_cause: CampaignRootCauseV1,
    pub next_action: NextHypothesisActionV1,
    pub evidence: CampaignDiagnosisEvidenceV1,
    pub hypothesis_statement: String,
    pub falsification_criterion: String,
    pub boundaries: CampaignDiagnosisBoundariesV1,
}

impl CampaignDiagnosisReportV1 {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != CAMPAIGN_DIAGNOSIS_SCHEMA_V1
            || self.campaign_id.trim().is_empty()
            || !valid_sha256(&self.request_sha256)
            || !valid_sha256(&self.campaign_result_sha256)
            || self
                .evidence_report_sha256
                .as_deref()
                .is_some_and(|digest| !valid_sha256(digest))
            || self.hypothesis_statement.trim().is_empty()
            || self.falsification_criterion.trim().is_empty()
            || !self.boundaries.is_strict()
        {
            return Err(
                "Campaign diagnosis report schema, identity, or boundary is invalid".into(),
            );
        }
        let expected = self.expected_diagnosis_id()?;
        if self.diagnosis_id != expected {
            return Err("Campaign diagnosis report identity hash drifted".into());
        }
        Ok(())
    }

    fn expected_diagnosis_id(&self) -> Result<String, String> {
        let mut semantic = self.clone();
        semantic.diagnosis_id.clear();
        let digest = canonical_json_hash(&semantic).map_err(|error| error.to_string())?;
        Ok(format!("cex-campaign-diagnosis-{digest}"))
    }
}

pub fn diagnose_negative_campaign(
    input: &CampaignDiagnosisInputV1,
) -> Result<CampaignDiagnosisReportV1, String> {
    validate_input(input)?;
    let effective: Vec<EffectiveRoundMetrics> = input
        .rounds
        .iter()
        .map(|round| effective_round_metrics(input, round))
        .collect();
    let evidence = summarize_evidence(&input.rounds, &effective)?;
    let (root_cause, next_action, hypothesis_statement, falsification_criterion) =
        classify_and_route(input, &effective, &evidence);

    let mut report = CampaignDiagnosisReportV1 {
        schema_version: CAMPAIGN_DIAGNOSIS_SCHEMA_V1.into(),
        diagnosis_id: String::new(),
        campaign_id: input.campaign_id.clone(),
        request_sha256: input.request_sha256.clone(),
        campaign_result_sha256: input.campaign_result_sha256.clone(),
        evidence_report_sha256: input.evidence_report_sha256.clone(),
        root_cause,
        next_action,
        evidence,
        hypothesis_statement,
        falsification_criterion,
        boundaries: CampaignDiagnosisBoundariesV1::strict(),
    };
    report.diagnosis_id = report.expected_diagnosis_id()?;
    report.validate()?;
    Ok(report)
}

fn validate_input(input: &CampaignDiagnosisInputV1) -> Result<(), String> {
    if input.campaign_id.trim().is_empty()
        || input.campaign_id.len() > 128
        || input.campaign_id.chars().any(char::is_control)
        || !valid_sha256(&input.request_sha256)
        || !valid_sha256(&input.campaign_result_sha256)
        || input
            .evidence_report_sha256
            .as_deref()
            .is_some_and(|digest| !valid_sha256(digest))
        || input.termination_reason.trim().is_empty()
        || matches!(
            input.termination_reason.as_str(),
            "candidate_selected" | "campaign_passed" | "supervised_pre_holdout_candidate_kept"
        )
        || input.horizon_millis == 0
        || input.rounds.is_empty()
    {
        return Err("Campaign diagnosis input identity, horizon, or round set is invalid".into());
    }
    input.feature_family.validate()?;

    let mut round_ids = BTreeSet::new();
    for round in &input.rounds {
        if round.round_id.trim().is_empty()
            || !round_ids.insert(round.round_id.as_str())
            || round.termination_reason.trim().is_empty()
        {
            return Err("Campaign diagnosis round identity is invalid or duplicated".into());
        }
        if round.round_passed
            || matches!(
                round.termination_reason.as_str(),
                "supervised_pre_holdout_candidate_kept" | "pre_holdout_candidate_kept"
            )
        {
            return Err("Campaign diagnosis accepts only negative non-passing Campaigns".into());
        }
        if !input.calendar_enabled
            && (round.calendar_validation_metrics.is_some()
                || round.calendar_validation.is_some()
                || round.calendar_replay_passed.is_some()
                || !round.calendar_replay_failures.is_empty())
        {
            return Err(
                "non-calendar Campaign round cannot attach calendar validation data".into(),
            );
        }
        if !round.selected_cumulative_net_return.is_finite()
            || !round.selected_net_sharpe.is_finite()
            || round
                .selected_time_series_ic
                .is_some_and(|value| !value.is_finite())
            || round
                .selected_time_series_rank_ic
                .is_some_and(|value| !value.is_finite())
        {
            return Err("Campaign diagnosis round metrics contain a non-finite number".into());
        }
        if let Some(cal) = &round.calendar_validation_metrics {
            if !cal.cumulative_net_return.is_finite()
                || !cal.net_sharpe.is_finite()
                || cal.time_series_ic.is_some_and(|value| !value.is_finite())
                || cal
                    .time_series_rank_ic
                    .is_some_and(|value| !value.is_finite())
            {
                return Err(
                    "Campaign diagnosis calendar validation metrics contain a non-finite number"
                        .into(),
                );
            }
        }
        if let Some(precheck) = &round.label_space_precheck {
            validate_precheck(precheck, input.horizon_millis)?;
        }
        if let Some(validation) = &round.calendar_validation {
            validate_calendar_validation(validation)?;
            if let Some(cal) = &round.calendar_validation_metrics {
                if cal.passed != validation.evaluation.passed
                    || cal.trade_count != validation.evaluation.metrics.trade_count
                {
                    return Err(
                        "calendar validation metrics do not match calendar validation summary"
                            .into(),
                    );
                }
            }
        }
        if let Some(diagnostics) = &round.calendar_prediction_diagnostics {
            validate_prediction_diagnostics(diagnostics, round.calendar_validation.as_ref())?;
        }
        let calendar_failed = round
            .calendar_validation_metrics
            .as_ref()
            .is_some_and(|cal| !cal.passed)
            || round.calendar_replay_passed == Some(false)
            || matches!(
                round.termination_reason.as_str(),
                "insufficient_selection_evidence"
                    | "calendar_validation_gate_failed"
                    | "calendar_validation_replay_gate_failed"
            );
        let replay_failed = round.replay_passed == Some(false)
            || round.termination_reason == "supervised_replay_gate_failed";
        if round.selected_passed && !calendar_failed && !replay_failed {
            return Err(
                "Campaign diagnosis accepts only negative rounds with a failing selection, calendar, or replay gate"
                    .into(),
            );
        }
    }
    Ok(())
}

fn validate_precheck(
    precheck: &LabelSpacePrecheckV1,
    expected_horizon_millis: u64,
) -> Result<(), String> {
    if precheck.horizon_millis != expected_horizon_millis
        || precheck.cancels_experiment
        || precheck.observations_above_cost > precheck.observations
        || precheck.absolute_p50_bps.is_some_and(|v| !v.is_finite())
        || precheck.absolute_p95_bps.is_some_and(|v| !v.is_finite())
        || precheck.absolute_max_bps.is_some_and(|v| !v.is_finite())
        || precheck
            .entry_cost_min_bps
            .is_some_and(|v| !v.is_finite() || v < 0.0)
        || precheck
            .entry_cost_max_bps
            .is_some_and(|v| !v.is_finite() || v < 0.0)
        || precheck
            .entry_cost_median_bps
            .is_some_and(|v| !v.is_finite() || v < 0.0)
        || precheck
            .median_spread_bps
            .is_some_and(|v| !v.is_finite() || v < 0.0)
        || precheck
            .fraction_above_cost
            .is_some_and(|v| !v.is_finite() || !(0.0..=1.0).contains(&v))
    {
        return Err("label-space precheck does not match Campaign horizon or bounds".into());
    }
    if precheck.observations > 0 {
        if let Some(fraction) = precheck.fraction_above_cost {
            let expected = precheck.observations_above_cost as f64 / precheck.observations as f64;
            if (fraction - expected).abs() > 1e-6 {
                return Err(
                    "label-space precheck fraction_above_cost disagrees with observation counts"
                        .into(),
                );
            }
        }
    }
    Ok(())
}

fn validate_calendar_validation(validation: &CalendarValidationSummaryV1) -> Result<(), String> {
    if !validation.max_absolute_prediction_bps.is_finite()
        || validation.max_absolute_prediction_bps < 0.0
        || validation
            .median_spread_bps
            .is_some_and(|v| !v.is_finite() || v < 0.0)
        || validation
            .median_entry_cost_bps
            .is_some_and(|v| !v.is_finite() || v < 0.0)
        || !valid_sha256(&validation.report_content_sha256)
    {
        return Err("calendar validation summary contains invalid metrics or hash".into());
    }
    Ok(())
}

fn validate_prediction_diagnostics(
    diagnostics: &CalendarPredictionDiagnosticsV1,
    validation: Option<&CalendarValidationSummaryV1>,
) -> Result<(), String> {
    if diagnostics.training_performed
        || diagnostics.promotion_authority
        || !valid_sha256(&diagnostics.source_validation_sha256)
        || diagnostics.counts.horizon_eligible_rows > diagnostics.counts.evaluated_rows
        || !diagnostics.prediction.mean_prediction_bps.is_finite()
        || !diagnostics.prediction.mean_label_bps.is_finite()
        || !diagnostics.prediction.mae_bps.is_finite()
        || !diagnostics.prediction.mse_bps_squared.is_finite()
        || !diagnostics
            .prediction
            .zero_prediction_mse_bps_squared
            .is_finite()
        || diagnostics
            .prediction
            .mse_over_zero_prediction
            .is_some_and(|v| !v.is_finite() || v < 0.0)
        || diagnostics
            .prediction
            .calibration_slope
            .is_some_and(|v| !v.is_finite())
    {
        return Err("calendar prediction diagnostics violate authority or numeric bounds".into());
    }
    if let Some(summary) = validation {
        if diagnostics.source_validation_sha256 != summary.report_content_sha256 {
            return Err(
                "calendar prediction diagnostics do not bind the round's calendar validation"
                    .into(),
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct EffectiveRoundMetrics {
    stage: &'static str,
    coverage_passed: bool,
    predictive_passed: bool,
    missing_stage_screening_facts: bool,
    time_series_ic: Option<f64>,
    trade_count: usize,
    cumulative_net_return: f64,
    net_sharpe: f64,
    capacity_breached: bool,
    replay_failed_after_eval_pass: bool,
}

fn effective_round_metrics(
    input: &CampaignDiagnosisInputV1,
    round: &CampaignRoundDiagnosisInputV1,
) -> EffectiveRoundMetrics {
    if input.calendar_enabled {
        if let Some(cal) = &round.calendar_validation_metrics {
            let coverage_passed = round.coverage_passed && cal.coverage_passed.unwrap_or(true);
            let missing_stage_screening_facts =
                !cal.passed && (cal.coverage_passed.is_none() || cal.predictive_passed.is_none());
            let predictive_passed = cal.predictive_passed.unwrap_or(cal.passed);
            if !cal.passed {
                return EffectiveRoundMetrics {
                    stage: "calendar_validation",
                    coverage_passed,
                    predictive_passed,
                    missing_stage_screening_facts,
                    time_series_ic: cal.time_series_ic,
                    trade_count: cal.trade_count,
                    cumulative_net_return: cal.cumulative_net_return,
                    net_sharpe: cal.net_sharpe,
                    capacity_breached: cal.capacity_breached,
                    replay_failed_after_eval_pass: false,
                };
            }
            if round.calendar_replay_passed == Some(false)
                || round.termination_reason == "calendar_validation_replay_gate_failed"
            {
                return EffectiveRoundMetrics {
                    stage: "event_replay",
                    coverage_passed,
                    predictive_passed: true,
                    missing_stage_screening_facts: false,
                    time_series_ic: cal.time_series_ic,
                    trade_count: cal.trade_count,
                    cumulative_net_return: cal.cumulative_net_return,
                    net_sharpe: cal.net_sharpe,
                    capacity_breached: cal.capacity_breached,
                    replay_failed_after_eval_pass: true,
                };
            }
        }
    }

    let replay_failed = round.selected_passed
        && (round.replay_passed == Some(false)
            || round.termination_reason == "supervised_replay_gate_failed");
    EffectiveRoundMetrics {
        stage: if replay_failed {
            "event_replay"
        } else {
            "development_selection"
        },
        coverage_passed: round.coverage_passed,
        predictive_passed: round.predictive_passed,
        missing_stage_screening_facts: false,
        time_series_ic: round.selected_time_series_ic,
        trade_count: round.selected_trade_count,
        cumulative_net_return: round.selected_cumulative_net_return,
        net_sharpe: round.selected_net_sharpe,
        capacity_breached: round.selected_capacity_breached,
        replay_failed_after_eval_pass: replay_failed,
    }
}

fn summarize_evidence(
    rounds: &[CampaignRoundDiagnosisInputV1],
    effective: &[EffectiveRoundMetrics],
) -> Result<CampaignDiagnosisEvidenceV1, String> {
    let mut stages = BTreeSet::new();
    let mut total_selected_trades = 0usize;
    let mut min_selected_ic: Option<f64> = None;
    let mut max_selected_ic: Option<f64> = None;
    let mut min_selected_net_return = f64::INFINITY;
    let mut min_selected_net_sharpe = f64::INFINITY;

    let mut precheck_observations: Option<usize> = None;
    let mut precheck_observations_above_cost: Option<usize> = None;
    let mut precheck_fraction_above_cost: Option<f64> = None;
    let mut precheck_absolute_p95_bps: Option<f64> = None;
    let mut precheck_entry_cost_min_bps: Option<f64> = None;

    let mut validation_max_prediction_bps: Option<f64> = None;
    let mut validation_mse_over_zero: Option<f64> = None;
    let mut validation_calibration_slope: Option<f64> = None;
    let mut validation_eligible_labels_above_cost: Option<usize> = None;
    let mut validation_eligible_predictions_above_cost: Option<usize> = None;
    let mut validation_eligible_signals_blocked_by_direction: Option<usize> = None;

    for (round, metrics) in rounds.iter().zip(effective) {
        stages.insert(metrics.stage);
        total_selected_trades = total_selected_trades
            .checked_add(metrics.trade_count)
            .ok_or("Campaign diagnosis trade count overflowed")?;
        if let Some(ic) = metrics.time_series_ic {
            min_selected_ic = Some(min_selected_ic.map_or(ic, |cur| cur.min(ic)));
            max_selected_ic = Some(max_selected_ic.map_or(ic, |cur| cur.max(ic)));
        }
        min_selected_net_return = min_selected_net_return.min(metrics.cumulative_net_return);
        min_selected_net_sharpe = min_selected_net_sharpe.min(metrics.net_sharpe);

        if let Some(precheck) = &round.label_space_precheck {
            precheck_observations = Some(
                precheck_observations
                    .map_or(precheck.observations, |v| v.min(precheck.observations)),
            );
            precheck_observations_above_cost = Some(
                precheck_observations_above_cost.map_or(precheck.observations_above_cost, |v| {
                    v.min(precheck.observations_above_cost)
                }),
            );
            if let Some(frac) = precheck.fraction_above_cost {
                precheck_fraction_above_cost =
                    Some(precheck_fraction_above_cost.map_or(frac, |v| v.min(frac)));
            }
            if let Some(p95) = precheck.absolute_p95_bps {
                precheck_absolute_p95_bps =
                    Some(precheck_absolute_p95_bps.map_or(p95, |v| v.max(p95)));
            }
            if let Some(cost) = precheck.entry_cost_min_bps {
                precheck_entry_cost_min_bps =
                    Some(precheck_entry_cost_min_bps.map_or(cost, |v| v.min(cost)));
            }
        }

        if let Some(validation) = &round.calendar_validation {
            validation_max_prediction_bps = Some(
                validation_max_prediction_bps.map_or(validation.max_absolute_prediction_bps, |v| {
                    v.max(validation.max_absolute_prediction_bps)
                }),
            );
        }

        if let Some(diagnostics) = &round.calendar_prediction_diagnostics {
            if let Some(ratio) = diagnostics.prediction.mse_over_zero_prediction {
                validation_mse_over_zero =
                    Some(validation_mse_over_zero.map_or(ratio, |v| v.max(ratio)));
            }
            if let Some(slope) = diagnostics.prediction.calibration_slope {
                validation_calibration_slope =
                    Some(validation_calibration_slope.map_or(slope, |v| v.min(slope)));
            }
            validation_eligible_labels_above_cost = Some(
                validation_eligible_labels_above_cost
                    .map_or(diagnostics.counts.eligible_labels_above_cost, |v| {
                        v.max(diagnostics.counts.eligible_labels_above_cost)
                    }),
            );
            validation_eligible_predictions_above_cost = Some(
                validation_eligible_predictions_above_cost
                    .map_or(diagnostics.counts.eligible_predictions_above_cost, |v| {
                        v.max(diagnostics.counts.eligible_predictions_above_cost)
                    }),
            );
            validation_eligible_signals_blocked_by_direction =
                Some(validation_eligible_signals_blocked_by_direction.map_or(
                    diagnostics.counts.eligible_signals_blocked_by_direction,
                    |v| v.max(diagnostics.counts.eligible_signals_blocked_by_direction),
                ));
        }
    }

    let diagnosed_stage = if stages.len() == 1 {
        stages.into_iter().next().unwrap_or("mixed_stages").into()
    } else {
        "mixed_stages".into()
    };

    Ok(CampaignDiagnosisEvidenceV1 {
        diagnosed_stage,
        round_count: rounds.len(),
        all_rounds_coverage_passed: effective.iter().all(|m| m.coverage_passed),
        all_rounds_predictive_passed: effective.iter().all(|m| m.predictive_passed),
        total_selected_trades,
        any_capacity_breached: effective.iter().any(|m| m.capacity_breached),
        min_selected_ic,
        max_selected_ic,
        min_selected_net_return,
        min_selected_net_sharpe,
        precheck_observations,
        precheck_observations_above_cost,
        precheck_fraction_above_cost,
        precheck_absolute_p95_bps,
        precheck_entry_cost_min_bps,
        validation_max_prediction_bps,
        validation_mse_over_zero,
        validation_calibration_slope,
        validation_eligible_labels_above_cost,
        validation_eligible_predictions_above_cost,
        validation_eligible_signals_blocked_by_direction,
    })
}

fn classify_and_route(
    input: &CampaignDiagnosisInputV1,
    effective: &[EffectiveRoundMetrics],
    evidence: &CampaignDiagnosisEvidenceV1,
) -> (CampaignRootCauseV1, NextHypothesisActionV1, String, String) {
    if !evidence.all_rounds_coverage_passed {
        return (
            CampaignRootCauseV1::DataOrCoverageFailure,
            NextHypothesisActionV1::FixDataReadiness,
            "At least one round failed data coverage screening; repair input continuity and coverage before running new model trials.".into(),
            "All rounds pass coverage screening with zero missing observation buckets inside the declared window.".into(),
        );
    }

    if effective.iter().any(|m| m.missing_stage_screening_facts) {
        return (
            CampaignRootCauseV1::MissingZeroFitAttribution,
            NextHypothesisActionV1::RunZeroFitAttribution,
            "Calendar validation failed without verified evaluation screening facts from the settled round bundle; supply the verified terminal cache before proposing new trials.".into(),
            "Verified calendar-validation.json from the settled round bundle evaluates frozen coverage and predictive thresholds without substituting zero-threshold heuristics.".into(),
        );
    }

    if effective.iter().any(|m| m.replay_failed_after_eval_pass) {
        return classify_replay_failure(input, effective);
    }

    let any_zero_trade = effective.iter().any(|m| m.trade_count == 0);
    let all_zero_trade = effective.iter().all(|m| m.trade_count == 0);
    if any_zero_trade && !all_zero_trade {
        return (
            CampaignRootCauseV1::MixedRoundOutcomes,
            NextHypothesisActionV1::RetainNegativeAndStop {
                reason: "rounds_disagree_on_trade_activity".into(),
            },
            "Rounds disagree between zero trades and active trading; retain the negative result and inspect seed sensitivity before launching another family.".into(),
            "All seeds in a bounded repeat agree on trade-activity regime under unchanged costs.".into(),
        );
    }

    if all_zero_trade {
        let missing_label_precheck = input
            .rounds
            .iter()
            .any(|r| r.label_space_precheck.is_none());
        let missing_calendar_diagnostics = input.calendar_enabled
            && input.rounds.iter().any(|r| {
                r.termination_reason != "no_accepted_factors"
                    && r.termination_reason != "insufficient_selection_evidence"
                    && r.calendar_prediction_diagnostics.is_none()
            });
        if missing_label_precheck || missing_calendar_diagnostics {
            return (
                CampaignRootCauseV1::MissingZeroFitAttribution,
                NextHypothesisActionV1::RunZeroFitAttribution,
                "Zero trades occurred without complete zero-fit label-cost and prediction-calibration attribution; run zero-fit attribution on existing admitted artifacts before proposing new trials.".into(),
                "Verified label-space precheck (and calendar prediction diagnostics for calendar runs) confirms whether labels clear frozen costs before requesting new trials.".into(),
            );
        }

        let thin_label_mass = is_thin_label_mass(evidence);
        if thin_label_mass {
            let action = next_horizon_action(input.horizon_millis);
            let statement = match &action {
                NextHypothesisActionV1::ExtendLabelHorizon {
                    from_seconds,
                    suggested_seconds,
                    requires_horizon_registration,
                    ..
                } => {
                    if *requires_horizon_registration {
                        format!(
                            "Development labels at {from_seconds}s rarely clear frozen round-trip costs; register and test a {suggested_seconds}s horizon with matching 2x purge and 1x embargo under unchanged costs."
                        )
                    } else {
                        format!(
                            "Development labels at {from_seconds}s rarely clear frozen round-trip costs; test the registered {suggested_seconds}s horizon under unchanged costs."
                        )
                    }
                }
                _ => "Development labels rarely clear frozen round-trip costs and no longer horizon step is declared; retain the negative result and stop.".into(),
            };
            return (
                CampaignRootCauseV1::InsufficientLabelMassAboveCost,
                action,
                statement,
                "Development precheck at the longer horizon shows >= 1% of mature labels clearing frozen round-trip costs and independent validation achieves positive net return.".into(),
            );
        }

        let weak_predictive = !evidence.all_rounds_predictive_passed
            || evidence
                .validation_mse_over_zero
                .is_some_and(|ratio| ratio >= 1.0)
            || evidence.max_selected_ic.is_none_or(|ic| ic <= 0.0);
        if weak_predictive {
            let (action, statement) = next_representation_action(&input.feature_family);
            return (
                CampaignRootCauseV1::WeakPredictiveSignal,
                action,
                statement,
                "The replacement representation passes predictive screening and beats the zero-predictor MSE on an independent market period.".into(),
            );
        }

        if evidence
            .validation_eligible_signals_blocked_by_direction
            .is_some_and(|blocked| blocked > 0)
        {
            return (
                CampaignRootCauseV1::DirectionOrPolicyConstrainedEntries,
                NextHypothesisActionV1::RetainNegativeAndStop {
                    reason: "predictions_exceeded_cost_but_blocked_by_direction_constraint".into(),
                },
                "Forecasts crossed the frozen entry-cost gate on eligible rows, but directional policy constraints (such as long-only spot) blocked entry; retain the negative result instead of blaming forecast amplitude or requesting nonlinear models.".into(),
                "An explicit market or directional hypothesis matches the signal direction without relaxing frozen costs.".into(),
            );
        }

        if evidence
            .validation_eligible_predictions_above_cost
            .is_some_and(|count| count > 0)
        {
            return (
                CampaignRootCauseV1::DirectionOrPolicyConstrainedEntries,
                NextHypothesisActionV1::RetainNegativeAndStop {
                    reason: "predictions_exceeded_cost_without_entries".into(),
                },
                "Forecasts crossed the frozen entry-cost gate on eligible rows without producing executed trades; inspect non-cost entry or holding gates in zero-fit diagnostics before requesting new model trials.".into(),
                "Zero-fit entry diagnostics account for every cost-clearing prediction before proposing a new model family.".into(),
            );
        }

        let (action, statement) = if input.supervised_model_scope
            == CexSupervisedModelScopeV1::RidgeOnly
        {
            (
                NextHypothesisActionV1::TestNonlinearModelFamily {
                    from_scope: CexSupervisedModelScopeV1::RidgeOnly,
                    suggested_scope: CexSupervisedModelScopeV1::RidgeCartMlp,
                },
                "Viable labels exceed frozen costs and linear IC is positive, but Ridge forecasts never cross the cost gate; compare nonlinear models (CART/Burn MLP) on the same inputs and costs.".into(),
            )
        } else {
            next_representation_action(&input.feature_family)
        };
        return (
            CampaignRootCauseV1::ForecastBelowCostDespiteTailLabels,
            action,
            statement,
            "Conditional forecasts cross the unchanged entry-cost gate on tail opportunities and retain positive post-cost replay return.".into(),
        );
    }

    // All rounds produced non-zero trades in the diagnosed stage.
    // Enforce zero-fit label-cost attribution before proposing any new model,
    // representation, or turnover trial on a negative active-trade Campaign.
    if input
        .rounds
        .iter()
        .any(|r| r.label_space_precheck.is_none())
    {
        return (
            CampaignRootCauseV1::MissingZeroFitAttribution,
            NextHypothesisActionV1::RunZeroFitAttribution,
            "Negative active-trade run lacks verified label-space precheck evidence; run zero-fit label-cost attribution on existing admitted artifacts before proposing new trials.".into(),
            "Verified label-space precheck confirms whether the current horizon contains viable label mass above frozen costs before launching new trials.".into(),
        );
    }

    if is_thin_label_mass(evidence) {
        let action = next_horizon_action(input.horizon_millis);
        let statement = match &action {
            NextHypothesisActionV1::ExtendLabelHorizon {
                from_seconds,
                suggested_seconds,
                requires_horizon_registration,
                ..
            } => {
                if *requires_horizon_registration {
                    format!(
                        "Active trading produced negative net returns and development labels at {from_seconds}s rarely clear frozen round-trip costs; register and test a {suggested_seconds}s horizon with matching 2x purge and 1x embargo under unchanged costs."
                    )
                } else {
                    format!(
                        "Active trading produced negative net returns and development labels at {from_seconds}s rarely clear frozen round-trip costs; test the registered {suggested_seconds}s horizon under unchanged costs."
                    )
                }
            }
            _ => "Development labels rarely clear frozen round-trip costs and no longer horizon step is declared; retain the negative result and stop.".into(),
        };
        return (
            CampaignRootCauseV1::InsufficientLabelMassAboveCost,
            action,
            statement,
            "Development precheck at the longer horizon shows >= 1% of mature labels clearing frozen round-trip costs and independent validation achieves positive net return.".into(),
        );
    }

    if evidence.any_capacity_breached {
        let policy = if input.holding_enabled {
            "increase_holding_or_entry_buffer"
        } else {
            "hysteretic_cost_aware_or_hold_to_horizon"
        };
        return (
            CampaignRootCauseV1::TurnoverOrCapacityDrag,
            NextHypothesisActionV1::TightenTurnoverControl {
                policy: policy.into(),
            },
            "Active trading breached book-depth capacity limits; tighten turnover and holding controls while keeping fees and labels fixed.".into(),
            "All rounds stay within the declared top-N depth capacity limit with positive post-cost net return.".into(),
        );
    }

    if !evidence.all_rounds_predictive_passed {
        let (action, statement) = next_representation_action(&input.feature_family);
        return (
            CampaignRootCauseV1::WeakPredictiveSignal,
            action,
            statement,
            "The replacement representation passes purged predictive IC, RankIC, and ICIR gates under the same cost contract.".into(),
        );
    }

    let positive_ic_negative_net = evidence.min_selected_ic.is_some_and(|ic| ic > 0.0)
        && effective
            .iter()
            .all(|m| m.cumulative_net_return < 0.0 && m.net_sharpe < 0.0);
    if positive_ic_negative_net {
        let policy = if input.holding_enabled {
            "increase_holding_or_entry_buffer"
        } else {
            "hysteretic_cost_aware_or_hold_to_horizon"
        };
        return (
            CampaignRootCauseV1::TurnoverOrCapacityDrag,
            NextHypothesisActionV1::TightenTurnoverControl {
                policy: policy.into(),
            },
            "Predictive IC is positive across rounds, but turnover and spread costs drive negative net return; tighten turnover/holding rules under unchanged fees.".into(),
            "Reduced turnover turns positive predictive IC into positive post-cost net return and Sharpe on independent validation.".into(),
        );
    }

    if effective.iter().all(|m| m.cumulative_net_return < 0.0) {
        let (action, statement) = next_representation_action(&input.feature_family);
        return (
            CampaignRootCauseV1::NegativeNetWithoutPositiveIc,
            action,
            statement,
            "A new input representation establishes consistent positive IC and positive post-cost replay return.".into(),
        );
    }

    (
        CampaignRootCauseV1::MixedRoundOutcomes,
        NextHypothesisActionV1::RetainNegativeAndStop {
            reason: "rounds_disagree_on_failure_mode".into(),
        },
        "Rounds did not agree on a single failure class; retain the negative evidence and review round artifacts before issuing another proposal.".into(),
        "A follow-up hypothesis states one falsifiable failure mechanism confirmed across all declared seeds.".into(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayFailureClass {
    DataReadiness,
    EconomicOrCapacityDrag,
    Other,
}

fn classify_replay_failure_reason(reason: &str) -> ReplayFailureClass {
    match reason.trim() {
        "book event count is below the frozen replay minimum"
        | "L2 update count is below the frozen replay minimum"
        | "snapshot count is below the PIT series boundary minimum"
        | "decision count is below the frozen replay minimum"
        | "observed L2 depth is below the frozen replay minimum"
        | "the frozen replay policy requires an unavailable trade tape"
        | "displayed depth was unavailable for at least one IOC order" => {
            ReplayFailureClass::DataReadiness
        }
        "supervised replay does not establish positive net edge"
        | "supervised replay score is below the frozen research minimum"
        | "replay drawdown exceeds the frozen Risk stage"
        | "same-side depth gate exceeds the frozen Risk stage" => {
            ReplayFailureClass::EconomicOrCapacityDrag
        }
        _ => ReplayFailureClass::Other,
    }
}

fn classify_replay_failure(
    input: &CampaignDiagnosisInputV1,
    effective: &[EffectiveRoundMetrics],
) -> (CampaignRootCauseV1, NextHypothesisActionV1, String, String) {
    let all_replay_failed = effective.iter().all(|m| m.replay_failed_after_eval_pass);
    let mut saw_missing_reasons = false;
    let mut saw_data_readiness = false;
    let mut saw_other = false;
    let mut saw_economic = false;

    for (round, metrics) in input.rounds.iter().zip(effective) {
        if !metrics.replay_failed_after_eval_pass {
            continue;
        }
        let is_calendar_replay = input.calendar_enabled
            && (round.calendar_replay_passed == Some(false)
                || round.termination_reason == "calendar_validation_replay_gate_failed");
        let failures = if is_calendar_replay {
            &round.calendar_replay_failures
        } else {
            &round.replay_failures
        };
        if failures.is_empty() {
            saw_missing_reasons = true;
            continue;
        }
        for reason in failures {
            match classify_replay_failure_reason(reason) {
                ReplayFailureClass::DataReadiness => saw_data_readiness = true,
                ReplayFailureClass::EconomicOrCapacityDrag => saw_economic = true,
                ReplayFailureClass::Other => saw_other = true,
            }
        }
    }

    if saw_data_readiness {
        return (
            CampaignRootCauseV1::DataOrCoverageFailure,
            NextHypothesisActionV1::FixDataReadiness,
            "Event replay failed due to insufficient L2 book/depth events, decision coverage, or missing trade tape; repair replay data readiness before modifying strategies or requesting new trials.".into(),
            "All rounds satisfy frozen replay event-count, depth-level, and trade-tape requirements without data gaps.".into(),
        );
    }

    if saw_missing_reasons {
        return (
            CampaignRootCauseV1::MissingZeroFitAttribution,
            NextHypothesisActionV1::RunZeroFitAttribution,
            "Event replay failed without authenticated replay failure reasons; supply the verified terminal cache or replay receipt before proposing new trials.".into(),
            "Authenticated replay gate failure reasons distinguish data-readiness failures from execution or turnover drag.".into(),
        );
    }

    if !all_replay_failed {
        return (
            CampaignRootCauseV1::MixedRoundOutcomes,
            NextHypothesisActionV1::RetainNegativeAndStop {
                reason: "rounds_disagree_on_failure_stage".into(),
            },
            "Rounds failed at different stages (bar-level evaluation vs event replay); retain the negative result and inspect round-level receipts before proposing another trial.".into(),
            "All rounds in a bounded repeat fail in one consistent stage and mechanism before launching a follow-up hypothesis.".into(),
        );
    }

    if saw_economic && !saw_other {
        let policy = if input.holding_enabled {
            "increase_holding_or_entry_buffer"
        } else {
            "hysteretic_cost_aware_or_hold_to_horizon"
        };
        return (
            CampaignRootCauseV1::TurnoverOrCapacityDrag,
            NextHypothesisActionV1::TightenTurnoverControl {
                policy: policy.into(),
            },
            "Models passed bar-level evaluation but event replay failed on net edge, drawdown, or same-side depth limits; tighten turnover, holding, or entry-buffer controls under unchanged execution costs.".into(),
            "Reduced event-level turnover preserves positive net return and passes the unchanged event replay gate across all rounds.".into(),
        );
    }

    (
        CampaignRootCauseV1::MixedRoundOutcomes,
        NextHypothesisActionV1::RetainNegativeAndStop {
            reason: "unclassified_event_replay_failure".into(),
        },
        "Event replay failed on mechanics or risk-limit checks outside pure turnover/cost drag; retain the negative result and inspect replay receipts before proposing another trial.".into(),
        "Replay receipt inspection resolves the exact risk or exit-mechanics failure before launching a follow-up hypothesis.".into(),
    )
}

fn is_thin_label_mass(evidence: &CampaignDiagnosisEvidenceV1) -> bool {
    let Some(observations) = evidence.precheck_observations else {
        return false;
    };
    if observations == 0 || evidence.precheck_observations_above_cost == Some(0) {
        return true;
    }
    let fraction = evidence.precheck_fraction_above_cost.or_else(|| {
        evidence
            .precheck_observations_above_cost
            .map(|above| above as f64 / observations as f64)
    });
    fraction.is_some_and(|value| value < MIN_VIABLE_LABEL_FRACTION_ABOVE_COST)
}

fn next_horizon_action(horizon_millis: u64) -> NextHypothesisActionV1 {
    if !horizon_millis.is_multiple_of(1_000) {
        return NextHypothesisActionV1::RetainNegativeAndStop {
            reason: "non_integer_second_horizon_has_no_registered_step".into(),
        };
    }
    let from_seconds = horizon_millis / 1_000;
    let next = match from_seconds {
        5 | 10 => Some((30_u64, 60_usize, 30_usize, false)),
        30 => Some((60, 120, 60, true)),
        60 => Some((180, 360, 180, true)),
        180 => Some((300, 600, 300, true)),
        _ => None,
    };
    match next {
        Some((suggested_seconds, purge_rows, embargo_rows, requires_horizon_registration)) => {
            NextHypothesisActionV1::ExtendLabelHorizon {
                from_seconds,
                suggested_seconds,
                purge_rows,
                embargo_rows,
                requires_horizon_registration,
            }
        }
        None => NextHypothesisActionV1::RetainNegativeAndStop {
            reason: "no_longer_registered_horizon_step".into(),
        },
    }
}

fn next_representation_action(
    family: &CampaignFeatureFamilyV1,
) -> (NextHypothesisActionV1, String) {
    match family {
        CampaignFeatureFamilyV1::H1Snapshot => (
            NextHypothesisActionV1::SwitchRepresentation {
                from_family: family.label(),
                suggested_family: "h2_lagged_ofi".into(),
                requires_new_materialization: true,
            },
            "Static 1s snapshot features did not establish sufficient predictive edge; switch to the H2 lagged 60s Cont OFI representation on verified LOB diff history.".into(),
        ),
        CampaignFeatureFamilyV1::H2LaggedContOfi => (
            NextHypothesisActionV1::SwitchRepresentation {
                from_family: family.label(),
                suggested_family: "sequence_or_market_encoder".into(),
                requires_new_materialization: true,
            },
            "Lagged 60s Cont OFI tabular features did not establish sufficient predictive edge; test multi-step sequence or market-encoder representations on verified replay data.".into(),
        ),
        CampaignFeatureFamilyV1::Custom { .. } => (
            NextHypothesisActionV1::RetainNegativeAndStop {
                reason: "custom_representation_has_no_predeclared_successor".into(),
            },
            "Custom feature family did not establish sufficient predictive edge; retain the negative result and author an explicit new representation proposal.".into(),
        ),
    }
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prediction_diagnostics::{CostRatioBucket, DecisionCounts, PredictionCalibration};

    fn digest(ch: char) -> String {
        ch.to_string().repeat(64)
    }

    fn precheck(
        horizon_millis: u64,
        observations: usize,
        above_cost: usize,
        p95_bps: f64,
        min_cost_bps: f64,
    ) -> LabelSpacePrecheckV1 {
        LabelSpacePrecheckV1 {
            schema_version: "cex-label-space-precheck-v1".into(),
            scope: "calendar_development_only_overlapping_labels".into(),
            horizon_millis,
            observations,
            excluded_unmatured_labels: 30,
            absolute_p50_bps: Some(0.5),
            absolute_p95_bps: Some(p95_bps),
            absolute_max_bps: Some(8.0),
            entry_cost_min_bps: Some(min_cost_bps),
            entry_cost_max_bps: Some(min_cost_bps + 0.2),
            entry_cost_median_bps: Some(min_cost_bps + 0.05),
            median_spread_bps: Some(0.05),
            observations_above_cost: above_cost,
            fraction_above_cost: Some(above_cost as f64 / observations as f64),
            cancels_experiment: false,
        }
    }

    fn calendar_diagnostics(
        mse_over_zero: Option<f64>,
        labels_above_cost: usize,
        predictions_above_cost: usize,
    ) -> CalendarPredictionDiagnosticsV1 {
        CalendarPredictionDiagnosticsV1 {
            schema_version: "monday.calendar_prediction_diagnostics.v1".into(),
            scope: "independent_calendar_validation_overlapping_labels".into(),
            source_validation_sha256: digest('c'),
            decision_policy_sha256: digest('d'),
            counts: DecisionCounts {
                evaluated_rows: 3_600,
                horizon_eligible_rows: 3_570,
                tail_rows: 30,
                eligible_labels_above_cost: labels_above_cost,
                eligible_predictions_above_cost: predictions_above_cost,
                eligible_nonzero_entry_signals: predictions_above_cost,
                eligible_signals_blocked_by_direction: 0,
                nonzero_position_rows: 0,
                zero_cost_rows: 0,
            },
            prediction: PredictionCalibration {
                mean_prediction_bps: 0.01,
                mean_label_bps: 0.02,
                prediction_stddev_bps: 0.12,
                label_stddev_bps: 1.1,
                mae_bps: 0.75,
                mse_bps_squared: 1.15,
                zero_prediction_mse_bps_squared: 1.21,
                mse_over_zero_prediction: mse_over_zero,
                calibration_slope: Some(0.85),
            },
            cost_ratio_buckets: vec![CostRatioBucket {
                lower_inclusive: 0.0,
                upper_exclusive: Some(0.25),
                observations: 3_570,
                mean_directional_label_bps: Some(0.1),
                mean_entry_cost_bps: Some(5.01),
                directionally_correct_labels_above_cost: labels_above_cost,
            }],
            training_performed: false,
            promotion_authority: false,
        }
    }

    fn base_round(round_id: &str, seed: u64) -> CampaignRoundDiagnosisInputV1 {
        CampaignRoundDiagnosisInputV1 {
            round_id: round_id.into(),
            seed,
            termination_reason: "calendar_validation_gate_failed".into(),
            round_passed: false,
            coverage_passed: true,
            predictive_passed: true,
            selected_passed: false,
            selected_time_series_ic: Some(0.112),
            selected_time_series_rank_ic: Some(0.105),
            selected_trade_count: 0,
            selected_cumulative_net_return: 0.0,
            selected_net_sharpe: 0.0,
            selected_capacity_breached: false,
            replay_passed: None,
            replay_failures: Vec::new(),
            calendar_validation_metrics: Some(CampaignStageMetricsV1 {
                passed: false,
                coverage_passed: Some(true),
                predictive_passed: Some(true),
                time_series_ic: Some(0.112),
                time_series_rank_ic: Some(0.105),
                trade_count: 0,
                cumulative_net_return: 0.0,
                net_sharpe: 0.0,
                capacity_breached: false,
            }),
            calendar_replay_passed: None,
            calendar_replay_failures: Vec::new(),
            label_space_precheck: Some(precheck(30_000, 10_770, 48, 2.513473, 5.012932)),
            calendar_validation: None,
            calendar_prediction_diagnostics: Some(calendar_diagnostics(Some(0.95), 12, 0)),
        }
    }

    fn base_input() -> CampaignDiagnosisInputV1 {
        CampaignDiagnosisInputV1 {
            campaign_id: "cex-campaign-h1-r3-30s".into(),
            request_sha256: digest('a'),
            campaign_result_sha256: digest('b'),
            evidence_report_sha256: Some(digest('e')),
            termination_reason: "campaign_no_candidate".into(),
            feature_family: CampaignFeatureFamilyV1::H1Snapshot,
            horizon_millis: 30_000,
            holding_enabled: true,
            calendar_enabled: true,
            supervised_model_scope: CexSupervisedModelScopeV1::RidgeOnly,
            rounds: vec![base_round("round-1", 7), base_round("round-2", 11)],
        }
    }

    #[test]
    fn h1_zero_trade_without_prediction_diagnostics_requires_zero_fit_attribution_first() {
        let mut input = base_input();
        for round in &mut input.rounds {
            round.calendar_prediction_diagnostics = None;
        }
        let report = diagnose_negative_campaign(&input).unwrap();
        assert_eq!(
            report.root_cause,
            CampaignRootCauseV1::MissingZeroFitAttribution
        );
        assert_eq!(
            report.next_action,
            NextHypothesisActionV1::RunZeroFitAttribution
        );
        assert_eq!(report.evidence.precheck_observations_above_cost, Some(48));
        assert!(!report.boundaries.training_performed);
        assert!(!report.boundaries.sealed_holdout_opened);
        assert!(report.boundaries.costs_unchanged);
    }

    #[test]
    fn h1_thin_label_mass_at_30s_recommends_extending_horizon_to_60s() {
        let input = base_input();
        let report = diagnose_negative_campaign(&input).unwrap();
        assert_eq!(
            report.root_cause,
            CampaignRootCauseV1::InsufficientLabelMassAboveCost
        );
        assert_eq!(
            report.next_action,
            NextHypothesisActionV1::ExtendLabelHorizon {
                from_seconds: 30,
                suggested_seconds: 60,
                purge_rows: 120,
                embargo_rows: 60,
                requires_horizon_registration: true,
            }
        );
        assert!(report.diagnosis_id.starts_with("cex-campaign-diagnosis-"));
        assert!(report.validate().is_ok());
    }

    #[test]
    fn viable_label_mass_with_weak_prediction_routes_to_h2_lagged_ofi() {
        let mut input = base_input();
        for round in &mut input.rounds {
            round.label_space_precheck = Some(precheck(30_000, 10_000, 800, 7.2, 5.01));
            round.calendar_prediction_diagnostics = Some(calendar_diagnostics(Some(1.03), 250, 0));
        }
        let report = diagnose_negative_campaign(&input).unwrap();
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
    fn viable_label_mass_with_positive_ridge_ic_but_zero_entries_routes_to_nonlinear_family() {
        let mut input = base_input();
        for round in &mut input.rounds {
            round.label_space_precheck = Some(precheck(30_000, 10_000, 800, 7.2, 5.01));
            round.calendar_prediction_diagnostics = Some(calendar_diagnostics(Some(0.92), 250, 0));
        }
        let report = diagnose_negative_campaign(&input).unwrap();
        assert_eq!(
            report.root_cause,
            CampaignRootCauseV1::ForecastBelowCostDespiteTailLabels
        );
        assert_eq!(
            report.next_action,
            NextHypothesisActionV1::TestNonlinearModelFamily {
                from_scope: CexSupervisedModelScopeV1::RidgeOnly,
                suggested_scope: CexSupervisedModelScopeV1::RidgeCartMlp,
            }
        );
    }

    #[test]
    fn coverage_failure_takes_precedence_over_all_model_hypotheses() {
        let mut input = base_input();
        input.rounds[1].coverage_passed = false;
        let report = diagnose_negative_campaign(&input).unwrap();
        assert_eq!(
            report.root_cause,
            CampaignRootCauseV1::DataOrCoverageFailure
        );
        assert_eq!(report.next_action, NextHypothesisActionV1::FixDataReadiness);
    }

    #[test]
    fn positive_ic_with_negative_net_routes_to_turnover_control() {
        let mut input = base_input();
        input.calendar_enabled = false;
        input.holding_enabled = false;
        for round in &mut input.rounds {
            round.termination_reason = "no_passing_supervised_model".into();
            round.selected_trade_count = 4_260;
            round.selected_cumulative_net_return = -0.12;
            round.selected_net_sharpe = -2.4;
            round.calendar_validation_metrics = None;
            round.label_space_precheck = Some(precheck(30_000, 10_000, 800, 7.2, 5.01));
            round.calendar_prediction_diagnostics = None;
        }
        let report = diagnose_negative_campaign(&input).unwrap();
        assert_eq!(report.evidence.diagnosed_stage, "development_selection");
        assert_eq!(
            report.root_cause,
            CampaignRootCauseV1::TurnoverOrCapacityDrag
        );
        assert_eq!(
            report.next_action,
            NextHypothesisActionV1::TightenTurnoverControl {
                policy: "hysteretic_cost_aware_or_hold_to_horizon".into(),
            }
        );
    }

    #[test]
    fn active_trade_negative_run_checks_label_cost_attribution_before_new_trials() {
        let mut missing_precheck = base_input();
        missing_precheck.calendar_enabled = false;
        for round in &mut missing_precheck.rounds {
            round.termination_reason = "no_passing_supervised_model".into();
            round.predictive_passed = false;
            round.selected_trade_count = 200;
            round.selected_cumulative_net_return = -0.05;
            round.selected_net_sharpe = -1.5;
            round.calendar_validation_metrics = None;
            round.label_space_precheck = None;
            round.calendar_prediction_diagnostics = None;
        }
        let missing_report = diagnose_negative_campaign(&missing_precheck).unwrap();
        assert_eq!(
            missing_report.root_cause,
            CampaignRootCauseV1::MissingZeroFitAttribution
        );
        assert_eq!(
            missing_report.next_action,
            NextHypothesisActionV1::RunZeroFitAttribution
        );

        let mut thin_precheck = missing_precheck;
        for round in &mut thin_precheck.rounds {
            // 50 / 10_000 = 0.5% < 1% -> extend horizon instead of switching representation.
            round.label_space_precheck = Some(precheck(30_000, 10_000, 50, 6.0, 5.0));
        }
        let thin_report = diagnose_negative_campaign(&thin_precheck).unwrap();
        assert_eq!(
            thin_report.root_cause,
            CampaignRootCauseV1::InsufficientLabelMassAboveCost
        );
        assert!(matches!(
            thin_report.next_action,
            NextHypothesisActionV1::ExtendLabelHorizon {
                from_seconds: 30,
                suggested_seconds: 60,
                ..
            }
        ));
    }

    #[test]
    fn non_calendar_zero_trade_without_precheck_requires_zero_fit_attribution_first() {
        let mut input = base_input();
        input.calendar_enabled = false;
        for round in &mut input.rounds {
            round.termination_reason = "no_accepted_factors".into();
            round.predictive_passed = false;
            round.selected_time_series_ic = None;
            round.selected_time_series_rank_ic = None;
            round.calendar_validation_metrics = None;
            round.label_space_precheck = None;
            round.calendar_prediction_diagnostics = None;
        }
        let report = diagnose_negative_campaign(&input).unwrap();
        assert_eq!(
            report.root_cause,
            CampaignRootCauseV1::MissingZeroFitAttribution
        );
        assert_eq!(
            report.next_action,
            NextHypothesisActionV1::RunZeroFitAttribution
        );
    }

    #[test]
    fn calendar_zero_trade_overrides_active_negative_development_trades() {
        let mut input = base_input();
        for round in &mut input.rounds {
            // Development walk-forward traded actively with negative net return,
            // while independent calendar validation failed with zero trades.
            round.selected_passed = false;
            round.selected_trade_count = 320;
            round.selected_cumulative_net_return = -0.04;
            round.selected_net_sharpe = -1.8;
            round.termination_reason = "calendar_validation_gate_failed".into();
        }
        let report = diagnose_negative_campaign(&input).unwrap();
        assert_eq!(report.evidence.diagnosed_stage, "calendar_validation");
        assert_eq!(report.evidence.total_selected_trades, 0);
        assert_eq!(
            report.root_cause,
            CampaignRootCauseV1::InsufficientLabelMassAboveCost
        );
        assert!(matches!(
            report.next_action,
            NextHypothesisActionV1::ExtendLabelHorizon {
                from_seconds: 30,
                suggested_seconds: 60,
                ..
            }
        ));
    }

    #[test]
    fn selected_passing_rounds_failing_calendar_or_replay_gates_are_diagnosed() {
        let mut cal_fail = base_input();
        for round in &mut cal_fail.rounds {
            round.selected_passed = true;
            round.selected_trade_count = 150;
            round.selected_cumulative_net_return = 0.03;
            round.selected_net_sharpe = 1.9;
            round.termination_reason = "calendar_validation_gate_failed".into();
        }
        let cal_report = diagnose_negative_campaign(&cal_fail).unwrap();
        assert_eq!(cal_report.evidence.diagnosed_stage, "calendar_validation");
        assert_eq!(
            cal_report.root_cause,
            CampaignRootCauseV1::InsufficientLabelMassAboveCost
        );

        let mut replay_fail = base_input();
        replay_fail.calendar_enabled = false;
        for round in &mut replay_fail.rounds {
            round.termination_reason = "supervised_replay_gate_failed".into();
            round.selected_passed = true;
            round.selected_trade_count = 240;
            round.selected_cumulative_net_return = 0.02;
            round.selected_net_sharpe = 1.5;
            round.replay_passed = Some(false);
            round.replay_failures =
                vec!["supervised replay does not establish positive net edge".into()];
            round.calendar_validation_metrics = None;
            round.label_space_precheck = None;
            round.calendar_prediction_diagnostics = None;
        }
        let replay_report = diagnose_negative_campaign(&replay_fail).unwrap();
        assert_eq!(replay_report.evidence.diagnosed_stage, "event_replay");
        assert_eq!(
            replay_report.root_cause,
            CampaignRootCauseV1::TurnoverOrCapacityDrag
        );
        assert_eq!(
            replay_report.next_action,
            NextHypothesisActionV1::TightenTurnoverControl {
                policy: "increase_holding_or_entry_buffer".into(),
            }
        );

        let mut replay_data_fail = replay_fail.clone();
        for round in &mut replay_data_fail.rounds {
            round.replay_failures =
                vec!["the frozen replay policy requires an unavailable trade tape".into()];
        }
        let replay_data_report = diagnose_negative_campaign(&replay_data_fail).unwrap();
        assert_eq!(
            replay_data_report.root_cause,
            CampaignRootCauseV1::DataOrCoverageFailure
        );
        assert_eq!(
            replay_data_report.next_action,
            NextHypothesisActionV1::FixDataReadiness
        );

        let mut replay_unclassified = replay_fail.clone();
        for round in &mut replay_unclassified.rounds {
            round.replay_failures =
                vec!["holding episode has an incomplete or delayed exit decision".into()];
        }
        let replay_unclassified_report = diagnose_negative_campaign(&replay_unclassified).unwrap();
        assert_eq!(
            replay_unclassified_report.root_cause,
            CampaignRootCauseV1::MixedRoundOutcomes
        );
        assert_eq!(
            replay_unclassified_report.next_action,
            NextHypothesisActionV1::RetainNegativeAndStop {
                reason: "unclassified_event_replay_failure".into(),
            }
        );

        // Mixed failure stages: round 0 failed event replay on missing trade tape while
        // round 1 failed predictive screening with active trades; data readiness must win.
        let mut mixed_data = replay_fail.clone();
        mixed_data.rounds[0].replay_failures =
            vec!["the frozen replay policy requires an unavailable trade tape".into()];
        mixed_data.rounds[1].termination_reason = "no_passing_supervised_model".into();
        mixed_data.rounds[1].selected_passed = false;
        mixed_data.rounds[1].predictive_passed = false;
        mixed_data.rounds[1].replay_passed = None;
        mixed_data.rounds[1].replay_failures.clear();
        mixed_data.rounds[0].label_space_precheck = Some(precheck(30_000, 10_000, 800, 7.2, 5.01));
        mixed_data.rounds[1].label_space_precheck = Some(precheck(30_000, 10_000, 800, 7.2, 5.01));
        let mixed_data_report = diagnose_negative_campaign(&mixed_data).unwrap();
        assert_eq!(mixed_data_report.evidence.diagnosed_stage, "mixed_stages");
        assert_eq!(
            mixed_data_report.root_cause,
            CampaignRootCauseV1::DataOrCoverageFailure
        );
        assert_eq!(
            mixed_data_report.next_action,
            NextHypothesisActionV1::FixDataReadiness
        );

        // Mixed failure stages without data failure must retain negative instead of
        // falling through into ordinary evaluation classification.
        let mut mixed_stage = mixed_data;
        mixed_stage.rounds[0].replay_failures =
            vec!["supervised replay does not establish positive net edge".into()];
        let mixed_stage_report = diagnose_negative_campaign(&mixed_stage).unwrap();
        assert_eq!(
            mixed_stage_report.root_cause,
            CampaignRootCauseV1::MixedRoundOutcomes
        );
        assert_eq!(
            mixed_stage_report.next_action,
            NextHypothesisActionV1::RetainNegativeAndStop {
                reason: "rounds_disagree_on_failure_stage".into(),
            }
        );
    }

    #[test]
    fn direction_blocked_predictions_do_not_recommend_nonlinear_models() {
        let mut input = base_input();
        for round in &mut input.rounds {
            round.label_space_precheck = Some(precheck(30_000, 10_000, 800, 7.2, 5.01));
            let mut diag = calendar_diagnostics(Some(0.92), 250, 40);
            diag.counts.eligible_signals_blocked_by_direction = 40;
            round.calendar_prediction_diagnostics = Some(diag);
        }
        let report = diagnose_negative_campaign(&input).unwrap();
        assert_eq!(
            report.root_cause,
            CampaignRootCauseV1::DirectionOrPolicyConstrainedEntries
        );
        assert_eq!(
            report.next_action,
            NextHypothesisActionV1::RetainNegativeAndStop {
                reason: "predictions_exceeded_cost_but_blocked_by_direction_constraint".into(),
            }
        );
        assert_eq!(
            report
                .evidence
                .validation_eligible_signals_blocked_by_direction,
            Some(40)
        );
    }

    #[test]
    fn rowwise_fraction_below_one_percent_is_thin_even_when_p95_exceeds_min_cost() {
        let mut input = base_input();
        for round in &mut input.rounds {
            // 50 / 10_000 = 0.5% < 1%, even though p95 (6.0 bps) > min entry cost (5.0 bps).
            round.label_space_precheck = Some(precheck(30_000, 10_000, 50, 6.0, 5.0));
        }
        let report = diagnose_negative_campaign(&input).unwrap();
        assert_eq!(
            report.root_cause,
            CampaignRootCauseV1::InsufficientLabelMassAboveCost
        );
        assert!(matches!(
            report.next_action,
            NextHypothesisActionV1::ExtendLabelHorizon {
                from_seconds: 30,
                suggested_seconds: 60,
                ..
            }
        ));
    }

    #[test]
    fn calendar_failure_without_screening_facts_requires_zero_fit_attribution() {
        let mut input = base_input();
        for round in &mut input.rounds {
            // Active trading with sub-threshold positive IC (0.005 < 0.01) and no
            // verified calendar screening proof must request attribution, not turnover tuning.
            round.calendar_validation_metrics = Some(CampaignStageMetricsV1 {
                passed: false,
                coverage_passed: None,
                predictive_passed: None,
                time_series_ic: Some(0.005),
                time_series_rank_ic: Some(0.005),
                trade_count: 120,
                cumulative_net_return: -0.02,
                net_sharpe: -1.1,
                capacity_breached: false,
            });
        }
        let report = diagnose_negative_campaign(&input).unwrap();
        assert_eq!(
            report.root_cause,
            CampaignRootCauseV1::MissingZeroFitAttribution
        );
        assert_eq!(
            report.next_action,
            NextHypothesisActionV1::RunZeroFitAttribution
        );
    }

    #[test]
    fn rejects_passing_round_and_horizon_mismatch_fail_closed() {
        let mut passing = base_input();
        passing.rounds[0].round_passed = true;
        assert!(diagnose_negative_campaign(&passing).is_err());

        let mut unbound_selected_pass = base_input();
        unbound_selected_pass.calendar_enabled = false;
        for round in &mut unbound_selected_pass.rounds {
            round.termination_reason = "no_passing_supervised_model".into();
            round.selected_passed = true;
            round.replay_passed = Some(true);
            round.calendar_validation_metrics = None;
            round.calendar_prediction_diagnostics = None;
        }
        assert!(diagnose_negative_campaign(&unbound_selected_pass).is_err());

        let mut mismatch = base_input();
        mismatch.rounds[0].label_space_precheck = Some(precheck(5_000, 10_000, 10, 0.9, 5.01));
        assert!(diagnose_negative_campaign(&mismatch).is_err());
    }
}
