//! Read-only Strategy B shadow. No network, exchange, ledger or state files.
//!
//! Send the feature_export header and consecutive closed minutes on stdin.
//! Each minute may carry decision_ms in that minute and an observed threshold.
//! The caller must verify source availability. The threshold gates only that
//! minute's scores. It cannot prove rolling state, positions, quotes or fills.
//! Cooldown starts empty. Replay earlier decisions before comparing active CB.
//! Read one metadata line, then one line per warm decision. Discard a failed run.

#![forbid(unsafe_code)]

use flate2::read::GzDecoder;
use hft_model_runtime::gbdt::{sha256_hex, LightGbmEnsembleV1, PreparedLightGbmEnsemble};
use serde::Deserialize;
use serde_json::json;
use std::io::{self, BufRead, Read, Write};
use std::time::Instant;
use strategy_gbdt_wick::config::{
    ESTABLISHED_ALL_36, FROZEN_CB_COOLDOWN_MS, FROZEN_DEPTH_BPS, FROZEN_GRACE_WINDOW_MS,
};
use strategy_gbdt_wick::features::{compute_features_and_breaker, FEATURE_NAMES, FEATURE_SCHEMA};
use strategy_gbdt_wick::ring_buffer::{
    MultiSymbolBarRing, OhlcvBar, MINUTE_MS, WARMUP_BARS_REQUIRED,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const MODEL: &str = "409dbab56900f6d5d5ff0d982baedb0107f7ce83a64da2bc2a9b85aa91cd01da";

fn model() -> Result<PreparedLightGbmEnsemble> {
    let gz = include_bytes!(
        "../../../../shared/model-runtime/tests/fixtures/strategy_b_gbdt_v2.json.gz"
    );
    let mut raw = String::new();
    GzDecoder::new(&gz[..]).read_to_string(&mut raw)?;
    if sha256_hex(raw.as_bytes()) != MODEL {
        return Err("unexpected frozen model".into());
    }
    let model = LightGbmEnsembleV1::from_strategy_b_model_json(&raw)?.prepare()?;
    if model.feature_names() != FEATURE_NAMES {
        return Err("frozen feature order mismatch".into());
    }
    Ok(model)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    schema: String,
    symbols: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Minute {
    bar_close_ms: i64,
    rows: Vec<[f64; 5]>,
    decision_ms: Option<i64>,
    threshold: Option<f64>,
}

impl Minute {
    fn ingest(&self, ring: &mut MultiSymbolBarRing) -> Result<i64> {
        let close_ms = self.bar_close_ms;
        let decision = self.decision_ms.unwrap_or(close_ms);
        if self.rows.len() != ring.symbol_count()
            || close_ms < MINUTE_MS
            || close_ms % MINUTE_MS != 0
            || ring
                .last_committed_close_ms()
                .is_some_and(|last| last != close_ms - MINUTE_MS)
        {
            return Err("expected a complete, consecutive UTC minute".into());
        }
        if decision < close_ms
            || decision - close_ms >= MINUTE_MS
            || decision > i64::MAX - FROZEN_CB_COOLDOWN_MS
        {
            return Err("invalid decision time".into());
        }
        if self.threshold.is_some_and(|t| !(0.0..=1.0).contains(&t)) {
            return Err("invalid observed threshold".into());
        }
        for (idx, &[open, high, low, close, turnover]) in self.rows.iter().enumerate() {
            if low <= 0.0 || high < open.max(close) || low > open.min(close) || turnover < 0.0 {
                return Err("invalid OHLC or turnover".into());
            }
            ring.ingest_closed_bar(
                idx,
                OhlcvBar {
                    bar_open_ms: close_ms - MINUTE_MS,
                    open,
                    high,
                    low,
                    close,
                    turnover,
                },
            )?;
        }
        Ok(decision)
    }
}

fn shadow(
    input: impl BufRead,
    mut out: impl Write,
    model: &PreparedLightGbmEnsemble,
) -> Result<()> {
    let mut lines = input.lines();
    let header: Header = serde_json::from_str(&lines.next().ok_or("missing header")??)?;
    if header.schema != FEATURE_SCHEMA || header.symbols != ESTABLISHED_ALL_36 {
        return Err("unexpected schema or symbol order".into());
    }
    let mut ring = MultiSymbolBarRing::new(header.symbols, FROZEN_GRACE_WINDOW_MS)?;
    let metadata = json!({
        "schema": "monday.strategy_b.shadow.v1",
        "symbols": ring.symbols(),
        "feature_names": FEATURE_NAMES.as_slice(),
        "warmup_bars": WARMUP_BARS_REQUIRED,
        "depth_bps": FROZEN_DEPTH_BPS,
        "model_sha256": MODEL,
        "cb_cooldown_ms": FROZEN_CB_COOLDOWN_MS,
        "initial_cb_blocked_until_ms": 0,
    });
    writeln!(out, "{metadata}")?;
    out.flush()?;
    let mut blocked_until_ms = 0;
    for line in lines {
        let minute: Minute = serde_json::from_str(&line?)?;
        let decision_ms = minute.ingest(&mut ring)?;
        // Match paper_replay's feature + inference timer. Never include JSON or I/O.
        let start = Instant::now();
        let Some((features, breaker)) =
            compute_features_and_breaker(&ring, FROZEN_DEPTH_BPS, decision_ms)
        else {
            continue;
        };
        let batch = model.predict_batch_sanitized(&features)?;
        let decision_ns = start.elapsed().as_nanos();
        let scores: Vec<_> = batch.iter().map(|s| s.ensemble_score).collect();
        if breaker.triggered {
            blocked_until_ms = decision_ms + FROZEN_CB_COOLDOWN_MS;
        }
        let cb_active = decision_ms < blocked_until_ms;
        let conditioned = minute.threshold.map(|threshold| {
            let eligible: Vec<_> = scores
                .iter()
                .map(|s| !cb_active && *s >= threshold)
                .collect();
            json!({"threshold":threshold,"eligible":eligible})
        });
        let rows = features.each_ref().map(|row| row.as_slice());
        let result = json!({
            "bar_close_ms":minute.bar_close_ms, "decision_ms":decision_ms,
            "features":rows.as_slice(), "scores":scores, "decision_ns":decision_ns,
            "breaker":breaker, "cb_active":cb_active, "cb_blocked_until_ms":blocked_until_ms,
            "conditioned":conditioned,
        });
        writeln!(out, "{result}")?;
        out.flush()?;
    }
    if !ring.is_ready() {
        return Err("insufficient closed bars for warm-up".into());
    }
    Ok(())
}

fn main() -> Result<()> {
    shadow(
        io::stdin().lock(),
        io::BufWriter::new(io::stdout().lock()),
        &model()?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::fmt::Write;

    fn header() -> String {
        format!(
            "{}\n",
            json!({"schema":FEATURE_SCHEMA,"symbols":ESTABLISHED_ALL_36.as_slice()})
        )
    }

    fn run(input: String, model: &PreparedLightGbmEnsemble) -> Vec<Value> {
        let mut output = Vec::new();
        shadow(input.as_bytes(), &mut output, model).unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn rejects_bad_header_clock_observation_and_incomplete_history() {
        let model = model().unwrap();
        let rows = vec![[1.0; 5]; ESTABLISHED_ALL_36.len()];
        let first = json!({"bar_close_ms":60000,"rows":rows});
        for (field, bad) in [
            ("bar_close_ms", json!(60001)),
            ("decision_ms", json!(59999)),
            ("decision_ms", json!(120000)),
            ("threshold", json!(-0.01)),
            ("threshold", json!(1.01)),
            ("rows", json!([])),
            ("quote", json!(1.0)),
        ] {
            let mut row = first.clone();
            row[field] = bad;
            let result = shadow(
                format!("{}{row}\n", header()).as_bytes(),
                io::sink(),
                &model,
            );
            assert!(
                !result.unwrap_err().to_string().contains("warm-up"),
                "{field}"
            );
        }
        let mut bad_bar = first.clone();
        bad_bar["rows"][0][2] = json!(2);
        for (input, reason) in [
            (header().replace("BTCUSDT", "ETHUSDT"), "order"),
            (header().replace(FEATURE_SCHEMA, "wrong"), "schema"),
            (format!("{}{bad_bar}", header()), "OHLC"),
            (format!("{}{first}", header()), "warm-up"),
            (format!("{}{first}\n{first}", header()), "consecutive"),
            (
                format!(
                    "{}{first}\n{}",
                    header(),
                    json!({"bar_close_ms":180000,"rows":rows})
                ),
                "consecutive",
            ),
        ] {
            let err = shadow(input.as_bytes(), io::sink(), &model).unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
        }
    }

    #[test]
    fn delayed_clock_uses_whole_seconds_and_carries_only_the_breaker() {
        let model = model().unwrap();
        let mut input = header();
        let mut rows = vec![[1.0; 5]; ESTABLISHED_ALL_36.len()];
        for i in 1..WARMUP_BARS_REQUIRED {
            writeln!(
                input,
                "{}",
                json!({"bar_close_ms":i as i64*MINUTE_MS,"rows":rows})
            )
            .unwrap();
        }
        let close = WARMUP_BARS_REQUIRED as i64 * MINUTE_MS;
        for row in &mut rows[..8] {
            row[1] = 1.02;
        }
        writeln!(
            input,
            "{}",
            json!({"bar_close_ms":close,"decision_ms":close+1500,"rows":rows,"threshold":0.0})
        )
        .unwrap();
        for row in &mut rows[..8] {
            row[1] = 1.0;
        }
        for i in 1..=75 {
            writeln!(
                input,
                "{}",
                json!({"bar_close_ms":close+i*MINUTE_MS,"rows":rows})
            )
            .unwrap();
        }
        let lines = run(input, &model);
        assert_eq!(lines.len(), 77);
        let first = &lines[1];
        let hour_sin =
            (std::f64::consts::TAU * ((close / 1000 + 1) % 86400) as f64 / 86400.0).sin();
        assert_eq!(
            first["features"][0][46].as_f64().unwrap() as f32,
            hour_sin as f32
        );
        assert_eq!(first["breaker"]["triggered"], true);
        assert_eq!(first["conditioned"]["eligible"], json!(vec![false; 36]));
        assert!(lines[2]["conditioned"].is_null());
        assert_eq!(lines[16]["breaker"]["triggered"], false);
        assert_eq!(lines[16]["cb_active"], true);
        assert_eq!(lines[75]["cb_active"], false);
    }

    #[test]
    fn streamed_features_scores_and_breakers_match_frozen_python_cases() {
        let model = model().unwrap();
        let fixture =
            include_bytes!("../tests/fixtures/strategy_b_v2_layer1_golden_fixtures.json.gz");
        let reference: Value = serde_json::from_reader(GzDecoder::new(&fixture[..])).unwrap();
        let cases = reference["scenarios"].as_array().unwrap();
        assert_eq!(cases.len(), 3);
        for case in cases {
            let mut input = header();
            let ts = case["ts_ms"].as_i64().unwrap();
            for t in 0..WARMUP_BARS_REQUIRED {
                let close = ts - (WARMUP_BARS_REQUIRED - t - 1) as i64 * MINUTE_MS;
                let rows: Vec<_> = (0..ESTABLISHED_ALL_36.len())
                    .map(|s| ["O", "H", "L", "C", "TV"].map(|key| &case[key][s][t]))
                    .collect();
                writeln!(
                    input,
                    "{}",
                    json!({"bar_close_ms":close,"rows":rows,"threshold":0.65})
                )
                .unwrap();
            }
            let lines = run(input, &model);
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0]["feature_names"], reference["feature_names"]);
            assert_eq!(lines[0]["symbols"], case["symbols"]);
            assert_eq!(lines[0]["model_sha256"], reference["model_sha256"]);
            let out = &lines[1];
            assert_eq!(out["bar_close_ms"], ts);
            assert_eq!(out["decision_ms"], ts);
            assert_eq!(out["cb_active"], case["expected_cb_trig"]);
            for s in 0..ESTABLISHED_ALL_36.len() {
                let score = case["expected_ensemble_scores_36"][s].as_f64().unwrap();
                assert!((out["scores"][s].as_f64().unwrap() - score).abs() <= 1e-12);
                assert_eq!(
                    out["conditioned"]["eligible"][s],
                    out["cb_active"] == false && score >= 0.65
                );
                for f in 0..FEATURE_NAMES.len() {
                    let actual = out["features"][s][f].as_f64().unwrap() as f32;
                    let expected =
                        case["expected_features_f32_36x51"][s][f].as_f64().unwrap() as f32;
                    assert!((actual - expected).abs() <= 1e-5, "symbol {s} column {f}");
                }
            }
        }
    }
}
