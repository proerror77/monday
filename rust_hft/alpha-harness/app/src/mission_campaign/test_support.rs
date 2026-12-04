//! Pure request fixtures shared by operator admission and scientific tests.
use super::*;
pub(super) fn valid_request() -> CampaignRequest {
    const TEST_ROOT: &str =
        "https://monday-lob-apne1-1045353359.oss-ap-northeast-1-internal.aliyuncs.com/research";
    let research_plan = CexCampaignResearchPlanV1::canonical();
    let round_identity = CampaignRoundIdentityV1 {
        schema_version: CAMPAIGN_ROUND_IDENTITY_SCHEMA_V1.to_string(),
        data_window_hours: CAMPAIGN_DATA_WINDOW_HOURS,
        data_fingerprint_sha256: campaign_data_fingerprint_sha256(
            &"f".repeat(64),
            &"b".repeat(40),
            &"1".repeat(64),
            &"2".repeat(64),
            &"3".repeat(64),
            &"4".repeat(64),
        )
        .unwrap(),
        image_identity: "1".repeat(64),
        build_source_revision: "a".repeat(40),
    };
    let mut request = CampaignRequest {
        prepared_inputs: None,
        schema_version: CAMPAIGN_REQUEST_SCHEMA_V5.to_string(),
        campaign_id: String::new(),
        build_source_revision: "a".repeat(40),
        image_identity: "1".repeat(64),
        campaign_inputs_sha256: "f".repeat(64),
        producer_source_revision: "b".repeat(40),
        producer_image_identity: "e".repeat(64),
        research_plan: research_plan.clone(),
        study_proposal: None,
        feature_url: format!("{TEST_ROOT}/features.jsonl"),
        feature_sha256: "1".repeat(64),
        materialization_url: format!("{TEST_ROOT}/materialization.json"),
        materialization_sha256: "2".repeat(64),
        replay_artifact_url: format!("{TEST_ROOT}/replay.parquet"),
        replay_artifact_sha256: "3".repeat(64),
        replay_manifest_url: format!("{TEST_ROOT}/replay-manifest.json"),
        replay_manifest_sha256: "4".repeat(64),
        holdout_id: "cex-holdout-test".to_string(),
        declared_total_trials: declared_total_trials_for_rounds(&research_plan, 2).unwrap(),
        rounds: vec![
            CampaignRoundRequest {
                round_id: "r1".to_string(),
                seed: 11,
                identity: round_identity.clone(),
                mission_put_url: format!(
                    "{TEST_ROOT}/campaign-id=placeholder/round=r1/mission.json"
                ),
                mission_readback_url: format!(
                    "{TEST_ROOT}/campaign-id=placeholder/round=r1/mission.json?readback=1"
                ),
                result_put_url: format!("{TEST_ROOT}/campaign-id=placeholder/round=r1/results.zip"),
                result_readback_url: format!(
                    "{TEST_ROOT}/campaign-id=placeholder/round=r1/results.zip?readback=1"
                ),
            },
            CampaignRoundRequest {
                round_id: "r2".to_string(),
                seed: 17,
                identity: round_identity,
                mission_put_url: format!(
                    "{TEST_ROOT}/campaign-id=placeholder/round=r2/mission.json"
                ),
                mission_readback_url: format!(
                    "{TEST_ROOT}/campaign-id=placeholder/round=r2/mission.json?readback=1"
                ),
                result_put_url: format!("{TEST_ROOT}/campaign-id=placeholder/round=r2/results.zip"),
                result_readback_url: format!(
                    "{TEST_ROOT}/campaign-id=placeholder/round=r2/results.zip?readback=1"
                ),
            },
        ],
        holdout_claim_put_url: String::new(),
        holdout_claim_readback_url: String::new(),
        campaign_result_put_url: format!(
            "{TEST_ROOT}/campaign-id=placeholder/campaign-result.json"
        ),
        campaign_result_readback_url: format!(
            "{TEST_ROOT}/campaign-id=placeholder/campaign-result.json?readback=1"
        ),
    };
    request.campaign_id = expected_campaign_id(&request).unwrap();
    for round in &mut request.rounds {
        round.mission_put_url = format!(
            "{TEST_ROOT}/campaign-id={}/round={}/mission.json",
            request.campaign_id, round.round_id
        );
        round.mission_readback_url = format!(
            "{TEST_ROOT}/campaign-id={}/round={}/mission.json?readback=1",
            request.campaign_id, round.round_id
        );
        round.result_put_url = format!(
            "{TEST_ROOT}/campaign-id={}/round={}/results.zip",
            request.campaign_id, round.round_id
        );
        round.result_readback_url = format!(
            "{TEST_ROOT}/campaign-id={}/round={}/results.zip?readback=1",
            request.campaign_id, round.round_id
        );
    }
    request.holdout_claim_put_url = cex_global_holdout_claim_object(&request.holdout_id).unwrap();
    request.holdout_claim_readback_url = request.holdout_claim_put_url.clone();
    request.campaign_result_put_url = format!(
        "{TEST_ROOT}/campaign-id={}/campaign-result.json",
        request.campaign_id
    );
    request.campaign_result_readback_url = format!(
        "{TEST_ROOT}/campaign-id={}/campaign-result.json?readback=1",
        request.campaign_id
    );
    request
}

