//! Live broadcast feed consumer and NDJSON market-tape writer with broadcast-lag gap markers.
//!
//! Broadcast gaps mark lifecycle state uncertain for the rest of the recorder
//! session. Affected segments withhold completeness seals and emit top-level
//! `gap` JSONL records matching `polymarket_upload.rs` byte-for-byte.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::future::Future;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hft_fs_safety::{
    create_temp_sibling, ensure_real_directory, evict_clean_page_cache, sync_parent_dir,
    write_json_atomic, WritePolicy,
};
use polymarket_tape_contract::{
    tape_seal_path, MarketTapeManifestBuilder, PolymarketTapeSeal, TapeFileIdentity, TapeQuote,
    POLYMARKET_MARKET_TAPE_DATASET, POLYMARKET_MARKET_TAPE_QUOTE_DEPTH_LEVELS,
    POLYMARKET_MARKET_TAPE_QUOTE_SAMPLE_MS, POLYMARKET_TAPE_SEAL_SCHEMA,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

use super::types::{Feed, MarketUpdate};

const FLUSH_EVERY_RECORDS: usize = 256;
const TAPE_CACHE_WINDOW_BYTES: u64 = 64 * 1024 * 1024;
const SIZE_ROTATION_SNAPSHOT_MARGIN_BYTES: u64 = 1024 * 1024;
const TAPE_FILE_MODE: u32 = 0o640;

tokio::task_local! {
    // RecordingFeed scopes this counter to one inner poll so broadcast lag is
    // captured even through Box<dyn Feed> without changing the Feed trait.
    static RECORDING_SKIPPED_UPDATES: Arc<AtomicU64>;
}

pub(crate) async fn capture_recording_lag<F: Future>(
    skipped_updates: Arc<AtomicU64>,
    future: F,
) -> F::Output {
    RECORDING_SKIPPED_UPDATES
        .scope(skipped_updates, future)
        .await
}

/// How the live feed reacts when the broadcast receiver lags behind producers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LagPolicy {
    #[default]
    FailClosed,
    SkipAndContinue,
}

/// Live feed consuming market updates from a tokio broadcast channel.
pub struct LiveFeed {
    rx: broadcast::Receiver<MarketUpdate>,
    lag_policy: LagPolicy,
    skipped_total: u64,
    lag_events_total: u64,
    pending_skipped: u64,
    last_lag_report: Option<Instant>,
}

impl LiveFeed {
    #[must_use]
    pub fn new(rx: broadcast::Receiver<MarketUpdate>) -> Self {
        Self::with_lag_policy(rx, LagPolicy::default())
    }

    #[must_use]
    pub fn with_lag_policy(rx: broadcast::Receiver<MarketUpdate>, lag_policy: LagPolicy) -> Self {
        Self {
            rx,
            lag_policy,
            skipped_total: 0,
            lag_events_total: 0,
            pending_skipped: 0,
            last_lag_report: None,
        }
    }

    fn report_lag(&mut self, force: bool) {
        if self.pending_skipped == 0
            || (!force
                && self
                    .last_lag_report
                    .is_some_and(|last| last.elapsed() < Duration::from_secs(1)))
        {
            return;
        }
        warn!(
            skipped = self.pending_skipped,
            skipped_total = self.skipped_total,
            lag_events_total = self.lag_events_total,
            "LiveFeed lagged; skipping missed updates and continuing"
        );
        self.pending_skipped = 0;
        self.last_lag_report = Some(Instant::now());
    }
}

#[async_trait]
impl Feed for LiveFeed {
    async fn next(&mut self) -> Option<MarketUpdate> {
        loop {
            match self.rx.recv().await {
                Ok(update) => {
                    self.report_lag(false);
                    return Some(update);
                }
                Err(broadcast::error::RecvError::Lagged(n)) => match self.lag_policy {
                    LagPolicy::FailClosed => {
                        warn!(skipped = n, "LiveFeed lagged; closing feed fail-closed");
                        return None;
                    }
                    LagPolicy::SkipAndContinue => {
                        let _ = RECORDING_SKIPPED_UPDATES.try_with(|skipped| {
                            let _ = skipped.fetch_update(
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                                |total| Some(total.saturating_add(n)),
                            );
                        });
                        self.skipped_total = self.skipped_total.saturating_add(n);
                        self.lag_events_total = self.lag_events_total.saturating_add(1);
                        self.pending_skipped = self.pending_skipped.saturating_add(n);
                        self.report_lag(false);
                    }
                },
                Err(broadcast::error::RecvError::Closed) => {
                    self.report_lag(true);
                    return None;
                }
            }
        }
    }
}

