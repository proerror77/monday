//! Deterministic matching of declarations to existing tools. No fitting or dispatch occurs here.
use alpha_domain::{
    representation::*, CexResearchContentRefV1, CexResearchFalsificationTestV1,
    CexResearchHypothesisTargetV1, CexResearchHypothesisV1,
};
use hft_research_manifest::sequence::SequenceInputSpecV1;
use sha2::{Digest, Sha256};

const STATIC_FIELDS: [&str; 9] = [
    "aggregate_trade_flow_imbalance",
    "ask_depth_top5",
    "bid_depth_top5",
    "book_imbalance",
    "book_imbalance_top5",
    "near_depth_concentration_skew_top5",
    "spread_bps",
    "vwap_center_deviation_top5_bps",
    "weighted_book_imbalance_top5",
];
const HISTORY_FIELDS: [&str; 9] = [
    "ask_depth_top5",
    "bid_depth_top5",
    "book_imbalance",
    "book_imbalance_top5",
    "cont_ofi_lag60s",
    "near_depth_concentration_skew_top5",
    "spread_bps",
    "vwap_center_deviation_top5_bps",
    "weighted_book_imbalance_top5",
];

#[cfg(test)]
fn reference(id: &str, bytes: &[u8]) -> CexResearchContentRefV1 {
    CexResearchContentRefV1 {
        id: id.into(),
        content_sha256: format!("{:x}", Sha256::digest(bytes)),
    }
}

fn implementation_sources(tool: RepresentationToolV1) -> Vec<(&'static str, &'static [u8])> {
    macro_rules! source {
        ($path:literal) => {
            ($path, include_bytes!($path).as_slice())
        };
    }
    // Shared closure for the renderer, signed planning source and current
    // authority, plus replay, features and source-bound reference admission.
    // Source bytes bind behavior without introducing functional imports.
    let mut sources = vec![
        source!("../Cargo.toml"),
        source!("../../../shared/Cargo.toml"),
        source!("lib.rs"),
        source!("representation_plan.rs"),
        source!("../../app/src/lib.rs"),
        source!("../../app/Cargo.toml"),
        source!("../../domain/Cargo.toml"),
        source!("../../store/Cargo.toml"),
        source!("../../../research-core/Cargo.toml"),
        source!("../../../research-core/cex-input/Cargo.toml"),
        source!("../../../research-core/manifest/Cargo.toml"),
        source!("../../../research-core/ml/Cargo.toml"),
        source!("../../../tools/collector/Cargo.toml"),
        source!("../../../market-core/core/Cargo.toml"),
        source!("../../../research-core/factor-dsl/Cargo.toml"),
        source!("../../../apps/backtest/Cargo.toml"),
        source!("../../../data-pipelines/Cargo.toml"),
        source!("../../../data-pipelines/core/Cargo.toml"),
        source!("../../../data-pipelines/adapters/adapter-binance/Cargo.toml"),
        source!("../../app/src/mission_render.rs"),
        source!("../../app/src/mission_runner.rs"),
        source!("../../app/src/data_mission.rs"),
        source!("../../app/src/mission_calendar.rs"),
        source!("../../app/src/representation_plan.rs"),
        source!("../../app/src/mission_dispatch.rs"),
        source!("../../app/src/mission_dispatch/admission.rs"),
        source!("../../app/src/mission_dispatch/admission/planning_view.rs"),
        source!("../../app/src/mission_dispatch/terminal.rs"),
        source!("../../app/src/mission_dispatch/platform_admission.rs"),
        source!("../../app/src/mission_dispatch/platform_admission/fixed_campaign.rs"),
        source!("../../app/src/mission_dispatch/platform_admission/signed_export.rs"),
        source!("../../app/src/mission_campaign.rs"),
        source!("../../app/src/mission_campaign/representation.rs"),
        source!("../../app/src/mission_campaign/prepared_inputs.rs"),
        source!("../../app/src/mission_campaign/preparation.rs"),
        source!("../../store/src/lib.rs"),
        source!("../../store/src/campaign_ledger/mod.rs"),
        source!("../../store/src/campaign_ledger/planning.rs"),
        source!("../../store/src/campaign_ledger/state.rs"),
        source!("../../store/src/campaign_ledger/study.rs"),
        source!("../../store/src/approval_revocations.rs"),
        source!("../../store/migrations/004_approval_revocations.sql"),
        source!("../../store/migrations/005_campaign_family_ledger.sql"),
        source!("../../store/migrations/006_campaign_study_ledger.sql"),
        source!("../../domain/src/lib.rs"),
        source!("../../domain/src/representation.rs"),
        source!("../../domain/src/campaign_horizon.rs"),
        source!("../../domain/src/mlp_training.rs"),
        source!("../../domain/src/evaluation_calendar.rs"),
        source!("../../domain/src/evaluation_partition.rs"),
        source!("../../domain/src/campaign_control.rs"),
        source!("../../domain/src/campaign_study.rs"),
        source!("../../domain/src/research_accelerator.rs"),
        source!("evaluation.rs"),
        source!("baselines.rs"),
        source!("baselines/classic.rs"),
        source!("baselines/fitting.rs"),
        source!("engines/mod.rs"),
        source!("engines/bayesian.rs"),
        source!("../../../research-core/ml/src/lib.rs"),
        source!("formula_evaluator.rs"),
        source!("formula_evaluator/holding_ledger.rs"),
        source!("../../domain/src/frozen_model.rs"),
        source!("../../../research-core/factor-dsl/src/lib.rs"),
        source!("../../../research-core/factor-dsl/src/model_program.rs"),
        source!("label_precheck.rs"),
        source!("model_metrics.rs"),
        source!("../../../tools/collector/src/bin/lob-pit-materializer.rs"),
        source!("../../../tools/collector/src/bin/lob-pit-materializer/market_encoder.rs"),
        source!("../../../market-core/core/src/book_features.rs"),
        source!("../../../market-core/core/src/lib.rs"),
        source!("../../../data-pipelines/core/src/lib.rs"),
        source!("../../../tools/collector/src/lib.rs"),
        source!("../../../apps/backtest/src/lib.rs"),
        source!("../../../apps/backtest/src/config.rs"),
        source!("../../../apps/backtest/src/event.rs"),
        source!("../../../data-pipelines/core/src/binance_lob_replay.rs"),
        source!("../../../data-pipelines/core/src/binance_market_tape.rs"),
        source!("../../../data-pipelines/core/src/binance_market_tape_artifact.rs"),
        source!("../../../data-pipelines/core/src/binance_reference_common.rs"),
        source!("../../../data-pipelines/core/src/binance_spot_reference.rs"),
        source!("../../../data-pipelines/core/src/binance_usdm_reference.rs"),
        source!("../../../data-pipelines/adapters/adapter-binance/src/reference.rs"),
        source!("../../../tools/collector/src/binance_usdm_reference_collector.rs"),
        source!("../../../tools/collector/src/polymarket_upload.rs"),
        source!("../../../tools/collector/src/binance_spot_reference_artifact.rs"),
        source!("../../../tools/collector/src/binance_usdm_reference_artifact.rs"),
        source!("../../../research-core/cex-input/src/feature_matrix.rs"),
        source!("../../../research-core/cex-input/src/ohlcv.rs"),
        source!("../../../research-core/cex-input/src/materialization.rs"),
        source!("../../../research-core/cex-input/src/market_sources.rs"),
        source!("../../../research-core/manifest/src/binance.rs"),
        source!("../../../research-core/manifest/src/source.rs"),
        source!("../../../research-core/manifest/src/lib.rs"),
        source!("../../../research-core/manifest/src/sequence.rs"),
        source!("../../../research-core/manifest/src/market_encoder.rs"),
        source!("../../../research-core/manifest/src/prepared_market.rs"),
        source!("../../../research-core/manifest/src/mlp_training.rs"),
        source!("../../../research-core/manifest/src/model.rs"),
        source!("../../../research-core/manifest/src/model/holding.rs"),
        source!("../../../research-core/manifest/src/model/prepared.rs"),
        source!("../../../research-core/manifest/src/model/numerical.rs"),
        source!("../../../research-core/cex-input/src/lib.rs"),
        source!("../../../research-core/cex-input/src/campaign.rs"),
        source!("../../../research-core/cex-input/src/data.rs"),
        source!("../../../research-core/cex-input/src/prepared.rs"),
        source!("../../../research-core/manifest/src/portable_network.rs"),
        source!("../../../data-pipelines/Cargo.lock"),
        source!("../../../research-core/Cargo.lock"),
    ];
    if matches!(
        tool,
        RepresentationToolV1::SolSequence | RepresentationToolV1::SolMarketEncoder
    ) {
        sources.extend([
            source!("sequence_study.rs"),
            source!("../../../research-core/cex-input/src/sequence_storage.rs"),
            source!("../../../research-core/ml/src/portable.rs"),
            source!("../../../research-core/ml/src/shared_input.rs"),
        ]);
    }
    match tool {
        RepresentationToolV1::SolSequence => sources.extend([
            source!("../../domain/src/sequence_study.rs"),
            source!("../../../research-core/cex-input/src/sequence.rs"),
            source!("../../../research-core/ml/src/sequence.rs"),
            source!("../../../research-core/ml/src/sequence/training.rs"),
            source!("../../../research-core/manifest/src/portable_sequence.rs"),
        ]),
        RepresentationToolV1::SolMarketEncoder => sources.extend([
            source!("market_encoder_study.rs"),
            source!("../../domain/src/market_encoder_study.rs"),
            source!("../../../research-core/cex-input/src/market_encoder.rs"),
            source!("../../../research-core/prepared-market-io/Cargo.toml"),
            source!("../../../research-core/prepared-market-io/src/lib.rs"),
            source!("../../../research-core/ml/src/market_encoder/mod.rs"),
            source!("../../../research-core/ml/src/market_encoder/artifacts.rs"),
            source!("../../../research-core/ml/src/market_encoder/network.rs"),
            source!("../../../research-core/ml/src/market_encoder/training.rs"),
            source!("../../../research-core/manifest/src/portable_market.rs"),
        ]),
        _ => {}
    }
    sources
}

