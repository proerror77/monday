//! Off-box QuestDB Influx Line Protocol (ILP) encoder and cold sink.
//!
//! Strictly out-of-band inside leaf-only `hft-foundry-seam` (ADR-0005 / §7.3):
//! refuses execution when `HFT_LIVE_TRADING_VPS=1` is set and writes nanosecond-precision
//! ILP lines for off-box QuestDB microsecond `ASOF JOIN` slippage and adverse-selection SQL.

#![forbid(unsafe_code)]

use crate::redact::{assert_no_secrets_str, redact_text, validate_foundry_url};
use crate::telemetry::{
    ensure_off_box_environment, ColdFillEvent, ColdOrderEvent, ColdTelemetryRecord,
    ColdTelemetrySink, ColdTickEvent, SinkFuture, SinkReceipt,
};
use crate::SeamError;
use hft_fs_safety::{ensure_not_symlink, ensure_real_directory};
use hft_governance_contracts::cold_telemetry::ExecutionQualityRollup;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::redirect::Policy;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use url::Url;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

/// Default maximum ILP lines flushed per HTTP/file batch chunk.
pub const DEFAULT_MAX_BATCH_LINES: usize = 500;

/// Default HTTP write timeout in milliseconds for QuestDB `/write?precision=ns`.
pub const DEFAULT_HTTP_TIMEOUT_MS: u64 = 10_000;

/// Default off-box QuestDB measurement/table names for cold execution telemetry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestDbTableNames {
    pub ticks: String,
    pub orders: String,
    pub fills: String,
    pub rollups: String,
}

impl Default for QuestDbTableNames {
    fn default() -> Self {
        Self {
            ticks: "monday_exec_ticks_v1".to_string(),
            orders: "monday_exec_orders_v1".to_string(),
            fills: "monday_exec_fills_v1".to_string(),
            rollups: "monday_exec_rollups_v1".to_string(),
        }
    }
}

impl QuestDbTableNames {
    pub fn validate(&self) -> Result<(), SeamError> {
        for (label, name) in [
            ("ticks", self.ticks.as_str()),
            ("orders", self.orders.as_str()),
            ("fills", self.fills.as_str()),
            ("rollups", self.rollups.as_str()),
        ] {
            validate_ilp_identifier(label, name)?;
        }
        Ok(())
    }
}

/// Typed Influx Line Protocol field value.
#[derive(Debug, Clone, PartialEq)]
pub enum IlpFieldValue {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
}

fn validate_ilp_identifier(label: &str, value: &str) -> Result<(), SeamError> {
    if value.trim().is_empty() {
        return Err(SeamError::Validation(format!(
            "ILP {label} cannot be empty or whitespace"
        )));
    }
    if value.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
        return Err(SeamError::Validation(format!(
            "ILP {label} contains forbidden control characters"
        )));
    }
    Ok(())
}

