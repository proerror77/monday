#![forbid(unsafe_code)]

use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use flate2::read::GzDecoder;
use hft_model_runtime::gbdt::{sha256_hex, LightGbmEnsembleV1};
use serde::Deserialize;
use strategy_gbdt_wick::config::{
    GbdtWickConfig, SymbolPrecision, ESTABLISHED_ALL_36, EXPECTED_SYMBOL_COUNT,
};
use strategy_gbdt_wick::engine::{GbdtWickCore, WickAction};
use strategy_gbdt_wick::features::compute_features_and_breaker;
use strategy_gbdt_wick::ring_buffer::{
    MultiSymbolBarRing, OhlcvBar, MINUTE_MS, WARMUP_BARS_REQUIRED,
};
use strategy_gbdt_wick::rolling_quantile::RollingQuantileGate;

const EXPECTED_MODEL_SHA256: &str =
    "409dbab56900f6d5d5ff0d982baedb0107f7ce83a64da2bc2a9b85aa91cd01da";
const EXPECTED_LAYER1_GZ_SHA256: &str =
    "2c1f4fe6240af9b12e3dffc7360a48a8dc5dd688aba2f14746939eaf00086660";
const EXPECTED_LAYER1_RAW_SHA256: &str =
    "fc11a749884613b37462f3c756e85f5c5b75eb2947e872e9d1e9cff4393ab59f";

#[derive(Debug, Deserialize)]
struct Layer1FixtureFile {
    schema_version: String,
    model_sha256: String,
    feature_names: Vec<String>,
    scenarios: Vec<Layer1Scenario>,
}

#[derive(Debug, Deserialize)]
struct Layer1Scenario {
    name: String,
    ts_ms: i64,
    depth_bps: f64,
    symbols: Vec<String>,
    #[serde(rename = "O")]
    open: Vec<Vec<f64>>,
    #[serde(rename = "H")]
    high: Vec<Vec<f64>>,
    #[serde(rename = "L")]
    low: Vec<Vec<f64>>,
    #[serde(rename = "C")]
    close: Vec<Vec<f64>>,
    #[serde(rename = "TV")]
    turnover: Vec<Vec<f64>>,
    expected_cb_trig: bool,
    expected_features_f32_36x51: Vec<Vec<f64>>,
    expected_ensemble_scores_36: Vec<f64>,
}

fn load_frozen_model_json() -> String {
    let path = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test"),
    )
    .join("..")
    .join("..")
    .join("..")
    .join("shared")
    .join("model-runtime")
    .join("tests")
    .join("fixtures")
    .join("strategy_b_gbdt_v2.json.gz");
    let file = File::open(&path).expect("open strategy_b_gbdt_v2.json.gz");
    let mut decoder = GzDecoder::new(file);
    let mut raw = String::new();
    decoder
        .read_to_string(&mut raw)
        .expect("decompress strategy_b_gbdt_v2.json.gz");
    assert_eq!(sha256_hex(raw.as_bytes()), EXPECTED_MODEL_SHA256);
    raw
}

fn load_layer1_fixtures() -> Layer1FixtureFile {
    let path = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test"),
    )
    .join("tests")
    .join("fixtures")
    .join("strategy_b_v2_layer1_golden_fixtures.json.gz");
    let gz_bytes = std::fs::read(&path).expect("read layer1 golden fixtures gz");
    assert_eq!(sha256_hex(&gz_bytes), EXPECTED_LAYER1_GZ_SHA256);

    let mut decoder = GzDecoder::new(gz_bytes.as_slice());
    let mut raw = Vec::new();
    decoder
        .read_to_end(&mut raw)
        .expect("decompress layer1 golden fixtures");
    assert_eq!(sha256_hex(&raw), EXPECTED_LAYER1_RAW_SHA256);

    serde_json::from_slice(&raw).expect("parse layer1 golden fixtures JSON")
}