pub(super) fn paired_mlp_plan_for_tests() -> alpha_domain::CexMlpTrainingPlanV1 {
    use alpha_domain::mlp_training::CexMlpInitializationV1;
    alpha_domain::CexMlpTrainingPlanV1 {
        schema_version: "cex-mlp-training-plan-v1".into(),
        updates: 64,
        target_scale: hft_research_manifest::mlp_training::MlpTargetScaleV1::TrainStandardized,
        optimization: None,
        initializations: [(7, vec![71, 72, 73]), (11, vec![111, 112, 113])]
            .into_iter()
            .map(|(seed, fold_seeds)| {
                (
                    seed,
                    CexMlpInitializationV1 {
                        fold_seeds,
                        expected_factor_ids: vec!["cex-factor-1".into()],
                        expected_factor_columns_sha256: "a".repeat(64),
                    },
                )
            })
            .collect(),
    }
}

pub(crate) fn rebind_materialization_feature_artifact(
    materialization_path: &Path,
    feature_path: &Path,
) {
    let feature_sha256 = hft_research_artifacts::sha256_file(feature_path).unwrap();
    let mut materialization: serde_json::Value =
        serde_json::from_slice(&std::fs::read(materialization_path).unwrap()).unwrap();
    materialization["artifact_sha256"] = serde_json::json!(feature_sha256.clone());
    materialization["snapshot"]["feature_artifact_sha256"] = serde_json::json!(feature_sha256);
    let snapshot: hft_research_manifest::CexReplaySnapshotV5 =
        serde_json::from_value(materialization["snapshot"].clone()).unwrap();
    materialization["snapshot_sha256"] = serde_json::json!(snapshot.sha256());
    std::fs::write(
        materialization_path,
        serde_json::to_vec_pretty(&materialization).unwrap(),
    )
    .unwrap();
}

