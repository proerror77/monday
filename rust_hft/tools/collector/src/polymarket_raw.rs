//! Fail-closed Polymarket reference collection and raw tape archival.

use crate::polymarket_upload::{
    available_disk_bytes, discover_rotated_tapes, ensure_canonical_directory,
    trade_record_ids_sha256, validate_reference_tape_for_recovery, DEFAULT_LOW_DISK_FLOOR_BYTES,
    TRADE_COMPLETION_BASIS, TRADE_COMPLETION_KIND,
};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use futures::{stream, StreamExt};
use rand::random;
use rust_decimal::Decimal;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const ACTIVE_TAPE: &str = "market-updates.ndjson";
const REFERENCE_SPOOL_LOCK: &str = ".polymarket-reference.lock";
const GAMMA_MARKETS_URL: &str = "https://gamma-api.polymarket.com/markets/keyset";
const GAMMA_MARKET_URL: &str = "https://gamma-api.polymarket.com/markets";
const DATA_TRADES_URL: &str = "https://data-api.polymarket.com/v2/trades";
const USER_AGENT: &str = "monday-polymarket-reference-collector/2.0";
const TRADE_ID_VERSION: &str = "v2";
const TRADE_COMPLETION_VERSION: &str = "v1";
const CRYPTO_TAG_ID: u64 = 21;
const MIN_SETTLEMENT_LOOKBACK_SECS: i64 = 86_400;
// gamma-api /markets/keyset 500s on wide closed-market windows while every
// <=6h sub-window of the same range returns 200 (upstream regression), so
// closed-lane discovery iterates contiguous chunks of at most this span.
const GAMMA_DISCOVERY_WINDOW_CHUNK_SECS: i64 = 21_600;
const MAX_CYCLE_DURATION: Duration = Duration::from_secs(180);
// Startup recovery of a capped tape with pending trades scans the full tape
// four times (recovery, uploader validation, two carry passes) plus one
// staged carry write; on the reference host a single 4GiB scan takes
// several minutes, so the startup budget must cover that worst case.
const MAX_STARTUP_DURATION: Duration = Duration::from_secs(1800);
const HARD_CYCLE_WATCHDOG_EXIT_CODE: i32 = 124;
const HTTP_GET_ATTEMPTS: usize = 3;
const HTTP_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);
const HTTP_RETRY_MAX_DELAY: Duration = Duration::from_secs(2);
const MAX_TRADE_ROWS_PER_SNAPSHOT: usize = 20_000;
const DATA_API_V2_TRADES_PAGE_LIMIT: usize = 1_000;
// Data API v2 /v2/trades caps each page at 1,000 rows and uses opaque cursor
// pagination. Bound one cycle's snapshot to MAX_TRADE_ROWS_PER_SNAPSHOT rows
// (20 cursor pages) so very active markets defer cleanly instead of growing
// memory without bound.
const MAX_TRADE_PAGES_PER_SNAPSHOT: usize =
    MAX_TRADE_ROWS_PER_SNAPSHOT / DATA_API_V2_TRADES_PAGE_LIMIT;
pub const DEFAULT_MAX_MARKETS_PER_LANE: usize = 10_000;
pub const DEFAULT_MAX_TRADE_POLLS_PER_CYCLE: usize = 112;
pub const DEFAULT_MAX_CONCURRENT_TRADE_POLLS: usize = 4;
// Retention horizon for settled market state. Once a settled market's
// end_time and its settlement observation are both older than this window,
// the entry is never consulted again for settlement and its trade
// finalization window has fully elapsed — the production first-aid prune of
// 2026-08 deleted exactly these rows. Without eviction the state file grows
// monotonically until it crosses max_markets and the fail-closed bound wedges
// the collector into a restart loop.
pub const DEFAULT_SETTLED_STATE_RETENTION_SECS: i64 = 172_800;
pub const DEFAULT_TRADE_REQUEST_SPACING_MS: u64 = 125;
// Default cap on one active tape's bytes before fail-closed rotation. At
// tick-level recording a single UTC-hour tape reached 20-25 GiB (#655), and
// upload processing needs ~1.6x the tape size of transient spool disk.
pub const DEFAULT_TAPE_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
// A nonzero cap below one record's order of magnitude would rotate every
// write batch and flood the uploader with trivial tapes.
const MIN_TAPE_MAX_BYTES: u64 = 1024 * 1024;
const MIN_TRADE_REQUEST_SPACING: Duration = Duration::from_millis(DEFAULT_TRADE_REQUEST_SPACING_MS);
const TARGET_MARKET_WINDOWS_SECS: [usize; 2] = [300, 900];
const SETTLEMENT_PRICE: Decimal = Decimal::from_parts(999, 0, 0, false, 3);
const SETTLEMENT_LOSER_PRICE: Decimal = Decimal::from_parts(1, 0, 0, false, 3);
const SETTLEMENT_SUM_TOLERANCE: Decimal = Decimal::from_parts(1, 0, 0, false, 6);

struct ReferenceEndpoints {
    gamma_markets: String,
    gamma_market: String,
    data_trades: String,
}

impl Default for ReferenceEndpoints {
    fn default() -> Self {
        Self {
            gamma_markets: GAMMA_MARKETS_URL.to_owned(),
            gamma_market: GAMMA_MARKET_URL.to_owned(),
            data_trades: DATA_TRADES_URL.to_owned(),
        }
    }
}

const SYMBOL_ALIASES: [(&str, &[&str]); 7] = [
    ("BTCUSDT", &["BITCOIN", "BTC"]),
    ("ETHUSDT", &["ETHEREUM", "ETH"]),
    ("SOLUSDT", &["SOLANA", "SOL "]),
    ("XRPUSDT", &["XRP"]),
    ("DOGEUSDT", &["DOGECOIN", "DOGE"]),
    ("HYPEUSDT", &["HYPERLIQUID", "HYPE"]),
    ("BNBUSDT", &["BINANCE COIN", "BNB"]),
];

struct CycleWatchdog {
    completed: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl CycleWatchdog {
    fn arm(timeout: Duration) -> std::io::Result<Self> {
        let completed = Arc::new((Mutex::new(false), Condvar::new()));
        let watcher = Arc::clone(&completed);
        let handle = std::thread::Builder::new()
            .name("polymarket-cycle-watchdog".to_owned())
            .spawn(move || {
                let (lock, condition) = &*watcher;
                let completed = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (completed, wait) = condition
                    .wait_timeout_while(completed, timeout, |completed| !*completed)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if wait.timed_out() && !*completed {
                    // A hard watchdog must not wait on stderr's global lock or
                    // a backpressured log sink. systemd records exit status 124.
                    std::process::exit(HARD_CYCLE_WATCHDOG_EXIT_CODE);
                }
            })?;
        Ok(Self {
            completed,
            handle: Some(handle),
        })
    }
}

impl Drop for CycleWatchdog {
    fn drop(&mut self) {
        let (lock, condition) = &*self.completed;
        let mut completed = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *completed = true;
        condition.notify_one();
        drop(completed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug)]
struct DataCompletenessError(String);

impl std::fmt::Display for DataCompletenessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for DataCompletenessError {}

fn completeness_error(message: impl Into<String>) -> anyhow::Error {
    DataCompletenessError(message.into()).into()
}

#[derive(Debug)]
struct LowDiskError(String);

impl std::fmt::Display for LowDiskError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for LowDiskError {}

fn low_disk_error(message: impl Into<String>) -> anyhow::Error {
    LowDiskError(message.into()).into()
}

/// Effective low-disk floor for the reference collector: the larger of the
/// configured absolute floor (env `OSS_LOW_DISK_FLOOR_BYTES`, else
/// [`DEFAULT_LOW_DISK_FLOOR_BYTES`]) and 2.5x the largest relevant tape (the
/// active tape plus the largest rotated tape), so a cycle that writes or
/// rotates never hits an unhandled ENOSPC mid-write.
fn reference_low_disk_floor_bytes(config: &ReferenceConfig) -> Result<u64> {
    let configured = match config.low_disk_floor_bytes {
        Some(bytes) => bytes,
        None => std::env::var("OSS_LOW_DISK_FLOOR_BYTES")
            .ok()
            .map(|raw| {
                raw.parse::<u64>().with_context(|| {
                    format!("OSS_LOW_DISK_FLOOR_BYTES must be an unsigned integer, got {raw:?}")
                })
            })
            .transpose()?
            .unwrap_or(DEFAULT_LOW_DISK_FLOOR_BYTES),
    };
    let active_bytes = fs::metadata(config.spool_dir.join(ACTIVE_TAPE))
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let largest = active_bytes.max(
        discover_rotated_tapes(&config.spool_dir)?
            .into_iter()
            .filter_map(|path| fs::metadata(&path).ok())
            .map(|metadata| metadata.len())
            .max()
            .unwrap_or(0),
    );
    Ok(configured.max(largest.saturating_mul(5) / 2))
}

fn retryable_http_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

fn retryable_http_error(error: &reqwest::Error) -> bool {
    error.is_timeout()
        || error.is_connect()
        || error.is_request()
        || error.is_body()
        || error.is_decode()
}

fn http_retry_delay(
    retry_after: Option<&str>,
    attempt: usize,
    now: DateTime<Utc>,
) -> Option<Duration> {
    let Some(retry_after) = retry_after else {
        return Some(
            HTTP_RETRY_BASE_DELAY
                .saturating_mul(1_u32 << attempt.min(3))
                .min(HTTP_RETRY_MAX_DELAY),
        );
    };
    let retry_after = retry_after.trim();
    let delay = if let Ok(seconds) = retry_after.parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        let retry_at = DateTime::parse_from_rfc2822(retry_after)
            .ok()?
            .with_timezone(&Utc);
        retry_at
            .signed_duration_since(now)
            .to_std()
            .unwrap_or(Duration::ZERO)
    };
    (delay <= HTTP_RETRY_MAX_DELAY).then_some(delay)
}

#[derive(Debug, Clone)]
pub struct ReferenceConfig {
    pub spool_dir: PathBuf,
    pub symbols: Vec<String>,
    pub market_ids: BTreeSet<String>,
    pub poll_interval: Duration,
    pub market_lookback_secs: i64,
    pub settlement_lookback_secs: i64,
    pub max_markets: usize,
    pub settled_state_retention_secs: i64,
    pub max_trade_polls_per_cycle: usize,
    pub max_concurrent_trade_polls: usize,
    pub http_timeout: Duration,
    pub stale_after: Duration,
    pub trade_finalization_lag_secs: i64,
    pub trade_finalization_stable_polls: u64,
    pub per_market_delay: Duration,
    pub tape_max_bytes: u64,
    /// Absolute low-disk floor override in bytes. `None` falls back to the
    /// `OSS_LOW_DISK_FLOOR_BYTES` environment variable, then
    /// [`DEFAULT_LOW_DISK_FLOOR_BYTES`]. The effective floor is always at
    /// least 2.5x the largest relevant tape (active plus rotated).
    pub low_disk_floor_bytes: Option<u64>,
}

impl Default for ReferenceConfig {
    fn default() -> Self {
        Self {
            spool_dir: PathBuf::from("/data/monday/spool/polymarket-reference"),
            symbols: SYMBOL_ALIASES
                .iter()
                .map(|(symbol, _)| (*symbol).to_owned())
                .collect(),
            market_ids: BTreeSet::new(),
            poll_interval: Duration::from_secs(30),
            market_lookback_secs: 7_200,
            settlement_lookback_secs: 86_400,
            max_markets: DEFAULT_MAX_MARKETS_PER_LANE,
            settled_state_retention_secs: DEFAULT_SETTLED_STATE_RETENTION_SECS,
            max_trade_polls_per_cycle: DEFAULT_MAX_TRADE_POLLS_PER_CYCLE,
            max_concurrent_trade_polls: DEFAULT_MAX_CONCURRENT_TRADE_POLLS,
            http_timeout: Duration::from_secs(20),
            stale_after: Duration::from_secs(180),
            trade_finalization_lag_secs: 1_800,
            trade_finalization_stable_polls: 3,
            per_market_delay: MIN_TRADE_REQUEST_SPACING,
            tape_max_bytes: DEFAULT_TAPE_MAX_BYTES,
            low_disk_floor_bytes: None,
        }
    }
}

impl ReferenceConfig {
    pub fn validate(&self) -> Result<()> {
        if self.symbols.is_empty()
            || self.poll_interval.is_zero()
            || self.market_lookback_secs <= 0
            || self.settlement_lookback_secs <= 0
            || self.max_markets == 0
            || self.settled_state_retention_secs <= 0
            || self.max_trade_polls_per_cycle == 0
            || self.max_concurrent_trade_polls == 0
            || self.http_timeout.is_zero()
            || self.stale_after.is_zero()
            || self.trade_finalization_lag_secs <= 0
            || self.trade_finalization_stable_polls == 0
        {
            bail!("reference collector limits must be positive");
        }
        if self
            .market_ids
            .iter()
            .any(|market_id| market_id.is_empty() || market_id.trim() != market_id)
        {
            bail!("market IDs must be non-empty, whitespace-free identifiers");
        }
        if self.market_ids.len() > self.max_markets {
            bail!(
                "requested market IDs={} exceed max_markets={}",
                self.market_ids.len(),
                self.max_markets
            );
        }
        if self.max_concurrent_trade_polls > DEFAULT_MAX_CONCURRENT_TRADE_POLLS {
            bail!(
                "concurrent trade polls cannot exceed the hard limit of {DEFAULT_MAX_CONCURRENT_TRADE_POLLS}"
            );
        }
        if self.max_concurrent_trade_polls > self.max_trade_polls_per_cycle {
            bail!("concurrent trade polls cannot exceed the per-cycle trade poll budget");
        }
        if self.per_market_delay < MIN_TRADE_REQUEST_SPACING {
            bail!(
                "trade request spacing must be at least {}ms",
                MIN_TRADE_REQUEST_SPACING.as_millis()
            );
        }
        if self.tape_max_bytes != 0 && self.tape_max_bytes < MIN_TAPE_MAX_BYTES {
            bail!("tape size cap must be 0 (disabled) or at least {MIN_TAPE_MAX_BYTES} bytes");
        }
        if self.low_disk_floor_bytes == Some(0) {
            bail!("low disk floor must be nonzero when configured");
        }
        if self.settlement_lookback_secs < MIN_SETTLEMENT_LOOKBACK_SECS {
            bail!("settlement lookback must cover at least {MIN_SETTLEMENT_LOOKBACK_SECS} seconds");
        }
        let symbol_count = self
            .symbols
            .iter()
            .map(|symbol| symbol.trim().to_ascii_uppercase())
            .filter(|symbol| !symbol.is_empty())
            .collect::<BTreeSet<_>>()
            .len();
        let settlement_lookback = usize::try_from(self.settlement_lookback_secs)
            .context("settlement lookback exceeds this platform's capacity")?;
        let markets_per_symbol = TARGET_MARKET_WINDOWS_SECS
            .iter()
            .try_fold(0_usize, |total, window| {
                total.checked_add(settlement_lookback.div_ceil(*window))
            })
            .context("settlement discovery capacity overflow")?;
        let required_markets = symbol_count
            .checked_mul(markets_per_symbol)
            .context("settlement discovery capacity overflow")?;
        if self.max_markets < required_markets {
            bail!(
                "max_markets={} cannot cover the settlement lane minimum of {required_markets} markets for {symbol_count} symbols",
                self.max_markets
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CollectorState {
    #[serde(default)]
    trade_id_version: Option<String>,
    #[serde(default)]
    trade_completion_version: Option<String>,
    #[serde(default)]
    context_seed_hour: Option<String>,
    #[serde(default)]
    markets: BTreeMap<String, TrackedMarket>,
    #[serde(skip)]
    recovered_trade_ids: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct TrackedMarket {
    #[serde(default)]
    condition_id: Option<String>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    market_window_secs: u64,
    #[serde(default)]
    end_time: Option<String>,
    #[serde(default)]
    settled: bool,
    #[serde(default)]
    trade_complete: bool,
    #[serde(default)]
    last_metadata_hash: Option<String>,
    #[serde(default)]
    settlement_failure_since: Option<String>,
    #[serde(default)]
    settlement_last_error: Option<String>,
    #[serde(default)]
    trade_failure_since: Option<String>,
    #[serde(default)]
    trade_last_error: Option<String>,
    #[serde(default)]
    last_trade_success_at: Option<String>,
    #[serde(default)]
    last_market_detail_attempt_at: Option<String>,
    #[serde(default)]
    settlement_seen_at: Option<String>,
    #[serde(default)]
    last_trade_change_at: Option<String>,
    #[serde(default)]
    trade_finalization_stable_polls: u64,
    #[serde(default)]
    trade_snapshot_count: usize,
    #[serde(default)]
    trade_snapshot_ids_sha256: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone)]
struct TargetMarket {
    symbol: String,
    window_secs: u64,
}

#[derive(Debug, Clone)]
struct TradePollCandidate {
    market_id: String,
    priority: bool,
    last_success_at: Option<DateTime<Utc>>,
    end_time: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TradePollPlan {
    selected: BTreeSet<String>,
    eligible: usize,
    priority: usize,
    deferred: usize,
    priority_deferred: usize,
}

fn compare_trade_poll_candidates(
    left: &TradePollCandidate,
    right: &TradePollCandidate,
) -> Ordering {
    match (left.last_success_at, right.last_success_at) {
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(left), Some(right)) => left.cmp(&right),
        (None, None) => Ordering::Equal,
    }
    .then_with(|| right.end_time.cmp(&left.end_time))
    .then_with(|| left.market_id.cmp(&right.market_id))
}

fn plan_trade_polls(candidates: Vec<TradePollCandidate>, max_trade_polls: usize) -> TradePollPlan {
    let eligible = candidates.len();
    let mut priority = candidates
        .iter()
        .filter(|candidate| candidate.priority)
        .cloned()
        .collect::<Vec<_>>();
    let mut backfill = candidates
        .into_iter()
        .filter(|candidate| !candidate.priority)
        .collect::<Vec<_>>();
    priority.sort_by(compare_trade_poll_candidates);
    backfill.sort_by(compare_trade_poll_candidates);
    let priority_count = priority.len();
    let selected = priority
        .into_iter()
        .chain(backfill)
        .take(max_trade_polls)
        .map(|candidate| candidate.market_id)
        .collect::<BTreeSet<_>>();
    let selected_count = selected.len();
    TradePollPlan {
        selected,
        eligible,
        priority: priority_count,
        deferred: eligible.saturating_sub(selected_count),
        priority_deferred: priority_count.saturating_sub(max_trade_polls),
    }
}

fn plan_market_detail_fetches(
    markets: &BTreeMap<String, TrackedMarket>,
    target_ids: &BTreeSet<String>,
    now: DateTime<Utc>,
    max_fetches: usize,
) -> TradePollPlan {
    plan_trade_polls(
        markets
            .iter()
            .filter_map(|(market_id, tracked)| {
                let end_time = parse_optional_datetime(tracked.end_time.as_deref());
                (end_time.is_none()
                    || (!target_ids.contains(market_id)
                        && end_time.is_some_and(|end| end <= now)
                        && !(tracked.settled && tracked.trade_complete)))
                    .then(|| TradePollCandidate {
                        market_id: market_id.clone(),
                        priority: end_time.is_none()
                            || !tracked.settled
                            || tracked.settlement_failure_since.is_some(),
                        last_success_at: parse_optional_datetime(
                            tracked.last_market_detail_attempt_at.as_deref(),
                        ),
                        end_time,
                    })
            })
            .collect(),
        max_fetches,
    )
}

fn remaining_trade_poll_budget(
    max_requests_per_cycle: usize,
    selected_market_details: usize,
) -> usize {
    max_requests_per_cycle.saturating_sub(selected_market_details)
}

fn shared_market_detail_budget(
    max_requests_per_cycle: usize,
    max_concurrent_requests: usize,
    priority_trades: usize,
) -> usize {
    max_concurrent_requests.min(max_requests_per_cycle.saturating_sub(priority_trades) / 2)
}

fn trade_poll_candidates(
    targets: &BTreeMap<String, (Value, TargetMarket)>,
    state: &CollectorState,
    priority_cutoff: DateTime<Utc>,
) -> Vec<TradePollCandidate> {
    targets
        .iter()
        .filter_map(|(market_id, (market, _))| {
            let tracked = state.markets.get(market_id)?;
            let condition_id = market
                .get("conditionId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if condition_id.is_empty() || tracked.trade_complete {
                return None;
            }
            let end_time = market
                .get("endDate")
                .and_then(parse_datetime)
                .or_else(|| parse_optional_datetime(tracked.end_time.as_deref()));
            Some(TradePollCandidate {
                market_id: market_id.clone(),
                // Settled markets need priority polls until stable finalization completes.
                priority: tracked.settled
                    || tracked.trade_failure_since.is_some()
                    || end_time.is_none_or(|end| end >= priority_cutoff),
                last_success_at: parse_optional_datetime(tracked.last_trade_success_at.as_deref()),
                end_time,
            })
        })
        .collect()
}

fn target_processing_chunks<'a>(
    target_ids: impl IntoIterator<Item = &'a String>,
    selected: &BTreeSet<String>,
    max_selected_per_chunk: usize,
) -> Vec<Vec<&'a String>> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut selected_in_current = 0_usize;
    for market_id in target_ids {
        current.push(market_id);
        if selected.contains(market_id) {
            selected_in_current += 1;
        }
        if selected_in_current == max_selected_per_chunk {
            chunks.push(std::mem::take(&mut current));
            selected_in_current = 0;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

#[expect(
    clippy::disallowed_methods,
    reason = "Polymarket raw collector ingestion wall-clock boundary"
)]
fn utc_now() -> DateTime<Utc> {
    Utc::now()
}

fn iso_z(value: DateTime<Utc>) -> String {
    value.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

fn hour_key(value: DateTime<Utc>) -> String {
    value.format("%Y%m%dT%H").to_string()
}

fn parse_datetime(value: &Value) -> Option<DateTime<Utc>> {
    let value = value.as_str()?;
    DateTime::parse_from_rfc3339(value)
        .map(|parsed| parsed.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|parsed| parsed.and_utc())
        })
}

fn parse_optional_datetime(value: Option<&str>) -> Option<DateTime<Utc>> {
    value.and_then(|value| parse_datetime(&Value::String(value.to_owned())))
}

fn parse_json_array(value: Option<&Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(values)) => values.clone(),
        Some(Value::String(value)) => serde_json::from_str::<Vec<Value>>(value).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn value_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Null) | None => "None".to_owned(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(value) => value.to_string(),
    }
}

fn canonical_decimal(value: Option<&Value>) -> String {
    let raw = value_text(value);
    Decimal::from_str(&raw)
        .map(|value| value.normalize().to_string())
        .unwrap_or(raw)
}

fn stable_trade_id(trade: &Value) -> String {
    let parts = [
        value_text(trade.get("transaction_hash")),
        value_text(trade.get("condition_id")),
        value_text(trade.get("token_id")),
        value_text(trade.get("side")),
        value_text(trade.get("timestamp")),
        value_text(trade.get("proxy_wallet")),
        canonical_decimal(trade.get("size")),
        canonical_decimal(trade.get("price")),
        value_text(trade.get("outcome_index")),
    ];
    hex::encode(Sha256::digest(parts.join("|").as_bytes()))
}

fn market_token_ids(market: &Value) -> Vec<Value> {
    if market
        .get("version")
        .and_then(Value::as_str)
        .is_some_and(|version| version.eq_ignore_ascii_case("v2"))
    {
        parse_json_array(market.get("positionIds"))
    } else {
        parse_json_array(market.get("clobTokenIds"))
    }
}

fn stable_payload_hash(payload: &Value) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(payload)?)))
}

fn infer_symbol(question: Option<&Value>) -> Option<&'static str> {
    let upper = question?.as_str()?.to_ascii_uppercase();
    SYMBOL_ALIASES.iter().find_map(|(symbol, aliases)| {
        aliases
            .iter()
            .any(|alias| upper.contains(alias))
            .then_some(*symbol)
    })
}

fn market_start_time(market: &Value) -> Option<DateTime<Utc>> {
    let event = market
        .get("events")
        .and_then(Value::as_array)
        .and_then(|events| events.first());
    [
        market.get("eventStartTime"),
        market.get("startDate"),
        event.and_then(|event| event.get("startTime")),
        event.and_then(|event| event.get("startDate")),
    ]
    .into_iter()
    .flatten()
    .find_map(parse_datetime)
}

fn infer_window_seconds(market: &Value) -> Option<u64> {
    if let (Some(start), Some(end)) = (
        market_start_time(market),
        market.get("endDate").and_then(parse_datetime),
    ) {
        let seconds = (end - start).num_seconds();
        if matches!(seconds, 300 | 900) {
            return u64::try_from(seconds).ok();
        }
    }
    let text = format!(
        "{} {}",
        market
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        market
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or_default()
    )
    .to_ascii_lowercase();
    if contains_window_token(&text, "15m") || text.contains("15 minute") {
        Some(900)
    } else if contains_window_token(&text, "5m") || text.contains("5 minute") {
        Some(300)
    } else {
        None
    }
}

fn contains_window_token(text: &str, token: &str) -> bool {
    text.match_indices(token).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + token.len()..].chars().next();
        before.is_none_or(|value| matches!(value, '-' | '_' | ' '))
            && after.is_none_or(|value| matches!(value, '-' | '_' | ' '))
    })
}

fn target_market(market: &Value, symbols: &BTreeSet<String>) -> Option<TargetMarket> {
    let symbol = infer_symbol(market.get("question"))?;
    let window_secs = infer_window_seconds(market)?;
    let condition = market.get("conditionId")?.as_str()?;
    let token_ids = market_token_ids(market);
    if !symbols.contains(symbol)
        || !matches!(window_secs, 300 | 900)
        || condition.is_empty()
        || token_ids.len() != 2
    {
        return None;
    }
    Some(TargetMarket {
        symbol: symbol.to_owned(),
        window_secs,
    })
}

fn recovered_target(
    market_id: &str,
    market: &Value,
    symbols: &BTreeSet<String>,
) -> Result<TargetMarket> {
    if market.get("id").and_then(Value::as_str) != Some(market_id) {
        bail!("Gamma market detail ID does not match requested market");
    }
    target_market(market, symbols)
        .ok_or_else(|| completeness_error("Gamma market detail is not a supported target market"))
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    hft_fs_safety::write_json_atomic(
        path,
        value,
        hft_fs_safety::WritePolicy::default().with_create_parent(true),
    )
    .map_err(anyhow::Error::new)
}

fn read_optional_json<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match fs::symlink_metadata(path) {
        Ok(_) => deserialize_json(open_read_regular(path)?)
            .with_context(|| format!("invalid JSON in {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.into()),
    }
}

fn deserialize_json<T: DeserializeOwned>(reader: impl Read) -> serde_json::Result<T> {
    serde_json::from_reader(BufReader::new(reader))
}

fn open_read_regular(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("failed to open regular file {}", path.display()))?;
    if !file.metadata()?.is_file() {
        bail!("refusing non-regular file {}", path.display());
    }
    Ok(file)
}

fn strict_existing_regular(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        bail!("refusing non-regular file {}", path.display());
    }
    Ok(())
}

fn open_append(path: &Path) -> Result<File> {
    open_append_with_create(path, true)
}

fn open_append_with_create(path: &Path, create: bool) -> Result<File> {
    let file = OpenOptions::new()
        .create(create)
        .read(true)
        .append(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("failed to open append-only tape {}", path.display()))?;
    if !file.metadata()?.is_file() {
        bail!("refusing non-regular tape {}", path.display());
    }
    Ok(file)
}

fn release_clean_file_cache(file: &File) -> Result<()> {
    // cgroup v2 charges clean tape pages to the service's memory.current.
    hft_fs_safety::evict_clean_page_cache(file, 0).context("could not release clean tape pages")
}

fn rename_noreplace(source: &Path, target: &Path) -> Result<()> {
    hft_fs_safety::rename_noreplace(source, target, false).context("no-clobber rename failed")
}

struct TapeWriter {
    spool_dir: PathBuf,
    active: PathBuf,
    hour: Option<String>,
    sequence: u64,
    tape_bytes: u64,
    tape_max_bytes: u64,
    recovery_pending: bool,
    /// Segment names this writer published; several rotations can share one
    /// cycle-level timestamp, so own names are bumped past, while a foreign
    /// closed tape at the target name stays a hard no-clobber failure.
    rotated_names: BTreeSet<PathBuf>,
    file: Option<File>,
}

struct ReferenceSpoolLock {
    _file: File,
}

impl ReferenceSpoolLock {
    fn acquire(spool_dir: &Path) -> Result<Self> {
        ensure_canonical_directory(spool_dir)?;
        let path = spool_dir.join(REFERENCE_SPOOL_LOCK);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .with_context(|| format!("open Polymarket reference spool lock {}", path.display()))?;
        if !file.metadata()?.file_type().is_file() {
            bail!("Polymarket reference spool lock is not a regular file");
        }
        fs4::FileExt::try_lock(&file)
            .map_err(|error| anyhow!("Polymarket reference spool is already locked: {error}"))?;
        Ok(Self { _file: file })
    }
}

struct PendingUpdates {
    file: File,
    len: usize,
    record_types: BTreeMap<&'static str, usize>,
}

impl PendingUpdates {
    fn new(spool_dir: &Path) -> Result<Self> {
        let (path, file) = (0..32)
            .find_map(|_| {
                let path =
                    spool_dir.join(format!(".pending-updates.{:016x}.ndjson", random::<u64>()));
                match OpenOptions::new()
                    .create_new(true)
                    .read(true)
                    .write(true)
                    .mode(0o600)
                    .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
                    .open(&path)
                {
                    Ok(file) => Some(Ok((path, file))),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(error) => Some(Err(error)),
                }
            })
            .transpose()?
            .context("could not allocate exclusive pending-update spill")?;
        fs::remove_file(&path).context("could not unlink private pending-update spill")?;
        Ok(Self {
            file,
            len: 0,
            record_types: BTreeMap::new(),
        })
    }

    fn len(&self) -> usize {
        self.len
    }

    fn record_types(&self) -> BTreeMap<&'static str, usize> {
        [
            "market_metadata",
            "polymarket_trade",
            "market_settlement",
            TRADE_COMPLETION_KIND,
        ]
        .into_iter()
        .map(|kind| {
            (
                kind,
                self.record_types.get(kind).copied().unwrap_or_default(),
            )
        })
        .collect()
    }

    fn push(&mut self, update: Value) -> Result<()> {
        let kind = match update.get("kind").and_then(Value::as_str) {
            Some("market_metadata") => Some("market_metadata"),
            Some("polymarket_trade") => Some("polymarket_trade"),
            Some("market_settlement") => Some("market_settlement"),
            Some(TRADE_COMPLETION_KIND) => Some(TRADE_COMPLETION_KIND),
            _ => None,
        };
        let mut encoded = serde_json::to_vec(&update)?;
        encoded.push(b'\n');
        self.file.write_all(&encoded)?;
        self.len += 1;
        if let Some(kind) = kind {
            *self.record_types.entry(kind).or_default() += 1;
        }
        Ok(())
    }

    fn replay(self, writer: &mut TapeWriter, now: DateTime<Utc>) -> Result<()> {
        self.replay_with_sync(writer, now, |file| {
            file.sync_all()?;
            Ok(())
        })
    }

    fn replay_with_sync<F>(
        mut self,
        writer: &mut TapeWriter,
        now: DateTime<Utc>,
        sync: F,
    ) -> Result<()>
    where
        F: FnOnce(&mut File) -> Result<()>,
    {
        self.file.flush()?;
        self.file.sync_all()?;
        release_clean_file_cache(&self.file)?;
        self.file.seek(SeekFrom::Start(0))?;
        writer.write_update_results_with_sync(
            PendingUpdateReader::new(self.file, self.len),
            now,
            sync,
        )
    }
}

struct PendingUpdateReader {
    reader: BufReader<File>,
    expected: usize,
    read: usize,
    done: bool,
}

impl PendingUpdateReader {
    fn new(file: File, expected: usize) -> Self {
        Self {
            reader: BufReader::new(file),
            expected,
            read: 0,
            done: false,
        }
    }
}

impl Iterator for PendingUpdateReader {
    type Item = Result<Value>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let mut line = Vec::new();
        let bytes = match self.reader.read_until(b'\n', &mut line) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.done = true;
                return Some(Err(error.into()));
            }
        };
        if bytes == 0 {
            self.done = true;
            return (self.read != self.expected).then(|| {
                Err(anyhow!(
                    "pending-update spill ended after {} of {} records",
                    self.read,
                    self.expected
                ))
            });
        }
        if !line.ends_with(b"\n") {
            self.done = true;
            return Some(Err(anyhow!(
                "pending-update spill has an incomplete final record"
            )));
        }
        if self.read == self.expected {
            self.done = true;
            return Some(Err(anyhow!(
                "pending-update spill contains more than {} records",
                self.expected
            )));
        }
        line.pop();
        self.read += 1;
        Some(serde_json::from_slice(&line).context("pending-update spill contains invalid JSON"))
    }
}

impl TapeWriter {
    #[cfg(test)]
    fn new(spool_dir: &Path) -> Result<Self> {
        Self::new_with_recovery(spool_dir, |_| Ok(()))
    }