#[test]
fn turnover_rank_preserves_frozen_symbol_order_at_every_tie() {
    let mut scenario = load_layer1_fixtures()
        .scenarios
        .into_iter()
        .find(|s| s.name == "zero_turnover_flat_bar_edge")
        .expect("zero-turnover golden fixture");
    let column = strategy_gbdt_wick::features::FEATURE_NAMES
        .iter()
        .position(|name| *name == "tv_rank_cs")
        .unwrap();
    let check = |case: &str, tv: &[Vec<f64>], ordinals: [usize; EXPECTED_SYMBOL_COUNT]| {
        let ring = MultiSymbolBarRing::from_aligned_history(
            scenario.symbols.clone(),
            &scenario.open,
            &scenario.high,
            &scenario.low,
            &scenario.close,
            tv,
            scenario.ts_ms,
        )
        .expect("aligned history");
        let (features, _) =
            compute_features_and_breaker(&ring, scenario.depth_bps, scenario.ts_ms).unwrap();
        for (s, ordinal) in ordinals.into_iter().enumerate() {
            let expected = (ordinal as f64 / 35.0) as f32;
            assert_eq!(
                features[s][column].to_bits(),
                expected.to_bits(),
                "{case}: {}",
                scenario.symbols[s]
            );
        }
    };

    // The frozen Python stable ordering places symbols 5, 10, 15 and 20 first.
    check(
        "golden",
        &scenario.turnover,
        [
            13, 18, 33, 8, 9, 0, 24, 4, 5, 20, 1, 28, 30, 11, 25, 2, 26, 21, 32, 7, 3, 29, 15, 31,
            14, 22, 6, 34, 10, 19, 35, 23, 16, 12, 17, 27,
        ],
    );

    let tv = &mut scenario.turnover;
    for row in tv.iter_mut() {
        row.fill(42.0);
    }
    check("all equal", tv, std::array::from_fn(|s| s));

    for (s, row) in tv.iter_mut().enumerate() {
        row.fill((s % 6) as f64);
        // Older bars cannot break ties in the 1,440-bar window.
        row[..5].fill((EXPECTED_SYMBOL_COUNT - s) as f64);
    }
    check(
        "six groups",
        tv,
        std::array::from_fn(|s| (s % 6) * 6 + s / 6),
    );

    // Test the in-memory kernel only. Do not admit missing bars at the input boundary.
    let prefix = [f64::NAN, 0.0, 5.0, f64::NAN, 0.0, 5.0];
    for (s, row) in tv.iter_mut().enumerate() {
        row.fill(prefix.get(s).copied().unwrap_or(s as f64));
    }
    check(
        "missing first",
        tv,
        std::array::from_fn(|s| [0, 2, 4, 1, 3, 5].get(s).copied().unwrap_or(s)),
    );
}

#[test]
fn layer1_all_3_scenarios_match_features_cb_and_ensemble_scores() {
    let fixtures = load_layer1_fixtures();
    assert_eq!(
        fixtures.schema_version,
        "monday.strategy_b_v2_layer1_golden_fixtures.v1.1"
    );
    assert_eq!(fixtures.model_sha256, EXPECTED_MODEL_SHA256);
    assert_eq!(
        fixtures.feature_names,
        strategy_gbdt_wick::features::FEATURE_NAMES
    );
    assert_eq!(fixtures.scenarios.len(), 3);

    let model_json = load_frozen_model_json();
    let ensemble = LightGbmEnsembleV1::from_strategy_b_model_json(&model_json)
        .expect("load model")
        .prepare()
        .expect("prepare model");
    assert_eq!(ensemble.feature_names(), fixtures.feature_names.as_slice());

    let mut overall_max_feat_err = 0.0_f64;
    let mut overall_max_score_err = 0.0_f64;

    for scenario in &fixtures.scenarios {
        assert_eq!(scenario.symbols.len(), EXPECTED_SYMBOL_COUNT);
        assert_eq!(
            scenario.expected_features_f32_36x51.len(),
            EXPECTED_SYMBOL_COUNT
        );
        assert_eq!(
            scenario.expected_ensemble_scores_36.len(),
            EXPECTED_SYMBOL_COUNT
        );

        let ring = MultiSymbolBarRing::from_aligned_history(
            scenario.symbols.clone(),
            &scenario.open,
            &scenario.high,
            &scenario.low,
            &scenario.close,
            &scenario.turnover,
            scenario.ts_ms,
        )
        .unwrap_or_else(|e| panic!("ring init failed for {}: {e}", scenario.name));

        let (features, cb) =
            compute_features_and_breaker(&ring, scenario.depth_bps, scenario.ts_ms)
                .unwrap_or_else(|| panic!("features returned None for {}", scenario.name));

        assert_eq!(
            cb.triggered, scenario.expected_cb_trig,
            "cb_trig mismatch in scenario {}",
            scenario.name
        );

        let mut scen_max_feat_err = 0.0_f64;
        let mut scen_max_score_err = 0.0_f64;

        for (s, feat_row) in features.iter().enumerate() {
            for (f, &feat_val) in feat_row.iter().enumerate() {
                let got = f64::from(feat_val);
                let expected = f64::from(scenario.expected_features_f32_36x51[s][f] as f32);
                let err = (got - expected).abs();
                scen_max_feat_err = scen_max_feat_err.max(err);
                assert!(
                    err <= 1e-5,
                    "scenario={} sym={}({}) feat={}({}): got={got} expected={expected} err={err:e}",
                    scenario.name,
                    s,
                    scenario.symbols[s],
                    f,
                    fixtures.feature_names[f]
                );
            }

            let score = ensemble
                .predict_sanitized(feat_row)
                .unwrap_or_else(|e| panic!("predict failed for {} sym {s}: {e}", scenario.name));
            let score_err = (score.ensemble_score - scenario.expected_ensemble_scores_36[s]).abs();
            scen_max_score_err = scen_max_score_err.max(score_err);
            assert!(
                score_err <= 1e-12,
                "scenario={} sym={}({}): score got={} expected={} err={score_err:e}",
                scenario.name,
                s,
                scenario.symbols[s],
                score.ensemble_score,
                scenario.expected_ensemble_scores_36[s]
            );
        }

        overall_max_feat_err = overall_max_feat_err.max(scen_max_feat_err);
        overall_max_score_err = overall_max_score_err.max(scen_max_score_err);
        eprintln!(
            "Layer-1 scenario={}: cb_trig={} (MATCH), max_feat_err={scen_max_feat_err:.3e}, max_score_err={scen_max_score_err:.3e}",
            scenario.name, cb.triggered
        );
    }

    eprintln!(
        "Layer-1 overall (3 scenarios x 36 symbols): max_feat_err={overall_max_feat_err:.3e}, max_score_err={overall_max_score_err:.3e}"
    );
}

