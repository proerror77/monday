use crate::{
    cli::ValidationArgs,
    data_mission,
    mission_runner::{validate_materialization, MAX_FEATURE_BYTES, MAX_MATERIALIZATION_BYTES},
};
use alpha_domain::representation::{
    campaign_minimum_rows, CAMPAIGN_DEFAULT_EMBARGO_ROWS as EMBARGO_ROWS,
    CAMPAIGN_DEFAULT_MIN_ROWS as MIN_ROWS, CAMPAIGN_DEFAULT_PURGE_ROWS as PURGE_ROWS,
    CAMPAIGN_FOLD_COUNT as FOLD_COUNT, CAMPAIGN_HOLDOUT_ROWS as HOLDOUT_ROWS,
    CAMPAIGN_INITIAL_TRAIN_ROWS as INITIAL_TRAIN_ROWS, CAMPAIGN_SELECTION_ROWS as SELECTION_ROWS,
    CAMPAIGN_VALIDATION_ROWS as VALIDATION_ROWS,
};
use alpha_domain::{
    campaign_horizon::CampaignLabelHorizonV1, canonical_json_hash, CexBaselinePolicyV1,
    CexEqualAbsoluteWeightPolicyV1, CexEventReplayPolicyV1, CexGpPolicyV1, CexResearchContentRefV1,
    CexResearchDeltaConfigV1, CexResearchEvidenceKindV1, CexResearchEvidenceRefV1,
    CexResearchFalsificationTestV1, CexResearchHoldoutStateV1, CexResearchHoldoutV1,
    CexResearchHypothesisTargetV1, CexResearchHypothesisV1, CexResearchInputBindingsV1,
    CexResearchInstrumentV1, CexResearchMarketV1, CexResearchMissionArtifactV1,
    CexResearchMissionSpecV1, CexResearchOperationalMetadataV1, CexResearchPolicyBindingsV1,
    CexResearchSearchPlanV1, CexResearchVenueV1, EvaluationCostsV1, EvaluationLabelSpecV1,
    EvaluationProtocolV1, EvaluationWalkForwardV1, SearchBudget,
    CEX_RESEARCH_AGGREGATE_TRADE_FLOW_IMBALANCE_FIELD, CEX_RESEARCH_CONT_OFI_LAG60S_FIELD,
    CEX_RESEARCH_MISSION_SCHEMA_V1,
};
use alpha_engine::baselines::CexSupervisedDecisionPolicyV2;
use anyhow::{bail, Context};
#[cfg(test)]
use hft_cex_research_input::feature_matrix::import_feature_dataset;
use hft_cex_research_input::feature_matrix::FeatureDatasetManifest;
use hft_cex_research_input::materialization::{decode_materialization, Materialization};
use hft_factor_dsl::FactorOperator;
use hft_research_artifacts::normalized_sha256;
use hft_research_manifest::CexReplayDatasetManifestV5;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, io::Read, path::Path};