    fn new_with_recovery<F>(spool_dir: &Path, recover: F) -> Result<Self>
    where
        F: FnMut(&Value) -> Result<()>,
    {
        Self::new_with_recovery_expected(spool_dir, recover, None)
    }

    fn new_with_recovery_expected<F>(
        spool_dir: &Path,
        recover: F,
        expected_active: Option<&fs::Metadata>,
    ) -> Result<Self>
    where
        F: FnMut(&Value) -> Result<()>,
    {
        fs::create_dir_all(spool_dir)?;
        let active = spool_dir.join(ACTIVE_TAPE);
        let mut writer = Self {
            spool_dir: spool_dir.to_path_buf(),
            active,
            hour: None,
            sequence: 0,
            tape_bytes: 0,
            tape_max_bytes: DEFAULT_TAPE_MAX_BYTES,
            recovery_pending: false,
            rotated_names: BTreeSet::new(),
            file: None,
        };
        writer.recover_active(recover, expected_active)?;
        Ok(writer)
    }

    fn recover_active<F>(
        &mut self,
        mut recover: F,
        expected_active: Option<&fs::Metadata>,
    ) -> Result<()>
    where
        F: FnMut(&Value) -> Result<()>,
    {
        if !self.active.exists() {
            if expected_active.is_some() {
                bail!("Polymarket reference active tape changed after validation");
            }
            self.file = Some(open_append(&self.active)?);
            return Ok(());
        }
        let mut file = open_append_with_create(&self.active, false)?;
        if let Some(expected) = expected_active {
            let opened = file.metadata()?;
            if opened.dev() != expected.dev() || opened.ino() != expected.ino() {
                bail!("Polymarket reference active tape changed after validation");
            }
        }
        let mut reader = BufReader::new(file.try_clone()?);
        let mut expected = 0_u64;
        let mut valid_bytes = 0_u64;
        let mut first_recorded = None;
        loop {
            let mut line = Vec::new();
            let bytes = reader.read_until(b'\n', &mut line)?;
            if bytes == 0 {
                break;
            }
            if !line.ends_with(b"\n") {
                break;
            }
            let row: Value = serde_json::from_slice(&line)?;
            if row.get("sequence").and_then(Value::as_u64) != Some(expected) {
                bail!("active tape sequence gap expected={expected}");
            }
            if first_recorded.is_none() {
                first_recorded = row.get("recorded_at").and_then(parse_datetime);
            }
            recover(&row)?;
            expected += 1;
            valid_bytes += u64::try_from(bytes)?;
        }
        if file.metadata()?.len() != valid_bytes {
            file.set_len(valid_bytes)?;
            file.sync_all()?;
        }
        release_clean_file_cache(reader.get_ref())?;
        file.seek(SeekFrom::End(0))?;
        self.sequence = expected;
        self.tape_bytes = valid_bytes;
        self.hour = first_recorded.map(|value| value.format("%Y%m%dT%H").to_string());
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self, now: DateTime<Utc>) -> Result<PathBuf> {
        self.rotate_with_rename(now, rename_noreplace)
    }

    fn rotate_with_rename<F>(&mut self, now: DateTime<Utc>, rename: F) -> Result<PathBuf>
    where
        F: FnMut(&Path, &Path) -> Result<()>,
    {
        self.rotate_staged_with_rename(now, &[], 0, rename)
    }

    /// Publish a fresh active tape that starts with `initial` (already
    /// encoded rows with sequences 0..initial_records). The staged tape is
    /// populated and synced before either rename runs, so a crash or failure
    /// at any point leaves either the old active tape or a new active tape
    /// that already contains the initial rows — never an empty or partial
    /// replacement.
    fn rotate_staged_with_rename<F>(
        &mut self,
        now: DateTime<Utc>,
        initial: &[u8],
        initial_records: u64,
        mut rename: F,
    ) -> Result<PathBuf>
    where
        F: FnMut(&Path, &Path) -> Result<()>,
    {
        if self.file.is_none() {
            bail!("active tape is closed");
        }
        let staged = self
            .spool_dir
            .join(format!(".{ACTIVE_TAPE}.{}.rotate", random::<u64>()));
        let mut staged_file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&staged)?;
        if let Err(error) = staged_file
            .write_all(initial)
            .and_then(|()| staged_file.sync_all())
        {
            drop(staged_file);
            let cleanup = fs::remove_file(&staged);
            return Err(anyhow!(
                "failed to populate staged next tape: {error}; cleanup={cleanup:?}"
            ));
        }
        drop(staged_file);
        let active_file = self.file.as_ref().expect("active tape was checked above");
        if let Err(error) = active_file.sync_all() {
            let cleanup = fs::remove_file(&staged);
            return Err(anyhow!(
                "failed to sync active tape before rotation: {error}; cleanup={cleanup:?}"
            ));
        }
        let active_metadata = active_file.metadata()?;
        drop(self.file.take().expect("active tape was checked above"));
        // Several rotations can share one cycle-level timestamp (size-cap
        // rotations inside a single batch, including carry rotations), and
        // the rename below is no-clobber, so bump the microsecond stamp past
        // names this writer itself published. A pre-existing closed tape we
        // did not create stays a hard collision: the rename fails instead of
        // silently picking a new name for an anomalous spool state. Bumped
        // stamps still parse under the uploader's strict rotation-name rule.
        let mut rotated = self.spool_dir.join(format!(
            "market-updates.{}.ndjson",
            now.format("%Y%m%dT%H%M%S%6f")
        ));
        let mut bump = 0_u32;
        while rotated.exists() && self.rotated_names.contains(&rotated) {
            bump += 1;
            if bump > 1024 {
                let cleanup = fs::remove_file(&staged);
                bail!("could not allocate a unique rotated tape name; cleanup={cleanup:?}");
            }
            rotated = self.spool_dir.join(format!(
                "market-updates.{}.ndjson",
                (now + TimeDelta::microseconds(i64::from(bump))).format("%Y%m%dT%H%M%S%6f")
            ));
        }
        if let Err(error) = rename(&self.active, &rotated) {
            let cleanup = fs::remove_file(&staged);
            let directory_sync = File::open(&self.spool_dir).and_then(|file| file.sync_all());
            let reopen = directory_sync
                .is_ok()
                .then(|| open_append(&self.active).map(|file| self.file = Some(file)));
            return Err(anyhow!(
                "refusing to replace closed tape {}: {error:#}; cleanup={cleanup:?}; directory_sync={directory_sync:?}; reopen={reopen:?}",
                rotated.display()
            ));
        }
        let rotated_metadata = fs::symlink_metadata(&rotated)?;
        if rotated_metadata.dev() != active_metadata.dev()
            || rotated_metadata.ino() != active_metadata.ino()
        {
            let rollback = rename(&rotated, &self.active);
            let cleanup = fs::remove_file(&staged);
            let directory_sync = File::open(&self.spool_dir).and_then(|file| file.sync_all());
            let reopen = (rollback.is_ok() && directory_sync.is_ok())
                .then(|| open_append(&self.active).map(|file| self.file = Some(file)));
            bail!(
                "rotated tape identity did not match open active tape; rollback={rollback:?}; cleanup={cleanup:?}; directory_sync={directory_sync:?}; reopen={reopen:?}"
            );
        }
        if let Err(error) = rename(&staged, &self.active) {
            let rollback = rename(&rotated, &self.active);
            let cleanup = fs::remove_file(&staged);
            let directory_sync = File::open(&self.spool_dir).and_then(|file| file.sync_all());
            let reopen = (rollback.is_ok() && directory_sync.is_ok())
                .then(|| open_append(&self.active).map(|file| self.file = Some(file)));
            return Err(anyhow!(
                "failed to publish next tape: {error}; rollback={rollback:?}; cleanup={cleanup:?}; directory_sync={directory_sync:?}; reopen={reopen:?}"
            ));
        }
        File::open(&self.spool_dir)?.sync_all()?;
        self.sequence = initial_records;
        self.tape_bytes = u64::try_from(initial.len())?;
        self.hour = None;
        self.file = Some(open_append(&self.active)?);
        self.rotated_names.insert(rotated.clone());
        Ok(rotated)
    }

    /// Rotate at the byte cap while recovered trades remain pending: restate
    /// the still-pending recovered trade rows at the front of the new active
    /// segment, so the active tape stays a self-contained crash-recovery
    /// source instead of deadlocking against the cap. The latest metadata row
    /// of each pending condition is carried as well, because the upload
    /// scanner only counts a segment as canonical when every trade context
    /// has a matching market_metadata row in the same segment. Carried rows
    /// keep their original payloads and recorded_at, get fresh sequences, are
    /// the only content allowed to exceed the cap, and are published
    /// atomically with the new active tape. Two streaming passes keep memory
    /// bounded by the live pending set rather than the whole tape.
    fn rotate_with_pending_carry(&mut self, now: DateTime<Utc>) -> Result<()> {
        self.rotate_with_pending_carry_and_rename(now, rename_noreplace)
    }

    fn rotate_with_pending_carry_and_rename<F>(
        &mut self,
        now: DateTime<Utc>,
        rename: F,
    ) -> Result<()>
    where
        F: FnMut(&Path, &Path) -> Result<()>,
    {
        // Pass 1: stream the tape to compute the live pending set, mirroring
        // recover_state_from_tape_row (a completion clears the whole
        // condition), plus the last metadata line of each condition.
        let mut live: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut last_metadata_line: BTreeMap<String, u64> = BTreeMap::new();
        {
            let file = self.file.as_mut().context("active tape is closed")?;
            let mut reader = BufReader::new(file.try_clone()?);
            reader.seek(SeekFrom::Start(0))?;
            let mut line = Vec::new();
            let mut line_number = 0_u64;
            loop {
                line.clear();
                let bytes = reader.read_until(b'\n', &mut line)?;
                if bytes == 0 || !line.ends_with(b"\n") {
                    break;
                }
                line_number += 1;
                let row: Value = serde_json::from_slice(&line)?;
                let Some(update) = row.get("update").and_then(Value::as_object) else {
                    continue;
                };
                let kind = update
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let condition_id = update.get("condition_id").and_then(Value::as_str);
                if kind == "polymarket_trade"
                    && update.get("record_id_version").and_then(Value::as_str)
                        == Some(TRADE_ID_VERSION)
                {
                    if let (Some(condition_id), Some(record_id)) = (
                        condition_id,
                        update.get("record_id").and_then(Value::as_str),
                    ) {
                        if !live
                            .entry(condition_id.to_owned())
                            .or_default()
                            .insert(record_id.to_owned())
                        {
                            bail!("active tape contains duplicate trade record ID {record_id}");
                        }
                    }
                } else if kind == TRADE_COMPLETION_KIND {
                    if let Some(condition_id) = condition_id {
                        live.remove(condition_id);
                    }
                } else if kind == "market_metadata" {
                    if let Some(condition_id) = condition_id {
                        last_metadata_line.insert(condition_id.to_owned(), line_number);
                    }
                }
            }
            release_clean_file_cache(reader.get_ref())?;
        }
        // Pass 2: stream again and encode the rows to carry into one buffer
        // with fresh sequences. Selection follows the original tape order so
        // recorded_at stays non-decreasing inside the new segment.
        let mut carried = Vec::new();
        let mut carried_records = 0_u64;
        {
            let file = self.file.as_mut().context("active tape is closed")?;
            let mut reader = BufReader::new(file.try_clone()?);
            reader.seek(SeekFrom::Start(0))?;
            let mut line = Vec::new();
            let mut line_number = 0_u64;
            loop {
                line.clear();
                let bytes = reader.read_until(b'\n', &mut line)?;
                if bytes == 0 || !line.ends_with(b"\n") {
                    break;
                }
                line_number += 1;
                let mut row: Value = serde_json::from_slice(&line)?;
                let Some(update) = row.get("update").and_then(Value::as_object) else {
                    continue;
                };
                let kind = update
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let condition_id = update.get("condition_id").and_then(Value::as_str);
                let carry = match kind {
                    "polymarket_trade"
                        if update.get("record_id_version").and_then(Value::as_str)
                            == Some(TRADE_ID_VERSION) =>
                    {
                        match (
                            condition_id,
                            update.get("record_id").and_then(Value::as_str),
                        ) {
                            (Some(condition_id), Some(record_id)) => live
                                .get(condition_id)
                                .is_some_and(|records| records.contains(record_id)),
                            _ => false,
                        }
                    }
                    "market_metadata" => condition_id.is_some_and(|condition_id| {
                        live.contains_key(condition_id)
                            && last_metadata_line.get(condition_id) == Some(&line_number)
                    }),
                    _ => false,
                };
                if !carry {
                    continue;
                }
                let object = row
                    .as_object_mut()
                    .context("active tape row is not a JSON object")?;
                object.insert("sequence".to_owned(), Value::from(carried_records));
                carried_records += 1;
                serde_json::to_writer(&mut carried, &row)?;
                carried.push(b'\n');
            }
            release_clean_file_cache(reader.get_ref())?;
        }
        {
            let file = self.file.as_mut().context("active tape is closed")?;
            file.seek(SeekFrom::End(0))?;
        }
        self.rotate_staged_with_rename(now, &carried, carried_records, rename)?;
        Ok(())
    }

    #[cfg(test)]
    fn write_updates(&mut self, updates: &[Value], now: DateTime<Utc>) -> Result<()> {
        self.write_updates_with_sync(updates, now, |file| {
            file.sync_all()?;
            Ok(())
        })
    }

    #[cfg(test)]
    fn write_updates_with_sync<F>(
        &mut self,
        updates: &[Value],
        now: DateTime<Utc>,
        sync: F,
    ) -> Result<()>
    where
        F: FnOnce(&mut File) -> Result<()>,
    {
        self.write_update_results_with_sync(updates.iter().cloned().map(Ok), now, sync)
    }

    fn write_update_results_with_sync<I, F>(
        &mut self,
        updates: I,
        now: DateTime<Utc>,
        sync: F,
    ) -> Result<()>
    where
        I: IntoIterator<Item = Result<Value>>,
        F: FnOnce(&mut File) -> Result<()>,
    {
        let mut updates = updates.into_iter().peekable();
        if updates.peek().is_none() {
            return Ok(());
        }
        let target_hour = hour_key(now);
        let hour_rotation_pending = self.hour.as_ref().is_some_and(|hour| hour != &target_hour);
        if hour_rotation_pending && !self.recovery_pending {
            self.rotate(now)?;
        }
        let mut start_hour = self.hour.clone();
        let mut start_sequence = self.sequence;
        let mut start_tape_bytes = self.tape_bytes;
        let mut start_offset = self
            .file
            .as_ref()
            .context("active tape is closed")?
            .metadata()?
            .len();
        if !hour_rotation_pending || !self.recovery_pending {
            self.hour = Some(target_hour.clone());
        }
        let recorded_at = iso_z(now);
        let result = (|| -> Result<()> {
            for update in updates {
                let update = update?;
                let encode = |sequence: u64| -> Result<Vec<u8>> {
                    let mut encoded = serde_json::to_vec(&json!({
                        "sequence": sequence,
                        "recorded_at": recorded_at,
                        "update": update,
                    }))?;
                    encoded.push(b'\n');
                    Ok(encoded)
                };
                let mut encoded = encode(self.sequence)?;
                // Enforce the cap per record so one replayed cycle cannot
                // overshoot it: rotate before the record that would cross the
                // cap. An empty tape always accepts its first record.
                if self.tape_max_bytes > 0
                    && self.tape_bytes > 0
                    && self
                        .tape_bytes
                        .saturating_add(u64::try_from(encoded.len())?)
                        > self.tape_max_bytes
                {
                    // Recovered trades still pending cannot be stranded in the
                    // rotated segment: restate them at the front of the fresh
                    // tape so rotation stays safe and the active tape remains
                    // a self-contained crash-recovery source.
                    if self.recovery_pending {
                        self.rotate_with_pending_carry(now)?;
                    } else {
                        self.rotate(now)?;
                    }
                    encoded = encode(self.sequence)?;
                    // The rotated tape is published; the rollback anchor moves
                    // to the fresh segment (past any carried rows) so a later
                    // failure never truncates across the rotation boundary.
                    start_hour = None;
                    start_sequence = self.sequence;
                    start_tape_bytes = self.tape_bytes;
                    start_offset = self.tape_bytes;
                    self.hour = Some(target_hour.clone());
                }
                let file = self.file.as_mut().context("active tape is closed")?;
                file.write_all(&encoded)?;
                self.sequence += 1;
                self.tape_bytes += u64::try_from(encoded.len())?;
            }
            let file = self.file.as_mut().context("active tape is closed")?;
            sync(file)?;
            release_clean_file_cache(file)?;
            Ok(())
        })();
        if let Err(error) = result {
            self.hour = start_hour;
            self.sequence = start_sequence;
            self.tape_bytes = start_tape_bytes;
            let file = self.file.as_mut().context("active tape is closed")?;
            file.set_len(start_offset)?;
            file.seek(SeekFrom::End(0))?;
            file.sync_all()?;
            return Err(error);
        }
        Ok(())
    }

    fn needs_hour_context(&self, now: DateTime<Utc>) -> bool {
        self.hour.as_deref() != Some(hour_key(now).as_str())
    }

    fn close(&mut self) -> Result<()> {
        if let Some(file) = self.file.take() {
            file.sync_all()?;
        }
        Ok(())
    }
}

fn active_reference_tape_metadata(active: &Path, effective_uid: u32) -> Result<fs::Metadata> {
    let active_metadata = fs::symlink_metadata(active)?;
    if !active_metadata.file_type().is_file() {
        bail!("Polymarket reference active tape is not a regular file");
    }
    if active_metadata.uid() != effective_uid {
        bail!(
            "Polymarket reference finalizer must run as active tape owner uid={} effective_uid={effective_uid}",
            active_metadata.uid()
        );
    }
    Ok(active_metadata)
}

fn recover_pending_trade_conditions(pending: &mut BTreeSet<String>, row: &Value) -> Result<()> {
    let Some(update) = row.get("update").and_then(Value::as_object) else {
        return Ok(());
    };
    let kind = update
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let condition_id = update.get("condition_id").and_then(Value::as_str);
    if kind == "polymarket_trade"
        && update.get("record_id_version").and_then(Value::as_str) == Some(TRADE_ID_VERSION)
    {
        if let Some(condition_id) = condition_id {
            pending.insert(condition_id.to_owned());
            if pending.len() > DEFAULT_MAX_MARKETS_PER_LANE {
                bail!("active reference tape exceeds the bounded pending-market limit");
            }
        }
    } else if kind == TRADE_COMPLETION_KIND {
        if let Some(condition_id) = condition_id {
            pending.remove(condition_id);
        }
    }
    Ok(())
}

fn finalize_reference_tape_at_as(
    spool_dir: &Path,
    now: DateTime<Utc>,
    effective_uid: u32,
) -> Result<PathBuf> {
    finalize_reference_tape_at_as_with(spool_dir, now, effective_uid, || Ok(()))
}

fn finalize_reference_tape_at_as_with<F>(
    spool_dir: &Path,
    now: DateTime<Utc>,
    effective_uid: u32,
    after_validation: F,
) -> Result<PathBuf>
where
    F: FnOnce() -> Result<()>,
{
    let active = spool_dir.join(ACTIVE_TAPE);
    let active_before_lock = active_reference_tape_metadata(&active, effective_uid)?;
    let _lock = ReferenceSpoolLock::acquire(spool_dir)?;
    let active_metadata = active_reference_tape_metadata(&active, effective_uid)?;
    if active_metadata.dev() != active_before_lock.dev()
        || active_metadata.ino() != active_before_lock.ino()
    {
        bail!("Polymarket reference active tape changed while acquiring spool lock");
    }
    if active_metadata.len() == 0 {
        bail!("Polymarket reference active tape is empty");
    }
    validate_reference_tape_for_recovery(&active, now)
        .context("active reference tape failed uploader validation")?;
    after_validation()?;
    let mut pending = BTreeSet::new();
    let mut writer = TapeWriter::new_with_recovery_expected(
        spool_dir,
        |row| recover_pending_trade_conditions(&mut pending, row),
        Some(&active_metadata),
    )?;
    if !pending.is_empty() {
        bail!("refusing to finalize active tape with incomplete recovered trade conditions");
    }
    writer.rotate(now)
}

fn finalize_reference_tape_at(spool_dir: &Path, now: DateTime<Utc>) -> Result<PathBuf> {
    finalize_reference_tape_at_as(spool_dir, now, hft_fs_safety::geteuid())
}

pub fn finalize_reference_tape(spool_dir: &Path) -> Result<PathBuf> {
    finalize_reference_tape_at(spool_dir, utc_now())
}

impl Drop for TapeWriter {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn context_seed_required(state: &CollectorState, writer: &TapeWriter, now: DateTime<Utc>) -> bool {
    state.context_seed_hour.as_deref() != Some(hour_key(now).as_str())
        || writer.needs_hour_context(now)
}

fn missing_symbols(configured: &BTreeSet<String>, discovered: &BTreeSet<String>) -> Vec<String> {
    configured.difference(discovered).cloned().collect()
}

fn validate_requested_market_ids(
    requested: &BTreeSet<String>,
    discovered: &BTreeSet<String>,
) -> Result<()> {
    let missing = requested
        .difference(discovered)
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        bail!("requested Polymarket market IDs were absent from Gamma discovery: {missing:?}");
    }
    Ok(())
}

fn retain_requested_market_state(state: &mut CollectorState, requested: &BTreeSet<String>) -> bool {
    if requested.is_empty() {
        return false;
    }
    let prior_market_count = state.markets.len();
    state
        .markets
        .retain(|market_id, _| requested.contains(market_id));
    let retained_conditions = state
        .markets
        .values()
        .filter_map(|tracked| tracked.condition_id.clone())
        .collect::<BTreeSet<_>>();
    state
        .recovered_trade_ids
        .retain(|condition_id, _| retained_conditions.contains(condition_id));
    state.markets.len() != prior_market_count
}

fn settlement_from_market(
    market: &Value,
    symbol: &str,
    window_secs: u64,
    retrieved_at: &str,
) -> Result<Option<Value>> {
    if market.get("closed").and_then(Value::as_bool) != Some(true) {
        return Ok(None);
    }
    let outcomes = parse_json_array(market.get("outcomes"));
    let token_ids = market_token_ids(market);
    let raw_prices = parse_json_array(market.get("outcomePrices"));
    if outcomes.len() != 2 || token_ids.len() != 2 || raw_prices.len() != 2 {
        return Err(completeness_error(
            "closed market is missing its two-outcome settlement vectors",
        ));
    }
    let market_id = market
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| completeness_error("closed market id is missing"))?;
    let condition_id = market
        .get("conditionId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| completeness_error("closed market condition id is missing"))?;
    let outcome_names = outcomes
        .iter()
        .map(|value| value.as_str().filter(|value| !value.is_empty()))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| completeness_error("closed market outcomes are missing"))?;
    let outcome_set = outcome_names
        .iter()
        .map(|value| value.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    if outcome_set != BTreeSet::from(["down".to_owned(), "up".to_owned()])
        && outcome_set != BTreeSet::from(["no".to_owned(), "yes".to_owned()])
    {
        return Err(completeness_error(
            "closed market outcomes are not a binary up/down or yes/no pair",
        ));
    }
    let settlement_token_ids = token_ids
        .iter()
        .map(|value| value.as_str().filter(|value| !value.is_empty()))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| completeness_error("closed market token ids are missing"))?;
    if settlement_token_ids[0] == settlement_token_ids[1] {
        return Err(completeness_error(
            "closed market settlement token ids are not unique",
        ));
    }
    let prices = raw_prices
        .iter()
        .map(|value| Decimal::from_str(&value_text(Some(value))).ok())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| completeness_error("closed market has invalid settlement prices"))?;
    if prices
        .iter()
        .any(|price| *price < Decimal::ZERO || *price > Decimal::ONE)
    {
        return Err(completeness_error(
            "closed market settlement prices are outside [0, 1]",
        ));
    }
    let winners = prices
        .iter()
        .enumerate()
        .filter_map(|(index, price)| (*price >= SETTLEMENT_PRICE).then_some(index))
        .collect::<Vec<_>>();
    if winners.len() != 1 {
        return Err(completeness_error(format!(
            "closed market has {} settlement winners",
            winners.len()
        )));
    }
    let winner = winners[0];
    let loser = 1 - winner;
    if prices[loser] > SETTLEMENT_LOSER_PRICE {
        return Err(completeness_error(
            "closed market losing settlement price must be near zero",
        ));
    }
    let price_sum = prices[0] + prices[1];
    if price_sum < Decimal::ONE - SETTLEMENT_SUM_TOLERANCE
        || price_sum > Decimal::ONE + SETTLEMENT_SUM_TOLERANCE
    {
        return Err(completeness_error(
            "closed market settlement prices must sum to one",
        ));
    }
    let winning_token_id = settlement_token_ids[winner];
    let winning_outcome = outcome_names[winner];
    let resolved_up_won = match winning_outcome.to_ascii_lowercase().as_str() {
        "up" | "yes" => true,
        "down" | "no" => false,
        _ => {
            return Err(completeness_error(format!(
                "closed market winner outcome is unsupported: {winning_outcome}"
            )))
        }
    };
    Ok(Some(json!({
        "kind": "market_settlement",
        "market_id": market_id,
        "condition_id": condition_id,
        "symbol": symbol,
        "market_window_secs": window_secs,
        "winning_token_id": winning_token_id,
        "winning_outcome": winning_outcome,
        "resolved_up_won": resolved_up_won,
        "resolution_source": "gamma_api_closed_market",
        "retrieved_at": retrieved_at,
        "market": market,
    })))
}

fn settlement_is_overdue(
    tracked: &TrackedMarket,
    now: DateTime<Utc>,
    lookback_secs: i64,
) -> Result<bool> {
    let end_time = parse_optional_datetime(tracked.end_time.as_deref())
        .ok_or_else(|| completeness_error("tracked market end time is missing or invalid"))?;
    Ok(!tracked.settled && end_time < now - TimeDelta::seconds(lookback_secs))
}

#[derive(Clone, Copy)]
enum GammaLane {
    Open,
    Closed,
}

impl GammaLane {
    fn is_closed(self) -> bool {
        matches!(self, Self::Closed)
    }
}

#[derive(Default)]
struct GammaLaneDiscovery {
    seen: usize,
    targets: Vec<Value>,
    target_ids: BTreeSet<String>,
}

#[derive(Default)]
struct GammaDiscovery {
    open: GammaLaneDiscovery,
    closed: GammaLaneDiscovery,
}

impl GammaDiscovery {
    fn append_page(
        &mut self,
        lane: GammaLane,
        payload: &Value,
        symbols: &BTreeSet<String>,
        max_markets: usize,
    ) -> Result<Option<String>> {
        let discovery = match lane {
            GammaLane::Open => &mut self.open,
            GammaLane::Closed => &mut self.closed,
        };
        append_gamma_page(discovery, payload, symbols, max_markets)
    }

    fn into_markets(mut self) -> Vec<Value> {
        self.open.targets.append(&mut self.closed.targets);
        self.open.targets
    }
}

fn append_gamma_page(
    discovery: &mut GammaLaneDiscovery,
    payload: &Value,
    symbols: &BTreeSet<String>,
    max_markets: usize,
) -> Result<Option<String>> {
    let page = payload
        .get("markets")
        .and_then(Value::as_array)
        .ok_or_else(|| completeness_error("Gamma keyset response is missing markets"))?;
    if page.iter().any(|value| !value.is_object()) {
        return Err(completeness_error(
            "Gamma keyset response contains a non-object market",
        ));
    }
    let next_cursor = match payload.get("next_cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.is_empty() => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => {
            return Err(completeness_error(
                "Gamma keyset response has an invalid next_cursor",
            ))
        }
    };
    let total = discovery
        .seen
        .checked_add(page.len())
        .ok_or_else(|| completeness_error("Gamma market count overflow"))?;
    if total > max_markets || (total == max_markets && next_cursor.is_some()) {
        return Err(completeness_error(format!(
            "Gamma market discovery reached max_markets={max_markets} before exhausting its cursor"
        )));
    }
    discovery.seen = total;
    discovery.targets.extend(
        page.iter()
            .filter(|market| target_market(market, symbols).is_some())
            .filter(|market| match market.get("id").and_then(Value::as_str) {
                // Adjacent discovery chunks share a boundary timestamp, so a
                // market can appear in two consecutive pages.
                Some(id) => discovery.target_ids.insert(id.to_owned()),
                None => true,
            })
            .cloned(),
    );
    Ok(next_cursor)
}

fn gamma_discovery_windows(
    now: DateTime<Utc>,
    lookback_secs: i64,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let end = now + TimeDelta::minutes(30);
    let mut start = now - TimeDelta::seconds(lookback_secs);
    let mut windows = Vec::new();
    while start < end {
        let chunk_end = std::cmp::min(
            start + TimeDelta::seconds(GAMMA_DISCOVERY_WINDOW_CHUNK_SECS),
            end,
        );
        windows.push((start, chunk_end));
        start = chunk_end;
    }
    windows
}

fn gamma_discovery_params(
    closed: bool,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
) -> Vec<(String, String)> {
    vec![
        ("end_date_min".to_owned(), iso_z(window_start)),
        ("end_date_max".to_owned(), iso_z(window_end)),
        ("closed".to_owned(), closed.to_string()),
        ("tag_id".to_owned(), CRYPTO_TAG_ID.to_string()),
        ("related_tags".to_owned(), "false".to_owned()),
        ("limit".to_owned(), "100".to_owned()),
    ]
}

fn object_rows(page: Vec<Value>) -> (Vec<Value>, u64) {
    let page_len = page.len();
    let objects = page
        .into_iter()
        .filter(|value| value.is_object())
        .collect::<Vec<_>>();
    let rejected = u64::try_from(page_len - objects.len()).unwrap_or(u64::MAX);
    (objects, rejected)
}

fn market_metadata_update(
    market_id: &str,
    market: &Value,
    target: &TargetMarket,
    retrieved_at: &str,
    force_context: bool,
    tracked: &mut TrackedMarket,
) -> Result<Option<Value>> {
    let metadata_hash = stable_payload_hash(market)?;
    if !force_context && tracked.last_metadata_hash.as_deref() == Some(&metadata_hash) {
        return Ok(None);
    }
    tracked.last_metadata_hash = Some(metadata_hash);
    Ok(Some(json!({
        "kind": "market_metadata",
        "market_id": market_id,
        "condition_id": market.get("conditionId").and_then(Value::as_str).unwrap_or_default(),
        "symbol": target.symbol,
        "market_window_secs": target.window_secs,
        "source": "gamma_api",
        "retrieved_at": retrieved_at,
        "market": market,
    })))
}

fn trade_timestamp(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(value)) => value.as_i64(),
        Some(Value::String(value)) => value.parse().ok(),
        _ => None,
    }
}

fn positive_decimal(value: Option<&Value>) -> Option<Decimal> {
    Decimal::from_str(&value_text(value))
        .ok()
        .filter(|value| *value > Decimal::ZERO)
}

fn probability_decimal(value: Option<&Value>) -> Option<Decimal> {
    Decimal::from_str(&value_text(value))
        .ok()
        .filter(|value| *value >= Decimal::ZERO && *value <= Decimal::ONE)
}

fn reject(counter: &mut BTreeMap<String, u64>, reason: &str) {
    *counter.entry(reason.to_owned()).or_default() += 1;
}

#[derive(Debug)]
struct TradeSnapshot {
    trades: Vec<Value>,
    record_ids: BTreeSet<String>,
    ids_sha256: String,
}

impl TradeSnapshot {
    fn count(&self) -> usize {
        self.record_ids.len()
    }
}

fn parse_trade_snapshot(
    condition_id: &str,
    trades: Vec<Value>,
) -> (TradeSnapshot, BTreeMap<String, u64>) {
    let mut parsed = Vec::new();
    let mut malformed = BTreeMap::new();
    for trade in trades {
        let Some(timestamp) = trade_timestamp(trade.get("timestamp")) else {
            reject(&mut malformed, "invalid_timestamp");
            continue;
        };
        if trade.get("condition_id").and_then(Value::as_str) != Some(condition_id) {
            reject(&mut malformed, "condition_mismatch");
            continue;
        }
        if trade
            .get("transaction_hash")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            reject(&mut malformed, "missing_transaction_hash");
            continue;
        }
        if trade
            .get("token_id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            reject(&mut malformed, "missing_asset");
            continue;
        }
        if !matches!(
            trade.get("side").and_then(Value::as_str),
            Some("BUY" | "SELL")
        ) {
            reject(&mut malformed, "invalid_side");
            continue;
        }
        if trade
            .get("proxy_wallet")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            reject(&mut malformed, "missing_proxy_wallet");
            continue;
        }
        if positive_decimal(trade.get("size")).is_none() {
            reject(&mut malformed, "invalid_size");
            continue;
        }
        if probability_decimal(trade.get("price")).is_none() {
            reject(&mut malformed, "invalid_price");
            continue;
        }
        if !matches!(
            trade.get("outcome_index").and_then(Value::as_i64),
            Some(0 | 1)
        ) {
            reject(&mut malformed, "invalid_outcome_index");
            continue;
        }
        if trade
            .get("outcome")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            reject(&mut malformed, "missing_outcome");
            continue;
        }
        parsed.push((timestamp, trade));
    }
    parsed.sort_by_key(|(timestamp, _)| *timestamp);

    let mut record_ids = BTreeSet::new();
    let mut valid_trades = Vec::with_capacity(parsed.len());
    for (_, trade) in parsed {
        let record_id = stable_trade_id(&trade);
        if !record_ids.insert(record_id) {
            reject(&mut malformed, "duplicate_record_id");
            continue;
        }
        valid_trades.push(trade);
    }
    let ids_sha256 = trade_record_ids_sha256(record_ids.iter().map(String::as_str));
    (
        TradeSnapshot {
            trades: valid_trades,
            record_ids,
            ids_sha256,
        },
        malformed,
    )
}

