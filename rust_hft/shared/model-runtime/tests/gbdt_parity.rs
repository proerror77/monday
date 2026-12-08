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