fn source_reference(id: &str, sources: &[(&str, &[u8])]) -> CexResearchContentRefV1 {
    source_reference_for_build(
        id,
        sources,
        [
            u8::from(cfg!(feature = "kernel")),
            u8::from(cfg!(feature = "fitting")),
            u8::from(cfg!(feature = "llm")),
            u8::from(cfg!(debug_assertions)),
        ],
        [
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::env::consts::FAMILY,
        ],
    )
}

fn source_reference_for_build(
    id: &str,
    sources: &[(&str, &[u8])],
    features: [u8; 4],
    target: [&str; 3],
) -> CexResearchContentRefV1 {
    let mut digest = Sha256::new();
    digest.update(b"monday.representation-tool-sources.v2\0");
    digest.update(features);
    for target in target {
        digest.update((target.len() as u64).to_le_bytes());
        digest.update(target.as_bytes());
    }
    for (path, body) in sources {
        digest.update((path.len() as u64).to_le_bytes());
        digest.update(path.as_bytes());
        digest.update((body.len() as u64).to_le_bytes());
        digest.update(body);
    }
    CexResearchContentRefV1 {
        id: id.into(),
        content_sha256: format!("{:x}", digest.finalize()),
    }
}

fn implementation(tool: RepresentationToolV1) -> CexResearchContentRefV1 {
    let id = match tool {
        RepresentationToolV1::CapturedBookReplay
        | RepresentationToolV1::StaticTop5
        | RepresentationToolV1::LaggedContinuousOfi
        | RepresentationToolV1::AggregateTradeFlow => "lob-pit-materializer:captured-book-v1",
        RepresentationToolV1::SolSequence => "sol-sequence-study:v1",
        RepresentationToolV1::SolMarketEncoder => "sol-market-encoder-study:v1",
    };
    source_reference(id, &implementation_sources(tool))
}