#[test]
fn frozen_model_rolling_q50_seed_matches_numpy_median() {
    let model_json = load_frozen_model_json();
    let ensemble = LightGbmEnsembleV1::from_strategy_b_model_json(&model_json).expect("load model");
    assert_eq!(ensemble.rolling_seed_scores.len(), 68);

    let gate = RollingQuantileGate::new(&ensemble.rolling_seed_scores).expect("gate");
    let mut sorted = ensemble.rolling_seed_scores.clone();
    sorted.sort_by(f64::total_cmp);
    // For N=68, numpy linear quantile at 0.50 is 0.5 * (sorted[33] + sorted[34])
    let expected = 0.5 * (sorted[33] + sorted[34]);
    assert!((gate.threshold() - expected).abs() < 1e-15);
}

#[test]
fn each_cb_moderate_60m_condition_triggers_independently() {
    let symbols: Vec<String> = ESTABLISHED_ALL_36
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let base_ts = 1_765_152_000_000_i64;

    let build_flat_ring = || {
        let mut ring = MultiSymbolBarRing::new(symbols.clone(), 1_500).expect("ring");
        let first_open = base_ts - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
        for step in 0..WARMUP_BARS_REQUIRED {
            let open_ms = first_open + (step as i64) * MINUTE_MS;
            for s in 0..EXPECTED_SYMBOL_COUNT {
                ring.push_warmup_bar(
                    s,
                    OhlcvBar {
                        bar_open_ms: open_ms,
                        open: 100.0,
                        high: 100.1,
                        low: 99.9,
                        close: 100.0,
                        turnover: 1_000.0,
                    },
                )
                .expect("push");
            }
        }
        ring
    };

    // Baseline flat market: CB must NOT trigger.
    let (_, cb_flat) =
        compute_features_and_breaker(&build_flat_ring(), 200.0, base_ts).expect("cb");
    assert!(!cb_flat.triggered);

    // Condition 1: recent_wicks_15m >= 8
    let mut r1 = build_flat_ring();
    let m_next = base_ts;
    for s in 0..EXPECTED_SYMBOL_COUNT {
        let low = if s < 8 { 98.7 } else { 99.9 }; // (100 - 98.7)/100 = 0.013 >= 0.012
        r1.ingest_closed_bar(
            s,
            OhlcvBar {
                bar_open_ms: m_next,
                open: 100.0,
                high: 100.1,
                low,
                close: 100.0,
                turnover: 1_000.0,
            },
        )
        .expect("bar");
    }
    let (_, cb1) = compute_features_and_breaker(&r1, 200.0, base_ts + MINUTE_MS).expect("cb1");
    assert!(cb1.triggered);
    assert!(cb1.cond_recent_wicks_15m);
    assert!(!cb1.cond_btc_r15m);
    assert!(!cb1.cond_btc_r60m);
    assert!(!cb1.cond_cs_waterfall);

    // Condition 2: btc_r15m <= -150 bps (only BTC drops -160 bps cleanly without >=8 wicks)
    let mut r2 = build_flat_ring();
    for s in 0..EXPECTED_SYMBOL_COUNT {
        let close = if s == 0 { 98.4 } else { 100.0 };
        r2.ingest_closed_bar(
            s,
            OhlcvBar {
                bar_open_ms: m_next,
                open: 100.0,
                high: 100.0,
                low: close,
                close,
                turnover: 1_000.0,
            },
        )
        .expect("bar");
    }
    let (_, cb2) = compute_features_and_breaker(&r2, 200.0, base_ts + MINUTE_MS).expect("cb2");
    assert!(cb2.triggered);
    assert!(cb2.cond_btc_r15m);
    assert!(!cb2.cond_recent_wicks_15m);
    assert!(!cb2.cond_btc_r60m);
    assert!(!cb2.cond_cs_waterfall);

    // Condition 3: btc_r60m <= -250 bps while btc_r15m > -150 bps (drop happened 30m ago)
    let mut r3 = MultiSymbolBarRing::new(symbols.clone(), 1_500).expect("ring");
    let first_open = base_ts - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
    for step in 0..WARMUP_BARS_REQUIRED {
        let open_ms = first_open + (step as i64) * MINUTE_MS;
        for s in 0..EXPECTED_SYMBOL_COUNT {
            let px = if s == 0 && step >= WARMUP_BARS_REQUIRED - 30 {
                97.4 // log(97.4/100)*1e4 = -263.4 bps <= -250 bps, r15m = 0
            } else {
                100.0
            };
            r3.push_warmup_bar(
                s,
                OhlcvBar {
                    bar_open_ms: open_ms,
                    open: px,
                    high: px,
                    low: px,
                    close: px,
                    turnover: 1_000.0,
                },
            )
            .expect("push");
        }
    }
    let (_, cb3) = compute_features_and_breaker(&r3, 200.0, base_ts).expect("cb3");
    assert!(cb3.triggered);
    assert!(cb3.cond_btc_r60m);
    assert!(!cb3.cond_btc_r15m);
    assert!(!cb3.cond_recent_wicks_15m);
    assert!(!cb3.cond_cs_waterfall);

    // Condition 4: cs_frac_down_15m >= 0.90 AND cs_med_r15m <= -80 bps
    // Spread small smooth decline across 10 bars so no single bar has >= 1.2% wick.
    let mut r4 = MultiSymbolBarRing::new(symbols.clone(), 1_500).expect("ring");
    for step in 0..WARMUP_BARS_REQUIRED {
        let open_ms = first_open + (step as i64) * MINUTE_MS;
        let offset_from_end = WARMUP_BARS_REQUIRED - 1 - step;
        for s in 0..EXPECTED_SYMBOL_COUNT {
            let px = if s == 0 {
                100.0 // keep BTC flat so BTC conditions stay false
            } else if offset_from_end < 10 {
                let k = (10 - offset_from_end) as f64;
                100.0 - 0.1 * k // 100 -> 99.0 (-100.5 bps over 10m, -10 bps/bar)
            } else {
                100.0
            };
            r4.push_warmup_bar(
                s,
                OhlcvBar {
                    bar_open_ms: open_ms,
                    open: px,
                    high: px,
                    low: px,
                    close: px,
                    turnover: 1_000.0,
                },
            )
            .expect("push");
        }
    }
    let (_, cb4) = compute_features_and_breaker(&r4, 200.0, base_ts).expect("cb4");
    assert!(cb4.triggered);
    assert!(cb4.cond_cs_waterfall);
    assert!(!cb4.cond_recent_wicks_15m);
    assert!(!cb4.cond_btc_r15m);
    assert!(!cb4.cond_btc_r60m);
}