fn escape_measurement(input: &str, out: &mut String) {
    for ch in input.chars() {
        match ch {
            '\\' | ',' | ' ' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
}

fn escape_tag_or_field_key(input: &str, out: &mut String) {
    for ch in input.chars() {
        match ch {
            '\\' | ',' | '=' | ' ' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
}

fn escape_string_field(input: &str, out: &mut String) {
    out.push('"');
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
}

fn format_ilp_float(field: &str, value: f64, out: &mut String) -> Result<(), SeamError> {
    if !value.is_finite() {
        return Err(SeamError::Validation(format!(
            "ILP float field '{field}' must be finite"
        )));
    }
    let normalized = if value == 0.0 { 0.0 } else { value };
    let rendered = format!("{normalized}");
    out.push_str(&rendered);
    if !rendered.contains('.') {
        out.push_str(".0");
    }
    Ok(())
}

fn u64_to_ilp_int(field: &str, value: u64) -> Result<IlpFieldValue, SeamError> {
    i64::try_from(value).map(IlpFieldValue::Int).map_err(|_| {
        SeamError::Validation(format!(
            "ILP integer field '{field}' value {value} exceeds i64::MAX"
        ))
    })
}

fn micros_to_nanos(ts_us: i64) -> Result<i64, SeamError> {
    if ts_us < 0 {
        return Err(SeamError::Validation(format!(
            "ILP timestamp ts_us must be non-negative, got {ts_us}"
        )));
    }
    ts_us.checked_mul(1_000).ok_or_else(|| {
        SeamError::Validation(format!(
            "ILP timestamp ts_us {ts_us} overflows nanosecond i64"
        ))
    })
}

/// Encodes one deterministic Influx Line Protocol line with lexicographically sorted tags
/// and fields, redacted strings, finite-checked floats, `i`-suffixed integers, `t`/`f` bools,
/// and a nanosecond Unix timestamp terminated by `\n`.
pub fn encode_ilp_line(
    measurement: &str,
    tags: &[(&str, &str)],
    fields: &[(&str, IlpFieldValue)],
    ts_ns: i64,
) -> Result<String, SeamError> {
    validate_ilp_identifier("measurement", measurement)?;
    if ts_ns < 0 {
        return Err(SeamError::Validation(format!(
            "ILP nanosecond timestamp must be non-negative, got {ts_ns}"
        )));
    }
    if fields.is_empty() {
        return Err(SeamError::Validation(
            "ILP line must include at least one field".to_string(),
        ));
    }

    let mut sorted_tags: BTreeMap<&str, String> = BTreeMap::new();
    for &(key, raw_value) in tags {
        if key.trim().is_empty() || key.bytes().any(|b| b == 0) {
            return Err(SeamError::Validation(
                "ILP tag key cannot be empty or contain NUL".to_string(),
            ));
        }
        if raw_value.trim().is_empty() || raw_value.bytes().any(|b| b == 0) {
            return Err(SeamError::Validation(format!(
                "ILP tag '{key}' value cannot be empty or contain NUL"
            )));
        }
        let redacted = redact_text(raw_value);
        if sorted_tags.insert(key, redacted).is_some() {
            return Err(SeamError::Validation(format!(
                "duplicate ILP tag key '{key}'"
            )));
        }
    }

    let mut sorted_fields: BTreeMap<&str, &IlpFieldValue> = BTreeMap::new();
    for (key, value) in fields {
        if key.trim().is_empty() || key.bytes().any(|b| b == 0) {
            return Err(SeamError::Validation(
                "ILP field key cannot be empty or contain NUL".to_string(),
            ));
        }
        if sorted_fields.insert(key, value).is_some() {
            return Err(SeamError::Validation(format!(
                "duplicate ILP field key '{key}'"
            )));
        }
    }

    let mut line = String::with_capacity(256);
    escape_measurement(measurement, &mut line);

    for (key, val) in &sorted_tags {
        line.push(',');
        escape_tag_or_field_key(key, &mut line);
        line.push('=');
        escape_tag_or_field_key(val, &mut line);
    }

    line.push(' ');
    for (idx, (key, val)) in sorted_fields.iter().enumerate() {
        if idx > 0 {
            line.push(',');
        }
        escape_tag_or_field_key(key, &mut line);
        line.push('=');
        match val {
            IlpFieldValue::Int(v) => {
                line.push_str(&v.to_string());
                line.push('i');
            }
            IlpFieldValue::Float(v) => format_ilp_float(key, *v, &mut line)?,
            IlpFieldValue::Bool(b) => line.push(if *b { 't' } else { 'f' }),
            IlpFieldValue::Str(s) => {
                if s.bytes().any(|b| b == 0) {
                    return Err(SeamError::Validation(format!(
                        "ILP string field '{key}' contains forbidden NUL byte"
                    )));
                }
                let redacted = redact_text(s);
                escape_string_field(&redacted, &mut line);
            }
        }
    }

    line.push(' ');
    line.push_str(&ts_ns.to_string());
    line.push('\n');

    assert_no_secrets_str(&line, "questdb_ilp_line")?;
    Ok(line)
}

/// Encodes one [`ColdTelemetryRecord`] into a QuestDB nanosecond ILP line.
pub fn encode_ilp_record(
    record: &ColdTelemetryRecord,
    tables: &QuestDbTableNames,
) -> Result<String, SeamError> {
    match record {
        ColdTelemetryRecord::Tick(tick) => encode_tick_ilp(tick, &tables.ticks),
        ColdTelemetryRecord::Order(order) => encode_order_ilp(order, &tables.orders),
        ColdTelemetryRecord::Fill(fill) => encode_fill_ilp(fill, &tables.fills),
        ColdTelemetryRecord::Rollup(rollup) => encode_rollup_ilp(rollup, &tables.rollups),
    }
}

fn encode_tick_ilp(tick: &ColdTickEvent, table: &str) -> Result<String, SeamError> {
    let ts_ns = micros_to_nanos(tick.ts_us)?;
    let tags = [
        ("environment", tick.environment.as_str()),
        ("symbol", tick.symbol.as_str()),
        ("venue_id", tick.venue_id.as_str()),
    ];
    let fields = [
        ("ask_px", IlpFieldValue::Float(tick.ask_px)),
        ("bid_px", IlpFieldValue::Float(tick.bid_px)),
        ("mid_px", IlpFieldValue::Float(tick.mid_px)),
        ("seq", u64_to_ilp_int("seq", tick.seq)?),
        ("spread_bps", IlpFieldValue::Float(tick.spread_bps)),
    ];
    encode_ilp_line(table, &tags, &fields, ts_ns)
}

fn encode_order_ilp(order: &ColdOrderEvent, table: &str) -> Result<String, SeamError> {
    let ts_ns = micros_to_nanos(order.ts_us)?;
    let tags = [
        ("account_id", order.account_id.as_str()),
        ("environment", order.environment.as_str()),
        ("event_type", order.event_type.as_str()),
        ("side", order.side.as_str()),
        ("strategy_version_id", order.strategy_version_id.as_str()),
        ("symbol", order.symbol.as_str()),
        ("venue_id", order.venue_id.as_str()),
    ];
    let fields = [
        (
            "latency_us",
            u64_to_ilp_int("latency_us", order.latency_us)?,
        ),
        ("order_id", IlpFieldValue::Str(order.order_id.clone())),
        ("price", IlpFieldValue::Float(order.price)),
        ("qty", IlpFieldValue::Float(order.qty)),
    ];
    encode_ilp_line(table, &tags, &fields, ts_ns)
}

fn encode_fill_ilp(fill: &ColdFillEvent, table: &str) -> Result<String, SeamError> {
    let ts_ns = micros_to_nanos(fill.ts_us)?;
    let tags = [
        ("account_id", fill.account_id.as_str()),
        ("environment", fill.environment.as_str()),
        ("exit_reason", fill.exit_reason.as_str()),
        ("side", fill.side.as_str()),
        ("strategy_version_id", fill.strategy_version_id.as_str()),
        ("symbol", fill.symbol.as_str()),
        ("venue_id", fill.venue_id.as_str()),
    ];
    let fields = [
        ("fee_bps", IlpFieldValue::Float(fill.fee_bps)),
        ("fill_id", IlpFieldValue::Str(fill.fill_id.clone())),
        ("fill_px", IlpFieldValue::Float(fill.fill_px)),
        ("is_partial", IlpFieldValue::Bool(fill.is_partial)),
        ("mid_px", IlpFieldValue::Float(fill.mid_px)),
        ("net_bps", IlpFieldValue::Float(fill.net_bps)),
        ("order_id", IlpFieldValue::Str(fill.order_id.clone())),
        ("qty", IlpFieldValue::Float(fill.qty)),
        (
            "realized_half_spread_bps",
            IlpFieldValue::Float(fill.realized_half_spread_bps),
        ),
    ];
    encode_ilp_line(table, &tags, &fields, ts_ns)
}

fn encode_rollup_ilp(rollup: &ExecutionQualityRollup, table: &str) -> Result<String, SeamError> {
    rollup.validate()?;
    let ts_ns = rollup.window_to.timestamp_nanos_opt().ok_or_else(|| {
        SeamError::Validation(
            "rollup window_to timestamp is out of i64 nanosecond range".to_string(),
        )
    })?;
    let window_from_ns = rollup.window_from.timestamp_nanos_opt().ok_or_else(|| {
        SeamError::Validation(
            "rollup window_from timestamp is out of i64 nanosecond range".to_string(),
        )
    })?;
    let tags = [
        ("account_id", rollup.account_id.as_str()),
        ("environment", rollup.environment.as_str()),
        ("strategy_version_id", rollup.strategy_version_id.as_str()),
        ("venue_id", rollup.venue_id.as_str()),
    ];
    let sc = &rollup.selectivity_counters;
    let mut fields = vec![
        (
            "burst_latency_applied_count",
            u64_to_ilp_int(
                "burst_latency_applied_count",
                sc.burst_latency_applied_count,
            )?,
        ),
        (
            "cancel_race_fill_count",
            u64_to_ilp_int("cancel_race_fill_count", sc.cancel_race_fill_count)?,
        ),
        (
            "max_drawdown_pct",
            IlpFieldValue::Float(rollup.max_drawdown_pct),
        ),
        ("mean_net_bps", IlpFieldValue::Float(rollup.mean_net_bps)),
        (
            "missed_touch_queue_count",
            u64_to_ilp_int("missed_touch_queue_count", sc.missed_touch_queue_count)?,
        ),
        (
            "partial_fill_count",
            u64_to_ilp_int("partial_fill_count", sc.partial_fill_count)?,
        ),
        (
            "payload_digest",
            IlpFieldValue::Str(rollup.payload_digest.clone()),
        ),
        (
            "post_only_reject_count",
            u64_to_ilp_int("post_only_reject_count", sc.post_only_reject_count)?,
        ),
        (
            "realized_half_spread_p50_bps",
            IlpFieldValue::Float(rollup.realized_half_spread_p50_bps),
        ),
        (
            "realized_half_spread_p90_bps",
            IlpFieldValue::Float(rollup.realized_half_spread_p90_bps),
        ),
        ("sl_hits", u64_to_ilp_int("sl_hits", rollup.sl_hits)?),
        ("tp_hits", u64_to_ilp_int("tp_hits", rollup.tp_hits)?),
        (
            "trade_count",
            u64_to_ilp_int("trade_count", rollup.trade_count)?,
        ),
        ("ttl_exits", u64_to_ilp_int("ttl_exits", rollup.ttl_exits)?),
        ("window_from_ns", IlpFieldValue::Int(window_from_ns)),
    ];
    if let Some(gap) = rollup.fill_selectivity_gap_bps {
        fields.push(("fill_selectivity_gap_bps", IlpFieldValue::Float(gap)));
    }
    if let Some(armed) = rollup.evaluated_armed_signals {
        fields.push((
            "evaluated_armed_signals",
            u64_to_ilp_int("evaluated_armed_signals", armed)?,
        ));
    }
    if let Some(missed) = rollup.missed_deep_wicks_count {
        fields.push((
            "missed_deep_wicks_count",
            u64_to_ilp_int("missed_deep_wicks_count", missed)?,
        ));
    }
    if let Some(ref sym) = rollup.top_symbol {
        fields.push(("top_symbol", IlpFieldValue::Str(sym.clone())));
    }
    if let Some(share) = rollup.top_symbol_share_pct {
        fields.push(("top_symbol_share_pct", IlpFieldValue::Float(share)));
    }
    if let Some(ref table_ref) = rollup.questdb_table_ref {
        fields.push(("questdb_table_ref", IlpFieldValue::Str(table_ref.clone())));
    }
    if let Some(ref snapshot_id) = rollup.portfolio_snapshot_id {
        fields.push((
            "portfolio_snapshot_id",
            IlpFieldValue::Str(snapshot_id.clone()),
        ));
    }
    if let Some(fvt) = rollup.feed_validity_transitions {
        fields.push((
            "feed_stale_transitions",
            u64_to_ilp_int("feed_stale_transitions", fvt.stale_count)?,
        ));
        fields.push((
            "feed_crossed_transitions",
            u64_to_ilp_int("feed_crossed_transitions", fvt.crossed_count)?,
        ));
        fields.push((
            "feed_gapped_transitions",
            u64_to_ilp_int("feed_gapped_transitions", fvt.gapped_count)?,
        ));
        fields.push((
            "feed_cancel_all_triggers",
            u64_to_ilp_int("feed_cancel_all_triggers", fvt.cancel_all_triggers)?,
        ));
    }
    if let Some(oms) = rollup.oms_reject_escalation {
        fields.push((
            "cancel_rejected_count",
            u64_to_ilp_int("cancel_rejected_count", oms.cancel_rejected_count)?,
        ));
        fields.push((
            "pending_fill_transitions",
            u64_to_ilp_int("pending_fill_transitions", oms.pending_fill_transitions)?,
        ));
        fields.push((
            "expected_reject_cooldowns",
            u64_to_ilp_int("expected_reject_cooldowns", oms.expected_reject_cooldowns)?,
        ));
        fields.push((
            "fatal_reject_halts",
            u64_to_ilp_int("fatal_reject_halts", oms.fatal_reject_halts)?,
        ));
    }
    if let Some(ref markouts) = rollup.fill_markouts_bps {
        for (field_name, raw_value) in [
            ("markout_h0s_bps", markouts.h0s.as_str()),
            ("markout_h1s_bps", markouts.h1s.as_str()),
            ("markout_h2s_bps", markouts.h2s.as_str()),
            ("markout_h4s_bps", markouts.h4s.as_str()),
            ("markout_h8s_bps", markouts.h8s.as_str()),
            ("markout_h16s_bps", markouts.h16s.as_str()),
        ] {
            let parsed = raw_value.parse::<f64>().map_err(|_| {
                SeamError::Validation(format!(
                    "ILP markout field '{field_name}' could not parse '{raw_value}' as finite f64"
                ))
            })?;
            fields.push((field_name, IlpFieldValue::Float(parsed)));
        }
        fields.push((
            "markout_sample_count",
            u64_to_ilp_int("markout_sample_count", markouts.sample_count)?,
        ));
    }
    if let Some(ref checks) = rollup.onchain_state_checks {
        let mut reorg_sum = 0u64;
        let mut drift_sum = 0u64;
        let mut bloom_sum = 0u64;
        let mut max_verified = 0u64;
        for c in checks {
            reorg_sum = reorg_sum.saturating_add(c.reorg_resync_count);
            drift_sum = drift_sum.saturating_add(c.window_drift_count);
            bloom_sum = bloom_sum.saturating_add(c.bloom_retry_timeouts);
            max_verified = max_verified.max(c.last_verified_block);
        }
        fields.push((
            "onchain_check_count",
            u64_to_ilp_int("onchain_check_count", checks.len() as u64)?,
        ));
        fields.push((
            "onchain_reorg_resync_count",
            u64_to_ilp_int("onchain_reorg_resync_count", reorg_sum)?,
        ));
        fields.push((
            "onchain_window_drift_count",
            u64_to_ilp_int("onchain_window_drift_count", drift_sum)?,
        ));
        fields.push((
            "onchain_bloom_retry_timeouts",
            u64_to_ilp_int("onchain_bloom_retry_timeouts", bloom_sum)?,
        ));
        fields.push((
            "onchain_last_verified_block",
            u64_to_ilp_int("onchain_last_verified_block", max_verified)?,
        ));
    }
    encode_ilp_line(table, &tags, &fields, ts_ns)
}

/// Transport backend for [`QuestDbIlpSink`].
#[derive(Clone)]
pub enum QuestDbIlpTransport {
    /// QuestDB v8+ HTTP `/write?precision=ns` ingestion endpoint.
    Http {
        endpoint_url: String,
        bearer_token: Option<String>,
        timeout_ms: u64,
    },
    /// Offline deterministic ILP capture file (symlink-safe append with `sync_data`).
    File { path: PathBuf },
    /// In-memory batch capture buffer for deterministic unit testing and replay inspection.
    InMemory(Arc<Mutex<Vec<String>>>),
}

impl fmt::Debug for QuestDbIlpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http {
                endpoint_url,
                bearer_token,
                timeout_ms,
            } => f
                .debug_struct("Http")
                .field("endpoint_url", &redact_text(endpoint_url))
                .field("bearer_token", &bearer_token.as_ref().map(|_| "[REDACTED]"))
                .field("timeout_ms", timeout_ms)
                .finish(),
            Self::File { path } => f.debug_struct("File").field("path", path).finish(),
            Self::InMemory(_) => f.debug_tuple("InMemory").field(&"<buffer>").finish(),
        }
    }
}

/// Configuration for [`QuestDbIlpSink`].
#[derive(Debug, Clone)]
pub struct QuestDbIlpConfig {
    pub transport: QuestDbIlpTransport,
    pub tables: QuestDbTableNames,
    pub max_batch_lines: usize,
}

impl QuestDbIlpConfig {
    pub fn http(endpoint_url: impl Into<String>) -> Self {
        Self {
            transport: QuestDbIlpTransport::Http {
                endpoint_url: endpoint_url.into(),
                bearer_token: None,
                timeout_ms: DEFAULT_HTTP_TIMEOUT_MS,
            },
            tables: QuestDbTableNames::default(),
            max_batch_lines: DEFAULT_MAX_BATCH_LINES,
        }
    }

    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            transport: QuestDbIlpTransport::File { path: path.into() },
            tables: QuestDbTableNames::default(),
            max_batch_lines: DEFAULT_MAX_BATCH_LINES,
        }
    }

    pub fn in_memory(buffer: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            transport: QuestDbIlpTransport::InMemory(buffer),
            tables: QuestDbTableNames::default(),
            max_batch_lines: DEFAULT_MAX_BATCH_LINES,
        }
    }

    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        if let QuestDbIlpTransport::Http {
            ref mut bearer_token,
            ..
        } = self.transport
        {
            *bearer_token = Some(token.into());
        }
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        if let QuestDbIlpTransport::Http {
            timeout_ms: ref mut t,
            ..
        } = self.transport
        {
            *t = timeout_ms;
        }
        self
    }

    pub fn with_max_batch_lines(mut self, max_batch_lines: usize) -> Self {
        self.max_batch_lines = max_batch_lines;
        self
    }

    pub fn with_tables(mut self, tables: QuestDbTableNames) -> Self {
        self.tables = tables;
        self
    }
}