/// All inputs remain declarations. Only the IO owner may derive them from verified raw handles.
pub fn propose_representation_comparison(
    data: &DataCapabilityV1,
    goal: &RepresentationGoalV1,
) -> Result<RepresentationPlanV1, String> {
    data.validate()?;
    goal.validate()?;
    if (
        data.venue.as_str(),
        data.market.as_str(),
        data.symbol.as_str(),
        data.view.family_id.as_str(),
    ) != (
        goal.venue.as_str(),
        goal.market.as_str(),
        goal.symbol.as_str(),
        goal.family_id.as_str(),
    ) {
        return Err("data instrument or planning family differs from frozen goal".into());
    }
    if !matches!(
        data.view.visibility,
        PlanningVisibilityV1::Training | PlanningVisibilityV1::Development
    ) {
        return Err("independent, sealed, meta certification and exposed terminal views cannot drive this family search".into());
    }
    if data.fields.iter().any(|field| {
        field.decision_ns < goal.window_start_ns
            || field.decision_ns > goal.window_end_ns
            || field.available_ns > goal.window_end_ns
    }) {
        return Err("field clock falls outside the frozen goal decision window".into());
    }
    let label_end = goal.label_end_ns()?;
    let rules_for_history = |history_ms: u64| {
        data.instrument_rules.as_ref().is_some_and(|rules| {
            goal.window_start_ns
                .checked_sub(history_ms * 1_000_000)
                .is_some_and(|start| rules.first_available_ns <= start)
                && rules.last_available_ns >= label_end
        })
    };
    let mut matches = Vec::new();
    for tool in [
        RepresentationToolV1::CapturedBookReplay,
        RepresentationToolV1::StaticTop5,
        RepresentationToolV1::LaggedContinuousOfi,
        RepresentationToolV1::AggregateTradeFlow,
        RepresentationToolV1::SolSequence,
        RepresentationToolV1::SolMarketEncoder,
    ] {
        let history_ms = match tool {
            RepresentationToolV1::LaggedContinuousOfi
            | RepresentationToolV1::SolSequence
            | RepresentationToolV1::SolMarketEncoder => 60_000,
            _ => 0,
        };
        let mut reasons = Vec::new();
        let raw_replay = tool == RepresentationToolV1::CapturedBookReplay;
        let required_depth = if raw_replay { 1 } else { 5 };
        // Recovery series stay separate. A lookback must fit wholly within one verified series.
        let covered = data.series.iter().any(|s| {
            goal.window_start_ns
                .checked_sub(history_ms * 1_000_000)
                .is_some_and(|start| {
                    s.start_available_ns <= start
                        && s.end_available_ns >= goal.window_end_ns
                        && (raw_replay || s.label_available_through_ns >= label_end)
                })
                && s.snapshots > 0
                && s.captured_seed_depth >= required_depth
                && match tool {
                    RepresentationToolV1::StaticTop5 | RepresentationToolV1::AggregateTradeFlow => {
                        matches!(
                            s.continuity,
                            BookContinuityV1::SnapshotOnly | BookContinuityV1::SequenceChecked
                        )
                    }
                    _ => s.continuity == BookContinuityV1::SequenceChecked && s.diffs > 0,
                }
        });
        if !covered {
            reasons.push(if raw_replay {
                "requires a positive-depth captured seed and its own replay window inside one sequence-checked series"
            } else {
                "requires captured Top5 seed, history, decision window and mature label coverage inside one suitable series; gaps and recovery seeds cannot be stitched"
            }.into());
        }
        if tool != RepresentationToolV1::CapturedBookReplay && !rules_for_history(history_ms) {
            reasons.push("registered materialization requires matching instrument-rule artifacts covering its history and label availability window".into());
        }
        if matches!(
            tool,
            RepresentationToolV1::AggregateTradeFlow
                | RepresentationToolV1::SolSequence
                | RepresentationToolV1::SolMarketEncoder
        ) && !data.aggregate_trade_direction
        {
            reasons.push("source lacks verified aggregate-trade aggressor direction".into());
        }
        if matches!(
            tool,
            RepresentationToolV1::SolSequence | RepresentationToolV1::SolMarketEncoder
        ) && !cfg!(feature = "fitting")
        {
            reasons.push("this executable does not enable the fitted Study entrypoints".into());
        }
        if matches!(
            tool,
            RepresentationToolV1::SolSequence | RepresentationToolV1::SolMarketEncoder
        ) && (goal.symbol != "SOLUSDT"
            || goal.market != "usdm"
            || goal.target_name != "forward_mid_return"
            || goal.labels.observation_frequency_millis != 1000
            || goal.labels.horizon_buckets != 30)
        {
            reasons.push("existing SOL Study supports Binance USD-M SOLUSDT, 24 channels, 60 x 1s context and a fixed 30s primary target; 5/10s are diagnostic labels only".into());
        }
        matches.push(ToolMatchV1 {
            tool,
            implementation: implementation(tool),
            history_ms,
            supported: reasons.is_empty(),
            reasons,
        });
    }
    let registry_sha256 = alpha_domain::canonical_json_hash(&(
        "representation-registry-v1",
        matches
            .iter()
            .map(|m| (&m.tool, &m.implementation, m.history_ms))
            .collect::<Vec<_>>(),
        STATIC_FIELDS,
        HISTORY_FIELDS,
        SequenceInputSpecV1::sol_lob(),
        include_str!("representation_plan.rs"),
    ))
    .map_err(|e| e.to_string())?;
    let has = |tool| matches.iter().any(|m| m.tool == tool && m.supported);
    // Materializations are not trials. Only the future native execution template
    // and accounting contract can resolve a scientific comparison's resources.
    let requested_resources = None;
    let observation_ns = goal
        .labels
        .observation_frequency_millis
        .checked_mul(1_000_000)
        .ok_or("observation cadence overflow")?;
    let maximum_rows = (goal.window_end_ns - goal.window_start_ns) / observation_ns + 1;
    let row_capacity_supported = registered_materialization_minimum_rows(&goal.labels)
        .is_ok_and(|minimum| maximum_rows >= minimum as u64);
    let renderer_supported = goal.target_name == "forward_mid_return"
        && goal.labels.observation_frequency_millis == 1000
        && alpha_domain::campaign_horizon::is_registered_1hz_horizon_buckets(
            goal.labels.horizon_buckets,
        )
        && matches!(
            (goal.market.as_str(), goal.symbol.as_str()),
            ("usdm", "BTCUSDT" | "SOLUSDT" | "BNBUSDT") | ("spot", "BTCUSDT")
        );
    let rules_cover_window = rules_for_history(60_000);
    let feasible = has(RepresentationToolV1::StaticTop5)
        && has(RepresentationToolV1::LaggedContinuousOfi)
        && has(RepresentationToolV1::AggregateTradeFlow)
        && renderer_supported
        && rules_cover_window
        && row_capacity_supported;
    let mut limitations = vec![
        "Raw declarations and hashes are not verification receipts or read permissions.".into(),
        "Captured L2 depth does not establish full venue depth, L3 queue position, or exact cancellations.".into(),
        "Diff quantities replace price-level quantities. The existing replay implements this rule.".into(),
        "Current H2 substitutes lagged OFI for aggregate trade imbalance; it does not add arbitrary fields.".into(),
        "Materialization must still verify per-row depth, availability, warmup and label maturity.".into(),
        "Plan output never authorizes dispatch, changes a finite grant allowlist, or debits a budget.".into(),
        "Scientific comparison resources are unresolved: two materializations are not two charged trials, and a statistical comparison family is not a budget reservation.".into(),
    ];
    if !renderer_supported {
        limitations.push(
            "Current H1/H2 renderer has no registered instrument, target, cadence or horizon for this goal.".into(),
        );
    }
    if !rules_cover_window {
        limitations.push("Verified instrument-rule artifacts must cover the same instrument, lookback and label availability window before materialization candidates are emitted.".into());
    }
    if !row_capacity_supported {
        limitations.push("Even the maximum one-second rows in this frozen goal cannot meet the registered Campaign renderer's shared partition/horizon floor.".into());
    }
    let materializations = if feasible {
        vec![
            RepresentationArmV1 {
                name: "registered_h1_snapshot_family".into(),
                fields: STATIC_FIELDS.map(str::to_string).to_vec(),
                history_ms: 0,
                tools: vec![
                    RepresentationToolV1::StaticTop5,
                    RepresentationToolV1::AggregateTradeFlow,
                ],
            },
            RepresentationArmV1 {
                name: "registered_h2_lagged_ofi_family".into(),
                fields: HISTORY_FIELDS.map(str::to_string).to_vec(),
                history_ms: 60_000,
                tools: vec![
                    RepresentationToolV1::CapturedBookReplay,
                    RepresentationToolV1::StaticTop5,
                    RepresentationToolV1::LaggedContinuousOfi,
                ],
            },
        ]
    } else {
        Vec::new()
    };
    let hypothesis = feasible.then(|| CexResearchHypothesisV1 {
        hypothesis_id: format!("representation-{}", &goal.goal.content_sha256[..16]),
        statement: "Compare the registered snapshot family with lagged continuous OFI under the same frozen target, model, scaling, costs and partitions.".into(),
        target: CexResearchHypothesisTargetV1 { name: goal.target_name.clone(), horizon: goal.labels.clone() },
        required_feature_families: vec!["h1_snapshot_top5".into(), "h2_cont_ofi_lag60s".into()],
        required_template_families: Vec::new(),
        falsification_tests: vec![CexResearchFalsificationTestV1 {
            test_id: "fixed_predictive_evaluator_and_post_cost_replay".into(),
            reject_when: "Reject when the precommitted evaluator finds no incremental prediction or the fixed cost replay is economically unusable; thresholds require native admission.".into(),
        }],
        source_evidence_ids: data.sources.iter().map(|v| v.id.clone()).collect(),
    });
    Ok(RepresentationPlanV1 {
        schema: REPRESENTATION_PLAN_SCHEMA.into(),
        capability_sha256: data.digest()?,
        goal_sha256: goal.digest()?,
        registry_sha256,
        status: if feasible {
            RepresentationPlanStatusV1::NoExecutableComparison
        } else {
            RepresentationPlanStatusV1::NoFeasibleComparison
        },
        goal: goal.clone(),
        matches,
        materializations,
        arms: Vec::new(),
        hypothesis,
        requested_resources,
        limitations,
    })
}

