#![forbid(unsafe_code)]

use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use flate2::read::GzDecoder;
use hft_model_runtime::gbdt::{sha256_hex, LightGbmEnsembleV1, LIGHTGBM_ENSEMBLE_SCHEMA_V1};
use serde::Deserialize;

const EXPECTED_SPEC_SHA256: &str =
    "85064ca4eb9854e17fead1ff3be4df60de17e1c6cd55dd002963c6dd0416bc7b";
const EXPECTED_MODEL_SHA256: &str =
    "409dbab56900f6d5d5ff0d982baedb0107f7ce83a64da2bc2a9b85aa91cd01da";

#[derive(Debug, Deserialize)]
struct ParitySpec {
    schema_version: String,
    model_id: String,
    model_sha256: String,
    feature_contract: FeatureContract,
    golden_vectors: Vec<GoldenVector>,
}

#[derive(Debug, Deserialize)]
struct FeatureContract {
    n_features: usize,
    feature_names: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct GoldenVector {
    name: String,
    input_f32_51: Vec<f64>,
    clf_std_prob: f64,
    clf_et_prob: f64,
    reg_huber_raw: f64,
    reg_huber_mapped: f64,
    ensemble_score: f64,
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test"),
    )
    .join("tests")
    .join("fixtures")
}

fn load_frozen_model_json() -> String {
    let path = fixtures_dir().join("strategy_b_gbdt_v2.json.gz");
    let file = File::open(&path).expect("open strategy_b_gbdt_v2.json.gz");
    let mut decoder = GzDecoder::new(file);
    let mut raw = String::new();
    decoder
        .read_to_string(&mut raw)
        .expect("decompress strategy_b_gbdt_v2.json.gz");
    raw
}

fn load_parity_spec() -> ParitySpec {
    let path = fixtures_dir().join("strategy_b_v2_rust_parity_spec.json.gz");
    let file = File::open(&path).expect("open strategy_b_v2_rust_parity_spec.json.gz");
    let mut decoder = GzDecoder::new(file);
    let mut raw = Vec::new();
    decoder
        .read_to_end(&mut raw)
        .expect("decompress strategy_b_v2_rust_parity_spec.json.gz");
    assert_eq!(sha256_hex(&raw), EXPECTED_SPEC_SHA256);
    serde_json::from_slice(&raw).expect("parse parity spec")
}

#[test]
fn layer2_all_10_golden_vectors_match_within_1e12() {
    let spec = load_parity_spec();
    assert_eq!(
        spec.schema_version,
        "monday.strategy_b_v2_rust_parity_spec.v1.1"
    );
    assert_eq!(spec.model_sha256, EXPECTED_MODEL_SHA256);
    assert_eq!(spec.feature_contract.n_features, 51);
    assert_eq!(spec.golden_vectors.len(), 10);

    let model_json = load_frozen_model_json();
    let ensemble =
        LightGbmEnsembleV1::from_strategy_b_model_json(&model_json).expect("load frozen model");
    assert_eq!(ensemble.schema_version, LIGHTGBM_ENSEMBLE_SCHEMA_V1);
    assert_eq!(ensemble.model_id, spec.model_id);
    assert_eq!(ensemble.model_sha256, EXPECTED_MODEL_SHA256);
    assert_eq!(ensemble.feature_names, spec.feature_contract.feature_names);
    assert_eq!(ensemble.rolling_seed_scores.len(), 68);

    // Serde round-trip check
    let roundtrip: LightGbmEnsembleV1 =
        serde_json::from_str(&serde_json::to_string(&ensemble).expect("serialize"))
            .expect("deserialize");
    assert_eq!(roundtrip, ensemble);

    let prepared = ensemble.prepare().expect("prepare LightGBM ensemble");
    assert_eq!(prepared.clf_std_booster().trees().len(), 220);
    assert_eq!(prepared.clf_et_booster().trees().len(), 240);
    assert_eq!(prepared.reg_huber_booster().trees().len(), 220);
    assert_eq!(prepared.total_trees(), 680);

    let mut max_err_std = 0.0_f64;
    let mut max_err_et = 0.0_f64;
    let mut max_err_raw = 0.0_f64;
    let mut max_err_mapped = 0.0_f64;
    let mut max_err_ens = 0.0_f64;

    for gv in &spec.golden_vectors {
        assert_eq!(gv.input_f32_51.len(), 51, "vector {}", gv.name);
        let input_f32: Vec<f32> = gv.input_f32_51.iter().map(|&x| x as f32).collect();
        let score = prepared
            .predict_strict(&input_f32)
            .unwrap_or_else(|e| panic!("predict_strict failed for {}: {e}", gv.name));
        let score_sanitized = prepared
            .predict_sanitized(&input_f32)
            .unwrap_or_else(|e| panic!("predict_sanitized failed for {}: {e}", gv.name));
        assert_eq!(score, score_sanitized);

        let err_std = (score.clf_std_prob - gv.clf_std_prob).abs();
        let err_et = (score.clf_et_prob - gv.clf_et_prob).abs();
        let err_raw = (score.reg_huber_raw - gv.reg_huber_raw).abs();
        let err_mapped = (score.reg_huber_mapped - gv.reg_huber_mapped).abs();
        let err_ens = (score.ensemble_score - gv.ensemble_score).abs();

        max_err_std = max_err_std.max(err_std);
        max_err_et = max_err_et.max(err_et);
        max_err_raw = max_err_raw.max(err_raw);
        max_err_mapped = max_err_mapped.max(err_mapped);
        max_err_ens = max_err_ens.max(err_ens);

        assert!(
            err_std <= 1e-12,
            "{}: clf_std_prob err={err_std:e}",
            gv.name
        );
        assert!(err_et <= 1e-12, "{}: clf_et_prob err={err_et:e}", gv.name);
        assert!(
            err_raw <= 1e-12,
            "{}: reg_huber_raw err={err_raw:e}",
            gv.name
        );
        assert!(
            err_mapped <= 1e-12,
            "{}: reg_huber_mapped err={err_mapped:e}",
            gv.name
        );
        assert!(
            err_ens <= 1e-12,
            "{}: ensemble_score err={err_ens:e}",
            gv.name
        );
    }

    eprintln!(
        "Layer-2 10-vector max abs error: clf_std={max_err_std:.3e}, clf_et={max_err_et:.3e}, reg_huber_raw={max_err_raw:.3e}, reg_huber_mapped={max_err_mapped:.3e}, ensemble_score={max_err_ens:.3e}"
    );
}

