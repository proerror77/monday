#![forbid(unsafe_code)]

use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use flate2::read::GzDecoder;
use hft_model_runtime::gbdt::sha256_hex;
use hft_model_runtime::micro_transformer::{
    compute_passive_quote_skew, MicroTransformer30s2mV1, MicroTransformerPrediction,
    MicroTransformerScratch, PassiveQuoteSkewConfig, MICRO_CHANNELS, MICRO_SEQ_LEN,
    MICRO_TRANSFORMER_SCHEMA_V1,
};
use serde::Deserialize;

const EXPECTED_MODEL_SHA256: &str =
    "675ad835bf45247cd8d42cb9616da5510323d109858390222489869d6814c3bd";
const EXPECTED_SPEC_SHA256: &str =
    "a8cbb6ac3f03fe63efc012abcd7cf9678494fa9a170b8271bdab6ca8f3b11c0c";

#[derive(Debug, Deserialize)]
struct ParitySpec {
    schema_version: String,
    model_id: String,
    model_sha256: String,
    dataset_snapshot_digest: String,
    golden_vectors: Vec<GoldenVector>,
}

#[derive(Debug, Deserialize)]
struct GoldenVector {
    name: String,
    raw_60x18: Vec<Vec<f32>>,
    alpha_30s_bps: f32,
    alpha_2m_bps: f32,
    fair_alpha_bps: f32,
    log_vol_2m: f32,
    vol_2m_bps: f32,
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test"),
    )
    .join("tests")
    .join("fixtures")
}

fn read_gz_bytes(path: &PathBuf) -> Vec<u8> {
    let file = File::open(path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let mut decoder = GzDecoder::new(file);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).expect("decompress gz");
    out
}

fn load_model_s42() -> MicroTransformer30s2mV1 {
    let raw = read_gz_bytes(&fixtures_dir().join("micro_transformer_r29_s42.json.gz"));
    serde_json::from_slice(&raw).expect("parse micro_transformer_r29_s42.json.gz")
}

fn load_spec_s42() -> ParitySpec {
    let raw = read_gz_bytes(&fixtures_dir().join("micro_transformer_r29_parity_spec.json.gz"));
    assert_eq!(sha256_hex(&raw), EXPECTED_SPEC_SHA256);
    serde_json::from_slice(&raw).expect("parse micro_transformer_r29_parity_spec.json.gz")
}

fn vec_to_seq(rows: &[Vec<f32>]) -> [[f32; MICRO_CHANNELS]; MICRO_SEQ_LEN] {
    assert_eq!(rows.len(), MICRO_SEQ_LEN);
    let mut out = [[0.0_f32; MICRO_CHANNELS]; MICRO_SEQ_LEN];
    for (t, row) in rows.iter().enumerate() {
        assert_eq!(row.len(), MICRO_CHANNELS);
        out[t].copy_from_slice(row);
    }
    out
}