const STABLE_VERSION: &str = "binance-cex-1s-top5-factor-plan-v5";
const STABLE_HYPOTHESIS_ID: &str = "l2-microstructure-factor-plan-v5";
const RESEARCH_PLAN_SCHEMA_V2: &str = "cex-campaign-research-plan-v2";
const SEARCH_POLICY_REVISION_SCHEMA_V1: &str = "cex-campaign-search-policy-revision-v1";
const SEARCH_POLICY_REVISION_SCHEMA_V2: &str = "cex-campaign-search-policy-revision-v2";
const LEARNING_DIRECTIVE_SCHEMA_V1: &str = "cex-campaign-learning-directive-v1";
const RESEARCH_EVIDENCE_SIGNATURE_SCHEMA_V2: &str = "cex-campaign-research-evidence-signature-v2";
pub(crate) const MAX_RESEARCH_PLAN_GENERATION: u8 = 3;
const MAX_EXPANSIONS: u64 = 256;
const GP_POLICY_ID: &str = "binance-cex-1s-top5-factor-plan-v5-gp-policy";
const BASELINE_POLICY_ID: &str = "binance-cex-1s-top5-baseline-policy";
const WEIGHT_POLICY_ID: &str = "binance-cex-1s-top5-weight-policy";
const REPLAY_POLICY_ID: &str = "binance-cex-1s-top5-replay-policy";
const SCREENING_POLICY_ID: &str = "binance-cex-1s-top5-screening-policy";
const SUBSET_POLICY_ID: &str = "binance-cex-1s-top5-subset-policy";
const EVALUATION_POLICY_ID: &str = "binance-cex-1s-top5-evaluation-policy";
const HOLDOUT_POLICY_ID: &str = "binance-cex-1s-top5-holdout-policy";
const FEATURE_FIELDS: [&str; 9] = [
    CEX_RESEARCH_AGGREGATE_TRADE_FLOW_IMBALANCE_FIELD,
    "ask_depth_top5",
    "bid_depth_top5",
    "book_imbalance",
    "book_imbalance_top5",
    "near_depth_concentration_skew_top5",
    "spread_bps",
    "vwap_center_deviation_top5_bps",
    "weighted_book_imbalance_top5",
];
const H2_FEATURE_FIELDS: [&str; 9] = [
    "ask_depth_top5",
    "bid_depth_top5",
    "book_imbalance",
    "book_imbalance_top5",
    CEX_RESEARCH_CONT_OFI_LAG60S_FIELD,
    "near_depth_concentration_skew_top5",
    "spread_bps",
    "vwap_center_deviation_top5_bps",
    "weighted_book_imbalance_top5",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CexCampaignFailureClassV1 {
    NoTradesAfterCosts,
    OvertradeCapacity,
    PositiveIcNegativeNet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CexCampaignPositionPolicyV1 {
    CostAware,
    PredictionIdentity,
    HystereticCostAware,
}

impl CexCampaignPositionPolicyV1 {
    pub(crate) fn decision_policy(self) -> CexSupervisedDecisionPolicyV2 {
        self.decision_policy_for_market(CexResearchMarketV1::Usdm)
    }

    pub(crate) fn decision_policy_for_market(
        self,
        market: CexResearchMarketV1,
    ) -> CexSupervisedDecisionPolicyV2 {
        let policy = match self {
            Self::CostAware => CexSupervisedDecisionPolicyV2::controlled_v2(),
            Self::PredictionIdentity => CexSupervisedDecisionPolicyV2::prediction_identity_v2(),
            Self::HystereticCostAware => CexSupervisedDecisionPolicyV2::hysteretic_cost_aware_v2(),
        };
        if market == CexResearchMarketV1::Spot {
            policy.with_long_only(true)
        } else {
            policy
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CexCampaignResearchDeltaV1 {
    pub(crate) feature_fields: Vec<String>,
    pub(crate) operators: Vec<FactorOperator>,
    pub(crate) windows: Vec<usize>,
    pub(crate) ridge_l2: f64,
    pub(crate) cart_max_depth: usize,
    pub(crate) cart_min_leaf: usize,
}

impl CexCampaignResearchDeltaV1 {
    pub(crate) fn canonical() -> Self {
        Self {
            feature_fields: FEATURE_FIELDS.into_iter().map(str::to_string).collect(),
            operators: vec![
                FactorOperator::Add,
                FactorOperator::Delta,
                FactorOperator::Mul,
                FactorOperator::Sub,
                FactorOperator::ZScore,
            ],
            windows: vec![5, 20],
            ridge_l2: 1.0e-6,
            cart_max_depth: 3,
            cart_min_leaf: 5,
        }
    }

    pub(crate) fn bounded_variants() -> Vec<Self> {
        let canonical = Self::canonical();
        vec![
            Self {
                feature_fields: canonical
                    .feature_fields
                    .iter()
                    .filter(|field| *field != "ask_depth_top5" && *field != "bid_depth_top5")
                    .cloned()
                    .collect(),
                ..canonical.clone()
            },
            Self {
                operators: vec![
                    FactorOperator::Add,
                    FactorOperator::Delta,
                    FactorOperator::Sub,
                    FactorOperator::ZScore,
                ],
                ..canonical.clone()
            },
            Self {
                windows: vec![5, 40],
                ..canonical.clone()
            },
            Self {
                ridge_l2: 1.0e-4,
                ..canonical.clone()
            },
            Self {
                cart_max_depth: 2,
                ..canonical.clone()
            },
            Self {
                cart_min_leaf: 10,
                ..canonical
            },
        ]
    }

    pub(crate) fn gp_template_count(&self) -> anyhow::Result<usize> {
        self.clone()
            .into_domain()
            .gp_template_count()
            .map_err(anyhow::Error::msg)
    }

    fn into_domain(self) -> CexResearchDeltaConfigV1 {
        CexResearchDeltaConfigV1 {
            feature_fields: self.feature_fields,
            operators: self.operators,
            windows: self.windows,
            ridge_l2: self.ridge_l2,
            cart_max_depth: self.cart_max_depth,
            cart_min_leaf: self.cart_min_leaf,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CexCampaignSearchPolicyRevisionV1 {
    pub(crate) schema_version: String,
    pub(crate) revision_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_revision_id: Option<String>,
    pub(crate) position_policy: CexCampaignPositionPolicyV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) research_delta: Option<CexResearchDeltaConfigV1>,
}

impl CexCampaignSearchPolicyRevisionV1 {
    pub(crate) fn canonical() -> Self {
        Self {
            schema_version: SEARCH_POLICY_REVISION_SCHEMA_V1.to_string(),
            revision_id: String::new(),
            parent_revision_id: None,
            position_policy: CexCampaignPositionPolicyV1::CostAware,
            research_delta: None,
        }
        .with_revision_id()
        .expect("canonical CEX Campaign search policy is valid")
    }

    pub(crate) fn new_typed(
        parent_revision_id: Option<String>,
        position_policy: CexCampaignPositionPolicyV1,
        research_delta: CexCampaignResearchDeltaV1,
    ) -> anyhow::Result<Self> {
        let revision = Self {
            schema_version: SEARCH_POLICY_REVISION_SCHEMA_V2.to_string(),
            revision_id: String::new(),
            parent_revision_id,
            position_policy,
            research_delta: Some(research_delta.into_domain()),
        };
        revision.with_revision_id()
    }

    fn with_revision_id(mut self) -> anyhow::Result<Self> {
        self.revision_id = self.expected_revision_id()?;
        self.validate()?;
        Ok(self)
    }

    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        if !matches!(
            self.schema_version.as_str(),
            SEARCH_POLICY_REVISION_SCHEMA_V1 | SEARCH_POLICY_REVISION_SCHEMA_V2
        ) || self.revision_id != self.expected_revision_id()?
            || self
                .parent_revision_id
                .as_ref()
                .is_some_and(|parent| parent.trim().is_empty() || parent == &self.revision_id)
        {
            bail!("CEX Campaign search policy revision is invalid");
        }
        if self.schema_version == SEARCH_POLICY_REVISION_SCHEMA_V1 && self.research_delta.is_some()
        {
            bail!("legacy CEX Campaign search policy cannot carry a research delta");
        }
        if self.schema_version == SEARCH_POLICY_REVISION_SCHEMA_V2 {
            let delta = self
                .research_delta
                .as_ref()
                .context("typed CEX Campaign search policy is missing its research delta")?;
            delta.validate().map_err(anyhow::Error::msg)?;
        }
        self.position_policy
            .decision_policy()
            .validate()
            .map_err(anyhow::Error::msg)
    }

    fn expected_revision_id(&self) -> anyhow::Result<String> {
        let semantic = if self.schema_version == SEARCH_POLICY_REVISION_SCHEMA_V2 {
            serde_json::json!({
                "schema_version": self.schema_version,
                "position_policy": self.position_policy,
                "research_delta": self.research_delta,
            })
        } else {
            serde_json::json!({
                "schema_version": self.schema_version,
                "parent_revision_id": self.parent_revision_id,
                "position_policy": self.position_policy,
            })
        };
        Ok(format!(
            "cex-search-policy-{}",
            canonical_json_hash(&semantic)?
        ))
    }

    fn same_declared_configuration(&self, other: &Self) -> bool {
        self.schema_version == other.schema_version
            && self.revision_id == other.revision_id
            && self.position_policy == other.position_policy
            && self.research_delta == other.research_delta
    }

    pub(crate) fn bounded_allowlist() -> Vec<Self> {
        let canonical = Self::canonical();
        let defaults = CexCampaignResearchDeltaV1::canonical();
        let mut revisions = vec![canonical];
        for position_policy in [
            CexCampaignPositionPolicyV1::PredictionIdentity,
            CexCampaignPositionPolicyV1::HystereticCostAware,
        ] {
            revisions.push(
                Self::new_typed(None, position_policy, defaults.clone())
                    .expect("bounded typed policy is valid"),
            );
        }
        for delta in CexCampaignResearchDeltaV1::bounded_variants() {
            for position_policy in [
                CexCampaignPositionPolicyV1::PredictionIdentity,
                CexCampaignPositionPolicyV1::HystereticCostAware,
            ] {
                revisions.push(
                    Self::new_typed(None, position_policy, delta.clone())
                        .expect("bounded typed policy is valid"),
                );
            }
        }
        revisions
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CexCampaignLearningDirectiveV1 {
    pub(crate) schema_version: String,
    pub(crate) directive_id: String,
    pub(crate) parent_campaign_id: String,
    pub(crate) parent_request_sha256: String,
    pub(crate) parent_campaign_result_sha256: String,
    pub(crate) failure_class: CexCampaignFailureClassV1,
    pub(crate) rollback_policy_revision_id: String,
    pub(crate) search_policy_revision_id: String,
}

impl CexCampaignLearningDirectiveV1 {
    pub(crate) fn new(
        parent: &CexCampaignResearchParentV1,
        failure_class: CexCampaignFailureClassV1,
        rollback_policy_revision_id: String,
        search_policy_revision_id: String,
    ) -> anyhow::Result<Self> {
        let mut directive = Self {
            schema_version: LEARNING_DIRECTIVE_SCHEMA_V1.to_string(),
            directive_id: String::new(),
            parent_campaign_id: parent.campaign_id.clone(),
            parent_request_sha256: parent.request_sha256.clone(),
            parent_campaign_result_sha256: parent.campaign_result_sha256.clone(),
            failure_class,
            rollback_policy_revision_id,
            search_policy_revision_id,
        };
        directive.directive_id = directive.expected_directive_id()?;
        directive.validate()?;
        Ok(directive)
    }

    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        if self.schema_version != LEARNING_DIRECTIVE_SCHEMA_V1
            || self.directive_id != self.expected_directive_id()?
            || !self.parent_campaign_id.starts_with("cex-campaign-")
            || self.rollback_policy_revision_id.trim().is_empty()
            || self.search_policy_revision_id.trim().is_empty()
            || self.rollback_policy_revision_id == self.search_policy_revision_id
            || normalized_sha256("directive parent request", &self.parent_request_sha256)?
                != self.parent_request_sha256
            || normalized_sha256(
                "directive parent Campaign result",
                &self.parent_campaign_result_sha256,
            )? != self.parent_campaign_result_sha256
        {
            bail!("CEX Campaign learning directive is invalid");
        }
        Ok(())
    }

    pub(crate) fn content_hash(&self) -> anyhow::Result<String> {
        self.validate()?;
        canonical_json_hash(self).map_err(anyhow::Error::new)
    }

    fn expected_directive_id(&self) -> anyhow::Result<String> {
        let semantic = serde_json::json!({
            "schema_version": self.schema_version,
            "parent_campaign_id": self.parent_campaign_id,
            "parent_request_sha256": self.parent_request_sha256,
            "parent_campaign_result_sha256": self.parent_campaign_result_sha256,
            "failure_class": self.failure_class,
            "rollback_policy_revision_id": self.rollback_policy_revision_id,
            "search_policy_revision_id": self.search_policy_revision_id,
        });
        Ok(format!(
            "cex-learning-directive-{}",
            canonical_json_hash(&semantic)?
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CexCampaignResearchPlanV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) representation_binding:
        Option<alpha_domain::representation::RepresentationCampaignBindingV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) calendar: Option<alpha_domain::EvaluationCalendarV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) development_precheck: Option<crate::mission_calendar::DevelopmentPrecheckReceiptV1>,
    #[serde(
        default,
        skip_serializing_if = "alpha_domain::CexSupervisedModelScopeV1::is_default"
    )]
    pub(crate) supervised_model_scope: alpha_domain::CexSupervisedModelScopeV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) holding: Option<hft_research_manifest::model::HorizonHoldingPolicyV1>,
    /// Statistical correction across the declared comparison family; separate
    /// from the trials reserved by this individual Campaign.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) comparison_family_trials: Option<usize>,
    pub(crate) schema_version: String,
    pub(crate) generation: u8,
    pub(crate) objective: String,
    pub(crate) hypothesis: String,
    pub(crate) focus_field: String,
    pub(crate) feature_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) label_horizon: Option<CampaignLabelHorizonV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mlp_training: Option<alpha_domain::CexMlpTrainingPlanV1>,
    pub(crate) search_policy_revision: CexCampaignSearchPolicyRevisionV1,
    pub(crate) attempted_search_policy_revision_ids: Vec<String>,
    pub(crate) allowed_search_policy_revisions: Vec<CexCampaignSearchPolicyRevisionV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_evidence_signature: Option<CexCampaignResearchEvidenceSignatureV2>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent: Option<CexCampaignResearchParentV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) learning_directive: Option<CexCampaignLearningDirectiveV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) llm: Option<CexCampaignLlmProvenanceV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CexCampaignResearchEvidenceSignatureV2 {
    pub(crate) schema_version: String,
    pub(crate) campaign_inputs_sha256: String,
    pub(crate) search_policy_revision_id: String,
    pub(crate) feature_fields_sha256: String,
    pub(crate) factor_signatures_sha256: String,
    pub(crate) evaluation_feedback_sha256: String,
}

impl CexCampaignResearchEvidenceSignatureV2 {
    pub(crate) fn new(
        campaign_inputs_sha256: String,
        search_policy_revision_id: String,
        feature_fields_sha256: String,
        factor_signatures_sha256: String,
        evaluation_feedback_sha256: String,
    ) -> anyhow::Result<Self> {
        let signature = Self {
            schema_version: RESEARCH_EVIDENCE_SIGNATURE_SCHEMA_V2.to_string(),
            campaign_inputs_sha256,
            search_policy_revision_id,
            feature_fields_sha256,
            factor_signatures_sha256,
            evaluation_feedback_sha256,
        };
        signature.validate()?;
        Ok(signature)
    }

    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        if self.schema_version != RESEARCH_EVIDENCE_SIGNATURE_SCHEMA_V2
            || normalized_sha256("Campaign inputs", &self.campaign_inputs_sha256)?
                != self.campaign_inputs_sha256
            || !self
                .search_policy_revision_id
                .starts_with("cex-search-policy-")
            || normalized_sha256("Campaign feature fields", &self.feature_fields_sha256)?
                != self.feature_fields_sha256
            || normalized_sha256("Campaign factor signatures", &self.factor_signatures_sha256)?
                != self.factor_signatures_sha256
            || normalized_sha256(
                "Campaign evaluation feedback",
                &self.evaluation_feedback_sha256,
            )? != self.evaluation_feedback_sha256
        {
            bail!("CEX Campaign research evidence signature is invalid");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CexCampaignResearchParentV1 {
    pub(crate) campaign_id: String,
    pub(crate) request_sha256: String,
    pub(crate) campaign_result_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CexCampaignLlmProvenanceV1 {
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) prompt_sha256: String,
    pub(crate) prompt_tokens: u64,
    pub(crate) completion_tokens: u64,
    pub(crate) total_tokens: u64,
}

impl CexCampaignResearchPlanV1 {
    pub(crate) fn decision_policy_for_market(
        &self,
        market: CexResearchMarketV1,
    ) -> anyhow::Result<CexSupervisedDecisionPolicyV2> {
        Ok(if let Some(holding) = &self.holding {
            CexSupervisedDecisionPolicyV2::hold_to_horizon_v3(holding.horizon_millis)
                .map_err(anyhow::Error::msg)?
                .with_long_only(market == CexResearchMarketV1::Spot)
        } else {
            self.search_policy_revision
                .position_policy
                .decision_policy_for_market(market)
        })
    }

    pub(crate) fn effective_multiple_testing_trials(
        &self,
        declared_trials: usize,
    ) -> anyhow::Result<usize> {
        let trials = self.comparison_family_trials.unwrap_or(declared_trials);
        if trials < declared_trials || trials == 0 {
            bail!("comparison family trial bound is below the Campaign trial declaration");
        }
        Ok(trials)
    }

    pub(crate) fn canonical() -> Self {
        let search_policy_revision = CexCampaignSearchPolicyRevisionV1::canonical();
        Self {
            calendar: None,
            development_precheck: None,
            supervised_model_scope: alpha_domain::CexSupervisedModelScopeV1::default(),
            holding: None,
            comparison_family_trials: None,
            schema_version: RESEARCH_PLAN_SCHEMA_V2.to_string(),
            generation: 0,
            objective: "Generate and screen continuous L2 and aggregate-trade microstructure factors, including aggressive trade-flow imbalance, inverse spread, cross-depth pressure consensus, top-five depth concentration, and VWAP-center displacement, then evaluate Ridge and shallow CART with purged walk-forward OOS predictions on the bound Binance instrument and prediction horizon under governed dynamic-v4 GP"
                .to_string(),
            hypothesis: "Aggressive trade-flow imbalance, L1 pressure, top-five depth balance, inverse spread, cross-depth pressure consensus, near-touch depth concentration, linearly weighted top-five pressure, and top-five VWAP-center displacement predict forward mid-price returns over the bound instrument horizon"
                .to_string(),
            focus_field: "book_imbalance_top5".to_string(),
            feature_fields: snapshot_feature_fields(),
            label_horizon: None,
            mlp_training: None,
            attempted_search_policy_revision_ids: vec![search_policy_revision.revision_id.clone()],
            allowed_search_policy_revisions: CexCampaignSearchPolicyRevisionV1::bounded_allowlist(),
            parent_evidence_signature: None,
            search_policy_revision,
            parent: None,
            learning_directive: None,
            llm: None,
            representation_binding: None,
        }
    }

    pub(crate) fn h2() -> Self {
        let mut plan = Self::canonical();
        plan.objective = "Generate and screen continuous L2 microstructure factors, including lagged sixty-second Cont best-quote order-flow imbalance, inverse spread, cross-depth pressure consensus, top-five depth concentration, and VWAP-center displacement, then evaluate Ridge and shallow CART with purged walk-forward OOS predictions on the bound Binance instrument and prediction horizon under governed dynamic-v4 GP"
            .to_string();
        plan.hypothesis = "Lagged sixty-second Cont best-quote order-flow imbalance, L1 pressure, top-five depth balance, inverse spread, cross-depth pressure consensus, near-touch depth concentration, linearly weighted top-five pressure, and top-five VWAP-center displacement predict forward mid-price returns over the bound instrument horizon"
            .to_string();
        plan.feature_fields = lagged_cont_ofi_feature_fields();
        plan
    }

    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        if self.schema_version != RESEARCH_PLAN_SCHEMA_V2 {
            bail!("CEX Campaign research plan schema_version must be {RESEARCH_PLAN_SCHEMA_V2}");
        }
        if let Some(calendar) = &self.calendar {
            calendar.validate()?;
            let horizon = self
                .label_horizon
                .as_ref()
                .context("calendar H1 requires its explicit label horizon")?;
            if self.comparison_family_trials != Some(138) {
                bail!("calendar H1 requires the complete 138-trial comparison family");
            }
            if !calendar_admits_feature_family(&self.feature_fields)
                || self.search_policy_revision.research_delta.is_some()
                || self.focus_field != "book_imbalance_top5"
            {
                bail!(
                    "calendar validation requires the H1 snapshot family or the H2 lagged Cont OFI replacement family, with unchanged GP templates"
                );
            }
            if horizon.labels.observation_frequency_millis != 1_000
                || !alpha_domain::campaign_horizon::is_registered_1hz_horizon_tuple(
                    horizon.labels.horizon_buckets,
                    horizon.purge_rows,
                    horizon.embargo_rows,
                )
            {
                bail!(
                    "calendar H1/H2 requires a registered 1 Hz horizon and 2x purge / 1x embargo tuple (5/10/30/60/180/300s)"
                );
            }
            if self.holding.as_ref().is_none_or(|holding| {
                Some(holding.horizon_millis)
                    != horizon
                        .labels
                        .observation_frequency_millis
                        .checked_mul(horizon.labels.horizon_buckets as u64)
            }) {
                bail!("calendar holding horizon differs from its label horizon");
            }
            if self.supervised_model_scope != alpha_domain::CexSupervisedModelScopeV1::RidgeOnly
                || self.generation != 0
                || self.parent.is_some()
                || self.learning_directive.is_some()
            {
                bail!("calendar H1 requires a fresh fixed Ridge-only comparison");
            }
            if let Some(precheck) = &self.development_precheck {
                if &precheck.binding()?.calendar != calendar {
                    bail!("precheck calendar differs from the research plan");
                }
            }
        } else if self.development_precheck.is_some() {
            bail!("development precheck requires its declared calendar");
        }
        if let Some(horizon) = &self.label_horizon {
            horizon.validate().map_err(anyhow::Error::msg)?;
        }
        if let Some(holding) = &self.holding {
            holding.duration_micros().map_err(anyhow::Error::msg)?;
            if self.search_policy_revision.position_policy != CexCampaignPositionPolicyV1::CostAware
            {
                bail!("holding requires the unchanged cost-aware entry policy");
            }
        }
        if self.supervised_model_scope == alpha_domain::CexSupervisedModelScopeV1::RidgeOnly
            && (self.mlp_training.is_some() || self.holding.is_none())
        {
            bail!("Ridge-only H1 requires horizon holding and cannot include MLP training");
        }
        if let Some(plan) = &self.mlp_training {
            plan.validate().map_err(anyhow::Error::msg)?;
            if self.generation != 0 || self.parent.is_some() || self.learning_directive.is_some() {
                bail!("paired MLP diagnostics require a new root plan with matched factors and initialization");
            }
        }
        self.search_policy_revision.validate()?;
        let attempted = self
            .attempted_search_policy_revision_ids
            .iter()
            .collect::<BTreeSet<_>>();
        let allowed_revisions = self
            .allowed_search_policy_revisions
            .iter()
            .map(|revision| revision.revision_id.as_str())
            .collect::<BTreeSet<_>>();
        if self.allowed_search_policy_revisions.is_empty()
            || self
                .allowed_search_policy_revisions
                .iter()
                .any(|revision| revision.validate().is_err())
            || self
                .allowed_search_policy_revisions
                .iter()
                .skip(1)
                .any(|revision| revision.research_delta.is_none())
            || allowed_revisions.len() != self.allowed_search_policy_revisions.len()
            || self
                .allowed_search_policy_revisions
                .first()
                .map(|revision| revision.revision_id.as_str())
                != Some(
                    CexCampaignSearchPolicyRevisionV1::canonical()
                        .revision_id
                        .as_str(),
                )
            || !allowed_revisions.contains(self.search_policy_revision.revision_id.as_str())
        {
            bail!("CEX Campaign research plan policy allowlist is invalid");
        }
        if self.attempted_search_policy_revision_ids.len() != usize::from(self.generation) + 1
            || attempted.len() != self.attempted_search_policy_revision_ids.len()
            || self.attempted_search_policy_revision_ids.first()
                != Some(&CexCampaignSearchPolicyRevisionV1::canonical().revision_id)
            || self.attempted_search_policy_revision_ids.last()
                != Some(&self.search_policy_revision.revision_id)
            || self
                .attempted_search_policy_revision_ids
                .iter()
                .any(|revision_id| !revision_id.starts_with("cex-search-policy-"))
            || self
                .attempted_search_policy_revision_ids
                .iter()
                .any(|revision_id| !allowed_revisions.contains(revision_id.as_str()))
            || self
                .search_policy_revision
                .parent_revision_id
                .as_ref()
                .is_some_and(|parent| !attempted.contains(parent))
        {
            bail!("CEX Campaign attempted search policy history is invalid");
        }
        for (label, value) in [
            ("objective", self.objective.as_str()),
            ("hypothesis", self.hypothesis.as_str()),
            ("focus_field", self.focus_field.as_str()),
        ] {
            if value.trim().is_empty() || value.len() > 4_096 || value.chars().any(char::is_control)
            {
                bail!("CEX Campaign research plan {label} is invalid");
            }
        }
        let allowed = allowed_research_feature_fields()
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        if self.feature_fields.is_empty()
            || self
                .feature_fields
                .windows(2)
                .any(|pair| pair[0] >= pair[1])
            || self
                .feature_fields
                .iter()
                .any(|field| !allowed.contains(field.as_str()))
            || !self
                .feature_fields
                .iter()
                .any(|field| field == &self.focus_field)
            || self
                .search_policy_revision
                .research_delta
                .as_ref()
                .is_some_and(|delta| {
                    delta.feature_fields != self.feature_fields || delta.validate().is_err()
                })
        {
            bail!("CEX Campaign research plan feature fields are invalid");
        }
        match (&self.parent, &self.learning_directive, &self.llm) {
            (None, None, None)
                if self.generation == 0
                    && self.parent_evidence_signature.is_none()
                    && self.search_policy_revision
                        == CexCampaignSearchPolicyRevisionV1::canonical() => {}
            (Some(parent), Some(directive), llm) => {
                if self.generation == 0 || self.generation > MAX_RESEARCH_PLAN_GENERATION {
                    bail!("CEX Campaign follow-up generation is outside the bounded loop");
                }
                if !parent.campaign_id.starts_with("cex-campaign-")
                    || parent.campaign_id.len() > 63
                    || parent.campaign_id.bytes().any(|byte| {
                        !(byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                    })
                    || normalized_sha256("parent Campaign request", &parent.request_sha256)?
                        != parent.request_sha256
                    || normalized_sha256("parent Campaign result", &parent.campaign_result_sha256)?
                        != parent.campaign_result_sha256
                {
                    bail!("CEX Campaign research plan parent binding is invalid");
                }
                directive.validate()?;
                self.parent_evidence_signature
                    .as_ref()
                    .context("CEX Campaign follow-up is missing its parent evidence signature")?
                    .validate()?;
                let expected_position_policy = match directive.failure_class {
                    CexCampaignFailureClassV1::NoTradesAfterCosts => {
                        CexCampaignPositionPolicyV1::PredictionIdentity
                    }
                    CexCampaignFailureClassV1::OvertradeCapacity => {
                        CexCampaignPositionPolicyV1::HystereticCostAware
                    }
                    CexCampaignFailureClassV1::PositiveIcNegativeNet => {
                        CexCampaignPositionPolicyV1::HystereticCostAware
                    }
                };
                if directive.parent_campaign_id != parent.campaign_id
                    || directive.parent_request_sha256 != parent.request_sha256
                    || directive.parent_campaign_result_sha256 != parent.campaign_result_sha256
                    || directive.search_policy_revision_id
                        != self.search_policy_revision.revision_id
                    || self.search_policy_revision.parent_revision_id.as_deref()
                        != Some(directive.rollback_policy_revision_id.as_str())
                    || self.search_policy_revision.position_policy != expected_position_policy
                    || self
                        .allowed_search_policy_revisions
                        .iter()
                        .find(|revision| {
                            revision.revision_id == self.search_policy_revision.revision_id
                        })
                        .is_none_or(|revision| {
                            !revision.same_declared_configuration(&self.search_policy_revision)
                        })
                {
                    bail!("CEX Campaign learning directive does not bind its policy revision");
                }
                if let Some(llm) = llm {
                    for (label, value) in [
                        ("LLM provider", llm.provider.as_str()),
                        ("LLM model", llm.model.as_str()),
                    ] {
                        if value.trim().is_empty()
                            || value.len() > 256
                            || value.chars().any(char::is_control)
                        {
                            bail!("CEX Campaign research plan {label} is invalid");
                        }
                    }
                    if normalized_sha256("LLM prompt", &llm.prompt_sha256)? != llm.prompt_sha256
                        || llm.prompt_tokens == 0
                        || llm.completion_tokens == 0
                        || llm.total_tokens
                            != llm.prompt_tokens.saturating_add(llm.completion_tokens)
                    {
                        bail!("CEX Campaign research plan LLM provenance is invalid");
                    }
                }
            }
            _ => bail!("CEX Campaign follow-up requires parent and learning directive"),
        }
        crate::mission_campaign::representation::validate_research_plan_binding(
            &ValidatedCexResearchPlanBase { plan: self },
        )?;
        Ok(())
    }

    pub(crate) fn content_hash(&self) -> anyhow::Result<String> {
        self.validate()?;
        canonical_json_hash(self).map_err(anyhow::Error::new)
    }

    pub(crate) fn max_candidates(&self) -> anyhow::Result<usize> {
        self.validate()?;
        self.candidate_count_from_validated_base()
    }

    fn candidate_count_from_validated_base(&self) -> anyhow::Result<usize> {
        self.search_policy_revision
            .research_delta
            .as_ref()
            .map_or_else(
                || {
                    self.feature_fields
                        .len()
                        .checked_mul(2)
                        .and_then(|count| count.checked_add(4))
                        .context("CEX Campaign research plan candidate budget overflowed")
                },
                |delta| {
                    CexCampaignResearchDeltaV1 {
                        feature_fields: delta.feature_fields.clone(),
                        operators: delta.operators.clone(),
                        windows: delta.windows.clone(),
                        ridge_l2: delta.ridge_l2,
                        cart_max_depth: delta.cart_max_depth,
                        cart_min_leaf: delta.cart_min_leaf,
                    }
                    .gp_template_count()
                },
            )
    }
}

/// Only the completed base validation above can construct this borrow.
/// The representation check uses it to count candidates without entering validation again.
pub(crate) struct ValidatedCexResearchPlanBase<'a> {
    plan: &'a CexCampaignResearchPlanV1,
}
impl ValidatedCexResearchPlanBase<'_> {
    pub(crate) fn plan(&self) -> &CexCampaignResearchPlanV1 {
        self.plan
    }
    pub(crate) fn max_candidates(&self) -> anyhow::Result<usize> {
        self.plan.candidate_count_from_validated_base()
    }
}

fn snapshot_feature_fields() -> Vec<String> {
    FEATURE_FIELDS.into_iter().map(str::to_string).collect()
}

fn lagged_cont_ofi_feature_fields() -> Vec<String> {
    H2_FEATURE_FIELDS.into_iter().map(str::to_string).collect()
}

fn calendar_admits_feature_family(fields: &[String]) -> bool {
    fields == snapshot_feature_fields() || fields == lagged_cont_ofi_feature_fields()
}

pub(crate) fn allowed_research_feature_fields() -> Vec<String> {
    let mut fields = snapshot_feature_fields();
    fields.extend(lagged_cont_ofi_feature_fields());
    fields.sort();
    fields.dedup();
    fields
}

#[derive(Debug)]
pub(crate) struct RenderedCexMission {
    pub(crate) mission: CexResearchMissionArtifactV1,
    #[cfg_attr(not(feature = "scientific"), allow(dead_code))]
    pub(crate) mission_id: String,
}

/// One verified input snapshot, shared by all treatments rendered in this
/// process. Only the loader can construct it; rendering never reopens inputs.
pub(crate) struct PreparedCexInputs {
    materialization: Materialization,
    feature_manifest: FeatureDatasetManifest,
    feature_sha256: String,
    materialization_sha256: String,
    materialization_bytes: Vec<u8>,
    feature_rows: Option<Vec<alpha_engine::evaluation::ResearchRow>>,
    verified_prechecks:
        std::cell::RefCell<Vec<crate::mission_calendar::DevelopmentPrecheckReceiptV1>>,
    _feature_artifacts: Option<tempfile::TempDir>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreparedCexInputMetadata {
    materialization_json: String,
    feature_manifest: FeatureDatasetManifest,
    #[serde(default)]
    verified_prechecks: Vec<crate::mission_calendar::DevelopmentPrecheckReceiptV1>,
}

impl PreparedCexInputs {
    pub(crate) fn metadata(&self) -> anyhow::Result<PreparedCexInputMetadata> {
        Ok(PreparedCexInputMetadata {
            materialization_json: String::from_utf8(self.materialization_bytes.clone())?,
            feature_manifest: self.feature_manifest.clone(),
            verified_prechecks: self.verified_prechecks.borrow().clone(),
        })
    }

    pub(crate) fn native_metadata(&self) -> anyhow::Result<PreparedCexInputMetadata> {
        let mut metadata = self.metadata()?;
        // The importer staging file is not an allowed worker transport. Preserve
        // every original content, row, clock and provenance fact independently.
        metadata.feature_manifest.artifact_path = std::path::PathBuf::new();
        Ok(metadata)
    }
    /// The preparation controller must first authenticate the enclosing receipt
    /// against its independently retained digest and source/input bindings.
    pub(crate) fn restore_metadata(
        metadata: PreparedCexInputMetadata,
        feature_sha256: &str,
        materialization_sha256: &str,
    ) -> anyhow::Result<Self> {
        let bytes = metadata.materialization_json.into_bytes();
        if bytes.len() as u64 > MAX_MATERIALIZATION_BYTES
            || hex::encode(Sha256::digest(&bytes)) != materialization_sha256
            || metadata.feature_manifest.artifact_sha256 != feature_sha256
            || metadata.feature_manifest.manifest_id != format!("dataset-{feature_sha256}")
        {
            bail!("prepared input metadata differs from its admitted content identities");
        }
        let materialization = decode_materialization(&bytes)?;
        data_mission::validate_cex_replay_feature_metadata(
            &materialization.snapshot,
            &metadata.feature_manifest,
        )?;
        Ok(Self {
            materialization,
            feature_manifest: metadata.feature_manifest,
            feature_sha256: feature_sha256.into(),
            materialization_sha256: materialization_sha256.into(),
            materialization_bytes: bytes,
            feature_rows: None,
            verified_prechecks: std::cell::RefCell::new(metadata.verified_prechecks),
            _feature_artifacts: None,
        })
    }

    #[cfg(feature = "scientific")]
    pub(crate) fn materialization_bytes(&self) -> &[u8] {
        &self.materialization_bytes
    }
    pub(crate) fn feature_manifest(&self) -> &FeatureDatasetManifest {
        &self.feature_manifest
    }
    pub(crate) fn materialization(&self) -> &Materialization {
        &self.materialization
    }
    pub(crate) fn development_precheck(
        &self,
        plan: &CexCampaignResearchPlanV1,
    ) -> anyhow::Result<crate::mission_calendar::DevelopmentPrecheckReceiptV1> {
        let calendar = plan
            .calendar
            .as_ref()
            .context("precheck requires a declared UTC calendar")?;
        let rows = self
            .feature_rows
            .as_ref()
            .context("precheck requires admitted feature rows")?;
        let clocks = rows
            .iter()
            .map(|row| row.available_time)
            .collect::<Vec<_>>();
        let base = approved_evaluation_protocol_for_horizon(
            &self.materialization,
            plan.label_horizon.as_ref(),
        )?;
        let protocol = calendar.resolve(&clocks, &base.labels)?.bind(base)?;
        validate_holding_fold_capacity(&protocol, plan.holding.as_ref())?;
        let policy =
            plan.decision_policy_for_market(rendered_research_market(&self.materialization)?)?;
        let report = alpha_engine::label_precheck::development_label_space_precheck(
            rows, &protocol, &policy,
        )
        .map_err(anyhow::Error::msg)?;
        Ok(crate::mission_calendar::DevelopmentPrecheckReceiptV1 {
            schema_version: "monday.development_precheck.v1".into(),
            source_revision: crate::cli::BUILD_SOURCE_REVISION.into(),
            feature_sha256: self.feature_sha256.clone(),
            materialization_sha256: self.materialization_sha256.clone(),
            protocol,
            decision_policy_sha256: policy.content_hash().map_err(anyhow::Error::msg)?,
            report,
        })
    }

    pub(crate) fn verify_development_precheck(
        &self,
        plan: &CexCampaignResearchPlanV1,
    ) -> anyhow::Result<()> {
        if plan.calendar.is_none() {
            return Ok(());
        }
        let expected = plan
            .development_precheck
            .as_ref()
            .context("calendar Campaign requires a published development precheck before freeze")?;
        if expected.feature_sha256 != self.feature_sha256
            || expected.materialization_sha256 != self.materialization_sha256
        {
            bail!("development precheck input identity mismatch");
        }
        if self.feature_rows.is_some() {
            let actual = self.development_precheck(plan)?;
            if &actual != expected {
                bail!("development precheck differs from the admitted data and calendar");
            }
            let mut verified = self.verified_prechecks.borrow_mut();
            if !verified.contains(expected) {
                verified.push(actual);
            }
        } else if !self.verified_prechecks.borrow().contains(expected) {
            bail!("trusted preparation snapshot lacks this development precheck");
        }
        Ok(())
    }
    pub(crate) fn native_source_rows(
        &self,
        protocol: &alpha_domain::EvaluationProtocolV1,
    ) -> anyhow::Result<Vec<alpha_engine::evaluation::ResearchRow>> {
        let mut rows = self
            .feature_rows
            .as_ref()
            .context("native prepared export requires the original admitted rows")?
            .clone();
        for row in &mut rows {
            row.fee_bps = protocol.costs.fee_bps;
            row.funding_bps = protocol.costs.funding_bps;
            row.latency_bps = protocol.costs.latency_bps;
        }
        Ok(rows)
    }
    pub(crate) fn feature_sha256(&self) -> &str {
        &self.feature_sha256
    }
    pub(crate) fn materialization_sha256(&self) -> &str {
        &self.materialization_sha256
    }
    pub(crate) fn load(
        feature: &Path,
        materialization_path: &Path,
        retain_calendar_rows: bool,
    ) -> anyhow::Result<Self> {
        validate_input_sizes(feature, materialization_path)?;
        let mut bytes = Vec::new();
        std::fs::File::open(materialization_path)?
            .take(MAX_MATERIALIZATION_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_MATERIALIZATION_BYTES {
            bail!("source exceeds the allowed size");
        }
        let materialization_sha256 = hex::encode(Sha256::digest(&bytes));
        let materialization = decode_materialization(&bytes)?;
        let feature_artifacts =
            tempfile::tempdir().context("create feature validation directory")?;
        // The importer hashes the exact bytes it parses. Reuse that hash rather
        // than performing another full read before or after the import.
        let imported = hft_cex_research_input::feature_matrix::import_feature_dataset_for_reuse(
            materialization.mission_id.clone(),
            feature,
            feature_artifacts.path(),
            MAX_FEATURE_BYTES,
        )
        .map_err(anyhow::Error::msg)?;
        data_mission::validate_imported_cex_replay_features(&materialization.snapshot, &imported)?;
        let feature_rows = retain_calendar_rows.then(|| {
            imported
                .rows()
                .iter()
                .map(|row| alpha_engine::evaluation::ResearchRow {
                    series_id: row.series_id,
                    available_time: row.feature_available_time,
                    label_available_time: row.label_available_time,
                    signal: 0.0,
                    features: row.features.clone(),
                    label: row.label,
                    fee_bps: 2.0,
                    funding_bps: 0.0,
                    pit_funding: false,
                    latency_bps: 0.5,
                })
                .collect()
        });
        let feature_manifest = imported.into_manifest();
        let feature_sha256 = feature_manifest.artifact_sha256.clone();
        Ok(Self {
            materialization,
            feature_manifest,
            feature_sha256,
            materialization_sha256,
            materialization_bytes: bytes,
            feature_rows,
            verified_prechecks: std::cell::RefCell::new(Vec::new()),
            _feature_artifacts: Some(feature_artifacts),
        })
    }
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct RenderedHoldoutPolicyV1 {
    schema_version: &'static str,
    holdout_id: String,
    max_opens: u8,
    state: CexResearchHoldoutStateV1,
}

fn sealed_holdout_cohort_sha256(materialization: &Materialization) -> anyhow::Result<String> {
    Ok(canonical_json_hash(&serde_json::json!({
        "venue": materialization.snapshot.venue,
        "market": materialization.market,
        "symbol": materialization.symbol,
        "source_revision": materialization.source_revision,
        "source_segments": materialization.snapshot.source_segments,
        "bucket_ms": materialization.bucket_ms,
        "label_horizon_buckets": materialization.label_horizon_buckets,
        "rows": materialization.rows,
        "first_event_time": materialization.snapshot.first_event_time,
        "last_event_time": materialization.snapshot.last_event_time,
        "sealed_holdout_rows": HOLDOUT_ROWS,
    }))?)
}

#[allow(dead_code)]
pub(crate) fn render_cex_bundle(
    feature: &Path,
    materialization_path: &Path,
    research_plan: &CexCampaignResearchPlanV1,
    seed: u64,
    multiple_testing_trials: usize,
) -> anyhow::Result<RenderedCexMission> {
    research_plan.validate()?;
    let inputs = PreparedCexInputs::load(
        feature,
        materialization_path,
        research_plan.calendar.is_some(),
    )?;
    render_prepared_cex_bundle(&inputs, research_plan, seed, multiple_testing_trials)
}

pub(crate) fn render_prepared_cex_bundle(
    inputs: &PreparedCexInputs,
    research_plan: &CexCampaignResearchPlanV1,
    seed: u64,
    multiple_testing_trials: usize,
) -> anyhow::Result<RenderedCexMission> {
    research_plan.validate()?;
    inputs.verify_development_precheck(research_plan)?;
    let multiple_testing_trials =
        research_plan.effective_multiple_testing_trials(multiple_testing_trials)?;
    let materialization = &inputs.materialization;
    let feature_manifest = &inputs.feature_manifest;
    let feature_sha256 = &inputs.feature_sha256;
    let materialization_sha256 = &inputs.materialization_sha256;
    let research_market = rendered_research_market(materialization)?;
    ensure_materialization_scope(
        materialization,
        feature_manifest,
        feature_sha256,
        research_plan.label_horizon.as_ref(),
        research_plan
            .development_precheck
            .as_ref()
            .and_then(|receipt| receipt.protocol.calendar.as_ref()),
        &research_plan.feature_fields,
    )?;
    let validation = approved_validation(materialization)?;
    validate_materialization(materialization, feature_sha256, &validation)?;
    let dataset = CexReplayDatasetManifestV5::new(
        feature_manifest.manifest_id.clone(),
        materialization.snapshot.clone(),
    )
    .context("construct CEX replay dataset manifest")?;
    let dataset_sha256 = canonical_json_hash(&dataset)?;
    let feature_sha256 = normalized_sha256("feature", feature_sha256)?;
    let materialization_sha256 = normalized_sha256("materialization", materialization_sha256)?;
    let snapshot_sha256 = materialization.snapshot.sha256();
    let frozen_input_sha256 = canonical_json_hash(&serde_json::json!({
        "stable_version": STABLE_VERSION,
        "feature_sha256": feature_sha256,
        "materialization_sha256": materialization_sha256,
        "snapshot_sha256": snapshot_sha256,
        "source_revision": materialization.source_revision,
    }))?;
    let sealed_holdout_cohort_sha256 = if let Some(calendar) = &research_plan.calendar {
        canonical_json_hash(
            &serde_json::json!({"input_cohort":sealed_holdout_cohort_sha256(materialization)?, "calendar":calendar}),
        )?
    } else {
        sealed_holdout_cohort_sha256(materialization)?
    };
    // MLP treatments must not change the factor-search lineage. The complete
    // plan, resolved baseline policy and Mission still bind the treatment.
    let mut factor_search_plan = research_plan.clone();
    factor_search_plan.mlp_training = None;
    let research_plan_sha256 = factor_search_plan.content_hash()?;
    let stable_version = if factor_search_plan == CexCampaignResearchPlanV1::canonical() {
        STABLE_VERSION.to_string()
    } else {
        format!("{STABLE_VERSION}-plan-{}", &research_plan_sha256[..16])
    };
    let gp_policy_id = if factor_search_plan == CexCampaignResearchPlanV1::canonical() {
        GP_POLICY_ID.to_string()
    } else {
        format!("{GP_POLICY_ID}-{}", &research_plan_sha256[..16])
    };
    let hypothesis_id = if factor_search_plan == CexCampaignResearchPlanV1::canonical() {
        STABLE_HYPOTHESIS_ID.to_string()
    } else {
        format!("l2-microstructure-followup-{}", &research_plan_sha256[..16])
    };
    let search_lineage_id = format!(
        "{stable_version}-lineage-seed-{seed}-{}",
        &frozen_input_sha256[..16]
    );
    let input_lineage_id = format!("{stable_version}-input-{}", &materialization_sha256[..16]);
    let holdout_id = format!("cex-holdout-{}", &sealed_holdout_cohort_sha256[..48]);
    let evaluation_protocol =
        approved_evaluation_protocol_for_plan(materialization, research_plan)?;
    let mlp_training = research_plan
        .mlp_training
        .as_ref()
        .map(|plan| plan.resolve(seed))
        .transpose()
        .map_err(anyhow::Error::msg)?;
    if mlp_training.as_ref().is_some_and(|profile| {
        profile.initialization.fold_seeds.len() != evaluation_protocol.walk_forward.fold_count
    }) {
        bail!("MLP paired initialization count differs from the rendered fold schedule");
    }
    let search = CexResearchSearchPlanV1 {
        seed,
        budget: SearchBudget {
            max_candidates: research_plan.max_candidates()?,
            max_expansions: MAX_EXPANSIONS,
            max_tokens: 0,
            max_seconds: 0,
        },
        max_new_iterations: research_plan.max_candidates()?,
        multiple_testing_trials,
    };
    let gp_policy = if let Some(delta) = &research_plan.search_policy_revision.research_delta {
        CexGpPolicyV1::controlled_dynamic_v5(
            gp_policy_id,
            delta.feature_fields.clone(),
            delta.operators.clone(),
            delta.windows.clone(),
            search.seed,
            &search.budget,
        )?
    } else {
        CexGpPolicyV1::controlled_dynamic_v4(
            gp_policy_id,
            research_plan.feature_fields.clone(),
            search.seed,
            &search.budget,
        )?
    };
    let gp_policy_content_sha256 = gp_policy.content_hash()?;
    let baseline_policy = research_plan
        .search_policy_revision
        .research_delta
        .as_ref()
        .map(|delta| {
            CexBaselinePolicyV1::controlled_v2(
                BASELINE_POLICY_ID,
                delta.ridge_l2,
                delta.cart_max_depth,
                delta.cart_min_leaf,
            )
        })
        .transpose()?
        .unwrap_or(CexBaselinePolicyV1::controlled_v1(BASELINE_POLICY_ID)?)
        .with_mlp_training(mlp_training.clone())?
        .with_model_scope(research_plan.supervised_model_scope)?;
    let baseline_policy = if research_plan.comparison_family_trials.is_some()
        || !research_plan.supervised_model_scope.is_default()
    {
        baseline_policy.with_comparison_trials(multiple_testing_trials)?
    } else {
        baseline_policy
    };
    if let Some(holding) = &research_plan.holding {
        if holding.horizon_millis
            != materialization
                .bucket_ms
                .checked_mul(u64::try_from(materialization.label_horizon_buckets)?)
                .context("label horizon overflow")?
        {
            bail!("holding horizon must equal the bound prediction horizon");
        }
    }
    let supervised_decision_policy =
        research_plan.decision_policy_for_market(research_market.clone())?;
    let weight_policy = CexEqualAbsoluteWeightPolicyV1::controlled_v1(WEIGHT_POLICY_ID)?;
    let replay_policy = CexEventReplayPolicyV1::controlled_v2(
        REPLAY_POLICY_ID,
        materialization.top_depth,
        materialization.bucket_ms,
    )?;
    let holdout_policy = RenderedHoldoutPolicyV1 {
        schema_version: "cex-holdout-policy-v1",
        holdout_id: holdout_id.clone(),
        max_opens: 1,
        state: CexResearchHoldoutStateV1::Unopened,
    };
    let holdout_policy_content_sha256 = canonical_json_hash(&holdout_policy)?;
    let partition_sha256 = canonical_json_hash(&materialization.snapshot.source_segments)?;
    let mission = CexResearchMissionArtifactV1 {
        schema_version: CEX_RESEARCH_MISSION_SCHEMA_V1.to_string(),
        spec: CexResearchMissionSpecV1 {
            supervised_model_scope: research_plan.supervised_model_scope,
            objective: research_plan.objective.clone(),
            search_lineage_id,
            data_mission_id: materialization.mission_id.clone(),
            instrument: CexResearchInstrumentV1 {
                venue: CexResearchVenueV1::Binance,
                market: research_market,
                symbol: materialization.symbol.clone(),
                horizon: EvaluationLabelSpecV1 {
                    horizon_buckets: materialization.label_horizon_buckets,
                    observation_frequency_millis: materialization.bucket_ms,
                },
            },
            hypotheses: vec![CexResearchHypothesisV1 {
                hypothesis_id,
                statement: research_plan.hypothesis.clone(),
                target: CexResearchHypothesisTargetV1 {
                    name: "forward_mid_return".to_string(),
                    horizon: EvaluationLabelSpecV1 {
                        horizon_buckets: materialization.label_horizon_buckets,
                        observation_frequency_millis: materialization.bucket_ms,
                    },
                },
                required_feature_families: research_plan.feature_fields.clone(),
                required_template_families: if research_plan
                    .search_policy_revision
                    .research_delta
                    .is_some()
                {
                    vec![
                        "parameterized_gp_atomic".to_string(),
                        "parameterized_gp_binary".to_string(),
                    ]
                } else {
                    vec![
                        "atomic_l2_microstructure".to_string(),
                        "named_composite_l2_microstructure".to_string(),
                    ]
                },
                falsification_tests: vec![
                    CexResearchFalsificationTestV1 {
                        test_id: "purged-predictive-gate".to_string(),
                        reject_when: "the governed purged walk-forward IC, RankIC, ICIR, or positive-fold thresholds fail".to_string(),
                    },
                    CexResearchFalsificationTestV1 {
                        test_id: "post-cost-capacity-gate".to_string(),
                        reject_when: "declared post-cost return, drawdown, trade-count, or top-five-depth capacity evidence fails".to_string(),
                    },
                ],
                source_evidence_ids: vec!["input-materialization-evidence".to_string()],
            }],
            inputs: CexResearchInputBindingsV1 {
                dataset: CexResearchContentRefV1 {
                    id: dataset.manifest_id.clone(),
                    content_sha256: dataset_sha256,
                },
                snapshot: CexResearchContentRefV1 {
                    id: format!("cex-replay-snapshot-{snapshot_sha256}"),
                    content_sha256: snapshot_sha256,
                },
                partition: CexResearchContentRefV1 {
                    id: format!("cex-replay-partition-{partition_sha256}"),
                    content_sha256: partition_sha256,
                },
                source: CexResearchContentRefV1 {
                    id: materialization.source_revision.clone(),
                    content_sha256: materialization.source_revision.clone(),
                },
                feature: CexResearchContentRefV1 {
                    id: feature_manifest.manifest_id.clone(),
                    content_sha256: feature_sha256.clone(),
                },
                materialization: CexResearchContentRefV1 {
                    id: materialization.mission_id.clone(),
                    content_sha256: materialization_sha256.clone(),
                },
            },
            policies: CexResearchPolicyBindingsV1 {
                gp: CexResearchContentRefV1 {
                    id: gp_policy.policy_id.clone(),
                    content_sha256: gp_policy_content_sha256.clone(),
                },
                screening: CexResearchContentRefV1 {
                    id: SCREENING_POLICY_ID.to_string(),
                    content_sha256: canonical_json_hash(
                        &alpha_domain::FormulaEvaluatorConfig::for_trials(
                            search.planned_gp_and_subset_trials()?,
                        )?,
                    )?,
                },
                baseline: CexResearchContentRefV1 {
                    id: baseline_policy.policy_id.clone(),
                    content_sha256: baseline_policy.content_hash()?,
                },
                supervised_decision: CexResearchContentRefV1 {
                    id: research_plan.search_policy_revision.revision_id.clone(),
                    content_sha256: supervised_decision_policy
                        .content_hash()
                        .map_err(anyhow::Error::msg)?,
                },
                subset_search: CexResearchContentRefV1 {
                    id: SUBSET_POLICY_ID.to_string(),
                    content_sha256: canonical_json_hash(&search)?,
                },
                weight: CexResearchContentRefV1 {
                    id: weight_policy.policy_id.clone(),
                    content_sha256: weight_policy.content_hash()?,
                },
                evaluation: CexResearchContentRefV1 {
                    id: EVALUATION_POLICY_ID.to_string(),
                    content_sha256: evaluation_protocol.content_hash()?,
                },
                replay: CexResearchContentRefV1 {
                    id: replay_policy.policy_id.clone(),
                    content_sha256: replay_policy.content_hash()?,
                },
                holdout: CexResearchContentRefV1 {
                    id: HOLDOUT_POLICY_ID.to_string(),
                    content_sha256: holdout_policy_content_sha256.clone(),
                },
            },
            evidence: vec![CexResearchEvidenceRefV1 {
                evidence_id: "input-materialization-evidence".to_string(),
                kind: CexResearchEvidenceKindV1::TrainingValidation,
                source_mission_id: materialization.mission_id.clone(),
                source_search_lineage_id: input_lineage_id,
                artifact_sha256: materialization_sha256.clone(),
                signature: None,
                holdout_id: None,
            }],
            feature_fields: research_plan.feature_fields.clone(),
            research_delta: research_plan
                .search_policy_revision
                .research_delta
                .clone(),
            mlp_training,
            search,
            evaluation_protocol,
            holdout: CexResearchHoldoutV1 {
                holdout_id,
                state: CexResearchHoldoutStateV1::Unopened,
            },
        },
        operational: CexResearchOperationalMetadataV1::default(),
    };
    mission.validate()?;
    crate::mission_campaign::representation::validate_rendered_binding(
        research_plan,
        &mission,
        materialization,
        multiple_testing_trials,
    )?;
    let mission_id = mission.semantic_id()?;
    Ok(RenderedCexMission {
        mission,
        mission_id,
    })
}

fn validate_input_sizes(feature: &Path, materialization: &Path) -> anyhow::Result<()> {
    if feature.metadata()?.len() > MAX_FEATURE_BYTES
        || materialization.metadata()?.len() > MAX_MATERIALIZATION_BYTES
    {
        bail!("source exceeds the allowed size");
    }
    Ok(())
}

#[cfg(test)]
fn import_feature_manifest(
    mission_id: &str,
    input: &Path,
    artifact_dir: &Path,
) -> anyhow::Result<FeatureDatasetManifest> {
    import_feature_dataset(mission_id.to_string(), input, artifact_dir)
        .map_err(anyhow::Error::msg)
        .with_context(|| format!("import feature dataset from {}", input.display()))
}

pub(crate) fn approved_validation(
    materialization: &Materialization,
) -> anyhow::Result<ValidationArgs> {
    Ok(ValidationArgs {
        initial_train_rows: INITIAL_TRAIN_ROWS,
        validation_rows: VALIDATION_ROWS,
        fold_count: FOLD_COUNT,
        purge_rows: PURGE_ROWS,
        embargo_rows: EMBARGO_ROWS,
        sealed_holdout_rows: HOLDOUT_ROWS,
        independent_selection_rows: Some(SELECTION_ROWS),
        calendar_binding_json: None,
        fee_bps: 2.0,
        rebate_bps: 0.0,
        funding_bps: 0.0,
        latency_bps: 0.5,
        slippage_bps: 0.0,
        cross_spread: true,
        position_notional_usd: 1_000.0,
        capacity_depth_levels: 5,
        max_book_depth_fraction: 0.05,
        label_horizon_buckets: materialization.label_horizon_buckets,
        observation_frequency_millis: materialization.bucket_ms,
    })
}

#[cfg(test)]
#[cfg_attr(all(test, not(feature = "scientific")), allow(dead_code))]
pub(crate) fn approved_evaluation_protocol(
    materialization: &Materialization,
) -> anyhow::Result<EvaluationProtocolV1> {
    approved_evaluation_protocol_for_horizon(materialization, None)
}

pub(crate) fn approved_evaluation_protocol_for_horizon(
    materialization: &Materialization,
    expected_horizon: Option<&CampaignLabelHorizonV1>,
) -> anyhow::Result<EvaluationProtocolV1> {
    let (labels, purge_rows, embargo_rows) = if let Some(horizon) = expected_horizon {
        horizon.validate().map_err(anyhow::Error::msg)?;
        if horizon.labels.horizon_buckets != materialization.label_horizon_buckets
            || horizon.labels.observation_frequency_millis != materialization.bucket_ms
        {
            bail!("typed Campaign label horizon does not match materialization");
        }
        (
            horizon.labels.clone(),
            horizon.purge_rows,
            horizon.embargo_rows,
        )
    } else {
        (
            EvaluationLabelSpecV1 {
                horizon_buckets: materialization.label_horizon_buckets,
                observation_frequency_millis: materialization.bucket_ms,
            },
            PURGE_ROWS,
            EMBARGO_ROWS,
        )
    };
    EvaluationProtocolV1::new(
        EvaluationWalkForwardV1 {
            initial_train_rows: INITIAL_TRAIN_ROWS,
            validation_rows: VALIDATION_ROWS,
            fold_count: FOLD_COUNT,
            purge_rows,
            embargo_rows,
            sealed_holdout_rows: HOLDOUT_ROWS,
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
        labels,
    )
    .and_then(|protocol| protocol.with_independent_selection(SELECTION_ROWS))
    .map_err(anyhow::Error::new)
}

pub(crate) fn approved_evaluation_protocol_for_plan(
    materialization: &Materialization,
    plan: &CexCampaignResearchPlanV1,
) -> anyhow::Result<EvaluationProtocolV1> {
    let protocol =
        approved_evaluation_protocol_for_horizon(materialization, plan.label_horizon.as_ref())?;
    let Some(calendar) = &plan.calendar else {
        validate_holding_fold_capacity(&protocol, plan.holding.as_ref())?;
        return Ok(protocol);
    };
    let receipt = plan
        .development_precheck
        .as_ref()
        .context("calendar Campaign requires its pre-freeze development report")?;
    let binding = receipt.binding()?;
    let expected = binding.bind(protocol)?;
    validate_holding_fold_capacity(&expected, plan.holding.as_ref())?;
    if &binding.calendar != calendar
        || binding.total_rows != materialization.rows
        || expected != receipt.protocol
        || receipt.decision_policy_sha256
            != plan
                .decision_policy_for_market(rendered_research_market(materialization)?)?
                .content_hash()
                .map_err(anyhow::Error::msg)?
    {
        bail!("calendar protocol differs from the prechecked data, costs or holding policy");
    }
    Ok(expected)
}

fn validate_holding_fold_capacity(
    protocol: &EvaluationProtocolV1,
    holding: Option<&hft_research_manifest::model::HorizonHoldingPolicyV1>,
) -> anyhow::Result<()> {
    let Some(holding) = holding else {
        return Ok(());
    };
    let expected_millis = protocol
        .labels
        .observation_frequency_millis
        .checked_mul(u64::try_from(protocol.labels.horizon_buckets)?)
        .context("holding horizon milliseconds overflowed")?;
    if holding.horizon_millis != expected_millis {
        bail!("holding horizon must equal the bound prediction horizon");
    }
    let min_trades = alpha_domain::FormulaEvaluatorConfig::default().min_trades;
    let min_rows = alpha_domain::campaign_horizon::minimum_holding_fold_rows(
        protocol.labels.horizon_buckets,
        min_trades,
    )
    .map_err(anyhow::Error::msg)?;
    if protocol.walk_forward.validation_rows < min_rows
        || protocol
            .selection
            .as_ref()
            .is_some_and(|selection| selection.rows < min_rows)
        || protocol.walk_forward.sealed_holdout_rows < min_rows
    {
        bail!(
            "hold-to-horizon {}s requires at least {min_rows} contiguous rows per validation, selection, and sealed fold to reach frozen min_trades ({min_trades})",
            protocol.labels.horizon_buckets
        );
    }
    Ok(())
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn validate_render_materialization_scope(
    materialization: &Materialization,
) -> anyhow::Result<()> {
    validate_render_materialization_scope_for_horizon(materialization, None, None)?;
    Ok(())
}

pub(crate) fn validate_render_materialization_scope_for_horizon(
    materialization: &Materialization,
    expected_horizon: Option<&CampaignLabelHorizonV1>,
    calendar: Option<&alpha_domain::EvaluationCalendarBindingV1>,
) -> anyhow::Result<()> {
    validate_render_instrument_scope(&materialization.market, &materialization.symbol)?;
    if materialization.bucket_ms != 1_000 || materialization.top_depth != 5 {
        bail!("approved Binance research requires 1s/top5 materialization");
    }
    if let Some(horizon) = expected_horizon {
        horizon.validate().map_err(anyhow::Error::msg)?;
        if horizon.labels.horizon_buckets != materialization.label_horizon_buckets
            || horizon.labels.observation_frequency_millis != materialization.bucket_ms
        {
            bail!("typed Campaign label horizon does not match materialization");
        }
    } else if materialization.label_horizon_buckets != 5 {
        bail!("noncanonical prediction horizons require a matching typed Campaign label horizon");
    }
    let minimum_rows = calendar
        .map(|binding| binding.total_rows)
        .or(expected_horizon.map(minimum_rows_for_horizon).transpose()?)
        .unwrap_or(MIN_ROWS);
    if materialization.rows < minimum_rows {
        bail!("approved Mission render requires at least {minimum_rows} point-in-time rows");
    }
    Ok(())
}

pub(crate) fn validate_render_instrument_scope(market: &str, symbol: &str) -> anyhow::Result<()> {
    if !matches!(
        (market, symbol),
        ("usdm", "BTCUSDT" | "SOLUSDT" | "BNBUSDT") | ("spot", "BTCUSDT")
    ) {
        bail!("approved Binance research instruments are USD-M BTCUSDT/SOLUSDT/BNBUSDT or Spot BTCUSDT");
    }
    Ok(())
}

fn rendered_research_market(
    materialization: &Materialization,
) -> anyhow::Result<CexResearchMarketV1> {
    match materialization.market.as_str() {
        "spot" => Ok(CexResearchMarketV1::Spot),
        "usdm" => Ok(CexResearchMarketV1::Usdm),
        other => bail!("unsupported CEX materialization market: {other}"),
    }
}

fn minimum_rows_for_horizon(horizon: &CampaignLabelHorizonV1) -> anyhow::Result<usize> {
    campaign_minimum_rows(horizon.purge_rows, horizon.embargo_rows).map_err(anyhow::Error::msg)
}

fn ensure_materialization_scope(
    materialization: &Materialization,
    manifest: &FeatureDatasetManifest,
    feature_sha256: &str,
    expected_horizon: Option<&CampaignLabelHorizonV1>,
    calendar: Option<&alpha_domain::EvaluationCalendarBindingV1>,
    required_feature_fields: &[String],
) -> anyhow::Result<()> {
    validate_render_materialization_scope_for_horizon(materialization, expected_horizon, calendar)?;
    let minimum_rows = calendar
        .map(|binding| binding.total_rows)
        .or(expected_horizon.map(minimum_rows_for_horizon).transpose()?)
        .unwrap_or(MIN_ROWS);
    if manifest.rows < minimum_rows {
        bail!("approved Mission render requires at least {minimum_rows} point-in-time rows");
    }
    if materialization.rows != manifest.rows {
        bail!("materialization evidence row count does not match the feature artifact");
    }
    if materialization.series_count != manifest.series_count {
        bail!("materialization evidence series count does not match the feature artifact");
    }
    if materialization.artifact_sha256 != feature_sha256
        || materialization.snapshot.feature_artifact_sha256 != feature_sha256
    {
        bail!("materialization evidence does not bind the supplied feature artifact");
    }
    if manifest.manifest_id != format!("dataset-{feature_sha256}")
        || manifest.artifact_sha256 != feature_sha256
    {
        bail!("feature manifest does not bind the supplied feature artifact");
    }
    for field in required_feature_fields
        .iter()
        .map(String::as_str)
        .chain(["mid_price"])
    {
        if !manifest.feature_names.iter().any(|name| name == field) {
            bail!("approved Mission render requires feature field {field}");
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use chrono::{Duration as ChronoDuration, Utc};
    use hft_cex_research_input::feature_matrix::{DataModality, PointInTimeFeatureRow};
    use sha2::{Digest, Sha256};
    use std::{
        collections::{BTreeMap, BTreeSet},
        path::PathBuf,
    };

    fn default_trials() -> usize {
        CexCampaignResearchPlanV1::canonical()
            .max_candidates()
            .unwrap()
            * 2
    }

    #[test]
    fn calendar_precheck_binds_actual_clocks_and_reuses_verified_snapshot() {
        for (horizon, develop_hours, val_hours, total_hours) in [
            (5usize, 4i64, 2i64, 8i64),
            (10, 4, 2, 8),
            (30, 4, 2, 8),
            (60, 4, 2, 8),
            (180, 6, 3, 12),
            (300, 9, 4, 18),
        ] {
            let develop_rows = usize::try_from(develop_hours * 3_600).unwrap();
            let validation_end_rows = usize::try_from((develop_hours + val_hours) * 3_600).unwrap();
            let count = usize::try_from(total_hours * 3_600).unwrap() - horizon;
            let fixture = Fixture::with_scope(count, None, "usdm", "BTCUSDT", horizon);
            let mut inputs =
                PreparedCexInputs::load(&fixture.feature_path, &fixture.materialization_path, true)
                    .unwrap();
            let start = inputs.feature_rows.as_ref().unwrap()[0].available_time;
            let mut plan = CexCampaignResearchPlanV1::canonical();
            plan.supervised_model_scope = alpha_domain::CexSupervisedModelScopeV1::RidgeOnly;
            plan.holding = Some(hft_research_manifest::model::HorizonHoldingPolicyV1 {
                horizon_millis: horizon as u64 * 1000,
            });
            plan.label_horizon =
                Some(CampaignLabelHorizonV1::registered_1hz_seconds(horizon).unwrap());
            plan.comparison_family_trials = Some(138);
            plan.calendar = Some(alpha_domain::EvaluationCalendarV1 {
                start,
                develop_end: start + ChronoDuration::hours(develop_hours),
                validation_end: start + ChronoDuration::hours(develop_hours + val_hours),
                end: start + ChronoDuration::hours(total_hours),
            });
            for bound in [None, Some(46), Some(137), Some(139)] {
                let mut invalid = plan.clone();
                invalid.comparison_family_trials = bound;
                assert!(invalid.validate().is_err());
            }
            for (h, purge, embargo) in [
                (90, 180, 90),
                (600, 1200, 600),
                (5, 5, 5),
                (10, 20, 5),
                (30, 60, 31),
                (60, 60, 60),
                (180, 360, 179),
                (300, 599, 300),
            ] {
                let mut invalid = plan.clone();
                invalid.label_horizon =
                    Some(CampaignLabelHorizonV1::new(h, 1000, purge, embargo).unwrap());
                invalid.holding.as_mut().unwrap().horizon_millis = h as u64 * 1000;
                assert!(invalid.validate().is_err());
            }
            assert!(render_prepared_cex_bundle(&inputs, &plan, 7, 138)
                .unwrap_err()
                .to_string()
                .contains("precheck"));
            let receipt = inputs.development_precheck(&plan).unwrap();
            assert_eq!(receipt.report.observations, develop_rows - horizon);
            assert_eq!(receipt.report.excluded_unmatured_labels, horizon);
            assert_eq!(receipt.report.median_spread_bps, Some(1.2));
            assert_eq!(receipt.report.entry_cost_median_bps, Some(6.2));
            assert_eq!(receipt.report.observations_above_cost, 0);
            assert!(!receipt.report.cancels_experiment);
            let original = alpha_engine::evaluation::prepare_dataset(
                inputs.feature_rows.as_ref().unwrap().clone(),
                &receipt.protocol,
            )
            .unwrap();
            // Only withheld values change. Neither precheck nor search context
            // can depend on them, even though integrity admission checks all bytes.
            for row in inputs
                .feature_rows
                .as_mut()
                .unwrap()
                .iter_mut()
                .skip(develop_rows)
            {
                row.label = 9_999.0;
            }
            assert_eq!(inputs.development_precheck(&plan).unwrap(), receipt);
            let poisoned = alpha_engine::evaluation::prepare_dataset(
                inputs.feature_rows.as_ref().unwrap().clone(),
                &receipt.protocol,
            )
            .unwrap();
            assert_eq!(
                original.engine_context().rows(),
                poisoned.engine_context().rows()
            );
            assert_eq!(
                alpha_engine::label_precheck::dataset_label_space_precheck(
                    &poisoned,
                    &plan
                        .decision_policy_for_market(CexResearchMarketV1::Usdm)
                        .unwrap()
                )
                .unwrap(),
                receipt.report
            );
            plan.development_precheck = Some(receipt);
            let rendered = render_prepared_cex_bundle(&inputs, &plan, 7, 138).unwrap();
            let protocol = &rendered.mission.spec.evaluation_protocol;
            let parts = protocol.row_partitions(count).unwrap();
            assert_eq!(parts.selection.as_ref().unwrap().start, develop_rows);
            assert_eq!(parts.sealed_holdout.start, validation_end_rows);
            let round_trip = ValidationArgs::from_protocol(protocol)
                .evaluation_protocol(&protocol.labels)
                .unwrap();
            assert_eq!(&round_trip, protocol);
            let metadata = inputs.metadata().unwrap();
            std::fs::remove_file(&fixture.feature_path).unwrap();
            std::fs::remove_file(&fixture.materialization_path).unwrap();
            let restored = PreparedCexInputs::restore_metadata(
                metadata,
                inputs.feature_sha256(),
                inputs.materialization_sha256(),
            )
            .unwrap();
            assert_eq!(
                render_prepared_cex_bundle(&restored, &plan, 7, 138)
                    .unwrap()
                    .mission,
                rendered.mission
            );
            plan.development_precheck
                .as_mut()
                .unwrap()
                .report
                .absolute_p95_bps = Some(9_999.0);
            assert!(render_prepared_cex_bundle(&restored, &plan, 7, 138).is_err());
        }
    }

    #[test]
    fn longer_holding_horizons_fail_closed_when_fold_cannot_fit_frozen_min_trades() {
        // 8h calendar window (4h develop -> 2,190 / 2,050 validation rows) cannot
        // fit 15 non-overlapping 180s (2,715 rows) or 300s (4,515 rows) episodes.
        for horizon in [180usize, 300] {
            let count = 28_800 - horizon;
            let fixture = Fixture::with_scope(count, None, "usdm", "BTCUSDT", horizon);
            let inputs =
                PreparedCexInputs::load(&fixture.feature_path, &fixture.materialization_path, true)
                    .unwrap();
            let start = inputs.feature_rows.as_ref().unwrap()[0].available_time;
            let mut plan = CexCampaignResearchPlanV1::canonical();
            plan.supervised_model_scope = alpha_domain::CexSupervisedModelScopeV1::RidgeOnly;
            plan.holding = Some(hft_research_manifest::model::HorizonHoldingPolicyV1 {
                horizon_millis: horizon as u64 * 1000,
            });
            plan.label_horizon =
                Some(CampaignLabelHorizonV1::registered_1hz_seconds(horizon).unwrap());
            plan.comparison_family_trials = Some(138);
            plan.calendar = Some(alpha_domain::EvaluationCalendarV1 {
                start,
                develop_end: start + ChronoDuration::hours(4),
                validation_end: start + ChronoDuration::hours(6),
                end: start + ChronoDuration::hours(8),
            });
            assert!(inputs
                .development_precheck(&plan)
                .unwrap_err()
                .to_string()
                .contains("min_trades"));
        }

        // Non-calendar 300s with hold-to-horizon also fails closed because
        // fixed VALIDATION_ROWS (3,600) < 4,515; without holding it renders cleanly.
        let horizon = CampaignLabelHorizonV1::registered_1hz_seconds(300).unwrap();
        let fixture = Fixture::with_scope(
            minimum_rows_for_horizon(&horizon).unwrap(),
            None,
            "usdm",
            "BTCUSDT",
            300,
        );
        let mut plan = CexCampaignResearchPlanV1::canonical();
        plan.label_horizon = Some(horizon);
        plan.holding = Some(hft_research_manifest::model::HorizonHoldingPolicyV1 {
            horizon_millis: 300_000,
        });
        assert!(render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &plan,
            7,
            default_trials(),
        )
        .unwrap_err()
        .to_string()
        .contains("min_trades"));
        plan.holding = None;
        assert!(render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &plan,
            7,
            default_trials(),
        )
        .is_ok());
    }

    fn calendar_ready_plan(mut plan: CexCampaignResearchPlanV1) -> CexCampaignResearchPlanV1 {
        let start = chrono::DateTime::<Utc>::from_timestamp(1_789_552_800, 0).unwrap();
        plan.supervised_model_scope = alpha_domain::CexSupervisedModelScopeV1::RidgeOnly;
        plan.holding = Some(hft_research_manifest::model::HorizonHoldingPolicyV1 {
            horizon_millis: 5_000,
        });
        plan.label_horizon = Some(CampaignLabelHorizonV1::new(5, 1000, 10, 5).unwrap());
        plan.comparison_family_trials = Some(138);
        plan.calendar = Some(alpha_domain::EvaluationCalendarV1 {
            start,
            develop_end: start + ChronoDuration::hours(4),
            validation_end: start + ChronoDuration::hours(6),
            end: start + ChronoDuration::hours(8),
        });
        plan
    }

    fn bind_rewritten_features(fixture: &Fixture, rows: &[PointInTimeFeatureRow]) {
        rewrite_feature_rows(&fixture.feature_path, rows);
        let feature_sha256 = hex::encode(Sha256::digest(
            std::fs::read(&fixture.feature_path).unwrap(),
        ));
        let mut materialization: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&fixture.materialization_path).unwrap()).unwrap();
        materialization["artifact_sha256"] = serde_json::json!(feature_sha256.clone());
        materialization["snapshot"]["feature_artifact_sha256"] = serde_json::json!(feature_sha256);
        let snapshot: hft_research_manifest::CexReplaySnapshotV5 =
            serde_json::from_value(materialization["snapshot"].clone()).unwrap();
        materialization["snapshot_sha256"] = serde_json::json!(snapshot.sha256());
        std::fs::write(
            &fixture.materialization_path,
            serde_json::to_vec_pretty(&materialization).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn calendar_h1_still_rejects_drifted_snapshot_family() {
        let plan = calendar_ready_plan(CexCampaignResearchPlanV1::canonical());
        plan.validate().unwrap();
        assert_eq!(plan.max_candidates().unwrap(), 22);

        let mut dropped = plan.clone();
        dropped.feature_fields.retain(|field| field != "spread_bps");
        assert!(dropped.validate().is_err());

        let mut tenth = plan.clone();
        tenth
            .feature_fields
            .push(CEX_RESEARCH_CONT_OFI_LAG60S_FIELD.to_string());
        tenth.feature_fields.sort();
        assert_eq!(tenth.feature_fields.len(), 10);
        assert!(tenth.validate().is_err());

        let mut ofi_top5 = plan;
        ofi_top5.feature_fields = ofi_top5
            .feature_fields
            .into_iter()
            .map(|field| {
                if field == "spread_bps" {
                    "ofi_top5".to_string()
                } else {
                    field
                }
            })
            .collect();
        ofi_top5.feature_fields.sort();
        assert!(ofi_top5.validate().is_err());
    }

    #[test]
    fn calendar_h2_accepts_lagged_cont_ofi_replacement_family() {
        let plan = calendar_ready_plan(CexCampaignResearchPlanV1::h2());
        plan.validate().unwrap();
        assert_eq!(plan.feature_fields, lagged_cont_ofi_feature_fields());
        assert_eq!(plan.max_candidates().unwrap(), 22);
        assert!(!plan
            .feature_fields
            .iter()
            .any(|field| field == CEX_RESEARCH_AGGREGATE_TRADE_FLOW_IMBALANCE_FIELD));
        assert!(!plan.feature_fields.iter().any(|field| field == "ofi_top5"));

        let mut mixed = plan.clone();
        mixed.feature_fields = allowed_research_feature_fields();
        assert_eq!(mixed.feature_fields.len(), 10);
        assert!(mixed.validate().is_err());

        let mut ofi_top5 = plan.clone();
        ofi_top5.feature_fields = ofi_top5
            .feature_fields
            .into_iter()
            .map(|field| {
                if field == CEX_RESEARCH_CONT_OFI_LAG60S_FIELD {
                    "ofi_top5".to_string()
                } else {
                    field
                }
            })
            .collect();
        ofi_top5.feature_fields.sort();
        assert!(ofi_top5.validate().is_err());

        let mut windows = plan;
        windows.search_policy_revision.research_delta = Some(CexResearchDeltaConfigV1 {
            feature_fields: lagged_cont_ofi_feature_fields(),
            operators: vec![
                FactorOperator::Add,
                FactorOperator::Delta,
                FactorOperator::Mul,
                FactorOperator::Sub,
                FactorOperator::ZScore,
            ],
            windows: vec![5, 20],
            ridge_l2: 1.0e-6,
            cart_max_depth: 3,
            cart_min_leaf: 5,
        });
        assert!(windows.validate().is_err());
    }

    #[test]
    fn h2_render_requires_lagged_cont_ofi_and_keeps_twenty_two_gp_templates() {
        let fixture = Fixture::new(MIN_ROWS);
        let plan = CexCampaignResearchPlanV1::h2();
        let missing = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &plan,
            7,
            plan.max_candidates().unwrap() * 2,
        )
        .unwrap_err();
        assert!(missing
            .to_string()
            .contains("approved Mission render requires feature field cont_ofi_lag60s"));

        let mut rows = read_feature_rows(&fixture.feature_path);
        for row in &mut rows {
            row.features
                .insert(CEX_RESEARCH_CONT_OFI_LAG60S_FIELD.to_string(), 1.5);
        }
        bind_rewritten_features(&fixture, &rows);
        let rendered = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &plan,
            7,
            plan.max_candidates().unwrap() * 2,
        )
        .unwrap();
        assert_eq!(
            rendered.mission.spec.feature_fields,
            lagged_cont_ofi_feature_fields()
        );
        assert_eq!(rendered.mission.spec.search.budget.max_candidates, 22);
        let expected_gp = CexGpPolicyV1::controlled_dynamic_v4(
            rendered.mission.spec.policies.gp.id.clone(),
            rendered.mission.spec.feature_fields.clone(),
            rendered.mission.spec.search.seed,
            &rendered.mission.spec.search.budget,
        )
        .unwrap();
        expected_gp
            .validate_binding(&rendered.mission.spec.policies.gp)
            .unwrap();
        assert!(expected_gp
            .admitted_fields
            .iter()
            .any(|field| field == CEX_RESEARCH_CONT_OFI_LAG60S_FIELD));
        assert!(!expected_gp
            .admitted_fields
            .iter()
            .any(|field| { field == CEX_RESEARCH_AGGREGATE_TRADE_FLOW_IMBALANCE_FIELD }));
    }

    #[test]
    fn prepared_inputs_render_multiple_treatments_without_reading_files_again() {
        let fixture = Fixture::new(MIN_ROWS);
        let inputs =
            PreparedCexInputs::load(&fixture.feature_path, &fixture.materialization_path, false)
                .unwrap();
        let plan = CexCampaignResearchPlanV1::canonical();
        let first = render_prepared_cex_bundle(&inputs, &plan, 7, default_trials()).unwrap();
        // Remove both source files and the importer's local copy. The admitted
        // snapshot must suffice; no filesystem cache marker is being trusted.
        std::fs::remove_file(&fixture.feature_path).unwrap();
        std::fs::remove_file(&fixture.materialization_path).unwrap();
        std::fs::remove_file(&inputs.feature_manifest.artifact_path).unwrap();
        for seed in [7, 11, 17] {
            let rendered =
                render_prepared_cex_bundle(&inputs, &plan, seed, default_trials()).unwrap();
            if seed == 7 {
                assert_eq!(rendered.mission_id, first.mission_id);
            } else {
                assert_ne!(rendered.mission_id, first.mission_id);
            }
        }
        let mut invalid = plan;
        invalid.comparison_family_trials = Some(default_trials() * 3);
        let compared = render_prepared_cex_bundle(&inputs, &invalid, 7, default_trials()).unwrap();
        assert_eq!(
            compared.mission.spec.search.multiple_testing_trials,
            default_trials() * 3
        );
        let scoring = crate::mission_runner::bound_baseline_policy(&compared.mission).unwrap();
        assert_eq!(
            scoring.evaluator_config.multiple_testing_trials,
            default_trials() * 3
        );
        let mut request = crate::mission_campaign::valid_request_for_tests();
        request.research_plan = invalid.clone();
        crate::mission_campaign::validate_terminal_mission_revision_binding(
            &compared.mission,
            &request,
        )
        .unwrap();
        let mut undercounted = compared.mission.clone();
        undercounted.spec.policies.baseline.content_sha256 =
            CexBaselinePolicyV1::controlled_v1(BASELINE_POLICY_ID)
                .unwrap()
                .content_hash()
                .unwrap();
        assert!(
            crate::mission_campaign::validate_terminal_mission_revision_binding(
                &undercounted,
                &request
            )
            .is_err()
        );
        invalid.comparison_family_trials = Some(default_trials() - 1);
        assert!(render_prepared_cex_bundle(&inputs, &invalid, 7, default_trials()).is_err());
        invalid.feature_fields.clear();
        assert!(render_prepared_cex_bundle(&inputs, &invalid, 7, default_trials()).is_err());
        assert!(PreparedCexInputs::load(
            &fixture.feature_path,
            &fixture.materialization_path,
            false
        )
        .is_err());
    }

    #[test]
    fn mlp_training_profiles_bind_missions_without_changing_factor_search() {
        use alpha_domain::mlp_training::{CexMlpInitializationV1, CexMlpTrainingPlanV1};
        use hft_research_manifest::mlp_training::MlpTargetScaleV1;
        let fixture = Fixture::new(MIN_ROWS);
        let control_plan = CexCampaignResearchPlanV1::canonical();
        let control = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &control_plan,
            7,
            default_trials(),
        )
        .unwrap();
        let folds = control
            .mission
            .spec
            .evaluation_protocol
            .walk_forward
            .fold_count;
        let initialization = CexMlpInitializationV1 {
            fold_seeds: (0..folds).map(|i| 100 + i as u64).collect(),
            expected_factor_ids: vec!["frozen-factor-1".into()],
            expected_factor_columns_sha256: "a".repeat(64),
        };
        let mut plan = control_plan.clone();
        plan.mlp_training = Some(CexMlpTrainingPlanV1 {
            schema_version: "cex-mlp-training-plan-v1".into(),
            updates: 64,
            target_scale: MlpTargetScaleV1::TrainStandardized,
            optimization: None,
            initializations: BTreeMap::from([(7, initialization)]),
        });
        let rendered = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &plan,
            7,
            default_trials(),
        )
        .unwrap();
        assert_ne!(
            control_plan.content_hash().unwrap(),
            plan.content_hash().unwrap()
        );
        assert_ne!(control.mission_id, rendered.mission_id);
        assert_ne!(
            control.mission.spec.policies.baseline,
            rendered.mission.spec.policies.baseline
        );
        assert_eq!(
            control.mission.spec.policies.gp,
            rendered.mission.spec.policies.gp
        );
        assert_eq!(
            control.mission.spec.search_lineage_id,
            rendered.mission.spec.search_lineage_id
        );
        assert_eq!(control.mission.spec.search, rendered.mission.spec.search);
        assert_eq!(control.mission.spec.inputs, rendered.mission.spec.inputs);
        assert_eq!(
            plan.max_candidates().unwrap(),
            control_plan.max_candidates().unwrap()
        );
        assert_eq!(
            rendered.mission.spec.mlp_training,
            Some(plan.mlp_training.as_ref().unwrap().resolve(7).unwrap())
        );
        // Longer guarded recipes change only the bound baseline/Mission identity.
        for rate in [0.0003, 0.001, 0.003] {
            for updates in [4096, 8192] {
                let mut long = plan.clone();
                let training = long.mlp_training.as_mut().unwrap();
                training.updates = updates;
                training.optimization = Some(alpha_domain::mlp_training::CexMlpOptimizationV1 {
                    learning_rate: rate,
                    controls:
                        hft_research_manifest::mlp_training::MlpOptimizationControlsV1::default(),
                });
                let guarded = render_cex_bundle(
                    &fixture.feature_path,
                    &fixture.materialization_path,
                    &long,
                    7,
                    default_trials(),
                )
                .unwrap();
                assert_ne!(guarded.mission_id, rendered.mission_id);
                assert_eq!(guarded.mission.spec.search, rendered.mission.spec.search);
                assert_eq!(
                    guarded.mission.spec.search_lineage_id,
                    rendered.mission.spec.search_lineage_id
                );
                assert_eq!(guarded.mission.spec.inputs, rendered.mission.spec.inputs);
                assert_eq!(
                    guarded
                        .mission
                        .spec
                        .mlp_training
                        .as_ref()
                        .unwrap()
                        .learning_rate(),
                    rate
                );
                assert_eq!(
                    long.max_candidates().unwrap(),
                    plan.max_candidates().unwrap()
                );
            }
        }
        let mut request = crate::mission_campaign::valid_request_for_tests();
        request.research_plan = plan.clone();
        crate::mission_campaign::validate_terminal_mission_revision_binding(
            &rendered.mission,
            &request,
        )
        .unwrap();
        let mut stripped = rendered.mission.clone();
        stripped.spec.mlp_training = None;
        assert!(
            crate::mission_campaign::validate_terminal_mission_revision_binding(
                &stripped, &request
            )
            .unwrap_err()
            .to_string()
            .contains("MLP profile")
        );
        let mut forged = rendered.mission.clone();
        forged.spec.mlp_training.as_mut().unwrap().updates = 8;
        let rebound = CexBaselinePolicyV1::controlled_v1(forged.spec.policies.baseline.id.clone())
            .unwrap()
            .with_mlp_training(forged.spec.mlp_training.clone())
            .unwrap();
        forged.spec.policies.baseline.content_sha256 = rebound.content_hash().unwrap();
        forged.validate().unwrap();
        assert!(
            crate::mission_campaign::validate_terminal_mission_revision_binding(&forged, &request)
                .unwrap_err()
                .to_string()
                .contains("MLP profile")
        );
        assert!(render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &plan,
            11,
            default_trials()
        )
        .unwrap_err()
        .to_string()
        .contains("Campaign seed"));
        plan.mlp_training.as_mut().unwrap().updates = 512;
        assert!(plan.validate().is_err());
        let mut policy = rebound;
        policy.mlp_training = None;
        assert!(policy.validate().is_err());
    }

    #[test]
    fn cloud_renderer_builds_an_l2_factor_plan_v5_mission() {
        let fixture = Fixture::new(MIN_ROWS);
        let rendered = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &CexCampaignResearchPlanV1::canonical(),
            7,
            default_trials(),
        )
        .unwrap();
        let mission = rendered.mission;
        assert_eq!(MIN_ROWS, 25_245);
        assert_eq!(mission.spec.instrument.market, CexResearchMarketV1::Usdm);
        assert_eq!(
            mission.spec.policies.supervised_decision.content_sha256,
            CexCampaignPositionPolicyV1::CostAware
                .decision_policy()
                .content_hash()
                .unwrap()
        );
        let partitions = mission
            .spec
            .evaluation_protocol
            .row_partitions(MIN_ROWS)
            .unwrap();
        assert_eq!(partitions.search.end, 18_025);
        assert_eq!(partitions.selection, Some(18_035..21_635));
        assert_eq!(partitions.sealed_holdout, 21_645..25_245);
        let reconstructed = ValidationArgs::from_protocol(&mission.spec.evaluation_protocol)
            .evaluation_protocol(&mission.spec.evaluation_protocol.labels)
            .unwrap();
        assert_eq!(reconstructed, mission.spec.evaluation_protocol);
        assert_eq!(mission.spec.search.budget.max_candidates, 22);
        assert_eq!(
            mission.spec.search.planned_gp_and_subset_trials().unwrap(),
            44
        );
        assert_eq!(mission.spec.search.budget.max_expansions, MAX_EXPANSIONS);
        assert_eq!(
            mission.spec.evaluation_protocol.walk_forward,
            EvaluationWalkForwardV1 {
                initial_train_rows: INITIAL_TRAIN_ROWS,
                validation_rows: VALIDATION_ROWS,
                fold_count: FOLD_COUNT,
                purge_rows: PURGE_ROWS,
                embargo_rows: EMBARGO_ROWS,
                sealed_holdout_rows: HOLDOUT_ROWS,
            }
        );
        assert_eq!(mission.spec.evaluation_protocol.costs.fee_bps, 2.0);
        assert_eq!(mission.spec.evaluation_protocol.costs.funding_bps, 0.0);
        assert_eq!(
            mission.spec.evaluation_protocol.costs.position_notional_usd,
            1_000.0
        );
        assert_eq!(
            mission.spec.evaluation_protocol.costs.capacity_depth_levels,
            5
        );
        assert_eq!(
            mission
                .spec
                .evaluation_protocol
                .costs
                .max_book_depth_fraction,
            0.05
        );
        assert!(mission.spec.evaluation_protocol.costs.cross_spread);
        assert_eq!(
            mission.spec.feature_fields,
            FEATURE_FIELDS.map(str::to_string)
        );
        assert_eq!(
            mission.spec.hypotheses[0].hypothesis_id,
            STABLE_HYPOTHESIS_ID
        );
        assert_eq!(
            mission.spec.hypotheses[0].required_template_families,
            vec![
                "atomic_l2_microstructure".to_string(),
                "named_composite_l2_microstructure".to_string(),
            ]
        );
        assert_eq!(mission.spec.policies.gp.id, GP_POLICY_ID);
        let expected_gp = CexGpPolicyV1::controlled_dynamic_v4(
            mission.spec.policies.gp.id.clone(),
            mission.spec.feature_fields.clone(),
            mission.spec.search.seed,
            &mission.spec.search.budget,
        )
        .unwrap();
        expected_gp
            .validate_binding(&mission.spec.policies.gp)
            .unwrap();
        assert!(mission.spec.search_lineage_id.starts_with(STABLE_VERSION));
    }

    #[test]
    fn holding_policy_binds_rendered_and_terminal_mission_without_changing_costs() {
        let fixture = Fixture::canonical();
        let plain = CexCampaignResearchPlanV1::canonical();
        let original = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &plain,
            7,
            default_trials(),
        )
        .unwrap();
        let mut plan = plain.clone();
        plan.holding = Some(hft_research_manifest::model::HorizonHoldingPolicyV1 {
            horizon_millis: 5000,
        });
        let held = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &plan,
            7,
            default_trials(),
        )
        .unwrap();
        assert_eq!(
            original.mission.spec.evaluation_protocol,
            held.mission.spec.evaluation_protocol
        );
        assert_ne!(
            original.mission.spec.policies.supervised_decision,
            held.mission.spec.policies.supervised_decision
        );
        assert_eq!(
            crate::mission_runner::bound_supervised_decision_policy(&held.mission)
                .unwrap()
                .holding,
            plan.holding
        );
        plan.supervised_model_scope = alpha_domain::CexSupervisedModelScopeV1::RidgeOnly;
        plan.comparison_family_trials = Some(default_trials() * 3);
        let ridge = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &plan,
            7,
            default_trials(),
        )
        .unwrap();
        let policy = crate::mission_runner::bound_baseline_policy(&ridge.mission).unwrap();
        assert_eq!(
            policy.model_scope,
            alpha_domain::CexSupervisedModelScopeV1::RidgeOnly
        );
        assert_eq!(
            policy.evaluator_config.multiple_testing_trials,
            default_trials() * 3
        );
        let mut ridge_request = crate::mission_campaign::valid_request_for_tests();
        ridge_request.research_plan = plan.clone();
        crate::mission_campaign::validate_terminal_mission_revision_binding(
            &ridge.mission,
            &ridge_request,
        )
        .unwrap();
        assert!(
            crate::mission_campaign::validate_terminal_mission_revision_binding(
                &held.mission,
                &ridge_request
            )
            .is_err()
        );
        plan.supervised_model_scope = alpha_domain::CexSupervisedModelScopeV1::default();
        plan.comparison_family_trials = None;
        let mut request = crate::mission_campaign::valid_request_for_tests();
        request.research_plan = plan.clone();
        crate::mission_campaign::validate_terminal_mission_revision_binding(
            &held.mission,
            &request,
        )
        .unwrap();
        assert!(
            crate::mission_campaign::validate_terminal_mission_revision_binding(
                &original.mission,
                &request
            )
            .is_err()
        );
        plan.holding.as_mut().unwrap().horizon_millis = 30000;
        assert!(render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &plan,
            7,
            default_trials()
        )
        .unwrap_err()
        .to_string()
        .contains("holding horizon"));
    }

    #[test]
    fn follow_up_plan_binds_one_registered_position_policy_revision() {
        let fixture = Fixture::new(MIN_ROWS);
        let canonical = CexCampaignResearchPlanV1::canonical();
        let parent = CexCampaignResearchParentV1 {
            campaign_id: format!("cex-campaign-{}", "1".repeat(32)),
            request_sha256: "2".repeat(64),
            campaign_result_sha256: "3".repeat(64),
        };
        let search_policy_revision = CexCampaignSearchPolicyRevisionV1::new_typed(
            Some(canonical.search_policy_revision.revision_id.clone()),
            CexCampaignPositionPolicyV1::PredictionIdentity,
            CexCampaignResearchDeltaV1::canonical(),
        )
        .unwrap();
        let learning_directive = CexCampaignLearningDirectiveV1::new(
            &parent,
            CexCampaignFailureClassV1::NoTradesAfterCosts,
            canonical.search_policy_revision.revision_id.clone(),
            search_policy_revision.revision_id.clone(),
        )
        .unwrap();
        let plan = CexCampaignResearchPlanV1 {
            calendar: None,
            development_precheck: None,
            supervised_model_scope: alpha_domain::CexSupervisedModelScopeV1::default(),
            holding: None,
            comparison_family_trials: None,
            schema_version: RESEARCH_PLAN_SCHEMA_V2.to_string(),
            generation: 1,
            objective: "Test one bounded follow-up".to_string(),
            hypothesis: "Cost-filtered predictions should be tested through one registered mapping"
                .to_string(),
            focus_field: canonical.focus_field,
            feature_fields: canonical.feature_fields,
            label_horizon: None,
            mlp_training: None,
            search_policy_revision,
            attempted_search_policy_revision_ids: vec![
                canonical.search_policy_revision.revision_id.clone(),
                learning_directive.search_policy_revision_id.clone(),
            ],
            allowed_search_policy_revisions: canonical.allowed_search_policy_revisions,
            parent_evidence_signature: Some(
                CexCampaignResearchEvidenceSignatureV2::new(
                    "5".repeat(64),
                    format!("cex-search-policy-{}", "6".repeat(64)),
                    "7".repeat(64),
                    "8".repeat(64),
                    "9".repeat(64),
                )
                .unwrap(),
            ),
            parent: Some(parent),
            learning_directive: Some(learning_directive),
            representation_binding: None,
            llm: Some(CexCampaignLlmProvenanceV1 {
                provider: "test".to_string(),
                model: "test".to_string(),
                prompt_sha256: "4".repeat(64),
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
            }),
        };
        let rendered = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &plan,
            7,
            plan.max_candidates().unwrap() * 2,
        )
        .unwrap();

        assert_eq!(rendered.mission.spec.objective, plan.objective);
        assert_eq!(rendered.mission.spec.feature_fields, plan.feature_fields);
        assert_eq!(
            rendered.mission.spec.search.budget.max_candidates,
            CexCampaignResearchDeltaV1::canonical()
                .gp_template_count()
                .unwrap()
        );
        assert_eq!(
            rendered
                .mission
                .spec
                .research_delta
                .as_ref()
                .unwrap()
                .cart_max_depth,
            3
        );
        assert_ne!(rendered.mission.spec.policies.gp.id, GP_POLICY_ID);
        assert_eq!(
            rendered.mission.spec.policies.supervised_decision.id,
            plan.search_policy_revision.revision_id
        );

        let mut deterministic_plan = plan.clone();
        deterministic_plan.llm = None;
        let deterministic = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &deterministic_plan,
            7,
            deterministic_plan.max_candidates().unwrap() * 2,
        )
        .unwrap();
        assert_eq!(
            deterministic.mission.spec.policies.supervised_decision,
            rendered.mission.spec.policies.supervised_decision
        );

        let mut invalid = plan.clone();
        invalid.feature_fields.push("open_interest".to_string());
        assert!(invalid.validate().is_err());

        let mut exhausted = plan;
        exhausted.generation = MAX_RESEARCH_PLAN_GENERATION + 1;
        assert!(exhausted.validate().is_err());
    }

    #[test]
    fn typed_revision_hash_binds_every_delta_dimension_but_not_parent() {
        let delta = CexCampaignResearchDeltaV1::canonical();
        let first = CexCampaignSearchPolicyRevisionV1::new_typed(
            None,
            CexCampaignPositionPolicyV1::HystereticCostAware,
            delta.clone(),
        )
        .unwrap();
        let child = CexCampaignSearchPolicyRevisionV1::new_typed(
            Some(CexCampaignSearchPolicyRevisionV1::canonical().revision_id),
            CexCampaignPositionPolicyV1::HystereticCostAware,
            delta.clone(),
        )
        .unwrap();
        assert_eq!(first.revision_id, child.revision_id);

        for changed in [
            CexCampaignResearchDeltaV1 {
                feature_fields: delta
                    .feature_fields
                    .iter()
                    .filter(|field| *field != "ask_depth_top5")
                    .cloned()
                    .collect(),
                ..delta.clone()
            },
            CexCampaignResearchDeltaV1 {
                operators: vec![
                    FactorOperator::Add,
                    FactorOperator::Delta,
                    FactorOperator::Sub,
                    FactorOperator::ZScore,
                ],
                ..delta.clone()
            },
            CexCampaignResearchDeltaV1 {
                windows: vec![5, 40],
                ..delta.clone()
            },
            CexCampaignResearchDeltaV1 {
                ridge_l2: 1.0e-4,
                ..delta.clone()
            },
            CexCampaignResearchDeltaV1 {
                cart_max_depth: 2,
                ..delta.clone()
            },
            CexCampaignResearchDeltaV1 {
                cart_min_leaf: 10,
                ..delta.clone()
            },
        ] {
            let revision = CexCampaignSearchPolicyRevisionV1::new_typed(
                None,
                CexCampaignPositionPolicyV1::HystereticCostAware,
                changed,
            )
            .unwrap();
            assert_ne!(revision.revision_id, first.revision_id);
        }
    }

    #[test]
    fn feature_subset_delta_renders_v5_mission_and_parameterized_baseline() {
        let fixture = Fixture::new(MIN_ROWS);
        let canonical = CexCampaignResearchPlanV1::canonical();
        assert_eq!(canonical.allowed_search_policy_revisions.len(), 15);
        let subset_revision = CexCampaignSearchPolicyRevisionV1::bounded_allowlist()
            .into_iter()
            .find(|revision| {
                revision.position_policy == CexCampaignPositionPolicyV1::HystereticCostAware
                    && revision
                        .research_delta
                        .as_ref()
                        .is_some_and(|delta| delta.feature_fields.len() < 9)
            })
            .unwrap();
        let subset = subset_revision.research_delta.clone().unwrap();
        let parent = CexCampaignResearchParentV1 {
            campaign_id: format!("cex-campaign-{}", "1".repeat(32)),
            request_sha256: "2".repeat(64),
            campaign_result_sha256: "3".repeat(64),
        };
        let revision = CexCampaignSearchPolicyRevisionV1::new_typed(
            Some(canonical.search_policy_revision.revision_id.clone()),
            CexCampaignPositionPolicyV1::HystereticCostAware,
            CexCampaignResearchDeltaV1 {
                feature_fields: subset.feature_fields.clone(),
                operators: subset.operators.clone(),
                windows: subset.windows.clone(),
                ridge_l2: subset.ridge_l2,
                cart_max_depth: subset.cart_max_depth,
                cart_min_leaf: subset.cart_min_leaf,
            },
        )
        .unwrap();
        let directive = CexCampaignLearningDirectiveV1::new(
            &parent,
            CexCampaignFailureClassV1::OvertradeCapacity,
            canonical.search_policy_revision.revision_id.clone(),
            revision.revision_id.clone(),
        )
        .unwrap();
        let plan = CexCampaignResearchPlanV1 {
            calendar: None,
            development_precheck: None,
            supervised_model_scope: alpha_domain::CexSupervisedModelScopeV1::default(),
            holding: None,
            comparison_family_trials: None,
            schema_version: RESEARCH_PLAN_SCHEMA_V2.to_string(),
            generation: 1,
            objective: "Test a declared feature subset".to_string(),
            hypothesis: "The subset remains evaluable under the same costs".to_string(),
            focus_field: canonical.focus_field.clone(),
            feature_fields: subset.feature_fields.clone(),
            label_horizon: None,
            mlp_training: None,
            search_policy_revision: revision.clone(),
            attempted_search_policy_revision_ids: vec![
                canonical.search_policy_revision.revision_id.clone(),
                revision.revision_id.clone(),
            ],
            allowed_search_policy_revisions: canonical.allowed_search_policy_revisions.clone(),
            parent_evidence_signature: Some(
                CexCampaignResearchEvidenceSignatureV2::new(
                    "5".repeat(64),
                    canonical.search_policy_revision.revision_id.clone(),
                    "7".repeat(64),
                    "8".repeat(64),
                    "9".repeat(64),
                )
                .unwrap(),
            ),
            parent: Some(parent),
            learning_directive: Some(directive),
            llm: None,
            representation_binding: None,
        };
        plan.validate().unwrap();
        let rendered = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &plan,
            7,
            plan.max_candidates().unwrap() * 2,
        )
        .unwrap();
        assert_eq!(rendered.mission.spec.feature_fields, subset.feature_fields);
        assert_eq!(
            rendered.mission.spec.research_delta.as_ref().unwrap(),
            &subset
        );
        assert_eq!(
            rendered.mission.spec.policies.gp.content_sha256,
            CexGpPolicyV1::controlled_dynamic_v5(
                rendered.mission.spec.policies.gp.id.clone(),
                rendered.mission.spec.feature_fields.clone(),
                subset.operators,
                subset.windows,
                rendered.mission.spec.search.seed,
                &rendered.mission.spec.search.budget,
            )
            .unwrap()
            .content_hash()
            .unwrap()
        );
        assert_eq!(
            rendered.mission.spec.search.budget.max_candidates,
            plan.max_candidates().unwrap()
        );
        assert_eq!(
            rendered.mission.spec.policies.baseline.content_sha256,
            CexBaselinePolicyV1::controlled_v2(
                rendered.mission.spec.policies.baseline.id.clone(),
                subset.ridge_l2,
                subset.cart_max_depth,
                subset.cart_min_leaf,
            )
            .unwrap()
            .content_hash()
            .unwrap()
        );

        let mut request = crate::mission_campaign::valid_request_for_tests();
        request.research_plan = plan;
        crate::mission_campaign::validate_terminal_mission_revision_binding(
            &rendered.mission,
            &request,
        )
        .unwrap();
        let mut forged = rendered.mission.clone();
        let forged_delta = {
            let delta = forged.spec.research_delta.as_mut().unwrap();
            delta.windows = vec![5, 40];
            delta.clone()
        };
        let forged_gp = CexGpPolicyV1::controlled_dynamic_v5(
            forged.spec.policies.gp.id.clone(),
            forged.spec.feature_fields.clone(),
            forged_delta.operators.clone(),
            forged_delta.windows.clone(),
            forged.spec.search.seed,
            &forged.spec.search.budget,
        )
        .unwrap();
        forged.spec.policies.gp.content_sha256 = forged_gp.content_hash().unwrap();
        forged.validate().unwrap();
        assert!(
            crate::mission_campaign::validate_terminal_mission_revision_binding(&forged, &request,)
                .is_err()
        );
        let mut forged_decision = rendered.mission.clone();
        forged_decision
            .spec
            .policies
            .supervised_decision
            .content_sha256 = CexCampaignPositionPolicyV1::CostAware
            .decision_policy()
            .content_hash()
            .unwrap();
        forged_decision.validate().unwrap();
        assert!(
            crate::mission_campaign::validate_terminal_mission_revision_binding(
                &forged_decision,
                &request,
            )
            .is_err()
        );
    }

    #[test]
    fn render_cex_rejects_short_materializations() {
        let fixture = Fixture::new(MIN_ROWS - 1);
        let error = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &CexCampaignResearchPlanV1::canonical(),
            7,
            default_trials(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains(&format!("at least {MIN_ROWS} point-in-time rows")));
    }

    #[test]
    fn spot_renderer_binds_typed_spot_market() {
        let fixture = Fixture::spot(MIN_ROWS);
        let rendered = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &CexCampaignResearchPlanV1::canonical(),
            7,
            default_trials(),
        )
        .unwrap();

        assert_eq!(
            rendered.mission.spec.instrument.market,
            CexResearchMarketV1::Spot
        );
        assert_eq!(rendered.mission.spec.instrument.symbol, "BTCUSDT");
        let spot_policy = CexCampaignPositionPolicyV1::CostAware
            .decision_policy_for_market(CexResearchMarketV1::Spot);
        assert!(spot_policy.long_only);
        assert_eq!(
            rendered
                .mission
                .spec
                .policies
                .supervised_decision
                .content_sha256,
            spot_policy.content_hash().unwrap()
        );
    }

    #[test]
    fn renderer_binds_each_study_symbol_and_horizon() {
        let mut holdouts = BTreeSet::new();
        for symbol in ["BTCUSDT", "SOLUSDT", "BNBUSDT"] {
            for seconds in [5, 10, 30, 60, 180, 300] {
                let horizon = CampaignLabelHorizonV1::registered_1hz_seconds(seconds).unwrap();
                let fixture = Fixture::with_scope(
                    minimum_rows_for_horizon(&horizon).unwrap(),
                    None,
                    "usdm",
                    symbol,
                    seconds,
                );
                let mut plan = CexCampaignResearchPlanV1::canonical();
                plan.label_horizon = Some(horizon.clone());
                let rendered = render_cex_bundle(
                    &fixture.feature_path,
                    &fixture.materialization_path,
                    &plan,
                    7,
                    default_trials(),
                )
                .unwrap();
                let spec = rendered.mission.spec;
                assert_eq!(spec.instrument.symbol, symbol);
                assert_eq!(spec.instrument.horizon, horizon.labels);
                assert_eq!(
                    spec.evaluation_protocol.walk_forward.purge_rows,
                    seconds * 2
                );
                assert_eq!(
                    spec.evaluation_protocol.costs.position_notional_usd,
                    1_000.0
                );
                assert_eq!(spec.evaluation_protocol.costs.fee_bps, 2.0);
                assert!(!spec.objective.contains("BTCUSDT"));
                assert!(!spec.hypotheses[0].statement.contains("BTCUSDT"));
                assert!(!spec.policies.gp.id.contains("btcusdt"));
                assert!(holdouts.insert(spec.holdout.holdout_id));
                let mut mismatched = plan.clone();
                mismatched.label_horizon = Some(
                    CampaignLabelHorizonV1::new(seconds + 1, 1_000, (seconds + 1) * 2, seconds)
                        .unwrap(),
                );
                assert!(render_cex_bundle(
                    &fixture.feature_path,
                    &fixture.materialization_path,
                    &mismatched,
                    7,
                    default_trials(),
                )
                .unwrap_err()
                .to_string()
                .contains("horizon does not match"));
            }
        }
        for (market, symbol) in [
            ("usdm", "ETHUSDT"),
            ("spot", "SOLUSDT"),
            ("usdm", "solusdt"),
        ] {
            let fixture = Fixture::with_scope(MIN_ROWS, None, market, symbol, 5);
            let materialization =
                decode_materialization(&std::fs::read(&fixture.materialization_path).unwrap())
                    .unwrap();
            assert!(validate_render_materialization_scope(&materialization).is_err());
        }
    }

    #[test]
    fn render_cex_rejects_feature_source_drift_without_leaving_output() {
        let fixture = Fixture::with_feature_source(MIN_ROWS, "d".repeat(64));
        let error = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &CexCampaignResearchPlanV1::canonical(),
            7,
            default_trials(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("feature source revision"));
    }

    #[test]
    fn render_cex_rejects_forbidden_current_cex_feature_fields() {
        for field in ["funding_cost_bps", "funding_rate", "open_interest"] {
            let fixture = Fixture::new(MIN_ROWS);
            let mut rows = read_feature_rows(&fixture.feature_path);
            for row in &mut rows {
                row.features.insert(field.to_string(), 0.0001);
            }
            rewrite_feature_rows(&fixture.feature_path, &rows);
            let feature_sha256 = hex::encode(Sha256::digest(
                std::fs::read(&fixture.feature_path).unwrap(),
            ));
            let mut materialization: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&fixture.materialization_path).unwrap())
                    .unwrap();
            materialization["artifact_sha256"] = serde_json::json!(feature_sha256.clone());
            materialization["snapshot"]["feature_artifact_sha256"] =
                serde_json::json!(feature_sha256);
            let snapshot: hft_research_manifest::CexReplaySnapshotV5 =
                serde_json::from_value(materialization["snapshot"].clone()).unwrap();
            materialization["snapshot_sha256"] = serde_json::json!(snapshot.sha256());
            std::fs::write(
                &fixture.materialization_path,
                serde_json::to_vec_pretty(&materialization).unwrap(),
            )
            .unwrap();
            let feature_artifacts = tempfile::tempdir().unwrap();
            let feature_manifest = import_feature_manifest(
                "data-mission-1",
                &fixture.feature_path,
                feature_artifacts.path(),
            )
            .unwrap();
            let materialization = load_materialization(&fixture.materialization_path);
            let error = data_mission::validate_cex_replay_features(
                &materialization.snapshot,
                &feature_manifest,
            )
            .unwrap_err();

            assert!(format!("{error:#}").contains(&format!(
                "current L2-only CEX replay cannot include {field}"
            )));

            assert!(render_cex_bundle(
                &fixture.feature_path,
                &fixture.materialization_path,
                &CexCampaignResearchPlanV1::canonical(),
                7,
                default_trials(),
            )
            .is_err());
        }
    }

    #[test]
    fn render_cex_rejects_execution_oversized_inputs() {
        let fixture = Fixture::new(MIN_ROWS);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&fixture.feature_path)
            .unwrap()
            .set_len(MAX_FEATURE_BYTES + 1)
            .unwrap();
        let error = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &CexCampaignResearchPlanV1::canonical(),
            7,
            default_trials(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("source exceeds the allowed size"));

        let fixture = Fixture::new(MIN_ROWS);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&fixture.materialization_path)
            .unwrap()
            .set_len(MAX_MATERIALIZATION_BYTES + 1)
            .unwrap();
        let error = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &CexCampaignResearchPlanV1::canonical(),
            7,
            default_trials(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("source exceeds the allowed size"));
    }

    #[test]
    fn render_cex_rejects_materialization_source_revision_drift() {
        let fixture = Fixture::new(MIN_ROWS);
        let mut materialization: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&fixture.materialization_path).unwrap()).unwrap();
        materialization["source_revision"] = serde_json::json!("9".repeat(64));
        std::fs::write(
            &fixture.materialization_path,
            serde_json::to_vec_pretty(&materialization).unwrap(),
        )
        .unwrap();

        let error = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &CexCampaignResearchPlanV1::canonical(),
            7,
            default_trials(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("source revision does not bind"));
    }

    #[test]
    fn render_cex_bundle_changes_search_lineage_per_seed_but_keeps_holdout() {
        let fixture = Fixture::new(MIN_ROWS);
        let first = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &CexCampaignResearchPlanV1::canonical(),
            7,
            default_trials(),
        )
        .unwrap();
        let second = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &CexCampaignResearchPlanV1::canonical(),
            11,
            default_trials(),
        )
        .unwrap();

        assert_ne!(first.mission_id, second.mission_id);
        assert_ne!(
            first.mission.spec.search_lineage_id,
            second.mission.spec.search_lineage_id
        );
        assert_eq!(
            first.mission.spec.holdout.holdout_id,
            second.mission.spec.holdout.holdout_id
        );
        assert_holdout_id_format(&first.mission.spec.holdout.holdout_id);
    }

    #[test]
    fn render_cex_bundle_keeps_holdout_for_rematerialized_same_cohort() {
        let fixture = Fixture::new(MIN_ROWS);
        let first = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &CexCampaignResearchPlanV1::canonical(),
            7,
            default_trials(),
        )
        .unwrap();

        let shifted_ingestion_time = read_feature_rows(&fixture.feature_path)[0].ingestion_time
            + ChronoDuration::seconds(60);
        let feature_bytes = std::fs::read_to_string(&fixture.feature_path)
            .unwrap()
            .lines()
            .map(|line| format!("{line} "))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&fixture.feature_path, feature_bytes).unwrap();
        let feature_sha256 = hex::encode(Sha256::digest(
            std::fs::read(&fixture.feature_path).unwrap(),
        ));

        let mut materialization: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&fixture.materialization_path).unwrap()).unwrap();
        materialization["mission_id"] = serde_json::json!("data-mission-rematerialized");
        materialization["artifact_sha256"] = serde_json::json!(feature_sha256);
        materialization["snapshot"]["feature_artifact_sha256"] = serde_json::json!(feature_sha256);
        let snapshot: hft_research_manifest::CexReplaySnapshotV5 =
            serde_json::from_value(materialization["snapshot"].clone()).unwrap();
        materialization["snapshot_sha256"] = serde_json::json!(snapshot.sha256());
        materialization["created_at"] = serde_json::json!(shifted_ingestion_time);
        std::fs::write(
            &fixture.materialization_path,
            serde_json::to_vec_pretty(&materialization).unwrap(),
        )
        .unwrap();

        let second = render_cex_bundle(
            &fixture.feature_path,
            &fixture.materialization_path,
            &CexCampaignResearchPlanV1::canonical(),
            7,
            default_trials(),
        )
        .unwrap();

        assert_eq!(
            first.mission.spec.holdout.holdout_id,
            second.mission.spec.holdout.holdout_id
        );
        assert_holdout_id_format(&first.mission.spec.holdout.holdout_id);
    }

    #[test]
    fn sealed_holdout_cohort_hash_changes_with_window_source_or_label_slice() {
        let fixture = Fixture::new(MIN_ROWS);
        let base = load_materialization(&fixture.materialization_path);
        let base_hash = sealed_holdout_cohort_sha256(&base).unwrap();

        let shifted_window = mutate_materialization(&fixture.materialization_path, |value| {
            let last_event_time = serde_json::from_value::<chrono::DateTime<Utc>>(
                value["snapshot"]["last_event_time"].clone(),
            )
            .unwrap()
                + ChronoDuration::seconds(1);
            value["rows"] = serde_json::json!(MIN_ROWS + 1);
            value["snapshot"]["last_event_time"] = serde_json::json!(last_event_time);
            value["last_event_time"] = serde_json::json!(last_event_time);
        });
        let shifted_window_hash = sealed_holdout_cohort_sha256(&shifted_window).unwrap();
        assert_ne!(base_hash, shifted_window_hash);

        let shifted_source = mutate_materialization(&fixture.materialization_path, |value| {
            value["source_revision"] = serde_json::json!("d".repeat(64));
            value["snapshot"]["source_segments"][0]["content_sha256"] =
                serde_json::json!("e".repeat(64));
        });
        let shifted_source_hash = sealed_holdout_cohort_sha256(&shifted_source).unwrap();
        assert_ne!(base_hash, shifted_source_hash);

        let shifted_label = mutate_materialization(&fixture.materialization_path, |value| {
            value["label_horizon_buckets"] = serde_json::json!(6);
            value["snapshot"]["label_horizon_buckets"] = serde_json::json!(6);
        });
        let shifted_label_hash = sealed_holdout_cohort_sha256(&shifted_label).unwrap();
        assert_ne!(base_hash, shifted_label_hash);
    }

    pub(crate) struct Fixture {
        pub(crate) _root: tempfile::TempDir,
        pub(crate) feature_path: PathBuf,
        pub(crate) materialization_path: PathBuf,
    }

    impl Fixture {
        pub(crate) fn canonical() -> Self {
            Self::new(MIN_ROWS)
        }

        pub(crate) fn new(rows: usize) -> Self {
            Self::with_optional_feature_source(rows, None)
        }

        pub(crate) fn spot(rows: usize) -> Self {
            Self::with_market(rows, None, "spot")
        }

        fn with_feature_source(rows: usize, feature_source_revision: String) -> Self {
            Self::with_optional_feature_source(rows, Some(feature_source_revision))
        }

        fn with_optional_feature_source(
            rows: usize,
            feature_source_revision: Option<String>,
        ) -> Self {
            Self::with_market(rows, feature_source_revision, "usdm")
        }

        fn with_market(rows: usize, feature_source_revision: Option<String>, market: &str) -> Self {
            Self::with_scope(rows, feature_source_revision, market, "BTCUSDT", 5)
        }

        fn with_scope(
            rows: usize,
            feature_source_revision: Option<String>,
            market: &str,
            symbol: &str,
            horizon: usize,
        ) -> Self {
            let root = tempfile::tempdir().unwrap();
            let feature_path = root.path().join("features.jsonl");
            let materialization_path = root.path().join("materialization.json");
            let source_content_sha256 = "b".repeat(64);
            let source_revision =
                hft_research_manifest::source::source_revision([source_content_sha256.as_str()]);
            let feature_source_revision = feature_source_revision
                .as_deref()
                .unwrap_or(&source_revision);
            let rows = feature_rows(rows, feature_source_revision, market, symbol, horizon);
            write_feature_rows(&feature_path, &rows);
            let bytes = std::fs::read(&feature_path).unwrap();
            let feature_sha256 = hex::encode(Sha256::digest(&bytes));
            let first_event_time = rows.first().unwrap().event_time;
            let last_event_time = rows.last().unwrap().event_time;
            let ingestion_time = rows.first().unwrap().ingestion_time;
            let source_manifest_sha256 = "c".repeat(64);
            let source_start_ns = u64::try_from(
                (first_event_time - ChronoDuration::seconds(1))
                    .timestamp_nanos_opt()
                    .unwrap(),
            )
            .unwrap();
            let source_end_ns =
                u64::try_from(ingestion_time.timestamp_nanos_opt().unwrap()).unwrap();
            // Synthetic fixture coverage scales with the requested observation and label-tail window.
            let reference_observations = (rows.len() + horizon).div_ceil(90) + 2;
            let instrument_rules_evidence = (0..reference_observations)
                .map(indexed_cex_triplet)
                .collect::<Vec<_>>();
            let snapshot = hft_research_manifest::CexReplaySnapshotV5 {
                schema_version: hft_research_manifest::CEX_REPLAY_SNAPSHOT_SCHEMA_V5.to_string(),
                venue: "binance".to_string(),
                instrument_type: market.to_string(),
                symbol: symbol.to_string(),
                replay_clock: hft_research_manifest::CEX_REPLAY_CLOCK_RECEIVED_AT_NS.to_string(),
                required_modalities: BTreeSet::from([
                    hft_research_manifest::CEX_MODALITY_LOB.to_string(),
                    hft_research_manifest::CEX_MODALITY_AGGREGATE_TRADE.to_string(),
                ]),
                source_segments: vec![hft_research_manifest::CexReplaySegmentIdentity {
                    content_sha256: source_content_sha256.clone(),
                    manifest_sha256: source_manifest_sha256.clone(),
                    start_received_at_ns: source_start_ns,
                    end_received_at_ns: source_end_ns,
                    events: rows.len() as u64,
                }],
                first_event_time,
                last_event_time,
                feature_artifact_sha256: feature_sha256.clone(),
                feature_availability_policy: hft_research_manifest::CEX_FEATURE_AVAILABILITY_POLICY
                    .to_string(),
                bucket_ms: 1_000,
                label_horizon_buckets: horizon,
                top_depth: 5,
                instrument_rules: hft_research_manifest::CexInstrumentRulesV2 {
                    tick_size: "0.1".to_string(),
                    step_size: "0.001".to_string(),
                    min_notional: "5".to_string(),
                    available_at: first_event_time - ChronoDuration::seconds(1),
                    valid_through: last_event_time + ChronoDuration::seconds(horizon as i64),
                    evidence: instrument_rules_evidence.clone(),
                },
                spot_instrument_rules: (market == "spot").then(spot_instrument_rules),
                series: vec![hft_research_manifest::CexReplaySeriesV1 {
                    series_id: 1,
                    first_event_time,
                    last_event_time,
                    instrument_rules_coverage: hft_research_manifest::CexPitSeriesEvidenceV2 {
                        evidence: instrument_rules_evidence,
                        first_available_at: first_event_time - ChronoDuration::seconds(1),
                        last_available_at: last_event_time
                            + ChronoDuration::seconds(horizon as i64),
                        observations: reference_observations as u64,
                        max_gap_ns: hft_research_manifest::CEX_DERIVATIVES_MAX_GAP_NS,
                    },
                }],
            };
            let snapshot_sha256 = snapshot.sha256();
            let report = serde_json::json!({
                "dataset_kind": "lob_point_in_time_materialization",
                "schema_version": hft_research_manifest::BINANCE_LOB_PIT_MATERIALIZATION_SCHEMA_V7,
                "mission_id": "data-mission-1",
                "symbol": symbol,
                "market": market,
                "bucket_ms": 1000,
                "label_horizon_buckets": horizon,
                "top_depth": 5,
                "source_revision": source_revision,
                "source_segments": [{
                    "path": "raw/segment.jsonl.zst",
                    "sha256": source_content_sha256,
                    "collector_manifest_sha256": source_manifest_sha256,
                    "success_marker_sha256": hex::encode(Sha256::digest(format!("{source_content_sha256}\n"))),
                    "start_received_at_ns": source_start_ns,
                    "end_received_at_ns": source_end_ns,
                    "events": rows.len()
                }],
                "series_count": 1,
                "rows": rows.len(),
                "first_event_time": first_event_time,
                "last_event_time": last_event_time,
                "artifact_path": feature_path,
                "artifact_sha256": feature_sha256,
                "snapshot": snapshot,
                "snapshot_sha256": snapshot_sha256,
                "created_at": ingestion_time,
            });
            std::fs::write(
                &materialization_path,
                serde_json::to_vec_pretty(&report).unwrap(),
            )
            .unwrap();
            Self {
                _root: root,
                feature_path,
                materialization_path,
            }
        }
    }

    fn feature_rows(
        count: usize,
        source_revision: &str,
        market: &str,
        symbol: &str,
        horizon: usize,
    ) -> Vec<PointInTimeFeatureRow> {
        let ingestion_time = Utc::now();
        let start = ingestion_time - ChronoDuration::seconds((count + horizon + 5) as i64);
        (0..count)
            .map(|index| PointInTimeFeatureRow {
                series_id: 1,
                event_time: start + ChronoDuration::seconds(index as i64),
                feature_available_time: start + ChronoDuration::seconds(index as i64),
                label_available_time: start + ChronoDuration::seconds((index + horizon) as i64),
                ingestion_time,
                symbol: symbol.to_string(),
                source_revisions: BTreeMap::from([(
                    format!("binance-{market}-lob"),
                    source_revision.to_string(),
                )]),
                modalities: BTreeSet::from([DataModality::Lob, DataModality::TradeTick]),
                features: BTreeMap::from([
                    (
                        CEX_RESEARCH_AGGREGATE_TRADE_FLOW_IMBALANCE_FIELD.to_string(),
                        -0.2,
                    ),
                    ("ask_depth_top5".to_string(), 10.0),
                    ("bid_depth_top5".to_string(), 10.0),
                    ("book_imbalance".to_string(), 0.1),
                    ("book_imbalance_top5".to_string(), 0.08),
                    ("mid_price".to_string(), 60_000.0),
                    ("near_depth_concentration_skew_top5".to_string(), 0.04),
                    ("spread_bps".to_string(), 1.2),
                    ("vwap_center_deviation_top5_bps".to_string(), 0.7),
                    ("weighted_book_imbalance_top5".to_string(), 0.09),
                ]),
                label: 0.0001,
            })
            .collect()
    }

    fn spot_instrument_rules() -> hft_research_manifest::CexSpotInstrumentRulesV1 {
        hft_research_manifest::CexSpotInstrumentRulesV1 {
            schema: "binance.spot_reference.v1".to_string(),
            venue: "binance".to_string(),
            market: "spot".to_string(),
            symbol: "BTCUSDT".to_string(),
            base_asset: "BTC".to_string(),
            quote_asset: "USDT".to_string(),
            status: "TRADING".to_string(),
            is_spot_trading_allowed: true,
            base_asset_precision: 8,
            quote_asset_precision: 8,
            price_filter: hft_research_manifest::CexSpotPriceFilterV1 {
                min_price: "0".to_string(),
                max_price: "0".to_string(),
                tick_size: "0.1".to_string(),
            },
            lot_size_filter: hft_research_manifest::CexSpotQuantityFilterV1 {
                min_quantity: "0.001".to_string(),
                max_quantity: "100".to_string(),
                step_size: "0.001".to_string(),
            },
            market_lot_size_filter: Some(hft_research_manifest::CexSpotQuantityFilterV1 {
                min_quantity: "0.001".to_string(),
                max_quantity: "100".to_string(),
                step_size: "0.001".to_string(),
            }),
            notional_filter: hft_research_manifest::CexSpotNotionalFilterV1 {
                filter_type: "MIN_NOTIONAL".to_string(),
                min_notional: "5".to_string(),
                max_notional: None,
                apply_min_to_market: false,
                apply_max_to_market: None,
                avg_price_mins: 5,
            },
            source_time_ms: 1,
            source_clock_received_at_ns: 1_000_000,
            received_at_ns: 1_000_000,
            source_endpoint: "/api/v3/exchangeInfo".to_string(),
            source_clock_endpoint: "/api/v3/time".to_string(),
        }
    }

    fn indexed_cex_triplet(index: usize) -> hft_research_manifest::CexArtifactTripletV2 {
        let data_sha256 = hex::encode(Sha256::digest(format!("render-reference-data-{index}")));
        hft_research_manifest::CexArtifactTripletV2 {
            manifest_sha256: hex::encode(Sha256::digest(format!(
                "render-reference-manifest-{index}"
            ))),
            success_sha256: data_sha256.clone(),
            data_sha256,
        }
    }

    fn write_feature_rows(path: &Path, rows: &[PointInTimeFeatureRow]) {
        let mut bytes = Vec::new();
        for row in rows {
            serde_json::to_writer(&mut bytes, row).unwrap();
            bytes.push(b'\n');
        }
        std::fs::write(path, bytes).unwrap();
    }

    pub(crate) fn rewrite_feature_rows(path: &Path, rows: &[PointInTimeFeatureRow]) {
        write_feature_rows(path, rows);
    }

    pub(crate) fn read_feature_rows(path: &Path) -> Vec<PointInTimeFeatureRow> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn load_materialization(path: &Path) -> Materialization {
        decode_materialization(&std::fs::read(path).unwrap()).unwrap()
    }

    fn mutate_materialization(
        path: &Path,
        mutate: impl FnOnce(&mut serde_json::Value),
    ) -> Materialization {
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        mutate(&mut value);
        decode_materialization(&serde_json::to_vec_pretty(&value).unwrap()).unwrap()
    }

    fn assert_holdout_id_format(holdout_id: &str) {
        assert!(holdout_id.starts_with("cex-holdout-"));
        assert_eq!(holdout_id.len(), 60);
        assert!(holdout_id
            .strip_prefix("cex-holdout-")
            .unwrap()
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()));
    }
}