#[derive(Deserialize)]
struct BatchReference {
    model_sha256: String,
    feature_names: Vec<String>,
    scenarios: Vec<ReferenceScenario>,
}

#[derive(Deserialize)]
struct ReferenceScenario {
    expected_features_f32_36x51: Vec<Vec<f32>>,
    expected_ensemble_scores_36: Vec<f64>,
}

#[test]
#[ignore = "Release timing and exact row-by-row parity for 36-symbol batches"]
fn frozen_batch_latency() {
    use std::hint::black_box;
    use std::time::Instant;

    let model = LightGbmEnsembleV1::from_strategy_b_model_json(&load_frozen_model_json())
        .unwrap()
        .prepare()
        .unwrap();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../strategy-framework/strategies/gbdt_wick/tests/fixtures")
        .join("strategy_b_v2_layer1_golden_fixtures.json.gz");
    let data: BatchReference =
        serde_json::from_reader(GzDecoder::new(File::open(path).unwrap())).unwrap();
    assert_eq!(data.model_sha256, EXPECTED_MODEL_SHA256);
    assert_eq!(model.model_sha256(), data.model_sha256);
    assert_eq!(model.feature_names(), data.feature_names);
    let mut batches = Vec::new();
    let mut out = [0.0; 36];
    assert_eq!(data.scenarios.len(), 3);
    for scenario in data.scenarios {
        let rows: Vec<[f32; 51]> = scenario
            .expected_features_f32_36x51
            .into_iter()
            .map(|row| row.try_into().unwrap())
            .collect();
        assert_eq!(rows.len(), 36);
        assert_eq!(scenario.expected_ensemble_scores_36.len(), 36);
        score_batch(&model, &rows, &mut out);
        for ((row, score), expected) in rows
            .iter()
            .zip(out)
            .zip(scenario.expected_ensemble_scores_36)
        {
            assert_eq!(
                score.to_bits(),
                model
                    .predict_sanitized(row)
                    .unwrap()
                    .ensemble_score
                    .to_bits()
            );
            assert!((score - expected).abs() <= 1e-12);
        }
        batches.push(rows);
    }

    let mut samples = Vec::with_capacity(3000);
    for i in 0..3300 {
        let rows = &batches[i % batches.len()];
        let start = Instant::now();
        score_batch(black_box(&model), black_box(rows), black_box(&mut out));
        black_box(&out);
        if i >= 300 {
            samples.push(start.elapsed().as_nanos());
        }
    }
    samples.sort_unstable();
    println!(
        "batch=36x51 samples=3000 p50_ns={} p99_ns={}",
        samples[1500], samples[2970]
    );
}

fn score_batch(
    model: &hft_model_runtime::gbdt::PreparedLightGbmEnsemble,
    rows: &[[f32; 51]],
    out: &mut [f64; 36],
) {
    use hft_model_runtime::batch::FrozenBatch;
    model.score_into(rows, out).unwrap();
}

#[test]
fn batch_scores_preserve_sanitizing_and_cross_tile_order() {
    use hft_model_runtime::batch::FrozenBatch;
    let model = LightGbmEnsembleV1::from_strategy_b_model_json(&load_frozen_model_json())
        .unwrap()
        .prepare()
        .unwrap();
    let spec = load_parity_spec();
    let mut rows = [[0.0f32; 51]; 81];
    for (i, row) in rows.iter_mut().enumerate() {
        let source = &spec.golden_vectors[i % spec.golden_vectors.len()].input_f32_51;
        for (dst, input) in row.iter_mut().zip(source) {
            *dst = *input as f32;
        }
        row[i % 51] = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY][i % 3];
    }
    let mut scores = [0.; 81];
    model.score_into(&rows, &mut scores).unwrap();
    for (row, score) in rows.iter().zip(scores) {
        assert_eq!(
            score.to_bits(),
            model
                .predict_sanitized(row)
                .unwrap()
                .ensemble_score
                .to_bits()
        );
    }
    model.score_into(&rows[..0], &mut []).unwrap();
    assert!(model.score_into(&rows, &mut scores[..80]).is_err());
    assert!(model.score_into(&[[0.0; 50]], &mut [0.0]).is_err());
}