struct TradeMarketMeta<'a> {
    market_id: &'a str,
    condition_id: &'a str,
    symbol: &'a str,
    market_window_secs: u64,
}

struct TradeFinalizationObservation<'a> {
    now: DateTime<Utc>,
    retrieved_at: &'a str,
    settlement_available: bool,
    snapshot_changed: bool,
    truncated: bool,
    malformed: bool,
    was_settled: bool,
}

#[derive(Clone, Copy)]
struct TradeFinalizationPolicy {
    lag_secs: i64,
    stable_polls_required: u64,
}

fn trade_updates(
    state: &CollectorState,
    meta: &TradeMarketMeta<'_>,
    snapshot: &TradeSnapshot,
    received_at: DateTime<Utc>,
) -> Vec<Value> {
    let TradeMarketMeta {
        market_id,
        condition_id,
        symbol,
        market_window_secs: window_secs,
    } = *meta;
    let mut updates = Vec::new();
    let recovered = state.recovered_trade_ids.get(condition_id);
    for trade in &snapshot.trades {
        let timestamp = trade_timestamp(trade.get("timestamp"))
            .expect("validated trade snapshot must contain a timestamp");
        let record_id = stable_trade_id(trade);
        if recovered.is_some_and(|ids| ids.contains(&record_id)) {
            continue;
        }
        let mut update = json!({
            "kind": "polymarket_trade",
            "record_id": record_id,
            "record_id_version": TRADE_ID_VERSION,
            "market_id": market_id,
            "condition_id": condition_id,
            "token_id": trade.get("token_id").and_then(Value::as_str).unwrap_or_default(),
            "symbol": symbol,
            "market_window_secs": window_secs,
            "side": trade.get("side"),
            "size": trade.get("size"),
            "price": trade.get("price"),
            "trade_ts": iso_z(DateTime::from_timestamp(timestamp, 0).unwrap_or(DateTime::<Utc>::MIN_UTC)),
            "trade_ts_unix": timestamp,
            "transaction_hash": trade.get("transaction_hash"),
            "proxy_wallet": trade.get("proxy_wallet"),
            "outcome": trade.get("outcome"),
            "outcome_index": trade.get("outcome_index"),
            "source": "polymarket_data_api",
            "received_at": iso_z(received_at),
            "trade": null,
        });
        update
            .as_object_mut()
            .expect("trade update must be an object")
            .insert("trade".to_owned(), trade.clone());
        updates.push(update);
    }
    updates
}

fn advance_trade_finalization(
    tracked: &mut TrackedMarket,
    obs: &TradeFinalizationObservation<'_>,
    policy: TradeFinalizationPolicy,
) -> bool {
    let TradeFinalizationObservation {
        now,
        retrieved_at,
        settlement_available,
        snapshot_changed,
        truncated,
        malformed,
        was_settled,
    } = *obs;
    let TradeFinalizationPolicy {
        lag_secs,
        stable_polls_required,
    } = policy;
    if settlement_available && tracked.settlement_seen_at.is_none() {
        tracked.settlement_seen_at = Some(retrieved_at.to_owned());
    }
    if snapshot_changed {
        tracked.last_trade_change_at = Some(retrieved_at.to_owned());
        tracked.trade_finalization_stable_polls = 0;
    }
    if !settlement_available {
        tracked.trade_finalization_stable_polls = 0;
        return false;
    }
    let latest_anchor = [
        parse_optional_datetime(tracked.settlement_seen_at.as_deref()),
        parse_optional_datetime(tracked.last_trade_change_at.as_deref()),
    ]
    .into_iter()
    .flatten()
    .max();
    let lag_elapsed = latest_anchor.is_some_and(|anchor| (now - anchor).num_seconds() >= lag_secs);
    if !lag_elapsed || truncated || malformed || snapshot_changed || !was_settled {
        tracked.trade_finalization_stable_polls = 0;
        return false;
    }
    tracked.trade_finalization_stable_polls += 1;
    tracked.trade_finalization_stable_polls >= stable_polls_required
}

fn trade_completion_update(
    meta: &TradeMarketMeta<'_>,
    snapshot: &TradeSnapshot,
    recovered_record_ids: Option<&BTreeSet<String>>,
    retrieved_at: DateTime<Utc>,
    policy: TradeFinalizationPolicy,
) -> Value {
    let TradeMarketMeta {
        market_id,
        condition_id,
        symbol,
        market_window_secs,
    } = *meta;
    let TradeFinalizationPolicy {
        lag_secs: finalization_lag_secs,
        stable_polls_required,
    } = policy;
    let completion_record_ids = snapshot
        .record_ids
        .iter()
        .chain(recovered_record_ids.into_iter().flatten())
        .collect::<BTreeSet<_>>();
    let completion_ids_sha256 =
        trade_record_ids_sha256(completion_record_ids.iter().map(|id| id.as_str()));
    json!({
        "kind": TRADE_COMPLETION_KIND,
        "market_id": market_id,
        "condition_id": condition_id,
        "symbol": symbol,
        "market_window_secs": market_window_secs,
        "record_id_version": TRADE_ID_VERSION,
        "trade_count": completion_record_ids.len(),
        "trade_record_ids_sha256": completion_ids_sha256,
        "source": "polymarket_data_api",
        "retrieved_at": iso_z(retrieved_at),
        "completeness_basis": TRADE_COMPLETION_BASIS,
        "pagination_exhausted": true,
        "settlement_observed": true,
        "malformed_trade_rows": 0,
        "finalization_lag_secs": finalization_lag_secs,
        "stable_polls_required": stable_polls_required,
    })
}

struct ReferenceCollector {
    config: ReferenceConfig,
    symbols: BTreeSet<String>,
    state_path: PathBuf,
    health_path: PathBuf,
    state: CollectorState,
    writer: TapeWriter,
    http: reqwest::Client,
    endpoints: ReferenceEndpoints,
    clock: Box<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    trade_request_started_at: tokio::sync::Mutex<Option<Instant>>,
    #[cfg(test)]
    trade_request_attempts_started_at: std::sync::Mutex<Vec<Instant>>,
    last_success: Instant,
}

fn recover_state_from_tape_row(
    state: &mut CollectorState,
    row: &Value,
    recovery_limit: usize,
    recovered_total: &mut usize,
) -> Result<()> {
    let Some(update) = row.get("update").and_then(Value::as_object) else {
        return Ok(());
    };
    let kind = update
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let market_id = update.get("market_id").and_then(Value::as_str);
    let condition_id = update.get("condition_id").and_then(Value::as_str);
    if kind == "polymarket_trade" {
        if update.get("record_id_version").and_then(Value::as_str) == Some(TRADE_ID_VERSION) {
            if let (Some(condition_id), Some(record_id)) = (
                condition_id,
                update.get("record_id").and_then(Value::as_str),
            ) {
                let recovered_len = {
                    let recovered = state
                        .recovered_trade_ids
                        .entry(condition_id.to_owned())
                        .or_default();
                    if !recovered.insert(record_id.to_owned()) {
                        bail!("active tape contains duplicate trade record ID {record_id}");
                    }
                    recovered.len()
                };
                *recovered_total = (*recovered_total)
                    .checked_add(1)
                    .context("active tape recovered trade row count overflow")?;
                if recovered_len > MAX_TRADE_ROWS_PER_SNAPSHOT || *recovered_total > recovery_limit
                {
                    bail!("active tape recovered trade rows exceed bounded recovery limit");
                }
            }
        }
    } else if kind == TRADE_COMPLETION_KIND {
        if let Some(market_id) = market_id {
            let tracked = state.markets.entry(market_id.to_owned()).or_default();
            tracked.condition_id = condition_id.map(str::to_owned);
            tracked.symbol = update
                .get("symbol")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(window) = update.get("market_window_secs").and_then(Value::as_u64) {
                tracked.market_window_secs = window;
            }
            tracked.settled = true;
            tracked.trade_complete = true;
            if let Some(condition_id) = condition_id {
                if let Some(recovered) = state.recovered_trade_ids.remove(condition_id) {
                    *recovered_total = (*recovered_total)
                        .checked_sub(recovered.len())
                        .context("active tape recovered trade row count underflow")?;
                }
            }
        }
    } else if matches!(kind, "market_metadata" | "market_settlement") {
        if let Some(market_id) = market_id {
            let tracked = state.markets.entry(market_id.to_owned()).or_default();
            tracked.condition_id = condition_id.map(str::to_owned);
            tracked.symbol = update
                .get("symbol")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(window) = update.get("market_window_secs").and_then(Value::as_u64) {
                tracked.market_window_secs = window;
            }
            if let Some(market) = update.get("market") {
                tracked.end_time = market
                    .get("endDate")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                tracked.last_metadata_hash = Some(stable_payload_hash(market)?);
            }
            if kind == "market_settlement" {
                tracked.settled = true;
            }
        }
    }
    Ok(())
}
fn validate_state_bounds(state: &CollectorState, max_markets: usize) -> Result<()> {
    if state.markets.len() > max_markets {
        bail!("collector state exceeds configured market limit");
    }
    Ok(())
}

// Evict settled markets once both their end_time and their settlement
// observation are older than the retention horizon. Unsettled markets always
// stay: they still owe settlement evidence, and the overdue-unresolved check
// below is the fail-closed guard for them. A market that only just settled
// keeps the full window after settlement_seen_at for trade finalization —
// disputed resolutions routinely settle days after end_time, and their
// resolution-time trades are still fresh in the bounded trade feed. Only
// after that window does a settled entry stop being polled, so retaining it
// would merely inflate collector-state.json toward the fail-closed
// max_markets bound. Entries missing settlement_seen_at (pre-migration
// state) or with an unparseable end_time fall back to the end_time check
// alone, matching the manual first-aid prune; an unparseable end_time is
// kept rather than evicted on a guess.
fn evict_retired_market_state(
    state: &mut CollectorState,
    now: DateTime<Utc>,
    retention_secs: i64,
) -> bool {
    let horizon = now - TimeDelta::seconds(retention_secs);
    let prior_market_count = state.markets.len();
    state.markets.retain(|_, tracked| {
        if !tracked.settled {
            return true;
        }
        if parse_optional_datetime(tracked.end_time.as_deref())
            .is_none_or(|end_time| end_time >= horizon)
        {
            return true;
        }
        // Past the end_time horizon: keep the entry until the
        // post-settlement finalization window has also fully elapsed.
        // Pre-migration entries have no settlement observation to honor;
        // an unparseable one is kept rather than evicted on a guess.
        match &tracked.settlement_seen_at {
            None => false,
            Some(_) => parse_optional_datetime(tracked.settlement_seen_at.as_deref())
                .is_none_or(|settled_at| settled_at >= horizon),
        }
    });
    if state.markets.len() == prior_market_count {
        return false;
    }
    let retained_conditions = state
        .markets
        .values()
        .filter_map(|tracked| tracked.condition_id.clone())
        .collect::<BTreeSet<_>>();
    state
        .recovered_trade_ids
        .retain(|condition_id, _| retained_conditions.contains(condition_id));
    true
}

fn validate_cycle_hour(target_hour: &str, recorded_at: DateTime<Utc>) -> Result<()> {
    if hour_key(recorded_at) != target_hour {
        bail!("collector cycle crossed a UTC-hour boundary; retrying with fresh context");
    }
    Ok(())
}

impl ReferenceCollector {
    fn new(config: ReferenceConfig) -> Result<Self> {
        config.validate()?;
        let startup_at = utc_now();
        let symbols = config
            .symbols
            .iter()
            .map(|symbol| symbol.trim().to_ascii_uppercase())
            .filter(|symbol| !symbol.is_empty())
            .collect::<BTreeSet<_>>();
        let supported = SYMBOL_ALIASES
            .iter()
            .map(|(symbol, _)| (*symbol).to_owned())
            .collect::<BTreeSet<_>>();
        if symbols.is_empty() || !symbols.is_subset(&supported) {
            bail!("symbols must be a non-empty subset of the supported Polymarket catalog");
        }
        ensure_canonical_directory(&config.spool_dir)
            .with_context(|| format!("invalid spool directory {}", config.spool_dir.display()))?;
        let state_path = config.spool_dir.join("collector-state.json");
        let health_path = config.spool_dir.join("health.json");
        let mut state: CollectorState = read_optional_json(&state_path)?;
        let mut state_migrated = false;
        if state.trade_id_version.as_deref() != Some(TRADE_ID_VERSION) {
            let active = config.spool_dir.join(ACTIVE_TAPE);
            if active.exists() {
                strict_existing_regular(&active)?;
                if fs::metadata(&active)?.len() > 0 {
                    let quarantine = config.spool_dir.join(format!(
                        "superseded-v1-{ACTIVE_TAPE}.{}",
                        startup_at.timestamp_nanos_opt().unwrap_or_default()
                    ));
                    fs::rename(&active, quarantine)?;
                    File::open(&config.spool_dir)?.sync_all()?;
                }
            }
            for tracked in state.markets.values_mut() {
                tracked.trade_complete = false;
            }
            state.trade_id_version = Some(TRADE_ID_VERSION.to_owned());
            state_migrated = true;
        }
        if state.trade_completion_version.as_deref() != Some(TRADE_COMPLETION_VERSION) {
            for tracked in state.markets.values_mut() {
                tracked.trade_complete = false;
                tracked.trade_finalization_stable_polls = 0;
            }
            state.trade_completion_version = Some(TRADE_COMPLETION_VERSION.to_owned());
            state_migrated = true;
        }
        let recovery_limit = config
            .max_trade_polls_per_cycle
            .checked_mul(MAX_TRADE_ROWS_PER_SNAPSHOT)
            .context("trade recovery capacity overflow")?;
        let mut recovered_total = 0;
        let mut writer = TapeWriter::new_with_recovery(&config.spool_dir, |row| {
            recover_state_from_tape_row(&mut state, row, recovery_limit, &mut recovered_total)
        })?;
        writer.tape_max_bytes = config.tape_max_bytes;
        let recovered_active = writer.sequence > 0;
        if recovered_active {
            let validation = validate_reference_tape_for_recovery(&writer.active, startup_at)
                .context("recovered active tape failed uploader validation");
            let cache_release = writer
                .file
                .as_ref()
                .context("recovered active tape is closed")
                .and_then(release_clean_file_cache);
            validation?;
            cache_release?;
        }
        let state_scoped = retain_requested_market_state(&mut state, &config.market_ids);
        let state_evicted =
            evict_retired_market_state(&mut state, startup_at, config.settled_state_retention_secs);
        writer.recovery_pending = !state.recovered_trade_ids.is_empty();
        validate_state_bounds(&state, config.max_markets)?;
        // Rewrite old state once so the obsolete retained-ID map is removed.
        // The active tape remains the crash-recovery source until it is rotated.
        if state_migrated || recovered_active || state_scoped || state_evicted || state_path.exists()
        {
            atomic_write_json(&state_path, &state)?;
        }
        if recovered_active {
            if state.recovered_trade_ids.is_empty() {
                writer.rotate(startup_at)?;
            } else if writer.tape_max_bytes > 0 && writer.tape_bytes >= writer.tape_max_bytes / 2 {
                // A recovered tape this close to the cap with trades still
                // pending forces the first cap-crossing write of the run into
                // rotate_with_pending_carry: two full streaming passes over a
                // multi-GiB tape cannot fit the 180s cycle watchdog, so the
                // process exit(124)s and every restart re-pays the full
                // recovery before dying the same way. Carry the pending rows
                // here instead, under the startup recovery budget, so no
                // cycle inherits a multi-GiB carry after a restart. Below
                // half the cap the tape has hours of headroom — enough for
                // pending recovery to finish and ordinary hour rotation to
                // resume — and the carried rows are far below the threshold,
                // so restarts do not churn.
                // The carry writes and syncs a staged tape, so apply the same
                // fail-closed disk probe the cycle path uses instead of
                // risking an unhandled ENOSPC mid-startup.
                let floor = reference_low_disk_floor_bytes(&config)?;
                let available = available_disk_bytes(&config.spool_dir)?;
                if available < floor {
                    return Err(low_disk_error(format!(
                        "low disk: {available} bytes available < {floor} byte floor; \
                         refusing startup carry rotation to avoid ENOSPC"
                    )));
                }
                writer.rotate_with_pending_carry(startup_at)?;
            }
        }
        let http = reqwest::Client::builder()
            .timeout(config.http_timeout)
            .user_agent(USER_AGENT)
            .build()?;
        Ok(Self {
            config,
            symbols,
            state_path,
            health_path,
            state,
            writer,
            http,
            endpoints: ReferenceEndpoints::default(),
            clock: Box::new(utc_now),
            trade_request_started_at: tokio::sync::Mutex::new(None),
            #[cfg(test)]
            trade_request_attempts_started_at: std::sync::Mutex::new(Vec::new()),
            last_success: Instant::now(),
        })
    }

    fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    /// Fail-closed low-disk probe. Returns the (floor, available) tuple on
    /// success, or a typed [`LowDiskError`] when the spool filesystem has less
    /// than the floor free. Called at the top of every collection cycle so the
    /// collector rotates/finalizes cleanly (via `run_reference`'s close path)
    /// instead of crashing mid-write on an unhandled ENOSPC.
    fn probe_disk(&self) -> Result<(u64, u64)> {
        let floor = reference_low_disk_floor_bytes(&self.config)?;
        let available = available_disk_bytes(&self.config.spool_dir)?;
        if available < floor {
            return Err(low_disk_error(format!(
                "low disk: {available} bytes available < {floor} byte floor; \
                 stopping collection to avoid ENOSPC"
            )));
        }
        Ok((floor, available))
    }

    async fn get_json(&self, url: &str, params: &[(String, String)]) -> Result<Value> {
        self.get_json_with_request_spacing(url, params, false).await
    }

    async fn get_json_rate_limited(&self, url: &str, params: &[(String, String)]) -> Result<Value> {
        self.get_json_with_request_spacing(url, params, true).await
    }

    async fn get_json_with_request_spacing(
        &self,
        url: &str,
        params: &[(String, String)],
        rate_limited: bool,
    ) -> Result<Value> {
        for attempt in 0..HTTP_GET_ATTEMPTS {
            if rate_limited {
                self.wait_for_trade_request_slot().await;
            }
            let response = match self.http.get(url).query(params).send().await {
                Ok(response) => response,
                Err(error) => {
                    if attempt + 1 == HTTP_GET_ATTEMPTS || !retryable_http_error(&error) {
                        return Err(error.into());
                    }
                    tokio::time::sleep(
                        http_retry_delay(None, attempt, utc_now())
                            .expect("retry delay without Retry-After must be bounded"),
                    )
                    .await;
                    continue;
                }
            };
            let status = response.status();
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .cloned();
            if !status.is_success() {
                let error = match response.error_for_status() {
                    Ok(_) => unreachable!("non-success response passed error_for_status"),
                    Err(error) => error,
                };
                if attempt + 1 == HTTP_GET_ATTEMPTS || !retryable_http_status(status) {
                    return Err(error.into());
                }
                let retry_after = retry_after
                    .as_ref()
                    .map(|value| value.to_str())
                    .transpose()
                    .context("server returned a non-text Retry-After header")?;
                let Some(delay) = http_retry_delay(retry_after, attempt, utc_now()) else {
                    return Err(error).context(
                        "server Retry-After cannot be honored within the bounded retry budget",
                    );
                };
                tokio::time::sleep(delay).await;
                continue;
            }
            match response.json().await {
                Ok(value) => return Ok(value),
                Err(error) => {
                    if attempt + 1 == HTTP_GET_ATTEMPTS || !retryable_http_error(&error) {
                        return Err(error.into());
                    }
                    tokio::time::sleep(
                        http_retry_delay(None, attempt, utc_now())
                            .expect("retry delay without Retry-After must be bounded"),
                    )
                    .await;
                }
            }
        }
        unreachable!("HTTP_GET_ATTEMPTS is non-zero")
    }

    async fn wait_for_trade_request_slot(&self) {
        let mut last_started = self.trade_request_started_at.lock().await;
        if let Some(previous) = *last_started {
            let remaining = self
                .config
                .per_market_delay
                .saturating_sub(previous.elapsed());
            if !remaining.is_zero() {
                tokio::time::sleep(remaining).await;
            }
        }
        *last_started = Some(Instant::now());
        #[cfg(test)]
        self.trade_request_attempts_started_at
            .lock()
            .expect("trade request attempt history mutex poisoned")
            .push(Instant::now());
    }

    async fn discover_markets(&self, now: DateTime<Utc>) -> Result<Vec<Value>> {
        if !self.config.market_ids.is_empty() {
            let mut markets = Vec::with_capacity(self.config.market_ids.len());
            for market_id in &self.config.market_ids {
                let url = format!(
                    "{}/{}",
                    self.endpoints.gamma_market,
                    urlencoding::encode(market_id)
                );
                let market = self.get_json(&url, &[]).await.with_context(|| {
                    format!("Gamma market detail request failed for {market_id}")
                })?;
                if market.get("id").and_then(Value::as_str) != Some(market_id.as_str()) {
                    bail!("Gamma market detail did not return requested market ID {market_id}");
                }
                markets.push(market);
            }
            return Ok(markets);
        }

        let mut discovery = GammaDiscovery::default();
        for lane in [GammaLane::Open, GammaLane::Closed] {
            let lookback_secs = if lane.is_closed() {
                self.config.settlement_lookback_secs
            } else {
                self.config.market_lookback_secs
            };
            for (window_start, window_end) in gamma_discovery_windows(now, lookback_secs) {
                let base = gamma_discovery_params(lane.is_closed(), window_start, window_end);
                let mut cursor: Option<String> = None;
                let mut seen_cursors = BTreeSet::new();
                loop {
                    let mut params = base.clone();
                    if let Some(cursor) = cursor.as_ref() {
                        params.push(("after_cursor".to_owned(), cursor.clone()));
                    }
                    let payload = match self.get_json(&self.endpoints.gamma_markets, &params).await
                    {
                        Ok(payload) => payload,
                        Err(error)
                            if lane.is_closed()
                                && error
                                    .downcast_ref::<reqwest::Error>()
                                    .and_then(reqwest::Error::status)
                                    == Some(reqwest::StatusCode::INTERNAL_SERVER_ERROR) =>
                        {
                            let fallback_params = params
                                .iter()
                                .filter(|(key, _)| key != "tag_id")
                                .cloned()
                                .collect::<Vec<_>>();
                            self.get_json(&self.endpoints.gamma_markets, &fallback_params)
                                .await?
                        }
                        Err(error) => return Err(error),
                    };
                    cursor = discovery.append_page(
                        lane,
                        &payload,
                        &self.symbols,
                        self.config.max_markets,
                    )?;
                    let Some(next_cursor) = cursor.as_ref() else {
                        break;
                    };
                    if !seen_cursors.insert(next_cursor.clone()) {
                        return Err(completeness_error(format!(
                            "Gamma keyset cursor repeated: {next_cursor}"
                        )));
                    }
                }
            }
        }
        Ok(discovery.into_markets())
    }

    async fn fetch_trades(&self, condition_id: &str) -> Result<(Vec<Value>, bool, u64)> {
        let mut trades = Vec::new();
        let mut truncated = false;
        let mut non_object_rows = 0_u64;
        let mut cursor: Option<String> = None;
        let mut seen_cursors = BTreeSet::new();
        let page_limit = DATA_API_V2_TRADES_PAGE_LIMIT.to_string();

        for page_index in 0..MAX_TRADE_PAGES_PER_SNAPSHOT {
            let mut query = vec![
                ("condition".to_owned(), condition_id.to_owned()),
                ("taker_only".to_owned(), "false".to_owned()),
            ];
            if let Some(next_cursor) = cursor.as_deref() {
                query.push(("cursor".to_owned(), next_cursor.to_owned()));
            } else {
                query.push(("limit".to_owned(), page_limit.clone()));
            }
            let payload = self
                .get_json_rate_limited(&self.endpoints.data_trades, &query)
                .await?;
            let Value::Object(mut envelope) = payload else {
                bail!("Data API v2 trades response is not an object");
            };
            let Some(Value::Array(page)) = envelope.remove("data") else {
                bail!("Data API v2 trades response is missing a data array");
            };
            let Some(Value::Object(pagination)) = envelope.remove("pagination") else {
                bail!("Data API v2 trades response is missing a pagination object");
            };
            let Some(has_more) = pagination.get("has_more").and_then(Value::as_bool) else {
                bail!("Data API v2 trades pagination is missing boolean has_more");
            };
            let next_cursor = match pagination.get("next_cursor") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) => Some(value.clone()),
                Some(_) => bail!("Data API v2 trades pagination next_cursor must be a string"),
            };