enum ResolvedTransport {
    Http {
        write_url: Url,
        client: reqwest::Client,
        bearer_token: Option<String>,
    },
    File {
        path: PathBuf,
    },
    InMemory(Arc<Mutex<Vec<String>>>),
}

/// Off-box QuestDB ILP cold telemetry sink.
pub struct QuestDbIlpSink {
    transport: ResolvedTransport,
    tables: QuestDbTableNames,
    max_batch_lines: usize,
}

impl QuestDbIlpSink {
    /// Builds a validated off-box QuestDB ILP sink, failing closed if `HFT_LIVE_TRADING_VPS=1`.
    pub fn new(config: QuestDbIlpConfig) -> Result<Self, SeamError> {
        ensure_off_box_environment()?;
        if config.max_batch_lines == 0 {
            return Err(SeamError::Validation(
                "QuestDbIlpConfig.max_batch_lines must be >= 1".to_string(),
            ));
        }
        config.tables.validate()?;
        let transport = match config.transport {
            QuestDbIlpTransport::Http {
                endpoint_url,
                bearer_token,
                timeout_ms,
            } => {
                if timeout_ms == 0 {
                    return Err(SeamError::Validation(
                        "QuestDbIlpTransport::Http timeout_ms must be > 0".to_string(),
                    ));
                }
                let write_url = build_questdb_write_url(&endpoint_url)?;
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_millis(timeout_ms))
                    .redirect(Policy::none())
                    .build()
                    .map_err(|error| {
                        SeamError::Http(format!("build QuestDB HTTP client failed: {error}"))
                    })?;
                ResolvedTransport::Http {
                    write_url,
                    client,
                    bearer_token,
                }
            }
            QuestDbIlpTransport::File { path } => {
                if path.as_os_str().is_empty() {
                    return Err(SeamError::Validation(
                        "QuestDbIlpTransport::File path cannot be empty".to_string(),
                    ));
                }
                ResolvedTransport::File { path }
            }
            QuestDbIlpTransport::InMemory(buffer) => ResolvedTransport::InMemory(buffer),
        };
        Ok(Self {
            transport,
            tables: config.tables,
            max_batch_lines: config.max_batch_lines,
        })
    }

    async fn flush_chunk(&self, payload: &str) -> Result<(), SeamError> {
        match &self.transport {
            ResolvedTransport::Http {
                write_url,
                client,
                bearer_token,
            } => {
                let mut req = client
                    .post(write_url.clone())
                    .header(CONTENT_TYPE, "text/plain; charset=utf-8")
                    .body(payload.to_string());
                if let Some(ref token) = bearer_token {
                    req = req.header(AUTHORIZATION, format!("Bearer {token}"));
                }
                let response = req.send().await.map_err(|error| {
                    SeamError::Http(format!(
                        "QuestDB ILP HTTP write to {} failed: {}",
                        redact_text(write_url.as_str()),
                        redact_text(&error.to_string())
                    ))
                })?;
                let status = response.status();
                if !status.is_success() {
                    let body = response
                        .text()
                        .await
                        .unwrap_or_else(|_| "<unreadable response body>".to_string());
                    let snippet: String = body.chars().take(512).collect();
                    return Err(SeamError::Http(format!(
                        "QuestDB ILP HTTP write rejected with status {}: {}",
                        status.as_u16(),
                        redact_text(&snippet)
                    )));
                }
                Ok(())
            }
            ResolvedTransport::File { path } => append_ilp_file_safe(path, payload.as_bytes()),
            ResolvedTransport::InMemory(buffer) => {
                let mut guard = buffer.lock().map_err(|_| {
                    SeamError::Io("in-memory QuestDB ILP capture mutex poisoned".to_string())
                })?;
                guard.push(payload.to_string());
                Ok(())
            }
        }
    }
}