/// Recompute the registry and all matching outcomes. A deserialized plan cannot certify itself.
pub fn validate_representation_plan(
    plan: &RepresentationPlanV1,
    data: &DataCapabilityV1,
    goal: &RepresentationGoalV1,
) -> Result<(), String> {
    plan.validate_binding(data, goal)?;
    if &propose_representation_comparison(data, goal)? != plan {
        return Err("representation plan, fields, tools or resource requirements drifted".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alpha_domain::EvaluationLabelSpecV1;
    fn content(id: &str) -> CexResearchContentRefV1 {
        reference(id, id.as_bytes())
    }
    fn input() -> (DataCapabilityV1, RepresentationGoalV1) {
        let data = DataCapabilityV1 {
            schema: CAPABILITY_SCHEMA.into(),
            venue: "binance".into(),
            market: "usdm".into(),
            symbol: "BTCUSDT".into(),
            sources: vec![
                content("raw"),
                content("raw-manifest"),
                content("rule-data"),
                content("rule-manifest"),
            ],
            normalizer: content("normalizer"),
            series: vec![BookSeriesCapabilityV1 {
                session_id: "one".into(),
                start_available_ns: 1_000_000_000,
                end_available_ns: 30_000_000_000_000,
                label_available_through_ns: 31_000_000_000_000,
                snapshots: 1,
                diffs: 10,
                captured_seed_depth: 100,
                continuity: BookContinuityV1::SequenceChecked,
            }],
            fields: vec![FieldClockV1 {
                field: "book".into(),
                unit: "price_and_base_quantity".into(),
                event_ns: None,
                received_ns: 1_000_000_000,
                available_ns: 1_000_000_000,
                decision_ns: 61_000_000_000,
            }],
            aggregate_trade_direction: true,
            instrument_rules: Some(InstrumentRuleCoverageV1 {
                market: "usdm".into(),
                symbol: "BTCUSDT".into(),
                sources: vec![content("rule-data"), content("rule-manifest")],
                rules_identity_sha256: content("rules").content_sha256,
                first_available_ns: 1_000_000_000,
                last_available_ns: 31_000_000_000_000,
                max_gap_ns: 60_000_000_000,
            }),
            view: PlanningViewV1 {
                view: content("development"),
                family_id: "family".into(),
                visibility: PlanningVisibilityV1::Development,
                permission: content("read-permission"),
            },
        };
        let goal = RepresentationGoalV1 {
            goal: content("goal"),
            family_id: "family".into(),
            venue: "binance".into(),
            market: "usdm".into(),
            symbol: "BTCUSDT".into(),
            target_name: "forward_mid_return".into(),
            labels: EvaluationLabelSpecV1 {
                horizon_buckets: 30,
                observation_frequency_millis: 1000,
            },
            window_start_ns: 61_000_000_000,
            window_end_ns: 27_000_000_000_000,
            model: content("ridge"),
            scaling: content("train-scaler"),
            costs: content("costs"),
            partition: content("partition"),
            resource_limit: PlanningResourcesV1 {
                cpu_millis: 2000,
                memory_mib: 4096,
                wall_seconds: 900,
                trials: 2,
            },
        };
        (data, goal)
    }
    fn supported(plan: &RepresentationPlanV1, tool: RepresentationToolV1) -> bool {
        plan.matches.iter().any(|v| v.tool == tool && v.supported)
    }
    #[test]
    fn continuous_inputs_propose_registered_comparison_without_feature_hints() {
        let (data, goal) = input();
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        assert!(supported(&plan, RepresentationToolV1::CapturedBookReplay));
        assert!(supported(&plan, RepresentationToolV1::LaggedContinuousOfi));
        assert_eq!(plan.materializations.len(), 2);
        assert_eq!(plan.materializations[0].fields, STATIC_FIELDS);
        assert_eq!(plan.materializations[1].fields, HISTORY_FIELDS);
        assert_eq!(plan.goal, goal);
        assert_eq!(
            plan.status,
            RepresentationPlanStatusV1::NoExecutableComparison
        );
        validate_representation_plan(&plan, &data, &goal).unwrap();
    }
    #[test]
    fn snapshot_only_gaps_and_unseeded_diffs_never_match_history() {
        let (data, goal) = input();
        for continuity in [
            BookContinuityV1::SnapshotOnly,
            BookContinuityV1::Gap,
            BookContinuityV1::Unseeded,
        ] {
            let mut changed = data.clone();
            changed.series[0].continuity = continuity;
            if continuity == BookContinuityV1::SnapshotOnly {
                changed.series[0].diffs = 0;
            }
            let plan = propose_representation_comparison(&changed, &goal).unwrap();
            assert!(!supported(&plan, RepresentationToolV1::CapturedBookReplay));
            assert!(!supported(&plan, RepresentationToolV1::LaggedContinuousOfi));
            assert!(plan.materializations.is_empty());
            if continuity == BookContinuityV1::SnapshotOnly {
                assert!(supported(&plan, RepresentationToolV1::StaticTop5));
            }
        }
    }
    #[test]
    fn no_direction_cannot_propose_real_aggressor_or_sequence_family() {
        let (mut data, goal) = input();
        data.aggregate_trade_direction = false;
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        assert!(!supported(&plan, RepresentationToolV1::AggregateTradeFlow));
        assert!(!supported(&plan, RepresentationToolV1::SolSequence));
        assert!(supported(&plan, RepresentationToolV1::LaggedContinuousOfi));
        assert!(plan.materializations.is_empty());
    }
    #[test]
    fn future_availability_and_protected_views_are_rejected() {
        let (data, goal) = input();
        let mut future = data.clone();
        future.fields[0].available_ns = future.fields[0].decision_ns + 1;
        assert!(propose_representation_comparison(&future, &goal).is_err());
        for visibility in [
            PlanningVisibilityV1::IndependentValidation,
            PlanningVisibilityV1::StrategySealed,
            PlanningVisibilityV1::MetaCertification,
            PlanningVisibilityV1::ExposedTerminal,
        ] {
            let mut changed = data.clone();
            changed.view.visibility = visibility;
            assert!(propose_representation_comparison(&changed, &goal).is_err());
        }
    }
    #[test]
    fn recovery_boundaries_and_missing_lookback_do_not_get_stitched() {
        let (mut data, goal) = input();
        data.series[0].end_available_ns = goal.window_start_ns;
        let mut second = data.series[0].clone();
        second.session_id = "recovery".into();
        second.start_available_ns = goal.window_start_ns;
        second.end_available_ns = goal.window_end_ns;
        data.series.push(second);
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        assert!(!supported(&plan, RepresentationToolV1::LaggedContinuousOfi));
        assert!(plan.materializations.is_empty());
    }
    #[test]
    fn hashes_and_recomputation_reject_changed_data_goal_tool_and_columns() {
        let (data, goal) = input();
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        let mut changed_data = data.clone();
        changed_data.sources[0] = content("other-raw");
        assert!(validate_representation_plan(&plan, &changed_data, &goal).is_err());
        let mut changed_goal = goal.clone();
        changed_goal.labels.horizon_buckets = 10;
        assert_ne!(
            plan.digest().unwrap(),
            propose_representation_comparison(&data, &changed_goal)
                .unwrap()
                .digest()
                .unwrap()
        );
        assert!(validate_representation_plan(&plan, &data, &changed_goal).is_err());
        let mut changed_plan = plan.clone();
        changed_plan.matches[0].implementation = content("different-tool");
        assert!(validate_representation_plan(&changed_plan, &data, &goal).is_err());
        let mut changed_plan = plan.clone();
        changed_plan.materializations[1]
            .fields
            .push("unauthorized_column".into());
        assert!(validate_representation_plan(&changed_plan, &data, &goal).is_err());
    }
    #[test]
    fn resource_horizon_and_sol_scope_are_bounded() {
        let (mut data, mut goal) = input();
        goal.resource_limit.trials = 1;
        let unfunded = propose_representation_comparison(&data, &goal).unwrap();
        assert!(unfunded.arms.is_empty());
        assert!(unfunded.requested_resources.is_none());
        assert_eq!(unfunded.materializations.len(), 2);
        goal.resource_limit.trials = 2;
        goal.labels.horizon_buckets = 60;
        let longer_plan = propose_representation_comparison(&data, &goal).unwrap();
        assert_eq!(longer_plan.materializations.len(), 2);
        assert!(!supported(&longer_plan, RepresentationToolV1::SolSequence));
        goal.labels.horizon_buckets = 90;
        assert!(propose_representation_comparison(&data, &goal)
            .unwrap()
            .materializations
            .is_empty());
        assert!(!supported(
            &propose_representation_comparison(&data, &goal).unwrap(),
            RepresentationToolV1::SolSequence
        ));
        data.symbol = "SOLUSDT".into();
        data.instrument_rules.as_mut().unwrap().symbol = "SOLUSDT".into();
        goal.symbol = "SOLUSDT".into();
        goal.labels.horizon_buckets = 30;
        assert_eq!(
            supported(
                &propose_representation_comparison(&data, &goal).unwrap(),
                RepresentationToolV1::SolSequence
            ),
            cfg!(feature = "fitting")
        );
        assert_eq!(SequenceInputSpecV1::sol_lob().ordered_channels.len(), 24);
    }
    #[test]
    fn field_decision_and_availability_cannot_escape_the_frozen_goal_window() {
        let (data, goal) = input();
        let mut later = data.clone();
        later.fields[0].decision_ns = goal.window_end_ns + 1;
        later.fields[0].available_ns = goal.window_end_ns + 1;
        // The declaration is internally causal, but belongs to a future window.
        later.validate().unwrap();
        assert!(propose_representation_comparison(&later, &goal).is_err());
        later.fields[0].available_ns = data.fields[0].available_ns;
        assert!(propose_representation_comparison(&later, &goal).is_err());
        let mut earlier = data.clone();
        earlier.fields[0].decision_ns = goal.window_start_ns - 1;
        assert!(propose_representation_comparison(&earlier, &goal).is_err());
        let mut edge = data;
        edge.fields[0].available_ns = goal.window_end_ns;
        edge.fields[0].decision_ns = goal.window_end_ns;
        assert!(propose_representation_comparison(&edge, &goal).is_ok());
    }
    #[test]
    fn comparison_uses_the_registered_renderer_instrument_allowlist() {
        for (market, symbol, supported_instrument) in [
            ("usdm", "BTCUSDT", true),
            ("usdm", "SOLUSDT", true),
            ("usdm", "BNBUSDT", true),
            ("spot", "BTCUSDT", true),
            ("spot", "SOLUSDT", false),
            ("usdm", "ETHUSDT", false),
        ] {
            let (mut data, mut goal) = input();
            data.market = market.into();
            data.instrument_rules.as_mut().unwrap().market = market.into();
            goal.market = market.into();
            data.symbol = symbol.into();
            data.instrument_rules.as_mut().unwrap().symbol = symbol.into();
            goal.symbol = symbol.into();
            let plan = propose_representation_comparison(&data, &goal).unwrap();
            assert_eq!(
                !plan.materializations.is_empty(),
                supported_instrument,
                "{market}/{symbol}"
            );
            assert_eq!(plan.hypothesis.is_some(), supported_instrument);
        }
    }
    #[test]
    fn sol_diagnostic_horizons_are_not_registered_study_primary_targets() {
        let (mut data, mut goal) = input();
        data.symbol = "SOLUSDT".into();
        data.instrument_rules.as_mut().unwrap().symbol = "SOLUSDT".into();
        goal.symbol = "SOLUSDT".into();
        for horizon in [5, 10, 30] {
            goal.labels.horizon_buckets = horizon;
            let plan = propose_representation_comparison(&data, &goal).unwrap();
            for tool in [
                RepresentationToolV1::SolSequence,
                RepresentationToolV1::SolMarketEncoder,
            ] {
                assert_eq!(
                    supported(&plan, tool),
                    cfg!(feature = "fitting") && horizon == 30,
                    "{tool:?}/{horizon}"
                );
            }
        }
    }

    #[test]
    fn review_encoder_identity_covers_feature_and_target_materialization() {
        let (data, goal) = input();
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        let encoder = plan
            .matches
            .iter()
            .find(|tool| tool.tool == RepresentationToolV1::SolMarketEncoder)
            .unwrap();
        let sources = implementation_sources(RepresentationToolV1::SolMarketEncoder);
        let feature_path =
            "../../../tools/collector/src/bin/lob-pit-materializer/market_encoder.rs";
        let original = sources
            .iter()
            .find(|(path, _)| *path == feature_path)
            .unwrap()
            .1;
        let mut changed = original.to_vec();
        changed.extend_from_slice(b"\n// different encoder feature/target implementation\n");
        let mutated = sources
            .iter()
            .map(|&(path, body)| {
                (
                    path,
                    if path == feature_path {
                        changed.as_slice()
                    } else {
                        body
                    },
                )
            })
            .collect::<Vec<_>>();
        assert_ne!(
            encoder.implementation,
            source_reference(&encoder.implementation.id, &mutated)
        );
        let mut obsolete = plan;
        obsolete
            .matches
            .iter_mut()
            .find(|tool| tool.tool == RepresentationToolV1::SolMarketEncoder)
            .unwrap()
            .implementation = reference(
            "sol-market-encoder-study:v1",
            include_bytes!("market_encoder_study.rs"),
        );
        assert!(validate_representation_plan(&obsolete, &data, &goal).is_err());
    }

    #[test]
    fn review_only_canonical_forward_mid_return_can_emit_comparison_arms() {
        for symbol in ["BTCUSDT", "SOLUSDT"] {
            let (mut data, mut goal) = input();
            data.symbol = symbol.into();
            data.instrument_rules.as_mut().unwrap().symbol = symbol.into();
            goal.symbol = symbol.into();
            for target in ["mid_return", "unregistered_target"] {
                goal.target_name = target.into();
                let plan = propose_representation_comparison(&data, &goal).unwrap();
                assert!(plan.materializations.is_empty(), "{symbol}/{target}");
                assert!(plan.hypothesis.is_none());
                if symbol == "SOLUSDT" {
                    for tool in [
                        RepresentationToolV1::SolSequence,
                        RepresentationToolV1::SolMarketEncoder,
                    ] {
                        assert!(!supported(&plan, tool), "{tool:?}/{target}");
                    }
                }
            }
        }
    }
    #[test]
    fn json_claimed_verified_does_not_create_a_verified_capability() {
        let (data, goal) = input();
        let mut claimed = serde_json::to_value(&data).unwrap();
        claimed["verified"] = serde_json::json!(true);
        assert!(serde_json::from_value::<DataCapabilityV1>(claimed).is_err());
        assert_eq!(
            propose_representation_comparison(&data, &goal)
                .unwrap()
                .status,
            RepresentationPlanStatusV1::NoExecutableComparison
        );
    }

    #[test]
    fn review_sequence_identity_covers_channel_and_target_materialization() {
        let (data, goal) = input();
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        let sequence = plan
            .matches
            .iter()
            .find(|tool| tool.tool == RepresentationToolV1::SolSequence)
            .unwrap();
        let study_only = reference("sol-sequence-study:v1", include_bytes!("sequence_study.rs"));
        assert_ne!(sequence.implementation, study_only);
        let mut obsolete = plan;
        obsolete
            .matches
            .iter_mut()
            .find(|tool| tool.tool == RepresentationToolV1::SolSequence)
            .unwrap()
            .implementation = study_only;
        assert!(validate_representation_plan(&obsolete, &data, &goal).is_err());
    }

    #[test]
    fn materializer_change_invalidates_every_registered_tool_identity() {
        for tool in [
            RepresentationToolV1::CapturedBookReplay,
            RepresentationToolV1::StaticTop5,
            RepresentationToolV1::LaggedContinuousOfi,
            RepresentationToolV1::AggregateTradeFlow,
            RepresentationToolV1::SolSequence,
            RepresentationToolV1::SolMarketEncoder,
        ] {
            let sources = implementation_sources(tool);
            let materializer = "../../../tools/collector/src/bin/lob-pit-materializer.rs";
            let body = sources
                .iter()
                .find(|(path, _)| *path == materializer)
                .unwrap()
                .1;
            let mut changed = body.to_vec();
            changed.extend_from_slice(b"\n// different materializer semantics\n");
            let changed_sources = sources
                .iter()
                .map(|&(path, body)| {
                    (
                        path,
                        if path == materializer {
                            changed.as_slice()
                        } else {
                            body
                        },
                    )
                })
                .collect::<Vec<_>>();
            let actual = implementation(tool);
            assert_ne!(
                actual,
                source_reference(&actual.id, &changed_sources),
                "{tool:?}"
            );
        }
    }

    #[test]
    fn missing_or_short_rule_coverage_cannot_propose_materializations() {
        let (data, goal) = input();
        let mut missing = data.clone();
        missing.instrument_rules = None;
        assert!(propose_representation_comparison(&missing, &goal)
            .unwrap()
            .materializations
            .is_empty());
        let mut short = data.clone();
        short.instrument_rules.as_mut().unwrap().last_available_ns = goal.window_end_ns;
        assert!(propose_representation_comparison(&short, &goal)
            .unwrap()
            .materializations
            .is_empty());
        let mut late = data;
        late.instrument_rules.as_mut().unwrap().first_available_ns = goal.window_start_ns;
        assert!(propose_representation_comparison(&late, &goal)
            .unwrap()
            .materializations
            .is_empty());
    }

    #[test]
    fn review_two_materializations_are_not_a_funded_scientific_trial_comparison() {
        let (data, goal) = input();
        assert_eq!(goal.resource_limit.trials, 2);
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        assert!(plan.arms.is_empty());
        let report = serde_json::to_value(&plan).unwrap();
        assert_eq!(report["status"], "no_executable_comparison");
        assert!(report["requested_resources"].is_null());
    }

    #[test]
    fn review_shallow_books_keep_raw_replay_without_claiming_top5_materials() {
        for depth in 1..=4 {
            let (mut data, goal) = input();
            data.series[0].captured_seed_depth = depth;
            let plan = propose_representation_comparison(&data, &goal).unwrap();
            assert!(supported(&plan, RepresentationToolV1::CapturedBookReplay));
            for tool in [
                RepresentationToolV1::StaticTop5,
                RepresentationToolV1::LaggedContinuousOfi,
                RepresentationToolV1::AggregateTradeFlow,
                RepresentationToolV1::SolSequence,
                RepresentationToolV1::SolMarketEncoder,
            ] {
                assert!(!supported(&plan, tool), "{tool:?}/{depth}");
            }
            assert!(plan.materializations.is_empty());
            data.instrument_rules = None;
            assert!(supported(
                &propose_representation_comparison(&data, &goal).unwrap(),
                RepresentationToolV1::CapturedBookReplay
            ));
        }
    }

    #[test]
    fn decision_only_or_recovery_label_coverage_does_not_claim_mature_materials() {
        let (mut data, goal) = input();
        data.series[0].end_available_ns = goal.window_end_ns;
        data.series[0].label_available_through_ns = data.series[0].end_available_ns;
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        assert!(plan.materializations.is_empty());
        assert!(supported(&plan, RepresentationToolV1::CapturedBookReplay));
        let mut recovery = data.series[0].clone();
        recovery.session_id = "later-recovery".into();
        recovery.start_available_ns = data.series[0].end_available_ns + 1;
        recovery.end_available_ns = goal.label_end_ns().unwrap();
        recovery.label_available_through_ns = recovery.end_available_ns;
        data.series.push(recovery);
        assert!(propose_representation_comparison(&data, &goal)
            .unwrap()
            .materializations
            .is_empty());
    }

    #[test]
    fn label_endpoint_overflow_is_rejected_before_matching_or_tape_scanning() {
        let (data, goal) = input();
        let mut too_late = goal.clone();
        too_late.window_end_ns = u64::MAX - 1;
        assert!(too_late.validate().is_err());
        assert!(propose_representation_comparison(&data, &too_late).is_err());
        let mut too_wide = goal;
        too_wide.labels.observation_frequency_millis = u64::MAX;
        too_wide.labels.horizon_buckets = 1;
        assert!(too_wide.label_end_ns().is_err());
        assert!(propose_representation_comparison(&data, &too_wide).is_err());
    }

    #[test]
    fn review_registry_binds_campaign_renderer_loader_and_goal_contract() {
        let (data, goal) = input();
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        for dependency in [
            "../../app/src/mission_render.rs",
            "../../app/src/mission_runner.rs",
            "../../app/src/data_mission.rs",
            "../../domain/src/representation.rs",
            "../../domain/src/campaign_horizon.rs",
            "../../domain/src/evaluation_calendar.rs",
        ] {
            let tool = RepresentationToolV1::StaticTop5;
            let sources = implementation_sources(tool);
            let body = sources
                .iter()
                .find(|(path, _)| *path == dependency)
                .unwrap_or_else(|| panic!("unbound registered contract {dependency}"))
                .1;
            let mut changed = body.to_vec();
            changed.extend_from_slice(b"\n// changed registered renderer or contract condition\n");
            let changed_sources = sources
                .iter()
                .map(|&(path, body)| {
                    (
                        path,
                        if path == dependency {
                            changed.as_slice()
                        } else {
                            body
                        },
                    )
                })
                .collect::<Vec<_>>();
            let current = implementation(tool);
            let changed = source_reference(&current.id, &changed_sources);
            assert_ne!(current, changed, "{dependency}");
            let mut stale = plan.clone();
            stale
                .matches
                .iter_mut()
                .find(|entry| entry.tool == tool)
                .unwrap()
                .implementation = changed;
            assert!(validate_representation_plan(&stale, &data, &goal).is_err());
        }
    }

    #[test]
    fn review_production_tool_closure_ridge_solver() {
        assert_registered_dependency_bound(
            "engines/bayesian.rs",
            include_bytes!("engines/bayesian.rs"),
            &[
                RepresentationToolV1::SolSequence,
                RepresentationToolV1::SolMarketEncoder,
            ],
        );
    }

    #[test]
    fn review_production_tool_closure_market_entry() {
        assert_registered_dependency_bound(
            "sequence_study.rs",
            include_bytes!("sequence_study.rs"),
            &[RepresentationToolV1::SolMarketEncoder],
        );
    }

    #[test]
    fn review_production_tool_closure_backend() {
        assert_registered_dependency_bound(
            "../../../research-core/ml/src/lib.rs",
            include_bytes!("../../../research-core/ml/src/lib.rs"),
            &[
                RepresentationToolV1::SolSequence,
                RepresentationToolV1::SolMarketEncoder,
            ],
        );
    }

    #[test]
    fn review_production_tool_closure_routes_readers_and_model_contracts() {
        let all_tools = [
            RepresentationToolV1::CapturedBookReplay,
            RepresentationToolV1::StaticTop5,
            RepresentationToolV1::LaggedContinuousOfi,
            RepresentationToolV1::AggregateTradeFlow,
            RepresentationToolV1::SolSequence,
            RepresentationToolV1::SolMarketEncoder,
        ];
        for (path, body) in [
            (
                "representation_plan.rs",
                include_bytes!("representation_plan.rs").as_slice(),
            ),
            (
                "engines/mod.rs",
                include_bytes!("engines/mod.rs").as_slice(),
            ),
            (
                "engines/bayesian.rs",
                include_bytes!("engines/bayesian.rs").as_slice(),
            ),
            (
                "../../../research-core/ml/src/lib.rs",
                include_bytes!("../../../research-core/ml/src/lib.rs").as_slice(),
            ),
            ("lib.rs", include_bytes!("lib.rs").as_slice()),
            (
                "../../app/src/lib.rs",
                include_bytes!("../../app/src/lib.rs").as_slice(),
            ),
            (
                "formula_evaluator.rs",
                include_bytes!("formula_evaluator.rs").as_slice(),
            ),
            (
                "formula_evaluator/holding_ledger.rs",
                include_bytes!("formula_evaluator/holding_ledger.rs").as_slice(),
            ),
            (
                "../../domain/src/frozen_model.rs",
                include_bytes!("../../domain/src/frozen_model.rs").as_slice(),
            ),
            (
                "../../../research-core/factor-dsl/Cargo.toml",
                include_bytes!("../../../research-core/factor-dsl/Cargo.toml").as_slice(),
            ),
            (
                "../../../research-core/factor-dsl/src/lib.rs",
                include_bytes!("../../../research-core/factor-dsl/src/lib.rs").as_slice(),
            ),
            (
                "../../../research-core/factor-dsl/src/model_program.rs",
                include_bytes!("../../../research-core/factor-dsl/src/model_program.rs").as_slice(),
            ),
            (
                "../../../market-core/core/Cargo.toml",
                include_bytes!("../../../market-core/core/Cargo.toml").as_slice(),
            ),
            (
                "../../../market-core/core/src/lib.rs",
                include_bytes!("../../../market-core/core/src/lib.rs").as_slice(),
            ),
            (
                "../../../data-pipelines/core/src/lib.rs",
                include_bytes!("../../../data-pipelines/core/src/lib.rs").as_slice(),
            ),
            (
                "../../../tools/collector/src/lib.rs",
                include_bytes!("../../../tools/collector/src/lib.rs").as_slice(),
            ),
            (
                "../../../apps/backtest/Cargo.toml",
                include_bytes!("../../../apps/backtest/Cargo.toml").as_slice(),
            ),
            (
                "../../../apps/backtest/src/lib.rs",
                include_bytes!("../../../apps/backtest/src/lib.rs").as_slice(),
            ),
            (
                "../../../apps/backtest/src/config.rs",
                include_bytes!("../../../apps/backtest/src/config.rs").as_slice(),
            ),
            (
                "../../../apps/backtest/src/event.rs",
                include_bytes!("../../../apps/backtest/src/event.rs").as_slice(),
            ),
            (
                "../../../research-core/manifest/src/prepared_market.rs",
                include_bytes!("../../../research-core/manifest/src/prepared_market.rs").as_slice(),
            ),
            (
                "../../../shared/Cargo.toml",
                include_bytes!("../../../shared/Cargo.toml").as_slice(),
            ),
        ] {
            assert_registered_dependency_bound(path, body, &all_tools);
        }
        assert_registered_dependency_bound(
            "../../../research-core/cex-input/src/sequence_storage.rs",
            include_bytes!("../../../research-core/cex-input/src/sequence_storage.rs"),
            &[
                RepresentationToolV1::SolSequence,
                RepresentationToolV1::SolMarketEncoder,
            ],
        );
        assert_registered_dependency_bound(
            "../../../research-core/ml/src/sequence.rs",
            include_bytes!("../../../research-core/ml/src/sequence.rs"),
            &[RepresentationToolV1::SolSequence],
        );
        for (path, body) in [
            (
                "../../../research-core/ml/src/market_encoder/mod.rs",
                include_bytes!("../../../research-core/ml/src/market_encoder/mod.rs").as_slice(),
            ),
            (
                "../../../research-core/prepared-market-io/Cargo.toml",
                include_bytes!("../../../research-core/prepared-market-io/Cargo.toml").as_slice(),
            ),
            (
                "../../../research-core/prepared-market-io/src/lib.rs",
                include_bytes!("../../../research-core/prepared-market-io/src/lib.rs").as_slice(),
            ),
        ] {
            assert_registered_dependency_bound(
                path,
                body,
                &[RepresentationToolV1::SolMarketEncoder],
            );
        }
    }

    fn assert_registered_dependency_bound(
        dependency: &str,
        body: &[u8],
        tools: &[RepresentationToolV1],
    ) {
        let (data, goal) = input();
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        let mut changed = body.to_vec();
        changed.extend_from_slice(b"\n// changed registered tool production dependency\n");
        for &tool in tools {
            let entry = plan
                .matches
                .iter()
                .find(|entry| entry.tool == tool)
                .unwrap();
            let sources = implementation_sources(tool);
            let changed_sources = sources
                .iter()
                .map(|&(path, body)| {
                    (
                        path,
                        if path == dependency {
                            changed.as_slice()
                        } else {
                            body
                        },
                    )
                })
                .collect::<Vec<_>>();
            let changed = source_reference(&entry.implementation.id, &changed_sources);
            assert_ne!(entry.implementation, changed, "{tool:?}: {dependency}");
            let mut stale = plan.clone();
            stale
                .matches
                .iter_mut()
                .find(|entry| entry.tool == tool)
                .unwrap()
                .implementation = changed;
            assert!(validate_representation_plan(&stale, &data, &goal).is_err());
        }
    }

    #[test]
    fn shared_pit_jsonl_contract_bytes_invalidate_registered_implementations() {
        let tools = [
            RepresentationToolV1::CapturedBookReplay,
            RepresentationToolV1::StaticTop5,
            RepresentationToolV1::LaggedContinuousOfi,
            RepresentationToolV1::AggregateTradeFlow,
            RepresentationToolV1::SolSequence,
            RepresentationToolV1::SolMarketEncoder,
        ];
        for (path, body) in [
            (
                "../../../research-core/cex-input/src/feature_matrix.rs",
                include_bytes!("../../../research-core/cex-input/src/feature_matrix.rs").as_slice(),
            ),
            (
                "../../../research-core/cex-input/src/lib.rs",
                include_bytes!("../../../research-core/cex-input/src/lib.rs").as_slice(),
            ),
            (
                "../../../research-core/cex-input/Cargo.toml",
                include_bytes!("../../../research-core/cex-input/Cargo.toml").as_slice(),
            ),
        ] {
            assert_registered_dependency_bound(path, body, &tools);
        }
    }

    #[test]
    fn collector_pit_owner_identity_is_rejected_after_shared_input_migration() {
        let (data, goal) = input();
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        let current_path = "../../../research-core/cex-input/src/feature_matrix.rs";
        let legacy_path = "../../../tools/collector/src/feature_matrix.rs";
        for entry in &plan.matches {
            let sources = implementation_sources(entry.tool);
            assert_eq!(
                sources
                    .iter()
                    .filter(|(path, _)| *path == current_path)
                    .count(),
                1
            );
            assert!(!sources.iter().any(|(path, _)| *path == legacy_path));
            // Equal module bytes under the previous owner still have another identity.
            let legacy_sources = sources
                .iter()
                .map(|&(path, body)| {
                    (
                        if path == current_path {
                            legacy_path
                        } else {
                            path
                        },
                        body,
                    )
                })
                .collect::<Vec<_>>();
            let legacy = source_reference(&entry.implementation.id, &legacy_sources);
            assert_ne!(entry.implementation, legacy, "{:?}", entry.tool);
            let mut stale = plan.clone();
            stale
                .matches
                .iter_mut()
                .find(|candidate| candidate.tool == entry.tool)
                .unwrap()
                .implementation = legacy;
            assert!(validate_representation_plan(&stale, &data, &goal).is_err());
        }
    }

    #[test]
    fn representation_campaign_checker_change_invalidates_registered_tool_identities() {
        assert_registered_dependency_bound(
            "../../app/src/mission_campaign/representation.rs",
            include_bytes!("../../app/src/mission_campaign/representation.rs"),
            &[
                RepresentationToolV1::CapturedBookReplay,
                RepresentationToolV1::StaticTop5,
                RepresentationToolV1::LaggedContinuousOfi,
                RepresentationToolV1::AggregateTradeFlow,
                RepresentationToolV1::SolSequence,
                RepresentationToolV1::SolMarketEncoder,
            ],
        );
    }

    #[test]
    fn review_mlp_contract_domain_module_invalidates_registered_tool_identities() {
        assert_mlp_contract_identity_bound(
            "../../domain/src/mlp_training.rs",
            include_bytes!("../../domain/src/mlp_training.rs"),
        );
    }

    #[test]
    fn review_mlp_contract_manifest_module_invalidates_registered_tool_identities() {
        assert_mlp_contract_identity_bound(
            "../../../research-core/manifest/src/mlp_training.rs",
            include_bytes!("../../../research-core/manifest/src/mlp_training.rs"),
        );
    }

    fn assert_mlp_contract_identity_bound(dependency: &str, body: &[u8]) {
        let (data, goal) = input();
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        let mut changed = body.to_vec();
        changed.extend_from_slice(b"\n// changed renderer MLP admission or resolution contract\n");
        for entry in &plan.matches {
            let sources = implementation_sources(entry.tool);
            let changed_sources = sources
                .iter()
                .map(|&(path, body)| {
                    (
                        path,
                        if path == dependency {
                            changed.as_slice()
                        } else {
                            body
                        },
                    )
                })
                .collect::<Vec<_>>();
            let changed = source_reference(&entry.implementation.id, &changed_sources);
            assert_ne!(entry.implementation, changed, "{dependency}");
            let mut stale = plan.clone();
            stale
                .matches
                .iter_mut()
                .find(|stale| stale.tool == entry.tool)
                .unwrap()
                .implementation = changed;
            assert!(validate_representation_plan(&stale, &data, &goal).is_err());
        }
    }

    #[test]
    fn review_reference_origin_and_path_admission_dependencies_invalidate_old_plans() {
        let (data, goal) = input();
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        for dependency in [
            "../../../data-pipelines/adapters/adapter-binance/src/reference.rs",
            "../../../tools/collector/src/binance_usdm_reference_collector.rs",
            "../../../tools/collector/src/polymarket_upload.rs",
        ] {
            let tool = RepresentationToolV1::StaticTop5;
            let sources = implementation_sources(tool);
            let body = sources
                .iter()
                .find(|(path, _)| *path == dependency)
                .unwrap_or_else(|| panic!("unbound provenance admission dependency {dependency}"))
                .1;
            let mut changed = body.to_vec();
            changed.extend_from_slice(b"\n// changed source origin or artifact path admission\n");
            let changed_sources = sources
                .iter()
                .map(|&(path, body)| {
                    (
                        path,
                        if path == dependency {
                            changed.as_slice()
                        } else {
                            body
                        },
                    )
                })
                .collect::<Vec<_>>();
            let current = implementation(tool);
            let changed = source_reference(&current.id, &changed_sources);
            assert_ne!(current, changed, "{dependency}");
            let mut stale = plan.clone();
            stale
                .matches
                .iter_mut()
                .find(|entry| entry.tool == tool)
                .unwrap()
                .implementation = changed;
            assert!(validate_representation_plan(&stale, &data, &goal).is_err());
        }
    }

    #[test]
    fn signed_planning_authority_changes_invalidate_every_registered_tool() {
        let (data, goal) = input();
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        for dependency in [
            "../../app/src/mission_campaign/preparation.rs",
            "../../app/src/mission_dispatch/terminal.rs",
            "../../app/src/mission_dispatch/platform_admission.rs",
            "../../app/src/mission_dispatch/platform_admission/fixed_campaign.rs",
            "../../app/src/mission_dispatch/platform_admission/signed_export.rs",
            "evaluation.rs",
            "../../domain/src/research_accelerator.rs",
            "../../app/src/representation_plan.rs",
            "../../app/src/mission_dispatch.rs",
            "../../app/src/mission_dispatch/admission.rs",
            "../../app/src/mission_dispatch/admission/planning_view.rs",
            "../../app/src/mission_campaign.rs",
            "../../app/src/mission_campaign/prepared_inputs.rs",
            "../../store/Cargo.toml",
            "../../store/src/lib.rs",
            "../../store/src/campaign_ledger/mod.rs",
            "../../store/src/campaign_ledger/planning.rs",
            "../../store/src/campaign_ledger/state.rs",
            "../../store/src/campaign_ledger/study.rs",
            "../../store/src/approval_revocations.rs",
            "../../store/migrations/004_approval_revocations.sql",
            "../../store/migrations/005_campaign_family_ledger.sql",
            "../../store/migrations/006_campaign_study_ledger.sql",
            "../../domain/src/campaign_control.rs",
            "../../domain/src/campaign_study.rs",
            "../../../research-core/cex-input/src/lib.rs",
            "../../../research-core/cex-input/src/campaign.rs",
            "../../../research-core/cex-input/src/data.rs",
            "../../../research-core/cex-input/src/prepared.rs",
        ] {
            for entry in &plan.matches {
                let sources = implementation_sources(entry.tool);
                let body = sources
                    .iter()
                    .find(|(path, _)| *path == dependency)
                    .unwrap_or_else(|| panic!("unbound signed planning dependency {dependency}"))
                    .1;
                let mut changed = body.to_vec();
                changed
                    .extend_from_slice(b"\n// changed signed planning authority or projection\n");
                let changed_sources = sources
                    .iter()
                    .map(|&(path, body)| {
                        (
                            path,
                            if path == dependency {
                                changed.as_slice()
                            } else {
                                body
                            },
                        )
                    })
                    .collect::<Vec<_>>();
                let changed = source_reference(&entry.implementation.id, &changed_sources);
                assert_ne!(entry.implementation, changed, "{dependency}");
                let mut stale = plan.clone();
                stale
                    .matches
                    .iter_mut()
                    .find(|stale| stale.tool == entry.tool)
                    .unwrap()
                    .implementation = changed;
                assert!(validate_representation_plan(&stale, &data, &goal).is_err());
            }
        }
    }

    #[test]
    fn review_tool_identity_binds_manifests_and_actual_fitting_availability() {
        let (mut data, mut goal) = input();
        data.symbol = "SOLUSDT".into();
        data.instrument_rules.as_mut().unwrap().symbol = "SOLUSDT".into();
        goal.symbol = "SOLUSDT".into();
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        for tool in [
            RepresentationToolV1::SolSequence,
            RepresentationToolV1::SolMarketEncoder,
        ] {
            assert_eq!(supported(&plan, tool), cfg!(feature = "fitting"));
            let sources = implementation_sources(tool);
            assert!(sources.iter().any(|(path, _)| *path == "../Cargo.toml"));
            assert!(sources
                .iter()
                .any(|(path, _)| *path == "../../app/Cargo.toml"));
        }
    }

    #[test]
    fn review_short_goal_cannot_claim_registered_renderer_row_capacity() {
        let (data, mut goal) = input();
        goal.window_end_ns = 180_000_000_000;
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        assert!(plan.materializations.is_empty());
        assert!(plan.hypothesis.is_none());
        assert_eq!(
            plan.status,
            RepresentationPlanStatusV1::NoFeasibleComparison
        );
        assert!(supported(&plan, RepresentationToolV1::CapturedBookReplay));
    }

    #[test]
    fn registered_row_floor_has_exact_horizon_boundaries_and_checked_parameters() {
        for horizon in [5, 10, 30, 60, 180, 300] {
            let (data, mut goal) = input();
            goal.labels.horizon_buckets = horizon;
            let minimum = registered_materialization_minimum_rows(&goal.labels).unwrap();
            goal.window_end_ns = goal.window_start_ns + (minimum as u64 - 1) * 1_000_000_000;
            assert_eq!(
                propose_representation_comparison(&data, &goal)
                    .unwrap()
                    .materializations
                    .len(),
                2
            );
            goal.window_end_ns -= 1;
            assert!(propose_representation_comparison(&data, &goal)
                .unwrap()
                .materializations
                .is_empty());
        }
        assert_eq!(
            campaign_minimum_rows(10, 5).unwrap(),
            CAMPAIGN_DEFAULT_MIN_ROWS
        );
        assert!(campaign_minimum_rows(usize::MAX, 5).is_err());
        assert!(campaign_minimum_rows(10, usize::MAX).is_err());
    }

    #[test]
    fn compiled_feature_variation_cannot_validate_as_the_current_executable() {
        let (data, goal) = input();
        let plan = propose_representation_comparison(&data, &goal).unwrap();
        let tool = RepresentationToolV1::SolSequence;
        let current = implementation(tool);
        let mut flags = [
            u8::from(cfg!(feature = "kernel")),
            u8::from(cfg!(feature = "fitting")),
            u8::from(cfg!(feature = "llm")),
            u8::from(cfg!(debug_assertions)),
        ];
        flags[1] ^= 1;
        let foreign = source_reference_for_build(
            &current.id,
            &implementation_sources(tool),
            flags,
            [
                std::env::consts::OS,
                std::env::consts::ARCH,
                std::env::consts::FAMILY,
            ],
        );
        assert_ne!(current, foreign);
        let mut stale = plan;
        stale
            .matches
            .iter_mut()
            .find(|entry| entry.tool == tool)
            .unwrap()
            .implementation = foreign;
        assert!(validate_representation_plan(&stale, &data, &goal).is_err());
    }
}