            let (objects, rejected) = object_rows(page);
            trades.extend(objects);
            non_object_rows = non_object_rows.saturating_add(rejected);
            if !has_more {
                break;
            }
            let next = next_cursor
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    anyhow!("Data API v2 trades response set has_more=true without next_cursor")
                })?;
            if !seen_cursors.insert(next.clone()) {
                bail!("Data API v2 trades pagination repeated cursor: {next}");
            }
            if page_index + 1 >= MAX_TRADE_PAGES_PER_SNAPSHOT
                || trades.len() >= MAX_TRADE_ROWS_PER_SNAPSHOT
            {
                truncated = true;
                break;
            }
            cursor = Some(next);
        }
        Ok((trades, truncated, non_object_rows))
    }

    async fn collect_once(&mut self) -> Result<Value> {
        let cycle_started = Instant::now();
        let (disk_floor, free_disk_bytes) = self.probe_disk()?;
        let now = self.now();
        let retrieved_at = iso_z(now);
        let mut updates = PendingUpdates::new(&self.config.spool_dir)?;
        let mut errors = Vec::new();
        let mut truncated_markets = Vec::new();
        let mut non_object_trade_markets = Vec::new();
        let mut invalid_settlement_markets = Vec::new();
        let mut trade_polls = 0_u64;
        let mut successful_trade_polls = 0_u64;
        let mut malformed_trade_reasons = BTreeMap::<String, u64>::new();
        let mut duplicate_trade_rows = 0_u64;
        let mut next_state = self.state.clone();
        let discovered = self.discover_markets(now).await?;
        let mut targets = BTreeMap::<String, (Value, TargetMarket)>::new();
        let mut discovered_target_symbols = BTreeSet::new();
        let target_hour = hour_key(now);
        let force_hour_context = context_seed_required(&self.state, &self.writer, now);

        for market in discovered {
            let Some(target) = target_market(&market, &self.symbols) else {
                continue;
            };
            let Some(market_id) = market
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            else {
                continue;
            };
            if !self.config.market_ids.is_empty() && !self.config.market_ids.contains(market_id) {
                continue;
            }
            let condition_id = market
                .get("conditionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let tracked = next_state.markets.entry(market_id.to_owned()).or_default();
            tracked.condition_id = Some(condition_id);
            tracked.symbol = Some(target.symbol.clone());
            tracked.market_window_secs = target.window_secs;
            tracked.end_time = market
                .get("endDate")
                .and_then(Value::as_str)
                .map(str::to_owned);
            discovered_target_symbols.insert(target.symbol.clone());
            targets.insert(market_id.to_owned(), (market, target));
        }
        let target_ids = targets.keys().cloned().collect::<BTreeSet<_>>();
        validate_requested_market_ids(&self.config.market_ids, &target_ids)?;
        let missing_target_symbols = missing_symbols(&self.symbols, &discovered_target_symbols);
        let priority_cutoff = now - TimeDelta::seconds(self.config.trade_finalization_lag_secs);
        let priority_trade_markets_before_market_details =
            trade_poll_candidates(&targets, &next_state, priority_cutoff)
                .iter()
                .filter(|candidate| candidate.priority)
                .count();
        let market_detail_budget = shared_market_detail_budget(
            self.config.max_trade_polls_per_cycle,
            self.config.max_concurrent_trade_polls,
            priority_trade_markets_before_market_details,
        );
        let market_detail_plan =
            plan_market_detail_fetches(&next_state.markets, &target_ids, now, market_detail_budget);
        let fetcher = &*self;
        let mut market_detail_fetches = stream::iter(market_detail_plan.selected.iter())
            .map(|market_id| async move {
                let url = format!("{}/{market_id}", fetcher.endpoints.gamma_market);
                (market_id.clone(), fetcher.get_json(&url, &[]).await)
            })
            .buffer_unordered(self.config.max_concurrent_trade_polls)
            .collect::<BTreeMap<_, _>>()
            .await;

        let tracked_ids = next_state.markets.keys().cloned().collect::<Vec<_>>();
        for market_id in tracked_ids {
            let Some(mut tracked) = next_state.markets.remove(&market_id) else {
                continue;
            };
            let end_time = parse_optional_datetime(tracked.end_time.as_deref());
            if end_time
                .is_some_and(|end| end < now - TimeDelta::seconds(self.config.market_lookback_secs))
                && tracked.settled
                && tracked.trade_complete
            {
                continue;
            }
            let needs_detail = end_time.is_none()
                || (!targets.contains_key(&market_id)
                    && end_time.is_some_and(|end| end <= now)
                    && !(tracked.settled && tracked.trade_complete));
            if needs_detail && market_detail_plan.selected.contains(&market_id) {
                tracked.last_market_detail_attempt_at = Some(retrieved_at.clone());
                match market_detail_fetches
                    .remove(&market_id)
                    .ok_or_else(|| anyhow!("selected market {market_id} has no detail fetch"))?
                {
                    Ok(market) => match recovered_target(&market_id, &market, &self.symbols) {
                        Ok(target) => {
                            targets.insert(market_id.clone(), (market, target));
                            tracked.settlement_failure_since = None;
                            tracked.settlement_last_error = None;
                        }
                        Err(error) => {
                            let error = error.to_string();
                            errors.push(format!("settlement {market_id}: {error}"));
                            tracked
                                .settlement_failure_since
                                .get_or_insert_with(|| retrieved_at.clone());
                            tracked.settlement_last_error = Some(error);
                        }
                    },
                    Err(error) => {
                        let error = error.to_string();
                        errors.push(format!("settlement {market_id}: {error}"));
                        tracked
                            .settlement_failure_since
                            .get_or_insert_with(|| retrieved_at.clone());
                        tracked.settlement_last_error = Some(error);
                    }
                }
            }
            next_state.markets.insert(market_id, tracked);
        }
        if !market_detail_fetches.is_empty() {
            bail!(
                "{} scheduled market detail fetches were not applied",
                market_detail_fetches.len()
            );
        }

        let trade_poll_budget = remaining_trade_poll_budget(
            self.config.max_trade_polls_per_cycle,
            market_detail_plan.selected.len(),
        );
        let trade_poll_plan = plan_trade_polls(
            trade_poll_candidates(&targets, &next_state, priority_cutoff),
            trade_poll_budget,
        );
        let target_count = targets.len();
        let processing_target_ids = targets.keys().cloned().collect::<Vec<_>>();
        let target_chunks = target_processing_chunks(
            processing_target_ids.iter(),
            &trade_poll_plan.selected,
            self.config.max_concurrent_trade_polls,
        );
        for target_chunk in target_chunks {
            let fetcher = &*self;
            let trade_fetches = stream::iter(target_chunk.iter().filter_map(|market_id| {
                if !trade_poll_plan.selected.contains(*market_id) {
                    return None;
                }
                let condition_id = targets
                    .get(*market_id)?
                    .0
                    .get("conditionId")?
                    .as_str()?
                    .to_owned();
                Some(((*market_id).clone(), condition_id))
            }))
            .map(move |(market_id, condition_id)| async move {
                let result = fetcher.fetch_trades(&condition_id).await;
                (market_id, (result, fetcher.now()))
            })
            .buffer_unordered(self.config.max_concurrent_trade_polls)
            .collect::<Vec<_>>()
            .await;
            let mut trade_fetches = trade_fetches.into_iter().collect::<BTreeMap<_, _>>();

            for market_id in target_chunk {
                let (market, target) = targets
                    .remove(market_id)
                    .ok_or_else(|| anyhow!("target market {market_id} disappeared"))?;
                let condition_id = market
                    .get("conditionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let mut tracked = next_state.markets.remove(market_id).unwrap_or_default();
                tracked.condition_id = Some(condition_id.clone());
                tracked.symbol = Some(target.symbol.clone());
                tracked.market_window_secs = target.window_secs;
                if let Some(end_time) = market.get("endDate").and_then(Value::as_str) {
                    tracked.end_time = Some(end_time.to_owned());
                }

                if let Some(metadata) = market_metadata_update(
                    market_id,
                    &market,
                    &target,
                    &retrieved_at,
                    force_hour_context,
                    &mut tracked,
                )? {
                    updates.push(metadata)?;
                }

                let settlement = match settlement_from_market(
                    &market,
                    &target.symbol,
                    target.window_secs,
                    &retrieved_at,
                ) {
                    Ok(settlement) => settlement,
                    Err(error) => {
                        let detail = error.to_string();
                        errors.push(format!("settlement {market_id}: {detail}"));
                        invalid_settlement_markets.push(market_id.clone());
                        tracked
                            .settlement_failure_since
                            .get_or_insert_with(|| retrieved_at.clone());
                        tracked.settlement_last_error = Some(detail);
                        None
                    }
                };
                if settlement.is_some() {
                    tracked.settlement_failure_since = None;
                    tracked.settlement_last_error = None;
                }
                let settlement_available = settlement.is_some();
                let was_settled = tracked.settled;
                if !condition_id.is_empty()
                    && !tracked.trade_complete
                    && trade_poll_plan.selected.contains(market_id)
                {
                    trade_polls += 1;
                    let (trade_fetch, trade_received_at) =
                        trade_fetches.remove(market_id).ok_or_else(|| {
                            anyhow!("selected trade market {market_id} has no scheduled fetch")
                        })?;
                    match trade_fetch {
                        Ok((trades, truncated, non_object_rows)) => {
                            successful_trade_polls += 1;
                            let fetched_trade_rows = trades.len();
                            let (snapshot, mut malformed) =
                                parse_trade_snapshot(&condition_id, trades);
                            // The data API paginates a live trade feed, so the
                            // two offset pages routinely overlap and report the
                            // same trade twice. A duplicate record id is
                            // content-identical to the row already kept, so
                            // deduplicate it and count it for visibility
                            // instead of failing the market poll.
                            duplicate_trade_rows = duplicate_trade_rows
                                .saturating_add(malformed.remove("duplicate_record_id").unwrap_or(0));
                            if non_object_rows > 0 {
                                *malformed.entry("non_object_trade".to_owned()).or_default() +=
                                    non_object_rows;
                                non_object_trade_markets.push(condition_id.clone());
                            }
                            for (reason, count) in &malformed {
                                *malformed_trade_reasons.entry(reason.clone()).or_default() +=
                                    count;
                            }
                            tracked.last_trade_success_at = Some(retrieved_at.clone());
                            if malformed.is_empty() {
                                tracked.trade_failure_since = None;
                                tracked.trade_last_error = None;
                            } else {
                                let detail = format!("malformed trade rows: {malformed:?}");
                                errors.push(format!("trades {condition_id}: {detail}"));
                                tracked
                                    .trade_failure_since
                                    .get_or_insert_with(|| retrieved_at.clone());
                                tracked.trade_last_error = Some(detail);
                            }
                            if truncated {
                                // The per-snapshot cursor/row bound is a local
                                // safety cap, not corruption: defer this market
                                // to the next cycle (its snapshot and
                                // finalization stay untouched below) while the
                                // rest of the cycle keeps running.
                                truncated_markets.push(condition_id.clone());
                                errors.push(format!(
                                    "trades {condition_id}: trade pagination exceeded API snapshot limit; deferred market after {fetched_trade_rows} rows across {MAX_TRADE_PAGES_PER_SNAPSHOT} cursor pages"
                                ));
                            }
                            let snapshot_changed = tracked.trade_snapshot_count != snapshot.count()
                                || tracked.trade_snapshot_ids_sha256.as_deref()
                                    != Some(snapshot.ids_sha256.as_str());
                            if !truncated && malformed.is_empty() {
                                tracked.trade_snapshot_count = snapshot.count();
                                tracked.trade_snapshot_ids_sha256 =
                                    Some(snapshot.ids_sha256.clone());
                            }
                            if advance_trade_finalization(
                                &mut tracked,
                                &TradeFinalizationObservation {
                                    now,
                                    retrieved_at: &retrieved_at,
                                    settlement_available,
                                    snapshot_changed,
                                    truncated,
                                    malformed: !malformed.is_empty(),
                                    was_settled,
                                },
                                TradeFinalizationPolicy {
                                    lag_secs: self.config.trade_finalization_lag_secs,
                                    stable_polls_required: self.config.trade_finalization_stable_polls,
                                },
                            ) {
                                for update in trade_updates(
                                    &next_state,
                                    &TradeMarketMeta {
                                        market_id,
                                        condition_id: &condition_id,
                                        symbol: &target.symbol,
                                        market_window_secs: target.window_secs,
                                    },
                                    &snapshot,
                                    trade_received_at,
                                ) {
                                    updates.push(update)?;
                                }
                                updates.push(trade_completion_update(
                                    &TradeMarketMeta {
                                        market_id,
                                        condition_id: &condition_id,
                                        symbol: &target.symbol,
                                        market_window_secs: target.window_secs,
                                    },
                                    &snapshot,
                                    next_state.recovered_trade_ids.get(&condition_id),
                                    trade_received_at,
                                    TradeFinalizationPolicy {
                                        lag_secs: self.config.trade_finalization_lag_secs,
                                        stable_polls_required: self.config.trade_finalization_stable_polls,
                                    },
                                ))?;
                                tracked.trade_complete = true;
                                next_state.recovered_trade_ids.remove(&condition_id);
                            }
                        }
                        Err(error) => {
                            errors.push(format!("trades {condition_id}: {error}"));
                            tracked
                                .trade_failure_since
                                .get_or_insert_with(|| retrieved_at.clone());
                            tracked.trade_last_error = Some(error.to_string());
                        }
                    }
                }
                if let Some(settlement) = settlement {
                    if !tracked.settled {
                        updates.push(settlement)?;
                        tracked.settled = true;
                    }
                }
                next_state.markets.insert(market_id.clone(), tracked);
            }
            if !trade_fetches.is_empty() {
                bail!(
                    "{} scheduled trade fetches were not applied",
                    trade_fetches.len()
                );
            }
        }

        let mut overdue_unresolved_markets = Vec::new();
        let mut invalid_end_time_markets = Vec::new();
        evict_retired_market_state(
            &mut next_state,
            now,
            self.config.settled_state_retention_secs,
        );
        for (market_id, tracked) in &next_state.markets {
            match settlement_is_overdue(tracked, now, self.config.settlement_lookback_secs) {
                Ok(true) => overdue_unresolved_markets.push(market_id.clone()),
                Ok(false) => {}
                Err(_) => invalid_end_time_markets.push(market_id.clone()),
            }
        }
        let mut stale_trade_markets = next_state
            .markets
            .values()
            .filter_map(|tracked| {
                let failed_at = parse_optional_datetime(tracked.trade_failure_since.as_deref())?;
                ((now - failed_at).to_std().ok()? > self.config.stale_after)
                    .then(|| tracked.condition_id.clone().unwrap_or_default())
            })
            .collect::<Vec<_>>();
        let mut stale_settlement_markets = next_state
            .markets
            .iter()
            .filter_map(|(market_id, tracked)| {
                let failed_at =
                    parse_optional_datetime(tracked.settlement_failure_since.as_deref())?;
                ((now - failed_at).to_std().ok()? > self.config.stale_after)
                    .then(|| market_id.clone())
            })
            .collect::<Vec<_>>();

        let records_written = updates.len();
        let record_types = updates.record_types();
        let recorded_at = self.now();
        validate_cycle_hour(&target_hour, recorded_at)?;
        validate_state_bounds(&next_state, self.config.max_markets)?;
        self.writer.recovery_pending = !next_state.recovered_trade_ids.is_empty();
        updates.replay(&mut self.writer, recorded_at)?;
        if missing_target_symbols.is_empty() {
            next_state.context_seed_hour = Some(target_hour);
        }
        self.state = next_state;
        atomic_write_json(&self.state_path, &self.state)?;
        self.last_success = Instant::now();
        let completed_at = iso_z(self.now());
        let cycle_duration_ms =
            u64::try_from(cycle_started.elapsed().as_millis()).unwrap_or(u64::MAX);

        overdue_unresolved_markets.sort();
        truncated_markets.sort();
        non_object_trade_markets.sort();
        invalid_settlement_markets.sort();
        invalid_end_time_markets.sort();
        stale_trade_markets.sort();
        stale_settlement_markets.sort();
        let health = json!({
            "cycle_started_at": retrieved_at,
            "cycle_duration_ms": cycle_duration_ms,
            "updated_at": completed_at,
            "last_success_at": completed_at,
            "target_markets": target_count,
            "configured_market_ids": self.config.market_ids.len(),
            "missing_target_symbols": missing_target_symbols,
            "tracked_markets": self.state.markets.len(),
            "market_detail_budget": market_detail_budget,
            "market_detail_eligible": market_detail_plan.eligible,
            "market_detail_priority": market_detail_plan.priority,
            "market_detail_selected": market_detail_plan.selected.len(),
            "market_detail_deferred": market_detail_plan.deferred,
            "market_detail_priority_deferred": market_detail_plan.priority_deferred,
            "records_written": records_written,
            "record_types": record_types,
            "api_errors": errors,
            "trade_poll_budget": self.config.max_trade_polls_per_cycle,
            "priority_trade_markets_before_market_details": priority_trade_markets_before_market_details,
            "trade_poll_budget_after_market_details": trade_poll_budget,
            "trade_poll_concurrency": self.config.max_concurrent_trade_polls,
            "trade_request_spacing_ms": u64::try_from(self.config.per_market_delay.as_millis()).unwrap_or(u64::MAX),
            "eligible_trade_markets": trade_poll_plan.eligible,
            "priority_trade_markets": trade_poll_plan.priority,
            "selected_trade_markets": trade_poll_plan.selected.len(),
            "deferred_trade_markets": trade_poll_plan.deferred,
            "priority_trade_backlog": trade_poll_plan.priority_deferred,
            "trade_polls": trade_polls,
            "successful_trade_polls": successful_trade_polls,
            "malformed_trade_rows": malformed_trade_reasons.values().sum::<u64>(),
            "malformed_trade_reasons": malformed_trade_reasons,
            "duplicate_trade_rows": duplicate_trade_rows,
            "truncated_trade_markets": truncated_markets,
            "non_object_trade_markets": non_object_trade_markets,
            "invalid_settlement_markets": invalid_settlement_markets,
            "invalid_end_time_markets": invalid_end_time_markets,
            "stale_trade_markets": stale_trade_markets,
            "stale_settlement_markets": stale_settlement_markets,
            "overdue_unresolved_markets": overdue_unresolved_markets,
            "active_tape_bytes": fs::metadata(&self.writer.active).map(|value| value.len()).unwrap_or_default(),
            "free_disk_bytes": free_disk_bytes,
        });
        let health = {
            let mut health = health;
            let disk_low = free_disk_bytes < disk_floor;
            if let Some(object) = health.as_object_mut() {
                object.insert("disk_floor_bytes".to_owned(), json!(disk_floor));
                object.insert("disk_warning".to_owned(), json!(disk_low));
                object.insert("low_disk".to_owned(), json!(disk_low));
            }
            health
        };
        atomic_write_json(&self.health_path, &health)?;

        if !missing_target_symbols.is_empty() {
            return Err(DataCompletenessError(format!(
                "target discovery missed configured symbols: {missing_target_symbols:?}"
            ))
            .into());
        }
        // Truncated trade markets are deferred at market level above: hitting
        // the data-api pagination offset limit only means this market cannot
        // be fully fetched this cycle, so it must not fail the whole process.
        if !non_object_trade_markets.is_empty() {
            return Err(DataCompletenessError(format!(
                "non-object trade rows for {non_object_trade_markets:?}"
            ))
            .into());
        }
        if !invalid_settlement_markets.is_empty() {
            return Err(DataCompletenessError(format!(
                "invalid settlement payloads for {invalid_settlement_markets:?}"
            ))
            .into());
        }
        // Keep the health fail-closed while the bounded detail queue repairs
        // recovered markets; exiting here would restart before the queue can
        // advance and turn a recoverable backlog into a crash loop.
        if !stale_trade_markets.is_empty() {
            return Err(DataCompletenessError(format!(
                "stale trade markets: {stale_trade_markets:?}"
            ))
            .into());
        }
        if !stale_settlement_markets.is_empty() {
            return Err(DataCompletenessError(format!(
                "stale settlement markets: {stale_settlement_markets:?}"
            ))
            .into());
        }
        Ok(health)
    }

    async fn collect_once_bounded(&mut self) -> Result<Value> {
        let _hard_watchdog = CycleWatchdog::arm(MAX_CYCLE_DURATION).map_err(|error| {
            completeness_error(format!("could not arm the hard cycle watchdog: {error}"))
        })?;
        tokio::time::timeout(MAX_CYCLE_DURATION, self.collect_once())
            .await
            .map_err(|_| {
                completeness_error(format!(
                    "collector cycle exceeded the absolute {}ms deadline",
                    MAX_CYCLE_DURATION.as_millis()
                ))
            })?
    }
}

fn initialize_reference_collector_with_watchdog<F, T>(timeout: Duration, initialize: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let _hard_watchdog = CycleWatchdog::arm(timeout).map_err(|error| {
        completeness_error(format!("could not arm the hard startup watchdog: {error}"))
    })?;
    initialize()
}

pub async fn run_reference(config: ReferenceConfig, once: bool) -> Result<()> {
    let poll_interval = config.poll_interval;
    let stale_after = config.stale_after;
    let (_spool_lock, collector) =
        initialize_reference_collector_with_watchdog(MAX_STARTUP_DURATION, || {
            let spool_lock = ReferenceSpoolLock::acquire(&config.spool_dir)?;
            Ok((spool_lock, ReferenceCollector::new(config)?))
        })?;
    run_reference_collector(collector, poll_interval, stale_after, once).await
}

async fn run_reference_collector(
    mut collector: ReferenceCollector,
    poll_interval: Duration,
    stale_after: Duration,
    once: bool,
) -> Result<()> {
    if once {
        println!(
            "{}",
            serde_json::to_string(&collector.collect_once_bounded().await?)?
        );
        collector.writer.close()?;
        return Ok(());
    }
    loop {
        let started = Instant::now();
        match collector.collect_once_bounded().await {
            Ok(health) => println!("{}", serde_json::to_string(&health)?),
            Err(error) => {
                eprintln!("Polymarket reference poll failed: {error:#}");
                if poll_error_requires_process_exit(
                    &error,
                    collector.last_success.elapsed() > stale_after,
                ) {
                    // Close/rotate the active tape cleanly so no open-file data
                    // is lost, then stop (systemd restarts with backoff).
                    collector.writer.close()?;
                    return Err(error);
                }
            }
        }
        tokio::time::sleep(poll_interval.saturating_sub(started.elapsed())).await;
    }
}

fn poll_error_requires_process_exit(error: &anyhow::Error, source_is_stale: bool) -> bool {
    error.downcast_ref::<DataCompletenessError>().is_some()
        || error.downcast_ref::<LowDiskError>().is_some()
        || (source_is_stale
            && !error.downcast_ref::<reqwest::Error>().is_some_and(|error| {
                error.is_timeout()
                    || error.is_connect()
                    || error.status().is_some_and(retryable_http_status)
            }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HARD_WATCHDOG_TEST_ENV: &str = "MONDAY_TEST_POLYMARKET_HARD_WATCHDOG";
    const HARD_WATCHDOG_HOLD_STDERR_TEST_ENV: &str =
        "MONDAY_TEST_POLYMARKET_HARD_WATCHDOG_HOLD_STDERR";
    const STARTUP_WATCHDOG_TEST_ENV: &str = "MONDAY_TEST_POLYMARKET_STARTUP_WATCHDOG";

    struct TestDir {
        _temp: tempfile::TempDir,
        path: PathBuf,
    }

    impl TestDir {
        fn new() -> Self {
            let temp = tempfile::Builder::new()
                .prefix("monday-polymarket-reference-test-")
                .tempdir()
                .unwrap();
            let path = fs::canonicalize(temp.path()).unwrap();
            Self { _temp: temp, path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    fn fixed_time(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn read_http_request_path(connection: &mut std::net::TcpStream) -> String {
        use std::io::Read as _;

        connection.set_nonblocking(false).unwrap();
        connection
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut request = Vec::new();
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let mut chunk = [0_u8; 1_024];
            let bytes = connection.read(&mut chunk).unwrap();
            assert!(bytes > 0, "HTTP request ended before its headers");
            request.extend_from_slice(&chunk[..bytes]);
        }
        std::str::from_utf8(&request)
            .unwrap()
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn retryable_gamma_failure_stays_degraded_without_process_identity_churn() {
        const RETRYABLE_500: &[u8] = b"HTTP/1.1 500 Internal Server Error\r\nRetry-After: 0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let now = utc_now();
        let market = serde_json::to_vec(&market(
            "Bitcoin Up or Down - 5 minutes",
            &iso_z(now),
            &iso_z(now + TimeDelta::minutes(5)),
        ))
        .unwrap();
        let (successful_cycle_tx, successful_cycle_rx) = tokio::sync::oneshot::channel();
        let (continue_tx, continue_rx) = std::sync::mpsc::channel();
        let (served_tx, served_rx) = tokio::sync::oneshot::channel();
        let server = std::thread::spawn(move || {
            let mut successful_cycle_tx = Some(successful_cycle_tx);
            for request_index in 0..(2 + HTTP_GET_ATTEMPTS) {
                let (mut connection, _) = listener.accept().unwrap();
                read_http_request_path(&mut connection);
                if request_index == 0 {
                    write!(
                        connection,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        market.len()
                    )
                    .unwrap();
                    connection.write_all(&market).unwrap();
                } else if request_index == 1 {
                    let empty_trades = br#"{"data":[],"pagination":{"limit":1000,"offset":0,"has_more":false,"next_cursor":null}}"#;
                    write!(
                        connection,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        empty_trades.len()
                    )
                    .unwrap();
                    connection.write_all(empty_trades).unwrap();
                } else {
                    if request_index == 2 {
                        successful_cycle_tx.take().unwrap().send(()).unwrap();
                        continue_rx.recv().unwrap();
                    }
                    connection.write_all(RETRYABLE_500).unwrap();
                }
            }
            served_tx.send(()).unwrap();
        });
        let temp = TestDir::new();
        let poll_interval = Duration::from_millis(1);
        let stale_after = Duration::from_nanos(1);
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            symbols: vec!["BTCUSDT".to_owned()],
            market_ids: BTreeSet::from(["market-1".to_owned()]),
            poll_interval,
            stale_after,
            low_disk_floor_bytes: Some(1),
            ..ReferenceConfig::default()
        };
        let mut collector = ReferenceCollector::new(config).unwrap();
        let base_url = format!("http://{address}");
        collector.endpoints = ReferenceEndpoints {
            gamma_markets: format!("{base_url}/markets/keyset"),
            gamma_market: format!("{base_url}/markets"),
            data_trades: format!("{base_url}/trades"),
        };

        let mut daemon = Box::pin(run_reference_collector(
            collector,
            poll_interval,
            stale_after,
            false,
        ));
        tokio::select! {
            result = &mut daemon => panic!("collector exited before the successful cycle completed: {result:?}"),
            completed = tokio::time::timeout(Duration::from_secs(2), successful_cycle_rx) => {
                completed
                    .expect("collector did not complete the successful cycle")
                    .unwrap();
            }
        }
        let health_after_success = fs::read(temp.path().join("health.json")).unwrap();
        continue_tx.send(()).unwrap();
        tokio::select! {
            result = &mut daemon => panic!("collector exited before the failed cycle completed: {result:?}"),
            served = tokio::time::timeout(Duration::from_secs(2), served_rx) => {
                served
                    .expect("collector did not complete the successful and failed cycles")
                    .unwrap();
            }
        }
        tokio::select! {
            result = &mut daemon => panic!("retryable Gamma failures exited the daemon loop: {result:?}"),
            () = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
        server.join().unwrap();

        assert_eq!(
            fs::read_to_string(temp.path().join(ACTIVE_TAPE))
                .unwrap()
                .lines()
                .count(),
            1,
            "failed cycles must not append tape records"
        );
        assert_eq!(
            fs::read(temp.path().join("health.json")).unwrap(),
            health_after_success,
            "failed cycles must not publish fresh health"
        );
        assert!(poll_error_requires_process_exit(
            &completeness_error("invalid venue payload"),
            false,
        ));
        assert!(poll_error_requires_process_exit(
            &low_disk_error("low disk"),
            false,
        ));
    }

    #[tokio::test]
    async fn stale_invalid_gamma_json_requires_process_exit() {
        const INVALID_JSON: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 1\r\nConnection: close\r\n\r\n{";

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..HTTP_GET_ATTEMPTS {
                let (mut connection, _) = listener.accept().unwrap();
                read_http_request_path(&mut connection);
                connection.write_all(INVALID_JSON).unwrap();
            }
        });
        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            symbols: vec!["BTCUSDT".to_owned()],
            stale_after: Duration::from_nanos(1),
            low_disk_floor_bytes: Some(1),
            ..ReferenceConfig::default()
        };
        let mut collector = ReferenceCollector::new(config).unwrap();
        collector.endpoints.gamma_markets = format!("http://{address}/markets/keyset");

        let error = collector.collect_once().await.unwrap_err();
        server.join().unwrap();

        assert!(poll_error_requires_process_exit(
            &error,
            collector.last_success.elapsed() > collector.config.stale_after,
        ));
    }

    #[test]
    #[ignore = "subprocess target for the hard cycle watchdog test"]
    fn hard_cycle_watchdog_child() {
        if std::env::var_os(HARD_WATCHDOG_TEST_ENV).is_none() {
            return;
        }
        let _stderr_lock_holder = if std::env::var_os(HARD_WATCHDOG_HOLD_STDERR_TEST_ENV).is_some()
        {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let holder = std::thread::spawn(move || {
                let _stderr = std::io::stderr().lock();
                ready_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_secs(10));
            });
            ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
            Some(holder)
        } else {
            None
        };
        let _watchdog = CycleWatchdog::arm(Duration::from_millis(100)).unwrap();
        std::thread::sleep(Duration::from_secs(10));
    }

    #[test]
    #[ignore = "subprocess target for the startup watchdog test"]
    fn startup_watchdog_child() {
        if std::env::var_os(STARTUP_WATCHDOG_TEST_ENV).is_none() {
            return;
        }
        let _ = initialize_reference_collector_with_watchdog(
            Duration::from_millis(50),
            || -> Result<ReferenceCollector> {
                std::thread::sleep(Duration::from_millis(300));
                bail!("blocked startup unexpectedly returned")
            },
        );
    }

    #[test]
    fn hard_cycle_watchdog_terminates_non_yielding_work() {
        let started = Instant::now();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--ignored")
            .arg("--nocapture")
            .arg("hard_cycle_watchdog_child")
            .env(HARD_WATCHDOG_TEST_ENV, "1")
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(HARD_CYCLE_WATCHDOG_EXIT_CODE));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "hard watchdog did not terminate the child promptly"
        );
    }

    #[test]
    fn startup_watchdog_exits_124_when_initialization_blocks() {
        let started = Instant::now();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--ignored")
            .arg("--nocapture")
            .arg("startup_watchdog_child")
            .env(STARTUP_WATCHDOG_TEST_ENV, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();

        assert_eq!(status.code(), Some(HARD_CYCLE_WATCHDOG_EXIT_CODE));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "startup watchdog did not terminate the child promptly"
        );
    }

    #[test]
    fn startup_recovery_has_its_own_bounded_watchdog_budget() {
        // Startup recovery of a capped tape with pending trades scans the
        // whole tape four times (recover, uploader validation, two carry
        // passes) before the first cycle; on the reference host one 4GiB
        // scan takes several minutes, so the budget must cover that worst
        // case without turning into an unbounded wait.
        assert_eq!(MAX_STARTUP_DURATION, Duration::from_secs(1800));
        assert!(MAX_STARTUP_DURATION > MAX_CYCLE_DURATION);
    }

    #[test]
    fn hard_cycle_watchdog_exits_124_while_stderr_is_locked() {
        let started = Instant::now();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--ignored")
            .arg("--nocapture")
            .arg("hard_cycle_watchdog_child")
            .env(HARD_WATCHDOG_TEST_ENV, "1")
            .env(HARD_WATCHDOG_HOLD_STDERR_TEST_ENV, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();

        assert_eq!(status.code(), Some(HARD_CYCLE_WATCHDOG_EXIT_CODE));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "hard watchdog blocked on the process-wide stderr lock"
        );
    }

    #[test]
    fn hard_cycle_watchdog_disarms_without_waiting_for_deadline() {
        let started = Instant::now();
        {
            let _watchdog = CycleWatchdog::arm(Duration::from_secs(10)).unwrap();
        }
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn systemd_reference_resource_envelope_is_pinned() {
        const UNITS: [&str; 2] = [
            include_str!("../../../../deployment/aliyun/polymarket-reference-collector.service"),
            include_str!(
                "../../../../deployment/aliyun/polymarket-reference-collector-shadow@.service"
            ),
        ];

        fn memory_limit_mebibytes(unit: &str, property: &str) -> u64 {
            let prefix = format!("{property}=");
            let values = unit
                .lines()
                .filter_map(|line| line.strip_prefix(&prefix))
                .collect::<Vec<_>>();
            assert_eq!(values.len(), 1, "{property} must have one assignment");
            values[0].strip_suffix('M').unwrap().parse::<u64>().unwrap()
        }

        fn cpu_quota_percent(unit: &str) -> u64 {
            let values = unit
                .lines()
                .filter_map(|line| line.strip_prefix("CPUQuota="))
                .collect::<Vec<_>>();
            assert_eq!(values.len(), 1, "CPUQuota must have one assignment");
            values[0].strip_suffix('%').unwrap().parse::<u64>().unwrap()
        }

        for unit in UNITS {
            let high = memory_limit_mebibytes(unit, "MemoryHigh");
            let maximum = memory_limit_mebibytes(unit, "MemoryMax");
            let cpu_quota = cpu_quota_percent(unit);
            assert_eq!(high, 1536);
            assert_eq!(maximum, 2048);
            assert!(high < maximum);
            assert_eq!(cpu_quota, 80);
        }
    }

    fn market(question: &str, start: &str, end: &str) -> Value {
        json!({
            "id": "market-1",
            "conditionId": "condition-1",
            "question": question,
            "startDate": start,
            "endDate": end,
            "clobTokenIds": ["up-token", "down-token"],
        })
    }

    fn valid_trade(timestamp: i64) -> Value {
        json!({
            "transaction_hash": "0xtx",
            "condition_id": "condition-1",
            "token_id": "up-token",
            "side": "BUY",
            "timestamp": timestamp,
            "proxy_wallet": "0xwallet",
            "size": "10.0",
            "price": "0.780",
            "outcome": "Up",
            "outcome_index": 0,
            "sourceOnlyField": {"preserved": true},
        })
    }

    fn trades_v2_page(rows: Vec<Value>, has_more: bool, next_cursor: Option<&str>) -> Value {
        json!({
            "data": rows,
            "pagination": {
                "limit": DATA_API_V2_TRADES_PAGE_LIMIT,
                "offset": 0,
                "has_more": has_more,
                "next_cursor": next_cursor,
            }
        })
    }

    fn valid_metadata_update(recorded_at: DateTime<Utc>) -> Value {
        json!({
            "kind": "market_metadata",
            "market_id": "market-1",
            "condition_id": "condition-1",
            "symbol": "BTCUSDT",
            "market_window_secs": 300,
            "source": "gamma_api",
            "retrieved_at": iso_z(recorded_at),
            "market": {
                "id": "market-1",
                "conditionId": "condition-1",
                "question": "Bitcoin Up or Down - 5 minutes",
                "startDate": iso_z(recorded_at),
                "endDate": iso_z(recorded_at + TimeDelta::minutes(5)),
                "clobTokenIds": ["up-token", "down-token"],
                "outcomes": ["Up", "Down"],
            },
        })
    }

    fn valid_trade_update(recorded_at: DateTime<Utc>, trade_timestamp: i64) -> Value {
        let (snapshot, malformed) =
            parse_trade_snapshot("condition-1", vec![valid_trade(trade_timestamp)]);
        assert!(malformed.is_empty());
        let mut updates = trade_updates(
            &CollectorState::default(),
            &TradeMarketMeta {
                market_id: "market-1",
                condition_id: "condition-1",
                symbol: "BTCUSDT",
                market_window_secs: 300,
            },
            &snapshot,
            recorded_at,
        );
        assert_eq!(updates.len(), 1);
        updates.pop().unwrap()
    }

    #[tokio::test]
    async fn collect_once_waits_for_stable_settlement_before_emitting_trades() {
        use std::io::Read as _;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        let cycle_started_at = fixed_time("2026-07-18T00:00:00Z");
        let lookback_secs = 7_200;
        let retention_edge_at = cycle_started_at - TimeDelta::seconds(lookback_secs - 5);
        let trade_source_at = cycle_started_at + TimeDelta::seconds(5);
        let post_fetch_at = cycle_started_at + TimeDelta::seconds(10);
        let trade_response_started = Arc::new(AtomicBool::new(false));
        let server_trade_response_started = Arc::clone(&trade_response_started);
        let discovery = serde_json::to_vec(&json!({
            "markets": [market(
                "Bitcoin Up or Down - 5 minutes",
                "2026-07-18T00:00:00Z",
                "2026-07-18T00:05:00Z",
            )],
            "next_cursor": "",
        }))
        .unwrap();
        let trades = serde_json::to_vec(&trades_v2_page(
            vec![
                valid_trade(retention_edge_at.timestamp()),
                valid_trade(trade_source_at.timestamp()),
            ],
            false,
            None,
        ))
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut requests = Vec::new();
            while requests.len() < 7 && Instant::now() < deadline {
                let (mut connection, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("test server accept failed: {error}"),
                };
                connection.set_nonblocking(false).unwrap();
                connection
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let mut chunk = [0_u8; 1_024];
                    let bytes = connection.read(&mut chunk).unwrap();
                    assert!(bytes > 0, "HTTP request ended before its headers");
                    request.extend_from_slice(&chunk[..bytes]);
                    assert!(
                        request.len() <= 16_384,
                        "HTTP request headers are unbounded"
                    );
                }
                let request = std::str::from_utf8(&request).unwrap();
                let request_line = request.lines().next().unwrap_or_default();
                let (kind, body) = if request_line.starts_with("GET /trades?") {
                    ("trade", &trades)
                } else if request_line.starts_with("GET /markets/keyset?") {
                    ("discovery", &discovery)
                } else {
                    panic!("unexpected test request: {request_line}");
                };
                requests.push(kind);
                if kind == "trade" {
                    server_trade_response_started.store(true, AtomicOrdering::SeqCst);
                }
                write!(
                    connection,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                connection.write_all(body).unwrap();
                connection.flush().unwrap();
            }
            assert_eq!(
                requests,
                [
                    "discovery",
                    "discovery",
                    "discovery",
                    "discovery",
                    "discovery",
                    "discovery",
                    "trade"
                ]
            );
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            symbols: vec!["BTCUSDT".to_owned()],
            market_lookback_secs: lookback_secs,
            ..ReferenceConfig::default()
        };
        let mut collector = ReferenceCollector::new(config).unwrap();
        let base_url = format!("http://{address}");
        collector.endpoints = ReferenceEndpoints {
            gamma_markets: format!("{base_url}/markets/keyset"),
            gamma_market: format!("{base_url}/markets"),
            data_trades: format!("{base_url}/trades"),
        };
        let clock_trade_response_started = Arc::clone(&trade_response_started);
        collector.clock = Box::new(move || {
            if clock_trade_response_started.load(AtomicOrdering::SeqCst) {
                post_fetch_at
            } else {
                cycle_started_at
            }
        });

        collector.collect_once().await.unwrap();
        server.join().unwrap();
        let rows = fs::read_to_string(temp.path().join(ACTIVE_TAPE)).unwrap();
        let trades = rows
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["update"]["kind"] == "polymarket_trade")
            .collect::<Vec<_>>();
        assert_eq!(
            trades.len(),
            0,
            "trade rows must wait for consecutive stable settlement polls"
        );
    }

    #[tokio::test]
    async fn trade_pagination_cursor_limit_defers_market_without_failing_cycle() {
        let now = fixed_time("2026-07-21T03:00:00Z");
        let discovery = serde_json::to_vec(&json!({
            "markets": [market(
                "Bitcoin Up or Down - 5 minutes",
                "2026-07-21T02:59:00Z",
                "2026-07-21T03:04:00Z",
            )],
            "next_cursor": "",
        }))
        .unwrap();
        let page_rows = (0..DATA_API_V2_TRADES_PAGE_LIMIT as i64)
            .map(|index| {
                let mut trade = valid_trade(now.timestamp() - 600 + index);
                trade["transaction_hash"] = json!(format!("0xtx{index}"));
                trade
            })
            .collect::<Vec<_>>();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let started = Instant::now();
            let mut trade_paths = Vec::new();
            while started.elapsed() < Duration::from_secs(30) {
                match finished_rx.try_recv() {
                    Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }
                let (mut connection, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("test server accept failed: {error}"),
                };
                let path = read_http_request_path(&mut connection);
                let body = if path.starts_with("/trades?") {
                    trade_paths.push(path);
                    let next_cursor = format!("cursor-{}", trade_paths.len());
                    serde_json::to_vec(&trades_v2_page(
                        page_rows.clone(),
                        true,
                        Some(&next_cursor),
                    ))
                    .unwrap()
                } else if path.starts_with("/markets/keyset?") {
                    discovery.clone()
                } else {
                    panic!("unexpected test request: {path}");
                };
                write!(
                    connection,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                connection.write_all(&body).unwrap();
                connection.flush().unwrap();
            }
            trade_paths
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            symbols: vec!["BTCUSDT".to_owned()],
            per_market_delay: MIN_TRADE_REQUEST_SPACING,
            ..ReferenceConfig::default()
        };
        let mut collector = ReferenceCollector::new(config).unwrap();
        let base_url = format!("http://{address}");
        collector.endpoints = ReferenceEndpoints {
            gamma_markets: format!("{base_url}/markets/keyset"),
            gamma_market: format!("{base_url}/markets"),
            data_trades: format!("{base_url}/trades"),
        };
        collector.clock = Box::new(move || now);

        let result = collector.collect_once().await;
        // Client completion, rather than JSON parsing speed, ends the server.
        let _ = finished_tx.send(());
        let trade_paths = server.join().unwrap();
        let health = result.expect("API snapshot page limit must defer the market, not fail the cycle");

        assert_eq!(
            trade_paths.len(),
            MAX_TRADE_PAGES_PER_SNAPSHOT,
            "all snapshot cursor pages are fetched before the market defers"
        );
        assert!(
            trade_paths[0].contains("condition=condition-1")
                && trade_paths[0].contains("taker_only=false")
                && trade_paths[0].contains("limit=1000")
                && !trade_paths[0].contains("offset=")
                && !trade_paths[0].contains("market="),
            "first Data API v2 trades request must use condition, taker_only, and limit: {}",
            trade_paths[0]
        );
        assert!(
            trade_paths[1].contains("condition=condition-1")
                && trade_paths[1].contains("taker_only=false")
                && trade_paths[1].contains("cursor=cursor-1")
                && !trade_paths[1].contains("limit="),
            "subsequent Data API v2 trades requests must use cursor without limit: {}",
            trade_paths[1]
        );
        assert_eq!(
            health["truncated_trade_markets"],
            json!(["condition-1"]),
            "health must still report the deferred market for the gate policy"
        );
        let api_errors = health["api_errors"].as_array().cloned().unwrap_or_default();
        assert!(
            api_errors.iter().any(|entry| {
                let entry = entry.as_str().unwrap_or_default();
                entry.contains("condition-1")
                    && entry.contains("cursor pages")
                    && entry.contains(&MAX_TRADE_ROWS_PER_SNAPSHOT.to_string())
            }),
            "deferral must log condition id, page cap, and fetched rows: {api_errors:?}"
        );
    }

    #[tokio::test]
    async fn fetch_trades_fails_closed_on_repeated_or_missing_v2_cursor() {
        for (name, pages, expected_err) in [
            (
                "missing_cursor",
                vec![trades_v2_page(vec![valid_trade(1_784_084_995)], true, None)],
                "without next_cursor",
            ),
            (
                "repeated_cursor",
                vec![
                    trades_v2_page(vec![valid_trade(1_784_084_995)], true, Some("dup-cursor")),
                    trades_v2_page(vec![valid_trade(1_784_084_996)], true, Some("dup-cursor")),
                ],
                "repeated cursor",
            ),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                for page in pages {
                    let (mut connection, _) = listener.accept().unwrap();
                    let _ = read_http_request_path(&mut connection);
                    let body = serde_json::to_vec(&page).unwrap();
                    write!(
                        connection,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .unwrap();
                    connection.write_all(&body).unwrap();
                }
            });
            let temp = TestDir::new();
            let config = ReferenceConfig {
                spool_dir: temp.path().to_owned(),
                symbols: vec!["BTCUSDT".to_owned()],
                ..ReferenceConfig::default()
            };
            let mut collector = ReferenceCollector::new(config).unwrap();
            collector.endpoints.data_trades = format!("http://{address}/v2/trades");
            let error = collector
                .fetch_trades("condition-1")
                .await
                .expect_err(name);
            server.join().unwrap();
            assert!(
                error.to_string().contains(expected_err),
                "{name}: unexpected error {error:#}"
            );
        }
    }

    #[test]
    fn gamma_v2_market_selects_position_ids_and_rejects_unlabeled_trade_sentinel() {
        let symbols = BTreeSet::from(["BTCUSDT".to_owned()]);
        let v2_market = json!({
            "id": "market-v2",
            "conditionId": "condition-v2",
            "version": "v2",
            "question": "Bitcoin Up or Down - 5 minutes",
            "startDate": "2026-12-18T00:00:00Z",
            "endDate": "2026-12-18T00:05:00Z",
            "outcomes": ["Up", "Down"],
            "positionIds": ["pos-up", "pos-down"],
            "closed": true,
            "outcomePrices": ["1", "0"],
        });
        assert!(target_market(&v2_market, &symbols).is_some());
        let settlement = settlement_from_market(&v2_market, "BTCUSDT", 300, "2026-12-18T00:06:00Z")
            .unwrap()
            .expect("v2 settlement");
        assert_eq!(settlement["winning_token_id"], "pos-up");

        let mut missing_positions = v2_market;
        missing_positions.as_object_mut().unwrap().remove("positionIds");
        missing_positions["clobTokenIds"] = json!(["legacy-up", "legacy-down"]);
        assert!(
            target_market(&missing_positions, &symbols).is_none(),
            "explicit version=v2 markets must require positionIds"
        );

        let mut unlabeled = valid_trade(1_784_084_995);
        unlabeled["outcome_index"] = json!(999);
        let (snapshot, malformed) = parse_trade_snapshot("condition-1", vec![unlabeled]);
        assert_eq!(snapshot.count(), 0);
        assert_eq!(malformed.get("invalid_outcome_index"), Some(&1));
    }

    #[tokio::test]
    async fn collect_once_reports_historical_overdue_settlement_without_failing_cycle() {
        use std::io::Read as _;

        let now = fixed_time("2026-07-21T03:00:00Z");
        let discovery = serde_json::to_vec(&json!({
            "markets": [market(
                "Bitcoin Up or Down - 5 minutes",
                "2026-07-20T00:00:00Z",
                "2026-07-20T00:05:00Z",
            )],
            "next_cursor": "",
        }))
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..6 {
                let (mut connection, _) = listener.accept().unwrap();
                let mut request = [0_u8; 2_048];
                let _ = connection.read(&mut request).unwrap();
                write!(
                    connection,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    discovery.len()
                )
                .unwrap();
                connection.write_all(&discovery).unwrap();
            }
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            symbols: vec!["BTCUSDT".to_owned()],
            ..ReferenceConfig::default()
        };
        let mut collector = ReferenceCollector::new(config).unwrap();
        collector.state.markets.insert(
            "market-1".to_owned(),
            TrackedMarket {
                condition_id: Some("condition-1".to_owned()),
                symbol: Some("BTCUSDT".to_owned()),
                market_window_secs: 300,
                end_time: Some("2026-07-20T00:05:00Z".to_owned()),
                trade_complete: true,
                ..TrackedMarket::default()
            },
        );
        let base_url = format!("http://{address}");
        collector.endpoints = ReferenceEndpoints {
            gamma_markets: format!("{base_url}/markets/keyset"),
            gamma_market: format!("{base_url}/markets"),
            data_trades: format!("{base_url}/trades"),
        };
        collector.clock = Box::new(move || now);

        let health = collector.collect_once().await.unwrap();

        server.join().unwrap();
        assert_eq!(health["overdue_unresolved_markets"], json!(["market-1"]));
        assert_eq!(health["api_errors"], json!([]));
    }

    #[tokio::test]
    async fn transient_http_failure_is_retried_before_health_error() {
        use std::io::Read as _;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = first.read(&mut request).unwrap();
            first
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                )
                .unwrap();

            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_millis(750);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut second, _)) => {
                        second.set_nonblocking(false).unwrap();
                        let _ = second.read(&mut request).unwrap();
                        second
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
                            )
                            .unwrap();
                        return true;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("test server accept failed: {error}"),
                }
            }
            false
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            http_timeout: Duration::from_secs(1),
            ..ReferenceConfig::default()
        };
        let collector = ReferenceCollector::new(config).unwrap();
        let result = collector
            .get_json(&format!("http://{address}/market"), &[])
            .await;
        let retried = server.join().unwrap();

        assert!(retried, "collector did not retry the transient response");
        assert_eq!(result.unwrap(), json!({"ok": true}));
    }

    #[tokio::test]
    async fn concurrent_trade_retries_preserve_global_request_spacing() {
        use std::io::Read as _;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut accepted = 0;
            while accepted < 4 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut request = [0_u8; 2048];
                        let _ = stream.read(&mut request).unwrap();
                        accepted += 1;
                        let response = if accepted <= 2 {
                            b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".as_slice()
                        } else {
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}".as_slice()
                        };
                        stream.write_all(response).unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("test server accept failed: {error}"),
                }
            }
            accepted
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            http_timeout: Duration::from_secs(1),
            per_market_delay: Duration::from_millis(200),
            ..ReferenceConfig::default()
        };
        let collector = ReferenceCollector::new(config).unwrap();
        let url = format!("http://{address}/trades");
        let (left, right) = tokio::join!(
            collector.get_json_rate_limited(&url, &[]),
            collector.get_json_rate_limited(&url, &[])
        );
        let accepted = server.join().unwrap();
        let started_at = collector
            .trade_request_attempts_started_at
            .lock()
            .unwrap()
            .clone();

        assert_eq!(left.unwrap(), json!({"ok": true}));
        assert_eq!(right.unwrap(), json!({"ok": true}));
        assert_eq!(accepted, 4);
        assert_eq!(started_at.len(), 4);
        assert!(started_at
            .windows(2)
            .all(|times| { times[1].duration_since(times[0]) >= Duration::from_millis(150) }));
    }

    #[test]
    fn http_retry_policy_is_bounded_and_fail_closed() {
        let now = fixed_time("2015-10-21T07:27:59Z");
        assert!(retryable_http_status(
            reqwest::StatusCode::TOO_MANY_REQUESTS
        ));
        assert!(retryable_http_status(
            reqwest::StatusCode::SERVICE_UNAVAILABLE
        ));
        assert!(!retryable_http_status(reqwest::StatusCode::BAD_REQUEST));
        assert_eq!(
            http_retry_delay(None, 0, now),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            http_retry_delay(None, 1, now),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            http_retry_delay(Some("2"), 0, now),
            Some(Duration::from_secs(2))
        );
        assert_eq!(http_retry_delay(Some("60"), 0, now), None);
        assert_eq!(
            http_retry_delay(Some("Wed, 21 Oct 2015 07:28:00 GMT"), 0, now),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            http_retry_delay(Some("Wed, 21 Oct 2015 07:29:00 GMT"), 0, now),
            None
        );
        assert_eq!(http_retry_delay(Some("not-a-delay"), 0, now), None);
    }

    #[tokio::test]
    async fn unhonorable_retry_after_fails_without_an_early_retry() {
        use std::io::Read as _;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = Arc::clone(&attempts);
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(750);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut request = [0_u8; 2048];
                        let _ = stream.read(&mut request).unwrap();
                        server_attempts.fetch_add(1, Ordering::SeqCst);
                        stream
                            .write_all(
                                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                            )
                            .unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("test server accept failed: {error}"),
                }
            }
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            http_timeout: Duration::from_secs(1),
            ..ReferenceConfig::default()
        };
        let collector = ReferenceCollector::new(config).unwrap();
        let result = collector
            .get_json(&format!("http://{address}/market"), &[])
            .await;
        server.join().unwrap();

        assert!(result.is_err(), "unhonorable Retry-After must fail closed");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn exhausted_http_retries_still_fail_closed() {
        use std::io::Read as _;
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let server_attempts = Arc::clone(&attempts);
        let server_stop = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !server_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut request = [0_u8; 2048];
                        let _ = stream.read(&mut request).unwrap();
                        server_attempts.fetch_add(1, Ordering::SeqCst);
                        stream
                            .write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                            )
                            .unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("test server accept failed: {error}"),
                }
            }
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            http_timeout: Duration::from_secs(1),
            ..ReferenceConfig::default()
        };
        let collector = ReferenceCollector::new(config).unwrap();
        let result = collector
            .get_json(&format!("http://{address}/market"), &[])
            .await;
        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();

        assert!(result.is_err(), "exhausted retries must remain an error");
        assert_eq!(attempts.load(Ordering::SeqCst), HTTP_GET_ATTEMPTS);
    }

    #[test]
    fn targets_all_configured_symbols_and_only_five_or_fifteen_minute_markets() {
        let symbols = SYMBOL_ALIASES
            .iter()
            .map(|(symbol, _)| (*symbol).to_owned())
            .collect::<BTreeSet<_>>();
        for (symbol, aliases) in SYMBOL_ALIASES {
            let five = market(
                &format!("Will {} go up?", aliases[0]),
                "2026-07-15T00:00:00Z",
                "2026-07-15T00:05:00Z",
            );
            assert_eq!(target_market(&five, &symbols).unwrap().symbol, symbol);
            let fifteen = market(
                &format!("Will {} go up?", aliases[0]),
                "2026-07-15T00:00:00Z",
                "2026-07-15T00:15:00Z",
            );
            assert_eq!(target_market(&fifteen, &symbols).unwrap().window_secs, 900);
        }
        assert!(target_market(
            &market(
                "Will Bitcoin go up?",
                "2026-07-15T00:00:00Z",
                "2026-07-15T00:10:00Z",
            ),
            &symbols,
        )
        .is_none());
        let misleading = json!({
            "id": "market-2",
            "conditionId": "condition-2",
            "question": "Will Bitcoin go up?",
            "slug": "bitcoin-115ms-sample",
            "clobTokenIds": ["up", "down"],
        });
        assert!(target_market(&misleading, &symbols).is_none());
    }

    #[test]
    fn missing_target_symbols_reports_every_configured_gap() {
        let configured = ["BTCUSDT", "ETHUSDT", "SOLUSDT"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        let discovered = ["ETHUSDT"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            missing_symbols(&configured, &discovered),
            vec!["BTCUSDT", "SOLUSDT"]
        );
        assert!(missing_symbols(&configured, &configured).is_empty());
    }

    #[test]
    fn settlement_requires_closed_market_and_single_near_certain_winner() {
        let mut resolved = json!({
            "id": "market-1",
            "conditionId": "condition-1",
            "closed": true,
            "outcomes": ["Up", "Down"],
            "clobTokenIds": ["up-token", "down-token"],
            "outcomePrices": ["0.999", "0.001"],
        });
        let settlement = settlement_from_market(&resolved, "BTCUSDT", 300, "now")
            .unwrap()
            .unwrap();
        assert_eq!(settlement["winning_token_id"], "up-token");
        assert_eq!(settlement["resolved_up_won"], true);

        resolved["closed"] = json!(false);
        assert!(settlement_from_market(&resolved, "BTCUSDT", 300, "now")
            .unwrap()
            .is_none());
        resolved["closed"] = json!(true);
        resolved["outcomePrices"] = json!(["0.9989", "0.0011"]);
        assert!(settlement_from_market(&resolved, "BTCUSDT", 300, "now").is_err());
        resolved["outcomePrices"] = json!(["1", "1"]);
        assert!(settlement_from_market(&resolved, "BTCUSDT", 300, "now").is_err());
        resolved["outcomePrices"] = json!(["0.999", "0.5"]);
        assert!(settlement_from_market(&resolved, "BTCUSDT", 300, "now").is_err());
        resolved["outcomePrices"] = json!(["1", "0.001"]);
        assert!(settlement_from_market(&resolved, "BTCUSDT", 300, "now").is_err());
        resolved["outcomePrices"] = json!(["1", "0"]);
        resolved["outcomes"] = json!(["Maybe", "Never"]);
        assert!(settlement_from_market(&resolved, "BTCUSDT", 300, "now").is_err());
    }

    #[test]
    fn only_unresolved_markets_become_overdue() {
        let now = fixed_time("2026-07-15T02:00:00Z");
        let mut tracked = TrackedMarket {
            end_time: Some("2026-07-15T00:00:00Z".to_owned()),
            ..TrackedMarket::default()
        };
        assert!(settlement_is_overdue(&tracked, now, 3_600).unwrap());
        tracked.settled = true;
        assert!(!settlement_is_overdue(&tracked, now, 3_600).unwrap());
    }

    #[test]
    fn missing_or_invalid_market_end_time_is_a_completeness_error() {
        let now = fixed_time("2026-07-15T02:00:00Z");
        for end_time in [None, Some("not-a-time".to_owned())] {
            let tracked = TrackedMarket {
                end_time,
                settled: true,
                ..TrackedMarket::default()
            };
            let error = settlement_is_overdue(&tracked, now, 3_600).unwrap_err();
            assert!(error.downcast_ref::<DataCompletenessError>().is_some());
        }
    }

    #[test]
    fn gamma_cursor_pages_are_exhausted_or_fail_at_the_configured_cap() {
        let symbols = BTreeSet::from(["BTCUSDT".to_owned()]);
        let mut discovery = GammaLaneDiscovery::default();
        let cursor = append_gamma_page(
            &mut discovery,
            &json!({"markets": [{"id": "one"}], "next_cursor": "page-2"}),
            &symbols,
            2,
        )
        .unwrap();
        assert_eq!(cursor.as_deref(), Some("page-2"));
        assert!(append_gamma_page(
            &mut discovery,
            &json!({"markets": [{"id": "two"}], "next_cursor": ""}),
            &symbols,
            2,
        )
        .unwrap()
        .is_none());
        assert_eq!(discovery.seen, 2);
        assert!(discovery.targets.is_empty());

        let mut capped = GammaLaneDiscovery::default();
        let error = append_gamma_page(
            &mut capped,
            &json!({"markets": [{"id": "one"}], "next_cursor": "page-2"}),
            &symbols,
            1,
        )
        .unwrap_err();
        assert!(error.downcast_ref::<DataCompletenessError>().is_some());
    }

    #[test]
    fn gamma_discovery_drops_non_targets_after_validating_and_counting_them() {
        let symbols = BTreeSet::from(["BTCUSDT".to_owned()]);
        let target = market(
            "Will Bitcoin go up?",
            "2026-07-15T00:00:00Z",
            "2026-07-15T00:05:00Z",
        );
        let mut discovery = GammaDiscovery::default();

        let cursor = discovery
            .append_page(
                GammaLane::Open,
                &json!({
                    "markets": [{"id": "other"}, target],
                    "next_cursor": "page-2",
                }),
                &symbols,
                3,
            )
            .unwrap();
        assert_eq!(cursor.as_deref(), Some("page-2"));

        let error = discovery
            .append_page(
                GammaLane::Open,
                &json!({
                    "markets": [{"id": "another-other"}],
                    "next_cursor": "page-3",
                }),
                &symbols,
                3,
            )
            .unwrap_err();
        assert!(error.downcast_ref::<DataCompletenessError>().is_some());

        assert!(discovery
            .append_page(
                GammaLane::Closed,
                &json!({"markets": [{"id": "other"}, null]}),
                &symbols,
                3,
            )
            .is_err());

        let ids = discovery
            .into_markets()
            .into_iter()
            .map(|market| market["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["market-1"]);
    }

    #[test]
    fn open_and_closed_discovery_lanes_have_independent_caps() {
        let symbols = BTreeSet::from(["BTCUSDT".to_owned()]);
        let mut open = market(
            "Will Bitcoin go up?",
            "2026-07-15T00:00:00Z",
            "2026-07-15T00:05:00Z",
        );
        open["id"] = json!("open");
        let mut closed = open.clone();
        closed["id"] = json!("closed");
        let mut discovery = GammaDiscovery::default();
        assert!(discovery
            .append_page(
                GammaLane::Open,
                &json!({"markets": [open], "next_cursor": ""}),
                &symbols,
                1,
            )
            .unwrap()
            .is_none());
        assert!(discovery
            .append_page(
                GammaLane::Closed,
                &json!({"markets": [closed], "next_cursor": ""}),
                &symbols,
                1,
            )
            .unwrap()
            .is_none());

        let ids = discovery
            .into_markets()
            .into_iter()
            .map(|market| market["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["open", "closed"]);
    }

    #[test]
    fn settlement_discovery_capacity_covers_every_configured_five_and_fifteen_minute_market() {
        let default = ReferenceConfig::default();
        assert_eq!(default.max_markets, 10_000);
        assert_eq!(default.max_trade_polls_per_cycle, 112);
        assert_eq!(
            default.max_trade_polls_per_cycle,
            DEFAULT_MAX_TRADE_POLLS_PER_CYCLE
        );
        assert_eq!(
            default.max_concurrent_trade_polls,
            DEFAULT_MAX_CONCURRENT_TRADE_POLLS
        );
        assert_eq!(
            default.per_market_delay,
            Duration::from_millis(DEFAULT_TRADE_REQUEST_SPACING_MS)
        );
        default.validate().unwrap();

        let malformed_market_id = ReferenceConfig {
            market_ids: BTreeSet::from([" 2959141".to_owned()]),
            ..default.clone()
        };
        let error = malformed_market_id.validate().unwrap_err();
        assert!(error.to_string().contains("market IDs"));

        let excessive_requested_market_ids = ReferenceConfig {
            market_ids: BTreeSet::from(["market-1".to_owned(), "market-2".to_owned()]),
            max_markets: 1,
            ..default.clone()
        };
        let error = excessive_requested_market_ids.validate().unwrap_err();
        assert!(error.to_string().contains("requested market IDs"));

        let exact_capacity = ReferenceConfig {
            max_markets: 2_688,
            ..default.clone()
        };
        exact_capacity.validate().unwrap();

        let undersized = ReferenceConfig {
            max_markets: 2_687,
            ..default.clone()
        };
        let error = undersized.validate().unwrap_err();
        assert!(error.to_string().contains("max_markets"));

        let short_settlement_window = ReferenceConfig {
            settlement_lookback_secs: 86_399,
            ..default
        };
        let error = short_settlement_window.validate().unwrap_err();
        assert!(error.to_string().contains("settlement lookback"));

        let zero_trade_budget = ReferenceConfig {
            max_trade_polls_per_cycle: 0,
            ..ReferenceConfig::default()
        };
        assert!(zero_trade_budget.validate().is_err());

        let zero_concurrency = ReferenceConfig {
            max_concurrent_trade_polls: 0,
            ..ReferenceConfig::default()
        };
        assert!(zero_concurrency.validate().is_err());

        let concurrency_above_budget = ReferenceConfig {
            max_trade_polls_per_cycle: 3,
            max_concurrent_trade_polls: 4,
            ..ReferenceConfig::default()
        };
        assert!(concurrency_above_budget.validate().is_err());

        let concurrency_above_hard_limit = ReferenceConfig {
            max_concurrent_trade_polls: DEFAULT_MAX_CONCURRENT_TRADE_POLLS + 1,
            ..ReferenceConfig::default()
        };
        let error = concurrency_above_hard_limit.validate().unwrap_err();
        assert!(error.to_string().contains("hard limit"));

        let insufficient_request_spacing = ReferenceConfig {
            per_market_delay: MIN_TRADE_REQUEST_SPACING - Duration::from_millis(1),
            ..ReferenceConfig::default()
        };
        let error = insufficient_request_spacing.validate().unwrap_err();
        assert!(error.to_string().contains("request spacing"));
    }

    #[test]
    fn low_disk_probe_returns_typed_error_when_below_floor() {
        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            low_disk_floor_bytes: Some(u64::MAX),
            ..ReferenceConfig::default()
        };
        let collector = ReferenceCollector::new(config).unwrap();
        let error = collector.probe_disk().unwrap_err();
        assert!(
            error.downcast_ref::<LowDiskError>().is_some(),
            "low disk must surface as a typed LowDiskError: {error}"
        );
        assert!(error.to_string().contains("low disk"));
    }

    #[test]
    fn low_disk_probe_passes_when_floor_is_satisfied() {
        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            low_disk_floor_bytes: Some(1),
            ..ReferenceConfig::default()
        };
        let collector = ReferenceCollector::new(config).unwrap();
        let (floor, available) = collector.probe_disk().unwrap();
        assert_eq!(floor, 1);
        assert!(available >= 1);
    }

    #[test]
    fn reference_low_disk_floor_is_at_least_2_5x_the_largest_tape() {
        let temp = TestDir::new();
        fs::write(temp.path().join(ACTIVE_TAPE), b"0123456789").unwrap();
        fs::write(
            temp.path().join("market-updates.20260715T010000.ndjson"),
            b"012345678901234567890",
        )
        .unwrap();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            low_disk_floor_bytes: Some(1),
            ..ReferenceConfig::default()
        };
        // largest = 21 bytes -> 2.5x = 52.5 -> 52; floor must cover it.
        assert_eq!(reference_low_disk_floor_bytes(&config).unwrap(), 52);
    }

    #[test]
    fn trade_poll_plan_prioritizes_recent_markets_and_rotates_historical_backfill() {
        let old_success = fixed_time("2026-07-15T00:00:00Z");
        let new_success = fixed_time("2026-07-15T01:00:00Z");
        let candidates = vec![
            TradePollCandidate {
                market_id: "recent-never-polled".to_owned(),
                priority: true,
                last_success_at: None,
                end_time: Some(fixed_time("2026-07-15T02:00:00Z")),
            },
            TradePollCandidate {
                market_id: "recent-polled".to_owned(),
                priority: true,
                last_success_at: Some(new_success),
                end_time: Some(fixed_time("2026-07-15T02:05:00Z")),
            },
            TradePollCandidate {
                market_id: "historical-never-polled".to_owned(),
                priority: false,
                last_success_at: None,
                end_time: Some(fixed_time("2026-07-14T23:00:00Z")),
            },
            TradePollCandidate {
                market_id: "historical-oldest-success".to_owned(),
                priority: false,
                last_success_at: Some(old_success),
                end_time: Some(fixed_time("2026-07-14T23:05:00Z")),
            },
        ];

        let first = plan_trade_polls(candidates.clone(), 3);
        assert_eq!(first.eligible, 4);
        assert_eq!(first.priority, 2);
        assert_eq!(first.deferred, 1);
        assert_eq!(first.priority_deferred, 0);
        assert_eq!(
            first.selected,
            BTreeSet::from([
                "historical-never-polled".to_owned(),
                "recent-never-polled".to_owned(),
                "recent-polled".to_owned(),
            ])
        );

        let mut rotated = candidates;
        rotated
            .iter_mut()
            .find(|candidate| candidate.market_id == "historical-never-polled")
            .unwrap()
            .last_success_at = Some(new_success);
        let second = plan_trade_polls(rotated, 3);
        assert!(second.selected.contains("historical-oldest-success"));
        assert!(!second.selected.contains("historical-never-polled"));
    }

    #[test]
    fn trade_poll_plan_reports_priority_overflow_fail_closed() {
        let candidates = (0..3)
            .map(|index| TradePollCandidate {
                market_id: format!("recent-{index}"),
                priority: true,
                last_success_at: None,
                end_time: None,
            })
            .collect();
        let plan = plan_trade_polls(candidates, 2);
        assert_eq!(plan.priority_deferred, 1);
        assert_eq!(plan.deferred, 1);
    }

    fn priority_trade_poll_fixture() -> (
        BTreeMap<String, (Value, TargetMarket)>,
        CollectorState,
        DateTime<Utc>,
    ) {
        let end_time = fixed_time("2026-07-15T01:00:00Z");
        let settlement_seen_at = end_time + TimeDelta::seconds(60);
        let mut state = CollectorState::default();
        let targets = ["finalizing", "backfill"]
            .into_iter()
            .map(|market_id| {
                state.markets.insert(
                    market_id.to_owned(),
                    TrackedMarket {
                        settled: market_id == "finalizing",
                        settlement_seen_at: Some(iso_z(settlement_seen_at)),
                        last_trade_change_at: Some(iso_z(settlement_seen_at)),
                        last_trade_success_at: (market_id == "finalizing")
                            .then(|| iso_z(settlement_seen_at)),
                        end_time: Some(iso_z(end_time)),
                        ..TrackedMarket::default()
                    },
                );
                (
                    market_id.to_owned(),
                    (
                        json!({"conditionId": market_id, "endDate": iso_z(end_time)}),
                        TargetMarket {
                            symbol: "BTCUSDT".to_owned(),
                            window_secs: 300,
                        },
                    ),
                )
            })
            .collect();
        (targets, state, settlement_seen_at)
    }

    #[test]
    fn priority_trade_poll_keeps_settled_markets_until_three_stable_polls() {
        let (targets, mut state, settlement_seen_at) = priority_trade_poll_fixture();
        let config = ReferenceConfig::default();
        assert_eq!(config.trade_finalization_lag_secs, 1_800);
        assert_eq!(config.trade_finalization_stable_polls, 3);

        for (elapsed_secs, expected_stable_polls) in
            [(1_799, 0), (1_800, 1), (1_830, 2), (1_860, 3)]
        {
            let now = settlement_seen_at + TimeDelta::seconds(elapsed_secs);
            let plan = plan_trade_polls(
                trade_poll_candidates(
                    &targets,
                    &state,
                    now - TimeDelta::seconds(config.trade_finalization_lag_secs),
                ),
                1,
            );
            assert_eq!(plan.priority, 1);
            assert_eq!(plan.selected, BTreeSet::from(["finalizing".to_owned()]));
            let tracked = state.markets.get_mut("finalizing").unwrap();
            tracked.trade_complete = advance_trade_finalization(
                tracked,
                &TradeFinalizationObservation {
                    now,
                    retrieved_at: &iso_z(now),
                    settlement_available: true,
                    snapshot_changed: false,
                    truncated: false,
                    malformed: false,
                    was_settled: true,
                },
                TradeFinalizationPolicy {
                    lag_secs: config.trade_finalization_lag_secs,
                    stable_polls_required: config.trade_finalization_stable_polls,
                },
            );
            tracked.last_trade_success_at = Some(iso_z(now));
            assert_eq!(
                tracked.trade_finalization_stable_polls,
                expected_stable_polls
            );
            assert_eq!(tracked.trade_complete, expected_stable_polls == 3);
        }

        let now = settlement_seen_at + TimeDelta::seconds(1_890);
        let plan = plan_trade_polls(
            trade_poll_candidates(
                &targets,
                &state,
                now - TimeDelta::seconds(config.trade_finalization_lag_secs),
            ),
            1,
        );
        assert_eq!(plan.priority, 0);
        assert_eq!(plan.selected, BTreeSet::from(["backfill".to_owned()]));
    }

    #[test]
    fn priority_trade_poll_stays_priority_when_finalization_resets() {
        let config = ReferenceConfig::default();
        for (snapshot_changed, truncated, malformed, settlement_available) in [
            (true, false, false, true),
            (false, true, false, true),
            (false, false, true, true),
            (false, false, false, false),
        ] {
            let (targets, mut state, settlement_seen_at) = priority_trade_poll_fixture();
            let now = settlement_seen_at + TimeDelta::seconds(1_860);
            let tracked = state.markets.get_mut("finalizing").unwrap();
            tracked.trade_finalization_stable_polls = 2;
            assert!(!advance_trade_finalization(
                tracked,
                &TradeFinalizationObservation {
                    now,
                    retrieved_at: &iso_z(now),
                    settlement_available,
                    snapshot_changed,
                    truncated,
                    malformed,
                    was_settled: true,
                },
                TradeFinalizationPolicy {
                    lag_secs: config.trade_finalization_lag_secs,
                    stable_polls_required: config.trade_finalization_stable_polls,
                },
            ));
            assert_eq!(tracked.trade_finalization_stable_polls, 0);
            assert!(!tracked.trade_complete);

            // A late trade restarts the full lag before stable polls can count.
            let stable_start = if snapshot_changed {
                let before_lag = now + TimeDelta::seconds(1_799);
                assert!(!advance_trade_finalization(
                    tracked,
                    &TradeFinalizationObservation {
                        now: before_lag,
                        retrieved_at: &iso_z(before_lag),
                        settlement_available: true,
                        snapshot_changed: false,
                        truncated: false,
                        malformed: false,
                        was_settled: true,
                    },
                    TradeFinalizationPolicy {
                        lag_secs: config.trade_finalization_lag_secs,
                        stable_polls_required: config.trade_finalization_stable_polls,
                    },
                ));
                now + TimeDelta::seconds(config.trade_finalization_lag_secs)
            } else {
                now + TimeDelta::seconds(30)
            };
            for stable_poll in 1..=3 {
                let now = stable_start + TimeDelta::seconds((stable_poll - 1) * 30);
                let plan = plan_trade_polls(
                    trade_poll_candidates(
                        &targets,
                        &state,
                        now - TimeDelta::seconds(config.trade_finalization_lag_secs),
                    ),
                    1,
                );
                assert_eq!(plan.priority, 1);
                assert_eq!(plan.selected, BTreeSet::from(["finalizing".to_owned()]));
                let tracked = state.markets.get_mut("finalizing").unwrap();
                tracked.trade_complete = advance_trade_finalization(
                    tracked,
                    &TradeFinalizationObservation {
                        now,
                        retrieved_at: &iso_z(now),
                        settlement_available: true,
                        snapshot_changed: false,
                        truncated: false,
                        malformed: false,
                        was_settled: true,
                    },
                    TradeFinalizationPolicy {
                        lag_secs: config.trade_finalization_lag_secs,
                        stable_polls_required: config.trade_finalization_stable_polls,
                    },
                );
                tracked.last_trade_success_at = Some(iso_z(now));
                assert_eq!(tracked.trade_finalization_stable_polls, stable_poll as u64);
                assert_eq!(tracked.trade_complete, stable_poll == 3);
            }
        }
    }

    #[test]
    fn stale_market_detail_recovery_is_bounded_and_rotates_backlog() {
        let now = fixed_time("2026-07-17T05:00:00Z");
        let tracked = |end_time: &str| TrackedMarket {
            end_time: Some(end_time.to_owned()),
            ..TrackedMarket::default()
        };
        let mut markets = BTreeMap::from([
            ("oldest".to_owned(), tracked("2026-07-16T00:00:00Z")),
            ("middle".to_owned(), tracked("2026-07-16T01:00:00Z")),
            ("newest".to_owned(), tracked("2026-07-16T02:00:00Z")),
            (
                "complete".to_owned(),
                TrackedMarket {
                    settled: true,
                    trade_complete: true,
                    ..tracked("2026-07-16T03:00:00Z")
                },
            ),
            ("future".to_owned(), tracked("2026-07-17T06:00:00Z")),
        ]);
        let targets = BTreeSet::from(["current-target".to_owned()]);

        let first = plan_market_detail_fetches(&markets, &targets, now, 2);
        assert_eq!(first.eligible, 3);
        assert_eq!(first.priority, 3);
        assert_eq!(
            first.selected,
            BTreeSet::from(["middle".to_owned(), "newest".to_owned()])
        );

        for market_id in &first.selected {
            markets
                .get_mut(market_id)
                .unwrap()
                .last_market_detail_attempt_at = Some(iso_z(now));
        }
        let second = plan_market_detail_fetches(&markets, &targets, now, 2);
        assert!(second.selected.contains("oldest"));
    }

    #[test]
    fn settled_trade_incomplete_state_requires_authoritative_market_detail() {
        let now = fixed_time("2026-07-17T05:00:00Z");
        let tracked = TrackedMarket {
            condition_id: Some("condition-1".to_owned()),
            symbol: Some("BTCUSDT".to_owned()),
            market_window_secs: 300,
            end_time: Some("2026-07-16T00:05:00Z".to_owned()),
            settled: true,
            trade_complete: false,
            ..TrackedMarket::default()
        };
        let markets = BTreeMap::from([("settled".to_owned(), tracked)]);
        assert_eq!(
            plan_market_detail_fetches(&markets, &BTreeSet::new(), now, 8).selected,
            BTreeSet::from(["settled".to_owned()])
        );
    }

    #[test]
    fn missing_end_time_recovery_is_bounded_and_rotates_backlog() {
        let now = fixed_time("2026-07-17T05:00:00Z");
        let tracked = || TrackedMarket {
            settled: true,
            trade_complete: false,
            ..TrackedMarket::default()
        };
        let mut markets = BTreeMap::from([
            ("missing-a".to_owned(), tracked()),
            ("missing-b".to_owned(), tracked()),
            ("missing-c".to_owned(), tracked()),
        ]);

        let first = plan_market_detail_fetches(&markets, &BTreeSet::new(), now, 2);
        assert_eq!(first.eligible, 3);
        assert_eq!(first.priority, 3);
        assert_eq!(first.priority_deferred, 1);
        assert_eq!(
            first.selected,
            BTreeSet::from(["missing-a".to_owned(), "missing-b".to_owned()])
        );

        for market_id in &first.selected {
            markets
                .get_mut(market_id)
                .unwrap()
                .last_market_detail_attempt_at = Some(iso_z(now));
        }
        let second = plan_market_detail_fetches(&markets, &BTreeSet::new(), now, 2);
        assert!(second.selected.contains("missing-c"));
    }

    #[test]
    fn missing_end_time_recovery_includes_completed_and_current_markets() {
        let now = fixed_time("2026-07-17T05:00:00Z");
        let markets = BTreeMap::from([
            (
                "completed".to_owned(),
                TrackedMarket {
                    settled: true,
                    trade_complete: true,
                    ..TrackedMarket::default()
                },
            ),
            ("current".to_owned(), TrackedMarket::default()),
        ]);
        let targets = BTreeSet::from(["current".to_owned()]);

        let plan = plan_market_detail_fetches(&markets, &targets, now, 2);

        assert_eq!(plan.priority, 2);
        assert_eq!(
            plan.selected,
            BTreeSet::from(["completed".to_owned(), "current".to_owned()])
        );
    }

    #[test]
    fn recovered_market_detail_must_match_the_requested_target() {
        let symbols = BTreeSet::from(["BTCUSDT".to_owned()]);
        let valid = market(
            "Bitcoin Up or Down - 5 minutes",
            "2026-07-17T05:00:00Z",
            "2026-07-17T05:05:00Z",
        );
        let market_id = valid["id"].as_str().unwrap();
        assert!(recovered_target(market_id, &valid, &symbols).is_ok());
        assert!(recovered_target("wrong-market", &valid, &symbols).is_err());

        let unsupported = market(
            "Ethereum Up or Down - 5 minutes",
            "2026-07-17T05:00:00Z",
            "2026-07-17T05:05:00Z",
        );
        let unsupported_id = unsupported["id"].as_str().unwrap();
        assert!(recovered_target(unsupported_id, &unsupported, &symbols).is_err());
    }

    #[test]
    fn state_bounds_fail_closed_before_persisting_more_incomplete_work() {
        let mut state = CollectorState::default();
        state
            .markets
            .insert("market-1".to_owned(), TrackedMarket::default());
        state
            .markets
            .insert("market-2".to_owned(), TrackedMarket::default());
        assert!(validate_state_bounds(&state, 1).is_err());

        state.markets.pop_last();
        assert!(validate_state_bounds(&state, 1).is_ok());
    }

    #[test]
    fn retired_settled_markets_are_evicted_while_live_work_is_retained() {
        let now = fixed_time("2026-08-18T00:00:00Z");
        let retention_secs = DEFAULT_SETTLED_STATE_RETENTION_SECS;
        let tracked = |condition_id: &str, end_time: &str, settled: bool, trade_complete: bool| {
            TrackedMarket {
                condition_id: Some(condition_id.to_owned()),
                end_time: Some(end_time.to_owned()),
                settled,
                trade_complete,
                ..TrackedMarket::default()
            }
        };
        let mut state = CollectorState::default();
        // Older than the 48h retention horizon with no settlement_seen_at
        // (pre-migration state): evicted whether or not trade finalization
        // completed, matching the production first-aid prune.
        state.markets.insert(
            "settled-complete-old".to_owned(),
            tracked("cond-complete-old", "2026-08-15T00:00:00Z", true, true),
        );
        state.markets.insert(
            "settled-incomplete-old".to_owned(),
            tracked("cond-incomplete-old", "2026-08-15T00:00:00Z", true, false),
        );
        // Settled long before the horizon and never finalized: the zombie
        // shape that wedged production, evicted once the post-settlement
        // finalization window has fully elapsed.
        let mut zombie = tracked("cond-zombie", "2026-08-15T00:00:00Z", true, false);
        zombie.settlement_seen_at = Some("2026-08-15T01:00:00Z".to_owned());
        state.markets.insert("settled-zombie-old".to_owned(), zombie);
        // A disputed market that resolved days after its end_time: settlement
        // was only observed just now, so the full window remains for trade
        // finalization and the entry must not be evicted in the same cycle.
        let mut late = tracked("cond-late", "2026-08-15T00:00:00Z", true, false);
        late.settlement_seen_at = Some("2026-08-17T23:30:00Z".to_owned());
        state.markets.insert("settled-late-resolution".to_owned(), late);
        // Inside the horizon: retained for the finalization pipeline.
        state.markets.insert(
            "settled-complete-recent".to_owned(),
            tracked("cond-complete-recent", "2026-08-17T00:00:00Z", true, true),
        );
        state.markets.insert(
            "settled-incomplete-recent".to_owned(),
            tracked("cond-incomplete-recent", "2026-08-17T00:00:00Z", true, false),
        );
        // Unsettled markets are never evicted, however old.
        state.markets.insert(
            "unsettled-old".to_owned(),
            tracked("cond-unsettled-old", "2026-08-15T00:00:00Z", false, false),
        );
        // An unparseable end_time is retained rather than evicted on a guess.
        state.markets.insert(
            "settled-invalid-end-time".to_owned(),
            tracked("cond-invalid", "not-a-timestamp", true, true),
        );
        state
            .recovered_trade_ids
            .insert("cond-complete-old".to_owned(), BTreeSet::from(["t1".to_owned()]));
        state
            .recovered_trade_ids
            .insert("cond-unsettled-old".to_owned(), BTreeSet::from(["t2".to_owned()]));

        assert!(evict_retired_market_state(&mut state, now, retention_secs));
        let retained = state.markets.keys().cloned().collect::<BTreeSet<_>>();
        assert_eq!(
            retained,
            BTreeSet::from([
                "settled-complete-recent".to_owned(),
                "settled-incomplete-recent".to_owned(),
                "settled-late-resolution".to_owned(),
                "unsettled-old".to_owned(),
                "settled-invalid-end-time".to_owned(),
            ])
        );
        assert!(!state.recovered_trade_ids.contains_key("cond-complete-old"));
        assert!(state.recovered_trade_ids.contains_key("cond-unsettled-old"));
        // A second pass over the retained set changes nothing.
        assert!(!evict_retired_market_state(&mut state, now, retention_secs));
    }

    #[test]
    fn eviction_brings_organically_grown_state_back_under_the_market_limit() {
        let now = fixed_time("2026-08-18T00:00:00Z");
        let max_markets = 8;
        let mut state = CollectorState::default();
        // The incident shape: thousands of settled rows older than 48h plus a
        // small live set push the state past the fail-closed bound.
        for index in 0..max_markets {
            state.markets.insert(
                format!("settled-old-{index}"),
                TrackedMarket {
                    end_time: Some("2026-08-15T00:00:00Z".to_owned()),
                    settled: true,
                    trade_complete: true,
                    ..TrackedMarket::default()
                },
            );
        }
        state.markets.insert(
            "live-unsettled".to_owned(),
            TrackedMarket {
                end_time: Some("2026-08-18T01:00:00Z".to_owned()),
                ..TrackedMarket::default()
            },
        );
        assert!(validate_state_bounds(&state, max_markets).is_err());

        assert!(evict_retired_market_state(
            &mut state,
            now,
            DEFAULT_SETTLED_STATE_RETENTION_SECS
        ));
        assert!(validate_state_bounds(&state, max_markets).is_ok());
        assert!(state.markets.contains_key("live-unsettled"));
    }

    #[test]
    fn default_config_retains_settled_state_for_forty_eight_hours() {
        let default = ReferenceConfig::default();
        assert_eq!(default.settled_state_retention_secs, 172_800);
        let invalid = ReferenceConfig {
            settled_state_retention_secs: 0,
            ..ReferenceConfig::default()
        };
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn cycle_crossing_an_hour_requires_a_fresh_context_retry() {
        let started = fixed_time("2026-07-17T05:59:59Z");
        assert!(validate_cycle_hour(&hour_key(started), started).is_ok());
        assert!(
            validate_cycle_hour(&hour_key(started), fixed_time("2026-07-17T06:00:00Z")).is_err()
        );
    }

    #[test]
    fn stale_recovery_preserves_priority_trades_within_one_request_budget() {
        let now = fixed_time("2026-07-17T05:00:00Z");
        let tracked = |market_id: &str| {
            (
                market_id.to_owned(),
                TrackedMarket {
                    settled: false,
                    trade_complete: false,
                    end_time: Some("2026-07-16T00:00:00Z".to_owned()),
                    ..TrackedMarket::default()
                },
            )
        };
        let markets = BTreeMap::from([tracked("stale-a"), tracked("stale-b"), tracked("stale-c")]);
        let priority_trades_before_details = 2;
        let detail_budget = shared_market_detail_budget(4, 2, priority_trades_before_details);
        let detail_plan =
            plan_market_detail_fetches(&markets, &BTreeSet::new(), now, detail_budget);
        let trade_plan = plan_trade_polls(
            (0..priority_trades_before_details + detail_plan.selected.len())
                .map(|index| TradePollCandidate {
                    market_id: format!("trade-{index}"),
                    priority: true,
                    last_success_at: None,
                    end_time: None,
                })
                .collect(),
            remaining_trade_poll_budget(4, detail_plan.selected.len()),
        );

        assert_eq!(detail_budget, 1);
        assert_eq!(detail_plan.selected.len(), 1);
        assert_eq!(detail_plan.deferred, 2);
        assert_eq!(trade_plan.selected.len(), 3);
        assert_eq!(trade_plan.priority_deferred, 0);
        assert_eq!(detail_plan.selected.len() + trade_plan.selected.len(), 4);
        assert_eq!(shared_market_detail_budget(4, 2, 4), 0);
    }

    #[test]
    fn target_chunks_preserve_order_and_bound_retained_selected_results() {
        let target_ids = ["a", "b", "c", "d", "e", "f", "g", "h", "i"].map(str::to_owned);
        let selected = BTreeSet::from([
            "b".to_owned(),
            "c".to_owned(),
            "e".to_owned(),
            "g".to_owned(),
            "h".to_owned(),
        ]);
        let chunks = target_processing_chunks(target_ids.iter(), &selected, 2);
        assert_eq!(
            chunks
                .iter()
                .flatten()
                .map(|market_id| market_id.as_str())
                .collect::<Vec<_>>(),
            target_ids.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert!(chunks.iter().all(|chunk| {
            chunk
                .iter()
                .filter(|market_id| selected.contains(**market_id))
                .count()
                <= 2
        }));
        assert_eq!(
            chunks
                .iter()
                .map(|chunk| {
                    chunk
                        .iter()
                        .filter(|market_id| selected.contains(**market_id))
                        .count()
                })
                .collect::<Vec<_>>(),
            [2, 2, 1]
        );
    }

    #[test]
    fn closed_discovery_uses_the_24_hour_settlement_lookback() {
        let now = fixed_time("2026-07-15T02:00:00Z");
        let config = ReferenceConfig {
            market_lookback_secs: 7_200,
            settlement_lookback_secs: 86_400,
            ..ReferenceConfig::default()
        };
        let open_windows = gamma_discovery_windows(now, config.market_lookback_secs);
        let closed_windows = gamma_discovery_windows(now, config.settlement_lookback_secs);
        assert_eq!(open_windows.len(), 1);
        assert_eq!(open_windows[0].0, now - TimeDelta::seconds(7_200));
        assert_eq!(open_windows[0].1, now + TimeDelta::minutes(30));
        assert_eq!(closed_windows.len(), 5);
        assert_eq!(closed_windows[0].0, now - TimeDelta::seconds(86_400));
        for pair in closed_windows.windows(2) {
            assert_eq!(pair[0].1, pair[1].0, "chunks must be contiguous");
        }
        for (start, end) in &closed_windows {
            assert!(*end - *start <= TimeDelta::seconds(GAMMA_DISCOVERY_WINDOW_CHUNK_SECS));
        }
        assert_eq!(
            closed_windows.last().unwrap().1,
            now + TimeDelta::minutes(30)
        );
        let open = gamma_discovery_params(false, open_windows[0].0, open_windows[0].1)
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        let closed = gamma_discovery_params(true, closed_windows[0].0, closed_windows[0].1)
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        assert_eq!(open["closed"], "false");
        assert_eq!(closed["closed"], "true");
        assert_eq!(open["tag_id"], "21");
        assert_eq!(closed["tag_id"], "21");
        assert_eq!(open["related_tags"], "false");
        assert_eq!(closed["related_tags"], "false");
        assert_eq!(open["end_date_min"], "2026-07-15T00:00:00.000000Z");
        assert_eq!(closed["end_date_min"], "2026-07-14T02:00:00.000000Z");
    }

    #[tokio::test]
    async fn closed_discovery_500_retries_then_falls_back_without_the_crypto_tag() {
        let now = fixed_time("2026-07-15T02:00:00Z");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut requests = Vec::new();
            while requests.len() < 9 && Instant::now() < deadline {
                let (mut connection, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("test server accept failed: {error}"),
                };
                let path = read_http_request_path(&mut connection);
                let params = path
                    .split_once('?')
                    .map(|(_, query)| {
                        query
                            .split('&')
                            .map(|pair| {
                                let (key, value) = pair.split_once('=').unwrap();
                                (
                                    urlencoding::decode(key).unwrap().into_owned(),
                                    urlencoding::decode(value).unwrap().into_owned(),
                                )
                            })
                            .collect::<BTreeMap<_, _>>()
                    })
                    .unwrap();
                let request_index = requests.len();
                let body = match request_index {
                    0 => {
                        assert_eq!(params["closed"], "false");
                        assert_eq!(params["tag_id"], "21");
                        serde_json::to_vec(&json!({"markets": [], "next_cursor": ""})).unwrap()
                    }
                    1..=3 => {
                        assert_eq!(params["closed"], "true");
                        assert_eq!(params["tag_id"], "21");
                        assert_eq!(params["end_date_min"], "2026-07-14T02:00:00.000000Z");
                        assert_eq!(params["end_date_max"], "2026-07-14T08:00:00.000000Z");
                        requests.push(params);
                        connection
                            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nRetry-After: 0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                            .unwrap();
                        continue;
                    }
                    4 => {
                        assert_eq!(params["closed"], "true");
                        assert!(!params.contains_key("tag_id"));
                        assert_eq!(params["end_date_min"], "2026-07-14T02:00:00.000000Z");
                        assert_eq!(params["end_date_max"], "2026-07-14T08:00:00.000000Z");
                        serde_json::to_vec(&json!({
                            "markets": [
                                market(
                                    "Bitcoin Up or Down - 5 minutes",
                                    "2026-07-15T01:55:00Z",
                                    "2026-07-15T02:00:00Z",
                                ),
                                {
                                    "id": "sports-market",
                                    "conditionId": "sports-condition",
                                    "question": "Will a team win?",
                                    "startDate": "2026-07-15T01:55:00Z",
                                    "endDate": "2026-07-15T02:00:00Z",
                                    "clobTokenIds": ["yes", "no"],
                                },
                            ],
                            "next_cursor": "",
                        }))
                        .unwrap()
                    }
                    5..=8 => {
                        assert_eq!(params["closed"], "true");
                        assert_eq!(params["tag_id"], "21");
                        let (min, max) = match request_index {
                            5 => ("2026-07-14T08:00:00.000000Z", "2026-07-14T14:00:00.000000Z"),
                            6 => ("2026-07-14T14:00:00.000000Z", "2026-07-14T20:00:00.000000Z"),
                            7 => ("2026-07-14T20:00:00.000000Z", "2026-07-15T02:00:00.000000Z"),
                            _ => ("2026-07-15T02:00:00.000000Z", "2026-07-15T02:30:00.000000Z"),
                        };
                        assert_eq!(params["end_date_min"], min);
                        assert_eq!(params["end_date_max"], max);
                        serde_json::to_vec(&json!({"markets": [], "next_cursor": ""})).unwrap()
                    }
                    _ => unreachable!(),
                };
                requests.push(params);
                write!(
                    connection,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                connection.write_all(&body).unwrap();
            }
            requests
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            symbols: vec!["BTCUSDT".to_owned()],
            ..ReferenceConfig::default()
        };
        let mut collector = ReferenceCollector::new(config).unwrap();
        let base_url = format!("http://{address}");
        collector.endpoints = ReferenceEndpoints {
            gamma_markets: format!("{base_url}/markets/keyset"),
            gamma_market: format!("{base_url}/markets"),
            data_trades: format!("{base_url}/trades"),
        };

        let result = collector.discover_markets(now).await;
        let requests = server.join().unwrap();
        let markets =
            result.expect("a final closed-lane 500 must use the bounded untagged fallback");

        assert_eq!(requests.len(), 9);
        assert_eq!(
            markets.len(),
            1,
            "untagged fallback must retain target filtering"
        );
        assert_eq!(markets[0]["id"], "market-1");
    }

    #[tokio::test]
    async fn closed_discovery_chunks_the_window_and_dedupes_boundary_markets() {
        let now = fixed_time("2026-07-15T02:00:00Z");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut windows = Vec::new();
            let mut accepted = 0;
            while accepted < 6 && Instant::now() < deadline {
                let (mut connection, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("test server accept failed: {error}"),
                };
                accepted += 1;
                let path = read_http_request_path(&mut connection);
                let params = path
                    .split_once('?')
                    .map(|(_, query)| {
                        query
                            .split('&')
                            .map(|pair| {
                                let (key, value) = pair.split_once('=').unwrap();
                                (
                                    urlencoding::decode(key).unwrap().into_owned(),
                                    urlencoding::decode(value).unwrap().into_owned(),
                                )
                            })
                            .collect::<BTreeMap<_, _>>()
                    })
                    .unwrap();
                let body = if params["closed"] == "true" {
                    windows.push((
                        params["end_date_min"].clone(),
                        params["end_date_max"].clone(),
                    ));
                    let markets = match windows.len() {
                        // The same market ends exactly on the boundary shared by
                        // chunks 1 and 2, so both pages legitimately return it.
                        1 | 2 => vec![market(
                            "Bitcoin Up or Down - 5 minutes",
                            "2026-07-14T07:55:00Z",
                            "2026-07-14T08:00:00Z",
                        )],
                        _ => Vec::new(),
                    };
                    serde_json::to_vec(&json!({"markets": markets, "next_cursor": ""})).unwrap()
                } else {
                    assert_eq!(params["end_date_min"], "2026-07-15T00:00:00.000000Z");
                    assert_eq!(params["end_date_max"], "2026-07-15T02:30:00.000000Z");
                    serde_json::to_vec(&json!({"markets": [], "next_cursor": ""})).unwrap()
                };
                write!(
                    connection,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                connection.write_all(&body).unwrap();
            }
            windows
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            symbols: vec!["BTCUSDT".to_owned()],
            ..ReferenceConfig::default()
        };
        let mut collector = ReferenceCollector::new(config).unwrap();
        let base_url = format!("http://{address}");
        collector.endpoints = ReferenceEndpoints {
            gamma_markets: format!("{base_url}/markets/keyset"),
            gamma_market: format!("{base_url}/markets"),
            data_trades: format!("{base_url}/trades"),
        };

        let markets = collector.discover_markets(now).await.unwrap();
        let windows = server.join().unwrap();

        assert_eq!(
            windows
                .iter()
                .map(|(min, max)| (min.as_str(), max.as_str()))
                .collect::<Vec<_>>(),
            [
                ("2026-07-14T02:00:00.000000Z", "2026-07-14T08:00:00.000000Z"),
                ("2026-07-14T08:00:00.000000Z", "2026-07-14T14:00:00.000000Z"),
                ("2026-07-14T14:00:00.000000Z", "2026-07-14T20:00:00.000000Z"),
                ("2026-07-14T20:00:00.000000Z", "2026-07-15T02:00:00.000000Z"),
                ("2026-07-15T02:00:00.000000Z", "2026-07-15T02:30:00.000000Z"),
            ]
        );
        assert_eq!(markets.len(), 1, "boundary market must be deduped");
        assert_eq!(markets[0]["id"], "market-1");
    }

    #[tokio::test]
    async fn gamma_discovery_fails_closed_when_a_cursor_repeats_within_a_chunk() {
        let now = fixed_time("2026-07-15T02:00:00Z");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut accepted = 0;
            while accepted < 3 && Instant::now() < deadline {
                let (mut connection, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("test server accept failed: {error}"),
                };
                accepted += 1;
                let _ = read_http_request_path(&mut connection);
                let body = if accepted == 1 {
                    serde_json::to_vec(&json!({"markets": [], "next_cursor": ""})).unwrap()
                } else {
                    serde_json::to_vec(&json!({
                        "markets": [market(
                            "Bitcoin Up or Down - 5 minutes",
                            "2026-07-14T07:55:00Z",
                            "2026-07-14T08:00:00Z",
                        )],
                        "next_cursor": "cursor-1",
                    }))
                    .unwrap()
                };
                write!(
                    connection,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                connection.write_all(&body).unwrap();
            }
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            symbols: vec!["BTCUSDT".to_owned()],
            ..ReferenceConfig::default()
        };
        let mut collector = ReferenceCollector::new(config).unwrap();
        let base_url = format!("http://{address}");
        collector.endpoints = ReferenceEndpoints {
            gamma_markets: format!("{base_url}/markets/keyset"),
            gamma_market: format!("{base_url}/markets"),
            data_trades: format!("{base_url}/trades"),
        };

        let error = collector.discover_markets(now).await.unwrap_err();
        server.join().unwrap();

        assert!(
            format!("{error:#}").contains("Gamma keyset cursor repeated: cursor-1"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn closed_discovery_fails_closed_when_a_mid_lane_chunk_keeps_failing() {
        const RETRYABLE_500: &[u8] = b"HTTP/1.1 500 Internal Server Error\r\nRetry-After: 0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        const EMPTY_PAGE: &[u8] = br#"{"markets":[],"next_cursor":""}"#;

        let now = fixed_time("2026-07-15T02:00:00Z");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut accepted = 0;
            while accepted < 9 && Instant::now() < deadline {
                let (mut connection, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("test server accept failed: {error}"),
                };
                accepted += 1;
                let path = read_http_request_path(&mut connection);
                let chunk_three = path
                    .split_once('?')
                    .map(|(_, query)| {
                        query.split('&').any(|pair| {
                            pair.split_once('=').is_some_and(|(key, value)| {
                                key == "end_date_min"
                                    && urlencoding::decode(value).unwrap()
                                        == "2026-07-14T14:00:00.000000Z"
                            })
                        })
                    })
                    .unwrap_or(false);
                if chunk_three {
                    // The tagged request exhausts its retries, then the untagged
                    // fallback exhausts its own bounded retries too.
                    connection.write_all(RETRYABLE_500).unwrap();
                } else {
                    write!(
                        connection,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        EMPTY_PAGE.len()
                    )
                    .unwrap();
                    connection.write_all(EMPTY_PAGE).unwrap();
                }
            }
            accepted
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            symbols: vec!["BTCUSDT".to_owned()],
            ..ReferenceConfig::default()
        };
        let mut collector = ReferenceCollector::new(config).unwrap();
        let base_url = format!("http://{address}");
        collector.endpoints = ReferenceEndpoints {
            gamma_markets: format!("{base_url}/markets/keyset"),
            gamma_market: format!("{base_url}/markets"),
            data_trades: format!("{base_url}/trades"),
        };

        let result = collector.discover_markets(now).await;
        let accepted = server.join().unwrap();

        assert!(result.is_err(), "a failing mid-lane chunk must fail closed");
        assert_eq!(
            accepted, 9,
            "open + chunks 1-2 + chunk 3 tagged retries + untagged retries"
        );
    }

    #[tokio::test]
    async fn untagged_gamma_fallback_requires_a_closed_final_500() {
        const RETRYABLE_500: &[u8] = b"HTTP/1.1 500 Internal Server Error\r\nRetry-After: 0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        const BAD_REQUEST: &[u8] =
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        const EMPTY_PAGE: &[u8] = br#"{"markets":[],"next_cursor":""}"#;

        for (scenario, expected_requests) in [
            ("open_500", HTTP_GET_ATTEMPTS),
            ("closed_non_500", 2),
            ("failed_fallback", HTTP_GET_ATTEMPTS + 2),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let scenario = scenario.to_owned();
            let server_scenario = scenario.clone();
            let server = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut requests = Vec::new();
                while requests.len() < expected_requests && Instant::now() < deadline {
                    let (mut connection, _) = match listener.accept() {
                        Ok(accepted) => accepted,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(error) => panic!("test server accept failed: {error}"),
                    };
                    let request_index = requests.len();
                    requests.push(read_http_request_path(&mut connection));
                    match (server_scenario.as_str(), request_index) {
                        ("open_500", _) | ("failed_fallback", 1..=3) => {
                            connection.write_all(RETRYABLE_500).unwrap();
                        }
                        ("closed_non_500", 1) | ("failed_fallback", 4) => {
                            connection.write_all(BAD_REQUEST).unwrap();
                        }
                        ("closed_non_500", 0) | ("failed_fallback", 0) => {
                            write!(
                                connection,
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                EMPTY_PAGE.len()
                            )
                            .unwrap();
                            connection.write_all(EMPTY_PAGE).unwrap();
                        }
                        _ => unreachable!(),
                    }
                }
                let settle_deadline = Instant::now() + Duration::from_millis(200);
                while Instant::now() < settle_deadline {
                    match listener.accept() {
                        Ok((mut connection, _)) => {
                            requests.push(read_http_request_path(&mut connection));
                            write!(
                                connection,
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                EMPTY_PAGE.len()
                            )
                            .unwrap();
                            connection.write_all(EMPTY_PAGE).unwrap();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("test server accept failed: {error}"),
                    }
                }
                requests
            });

            let temp = TestDir::new();
            let config = ReferenceConfig {
                spool_dir: temp.path().to_owned(),
                symbols: vec!["BTCUSDT".to_owned()],
                ..ReferenceConfig::default()
            };
            let mut collector = ReferenceCollector::new(config).unwrap();
            let base_url = format!("http://{address}");
            collector.endpoints = ReferenceEndpoints {
                gamma_markets: format!("{base_url}/markets/keyset"),
                gamma_market: format!("{base_url}/markets"),
                data_trades: format!("{base_url}/trades"),
            };

            let result = collector
                .discover_markets(fixed_time("2026-07-15T02:00:00Z"))
                .await;
            let requests = server.join().unwrap();

            assert!(result.is_err(), "{scenario} must fail closed");
            assert_eq!(requests.len(), expected_requests, "{scenario}");
            match scenario.as_str() {
                "open_500" => {
                    assert!(requests.iter().all(|request| {
                        request.contains("closed=false") && request.contains("tag_id=21")
                    }));
                }
                "closed_non_500" => {
                    assert!(requests[0].contains("closed=false"));
                    assert!(requests.iter().all(|request| request.contains("tag_id=21")));
                }
                "failed_fallback" => {
                    assert!(requests[..4]
                        .iter()
                        .all(|request| request.contains("tag_id=21")));
                    assert!(!requests[4].contains("tag_id="));
                }
                _ => unreachable!(),
            }
        }
    }

    #[tokio::test]
    async fn requested_market_ids_bypass_broad_gamma_discovery() {
        use std::io::Read as _;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut requested = Vec::new();
            while requested.len() < 2 && Instant::now() < deadline {
                let (mut connection, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("test server accept failed: {error}"),
                };
                connection.set_nonblocking(false).unwrap();
                connection
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let mut chunk = [0_u8; 1_024];
                    let bytes = connection.read(&mut chunk).unwrap();
                    assert!(bytes > 0, "HTTP request ended before its headers");
                    request.extend_from_slice(&chunk[..bytes]);
                }
                let request = std::str::from_utf8(&request).unwrap();
                let request_line = request.lines().next().unwrap_or_default();
                let market_id = request_line
                    .strip_prefix("GET /markets/")
                    .and_then(|path| path.split_once(" HTTP/"))
                    .map(|(market_id, _)| market_id)
                    .expect("explicit market IDs must not request the Gamma keyset");
                requested.push(market_id.to_owned());
                let body = serde_json::to_vec(&json!({
                    "id": market_id,
                    "conditionId": format!("condition-{market_id}"),
                    "question": "Bitcoin Up or Down - 5 minutes",
                    "startDate": "2026-07-20T08:00:00Z",
                    "endDate": "2026-07-20T08:05:00Z",
                    "clobTokenIds": ["up-token", "down-token"],
                }))
                .unwrap();
                write!(
                    connection,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                connection.write_all(&body).unwrap();
                connection.flush().unwrap();
            }
            requested
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            symbols: vec!["BTCUSDT".to_owned()],
            market_ids: BTreeSet::from(["bounded-1".to_owned(), "bounded-2".to_owned()]),
            ..ReferenceConfig::default()
        };
        let mut collector = ReferenceCollector::new(config).unwrap();
        let base_url = format!("http://{address}");
        collector.endpoints = ReferenceEndpoints {
            gamma_markets: format!("{base_url}/markets/keyset"),
            gamma_market: format!("{base_url}/markets"),
            data_trades: format!("{base_url}/trades"),
        };

        let markets = collector
            .discover_markets(fixed_time("2026-07-20T09:00:00Z"))
            .await
            .unwrap();

        assert_eq!(
            markets
                .iter()
                .filter_map(|market| market.get("id").and_then(Value::as_str))
                .map(str::to_owned)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["bounded-1".to_owned(), "bounded-2".to_owned()])
        );
        assert_eq!(server.join().unwrap(), ["bounded-1", "bounded-2"]);
    }

    #[tokio::test]
    async fn requested_non_target_market_fails_before_completion() {
        use std::io::Read as _;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut chunk = [0_u8; 1_024];
                let bytes = connection.read(&mut chunk).unwrap();
                assert!(bytes > 0, "HTTP request ended before its headers");
                request.extend_from_slice(&chunk[..bytes]);
            }
            assert!(std::str::from_utf8(&request)
                .unwrap()
                .starts_with("GET /markets/unrelated-market HTTP/"));
            let body = serde_json::to_vec(&json!({
                "id": "unrelated-market",
                "conditionId": "unrelated-condition",
                "question": "Will it rain tomorrow?",
                "startDate": "2026-07-20T08:00:00Z",
                "endDate": "2026-07-20T08:05:00Z",
                "clobTokenIds": ["up-token", "down-token"],
            }))
            .unwrap();
            write!(
                connection,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            connection.write_all(&body).unwrap();
            connection.flush().unwrap();
        });

        let temp = TestDir::new();
        let config = ReferenceConfig {
            spool_dir: temp.path().to_owned(),
            symbols: vec!["BTCUSDT".to_owned()],
            market_ids: BTreeSet::from(["unrelated-market".to_owned()]),
            ..ReferenceConfig::default()
        };
        let mut collector = ReferenceCollector::new(config).unwrap();
        let base_url = format!("http://{address}");
        collector.endpoints = ReferenceEndpoints {
            gamma_markets: format!("{base_url}/markets/keyset"),
            gamma_market: format!("{base_url}/markets"),
            data_trades: format!("{base_url}/trades"),
        };

        let error = collector.collect_once().await.unwrap_err();

        assert!(error.to_string().contains("unrelated-market"));
        assert!(!fs::read_to_string(temp.path().join(ACTIVE_TAPE))
            .unwrap()
            .contains(TRADE_COMPLETION_KIND));
        server.join().unwrap();
    }

    #[test]
    fn requested_market_ids_fail_closed_when_discovery_is_incomplete() {
        let requested = BTreeSet::from(["2959141".to_owned(), "2959146".to_owned()]);
        let discovered = BTreeSet::from(["2959141".to_owned()]);

        let error = validate_requested_market_ids(&requested, &discovered)
            .expect_err("a requested market missing from Gamma discovery must fail");

        assert!(error.to_string().contains("2959146"));
    }

    #[test]
    fn market_allowlist_prunes_unrelated_recovered_state() {
        let mut state = CollectorState::default();
        state.markets.insert(
            "2959141".to_owned(),
            TrackedMarket {
                condition_id: Some("allowed-condition".to_owned()),
                ..TrackedMarket::default()
            },
        );
        state.markets.insert(
            "unrelated".to_owned(),
            TrackedMarket {
                condition_id: Some("unrelated-condition".to_owned()),
                ..TrackedMarket::default()
            },
        );
        state.recovered_trade_ids.insert(
            "allowed-condition".to_owned(),
            BTreeSet::from(["allowed-trade".to_owned()]),
        );
        state.recovered_trade_ids.insert(
            "unrelated-condition".to_owned(),
            BTreeSet::from(["unrelated-trade".to_owned()]),
        );

        assert!(retain_requested_market_state(
            &mut state,
            &BTreeSet::from(["2959141".to_owned()]),
        ));
        assert_eq!(state.markets.len(), 1);
        assert!(state.markets.contains_key("2959141"));
        assert_eq!(state.recovered_trade_ids.len(), 1);
        assert!(state.recovered_trade_ids.contains_key("allowed-condition"));
        assert!(!state
            .recovered_trade_ids
            .contains_key("unrelated-condition"));
    }
    #[cfg(unix)]
    #[test]
    fn collector_rejects_symlinked_or_noncanonical_spool_ancestors() {
        use std::os::unix::fs::symlink;

        let root = TestDir::new();
        let actual = root.path().join("actual");
        fs::create_dir(&actual).unwrap();
        let linked = root.path().join("linked");
        symlink(&actual, &linked).unwrap();
        for spool_dir in [
            linked.join("spool"),
            actual.join("child").join("..").join("child"),
        ] {
            let config = ReferenceConfig {
                spool_dir,
                symbols: vec!["BTCUSDT".to_owned()],
                ..ReferenceConfig::default()
            };
            assert!(ReferenceCollector::new(config)
                .err()
                .expect("indirect spool must fail")
                .to_string()
                .contains("spool"));
        }
    }

    #[test]
    fn gamma_and_trade_pages_reject_schema_loss() {
        let symbols = BTreeSet::from(["BTCUSDT".to_owned()]);
        let mut discovery = GammaLaneDiscovery::default();
        assert!(append_gamma_page(
            &mut discovery,
            &json!({"markets": [{"id": "one"}, null]}),
            &symbols,
            10,
        )
        .is_err());

        let (objects, rejected) = object_rows(vec![json!({"id": "trade"}), Value::Null]);
        assert_eq!(objects.len(), 1);
        assert_eq!(rejected, 1);
    }

    #[test]
    fn unchanged_metadata_is_reseeded_for_a_new_hour() {
        let market = market(
            "Will Bitcoin go up?",
            "2026-07-15T00:00:00Z",
            "2026-07-15T00:05:00Z",
        );
        let target = TargetMarket {
            symbol: "BTCUSDT".to_owned(),
            window_secs: 300,
        };
        let mut tracked = TrackedMarket::default();
        assert!(
            market_metadata_update("market-1", &market, &target, "first", false, &mut tracked,)
                .unwrap()
                .is_some()
        );
        assert!(market_metadata_update(
            "market-1",
            &market,
            &target,
            "same-hour",
            false,
            &mut tracked,
        )
        .unwrap()
        .is_none());
        assert!(market_metadata_update(
            "market-1",
            &market,
            &target,
            "next-hour",
            true,
            &mut tracked,
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn trade_id_matches_v2_golden_vector() {
        let mut trade = valid_trade(1_784_084_995);
        trade["condition_id"] = json!("0xcondition");
        assert_eq!(
            stable_trade_id(&trade),
            "6a476c3be58fcb8d789224feba3e079f372bc933e838cd0dbb76435d4fad9cbe"
        );
    }

    #[test]
    fn trade_rows_are_validated_and_preserve_raw_payload() {
        let now = fixed_time("2026-07-15T01:00:00Z");
        let mut malformed = valid_trade(now.timestamp());
        malformed["price"] = json!("1.01");
        let mut formerly_colliding = valid_trade(now.timestamp());
        formerly_colliding["proxy_wallet"] = json!("0xother");
        formerly_colliding["size"] = json!("11");
        formerly_colliding["price"] = json!("0.79");
        let (snapshot, reasons) = parse_trade_snapshot(
            "condition-1",
            vec![
                valid_trade(now.timestamp()),
                valid_trade(now.timestamp()),
                formerly_colliding,
                malformed,
            ],
        );
        let updates = trade_updates(
            &CollectorState::default(),
            &TradeMarketMeta {
                market_id: "market-1",
                condition_id: "condition-1",
                symbol: "BTCUSDT",
                market_window_secs: 300,
            },
            &snapshot,
            now,
        );
        assert_eq!(updates.len(), 2);
        assert_ne!(updates[0]["record_id"], updates[1]["record_id"]);
        assert_eq!(reasons.get("invalid_price"), Some(&1));
        assert_eq!(updates[0]["record_id_version"], TRADE_ID_VERSION);
        assert_eq!(updates[0]["trade"], valid_trade(now.timestamp()));
    }

    #[test]
    fn trade_rows_are_retained_without_a_time_cutoff_until_completion() {
        let now = fixed_time("2026-07-15T12:00:00Z");
        let (snapshot, malformed) = parse_trade_snapshot(
            "condition-1",
            vec![
                valid_trade((now - TimeDelta::hours(3)).timestamp()),
                valid_trade((now - TimeDelta::hours(25)).timestamp()),
            ],
        );

        assert!(malformed.is_empty());
        assert_eq!(snapshot.count(), 2);
    }

    #[test]
    fn stable_full_snapshot_emits_once_and_completion_binds_snapshot_identity() {
        let now = fixed_time("2026-07-15T02:00:00Z");
        let mut second_trade = valid_trade(now.timestamp());
        second_trade["proxy_wallet"] = json!("0xother");
        let (snapshot, malformed) = parse_trade_snapshot(
            "condition-1",
            vec![valid_trade(now.timestamp()), second_trade],
        );
        assert!(malformed.is_empty());

        let mut tracked = TrackedMarket::default();
        assert!(!advance_trade_finalization(
            &mut tracked,
            &TradeFinalizationObservation {
                now,
                retrieved_at: &iso_z(now),
                settlement_available: true,
                snapshot_changed: true,
                truncated: false,
                malformed: false,
                was_settled: true,
            },
            TradeFinalizationPolicy {
                lag_secs: 0,
                stable_polls_required: 2,
            },
        ));
        assert!(!advance_trade_finalization(
            &mut tracked,
            &TradeFinalizationObservation {
                now,
                retrieved_at: &iso_z(now),
                settlement_available: true,
                snapshot_changed: false,
                truncated: false,
                malformed: false,
                was_settled: true,
            },
            TradeFinalizationPolicy {
                lag_secs: 0,
                stable_polls_required: 2,
            },
        ));
        assert!(advance_trade_finalization(
            &mut tracked,
            &TradeFinalizationObservation {
                now,
                retrieved_at: &iso_z(now),
                settlement_available: true,
                snapshot_changed: false,
                truncated: false,
                malformed: false,
                was_settled: true,
            },
            TradeFinalizationPolicy {
                lag_secs: 0,
                stable_polls_required: 2,
            },
        ));

        let mut state = CollectorState::default();
        let first_batch = trade_updates(
            &state,
            &TradeMarketMeta {
                market_id: "market-1",
                condition_id: "condition-1",
                symbol: "BTCUSDT",
                market_window_secs: 300,
            },
            &snapshot,
            now,
        );
        assert_eq!(first_batch.len(), snapshot.count());
        state
            .recovered_trade_ids
            .insert("condition-1".to_owned(), snapshot.record_ids.clone());
        assert!(trade_updates(
            &state,
            &TradeMarketMeta {
                market_id: "market-1",
                condition_id: "condition-1",
                symbol: "BTCUSDT",
                market_window_secs: 300,
            },
            &snapshot,
            now,
        )
        .is_empty());
        state.recovered_trade_ids.remove("condition-1");

        let completion = trade_completion_update(
            &TradeMarketMeta {
                market_id: "market-1",
                condition_id: "condition-1",
                symbol: "BTCUSDT",
                market_window_secs: 300,
            },
            &snapshot,
            None,
            now,
            TradeFinalizationPolicy {
                lag_secs: 0,
                stable_polls_required: 2,
            },
        );
        assert_eq!(completion["trade_count"], snapshot.count());
        assert_eq!(completion["trade_record_ids_sha256"], snapshot.ids_sha256);
    }

    #[test]
    fn finalization_requires_lag_and_consecutive_stable_post_settlement_polls() {
        let now = fixed_time("2026-07-15T02:00:00Z");
        let mut tracked = TrackedMarket {
            settlement_seen_at: Some("2026-07-15T01:00:00Z".to_owned()),
            ..TrackedMarket::default()
        };
        assert!(!advance_trade_finalization(
            &mut tracked,
            &TradeFinalizationObservation {
                now,
                retrieved_at: &iso_z(now),
                settlement_available: true,
                snapshot_changed: false,
                truncated: false,
                malformed: false,
                was_settled: true,
            },
            TradeFinalizationPolicy {
                lag_secs: 1_800,
                stable_polls_required: 2,
            },
        ));
        assert!(advance_trade_finalization(
            &mut tracked,
            &TradeFinalizationObservation {
                now,
                retrieved_at: &iso_z(now),
                settlement_available: true,
                snapshot_changed: false,
                truncated: false,
                malformed: false,
                was_settled: true,
            },
            TradeFinalizationPolicy {
                lag_secs: 1_800,
                stable_polls_required: 2,
            },
        ));
        assert!(!advance_trade_finalization(
            &mut tracked,
            &TradeFinalizationObservation {
                now,
                retrieved_at: &iso_z(now),
                settlement_available: true,
                snapshot_changed: true,
                truncated: false,
                malformed: false,
                was_settled: true,
            },
            TradeFinalizationPolicy {
                lag_secs: 1_800,
                stable_polls_required: 2,
            },
        ));
        assert_eq!(tracked.trade_finalization_stable_polls, 0);
    }

    #[test]
    fn finalization_tracks_late_trade_change_without_settlement_data() {
        let now = fixed_time("2026-07-15T02:00:00Z");
        let mut tracked = TrackedMarket {
            settlement_seen_at: Some("2026-07-15T01:00:00Z".to_owned()),
            last_trade_change_at: Some("2026-07-15T01:00:00Z".to_owned()),
            settled: true,
            ..TrackedMarket::default()
        };
        assert!(!advance_trade_finalization(
            &mut tracked,
            &TradeFinalizationObservation {
                now,
                retrieved_at: &iso_z(now),
                settlement_available: false,
                snapshot_changed: true,
                truncated: false,
                malformed: false,
                was_settled: true,
            },
            TradeFinalizationPolicy {
                lag_secs: 0,
                stable_polls_required: 1,
            },
        ));
        assert_eq!(
            tracked.last_trade_change_at.as_deref(),
            Some(iso_z(now).as_str())
        );
        assert_eq!(tracked.trade_finalization_stable_polls, 0);
    }

    #[test]
    fn trade_completion_binds_sorted_record_ids_and_recovers_final_state() {
        let now = fixed_time("2026-07-15T02:00:00Z");
        let snapshot = TradeSnapshot {
            trades: Vec::new(),
            record_ids: BTreeSet::from(["trade-a".to_owned(), "trade-b".to_owned()]),
            ids_sha256: trade_record_ids_sha256(["trade-a", "trade-b"]),
        };
        let completion = trade_completion_update(
            &TradeMarketMeta {
                market_id: "market-1",
                condition_id: "condition-1",
                symbol: "BTCUSDT",
                market_window_secs: 300,
            },
            &snapshot,
            None,
            now,
            TradeFinalizationPolicy {
                lag_secs: 60,
                stable_polls_required: 2,
            },
        );
        assert_eq!(completion["kind"], TRADE_COMPLETION_KIND);
        assert_eq!(completion["trade_count"], 2);
        assert_eq!(
            completion["trade_record_ids_sha256"],
            trade_record_ids_sha256(["trade-a", "trade-b"])
        );
        let recovered_ids = BTreeSet::from(["trade-a".to_owned(), "trade-c".to_owned()]);
        let recovered_completion = trade_completion_update(
            &TradeMarketMeta {
                market_id: "market-1",
                condition_id: "condition-1",
                symbol: "BTCUSDT",
                market_window_secs: 300,
            },
            &snapshot,
            Some(&recovered_ids),
            now,
            TradeFinalizationPolicy {
                lag_secs: 60,
                stable_polls_required: 2,
            },
        );
        assert_eq!(recovered_completion["trade_count"], 3);
        assert_eq!(
            recovered_completion["trade_record_ids_sha256"],
            trade_record_ids_sha256(["trade-a", "trade-b", "trade-c"])
        );
        let row = json!({"update": completion});
        let trade_row = json!({"update": valid_trade_update(now, now.timestamp())});
        let mut recovered = CollectorState::default();
        let mut recovered_total = 0;
        recover_state_from_tape_row(&mut recovered, &trade_row, 1, &mut recovered_total).unwrap();
        assert_eq!(recovered_total, 1);
        recover_state_from_tape_row(&mut recovered, &row, 1, &mut recovered_total).unwrap();
        assert_eq!(recovered_total, 0);
        let tracked = &recovered.markets["market-1"];
        assert!(tracked.settled);
        assert!(tracked.trade_complete);
    }

    #[test]
    fn tape_recovery_truncates_incomplete_tail_and_continues_sequence() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        {
            let mut writer = TapeWriter::new(root.path()).unwrap();
            writer
                .write_updates(&[json!({"kind": "first"}), json!({"kind": "second"})], now)
                .unwrap();
        }
        OpenOptions::new()
            .append(true)
            .open(root.path().join(ACTIVE_TAPE))
            .unwrap()
            .write_all(b"{incomplete")
            .unwrap();
        {
            let mut writer = TapeWriter::new(root.path()).unwrap();
            assert_eq!(writer.sequence, 2);
            writer
                .write_updates(&[json!({"kind": "third"})], now)
                .unwrap();
        }
        let rows = BufReader::new(File::open(root.path().join(ACTIVE_TAPE)).unwrap())
            .lines()
            .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2]["sequence"], 2);
    }

    #[test]
    fn deferred_hour_rotation_runs_after_recovery_completes() {
        let root = TestDir::new();
        let first_hour = fixed_time("2026-07-15T01:00:00Z");
        let second_hour = fixed_time("2026-07-15T02:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[json!({"kind": "first"})], first_hour)
            .unwrap();
        writer.recovery_pending = true;
        writer
            .write_updates(&[json!({"kind": "second"})], second_hour)
            .unwrap();
        assert!(rotated_tapes(root.path()).is_empty());
        assert_eq!(writer.hour.as_deref(), Some(hour_key(first_hour).as_str()));

        writer.recovery_pending = false;
        writer
            .write_updates(&[json!({"kind": "third"})], second_hour)
            .unwrap();
        assert_eq!(rotated_tapes(root.path()).len(), 1);
        assert_eq!(writer.sequence, 1);
    }

    #[test]
    fn finalizer_refuses_incomplete_recovered_trade_conditions() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        {
            let mut writer = TapeWriter::new(root.path()).unwrap();
            writer
                .write_updates(&[valid_trade_update(now, now.timestamp())], now)
                .unwrap();
        }
        let before = fs::read(root.path().join(ACTIVE_TAPE)).unwrap();
        let error = finalize_reference_tape_at(root.path(), now + TimeDelta::seconds(1))
            .unwrap_err()
            .to_string();
        assert!(error.contains("incomplete recovered trade conditions"));
        assert_eq!(fs::read(root.path().join(ACTIVE_TAPE)).unwrap(), before);
        assert!(rotated_tapes(root.path()).is_empty());
    }

    #[test]
    fn rotation_publishes_new_active_tape_starting_at_zero() {
        let root = TestDir::new();
        let first = fixed_time("2026-07-15T01:59:59Z");
        let second = fixed_time("2026-07-15T02:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[json!({"kind": "first"})], first)
            .unwrap();
        assert!(!writer.needs_hour_context(first));
        assert!(writer.needs_hour_context(second));
        writer
            .write_updates(&[json!({"kind": "second"})], second)
            .unwrap();
        assert!(!writer.needs_hour_context(second));
        writer.close().unwrap();
        let active: Value =
            serde_json::from_str(&fs::read_to_string(root.path().join(ACTIVE_TAPE)).unwrap())
                .unwrap();
        assert_eq!(active["sequence"], 0);
        let rotated = fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.as_ref() != ACTIVE_TAPE
                    && name.starts_with("market-updates.")
                    && name.ends_with(".ndjson")
            })
            .count();
        assert_eq!(rotated, 1);
    }

    fn rotated_tapes(root: &Path) -> Vec<PathBuf> {
        let mut paths = fs::read_dir(root)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.as_ref() != ACTIVE_TAPE
                    && name.starts_with("market-updates.")
                    && name.ends_with(".ndjson")
            })
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    fn first_sequence(path: &Path) -> u64 {
        let first = fs::read_to_string(path)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_owned();
        serde_json::from_str::<Value>(&first).unwrap()["sequence"]
            .as_u64()
            .unwrap()
    }

    #[test]
    fn size_cap_rotates_an_oversized_active_tape_within_the_same_second() {
        let root = TestDir::new();
        let first = fixed_time("2026-07-15T01:00:00.000000Z");
        let second = fixed_time("2026-07-15T01:00:00.100000Z");
        let third = fixed_time("2026-07-15T01:00:00.200000Z");
        let payload = "x".repeat(MIN_TAPE_MAX_BYTES as usize);
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer.tape_max_bytes = MIN_TAPE_MAX_BYTES;
        writer
            .write_updates(&[json!({"kind": "first", "payload": payload})], first)
            .unwrap();
        assert!(!writer.needs_hour_context(second));
        writer
            .write_updates(&[json!({"kind": "second", "payload": payload})], second)
            .unwrap();
        assert!(!writer.needs_hour_context(third));
        writer
            .write_updates(&[json!({"kind": "third"})], third)
            .unwrap();
        writer.close().unwrap();

        // Both rotations landed inside one second, so the microsecond
        // timestamp names must stay unique and upload-discoverable.
        let rotated = rotated_tapes(root.path());
        assert_eq!(rotated.len(), 2);
        let discovered = crate::polymarket_upload::discover_rotated_tapes(root.path()).unwrap();
        assert!(rotated.iter().all(|path| discovered.contains(path)));
        // Every closed tape starts at sequence 0 for the upload-side scan.
        assert!(rotated.iter().all(|path| first_sequence(path) == 0));
        let active: Value =
            serde_json::from_str(&fs::read_to_string(root.path().join(ACTIVE_TAPE)).unwrap())
                .unwrap();
        assert_eq!(active["sequence"], 0);
        assert_eq!(active["update"]["kind"], "third");
    }

    #[test]
    fn size_cap_rotates_mid_batch_without_losing_or_duplicating_records() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let payload = "x".repeat(600_000);
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer.tape_max_bytes = MIN_TAPE_MAX_BYTES;
        // One batch crosses the cap on its second record: the first record
        // stays on the old tape, the rest land on the fresh tape in order.
        writer
            .write_updates(
                &[
                    json!({"kind": "first", "payload": payload}),
                    json!({"kind": "second", "payload": payload}),
                    json!({"kind": "third"}),
                ],
                now,
            )
            .unwrap();
        assert!(!writer.needs_hour_context(now));
        writer.close().unwrap();

        let rotated = rotated_tapes(root.path());
        assert_eq!(rotated.len(), 1);
        let first_tape = fs::read_to_string(&rotated[0]).unwrap();
        let first_rows = first_tape.lines().collect::<Vec<_>>();
        assert_eq!(first_rows.len(), 1);
        let first_row: Value = serde_json::from_str(first_rows[0]).unwrap();
        assert_eq!(first_row["sequence"], 0);
        assert_eq!(first_row["update"]["kind"], "first");

        let active = fs::read_to_string(root.path().join(ACTIVE_TAPE)).unwrap();
        let active_rows = active
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(active_rows.len(), 2);
        assert_eq!(active_rows[0]["sequence"], 0);
        assert_eq!(active_rows[0]["update"]["kind"], "second");
        assert_eq!(active_rows[1]["sequence"], 1);
        assert_eq!(active_rows[1]["update"]["kind"], "third");
    }

    #[test]
    fn size_cap_carries_pending_recovered_trades_into_the_fresh_segment() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let trade = valid_trade_update(now, now.timestamp());
        let record_id = trade["record_id"].as_str().unwrap().to_owned();
        let payload = "x".repeat(MIN_TAPE_MAX_BYTES as usize);
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer.tape_max_bytes = MIN_TAPE_MAX_BYTES;
        writer.write_updates(std::slice::from_ref(&trade), now).unwrap();
        // Simulate crash-recovered pending trades, then cross the cap: the
        // writer must rotate and carry instead of deadlocking on the cap.
        writer.recovery_pending = true;
        writer
            .write_updates(&[json!({"kind": "second", "payload": payload})], now)
            .unwrap();
        writer.close().unwrap();

        // The old segment keeps the original trade row untouched.
        let rotated = rotated_tapes(root.path());
        assert_eq!(rotated.len(), 1);
        let rotated_rows = fs::read_to_string(&rotated[0])
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rotated_rows.len(), 1);
        assert_eq!(rotated_rows[0]["sequence"], 0);
        assert_eq!(rotated_rows[0]["update"], trade);

        // The fresh segment restates the pending trade first (original
        // payload and recorded_at, fresh sequence), then the current record.
        let active_rows = fs::read_to_string(root.path().join(ACTIVE_TAPE))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(active_rows.len(), 2);
        assert_eq!(active_rows[0]["sequence"], 0);
        assert_eq!(active_rows[0]["update"], trade);
        assert_eq!(active_rows[0]["update"]["record_id"], record_id.as_str());
        assert_eq!(
            active_rows[0]["recorded_at"],
            rotated_rows[0]["recorded_at"]
        );
        assert_eq!(active_rows[1]["sequence"], 1);
        assert_eq!(active_rows[1]["update"]["kind"], "second");
    }

    #[test]
    fn size_cap_carry_preserves_recovered_trade_ids_across_restart() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let trade = valid_trade_update(now, now.timestamp());
        let record_id = trade["record_id"].as_str().unwrap().to_owned();
        let payload = "x".repeat(MIN_TAPE_MAX_BYTES as usize);
        {
            let mut writer = TapeWriter::new(root.path()).unwrap();
            writer.tape_max_bytes = MIN_TAPE_MAX_BYTES;
            writer.write_updates(&[trade], now).unwrap();
            writer.recovery_pending = true;
            writer
                .write_updates(&[json!({"kind": "second", "payload": payload})], now)
                .unwrap();
            writer.close().unwrap();
        }

        // Restart: recovery rebuilds the same pending set from the carried
        // rows, with no duplicate-ID false positive.
        let mut state = CollectorState::default();
        let mut recovered_total = 0;
        let writer = TapeWriter::new_with_recovery(root.path(), |row| {
            recover_state_from_tape_row(&mut state, row, 1024, &mut recovered_total)
        })
        .unwrap();
        assert_eq!(writer.sequence, 2);
        assert_eq!(recovered_total, 1);
        assert_eq!(state.recovered_trade_ids.len(), 1);
        assert_eq!(
            state.recovered_trade_ids["condition-1"],
            BTreeSet::from([record_id])
        );
    }

    #[test]
    fn carry_rotation_publishes_carried_rows_atomically_with_the_new_tape() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let trade = valid_trade_update(now, now.timestamp());
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(std::slice::from_ref(&trade), now)
            .unwrap();
        writer.recovery_pending = true;

        // Spy on the staged tape at publication time: the carried rows must
        // already be inside it before the rename makes it the active tape,
        // so a crash can never expose an empty or partial replacement.
        let mut staged_rows = Vec::new();
        writer
            .rotate_with_pending_carry_and_rename(now, |source, target| {
                if source
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with('.')
                {
                    staged_rows = fs::read_to_string(source)
                        .unwrap()
                        .lines()
                        .map(|line| serde_json::from_str::<Value>(line).unwrap())
                        .collect::<Vec<_>>();
                }
                rename_noreplace(source, target)
            })
            .unwrap();

        assert_eq!(staged_rows.len(), 1);
        assert_eq!(staged_rows[0]["sequence"], 0);
        assert_eq!(staged_rows[0]["update"], trade);
    }

    #[test]
    fn failed_carry_rotation_leaves_the_active_tape_and_writer_state_coherent() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let trade = valid_trade_update(now, now.timestamp());
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(std::slice::from_ref(&trade), now)
            .unwrap();
        writer.recovery_pending = true;
        let active_before = fs::read(root.path().join(ACTIVE_TAPE)).unwrap();
        let sequence_before = writer.sequence;
        let tape_bytes_before = writer.tape_bytes;

        // Fail the first rename (active -> rotated): the batch-level rollback
        // anchors still describe this active tape, so they must stay valid.
        let error = writer
            .rotate_with_pending_carry_and_rename(now, |source, target| {
                if source
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with('.')
                {
                    rename_noreplace(source, target)
                } else {
                    bail!("injected carry publish failure");
                }
            })
            .unwrap_err();

        assert!(error.to_string().contains("injected carry publish failure"));
        assert_eq!(
            fs::read(root.path().join(ACTIVE_TAPE)).unwrap(),
            active_before
        );
        assert_eq!(writer.sequence, sequence_before);
        assert_eq!(writer.tape_bytes, tape_bytes_before);
        assert!(writer.file.is_some(), "rollback must reopen the active tape");
        assert!(rotated_tapes(root.path()).is_empty());
        assert!(!fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| entry.file_name().to_string_lossy().ends_with(".rotate")));
    }

    #[test]
    fn repeated_carry_rotations_in_one_batch_get_unique_segment_names() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let trade = valid_trade_update(now, now.timestamp());
        let payload = "x".repeat(600_000);
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer.tape_max_bytes = MIN_TAPE_MAX_BYTES;
        writer
            .write_updates(std::slice::from_ref(&trade), now)
            .unwrap();
        writer.recovery_pending = true;
        // One batch, one timestamp, two cap crossings: the second carry
        // rotation must not reuse the first segment's name (no-clobber).
        writer
            .write_updates(
                &[
                    json!({"kind": "second", "payload": payload}),
                    json!({"kind": "third", "payload": payload}),
                    json!({"kind": "fourth", "payload": payload}),
                ],
                now,
            )
            .unwrap();
        writer.close().unwrap();

        let rotated = rotated_tapes(root.path());
        assert_eq!(rotated.len(), 2);
        assert_ne!(rotated[0], rotated[1]);
        let discovered = crate::polymarket_upload::discover_rotated_tapes(root.path()).unwrap();
        assert!(rotated.iter().all(|path| discovered.contains(path)));
        // Every carried segment re-states the pending trade at sequence 0.
        for path in &rotated {
            let rows = fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(rows[0]["sequence"], 0);
        }
        let second_rows = fs::read_to_string(&rotated[1])
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(second_rows[0]["update"]["kind"], "polymarket_trade");
        assert_eq!(second_rows[1]["update"]["kind"], "third");
    }

    #[test]
    fn carry_rotation_restates_metadata_context_for_pending_trades() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let metadata = valid_metadata_update(now);
        let trade = valid_trade_update(now, now.timestamp());
        let mut filler = valid_metadata_update(now);
        filler["payload"] = json!("x".repeat(MIN_TAPE_MAX_BYTES as usize));
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer.tape_max_bytes = MIN_TAPE_MAX_BYTES;
        writer
            .write_updates(&[metadata.clone(), trade.clone()], now)
            .unwrap();
        writer.recovery_pending = true;
        writer
            .write_updates(std::slice::from_ref(&filler), now)
            .unwrap();
        writer.close().unwrap();

        // The carried segment re-states the latest metadata row ahead of the
        // pending trade, in original tape order, with fresh sequences.
        let active = root.path().join(ACTIVE_TAPE);
        let rows = fs::read_to_string(&active)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["sequence"], 0);
        assert_eq!(rows[0]["update"], metadata);
        assert_eq!(rows[1]["sequence"], 1);
        assert_eq!(rows[1]["update"], trade);
        assert_eq!(rows[2]["sequence"], 2);
        assert_eq!(rows[2]["update"], filler);

        // The upload scanner finds the trade context complete because the
        // carried segment re-states its metadata row (quote coverage is a
        // separate gate that real collector segments satisfy with quotes).
        let manifest =
            crate::polymarket_upload::scan_tape(&active, "crypto_expiry_reference", 0, 0).unwrap();
        assert_eq!(manifest["reference_context_complete"], true);
    }

    #[test]
    fn utc_hour_rotation_still_triggers_below_the_size_cap() {
        let root = TestDir::new();
        let first = fixed_time("2026-07-15T01:59:59Z");
        let second = fixed_time("2026-07-15T02:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer.tape_max_bytes = MIN_TAPE_MAX_BYTES;
        writer
            .write_updates(&[json!({"kind": "first"})], first)
            .unwrap();
        writer
            .write_updates(&[json!({"kind": "second"})], second)
            .unwrap();
        writer.close().unwrap();

        let rotated = rotated_tapes(root.path());
        assert_eq!(rotated.len(), 1);
        assert_eq!(first_sequence(&rotated[0]), 0);
        let active: Value =
            serde_json::from_str(&fs::read_to_string(root.path().join(ACTIVE_TAPE)).unwrap())
                .unwrap();
        assert_eq!(active["sequence"], 0);
        assert_eq!(active["update"]["kind"], "second");
    }

    #[test]
    fn zero_size_cap_disables_size_based_rotation() {
        let root = TestDir::new();
        let first = fixed_time("2026-07-15T01:00:00Z");
        let second = fixed_time("2026-07-15T01:00:01Z");
        let payload = "x".repeat(MIN_TAPE_MAX_BYTES as usize);
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer.tape_max_bytes = 0;
        writer
            .write_updates(&[json!({"kind": "first", "payload": payload})], first)
            .unwrap();
        writer
            .write_updates(&[json!({"kind": "second"})], second)
            .unwrap();
        writer.close().unwrap();

        assert!(rotated_tapes(root.path()).is_empty());
        let rows = fs::read_to_string(root.path().join(ACTIVE_TAPE)).unwrap();
        assert_eq!(rows.lines().count(), 2);
    }

    #[test]
    fn tape_size_cap_validation_fails_closed() {
        let config = |tape_max_bytes| ReferenceConfig {
            tape_max_bytes,
            ..ReferenceConfig::default()
        };
        config(0).validate().unwrap();
        config(MIN_TAPE_MAX_BYTES).validate().unwrap();
        config(DEFAULT_TAPE_MAX_BYTES).validate().unwrap();
        let error = config(MIN_TAPE_MAX_BYTES - 1).validate().unwrap_err();
        assert!(error.to_string().contains("tape size cap"));
    }

    #[test]
    fn tape_size_cap_survives_crash_recovery() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let later = fixed_time("2026-07-15T01:00:01Z");
        let payload = "x".repeat(MIN_TAPE_MAX_BYTES as usize);
        {
            let mut writer = TapeWriter::new(root.path()).unwrap();
            writer
                .write_updates(&[json!({"kind": "first", "payload": payload})], now)
                .unwrap();
        }
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer.tape_max_bytes = MIN_TAPE_MAX_BYTES;
        assert!(writer.tape_bytes >= MIN_TAPE_MAX_BYTES);
        writer
            .write_updates(&[json!({"kind": "second"})], later)
            .unwrap();
        writer.close().unwrap();

        let rotated = rotated_tapes(root.path());
        assert_eq!(rotated.len(), 1);
        assert_eq!(first_sequence(&rotated[0]), 0);
    }

    #[test]
    fn finalizes_a_stopped_active_tape_into_one_closed_segment() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[valid_metadata_update(now)], now)
            .unwrap();
        writer.close().unwrap();
        let closed_count = || {
            fs::read_dir(root.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    name.as_ref() != ACTIVE_TAPE
                        && name.starts_with("market-updates.")
                        && name.ends_with(".ndjson")
                })
                .count()
        };
        assert_eq!(closed_count(), 0);

        let closed = finalize_reference_tape(root.path()).unwrap();

        assert!(closed.is_file());
        assert_eq!(fs::read_to_string(&closed).unwrap().lines().count(), 1);
        assert_eq!(closed_count(), 1);
        assert_eq!(
            fs::metadata(root.path().join(ACTIVE_TAPE)).unwrap().len(),
            0
        );
    }

    #[test]
    fn finalized_reference_tape_passes_closed_segment_validation() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[valid_metadata_update(now)], now)
            .unwrap();
        writer.close().unwrap();

        let closed = finalize_reference_tape_at(root.path(), now).unwrap();
        let manifest =
            crate::polymarket_upload::scan_tape(&closed, "crypto_expiry_reference", 0, 0).unwrap();

        assert_eq!(manifest["event_types"]["market_metadata"], 1);
        assert_eq!(manifest["start_sequence"], 0);
        assert_eq!(manifest["end_sequence"], 0);
    }

    #[test]
    fn finalization_fails_while_the_reference_spool_is_locked() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[valid_metadata_update(now)], now)
            .unwrap();
        writer.close().unwrap();
        let _lock = ReferenceSpoolLock::acquire(root.path()).unwrap();

        let error = finalize_reference_tape_at(root.path(), now).unwrap_err();

        assert!(error.to_string().contains("already locked"));
    }

    #[test]
    fn collector_refuses_a_spool_held_for_finalization() {
        let root = TestDir::new();
        let _lock = ReferenceSpoolLock::acquire(root.path()).unwrap();
        let config = ReferenceConfig {
            spool_dir: root.path().to_path_buf(),
            ..ReferenceConfig::default()
        };

        let error = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_reference(config, true))
            .unwrap_err();

        assert!(error.to_string().contains("already locked"));
    }

    #[test]
    fn finalization_rejects_an_empty_active_tape() {
        let root = TestDir::new();
        let writer = TapeWriter::new(root.path()).unwrap();
        drop(writer);

        let error = finalize_reference_tape(root.path()).unwrap_err();

        assert!(error.to_string().contains("active tape is empty"));
    }

    #[test]
    fn finalization_rejects_an_effective_user_that_does_not_own_the_active_tape() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[valid_metadata_update(now)], now)
            .unwrap();
        writer.close().unwrap();
        let active = root.path().join(ACTIVE_TAPE);
        let before = fs::read(&active).unwrap();
        let owner = fs::metadata(&active).unwrap().uid();
        let other_uid = owner.checked_add(1).unwrap_or(owner.saturating_sub(1));

        let error = finalize_reference_tape_at_as(root.path(), now, other_uid).unwrap_err();

        assert!(error.to_string().contains("must run as active tape owner"));
        assert_eq!(fs::read(active).unwrap(), before);
        assert!(!root.path().join(REFERENCE_SPOOL_LOCK).exists());
    }

    #[test]
    fn finalization_rejects_a_semantically_invalid_active_tape() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(
                &[json!({
                    "kind": "polymarket_trade",
                    "record_id": "malformed-trade",
                    "record_id_version": "v2",
                })],
                now,
            )
            .unwrap();
        writer.close().unwrap();
        let active = root.path().join(ACTIVE_TAPE);
        let before = fs::read(&active).unwrap();

        let error = finalize_reference_tape_at(root.path(), now).unwrap_err();

        assert!(format!("{error:#}").contains("polymarket_trade.trade must be an object"));
        assert_eq!(fs::read(active).unwrap(), before);
    }

    #[test]
    fn finalization_rejects_a_partial_tail_without_modifying_the_active_tape() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[valid_metadata_update(now)], now)
            .unwrap();
        writer.close().unwrap();
        let active = root.path().join(ACTIVE_TAPE);
        OpenOptions::new()
            .append(true)
            .open(&active)
            .unwrap()
            .write_all(br#"{"sequence":1"#)
            .unwrap();
        let before = fs::read(&active).unwrap();

        let error = finalize_reference_tape_at(root.path(), now).unwrap_err();

        assert!(format!("{error:#}").contains("failed uploader validation"));
        assert_eq!(fs::read(&active).unwrap(), before);
        assert_eq!(
            fs::read_dir(root.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    name.as_ref() != ACTIVE_TAPE
                        && name.starts_with("market-updates.")
                        && name.ends_with(".ndjson")
                })
                .count(),
            0
        );
    }

    #[test]
    fn finalization_rejects_an_active_path_swap_after_validation() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[valid_metadata_update(now)], now)
            .unwrap();
        writer.close().unwrap();
        let active = root.path().join(ACTIVE_TAPE);
        let displaced = root.path().join("validated-active.ndjson");
        let validated_bytes = fs::read(&active).unwrap();
        let replacement = b"{partial";
        let owner = fs::metadata(&active).unwrap().uid();

        let error = finalize_reference_tape_at_as_with(root.path(), now, owner, || {
            fs::rename(&active, &displaced)?;
            fs::write(&active, replacement)?;
            Ok(())
        })
        .unwrap_err();

        assert!(error.to_string().contains("changed after validation"));
        assert_eq!(fs::read(displaced).unwrap(), validated_bytes);
        assert_eq!(fs::read(active).unwrap(), replacement);
        assert!(!fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.as_ref() != ACTIVE_TAPE
                    && name.starts_with("market-updates.")
                    && name.ends_with(".ndjson")
            }));
    }

    #[test]
    fn finalization_refuses_to_replace_an_existing_closed_tape() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T01:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[valid_metadata_update(now)], now)
            .unwrap();
        writer.close().unwrap();
        let active_before = fs::read(root.path().join(ACTIVE_TAPE)).unwrap();
        fs::write(
            root.path().join(format!(
                "market-updates.{}.ndjson",
                now.format("%Y%m%dT%H%M%S%6f")
            )),
            b"existing-closed-tape\n",
        )
        .unwrap();

        let error = finalize_reference_tape_at(root.path(), now).unwrap_err();

        assert!(error
            .to_string()
            .contains("refusing to replace closed tape"));
        assert_eq!(
            fs::read(root.path().join(ACTIVE_TAPE)).unwrap(),
            active_before
        );
    }

    #[test]
    fn rotation_refuses_an_existing_closed_tape_without_clobbering_either_file() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T02:00:00Z");
        let closed = root.path().join(format!(
            "market-updates.{}.ndjson",
            now.format("%Y%m%dT%H%M%S%6f")
        ));
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[json!({"kind": "first"})], now)
            .unwrap();
        let active_before = fs::read(root.path().join(ACTIVE_TAPE)).unwrap();
        fs::write(&closed, b"existing-closed-tape\n").unwrap();

        let error = writer.rotate(now).unwrap_err();

        assert!(error.to_string().contains("exist"));
        assert_eq!(
            fs::read(root.path().join(ACTIVE_TAPE)).unwrap(),
            active_before
        );
        assert_eq!(fs::read(closed).unwrap(), b"existing-closed-tape\n");
        assert!(
            writer.file.is_some(),
            "collision must reopen the active tape"
        );
        assert_eq!(
            fs::read_dir(root.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".rotate"))
                .count(),
            0
        );
        writer
            .write_updates(&[json!({"kind": "second"})], now)
            .unwrap();
        assert_eq!(writer.sequence, 2);
    }

    #[test]
    fn failed_next_tape_publish_rolls_back_without_leaking_stage_or_closing_writer() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T02:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[json!({"kind": "first"})], now)
            .unwrap();
        let active_before = fs::read(root.path().join(ACTIVE_TAPE)).unwrap();
        let mut rename_calls = 0;

        let error = writer
            .rotate_with_rename(now, |source, target| {
                rename_calls += 1;
                if rename_calls == 2 {
                    bail!("injected next-tape publish failure");
                }
                rename_noreplace(source, target)
            })
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("injected next-tape publish failure"));
        assert_eq!(rename_calls, 3);
        assert_eq!(
            fs::read(root.path().join(ACTIVE_TAPE)).unwrap(),
            active_before
        );
        assert!(
            writer.file.is_some(),
            "rollback must reopen the active tape"
        );
        assert_eq!(
            fs::read_dir(root.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".rotate"))
                .count(),
            0
        );
    }

    #[test]
    fn rotation_rejects_an_active_path_swap_before_the_first_rename() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T02:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[json!({"kind": "first"})], now)
            .unwrap();
        let active = root.path().join(ACTIVE_TAPE);
        let displaced = root.path().join("opened-active.ndjson");
        let opened_bytes = fs::read(&active).unwrap();
        let replacement = b"replacement\n";
        let mut rename_calls = 0;

        let error = writer
            .rotate_with_rename(now, |source, target| {
                rename_calls += 1;
                if rename_calls == 1 {
                    fs::rename(source, &displaced)?;
                    fs::write(source, replacement)?;
                }
                rename_noreplace(source, target)
            })
            .unwrap_err();

        assert!(error.to_string().contains("identity did not match"));
        assert_eq!(fs::read(displaced).unwrap(), opened_bytes);
        assert_eq!(fs::read(active).unwrap(), replacement);
        assert_eq!(rename_calls, 2);
        assert!(!fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.as_ref() != ACTIVE_TAPE
                    && name.starts_with("market-updates.")
                    && name.ends_with(".ndjson")
            }));
    }

    #[test]
    fn failed_batch_restores_hour_so_retry_still_requires_context() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T02:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        let error = writer
            .write_updates_with_sync(
                &[json!({"kind": "market_metadata", "market_id": "market-1"})],
                now,
                |_| bail!("injected sync failure"),
            )
            .unwrap_err();
        assert!(error.to_string().contains("injected sync failure"));
        assert!(writer.needs_hour_context(now));
        assert_eq!(writer.sequence, 0);
        assert_eq!(
            fs::metadata(root.path().join(ACTIVE_TAPE)).unwrap().len(),
            0
        );

        writer
            .write_updates(
                &[json!({"kind": "market_metadata", "market_id": "market-1"})],
                now,
            )
            .unwrap();
        assert!(!writer.needs_hour_context(now));
    }

    #[cfg(unix)]
    #[test]
    fn pending_update_spill_replays_byte_identically_and_reports_counts() {
        use std::os::unix::fs::PermissionsExt;

        let expected_root = TestDir::new();
        let actual_root = TestDir::new();
        let now = fixed_time("2026-07-15T02:00:00Z");
        let updates = vec![
            json!({"kind": "market_metadata", "market_id": "market-1"}),
            json!({"kind": "polymarket_trade", "record_id": "trade-1"}),
            json!({"kind": "market_settlement", "market_id": "market-1"}),
            json!({"kind": TRADE_COMPLETION_KIND, "market_id": "market-1"}),
        ];
        let mut expected = TapeWriter::new(expected_root.path()).unwrap();
        expected.write_updates(&updates, now).unwrap();
        expected.close().unwrap();

        let mut pending = PendingUpdates::new(actual_root.path()).unwrap();
        assert_eq!(
            pending.record_types(),
            BTreeMap::from([
                ("market_metadata", 0),
                ("market_settlement", 0),
                ("polymarket_trade", 0),
                (TRADE_COMPLETION_KIND, 0),
            ])
        );
        for update in updates {
            pending.push(update).unwrap();
        }
        assert_eq!(pending.len(), 4);
        assert_eq!(
            pending.record_types(),
            BTreeMap::from([
                ("market_metadata", 1),
                ("market_settlement", 1),
                ("polymarket_trade", 1),
                (TRADE_COMPLETION_KIND, 1),
            ])
        );
        assert_eq!(
            pending.file.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );

        let mut actual = TapeWriter::new(actual_root.path()).unwrap();
        pending.replay(&mut actual, now).unwrap();
        actual.close().unwrap();

        assert_eq!(
            fs::read(expected_root.path().join(ACTIVE_TAPE)).unwrap(),
            fs::read(actual_root.path().join(ACTIVE_TAPE)).unwrap()
        );
    }

    #[test]
    fn pending_update_replay_rolls_back_the_whole_batch_on_sync_failure() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T02:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[json!({"kind": "prefix"})], now)
            .unwrap();
        let before = fs::read(root.path().join(ACTIVE_TAPE)).unwrap();

        let mut pending = PendingUpdates::new(root.path()).unwrap();
        pending.push(json!({"kind": "first"})).unwrap();
        pending.push(json!({"kind": "second"})).unwrap();
        let error = pending
            .replay_with_sync(&mut writer, now, |_| bail!("injected replay sync failure"))
            .unwrap_err();

        assert!(error.to_string().contains("injected replay sync failure"));
        assert_eq!(writer.sequence, 1);
        assert_eq!(fs::read(root.path().join(ACTIVE_TAPE)).unwrap(), before);
    }

    #[test]
    fn truncated_pending_update_spill_fails_closed_and_rolls_back_tape() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T02:00:00Z");
        let mut pending = PendingUpdates::new(root.path()).unwrap();
        pending.push(json!({"kind": "first"})).unwrap();
        pending.push(json!({"kind": "second"})).unwrap();
        let mut reader = BufReader::new(pending.file.try_clone().unwrap());
        reader.seek(SeekFrom::Start(0)).unwrap();
        let mut first_record = Vec::new();
        reader.read_until(b'\n', &mut first_record).unwrap();
        pending
            .file
            .set_len(u64::try_from(first_record.len()).unwrap())
            .unwrap();

        let mut writer = TapeWriter::new(root.path()).unwrap();
        let error = pending.replay(&mut writer, now).unwrap_err();

        assert!(error.to_string().contains("ended after 1 of 2 records"));
        assert_eq!(writer.sequence, 0);
        assert_eq!(
            fs::metadata(root.path().join(ACTIVE_TAPE)).unwrap().len(),
            0
        );
    }

    #[test]
    fn pending_update_spill_has_no_directory_entry_to_leak_on_crash() {
        let root = TestDir::new();
        let mut pending = PendingUpdates::new(root.path()).unwrap();
        pending.push(json!({"kind": "market_metadata"})).unwrap();
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);

        drop(pending);

        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn clean_page_cache_advice_accepts_active_tape() {
        let root = TestDir::new();
        let now = fixed_time("2026-07-15T02:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(&[json!({"kind": "market_metadata"})], now)
            .unwrap();

        release_clean_file_cache(writer.file.as_ref().unwrap()).unwrap();
    }

    #[test]
    fn state_deserialization_bounds_underlying_reads() {
        struct CountingReader<R> {
            inner: R,
            reads: usize,
        }

        impl<R: Read> Read for CountingReader<R> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                self.inner.read(buffer)
            }
        }

        let input = serde_json::to_vec(&vec!["state"; 16_384]).unwrap();
        let mut reader = CountingReader {
            inner: input.as_slice(),
            reads: 0,
        };

        let state: Vec<String> = deserialize_json(&mut reader).unwrap();

        assert_eq!(state.len(), 16_384);
        assert!(reader.reads <= 256, "{} underlying reads", reader.reads);
    }

    #[test]
    fn context_seed_is_required_for_old_state_same_hour_and_next_hour() {
        let root = TestDir::new();
        let current = fixed_time("2026-07-15T02:00:00Z");
        let next = fixed_time("2026-07-15T03:00:00Z");
        let mut writer = TapeWriter::new(root.path()).unwrap();
        writer
            .write_updates(
                &[json!({"kind": "market_metadata", "market_id": "market-1"})],
                current,
            )
            .unwrap();
        let mut old_state: CollectorState =
            serde_json::from_value(json!({"trade_id_version": "v2"})).unwrap();

        assert!(!writer.needs_hour_context(current));
        assert!(context_seed_required(&old_state, &writer, current));
        old_state.context_seed_hour = Some(hour_key(current));
        let state_path = root.path().join("collector-state.json");
        atomic_write_json(&state_path, &old_state).unwrap();
        let reloaded: CollectorState = read_optional_json(&state_path).unwrap();
        assert!(!context_seed_required(&reloaded, &writer, current));
        assert!(context_seed_required(&reloaded, &writer, next));
    }

    #[test]
    fn invalid_state_fails_closed_before_network_access() {
        let root = TestDir::new();
        fs::write(root.path().join("collector-state.json"), b"not-json\n").unwrap();
        let config = ReferenceConfig {
            spool_dir: root.path().to_path_buf(),
            ..ReferenceConfig::default()
        };
        assert!(ReferenceCollector::new(config)
            .err()
            .expect("invalid state must fail")
            .to_string()
            .contains("invalid JSON"));
    }

    #[test]
    fn empty_or_unknown_symbol_catalog_fails_closed() {
        for symbols in [vec!["   ".to_owned()], vec!["NOT_A_MARKET".to_owned()]] {
            let root = TestDir::new();
            let config = ReferenceConfig {
                spool_dir: root.path().to_path_buf(),
                symbols,
                ..ReferenceConfig::default()
            };
            assert!(ReferenceCollector::new(config)
                .err()
                .expect("unsupported symbols must fail")
                .to_string()
                .contains("supported Polymarket catalog"));
        }
    }

    #[test]
    fn v2_migration_quarantines_active_tape_and_reopens_trade_collection() {
        let root = TestDir::new();
        let trade_recorded_at = utc_now();
        let trade_ts = trade_recorded_at.timestamp();
        let trade_update = valid_trade_update(trade_recorded_at, trade_ts);
        let record_id = trade_update["record_id"].as_str().unwrap().to_owned();
        atomic_write_json(
            &root.path().join("collector-state.json"),
            &json!({
                "markets": {"market-1": {"trade_complete": true}},
                "trade_seen": {"condition-1": {"old-id": 1}},
            }),
        )
        .unwrap();
        fs::write(root.path().join(ACTIVE_TAPE), b"legacy-v1\n").unwrap();
        let config = ReferenceConfig {
            spool_dir: root.path().to_path_buf(),
            symbols: vec!["BTCUSDT".to_owned()],
            ..ReferenceConfig::default()
        };

        let mut collector = ReferenceCollector::new(config.clone()).unwrap();
        assert_eq!(collector.state.trade_id_version.as_deref(), Some("v2"));
        assert!(serde_json::to_value(&collector.state)
            .unwrap()
            .get("trade_seen")
            .is_none());
        assert!(!collector.state.markets["market-1"].trade_complete);
        let durable_state: CollectorState =
            read_optional_json(&root.path().join("collector-state.json")).unwrap();
        assert_eq!(durable_state.trade_id_version.as_deref(), Some("v2"));
        assert_eq!(
            durable_state.trade_completion_version.as_deref(),
            Some("v1")
        );
        let quarantined = fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("superseded-v1-market-updates.ndjson.")
            })
            .count();
        assert_eq!(quarantined, 1);
        collector
            .writer
            .write_updates(&[trade_update], trade_recorded_at)
            .unwrap();
        collector.writer.close().unwrap();
        drop(collector);

        let mut restarted = ReferenceCollector::new(config).unwrap();
        assert!(restarted.state.recovered_trade_ids["condition-1"].contains(&record_id));
        let durable_segments = fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name().is_some_and(|name| {
                    let name = name.to_string_lossy();
                    name.as_ref() != ACTIVE_TAPE
                        && name.starts_with("market-updates.")
                        && name.ends_with(".ndjson")
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(durable_segments.len(), 0);
        assert!(fs::read_to_string(root.path().join(ACTIVE_TAPE))
            .unwrap()
            .contains(&record_id));
        let quarantined_after_restart = fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("superseded-v1-market-updates.ndjson.")
            })
            .count();
        assert_eq!(quarantined_after_restart, 1);
        restarted.writer.close().unwrap();
    }

    #[test]
    #[rustfmt::skip]
    fn completion_migration_reopens_v2_markets_without_a_proof() {
        let root = TestDir::new();
        atomic_write_json(&root.path().join("collector-state.json"), &json!({"trade_id_version":"v2", "markets":{"market-1":{"trade_complete":true,"trade_finalization_stable_polls":9}}})).unwrap();
        let config = ReferenceConfig { spool_dir: root.path().to_path_buf(), symbols: vec!["BTCUSDT".to_owned()], ..ReferenceConfig::default() };
        let mut collector = ReferenceCollector::new(config).unwrap();
        assert_eq!(collector.state.trade_completion_version.as_deref(), Some("v1"));
        assert!(!collector.state.markets["market-1"].trade_complete);
        assert_eq!(collector.state.markets["market-1"].trade_finalization_stable_polls, 0);
        collector.writer.close().unwrap();
    }

    #[test]
    fn collector_preserves_partial_trade_ids_across_two_restarts() {
        let root = TestDir::new();
        let trade_recorded_at = utc_now() - chrono::Duration::hours(1);
        let trade_ts = trade_recorded_at.timestamp();
        let trade_update = valid_trade_update(trade_recorded_at, trade_ts);
        let record_id = trade_update["record_id"].as_str().unwrap().to_owned();
        atomic_write_json(
            &root.path().join("collector-state.json"),
            &json!({"trade_id_version": "v2"}),
        )
        .unwrap();
        {
            let mut writer = TapeWriter::new(root.path()).unwrap();
            writer
                .write_updates(&[trade_update], trade_recorded_at)
                .unwrap();
        }
        let config = ReferenceConfig {
            spool_dir: root.path().to_path_buf(),
            symbols: vec!["BTCUSDT".to_owned()],
            ..ReferenceConfig::default()
        };

        let mut collector = ReferenceCollector::new(config.clone()).unwrap();
        assert!(collector.state.recovered_trade_ids["condition-1"].contains(&record_id));
        let later = trade_recorded_at + chrono::Duration::hours(1);
        collector
            .writer
            .write_updates(&[valid_trade_update(later, trade_ts + 1)], later)
            .unwrap();
        assert!(rotated_tapes(root.path()).is_empty());
        collector.writer.close().unwrap();
        drop(collector);

        let mut restarted = ReferenceCollector::new(config.clone()).unwrap();
        assert!(restarted.state.recovered_trade_ids["condition-1"].contains(&record_id));
        restarted.writer.close().unwrap();
        drop(restarted);

        let mut restarted_again = ReferenceCollector::new(config).unwrap();
        assert!(restarted_again.state.recovered_trade_ids["condition-1"].contains(&record_id));
        let (snapshot, malformed) =
            parse_trade_snapshot("condition-1", vec![valid_trade(trade_ts)]);
        assert!(malformed.is_empty());
        assert!(trade_updates(
            &restarted_again.state,
            &TradeMarketMeta {
                market_id: "market-1",
                condition_id: "condition-1",
                symbol: "BTCUSDT",
                market_window_secs: 300,
            },
            &snapshot,
            trade_recorded_at,
        )
        .is_empty());
        restarted_again.writer.close().unwrap();
    }

    #[test]
    fn startup_rotates_with_carry_when_pending_recovery_tape_is_near_the_cap() {
        let root = TestDir::new();
        let recorded_at = utc_now();
        let metadata = valid_metadata_update(recorded_at);
        let trade = valid_trade_update(recorded_at, recorded_at.timestamp());
        let record_id = trade["record_id"].as_str().unwrap().to_owned();
        let mut filler = valid_metadata_update(recorded_at);
        filler["payload"] = json!("x".repeat(400_000));
        atomic_write_json(
            &root.path().join("collector-state.json"),
            &json!({"trade_id_version": "v2", "trade_completion_version": "v1"}),
        )
        .unwrap();
        {
            let mut writer = TapeWriter::new(root.path()).unwrap();
            writer.tape_max_bytes = MIN_TAPE_MAX_BYTES;
            writer
                .write_updates(&[metadata, trade.clone()], recorded_at)
                .unwrap();
            // Push the tape past half the cap without crossing it, leaving a
            // pending trade that the first cycle's write would have to carry.
            writer
                .write_updates(std::slice::from_ref(&filler), recorded_at)
                .unwrap();
            writer
                .write_updates(std::slice::from_ref(&filler), recorded_at)
                .unwrap();
            writer.close().unwrap();
        }
        let config = ReferenceConfig {
            spool_dir: root.path().to_path_buf(),
            symbols: vec!["BTCUSDT".to_owned()],
            tape_max_bytes: MIN_TAPE_MAX_BYTES,
            ..ReferenceConfig::default()
        };

        let mut collector = ReferenceCollector::new(config.clone()).unwrap();

        // The near-cap pending tape is carried under the startup recovery
        // budget instead of being deferred to the first cycle's 180s
        // watchdog, where a multi-GiB carry cannot finish.
        let rotated = rotated_tapes(root.path());
        assert_eq!(rotated.len(), 1);
        let rotated_rows = fs::read_to_string(&rotated[0])
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rotated_rows.len(), 4);
        for (index, row) in rotated_rows.iter().enumerate() {
            assert_eq!(row["sequence"], Value::from(index as u64));
        }
        // The fresh active tape re-states the pending trade and the latest
        // metadata row for its condition, with fresh sequences.
        let active_rows = fs::read_to_string(root.path().join(ACTIVE_TAPE))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(active_rows.len(), 2);
        assert_eq!(active_rows[0]["sequence"], 0);
        assert_eq!(active_rows[0]["update"], trade);
        assert_eq!(active_rows[1]["sequence"], 1);
        assert_eq!(active_rows[1]["update"], filler);
        assert!(collector.writer.recovery_pending);
        assert!(collector.state.recovered_trade_ids["condition-1"].contains(&record_id));
        // The carried tape stays a valid upload segment: the pending trade's
        // metadata context was carried with it.
        let manifest = crate::polymarket_upload::scan_tape(
            &root.path().join(ACTIVE_TAPE),
            "crypto_expiry_reference",
            0,
            0,
        )
        .unwrap();
        assert_eq!(manifest["reference_context_complete"], true);
        collector.writer.close().unwrap();
        drop(collector);

        // A second restart recovers the small carried tape: no churn
        // re-rotation, and the pending trade survives intact.
        let mut restarted = ReferenceCollector::new(config).unwrap();
        assert_eq!(rotated_tapes(root.path()).len(), 1);
        assert!(restarted.state.recovered_trade_ids["condition-1"].contains(&record_id));
        restarted.writer.close().unwrap();
    }

    #[test]
    fn startup_carry_refuses_a_near_cap_pending_tape_when_disk_is_low() {
        let root = TestDir::new();
        let recorded_at = utc_now();
        let metadata = valid_metadata_update(recorded_at);
        let trade = valid_trade_update(recorded_at, recorded_at.timestamp());
        let mut filler = valid_metadata_update(recorded_at);
        filler["payload"] = json!("x".repeat(400_000));
        atomic_write_json(
            &root.path().join("collector-state.json"),
            &json!({"trade_id_version": "v2", "trade_completion_version": "v1"}),
        )
        .unwrap();
        {
            let mut writer = TapeWriter::new(root.path()).unwrap();
            writer.tape_max_bytes = MIN_TAPE_MAX_BYTES;
            writer
                .write_updates(&[metadata, trade], recorded_at)
                .unwrap();
            writer
                .write_updates(std::slice::from_ref(&filler), recorded_at)
                .unwrap();
            writer
                .write_updates(std::slice::from_ref(&filler), recorded_at)
                .unwrap();
            writer.close().unwrap();
        }
        let active_before = fs::read(root.path().join(ACTIVE_TAPE)).unwrap();
        let config = ReferenceConfig {
            spool_dir: root.path().to_path_buf(),
            symbols: vec!["BTCUSDT".to_owned()],
            tape_max_bytes: MIN_TAPE_MAX_BYTES,
            low_disk_floor_bytes: Some(u64::MAX),
            ..ReferenceConfig::default()
        };

        let error = ReferenceCollector::new(config)
            .err()
            .expect("startup carry must fail closed on low disk");

        assert!(error.to_string().contains("low disk"));
        assert_eq!(
            fs::read(root.path().join(ACTIVE_TAPE)).unwrap(),
            active_before
        );
        assert!(rotated_tapes(root.path()).is_empty());
    }

    #[test]
    fn startup_keeps_a_small_pending_recovery_tape_active_without_carry() {
        let root = TestDir::new();
        let recorded_at = utc_now();
        let metadata = valid_metadata_update(recorded_at);
        let trade = valid_trade_update(recorded_at, recorded_at.timestamp());
        let record_id = trade["record_id"].as_str().unwrap().to_owned();
        atomic_write_json(
            &root.path().join("collector-state.json"),
            &json!({"trade_id_version": "v2", "trade_completion_version": "v1"}),
        )
        .unwrap();
        {
            let mut writer = TapeWriter::new(root.path()).unwrap();
            writer.tape_max_bytes = MIN_TAPE_MAX_BYTES;
            writer
                .write_updates(&[metadata, trade.clone()], recorded_at)
                .unwrap();
            writer.close().unwrap();
        }
        let config = ReferenceConfig {
            spool_dir: root.path().to_path_buf(),
            symbols: vec!["BTCUSDT".to_owned()],
            tape_max_bytes: MIN_TAPE_MAX_BYTES,
            ..ReferenceConfig::default()
        };

        let mut collector = ReferenceCollector::new(config).unwrap();

        // Far below the cap, startup recovery keeps appending to the active
        // tape (no rotation) so restarts do not churn segments.
        assert!(rotated_tapes(root.path()).is_empty());
        assert!(collector.writer.recovery_pending);
        assert!(collector.state.recovered_trade_ids["condition-1"].contains(&record_id));
        let active_rows = fs::read_to_string(root.path().join(ACTIVE_TAPE))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(active_rows.len(), 2);
        assert_eq!(active_rows[0]["update"]["kind"], "market_metadata");
        assert_eq!(active_rows[1]["update"], trade);
        collector.writer.close().unwrap();
    }

    #[test]
    fn invalid_active_tape_fails_closed_without_rotation() {
        let root = TestDir::new();
        atomic_write_json(
            &root.path().join("collector-state.json"),
            &json!({"trade_id_version": "v2"}),
        )
        .unwrap();
        fs::write(root.path().join(ACTIVE_TAPE), b"not-json\n").unwrap();
        let config = ReferenceConfig {
            spool_dir: root.path().to_path_buf(),
            symbols: vec!["BTCUSDT".to_owned()],
            ..ReferenceConfig::default()
        };

        let error = ReferenceCollector::new(config)
            .err()
            .expect("invalid active tape must fail before rotation");

        assert!(error.to_string().contains("expected ident"));
        assert_eq!(
            fs::read(root.path().join(ACTIVE_TAPE)).unwrap(),
            b"not-json\n"
        );
        assert_eq!(
            fs::read_dir(root.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    name.as_ref() != ACTIVE_TAPE
                        && name.starts_with("market-updates.")
                        && name.ends_with(".ndjson")
                })
                .count(),
            0
        );
    }

    #[test]
    fn semantically_invalid_active_tape_fails_closed_without_rotation() {
        let root = TestDir::new();
        atomic_write_json(
            &root.path().join("collector-state.json"),
            &json!({"trade_id_version": "v2"}),
        )
        .unwrap();
        {
            let mut writer = TapeWriter::new(root.path()).unwrap();
            writer
                .write_updates(
                    &[json!({
                        "kind": "polymarket_trade",
                        "record_id": "malformed-trade",
                        "record_id_version": "v2",
                    })],
                    utc_now(),
                )
                .unwrap();
        }
        let active = root.path().join(ACTIVE_TAPE);
        let before = fs::read(&active).unwrap();
        let config = ReferenceConfig {
            spool_dir: root.path().to_path_buf(),
            symbols: vec!["BTCUSDT".to_owned()],
            ..ReferenceConfig::default()
        };

        let error = ReferenceCollector::new(config)
            .err()
            .expect("uploader-invalid active tape must fail before rotation");

        assert!(format!("{error:#}").contains("polymarket_trade.trade must be an object"));
        assert_eq!(fs::read(active).unwrap(), before);
        assert_eq!(
            fs::read_dir(root.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    name.as_ref() != ACTIVE_TAPE
                        && name.starts_with("market-updates.")
                        && name.ends_with(".ndjson")
                })
                .count(),
            0
        );
    }

    #[test]
    fn legacy_trade_seen_state_is_ignored_without_changing_market_audit_state() {
        let root = TestDir::new();
        let now = utc_now().timestamp();
        atomic_write_json(
            &root.path().join("collector-state.json"),
            &json!({
                "trade_id_version": "v2",
                "markets": {
                    "market-1": {
                        "condition_id": "condition-1",
                        "last_metadata_hash": "audit-hash"
                    }
                },
                "trade_seen": {
                    "condition-1": {
                        "legacy-id": now
                    }
                }
            }),
        )
        .unwrap();
        let config = ReferenceConfig {
            spool_dir: root.path().to_path_buf(),
            symbols: vec!["BTCUSDT".to_owned()],
            ..ReferenceConfig::default()
        };

        let mut collector = ReferenceCollector::new(config).unwrap();
        let durable: Value = read_optional_json(&root.path().join("collector-state.json")).unwrap();

        assert!(serde_json::to_value(&collector.state)
            .unwrap()
            .get("trade_seen")
            .is_none());
        assert_eq!(
            collector.state.markets["market-1"]
                .last_metadata_hash
                .as_deref(),
            Some("audit-hash")
        );
        assert!(durable.get("trade_seen").is_none());
        collector.writer.close().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlink_active_tape_is_refused() {
        use std::os::unix::fs::symlink;

        let root = TestDir::new();
        let target = root.path().join("victim");
        fs::write(&target, b"do not touch\n").unwrap();
        symlink(&target, root.path().join(ACTIVE_TAPE)).unwrap();
        let error = TapeWriter::new(root.path())
            .err()
            .expect("symlink active tape must fail")
            .to_string();
        assert!(error.contains("non-regular") || error.contains("failed to open"));
        let error = finalize_reference_tape(root.path())
            .expect_err("finalizer must reject a symlink active tape")
            .to_string();
        assert!(error.contains("not a regular file"));
        assert_eq!(fs::read(target).unwrap(), b"do not touch\n");
    }
}