impl ColdTelemetrySink for QuestDbIlpSink {
    fn name(&self) -> &'static str {
        "questdb-ilp"
    }

    fn emit_batch<'a>(&'a self, records: &'a [ColdTelemetryRecord]) -> SinkFuture<'a> {
        Box::pin(async move {
            ensure_off_box_environment()?;
            if records.is_empty() {
                return Ok(SinkReceipt {
                    sink_name: self.name().to_string(),
                    accepted_records: 0,
                    skipped_records: 0,
                    batches_flushed: 0,
                    bytes_written: 0,
                    artifact_paths: Vec::new(),
                    payload_digests: Vec::new(),
                });
            }

            // Fail-closed: encode and validate the entire batch before flushing any chunk.
            let mut encoded_lines = Vec::with_capacity(records.len());
            let mut payload_digests = Vec::new();
            for record in records {
                let line = encode_ilp_record(record, &self.tables)?;
                if let ColdTelemetryRecord::Rollup(rollup) = record {
                    payload_digests.push(rollup.payload_digest.clone());
                }
                encoded_lines.push(line);
            }

            let mut batches_flushed = 0;
            let mut bytes_written = 0;
            for chunk in encoded_lines.chunks(self.max_batch_lines) {
                let total_len: usize = chunk.iter().map(String::len).sum();
                let mut payload = String::with_capacity(total_len);
                for line in chunk {
                    payload.push_str(line);
                }
                self.flush_chunk(&payload).await?;
                batches_flushed += 1;
                bytes_written += payload.len();
            }

            let artifact_paths = match &self.transport {
                ResolvedTransport::File { path } => vec![path.display().to_string()],
                _ => Vec::new(),
            };

            Ok(SinkReceipt {
                sink_name: self.name().to_string(),
                accepted_records: records.len(),
                skipped_records: 0,
                batches_flushed,
                bytes_written,
                artifact_paths,
                payload_digests,
            })
        })
    }
}