pub(crate) fn empty_factor_bank_negative_result_bytes(request: &CampaignRequest) -> Vec<u8> {
    let request_sha256 = hex::encode(Sha256::digest(serialize_request(request).unwrap()));
    let factor_attempts = request.research_plan.max_candidates().unwrap();
    let result = CampaignResultV1 {
        schema_version: CAMPAIGN_RESULT_SCHEMA_V8.to_string(),
        campaign_id: request.campaign_id.clone(),
        request_sha256: request_sha256.clone(),
        build_source_revision: request.build_source_revision.clone(),
        image_identity: request.image_identity.clone(),
        campaign_inputs_sha256: request.campaign_inputs_sha256.clone(),
        producer_source_revision: request.producer_source_revision.clone(),
        producer_image_identity: request.producer_image_identity.clone(),
        research_plan_sha256: request.research_plan.content_hash().unwrap(),
        learning_directive: request.research_plan.learning_directive.clone(),
        learning_directive_sha256: request
            .research_plan
            .learning_directive
            .as_ref()
            .map(CexCampaignLearningDirectiveV1::content_hash)
            .transpose()
            .unwrap(),
        search_policy_revision: Some(request.research_plan.search_policy_revision.clone()),
        holdout_id: request.holdout_id.clone(),
        declared_total_trials: request.declared_total_trials,
        consumed_trials: factor_attempts * request.rounds.len(),
        stop_rule: STOP_RULE_V2.to_string(),
        termination_reason: "campaign_no_candidate".to_string(),
        rounds: request
            .rounds
            .iter()
            .map(|round| CampaignMissionLedgerV1 {
                round_id: round.round_id.clone(),
                seed: round.seed,
                identity: round.identity.clone(),
                mission_id: format!("mission-{}", round.round_id),
                mission_sha256: "5".repeat(64),
                request_sha256: Some(request_sha256.clone()),
                result_bundle_sha256: "6".repeat(64),
                result_readback_bundle_sha256: "6".repeat(64),
                replay_receipt_id: None,
                replay_gate_passed: Some(false),
                supervised_candidate_id: None,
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
                consumed_trials: factor_attempts,
                termination_reason: "no_passing_supervised_model".to_string(),
                feedback: CampaignRoundFeedbackV1 {
                    calendar_validation: None,
                    factor_attempts,
                    model_attempts: None,
                    accepted_factors: 0,
                    factors: (0..factor_attempts)
                        .map(|index| CampaignFactorFeedbackV1 {
                            factor_signature_sha256: format!("{index:064x}"),
                            source_features: vec!["book_imbalance".to_string()],
                            rejection_codes: vec![CexFactorRejectionCodeV1::EvaluationFailed],
                            evaluation: None,
                        })
                        .collect(),
                    baseline_gate_passed: false,
                    baseline_failure_codes: vec![CexBaselineFailureCodeV1::EmptyFactorBank],
                    ridge: None,
                    cart: None,
                    burn: None,
                    supervised_ridge: None,
                    supervised_cart: None,
                    supervised_burn: None,
                    supervised_selected: None,
                    supervised_selected_evaluation_proof: None,
                    supervised_selected_candidate_id: None,
                    supervised_replay: None,
                },
            })
            .collect(),
        selected_round_id: None,
        selected_candidate_id: None,
        selected_candidate_content_hash: None,
        finalization: None,
    };
    serde_json::to_vec(&result).unwrap()
}

