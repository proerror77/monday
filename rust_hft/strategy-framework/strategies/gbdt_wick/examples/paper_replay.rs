//! Local Strategy B decision replay. No feed, credentials, order gateway or state writes.
//! Run with cargo run --release -p hft-strategy-gbdt-wick --example paper_replay.
//! Optional argument: a gzip file of aligned OHLCV cases in the layer-1 fixture format.
//! The synthetic quote and three fill probes are fixed across both languages.
#![forbid(unsafe_code)]

use flate2::read::GzDecoder;
use hft_model_runtime::gbdt::{sha256_hex, LightGbmEnsembleV1, PreparedLightGbmEnsemble};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{fs::File, hint::black_box, io::Read, path::PathBuf, time::Instant};
use strategy_gbdt_wick::{
    config::{
        GbdtWickConfig, SymbolPrecision, ESTABLISHED_ALL_36, FROZEN_DEPTH_BPS, FROZEN_TTL_MS,
    },
    engine::{ExitReason, GbdtWickCore, WickAction},
    features::compute_features_and_breaker,
    ring_buffer::MultiSymbolBarRing,
};

const MODEL: &str = "409dbab56900f6d5d5ff0d982baedb0107f7ce83a64da2bc2a9b85aa91cd01da";
const ROOT: &str = env!("CARGO_MANIFEST_DIR");
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize)]
struct Cases {
    model_sha256: String,
    feature_names: Vec<String>,
    scenarios: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    symbols: Vec<String>,
    ts_ms: i64,
    depth_bps: f64,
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
}

fn model() -> Result<PreparedLightGbmEnsemble> {
    let path = PathBuf::from(ROOT)
        .join("../../../shared/model-runtime/tests/fixtures/strategy_b_gbdt_v2.json.gz");
    let mut raw = String::new();
    GzDecoder::new(File::open(path)?).read_to_string(&mut raw)?;
    if sha256_hex(raw.as_bytes()) != MODEL {
        return Err("unexpected frozen model".into());
    }
    Ok(LightGbmEnsembleV1::from_strategy_b_model_json(&raw)?.prepare()?)
}

fn load(path: PathBuf, model: &PreparedLightGbmEnsemble) -> Result<Vec<Case>> {
    let cases: Cases = serde_json::from_reader(GzDecoder::new(File::open(path)?))?;
    if cases.model_sha256 != MODEL
        || cases.scenarios.is_empty()
        || cases.feature_names != model.feature_names()
    {
        return Err("model mismatch or empty replay".into());
    }
    Ok(cases.scenarios)
}

// Supply explicit full fills. The Rust core owns the exits and cancellation gate.
// These test vectors do not assert venue matching, slippage or PnL parity.
fn fill_probe(core: &mut GbdtWickCore, bid: &WickAction, now: i64, probe: usize) -> Result<Value> {
    let WickAction::PlacePostOnlyBid {
        sym_idx: s,
        client_order_id,
        price,
        qty,
        ..
    } = bid
    else {
        return Err("expected bid".into());
    };
    let entry = now + 250 + probe as i64 * 1_000;
    let tp = core.on_entry_fill(*s, client_order_id, *price, *qty, entry)?;
    let [WickAction::PlacePostOnlyTpSell {
        client_order_id: tp_id,
        price: tp_px,
        ..
    }] = tp.as_slice()
    else {
        return Err("expected passive TP after entry".into());
    };
    let (id, px, maker, time) = if probe == 0 {
        (tp_id.clone(), *tp_px, true, entry + 250)
    } else {
        let (actions, time, fill) = if probe == 1 {
            core.on_quote(*s, 90.0, 90.02);
            (core.on_trade(*s, 90.0, entry + 500), entry + 500, 90.0)
        } else {
            if !core.on_clock(entry + FROZEN_TTL_MS - 1).is_empty() {
                return Err("premature timeout".into());
            }
            (
                core.on_clock(entry + FROZEN_TTL_MS),
                entry + FROZEN_TTL_MS + 250,
                99.99,
            )
        };
        if !matches!(actions.as_slice(), [WickAction::CancelOrder{client_order_id,..}] if client_order_id == tp_id)
        {
            return Err("expected cancellation before IOC".into());
        }
        let released = core.on_order_canceled(*s, tp_id, time);
        let [WickAction::PlaceLimitIocSell {
            client_order_id,
            price,
            ..
        }] = released.as_slice()
        else {
            return Err("expected IOC on cancellation acknowledgement".into());
        };
        if *price > fill {
            return Err("synthetic fill outside IOC limit".into());
        }
        (client_order_id.clone(), fill, false, time)
    };
    let trade = core
        .on_exit_fill(*s, &id, px, *qty, maker, time)?
        .ok_or("partial close")?;
    let reason = match trade.reason {
        ExitReason::TpPassive => "TP_PASSIVE",
        ExitReason::CatastrophicSl => "CATASTROPHIC_SL",
        ExitReason::TtlTimeout => "TTL_60M_TAKER",
        _ => return Err("unexpected exit".into()),
    };
    Ok(
        json!({"symbol":trade.symbol, "entry":trade.entry_px, "exit":trade.avg_exit_px, "reason":reason,
        "q50":core.rolling_q50().threshold()}),
    )
}