#[test]
fn pytorch_fp32_golden_parity_matches_within_1e4_bps() {
    let spec = load_spec_s42();
    assert_eq!(
        spec.schema_version,
        "monday.micro_transformer_30s2m_parity_spec.v1"
    );
    assert_eq!(spec.model_sha256, EXPECTED_MODEL_SHA256);
    assert_eq!(spec.golden_vectors.len(), 10);

    let model = load_model_s42();
    assert_eq!(model.schema_version, MICRO_TRANSFORMER_SCHEMA_V1);
    assert_eq!(model.model_id, spec.model_id);
    assert_eq!(model.model_sha256, EXPECTED_MODEL_SHA256);
    assert_eq!(model.dataset_snapshot_digest, spec.dataset_snapshot_digest);
    assert_eq!(model.canonical_weights_sha256(), EXPECTED_MODEL_SHA256);

    let prepared = model.prepare().expect("prepare MicroTransformer30s2m");
    assert_eq!(prepared.seed_count(), 1);
    assert_eq!(prepared.model_sha256(), EXPECTED_MODEL_SHA256);

    let mut scratch = MicroTransformerScratch::new();
    let mut max_err_30s = 0.0_f32;
    let mut max_err_2m = 0.0_f32;
    let mut max_err_fair = 0.0_f32;
    let mut max_err_lvol = 0.0_f32;

    for gv in &spec.golden_vectors {
        let seq = vec_to_seq(&gv.raw_60x18);
        let pred = prepared.predict_raw_with_scratch(&seq, &mut scratch);

        let e30 = (pred.alpha_30s_bps - gv.alpha_30s_bps).abs();
        let e2m = (pred.alpha_2m_bps - gv.alpha_2m_bps).abs();
        let efair = (pred.fair_alpha_bps - gv.fair_alpha_bps).abs();
        let elvol = (pred.log_vol_2m - gv.log_vol_2m).abs();
        let evol = (pred.vol_2m_bps - gv.vol_2m_bps).abs();

        max_err_30s = max_err_30s.max(e30);
        max_err_2m = max_err_2m.max(e2m);
        max_err_fair = max_err_fair.max(efair);
        max_err_lvol = max_err_lvol.max(elvol);

        assert!(
            e30 <= 1e-4,
            "{}: alpha_30s_bps err={e30:e} (rust={} torch={})",
            gv.name,
            pred.alpha_30s_bps,
            gv.alpha_30s_bps
        );
        assert!(
            e2m <= 1e-4,
            "{}: alpha_2m_bps err={e2m:e} (rust={} torch={})",
            gv.name,
            pred.alpha_2m_bps,
            gv.alpha_2m_bps
        );
        assert!(efair <= 1e-4, "{}: fair_alpha_bps err={efair:e}", gv.name);
        assert!(elvol <= 1e-4, "{}: log_vol_2m err={elvol:e}", gv.name);
        assert!(evol <= 5e-3, "{}: vol_2m_bps err={evol:e}", gv.name);
    }

    eprintln!(
        "MicroTransformer30s2m PyTorch FP32 10-vector max abs error: 30s={max_err_30s:.3e}bp, 2m={max_err_2m:.3e}bp, fair={max_err_fair:.3e}bp, log_vol={max_err_lvol:.3e}"
    );
}

#[test]
fn prepare_fails_closed_on_tampered_digest_nonfinite_weights_or_bad_norm() {
    let base = load_model_s42();

    // 1. Tampered weight without updating digest fails closed
    let mut tampered = base.clone();
    tampered.seeds[0].head_out_bias[0] += 0.001;
    assert!(tampered
        .prepare()
        .unwrap_err()
        .contains("model_sha256 mismatch"));

    // 2. Non-finite weight fails closed even if digest is recomputed
    let mut nonfinite = base.clone();
    nonfinite.seeds[0].attn_pool_bias = f32::NAN;
    assert!(nonfinite.prepare().unwrap_err().contains("non-finite"));

    // 3. Zero norm_sd fails closed
    let mut bad_sd = base.clone();
    bad_sd.norm_sd[0] = 0.0;
    bad_sd.model_sha256 = bad_sd.canonical_weights_sha256();
    assert!(bad_sd.prepare().unwrap_err().contains("norm_sd[0]"));

    // 4. Duplicate seed fails closed
    let mut dup_seed = base.clone();
    dup_seed.seeds.push(dup_seed.seeds[0].clone());
    dup_seed.model_sha256 = dup_seed.canonical_weights_sha256();
    assert!(dup_seed
        .prepare()
        .unwrap_err()
        .contains("duplicate MicroTransformer seed"));

    // 5. Distinct seeds ensemble average cleanly and match single seed when identical weights
    let mut two_seed = base.clone();
    let mut s2 = two_seed.seeds[0].clone();
    s2.seed = 137;
    two_seed.seeds.push(s2);
    two_seed.model_sha256 = two_seed.canonical_weights_sha256();
    let p1 = base.prepare().expect("single seed");
    let p2 = two_seed.prepare().expect("two seeds");
    assert_eq!(p2.seed_count(), 2);
    let mut sc = MicroTransformerScratch::new();
    let zero_seq = [[0.0_f32; MICRO_CHANNELS]; MICRO_SEQ_LEN];
    let o1 = p1.predict_raw_with_scratch(&zero_seq, &mut sc);
    let o2 = p2.predict_raw_with_scratch(&zero_seq, &mut sc);
    assert!((o1.fair_alpha_bps - o2.fair_alpha_bps).abs() <= 1e-6);
}

