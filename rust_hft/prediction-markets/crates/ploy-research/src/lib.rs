pub mod alpha_search;
pub mod autofactor;
#[cfg(feature = "db")]
pub mod deribit;
mod event_cohort_partition;
pub mod evidence_review;
pub mod factors;
pub mod factors_v2;
#[cfg(feature = "ml")]
pub mod model;
pub mod ontology_projection;
pub mod polymarket_evidence_projection;
pub mod polymarket_history;
pub mod prediction_loop;
mod prediction_loop_fs;
pub mod prediction_mcts;
pub mod prediction_mcts_authenticated;
pub mod prediction_mcts_run;
pub mod prediction_mission_v3;
mod prediction_policy_identity;
pub mod research_os;
pub mod research_snapshot;
pub mod verified_artifact_audit;
pub mod verified_binance_projection;

#[cfg(feature = "db")]
pub use deribit::{
    load_deribit_feature_snapshots, load_deribit_feature_snapshots_with_timings,
    DeribitFeatureLoadResult,
};
pub use event_cohort_partition::{
    read_catalog_partition_artifact, write_catalog_partition_artifact, CatalogPartitionArtifactRef,
    EventCohortPartition, EventCohortReadyEntry, ValidatedCatalogPartitionArtifact,
    CATALOG_PARTITION_ARTIFACT_VERSION, EVENT_COHORT_PARTITION_VERSION,
};
pub use evidence_review::{
    verify_prediction_evidence, PredictionEvidenceRefs, VerifiedPredictionEvidenceReceipt,
};
pub use factors::{
    aggregate_factor_metrics, build_event_summaries, build_factor_observations,
    build_factor_observations_with_lob, build_factor_observations_with_lob_sampled,
    build_factor_observations_with_lob_sampled_and_source_clocks, factor_metrics,
    normalized_underlying_symbol, AggregatedFactorMetric, EventFactorSummary, FactorMetric,
    FactorObservation, ResearchLobSnapshot, ResearchPmBookLevel, ResearchPmBookSnapshot,
};
#[cfg(feature = "db")]
pub use factors::{
    load_research_lob_snapshots, load_research_lob_snapshots_sampled,
    load_research_pm_book_snapshots_sampled,
};
pub use polymarket_evidence_projection::{
    project_verified_polymarket_evidence, PolymarketResearchProjection,
    PolymarketResearchSurfaceCounts, ResearchPolymarketContract, ResearchPolymarketSettlement,
};
pub use research_snapshot::{
    admit_extracted_authenticated_research_snapshot, authenticate_ready_event_cohort,
    build_research_snapshot_from_polymarket_chainlink_baseline,
    build_research_snapshot_from_verified_artifacts, load_research_snapshot,
    materialize_authenticated_research_snapshot, validate_snapshot_request,
    validate_snapshot_request_coverage, write_research_snapshot, AuthenticatedPartitionView,
    AuthenticatedReadyEventCohort, AuthenticatedResearchSnapshot,
    AuthenticatedResearchSnapshotRejection, AuthenticatedSnapshotMaterializationRequest,
    ResearchSnapshot, ResearchSnapshotArtifacts, ResearchSnapshotManifest,
    ResearchSnapshotPhaseTiming, ResearchSnapshotPmBookSource, ResearchSnapshotRequest,
    ResearchSnapshotRowCounts, VerifiedArtifactSnapshotBuildOptions,
    BINANCE_SURFACES_OMITTED_QUALITY_FLAG, POLYMARKET_CHAINLINK_BASELINE_REQUIREMENT,
    POLYMARKET_CHAINLINK_BASELINE_SOURCE_KIND, RESEARCH_SNAPSHOT_SCHEMA_VERSION,
};
#[cfg(feature = "db")]
pub use research_snapshot::{build_research_snapshot_from_database, ResearchSnapshotBuildOptions};
pub use verified_binance_projection::{
    project_verified_binance_market_tape, VerifiedBinanceResearchProjection,
    VerifiedBinanceResearchSurfaceCounts,
};