fn build_questdb_write_url(raw: &str) -> Result<Url, SeamError> {
    let mut parsed = validate_foundry_url(raw)?;
    let trimmed_path = parsed.path().trim_end_matches('/');
    let write_path = if trimmed_path.ends_with("/write") {
        trimmed_path.to_string()
    } else if trimmed_path.is_empty() {
        "/write".to_string()
    } else {
        format!("{trimmed_path}/write")
    };
    parsed.set_path(&write_path);
    parsed.set_query(Some("precision=ns"));
    Ok(parsed)
}

fn append_ilp_file_safe(path: &Path, bytes: &[u8]) -> Result<(), SeamError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_real_directory(parent)?;
    }
    ensure_not_symlink(path)?;

    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        options.mode(0o644);
    }
    let mut file = options.open(path).map_err(|error| {
        SeamError::Io(format!("open ILP capture file {}: {error}", path.display()))
    })?;
    let meta = file.metadata().map_err(|error| {
        SeamError::Io(format!(
            "fstat ILP capture file {}: {error}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(SeamError::Validation(format!(
            "ILP capture path {} is not a regular file",
            path.display()
        )));
    }
    file.write_all(bytes).map_err(|error| {
        SeamError::Io(format!(
            "write ILP capture file {}: {error}",
            path.display()
        ))
    })?;
    file.sync_data().map_err(|error| {
        SeamError::Io(format!("sync ILP capture file {}: {error}", path.display()))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use hft_governance_contracts::cold_telemetry::{
        ExecutionEnvironment, SelectivityCounters, EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION,
    };

    fn ts(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .expect("valid timestamp")
            .with_timezone(&Utc)
    }

    #[test]
    fn encode_ilp_line_sorts_tags_escapes_specials_redacts_secrets_and_types_values() {
        let secret_note = ["ok ", "sk-secret1234567890", " line\nquote\"slash\\"].concat();
        let line = encode_ilp_line(
            "exec,metric name\\v1",
            &[("z_tag", "val=1,2 3"), ("a_tag", "first\\tag")],
            &[
                ("flag_t", IlpFieldValue::Bool(true)),
                ("flag_f", IlpFieldValue::Bool(false)),
                ("count", IlpFieldValue::Int(42)),
                ("zero_f", IlpFieldValue::Float(-0.0)),
                ("bps", IlpFieldValue::Float(-2.35)),
                ("note", IlpFieldValue::Str(secret_note)),
            ],
            1_765_252_800_000_000_000,
        )
        .expect("encode ilp");

        assert!(line
            .starts_with("exec\\,metric\\ name\\\\v1,a_tag=first\\\\tag,z_tag=val\\=1\\,2\\ 3 "));
        assert!(line.contains("bps=-2.35,count=42i,flag_f=f,flag_t=t,"));
        assert!(line.contains("zero_f=0.0"));
        assert!(line.contains("note=\"ok [REDACTED] line\\nquote\\\"slash\\\\\""));
        assert!(!line.contains("sk-secret1234567890"));
        assert!(line.ends_with(" 1765252800000000000\n"));
        assert_eq!(line.matches('\n').count(), 1);
    }

    #[test]
    fn encode_ilp_line_rejects_non_finite_floats_negative_ts_and_overflow_u64() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(encode_ilp_line(
                "monday_exec_ticks_v1",
                &[("symbol", "BTCUSDT")],
                &[("mid_px", IlpFieldValue::Float(bad))],
                1_000,
            )
            .is_err());
        }
        assert!(encode_ilp_line(
            "monday_exec_ticks_v1",
            &[("symbol", "BTCUSDT")],
            &[("mid_px", IlpFieldValue::Float(100.0))],
            -1,
        )
        .is_err());
        assert!(u64_to_ilp_int("seq", u64::MAX).is_err());
    }

    #[test]
    fn encode_ilp_record_handles_tick_order_fill_and_rollup() {
        let tables = QuestDbTableNames::default();
        let tick = ColdTelemetryRecord::tick(ColdTickEvent {
            venue_id: "venue:bybit-usdt-perps".to_string(),
            symbol: "BTCUSDT".to_string(),
            environment: ExecutionEnvironment::Paper,
            ts_us: 1_765_252_800_123_456,
            bid_px: 96_000.0,
            ask_px: 96_001.0,
            mid_px: 96_000.5,
            spread_bps: 0.104166,
            seq: 99,
        });
        let tick_line = encode_ilp_record(&tick, &tables).expect("encode tick");
        assert!(tick_line.starts_with(
            "monday_exec_ticks_v1,environment=paper,symbol=BTCUSDT,venue_id=venue:bybit-usdt-perps "
        ));
        assert!(tick_line.contains("seq=99i"));
        assert!(tick_line.ends_with(" 1765252800123456000\n"));

        let order = ColdTelemetryRecord::order(ColdOrderEvent {
            venue_id: "venue:bybit-usdt-perps".to_string(),
            account_id: "acct:paper-bybit-tokyo-v2".to_string(),
            strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
            symbol: "SOLUSDT".to_string(),
            side: "Buy".to_string(),
            event_type: "ack".to_string(),
            environment: ExecutionEnvironment::Paper,
            ts_us: 1_765_252_800_200_000,
            order_id: "ord-001".to_string(),
            price: 215.5,
            qty: 10.0,
            latency_us: 480,
        });
        let order_line = encode_ilp_record(&order, &tables).expect("encode order");
        assert!(order_line.starts_with("monday_exec_orders_v1,"));
        assert!(order_line.contains("latency_us=480i,order_id=\"ord-001\""));

        let fill = ColdTelemetryRecord::fill(ColdFillEvent {
            venue_id: "venue:bybit-usdt-perps".to_string(),
            account_id: "acct:paper-bybit-tokyo-v2".to_string(),
            strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
            symbol: "SOLUSDT".to_string(),
            side: "Buy".to_string(),
            exit_reason: "tp".to_string(),
            environment: ExecutionEnvironment::Paper,
            ts_us: 1_765_252_800_300_000,
            order_id: "ord-001".to_string(),
            fill_id: "fill-001".to_string(),
            fill_px: 215.5,
            mid_px: 215.52,
            qty: 5.0,
            realized_half_spread_bps: 0.928,
            net_bps: 12.4,
            fee_bps: -0.5,
            is_partial: true,
        });
        let fill_line = encode_ilp_record(&fill, &tables).expect("encode fill");
        assert!(fill_line.starts_with("monday_exec_fills_v1,"));
        assert!(fill_line.contains("is_partial=t"));

        let rollup = ExecutionQualityRollup {
            schema_version: EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION.to_string(),
            generated_at: ts("2026-12-09T04:00:00Z"),
            strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
            account_id: "acct:paper-bybit-tokyo-v2".to_string(),
            venue_id: "venue:bybit-usdt-perps".to_string(),
            environment: ExecutionEnvironment::Paper,
            window_from: ts("2026-12-08T04:00:00Z"),
            window_to: ts("2026-12-09T04:00:00Z"),
            trade_count: 18,
            tp_hits: 12,
            sl_hits: 2,
            ttl_exits: 4,
            selectivity_counters: SelectivityCounters {
                post_only_reject_count: 5,
                cancel_race_fill_count: 1,
                partial_fill_count: 3,
                burst_latency_applied_count: 2,
                missed_touch_queue_count: 7,
            },
            realized_half_spread_p50_bps: 1.8,
            realized_half_spread_p90_bps: 4.2,
            mean_net_bps: -2.35,
            max_drawdown_pct: 1.45,
            payload_digest: String::new(),
            fill_selectivity_gap_bps: Some(-1.2),
            evaluated_armed_signals: Some(50),
            missed_deep_wicks_count: Some(3),
            top_symbol: Some("SOLUSDT".to_string()),
            top_symbol_share_pct: Some(25.0),
            questdb_table_ref: Some("questdb:monday_exec_fills_v1".to_string()),
            portfolio_snapshot_id: None,
            execution_receipt_ids: None,
            notes: None,
            feed_validity_transitions: None,
            oms_reject_escalation: Some(
                hft_governance_contracts::cold_telemetry::OmsRejectEscalation {
                    cancel_rejected_count: 3,
                    pending_fill_transitions: 1,
                    expected_reject_cooldowns: 2,
                    fatal_reject_halts: 0,
                },
            ),
            fill_markouts_bps: Some(hft_governance_contracts::cold_telemetry::FillMarkoutsBps {
                h0s: "-5.5".to_string(),
                h1s: "4.5".to_string(),
                h2s: "14.5".to_string(),
                h4s: "34.5".to_string(),
                h8s: "-25.5".to_string(),
                h16s: "44.5".to_string(),
                sample_count: 12,
            }),
            onchain_state_checks: Some(vec![
                hft_governance_contracts::cold_telemetry::OnchainStateCheck {
                    chain_id: 137,
                    venue: "polymarket:polygon".to_string(),
                    reorg_resync_count: 1,
                    window_drift_count: 0,
                    bloom_retry_timeouts: 2,
                    last_verified_block: 65_123_456,
                    chain_ref: None,
                },
                hft_governance_contracts::cold_telemetry::OnchainStateCheck {
                    chain_id: 1,
                    venue: "univ3:ethereum".to_string(),
                    reorg_resync_count: 0,
                    window_drift_count: 1,
                    bloom_retry_timeouts: 0,
                    last_verified_block: 21_000_042,
                    chain_ref: None,
                },
            ]),
        }
        .finalize()
        .expect("finalize");
        let rollup_line = encode_ilp_record(&ColdTelemetryRecord::rollup(rollup.clone()), &tables)
            .expect("encode rollup");
        assert!(rollup_line.starts_with("monday_exec_rollups_v1,"));
        assert!(rollup_line.contains("post_only_reject_count=5i"));
        assert!(rollup_line.contains("cancel_rejected_count=3i"));
        assert!(rollup_line.contains("pending_fill_transitions=1i"));
        assert!(rollup_line.contains("expected_reject_cooldowns=2i"));
        assert!(rollup_line.contains("fatal_reject_halts=0i"));
        assert!(rollup_line.contains("markout_h0s_bps=-5.5"));
        assert!(rollup_line.contains("markout_h1s_bps=4.5"));
        assert!(rollup_line.contains("markout_h2s_bps=14.5"));
        assert!(rollup_line.contains("markout_h4s_bps=34.5"));
        assert!(rollup_line.contains("markout_h8s_bps=-25.5"));
        assert!(rollup_line.contains("markout_h16s_bps=44.5"));
        assert!(rollup_line.contains("markout_sample_count=12i"));
        assert!(rollup_line.contains("onchain_check_count=2i"));
        assert!(rollup_line.contains("onchain_reorg_resync_count=1i"));
        assert!(rollup_line.contains("onchain_window_drift_count=1i"));
        assert!(rollup_line.contains("onchain_bloom_retry_timeouts=2i"));
        assert!(rollup_line.contains("onchain_last_verified_block=65123456i"));
        assert!(rollup_line.contains(&format!("payload_digest=\"{}\"", rollup.payload_digest)));
    }

    #[test]
    fn build_questdb_write_url_normalizes_path_and_rejects_embedded_credentials() {
        let u1 = build_questdb_write_url("http://127.0.0.1:9000").expect("valid");
        assert_eq!(u1.as_str(), "http://127.0.0.1:9000/write?precision=ns");
        let u2 = build_questdb_write_url("http://127.0.0.1:9000/write").expect("valid");
        assert_eq!(u2.as_str(), "http://127.0.0.1:9000/write?precision=ns");
        assert!(build_questdb_write_url("http://user:pass@127.0.0.1:9000").is_err());
        assert!(build_questdb_write_url("tcp://127.0.0.1:9009").is_err());
    }
}