#[test]
fn passive_quote_skew_enforces_post_only_clamp_and_toxic_side_pull() {
    let cfg = PassiveQuoteSkewConfig::default();
    cfg.validate().expect("default skew config valid");

    // Strongly bearish fair_alpha = -5bp (<= -3bp pull threshold) -> bid PULLED, ask joins ask1
    let bearish = MicroTransformerPrediction {
        alpha_30s_bps: -5.0,
        alpha_2m_bps: -5.0,
        fair_alpha_bps: -5.0,
        log_vol_2m: 3.0,
        vol_2m_bps: 19.085,
    };
    let dec = compute_passive_quote_skew(bearish, 99.99, 100.01, 0.0, cfg).expect("valid quote");
    assert!(dec.pull_bid);
    assert!(!dec.pull_ask);
    assert_eq!(dec.bid_price, None);
    assert!(dec.ask_price.expect("ask quoted") >= 100.01);

    // Strongly bullish fair_alpha = +5bp (>= +3bp pull threshold) -> ask PULLED, bid clamped <= bid1
    let bullish = MicroTransformerPrediction {
        alpha_30s_bps: 5.0,
        alpha_2m_bps: 5.0,
        fair_alpha_bps: 5.0,
        log_vol_2m: 3.0,
        vol_2m_bps: 19.085,
    };
    let dec_b = compute_passive_quote_skew(bullish, 99.99, 100.01, 0.0, cfg).expect("valid quote");
    assert!(!dec_b.pull_bid);
    assert!(dec_b.pull_ask);
    assert!(dec_b.bid_price.expect("bid quoted") <= 99.99);
    assert_eq!(dec_b.ask_price, None);

    // Wide spread > max_spread_bps fails closed with None
    assert!(compute_passive_quote_skew(bearish, 99.0, 101.0, 0.0, cfg).is_none());
}

#[test]
#[ignore = "Release latency measurement and optional full 3-seed artifact parity check"]
fn micro_transformer_release_latency_and_full_3seed_parity() {
    use std::hint::black_box;
    use std::time::Instant;

    let spec = load_spec_s42();
    let prepared = load_model_s42().prepare().expect("prepare s42");
    let seq = vec_to_seq(&spec.golden_vectors[1].raw_60x18);
    let mut scratch = MicroTransformerScratch::new();

    for _ in 0..50 {
        black_box(prepared.predict_raw_with_scratch(black_box(&seq), &mut scratch));
    }
    let iters = 1_000_u32;
    let t0 = Instant::now();
    for _ in 0..iters {
        black_box(prepared.predict_raw_with_scratch(black_box(&seq), &mut scratch));
    }
    let per_call_us = t0.elapsed().as_secs_f64() * 1e6 / f64::from(iters);
    eprintln!("MicroTransformer30s2m 1-seed release latency: {per_call_us:.2} us/symbol");

    let full_model_path = PathBuf::from("/tmp/r29_full_3seed_model.json.gz");
    let full_spec_path = PathBuf::from("/tmp/r29_full_3seed_spec.json.gz");
    if full_model_path.exists() && full_spec_path.exists() {
        let m3: MicroTransformer30s2mV1 =
            serde_json::from_slice(&read_gz_bytes(&full_model_path)).expect("parse 3-seed model");
        let s3: ParitySpec =
            serde_json::from_slice(&read_gz_bytes(&full_spec_path)).expect("parse 3-seed spec");
        let p3 = m3.prepare().expect("prepare 3-seed");
        assert_eq!(p3.seed_count(), 3);
        let mut max_err = 0.0_f32;
        for gv in &s3.golden_vectors {
            let sq = vec_to_seq(&gv.raw_60x18);
            let pr = p3.predict_raw_with_scratch(&sq, &mut scratch);
            max_err = max_err
                .max((pr.alpha_30s_bps - gv.alpha_30s_bps).abs())
                .max((pr.alpha_2m_bps - gv.alpha_2m_bps).abs())
                .max((pr.fair_alpha_bps - gv.fair_alpha_bps).abs())
                .max((pr.log_vol_2m - gv.log_vol_2m).abs());
        }
        assert!(max_err <= 1e-4, "3-seed max_err={max_err:e}");
        let t1 = Instant::now();
        for _ in 0..iters {
            black_box(p3.predict_raw_with_scratch(black_box(&seq), &mut scratch));
        }
        let per_call_3s_us = t1.elapsed().as_secs_f64() * 1e6 / f64::from(iters);
        eprintln!(
            "MicroTransformer30s2m FULL 3-seed parity max_err={max_err:.3e}, release latency={per_call_3s_us:.2} us/symbol"
        );
    }
}