pub use alpha_search::{
    read_formula_mcts_checkpoint, read_mcts_search_state, root_gene, write_alpha_search_artifacts,
    write_alpha_search_artifacts_with_state,
    write_alpha_search_artifacts_with_state_and_runtime_feedback,
    write_side_bound_alpha_search_artifacts_with_state_and_runtime_feedback,
    AlphaSearchArtifactError, AlphaSearchArtifactSummary, AlphaSearchRuntimeFeedback,
    AlphaZooEntry, AlphaZooSnapshot, CandidateReplayFactorIdentity, FormulaMctsCheckpoint,
    FormulaMctsCheckpointNode, MctsSearchStateArtifact, MctsSearchStateNode,
    FORMULA_MCTS_CHECKPOINT_VERSION, SIDE_BOUND_ALPHA_SEARCH_ARTIFACT_VERSION,
};
pub use autofactor::{
    autofactor_labels_from_v2, autofactor_matrix_from_v2, autofactor_runtime_contract_catalog,
    autofactor_target_contract, autofactor_target_horizon, autofactor_windows_from_v2,
    domain_seed_candidates, evaluate_named_factor, evaluate_reprice_pilot_selection,
    fit_reprice_pilot_selection, format_autofactor_reports, mine_autofactors,
    mine_domain_autofactors_from_v2, mine_domain_autofactors_from_v2_with_guidance,
    mine_domain_autofactors_from_v2_with_mcts_plan, split_reprice_rows_by_event_cohort,
    AutoFactorDecision, AutoFactorError, AutoFactorMatrix, AutoFactorOptions, AutoFactorReport,
    AutoFactorRuntimeContractCatalog, AutoFactorRuntimeFormulaBlocker,
    AutoFactorRuntimeInputContract, AutoFactorTargetContract, AutoFactorV2Target, FactorExpr,
    LlmMutationSpec, LlmPriorSpec, LlmProbabilityBlendSpec, NamedFactorExpr, RepricePilotMetrics,
    RepricePilotSelection,
};
pub use factors_v2::SettlementProbabilityTimeCohort;
pub use factors_v2::{
    build_data_health_report, build_factor_observations_v2,
    build_factor_observations_v2_with_deribit,
    build_factor_observations_v2_with_deribit_and_pm_books, build_factor_stability_report,
    build_full_depth_execution_matrix, build_prediction_research_feedback,
    build_settlement_probability_promotion_gate_report, build_settlement_probability_report,
    build_settlement_probability_report_with_prior,
    build_settlement_training_probability_report_with_prior, factor_v2_descriptors,
    format_factor_combo_v1_report, format_factor_review_v2_report, format_factor_stability_report,
    format_factor_walk_forward_v2_report, format_fillability_review_v1_report,
    format_full_depth_execution_matrix_report, format_liquidity_gate_v1_report,
    format_liquidity_gated_alpha_v1_report, format_meta_label_walk_forward_v1_report,
    format_repricing_ic_report, format_settlement_probability_promotion_gate_report,
    format_settlement_probability_report, format_settlement_probability_walk_forward_report,
    format_trade_formation_v1_report, liquidity_gate_v1_with_deribit,
    liquidity_gate_v1_with_deribit_and_pm_books, liquidity_gated_alpha_v1_with_deribit,
    liquidity_gated_alpha_v1_with_deribit_and_pm_books, review_factors_v2,
    review_factors_v2_with_deribit, review_factors_v2_with_deribit_and_pm_books,
    review_factors_v2_with_deribit_and_pm_books_filtered, review_fillability_v1_with_deribit,
    review_fillability_v1_with_deribit_and_pm_books, review_repricing_ic_with_deribit,
    review_repricing_ic_with_deribit_and_pm_books, review_trade_formation_v1_with_deribit,
    review_trade_formation_v1_with_deribit_and_pm_books, validate_prediction_research_prior,
    walk_forward_factor_combo_v1_with_deribit,
    walk_forward_factor_combo_v1_with_deribit_and_pm_books, walk_forward_factors_v2_with_deribit,
    walk_forward_factors_v2_with_deribit_and_pm_books, walk_forward_meta_label_v1_with_deribit,
    walk_forward_meta_label_v1_with_deribit_and_pm_books,
    walk_forward_settlement_probability_report,
    walk_forward_settlement_probability_report_with_prior,
    walk_forward_settlement_verdict_report_with_prior, BinanceDirectionBucketSummary,
    DataHealthReport, DeribitFeatureSnapshot, DirectionSideAuditLegSummary,
    DirectionSideAuditSummary, ExecutableEvBucketSummary, FactorComboComponent,
    FactorComboV1Aggregate, FactorComboV1Options, FactorComboV1Report, FactorComboV1Window,
    FactorFamily, FactorObservationV2, FactorReviewOptions, FactorReviewV2Report,
    FactorSelectionMetrics, FactorStabilityDecision, FactorStabilityOptions, FactorStabilityReport,
    FactorStabilityRow, FactorV2Descriptor, FactorWalkForwardAggregate, FactorWalkForwardOptions,
    FactorWalkForwardReport, FactorWalkForwardWindow, FillabilityBucketRow, FillabilityDecision,
    FillabilityReviewOptions, FillabilityReviewReport, FullDepthExecutionMatrixOptions,
    FullDepthExecutionMatrixReport, FullDepthExecutionMatrixRow, LiquidityGateV1Options,
    LiquidityGateV1Report, LiquidityGatedAlphaV1Options, LiquidityGatedAlphaV1Report,
    MetaLabelWalkForwardAggregate, MetaLabelWalkForwardOptions, MetaLabelWalkForwardReport,
    MetaLabelWalkForwardWindow, PredictionResearchCandidateFeedback, PredictionResearchFeedback,
    RepricingIcOptions, RepricingIcReport, RepricingIcRow, ReviewSide,
    SettlementProbabilityAblationRow, SettlementProbabilityAntiOverfitRow,
    SettlementProbabilityBaselineRow, SettlementProbabilityCalibrationRow,
    SettlementProbabilityDataQualityMode, SettlementProbabilityEdgeBucketRow,
    SettlementProbabilityPromotionGateOptions, SettlementProbabilityPromotionGateReport,
    SettlementProbabilityPromotionGateRow, SettlementProbabilityReport,
    SettlementProbabilityReportOptions, SettlementProbabilitySymbolHoldoutRow,
    SettlementProbabilityWalkForwardAggregate, SettlementProbabilityWalkForwardOptions,
    SettlementProbabilityWalkForwardReport, SettlementProbabilityWalkForwardWindow,
    SettlementTrainingProbabilityReport, SettlementVerdictWalkForwardAggregate,
    SettlementVerdictWalkForwardReport, SettlementVerdictWalkForwardWindow, SingleFactorReview,
    ThreeLayerArchive, TradeFormationPathRow, TradeFormationReviewOptions,
    TradeFormationReviewReport, TradeFormationRuleRow,
};
#[cfg(feature = "ml")]
pub use model::supervised::BinaryTimeBoundary;
#[cfg(feature = "ml")]
pub use model::supervised::{
    train_event_disjoint_binary, BinaryArtifactScope, BinaryBundleDigest, BinaryDatasetContract,
    BinaryDecisionRow, BinaryModelManifest, BinaryOosMetrics, BinaryProbabilityModel,
    BinarySettlementAuthority, BinaryTrainingConfig, EventDisjointBinarySplit, FeatureNormalizer,
    VerifiedBinarySnapshot,
};
pub use ploy_market_contracts::Regime;
pub use verified_artifact_audit::{
    build_prediction_market_data_audit_from_verified_artifacts, VerifiedArtifactAuditRequest,
};
