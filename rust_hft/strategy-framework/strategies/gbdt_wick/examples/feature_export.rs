//! Local research export. No venue, model, order or network access.
//!
//! Run `cargo run --release -p hft-strategy-gbdt-wick --example feature_export`.
//! Pipe JSON lines on stdin. First send {"schema":"monday.strategy_b.features.v1",
//! "symbols":[...]} in frozen order. Each next line is {"bar_close_ms":...,
//! "rows":[[open,high,low,close,turnover],...]}, one row per symbol.
//! Use only data available at each bar close. The exporter cannot prove source availability.
//! Read the metadata line, then one result per complete minute after warm-up.
//! Discard the output on a nonzero exit. Python consumers should cast rows to NumPy float32.

#![forbid(unsafe_code)]

use serde::Deserialize;
use serde_json::json;
use std::io::{self, BufRead, Write};
use strategy_gbdt_wick::config::{ESTABLISHED_ALL_36, FROZEN_DEPTH_BPS, FROZEN_GRACE_WINDOW_MS};
use strategy_gbdt_wick::features::{compute_features_and_breaker, FEATURE_NAMES, FEATURE_SCHEMA};
use strategy_gbdt_wick::ring_buffer::{
    MultiSymbolBarRing, OhlcvBar, MINUTE_MS, WARMUP_BARS_REQUIRED,
};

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
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn export(input: impl BufRead, mut out: impl Write) -> Result<()> {
    let mut lines = input.lines();
    let header: Header = serde_json::from_str(&lines.next().ok_or("missing header")??)?;
    if header.schema != FEATURE_SCHEMA || header.symbols != ESTABLISHED_ALL_36 {
        return Err("unexpected schema or symbol order".into());
    }
    let mut ring = MultiSymbolBarRing::new(header.symbols, FROZEN_GRACE_WINDOW_MS)?;
    let metadata = json!({
        "schema": FEATURE_SCHEMA,
        "symbols": ring.symbols(),
        "feature_names": FEATURE_NAMES.as_slice(),
        "interval_ms": MINUTE_MS,
        "warmup_bars": WARMUP_BARS_REQUIRED,
        "time": "UTC bar close, inclusive",
        "depth_bps": FROZEN_DEPTH_BPS,
        "precision": "f64 calculation, f32 output, non-finite features replaced with zero",
        "tv_rank_cs": "ascending 1440-bar mean, missing mapped to -1, stable in symbol order"
    });
    writeln!(out, "{metadata}")?;

    for line in lines {
        let Minute { bar_close_ms, rows } = serde_json::from_str(&line?)?;
        if rows.len() != ring.symbol_count()
            || bar_close_ms < MINUTE_MS
            || bar_close_ms % MINUTE_MS != 0
            || ring
                .last_committed_close_ms()
                .is_some_and(|last| last != bar_close_ms - MINUTE_MS)
        {
            return Err("expected a complete, consecutive UTC minute".into());
        }
        for (idx, [open, high, low, close, turnover]) in rows.into_iter().enumerate() {
            if low <= 0.0 || high < open.max(close) || low > open.min(close) || turnover < 0.0 {
                return Err("invalid OHLC or turnover".into());
            }
            ring.ingest_closed_bar(
                idx,
                OhlcvBar {
                    bar_open_ms: bar_close_ms - MINUTE_MS,
                    open,
                    high,
                    low,
                    close,
                    turnover,
                },
            )?;
        }
        if let Some((features, breaker)) =
            compute_features_and_breaker(&ring, FROZEN_DEPTH_BPS, bar_close_ms)
        {
            let rows = features.each_ref().map(|row| row.as_slice());
            let result = json!({
                "bar_close_ms": bar_close_ms,
                "rows": rows.as_slice(),
                "breaker": breaker,
            });
            writeln!(out, "{result}")?;
        }
    }
    if !ring.is_ready() {
        return Err("insufficient closed bars for warm-up".into());
    }
    Ok(out.flush()?)
}

fn main() -> Result<()> {
    export(io::stdin().lock(), io::BufWriter::new(io::stdout().lock()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::fmt::Write;

    fn header() -> String {
        format!(
            "{}\n",
            json!({"schema": FEATURE_SCHEMA, "symbols": ESTABLISHED_ALL_36.as_slice()})
        )
    }

    fn rows() -> String {
        let rows: Vec<_> = (0..ESTABLISHED_ALL_36.len())
            .map(|s| [1, 1, 1, 1, s % 3])
            .collect();
        serde_json::to_string(&rows).unwrap()
    }

    #[test]
    fn emit_only_warm_windows_and_break_turnover_ties_by_input_order() {
        let mut input = header();
        let rows = rows();
        for i in 1..=WARMUP_BARS_REQUIRED + 1 {
            writeln!(
                input,
                r#"{{"bar_close_ms":{},"rows":{rows}}}"#,
                i as i64 * MINUTE_MS
            )
            .unwrap();
        }
        let mut out = Vec::new();
        export(input.as_bytes(), &mut out).unwrap();
        let result = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = result
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["feature_names"][27], "tv_rank_cs");
        for (i, batch) in lines[1..].iter().enumerate() {
            assert_eq!(
                batch["bar_close_ms"],
                (WARMUP_BARS_REQUIRED + i) as i64 * MINUTE_MS
            );
            assert_eq!(batch["breaker"]["triggered"], false);
            let rows = batch["rows"].as_array().unwrap();
            assert_eq!(rows.len(), ESTABLISHED_ALL_36.len());
            for (s, row) in rows.iter().enumerate() {
                assert_eq!(row.as_array().unwrap().len(), FEATURE_NAMES.len());
                let rank = (s % 3) * 12 + s / 3;
                assert_eq!(row[27].as_f64().unwrap() as f32, rank as f32 / 35.0);
            }
        }
    }

    #[test]
    fn reject_drift_and_incomplete_or_gapped_minutes() {
        let rows = rows();
        let first = format!(r#"{{"bar_close_ms":60000,"rows":{rows}}}"#);
        let next = first.replace("60000", "180000");
        for (data, reason) in [
            (header().replace("BTCUSDT", "DOGEUSDT"), "symbol order"),
            (header().replace(FEATURE_SCHEMA, "unknown"), "schema"),
            (format!("{}{}\n", header(), first), "warm-up"),
            (format!("{}{}\n{}\n", header(), first, next), "consecutive"),
            (format!("{}{}\n{}\n", header(), first, first), "consecutive"),
            (
                format!("{}{}\n", header(), first.replace(&rows, "[]")),
                "complete",
            ),
            (
                format!("{}{}\n", header(), first.replace("[1,1,1,1,", "[1,1,1,2,")),
                "OHLC",
            ),
        ] {
            let error = export(data.as_bytes(), io::sink()).unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
        }
    }
}