#[test]
fn daily_kill_and_emergency_max_dd_latches_and_utc_rollover_e2e() {
    let model_json = load_frozen_model_json();
    let ensemble = LightGbmEnsembleV1::from_strategy_b_model_json(&model_json)
        .expect("load model")
        .prepare()
        .expect("prepare");
    let fixtures = load_layer1_fixtures();
    let normal = &fixtures.scenarios[0];

    let precisions: Vec<SymbolPrecision> = ESTABLISHED_ALL_36
        .iter()
        .map(|s| SymbolPrecision {
            symbol: (*s).to_string(),
            tick_size: 0.01,
            qty_step: 0.0001,
            min_order_qty: 0.0001,
            min_notional_value: 5.0,
        })
        .collect();
    let cfg = GbdtWickConfig::strategy_b_v2_default(precisions, 1000.0);
    let mut core = GbdtWickCore::new(cfg, ensemble, normal.ts_ms, None).expect("core");
    *core.ring_mut() = MultiSymbolBarRing::from_aligned_history(
        normal.symbols.clone(),
        &normal.open,
        &normal.high,
        &normal.low,
        &normal.close,
        &normal.turnover,
        normal.ts_ms,
    )
    .expect("ring");

    for s in 0..EXPECTED_SYMBOL_COUNT {
        let last_c = *normal.close[s].last().expect("close");
        let px = if last_c > 1.0 { last_c } else { 100.0 };
        core.on_quote(s, px * 0.9995, px * 1.0005);
    }

    let actions = core
        .on_minute_close(normal.ts_ms, normal.ts_ms + 100)
        .expect("requote");
    let first_bid = actions
        .iter()
        .find_map(|a| match a {
            WickAction::PlacePostOnlyBid {
                sym_idx,
                client_order_id,
                price,
                qty,
                ..
            } => Some((*sym_idx, client_order_id.clone(), *price, *qty)),
            _ => None,
        })
        .expect("at least one armed bid in normal_market");

    let fill_actions = core
        .on_entry_fill(
            first_bid.0,
            &first_bid.1,
            first_bid.2,
            first_bid.3,
            normal.ts_ms + 1_000,
        )
        .expect("entry fill");
    let tp_id = match &fill_actions[0] {
        WickAction::PlacePostOnlyTpSell {
            client_order_id, ..
        } => client_order_id.clone(),
        other => panic!("expected TP order, got {other:?}"),
    };

    // Simulate a severe -25% single-position loss on $250 slot -> -$62.50 = -6.25% equity -> triggers DAILY_KILL (-5%).
    let closed = core
        .on_exit_fill(
            first_bid.0,
            &tp_id,
            first_bid.2 * 0.75,
            first_bid.3,
            false,
            normal.ts_ms + 5_000,
        )
        .expect("exit fill")
        .expect("closed");
    assert!(closed.net_pnl_usd < -50.0);
    assert!(core.is_daily_kill_halted());
    assert!(!core.is_emergency_max_dd_halted());

    // Same UTC day: requote arms zero bids.
    let halted_actions = core
        .on_minute_close(normal.ts_ms, normal.ts_ms + 60_000)
        .expect("halted requote");
    assert!(!halted_actions
        .iter()
        .any(|a| matches!(a, WickAction::PlacePostOnlyBid { .. })));

    // Next UTC day: DAILY_KILL clears automatically!
    let next_day_ms = normal.ts_ms + 86_400_000;
    core.on_clock(next_day_ms);
    assert!(!core.is_daily_kill_halted());
}