impl Drop for LiveFeed {
    fn drop(&mut self) {
        self.report_lag(true);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingLimits {
    pub max_records: Option<u64>,
    pub max_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingKind {
    SpotPrice,
    AggTrade,
    Quote,
    L2,
    L2Depth,
    EventDiscovered,
    EventExpired,
    SportsState,
    SportsPregame,
    SportsLive,
    ReferencePrice,
    Kline,
}

impl RecordingKind {
    fn matches(self, update: &MarketUpdate) -> bool {
        matches!(
            (self, update),
            (Self::SpotPrice, MarketUpdate::SpotPrice { .. })
                | (Self::AggTrade, MarketUpdate::AggTrade { .. })
                | (Self::Quote, MarketUpdate::Quote { .. })
                | (Self::Quote, MarketUpdate::QuoteCollectionFailure { .. })
                | (Self::L2, MarketUpdate::L2 { .. })
                | (Self::L2Depth, MarketUpdate::L2Depth { .. })
                | (Self::EventDiscovered, MarketUpdate::EventDiscovered { .. })
                | (Self::EventExpired, MarketUpdate::EventExpired { .. })
                | (Self::ReferencePrice, MarketUpdate::ReferencePrice { .. })
                | (Self::Kline, MarketUpdate::Kline { .. })
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordingPolicy {
    pub limits: RecordingLimits,
    pub rotate_seconds: Option<u64>,
    pub rotate_on_limit: bool,
    pub include_kinds: Vec<RecordingKind>,
    pub quote_sample_ms: Option<u64>,
    pub quote_depth_levels: Option<usize>,
    pub event_scoped_quotes: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedMarketUpdate {
    pub sequence: u64,
    pub recorded_at: DateTime<Utc>,
    pub update: MarketUpdate,
}

/// Tape integrity evidence. A broadcast gap may contain lost lifecycle updates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecordedGap {
    BroadcastLag {
        /// Cumulative session skips observed when this marker was written.
        skipped_updates: u64,
    },
}

/// One JSONL tape line. Gap markers are metadata, never fabricated market updates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RecordedTapeRecord {
    Update(RecordedMarketUpdate),
    Gap {
        sequence: u64,
        recorded_at: DateTime<Utc>,
        gap: RecordedGap,
    },
}

#[derive(Serialize)]
struct BorrowedRecord<'a> {
    sequence: u64,
    recorded_at: DateTime<Utc>,
    update: BorrowedUpdate<'a>,
}

#[derive(Serialize)]
struct BorrowedUpdate<'a> {
    #[serde(flatten)]
    update: &'a MarketUpdate,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    collection_result: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppendOutcome {
    Written,
    LimitReached,
}

#[derive(Debug, thiserror::Error)]
pub enum RecordedFeedError {
    #[error("market-update log {path} has a broadcast gap at sequence {sequence}: {skipped_updates} skipped updates; lifecycle state is uncertain")]
    Gap {
        path: PathBuf,
        sequence: u64,
        skipped_updates: u64,
    },
    #[error("failed to open market-update log {path}: {source}")]
    Open {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to read market-update log {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid market-update log line {line} in {path}: {source}")]
    Parse {
        path: PathBuf,
        line: usize,
        #[source]
        source: serde_json::Error,
    },
}

#[derive(Debug, Clone, Copy)]
struct TapeSealPolicy;

pub(crate) struct MarketUpdateLogWriter {
    pub(crate) path: PathBuf,
    pub(crate) writer: BufWriter<File>,
    pub(crate) next_sequence: u64,
    pending_records: usize,
    pub(crate) bytes_written: u64,
    limits: RecordingLimits,
    rotate_seconds: Option<u64>,
    pub(crate) rotation_bucket: Option<i64>,
    rotation_retry_after: Option<DateTime<Utc>>,
    seal_policy: Option<TapeSealPolicy>,
    pub(crate) seal_builder: Option<MarketTapeManifestBuilder>,
    line_buffer: Vec<u8>,
    last_cache_advice_bytes: u64,
    last_recorded_at: Option<DateTime<Utc>>,
    pub(crate) skipped_updates: u64,
    gap_recorded: bool,
}

#[expect(
    clippy::disallowed_methods,
    reason = "live tape rotation names rotated file with UTC wall-clock timestamp"
)]
fn rotation_path(path: &Path) -> PathBuf {
    let ts = Utc::now().format("%Y%m%dT%H%M%S%6f");
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("recording");
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("ndjson");
    let candidate = path.with_file_name(format!("{stem}.{ts}.{ext}"));
    if candidate.exists() {
        path.with_file_name(format!("{stem}.{ts}.{}.{}", uuid::Uuid::new_v4(), ext))
    } else {
        candidate
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "live tape rotation computes UTC time bucket from wall clock"
)]
fn rotation_bucket(rotate_seconds: Option<u64>) -> Option<i64> {
    let seconds = i64::try_from(rotate_seconds.filter(|seconds| *seconds > 0)?).ok()?;
    Some(Utc::now().timestamp().div_euclid(seconds))
}

fn write_tape_seal(
    source: &Path,
    builder: MarketTapeManifestBuilder,
    _policy: TapeSealPolicy,
) -> io::Result<PathBuf> {
    let metadata = fs::symlink_metadata(source)?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(io::Error::other("rotated tape must be a regular file"));
    }
    let source_file = source
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| io::Error::other("rotated tape name is not UTF-8"))?;
    let manifest = builder
        .finish(
            POLYMARKET_MARKET_TAPE_DATASET,
            POLYMARKET_MARKET_TAPE_QUOTE_DEPTH_LEVELS,
            POLYMARKET_MARKET_TAPE_QUOTE_SAMPLE_MS,
            source_file,
            metadata.len(),
        )
        .map_err(io::Error::other)?;
    let seal = PolymarketTapeSeal {
        schema: POLYMARKET_TAPE_SEAL_SCHEMA.to_owned(),
        source_file: source_file.to_owned(),
        source_identity: TapeFileIdentity::from_metadata(&metadata),
        manifest,
    };
    let final_path = tape_seal_path(source).map_err(io::Error::other)?;
    let policy = WritePolicy::default()
        .with_mode(TAPE_FILE_MODE)
        .with_sync_parent(true)
        .with_reject_symlink(true);
    write_json_atomic(&final_path, &seal, policy).map_err(io::Error::other)?;
    Ok(final_path)
}

fn polymarket_tradeable_price(price: Decimal) -> bool {
    price > Decimal::new(2, 2) && price < Decimal::new(98, 2)
}

fn quote_collection_result(update: &MarketUpdate) -> Option<(&'static str, &'static str)> {
    match update {
        MarketUpdate::Quote {
            bid,
            ask,
            bid_size,
            ask_size,
            bid_levels,
            ask_levels,
            ..
        } => {
            let result = match (bid, ask, bid_size, ask_size) {
                (None, None, None, None) if bid_levels.is_empty() && ask_levels.is_empty() => {
                    "empty"
                }
                (None, None, None, None)
                    if bid_levels.iter().chain(ask_levels).all(|level| {
                        level.size > Decimal::ZERO
                            && (Decimal::ZERO..=Decimal::ONE).contains(&level.price)
                            && !polymarket_tradeable_price(level.price)
                    }) =>
                {
                    "non_executable"
                }
                (Some(bid), Some(ask), Some(bid_size), Some(ask_size))
                    if bid <= ask
                        && polymarket_tradeable_price(*bid)
                        && polymarket_tradeable_price(*ask)
                        && *bid_size > Decimal::ZERO
                        && *ask_size > Decimal::ZERO =>
                {
                    "executable"
                }
                (Some(price), None, Some(size), None) | (None, Some(price), None, Some(size))
                    if polymarket_tradeable_price(*price) && *size > Decimal::ZERO =>
                {
                    "one_sided"
                }
                _ => "incomplete",
            };
            Some(("success", result))
        }
        MarketUpdate::QuoteCollectionFailure { .. } => Some(("failure", "api_failure")),
        _ => None,
    }
}

impl MarketUpdateLogWriter {
    fn create_with_policy(
        path: impl AsRef<Path>,
        limits: RecordingLimits,
        rotate_seconds: Option<u64>,
        seal_policy: Option<TapeSealPolicy>,
    ) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_real_directory(parent).map_err(io::Error::other)?;
            }
        }

        if path.exists() {
            let rotated = rotation_path(&path);
            warn!(
                original = %path.display(),
                rotated = %rotated.display(),
                "Recording path already exists; rotating previous file to avoid data loss",
            );
            fs::rename(&path, &rotated)?;
            let _ = sync_parent_dir(&path);
        }

        let file = File::create(&path)?;
        info!(path = %path.display(), "Recording market updates to NDJSON log");

        Ok(Self {
            path,
            writer: BufWriter::with_capacity(64 * 1024, file),
            next_sequence: 0,
            pending_records: 0,
            bytes_written: 0,
            limits,
            rotate_seconds,
            rotation_bucket: rotation_bucket(rotate_seconds),
            rotation_retry_after: None,
            seal_policy,
            seal_builder: seal_policy.map(|_| MarketTapeManifestBuilder::new()),
            line_buffer: Vec::with_capacity(4096),
            last_cache_advice_bytes: 0,
            last_recorded_at: None,
            skipped_updates: 0,
            gap_recorded: false,
        })
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "live tape writer stamps recorded_at from wall clock with monotonic clamp"
    )]
    fn next_recorded_at(&mut self) -> DateTime<Utc> {
        let now = Utc::now();
        let monotonic = match self.last_recorded_at {
            Some(previous) if now < previous => previous,
            _ => now,
        };
        self.last_recorded_at = Some(monotonic);
        monotonic
    }

    pub(crate) fn append_gap(&mut self, skipped_updates: u64) -> io::Result<()> {
        self.skipped_updates = self.skipped_updates.saturating_add(skipped_updates);
        // One marker already marks this whole tape uncertain. Bound metadata
        // even when repeated lag leaves every resumed quote ineligible.
        if self.gap_recorded {
            return Ok(());
        }
        let recorded_at = self.next_recorded_at();
        let record = RecordedTapeRecord::Gap {
            sequence: self.next_sequence,
            recorded_at,
            gap: RecordedGap::BroadcastLag {
                skipped_updates: self.skipped_updates,
            },
        };
        self.line_buffer.clear();
        serde_json::to_writer(&mut self.line_buffer, &record).map_err(io::Error::other)?;
        self.line_buffer.push(b'\n');
        // Integrity evidence must survive filters and data limits. Never seal
        // a tape with uncertain lifecycle state as a complete market dataset.
        self.seal_builder = None;
        self.writer.write_all(&self.line_buffer)?;
        self.bytes_written += u64::try_from(self.line_buffer.len()).unwrap_or(u64::MAX);
        self.next_sequence += 1;
        self.gap_recorded = true;
        self.flush()
    }

    fn append(&mut self, update: &MarketUpdate) -> io::Result<AppendOutcome> {
        if self
            .limits
            .max_records
            .is_some_and(|max_records| self.next_sequence >= max_records)
        {
            self.flush()?;
            return Ok(AppendOutcome::LimitReached);
        }

        let collection_result = quote_collection_result(update);
        let recorded_at = self.next_recorded_at();
        let record = BorrowedRecord {
            sequence: self.next_sequence,
            recorded_at,
            update: BorrowedUpdate {
                update,
                request_status: collection_result.map(|value| value.0),
                collection_result: collection_result.map(|value| value.1),
            },
        };
        self.line_buffer.clear();
        serde_json::to_writer(&mut self.line_buffer, &record).map_err(io::Error::other)?;
        self.line_buffer.push(b'\n');

        if self.bytes_written > 0
            && self.limits.max_bytes.is_some_and(|max_bytes| {
                self.bytes_written + u64::try_from(self.line_buffer.len()).unwrap_or(u64::MAX)
                    > max_bytes
            })
        {
            self.flush()?;
            return Ok(AppendOutcome::LimitReached);
        }

        self.writer.write_all(&self.line_buffer)?;
        self.bytes_written += u64::try_from(self.line_buffer.len()).unwrap_or(u64::MAX);
        self.pending_records += 1;
        if let Some(mut builder) = self.seal_builder.take() {
            let observed = match update {
                MarketUpdate::Quote {
                    token_id,
                    bid,
                    ask,
                    bid_size,
                    ask_size,
                    bid_levels,
                    ask_levels,
                    ts,
                } => builder.observe_typed_quote(
                    self.next_sequence,
                    recorded_at,
                    recorded_at,
                    TapeQuote {
                        token_id,
                        source_at: *ts,
                        bid: *bid,
                        ask: *ask,
                        bid_size: *bid_size,
                        ask_size: *ask_size,
                        collection_result: collection_result.expect("quote collection status").1,
                    },
                    bid_levels.iter().map(|level| (level.price, level.size)),
                    ask_levels.iter().map(|level| (level.price, level.size)),
                ),
                _ => {
                    let value = serde_json::to_value(&record).map_err(io::Error::other)?;
                    builder.observe(&value, recorded_at)
                }
            };
            if let Err(error) = observed {
                warn!(
                    path = %self.path.display(),
                    error = %error,
                    "Incremental tape validation failed; closed tape will use uploader full-scan fallback",
                );
            } else {
                self.seal_builder = Some(builder);
            }
        }
        self.next_sequence += 1;

        let is_lifecycle = matches!(
            update,
            MarketUpdate::EventDiscovered { .. } | MarketUpdate::EventExpired { .. }
        );

        if self.pending_records >= FLUSH_EVERY_RECORDS || is_lifecycle {
            self.flush()?;
        }

        Ok(AppendOutcome::Written)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "live tape writer checks rotation retry deadline against wall clock"
    )]
    fn rotation_due(&self) -> bool {
        self.rotation_bucket != rotation_bucket(self.rotate_seconds)
            && self
                .rotation_retry_after
                .is_none_or(|retry_after| Utc::now() >= retry_after)
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        self.pending_records = 0;
        let cold_bytes = self.bytes_written.saturating_sub(TAPE_CACHE_WINDOW_BYTES);
        if cold_bytes > 0
            && self
                .bytes_written
                .saturating_sub(self.last_cache_advice_bytes)
                >= TAPE_CACHE_WINDOW_BYTES
        {
            if let Err(error) = evict_clean_page_cache(self.writer.get_ref(), cold_bytes) {
                warn!(error = %error, "Could not release cold tape cache pages");
            }
            self.last_cache_advice_bytes = self.bytes_written;
        }
        Ok(())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "live tape writer schedules rotation retry backoff from wall clock"
    )]
    fn rotate(&mut self) -> io::Result<Option<PathBuf>> {
        self.flush()?;
        self.writer.get_ref().sync_all()?;
        let rotated = rotation_path(&self.path);
        let prefix = format!(
            ".{}.rotate.",
            self.path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("recording")
        );
        let temp_policy = WritePolicy::default()
            .with_mode(TAPE_FILE_MODE)
            .with_sync_parent(false)
            .with_reject_symlink(true);
        let temp = match create_temp_sibling(&self.path, &prefix, temp_policy) {
            Ok(temp) => temp,
            Err(error) => {
                self.rotation_retry_after = Some(Utc::now() + chrono::Duration::minutes(1));
                warn!(
                    path = %self.path.display(),
                    error = %error,
                    "Could not stage the next market-update tape; continuing the active tape",
                );
                return Ok(None);
            }
        };
        let (file, temp_path) = temp.into_parts();
        if let Err(error) = fs::rename(&self.path, &rotated) {
            drop(temp_path);
            self.rotation_retry_after = Some(Utc::now() + chrono::Duration::minutes(1));
            warn!(
                path = %self.path.display(),
                error = %error,
                "Could not rotate market-update tape; continuing the active tape",
            );
            return Ok(None);
        }
        if let Err(publish_error) = fs::rename(&temp_path, &self.path) {
            if let Err(rollback_error) = fs::rename(&rotated, &self.path) {
                return Err(io::Error::other(format!(
                    "failed to publish rotated tape: {publish_error}; rollback failed: {rollback_error}"
                )));
            }
            drop(temp_path);
            self.rotation_retry_after = Some(Utc::now() + chrono::Duration::minutes(1));
            warn!(
                path = %self.path.display(),
                error = %publish_error,
                "Could not publish the next market-update tape; restored and continuing the active tape",
            );
            return Ok(None);
        }
        let _ = temp_path.keep();
        let _ = sync_parent_dir(&self.path);
        if let Err(error) = evict_clean_page_cache(self.writer.get_ref(), 0) {
            warn!(error = %error, "Could not release closed tape cache pages");
        }
        self.writer = BufWriter::with_capacity(64 * 1024, file);
        self.next_sequence = 0;
        self.pending_records = 0;
        self.bytes_written = 0;
        self.last_cache_advice_bytes = 0;
        self.last_recorded_at = None;
        self.rotation_bucket = rotation_bucket(self.rotate_seconds);
        self.rotation_retry_after = None;
        if let (Some(builder), Some(policy)) = (self.seal_builder.take(), self.seal_policy) {
            match write_tape_seal(&rotated, builder, policy) {
                Ok(seal) => info!(
                    source = %rotated.display(),
                    seal = %seal.display(),
                    "Sealed rotated market-update tape",
                ),
                Err(error) => warn!(
                    source = %rotated.display(),
                    error = %error,
                    "Could not seal rotated tape; uploader will use full-scan fallback",
                ),
            }
        }
        self.seal_builder = self.seal_policy.map(|_| MarketTapeManifestBuilder::new());
        self.gap_recorded = false;
        if self.skipped_updates > 0 {
            // Rotation cannot recover a discovery or expiry that the ring lost.
            self.append_gap(0)?;
        }
        info!(
            active = %self.path.display(),
            rotated = %rotated.display(),
            "Rotated market-update tape without restarting the feed",
        );
        Ok(Some(rotated))
    }
}