pub(crate) fn write_campaign_replay_fixture(
    root: &Path,
    feature_path: &Path,
    materialization_path: &Path,
    replay_tracks_features: bool,
) -> (PathBuf, PathBuf) {
    use parquet::{
        data_type::{ByteArray, ByteArrayType, Int64Type},
        file::{
            properties::WriterProperties,
            writer::{SerializedFileWriter, SerializedRowGroupWriter},
        },
        schema::parser::parse_message_type,
    };
    use std::sync::Arc;

    const MESSAGE: &str = "
message binance_replay {
  REQUIRED INT64 timestamp_us;
  REQUIRED INT64 sequence;
  REQUIRED BINARY event (UTF8);
  REQUIRED BINARY payload_json (UTF8);
}
";
    fn replay_book_levels(mid: f64, quantity: &str) -> serde_json::Value {
        let bids = (1..=5)
            .map(|offset| {
                [
                    format!("{:.8}", mid - f64::from(offset)),
                    quantity.to_string(),
                ]
            })
            .collect::<Vec<_>>();
        let asks = (1..=5)
            .map(|offset| {
                [
                    format!("{:.8}", mid + f64::from(offset)),
                    quantity.to_string(),
                ]
            })
            .collect::<Vec<_>>();
        serde_json::json!({"bids": bids, "asks": asks})
    }

    fn replay_book_delta(previous_mid: f64, current_mid: f64) -> serde_json::Value {
        let previous = replay_book_levels(previous_mid, "0");
        let current = replay_book_levels(current_mid, "10");
        let mut bids = previous["bids"].as_array().unwrap().clone();
        bids.extend(current["bids"].as_array().unwrap().iter().cloned());
        let mut asks = previous["asks"].as_array().unwrap().clone();
        asks.extend(current["asks"].as_array().unwrap().iter().cloned());
        serde_json::json!({"bids": bids, "asks": asks})
    }

    fn write_replay_i64_column(group: &mut SerializedRowGroupWriter<'_, File>, values: &[i64]) {
        let mut column = group.next_column().unwrap().unwrap();
        column
            .typed::<Int64Type>()
            .write_batch(values, None, None)
            .unwrap();
        column.close().unwrap();
    }

    fn write_replay_utf8_column(group: &mut SerializedRowGroupWriter<'_, File>, values: &[String]) {
        let values = values
            .iter()
            .map(|value| ByteArray::from(value.as_str()))
            .collect::<Vec<_>>();
        let mut column = group.next_column().unwrap().unwrap();
        column
            .typed::<ByteArrayType>()
            .write_batch(&values, None, None)
            .unwrap();
        column.close().unwrap();
    }

    let rows = crate::mission_render::tests::read_feature_rows(feature_path);
    let materialization: serde_json::Value =
        serde_json::from_slice(&std::fs::read(materialization_path).unwrap()).unwrap();
    let source_revision = materialization["source_revision"]
        .as_str()
        .unwrap()
        .to_string();
    let source_segments = materialization["source_segments"].as_array().unwrap();
    let source_content_sha256 = source_segments[0]["sha256"].as_str().unwrap().to_string();
    let source_manifest_sha256 = source_segments[0]["collector_manifest_sha256"]
        .as_str()
        .unwrap()
        .to_string();
    let source_start_ns = source_segments[0]["start_received_at_ns"].as_u64().unwrap();
    let source_end_ns = source_segments[0]["end_received_at_ns"].as_u64().unwrap();
    let source_events = source_segments[0]["events"].as_u64().unwrap();
    let initial_mid = if replay_tracks_features {
        rows[0].features["mid_price"]
    } else {
        60_000.0
    };
    let initial_levels = replay_book_levels(initial_mid, "10");
    let mut previous_mid = initial_mid;
    let mut timestamps = Vec::with_capacity(rows.len() + 2);
    let mut sequences = Vec::with_capacity(rows.len() + 2);
    let mut events = Vec::with_capacity(rows.len() + 2);
    let mut payloads = Vec::with_capacity(rows.len() + 2);
    for (index, row) in rows.iter().enumerate() {
        if index == 0 {
            timestamps.push(
                i64::try_from(
                    source_start_ns / 1_000 + u64::from(!source_start_ns.is_multiple_of(1_000)),
                )
                .unwrap(),
            );
            sequences.push(1);
            events.push("snapshot".to_string());
            payloads.push(serde_json::to_string(&initial_levels).unwrap());
        }
        let current_mid = if replay_tracks_features {
            row.features["mid_price"]
        } else {
            initial_mid
        };
        let update = if replay_tracks_features && index > 0 {
            replay_book_delta(previous_mid, current_mid)
        } else {
            replay_book_levels(current_mid, "10")
        };
        timestamps.push(row.feature_available_time.timestamp_micros() + 100);
        sequences.push(i64::try_from(index + 2).unwrap());
        events.push("l2_update".to_string());
        payloads.push(serde_json::to_string(&update).unwrap());
        previous_mid = current_mid;
    }
    timestamps.push(rows.last().unwrap().label_available_time.timestamp_micros() + 100);
    sequences.push(i64::try_from(timestamps.len()).unwrap());
    events.push("l2_update".to_string());
    payloads.push(serde_json::to_string(&replay_book_levels(previous_mid, "10")).unwrap());
    let temporary_artifact = root.join("replay.parquet");
    let schema = Arc::new(parse_message_type(MESSAGE).unwrap());
    let properties = Arc::new(WriterProperties::builder().build());
    let mut writer = SerializedFileWriter::new(
        File::create(&temporary_artifact).unwrap(),
        schema,
        properties,
    )
    .unwrap();
    let mut group = writer.next_row_group().unwrap();
    write_replay_i64_column(&mut group, &timestamps);
    write_replay_i64_column(&mut group, &sequences);
    write_replay_utf8_column(&mut group, &events);
    write_replay_utf8_column(&mut group, &payloads);
    group.close().unwrap();
    writer.close().unwrap();
    let replay_artifact_sha256 = hft_research_artifacts::sha256_file(&temporary_artifact).unwrap();
    let replay_artifact_path = root.join(format!("{replay_artifact_sha256}.parquet"));
    std::fs::rename(&temporary_artifact, &replay_artifact_path).unwrap();
    let replay_manifest = serde_json::json!({
        "dataset_kind": "backtest_canonical_replay_parquet",
        "schema_version": "binance-replay-parquet-v1",
        "format": "parquet",
        "parquet_schema": "timestamp_us:int64,sequence:int64,event:utf8,payload_json:utf8",
        "mission_id": materialization["mission_id"],
        "market": materialization["market"],
        "symbol": materialization["symbol"],
        "dataset": "binance_usdm_lob",
        "modalities": ["lob"],
        "source_revision": source_revision,
        "source_segments": [{
            "file": "segment.jsonl.zst",
            "sha256": source_content_sha256,
            "collector_manifest_sha256": source_manifest_sha256,
            "success_marker_sha256": hex::encode(Sha256::digest(format!("{source_content_sha256}\n"))),
            "start_received_at_ns": source_start_ns,
            "end_received_at_ns": source_end_ns,
            "events": source_events
        }],
        "rows": timestamps.len(),
        "first_event_time_us": timestamps[0],
        "last_event_time_us": *timestamps.last().unwrap(),
        "sequence_start": 1,
        "sequence_end": timestamps.len(),
        "artifact_path": replay_artifact_path.file_name().unwrap().to_str().unwrap(),
        "artifact_sha256": &replay_artifact_sha256,
        "point_in_time": true
    });
    let replay_manifest_path = root.join("replay-manifest.json");
    std::fs::write(
        &replay_manifest_path,
        serde_json::to_vec_pretty(&replay_manifest).unwrap(),
    )
    .unwrap();
    (replay_artifact_path, replay_manifest_path)
}

pub(crate) fn finalize_with_local_prepared_readback(
    args: CampaignFinalizeArgs,
    input_root: &Path,
) -> anyhow::Result<()> {
    use hft_cex_research_input::{campaign::CampaignPreparedInputsV1, prepared::AcquiredBlocks};

    finalize_with_native_readback(args, |observed, expected_sha| {
        let reference = observed
            .prepared_inputs
            .as_ref()
            .context("missing frozen prepared collection")?;
        let collection_path = input_root.join(format!(
            "native-prepared/{}.json",
            reference.collection_sha256
        ));
        let collection: CampaignPreparedInputsV1 =
            serde_json::from_slice(&std::fs::read(&collection_path)?)?;
        let mut blocks = std::collections::BTreeMap::new();
        for sha in reference.block_urls.keys() {
            let block_path = input_root.join(format!("native-prepared/{sha}.mondaybin"));
            blocks.insert(sha.clone(), std::fs::read(&block_path)?);
        }
        prepared_inputs::inspect_finalized_campaign_prepared_inputs(
            observed,
            expected_sha,
            collection,
            &mut AcquiredBlocks { bytes: blocks },
            1024 * 1024 * 1024,
        )
    })
}