/// Report all three pinned windows after warm-up. Excludes IO, ring setup and scoring.
#[test]
#[ignore = "Release benchmark for the 36 x 51 feature kernel"]
fn benchmark_feature_windows() {
    use std::hint::black_box;
    use std::time::Instant;
    let fixtures = load_layer1_fixtures();
    let rings: Vec<_> = fixtures
        .scenarios
        .iter()
        .map(|s| {
            MultiSymbolBarRing::from_aligned_history(
                s.symbols.clone(),
                &s.open,
                &s.high,
                &s.low,
                &s.close,
                &s.turnover,
                s.ts_ms,
            )
            .unwrap()
        })
        .collect();
    let compute = |i: usize| {
        let s = &fixtures.scenarios[i];
        compute_features_and_breaker(black_box(&rings[i]), s.depth_bps, s.ts_ms).unwrap()
    };
    let mut bytes = vec![];
    for i in 0..rings.len() {
        let (rows, breaker) = compute(i);
        for v in rows.iter().flatten() {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes.extend(serde_json::to_vec(&breaker).unwrap());
    }
    for i in 0..600 {
        black_box(compute(i % rings.len()));
    }
    let start = Instant::now();
    const WINDOWS: usize = 30_000;
    for i in 0..WINDOWS {
        black_box(compute(i % rings.len()));
    }
    let elapsed = start.elapsed();
    println!(
        "windows={WINDOWS} ns/window={} outputs={}",
        elapsed.as_nanos() / WINDOWS as u128,
        sha256_hex(&bytes)
    );
}