fn replay(case: &Case, model: &PreparedLightGbmEnsemble) -> Result<Value> {
    if case.symbols != ESTABLISHED_ALL_36
        || case.depth_bps != FROZEN_DEPTH_BPS
        || case.ts_ms < 0
        || case.ts_ms > i64::MAX - 2 * FROZEN_TTL_MS
        || case.ts_ms % 60_000 != 0
    {
        return Err("unexpected symbol order, timestamp or depth".into());
    }
    for values in [
        &case.open,
        &case.high,
        &case.low,
        &case.close,
        &case.turnover,
    ] {
        if values.len() != ESTABLISHED_ALL_36.len()
            || values
                .iter()
                .any(|row| row.len() != 1445 || row.iter().any(|v| !v.is_finite()))
        {
            return Err("expected 36 aligned rows of 1445 closed bars".into());
        }
    }
    let ring = MultiSymbolBarRing::from_aligned_history(
        case.symbols.clone(),
        &case.open,
        &case.high,
        &case.low,
        &case.close,
        &case.turnover,
        case.ts_ms,
    )?;
    // Measure the same 36-row feature + inference workload even on blocked cases.
    // Exclude setup, input decoding, policy, reporting and fill probes.
    let evaluate = || -> Result<_> {
        let (rows, _) = compute_features_and_breaker(&ring, case.depth_bps, case.ts_ms)
            .ok_or("insufficient warmup")?;
        Ok((rows, model.predict_batch_sanitized(&rows)?))
    };
    let (rows, scores) = evaluate()?;
    let start = Instant::now();
    for _ in 0..32 {
        black_box(evaluate()?);
    }
    let elapsed = start.elapsed().as_nanos() / 32;
    let precision = case
        .symbols
        .iter()
        .map(|symbol| SymbolPrecision {
            symbol: symbol.clone(),
            tick_size: 0.01,
            qty_step: 0.0001,
            min_order_qty: 0.0001,
            min_notional_value: 5.0,
        })
        .collect();
    let config = GbdtWickConfig::strategy_b_v2_default(precision, 1000.0);
    let mut core = GbdtWickCore::new(config, model.clone(), case.ts_ms, None)?;
    *core.ring_mut() = ring;
    for s in 0..case.symbols.len() {
        core.on_quote(s, 99.99, 100.01);
    }
    let actions = core.on_minute_close(case.ts_ms, case.ts_ms)?;
    let cb = core.is_cb_active(case.ts_ms);
    let threshold = core.rolling_q50().threshold();
    let mut bids = Vec::new();
    let mut fills = Vec::new();
    for action in &actions {
        if let WickAction::PlacePostOnlyBid {
            symbol,
            price,
            score,
            ..
        } = action
        {
            bids.push(json!([symbol, price, score]));
            if fills.len() < 3 {
                fills.push(fill_probe(&mut core, action, case.ts_ms, fills.len())?);
            }
        }
    }
    let features: Vec<_> = rows.iter().map(|row| row.as_slice()).collect();
    let scores: Vec<_> = scores.iter().map(|s| s.ensemble_score).collect();
    Ok(
        json!({"name":case.name,"ns_per_batch":elapsed,"features":features,"scores":scores,
        "threshold":threshold,"breaker":cb,"bids":bids,"fills":fills}),
    )
}

fn default_path() -> PathBuf {
    PathBuf::from(ROOT).join("tests/fixtures/strategy_b_v2_layer1_golden_fixtures.json.gz")
}

fn main() -> Result<()> {
    let model = model()?;
    let path = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(default_path);
    let rows = load(path, &model)?
        .iter()
        .map(|case| replay(case, &model))
        .collect::<Result<Vec<_>>>()?;
    println!("{}", json!({"model_sha256":MODEL, "scenarios":rows}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_cases_gate_quotes_and_replay_known_full_fills() -> Result<()> {
        let model = model()?;
        let mut cases = load(default_path(), &model)?;
        assert_eq!(cases.len(), 3);
        for (case, blocked) in cases.iter().zip([false, true, false]) {
            let row = replay(case, &model)?;
            assert_eq!(row["breaker"], blocked);
            let bids = row["bids"].as_array().unwrap();
            let fills = row["fills"].as_array().unwrap();
            if blocked {
                assert!(bids.is_empty() && fills.is_empty());
                continue;
            }
            assert_eq!(bids.len(), ESTABLISHED_ALL_36.len());
            assert_eq!(fills.len(), 3);
            for (index, (reason, price)) in [
                ("TP_PASSIVE", 100.0),
                ("CATASTROPHIC_SL", 90.0),
                ("TTL_60M_TAKER", 99.99),
            ]
            .into_iter()
            .enumerate()
            {
                assert_eq!(fills[index]["symbol"], ESTABLISHED_ALL_36[index]);
                assert_eq!(fills[index]["entry"], 98.0);
                assert_eq!(fills[index]["reason"], reason);
                assert_eq!(fills[index]["exit"], price);
            }
        }
        cases[0].symbols.swap(0, 1);
        assert!(replay(&cases[0], &model).is_err());
        Ok(())
    }
}