impl Drop for MarketUpdateLogWriter {
    fn drop(&mut self) {
        if let Err(error) = self.flush() {
            warn!(
                path = %self.path.display(),
                error = %error,
                "Failed to flush market-update log on drop",
            );
        }
    }
}

/// Wraps a feed and appends filtered updates plus broadcast-lag gap markers to NDJSON.
pub struct RecordingFeed<F> {
    inner: F,
    pub(crate) writer: Option<MarketUpdateLogWriter>,
    policy: RecordingPolicy,
    last_quote_recorded_at: HashMap<String, DateTime<Utc>>,
    pub(crate) event_tokens: HashMap<String, [String; 2]>,
    pub(crate) quote_token_end_times: HashMap<String, DateTime<Utc>>,
    pub(crate) active_event_updates: HashMap<String, MarketUpdate>,
    pending_failed_quote_tokens: HashMap<String, DateTime<Utc>>,
    pub(crate) pending_skipped_updates: Arc<AtomicU64>,
}

impl<F> RecordingFeed<F> {
    pub fn new(inner: F, path: impl AsRef<Path>) -> io::Result<Self> {
        Self::with_policy(inner, path, RecordingPolicy::default())
    }

    pub fn with_policy(
        inner: F,
        path: impl AsRef<Path>,
        policy: RecordingPolicy,
    ) -> io::Result<Self> {
        let path = path.as_ref();
        let seal_policy = (path.file_name().and_then(|value| value.to_str())
            == Some("market-updates.ndjson")
            && policy.event_scoped_quotes)
            .then_some(TapeSealPolicy);
        Ok(Self {
            inner,
            writer: Some(MarketUpdateLogWriter::create_with_policy(
                path,
                policy.limits,
                policy.rotate_seconds,
                seal_policy,
            )?),
            policy,
            last_quote_recorded_at: HashMap::new(),
            event_tokens: HashMap::new(),
            quote_token_end_times: HashMap::new(),
            active_event_updates: HashMap::new(),
            pending_failed_quote_tokens: HashMap::new(),
            pending_skipped_updates: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Persist any pending broadcast-lag marker and flush buffered bytes on graceful shutdown.
    pub fn finish_graceful_shutdown(&mut self) -> io::Result<()> {
        let skipped_updates = self.pending_skipped_updates.swap(0, Ordering::Relaxed);
        if let Some(writer) = self.writer.as_mut() {
            if skipped_updates > 0 {
                writer.append_gap(skipped_updates)?;
            } else {
                writer.flush()?;
            }
        }
        Ok(())
    }

    fn prepare_recorded_update<'a>(
        &mut self,
        update: &'a MarketUpdate,
    ) -> Option<Cow<'a, MarketUpdate>> {
        if !self.policy.include_kinds.is_empty()
            && !self
                .policy
                .include_kinds
                .iter()
                .any(|kind| kind.matches(update))
        {
            return None;
        }

        match update {
            MarketUpdate::EventDiscovered { event_id, .. } => {
                self.active_event_updates
                    .insert(event_id.to_string(), update.clone());
            }
            MarketUpdate::EventExpired { event_id, .. } => {
                self.active_event_updates.remove(event_id.as_ref());
            }
            _ => {}
        }

        if self.policy.event_scoped_quotes {
            match update {
                MarketUpdate::EventDiscovered {
                    event_id,
                    up_token,
                    down_token,
                    end_time,
                    ..
                } => {
                    let tokens = [up_token.to_string(), down_token.to_string()];
                    for token in &tokens {
                        self.quote_token_end_times.insert(token.clone(), *end_time);
                    }
                    self.event_tokens.insert(event_id.to_string(), tokens);
                }
                MarketUpdate::EventExpired { event_id, .. } => {
                    if let Some(tokens) = self.event_tokens.remove(event_id.as_ref()) {
                        for token in tokens {
                            self.quote_token_end_times.remove(&token);
                        }
                    }
                }
                MarketUpdate::Quote { token_id, ts, .. }
                | MarketUpdate::QuoteCollectionFailure { token_id, ts, .. }
                    if !self
                        .quote_token_end_times
                        .get(token_id.as_ref())
                        .is_some_and(|end_time| *ts <= *end_time) =>
                {
                    return None;
                }
                _ => {}
            }
        }

        match update {
            MarketUpdate::QuoteCollectionFailure { token_id, ts, .. } => {
                self.pending_failed_quote_tokens
                    .insert(token_id.to_string(), *ts);
            }
            MarketUpdate::Quote {
                token_id,
                bid,
                ask,
                bid_size,
                ask_size,
                bid_levels,
                ask_levels,
                ts,
            } => {
                let matches_synthetic_pair = self
                    .pending_failed_quote_tokens
                    .remove(token_id.as_ref())
                    .is_some_and(|failure_ts| failure_ts == *ts);
                if matches_synthetic_pair
                    && bid.is_none()
                    && ask.is_none()
                    && bid_size.is_none()
                    && ask_size.is_none()
                    && bid_levels.is_empty()
                    && ask_levels.is_empty()
                {
                    return None;
                }
            }
            _ => {}
        }

        if let MarketUpdate::Quote { token_id, ts, .. } = update {
            if let Some(sample_ms) = self.policy.quote_sample_ms.filter(|value| *value > 0) {
                let sample_ms = i64::try_from(sample_ms).unwrap_or(i64::MAX);
                if self
                    .last_quote_recorded_at
                    .get(token_id.as_ref())
                    .is_some_and(|last| *ts < *last + chrono::Duration::milliseconds(sample_ms))
                {
                    return None;
                }
                self.last_quote_recorded_at
                    .insert(token_id.to_string(), *ts);
            }
        }

        if let Some(depth) = self.policy.quote_depth_levels {
            if let MarketUpdate::Quote {
                bid_levels,
                ask_levels,
                ..
            } = update
            {
                if bid_levels.len() <= depth && ask_levels.len() <= depth {
                    return Some(Cow::Borrowed(update));
                }
                let mut recorded = update.clone();
                let MarketUpdate::Quote {
                    bid_levels,
                    ask_levels,
                    ..
                } = &mut recorded
                else {
                    unreachable!()
                };
                bid_levels.truncate(depth);
                ask_levels.truncate(depth);
                return Some(Cow::Owned(recorded));
            }
        }
        Some(Cow::Borrowed(update))
    }

    fn snapshot_active_event_checkpoints(&self) -> Vec<(String, MarketUpdate)> {
        snapshot_event_checkpoints(&self.active_event_updates)
    }
}

fn snapshot_event_checkpoints(
    active_event_updates: &HashMap<String, MarketUpdate>,
) -> Vec<(String, MarketUpdate)> {
    let mut checkpoints = active_event_updates
        .iter()
        .map(|(event_id, update)| (event_id.clone(), update.clone()))
        .collect::<Vec<_>>();
    checkpoints.sort_by(|left, right| left.0.cmp(&right.0));
    checkpoints
}

impl<F> Drop for RecordingFeed<F> {
    fn drop(&mut self) {
        let skipped_updates = self.pending_skipped_updates.swap(0, Ordering::Relaxed);
        if skipped_updates > 0 {
            if let Some(writer) = self.writer.as_mut() {
                if let Err(error) = writer.append_gap(skipped_updates) {
                    error!(error = %error, "Could not persist broadcast gap on recorder drop");
                }
            }
        }
    }
}

#[async_trait]
impl<F> Feed for RecordingFeed<F>
where
    F: Feed,
{
    async fn next(&mut self) -> Option<MarketUpdate> {
        let update =
            capture_recording_lag(Arc::clone(&self.pending_skipped_updates), self.inner.next())
                .await;
        let skipped_updates = self.pending_skipped_updates.swap(0, Ordering::Relaxed);
        if skipped_updates > 0 {
            if let Some(writer) = self.writer.as_mut() {
                if let Err(error) = writer.append_gap(skipped_updates) {
                    error!(
                        path = %writer.path.display(),
                        error = %error,
                        "Could not persist broadcast gap; closing recording feed",
                    );
                    self.writer = None;
                    return None;
                }
            }
        }
        let update = update?;
        let rotation_due = self
            .writer
            .as_ref()
            .is_some_and(MarketUpdateLogWriter::rotation_due);
        let include_event_checkpoints = self.policy.include_kinds.is_empty()
            || self
                .policy
                .include_kinds
                .contains(&RecordingKind::EventDiscovered);
        let near_size_limit = self.policy.rotate_on_limit
            && self.writer.as_ref().is_some_and(|writer| {
                let near_bytes = writer.limits.max_bytes.is_some_and(|max_bytes| {
                    writer.bytes_written
                        >= max_bytes.saturating_sub(SIZE_ROTATION_SNAPSHOT_MARGIN_BYTES)
                });
                let near_records = writer.limits.max_records.is_some_and(|max_records| {
                    writer.next_sequence.saturating_add(1) >= max_records
                });
                near_bytes || near_records
            });
        let lifecycle_boundary = matches!(
            &update,
            MarketUpdate::EventDiscovered { .. } | MarketUpdate::EventExpired { .. }
        );
        let lifecycle_limit_configured = self.policy.rotate_on_limit
            && lifecycle_boundary
            && self.writer.as_ref().is_some_and(|writer| {
                writer.limits.max_bytes.is_some() || writer.limits.max_records.is_some()
            });
        let checkpoint_snapshot_captured =
            (rotation_due || near_size_limit || lifecycle_limit_configured)
                && include_event_checkpoints;
        let mut event_checkpoints = if checkpoint_snapshot_captured {
            self.snapshot_active_event_checkpoints()
        } else {
            Vec::new()
        };
        let rotate_on_limit = self.policy.rotate_on_limit;
        let recorded_update = if self.writer.is_some() {
            self.prepare_recorded_update(&update)
        } else {
            None
        };

        let mut recording_error = None;
        let mut limit_reached = false;
        if let Some(writer) = self.writer.as_mut() {
            if rotation_due {
                match writer.rotate() {
                    Ok(Some(_)) => {
                        for (_, checkpoint) in &event_checkpoints {
                            match writer.append(checkpoint) {
                                Ok(AppendOutcome::Written) => {}
                                Ok(AppendOutcome::LimitReached) => {
                                    limit_reached = true;
                                    break;
                                }
                                Err(error) => {
                                    recording_error = Some(error);
                                    break;
                                }
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => recording_error = Some(error),
                }
            }
            if !limit_reached && recording_error.is_none() {
                if let Some(recorded_update) = recorded_update.as_ref() {
                    match writer.append(recorded_update) {
                        Ok(AppendOutcome::Written) => {}
                        Ok(AppendOutcome::LimitReached) if rotate_on_limit => {
                            info!(
                                path = %writer.path.display(),
                                records = writer.next_sequence,
                                bytes = writer.bytes_written,
                                reason = "size_limit",
                                "Market-update tape reached its recording limit; rotating",
                            );
                            match writer.rotate() {
                                Ok(Some(_)) => {
                                    debug_assert!(
                                        checkpoint_snapshot_captured || !lifecycle_boundary
                                    );
                                    if include_event_checkpoints
                                        && !checkpoint_snapshot_captured
                                        && !self.active_event_updates.is_empty()
                                    {
                                        warn!(
                                            path = %writer.path.display(),
                                            "Large non-lifecycle update crossed the size-rotation snapshot margin; recomputing lifecycle checkpoints",
                                        );
                                        event_checkpoints =
                                            snapshot_event_checkpoints(&self.active_event_updates);
                                    }
                                    for (_, checkpoint) in &event_checkpoints {
                                        match writer.append(checkpoint) {
                                            Ok(AppendOutcome::Written) => {}
                                            Ok(AppendOutcome::LimitReached) => {
                                                limit_reached = true;
                                                break;
                                            }
                                            Err(error) => {
                                                recording_error = Some(error);
                                                break;
                                            }
                                        }
                                    }
                                    if !limit_reached && recording_error.is_none() {
                                        match writer.append(recorded_update) {
                                            Ok(AppendOutcome::Written) => {}
                                            Ok(AppendOutcome::LimitReached) => limit_reached = true,
                                            Err(error) => recording_error = Some(error),
                                        }
                                    }
                                }
                                Ok(None) => limit_reached = true,
                                Err(error) => recording_error = Some(error),
                            }
                        }
                        Ok(AppendOutcome::LimitReached) => limit_reached = true,
                        Err(error) => recording_error = Some(error),
                    }
                }
            }
        }

        if limit_reached {
            if let Some(writer) = self.writer.as_ref() {
                info!(
                    path = %writer.path.display(),
                    records = writer.next_sequence,
                    bytes = writer.bytes_written,
                    "Market-update recording limit reached; preserving bounded tape",
                );
            }
            self.writer = None;
        } else if let Some(error) = recording_error {
            error!(error = %error, "Market-update recording failed; disabling tape writer");
            self.writer = None;
        }

        Some(update)
    }
}

/// Strict tape reader that fails closed on any broadcast-lag gap record.
pub struct RecordedFeed {
    updates: VecDeque<MarketUpdate>,
}

impl RecordedFeed {
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, RecordedFeedError> {
        let path = path.as_ref().to_path_buf();
        let file = File::open(&path).map_err(|source| RecordedFeedError::Open {
            path: path.clone(),
            source,
        })?;
        let reader = BufReader::new(file);
        let mut updates = VecDeque::new();
        for (idx, line) in reader.lines().enumerate() {
            let line = line.map_err(|source| RecordedFeedError::Read {
                path: path.clone(),
                source,
            })?;
            if line.trim().is_empty() {
                continue;
            }
            let record = serde_json::from_str::<RecordedTapeRecord>(&line).map_err(|source| {
                RecordedFeedError::Parse {
                    path: path.clone(),
                    line: idx + 1,
                    source,
                }
            })?;
            match record {
                RecordedTapeRecord::Update(record) => updates.push_back(record.update),
                RecordedTapeRecord::Gap {
                    sequence,
                    gap: RecordedGap::BroadcastLag { skipped_updates },
                    ..
                } => {
                    return Err(RecordedFeedError::Gap {
                        path,
                        sequence,
                        skipped_updates,
                    });
                }
            }
        }
        Ok(Self { updates })
    }
}

#[async_trait]
impl Feed for RecordedFeed {
    async fn next(&mut self) -> Option<MarketUpdate> {
        self.updates.pop_front()
    }
}
