use anyhow::{bail, Context};
use clap::Parser;
use data::binance_market_tape::{
    AggregateTrade, AggregateTradeSequenceValidator, BookTicker, DepthSourceClock,
    DepthSequenceGap, DepthSourceClockSequenceValidator, ForceOrder, RawTrade,
    RawTradeSequenceValidator, MAX_SOURCE_DELAY_MS,
};
use data::binance_market_tape_artifact::{
    seal_binance_market_tape_triplet, verify_binance_market_tape_for_strict_gate,
    verify_binance_market_tape_with_required_trade_summaries,
    BinanceAggregateTradeContinuityVerifier, BinanceMarketTapeTriplet,
    BinanceMarketTapeTrustAnchor, BinanceRawTradeContinuityVerifier,
};
use futures::{SinkExt, StreamExt};
use hft_research_manifest::binance::Market;
use hft_collector::lob_archiver::{
    bounded_log_error, checkpoint_event, command_status_with_timeout, files_with_suffix,
    read_upload_status,
    recover_parts_from_paths, segment_partition, send_or_shutdown, sha256_file, write_health,
    LobHealthReport,
    write_success_marker, write_upload_status, DepthDiff, OrderBookState, PendingBudget,
    QueueHealth, Segment, SegmentArtifacts, SegmentConfig, SendOutcome, SequenceGap, UploadStatus,
    MAX_RECOVERY_ROW_BYTES, RAW_SCHEMA,
};
#[cfg(test)]
use hft_collector::lob_archiver::recover_parts;
use hft_collector::polymarket_upload::ExclusiveTempDir;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::future::Future;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{error, info, warn};

const BUILD_SOURCE_REVISION: &str = match option_env!("MONDAY_SOURCE_REVISION") {
    Some(revision) => revision,
    None => "unbound-source-revision",
};
const USDM_TOP100_LOB_DATASET: &str = "usdm_perpetual_top100_lob";
const USDM_TOP100_LOB_TRADE_DATASET: &str = "usdm_perpetual_top100_lob_trade";
const USDM_TOP100_LOB_TRADE_SHADOW_DATASET: &str =
    "usdm_perpetual_top100_lob_trade_rust_shadow";

#[derive(Debug, Parser)]
#[command(name = "binance-lob-archiver", version = BUILD_SOURCE_REVISION)]
struct Args {
    #[arg(long, conflicts_with_all = ["self_test", "upload_only", "recover_parts_only", "verify_segment"])]
    audit_archive_index: Option<PathBuf>,

    #[arg(long)]
    self_test: bool,

    #[arg(long, conflicts_with_all = ["self_test", "verify_segment"])]
    upload_only: bool,

    #[arg(
        long,
        conflicts_with_all = ["self_test", "upload_only", "verify_segment"]
    )]
    recover_parts_only: bool,

    #[arg(
        long,
        conflicts_with_all = ["self_test", "upload_only", "recover_parts_only"],
        requires_all = ["segment_content_sha256", "segment_manifest_sha256"]
    )]
    verify_segment: Vec<PathBuf>,

    #[arg(long, requires = "verify_segment")]
    segment_content_sha256: Vec<String>,

    #[arg(long, requires = "verify_segment")]
    segment_manifest_sha256: Vec<String>,

    #[arg(long, requires = "verify_segment")]
    require_lob_continuity: bool,

    #[arg(
        long,
        requires = "verify_segment",
        conflicts_with = "require_lob_continuity"
    )]
    verify_aggregate_trade_continuity: bool,

    #[arg(
        long,
        requires = "verify_segment",
        conflicts_with_all = ["require_lob_continuity", "verify_aggregate_trade_continuity"]
    )]
    verify_raw_trade_continuity: bool,
}

#[derive(Debug, Clone)]
struct Config {
    dynamic_symbols: bool,
    market: Market,
    dataset: String,
    shard_id: String,
    symbols: Vec<String>,
    security_token_symbols: Vec<String>,
    excluded_symbols: Arc<RwLock<BTreeSet<String>>>,
    ws_shard_size: usize,
    usdm_book_ticker_shard_size: usize,
    snapshot_limit: u64,
    snapshot_requests_per_second: f64,
    snapshot_producers: usize,
    segment_seconds: u64,
    spool_dir: PathBuf,
    max_buffered_diffs: usize,
    max_pending_diffs: usize,
    stall_timeout: Duration,
    sync_timeout: Duration,
    snapshot_retry_attempts: usize,
    rest_base: String,
    oss_bucket: String,
    oss_endpoint: String,
    oss_region: String,
    aliyun_profile: String,
    zstd_timeout: Duration,
    oss_copy_timeout: Duration,
}

#[derive(Debug, Clone)]
struct UploadConfig {
    spool_dir: PathBuf,
    oss_bucket: String,
    oss_endpoint: String,
    oss_region: String,
    aliyun_profile: String,
    oss_copy_timeout: Duration,
}

const UPLOADED_CLEANUP_SCHEMA: &str = "monday.binance_lob.uploaded_cleanup.v1";
const UPLOADED_CLEANUP_SUFFIX: &str = ".uploaded-cleanup.json";
const UPLOADED_CLEANUP_TMP_SUFFIX: &str = ".uploaded-cleanup.json.tmp";
const OSS_READBACK_ATTEMPTS: usize = 3;
const OSS_READBACK_RETRY_DELAY: Duration = Duration::from_secs(1);
const SPOOL_LOCK_FILE: &str = ".binance-lob-archiver.lock";
const INCOMPLETE_SEGMENT_SUFFIXES: [&str; 3] = [".jsonl.part", ".zst.tmp", ".part.corrupt"];
const SUBSCRIPTION_PROOF_ID: u64 = 1;
const SUBSCRIPTION_PROOF_TIMEOUT: Duration = Duration::from_secs(20);
// Non-depth Binance streams can be quiet between updates; keep their reconnect
// liveness bounded without forcing 60s disconnects on sparse shards.
const SPARSE_STREAM_STALL_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_RECONNECT_PROOF_BUFFERED_EVENTS: usize = 16_384;
/// Raw trade and bookTicker shards sustain a much higher message rate than
/// depth@100ms, aggTrade, or forceOrder shards (hot symbols burst into the
/// 10^2-10^3 msgs/s range), so their reconnect subscription-proof window needs
/// a larger per-shard buffer: 4x the low-rate budget covers the 20s proof
/// timeout at ~3.2k msgs/s while still failing closed on a runaway shard.
const MAX_RECONNECT_PROOF_BUFFERED_HIGH_RATE_EVENTS: usize = 65_536;
/// Extra archive-queue backlog per high-rate shard. The rotation barrier
/// gather can stall the consumer for up to the stall timeout while producers
/// keep capturing, so each high-rate shard adds its own burst load on top of
/// MAX_BUFFERED_DIFFS, subject to the global archive-queue cap.
const HIGH_RATE_SHARD_QUEUE_BACKLOG: usize = 65_536;
/// Bound total queue slots independently of catalog size and configured backlog.
/// Saturation retains lossless backpressure and the existing watchdog stop path.
const MAX_ARCHIVE_QUEUE_CAPACITY: usize = 1_048_576;

#[derive(Debug, Clone)]
struct StreamShard {
    url: String,
    streams: BTreeSet<String>,
}

impl StreamShard {
    fn is_high_rate(&self) -> bool {
        self.streams
            .iter()
            .any(|stream| stream.ends_with("@trade") || stream.ends_with("@bookTicker"))
    }

    fn reconnect_proof_buffer_budget(&self) -> usize {
        if self.is_high_rate() {
            MAX_RECONNECT_PROOF_BUFFERED_HIGH_RATE_EVENTS
        } else {
            MAX_RECONNECT_PROOF_BUFFERED_EVENTS
        }
    }

    fn stall_timeout(&self, configured: Duration) -> Duration {
        let depth_only = !self.streams.is_empty()
            && self.streams.iter().all(|stream| stream.contains("@depth"));
        if !depth_only && configured < SPARSE_STREAM_STALL_TIMEOUT {
            SPARSE_STREAM_STALL_TIMEOUT
        } else {
            configured
        }
    }
}

const UNKNOWN_ELAPSED_MS: u64 = u64::MAX;

#[derive(Debug)]
struct ProducerDiagnosticState {
    producer_id: usize,
    url: String,
    streams: Vec<String>,
    last_received_ms: AtomicU64,
    last_enqueued_ms: AtomicU64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProducerDiagnosticSnapshot {
    producer_id: usize,
    url: String,
    streams: Vec<String>,
    frame_age_ms: Option<u64>,
    enqueued_age_ms: Option<u64>,
}

#[derive(Debug, Default)]
struct ProducerDiagnostics {
    producers: RwLock<Vec<ProducerDiagnosticState>>,
}

impl ProducerDiagnostics {
    #[cfg(test)]
    fn new(shards: &[StreamShard]) -> Self {
        Self {
            producers: RwLock::new(
                shards
                    .iter()
                    .enumerate()
                    .map(|(producer_id, shard)| ProducerDiagnosticState {
                        producer_id,
                        url: shard.url.clone(),
                        streams: shard.streams.iter().cloned().collect(),
                        last_received_ms: AtomicU64::new(UNKNOWN_ELAPSED_MS),
                        last_enqueued_ms: AtomicU64::new(UNKNOWN_ELAPSED_MS),
                    })
                    .collect(),
            ),
        }
    }

    fn reset(&self, shards: &[StreamShard]) {
        let mut producers = self
            .producers
            .write()
            .expect("producer diagnostics lock poisoned");
        *producers = shards
            .iter()
            .enumerate()
            .map(|(producer_id, shard)| ProducerDiagnosticState {
                producer_id,
                url: shard.url.clone(),
                streams: shard.streams.iter().cloned().collect(),
                last_received_ms: AtomicU64::new(UNKNOWN_ELAPSED_MS),
                last_enqueued_ms: AtomicU64::new(UNKNOWN_ELAPSED_MS),
            })
            .collect();
    }

    fn mark_received_at(&self, producer_id: usize, elapsed_ms: u64) {
        if let Some(producer) = self
            .producers
            .read()
            .expect("producer diagnostics lock poisoned")
            .get(producer_id)
        {
            producer
                .last_received_ms
                .store(elapsed_ms, Ordering::Relaxed);
        }
    }

    fn mark_enqueued_at(&self, producer_id: usize, elapsed_ms: u64) {
        if let Some(producer) = self
            .producers
            .read()
            .expect("producer diagnostics lock poisoned")
            .get(producer_id)
        {
            producer
                .last_enqueued_ms
                .store(elapsed_ms, Ordering::Relaxed);
        }
    }

    fn snapshot_at(&self, now_ms: u64) -> Vec<ProducerDiagnosticSnapshot> {
        self.producers
            .read()
            .expect("producer diagnostics lock poisoned")
            .iter()
            .map(|producer| ProducerDiagnosticSnapshot {
                producer_id: producer.producer_id,
                url: producer.url.clone(),
                streams: producer.streams.clone(),
                frame_age_ms: elapsed_age(
                    producer.last_received_ms.load(Ordering::Relaxed),
                    now_ms,
                ),
                enqueued_age_ms: elapsed_age(
                    producer.last_enqueued_ms.load(Ordering::Relaxed),
                    now_ms,
                ),
            })
            .collect()
    }
}

fn elapsed_age(last_elapsed_ms: u64, now_elapsed_ms: u64) -> Option<u64> {
    (last_elapsed_ms != UNKNOWN_ELAPSED_MS).then(|| now_elapsed_ms.saturating_sub(last_elapsed_ms))
}

#[derive(Debug)]
struct SpoolLock {
    _file: std::fs::File,
}

impl SpoolLock {
    fn acquire(spool_dir: &Path) -> anyhow::Result<Self> {
        let path = spool_dir.join(SPOOL_LOCK_FILE);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .with_context(|| format!("failed to open spool lock {}", path.display()))?;
        let metadata = file
            .metadata()
            .with_context(|| format!("failed to inspect spool lock {}", path.display()))?;
        if !metadata.file_type().is_file() {
            anyhow::bail!("spool lock is not a regular file: {}", path.display());
        }
        if let Err(error) = fs4::FileExt::try_lock(&file) {
            let error = std::io::Error::from(error);
            if error.kind() == std::io::ErrorKind::WouldBlock {
                anyhow::bail!("spool is already locked: {}", spool_dir.display());
            }
            return Err(error)
                .with_context(|| format!("failed to lock spool {}", spool_dir.display()));
        }
        Ok(Self { _file: file })
    }

    fn owner(&self) -> anyhow::Result<(u32, u32)> {
        let metadata = self._file.metadata()?;
        Ok((metadata.uid(), metadata.gid()))
    }
}

impl UploadConfig {
    fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            spool_dir: PathBuf::from(env_string("SPOOL_DIR", "/data/monday/spool/binance-lob")),
            oss_bucket: env_string("OSS_BUCKET", "monday-lob-apne1-1045353359"),
            oss_endpoint: env_string("OSS_ENDPOINT", "oss-ap-northeast-1-internal.aliyuncs.com"),
            oss_region: env_string("OSS_REGION", "ap-northeast-1"),
            aliyun_profile: env_string("ALIYUN_PROFILE", "ecs-role"),
            oss_copy_timeout: Duration::from_secs(env_parse("OSS_COPY_TIMEOUT_SECONDS", 300_u64)?),
        })
    }
}

impl From<&Config> for UploadConfig {
    fn from(config: &Config) -> Self {
        Self {
            spool_dir: config.spool_dir.clone(),
            oss_bucket: config.oss_bucket.clone(),
            oss_endpoint: config.oss_endpoint.clone(),
            oss_region: config.oss_region.clone(),
            aliyun_profile: config.aliyun_profile.clone(),
            oss_copy_timeout: config.oss_copy_timeout,
        }
    }
}

impl Config {
    async fn from_env() -> anyhow::Result<Self> {
        if env_string("DEPTH_MODE", "diff") != "diff" {
            anyhow::bail!("snapshot reconciliation requires DEPTH_MODE=diff");
        }
        let market: Market = env_string("MARKET", "spot")
            .parse()
            .map_err(anyhow::Error::msg)?;
        let rest_base = env::var("BINANCE_REST_BASE").unwrap_or_else(|_| match market {
            Market::Spot => "https://data-api.binance.vision".into(),
            Market::Usdm => "https://fapi.binance.com".into(),
        });
        let setting = env_string("SYMBOLS", "btcusdt");
        let catalog = if setting.eq_ignore_ascii_case("ALL") {
            discover_symbols(market, &rest_base).await?
        } else {
            SymbolCatalog {
                symbols: setting
                    .split(',')
                    .map(|symbol| symbol.trim().to_ascii_uppercase())
                    .filter(|symbol| !symbol.is_empty())
                    .collect(),
                security_token_symbols: Vec::new(),
                excluded_symbols: Vec::new(),
            }
        };
        if catalog.symbols.is_empty() {
            anyhow::bail!("SYMBOLS must not be empty");
        }
        let dataset = env_string("DATASET", &format!("{}_all", market.as_str()));
        validate_dataset_contract(market, &dataset, &catalog.symbols)?;
        Ok(Self {
            dynamic_symbols: setting.eq_ignore_ascii_case("ALL"),
            market,
            dataset,
            shard_id: env_string("SHARD_ID", "all"),
            symbols: catalog.symbols,
            security_token_symbols: catalog.security_token_symbols,
            excluded_symbols: Arc::new(RwLock::new(catalog.excluded_symbols.into_iter().collect())),
            ws_shard_size: env_parse("WS_SHARD_SIZE", 100_usize)?.max(1),
            usdm_book_ticker_shard_size: env_parse(
                "USDM_BOOK_TICKER_SHARD_SIZE",
                20_usize,
            )?
            .max(1),
            snapshot_limit: env_parse("SNAPSHOT_LIMIT", 100_u64)?,
            snapshot_requests_per_second: env_parse("SNAPSHOT_REQUESTS_PER_SECOND", 15_f64)?,
            snapshot_producers: env_parse("SNAPSHOT_PRODUCERS", 8_usize)?.max(1),
            segment_seconds: env_parse("SEGMENT_SECONDS", 3600_u64)?.max(60),
            spool_dir: PathBuf::from(env_string("SPOOL_DIR", "/data/monday/spool/binance-lob")),
            max_buffered_diffs: env_parse("MAX_BUFFERED_DIFFS", 250_000_usize)?.max(1),
            max_pending_diffs: env_parse("MAX_PENDING_DIFFS_TOTAL", 250_000_usize)?.max(1),
            stall_timeout: Duration::from_secs(env_parse("STALL_TIMEOUT_SECONDS", 60_u64)?),
            sync_timeout: Duration::from_secs(env_parse("SYNC_TIMEOUT_SECONDS", 120_u64)?),
            snapshot_retry_attempts: env_parse("SNAPSHOT_RETRY_ATTEMPTS", 6_usize)?.max(1),
            rest_base,
            oss_bucket: env_string("OSS_BUCKET", "monday-lob-apne1-1045353359"),
            oss_endpoint: env_string("OSS_ENDPOINT", "oss-ap-northeast-1-internal.aliyuncs.com"),
            oss_region: env_string("OSS_REGION", "ap-northeast-1"),
            aliyun_profile: env_string("ALIYUN_PROFILE", "ecs-role"),
            zstd_timeout: Duration::from_secs(env_parse("ZSTD_TIMEOUT_SECONDS", 300_u64)?),
            oss_copy_timeout: Duration::from_secs(env_parse("OSS_COPY_TIMEOUT_SECONDS", 300_u64)?),
        })
    }

    /// Declared per-symbol stream-type list carried by the v2 tape manifest
    /// and repeated by every session_start row. Spot keeps the full tape;
    /// USD-M Top100 emits depth only, while the legacy full-tape dataset keeps
    /// its recorded five stream families.
    fn stream_types(&self) -> Vec<String> {
        stream_types_for_dataset(self.market, &self.dataset)
    }

    fn catalog_changed(&self, catalog: &SymbolCatalog) -> bool {
        self.dynamic_symbols && (self.active_symbols().into_iter().collect::<BTreeSet<_>>()
            != catalog.symbols.iter().cloned().collect::<BTreeSet<_>>()
            || self.security_token_symbols.iter().collect::<BTreeSet<_>>()
                != catalog.security_token_symbols.iter().collect::<BTreeSet<_>>())
    }

    fn with_catalog(&self, catalog: SymbolCatalog) -> anyhow::Result<Self> {
        anyhow::ensure!(!catalog.symbols.is_empty(), "refreshed catalog is empty");
        validate_dataset_contract(self.market, &self.dataset, &catalog.symbols)?;
        let mut updated = self.clone();
        updated.symbols = catalog.symbols;
        updated.security_token_symbols = catalog.security_token_symbols;
        updated.excluded_symbols = Arc::new(RwLock::new(catalog.excluded_symbols.into_iter().collect()));
        Ok(updated)
    }

    fn segment_config(&self) -> SegmentConfig {
        SegmentConfig {
            spool_dir: self.spool_dir.clone(),
            market: self.market,
            dataset: self.dataset.clone(),
            shard_id: self.shard_id.clone(),
            symbols: self.active_symbols(),
            security_token_symbols: self.security_token_symbols.clone(),
            excluded_symbols: self.excluded_symbols(),
            snapshot_limit: self.snapshot_limit,
            zstd_timeout: self.zstd_timeout,
            stream_types: self.stream_types(),
        }
    }

    fn stream_shards(&self) -> Vec<StreamShard> {
        let symbols = self.active_symbols();
        let mut shards = symbols
            .chunks(self.ws_shard_size)
            .flat_map(|symbols| {
                let depth_streams = symbols
                    .iter()
                    .map(|symbol| format!("{}@depth@100ms", symbol.to_ascii_lowercase()))
                    .collect::<BTreeSet<_>>();
                let book_ticker_streams = symbols
                    .iter()
                    .map(|symbol| format!("{}@bookTicker", symbol.to_ascii_lowercase()))
                    .collect::<BTreeSet<_>>();
                let depth = depth_streams.iter().cloned().collect::<Vec<_>>().join("/");
                let book_tickers = book_ticker_streams
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("/");
                match self.market {
                    Market::Spot => {
                        let aggregate_trade_streams = symbols
                            .iter()
                            .map(|symbol| format!("{}@aggTrade", symbol.to_ascii_lowercase()))
                            .collect::<BTreeSet<_>>();
                        let trade_streams = symbols
                            .iter()
                            .map(|symbol| format!("{}@trade", symbol.to_ascii_lowercase()))
                            .collect::<BTreeSet<_>>();
                        let aggregate_trades = aggregate_trade_streams
                            .iter()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("/");
                        let trades = trade_streams.iter().cloned().collect::<Vec<_>>().join("/");
                        vec![
                            StreamShard {
                                url: format!("wss://data-stream.binance.vision/stream?streams={depth}"),
                                streams: depth_streams,
                            },
                            StreamShard {
                                url: format!(
                                    "wss://data-stream.binance.vision/stream?streams={aggregate_trades}"
                                ),
                                streams: aggregate_trade_streams,
                            },
                            StreamShard {
                                url: format!("wss://data-stream.binance.vision/stream?streams={trades}"),
                                streams: trade_streams,
                            },
                            StreamShard {
                                url: format!(
                                    "wss://data-stream.binance.vision/stream?streams={book_tickers}"
                                ),
                                streams: book_ticker_streams,
                            },
                        ]
                    }
                    Market::Usdm if is_usdm_top100_lob_trade_dataset(&self.dataset) => {
                        let aggregate_trade_streams = symbols
                            .iter()
                            .map(|symbol| format!("{}@aggTrade", symbol.to_ascii_lowercase()))
                            .collect::<BTreeSet<_>>();
                        let aggregate_trades = aggregate_trade_streams
                            .iter()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("/");
                        vec![
                            StreamShard {
                                url: format!(
                                    "wss://fstream.binance.com/public/stream?streams={depth}"
                                ),
                                streams: depth_streams,
                            },
                            StreamShard {
                                url: format!(
                                    "wss://fstream.binance.com/market/stream?streams={aggregate_trades}"
                                ),
                                streams: aggregate_trade_streams,
                            },
                        ]
                    }
                    Market::Usdm if is_legacy_usdm_dataset(&self.dataset) => {
                        let aggregate_trade_streams = symbols
                            .iter()
                            .map(|symbol| format!("{}@aggTrade", symbol.to_ascii_lowercase()))
                            .collect::<BTreeSet<_>>();
                        let trade_streams = symbols
                            .iter()
                            .map(|symbol| format!("{}@trade", symbol.to_ascii_lowercase()))
                            .collect::<BTreeSet<_>>();
                        let force_order_streams = symbols
                            .iter()
                            .map(|symbol| format!("{}@forceOrder", symbol.to_ascii_lowercase()))
                            .collect::<BTreeSet<_>>();
                        let aggregate_trades = aggregate_trade_streams
                            .iter()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("/");
                        let trades = trade_streams.iter().cloned().collect::<Vec<_>>().join("/");
                        let force_orders = force_order_streams
                            .iter()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("/");
                        vec![
                            StreamShard {
                                url: format!(
                                    "wss://fstream.binance.com/public/stream?streams={depth}"
                                ),
                                streams: depth_streams,
                            },
                            StreamShard {
                                url: format!(
                                    "wss://fstream.binance.com/market/stream?streams={aggregate_trades}"
                                ),
                                streams: aggregate_trade_streams,
                            },
                            StreamShard {
                                url: format!(
                                    "wss://fstream.binance.com/public/stream?streams={trades}"
                                ),
                                streams: trade_streams,
                            },
                            StreamShard {
                                url: format!(
                                    "wss://fstream.binance.com/market/stream?streams={force_orders}"
                                ),
                                streams: force_order_streams,
                            },
                        ]
                    }
                    Market::Usdm => vec![StreamShard {
                        url: format!(
                            "wss://fstream.binance.com/public/stream?streams={depth}"
                        ),
                        streams: depth_streams,
                    }],
                }
            })
            .collect::<Vec<_>>();
        if self.market == Market::Usdm && is_legacy_usdm_dataset(&self.dataset) {
            shards.extend(
                symbols
                    .chunks(self.usdm_book_ticker_shard_size)
                    .map(|symbols| {
                        let streams = symbols
                            .iter()
                            .map(|symbol| {
                                format!("{}@bookTicker", symbol.to_ascii_lowercase())
                            })
                            .collect::<BTreeSet<_>>();
                        let names = streams.iter().cloned().collect::<Vec<_>>().join("/");
                        StreamShard {
                            url: format!(
                                "wss://fstream.binance.com/public/stream?streams={names}"
                            ),
                            streams,
                        }
                    }),
            );
        }
        shards
    }

    fn active_symbols(&self) -> Vec<String> {
        let excluded = self.excluded_symbols.read().expect("catalog lock poisoned");
        self.symbols
            .iter()
            .filter(|symbol| !excluded.contains(*symbol))
            .cloned()
            .collect()
    }

    /// Partition the active symbols across the configured snapshot producers so
    /// the otherwise-sequential REST snapshot bootstrap runs concurrently. A
    /// single sequential producer tops out near the per-symbol REST round-trip
    /// latency, so 1377 symbols can never sync inside a short shadow segment;
    /// sharding over N producers attacks that latency rather than the request
    /// throttle. Round-robin assignment keeps per-producer work balanced and
    /// never yields an empty shard (the producer count is capped at the symbol
    /// count, which is already checked to be non-empty).
    fn snapshot_producer_symbols(&self) -> Vec<Vec<String>> {
        let symbols = self.active_symbols();
        let producers = self.snapshot_producers.min(symbols.len().max(1));
        let mut shards = vec![Vec::new(); producers];
        for (index, symbol) in symbols.into_iter().enumerate() {
            shards[index % producers].push(symbol);
        }
        shards
    }

    fn excluded_symbols(&self) -> Vec<String> {
        self.excluded_symbols
            .read()
            .expect("catalog lock poisoned")
            .iter()
            .cloned()
            .collect()
    }

    fn exclude_symbol(&self, symbol: &str) {
        self.excluded_symbols
            .write()
            .expect("catalog lock poisoned")
            .insert(symbol.to_owned());
    }

    fn is_excluded(&self, symbol: &str) -> bool {
        self.excluded_symbols
            .read()
            .expect("catalog lock poisoned")
            .contains(symbol)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SymbolCatalog {
    symbols: Vec<String>,
    security_token_symbols: Vec<String>,
    excluded_symbols: Vec<String>,
}

#[derive(Debug)]
struct ValidatedDepth {
    diff: DepthDiff,
    source_clock: DepthSourceClock,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SnapshotRequest {
    symbol: String,
    generation: u64,
}

#[derive(Clone)]
struct SnapshotResyncSender {
    notify: mpsc::Sender<()>,
    pending: Arc<Mutex<BTreeMap<String, u64>>>,
}

struct SnapshotResyncReceiver {
    notify: mpsc::Receiver<()>,
    pending: Arc<Mutex<BTreeMap<String, u64>>>,
}

fn snapshot_resync_channel() -> (SnapshotResyncSender, SnapshotResyncReceiver) {
    let (notify, notified) = mpsc::channel(1);
    let pending = Arc::new(Mutex::new(BTreeMap::new()));
    (
        SnapshotResyncSender {
            notify,
            pending: pending.clone(),
        },
        SnapshotResyncReceiver {
            notify: notified,
            pending,
        },
    )
}

impl SnapshotResyncSender {
    fn enqueue(&self, request: SnapshotRequest) -> anyhow::Result<()> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| anyhow::anyhow!("snapshot resync queue lock poisoned"))?;
        pending
            .entry(request.symbol)
            .and_modify(|generation| *generation = (*generation).max(request.generation))
            .or_insert(request.generation);
        drop(pending);
        match self.notify.try_send(()) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(())) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(())) => {
                anyhow::bail!("snapshot resync queue closed")
            }
        }
    }
}

impl SnapshotResyncReceiver {
    async fn recv(&mut self) -> anyhow::Result<Vec<SnapshotRequest>> {
        self.notify
            .recv()
            .await
            .context("snapshot resync queue closed unexpectedly")?;
        let pending = {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| anyhow::anyhow!("snapshot resync queue lock poisoned"))?;
            std::mem::take(&mut *pending)
        };
        Ok(pending
            .into_iter()
            .map(|(symbol, generation)| SnapshotRequest { symbol, generation })
            .collect())
    }
}

#[derive(Debug)]
enum Event {
    Diff {
        received_at_ns: u64,
        frame: Value,
        depth: Box<ValidatedDepth>,
    },
    AggregateTrade {
        trade: AggregateTrade,
        frame: Value,
    },
    RawTrade {
        trade: RawTrade,
        frame: Value,
    },
    StaleRawTrade {
        trade: RawTrade,
        frame: Value,
        producer_id: usize,
        recv_minus_event_ms: u64,
        event_minus_trade_ms: u64,
        recv_minus_trade_ms: u64,
    },
    BookTicker {
        ticker: BookTicker,
        frame: Value,
    },
    StaleBookTicker {
        ticker: BookTicker,
        frame: Value,
        producer_id: usize,
        receive_minus_event_ms: u64,
    },
    ForceOrder {
        order: ForceOrder,
        frame: Value,
    },
    Snapshot {
        received_at_ns: u64,
        symbol: String,
        generation: u64,
        request_started_at_ns: u64,
        snapshot: Value,
    },
    ExcludeSymbol {
        symbol: String,
        reason: String,
    },
    InitialSnapshotsComplete,
    StreamCoverageVerified {
        shards: Vec<Vec<String>>,
    },
    StreamDisconnected {
        streams: Vec<String>,
        reason: String,
    },
    StreamReconnected {
        streams: Vec<String>,
    },
    RotationBarrier {
        producer_id: usize,
        epoch: u64,
    },
}

#[derive(Debug)]
enum TaskExit {
    Stopped(Option<Event>),
}

#[derive(Debug, PartialEq, Eq)]
enum ProcessAction {
    None,
    Excluded,
    InitialSnapshotsComplete,
    ResyncSnapshots(Vec<SnapshotRequest>),
}

impl ProcessAction {
    fn restarts_capture_session(&self) -> bool {
        matches!(self, Self::Excluded)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RotationBarrierResult {
    Ready {
        initial_snapshots_complete: usize,
        resync_requested: bool,
    },
}

enum ProducerWait<T> {
    Ready(T),
    PauseRequested,
    Stopped,
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum RotationPhase {
    Idle,
    Connect,
    ProofWrite,
    ProofRead,
    MarketRead,
    EventSend,
    RateLock,
    RateTick,
    SnapshotFetch,
    SnapshotIdle,
    BarrierSend,
    Resume,
}

impl RotationPhase {
    fn name(value: u8) -> &'static str {
        match value {
            1 => "connect",
            2 => "proof_write",
            3 => "proof_read",
            4 => "market_read",
            5 => "event_send",
            6 => "rate_lock",
            7 => "rate_tick",
            8 => "snapshot_fetch",
            9 => "snapshot_idle",
            10 => "barrier_send",
            11 => "resume",
            _ => "idle",
        }
    }
}

struct RotationProducer {
    id: usize,
    role: &'static str,
    phase: AtomicU8,
    requested_epoch: AtomicU64,
    enqueued_epoch: AtomicU64,
    observed_epoch: AtomicU64,
}

impl RotationProducer {
    fn shared(id: usize, role: &'static str) -> Arc<Self> {
        Arc::new(Self {
            id,
            role,
            phase: AtomicU8::new(RotationPhase::Idle as u8),
            requested_epoch: AtomicU64::new(0),
            enqueued_epoch: AtomicU64::new(0),
            observed_epoch: AtomicU64::new(0),
        })
    }

    fn snapshot(&self) -> Value {
        json!({
            "id": self.id,
            "role": self.role,
            "phase": RotationPhase::name(self.phase.load(Ordering::Relaxed)),
            "requested_epoch": self.requested_epoch.load(Ordering::Relaxed),
            "enqueued_epoch": self.enqueued_epoch.load(Ordering::Relaxed),
            "observed_epoch": self.observed_epoch.load(Ordering::Relaxed),
        })
    }
}

// Each top-level producer owns this diagnostic context. It never controls FIFO or readiness.
tokio::task_local! {
    static ROTATION_PRODUCER: Arc<RotationProducer>;
}

struct RotationPhaseGuard {
    producer: Arc<RotationProducer>,
    previous: u8,
}

impl Drop for RotationPhaseGuard {
    fn drop(&mut self) {
        self.producer.phase.store(self.previous, Ordering::Relaxed);
    }
}

fn rotation_phase(phase: RotationPhase) -> Option<RotationPhaseGuard> {
    ROTATION_PRODUCER
        .try_with(|producer| RotationPhaseGuard {
            producer: producer.clone(),
            previous: producer.phase.swap(phase as u8, Ordering::Relaxed),
        })
        .ok()
}

async fn in_rotation_phase<T>(phase: RotationPhase, operation: impl Future<Output = T>) -> T {
    let _phase = rotation_phase(phase);
    operation.await
}

fn rotation_timeout_details(
    expected: usize,
    acknowledged: &BTreeSet<usize>,
    producers: &[Arc<RotationProducer>],
) -> Value {
    let missing = (0..expected)
        .filter(|id| !acknowledged.contains(id))
        .collect::<Vec<_>>();
    // Retain every missing ID; bound the detailed records and omit URLs and stream lists.
    let details = missing
        .iter()
        .take(8)
        .filter_map(|id| producers.get(*id).map(|producer| producer.snapshot()))
        .collect::<Vec<_>>();
    json!({"acknowledged": acknowledged, "missing": missing, "producers": details})
}

#[derive(Debug, Default)]
struct ProcessState {
    sequence_gaps: u64,
    active_order_book_gaps: BTreeSet<String>,
    order_book_sequence_gap_total: u64,
    depth_source_clocks: DepthSourceClockSequenceValidator,
    aggregate_trades: AggregateTradeSequenceValidator,
    raw_trades: RawTradeSequenceValidator,
    raw_trade_stale_ranges: HashMap<String, (u64, u64)>,
    snapshot_generations: HashMap<String, u64>,
    stream_coverage_trusted: bool,
    stream_coverage_shards: Vec<Vec<String>>,
    reconnecting_shards: Vec<BTreeSet<String>>,
    reconnecting_depth_shards: Vec<BTreeSet<String>>,
}

impl ProcessState {
    fn new(stream_coverage_trusted: bool) -> Self {
        Self {
            stream_coverage_trusted,
            ..Self::default()
        }
    }

    fn streams_healthy(&self) -> bool {
        self.reconnecting_shards.is_empty()
    }

    fn depth_streams_healthy(&self) -> bool {
        self.reconnecting_depth_shards.is_empty()
    }

    fn health_sequence_gaps(&self) -> u64 {
        self.sequence_gaps
            .saturating_add(self.active_order_book_gaps.len() as u64)
    }

    fn health_sequence_gap_total(&self) -> u64 {
        self.sequence_gaps
            .saturating_add(self.order_book_sequence_gap_total)
    }

    fn bump_snapshot_generation(&mut self, symbol: &str) -> u64 {
        let generation = self.snapshot_generations.entry(symbol.to_owned()).or_insert(0);
        *generation = generation.saturating_add(1);
        *generation
    }

    fn snapshot_generation(&self, symbol: &str) -> u64 {
        self.snapshot_generations.get(symbol).copied().unwrap_or(0)
    }

    fn mark_shard_disconnected(&mut self, streams: Vec<String>) {
        let shard = streams.into_iter().collect::<BTreeSet<_>>();
        if shard.is_empty() {
            return;
        }
        if !self.reconnecting_shards.iter().any(|known| known == &shard) {
            self.reconnecting_shards.push(shard.clone());
        }
        let depth_streams = shard
            .iter()
            .filter(|stream| stream.ends_with("@depth@100ms"))
            .cloned()
            .collect::<BTreeSet<_>>();
        if !depth_streams.is_empty()
            && !self
                .reconnecting_depth_shards
                .iter()
                .any(|known| known == &depth_streams)
        {
            self.reconnecting_depth_shards.push(depth_streams);
        }
    }

    fn mark_stream_observed(&mut self, stream: &str) {
        if let Some(index) = self
            .reconnecting_shards
            .iter()
            .position(|shard| shard.contains(stream))
        {
            self.reconnecting_shards[index].remove(stream);
            if self.reconnecting_shards[index].is_empty() {
                self.reconnecting_shards.remove(index);
            }
        }
        if stream.ends_with("@depth@100ms") {
            if let Some(index) = self
                .reconnecting_depth_shards
                .iter()
                .position(|shard| shard.contains(stream))
            {
                self.reconnecting_depth_shards[index].remove(stream);
                if self.reconnecting_depth_shards[index].is_empty() {
                    self.reconnecting_depth_shards.remove(index);
                }
            }
        }
    }
}

#[derive(Debug)]
struct SnapshotUnavailable {
    symbol: String,
    status: reqwest::StatusCode,
}

impl std::fmt::Display for SnapshotUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "snapshot unavailable symbol={} status={}",
            self.symbol, self.status
        )
    }
}

impl std::error::Error for SnapshotUnavailable {}

#[derive(Clone)]
struct ProcessWatchdog {
    inner: Arc<ProcessWatchdogInner>,
}

struct ProcessWatchdogInner {
    started: Instant,
    last_data_ms: AtomicU64,
    last_processed_ms: AtomicU64,
    consumer_started_ms: AtomicU64,
    queue_capacity: AtomicU64,
    queue_remaining_capacity: AtomicU64,
    queue_saturated: AtomicU8,
    producer_diagnostics: Arc<ProducerDiagnostics>,
    state: AtomicU8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum ProcessWatchdogState {
    Disarmed = 0,
    Armed = 1,
    Firing = 2,
    Stopped = 3,
}

impl ProcessWatchdog {
    #[cfg(test)]
    fn new_state() -> Self {
        Self::new_with_diagnostics(Arc::new(ProducerDiagnostics::default()))
    }

    fn new_with_diagnostics(producer_diagnostics: Arc<ProducerDiagnostics>) -> Self {
        Self {
            inner: Arc::new(ProcessWatchdogInner {
                started: Instant::now(),
                last_data_ms: AtomicU64::new(0),
                last_processed_ms: AtomicU64::new(UNKNOWN_ELAPSED_MS),
                consumer_started_ms: AtomicU64::new(UNKNOWN_ELAPSED_MS),
                queue_capacity: AtomicU64::new(0),
                queue_remaining_capacity: AtomicU64::new(0),
                queue_saturated: AtomicU8::new(0),
                producer_diagnostics,
                state: AtomicU8::new(ProcessWatchdogState::Disarmed as u8),
            }),
        }
    }

    fn start(
        timeout: Duration,
        producer_diagnostics: Arc<ProducerDiagnostics>,
    ) -> anyhow::Result<Self> {
        let watchdog = Self::new_with_diagnostics(producer_diagnostics);
        let monitor = watchdog.clone();
        thread::Builder::new()
            .name("binance-lob-process-watchdog".into())
            .spawn(move || {
                let interval = timeout
                    .div_f64(4.0)
                    .clamp(Duration::from_secs(1), Duration::from_secs(10));
                while monitor.state() != ProcessWatchdogState::Stopped {
                    thread::sleep(interval);
                    let now_ms = monitor.elapsed_ms();
                    if monitor.try_begin_exit_at(now_ms, timeout) {
                        let last_ms = monitor.inner.last_data_ms.load(Ordering::Relaxed);
                        let processed_age_ms = elapsed_age(
                            monitor.inner.last_processed_ms.load(Ordering::Relaxed),
                            now_ms,
                        );
                        let queue_capacity = monitor.inner.queue_capacity.load(Ordering::Relaxed);
                        let queue_remaining_capacity = monitor
                            .inner
                            .queue_remaining_capacity
                            .load(Ordering::Relaxed);
                        let queue_saturated =
                            monitor.inner.queue_saturated.load(Ordering::Relaxed) != 0;
                        error!(
                            silent_ms = now_ms.saturating_sub(last_ms),
                            processed_age_ms = ?processed_age_ms,
                            queue_capacity,
                            queue_remaining_capacity,
                            queue_saturated,
                            "process watchdog exiting after market-data stall"
                        );
                        for producer in monitor.inner.producer_diagnostics.snapshot_at(now_ms) {
                            error!(
                                producer_id = producer.producer_id,
                                url = %producer.url,
                                streams = ?producer.streams,
                                frame_age_ms = ?producer.frame_age_ms,
                                enqueued_age_ms = ?producer.enqueued_age_ms,
                                "process watchdog producer diagnostic"
                            );
                        }
                        // process::exit skips destructors. Flush the synchronous
                        // tracing output before the service restarts this process.
                        let _ = std::io::stdout().flush();
                        let _ = std::io::stderr().flush();
                        std::process::exit(75);
                    }
                }
            })?;
        watchdog.mark_data();
        anyhow::ensure!(watchdog.arm(), "process watchdog failed to arm");
        Ok(watchdog)
    }

    fn mark_data(&self) {
        self.inner
            .last_data_ms
            .store(self.elapsed_ms(), Ordering::Relaxed);
    }

    fn mark_data_for(&self, producer_id: usize) {
        let elapsed_ms = self.elapsed_ms();
        self.inner.last_data_ms.store(elapsed_ms, Ordering::Relaxed);
        self.inner
            .producer_diagnostics
            .mark_received_at(producer_id, elapsed_ms);
    }

    fn mark_enqueued_for(&self, producer_id: usize) {
        self.inner
            .producer_diagnostics
            .mark_enqueued_at(producer_id, self.elapsed_ms());
    }

    fn mark_processed(&self) {
        self.inner
            .last_processed_ms
            .store(self.elapsed_ms(), Ordering::Relaxed);
    }

    fn record_queue_health(&self, queue: QueueHealth) {
        self.inner
            .queue_capacity
            .store(queue.capacity as u64, Ordering::Relaxed);
        self.inner
            .queue_remaining_capacity
            .store(queue.remaining_capacity as u64, Ordering::Relaxed);
        self.inner
            .queue_saturated
            .store(queue.saturated as u8, Ordering::Relaxed);
    }

    fn reset_session_diagnostics(&self, stream_shards: &[StreamShard]) {
        self.inner.producer_diagnostics.reset(stream_shards);
        self.inner
            .consumer_started_ms
            .store(self.elapsed_ms(), Ordering::Relaxed);
        self.inner
            .last_processed_ms
            .store(UNKNOWN_ELAPSED_MS, Ordering::Relaxed);
    }

    fn arm(&self) -> bool {
        self.inner
            .state
            .compare_exchange(
                ProcessWatchdogState::Disarmed as u8,
                ProcessWatchdogState::Armed as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn disarm(&self) -> bool {
        loop {
            match self.state() {
                ProcessWatchdogState::Armed => {
                    if self
                        .inner
                        .state
                        .compare_exchange(
                            ProcessWatchdogState::Armed as u8,
                            ProcessWatchdogState::Disarmed as u8,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return true;
                    }
                }
                ProcessWatchdogState::Disarmed | ProcessWatchdogState::Stopped => return true,
                ProcessWatchdogState::Firing => return false,
            }
        }
    }

    fn stop(&self) {
        loop {
            let current = self.state();
            match current {
                ProcessWatchdogState::Stopped | ProcessWatchdogState::Firing => return,
                ProcessWatchdogState::Disarmed | ProcessWatchdogState::Armed => {
                    if self
                        .inner
                        .state
                        .compare_exchange(
                            current as u8,
                            ProcessWatchdogState::Stopped as u8,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return;
                    }
                }
            }
        }
    }

    fn try_begin_exit_at(&self, now_ms: u64, timeout: Duration) -> bool {
        let last_processed_ms = self.inner.last_processed_ms.load(Ordering::Relaxed);
        // An unstarted consumer has no deadline during recovery. Once a
        // session starts, even its first event must be consumed on time.
        let consumer_progress_ms = if last_processed_ms == UNKNOWN_ELAPSED_MS {
            self.inner.consumer_started_ms.load(Ordering::Relaxed)
        } else {
            last_processed_ms
        };
        let consumer_expired = elapsed_age(consumer_progress_ms, now_ms)
            .is_some_and(|age_ms| age_ms > timeout.as_millis() as u64);
        if !consumer_expired
            && !process_watchdog_expired(
                self.inner.last_data_ms.load(Ordering::Relaxed),
                now_ms,
                timeout,
            )
        {
            return false;
        }
        self.inner
            .state
            .compare_exchange(
                ProcessWatchdogState::Armed as u8,
                ProcessWatchdogState::Firing as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn state(&self) -> ProcessWatchdogState {
        match self.inner.state.load(Ordering::Acquire) {
            0 => ProcessWatchdogState::Disarmed,
            1 => ProcessWatchdogState::Armed,
            2 => ProcessWatchdogState::Firing,
            3 => ProcessWatchdogState::Stopped,
            state => unreachable!("invalid process watchdog state {state}"),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.inner.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

fn process_watchdog_expired(last_data_ms: u64, now_ms: u64, timeout: Duration) -> bool {
    now_ms.saturating_sub(last_data_ms) > timeout.as_millis() as u64
}

fn process_watchdog_timeout() -> anyhow::Result<Duration> {
    Ok(Duration::from_secs(env_parse(
        "PROCESS_WATCHDOG_SECONDS",
        180_u64,
    )?))
}

fn with_recovery_watchdog<T>(
    timeout: Duration,
    recover: impl FnOnce(&ProcessWatchdog) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let watchdog = ProcessWatchdog::start(timeout, Arc::new(ProducerDiagnostics::default()))?;
    let result = recover(&watchdog);
    watchdog.stop();
    result
}

fn publish_global_shutdown(shutdown: &watch::Sender<bool>, watchdog: &ProcessWatchdog) -> bool {
    // Publish shutdown only after the watchdog is disarmed. Receivers may spend
    // up to ZSTD_TIMEOUT_SECONDS closing their final segment, which is expected
    // progress and must not be mistaken for a market-data stall.
    if !watchdog.disarm() {
        return false;
    }
    let _ = shutdown.send(true);
    true
}

fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    init_tracing();
    let args = Args::parse();
    if let Some(path) = &args.audit_archive_index {
        let report = hft_collector::archive_continuity::audit_archive_index(path)?;
        println!("{}", serde_json::to_string(&report)?);
        anyhow::ensure!(
            report["native_tape_verification"] == "passed",
            "archive continuity verification failed"
        );
        return Ok(());
    }
    if args.self_test {
        return self_test();
    }
    if args.upload_only {
        return upload_only(&UploadConfig::from_env()?).await;
    }
    if args.recover_parts_only {
        return recover_parts_only();
    }
    if !args.verify_segment.is_empty() {
        return verify_segments(&args);
    }

    let spool_dir = PathBuf::from(env_string("SPOOL_DIR", "/data/monday/spool/binance-lob"));
    std::fs::create_dir_all(&spool_dir)?;
    let _spool_lock = SpoolLock::acquire(&spool_dir)?;
    let producer_diagnostics = Arc::new(ProducerDiagnostics::default());
    let watchdog = ProcessWatchdog::start(process_watchdog_timeout()?, producer_diagnostics)?;
    let startup = async {
        ensure_startup_spool_ready(&spool_dir)?;
        Config::from_env().await
    }
    .await;
    let mut config = match startup {
        Ok(config) => Arc::new(config),
        Err(error) => {
            watchdog.stop();
            return Err(error);
        }
    };
    watchdog.mark_data();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let upload_task = tokio::spawn(upload_loop(config.clone(), shutdown_rx.clone()));
    let shutdown_signal = tokio::spawn(wait_for_signal(shutdown_tx.clone(), watchdog.clone()));

    let (catalog_tx, mut catalog_rx) = watch::channel(None);
    let catalog_task = if config.dynamic_symbols {
        Some(tokio::spawn(refresh_catalog_loop(config.clone(), catalog_tx, shutdown_rx.clone())))
    } else { None };

    let mut backoff = 1_u64;
    while !*shutdown_rx.borrow() {
        match run_session(config.clone(), shutdown_rx.clone(), watchdog.clone(), &mut catalog_rx).await {
            Ok(_) if *shutdown_rx.borrow() => break,
            Ok(Some(catalog)) => {
                config = Arc::new(config.with_catalog(catalog)?);
                backoff = 1;
            }
            Ok(None) => backoff = 1,
            Err(error) => {
                error!(error = %bounded_log_error(&error), backoff, "session failed; reconnecting");
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(30);
            }
        }
    }
    publish_global_shutdown(&shutdown_tx, &watchdog);
    watchdog.stop();
    upload_task.await?;
    shutdown_signal.abort();
    if let Some(task) = catalog_task { task.abort(); }
    Ok(())
}

// Refresh dynamic catalogs in the background: REST latency must never block
// the event consumer. Fixed symbol contracts, including production USD-M's
// top100, have no scheduled capture interruption. Only a changed ALL catalog
// starts a new, explicitly separate capture generation.
async fn refresh_catalog_loop(
    config: Arc<Config>,
    updates: watch::Sender<Option<SymbolCatalog>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(6 * 3600));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval.tick().await;
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = interval.tick() => {}
        }
        let refreshed = tokio::select! {
            _ = shutdown.changed() => break,
            result = discover_symbols(config.market, &config.rest_base) => result,
        };
        match refreshed.and_then(|catalog| {
            config.with_catalog(catalog.clone())?;
            Ok(catalog)
        }) {
            Ok(catalog) => {
                if updates.send(Some(catalog)).is_err() {
                    break;
                }
            }
            Err(error) => {
                warn!(error = %error, "catalog refresh failed; current capture continues")
            }
        }
    }
}

fn incomplete_segment_artifacts(spool_dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut incomplete = Vec::new();
    for suffix in INCOMPLETE_SEGMENT_SUFFIXES {
        incomplete.extend(files_with_suffix(spool_dir, suffix)?);
    }
    Ok(incomplete)
}

fn ensure_startup_spool_ready(spool_dir: &Path) -> anyhow::Result<()> {
    let incomplete = incomplete_segment_artifacts(spool_dir)?;
    anyhow::ensure!(
        incomplete.is_empty(),
        "collector startup blocked by {} incomplete segment artifacts; detached recovery must isolate and drain them first",
        incomplete.len()
    );
    Ok(())
}

fn recover_parts_only() -> anyhow::Result<()> {
    anyhow::ensure!(
        hft_fs_safety::geteuid() == 0,
        "--recover-parts-only must start as root"
    );
    let spool_dir = PathBuf::from(required_env("SPOOL_DIR")?);
    anyhow::ensure!(
        spool_dir.is_absolute() && spool_dir.is_dir(),
        "--recover-parts-only requires an existing absolute SPOOL_DIR"
    );
    let market: Market = required_env("MARKET")?
        .parse()
        .map_err(anyhow::Error::msg)?;
    let dataset = required_env("DATASET")?;
    let shard_id = required_env("SHARD_ID")?;
    let backup_dir = PathBuf::from(required_env("RECOVERY_BACKUP_DIR")?);
    let recovery_artifact_sha256 =
        required_recovery_hex("RECOVERY_ARTIFACT_SHA256", 64, 64)?;
    let recovery_deployment_source_revision =
        required_recovery_hex("RECOVERY_DEPLOYMENT_SOURCE_REVISION", 40, 64)?;
    let recovery_deployment_bundle_sha256 =
        required_recovery_hex("RECOVERY_DEPLOYMENT_BUNDLE_SHA256", 64, 64)?;
    anyhow::ensure!(
        backup_dir.is_absolute() && !backup_dir.exists(),
        "RECOVERY_BACKUP_DIR must be a new absolute path"
    );
    let lock_path = spool_dir.join(SPOOL_LOCK_FILE);
    let lock_metadata = std::fs::symlink_metadata(&lock_path).with_context(|| {
        format!(
            "recovery requires the existing spool lock {}",
            lock_path.display()
        )
    })?;
    anyhow::ensure!(
        lock_metadata.file_type().is_file(),
        "recovery spool lock is not a regular file: {}",
        lock_path.display()
    );
    let expected_uid: u32 = required_env_parse("RECOVERY_UID")?;
    let expected_gid: u32 = required_env_parse("RECOVERY_GID")?;
    anyhow::ensure!(
        expected_uid != 0 && expected_gid != 0,
        "recovery owner must be the non-root collector service"
    );
    let spool_lock = SpoolLock::acquire(&spool_dir)?;
    let (recovery_uid, recovery_gid) = spool_lock.owner()?;
    anyhow::ensure!(
        (recovery_uid, recovery_gid) == (expected_uid, expected_gid),
        "recovery spool lock does not belong to the expected collector service"
    );
    anyhow::ensure!(
        files_with_suffix(&spool_dir, ".part.corrupt")?.is_empty(),
        "--recover-parts-only refuses residual .part.corrupt artifacts"
    );
    let parts = files_with_suffix(&spool_dir, ".jsonl.part")?;
    let nonempty_parts = validated_nonempty_recovery_parts(&parts, recovery_uid, recovery_gid)?;
    let temporaries =
        validated_recovery_temporaries(&spool_dir, &parts, recovery_uid, recovery_gid)?;
    ensure_recovery_outputs_absent(&nonempty_parts)?;
    if parts.is_empty() {
        println!("recover-parts-only: recovered=0");
        return Ok(());
    }
    let mut recovery_inputs = parts.clone();
    recovery_inputs.extend(temporaries.iter().cloned());
    recovery_inputs.sort();
    backup_recovery_inputs(
        &spool_dir,
        &backup_dir,
        &recovery_inputs,
        &RecoveryBackupMeta {
            market,
            dataset: &dataset,
            shard_id: &shard_id,
            artifact_sha256: &recovery_artifact_sha256,
            deployment_source_revision: &recovery_deployment_source_revision,
            deployment_bundle_sha256: &recovery_deployment_bundle_sha256,
        },
    )?;
    let expected_stream_types = stream_types_for_recovery(market, &dataset)?;
    drop_recovery_privileges(recovery_uid, recovery_gid)?;
    let base_config = SegmentConfig {
        spool_dir: spool_dir.clone(),
        market,
        dataset,
        shard_id,
        symbols: Vec::new(),
        security_token_symbols: Vec::new(),
        excluded_symbols: Vec::new(),
        snapshot_limit: required_env_parse("SNAPSHOT_LIMIT")?,
        zstd_timeout: Duration::from_secs(required_env_parse("ZSTD_TIMEOUT_SECONDS")?),
        stream_types: expected_stream_types,
    };
    let recovered = with_recovery_watchdog(process_watchdog_timeout()?, |watchdog| {
        let recovery_batches = prepare_recovery_batches(&base_config, &parts, &nonempty_parts)?;
        remove_recovery_temporaries(&temporaries)?;
        watchdog.mark_data();
        recover_recovery_batches(recovery_batches, || watchdog.mark_data())
    })?;
    anyhow::ensure!(
        recovered.len() == nonempty_parts.len()
            && files_with_suffix(&spool_dir, ".jsonl.part")?.is_empty()
            && files_with_suffix(&spool_dir, ".zst.tmp")?.is_empty()
            && files_with_suffix(&spool_dir, ".part.corrupt")?.is_empty(),
        "--recover-parts-only did not recover every non-empty input part"
    );
    println!("recover-parts-only: recovered={}", recovered.len());
    Ok(())
}

fn prepare_recovery_batches(
    base_config: &SegmentConfig,
    parts: &[PathBuf],
    nonempty_parts: &[PathBuf],
) -> anyhow::Result<Vec<(SegmentConfig, Vec<PathBuf>)>> {
    let groups = recovery_session_groups(nonempty_parts)?;
    let nonempty = nonempty_parts.iter().collect::<BTreeSet<_>>();
    let mut empty = parts
        .iter()
        .filter(|part| !nonempty.contains(part))
        .cloned()
        .collect::<Vec<_>>();
    if groups.is_empty() {
        return Ok(vec![(base_config.clone(), empty)]);
    }
    let mut batches = Vec::with_capacity(groups.len());
    for mut session_parts in groups {
        let (symbols, stream_types) = discover_recovery_catalog(
            &session_parts,
            base_config.market,
            &base_config.stream_types,
        )?;
        let mut config = base_config.clone();
        config.symbols = symbols;
        config.stream_types = stream_types;
        session_parts.append(&mut empty);
        batches.push((config, session_parts));
    }
    Ok(batches)
}

fn recover_recovery_batches(
    batches: Vec<(SegmentConfig, Vec<PathBuf>)>,
    mut progress: impl FnMut(),
) -> anyhow::Result<Vec<SegmentArtifacts>> {
    let mut recovered = Vec::new();
    for (config, parts) in batches {
        recovered.extend(recover_parts_from_paths(&config, &parts)?);
        progress();
    }
    Ok(recovered)
}

fn recovery_session_groups(parts: &[PathBuf]) -> anyhow::Result<Vec<Vec<PathBuf>>> {
    let mut identified = parts
        .iter()
        .map(|part| {
            let (session_id, received_at_ns) = first_recovery_identity(part)?;
            Ok((received_at_ns, part.clone(), session_id))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    identified.sort();
    let mut seen = BTreeSet::new();
    let mut groups: Vec<(String, Vec<PathBuf>)> = Vec::new();
    for (_, part, session_id) in identified {
        if groups
            .last()
            .is_some_and(|(current, _)| current == &session_id)
        {
            groups.last_mut().expect("checked group").1.push(part);
            continue;
        }
        anyhow::ensure!(
            seen.insert(session_id.clone()),
            "recovery session reappears after a different session: {session_id}"
        );
        groups.push((session_id, vec![part]));
    }
    Ok(groups.into_iter().map(|(_, parts)| parts).collect())
}

fn validated_nonempty_recovery_parts(
    parts: &[PathBuf],
    recovery_uid: u32,
    recovery_gid: u32,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut nonempty = Vec::new();
    for part in parts {
        recovery_segment_id(part, ".jsonl.part")?;
        let metadata = std::fs::symlink_metadata(part)?;
        anyhow::ensure!(
            metadata.is_file()
                && metadata.nlink() == 1
                && metadata.uid() == recovery_uid
                && metadata.gid() == recovery_gid,
            "recovery part is not a direct single-link file owned by the collector spool lock: {}",
            part.display()
        );
        if metadata.len() > 0 {
            nonempty.push(part.clone());
        }
    }
    Ok(nonempty)
}

fn recovery_segment_id<'a>(path: &'a Path, suffix: &str) -> anyhow::Result<&'a str> {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .context("recovery input name is not UTF-8")?;
    let id = name
        .strip_prefix("part-")
        .and_then(|value| value.strip_suffix(suffix))
        .context("recovery input does not have a canonical segment name")?;
    anyhow::ensure!(
        !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()),
        "recovery input has a non-numeric segment identity"
    );
    Ok(id)
}

fn validated_recovery_temporaries(
    spool_dir: &Path,
    parts: &[PathBuf],
    recovery_uid: u32,
    recovery_gid: u32,
) -> anyhow::Result<Vec<PathBuf>> {
    let temporaries = files_with_suffix(spool_dir, ".zst.tmp")?;
    for temporary in &temporaries {
        let metadata = std::fs::symlink_metadata(temporary)?;
        anyhow::ensure!(
            metadata.is_file()
                && metadata.nlink() == 1
                && metadata.uid() == recovery_uid
                && metadata.gid() == recovery_gid,
            "recovery temporary is not a direct single-link file owned by the collector spool lock: {}",
            temporary.display()
        );
        let id = recovery_segment_id(temporary, ".jsonl.zst.tmp")?;
        let part = temporary.with_file_name(format!("part-{id}.jsonl.part"));
        anyhow::ensure!(
            parts.binary_search(&part).is_ok(),
            "recovery temporary has no same-stem part: {}",
            temporary.display()
        );
    }
    Ok(temporaries)
}

fn remove_recovery_temporaries(temporaries: &[PathBuf]) -> anyhow::Result<()> {
    for temporary in temporaries {
        std::fs::remove_file(temporary)?;
        sync_parent_directory(temporary)?;
    }
    Ok(())
}

fn ensure_recovery_outputs_absent(parts: &[PathBuf]) -> anyhow::Result<()> {
    for part in parts {
        let original_id = recovery_segment_id(part, ".jsonl.part")?.to_owned();
        let (_, first_received_at_ns) = first_recovery_identity(part)?;
        for id in [original_id, first_received_at_ns.to_string()] {
            for suffix in [
                ".jsonl.zst",
                ".jsonl.zst.manifest.json",
                ".jsonl.zst._SUCCESS",
            ] {
                let output = part.with_file_name(format!("part-{id}{suffix}"));
                match std::fs::symlink_metadata(&output) {
                    Ok(_) => anyhow::bail!(
                        "recovery output already exists for {}: {}",
                        part.display(),
                        output.display()
                    ),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    Ok(())
}

fn drop_recovery_privileges(uid: u32, gid: u32) -> anyhow::Result<()> {
    // SAFETY: the process is verified root, the target IDs are explicit and
    // non-root, and a null group pointer is valid when the group count is zero.
    let clear_groups = unsafe { libc::setgroups(0, std::ptr::null()) };
    anyhow::ensure!(
        clear_groups == 0,
        "clear recovery supplementary groups: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: gid is the validated owner of the already-locked spool.
    let set_gid = unsafe { libc::setgid(gid) };
    anyhow::ensure!(
        set_gid == 0,
        "set recovery group: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: uid is the validated owner of the already-locked spool; this
    // permanently removes root privileges before any recovery mutation.
    let set_uid = unsafe { libc::setuid(uid) };
    anyhow::ensure!(
        set_uid == 0,
        "set recovery user: {}",
        std::io::Error::last_os_error()
    );
    anyhow::ensure!(
        hft_fs_safety::geteuid() == uid && hft_fs_safety::getegid() == gid,
        "recovery privilege drop did not take effect"
    );
    Ok(())
}

fn stream_types_for_market(market: Market) -> Vec<String> {
    match market {
        Market::Spot => vec![
            "depth@100ms".to_owned(),
            "aggTrade".to_owned(),
            "trade".to_owned(),
            "bookTicker".to_owned(),
        ],
        // The original USD-M Top100 dataset remains depth-only; combined
        // datasets declare their additional streams explicitly below.
        Market::Usdm => vec!["depth@100ms".to_owned()],
    }
}

fn validate_dataset_contract(
    market: Market,
    dataset: &str,
    symbols: &[String],
) -> anyhow::Result<()> {
    if !is_usdm_top100_lob_trade_dataset(dataset) {
        return Ok(());
    }
    anyhow::ensure!(
        market == Market::Usdm,
        "{dataset} requires MARKET=usdm"
    );
    anyhow::ensure!(
        symbols.len() == 100 && symbols.iter().collect::<BTreeSet<_>>().len() == 100,
        "{dataset} requires exactly 100 unique symbols"
    );
    Ok(())
}

fn is_legacy_usdm_dataset(dataset: &str) -> bool {
    matches!(dataset, "usdm_all" | "usdm_perpetual_all")
}

fn is_usdm_top100_lob_trade_dataset(dataset: &str) -> bool {
    matches!(
        dataset,
        USDM_TOP100_LOB_TRADE_DATASET | USDM_TOP100_LOB_TRADE_SHADOW_DATASET
    )
}

fn is_usdm_top100_depth_only_stream_types(stream_types: &[String]) -> bool {
    stream_types == ["depth@100ms".to_owned()]
}

fn historical_usdm_top100_stream_types() -> Vec<String> {
    vec!["depth@100ms".to_owned(), "bookTicker".to_owned()]
}

fn stream_types_for_dataset(market: Market, dataset: &str) -> Vec<String> {
    if market == Market::Usdm && is_usdm_top100_lob_trade_dataset(dataset) {
        vec!["depth@100ms".to_owned(), "aggTrade".to_owned()]
    } else if market == Market::Usdm && is_legacy_usdm_dataset(dataset) {
        vec![
            "depth@100ms".to_owned(),
            "aggTrade".to_owned(),
            "trade".to_owned(),
            "bookTicker".to_owned(),
            "forceOrder".to_owned(),
        ]
    } else {
        stream_types_for_market(market)
    }
}

fn stream_types_for_recovery(market: Market, dataset: &str) -> anyhow::Result<Vec<String>> {
    match (market, dataset) {
        (Market::Spot, "spot_all") => Ok(stream_types_for_market(Market::Spot)),
        // A canonical drain starts with the old deployment environment when
        // it must consume a residual full-tape USD-M part.  Keep that
        // recorded five-family contract distinct from the new LOB identity.
        (Market::Usdm, dataset) if is_legacy_usdm_dataset(dataset) => {
            Ok(stream_types_for_dataset(Market::Usdm, dataset))
        }
        (Market::Usdm, dataset) if is_usdm_top100_lob_trade_dataset(dataset) => {
            Ok(stream_types_for_dataset(Market::Usdm, dataset))
        }
        (Market::Usdm, USDM_TOP100_LOB_DATASET) => Ok(stream_types_for_market(Market::Usdm)),
        _ => anyhow::bail!("unsupported recovery market/dataset identity: {market:?}/{dataset}"),
    }
}

fn discover_recovery_catalog(
    parts: &[PathBuf],
    market: Market,
    expected_stream_types: &[String],
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    for path in parts.iter().rev() {
        let mut reader = BufReader::new(std::fs::File::open(path)?);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = (&mut reader)
                .take(MAX_RECOVERY_ROW_BYTES as u64 + 2)
                .read_until(b'\n', &mut line)?;
            if read == 0 {
                break;
            }
            let complete = line.last() == Some(&b'\n');
            anyhow::ensure!(
                line.len() - usize::from(complete) <= MAX_RECOVERY_ROW_BYTES,
                "recovery catalog row exceeds the bounded row size in {}",
                path.display()
            );
            if !complete {
                break;
            }
            let row: Value = serde_json::from_slice(&line)
                .with_context(|| format!("parse recovery catalog row in {}", path.display()))?;
            if row.get("type").and_then(Value::as_str) != Some("stream_coverage") {
                continue;
            }
            anyhow::ensure!(
                row.get("schema").and_then(Value::as_str) == Some(RAW_SCHEMA),
                "recovery catalog is not {RAW_SCHEMA}"
            );
            let session_id = row
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .context("recovery stream coverage has no session_id")?;
            let mut symbols = BTreeSet::new();
            let mut shards = Vec::new();
            for shard in row
                .get("shards")
                .and_then(Value::as_array)
                .context("recovery stream coverage has no shards")?
            {
                let mut streams = Vec::new();
                for stream in shard
                    .as_array()
                    .context("recovery stream coverage shard is not an array")?
                {
                    let stream = stream
                        .as_str()
                        .context("recovery stream coverage entry is not a string")?;
                    let (symbol, stream_type) = stream
                        .split_once('@')
                        .context("recovery stream coverage entry has no channel")?;
                    anyhow::ensure!(!symbol.is_empty() && !stream_type.is_empty());
                    symbols.insert(symbol.to_ascii_uppercase());
                    streams.push(stream.to_owned());
                }
                shards.push(streams);
            }
            let states = symbols
                .iter()
                .map(|symbol| (symbol.clone(), OrderBookState::new(symbol, market)))
                .collect::<HashMap<_, _>>();
            let stream_types =
                match validate_stream_coverage_shards(&shards, &states, expected_stream_types) {
                    Ok(_) => expected_stream_types.to_vec(),
                    Err(error) => {
                        let historical = historical_usdm_top100_stream_types();
                        if market == Market::Usdm
                            && is_usdm_top100_depth_only_stream_types(expected_stream_types)
                            && validate_stream_coverage_shards(&shards, &states, &historical)
                                .is_ok()
                        {
                            historical
                        } else {
                            return Err(error).context(
                                "recovery stream coverage does not prove the complete catalog",
                            );
                        }
                    }
                };
            for part in parts {
                anyhow::ensure!(
                    first_recovery_identity(part)?.0 == session_id,
                    "recovery parts do not share the stream-coverage session"
                );
            }
            return Ok((symbols.into_iter().collect(), stream_types));
        }
    }
    bail!("recovery parts contain no complete stream-coverage catalog")
}

fn first_recovery_identity(path: &Path) -> anyhow::Result<(String, u64)> {
    let mut reader = BufReader::new(std::fs::File::open(path)?);
    let mut line = Vec::new();
    let read = (&mut reader)
        .take(MAX_RECOVERY_ROW_BYTES as u64 + 2)
        .read_until(b'\n', &mut line)?;
    anyhow::ensure!(read > 0 && line.last() == Some(&b'\n'));
    anyhow::ensure!(line.len() - 1 <= MAX_RECOVERY_ROW_BYTES);
    let row: Value = serde_json::from_slice(&line)
        .with_context(|| format!("parse first recovery row in {}", path.display()))?;
    anyhow::ensure!(
        row.get("schema").and_then(Value::as_str) == Some(RAW_SCHEMA),
        "recovery part is not {RAW_SCHEMA}: {}",
        path.display()
    );
    let session_id = row
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("first recovery row has no session_id")?;
    let received_at_ns = row
        .get("received_at_ns")
        .and_then(Value::as_u64)
        .context("first recovery row has no received_at_ns")?;
    Ok((session_id.to_owned(), received_at_ns))
}

struct RecoveryBackupMeta<'a> {
    market: Market,
    dataset: &'a str,
    shard_id: &'a str,
    artifact_sha256: &'a str,
    deployment_source_revision: &'a str,
    deployment_bundle_sha256: &'a str,
}

fn backup_recovery_inputs(
    spool_dir: &Path,
    backup_dir: &Path,
    inputs: &[PathBuf],
    meta: &RecoveryBackupMeta<'_>,
) -> anyhow::Result<()> {
    backup_recovery_inputs_owned(spool_dir, backup_dir, inputs, meta, 0)
}

fn backup_recovery_inputs_owned(
    spool_dir: &Path,
    backup_dir: &Path,
    inputs: &[PathBuf],
    meta: &RecoveryBackupMeta<'_>,
    required_uid: u32,
) -> anyhow::Result<()> {
    let RecoveryBackupMeta {
        market,
        dataset,
        shard_id,
        artifact_sha256,
        deployment_source_revision,
        deployment_bundle_sha256,
    } = *meta;
    std::fs::create_dir(backup_dir)?;
    std::fs::set_permissions(backup_dir, std::fs::Permissions::from_mode(0o750))?;
    anyhow::ensure!(
        std::fs::symlink_metadata(backup_dir)?.uid() == required_uid,
        "recovery backup directory has the wrong owner"
    );
    let mut files = Vec::with_capacity(inputs.len());
    let mut backup_directories = vec![backup_dir.to_path_buf()];
    for source in inputs {
        let relative = source
            .strip_prefix(spool_dir)
            .with_context(|| format!("recovery input escaped spool: {}", source.display()))?;
        let relative = relative
            .to_str()
            .context("recovery part path is not UTF-8")?;
        let destination = backup_dir.join(relative);
        let destination_parent = destination.parent().context("backup part has no parent")?;
        std::fs::create_dir_all(destination_parent)?;
        let mut directory = Some(destination_parent);
        while let Some(path) = directory {
            anyhow::ensure!(path.starts_with(backup_dir));
            backup_directories.push(path.to_path_buf());
            if path == backup_dir {
                break;
            }
            directory = path.parent();
        }
        let before = std::fs::symlink_metadata(source)?;
        anyhow::ensure!(
            before.is_file() && before.nlink() == 1,
            "recovery input is not a direct single-link regular file"
        );
        std::fs::File::open(source)?.sync_all()?;
        std::fs::File::open(
            source
                .parent()
                .context("recovery input has no parent directory")?,
        )?
        .sync_all()?;
        let copied = std::fs::copy(source, &destination)?;
        anyhow::ensure!(copied == before.len(), "recovery backup copy was truncated");
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o440))?;
        std::fs::File::open(&destination)?.sync_all()?;
        let after = std::fs::symlink_metadata(source)?;
        anyhow::ensure!(
            before.dev() == after.dev()
                && before.ino() == after.ino()
                && before.nlink() == after.nlink()
                && before.len() == after.len()
                && before.uid() == after.uid()
                && before.gid() == after.gid()
                && before.mode() == after.mode()
                && before.mtime() == after.mtime()
                && before.mtime_nsec() == after.mtime_nsec(),
            "recovery input changed while it was backed up: {}",
            source.display()
        );
        let source_sha256 = sha256_file(source)?;
        let backup_sha256 = sha256_file(&destination)?;
        anyhow::ensure!(
            source_sha256 == backup_sha256,
            "recovery backup hash mismatch: {}",
            source.display()
        );
        let backup_metadata = std::fs::metadata(&destination)?;
        anyhow::ensure!(
            backup_metadata.uid() == required_uid && backup_metadata.mode() & 0o777 == 0o440,
            "recovery backup is not owned read-only evidence"
        );
        files.push(json!({
            "path": relative,
            "sha256": source_sha256,
            "bytes": before.len(),
            "source_dev": before.dev(),
            "source_inode": before.ino(),
            "source_nlink": before.nlink(),
            "source_uid": before.uid(),
            "source_gid": before.gid(),
            "source_mode": before.mode() & 0o777,
            "source_mtime_seconds": before.mtime(),
            "source_mtime_nanoseconds": before.mtime_nsec(),
        }));
    }
    let receipt_path = backup_dir.join("receipt.json");
    let mut receipt = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o640)
        .open(&receipt_path)?;
    serde_json::to_writer_pretty(
        &mut receipt,
        &json!({
            "schema": "monday.binance-lob-recovery-input.v2",
            "artifact_sha256": artifact_sha256,
            "deployment_source_revision": deployment_source_revision,
            "deployment_bundle_sha256": deployment_bundle_sha256,
            "market": market.as_str(),
            "dataset": dataset,
            "shard_id": shard_id,
            "files": files,
        }),
    )?;
    receipt.write_all(b"\n")?;
    receipt.sync_all()?;
    std::fs::set_permissions(backup_dir, std::fs::Permissions::from_mode(0o550))?;
    backup_directories.sort();
    backup_directories.dedup();
    backup_directories.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for directory in backup_directories {
        std::fs::File::open(directory)?.sync_all()?;
    }
    std::fs::File::open(
        backup_dir
            .parent()
            .context("backup directory has no parent")?,
    )?
    .sync_all()?;
    Ok(())
}

fn verify_segments(args: &Args) -> anyhow::Result<()> {
    let count = args.verify_segment.len();
    if count == 0
        || args.segment_content_sha256.len() != count
        || args.segment_manifest_sha256.len() != count
    {
        bail!(
            "--verify-segment, --segment-content-sha256, and --segment-manifest-sha256 must have equal nonzero lengths"
        );
    }

    let mut content_hashes = BTreeSet::new();
    let mut trusted_segments = Vec::with_capacity(count);
    for ((path, content_sha256), manifest_sha256) in args
        .verify_segment
        .iter()
        .zip(&args.segment_content_sha256)
        .zip(&args.segment_manifest_sha256)
    {
        if !content_hashes.insert(content_sha256) {
            bail!("duplicate market-tape segment supplied");
        }
        let trust = BinanceMarketTapeTrustAnchor::from_lower_hex(content_sha256, manifest_sha256)?;
        trusted_segments.push((path, trust));
    }

    if args.verify_aggregate_trade_continuity {
        let mut verifier = BinanceAggregateTradeContinuityVerifier::default();
        for (path, trust) in trusted_segments {
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .context("market-tape segment path has no UTF-8 file name")?;
            let triplet = BinanceMarketTapeTriplet {
                data: path.clone(),
                manifest: path.with_file_name(format!("{file_name}.manifest.json")),
                success: path.with_file_name(format!("{file_name}._SUCCESS")),
            };
            verifier.observe_segment(seal_binance_market_tape_triplet(&triplet, &trust)?)?;
        }
        println!(
            "aggregate-trade continuity verification: ok ({} segments)",
            count
        );
        return Ok(());
    }

    if args.verify_raw_trade_continuity {
        let mut verifier = BinanceRawTradeContinuityVerifier::default();
        for (path, trust) in trusted_segments {
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .context("market-tape segment path has no UTF-8 file name")?;
            let triplet = BinanceMarketTapeTriplet {
                data: path.clone(),
                manifest: path.with_file_name(format!("{file_name}.manifest.json")),
                success: path.with_file_name(format!("{file_name}._SUCCESS")),
            };
            verifier.observe_segment(seal_binance_market_tape_triplet(&triplet, &trust)?)?;
        }
        println!("raw-trade continuity verification: ok ({} segments)", count);
        return Ok(());
    }

    let mut sealed = Vec::with_capacity(count);
    for (path, trust) in trusted_segments {
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("market-tape segment path has no UTF-8 file name")?;
        let triplet = BinanceMarketTapeTriplet {
            data: path.clone(),
            manifest: path.with_file_name(format!("{file_name}.manifest.json")),
            success: path.with_file_name(format!("{file_name}._SUCCESS")),
        };
        sealed.push(seal_binance_market_tape_triplet(&triplet, &trust)?);
    }
    if args.require_lob_continuity {
        verify_binance_market_tape_for_strict_gate(sealed)?;
    } else {
        verify_binance_market_tape_with_required_trade_summaries(sealed)?;
    }
    println!(
        "strict market-tape verification: ok ({} segments)",
        count
    );
    Ok(())
}

fn queue_snapshot_resyncs(
    config: &Config,
    queues: &HashMap<String, SnapshotResyncSender>,
    requests: Vec<SnapshotRequest>,
) -> anyhow::Result<()> {
    for request in requests {
        if config.is_excluded(&request.symbol) {
            continue;
        }
        let queue = queues
            .get(&request.symbol)
            .ok_or_else(|| anyhow::anyhow!("snapshot producer missing {}", request.symbol))?;
        queue.enqueue(request)?;
    }
    Ok(())
}

fn archive_queue_capacity(max_buffered_diffs: usize, high_rate_shards: usize) -> usize {
    max_buffered_diffs
        .saturating_add(high_rate_shards.saturating_mul(HIGH_RATE_SHARD_QUEUE_BACKLOG))
        .min(MAX_ARCHIVE_QUEUE_CAPACITY)
}

async fn run_session(
    config: Arc<Config>,
    mut shutdown: watch::Receiver<bool>,
    watchdog: ProcessWatchdog,
    catalog_updates: &mut watch::Receiver<Option<SymbolCatalog>>,
) -> anyhow::Result<Option<SymbolCatalog>> {
    let session_id = format!("{:x}-{}", now_ns()?, std::process::id());
    let mut process_state = ProcessState::new(false);
    let active_symbols = config.active_symbols();
    if active_symbols.is_empty() {
        anyhow::bail!("no active symbols remain after runtime exclusions");
    }
    let stream_shards = config.stream_shards();
    watchdog.reset_session_diagnostics(&stream_shards);
    let high_rate_shards = stream_shards
        .iter()
        .filter(|shard| shard.is_high_rate())
        .count();
    let queue_capacity = archive_queue_capacity(config.max_buffered_diffs, high_rate_shards);
    let (sender, mut receiver) = mpsc::channel(queue_capacity);
    watchdog.record_queue_health(QueueHealth::from_sender(&sender));
    let (rotation_pause_tx, rotation_pause_rx) = watch::channel(0_u64);
    let (rotation_resume_tx, rotation_resume_rx) = watch::channel(0_u64);
    let mut rotation_epoch = 0_u64;
    let (session_stop_tx, session_stop_rx) = watch::channel(false);
    let mut tasks = JoinSet::new();
    let expected_shards = stream_shards.len();
    let snapshot_shards = config.snapshot_producer_symbols();
    let snapshot_producers = snapshot_shards.len();
    let expected_rotation_producers = expected_shards
        .checked_add(snapshot_producers)
        .context("rotation producer count overflow")?;
    let rotation_producers = (0..expected_rotation_producers)
        .map(|id| {
            RotationProducer::shared(
                id,
                if id < expected_shards {
                    "websocket"
                } else {
                    "snapshot"
                },
            )
        })
        .collect::<Vec<_>>();
    let expected_streams = stream_shards
        .iter()
        .map(|shard| shard.streams.len())
        .sum::<usize>();
    // One message per websocket shard, fanned out to every snapshot producer so
    // each waits for full stream coverage before pulling REST snapshots. Every
    // producer subscribes before any websocket task is spawned: on the
    // multi-thread runtime a spawned task may run immediately, and a coverage
    // notification sent into an empty broadcast set would be dropped and never
    // re-announced.
    let (stream_connected_tx, _) = broadcast::channel(expected_shards.max(1));
    let snapshot_subscriptions = (0..snapshot_producers)
        .map(|_| stream_connected_tx.subscribe())
        .collect::<Vec<_>>();
    let mut snapshot_resync_queues = HashMap::new();
    // One process-wide REST rate limiter shared by every snapshot producer, so
    // N shards cannot multiply SNAPSHOT_REQUESTS_PER_SECOND by N.
    let snapshot_rate_limiter = snapshot_rate_limiter(config.snapshot_requests_per_second);
    for (producer_id, shard) in stream_shards.into_iter().enumerate() {
        let stall_timeout = shard.stall_timeout(config.stall_timeout);
        tasks.spawn(ROTATION_PRODUCER.scope(
            rotation_producers[producer_id].clone(),
            receive_url(ReceiveUrlParams {
                market: config.market,
                shard,
                sender: sender.clone(),
                stream_connected: stream_connected_tx.clone(),
                shutdown: session_stop_rx.clone(),
                timeouts: StreamTimeouts {
                    stall_timeout,
                    reconnect_frame_timeout: config.stall_timeout,
                    subscription_proof_timeout: SUBSCRIPTION_PROOF_TIMEOUT,
                },
                watchdog: watchdog.clone(),
                producer_id,
                rotation_pause: rotation_pause_rx.clone(),
                rotation_resume: rotation_resume_rx.clone(),
            }),
        ));
    }
    for (index, (symbols, subscription)) in snapshot_shards
        .into_iter()
        .zip(snapshot_subscriptions)
        .enumerate()
    {
        let (resync_tx, resync_rx) = snapshot_resync_channel();
        for symbol in &symbols {
            anyhow::ensure!(
                snapshot_resync_queues
                    .insert(symbol.clone(), resync_tx.clone())
                    .is_none(),
                "snapshot producer catalog contains duplicate symbol {symbol}"
            );
        }
        tasks.spawn(ROTATION_PRODUCER.scope(
            rotation_producers[expected_shards + index].clone(),
            produce_snapshots_after_streams_connect(SnapshotProducerParams {
                config: config.clone(),
                sender: sender.clone(),
                shutdown: session_stop_rx.clone(),
                stream_connected: subscription,
                expected_shards,
                producer_id: expected_shards + index,
                rotation_pause: rotation_pause_rx.clone(),
                rotation_resume: rotation_resume_rx.clone(),
                symbols,
                resync_requests: resync_rx,
                announce_coverage: index == 0,
                rate_limiter: snapshot_rate_limiter.clone(),
            }),
        ));
    }
    let mut states = active_symbols
        .iter()
        .map(|symbol| (symbol.clone(), OrderBookState::new(symbol, config.market)))
        .collect::<HashMap<_, _>>();
    let mut budget = PendingBudget::new(config.max_pending_diffs);
    let mut segment = Segment::create(config.segment_config(), now_ns()?)?;
    segment.write(
        "session_start",
        json!({
            "session_id": session_id,
            "market": config.market.as_str(),
            "symbols": active_symbols.len(),
            "websocket_shards": expected_shards,
            "websocket_streams": expected_streams,
            "stream_types": config.stream_types(),
        }),
        now_ns()?,
    )?;
    let mut last_health = Instant::now() - Duration::from_secs(60);
    let mut failure = None;
    let mut sync_deadline = None;
    let mut snapshot_completions = 0_usize;
    let mut pending_segment_finalizer = None;
    let mut next_catalog = None;

    loop {
        let mut pending_action = ProcessAction::None;
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    // Defensive in case a future shutdown publisher bypasses
                    // publish_global_shutdown: disarm before task drain and
                    // final segment compression begin.
                    watchdog.disarm();
                    break;
                }
            }
            changed = catalog_updates.changed(), if config.dynamic_symbols => {
                if changed.is_err() {
                    failure = Some(SessionFailure::new(
                        anyhow::anyhow!("catalog refresh worker stopped"),
                        "catalog_refresh",
                    ));
                    break;
                }
                if let Some(catalog) = catalog_updates.borrow_and_update().clone() {
                    if config.catalog_changed(&catalog) {
                        info!(old_symbols = active_symbols.len(), new_symbols = catalog.symbols.len(),
                            "catalog changed; closing capture generation before adopting new scope");
                        next_catalog = Some(catalog);
                        break;
                    }
                }
            }
            joined = tasks.join_next(), if !tasks.is_empty() => {
                match joined {
                    Some(Ok(Ok(TaskExit::Stopped(Some(event))))) => {
                        match process_event(
                            &config, &mut segment, &mut states, &mut budget, &session_id, event,
                            &mut process_state,
                        ) {
                            Ok(action) => pending_action = action,
                            Err(error) => {
                                failure = Some(SessionFailure::new(error, "process_event"));
                                break;
                            }
                        }
                        watchdog.mark_processed();
                        watchdog.record_queue_health(QueueHealth::from_sender(&sender));
                    }
                    Some(Ok(Ok(TaskExit::Stopped(None)))) if *session_stop_rx.borrow() => {},
                    Some(Ok(Ok(TaskExit::Stopped(None)))) => {
                        failure = Some(SessionFailure::new(
                            anyhow::anyhow!("producer stopped unexpectedly"),
                            "producer_exit",
                        ));
                        break;
                    }
                    Some(Ok(Err(error))) => {
                        failure = Some(SessionFailure::new(error, "producer_task"));
                        break;
                    }
                    Some(Err(error)) => {
                        failure = Some(SessionFailure::new(error.into(), "producer_join"));
                        break;
                    }
                    None => break,
                }
            }
            event = receiver.recv() => {
                match event {
                    Some(event) => {
                        match process_event(
                            &config, &mut segment, &mut states, &mut budget, &session_id, event,
                            &mut process_state,
                        ) {
                            Ok(action) => pending_action = action,
                            Err(error) => {
                                failure = Some(SessionFailure::new(error, "process_event"));
                                break;
                            }
                        }
                        watchdog.mark_processed();
                        watchdog.record_queue_health(QueueHealth::from_sender(&sender));
                    }
                    None => {
                        failure = Some(SessionFailure::new(
                            anyhow::anyhow!("archive queue closed"),
                            "archive_queue",
                        ));
                        break;
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }

        match pending_action {
            action if action.restarts_capture_session() => break,
            ProcessAction::None => {}
            ProcessAction::Excluded => unreachable!("excluded action must restart the session"),
            ProcessAction::InitialSnapshotsComplete => {
                snapshot_completions += 1;
                if snapshot_initialization_complete(snapshot_completions, snapshot_producers) {
                    sync_deadline = Some(Instant::now() + config.sync_timeout);
                }
            }
            ProcessAction::ResyncSnapshots(requests) => {
                if let Err(error) =
                    queue_snapshot_resyncs(&config, &snapshot_resync_queues, requests)
                {
                    failure = Some(SessionFailure::new(error, "snapshot_resync"));
                    break;
                }
                if snapshot_initialization_complete(snapshot_completions, snapshot_producers) {
                    sync_deadline = Some(Instant::now() + config.sync_timeout);
                }
            }
        }

        if let Err(error) = poll_finished_segment_finalizer(&mut pending_segment_finalizer).await {
            failure = Some(SessionFailure::new(error, "scheduled_segment_finalizer"));
            break;
        }

        // This must live outside the biased select: under continuous market
        // data receiver.recv() is always ready and the timer branch can starve.
        let segment_is_due = match segment_due(&segment, config.segment_seconds) {
            Ok(is_due) => is_due,
            Err(error) => {
                failure = Some(SessionFailure::new(error, "segment_rotation_schedule"));
                break;
            }
        };
        if segment_is_due
            && pending_segment_finalizer
                .as_ref()
                .is_none_or(|finalizer| finalizer.is_finished())
        {
            if let Err(error) =
                collect_pending_segment_finalizer(&mut pending_segment_finalizer).await
            {
                failure = Some(SessionFailure::new(error, "scheduled_segment_finalizer"));
                break;
            }
            // Each producer emits its barrier after every event whose receive
            // timestamp it has already captured on that producer's sender.
            rotation_epoch = match rotation_epoch.checked_add(1) {
                Some(epoch) => epoch,
                None => {
                    failure = Some(SessionFailure::new(
                        anyhow::anyhow!("segment rotation epoch overflow"),
                        "segment_rotation_epoch",
                    ));
                    break;
                }
            };
            for producer in &rotation_producers {
                producer
                    .requested_epoch
                    .store(rotation_epoch, Ordering::Relaxed);
            }
            if rotation_pause_tx.send(rotation_epoch).is_err() {
                failure = Some(SessionFailure::new(anyhow::anyhow!(
                    "collector producers stopped before segment rotation"
                ), "rotation_pause"));
                break;
            }
            let barriers = match await_rotation_barriers(
                &config,
                &mut receiver,
                &mut tasks,
                &mut RotationBarrierState {
                    segment: &mut segment,
                    states: &mut states,
                    budget: &mut budget,
                    process_state: &mut process_state,
                    snapshot_resync_queues: &snapshot_resync_queues,
                },
                &RotationBarrierSpec {
                    session_id: &session_id,
                    expected_producers: expected_rotation_producers,
                    epoch: rotation_epoch,
                    watchdog: Some(&watchdog),
                    rotation_producers: &rotation_producers,
                },
            )
            .await
            {
                Ok(result) => result,
                Err(error) => {
                    let _ = rotation_resume_tx.send(rotation_epoch);
                    failure = Some(SessionFailure::new(error, "rotation_barrier"));
                    break;
                }
            };
            let completed_during_barrier = match barriers {
                RotationBarrierResult::Ready {
                    initial_snapshots_complete,
                    ..
                } => initial_snapshots_complete,
            };
            snapshot_completions += completed_during_barrier;
            if snapshot_initialization_complete(snapshot_completions, snapshot_producers) {
                sync_deadline = Some(Instant::now() + config.sync_timeout);
            }
            let next_segment = match begin_segment_rotation(
                &mut segment,
                &config,
                &states,
                &session_id,
                "scheduled",
                &process_state,
            ) {
                Ok(next_segment) => next_segment,
                Err(error) => {
                    let _ = rotation_resume_tx.send(rotation_epoch);
                    failure = Some(SessionFailure::new(error, "segment_rotation_open"));
                    break;
                }
            };
            pending_segment_finalizer = Some(finish_segment_rotation(
                &mut segment,
                next_segment,
                &rotation_resume_tx,
                rotation_epoch,
            ));
        }

        if states.values().all(|state| state.synced) {
            sync_deadline = None;
        } else if sync_timed_out(&states, sync_deadline, Instant::now()) {
            let missing = states
                .iter()
                .filter(|(_, state)| !state.synced)
                .map(|(symbol, _)| symbol.as_str())
                .collect::<Vec<_>>();
            failure = Some(SessionFailure::new(
                anyhow::anyhow!("snapshot sync timed out: {missing:?}"),
                "snapshot_sync",
            ));
            break;
        }

        if last_health.elapsed() >= Duration::from_secs(30) {
            watchdog.record_queue_health(QueueHealth::from_sender(&sender));
            let status = if !process_state.depth_streams_healthy() {
                "reconnecting"
            } else if states.values().all(|state| state.synced) {
                "synced"
            } else {
                "syncing"
            };
            let manifest_count = match files_with_suffix(&config.spool_dir, ".manifest.json") {
                Ok(manifests) => manifests.len(),
                Err(error) => {
                    failure = Some(SessionFailure::new(error, "health_manifest_scan"));
                    break;
                }
            };
            if let Err(error) = write_health(
                &config.spool_dir,
                LobHealthReport {
                    market: config.market,
                    dataset: &config.dataset,
                    session_id: &session_id,
                    status,
                    sequence_gaps: process_state.health_sequence_gaps(),
                    sequence_gap_total: process_state.health_sequence_gap_total(),
                    pending_upload_segments: manifest_count,
                    queue: QueueHealth::from_sender(&sender),
                    states: &states,
                },
            ) {
                failure = Some(SessionFailure::new(error, "health_write"));
                break;
            }
            last_health = Instant::now();
        }
    }

    let final_queue_health =
        begin_session_teardown(&session_id, failure.as_ref(), &session_stop_tx, sender);
    if let Err(error) = collect_pending_segment_finalizer(&mut pending_segment_finalizer).await {
        retain_finalizer_failure(&session_id, &mut failure, error);
    }
    while let Some(joined) = tasks.join_next().await {
        if let Ok(Ok(TaskExit::Stopped(Some(event)))) = joined {
            archive_only(&mut segment, &session_id, config.market, event)?;
        }
    }
    while let Ok(event) = receiver.try_recv() {
        archive_only(&mut segment, &session_id, config.market, event)?;
    }
    if failure.is_some() || next_catalog.is_some() {
        segment.mark_replay_unsafe();
    }
    let _ = close_segment(
        segment,
        &config,
        &states,
        &session_id,
        "shutdown",
        &process_state,
    )?;
    write_health(
        &config.spool_dir,
        LobHealthReport {
            market: config.market,
            dataset: &config.dataset,
            session_id: &session_id,
            status: if failure.is_some() {
                "reconnecting"
            } else {
                "stopped"
            },
            sequence_gaps: process_state.health_sequence_gaps(),
            sequence_gap_total: process_state.health_sequence_gap_total(),
            pending_upload_segments: files_with_suffix(&config.spool_dir, ".manifest.json")?.len(),
            queue: final_queue_health,
            states: &states,
        },
    )?;
    if let Some(error) = failure {
        Err(error.error)
    } else {
        Ok(next_catalog)
    }
}

struct SessionFailure {
    error: anyhow::Error,
    phase: &'static str,
}

impl SessionFailure {
    fn new(error: anyhow::Error, phase: &'static str) -> Self {
        Self { error, phase }
    }

    fn report(&self, session_id: &str, failure_role: &str) {
        error!(
            session_id,
            phase = self.phase,
            failure_role,
            error = %bounded_log_error(&self.error),
            "capture session failure"
        );
    }
}

fn begin_session_teardown(
    session_id: &str,
    failure: Option<&SessionFailure>,
    session_stop_tx: &watch::Sender<bool>,
    sender: mpsc::Sender<Event>,
) -> QueueHealth {
    // Flush the first cause before stopping producers or awaiting any cleanup.
    if let Some(failure) = failure {
        failure.report(session_id, "primary");
    }
    let _ = session_stop_tx.send(true);
    let queue_health = QueueHealth::from_sender(&sender);
    drop(sender);
    queue_health
}

fn retain_finalizer_failure(
    session_id: &str,
    failure: &mut Option<SessionFailure>,
    error: anyhow::Error,
) {
    let finalizer_failure = SessionFailure::new(error, "scheduled_segment_finalizer");
    if failure.is_some() {
        finalizer_failure.report(session_id, "secondary");
    } else {
        finalizer_failure.report(session_id, "primary");
        *failure = Some(finalizer_failure);
    }
}

fn sync_timed_out(
    states: &HashMap<String, OrderBookState>,
    deadline: Option<Instant>,
    now: Instant,
) -> bool {
    deadline.is_some_and(|deadline| now > deadline && states.values().any(|state| !state.synced))
}

fn snapshot_initialization_complete(completions: usize, producers: usize) -> bool {
    completions >= producers
}

fn depth_symbols_for_streams(streams: &[String]) -> anyhow::Result<Vec<String>> {
    let mut symbols = BTreeSet::new();
    for stream in streams {
        if !stream.ends_with("@depth@100ms") {
            continue;
        }
        let (symbol, channel) = stream
            .split_once('@')
            .context("stream disconnect evidence is missing a channel")?;
        anyhow::ensure!(
            channel == "depth@100ms",
            "depth reconnect evidence has the wrong channel {channel}"
        );
        symbols.insert(symbol.to_ascii_uppercase());
    }
    Ok(symbols.into_iter().collect())
}

fn invalidate_depth_resync_targets(
    states: &mut HashMap<String, OrderBookState>,
    budget: &mut PendingBudget,
    process_state: &mut ProcessState,
    streams: &[String],
) -> anyhow::Result<()> {
    for symbol in depth_symbols_for_streams(streams)? {
        let state = states
            .get_mut(&symbol)
            .ok_or_else(|| anyhow::anyhow!("unconfigured symbol {symbol}"))?;
        state.invalidate_for_resync(budget);
        process_state.depth_source_clocks.reset_symbol(&symbol);
        process_state.bump_snapshot_generation(&symbol);
    }
    Ok(())
}

fn request_order_book_resync(
    states: &mut HashMap<String, OrderBookState>,
    budget: &mut PendingBudget,
    process_state: &mut ProcessState,
    symbol: &str,
    pending_diff: Option<DepthDiff>,
) -> anyhow::Result<ProcessAction> {
    let state = states
        .get_mut(symbol)
        .ok_or_else(|| anyhow::anyhow!("unconfigured symbol {symbol}"))?;
    state.invalidate_for_resync(budget);
    // The websocket subscription is still proof-verified; only this local
    // order book lost continuity.
    state.verify_stream_coverage();
    process_state
        .active_order_book_gaps
        .insert(symbol.to_owned());
    process_state.order_book_sequence_gap_total = process_state
        .order_book_sequence_gap_total
        .saturating_add(1);
    if let Some(diff) = pending_diff {
        state.apply_diff(&diff, budget)?;
    }
    let generation = process_state.bump_snapshot_generation(symbol);
    Ok(ProcessAction::ResyncSnapshots(vec![SnapshotRequest {
        symbol: symbol.to_owned(),
        generation,
    }]))
}

struct OrderBookErrorContext<'a> {
    session_id: &'a str,
    symbol: &'a str,
    received_at_ns: u64,
    error: anyhow::Error,
    pending_diff: Option<DepthDiff>,
}

fn handle_order_book_error(
    segment: &mut Segment,
    states: &mut HashMap<String, OrderBookState>,
    budget: &mut PendingBudget,
    process_state: &mut ProcessState,
    ctx: OrderBookErrorContext<'_>,
) -> anyhow::Result<ProcessAction> {
    let OrderBookErrorContext {
        session_id,
        symbol,
        received_at_ns,
        error,
        pending_diff,
    } = ctx;
    segment.mark_replay_unsafe();
    segment.write(
        "sequence_gap",
        json!({
            "session_id":session_id,
            "kind":"order_book_sequence",
            "symbol":symbol,
            "error":error.to_string(),
        }),
        received_at_ns,
    )?;
    if error
        .downcast_ref::<SequenceGap>()
        .is_none_or(|gap| gap.symbol != symbol)
    {
        process_state.sequence_gaps += 1;
        return Err(error);
    }

    request_order_book_resync(states, budget, process_state, symbol, pending_diff)
}

struct StaleRawTradeRecord<'a> {
    session_id: &'a str,
    trade: &'a RawTrade,
    frame: Value,
    producer_id: usize,
    recv_minus_event_ms: u64,
    event_minus_trade_ms: u64,
    recv_minus_trade_ms: u64,
    archived_only: bool,
}

fn write_stale_raw_trade(
    segment: &mut Segment,
    record: StaleRawTradeRecord<'_>,
) -> anyhow::Result<()> {
    let StaleRawTradeRecord {
        session_id,
        trade,
        frame,
        producer_id,
        recv_minus_event_ms,
        event_minus_trade_ms,
        recv_minus_trade_ms,
        archived_only,
    } = record;
    anyhow::ensure!(
        recv_minus_event_ms > MAX_SOURCE_DELAY_MS,
        "stale raw trade does not exceed the governed delay"
    );
    let stream = frame
        .get("stream")
        .and_then(Value::as_str)
        .context("stale raw trade frame is missing stream")?;
    let mut row = json!({
        "session_id":session_id,
        "producer_id":producer_id,
        "stream":stream,
        "symbol":trade.symbol,
        "E":trade.event_time_ms,
        "T":trade.trade_time_ms,
        "recv_minus_event_ms":recv_minus_event_ms,
        "event_minus_trade_ms":event_minus_trade_ms,
        "recv_minus_trade_ms":recv_minus_trade_ms,
        "frame":frame,
    });
    if archived_only {
        row["archived_only"] = json!(true);
    }
    segment.write("stale_raw_trade", row, trade.received_at_ns)
}

fn write_stale_book_ticker(
    segment: &mut Segment,
    session_id: &str,
    ticker: &BookTicker,
    frame: Value,
    producer_id: usize,
    receive_minus_event_ms: u64,
    archived_only: bool,
) -> anyhow::Result<()> {
    let data = frame.get("data").unwrap_or(&frame);
    let event_time_ms = data
        .get("E")
        .and_then(Value::as_u64)
        .context("stale book ticker frame is missing E")?;
    let transaction_time_ms = data
        .get("T")
        .map(|value| {
            value
                .as_u64()
                .context("stale book ticker frame has malformed T")
        })
        .transpose()?;
    anyhow::ensure!(
        transaction_time_ms.is_none_or(|transaction| transaction <= event_time_ms),
        "stale book ticker source clocks are reversed"
    );
    let expected_receive_minus_event_ms = (ticker.received_at_ns / 1_000_000)
        .saturating_sub(event_time_ms);
    anyhow::ensure!(
        expected_receive_minus_event_ms > MAX_SOURCE_DELAY_MS
            && expected_receive_minus_event_ms == receive_minus_event_ms,
        "stale book ticker delay does not exceed the governed limit"
    );
    let mut row = json!({
        "session_id":session_id,
        "producer_id":producer_id,
        "symbol":ticker.symbol,
        "E":event_time_ms,
        "receive_minus_event_ms":receive_minus_event_ms,
        "frame":frame,
    });
    if archived_only {
        row["archived_only"] = json!(true);
    }
    if let Some(transaction_time_ms) = transaction_time_ms {
        row["T"] = json!(transaction_time_ms);
        row["event_minus_transaction_ms"] = json!(event_time_ms - transaction_time_ms);
    }
    segment.write(
        "stale_book_ticker",
        row,
        ticker.received_at_ns,
    )
}

fn process_event(
    config: &Config,
    segment: &mut Segment,
    states: &mut HashMap<String, OrderBookState>,
    budget: &mut PendingBudget,
    session_id: &str,
    event: Event,
    process_state: &mut ProcessState,
) -> anyhow::Result<ProcessAction> {
    match event {
        Event::Diff {
            received_at_ns,
            frame,
            depth,
        } => {
            let ValidatedDepth { diff, source_clock } = *depth;
            if config.is_excluded(&diff.symbol) {
                return Ok(ProcessAction::None);
            }
            let symbol = diff.symbol.clone();
            let stream_name = format!("{}@depth@100ms", diff.symbol.to_ascii_lowercase());
            if source_clock.symbol != diff.symbol {
                anyhow::bail!("depth sequence and source-clock symbols disagree");
            }
            if let Err(error) = process_state.depth_source_clocks.observe(&source_clock) {
                segment.mark_replay_unsafe();
                let local_gap = error
                    .downcast_ref::<DepthSequenceGap>()
                    .is_some_and(|gap| gap.symbol == symbol);
                segment.write(
                    "sequence_gap",
                    json!({
                        "session_id":session_id,
                        "kind":"depth_source_clock",
                        "symbol":diff.symbol,
                        "error":error.to_string(),
                        "frame":frame,
                    }),
                    received_at_ns,
                )?;
                if local_gap {
                    process_state.depth_source_clocks.reset_symbol(&symbol);
                    return request_order_book_resync(
                        states,
                        budget,
                        process_state,
                        &symbol,
                        Some(diff),
                    );
                }
                process_state.sequence_gaps += 1;
                return Err(error);
            }
            segment.write(
                "diff",
                json!({"session_id":session_id,"frame":frame}),
                received_at_ns,
            )?;
            let state = states
                .get_mut(&symbol)
                .ok_or_else(|| anyhow::anyhow!("unconfigured symbol {symbol}"))?;
            if let Err(error) = state.apply_diff(&diff, budget) {
                return handle_order_book_error(
                    segment,
                    states,
                    budget,
                    process_state,
                    OrderBookErrorContext {
                        session_id,
                        symbol: &symbol,
                        received_at_ns,
                        error,
                        pending_diff: Some(diff),
                    },
                );
            }
            process_state.mark_stream_observed(&stream_name);
        }
        Event::AggregateTrade { trade, frame } => {
            if config.is_excluded(&trade.symbol) {
                return Ok(ProcessAction::None);
            }
            if !states.contains_key(&trade.symbol) {
                anyhow::bail!("unconfigured symbol {}", trade.symbol);
            }
            if let Err(error) = process_state.aggregate_trades.observe(&trade) {
                segment.mark_replay_unsafe();
                process_state.sequence_gaps += 1;
                segment.write(
                    "aggregate_trade_gap",
                    json!({
                        "session_id":session_id,
                        "symbol":trade.symbol,
                        "error":error.to_string(),
                        "frame":frame,
                    }),
                    trade.received_at_ns,
                )?;
                return Err(error);
            }
            segment.write(
                "agg_trade",
                json!({"session_id":session_id,"frame":frame}),
                trade.received_at_ns,
            )?;
            let stream_name = format!("{}@aggTrade", trade.symbol.to_ascii_lowercase());
            process_state.mark_stream_observed(&stream_name);
        }
        Event::RawTrade { trade, frame } => {
            if config.is_excluded(&trade.symbol) {
                return Ok(ProcessAction::None);
            }
            if !states.contains_key(&trade.symbol) {
                anyhow::bail!("unconfigured symbol {}", trade.symbol);
            }
            let zero_price = trade.price == rust_decimal::Decimal::ZERO;
            if zero_price && config.market != Market::Usdm {
                anyhow::bail!(
                    "zero-price raw trade is unsupported for {:?}",
                    config.market
                );
            }
            let sequence_result = match process_state.raw_trade_stale_ranges.remove(&trade.symbol) {
                Some((stale_start_id, stale_end_id)) => process_state
                    .raw_trades
                    .observe_after_stale_range(&trade, stale_start_id, stale_end_id),
                None => process_state.raw_trades.observe(&trade),
            };
            if let Err(error) = sequence_result {
                segment.mark_replay_unsafe();
                process_state.sequence_gaps += 1;
                segment.write(
                    "sequence_gap",
                    json!({
                        "session_id":session_id,
                        "kind":"raw_trade_sequence",
                        "symbol":trade.symbol,
                        "error":error.to_string(),
                        "frame":frame,
                    }),
                    trade.received_at_ns,
                )?;
                return Err(error);
            }
            if zero_price {
                segment.write(
                    "raw_trade_zero_price",
                    json!({"session_id":session_id,"frame":frame}),
                    trade.received_at_ns,
                )?;
            } else {
                segment.write(
                    "raw_trade",
                    json!({"session_id":session_id,"frame":frame}),
                    trade.received_at_ns,
                )?;
            }
            let stream_name = format!("{}@trade", trade.symbol.to_ascii_lowercase());
            process_state.mark_stream_observed(&stream_name);
        }
        Event::BookTicker { ticker, frame } => {
            if config.is_excluded(&ticker.symbol) {
                return Ok(ProcessAction::None);
            }
            if !states.contains_key(&ticker.symbol) {
                anyhow::bail!("unconfigured symbol {}", ticker.symbol);
            }
            segment.write(
                "book_ticker",
                json!({"session_id":session_id,"frame":frame}),
                ticker.received_at_ns,
            )?;
            let stream_name = format!("{}@bookTicker", ticker.symbol.to_ascii_lowercase());
            process_state.mark_stream_observed(&stream_name);
        }
        Event::StaleBookTicker {
            ticker,
            frame,
            producer_id,
            receive_minus_event_ms,
        } => {
            anyhow::ensure!(
                config.market == Market::Usdm,
                "stale book tickers are USD-M only"
            );
            if config.is_excluded(&ticker.symbol) {
                return Ok(ProcessAction::None);
            }
            if !states.contains_key(&ticker.symbol) {
                anyhow::bail!("unconfigured symbol {}", ticker.symbol);
            }
            write_stale_book_ticker(
                segment,
                session_id,
                &ticker,
                frame,
                producer_id,
                receive_minus_event_ms,
                false,
            )?;
        }
        Event::StaleRawTrade {
            trade,
            frame,
            producer_id,
            recv_minus_event_ms,
            event_minus_trade_ms,
            recv_minus_trade_ms,
        } => {
            anyhow::ensure!(config.market == Market::Usdm, "stale raw trades are USD-M only");
            if config.is_excluded(&trade.symbol) {
                return Ok(ProcessAction::None);
            }
            if !states.contains_key(&trade.symbol) {
                anyhow::bail!("unconfigured symbol {}", trade.symbol);
            }
            let symbol = trade.symbol.clone();
            write_stale_raw_trade(
                segment,
                StaleRawTradeRecord {
                    session_id,
                    trade: &trade,
                    frame: frame.clone(),
                    producer_id,
                    recv_minus_event_ms,
                    event_minus_trade_ms,
                    recv_minus_trade_ms,
                    archived_only: false,
                },
            )?;
            if let Some((_, previous_stale_id)) =
                process_state.raw_trade_stale_ranges.get(&symbol).copied()
            {
                let expected_stale_id = previous_stale_id
                    .checked_add(1)
                    .context("raw trade stale id overflow")?;
                if trade.trade_id != expected_stale_id {
                    let error = anyhow::anyhow!(
                        "{} raw trade gap expected={} received={}",
                        symbol,
                        expected_stale_id,
                        trade.trade_id
                    );
                    segment.mark_replay_unsafe();
                    process_state.sequence_gaps += 1;
                    segment.write(
                        "sequence_gap",
                        json!({
                            "session_id":session_id,
                            "kind":"raw_trade_sequence",
                            "symbol":symbol,
                            "error":error.to_string(),
                            "frame":frame,
                        }),
                        trade.received_at_ns,
                    )?;
                    return Err(error);
                }
                if let Some(range) = process_state.raw_trade_stale_ranges.get_mut(&symbol) {
                    range.1 = trade.trade_id;
                }
            } else {
                process_state
                    .raw_trade_stale_ranges
                    .insert(symbol, (trade.trade_id, trade.trade_id));
            }
        }
        Event::ForceOrder { order, frame } => {
            anyhow::ensure!(
                config.market == Market::Usdm,
                "forceOrder liquidation streams are USD-M only"
            );
            if config.is_excluded(&order.symbol) {
                return Ok(ProcessAction::None);
            }
            if !states.contains_key(&order.symbol) {
                anyhow::bail!("unconfigured symbol {}", order.symbol);
            }
            segment.write(
                "force_order",
                json!({"session_id":session_id,"frame":frame}),
                order.received_at_ns,
            )?;
            let stream_name = format!("{}@forceOrder", order.symbol.to_ascii_lowercase());
            process_state.mark_stream_observed(&stream_name);
        }
        Event::Snapshot {
            received_at_ns,
            symbol,
            generation,
            request_started_at_ns,
            snapshot,
        } => {
            if config.is_excluded(&symbol) {
                return Ok(ProcessAction::None);
            }
            if generation != process_state.snapshot_generation(&symbol) {
                return Ok(ProcessAction::None);
            }
            segment.write(
                "snapshot",
                json!({
                    "session_id":session_id,
                    "symbol":symbol,
                    "request_started_at_ns":request_started_at_ns,
                    "snapshot":snapshot,
                }),
                received_at_ns,
            )?;
            let state = states
                .get_mut(&symbol)
                .ok_or_else(|| anyhow::anyhow!("unconfigured symbol {symbol}"))?;
            if let Err(error) = state.install_snapshot(&snapshot, budget) {
                return handle_order_book_error(
                    segment,
                    states,
                    budget,
                    process_state,
                    OrderBookErrorContext {
                        session_id,
                        symbol: &symbol,
                        received_at_ns,
                        error,
                        pending_diff: None,
                    },
                );
            }
            process_state.active_order_book_gaps.remove(&symbol);
        }
        Event::ExcludeSymbol { symbol, reason } => {
            config.exclude_symbol(&symbol);
            if let Some(mut state) = states.remove(&symbol) {
                state.invalidate_for_resync(budget);
            }
            segment.mark_replay_unsafe();
            segment.write(
                "symbol_excluded",
                json!({"session_id":session_id,"symbol":symbol,"reason":reason}),
                now_ns()?,
            )?;
            return Ok(ProcessAction::Excluded);
        }
        Event::InitialSnapshotsComplete => {
            return Ok(ProcessAction::InitialSnapshotsComplete);
        }
        Event::StreamCoverageVerified { shards } => {
            let stream_count = validate_stream_coverage_shards(&shards, states, &config.stream_types())?;
            let shard_count = shards.len();
            info!(
                shard_count,
                stream_count, "websocket stream coverage verified"
            );
            segment.write(
                "stream_coverage",
                json!({"session_id":session_id,"shards":shards}),
                now_ns()?,
            )?;
            process_state.stream_coverage_trusted = true;
            process_state.stream_coverage_shards = shards;
            for state in states.values_mut() {
                state.verify_stream_coverage();
            }
        }
        Event::StreamDisconnected { streams, reason } => {
            process_state.mark_shard_disconnected(streams.clone());
            invalidate_depth_resync_targets(states, budget, process_state, &streams)?;
            segment.mark_replay_unsafe();
            segment.write(
                "sequence_gap",
                json!({
                    "session_id":session_id,
                    "kind":"stream_disconnect",
                    "streams":streams,
                    "reason":reason,
                }),
                now_ns()?,
            )?;
            info!(reason, "websocket shard reconnecting");
        }
        Event::StreamReconnected { streams } => {
            for stream in &streams {
                process_state.mark_stream_observed(stream);
            }
            let resyncs = depth_symbols_for_streams(&streams)?
                .into_iter()
                .map(|symbol| {
                    let state = states
                        .get_mut(&symbol)
                        .ok_or_else(|| anyhow::anyhow!("unconfigured symbol {symbol}"))?;
                    state.verify_stream_coverage();
                    let generation = process_state.snapshot_generation(&symbol);
                    Ok(SnapshotRequest {
                        symbol,
                        generation,
                    })
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            info!(streams = ?streams, "websocket shard subscription proof restored");
            if !resyncs.is_empty() {
                return Ok(ProcessAction::ResyncSnapshots(resyncs));
            }
        }
        Event::RotationBarrier { .. } => {
            anyhow::bail!("rotation barrier reached normal event processing");
        }
    }
    Ok(ProcessAction::None)
}

struct RotationBarrierState<'a> {
    segment: &'a mut Segment,
    states: &'a mut HashMap<String, OrderBookState>,
    budget: &'a mut PendingBudget,
    process_state: &'a mut ProcessState,
    snapshot_resync_queues: &'a HashMap<String, SnapshotResyncSender>,
}

struct RotationBarrierSpec<'a> {
    session_id: &'a str,
    expected_producers: usize,
    epoch: u64,
    watchdog: Option<&'a ProcessWatchdog>,
    rotation_producers: &'a [Arc<RotationProducer>],
}

async fn await_rotation_barriers(
    config: &Config,
    receiver: &mut mpsc::Receiver<Event>,
    tasks: &mut JoinSet<anyhow::Result<TaskExit>>,
    state: &mut RotationBarrierState<'_>,
    spec: &RotationBarrierSpec<'_>,
) -> anyhow::Result<RotationBarrierResult> {
    let RotationBarrierState {
        segment,
        states,
        budget,
        process_state,
        snapshot_resync_queues,
    } = state;
    let RotationBarrierSpec {
        session_id,
        expected_producers,
        epoch,
        watchdog,
        rotation_producers,
    } = *spec;
    let acknowledgement_timeout = config
        .stall_timeout
        .max(SUBSCRIPTION_PROOF_TIMEOUT.saturating_add(Duration::from_secs(1)));
    let started = tokio::time::Instant::now();
    let deadline = started + acknowledgement_timeout;
    let queue_at_pause = receiver.len();
    let mut drained_events = 0_u64;
    let mut processing_elapsed = Duration::ZERO;
    let mut acknowledged = BTreeSet::new();
    let mut initial_snapshots_complete = 0_usize;
    let mut resync_requested = false;
    while acknowledged.len() < expected_producers {
        let event = tokio::select! {
            event = receiver.recv() => {
                event.context("archive queue closed while waiting for segment rotation barriers")?
            }
            joined = tasks.join_next(), if !tasks.is_empty() => {
                match joined {
                    Some(Ok(Ok(TaskExit::Stopped(Some(event))))) => {
                        process_event(
                            config,
                            segment,
                            states,
                            budget,
                            session_id,
                            event,
                            process_state,
                        )?;
                        if let Some(watchdog) = watchdog {
                            watchdog.mark_processed();
                        }
                        return Err(anyhow::anyhow!(
                            "collector producer stopped unexpectedly while awaiting segment rotation barrier"
                        ));
                    }
                    Some(Ok(Ok(TaskExit::Stopped(None)))) => {
                        return Err(anyhow::anyhow!(
                            "collector producer stopped unexpectedly while awaiting segment rotation barrier"
                        ));
                    }
                    Some(Ok(Err(error))) => return Err(error),
                    Some(Err(error)) => return Err(error.into()),
                    None => return Err(anyhow::anyhow!(
                        "collector producer set emptied while awaiting segment rotation barrier"
                    )),
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err(anyhow::anyhow!(
                    "collector producers did not acknowledge segment rotation epoch {epoch} within {}s; elapsed_ms={} queue_at_pause={} queue_remaining={} drained_events={} processing_elapsed_ms={} details={}",
                    acknowledgement_timeout.as_secs(),
                    started.elapsed().as_millis(),
                    queue_at_pause,
                    receiver.len(),
                    drained_events,
                    processing_elapsed.as_millis(),
                    rotation_timeout_details(expected_producers, &acknowledged, rotation_producers)
                ));
            }
        };
        match event {
            Event::RotationBarrier {
                producer_id,
                epoch: event_epoch,
            } => {
                anyhow::ensure!(
                    event_epoch == epoch,
                    "rotation barrier epoch mismatch: expected {epoch}, received {event_epoch}"
                );
                anyhow::ensure!(
                    producer_id < expected_producers,
                    "rotation barrier producer {producer_id} is outside expected range 0..{expected_producers}"
                );
                anyhow::ensure!(
                    acknowledged.insert(producer_id),
                    "duplicate rotation barrier from producer {producer_id} for epoch {epoch}"
                );
                if let Some(producer) = rotation_producers.get(producer_id) {
                    producer.observed_epoch.store(epoch, Ordering::Relaxed);
                }
                if let Some(watchdog) = watchdog {
                    watchdog.mark_processed();
                }
            }
            event => {
                let processing_started = Instant::now();
                let action = process_event(
                    config,
                    segment,
                    states,
                    budget,
                    session_id,
                    event,
                    process_state,
                )?;
                drained_events += 1;
                processing_elapsed += processing_started.elapsed();
                if let Some(watchdog) = watchdog {
                    watchdog.mark_processed();
                }
                if action.restarts_capture_session() {
                    return Err(anyhow::anyhow!(
                        "runtime exclusion reached segment rotation barrier"
                    ));
                }
                if matches!(action, ProcessAction::InitialSnapshotsComplete) {
                    initial_snapshots_complete += 1;
                } else if let ProcessAction::ResyncSnapshots(requests) = action {
                    queue_snapshot_resyncs(config, snapshot_resync_queues, requests)?;
                    resync_requested = true;
                }
            }
        }
    }
    Ok(RotationBarrierResult::Ready {
        initial_snapshots_complete,
        resync_requested,
    })
}

fn segment_due(segment: &Segment, segment_seconds: u64) -> anyhow::Result<bool> {
    segment_due_at(segment.start_ns, now_ns()?, segment_seconds)
}

fn segment_due_at(start_ns: u64, now_ns: u64, segment_seconds: u64) -> anyhow::Result<bool> {
    let segment_ns = segment_seconds
        .checked_mul(1_000_000_000)
        .context("segment duration overflow")?;
    let next_segment_boundary_ns = (start_ns / segment_ns)
        .checked_add(1)
        .and_then(|bucket| bucket.checked_mul(segment_ns))
        .context("next segment boundary overflow")?;
    Ok(now_ns >= next_segment_boundary_ns
        || segment_partition(start_ns)? != segment_partition(now_ns)?)
}

fn archive_only(
    segment: &mut Segment,
    session_id: &str,
    market: Market,
    event: Event,
) -> anyhow::Result<()> {
    if !matches!(
        &event,
        Event::InitialSnapshotsComplete | Event::StreamCoverageVerified { .. }
    ) {
        segment.mark_replay_unsafe();
    }
    match event {
        Event::Diff {
            received_at_ns,
            frame,
            ..
        } => segment.write(
            "diff",
            json!({"session_id":session_id,"archived_only":true,"frame":frame}),
            received_at_ns,
        ),
        Event::AggregateTrade { trade, frame } => segment.write(
            "agg_trade",
            json!({"session_id":session_id,"archived_only":true,"frame":frame}),
            trade.received_at_ns,
        ),
        Event::RawTrade { trade, frame } => {
            if trade.price == rust_decimal::Decimal::ZERO {
                anyhow::ensure!(
                    market == Market::Usdm,
                    "zero-price raw trade is unsupported for {:?}",
                    market
                );
                return segment.write(
                    "raw_trade_zero_price",
                    json!({"session_id":session_id,"archived_only":true,"frame":frame}),
                    trade.received_at_ns,
                );
            }
            segment.write(
                "raw_trade",
                json!({"session_id":session_id,"archived_only":true,"frame":frame}),
                trade.received_at_ns,
            )
        }
        Event::BookTicker { ticker, frame } => segment.write(
            "book_ticker",
            json!({"session_id":session_id,"archived_only":true,"frame":frame}),
            ticker.received_at_ns,
        ),
        Event::StaleBookTicker {
            ticker,
            frame,
            producer_id,
            receive_minus_event_ms,
        } => {
            anyhow::ensure!(
                market == Market::Usdm,
                "stale book tickers are USD-M only"
            );
            write_stale_book_ticker(
                segment,
                session_id,
                &ticker,
                frame,
                producer_id,
                receive_minus_event_ms,
                true,
            )
        }
        Event::StaleRawTrade {
            trade,
            frame,
            producer_id,
            recv_minus_event_ms,
            event_minus_trade_ms,
            recv_minus_trade_ms,
        } => {
            anyhow::ensure!(market == Market::Usdm, "stale raw trades are USD-M only");
            write_stale_raw_trade(
                segment,
                StaleRawTradeRecord {
                    session_id,
                    trade: &trade,
                    frame,
                    producer_id,
                    recv_minus_event_ms,
                    event_minus_trade_ms,
                    recv_minus_trade_ms,
                    archived_only: true,
                },
            )
        }
        Event::ForceOrder { order, frame } => segment.write(
            "force_order",
            json!({"session_id":session_id,"archived_only":true,"frame":frame}),
            order.received_at_ns,
        ),
        Event::Snapshot {
            received_at_ns,
            symbol,
            generation: _,
            request_started_at_ns,
            snapshot,
        } => segment.write(
            "snapshot",
            json!({
                "session_id":session_id,
                "archived_only":true,
                "symbol":symbol,
                "request_started_at_ns":request_started_at_ns,
                "snapshot":snapshot,
            }),
            received_at_ns,
        ),
        Event::ExcludeSymbol { symbol, reason } => segment.write(
            "symbol_excluded",
            json!({
                "session_id":session_id,
                "archived_only":true,
                "symbol":symbol,
                "reason":reason,
            }),
            now_ns()?,
        ),
        Event::InitialSnapshotsComplete => Ok(()),
        Event::StreamCoverageVerified { shards } => segment.write(
            "stream_coverage",
            json!({"session_id":session_id,"shards":shards}),
            now_ns()?,
        ),
        Event::StreamDisconnected { .. }
        | Event::StreamReconnected { .. }
        | Event::RotationBarrier { .. } => Ok(()),
    }
}

fn validate_stream_coverage_shards(
    shards: &[Vec<String>],
    states: &HashMap<String, OrderBookState>,
    stream_types: &[String],
) -> anyhow::Result<usize> {
    anyhow::ensure!(
        !shards.is_empty() && shards.iter().all(|shard| !shard.is_empty()),
        "stream coverage has an empty websocket shard"
    );
    let stream_count = shards.iter().map(Vec::len).sum::<usize>();
    let actual = shards.iter().flatten().cloned().collect::<BTreeSet<_>>();
    anyhow::ensure!(
        actual.len() == stream_count,
        "stream coverage contains duplicate streams"
    );
    let expected = states
        .keys()
        .flat_map(|symbol| {
            let symbol = symbol.to_ascii_lowercase();
            stream_types
                .iter()
                .map(move |stream_type| format!("{symbol}@{stream_type}"))
        })
        .collect::<BTreeSet<_>>();
    anyhow::ensure!(
        actual == expected,
        "stream coverage does not match the active catalog"
    );
    Ok(stream_count)
}

fn write_stream_coverage(
    segment: &mut Segment,
    session_id: &str,
    shards: &[Vec<String>],
    received_at_ns: u64,
) -> anyhow::Result<()> {
    anyhow::ensure!(!shards.is_empty(), "stream coverage evidence is empty");
    segment.write(
        "stream_coverage",
        json!({"session_id":session_id,"shards":shards}),
        received_at_ns,
    )
}

fn begin_segment_rotation(
    segment: &mut Segment,
    config: &Config,
    states: &HashMap<String, OrderBookState>,
    session_id: &str,
    reason: &str,
    process_state: &ProcessState,
) -> anyhow::Result<Segment> {
    let rotation_boundary_ns = now_ns()?;
    let seed_next = reason == "scheduled" && replay_seed_ready(segment, states, process_state);
    prepare_segment_for_close(
        segment,
        config,
        states,
        process_state,
        SegmentCloseMeta {
            session_id,
            reason,
            checkpoint_received_at_ns: rotation_boundary_ns,
        },
    )?;
    let mut next = Segment::create(config.segment_config(), rotation_boundary_ns)?;
    // The verified subscription catalog is recovery evidence even when a
    // reconnect, incomplete snapshot, or missing trade prevents replay seeding.
    // Keep it in every rotated part so losing this process does not also lose
    // the only catalog record with an already-finalized earlier segment.
    if process_state.stream_coverage_trusted {
        write_stream_coverage(
            &mut next,
            session_id,
            &process_state.stream_coverage_shards,
            rotation_boundary_ns,
        )?;
    }
    if seed_next {
        write_checkpoints(
            &mut next,
            states,
            session_id,
            "segment_open",
            true,
            rotation_boundary_ns,
        )?;
    } else {
        next.mark_replay_unsafe();
    }
    Ok(next)
}

type SegmentFinalizer = tokio::task::JoinHandle<anyhow::Result<Option<SegmentArtifacts>>>;

fn spawn_segment_finalizer<F>(finalizer: F) -> SegmentFinalizer
where
    F: FnOnce() -> anyhow::Result<Option<SegmentArtifacts>> + Send + 'static,
{
    tokio::task::spawn_blocking(finalizer)
}

async fn collect_segment_finalizer(finalizer: SegmentFinalizer) -> anyhow::Result<()> {
    finalizer
        .await
        .context("scheduled segment finalizer task failed")??;
    Ok(())
}

async fn collect_pending_segment_finalizer(
    pending: &mut Option<SegmentFinalizer>,
) -> anyhow::Result<()> {
    if let Some(finalizer) = pending.take() {
        collect_segment_finalizer(finalizer).await?;
    }
    Ok(())
}

async fn poll_finished_segment_finalizer(
    pending: &mut Option<SegmentFinalizer>,
) -> anyhow::Result<()> {
    if pending
        .as_ref()
        .is_some_and(|finalizer| finalizer.is_finished())
    {
        collect_pending_segment_finalizer(pending).await?;
    }
    Ok(())
}

fn finish_segment_rotation(
    segment: &mut Segment,
    next_segment: Segment,
    rotation_resume_tx: &watch::Sender<u64>,
    rotation_epoch: u64,
) -> SegmentFinalizer {
    let closing_segment = std::mem::replace(segment, next_segment);
    let _ = rotation_resume_tx.send(rotation_epoch);
    spawn_segment_finalizer(move || closing_segment.close())
}

fn replay_checkpoint_ready(
    segment: &Segment,
    states: &HashMap<String, OrderBookState>,
    process_state: &ProcessState,
) -> bool {
    segment.is_replay_safe() && replay_seed_ready(segment, states, process_state)
}

fn replay_seed_ready(
    segment: &Segment,
    states: &HashMap<String, OrderBookState>,
    process_state: &ProcessState,
) -> bool {
    // A transport reconnect cannot seed a checkpoint until every affected
    // market stream has passed through the sequence validators.
    process_state.streams_healthy()
        && process_state.depth_streams_healthy()
        && process_state.sequence_gaps == 0
        && process_state.stream_coverage_trusted
        && (!segment.requires_aggregate_trades() || segment.event_count("agg_trade") > 0)
        && !states.is_empty()
        && states.values().all(OrderBookState::continuity_complete)
}

fn write_checkpoints(
    segment: &mut Segment,
    states: &HashMap<String, OrderBookState>,
    session_id: &str,
    reason: &str,
    replay_safe: bool,
    received_at_ns: u64,
) -> anyhow::Result<()> {
    for state in states.values() {
        segment.write(
            "checkpoint",
            checkpoint_event(state.checkpoint(session_id)?, reason, replay_safe),
            received_at_ns,
        )?;
    }
    Ok(())
}

fn close_segment(
    segment: Segment,
    config: &Config,
    states: &HashMap<String, OrderBookState>,
    session_id: &str,
    reason: &str,
    process_state: &ProcessState,
) -> anyhow::Result<Option<hft_collector::lob_archiver::SegmentArtifacts>> {
    close_segment_at(
        segment,
        config,
        states,
        process_state,
        SegmentCloseMeta {
            session_id,
            reason,
            checkpoint_received_at_ns: now_ns()?,
        },
    )
}

struct SegmentCloseMeta<'a> {
    session_id: &'a str,
    reason: &'a str,
    checkpoint_received_at_ns: u64,
}

fn close_segment_at(
    mut segment: Segment,
    config: &Config,
    states: &HashMap<String, OrderBookState>,
    process_state: &ProcessState,
    meta: SegmentCloseMeta<'_>,
) -> anyhow::Result<Option<hft_collector::lob_archiver::SegmentArtifacts>> {
    prepare_segment_for_close(&mut segment, config, states, process_state, meta)?;
    segment.close()
}

fn prepare_segment_for_close(
    segment: &mut Segment,
    config: &Config,
    states: &HashMap<String, OrderBookState>,
    process_state: &ProcessState,
    meta: SegmentCloseMeta<'_>,
) -> anyhow::Result<()> {
    let SegmentCloseMeta {
        session_id,
        reason,
        checkpoint_received_at_ns,
    } = meta;
    let catalog = config.segment_config();
    segment.update_catalog(
        catalog.symbols,
        catalog.security_token_symbols,
        catalog.excluded_symbols,
    );
    if !replay_checkpoint_ready(segment, states, process_state) {
        segment.mark_replay_unsafe();
    }
    if states.values().all(|state| state.synced) {
        let checkpoint_replay_safe = segment.is_replay_safe();
        write_checkpoints(
            segment,
            states,
            session_id,
            reason,
            checkpoint_replay_safe,
            checkpoint_received_at_ns,
        )?;
    } else {
        segment.mark_replay_unsafe();
    }
    Ok(())
}

async fn send_stream_event(
    sender: &mpsc::Sender<Event>,
    event: Event,
    shutdown: &mut watch::Receiver<bool>,
) -> anyhow::Result<Option<TaskExit>> {
    match send_producer_event(sender, event, shutdown).await? {
        SendOutcome::Sent => Ok(None),
        SendOutcome::Shutdown(event) => Ok(Some(TaskExit::Stopped(Some(event)))),
    }
}

async fn send_producer_event(
    sender: &mpsc::Sender<Event>,
    event: Event,
    shutdown: &mut watch::Receiver<bool>,
) -> anyhow::Result<SendOutcome<Event>> {
    in_rotation_phase(
        RotationPhase::EventSend,
        send_or_shutdown(sender, event, shutdown),
    )
    .await
}

async fn write_subscription_proof<E>(
    write: impl Future<Output = Result<(), E>>,
    deadline: tokio::time::Instant,
    shutdown: &mut watch::Receiver<bool>,
    rotation_pause: &mut watch::Receiver<u64>,
) -> anyhow::Result<ProducerWait<anyhow::Result<()>>>
where
    E: std::error::Error + Send + Sync + 'static,
{
    wait_for_rotation_or_shutdown(
        in_rotation_phase(RotationPhase::ProofWrite, async {
            tokio::time::timeout_at(deadline, write)
                .await
                .context("websocket subscription proof request timed out")?
                .map_err(anyhow::Error::from)
        }),
        shutdown,
        rotation_pause,
    )
    .await
}

async fn acknowledge_rotation_pause(
    producer_id: usize,
    sender: &mpsc::Sender<Event>,
    rotation_pause: &mut watch::Receiver<u64>,
    rotation_resume: &mut watch::Receiver<u64>,
    last_pause_epoch: &mut u64,
    shutdown: &mut watch::Receiver<bool>,
) -> anyhow::Result<Option<TaskExit>> {
    let epoch = *rotation_pause.borrow_and_update();
    if epoch <= *last_pause_epoch {
        return Ok(None);
    }
    *last_pause_epoch = epoch;
    let _phase = rotation_phase(RotationPhase::BarrierSend);
    // The controller waits for every marker before setting the next boundary.
    match send_or_shutdown(
        sender,
        Event::RotationBarrier { producer_id, epoch },
        shutdown,
    )
    .await?
    {
        SendOutcome::Sent => {}
        SendOutcome::Shutdown(event) => return Ok(Some(TaskExit::Stopped(Some(event)))),
    }
    let _ = ROTATION_PRODUCER.try_with(|producer| {
        producer.enqueued_epoch.store(epoch, Ordering::Relaxed);
    });
    let _phase = rotation_phase(RotationPhase::Resume);
    loop {
        if *rotation_resume.borrow_and_update() >= epoch {
            return Ok(None);
        }
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return Ok(Some(TaskExit::Stopped(None)));
                }
            }
            changed = rotation_resume.changed() => {
                changed.context("segment rotation controller stopped before producer resume")?;
            }
        }
    }
}

async fn wait_for_rotation_or_shutdown<T>(
    wait: impl Future<Output = T>,
    shutdown: &mut watch::Receiver<bool>,
    rotation_pause: &mut watch::Receiver<u64>,
) -> anyhow::Result<ProducerWait<T>> {
    if *shutdown.borrow() {
        return Ok(ProducerWait::Stopped);
    }
    tokio::select! {
        biased;
        changed = shutdown.changed() => {
            if changed.is_err() || *shutdown.borrow() {
                Ok(ProducerWait::Stopped)
            } else {
                anyhow::bail!("shutdown watch changed without shutdown")
            }
        }
        changed = rotation_pause.changed() => {
            changed.context("segment rotation controller stopped before producer pause")?;
            Ok(ProducerWait::PauseRequested)
        }
        value = wait => Ok(ProducerWait::Ready(value)),
    }
}

fn snapshot_rate_limiter(
    requests_per_second: f64,
) -> Arc<tokio::sync::Mutex<tokio::time::Interval>> {
    let mut interval = tokio::time::interval(Duration::from_secs_f64(
        1.0 / requests_per_second.max(0.1),
    ));
    // A shared interval must not burst missed ticks after a slow response;
    // otherwise concurrent producers can exceed the venue's request limit.
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    Arc::new(tokio::sync::Mutex::new(interval))
}

async fn wait_for_snapshot_rate_slot(
    rate_limiter: &Arc<tokio::sync::Mutex<tokio::time::Interval>>,
    shutdown: &mut watch::Receiver<bool>,
    rotation_pause: &mut watch::Receiver<u64>,
) -> anyhow::Result<ProducerWait<()>> {
    let mut limiter = match wait_for_rotation_or_shutdown(
        in_rotation_phase(RotationPhase::RateLock, rate_limiter.lock()),
        shutdown,
        rotation_pause,
    )
    .await?
    {
        ProducerWait::Ready(limiter) => limiter,
        ProducerWait::PauseRequested => return Ok(ProducerWait::PauseRequested),
        ProducerWait::Stopped => return Ok(ProducerWait::Stopped),
    };
    match wait_for_rotation_or_shutdown(
        in_rotation_phase(RotationPhase::RateTick, limiter.tick()),
        shutdown,
        rotation_pause,
    )
    .await?
    {
        ProducerWait::Ready(_) => Ok(ProducerWait::Ready(())),
        ProducerWait::PauseRequested => Ok(ProducerWait::PauseRequested),
        ProducerWait::Stopped => Ok(ProducerWait::Stopped),
    }
}

async fn wait_for_stream_reconnect(
    sender: &mpsc::Sender<Event>,
    producer_id: usize,
    rotation_pause: &mut watch::Receiver<u64>,
    rotation_resume: &mut watch::Receiver<u64>,
    last_pause_epoch: &mut u64,
    shutdown: &mut watch::Receiver<bool>,
    backoff: &mut u64,
) -> anyhow::Result<Option<TaskExit>> {
    if let Some(exit) = acknowledge_rotation_pause(
        producer_id,
        sender,
        rotation_pause,
        rotation_resume,
        last_pause_epoch,
        shutdown,
    )
    .await?
    {
        return Ok(Some(exit));
    }
    let delay = *backoff;
    *backoff = (*backoff * 2).min(30);
    match wait_for_rotation_or_shutdown(
        tokio::time::sleep(Duration::from_secs(delay)),
        shutdown,
        rotation_pause,
    )
    .await?
    {
        ProducerWait::Ready(()) => Ok(None),
        ProducerWait::Stopped => Ok(Some(TaskExit::Stopped(None))),
        ProducerWait::PauseRequested => {
            acknowledge_rotation_pause(
                producer_id,
                sender,
                rotation_pause,
                rotation_resume,
                last_pause_epoch,
                shutdown,
            )
            .await
        }
    }
}

struct StreamTimeouts {
    stall_timeout: Duration,
    reconnect_frame_timeout: Duration,
    subscription_proof_timeout: Duration,
}

struct ReceiveUrlParams {
    market: Market,
    shard: StreamShard,
    sender: mpsc::Sender<Event>,
    stream_connected: broadcast::Sender<Vec<String>>,
    shutdown: watch::Receiver<bool>,
    timeouts: StreamTimeouts,
    watchdog: ProcessWatchdog,
    producer_id: usize,
    rotation_pause: watch::Receiver<u64>,
    rotation_resume: watch::Receiver<u64>,
}

async fn receive_url(params: ReceiveUrlParams) -> anyhow::Result<TaskExit> {
    let ReceiveUrlParams {
        market,
        shard,
        sender,
        stream_connected,
        mut shutdown,
        timeouts:
            StreamTimeouts {
                stall_timeout,
                reconnect_frame_timeout,
                subscription_proof_timeout,
            },
        watchdog,
        producer_id,
        mut rotation_pause,
        mut rotation_resume,
    } = params;
    let streams = shard.streams.iter().cloned().collect::<Vec<_>>();
    let proof_buffer_budget = shard.reconnect_proof_buffer_budget();
    let mut coverage_announced = false;
    let mut reconnect_backoff = 1_u64;
    let mut last_pause_epoch = 0_u64;

    loop {
        if let Some(exit) = acknowledge_rotation_pause(
            producer_id,
            &sender,
            &mut rotation_pause,
            &mut rotation_resume,
            &mut last_pause_epoch,
            &mut shutdown,
        )
        .await?
        {
            return Ok(exit);
        }
        let connection = match wait_for_rotation_or_shutdown(
            in_rotation_phase(
                RotationPhase::Connect,
                tokio::time::timeout(Duration::from_secs(20), connect_async(&shard.url)),
            ),
            &mut shutdown,
            &mut rotation_pause,
        )
        .await?
        {
            ProducerWait::Ready(connection) => connection,
            ProducerWait::PauseRequested => {
                if let Some(exit) = acknowledge_rotation_pause(
                    producer_id,
                    &sender,
                    &mut rotation_pause,
                    &mut rotation_resume,
                    &mut last_pause_epoch,
                    &mut shutdown,
                )
                .await?
                {
                    return Ok(exit);
                }
                continue;
            }
            ProducerWait::Stopped => return Ok(TaskExit::Stopped(None)),
        };
        let mut websocket = match connection {
            Ok(Ok((websocket, _))) => websocket,
            Ok(Err(error)) if coverage_announced => {
                warn!(error = %error, "websocket reconnect failed");
                if let Some(exit) = wait_for_stream_reconnect(
                    &sender,
                    producer_id,
                    &mut rotation_pause,
                    &mut rotation_resume,
                    &mut last_pause_epoch,
                    &mut shutdown,
                    &mut reconnect_backoff,
                )
                .await?
                {
                    return Ok(exit);
                }
                continue;
            }
            Ok(Err(error)) => return Err(error.into()),
            Err(_) if coverage_announced => {
                warn!("websocket reconnect timed out");
                if let Some(exit) = wait_for_stream_reconnect(
                    &sender,
                    producer_id,
                    &mut rotation_pause,
                    &mut rotation_resume,
                    &mut last_pause_epoch,
                    &mut shutdown,
                    &mut reconnect_backoff,
                )
                .await?
                {
                    return Ok(exit);
                }
                continue;
            }
            Err(_) => return Err(anyhow::anyhow!("websocket connect timed out")),
        };

        if let Some(exit) = acknowledge_rotation_pause(
            producer_id,
            &sender,
            &mut rotation_pause,
            &mut rotation_resume,
            &mut last_pause_epoch,
            &mut shutdown,
        )
        .await?
        {
            return Ok(exit);
        }

        let mut subscription_proof_deadline =
            tokio::time::Instant::now() + subscription_proof_timeout;
        let proof_write = write_subscription_proof(
            websocket.send(Message::Text(
                json!({"method":"LIST_SUBSCRIPTIONS","id":SUBSCRIPTION_PROOF_ID})
                    .to_string()
                    .into(),
            )),
            subscription_proof_deadline,
            &mut shutdown,
            &mut rotation_pause,
        )
        .await?;
        match proof_write {
            ProducerWait::Ready(Ok(())) => {}
            ProducerWait::Ready(Err(error)) => {
                if !coverage_announced {
                    return Err(error);
                }
                warn!(error = %bounded_log_error(&error), "websocket subscription proof request failed");
                if let Some(exit) = wait_for_stream_reconnect(
                    &sender,
                    producer_id,
                    &mut rotation_pause,
                    &mut rotation_resume,
                    &mut last_pause_epoch,
                    &mut shutdown,
                    &mut reconnect_backoff,
                )
                .await?
                {
                    return Ok(exit);
                }
                continue;
            }
            ProducerWait::PauseRequested => {
                // A canceled Sink send can leave a partial frame. Never reuse this socket.
                drop(websocket);
                if let Some(exit) = acknowledge_rotation_pause(
                    producer_id,
                    &sender,
                    &mut rotation_pause,
                    &mut rotation_resume,
                    &mut last_pause_epoch,
                    &mut shutdown,
                )
                .await?
                {
                    return Ok(exit);
                }
                continue;
            }
            ProducerWait::Stopped => return Ok(TaskExit::Stopped(None)),
        }

        let reconnecting = coverage_announced;
        let mut reconnect_confirmed = !reconnecting;
        let mut proof_failure = None;
        let mut proof_events = Vec::new();
        loop {
            let message = match wait_for_rotation_or_shutdown(
                in_rotation_phase(
                    RotationPhase::ProofRead,
                    receive_before_subscription_proof_deadline(
                        subscription_proof_deadline,
                        websocket.next(),
                    ),
                ),
                &mut shutdown,
                &mut rotation_pause,
            )
            .await?
            {
                ProducerWait::Ready(message) => match message {
                    Ok(message) => match message {
                        Some(message) => match message {
                            Ok(message) => message,
                            Err(error) => {
                                proof_failure = Some(error.to_string());
                                break;
                            }
                        },
                        None => {
                            proof_failure =
                                Some("websocket closed before subscription proof".into());
                            break;
                        }
                    },
                    Err(error) => {
                        proof_failure = Some(error.to_string());
                        break;
                    }
                },
                ProducerWait::PauseRequested => {
                    let buffered_proof_interrupted = !proof_events.is_empty();
                    if let Some(exit) = acknowledge_rotation_pause(
                        producer_id,
                        &sender,
                        &mut rotation_pause,
                        &mut rotation_resume,
                        &mut last_pause_epoch,
                        &mut shutdown,
                    )
                    .await?
                    {
                        return Ok(exit);
                    }
                    if buffered_proof_interrupted {
                        proof_failure =
                            Some("segment rotation interrupted buffered subscription proof".into());
                        break;
                    }
                    subscription_proof_deadline =
                        tokio::time::Instant::now() + subscription_proof_timeout;
                    continue;
                }
                ProducerWait::Stopped => {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(5), websocket.close(None)).await;
                    return Ok(TaskExit::Stopped(None));
                }
            };
            // Complete-message delivery from Tungstenite in userspace; not kernel or NIC RX.
            let received_at_ns = now_ns()?;
            if let Message::Text(text) = message {
                let frame: Value = serde_json::from_str(&text)?;
                if frame.get("id").and_then(Value::as_u64) == Some(SUBSCRIPTION_PROOF_ID) {
                    let listed = validate_subscription_listing(&frame, &shard.streams)?;
                    if reconnecting && !proof_events.is_empty() {
                        if let Some(exit) = send_stream_event(
                            &sender,
                            Event::StreamReconnected {
                                streams: streams.clone(),
                            },
                            &mut shutdown,
                        )
                        .await?
                        {
                            return Ok(exit);
                        }
                        reconnect_confirmed = true;
                    } else if !coverage_announced {
                        // Fan the connection notification out to every snapshot
                        // producer; a dropped receiver is not a producer failure.
                        let _ = stream_connected.send(listed);
                        coverage_announced = true;
                    }
                    for event in proof_events.drain(..) {
                        watchdog.record_queue_health(QueueHealth::from_sender(&sender));
                        match send_producer_event(&sender, event, &mut shutdown).await? {
                            SendOutcome::Sent => {
                                watchdog.mark_enqueued_for(producer_id);
                                watchdog.record_queue_health(QueueHealth::from_sender(&sender));
                            }
                            SendOutcome::Shutdown(event) => {
                                return Ok(TaskExit::Stopped(Some(event)));
                            }
                        }
                    }
                    if reconnect_confirmed {
                        reconnect_backoff = 1;
                    }
                    break;
                }
                let event = event_from_frame_for_shard(market, frame, received_at_ns, producer_id)?;
                watchdog.mark_data_for(producer_id);
                if coverage_announced {
                    if proof_events.len() >= proof_buffer_budget {
                        anyhow::bail!(
                            "websocket reconnect proof buffer exceeded {proof_buffer_budget} events"
                        );
                    }
                    proof_events.push(event);
                } else {
                    watchdog.record_queue_health(QueueHealth::from_sender(&sender));
                    match receive_before_subscription_proof_deadline(
                        subscription_proof_deadline,
                        send_producer_event(&sender, event, &mut shutdown),
                    )
                    .await??
                    {
                        SendOutcome::Sent => {
                            watchdog.mark_enqueued_for(producer_id);
                            watchdog.record_queue_health(QueueHealth::from_sender(&sender));
                        }
                        SendOutcome::Shutdown(event) => {
                            return Ok(TaskExit::Stopped(Some(event)));
                        }
                    }
                }
            }
        }
        if let Some(reason) = proof_failure {
            if !coverage_announced {
                return Err(anyhow::anyhow!(reason));
            }
            warn!(reason, "websocket subscription proof failed; reconnecting");
            if let Some(exit) = send_stream_event(
                &sender,
                Event::StreamDisconnected {
                    streams: streams.clone(),
                    reason,
                },
                &mut shutdown,
            )
            .await?
            {
                return Ok(exit);
            }
            if let Some(exit) = wait_for_stream_reconnect(
                &sender,
                producer_id,
                &mut rotation_pause,
                &mut rotation_resume,
                &mut last_pause_epoch,
                &mut shutdown,
                &mut reconnect_backoff,
            )
            .await?
            {
                return Ok(exit);
            }
            continue;
        }

        // Only verified exact stream coverage unlocks snapshot requests. Market
        // events received while waiting for the proof were already buffered above.
        let mut reconnect_frame_deadline = (!reconnect_confirmed)
            .then(|| tokio::time::Instant::now() + reconnect_frame_timeout);
        let reason = loop {
            let pause_epoch = last_pause_epoch;
            if let Some(exit) = acknowledge_rotation_pause(
                producer_id,
                &sender,
                &mut rotation_pause,
                &mut rotation_resume,
                &mut last_pause_epoch,
                &mut shutdown,
            )
            .await?
            {
                return Ok(exit);
            }
            if last_pause_epoch > pause_epoch && reconnect_frame_deadline.is_some() {
                reconnect_frame_deadline =
                    Some(tokio::time::Instant::now() + reconnect_frame_timeout);
            }
            let message = tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    changed?;
                    let _ = tokio::time::timeout(Duration::from_secs(5), websocket.close(None)).await;
                    return Ok(TaskExit::Stopped(None));
                }
                changed = rotation_pause.changed() => {
                    changed.context("segment rotation controller stopped before producer pause")?;
                    continue;
                }
                message = in_rotation_phase(RotationPhase::MarketRead, async {
                    match reconnect_frame_deadline {
                        Some(deadline) => tokio::time::timeout_at(deadline, websocket.next()).await,
                        None => tokio::time::timeout(stall_timeout, websocket.next()).await,
                    }
                }) => match message {
                    Ok(Some(Ok(message))) => message,
                    Ok(Some(Err(error))) => break format!("websocket receive failed: {error}"),
                    Ok(None) => break "websocket closed".into(),
                    Err(_) if reconnect_frame_deadline.is_some() => break format!(
                        "websocket shard produced no market frame for {}s after subscription proof",
                        reconnect_frame_timeout.as_secs()
                    ),
                    Err(_) => break format!("websocket shard stalled for {}s", stall_timeout.as_secs()),
                }
            };
            // Complete-message delivery from Tungstenite in userspace; not kernel or NIC RX.
            let received_at_ns = now_ns()?;
            if let Message::Text(text) = message {
                let event = event_from_frame_for_shard(
                    market,
                    serde_json::from_str(&text)?,
                    received_at_ns,
                    producer_id,
                )?;
                watchdog.mark_data_for(producer_id);
                let confirmed_reconnect = !reconnect_confirmed;
                if confirmed_reconnect {
                    if let Some(exit) = send_stream_event(
                        &sender,
                        Event::StreamReconnected {
                            streams: streams.clone(),
                        },
                        &mut shutdown,
                    )
                    .await?
                    {
                        return Ok(exit);
                    }
                    reconnect_confirmed = true;
                    reconnect_frame_deadline = None;
                }
                watchdog.record_queue_health(QueueHealth::from_sender(&sender));
                match send_producer_event(&sender, event, &mut shutdown).await? {
                    SendOutcome::Sent => {
                        watchdog.mark_enqueued_for(producer_id);
                        watchdog.record_queue_health(QueueHealth::from_sender(&sender));
                        if confirmed_reconnect {
                            reconnect_backoff = 1;
                        }
                    }
                    SendOutcome::Shutdown(event) => return Ok(TaskExit::Stopped(Some(event))),
                }
            }
        };
        warn!(reason, "websocket shard disconnected; reconnecting");
        if let Some(exit) = send_stream_event(
            &sender,
            Event::StreamDisconnected {
                streams: streams.clone(),
                reason,
            },
            &mut shutdown,
        )
        .await?
        {
            return Ok(exit);
        }
        if let Some(exit) = wait_for_stream_reconnect(
            &sender,
            producer_id,
            &mut rotation_pause,
            &mut rotation_resume,
            &mut last_pause_epoch,
            &mut shutdown,
            &mut reconnect_backoff,
        )
        .await?
        {
            return Ok(exit);
        }
    }
}

async fn receive_before_subscription_proof_deadline<F, T>(
    deadline: tokio::time::Instant,
    next: F,
) -> anyhow::Result<T>
where
    F: Future<Output = T>,
{
    if tokio::time::Instant::now() >= deadline {
        bail!("websocket subscription proof timed out");
    }
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => {
            bail!("websocket subscription proof timed out")
        }
        value = next => {
            if tokio::time::Instant::now() >= deadline {
                bail!("websocket subscription proof timed out");
            }
            Ok(value)
        },
    }
}

struct SnapshotProducerParams {
    config: Arc<Config>,
    sender: mpsc::Sender<Event>,
    shutdown: watch::Receiver<bool>,
    stream_connected: broadcast::Receiver<Vec<String>>,
    expected_shards: usize,
    producer_id: usize,
    rotation_pause: watch::Receiver<u64>,
    rotation_resume: watch::Receiver<u64>,
    symbols: Vec<String>,
    resync_requests: SnapshotResyncReceiver,
    announce_coverage: bool,
    rate_limiter: Arc<tokio::sync::Mutex<tokio::time::Interval>>,
}

async fn produce_snapshots_after_streams_connect(
    params: SnapshotProducerParams,
) -> anyhow::Result<TaskExit> {
    let SnapshotProducerParams {
        config,
        sender,
        mut shutdown,
        mut stream_connected,
        expected_shards,
        producer_id,
        mut rotation_pause,
        mut rotation_resume,
        symbols,
        resync_requests,
        announce_coverage,
        rate_limiter,
    } = params;
    let mut shards = Vec::with_capacity(expected_shards);
    let mut last_pause_epoch = 0_u64;
    while shards.len() < expected_shards {
        if let Some(exit) = acknowledge_rotation_pause(
            producer_id,
            &sender,
            &mut rotation_pause,
            &mut rotation_resume,
            &mut last_pause_epoch,
            &mut shutdown,
        )
        .await?
        {
            return Ok(exit);
        }
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                changed?;
                return Ok(TaskExit::Stopped(None));
            }
            changed = rotation_pause.changed() => {
                changed.context("segment rotation controller stopped before snapshot producer pause")?;
            }
            connected = in_rotation_phase(RotationPhase::SnapshotIdle, stream_connected.recv()) => {
                shards.push(connected.context("websocket producer stopped before connecting")?);
            }
        }
    }
    // Stream coverage is verified once by the lead producer; the other shards
    // only wait on the same connection notifications before pulling snapshots.
    if announce_coverage {
        shards.sort();
        match send_producer_event(
            &sender,
            Event::StreamCoverageVerified { shards },
            &mut shutdown,
        )
        .await?
        {
            SendOutcome::Sent => {}
            SendOutcome::Shutdown(event) => return Ok(TaskExit::Stopped(Some(event))),
        }
    }
    produce_snapshots(SnapshotLoopParams {
        config,
        sender,
        shutdown,
        producer_id,
        rotation_pause,
        rotation_resume,
        last_pause_epoch,
        symbols,
        resync_requests,
        rate_limiter,
    })
    .await
}

fn validate_subscription_listing(
    frame: &Value,
    expected: &BTreeSet<String>,
) -> anyhow::Result<Vec<String>> {
    anyhow::ensure!(
        frame.get("id").and_then(Value::as_u64) == Some(SUBSCRIPTION_PROOF_ID),
        "subscription proof response has the wrong id"
    );
    let listed = frame
        .get("result")
        .and_then(Value::as_array)
        .context("subscription proof response has no result array")?;
    let actual = listed
        .iter()
        .map(|stream| {
            stream
                .as_str()
                .map(str::to_owned)
                .context("subscription proof contains a non-string stream")
        })
        .collect::<anyhow::Result<BTreeSet<_>>>()?;
    anyhow::ensure!(
        actual.len() == listed.len(),
        "subscription coverage mismatch: duplicate streams returned"
    );
    anyhow::ensure!(
        &actual == expected,
        "subscription coverage mismatch: expected={expected:?} actual={actual:?}"
    );
    Ok(actual.into_iter().collect())
}

fn event_from_frame(frame: Value, received_at_ns: u64) -> anyhow::Result<Event> {
    let stream = frame
        .get("stream")
        .and_then(Value::as_str)
        .context("Binance combined frame has no stream")?;
    if stream.contains("@depth") {
        let source_clock = DepthSourceClock::from_frame(&frame, received_at_ns)?;
        let diff = DepthDiff::from_frame(&frame)?;
        return Ok(Event::Diff {
            received_at_ns,
            frame,
            depth: Box::new(ValidatedDepth { diff, source_clock }),
        });
    }
    let channel = stream
        .rsplit_once('@')
        .map(|(_, channel)| channel)
        .unwrap_or_default();
    if channel.eq_ignore_ascii_case("aggTrade") {
        let trade = AggregateTrade::from_frame(&frame, received_at_ns)?;
        return Ok(Event::AggregateTrade { trade, frame });
    }
    if channel.eq_ignore_ascii_case("trade") {
        let trade = raw_trade_from_frame(&frame, received_at_ns)?;
        return Ok(Event::RawTrade { trade, frame });
    }
    if channel.eq_ignore_ascii_case("bookTicker") {
        let ticker = BookTicker::from_frame(&frame, received_at_ns)?;
        return Ok(Event::BookTicker { ticker, frame });
    }
    if channel.eq_ignore_ascii_case("forceOrder") {
        let order = ForceOrder::from_frame(&frame, received_at_ns)?;
        return Ok(Event::ForceOrder { order, frame });
    }
    anyhow::bail!("unsupported Binance research stream {stream}");
}

fn raw_trade_from_frame(frame: &Value, received_at_ns: u64) -> anyhow::Result<RawTrade> {
    raw_trade_from_frame_with_clock_policy(frame, received_at_ns, false)
}

fn raw_trade_from_frame_allow_stale(
    frame: &Value,
    received_at_ns: u64,
) -> anyhow::Result<RawTrade> {
    raw_trade_from_frame_with_clock_policy(frame, received_at_ns, true)
}

fn raw_trade_from_frame_with_clock_policy(
    frame: &Value,
    received_at_ns: u64,
    allow_stale: bool,
) -> anyhow::Result<RawTrade> {
    let zero_price = frame
        .get("data")
        .unwrap_or(frame)
        .get("p")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<rust_decimal::Decimal>().ok())
        == Some(rust_decimal::Decimal::ZERO);
    if zero_price && allow_stale {
        RawTrade::from_zero_price_frame_allow_stale(frame, received_at_ns)
    } else if zero_price {
        RawTrade::from_zero_price_frame(frame, received_at_ns)
    } else if allow_stale {
        RawTrade::from_frame_allow_stale(frame, received_at_ns)
    } else {
        RawTrade::from_frame(frame, received_at_ns)
    }
}

fn event_from_frame_for_shard(
    market: Market,
    frame: Value,
    received_at_ns: u64,
    producer_id: usize,
) -> anyhow::Result<Event> {
    let channel = frame
        .get("stream")
        .and_then(Value::as_str)
        .and_then(|stream| stream.rsplit_once('@').map(|(_, channel)| channel));
    let is_depth = frame
        .get("stream")
        .and_then(Value::as_str)
        .is_some_and(|stream| stream.contains("@depth"));
    let is_raw_trade = channel.is_some_and(|channel| channel.eq_ignore_ascii_case("trade"));
    if !channel.is_some_and(|channel| channel.eq_ignore_ascii_case("bookTicker")) {
        if is_depth {
            let source_clock = match DepthSourceClock::from_frame(&frame, received_at_ns) {
                Ok(source_clock) => source_clock,
                Err(strict_error) => {
                    let data = frame.get("data").unwrap_or(&frame);
                    let event_time_ms = data.get("E").and_then(Value::as_u64);
                    let value_or_missing = |value: Option<u64>| {
                        value.map_or_else(|| "<missing>".to_owned(), |value| value.to_string())
                    };
                    anyhow::bail!(
                        "{strict_error:#}; stream={} symbol={} E={} T={} U={} u={} pu={} received_at_ns={received_at_ns} recv_minus_event_ms={} governed_limit_ms={MAX_SOURCE_DELAY_MS} producer_id={producer_id}",
                        frame.get("stream").and_then(Value::as_str).unwrap_or("<missing>"),
                        data.get("s").and_then(Value::as_str).unwrap_or("<missing>"),
                        value_or_missing(event_time_ms),
                        value_or_missing(data.get("T").and_then(Value::as_u64)),
                        value_or_missing(data.get("U").and_then(Value::as_u64)),
                        value_or_missing(data.get("u").and_then(Value::as_u64)),
                        value_or_missing(data.get("pu").and_then(Value::as_u64)),
                        value_or_missing(event_time_ms.map(|event_time_ms| {
                            (received_at_ns / 1_000_000).saturating_sub(event_time_ms)
                        })),
                    );
                }
            };
            let diff = DepthDiff::from_frame(&frame)?;
            return Ok(Event::Diff {
                received_at_ns,
                frame,
                depth: Box::new(ValidatedDepth { diff, source_clock }),
            });
        }
        if !is_raw_trade {
            return event_from_frame(frame, received_at_ns);
        }
        let strict_error = match raw_trade_from_frame(&frame, received_at_ns) {
            Ok(trade) => return Ok(Event::RawTrade { trade, frame }),
            Err(error) => error,
        };
        if let Ok(trade) = raw_trade_from_frame_allow_stale(&frame, received_at_ns) {
            let received_at_ms = received_at_ns / 1_000_000;
            let recv_minus_event_ms = received_at_ms.saturating_sub(trade.event_time_ms);
            let event_minus_trade_ms = trade.event_time_ms.saturating_sub(trade.trade_time_ms);
            let recv_minus_trade_ms = received_at_ms.saturating_sub(trade.trade_time_ms);
            // Spot and USD-M raw-trade frames share their core shape. Only
            // the configured market can authorize the USD-M audit fallback;
            // Spot must retain its strict freshness error before enqueueing.
            if market == Market::Usdm && recv_minus_event_ms > MAX_SOURCE_DELAY_MS {
                return Ok(Event::StaleRawTrade {
                    trade,
                    frame,
                    producer_id,
                    recv_minus_event_ms,
                    event_minus_trade_ms,
                    recv_minus_trade_ms,
                });
            }
        }
        let data = frame.get("data").unwrap_or(&frame);
        let event_time_ms = data.get("E").and_then(Value::as_u64);
        let trade_time_ms = data.get("T").and_then(Value::as_u64);
        let value_or_missing = |value: Option<u64>| {
            value.map_or_else(|| "<missing>".to_owned(), |value| value.to_string())
        };
        anyhow::bail!(
            "{strict_error:#}; market={} stream={} symbol={} E={} T={} received_at_ns={received_at_ns} recv_minus_event_ms={} event_minus_trade_ms={} recv_minus_trade_ms={} governed_limit_ms={MAX_SOURCE_DELAY_MS} producer_id={producer_id} frame={frame}",
            market.as_str(),
            frame.get("stream").and_then(Value::as_str).unwrap_or("<missing>"),
            data.get("s").and_then(Value::as_str).unwrap_or("<missing>"),
            value_or_missing(event_time_ms),
            value_or_missing(trade_time_ms),
            value_or_missing(event_time_ms.map(|event_time_ms| {
                (received_at_ns / 1_000_000).saturating_sub(event_time_ms)
            })),
            value_or_missing(event_time_ms.zip(trade_time_ms).map(
                |(event_time_ms, trade_time_ms)| event_time_ms.saturating_sub(trade_time_ms)
            )),
            value_or_missing(trade_time_ms.map(|trade_time_ms| {
                (received_at_ns / 1_000_000).saturating_sub(trade_time_ms)
            })),
        )
    }
    let strict_error = match event_from_frame(frame.clone(), received_at_ns) {
        Ok(event) => return Ok(event),
        Err(error) => error,
    };
    if market != Market::Usdm {
        return Err(strict_error);
    }
    let ticker = match BookTicker::from_frame_allow_stale(&frame, received_at_ns) {
        Ok(ticker) => ticker,
        Err(_) => return Err(strict_error),
    };
    let receive_minus_event_ms = (received_at_ns / 1_000_000)
        .saturating_sub(ticker.event_time_ms);
    if receive_minus_event_ms <= MAX_SOURCE_DELAY_MS {
        return Err(strict_error);
    }
    Ok(Event::StaleBookTicker {
        ticker,
        frame,
        producer_id,
        receive_minus_event_ms,
    })
}

struct SnapshotRequestContext<'a> {
    client: &'a reqwest::Client,
    config: &'a Config,
    sender: &'a mpsc::Sender<Event>,
    shutdown: &'a mut watch::Receiver<bool>,
    producer_id: usize,
    rotation_pause: &'a mut watch::Receiver<u64>,
    rotation_resume: &'a mut watch::Receiver<u64>,
    last_pause_epoch: &'a mut u64,
    rate_limiter: &'a Arc<tokio::sync::Mutex<tokio::time::Interval>>,
}

async fn send_snapshot_request(
    ctx: &mut SnapshotRequestContext<'_>,
    request: &SnapshotRequest,
) -> anyhow::Result<Option<TaskExit>> {
    let SnapshotRequestContext {
        client,
        config,
        sender,
        shutdown,
        producer_id,
        rotation_pause,
        rotation_resume,
        last_pause_epoch,
        rate_limiter,
    } = ctx;
    let producer_id = *producer_id;
    if config.is_excluded(&request.symbol) {
        return Ok(None);
    }
    let started = now_ns()?;
    let mut attempt = 0_usize;
    let mut retry_deadline = None;
    let snapshot = loop {
        if let Some(exit) = acknowledge_rotation_pause(
            producer_id,
            sender,
            rotation_pause,
            rotation_resume,
            last_pause_epoch,
            shutdown,
        )
        .await?
        {
            return Ok(Some(exit));
        }
        if *shutdown.borrow() {
            return Ok(Some(TaskExit::Stopped(None)));
        }
        if let Some(deadline) = retry_deadline {
            match wait_for_rotation_or_shutdown(
                tokio::time::sleep_until(deadline),
                shutdown,
                rotation_pause,
            )
            .await?
            {
                ProducerWait::Ready(()) => retry_deadline = None,
                ProducerWait::Stopped => return Ok(Some(TaskExit::Stopped(None))),
                ProducerWait::PauseRequested => continue,
            }
        }
        match wait_for_snapshot_rate_slot(rate_limiter, shutdown, rotation_pause).await? {
            ProducerWait::Ready(()) => {}
            ProducerWait::Stopped => return Ok(Some(TaskExit::Stopped(None))),
            ProducerWait::PauseRequested => continue,
        }
        match wait_for_rotation_or_shutdown(
            in_rotation_phase(
                RotationPhase::SnapshotFetch,
                fetch_snapshot_attempt(client, config, &request.symbol, attempt),
            ),
            shutdown,
            rotation_pause,
        )
        .await?
        {
            ProducerWait::Ready(Ok(SnapshotFetchAttempt::Snapshot(snapshot))) => break snapshot,
            ProducerWait::Ready(Ok(SnapshotFetchAttempt::Retry(delay))) => {
                attempt += 1;
                retry_deadline = Some(tokio::time::Instant::now() + delay);
            }
            ProducerWait::Stopped => return Ok(Some(TaskExit::Stopped(None))),
            ProducerWait::PauseRequested => continue,
            ProducerWait::Ready(Err(error)) => {
                if error.downcast_ref::<SnapshotUnavailable>().is_some() {
                    let event = Event::ExcludeSymbol {
                        symbol: request.symbol.clone(),
                        reason: error.to_string(),
                    };
                    return match send_producer_event(sender, event, shutdown).await? {
                        SendOutcome::Sent => Ok(None),
                        SendOutcome::Shutdown(event) => Ok(Some(TaskExit::Stopped(Some(event)))),
                    };
                }
                return Err(error);
            }
        }
    };
    if snapshot
        .get("bids")
        .and_then(Value::as_array)
        .zip(snapshot.get("asks").and_then(Value::as_array))
        .is_some_and(|(bids, asks)| bids.is_empty() || asks.is_empty())
    {
        let event = Event::ExcludeSymbol {
            symbol: request.symbol.clone(),
            reason: "one-sided initial snapshot is not replay-complete".to_owned(),
        };
        return match send_producer_event(sender, event, shutdown).await? {
            SendOutcome::Sent => Ok(None),
            SendOutcome::Shutdown(event) => Ok(Some(TaskExit::Stopped(Some(event)))),
        };
    }
    let received_at_ns = now_ns()?;
    let event = Event::Snapshot {
        received_at_ns,
        symbol: request.symbol.clone(),
        generation: request.generation,
        request_started_at_ns: started,
        snapshot,
    };
    match send_producer_event(sender, event, shutdown).await? {
        SendOutcome::Sent => Ok(None),
        SendOutcome::Shutdown(event) => Ok(Some(TaskExit::Stopped(Some(event)))),
    }
}

struct SnapshotLoopParams {
    config: Arc<Config>,
    sender: mpsc::Sender<Event>,
    shutdown: watch::Receiver<bool>,
    producer_id: usize,
    rotation_pause: watch::Receiver<u64>,
    rotation_resume: watch::Receiver<u64>,
    last_pause_epoch: u64,
    symbols: Vec<String>,
    resync_requests: SnapshotResyncReceiver,
    rate_limiter: Arc<tokio::sync::Mutex<tokio::time::Interval>>,
}

async fn produce_snapshots(params: SnapshotLoopParams) -> anyhow::Result<TaskExit> {
    let SnapshotLoopParams {
        config,
        sender,
        mut shutdown,
        producer_id,
        mut rotation_pause,
        mut rotation_resume,
        mut last_pause_epoch,
        symbols,
        mut resync_requests,
        rate_limiter,
    } = params;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;
    for symbol in symbols {
        if let Some(exit) = send_snapshot_request(
            &mut SnapshotRequestContext {
                client: &client,
                config: &config,
                sender: &sender,
                shutdown: &mut shutdown,
                producer_id,
                rotation_pause: &mut rotation_pause,
                rotation_resume: &mut rotation_resume,
                last_pause_epoch: &mut last_pause_epoch,
                rate_limiter: &rate_limiter,
            },
            &SnapshotRequest {
                symbol,
                generation: 0,
            },
        )
        .await?
        {
            return Ok(exit);
        }
    }
    match send_producer_event(&sender, Event::InitialSnapshotsComplete, &mut shutdown).await? {
        SendOutcome::Sent => {}
        SendOutcome::Shutdown(event) => return Ok(TaskExit::Stopped(Some(event))),
    }
    loop {
        if let Some(exit) = acknowledge_rotation_pause(
            producer_id,
            &sender,
            &mut rotation_pause,
            &mut rotation_resume,
            &mut last_pause_epoch,
            &mut shutdown,
        )
        .await?
        {
            return Ok(exit);
        }
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                changed?;
                return Ok(TaskExit::Stopped(None));
            }
            changed = rotation_pause.changed() => {
                changed.context("segment rotation controller stopped before snapshot producer pause")?;
            }
            requests = in_rotation_phase(RotationPhase::SnapshotIdle, resync_requests.recv()) => {
                for request in requests? {
                    if let Some(exit) = send_snapshot_request(
                        &mut SnapshotRequestContext {
                            client: &client,
                            config: &config,
                            sender: &sender,
                            shutdown: &mut shutdown,
                            producer_id,
                            rotation_pause: &mut rotation_pause,
                            rotation_resume: &mut rotation_resume,
                            last_pause_epoch: &mut last_pause_epoch,
                            rate_limiter: &rate_limiter,
                        },
                        &request,
                    )
                    .await?
                    {
                        return Ok(exit);
                    }
                }
            }
        }
    }
}

enum SnapshotFetchAttempt {
    Snapshot(Value),
    Retry(Duration),
}

async fn fetch_snapshot_attempt(
    client: &reqwest::Client,
    config: &Config,
    symbol: &str,
    attempt: usize,
) -> anyhow::Result<SnapshotFetchAttempt> {
    let path = match config.market {
        Market::Spot => "/api/v3/depth",
        Market::Usdm => "/fapi/v1/depth",
    };
    let limit = config.snapshot_limit.to_string();
    let response = client
        .get(format!("{}{path}", config.rest_base))
        .query(&[("symbol", symbol), ("limit", limit.as_str())])
        .send()
        .await?;
    let status = response.status();
    if status.is_success() {
        let snapshot = response.json::<Value>().await?;
        if snapshot
            .get("lastUpdateId")
            .and_then(Value::as_u64)
            .is_none()
        {
            anyhow::bail!("snapshot missing lastUpdateId for {symbol}");
        }
        return Ok(SnapshotFetchAttempt::Snapshot(snapshot));
    }
    let retryable = status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
    if !retryable || attempt + 1 == config.snapshot_retry_attempts {
        let body = response.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::BAD_REQUEST
            && serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|payload| payload["code"].as_i64())
                == Some(-1121)
        {
            return Err(SnapshotUnavailable {
                symbol: symbol.to_owned(),
                status,
            }
            .into());
        }
        anyhow::bail!("snapshot failed symbol={symbol} status={status} body={body}");
    }
    let delay = snapshot_retry_delay(
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
        attempt,
    );
    warn!(%symbol, %status, ?delay, "snapshot request retrying");
    Ok(SnapshotFetchAttempt::Retry(delay))
}

#[cfg(test)]
async fn fetch_snapshot(
    client: &reqwest::Client,
    config: &Config,
    symbol: &str,
    shutdown: &mut watch::Receiver<bool>,
) -> anyhow::Result<Option<Value>> {
    for attempt in 0..config.snapshot_retry_attempts {
        match fetch_snapshot_attempt(client, config, symbol, attempt).await? {
            SnapshotFetchAttempt::Snapshot(snapshot) => return Ok(Some(snapshot)),
            SnapshotFetchAttempt::Retry(delay) => {
                if wait_or_shutdown(shutdown, delay).await {
                    return Ok(None);
                }
            }
        }
    }
    unreachable!("snapshot_retry_attempts is at least one")
}

#[cfg(test)]
async fn wait_or_shutdown(shutdown: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        biased;
        changed = shutdown.changed() => changed.is_err() || *shutdown.borrow(),
        _ = tokio::time::sleep(delay) => false,
    }
}

fn snapshot_retry_delay(retry_after: Option<&str>, attempt: usize) -> Duration {
    retry_after
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(Duration::from_secs_f64)
        .unwrap_or_else(|| Duration::from_secs(1_u64 << attempt.min(5)))
        .min(Duration::from_secs(60))
}

async fn discover_symbols(market: Market, rest_base: &str) -> anyhow::Result<SymbolCatalog> {
    discover_symbols_with_timeout(market, rest_base, Duration::from_secs(15)).await
}

async fn discover_symbols_with_timeout(
    market: Market,
    rest_base: &str,
    timeout: Duration,
) -> anyhow::Result<SymbolCatalog> {
    let path = match market {
        Market::Spot => "/api/v3/exchangeInfo",
        Market::Usdm => "/fapi/v1/exchangeInfo",
    };
    let payload: Value = reqwest::Client::builder()
        .timeout(timeout)
        .build()?
        .get(format!("{rest_base}{path}"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    parse_symbol_catalog(market, &payload)
}

fn parse_symbol_catalog(market: Market, payload: &Value) -> anyhow::Result<SymbolCatalog> {
    let entries = payload["symbols"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("exchangeInfo missing symbols"))?;
    let mut symbols = BTreeSet::new();
    let mut security_tokens = BTreeSet::new();
    let mut excluded = BTreeSet::new();
    for item in entries {
        let Some(symbol) = item["symbol"].as_str().map(str::to_owned) else {
            continue;
        };
        if item["status"] != "TRADING" {
            continue;
        }
        if market == Market::Usdm && item["contractType"] != "PERPETUAL" {
            continue;
        }
        if market == Market::Spot
            && item.get("isSpotTradingAllowed").and_then(Value::as_bool) == Some(false)
        {
            excluded.insert(symbol);
            continue;
        }
        let is_security_token = item["permissionSets"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|group| group.as_array().into_iter().flatten())
            .any(|permission| permission == "TRD_GRP_261");
        if is_security_token {
            security_tokens.insert(symbol.clone());
        }
        symbols.insert(symbol);
    }
    Ok(SymbolCatalog {
        symbols: symbols.into_iter().collect(),
        security_token_symbols: security_tokens.into_iter().collect(),
        excluded_symbols: excluded.into_iter().collect(),
    })
}

async fn upload_loop(config: Arc<Config>, mut shutdown: watch::Receiver<bool>) {
    let upload_config = UploadConfig::from(config.as_ref());
    loop {
        if let Err(error) = upload_pending_with_status(&upload_config).await {
            warn!(error = %error, "pending OSS upload failed; files retained");
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(300)) => {}
        }
    }
}

async fn upload_only(config: &UploadConfig) -> anyhow::Result<()> {
    if !config.spool_dir.is_dir() {
        anyhow::bail!(
            "SPOOL_DIR is not a directory: {}",
            config.spool_dir.display()
        );
    }
    let _spool_lock = SpoolLock::acquire(&config.spool_dir)?;
    let incomplete = incomplete_segment_artifacts(&config.spool_dir)?;
    if !incomplete.is_empty() {
        anyhow::bail!(
            "upload-only drain blocked by {} incomplete segment artifacts; recover them with the collector release that created them",
            incomplete.len()
        );
    }
    let uploaded = upload_pending_with_status(config).await?;
    let pending = files_with_suffix(&config.spool_dir, ".manifest.json")?.len();
    if pending > 0 {
        anyhow::bail!("upload-only drain incomplete: {pending} manifests remain");
    }
    let mut residual = Vec::new();
    for suffix in [
        ".jsonl.part",
        ".zst.tmp",
        ".part.corrupt",
        ".jsonl.zst",
        "._SUCCESS",
        UPLOADED_CLEANUP_SUFFIX,
        UPLOADED_CLEANUP_TMP_SUFFIX,
    ] {
        residual.extend(files_with_suffix(&config.spool_dir, suffix)?);
    }
    if !residual.is_empty() {
        anyhow::bail!(
            "upload-only drain incomplete: {} local segment artifacts remain",
            residual.len()
        );
    }
    println!("upload-only: uploaded={uploaded} pending=0");
    Ok(())
}

async fn upload_pending_with_status(config: &UploadConfig) -> anyhow::Result<usize> {
    let mut status = read_upload_status(&config.spool_dir)?;
    let result = upload_pending(config).await;
    match &result {
        Ok(outcome) => apply_upload_outcome(&mut status, outcome),
        Err(error) => apply_upload_failure(&mut status, error),
    }
    write_upload_status(&config.spool_dir, &status)
        .context("failed to persist OSS upload status")?;
    match result {
        Ok(outcome) if outcome.failures.is_empty() => Ok(outcome.uploaded + outcome.retried),
        Ok(outcome) => anyhow::bail!("{} pending OSS uploads failed", outcome.failures.len()),
        Err(error) => Err(error),
    }
}

#[expect(clippy::disallowed_methods, reason = "collector upload status wall-clock boundary")]
fn apply_upload_outcome(status: &mut UploadStatus, outcome: &LobUploadOutcome) {
    let now = chrono::Utc::now().to_rfc3339();
    hft_collector::archive_continuity::merge_recent_segments(
        &mut status.archive_segments, &outcome.archive_segments,
    );
    status.updated_at = Some(now.clone());
    status.discovery_failed = false;
    status.uploaded_batches = outcome.uploaded as u64;
    status.retried_batches = outcome.retried as u64;
    status.pending_batches = Some(outcome.pending_batches);
    status.failed_batches = outcome.failures.clone();
    status.failure_count = status
        .failure_count
        .saturating_add(outcome.failures.len() as u64);
    if let Some(segment) = &outcome.last_uploaded {
        status.last_success_at = Some(now.clone());
        status.last_uploaded_object = Some(segment.object.clone());
        status.last_uploaded_triplet = Some(json!({
            "object_prefix": segment.object_prefix,
            "data_sha256": segment.data_sha256,
            "manifest_sha256": segment.manifest_sha256,
            "success_sha256": segment.data_sha256,
            "data_bytes": segment.data_bytes,
            "uploaded_at": now,
        }));
    }
    if outcome.failures.is_empty() {
        status.last_error_at = None;
        status.last_error = None;
    } else {
        status.last_error_at = Some(chrono::Utc::now().to_rfc3339());
        status.last_error = outcome
            .failures
            .last()
            .and_then(|failure| failure.get("error"))
            .and_then(Value::as_str)
            .map(|error| error.chars().take(500).collect());
    }
}

#[expect(clippy::disallowed_methods, reason = "collector upload failure wall-clock boundary")]
fn apply_upload_failure(status: &mut UploadStatus, error: &anyhow::Error) {
    let now = chrono::Utc::now().to_rfc3339();
    status.updated_at = Some(now.clone());
    status.discovery_failed = true;
    status.pending_batches = None;
    status.last_error_at = Some(now);
    status.last_error = Some(error.to_string().chars().take(500).collect());
    status.failure_count = status.failure_count.saturating_add(1);
}

async fn upload_pending(config: &UploadConfig) -> anyhow::Result<LobUploadOutcome> {
    let retain_uploaded_triplets = env_parse("MONDAY_RETAIN_UPLOADED_TRIPLETS", false)?;
    let config = config.clone();
    tokio::task::spawn_blocking(move || {
        upload_pending_blocking_with(
            &config,
            retain_uploaded_triplets,
            &mut run_oss_checked,
        )
    })
    .await?
}

fn upload_pending_blocking_with<F>(
    config: &UploadConfig,
    retain_uploaded_triplets: bool,
    runner: &mut F,
) -> anyhow::Result<LobUploadOutcome>
where
    F: FnMut(&mut Command, Duration) -> anyhow::Result<ExitStatus>,
{
    let recovered = recover_uploaded_cleanups(&config.spool_dir)?;
    if recovered > 0 {
        info!(recovered, "completed interrupted local upload cleanup");
    }
    let mut outcome = LobUploadOutcome::default();
    for manifest in files_with_suffix(&config.spool_dir, ".manifest.json")? {
        match upload_one_with(config, &manifest, retain_uploaded_triplets, runner) {
            Ok(segment) => {
                if segment.retried {
                    outcome.retried += 1;
                } else {
                    outcome.uploaded += 1;
                }
                if let Some(archive) = &segment.archive {
                    outcome.archive_segments.push(archive.clone());
                }
                outcome.last_uploaded = Some(segment);
            }
            Err(error) => {
                error!(manifest = %manifest.display(), error = %error, "OSS upload retained for retry");
                outcome.failures.push(json!({
                    "batch": manifest.file_name().and_then(|name| name.to_str()),
                    "error": error.to_string(),
                }));
            }
        }
    }
    outcome.pending_batches = files_with_suffix(&config.spool_dir, ".manifest.json")?.len() as u64;
    anyhow::Ok(outcome)
}

fn write_uploaded_cleanup_marker(
    data: &Path,
    manifest: &Path,
    success: &Path,
) -> anyhow::Result<PathBuf> {
    let parent = manifest
        .parent()
        .ok_or_else(|| anyhow::anyhow!("manifest has no parent: {}", manifest.display()))?;
    if data.parent() != Some(parent) || success.parent() != Some(parent) {
        anyhow::bail!("uploaded cleanup artifacts must share one directory");
    }
    let manifest_name = local_file_name(manifest)?;
    let marker = manifest.with_file_name(format!("{manifest_name}{UPLOADED_CLEANUP_SUFFIX}"));
    let temporary = marker.with_file_name(format!("{}.tmp", local_file_name(&marker)?));
    match std::fs::symlink_metadata(&marker) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => anyhow::bail!(
            "uploaded cleanup marker already exists: {}",
            marker.display()
        ),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to inspect {}", marker.display()))
        }
    }
    let mut bytes = serde_json::to_vec(&json!({
        "schema": UPLOADED_CLEANUP_SCHEMA,
        "data": local_file_name(data)?,
        "manifest": manifest_name,
        "success": local_file_name(success)?,
    }))?;
    bytes.push(b'\n');
    let mut output = create_cleanup_temporary(&temporary)?;
    std::io::Write::write_all(&mut output, &bytes)?;
    output.sync_all()?;
    std::fs::rename(&temporary, &marker)?;
    sync_parent_directory(&marker)?;
    Ok(marker)
}

fn create_cleanup_temporary(path: &Path) -> anyhow::Result<std::fs::File> {
    for attempt in 0..2 {
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
        {
            Ok(file) => return Ok(file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempt == 0 => {
                let metadata = std::fs::symlink_metadata(path).with_context(|| {
                    format!("failed to inspect stale cleanup temp {}", path.display())
                })?;
                if !metadata.file_type().is_file() {
                    anyhow::bail!("refusing non-regular cleanup temp path: {}", path.display());
                }
                std::fs::remove_file(path).with_context(|| {
                    format!("failed to remove stale cleanup temp {}", path.display())
                })?;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to create cleanup temp {}", path.display()));
            }
        }
    }
    unreachable!("cleanup temp creation retries are bounded")
}

fn recover_uploaded_cleanups(spool_dir: &Path) -> anyhow::Result<usize> {
    let markers = files_with_suffix(spool_dir, UPLOADED_CLEANUP_SUFFIX)?;
    for marker in &markers {
        cleanup_uploaded_marker(marker)?;
    }
    Ok(markers.len())
}

fn cleanup_uploaded_marker(marker: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(marker) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => anyhow::bail!(
            "refusing non-regular uploaded cleanup marker: {}",
            marker.display()
        ),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to inspect uploaded cleanup marker {}",
                    marker.display()
                )
            });
        }
    }
    let marker_file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(marker)
        .with_context(|| {
            format!(
                "failed to open uploaded cleanup marker {}",
                marker.display()
            )
        })?;
    if !marker_file
        .metadata()
        .with_context(|| {
            format!(
                "failed to inspect uploaded cleanup marker {}",
                marker.display()
            )
        })?
        .file_type()
        .is_file()
    {
        anyhow::bail!(
            "uploaded cleanup marker is not a regular file: {}",
            marker.display()
        );
    }
    let metadata: Value = serde_json::from_reader(marker_file)
        .with_context(|| format!("invalid uploaded cleanup marker {}", marker.display()))?;
    if metadata["schema"] != UPLOADED_CLEANUP_SCHEMA {
        anyhow::bail!(
            "invalid uploaded cleanup marker schema: {}",
            marker.display()
        );
    }
    let paths = cleanup_artifact_paths(marker, &metadata)?;
    match std::fs::symlink_metadata(marker) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => anyhow::bail!(
            "refusing non-regular uploaded cleanup marker: {}",
            marker.display()
        ),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to inspect uploaded cleanup marker {}",
                    marker.display()
                )
            });
        }
    }
    for path in &paths {
        match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(metadata) if metadata.file_type().is_file() => {}
            Ok(_) => {
                anyhow::bail!("refusing non-regular uploaded artifact: {}", path.display())
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to inspect uploaded artifact {}", path.display())
                });
            }
        }
    }
    for path in paths {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to clean uploaded artifact {}", path.display())
                });
            }
        }
    }
    sync_parent_directory(marker)?;
    std::fs::remove_file(marker)?;
    sync_parent_directory(marker)
}

fn cleanup_artifact_paths(marker: &Path, metadata: &Value) -> anyhow::Result<[PathBuf; 3]> {
    let marker_name = local_file_name(marker)?;
    let manifest_name = marker_name
        .strip_suffix(UPLOADED_CLEANUP_SUFFIX)
        .ok_or_else(|| anyhow::anyhow!("invalid uploaded cleanup marker name: {marker_name}"))?;
    let data_name = manifest_name
        .strip_suffix(".manifest.json")
        .ok_or_else(|| {
            anyhow::anyhow!("cleanup marker is not bound to a manifest: {marker_name}")
        })?;
    let _segment_id = data_name
        .strip_prefix("part-")
        .and_then(|value| value.strip_suffix(".jsonl.zst"))
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| {
            anyhow::anyhow!("cleanup marker has an invalid segment name: {marker_name}")
        })?;
    let success_name = format!("{data_name}._SUCCESS");
    let expected = [
        ("data", data_name),
        ("manifest", manifest_name),
        ("success", success_name.as_str()),
    ];
    for (field, expected_name) in expected {
        let actual = metadata[field]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("uploaded cleanup marker missing {field}"))?;
        if actual != expected_name {
            anyhow::bail!(
                "uploaded cleanup marker {field} does not match its segment: expected {expected_name}, got {actual}"
            );
        }
    }
    let parent = marker
        .parent()
        .ok_or_else(|| anyhow::anyhow!("cleanup marker has no parent: {}", marker.display()))?;
    Ok([
        parent.join(data_name),
        parent.join(manifest_name),
        parent.join(success_name),
    ])
}

fn local_file_name(path: &Path) -> anyhow::Result<&str> {
    path.file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| anyhow::anyhow!("path has no UTF-8 file name: {}", path.display()))
}

fn sync_parent_directory(path: &Path) -> anyhow::Result<()> {
    hft_fs_safety::sync_parent_dir(path).map_err(anyhow::Error::new)
}

#[derive(Debug)]
struct UploadedSegment {
    archive: Option<hft_collector::archive_continuity::ArchiveSegment>,
    retried: bool,
    object: String,
    object_prefix: String,
    data_sha256: String,
    manifest_sha256: String,
    data_bytes: u64,
}

#[derive(Debug, Default)]
struct LobUploadOutcome {
    archive_segments: Vec<hft_collector::archive_continuity::ArchiveSegment>,
    uploaded: usize,
    retried: usize,
    pending_batches: u64,
    last_uploaded: Option<UploadedSegment>,
    failures: Vec<Value>,
}

fn run_oss_checked(command: &mut Command, timeout: Duration) -> anyhow::Result<ExitStatus> {
    let status = command_status_with_timeout(command, timeout)?;
    if !status.success() {
        anyhow::bail!("aliyun ossutil exited with {status}");
    }
    Ok(status)
}

fn oss_segment_command(config: &UploadConfig, source: &str, destination: &str) -> Command {
    let mut command = Command::new("aliyun");
    command
        .args(["ossutil", "cp"])
        .arg(source)
        .arg(destination)
        .args([
            "--profile",
            &config.aliyun_profile,
            "--endpoint",
            &config.oss_endpoint,
            "--region",
            &config.oss_region,
        ]);
    command
}

/// Download the remote triplet under neutral names so a crashed verification
/// directory is never picked up by the spool manifest scan.
fn download_remote_segment_with<F>(
    config: &UploadConfig,
    prefix: &str,
    members: &[PathBuf; 3],
    runner: &mut F,
) -> anyhow::Result<(ExclusiveTempDir, [PathBuf; 3])>
where
    F: FnMut(&mut Command, Duration) -> anyhow::Result<ExitStatus>,
{
    let verify_dir = ExclusiveTempDir::create(&config.spool_dir, ".oss-verify")?;
    let mut downloaded = Vec::with_capacity(3);
    for (local, name) in members.iter().zip(["data", "manifest", "success"]) {
        let object = format!(
            "oss://{}/{prefix}/{}",
            config.oss_bucket,
            local_file_name(local)?
        );
        let destination = verify_dir.path().join(name);
        let mut command = oss_segment_command(
            config,
            &object,
            destination
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("verification path is not UTF-8"))?,
        );
        runner(&mut command, config.oss_copy_timeout)?;
        let metadata = std::fs::symlink_metadata(&destination).with_context(|| {
            format!("inspect downloaded segment artifact {}", destination.display())
        })?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            anyhow::bail!(
                "downloaded segment artifact must be a direct regular file: {}",
                destination.display()
            );
        }
        downloaded.push(destination);
    }
    Ok((
        verify_dir,
        downloaded
            .try_into()
            .map_err(|_| anyhow::anyhow!("segment triplet is incomplete"))?,
    ))
}

/// Upload the segment triplet only after proving the remote objects are either
/// absent or byte-identical, then verify the uploaded triplet by readback
/// before any local artifact may be deleted. A conflicting remote object is a
/// hard error: the local triplet is retained untouched.
fn upload_segment_triplet_with<F, V>(
    config: &UploadConfig,
    prefix: &str,
    members: &[PathBuf; 3],
    verify: V,
    runner: &mut F,
) -> anyhow::Result<bool>
where
    F: FnMut(&mut Command, Duration) -> anyhow::Result<ExitStatus>,
    V: Fn(&[PathBuf; 3]) -> anyhow::Result<()>,
{
    if let Ok((_verify_dir, downloaded)) =
        download_remote_segment_with(config, prefix, members, runner)
    {
        verify(&downloaded).context(
            "remote segment triplet conflicts with the local segment; retaining local artifacts",
        )?;
        return Ok(true);
    }
    for local in members {
        let destination = format!(
            "oss://{}/{prefix}/{}",
            config.oss_bucket,
            local_file_name(local)?
        );
        let mut command = oss_segment_command(
            config,
            local
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("segment artifact path is not UTF-8"))?,
            &destination,
        );
        command.arg("--ignore-existing");
        runner(&mut command, config.oss_copy_timeout)?;
    }
    let mut last_error = None;
    for attempt in 0..OSS_READBACK_ATTEMPTS {
        match download_remote_segment_with(config, prefix, members, runner) {
            Ok((_verify_dir, downloaded)) => {
                verify(&downloaded).context("remote segment triplet failed readback verification")?;
                last_error = None;
                break;
            }
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < OSS_READBACK_ATTEMPTS {
            thread::sleep(OSS_READBACK_RETRY_DELAY);
        }
    }
    if let Some(error) = last_error {
        return Err(
            error.context("remote segment artifacts remained unreadable after bounded retries")
        );
    }
    Ok(false)
}

fn upload_one_with<F>(
    config: &UploadConfig,
    manifest: &Path,
    retain_uploaded_triplet: bool,
    runner: &mut F,
) -> anyhow::Result<UploadedSegment>
where
    F: FnMut(&mut Command, Duration) -> anyhow::Result<ExitStatus>,
{
    let metadata: Value = serde_json::from_reader(std::fs::File::open(manifest)?)?;
    let data = manifest.with_file_name(
        metadata["file"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("manifest missing file"))?,
    );
    let digest = metadata["sha256"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("manifest missing sha256"))?
        .to_owned();
    let success = write_success_marker(&data, &digest)?;
    let prefix = format!(
        "lake/raw/venue=binance/market={}/dataset={}/shard={}/date={}/hour={}",
        metadata["market"].as_str().unwrap_or_default(),
        metadata["dataset"].as_str().unwrap_or_default(),
        metadata["shard_id"].as_str().unwrap_or_default(),
        metadata["date"].as_str().unwrap_or_default(),
        metadata["hour"].as_str().unwrap_or_default(),
    );
    let manifest_sha256 = sha256_file(manifest)?;
    let data_bytes = std::fs::metadata(&data)?.len();
    let members = [data.clone(), manifest.to_path_buf(), success.clone()];
    let expected_success = format!("{digest}\n").into_bytes();
    let verify = |downloaded: &[PathBuf; 3]| -> anyhow::Result<()> {
        anyhow::ensure!(
            sha256_file(&downloaded[0])? == digest,
            "remote segment data sha256 mismatch"
        );
        anyhow::ensure!(
            sha256_file(&downloaded[1])? == manifest_sha256,
            "remote segment manifest sha256 mismatch"
        );
        anyhow::ensure!(
            std::fs::read(&downloaded[2])? == expected_success,
            "remote segment _SUCCESS content mismatch"
        );
        Ok(())
    };
    let retried = upload_segment_triplet_with(config, &prefix, &members, verify, runner)?;
    if !retain_uploaded_triplet {
        let marker = write_uploaded_cleanup_marker(&data, manifest, &success)?;
        cleanup_uploaded_marker(&marker)?;
    }
    let object = format!("oss://{}/{prefix}/{}", config.oss_bucket, local_file_name(&data)?);
    Ok(UploadedSegment {
        archive: hft_collector::archive_continuity::ArchiveSegment::from_manifest(
            &metadata,
            object.clone(),
            manifest_sha256.clone(),
        ).ok(),
        retried,
        object,
        object_prefix: prefix,
        data_sha256: digest,
        manifest_sha256,
        data_bytes,
    })
}

async fn wait_for_signal(shutdown: watch::Sender<bool>, watchdog: ProcessWatchdog) {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    publish_global_shutdown(&shutdown, &watchdog);
}

fn env_string(name: &str, default: &str) -> String {
    env::var(name)
        .unwrap_or_else(|_| default.to_owned())
        .trim()
        .to_owned()
}

fn required_env(name: &str) -> anyhow::Result<String> {
    let value = env::var(name)
        .with_context(|| format!("--recover-parts-only requires explicit {name}"))?
        .trim()
        .to_owned();
    anyhow::ensure!(!value.is_empty(), "{name} must not be empty");
    Ok(value)
}

fn required_recovery_hex(name: &str, min_len: usize, max_len: usize) -> anyhow::Result<String> {
    let value = required_env(name)?;
    anyhow::ensure!(
        (min_len..=max_len).contains(&value.len())
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "{name} must be {min_len}..={max_len} lowercase hexadecimal characters"
    );
    Ok(value)
}

fn required_env_parse<T>(name: &str) -> anyhow::Result<T>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    required_env(name)?
        .parse()
        .with_context(|| format!("invalid {name}"))
}

fn env_parse<T>(name: &str, default: T) -> anyhow::Result<T>
where
    T: std::str::FromStr + std::fmt::Display,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    env::var(name)
        .unwrap_or_else(|_| default.to_string())
        .parse()
        .with_context(|| format!("invalid {name}"))
}

#[expect(clippy::disallowed_methods, reason = "collector ingestion wall-clock boundary")]
fn now_ns() -> anyhow::Result<u64> {
    Ok(u64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
    )?)
}

fn self_test() -> anyhow::Result<()> {
    let mut budget = PendingBudget::new(10);
    let mut state = OrderBookState::new("BTCUSDT", Market::Spot);
    state.install_snapshot(
        &json!({
            "lastUpdateId": 100,
            "bids": [["100.00000000", "2.00000000"]],
            "asks": [["101.00000000", "3.00000000"]],
        }),
        &mut budget,
    )?;
    let root = env::temp_dir().join(format!("monday-lob-self-test-{}", std::process::id()));
    let mut segment = Segment::create(
        SegmentConfig {
            spool_dir: root.clone(),
            market: Market::Spot,
            dataset: "spot_all".into(),
            shard_id: "all".into(),
            symbols: vec!["BTCUSDT".into()],
            security_token_symbols: vec![],
            excluded_symbols: vec![],
            snapshot_limit: 100,
            zstd_timeout: Duration::from_secs(30),
            stream_types: vec![
                "depth@100ms".into(),
                "aggTrade".into(),
                "trade".into(),
                "bookTicker".into(),
            ],
        },
        1_700_000_000_000_000_000,
    )?;
    segment.write(
        "checkpoint",
        serde_json::to_value(state.checkpoint("self-test")?)?,
        segment.start_ns,
    )?;
    let artifacts = segment.close()?.expect("non-empty self-test segment");
    assert_eq!(
        serde_json::from_reader::<_, Value>(std::fs::File::open(artifacts.manifest)?)?["schema"],
        RAW_SCHEMA
    );
    std::fs::remove_dir_all(root)?;
    println!("self-test: ok");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Barrier;

    #[test]
    fn archive_queue_cap_guard_preserves_budgets_below_the_ceiling() {
        for (max_buffered_diffs, high_rate_shards, expected) in [
            (1, 0, 1),
            (250_000, 0, 250_000),
            (250_000, 2, 381_072),
            (250_000, 12, 1_036_432),
            (1_048_576, 0, 1_048_576),
        ] {
            assert_eq!(
                archive_queue_capacity(max_buffered_diffs, high_rate_shards),
                expected,
                "base={max_buffered_diffs}, shards={high_rate_shards}"
            );
        }
    }

    #[test]
    fn archive_queue_cap_guard_bounds_large_catalogs_and_overflow() {
        let mut config = test_config("http://unused".into());
        config.symbols = (0..2_000)
            .map(|index| format!("SYMBOL{index}USDT"))
            .collect();
        let high_rate_shards = config
            .stream_shards()
            .iter()
            .filter(|shard| shard.is_high_rate())
            .count();
        assert_eq!(high_rate_shards, 40);

        for (max_buffered_diffs, shards) in [
            (250_000, high_rate_shards),
            (250_000, 13),
            (250_000, 4_000),
            (1_048_577, 0),
            (usize::MAX, 0),
            (1, usize::MAX),
            (usize::MAX, usize::MAX),
        ] {
            let capacity = archive_queue_capacity(max_buffered_diffs, shards);
            assert_eq!(
                capacity, 1_048_576,
                "base={max_buffered_diffs}, shards={shards}"
            );
            let (sender, _receiver) = mpsc::channel::<Event>(capacity);
            assert_eq!(QueueHealth::from_sender(&sender).capacity, 1_048_576);
        }
    }

    #[test]
    fn version_reports_bound_source_revision() {
        let error = Args::try_parse_from(["binance-lob-archiver", "--version"])
            .expect_err("--version must exit after displaying build identity");
        assert_eq!(error.kind(), ErrorKind::DisplayVersion);
        assert!(error.to_string().contains(BUILD_SOURCE_REVISION));
    }

    #[test]
    fn upload_only_cli_is_explicit_and_exclusive() {
        let args = Args::try_parse_from(["binance-lob-archiver", "--upload-only"]).unwrap();
        assert!(args.upload_only);
        assert!(!args.self_test);
        assert!(
            Args::try_parse_from(["binance-lob-archiver", "--upload-only", "--self-test",])
                .is_err()
        );
    }

    #[test]
    fn recover_parts_only_cli_is_explicit_and_exclusive() {
        let args = Args::try_parse_from(["binance-lob-archiver", "--recover-parts-only"]).unwrap();
        assert!(args.recover_parts_only);
        for conflicting in ["--self-test", "--upload-only"] {
            assert!(Args::try_parse_from([
                "binance-lob-archiver",
                "--recover-parts-only",
                conflicting,
            ])
            .is_err());
        }
    }

    #[test]
    fn recovery_catalog_comes_from_matching_archived_stream_coverage() {
        let root = tempfile::tempdir().unwrap();
        let empty = root.path().join("part-1.jsonl.part");
        let first = root.path().join("part-2.jsonl.part");
        let second = root.path().join("part-3.jsonl.part");
        std::fs::write(&empty, b"").unwrap();
        let row = |event_type: &str, session_id: &str, extra: Value| {
            let mut row = json!({
                "schema": RAW_SCHEMA,
                "received_at_ns": 1,
                "type": event_type,
                "session_id": session_id,
            });
            row.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            format!("{}\n", serde_json::to_string(&row).unwrap())
        };
        std::fs::write(
            &first,
            row(
                "book_ticker",
                "session-1",
                json!({"frame":{"stream":"btcusdt@bookTicker"}}),
            ),
        )
        .unwrap();
        std::fs::write(
            &second,
            row(
                "stream_coverage",
                "session-1",
                json!({"shards":[[
                    "btcusdt@depth@100ms",
                    "btcusdt@aggTrade",
                    "btcusdt@trade",
                    "btcusdt@bookTicker"
                ]]}),
            ),
        )
        .unwrap();
        let owner = std::fs::metadata(&first).unwrap();
        assert_eq!(
            validated_nonempty_recovery_parts(
                &[empty, first.clone(), second.clone()],
                owner.uid(),
                owner.gid(),
            )
            .unwrap(),
            vec![first.clone(), second.clone()]
        );
        let spot_stream_types = stream_types_for_market(Market::Spot);
        assert_eq!(
            discover_recovery_catalog(
                &[first.clone(), second.clone()],
                Market::Spot,
                &spot_stream_types,
            )
            .unwrap(),
            (vec!["BTCUSDT".to_owned()], spot_stream_types)
        );

        std::fs::write(
            &first,
            row(
                "book_ticker",
                "other-session",
                json!({"frame":{"stream":"btcusdt@bookTicker"}}),
            ),
        )
        .unwrap();
        assert!(discover_recovery_catalog(
            &[first, second],
            Market::Spot,
            &stream_types_for_market(Market::Spot),
        )
        .is_err());
    }

    #[test]
    fn recovery_keeps_consecutive_sessions_in_separate_artifacts() {
        if Command::new("zstd").arg("--version").output().is_err() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let sessions = ["session-1", "session-2", "session-2", "session-3"];
        let parts = sessions
            .iter()
            .enumerate()
            .map(|(index, session_id)| {
                let received_at_ns = u64::try_from(index + 1).unwrap();
                let part = root
                    .path()
                    .join(format!("part-{received_at_ns}.jsonl.part"));
                std::fs::write(
                    &part,
                    format!(
                        "{}\n",
                        json!({
                            "schema": RAW_SCHEMA,
                            "received_at_ns": received_at_ns,
                            "type": "stream_coverage",
                            "session_id": session_id,
                            "shards": [["btcusdt@depth@100ms"]]
                        })
                    ),
                )
                .unwrap();
                part
            })
            .collect::<Vec<_>>();
        let base_config = SegmentConfig {
            spool_dir: root.path().to_owned(),
            market: Market::Usdm,
            dataset: USDM_TOP100_LOB_DATASET.to_owned(),
            shard_id: "all".to_owned(),
            symbols: Vec::new(),
            security_token_symbols: Vec::new(),
            excluded_symbols: Vec::new(),
            snapshot_limit: 100,
            zstd_timeout: Duration::from_secs(30),
            stream_types: vec!["depth@100ms".to_owned()],
        };
        let repeated = root.path().join("part-5.jsonl.part");
        std::fs::write(
            &repeated,
            format!(
                "{}\n",
                json!({
                    "schema": RAW_SCHEMA,
                    "received_at_ns": 5,
                    "type": "stream_coverage",
                    "session_id": "session-1",
                    "shards": [["btcusdt@depth@100ms"]]
                })
            ),
        )
        .unwrap();
        assert!(recovery_session_groups(&[parts[0].clone(), parts[1].clone(), repeated]).is_err());
        let batches = prepare_recovery_batches(&base_config, &parts, &parts).unwrap();
        let mut progress_count = 0;
        let artifacts = recover_recovery_batches(batches, || progress_count += 1).unwrap();
        assert_eq!(progress_count, 3);
        assert_eq!(artifacts.len(), parts.len());
        let recovered_sessions = artifacts
            .iter()
            .map(|artifact| {
                serde_json::from_reader::<_, Value>(
                    std::fs::File::open(&artifact.manifest).unwrap(),
                )
                .unwrap()["lob_continuity"]["capture_session_id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(recovered_sessions, sessions);
    }

    #[test]
    fn recovery_stream_contract_follows_recorded_dataset_identity() {
        assert_eq!(
            stream_types_for_recovery(Market::Usdm, "usdm_perpetual_all").unwrap(),
            vec![
                "depth@100ms".to_owned(),
                "aggTrade".to_owned(),
                "trade".to_owned(),
                "bookTicker".to_owned(),
                "forceOrder".to_owned()
            ]
        );
        assert_eq!(
            stream_types_for_recovery(Market::Usdm, "usdm_perpetual_top100_lob").unwrap(),
            vec!["depth@100ms".to_owned()]
        );
        assert_eq!(
            stream_types_for_recovery(Market::Usdm, USDM_TOP100_LOB_TRADE_DATASET).unwrap(),
            vec!["depth@100ms".to_owned(), "aggTrade".to_owned()]
        );
        assert_eq!(
            stream_types_for_recovery(
                Market::Usdm,
                USDM_TOP100_LOB_TRADE_SHADOW_DATASET,
            )
            .unwrap(),
            vec!["depth@100ms".to_owned(), "aggTrade".to_owned()]
        );
        assert!(stream_types_for_recovery(Market::Usdm, "unexpected").is_err());
    }

    #[test]
    fn recovery_preserves_detected_top100_stream_contract() {
        if Command::new("zstd").arg("--version").output().is_err() {
            return;
        }
        for (name, expected_stream_types) in [
            ("current", vec!["depth@100ms".to_owned()]),
            ("historical", historical_usdm_top100_stream_types()),
        ] {
            let root = tempfile::Builder::new()
                .prefix(&format!("monday-top100-recovery-{name}-"))
                .tempdir()
                .unwrap();
            let part = root.path().join("part-1.jsonl.part");
            let has_book_ticker = expected_stream_types
                .iter()
                .any(|stream_type| stream_type == "bookTicker");
            let mut rows = Vec::new();
            if has_book_ticker {
                rows.push(json!({
                    "schema": RAW_SCHEMA,
                    "received_at_ns": 1,
                    "type": "book_ticker",
                    "session_id": "session-1",
                    "frame": {
                        "stream": "btcusdt@bookTicker",
                        "data": {
                            "u": 1,
                            "s": "BTCUSDT",
                            "b": "1",
                            "B": "1",
                            "a": "2",
                            "A": "1"
                        }
                    }
                }));
            }
            rows.push(json!({
                "schema": RAW_SCHEMA,
                "received_at_ns": 2,
                "type": "stream_coverage",
                "session_id": "session-1",
                "shards": expected_stream_types
                    .iter()
                    .map(|stream_type| vec![format!("btcusdt@{stream_type}")])
                    .collect::<Vec<_>>()
            }));
            let mut contents = rows
                .iter()
                .map(|row| serde_json::to_string(row).unwrap())
                .collect::<Vec<_>>()
                .join("\n");
            contents.push('\n');
            std::fs::write(&part, contents).unwrap();

            let configured_stream_types =
                stream_types_for_recovery(Market::Usdm, USDM_TOP100_LOB_DATASET).unwrap();
            let (symbols, stream_types) = discover_recovery_catalog(
                std::slice::from_ref(&part),
                Market::Usdm,
                &configured_stream_types,
            )
            .unwrap();
            assert_eq!(symbols, vec!["BTCUSDT"], "case={name}");
            assert_eq!(stream_types, expected_stream_types, "case={name}");

            let artifacts = recover_parts(&SegmentConfig {
                spool_dir: root.path().to_owned(),
                market: Market::Usdm,
                dataset: USDM_TOP100_LOB_DATASET.to_owned(),
                shard_id: "all".to_owned(),
                symbols,
                security_token_symbols: Vec::new(),
                excluded_symbols: Vec::new(),
                snapshot_limit: 100,
                zstd_timeout: Duration::from_secs(30),
                stream_types,
            })
            .unwrap();
            let manifest: Value =
                serde_json::from_reader(std::fs::File::open(&artifacts[0].manifest).unwrap())
                    .unwrap();
            assert_eq!(
                manifest["stream_types"],
                json!(expected_stream_types),
                "case={name}"
            );
            assert_eq!(
                manifest["event_types"]["book_ticker"]
                    .as_u64()
                    .unwrap_or_default(),
                u64::from(has_book_ticker),
                "case={name}"
            );
        }
    }

    #[test]
    fn recovery_refuses_existing_original_or_derived_output() {
        let root = tempfile::tempdir().unwrap();
        let part = root.path().join("part-1.jsonl.part");
        std::fs::write(
            &part,
            format!(
                "{}\n",
                json!({
                    "schema": RAW_SCHEMA,
                    "received_at_ns": 2,
                    "type": "book_ticker",
                    "session_id": "session-1"
                })
            ),
        )
        .unwrap();
        ensure_recovery_outputs_absent(std::slice::from_ref(&part)).unwrap();

        let original = root.path().join("part-1.jsonl.zst");
        std::fs::write(&original, b"completed").unwrap();
        assert!(ensure_recovery_outputs_absent(std::slice::from_ref(&part)).is_err());
        std::fs::remove_file(original).unwrap();

        let derived = root.path().join("part-2.jsonl.zst.manifest.json");
        std::fs::write(&derived, b"{}").unwrap();
        assert!(ensure_recovery_outputs_absent(std::slice::from_ref(&part)).is_err());
    }

    #[test]
    fn recovery_temporaries_are_bound_backed_up_and_removed_before_recompression() {
        let root = tempfile::tempdir().unwrap();
        let spool = root.path().join("spool");
        let part = spool.join("date=2026-08-20/hour=01/part-1.jsonl.part");
        std::fs::create_dir_all(part.parent().unwrap()).unwrap();
        std::fs::write(&part, b"original bytes\n").unwrap();
        let temporary = part.with_extension("zst.tmp");
        std::fs::write(&temporary, b"interrupted compression").unwrap();
        let backup = root.path().join("backup");
        let owner = std::fs::metadata(root.path()).unwrap().uid();
        let group = std::fs::metadata(root.path()).unwrap().gid();

        let temporaries =
            validated_recovery_temporaries(&spool, std::slice::from_ref(&part), owner, group)
                .unwrap();

        backup_recovery_inputs_owned(
            &spool,
            &backup,
            &[part.clone(), temporary.clone()],
            &RecoveryBackupMeta {
                market: Market::Spot,
                dataset: "spot_all",
                shard_id: "all",
                artifact_sha256: &"a".repeat(64),
                deployment_source_revision: &"b".repeat(40),
                deployment_bundle_sha256: &"c".repeat(64),
            },
            owner,
        )
        .unwrap();

        let copy = backup.join(part.strip_prefix(&spool).unwrap());
        assert_eq!(std::fs::read(&copy).unwrap(), b"original bytes\n");
        assert_eq!(std::fs::metadata(&copy).unwrap().mode() & 0o777, 0o440);
        let temporary_copy = backup.join(temporary.strip_prefix(&spool).unwrap());
        assert_eq!(
            std::fs::read(&temporary_copy).unwrap(),
            b"interrupted compression"
        );
        assert_eq!(std::fs::metadata(&backup).unwrap().mode() & 0o777, 0o550);
        let receipt: Value =
            serde_json::from_reader(std::fs::File::open(backup.join("receipt.json")).unwrap())
                .unwrap();
        assert_eq!(receipt["schema"], "monday.binance-lob-recovery-input.v2");
        assert_eq!(receipt["market"], "spot");
        assert_eq!(receipt["dataset"], "spot_all");
        assert_eq!(receipt["artifact_sha256"], "a".repeat(64));
        assert_eq!(receipt["deployment_source_revision"], "b".repeat(40));
        assert_eq!(receipt["deployment_bundle_sha256"], "c".repeat(64));
        assert_eq!(receipt["files"][0]["bytes"], 15);
        assert_eq!(std::fs::read(&part).unwrap(), b"original bytes\n");
        remove_recovery_temporaries(&temporaries).unwrap();
        assert!(!temporary.exists());

        let orphan = part.with_file_name("part-2.jsonl.zst.tmp");
        std::fs::write(&orphan, b"orphan").unwrap();
        assert!(
            validated_recovery_temporaries(&spool, std::slice::from_ref(&part), owner, group,)
                .is_err()
        );

        let hardlink = root.path().join("part-hardlink.jsonl.part");
        std::fs::hard_link(&part, &hardlink).unwrap();
        assert!(validated_nonempty_recovery_parts(
            std::slice::from_ref(&part),
            owner,
            group,
        )
        .is_err());
        std::fs::remove_file(hardlink).unwrap();

        let noncanonical = part.with_file_name("rogue.jsonl.part");
        std::fs::write(&noncanonical, b"rogue\n").unwrap();
        assert!(validated_nonempty_recovery_parts(
            std::slice::from_ref(&noncanonical),
            owner,
            group,
        )
        .is_err());
    }

    #[test]
    fn verify_segments_cli_requires_equal_explicit_trust_anchors() {
        let args = Args::try_parse_from([
            "binance-lob-archiver",
            "--verify-segment",
            "/tmp/part-1.jsonl.zst",
            "--segment-content-sha256",
            &"a".repeat(64),
            "--segment-manifest-sha256",
            &"b".repeat(64),
            "--verify-segment",
            "/tmp/part-2.jsonl.zst",
            "--segment-content-sha256",
            &"c".repeat(64),
            "--segment-manifest-sha256",
            &"d".repeat(64),
        ])
        .unwrap();
        assert_eq!(args.verify_segment.len(), 2);
        assert_eq!(args.segment_content_sha256.len(), 2);
        assert_eq!(args.segment_manifest_sha256.len(), 2);

        let unequal = Args::try_parse_from([
            "binance-lob-archiver",
            "--verify-segment",
            "/tmp/part.jsonl.zst",
            "--segment-content-sha256",
            &"a".repeat(64),
            "--segment-content-sha256",
            &"b".repeat(64),
            "--segment-manifest-sha256",
            &"c".repeat(64),
        ])
        .unwrap();
        assert!(verify_segments(&unequal)
            .unwrap_err()
            .to_string()
            .contains("must have equal nonzero lengths"));

        assert!(Args::try_parse_from([
            "binance-lob-archiver",
            "--verify-segment",
            "/tmp/part.jsonl.zst",
            "--segment-content-sha256",
            &"a".repeat(64),
        ])
        .is_err());
        assert!(Args::try_parse_from([
            "binance-lob-archiver",
            "--self-test",
            "--verify-segment",
            "/tmp/part.jsonl.zst",
            "--segment-content-sha256",
            &"a".repeat(64),
            "--segment-manifest-sha256",
            &"b".repeat(64),
        ])
        .is_err());
    }

    #[test]
    fn strict_lob_continuity_is_an_explicit_segment_verifier_mode() {
        let args = Args::try_parse_from([
            "binance-lob-archiver",
            "--verify-segment",
            "/tmp/part.jsonl.zst",
            "--segment-content-sha256",
            &"a".repeat(64),
            "--segment-manifest-sha256",
            &"b".repeat(64),
            "--require-lob-continuity",
        ])
        .unwrap();
        assert!(args.require_lob_continuity);
        assert!(
            Args::try_parse_from(["binance-lob-archiver", "--require-lob-continuity",]).is_err()
        );

        let aggregate = Args::try_parse_from([
            "binance-lob-archiver",
            "--verify-segment",
            "/tmp/part.jsonl.zst",
            "--segment-content-sha256",
            &"a".repeat(64),
            "--segment-manifest-sha256",
            &"b".repeat(64),
            "--verify-aggregate-trade-continuity",
        ])
        .unwrap();
        assert!(aggregate.verify_aggregate_trade_continuity);
        assert!(Args::try_parse_from([
            "binance-lob-archiver",
            "--verify-segment",
            "/tmp/part.jsonl.zst",
            "--segment-content-sha256",
            &"a".repeat(64),
            "--segment-manifest-sha256",
            &"b".repeat(64),
            "--verify-aggregate-trade-continuity",
            "--require-lob-continuity",
        ])
        .is_err());
    }

    #[test]
    fn raw_trade_continuity_is_an_explicit_segment_verifier_mode() {
        let args = Args::try_parse_from([
            "binance-lob-archiver",
            "--verify-segment",
            "/tmp/part.jsonl.zst",
            "--segment-content-sha256",
            &"a".repeat(64),
            "--segment-manifest-sha256",
            &"b".repeat(64),
            "--verify-raw-trade-continuity",
        ])
        .unwrap();
        assert!(args.verify_raw_trade_continuity);
        assert!(
            Args::try_parse_from(["binance-lob-archiver", "--verify-raw-trade-continuity",])
                .is_err()
        );
        assert!(Args::try_parse_from([
            "binance-lob-archiver",
            "--verify-segment",
            "/tmp/part.jsonl.zst",
            "--segment-content-sha256",
            &"a".repeat(64),
            "--segment-manifest-sha256",
            &"b".repeat(64),
            "--verify-raw-trade-continuity",
            "--require-lob-continuity",
        ])
        .is_err());
        assert!(Args::try_parse_from([
            "binance-lob-archiver",
            "--verify-segment",
            "/tmp/part.jsonl.zst",
            "--segment-content-sha256",
            &"a".repeat(64),
            "--segment-manifest-sha256",
            &"b".repeat(64),
            "--verify-raw-trade-continuity",
            "--verify-aggregate-trade-continuity",
        ])
        .is_err());
    }

    #[tokio::test]
    async fn upload_only_rejects_a_missing_spool() {
        let spool_dir =
            env::temp_dir().join(format!("monday-upload-only-missing-{}", now_ns().unwrap()));
        let config = UploadConfig {
            spool_dir: spool_dir.clone(),
            oss_bucket: "unused".into(),
            oss_endpoint: "unused".into(),
            oss_region: "ap-northeast-1".into(),
            aliyun_profile: "unused".into(),
            oss_copy_timeout: Duration::from_secs(1),
        };

        let error = upload_only(&config).await.unwrap_err();
        assert!(error.to_string().contains("SPOOL_DIR is not a directory"));
        assert!(!spool_dir.exists());
    }

    #[tokio::test]
    async fn upload_only_accepts_an_empty_spool_without_network_access() {
        let spool_dir =
            env::temp_dir().join(format!("monday-upload-only-empty-{}", now_ns().unwrap()));
        std::fs::create_dir_all(&spool_dir).unwrap();
        let config = UploadConfig {
            spool_dir: spool_dir.clone(),
            oss_bucket: "unused".into(),
            oss_endpoint: "unused".into(),
            oss_region: "ap-northeast-1".into(),
            aliyun_profile: "unused".into(),
            oss_copy_timeout: Duration::from_secs(1),
        };

        upload_only(&config).await.unwrap();
        assert!(spool_dir.join("upload-status.json").is_file());
        assert!(spool_dir.join(SPOOL_LOCK_FILE).is_file());
        assert!(files_with_suffix(&spool_dir, ".manifest.json")
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(spool_dir).unwrap();
    }

    #[tokio::test]
    async fn upload_only_fails_while_spool_lock_is_held_and_succeeds_after_release() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const CHILD_ROOT: &str = "MONDAY_SPOOL_LOCK_TEST_CHILD_ROOT";
        const DEADLINE: Duration = Duration::from_secs(5);
        if let Some(root) = env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(root);
            let first = SpoolLock::acquire(&root.join("spool")).unwrap();
            let mut control = tokio::net::UnixStream::connect(root.join("control.sock"))
                .await
                .unwrap();
            control.write_all(b"L").await.unwrap();
            let mut release = [0];
            tokio::time::timeout(DEADLINE, control.read_exact(&mut release))
                .await
                .expect("parent must release the lock owner")
                .unwrap();
            assert_eq!(release, *b"R");
            drop(first);
            let released = SpoolLock::acquire(&root.join("spool"))
                .expect("dropping the sole lock handle must release the lock");
            drop(released);
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let spool_dir = root.path().join("spool");
        std::fs::create_dir_all(&spool_dir).unwrap();
        let listener = tokio::net::UnixListener::bind(root.path().join("control.sock")).unwrap();
        let config = UploadConfig {
            spool_dir: spool_dir.clone(),
            oss_bucket: "unused".into(),
            oss_endpoint: "unused".into(),
            oss_region: "ap-northeast-1".into(),
            aliyun_profile: "unused".into(),
            oss_copy_timeout: Duration::from_secs(1),
        };

        // Open the lock only after exec in an isolated owner. In the parallel
        // test runner, an unrelated fork can inherit a parent's flock until
        // exec even with O_CLOEXEC, so dropping that parent File is not a
        // sufficient observation that the kernel lock has been released.
        let mut owner = tokio::process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::upload_only_fails_while_spool_lock_is_held_and_succeeds_after_release",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD_ROOT, root.path())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (mut control, _) = tokio::time::timeout(DEADLINE, listener.accept())
            .await
            .expect("child lock owner must connect")
            .unwrap();
        let mut ready = [0];
        tokio::time::timeout(DEADLINE, control.read_exact(&mut ready))
            .await
            .expect("child must acquire the lock before upload is tested")
            .unwrap();
        assert_eq!(ready, *b"L");
        let error = upload_only(&config).await.unwrap_err();
        assert!(error.to_string().contains("spool is already locked"));
        assert!(!spool_dir.join("upload-status.json").exists());

        control.write_all(b"R").await.unwrap();
        let status = tokio::time::timeout(DEADLINE, owner.wait())
            .await
            .expect("lock owner must exit before upload is retried")
            .unwrap();
        assert!(status.success(), "lock owner failed: {status}");
        upload_only(&config).await.unwrap();
        assert!(spool_dir.join(SPOOL_LOCK_FILE).is_file());
        assert!(spool_dir.join("upload-status.json").is_file());
    }

    #[tokio::test]
    async fn upload_only_rejects_a_symlink_spool_lock_without_touching_its_target() {
        use std::os::unix::fs::symlink;

        let temp_dir = tempfile::tempdir().unwrap();
        let spool_dir = temp_dir.path().join("spool");
        std::fs::create_dir_all(&spool_dir).unwrap();
        let victim = spool_dir.join("victim");
        std::fs::write(&victim, b"keep-me").unwrap();
        let lock_path = spool_dir.join(SPOOL_LOCK_FILE);
        symlink(&victim, &lock_path).unwrap();
        let config = UploadConfig {
            spool_dir: spool_dir.clone(),
            oss_bucket: "unused".into(),
            oss_endpoint: "unused".into(),
            oss_region: "ap-northeast-1".into(),
            aliyun_profile: "unused".into(),
            oss_copy_timeout: Duration::from_secs(1),
        };

        let error = upload_only(&config).await.unwrap_err();
        assert!(error.to_string().contains("failed to open spool lock"));
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep-me");
        assert!(std::fs::symlink_metadata(&lock_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!spool_dir.join("upload-status.json").exists());
        std::fs::remove_dir_all(spool_dir).unwrap();
    }

    #[test]
    fn startup_refuses_incomplete_segments_without_mutating_them() {
        for suffix in ["jsonl.part", "jsonl.zst.tmp", "jsonl.part.corrupt"] {
            let spool_dir = tempfile::tempdir().unwrap();
            let artifact = spool_dir
                .path()
                .join(format!("part-1700000000000000000.{suffix}"));
            std::fs::write(&artifact, b"unfinished").unwrap();

            let error = ensure_startup_spool_ready(spool_dir.path()).unwrap_err();
            assert!(error.to_string().contains("detached recovery"));
            assert_eq!(std::fs::read(&artifact).unwrap(), b"unfinished");
        }
    }

    #[tokio::test]
    async fn upload_only_rejects_an_interrupted_segment() {
        for suffix in ["jsonl.part", "jsonl.zst.tmp", "jsonl.part.corrupt"] {
            let spool_dir = env::temp_dir().join(format!(
                "monday-upload-only-interrupted-{suffix}-{}",
                now_ns().unwrap()
            ));
            std::fs::create_dir_all(&spool_dir).unwrap();
            let artifact = spool_dir.join(format!("part-1700000000000000000.{suffix}"));
            std::fs::write(&artifact, b"unfinished").unwrap();
            let config = UploadConfig {
                spool_dir: spool_dir.clone(),
                oss_bucket: "unused".into(),
                oss_endpoint: "unused".into(),
                oss_region: "ap-northeast-1".into(),
                aliyun_profile: "unused".into(),
                oss_copy_timeout: Duration::from_secs(1),
            };

            let error = upload_only(&config).await.unwrap_err();
            assert!(error.to_string().contains("incomplete segment artifacts"));
            assert!(artifact.is_file());
            std::fs::remove_dir_all(spool_dir).unwrap();
        }
    }

    #[tokio::test]
    async fn upload_only_rejects_an_orphaned_compressed_segment() {
        let spool_dir =
            env::temp_dir().join(format!("monday-upload-only-zst-{}", now_ns().unwrap()));
        std::fs::create_dir_all(&spool_dir).unwrap();
        std::fs::write(
            spool_dir.join("part-1700000000000000000.jsonl.zst"),
            b"orphaned",
        )
        .unwrap();
        let config = UploadConfig {
            spool_dir: spool_dir.clone(),
            oss_bucket: "unused".into(),
            oss_endpoint: "unused".into(),
            oss_region: "ap-northeast-1".into(),
            aliyun_profile: "unused".into(),
            oss_copy_timeout: Duration::from_secs(1),
        };

        let error = upload_only(&config).await.unwrap_err();
        assert!(error.to_string().contains("local segment artifacts remain"));
        assert!(spool_dir
            .join("part-1700000000000000000.jsonl.zst")
            .is_file());
        std::fs::remove_dir_all(spool_dir).unwrap();
    }

    #[test]
    fn uploaded_cleanup_recovery_is_idempotent_after_every_interruption_point() {
        for removed in 0..=3 {
            let spool_dir = env::temp_dir().join(format!(
                "monday-upload-cleanup-{removed}-{}",
                now_ns().unwrap()
            ));
            std::fs::create_dir_all(&spool_dir).unwrap();
            let data = spool_dir.join("part-1700000000000000000.jsonl.zst");
            let manifest = spool_dir.join("part-1700000000000000000.jsonl.zst.manifest.json");
            let success = spool_dir.join("part-1700000000000000000.jsonl.zst._SUCCESS");
            for path in [&data, &manifest, &success] {
                std::fs::write(path, b"artifact").unwrap();
            }
            let marker = write_uploaded_cleanup_marker(&data, &manifest, &success).unwrap();

            for path in [&data, &manifest, &success].into_iter().take(removed) {
                std::fs::remove_file(path).unwrap();
            }

            assert_eq!(recover_uploaded_cleanups(&spool_dir).unwrap(), 1);
            for path in [&data, &manifest, &success, &marker] {
                assert!(!path.exists(), "{} was not cleaned", path.display());
            }
            assert_eq!(recover_uploaded_cleanups(&spool_dir).unwrap(), 0);
            std::fs::remove_dir_all(spool_dir).unwrap();
        }
    }

    #[test]
    fn uploaded_cleanup_marker_replaces_only_a_stale_regular_temp() {
        let spool_dir = env::temp_dir().join(format!(
            "monday-upload-cleanup-stale-temp-{}",
            now_ns().unwrap()
        ));
        std::fs::create_dir_all(&spool_dir).unwrap();
        let data = spool_dir.join("part-1700000000000000000.jsonl.zst");
        let manifest = spool_dir.join("part-1700000000000000000.jsonl.zst.manifest.json");
        let success = spool_dir.join("part-1700000000000000000.jsonl.zst._SUCCESS");
        for path in [&data, &manifest, &success] {
            std::fs::write(path, b"artifact").unwrap();
        }
        let temporary = spool_dir.join(format!(
            "{}{}.tmp",
            local_file_name(&manifest).unwrap(),
            UPLOADED_CLEANUP_SUFFIX
        ));
        std::fs::write(&temporary, b"stale").unwrap();

        let marker = write_uploaded_cleanup_marker(&data, &manifest, &success).unwrap();
        assert!(marker.is_file());
        assert!(!temporary.exists());
        cleanup_uploaded_marker(&marker).unwrap();
        std::fs::remove_dir_all(spool_dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn uploaded_cleanup_marker_refuses_a_symlink_temp_without_touching_its_target() {
        use std::os::unix::fs::symlink;

        let spool_dir = env::temp_dir().join(format!(
            "monday-upload-cleanup-symlink-temp-{}",
            now_ns().unwrap()
        ));
        std::fs::create_dir_all(&spool_dir).unwrap();
        let data = spool_dir.join("part-1700000000000000000.jsonl.zst");
        let manifest = spool_dir.join("part-1700000000000000000.jsonl.zst.manifest.json");
        let success = spool_dir.join("part-1700000000000000000.jsonl.zst._SUCCESS");
        for path in [&data, &manifest, &success] {
            std::fs::write(path, b"artifact").unwrap();
        }
        let victim = spool_dir.join("victim");
        std::fs::write(&victim, b"keep-me").unwrap();
        let temporary = spool_dir.join(format!(
            "{}{}.tmp",
            local_file_name(&manifest).unwrap(),
            UPLOADED_CLEANUP_SUFFIX
        ));
        symlink(&victim, &temporary).unwrap();

        let error = write_uploaded_cleanup_marker(&data, &manifest, &success).unwrap_err();
        assert!(error.to_string().contains("non-regular cleanup temp path"));
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep-me");
        assert!(std::fs::symlink_metadata(&temporary)
            .unwrap()
            .file_type()
            .is_symlink());
        std::fs::remove_dir_all(spool_dir).unwrap();
    }

    #[test]
    fn uploaded_cleanup_marker_cannot_delete_a_sibling_segment() {
        let spool_dir = env::temp_dir().join(format!(
            "monday-upload-cleanup-cross-segment-{}",
            now_ns().unwrap()
        ));
        std::fs::create_dir_all(&spool_dir).unwrap();
        let data = spool_dir.join("part-1700000000000000000.jsonl.zst");
        let manifest = spool_dir.join("part-1700000000000000000.jsonl.zst.manifest.json");
        let success = spool_dir.join("part-1700000000000000000.jsonl.zst._SUCCESS");
        let sibling_data = spool_dir.join("part-1700000000000000001.jsonl.zst");
        let sibling_manifest = spool_dir.join("part-1700000000000000001.jsonl.zst.manifest.json");
        let sibling_success = spool_dir.join("part-1700000000000000001.jsonl.zst._SUCCESS");
        for path in [
            &data,
            &manifest,
            &success,
            &sibling_data,
            &sibling_manifest,
            &sibling_success,
        ] {
            std::fs::write(path, b"artifact").unwrap();
        }
        let marker = write_uploaded_cleanup_marker(&data, &manifest, &success).unwrap();
        let mut metadata: Value =
            serde_json::from_reader(std::fs::File::open(&marker).unwrap()).unwrap();
        metadata["manifest"] = json!(local_file_name(&sibling_manifest).unwrap());
        std::fs::write(&marker, serde_json::to_vec(&metadata).unwrap()).unwrap();

        let error = cleanup_uploaded_marker(&marker).unwrap_err();
        assert!(error.to_string().contains("does not match its segment"));
        for path in [
            &data,
            &manifest,
            &success,
            &sibling_data,
            &sibling_manifest,
            &sibling_success,
            &marker,
        ] {
            assert!(path.exists(), "{} was removed", path.display());
        }
        std::fs::remove_dir_all(spool_dir).unwrap();
    }

    #[test]
    fn uploaded_cleanup_marker_is_removed_last() {
        let spool_dir =
            env::temp_dir().join(format!("monday-upload-cleanup-last-{}", now_ns().unwrap()));
        std::fs::create_dir_all(&spool_dir).unwrap();
        let data = spool_dir.join("part-1700000000000000000.jsonl.zst");
        let manifest = spool_dir.join("part-1700000000000000000.jsonl.zst.manifest.json");
        let success = spool_dir.join("part-1700000000000000000.jsonl.zst._SUCCESS");
        for path in [&data, &manifest, &success] {
            std::fs::write(path, b"artifact").unwrap();
        }
        let marker = write_uploaded_cleanup_marker(&data, &manifest, &success).unwrap();
        std::fs::remove_file(&success).unwrap();
        std::fs::create_dir(&success).unwrap();

        recover_uploaded_cleanups(&spool_dir).unwrap_err();
        assert!(marker.is_file());
        assert!(data.is_file());
        assert!(manifest.is_file());
        assert!(success.is_dir());

        std::fs::remove_dir(&success).unwrap();
        assert_eq!(recover_uploaded_cleanups(&spool_dir).unwrap(), 1);
        assert!(!marker.exists());
        std::fs::remove_dir_all(spool_dir).unwrap();
    }

    #[tokio::test]
    async fn upload_pending_recovers_cleanup_before_reading_manifests() {
        let spool_dir = env::temp_dir().join(format!(
            "monday-upload-cleanup-before-manifests-{}",
            now_ns().unwrap()
        ));
        std::fs::create_dir_all(&spool_dir).unwrap();
        let data = spool_dir.join("part-1700000000000000000.jsonl.zst");
        let manifest = spool_dir.join("part-1700000000000000000.jsonl.zst.manifest.json");
        let success = spool_dir.join("part-1700000000000000000.jsonl.zst._SUCCESS");
        for path in [&data, &manifest, &success] {
            std::fs::write(path, b"not valid manifest JSON").unwrap();
        }
        let marker = write_uploaded_cleanup_marker(&data, &manifest, &success).unwrap();
        let config = UploadConfig {
            spool_dir: spool_dir.clone(),
            oss_bucket: "unused".into(),
            oss_endpoint: "unused".into(),
            oss_region: "ap-northeast-1".into(),
            aliyun_profile: "unused".into(),
            oss_copy_timeout: Duration::from_secs(1),
        };

        let outcome = upload_pending(&config).await.unwrap();
        assert_eq!(outcome.uploaded, 0);
        assert_eq!(outcome.pending_batches, 0);
        assert!(!marker.exists());
        assert!(files_with_suffix(&spool_dir, ".manifest.json")
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(spool_dir).unwrap();
    }

    #[tokio::test]
    async fn upload_only_rejects_a_residual_cleanup_marker() {
        let spool_dir = env::temp_dir().join(format!(
            "monday-upload-cleanup-residual-{}",
            now_ns().unwrap()
        ));
        std::fs::create_dir_all(&spool_dir).unwrap();
        let marker = spool_dir.join(format!(
            "part-1700000000000000000.jsonl.zst.manifest.json{UPLOADED_CLEANUP_SUFFIX}"
        ));
        std::fs::write(&marker, b"{}\n").unwrap();
        let config = UploadConfig {
            spool_dir: spool_dir.clone(),
            oss_bucket: "unused".into(),
            oss_endpoint: "unused".into(),
            oss_region: "ap-northeast-1".into(),
            aliyun_profile: "unused".into(),
            oss_copy_timeout: Duration::from_secs(1),
        };

        let error = upload_only(&config).await.unwrap_err();
        assert!(error
            .to_string()
            .contains("invalid uploaded cleanup marker schema"));
        assert!(marker.is_file());
        std::fs::remove_dir_all(spool_dir).unwrap();
    }

    struct UploadTestDir {
        _temp: tempfile::TempDir,
        spool: PathBuf,
        bucket: PathBuf,
    }

    impl UploadTestDir {
        fn new() -> Self {
            let temp = tempfile::Builder::new()
                .prefix("monday-lob-upload-test-")
                .tempdir()
                .unwrap();
            let root = std::fs::canonicalize(temp.path()).unwrap();
            let spool = root.join("spool");
            let bucket = root.join("bucket");
            std::fs::create_dir_all(&spool).unwrap();
            std::fs::create_dir_all(&bucket).unwrap();
            Self {
                _temp: temp,
                spool,
                bucket,
            }
        }

        fn config(&self) -> UploadConfig {
            UploadConfig {
                spool_dir: self.spool.clone(),
                oss_bucket: "test-bucket".into(),
                oss_endpoint: "unused".into(),
                oss_region: "ap-northeast-1".into(),
                aliyun_profile: "unused".into(),
                oss_copy_timeout: Duration::from_secs(5),
            }
        }

        fn write_segment(&self, id: &str, data_bytes: &[u8]) -> SegmentFixture {
            let data = self.spool.join(format!("part-{id}.jsonl.zst"));
            std::fs::write(&data, data_bytes).unwrap();
            let digest = sha256_file(&data).unwrap();
            let manifest = self.spool.join(format!("part-{id}.jsonl.zst.manifest.json"));
            std::fs::write(
                &manifest,
                serde_json::to_vec(&json!({
                    "file": format!("part-{id}.jsonl.zst"),
                    "sha256": digest,
                    "market": "spot",
                    "dataset": "spot_all",
                    "shard_id": "all",
                    "date": "2026-08-10",
                    "hour": "05",
                }))
                .unwrap(),
            )
            .unwrap();
            SegmentFixture {
                data,
                manifest,
                success: self.spool.join(format!("part-{id}.jsonl.zst._SUCCESS")),
                digest,
                prefix: "lake/raw/venue=binance/market=spot/dataset=spot_all/shard=all/date=2026-08-10/hour=05".to_owned(),
            }
        }
    }

    struct SegmentFixture {
        data: PathBuf,
        manifest: PathBuf,
        success: PathBuf,
        digest: String,
        prefix: String,
    }

    impl SegmentFixture {
        fn remote(&self, bucket: &Path, name: &str) -> PathBuf {
            bucket.join(&self.prefix).join(name)
        }

        fn seed_remote(&self, bucket: &Path, data_bytes: &[u8]) {
            let manifest_bytes = std::fs::read(&self.manifest).unwrap();
            for (name, bytes) in [
                (
                    local_file_name(&self.data).unwrap().to_owned(),
                    data_bytes.to_vec(),
                ),
                (
                    local_file_name(&self.manifest).unwrap().to_owned(),
                    manifest_bytes,
                ),
                (
                    format!("{}._SUCCESS", local_file_name(&self.data).unwrap()),
                    format!("{}\n", self.digest).into_bytes(),
                ),
            ] {
                let remote = self.remote(bucket, &name);
                std::fs::create_dir_all(remote.parent().unwrap()).unwrap();
                std::fs::write(remote, bytes).unwrap();
            }
        }

        fn assert_local_retained(&self) {
            for path in [&self.data, &self.manifest, &self.success] {
                assert!(path.is_file(), "{} was removed", path.display());
            }
        }

        fn assert_local_removed(&self) {
            for path in [&self.data, &self.manifest, &self.success] {
                assert!(!path.exists(), "{} was not cleaned", path.display());
            }
        }
    }

    #[derive(Default)]
    struct FakeOss {
        uploads: usize,
        corrupt_segment: Option<String>,
    }

    impl FakeOss {
        fn run(
            &mut self,
            bucket_root: &Path,
            command: &mut Command,
            _timeout: Duration,
        ) -> anyhow::Result<ExitStatus> {
            use std::os::unix::process::ExitStatusExt;
            let args: Vec<String> = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            assert_eq!(command.get_program(), "aliyun");
            assert_eq!(args[0], "ossutil");
            assert_eq!(args[1], "cp");
            let source = &args[2];
            let destination = &args[3];
            let ignore_existing = args.iter().any(|arg| arg == "--ignore-existing");
            assert!(!args.iter().any(|arg| arg == "--force"));
            if let Some(key) = source.strip_prefix("oss://test-bucket/") {
                let remote = bucket_root.join(key);
                if !remote.is_file() {
                    return Ok(ExitStatus::from_raw(1));
                }
                std::fs::copy(&remote, destination)?;
            } else {
                self.uploads += 1;
                let key = destination
                    .strip_prefix("oss://test-bucket/")
                    .expect("upload destination is an OSS object");
                let remote = bucket_root.join(key);
                if remote.exists() && ignore_existing {
                    return Ok(ExitStatus::from_raw(0));
                }
                std::fs::create_dir_all(remote.parent().expect("object has a parent"))?;
                let mut bytes = std::fs::read(source)?;
                if source.ends_with(".jsonl.zst")
                    && self
                        .corrupt_segment
                        .as_deref()
                        .is_some_and(|id| source.contains(id))
                {
                    bytes.push(b'!');
                }
                std::fs::write(&remote, bytes)?;
            }
            Ok(ExitStatus::from_raw(0))
        }
    }

    #[test]
    fn verified_readback_removes_the_local_triplet_and_returns_a_receipt() {
        let dirs = UploadTestDir::new();
        let fixture = dirs.write_segment("1700000000000000000", b"segment-bytes");
        let manifest_sha256 = sha256_file(&fixture.manifest).unwrap();
        let mut fake = FakeOss::default();

        let segment = upload_one_with(
            &dirs.config(),
            &fixture.manifest,
            false,
            &mut |command, timeout| fake.run(&dirs.bucket, command, timeout),
        )
        .unwrap();

        assert!(!segment.retried);
        assert_eq!(fake.uploads, 3);
        fixture.assert_local_removed();
        assert!(files_with_suffix(&dirs.spool, UPLOADED_CLEANUP_SUFFIX)
            .unwrap()
            .is_empty());
        for name in [
            "part-1700000000000000000.jsonl.zst",
            "part-1700000000000000000.jsonl.zst.manifest.json",
            "part-1700000000000000000.jsonl.zst._SUCCESS",
        ] {
            assert!(fixture.remote(&dirs.bucket, name).is_file());
        }
        assert_eq!(
            segment.object,
            format!(
                "oss://test-bucket/{}/part-1700000000000000000.jsonl.zst",
                fixture.prefix
            )
        );
        assert_eq!(segment.object_prefix, fixture.prefix);
        assert_eq!(segment.data_sha256, fixture.digest);
        assert_eq!(segment.manifest_sha256, manifest_sha256);
        assert_eq!(segment.data_bytes, b"segment-bytes".len() as u64);
    }

    #[test]
    fn verified_readback_can_be_retained_until_a_later_drain() {
        let dirs = UploadTestDir::new();
        let fixture = dirs.write_segment("1700000000000000000", b"segment-bytes");
        let mut fake = FakeOss::default();

        let uploaded = upload_one_with(
            &dirs.config(),
            &fixture.manifest,
            true,
            &mut |command, timeout| fake.run(&dirs.bucket, command, timeout),
        )
        .unwrap();

        assert!(!uploaded.retried);
        assert_eq!(fake.uploads, 3);
        fixture.assert_local_retained();
        assert!(files_with_suffix(&dirs.spool, UPLOADED_CLEANUP_SUFFIX)
            .unwrap()
            .is_empty());

        let drained = upload_one_with(
            &dirs.config(),
            &fixture.manifest,
            false,
            &mut |command, timeout| fake.run(&dirs.bucket, command, timeout),
        )
        .unwrap();

        assert!(drained.retried);
        assert_eq!(fake.uploads, 3);
        fixture.assert_local_removed();
        assert!(files_with_suffix(&dirs.spool, UPLOADED_CLEANUP_SUFFIX)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn corrupted_readback_retains_the_local_triplet() {
        let dirs = UploadTestDir::new();
        let fixture = dirs.write_segment("1700000000000000000", b"segment-bytes");
        let mut fake = FakeOss {
            uploads: 0,
            corrupt_segment: Some("1700000000000000000".into()),
        };

        let error = upload_one_with(
            &dirs.config(),
            &fixture.manifest,
            false,
            &mut |command, timeout| fake.run(&dirs.bucket, command, timeout),
        )
        .unwrap_err();

        assert!(error.to_string().contains("readback verification"));
        fixture.assert_local_retained();
        assert!(files_with_suffix(&dirs.spool, UPLOADED_CLEANUP_SUFFIX)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn conflicting_remote_triplet_fails_closed_and_retains_the_local_triplet() {
        let dirs = UploadTestDir::new();
        let fixture = dirs.write_segment("1700000000000000000", b"segment-bytes");
        fixture.seed_remote(&dirs.bucket, b"different-remote-bytes");
        let mut fake = FakeOss::default();

        let error = upload_one_with(
            &dirs.config(),
            &fixture.manifest,
            false,
            &mut |command, timeout| fake.run(&dirs.bucket, command, timeout),
        )
        .unwrap_err();

        assert!(error.to_string().contains("conflicts"));
        assert_eq!(fake.uploads, 0);
        fixture.assert_local_retained();
        assert_eq!(
            std::fs::read(fixture.remote(&dirs.bucket, "part-1700000000000000000.jsonl.zst"))
                .unwrap(),
            b"different-remote-bytes"
        );
    }

    #[test]
    fn matching_remote_triplet_is_an_idempotent_retry() {
        let dirs = UploadTestDir::new();
        let fixture = dirs.write_segment("1700000000000000000", b"segment-bytes");
        fixture.seed_remote(&dirs.bucket, b"segment-bytes");
        let mut fake = FakeOss::default();

        let segment = upload_one_with(
            &dirs.config(),
            &fixture.manifest,
            false,
            &mut |command, timeout| fake.run(&dirs.bucket, command, timeout),
        )
        .unwrap();

        assert!(segment.retried);
        assert_eq!(fake.uploads, 0);
        fixture.assert_local_removed();
    }

    #[test]
    fn upload_pending_reports_failures_per_segment_and_keeps_uploading() {
        let dirs = UploadTestDir::new();
        let good = dirs.write_segment("1700000000000000000", b"segment-bytes");
        let bad = dirs.write_segment("1700000000000000001", b"corrupted-bytes");
        let config = dirs.config();
        let bucket = dirs.bucket.clone();
        let mut fake = FakeOss {
            uploads: 0,
            corrupt_segment: Some("1700000000000000001".into()),
        };

        let outcome = upload_pending_blocking_with(&config, false, &mut |command, timeout| {
            fake.run(&bucket, command, timeout)
        })
        .unwrap();

        assert_eq!(outcome.uploaded, 1);
        assert_eq!(outcome.retried, 0);
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(
            outcome.failures[0]["batch"],
            json!("part-1700000000000000001.jsonl.zst.manifest.json")
        );
        assert_eq!(outcome.pending_batches, 1);
        let receipt = outcome.last_uploaded.expect("one segment uploaded");
        assert!(!receipt.retried);
        good.assert_local_removed();
        bad.assert_local_retained();
    }

    #[test]
    fn upload_status_records_the_upload_receipt() {
        let dirs = UploadTestDir::new();
        let outcome = LobUploadOutcome {
            archive_segments: Vec::new(),
            uploaded: 1,
            retried: 0,
            pending_batches: 2,
            last_uploaded: Some(UploadedSegment {
                archive: None,
                retried: false,
                object: "oss://test-bucket/lake/raw/part-1.jsonl.zst".into(),
                object_prefix: "lake/raw".into(),
                data_sha256: "a".repeat(64),
                manifest_sha256: "b".repeat(64),
                data_bytes: 42,
            }),
            failures: Vec::new(),
        };
        let mut status = UploadStatus::default();
        apply_upload_outcome(&mut status, &outcome);
        write_upload_status(&dirs.spool, &status).unwrap();

        let persisted: Value =
            serde_json::from_slice(&std::fs::read(dirs.spool.join("upload-status.json")).unwrap())
                .unwrap();
        assert!(persisted["updated_at"].is_string());
        assert_eq!(persisted["pending_batches"], 2);
        assert_eq!(persisted["uploaded_batches"], 1);
        assert_eq!(persisted["retried_batches"], 0);
        assert_eq!(persisted["failed_batches"], json!([]));
        assert_eq!(persisted["failure_count"], 0);
        assert_eq!(persisted["discovery_failed"], false);
        assert!(persisted["last_error"].is_null());
        assert!(persisted["last_error_at"].is_null());
        chrono::DateTime::parse_from_rfc3339(persisted["last_success_at"].as_str().unwrap())
            .expect("last_success_at must be RFC3339");
        assert_eq!(
            persisted["last_uploaded_object"],
            "oss://test-bucket/lake/raw/part-1.jsonl.zst"
        );
        let triplet = &persisted["last_uploaded_triplet"];
        assert_eq!(triplet["object_prefix"], "lake/raw");
        assert_eq!(triplet["data_sha256"], "a".repeat(64));
        assert_eq!(triplet["manifest_sha256"], "b".repeat(64));
        assert_eq!(triplet["success_sha256"], "a".repeat(64));
        assert_eq!(triplet["data_bytes"], 42);
        chrono::DateTime::parse_from_rfc3339(triplet["uploaded_at"].as_str().unwrap())
            .expect("receipt uploaded_at must be RFC3339");
    }

    #[test]
    fn upload_status_records_failures_and_keeps_the_backlog_visible() {
        let dirs = UploadTestDir::new();
        let mut status = UploadStatus {
            failure_count: 3,
            ..UploadStatus::default()
        };
        let outcome = LobUploadOutcome {
            archive_segments: Vec::new(),
            uploaded: 0,
            retried: 0,
            pending_batches: 1,
            last_uploaded: None,
            failures: vec![json!({"batch": "part-1.jsonl.zst.manifest.json", "error": "oss down"})],
        };
        apply_upload_outcome(&mut status, &outcome);
        write_upload_status(&dirs.spool, &status).unwrap();

        let persisted: Value =
            serde_json::from_slice(&std::fs::read(dirs.spool.join("upload-status.json")).unwrap())
                .unwrap();
        assert_eq!(persisted["pending_batches"], 1);
        assert_eq!(persisted["failure_count"], 4);
        assert_eq!(persisted["failed_batches"][0]["error"], "oss down");
        assert_eq!(persisted["last_error"], "oss down");
        assert!(persisted["last_error_at"].is_string());
        assert!(persisted["last_success_at"].is_null());
        assert!(persisted["last_uploaded_triplet"].is_null());
    }

    #[test]
    fn upload_status_records_a_discovery_failure() {
        let dirs = UploadTestDir::new();
        let mut status = UploadStatus::default();
        apply_upload_failure(&mut status, &anyhow::anyhow!("spool scan failed"));
        write_upload_status(&dirs.spool, &status).unwrap();

        let persisted: Value =
            serde_json::from_slice(&std::fs::read(dirs.spool.join("upload-status.json")).unwrap())
                .unwrap();
        assert_eq!(persisted["discovery_failed"], true);
        assert!(persisted["pending_batches"].is_null());
        assert_eq!(persisted["last_error"], "spool scan failed");
        assert_eq!(persisted["failure_count"], 1);
    }

    fn test_config(rest_base: String) -> Config {
        Config {
            dynamic_symbols: false,
            market: Market::Spot,
            dataset: "spot_all".into(),
            shard_id: "all".into(),
            symbols: vec!["BTCUSDT".into()],
            security_token_symbols: vec![],
            excluded_symbols: Arc::new(RwLock::new(BTreeSet::new())),
            ws_shard_size: 100,
            usdm_book_ticker_shard_size: 20,
            snapshot_limit: 100,
            snapshot_requests_per_second: 15.0,
            snapshot_producers: 8,
            segment_seconds: 3600,
            spool_dir: env::temp_dir(),
            max_buffered_diffs: 100,
            max_pending_diffs: 100,
            stall_timeout: Duration::from_secs(60),
            sync_timeout: Duration::from_secs(120),
            snapshot_retry_attempts: 3,
            rest_base,
            oss_bucket: "bucket".into(),
            oss_endpoint: "endpoint".into(),
            oss_region: "region".into(),
            aliyun_profile: "profile".into(),
            zstd_timeout: Duration::from_secs(30),
            oss_copy_timeout: Duration::from_secs(30),
        }
    }

    #[test]
    fn dynamic_catalog_generation_preserves_fixed_scopes_and_recovers_relisted_symbols() {
        let mut config = test_config("http://unused".into());
        let catalog = SymbolCatalog {symbols: vec!["BTCUSDT".into(),"ETHUSDT".into()],
            security_token_symbols: vec![], excluded_symbols: vec![]};
        assert!(!config.catalog_changed(&catalog)); // fixed contracts never roll on a catalog tick
        config.dynamic_symbols = true;
        assert!(config.catalog_changed(&catalog));
        let updated = config.with_catalog(catalog.clone()).unwrap();
        assert!(!updated.catalog_changed(&catalog));
        assert_eq!(config.symbols, ["BTCUSDT"]); // old generation remains immutable
        updated.excluded_symbols.write().unwrap().insert("ETHUSDT".into());
        assert!(updated.catalog_changed(&catalog));
        assert!(!config.is_excluded("ETHUSDT"));
        let refreshed = updated.with_catalog(catalog).unwrap();
        assert!(!refreshed.is_excluded("ETHUSDT"));
        assert!(refreshed.with_catalog(SymbolCatalog {symbols:vec![],security_token_symbols:vec![],excluded_symbols:vec![]}).is_err());
    }

    #[test]
    fn snapshot_producer_symbols_shards_round_robin_without_empty_shards() {
        let mut config = test_config("http://unused".into());
        config.symbols = vec![
            "AUSDT".into(),
            "BUSDT".into(),
            "CUSDT".into(),
            "DUSDT".into(),
            "EUSDT".into(),
        ];
        config.snapshot_producers = 2;
        let shards = config.snapshot_producer_symbols();
        assert_eq!(shards.len(), 2);
        assert_eq!(
            shards[0],
            vec!["AUSDT".to_owned(), "CUSDT".to_owned(), "EUSDT".to_owned()]
        );
        assert_eq!(shards[1], vec!["BUSDT".to_owned(), "DUSDT".to_owned()]);
        assert_eq!(
            shards.iter().flatten().count(),
            5,
            "every active symbol is assigned to exactly one producer"
        );
    }

    #[test]
    fn snapshot_producer_symbols_caps_producers_at_symbol_count() {
        let mut config = test_config("http://unused".into());
        config.symbols = vec!["BTCUSDT".into()];
        config.snapshot_producers = 8;
        let shards = config.snapshot_producer_symbols();
        assert_eq!(shards.len(), 1);
        assert_eq!(shards[0], vec!["BTCUSDT".to_owned()]);
    }

    #[test]
    fn resync_timeout_waits_for_initial_snapshot_producers() {
        assert!(!snapshot_initialization_complete(0, 2));
        assert!(!snapshot_initialization_complete(1, 2));
        assert!(snapshot_initialization_complete(2, 2));
    }

    // Regression guard for the all-or-nothing snapshot bootstrap gate. A
    // segment that closes before every declared symbol has synced must not be
    // certified: it yields has_replay_safe_checkpoint=false, zero snapshot
    // coverage, and the strict artifact verifier rejects it. This pins the
    // production failure (a single sequential REST producer that could not
    // sync 1377 symbols inside a short segment) so it is caught in `cargo
    // test` instead of a 37-minute CI + install + soak.
    #[test]
    fn partially_synced_segment_is_replay_unsafe_and_zero_covered() {
        assert!(Command::new("zstd")
            .arg("--version")
            .output()
            .expect("zstd is required for segment lifecycle tests")
            .status
            .success());
        let root = tempfile::Builder::new()
            .prefix("monday-partially-synced-segment-")
            .tempdir()
            .unwrap();
        // macOS tempdirs live under a symlinked prefix; canonicalize so the
        // triplet path check accepts the spool directory.
        let spool_dir = std::fs::canonicalize(root.path()).unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = spool_dir;
        config.symbols = vec!["BTCUSDT".into(), "ETHUSDT".into()];

        let mut budget = PendingBudget::new(2);
        let mut states = HashMap::new();
        // BTCUSDT reaches a synced, bridged order book.
        let mut btc = OrderBookState::new("BTCUSDT", Market::Spot);
        btc.install_snapshot(
            &json!({
                "lastUpdateId": 100,
                "bids": [["100", "1"]],
                "asks": [["102", "1"]]
            }),
            &mut budget,
        )
        .unwrap();
        btc.apply_diff(
            &DepthDiff {
                symbol: "BTCUSDT".into(),
                first_update_id: 101,
                final_update_id: 101,
                previous_update_id: None,
                bids: vec![["100".into(), "2".into()]],
                asks: vec![],
            },
            &mut budget,
        )
        .unwrap();
        states.insert("BTCUSDT".to_owned(), btc);
        // ETHUSDT is discovered but never receives a snapshot, so its order
        // book remains unsynced when the segment closes.
        states.insert("ETHUSDT".to_owned(), OrderBookState::new("ETHUSDT", Market::Spot));

        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        archive_first_btc_aggregate_trade(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            &mut process_state,
        );
        let artifacts = close_segment(
            segment,
            &config,
            &states,
            "session-1",
            "test",
            &process_state,
        )
        .unwrap()
        .unwrap();
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(&artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["has_replay_safe_checkpoint"], false);
        assert_eq!(manifest["snapshot_ready_count"], 0);
        assert_eq!(manifest["bridged_count"], 0);
        assert_eq!(manifest["lob_continuity"]["declared_symbol_count"], 2);
        assert_eq!(manifest["lob_continuity"]["covered_symbol_count"], 0);
        assert_eq!(
            manifest["lob_continuity"]["missing_symbols"],
            json!(["BTCUSDT", "ETHUSDT"])
        );

        // The strict artifact verifier must reject the uncovered segment.
        let manifest_sha256 = sha256_file(&artifacts.manifest).unwrap();
        write_success_marker(&artifacts.data, &artifacts.sha256).unwrap();
        let trust =
            BinanceMarketTapeTrustAnchor::from_lower_hex(&artifacts.sha256, &manifest_sha256)
                .unwrap();
        let triplet = BinanceMarketTapeTriplet {
            data: artifacts.data.clone(),
            manifest: artifacts.manifest.clone(),
            success: artifacts.success.clone(),
        };
        let sealed = seal_binance_market_tape_triplet(&triplet, &trust).unwrap();
        let error = verify_binance_market_tape_for_strict_gate(vec![sealed])
            .expect_err("a partially-synced segment must fail the strict verifier");
        assert!(
            error.to_string().contains("missing a replay-safe checkpoint"),
            "{error}"
        );
    }

    fn archive_first_btc_aggregate_trade(
        config: &Config,
        segment: &mut Segment,
        states: &mut HashMap<String, OrderBookState>,
        budget: &mut PendingBudget,
        process_state: &mut ProcessState,
    ) -> ProcessAction {
        archive_btc_aggregate_trade(config, segment, states, budget, process_state, 9)
    }

    fn archive_btc_aggregate_trade(
        config: &Config,
        segment: &mut Segment,
        states: &mut HashMap<String, OrderBookState>,
        budget: &mut PendingBudget,
        process_state: &mut ProcessState,
        aggregate_trade_id: u64,
    ) -> ProcessAction {
        let received_at_ns = now_ns().unwrap();
        let event_time_ms = received_at_ns / 1_000_000 - 1;
        let event = event_from_frame(
            json!({
                "stream": "btcusdt@aggTrade",
                "data": {"e":"aggTrade","E":event_time_ms,"s":"BTCUSDT","a":aggregate_trade_id,"f":aggregate_trade_id,"l":aggregate_trade_id,"p":"101","q":"0.2","T":event_time_ms,"m":true}
            }),
            received_at_ns,
        )
        .unwrap();
        process_event(
            config,
            segment,
            states,
            budget,
            "session-1",
            event,
            process_state,
        )
        .unwrap()
    }

    fn trusted_process_state(symbols: &[String]) -> ProcessState {
        let mut state = ProcessState::new(true);
        state.stream_coverage_shards = vec![symbols
            .iter()
            .flat_map(|symbol| {
                let symbol = symbol.to_ascii_lowercase();
                [
                    format!("{symbol}@depth@100ms"),
                    format!("{symbol}@aggTrade"),
                    format!("{symbol}@trade"),
                    format!("{symbol}@bookTicker"),
                ]
            })
            .collect()];
        state
    }

    #[test]
    fn market_tape_v2_subscribes_research_streams_as_separate_shards_per_market() {
        let spot = test_config("http://unused".into()).stream_shards();
        assert_eq!(spot.len(), 4);
        for (stream, url_prefix) in [
            ("btcusdt@depth@100ms", "wss://data-stream.binance.vision/stream"),
            ("btcusdt@aggTrade", "wss://data-stream.binance.vision/stream"),
            ("btcusdt@trade", "wss://data-stream.binance.vision/stream"),
            ("btcusdt@bookTicker", "wss://data-stream.binance.vision/stream"),
        ] {
            assert!(spot.iter().any(|shard| {
                shard.url.starts_with(url_prefix)
                    && shard.streams.contains(stream)
                    && shard.streams.len() == 1
            }), "spot shard for {stream}");
        }

        let mut usdm_config = test_config("http://unused".into());
        usdm_config.market = Market::Usdm;
        usdm_config.dataset = "usdm_perpetual_top100_lob".into();
        usdm_config.symbols = (0..100).map(|index| format!("S{index:03}USDT")).collect();
        usdm_config.ws_shard_size = 25;
        let usdm = usdm_config.stream_shards();
        assert_eq!(usdm.len(), 4);
        assert!(usdm.iter().all(|shard| shard
            .url
            .starts_with("wss://fstream.binance.com/public/stream")));
        assert_eq!(
            usdm.iter().map(|shard| shard.streams.len()).sum::<usize>(),
            100
        );
        assert_eq!(
            usdm.iter()
                .map(|shard| shard.streams.len())
                .collect::<Vec<_>>(),
            [25, 25, 25, 25]
        );
        assert!(usdm.iter().all(|shard| {
            shard
                .streams
                .iter()
                .all(|stream| stream.ends_with("@depth@100ms"))
        }));
        assert!(!usdm.iter().any(|shard| {
            shard.streams.iter().any(|stream| {
                stream.ends_with("@aggTrade")
                    || stream.ends_with("@trade")
                    || stream.ends_with("@bookTicker")
                    || stream.ends_with("@forceOrder")
            })
        }));
        let mut legacy_config = test_config("http://unused".into());
        legacy_config.market = Market::Usdm;
        legacy_config.dataset = "usdm_perpetual_all".into();
        let legacy = legacy_config.stream_shards();
        assert_eq!(legacy.len(), 5);
        assert_eq!(
            legacy_config.stream_types(),
            ["depth@100ms", "aggTrade", "trade", "bookTicker", "forceOrder"]
        );
        // Liquidation orders are USD-M only in the legacy/full-tape contract;
        // the LOB-first USD-M dataset deliberately does not subscribe them.
        assert!(spot
            .iter()
            .all(|shard| !shard.streams.contains("btcusdt@forceOrder")));
        assert_eq!(
            test_config("http://unused".into()).stream_types(),
            ["depth@100ms", "aggTrade", "trade", "bookTicker"]
        );
        assert_eq!(
            usdm_config.stream_types(),
            ["depth@100ms"]
        );
    }

    #[test]
    fn combined_usdm_dataset_subscribes_depth_and_aggregate_trades_only() {
        let mut config = test_config("http://unused".into());
        config.market = Market::Usdm;
        config.dataset = USDM_TOP100_LOB_TRADE_DATASET.into();
        config.symbols = (0..100).map(|index| format!("S{index:03}USDT")).collect();
        config.ws_shard_size = 25;

        assert_eq!(config.stream_types(), ["depth@100ms", "aggTrade"]);
        let shards = config.stream_shards();
        assert_eq!(shards.len(), 8);
        assert_eq!(
            shards.iter().map(|shard| shard.streams.len()).sum::<usize>(),
            200
        );
        assert_eq!(
            shards
                .iter()
                .filter(|shard| shard
                    .streams
                    .iter()
                    .all(|stream| stream.ends_with("@depth@100ms")))
                .count(),
            4
        );
        assert_eq!(
            shards
                .iter()
                .filter(|shard| shard
                    .streams
                    .iter()
                    .all(|stream| stream.ends_with("@aggTrade")))
                .count(),
            4
        );
        assert!(shards.iter().all(|shard| shard.streams.iter().all(|stream| {
            stream.ends_with("@depth@100ms") || stream.ends_with("@aggTrade")
        })));
    }

    #[test]
    fn combined_usdm_dataset_requires_a_unique_frozen_top100_catalog() {
        let symbols = (0..100)
            .map(|index| format!("S{index:03}USDT"))
            .collect::<Vec<_>>();
        validate_dataset_contract(Market::Usdm, USDM_TOP100_LOB_TRADE_DATASET, &symbols)
            .unwrap();
        assert!(validate_dataset_contract(
            Market::Spot,
            USDM_TOP100_LOB_TRADE_DATASET,
            &symbols
        )
        .is_err());
        assert!(validate_dataset_contract(
            Market::Usdm,
            USDM_TOP100_LOB_TRADE_DATASET,
            &symbols[..99]
        )
        .is_err());
        let mut duplicate = symbols;
        duplicate[99] = duplicate[0].clone();
        assert!(validate_dataset_contract(
            Market::Usdm,
            USDM_TOP100_LOB_TRADE_DATASET,
            &duplicate
        )
        .is_err());
    }

    #[test]
    fn usdm_lob_segment_can_seed_without_aggregate_trades() {
        let root = tempfile::Builder::new()
            .prefix("monday-usdm-lob-seed-test-")
            .tempdir()
            .unwrap();
        let mut config = test_config("http://unused".into());
        config.market = Market::Usdm;
        config.dataset = "usdm_perpetual_top100_lob".into();
        config.spool_dir = root.path().to_path_buf();
        let mut state = OrderBookState::new("BTCUSDT", Market::Usdm);
        let mut budget = PendingBudget::new(1);
        state.verify_stream_coverage();
        state
            .install_snapshot(&json!({
                "lastUpdateId": 100,
                "bids": [["100", "1"]],
                "asks": [["101", "1"]]
            }), &mut budget)
            .unwrap();
        state
            .apply_diff(
                &DepthDiff {
                    symbol: "BTCUSDT".into(),
                    first_update_id: 101,
                    final_update_id: 101,
                    previous_update_id: Some(100),
                    bids: vec![["100".into(), "2".into()]],
                    asks: vec![],
                },
                &mut budget,
            )
            .unwrap();
        let states = HashMap::from([(String::from("BTCUSDT"), state)]);
        let segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        assert!(replay_seed_ready(
            &segment,
            &states,
            &ProcessState::new(true)
        ));
    }

    #[test]
    fn high_rate_shard_classification_scales_reconnect_proof_budget() {
        let low_rate = StreamShard {
            url: String::new(),
            streams: BTreeSet::from([
                "btcusdt@depth@100ms".to_owned(),
                "ethusdt@depth@100ms".to_owned(),
            ]),
        };
        assert!(!low_rate.is_high_rate());
        assert_eq!(
            low_rate.reconnect_proof_buffer_budget(),
            MAX_RECONNECT_PROOF_BUFFERED_EVENTS
        );
        for stream in ["btcusdt@trade", "btcusdt@bookTicker"] {
            let shard = StreamShard {
                url: String::new(),
                streams: BTreeSet::from([stream.to_owned()]),
            };
            assert!(shard.is_high_rate(), "{stream}");
            assert_eq!(
                shard.reconnect_proof_buffer_budget(),
                MAX_RECONNECT_PROOF_BUFFERED_HIGH_RATE_EVENTS
            );
        }
        // aggTrade and forceOrder stay in the low-rate class: aggregate trades
        // are one message per aggregate and liquidations are sparse.
        for stream in ["btcusdt@aggTrade", "btcusdt@forceOrder"] {
            let shard = StreamShard {
                url: String::new(),
                streams: BTreeSet::from([stream.to_owned()]),
            };
            assert!(!shard.is_high_rate(), "{stream}");
        }
    }

    #[test]
    fn stream_shard_stall_timeout_keeps_sparse_streams_alive() {
        let configured = Duration::from_secs(60);
        let depth_shard = StreamShard {
            url: String::new(),
            streams: BTreeSet::from(["btcusdt@depth@100ms".to_owned()]),
        };
        assert_eq!(depth_shard.stall_timeout(configured), configured);

        for stream in [
            "btcusdt@aggTrade",
            "btcusdt@trade",
            "btcusdt@bookTicker",
            "btcusdt@forceOrder",
        ] {
            let shard = StreamShard {
                url: String::new(),
                streams: BTreeSet::from([stream.to_owned()]),
            };
            assert_eq!(shard.stall_timeout(configured), SPARSE_STREAM_STALL_TIMEOUT);
        }

        let already_loose = Duration::from_secs(420);
        let trade_shard = StreamShard {
            url: String::new(),
            streams: BTreeSet::from(["btcusdt@trade".to_owned()]),
        };
        assert_eq!(trade_shard.stall_timeout(already_loose), already_loose);
    }

    #[test]
    fn subscription_listing_requires_exact_stream_set() {
        let expected = BTreeSet::from([
            "bnsollsol@aggTrade".to_owned(),
            "bnsollsol@depth@100ms".to_owned(),
        ]);
        let exact = json!({
            "id":SUBSCRIPTION_PROOF_ID,
            "result":["bnsollsol@depth@100ms","bnsollsol@aggTrade"]
        });
        validate_subscription_listing(&exact, &expected).unwrap();

        let missing = json!({
            "id":SUBSCRIPTION_PROOF_ID,
            "result":["bnsollsol@aggTrade"]
        });
        assert!(validate_subscription_listing(&missing, &expected)
            .unwrap_err()
            .to_string()
            .contains("subscription coverage mismatch"));

        let extra = json!({
            "id":SUBSCRIPTION_PROOF_ID,
            "result":[
                "bnsollsol@depth@100ms",
                "bnsollsol@aggTrade",
                "btcusdt@depth@100ms"
            ]
        });
        assert!(validate_subscription_listing(&extra, &expected).is_err());
        let string_id = json!({
            "id":"1",
            "result":["bnsollsol@depth@100ms","bnsollsol@aggTrade"]
        });
        assert!(validate_subscription_listing(&string_id, &expected).is_err());
    }

    #[tokio::test]
    async fn subscription_proof_uses_one_absolute_deadline() {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
        receive_before_subscription_proof_deadline(
            deadline,
            tokio::time::sleep(Duration::from_millis(60)),
        )
        .await
        .unwrap();

        let error = receive_before_subscription_proof_deadline(
            deadline,
            tokio::time::sleep(Duration::from_millis(60)),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("subscription proof timed out"));
    }

    #[tokio::test]
    async fn expired_subscription_deadline_wins_over_a_ready_market_frame() {
        let error = receive_before_subscription_proof_deadline(
            tokio::time::Instant::now(),
            std::future::ready(()),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("subscription proof timed out"));
    }

    #[tokio::test]
    async fn subscription_proof_deadline_bounds_a_full_archive_queue() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let event_time_ms = now_ns().unwrap() / 1_000_000;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let request = websocket.next().await.unwrap().unwrap();
            assert!(request
                .to_text()
                .unwrap()
                .contains("LIST_SUBSCRIPTIONS"));
            websocket
                .send(Message::Text(
                    json!({
                        "stream":"btcusdt@aggTrade",
                        "data":{"e":"aggTrade","E":event_time_ms,"s":"BTCUSDT","a":1,"f":1,"l":1,"p":"100","q":"1","T":event_time_ms,"m":false}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            let _ = websocket.next().await;
        });
        let (sender, _receiver) = mpsc::channel(1);
        sender.send(Event::InitialSnapshotsComplete).await.unwrap();
        let (stream_connected, _) = broadcast::channel(1);
        let (_shutdown_sender, shutdown) = watch::channel(false);
        let (_pause_tx, pause_rx) = watch::channel(0_u64);
        let (_resume_tx, resume_rx) = watch::channel(0_u64);
        let shard = StreamShard {
            url: format!("ws://{address}"),
            streams: BTreeSet::from(["btcusdt@aggTrade".to_owned()]),
        };

        let error = tokio::time::timeout(
            Duration::from_millis(250),
            receive_url(ReceiveUrlParams {
                market: Market::Spot,
                shard,
                sender,
                stream_connected,
                shutdown,
                timeouts: StreamTimeouts {
                    stall_timeout: Duration::from_secs(1),
                    reconnect_frame_timeout: Duration::from_secs(1),
                    subscription_proof_timeout: Duration::from_millis(50),
                },
                watchdog: ProcessWatchdog::new_state(),
                producer_id: 0,
                rotation_pause: pause_rx,
                rotation_resume: resume_rx,
            }),
        )
        .await
        .expect("full archive queue bypassed subscription proof deadline")
        .unwrap_err();

        assert!(error.to_string().contains("subscription proof timed out"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn stale_spot_raw_trade_preserves_queued_prefix_for_teardown() {
        // Exercise both decoder call sites: before LIST_SUBSCRIPTIONS proof
        // and after it. Keep the valid event queued until the producer fails.
        for awaiting_proof in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let mut config = test_config("http://unused".into());
            config.spool_dir = root.path().to_owned();
            let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let request = websocket.next().await.unwrap().unwrap();
                assert!(request.to_text().unwrap().contains("LIST_SUBSCRIPTIONS"));
                if !awaiting_proof {
                    websocket
                        .send(Message::Text(
                            json!({"id":SUBSCRIPTION_PROOF_ID,"result":["btcusdt@trade"]})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                }
                let received_at_ns = now_ns().unwrap();
                let valid = raw_trade_frame(9, received_at_ns);
                let mut stale = raw_trade_frame(10, received_at_ns);
                stale["data"]["E"] = json!(received_at_ns / 1_000_000 - 31_000);
                stale["data"]["T"] = stale["data"]["E"].clone();
                for frame in [valid, stale] {
                    websocket
                        .send(Message::Text(frame.to_string().into()))
                        .await
                        .unwrap();
                }
            });
            let (sender, mut receiver) = mpsc::channel(4);
            let (stream_connected, _) = broadcast::channel(1);
            let (_shutdown_tx, shutdown) = watch::channel(false);
            let (_pause_tx, pause_rx) = watch::channel(0_u64);
            let (_resume_tx, resume_rx) = watch::channel(0_u64);
            let shard = StreamShard {
                url: format!("ws://{address}"),
                streams: BTreeSet::from(["btcusdt@trade".to_owned()]),
            };
            let error = tokio::time::timeout(
                Duration::from_secs(5),
                receive_url(ReceiveUrlParams {
                    market: Market::Spot,
                    shard,
                    sender,
                    stream_connected,
                    shutdown,
                    timeouts: StreamTimeouts {
                        stall_timeout: Duration::from_secs(1),
                        reconnect_frame_timeout: Duration::from_secs(1),
                        subscription_proof_timeout: Duration::from_secs(1),
                    },
                    watchdog: ProcessWatchdog::new_state(),
                    producer_id: 7,
                    rotation_pause: pause_rx,
                    rotation_resume: resume_rx,
                }),
            )
            .await
            .expect("stale Spot frame must terminate its producer promptly")
            .unwrap_err();
            server.await.unwrap();
            assert!(
                error.to_string().contains("source-to-receive delay"),
                "{error}"
            );
            assert!(error.to_string().contains("market=spot"), "{error}");
            assert!(error.to_string().contains("producer_id=7"), "{error}");

            // These are the real archive-only drain and close operations used
            // during session teardown; this is not a full-session liveness test.
            while let Ok(event) = receiver.try_recv() {
                assert!(matches!(event, Event::RawTrade { .. }));
                archive_only(&mut segment, "session-1", Market::Spot, event).unwrap();
            }
            let artifact = segment.close().unwrap().expect("valid prefix must survive");
            let manifest: Value =
                serde_json::from_reader(std::fs::File::open(&artifact.manifest).unwrap()).unwrap();
            assert_eq!(manifest["event_types"]["raw_trade"], 1);
            assert!(manifest["event_types"].get("stale_raw_trade").is_none());
            assert_eq!(manifest["has_replay_safe_checkpoint"], false);
            assert!(files_with_suffix(root.path(), ".jsonl.part")
                .unwrap()
                .is_empty());
        }
    }

    #[tokio::test]
    async fn stale_usdm_book_ticker_is_dropped_without_terminating_shard() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let received_at_ns = now_ns().unwrap();
        let stale_event_time_ms = received_at_ns / 1_000_000 - 31_000;
        let mut stale = book_ticker_frame(received_at_ns);
        stale["data"]["E"] = json!(stale_event_time_ms);
        stale["data"]["T"] = json!(stale_event_time_ms);
        let next_trade = raw_trade_frame(9, received_at_ns);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let request = websocket.next().await.unwrap().unwrap();
            assert!(request.to_text().unwrap().contains("LIST_SUBSCRIPTIONS"));
            websocket
                .send(Message::Text(
                    json!({
                        "id": SUBSCRIPTION_PROOF_ID,
                        "result": ["btcusdt@bookTicker", "btcusdt@trade"]
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            websocket
                .send(Message::Text(stale.to_string().into()))
                .await
                .unwrap();
            websocket
                .send(Message::Text(next_trade.to_string().into()))
                .await
                .unwrap();
        });
        let (sender, mut receiver) = mpsc::channel(4);
        let (stream_connected, _) = broadcast::channel(1);
        let (shutdown_tx, shutdown) = watch::channel(false);
        let (_pause_tx, pause_rx) = watch::channel(0_u64);
        let (_resume_tx, resume_rx) = watch::channel(0_u64);
        let shard = StreamShard {
            url: format!("ws://{address}"),
            streams: BTreeSet::from([
                "btcusdt@bookTicker".to_owned(),
                "btcusdt@trade".to_owned(),
            ]),
        };

        let task = tokio::spawn(receive_url(ReceiveUrlParams {
            market: Market::Usdm,
            shard,
            sender,
            stream_connected,
            shutdown,
            timeouts: StreamTimeouts {
                stall_timeout: Duration::from_secs(1),
                reconnect_frame_timeout: Duration::from_secs(1),
                subscription_proof_timeout: Duration::from_secs(1),
            },
            watchdog: ProcessWatchdog::new_state(),
            producer_id: 7,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
        }));
        let mut saw_stale = false;
        let mut saw_trade = false;
        tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(event) = receiver.recv().await {
                match event {
                    Event::StaleBookTicker {
                        producer_id,
                        receive_minus_event_ms,
                        ..
                    } => {
                        assert_eq!(producer_id, 7);
                        assert!(receive_minus_event_ms > MAX_SOURCE_DELAY_MS);
                        saw_stale = true;
                    }
                    Event::RawTrade { .. } => {
                        saw_trade = true;
                    }
                    _ => {}
                }
                if saw_stale && saw_trade {
                    break;
                }
            }
        })
        .await
        .expect("shard did not deliver the next valid trade");
        assert!(saw_stale, "stale ticker was not audited");
        assert!(saw_trade, "stale ticker terminated the shard before the trade");
        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            task.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn transient_websocket_close_is_reconnected_without_failing_the_stream_task() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let event_time_ms = now_ns().unwrap() / 1_000_000;
        let server = tokio::spawn(async move {
            for connection in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let request = websocket.next().await.unwrap().unwrap();
                assert!(request.to_text().unwrap().contains("LIST_SUBSCRIPTIONS"));
                if connection == 1 {
                    websocket
                        .send(Message::Text(
                            json!({
                                "stream": "btcusdt@aggTrade",
                                "data": {
                                    "e": "aggTrade",
                                    "E": event_time_ms,
                                    "s": "BTCUSDT",
                                    "a": 1,
                                    "f": 1,
                                    "l": 1,
                                    "p": "100",
                                    "q": "1",
                                    "T": event_time_ms,
                                    "m": false
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                }
                websocket
                    .send(Message::Text(
                        json!({
                            "id": SUBSCRIPTION_PROOF_ID,
                            "result": ["btcusdt@aggTrade", "btcusdt@depth@100ms"]
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                if connection == 0 {
                    websocket.close(None).await.unwrap();
                    continue;
                }
                websocket
                    .send(Message::Text(
                        json!({
                            "stream": "btcusdt@depth@100ms",
                            "data": {
                                "e": "depthUpdate",
                                "E": event_time_ms,
                                "T": event_time_ms,
                                "s": "BTCUSDT",
                                "U": 1,
                                "u": 1,
                                "b": [],
                                "a": []
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                let _ = websocket.next().await;
            }
        });
        let (sender, mut receiver) = mpsc::channel(8);
        let (stream_connected, _) = broadcast::channel(2);
        let (shutdown_tx, shutdown) = watch::channel(false);
        let (_pause_tx, pause_rx) = watch::channel(0_u64);
        let (_resume_tx, resume_rx) = watch::channel(0_u64);
        let shard = StreamShard {
            url: format!("ws://{address}"),
            streams: BTreeSet::from([
                "btcusdt@aggTrade".to_owned(),
                "btcusdt@depth@100ms".to_owned(),
            ]),
        };

        let task = tokio::spawn(receive_url(ReceiveUrlParams {
            market: Market::Spot,
            shard,
            sender,
            stream_connected,
            shutdown,
            timeouts: StreamTimeouts {
                stall_timeout: Duration::from_secs(1),
                reconnect_frame_timeout: Duration::from_secs(1),
                subscription_proof_timeout: Duration::from_millis(50),
            },
            watchdog: ProcessWatchdog::new_state(),
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
        }));
        let mut saw_disconnect = false;
        let mut saw_reconnect = false;
        let mut saw_aggregate_trade = false;
        let mut saw_depth = false;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match receiver.recv().await {
                    Some(Event::AggregateTrade { .. }) if saw_reconnect => {
                        saw_aggregate_trade = true;
                    }
                    Some(Event::Diff { .. }) if saw_reconnect => saw_depth = true,
                    Some(Event::StreamDisconnected { .. }) => saw_disconnect = true,
                    Some(Event::StreamReconnected { .. }) => saw_reconnect = true,
                    Some(_) => {}
                    None => panic!("stream task exited after the transient close"),
                }
                if saw_aggregate_trade && saw_depth {
                    break;
                }
            }
        })
        .await
        .expect("stream task did not reconnect after the transient close");
        assert!(saw_disconnect);
        assert!(saw_reconnect);
        assert!(saw_aggregate_trade);
        assert!(saw_depth);
        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            task.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn reconnect_proof_without_market_data_keeps_shard_recovering() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let event_time_ms = now_ns().unwrap() / 1_000_000;
        let (accepted_tx, mut accepted_rx) = mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            for connection in 0..4 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let request = websocket.next().await.unwrap().unwrap();
                assert!(request.to_text().unwrap().contains("LIST_SUBSCRIPTIONS"));
                accepted_tx
                    .send((connection, Instant::now()))
                    .unwrap();
                websocket
                    .send(Message::Text(
                        json!({
                            "id": SUBSCRIPTION_PROOF_ID,
                            "result": ["btcusdt@aggTrade"]
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                if connection == 0 || connection == 2 {
                    websocket
                        .send(Message::Text(
                            json!({
                                "stream": "btcusdt@aggTrade",
                                "data": {
                                    "e": "aggTrade",
                                    "E": event_time_ms,
                                    "s": "BTCUSDT",
                                    "a": connection + 1,
                                    "f": connection + 1,
                                    "l": connection + 1,
                                    "p": "100",
                                    "q": "1",
                                    "T": event_time_ms,
                                    "m": false
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    websocket.close(None).await.unwrap();
                } else {
                    let _ = websocket.next().await;
                }
            }
        });
        let (sender, mut receiver) = mpsc::channel(16);
        let (stream_connected, _) = broadcast::channel(1);
        let (shutdown_tx, shutdown) = watch::channel(false);
        let (_pause_tx, pause_rx) = watch::channel(0_u64);
        let (_resume_tx, resume_rx) = watch::channel(0_u64);
        let shard = StreamShard {
            url: format!("ws://{address}"),
            streams: BTreeSet::from(["btcusdt@aggTrade".to_owned()]),
        };
        let diagnostics = Arc::new(ProducerDiagnostics::new(std::slice::from_ref(&shard)));
        let watchdog = ProcessWatchdog::new_with_diagnostics(diagnostics.clone());
        let task = tokio::spawn(receive_url(ReceiveUrlParams {
            market: Market::Spot,
            shard,
            sender,
            stream_connected,
            shutdown,
            timeouts: StreamTimeouts {
                stall_timeout: SPARSE_STREAM_STALL_TIMEOUT,
                reconnect_frame_timeout: Duration::from_millis(50),
                subscription_proof_timeout: Duration::from_secs(1),
            },
            watchdog,
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
        }));

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::AggregateTrade { .. })
        ));
        let received_after_first_frame = diagnostics.producers.read().unwrap()[0]
            .last_received_ms
            .load(Ordering::Relaxed);
        let enqueued_after_first_frame = diagnostics.producers.read().unwrap()[0]
            .last_enqueued_ms
            .load(Ordering::Relaxed);
        assert_ne!(received_after_first_frame, UNKNOWN_ELAPSED_MS);
        assert_ne!(enqueued_after_first_frame, UNKNOWN_ELAPSED_MS);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::StreamDisconnected { .. })
        ));
        loop {
            match tokio::time::timeout(Duration::from_secs(2), receiver.recv())
                .await
                .unwrap()
            {
                Some(Event::StreamDisconnected { .. }) => break,
                Some(Event::StreamReconnected { .. }) => {
                    panic!("subscription proof alone declared the shard reconnected")
                }
                Some(_) => {}
                None => panic!("stream task exited while reconnecting the quiet shard"),
            }
        }
        assert_eq!(
            diagnostics.producers.read().unwrap()[0]
                .last_received_ms
                .load(Ordering::Relaxed),
            received_after_first_frame,
            "subscription proof refreshed the market-data watchdog"
        );
        assert_eq!(
            diagnostics.producers.read().unwrap()[0]
                .last_enqueued_ms
                .load(Ordering::Relaxed),
            enqueued_after_first_frame,
            "subscription proof entered the archive queue"
        );

        let (first_connection, _) = accepted_rx.recv().await.unwrap();
        let (second_connection, second_connected_at) = accepted_rx.recv().await.unwrap();
        let (third_connection, third_connected_at) = accepted_rx.recv().await.unwrap();
        assert_eq!((first_connection, second_connection, third_connection), (0, 1, 2));
        assert!(
            third_connected_at.duration_since(second_connected_at) >= Duration::from_millis(1800),
            "quiet subscription proof reset reconnect backoff"
        );
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::StreamReconnected { .. })
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::AggregateTrade { .. })
        ));
        {
            let producers = diagnostics.producers.read().unwrap();
            let producer = &producers[0];
            assert!(
                producer.last_received_ms.load(Ordering::Relaxed) > received_after_first_frame
            );
            assert!(
                producer.last_enqueued_ms.load(Ordering::Relaxed) > enqueued_after_first_frame
            );
        }
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::StreamDisconnected { .. })
        ));
        let (fourth_connection, fourth_connected_at) = accepted_rx.recv().await.unwrap();
        assert_eq!(fourth_connection, 3);
        assert!(
            fourth_connected_at.duration_since(third_connected_at) < Duration::from_millis(1800),
            "first market frame did not reset reconnect backoff"
        );

        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            task.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn reconnect_market_frame_deadline_restarts_after_rotation_pause() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let event_time_ms = now_ns().unwrap() / 1_000_000;
        let (proof_processed_tx, proof_processed_rx) = tokio::sync::oneshot::channel();
        let (send_market_tx, send_market_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut proof_processed_tx = Some(proof_processed_tx);
            let mut send_market_rx = Some(send_market_rx);
            for connection in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let request = websocket.next().await.unwrap().unwrap();
                assert!(request.to_text().unwrap().contains("LIST_SUBSCRIPTIONS"));
                websocket
                    .send(Message::Text(
                        json!({
                            "id": SUBSCRIPTION_PROOF_ID,
                            "result": ["btcusdt@aggTrade"]
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                if connection == 1 {
                    websocket
                        .send(Message::Ping(Vec::new().into()))
                        .await
                        .unwrap();
                    loop {
                        if matches!(websocket.next().await.unwrap().unwrap(), Message::Pong(_)) {
                            break;
                        }
                    }
                    proof_processed_tx.take().unwrap().send(()).unwrap();
                    send_market_rx.take().unwrap().await.unwrap();
                }
                websocket
                    .send(Message::Text(
                        json!({
                            "stream": "btcusdt@aggTrade",
                            "data": {
                                "e": "aggTrade",
                                "E": event_time_ms,
                                "s": "BTCUSDT",
                                "a": connection + 1,
                                "f": connection + 1,
                                "l": connection + 1,
                                "p": "100",
                                "q": "1",
                                "T": event_time_ms,
                                "m": false
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                if connection == 0 {
                    websocket.close(None).await.unwrap();
                } else {
                    let _ = websocket.next().await;
                }
            }
        });
        let (sender, mut receiver) = mpsc::channel(8);
        let (stream_connected, _) = broadcast::channel(1);
        let (shutdown_tx, shutdown) = watch::channel(false);
        let (pause_tx, pause_rx) = watch::channel(0_u64);
        let (resume_tx, resume_rx) = watch::channel(0_u64);
        let task = tokio::spawn(receive_url(ReceiveUrlParams {
            market: Market::Spot,
            shard: StreamShard {
                url: format!("ws://{address}"),
                streams: BTreeSet::from(["btcusdt@aggTrade".to_owned()]),
            },
            sender,
            stream_connected,
            shutdown,
            timeouts: StreamTimeouts {
                stall_timeout: SPARSE_STREAM_STALL_TIMEOUT,
                reconnect_frame_timeout: Duration::from_millis(200),
                subscription_proof_timeout: Duration::from_secs(1),
            },
            watchdog: ProcessWatchdog::new_state(),
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
        }));

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::AggregateTrade { .. })
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::StreamDisconnected { .. })
        ));
        proof_processed_rx.await.unwrap();
        pause_tx.send(1).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::RotationBarrier {
                producer_id: 0,
                epoch: 1
            })
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(receiver.try_recv().is_err());
        resume_tx.send(1).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        send_market_tx.send(()).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::StreamReconnected { .. })
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::AggregateTrade { .. })
        ));

        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            task.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn pause_during_websocket_connect_acknowledges_rotation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            let _ = accepted_tx.send(());
            std::future::pending::<()>().await;
        });
        let (sender, mut receiver) = mpsc::channel(2);
        let (stream_connected, _) = broadcast::channel(1);
        let (shutdown_tx, shutdown) = watch::channel(false);
        let (pause_tx, pause_rx) = watch::channel(0_u64);
        let (resume_tx, resume_rx) = watch::channel(0_u64);
        let task = tokio::spawn(receive_url(ReceiveUrlParams {
            market: Market::Spot,
            shard: StreamShard {
                url: format!("ws://{address}"),
                streams: BTreeSet::from(["btcusdt@aggTrade".to_owned()]),
            },
            sender,
            stream_connected,
            shutdown,
            timeouts: StreamTimeouts {
                stall_timeout: Duration::from_secs(1),
                reconnect_frame_timeout: Duration::from_secs(1),
                subscription_proof_timeout: Duration::from_secs(1),
            },
            watchdog: ProcessWatchdog::new_state(),
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
        }));
        accepted_rx.await.unwrap();
        pause_tx.send(1).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::RotationBarrier {
                producer_id: 0,
                epoch: 1
            })
        ));
        resume_tx.send(1).unwrap();
        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            task.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn pause_during_subscription_proof_acknowledges_rotation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (proof_tx, proof_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let request = websocket.next().await.unwrap().unwrap();
            assert!(request.to_text().unwrap().contains("LIST_SUBSCRIPTIONS"));
            let _ = proof_tx.send(());
            let _ = websocket.next().await;
        });
        let (sender, mut receiver) = mpsc::channel(2);
        let (stream_connected, _) = broadcast::channel(1);
        let (shutdown_tx, shutdown) = watch::channel(false);
        let (pause_tx, pause_rx) = watch::channel(0_u64);
        let (resume_tx, resume_rx) = watch::channel(0_u64);
        let task = tokio::spawn(receive_url(ReceiveUrlParams {
            market: Market::Spot,
            shard: StreamShard {
                url: format!("ws://{address}"),
                streams: BTreeSet::from(["btcusdt@aggTrade".to_owned()]),
            },
            sender,
            stream_connected,
            shutdown,
            timeouts: StreamTimeouts {
                stall_timeout: Duration::from_secs(1),
                reconnect_frame_timeout: Duration::from_secs(1),
                subscription_proof_timeout: Duration::from_secs(20),
            },
            watchdog: ProcessWatchdog::new_state(),
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
        }));
        proof_rx.await.unwrap();
        pause_tx.send(1).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::RotationBarrier {
                producer_id: 0,
                epoch: 1
            })
        ));
        resume_tx.send(1).unwrap();
        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            task.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn buffered_reconnect_proof_event_is_abandoned_after_rotation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let event_time_ms = now_ns().unwrap() / 1_000_000;
        let (market_frame_tx, market_frame_rx) = tokio::sync::oneshot::channel();
        let (proof_tx, proof_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let request = websocket.next().await.unwrap().unwrap();
            assert!(request.to_text().unwrap().contains("LIST_SUBSCRIPTIONS"));
            websocket
                .send(Message::Text(
                    json!({
                        "id": SUBSCRIPTION_PROOF_ID,
                        "result": ["btcusdt@aggTrade", "btcusdt@depth@100ms"]
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            websocket.close(None).await.unwrap();

            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let request = websocket.next().await.unwrap().unwrap();
            assert!(request.to_text().unwrap().contains("LIST_SUBSCRIPTIONS"));
            websocket
                .send(Message::Text(
                    json!({
                        "stream": "btcusdt@aggTrade",
                        "data": {
                            "e": "aggTrade",
                            "E": event_time_ms,
                            "s": "BTCUSDT",
                            "a": 1,
                            "f": 1,
                            "l": 1,
                            "p": "100",
                            "q": "1",
                            "T": event_time_ms,
                            "m": false
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            market_frame_tx.send(()).unwrap();
            proof_rx.await.unwrap();
            websocket
                .send(Message::Text(
                    json!({
                        "id": SUBSCRIPTION_PROOF_ID,
                        "result": ["btcusdt@aggTrade", "btcusdt@depth@100ms"]
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            let _ = websocket.next().await;
        });
        let (sender, mut receiver) = mpsc::channel(8);
        let (stream_connected, _) = broadcast::channel(2);
        let (shutdown_tx, shutdown) = watch::channel(false);
        let (pause_tx, pause_rx) = watch::channel(0_u64);
        let (resume_tx, resume_rx) = watch::channel(0_u64);
        let task = tokio::spawn(receive_url(ReceiveUrlParams {
            market: Market::Spot,
            shard: StreamShard {
                url: format!("ws://{address}"),
                streams: BTreeSet::from([
                    "btcusdt@aggTrade".to_owned(),
                    "btcusdt@depth@100ms".to_owned(),
                ]),
            },
            sender,
            stream_connected,
            shutdown,
            timeouts: StreamTimeouts {
                stall_timeout: Duration::from_secs(1),
                reconnect_frame_timeout: Duration::from_secs(1),
                subscription_proof_timeout: Duration::from_secs(20),
            },
            watchdog: ProcessWatchdog::new_state(),
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
        }));

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), receiver.recv())
                .await
                .unwrap(),
            Some(Event::StreamDisconnected { .. })
        ));
        market_frame_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        pause_tx.send(1).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::RotationBarrier {
                producer_id: 0,
                epoch: 1
            })
        ));
        resume_tx.send(1).unwrap();
        proof_tx.send(()).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::StreamDisconnected { .. })
        ));
        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            task.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn buffered_reconnect_proof_timeout_acknowledges_rotation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let event_time_ms = now_ns().unwrap() / 1_000_000;
        let (market_frame_tx, market_frame_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let request = websocket.next().await.unwrap().unwrap();
            assert!(request.to_text().unwrap().contains("LIST_SUBSCRIPTIONS"));
            websocket
                .send(Message::Text(
                    json!({
                        "id": SUBSCRIPTION_PROOF_ID,
                        "result": ["btcusdt@aggTrade", "btcusdt@depth@100ms"]
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            websocket.close(None).await.unwrap();

            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let request = websocket.next().await.unwrap().unwrap();
            assert!(request.to_text().unwrap().contains("LIST_SUBSCRIPTIONS"));
            websocket
                .send(Message::Text(
                    json!({
                        "stream": "btcusdt@aggTrade",
                        "data": {
                            "e": "aggTrade",
                            "E": event_time_ms,
                            "s": "BTCUSDT",
                            "a": 1,
                            "f": 1,
                            "l": 1,
                            "p": "100",
                            "q": "1",
                            "T": event_time_ms,
                            "m": false
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            market_frame_tx.send(()).unwrap();
            let _ = websocket.next().await;
        });
        let (sender, mut receiver) = mpsc::channel(8);
        let (stream_connected, _) = broadcast::channel(2);
        let (shutdown_tx, shutdown) = watch::channel(false);
        let (pause_tx, pause_rx) = watch::channel(0_u64);
        let (resume_tx, resume_rx) = watch::channel(0_u64);
        let task = tokio::spawn(receive_url(ReceiveUrlParams {
            market: Market::Spot,
            shard: StreamShard {
                url: format!("ws://{address}"),
                streams: BTreeSet::from([
                    "btcusdt@aggTrade".to_owned(),
                    "btcusdt@depth@100ms".to_owned(),
                ]),
            },
            sender,
            stream_connected,
            shutdown,
            timeouts: StreamTimeouts {
                stall_timeout: Duration::from_secs(1),
                reconnect_frame_timeout: Duration::from_secs(1),
                subscription_proof_timeout: Duration::from_millis(400),
            },
            watchdog: ProcessWatchdog::new_state(),
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
        }));

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), receiver.recv())
                .await
                .unwrap(),
            Some(Event::StreamDisconnected { .. })
        ));
        market_frame_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        pause_tx.send(1).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::RotationBarrier {
                producer_id: 0,
                epoch: 1
            })
        ));
        resume_tx.send(1).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::StreamDisconnected { .. })
        ));
        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            task.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn aggregate_trade_is_validated_and_archived_without_mutating_lob_state() {
        let root = env::temp_dir().join(format!(
            "monday-binance-research-ticks-{}",
            now_ns().unwrap()
        ));
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.clone();
        let mut states = HashMap::from([(
            "BTCUSDT".to_owned(),
            OrderBookState::new("BTCUSDT", Market::Spot),
        )]);
        let mut budget = PendingBudget::new(1);
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        archive_first_btc_aggregate_trade(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            &mut process_state,
        );
        assert_eq!(segment.event_count("agg_trade"), 1);
        assert!(!states["BTCUSDT"].synced);
        drop(segment);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn malformed_aggregate_trade_is_rejected_before_archival() {
        let received_at_ns = now_ns().unwrap();
        let event_time_ms = received_at_ns / 1_000_000 - 1;
        let frame = json!({
            "stream": "btcusdt@aggTrade",
            "data": {"e":"aggTrade","E":event_time_ms,"s":"BTCUSDT","a":9,"f":11,"l":10,"p":"101","q":"0.2","T":event_time_ms,"m":true}
        });
        assert!(event_from_frame(frame, received_at_ns)
            .unwrap_err()
            .to_string()
            .contains("id range is reversed"));
    }

    #[rustfmt::skip]
    fn raw_trade_frame(id: u64, received_at_ns: u64) -> Value {
        let event_time_ms = received_at_ns / 1_000_000 - 1;
        json!({
            "stream": "btcusdt@trade",
            "data": {"e":"trade","E":event_time_ms,"s":"BTCUSDT","t":id,"p":"101","q":"0.2","T":event_time_ms,"m":true}
        })
    }

    fn observed_usdm_raw_trade_frame(
        id: u64,
        event_time_ms: u64,
        trade_time_ms: u64,
        price: &str,
        quantity: &str,
        execution_type: &str,
    ) -> Value {
        json!({
            "stream": "btcusdc@trade",
            "data": {
                "e": "trade",
                "E": event_time_ms,
                "s": "BTCUSDC",
                "t": id,
                "p": price,
                "q": quantity,
                "T": trade_time_ms,
                "X": execution_type,
                "m": false,
                "st": 1
            }
        })
    }

    #[rustfmt::skip]
    fn book_ticker_frame(received_at_ns: u64) -> Value {
        let event_time_ms = received_at_ns / 1_000_000 - 1;
        json!({
            "stream": "btcusdt@bookTicker",
            "data": {"e":"bookTicker","u":400900217,"E":event_time_ms,"T":event_time_ms,"s":"BTCUSDT","b":"100.5","B":"31.21","a":"100.6","A":"40.66"}
        })
    }

    #[rustfmt::skip]
    fn spot_book_ticker_frame() -> Value {
        json!({
            "stream": "btcusdt@bookTicker",
            "data": {"u":400900217,"s":"BTCUSDT","b":"100.5","B":"31.21","a":"100.6","A":"40.66"}
        })
    }

    #[rustfmt::skip]
    fn force_order_frame(received_at_ns: u64) -> Value {
        let event_time_ms = received_at_ns / 1_000_000 - 1;
        json!({
            "stream": "btcusdt@forceOrder",
            "data": {"e":"forceOrder","E":event_time_ms,"o":{"s":"BTCUSDT","S":"SELL","o":"LIMIT","f":"IOC","q":"0.014","p":"9910","ap":"9910","X":"FILLED","l":"0.014","z":"0.014","T":event_time_ms}}
        })
    }

    #[test]
    fn event_from_frame_dispatches_v2_research_streams() {
        let received_at_ns = now_ns().unwrap();
        let event = event_from_frame(raw_trade_frame(9, received_at_ns), received_at_ns).unwrap();
        assert!(matches!(event, Event::RawTrade { .. }));
        let event =
            event_from_frame(book_ticker_frame(received_at_ns), received_at_ns).unwrap();
        assert!(matches!(event, Event::BookTicker { .. }));
        let event =
            event_from_frame(force_order_frame(received_at_ns), received_at_ns).unwrap();
        assert!(matches!(event, Event::ForceOrder { .. }));
        let unsupported = json!({
            "stream": "btcusdt@miniTicker",
            "data": {"e":"24hrMiniTicker","s":"BTCUSDT"}
        });
        assert!(event_from_frame(unsupported, received_at_ns)
            .unwrap_err()
            .to_string()
            .contains("unsupported Binance research stream"));
    }

    #[test]
    fn stale_depth_error_identifies_symbol_shard_and_delay() {
        let received_at_ns = 1_700_000_031_000_000_000;
        let frame = json!({
            "stream": "btcusdt@depth@100ms",
            "data": {
                "e": "depthUpdate",
                "E": 1_700_000_000_000_u64,
                "s": "BTCUSDT",
                "U": 10,
                "u": 11,
                "b": [],
                "a": [],
            },
        });

        let error = event_from_frame_for_shard(Market::Spot, frame, received_at_ns, 7)
            .expect_err("stale depth must remain fail closed")
            .to_string();
        assert!(error.contains("depth E source-to-receive delay"));
        assert!(error.contains("stream=btcusdt@depth@100ms"));
        assert!(error.contains("symbol=BTCUSDT"));
        assert!(error.contains("U=10 u=11 pu=<missing>"));
        assert!(error.contains("recv_minus_event_ms=31000"));
        assert!(error.contains("governed_limit_ms=30000"));
        assert!(error.contains("producer_id=7"));
    }

    #[test]
    fn stale_raw_trade_routing_respects_configured_market() {
        let received_at_ns = 1_700_000_031_000_000_000;
        let event_time_ms = 1_700_000_000_000_u64;
        let mut frame = raw_trade_frame(9, received_at_ns);
        frame["data"]["E"] = json!(event_time_ms);
        frame["data"]["T"] = json!(event_time_ms - 10);
        let error = event_from_frame_for_shard(Market::Spot, frame.clone(), received_at_ns, 7)
            .expect_err("Spot must reject stale source clocks before enqueueing")
            .to_string();
        for detail in [
            "raw trade E source-to-receive delay exceeds the governed limit",
            "market=spot",
            "stream=btcusdt@trade",
            "symbol=BTCUSDT",
            "E=1700000000000 T=1699999999990",
            "recv_minus_event_ms=31000",
            "event_minus_trade_ms=10",
            "recv_minus_trade_ms=31010",
            "governed_limit_ms=30000",
            "producer_id=7",
        ] {
            assert!(error.contains(detail), "missing {detail}: {error}");
        }
        assert!(error.contains(&format!("frame={frame}")));
        assert!(matches!(
            event_from_frame_for_shard(Market::Usdm, frame.clone(), received_at_ns, 7).unwrap(),
            Event::StaleRawTrade { .. }
        ));

        frame["data"]["E"] = json!(received_at_ns / 1_000_000 - MAX_SOURCE_DELAY_MS);
        frame["data"]["T"] = frame["data"]["E"].clone();
        for market in [Market::Spot, Market::Usdm] {
            assert!(matches!(
                event_from_frame_for_shard(market, frame.clone(), received_at_ns, 7).unwrap(),
                Event::RawTrade { .. }
            ));
        }
        frame["data"]["E"] = json!(received_at_ns / 1_000_000 - 1);
        frame["data"]["T"] = json!(event_time_ms);
        for market in [Market::Spot, Market::Usdm] {
            let error = event_from_frame_for_shard(market, frame.clone(), received_at_ns, 7)
                .expect_err("T-only staleness must remain fail closed");
            assert!(error
                .to_string()
                .contains("raw trade age exceeds the governed limit"));
        }
    }

    #[test]
    fn spot_decoder_does_not_emit_usdm_only_stale_book_ticker() {
        let received_at_ns = 1_700_000_031_000_000_000;
        let mut frame = book_ticker_frame(received_at_ns);
        frame["data"]["E"] = json!(received_at_ns / 1_000_000 - 31_000);
        frame["data"]["T"] = frame["data"]["E"].clone();
        let error = event_from_frame_for_shard(Market::Spot, frame.clone(), received_at_ns, 7)
            .expect_err("frame shape must not authorize a USD-M-only Spot event");
        assert!(error.to_string().contains("source-to-receive delay"));
        assert!(matches!(
            event_from_frame_for_shard(Market::Usdm, frame, received_at_ns, 7).unwrap(),
            Event::StaleBookTicker { .. }
        ));
        assert!(matches!(
            event_from_frame_for_shard(Market::Spot, spot_book_ticker_frame(), received_at_ns, 7)
                .unwrap(),
            Event::BookTicker { .. }
        ));
    }

    #[test]
    fn stale_raw_trade_event_preserves_source_clocks_and_original_frame() {
        let received_at_ns = 1_700_000_031_000_000_000;
        let event_time_ms = 1_700_000_000_000;
        let trade_time_ms = event_time_ms - 10;
        let producer_id = 7;
        let frame =
            observed_usdm_raw_trade_frame(9, event_time_ms, trade_time_ms, "101", "0.2", "NA");

        let event =
            event_from_frame_for_shard(Market::Usdm, frame.clone(), received_at_ns, producer_id)
                .expect("stale raw trade is isolated as an audit event");
        let Event::StaleRawTrade {
            trade,
            frame: audited_frame,
            producer_id: audited_producer_id,
            recv_minus_event_ms,
            event_minus_trade_ms,
            recv_minus_trade_ms,
        } = event
        else {
            panic!("stale raw trade must not enter normal raw-trade flow");
        };
        assert_eq!(trade.symbol, "BTCUSDC");
        assert_eq!(audited_frame, frame);
        assert_eq!(audited_producer_id, producer_id);
        assert_eq!(recv_minus_event_ms, 31_000);
        assert_eq!(event_minus_trade_ms, 10);
        assert_eq!(recv_minus_trade_ms, 31_010);

        let mut frame = frame;
        frame["data"]["E"] = json!(received_at_ns / 1_000_000 - 1);
        let error = event_from_frame_for_shard(Market::Usdm, frame, received_at_ns, producer_id)
            .expect_err("T-only raw trade staleness remains fail closed")
            .to_string();
        assert!(error.contains("raw trade age exceeds the governed limit"));
        assert!(error.contains("recv_minus_event_ms=1"));
        assert!(error.contains("event_minus_trade_ms=31009"));
        assert!(error.contains("recv_minus_trade_ms=31010"));
    }

    #[test]
    fn stale_raw_trade_is_audited_dropped_and_next_trade_keeps_session_without_gap() {
        let dirs = UploadTestDir::new();
        let mut config = test_config("http://unused".into());
        config.market = Market::Usdm;
        config.dataset = "usdm_all".into();
        config.symbols = vec!["CUSDT".into()];
        config.spool_dir = dirs.spool.clone();
        let mut states = HashMap::from([(
            "CUSDT".to_owned(),
            OrderBookState::new("CUSDT", Market::Usdm),
        )]);
        let mut budget = PendingBudget::new(1);
        let stale_received_at_ns = 1_786_515_635_275_887_892;
        let mut segment =
            Segment::create(config.segment_config(), stale_received_at_ns - 10_000_000).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        let session_id = "session-cusdt-stale-raw-trade";
        let exact_stale_frame = json!({
            "data":{"E":1786515604331_u64,"T":1786515604330_u64,"X":"MARKET","e":"trade","m":false,"p":"0.0664000","q":"506","s":"CUSDT","st":1,"t":140253949_u64},
            "stream":"cusdt@trade"
        });

        let frames = [
            (
                json!({
                    "stream":"cusdt@trade",
                    "data":{"e":"trade","E":1786515635272_u64,"T":1786515635272_u64,"s":"CUSDT","t":140253948_u64,"p":"0.0664000","q":"506","m":false,"X":"MARKET","st":1}
                }),
                stale_received_at_ns - 2_000_000,
            ),
            (
                exact_stale_frame.clone(),
                stale_received_at_ns,
            ),
            (
                json!({
                    "stream":"cusdt@trade",
                    "data":{"e":"trade","E":1786515635276_u64,"T":1786515635276_u64,"s":"CUSDT","t":140253950_u64,"p":"0.0664000","q":"506","m":false,"X":"MARKET","st":1}
                }),
                stale_received_at_ns + 2_000_000,
            ),
        ];

        for (frame, received_at_ns) in frames {
            let event = event_from_frame_for_shard(Market::Usdm, frame, received_at_ns, 7).unwrap();
            assert_eq!(
                process_event(
                    &config,
                    &mut segment,
                    &mut states,
                    &mut budget,
                    session_id,
                    event,
                    &mut process_state,
                )
                .unwrap(),
                ProcessAction::None
            );
        }

        assert_eq!(segment.event_count("raw_trade"), 2);
        assert_eq!(segment.event_count("stale_raw_trade"), 1);
        assert_eq!(process_state.sequence_gaps, 0);
        assert!(!segment.is_replay_safe());
        let artifacts = segment.close().unwrap().unwrap();
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(&artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["raw_trade_incomplete_symbols"], json!(["CUSDT"]));
        assert_eq!(manifest["has_replay_safe_checkpoint"], false);
        assert_eq!(manifest["lob_continuity"]["sequence_gaps"], 0);
        let output = Command::new("zstd")
            .args(["-q", "-d", "-c"])
            .arg(&artifacts.data)
            .output()
            .unwrap();
        assert!(output.status.success());
        let rows = String::from_utf8(output.stdout).unwrap();
        let rows = rows
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        let normal_trade_ids = rows
            .iter()
            .filter(|row| row["type"] == "raw_trade")
            .map(|row| row["frame"]["data"]["t"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(normal_trade_ids, vec![140253948, 140253950]);
        let audit = rows
            .iter()
            .find(|row| row["type"] == "stale_raw_trade")
            .expect("stale raw trade audit row");
        assert_eq!(audit["session_id"], session_id);
        assert_eq!(audit["producer_id"], 7);
        assert_eq!(audit["symbol"], "CUSDT");
        assert_eq!(audit["E"], 1786515604331_u64);
        assert_eq!(audit["T"], 1786515604330_u64);
        assert_eq!(audit["received_at_ns"], stale_received_at_ns);
        assert_eq!(audit["recv_minus_event_ms"], 30_944_u64);
        assert_eq!(audit["event_minus_trade_ms"], 1_u64);
        assert_eq!(audit["recv_minus_trade_ms"], 30_945_u64);
        assert_eq!(audit["frame"], exact_stale_frame);

        let manifest_sha256 = sha256_file(&artifacts.manifest).unwrap();
        write_success_marker(&artifacts.data, &artifacts.sha256).unwrap();
        let trust =
            BinanceMarketTapeTrustAnchor::from_lower_hex(&artifacts.sha256, &manifest_sha256)
                .unwrap();
        let triplet = BinanceMarketTapeTriplet {
            data: artifacts.data.clone(),
            manifest: artifacts.manifest.clone(),
            success: artifacts.success.clone(),
        };
        let sealed = seal_binance_market_tape_triplet(&triplet, &trust).unwrap();
        let strict_error = verify_binance_market_tape_for_strict_gate(vec![sealed])
            .expect_err("incomplete raw-trade data must not pass the strict verifier");
        assert!(strict_error
            .to_string()
            .contains("raw-trade data is incomplete"));

        let mut fake = FakeOss::default();
        let outcome = upload_pending_blocking_with(&dirs.config(), false, &mut |command, timeout| {
            fake.run(&dirs.bucket, command, timeout)
        })
        .unwrap();
        assert_eq!(outcome.uploaded, 1);
        assert_eq!(outcome.pending_batches, 0);
        assert!(outcome.failures.is_empty());
        assert_eq!(fake.uploads, 3);
        assert!(!artifacts.data.exists());
        assert!(!artifacts.manifest.exists());
        assert!(!artifacts.success.exists());
        assert!(files_with_suffix(&dirs.spool, UPLOADED_CLEANUP_SUFFIX)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn consecutive_stale_raw_trades_are_audited_before_next_trade() {
        let dirs = UploadTestDir::new();
        let mut config = test_config("http://unused".into());
        config.market = Market::Usdm;
        config.dataset = "usdm_all".into();
        config.symbols = vec!["CUSDT".into()];
        config.spool_dir = dirs.spool.clone();
        let mut states = HashMap::from([(
            "CUSDT".to_owned(),
            OrderBookState::new("CUSDT", Market::Usdm),
        )]);
        let mut budget = PendingBudget::new(1);
        let received_at_ns = 1_786_515_635_275_887_892;
        let mut segment = Segment::create(config.segment_config(), received_at_ns - 10_000_000)
            .unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        let session_id = "session-cusdt-consecutive-stale-raw-trades";
        let stale_frame = |trade_id, event_time_ms| {
            json!({
                "data":{"E":event_time_ms,"T":event_time_ms - 1,"X":"MARKET","e":"trade","m":false,"p":"0.0664000","q":"506","s":"CUSDT","st":1,"t":trade_id},
                "stream":"cusdt@trade"
            })
        };
        let frames = [
            (
                json!({
                    "stream":"cusdt@trade",
                    "data":{"e":"trade","E":1786515635272_u64,"T":1786515635272_u64,"s":"CUSDT","t":140253948_u64,"p":"0.0664000","q":"506","m":false,"X":"MARKET","st":1}
                }),
                received_at_ns - 3_000_000,
            ),
            (stale_frame(140253949_u64, 1786515604331_u64), received_at_ns),
            (
                stale_frame(140253950_u64, 1786515604332_u64),
                received_at_ns + 1_000_000,
            ),
            (
                json!({
                    "stream":"cusdt@trade",
                    "data":{"e":"trade","E":1786515635276_u64,"T":1786515635276_u64,"s":"CUSDT","t":140253951_u64,"p":"0.0664000","q":"506","m":false,"X":"MARKET","st":1}
                }),
                received_at_ns + 3_000_000,
            ),
        ];
        for (frame, frame_received_at_ns) in frames {
            let event =
                event_from_frame_for_shard(Market::Usdm, frame, frame_received_at_ns, 7).unwrap();
            assert_eq!(
                process_event(
                    &config,
                    &mut segment,
                    &mut states,
                    &mut budget,
                    session_id,
                    event,
                    &mut process_state,
                )
                .unwrap(),
                ProcessAction::None
            );
        }
        assert_eq!(segment.event_count("raw_trade"), 2);
        assert_eq!(segment.event_count("stale_raw_trade"), 2);
        assert_eq!(process_state.sequence_gaps, 0);
    }

    #[test]
    fn missing_stale_raw_trade_id_remains_fail_closed() {
        let dirs = UploadTestDir::new();
        let mut config = test_config("http://unused".into());
        config.market = Market::Usdm;
        config.dataset = "usdm_all".into();
        config.symbols = vec!["CUSDT".into()];
        config.spool_dir = dirs.spool.clone();
        let mut states = HashMap::from([(
            "CUSDT".to_owned(),
            OrderBookState::new("CUSDT", Market::Usdm),
        )]);
        let mut budget = PendingBudget::new(1);
        let received_at_ns = 1_786_515_635_275_887_892;
        let mut segment = Segment::create(config.segment_config(), received_at_ns - 10_000_000)
            .unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        let session_id = "session-cusdt-missing-stale-raw-trade-id";
        let frames = [
            (
                json!({
                    "stream":"cusdt@trade",
                    "data":{"e":"trade","E":1786515635272_u64,"T":1786515635272_u64,"s":"CUSDT","t":140253948_u64,"p":"0.0664000","q":"506","m":false,"X":"MARKET","st":1}
                }),
                received_at_ns - 3_000_000,
            ),
            (
                json!({
                    "data":{"E":1786515604331_u64,"T":1786515604330_u64,"X":"MARKET","e":"trade","m":false,"p":"0.0664000","q":"506","s":"CUSDT","st":1,"t":140253949_u64},
                    "stream":"cusdt@trade"
                }),
                received_at_ns,
            ),
            (
                json!({
                    "stream":"cusdt@trade",
                    "data":{"e":"trade","E":1786515635276_u64,"T":1786515635276_u64,"s":"CUSDT","t":140253951_u64,"p":"0.0664000","q":"506","m":false,"X":"MARKET","st":1}
                }),
                received_at_ns + 3_000_000,
            ),
        ];
        for (index, (frame, frame_received_at_ns)) in frames.into_iter().enumerate() {
            let event =
                event_from_frame_for_shard(Market::Usdm, frame, frame_received_at_ns, 7).unwrap();
            let result = process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                session_id,
                event,
                &mut process_state,
            );
            if index < 2 {
                assert_eq!(result.unwrap(), ProcessAction::None);
            } else {
                let error = result.expect_err("missing raw-trade id must fail closed");
                assert!(error.to_string().contains("raw trade gap"));
            }
        }
        assert_eq!(segment.event_count("raw_trade"), 1);
        assert_eq!(segment.event_count("stale_raw_trade"), 1);
        assert_eq!(segment.event_count("sequence_gap"), 1);
        assert_eq!(process_state.sequence_gaps, 1);
        assert!(!segment.is_replay_safe());
    }

    #[test]
    fn book_ticker_with_fresh_event_and_stale_transaction_clock_is_accepted() {
        let received_at_ns = now_ns().unwrap();
        let received_at_ms = received_at_ns / 1_000_000;
        let mut frame = book_ticker_frame(received_at_ns);
        frame["data"]["E"] = json!(received_at_ms - 1);
        frame["data"]["T"] = json!(received_at_ms - 31_000);
        let event = event_from_frame(frame, received_at_ns)
            .expect("book ticker receive delay is governed by E, not T");
        assert!(matches!(event, Event::BookTicker { .. }));
    }

    #[test]
    fn event_from_frame_dispatches_spot_shaped_book_ticker() {
        // Spot bookTicker payloads carry no e/E/T fields; the frame must still
        // flow through dispatch instead of killing the producer.
        let received_at_ns = now_ns().unwrap();
        let event = event_from_frame(spot_book_ticker_frame(), received_at_ns).unwrap();
        let Event::BookTicker { ticker, .. } = event else {
            panic!("spot bookTicker frame must dispatch as a book ticker");
        };
        assert_eq!(ticker.symbol, "BTCUSDT");
        assert_eq!(ticker.received_at_ns, received_at_ns);
    }

    #[test]
    fn zero_price_raw_trade_preserves_missing_quantity_error() {
        let received_at_ns = now_ns().unwrap();
        let mut frame = raw_trade_frame(9, received_at_ns);
        frame["data"]["p"] = json!("0");
        frame["data"].as_object_mut().unwrap().remove("q");
        let error = event_from_frame(frame, received_at_ns).unwrap_err().to_string();
        assert!(
            error.contains("raw trade field q is missing"),
            "unexpected error: {error}"
        );
        assert!(!error.contains("raw trade field p is not positive"));
    }

    #[test]
    fn raw_trade_is_sequence_validated_and_archived_without_mutating_lob_state() {
        let root = env::temp_dir().join(format!(
            "monday-binance-raw-trades-{}",
            now_ns().unwrap()
        ));
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.clone();
        let mut states = HashMap::from([(
            "BTCUSDT".to_owned(),
            OrderBookState::new("BTCUSDT", Market::Spot),
        )]);
        let mut budget = PendingBudget::new(1);
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);

        for id in [9, 10] {
            let received_at_ns = now_ns().unwrap();
            let event = event_from_frame(raw_trade_frame(id, received_at_ns), received_at_ns)
                .unwrap();
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                event,
                &mut process_state,
            )
            .unwrap();
        }
        assert_eq!(segment.event_count("raw_trade"), 2);
        assert!(!states["BTCUSDT"].synced);

        let received_at_ns = now_ns().unwrap();
        let gap = event_from_frame(raw_trade_frame(12, received_at_ns), received_at_ns).unwrap();
        let error = process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            gap,
            &mut process_state,
        )
        .unwrap_err();
        assert!(error.to_string().contains("raw trade gap"));
        assert_eq!(segment.event_count("sequence_gap"), 1);
        assert!(!segment.is_replay_safe());
        drop(segment);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn zero_price_raw_trade_is_audited_without_restarting_or_entering_the_tape() {
        let root = env::temp_dir().join(format!(
            "monday-binance-zero-price-raw-trade-{}",
            now_ns().unwrap()
        ));
        let mut config = test_config("http://unused".into());
        config.market = Market::Usdm;
        config.dataset = "usdm_all".into();
        config.symbols = vec!["BTCUSDC".into()];
        config.spool_dir = root.clone();
        let mut states = HashMap::from([(
            "BTCUSDC".to_owned(),
            OrderBookState::new("BTCUSDC", Market::Usdm),
        )]);
        let mut budget = PendingBudget::new(1);
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);

        let received_at_ns = now_ns().unwrap();
        let event_time_ms = received_at_ns / 1_000_000 - 1;
        let zero_price = observed_usdm_raw_trade_frame(
            9,
            event_time_ms,
            event_time_ms,
            "0",
            "0",
            "NA",
        );
        let event = event_from_frame(zero_price, received_at_ns).unwrap();
        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                event,
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );
        assert_eq!(segment.event_count("raw_trade"), 0);
        assert_eq!(segment.event_count("raw_trade_zero_price"), 1);

        let received_at_ns = now_ns().unwrap();
        let event_time_ms = received_at_ns / 1_000_000 - 1;
        let negative_price = observed_usdm_raw_trade_frame(
            10,
            event_time_ms,
            event_time_ms,
            "-1",
            "0",
            "NA",
        );
        assert!(event_from_frame(negative_price, received_at_ns).is_err());

        let received_at_ns = now_ns().unwrap();
        let event_time_ms = received_at_ns / 1_000_000 - 1;
        let event = event_from_frame(
            observed_usdm_raw_trade_frame(
                10,
                event_time_ms,
                event_time_ms,
                "101",
                "0.2",
                "MARKET",
            ),
            received_at_ns,
        )
        .unwrap();
        process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            event,
            &mut process_state,
        )
        .unwrap();
        assert_eq!(segment.event_count("raw_trade"), 1);

        let received_at_ns = now_ns().unwrap();
        let event_time_ms = received_at_ns / 1_000_000 - 1;
        let archived_only_zero = observed_usdm_raw_trade_frame(
            11,
            event_time_ms,
            event_time_ms,
            "0",
            "0",
            "NA",
        );
        archive_only(
            &mut segment,
            "session-1",
            config.market,
            event_from_frame(archived_only_zero, received_at_ns).unwrap(),
        )
        .unwrap();
        assert_eq!(segment.event_count("raw_trade_zero_price"), 2);

        let received_at_ns = now_ns().unwrap();
        let event_time_ms = received_at_ns / 1_000_000 - 1;
        let spot_zero = observed_usdm_raw_trade_frame(
            12,
            event_time_ms,
            event_time_ms,
            "0",
            "0",
            "NA",
        );
        let error = archive_only(
            &mut segment,
            "session-1",
            Market::Spot,
            event_from_frame(spot_zero, received_at_ns).unwrap(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("zero-price raw trade is unsupported"));
        assert_eq!(segment.event_count("raw_trade_zero_price"), 2);

        let received_at_ns = now_ns().unwrap();
        let event_time_ms = received_at_ns / 1_000_000 - 1;
        let mut malformed = observed_usdm_raw_trade_frame(
            13,
            event_time_ms,
            event_time_ms,
            "0",
            "0",
            "NA",
        );
        malformed["data"]["q"] = Value::Null;
        assert!(event_from_frame(malformed, received_at_ns).is_err());

        drop(segment);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn binance_frame_to_upload_only_contract_covers_usdm_lob_streams() {
        assert!(Command::new("zstd")
            .arg("--version")
            .output()
            .expect("zstd is required for the upload-only contract")
            .status
            .success());
        let dirs = UploadTestDir::new();
        let mut config = test_config("http://unused".into());
        config.market = Market::Usdm;
        config.dataset = "usdm_perpetual_top100_lob".into();
        config.symbols = vec!["CYSUSDT".into()];
        config.spool_dir = dirs.spool.clone();
        let session_id = "session-usdm-upload-only";
        let pre_trade_received_at_ns = 1_786_437_637_137_000_000;
        let segment_start = pre_trade_received_at_ns - 20_000_000;
        let mut segment = Segment::create(config.segment_config(), segment_start).unwrap();
        let stream_types = config.stream_types();
        segment
            .write(
                "session_start",
                json!({
                    "session_id": session_id,
                    "market": config.market.as_str(),
                    "symbols": config.symbols.len(),
                    "websocket_shards": stream_types.len(),
                    "websocket_streams": stream_types.len(),
                    "stream_types": stream_types,
                }),
                now_ns().unwrap(),
            )
            .unwrap();

        let mut states = HashMap::from([(
            "CYSUSDT".to_owned(),
            OrderBookState::new("CYSUSDT", Market::Usdm),
        )]);
        let coverage = config
            .stream_types()
            .iter()
            .map(|stream_type| vec![format!("cysusdt@{stream_type}")])
            .collect::<Vec<_>>();
        let mut budget = PendingBudget::new(10);
        let mut process_state = ProcessState::new(false);
        process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            session_id,
            Event::StreamCoverageVerified { shards: coverage },
            &mut process_state,
        )
        .unwrap();

        let snapshot_received_at_ns = pre_trade_received_at_ns - 1_000_000;
        process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            session_id,
            Event::Snapshot {
                received_at_ns: snapshot_received_at_ns,
                symbol: "CYSUSDT".into(),
                generation: 0,
                request_started_at_ns: snapshot_received_at_ns.saturating_sub(1),
                snapshot: json!({
                    "lastUpdateId": 100,
                    "bids": [["100", "1"]],
                    "asks": [["101", "1"]],
                }),
            },
            &mut process_state,
        )
        .unwrap();

        for (producer_id, stream_type) in config.stream_types().into_iter().enumerate() {
            let frames = match stream_type.as_str() {
                "depth@100ms" => vec![
                    (
                        json!({
                            "stream": "cysusdt@depth@100ms",
                            "data": {
                                "e": "depthUpdate",
                                "E": 1_786_437_637_136_u64,
                                "T": 1_786_437_637_136_u64,
                                "s": "CYSUSDT",
                                "U": 101,
                                "u": 101,
                                "pu": 100,
                                "b": [["100", "2"]],
                                "a": [],
                            },
                        }),
                        pre_trade_received_at_ns,
                    ),
                ],
                unknown => panic!("unexpected USD-M stream type {unknown}"),
            };
            for (frame, received_at_ns) in frames {
                let event =
                    event_from_frame_for_shard(Market::Usdm, frame, received_at_ns, producer_id)
                        .unwrap();
                process_event(
                    &config,
                    &mut segment,
                    &mut states,
                    &mut budget,
                    session_id,
                    event,
                    &mut process_state,
                )
                .unwrap();
            }
        }

        let artifacts = close_segment(
            segment,
            &config,
            &states,
            session_id,
            "test",
            &process_state,
        )
        .unwrap()
        .expect("USD-M contract segment must be non-empty");
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(&artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["event_types"].get("raw_trade").and_then(Value::as_u64), None);
        assert_eq!(manifest["event_types"].get("agg_trade").and_then(Value::as_u64), None);
        assert_eq!(manifest["event_types"].get("force_order").and_then(Value::as_u64), None);
        assert_eq!(manifest["event_types"].get("book_ticker"), None);
        assert_eq!(manifest["stream_types"], json!(["depth@100ms"]));
        assert_eq!(manifest["lob_continuity"]["sequence_gaps"], 0);
        assert_eq!(process_state.sequence_gaps, 0);

        let manifest_sha256 = sha256_file(&artifacts.manifest).unwrap();
        write_success_marker(&artifacts.data, &artifacts.sha256).unwrap();
        let trust = BinanceMarketTapeTrustAnchor::from_lower_hex(
            &artifacts.sha256,
            &manifest_sha256,
        )
        .unwrap();
        let triplet = BinanceMarketTapeTriplet {
            data: artifacts.data.clone(),
            manifest: artifacts.manifest.clone(),
            success: artifacts.success.clone(),
        };
        let sealed = seal_binance_market_tape_triplet(&triplet, &trust).unwrap();
        verify_binance_market_tape_for_strict_gate(vec![sealed]).unwrap();

        let mut fake = FakeOss::default();
        let outcome = upload_pending_blocking_with(&dirs.config(), false, &mut |command, timeout| {
            fake.run(&dirs.bucket, command, timeout)
        })
        .unwrap();
        assert_eq!(outcome.uploaded, 1);
        assert_eq!(outcome.retried, 0);
        assert_eq!(outcome.pending_batches, 0);
        assert!(outcome.failures.is_empty());
        assert_eq!(fake.uploads, 3);
        assert!(!artifacts.data.exists());
        assert!(!artifacts.manifest.exists());
        assert!(!artifacts.success.exists());
        assert!(files_with_suffix(&dirs.spool, UPLOADED_CLEANUP_SUFFIX)
            .unwrap()
            .is_empty());
        let uploaded = outcome.last_uploaded.expect("upload receipt");
        for name in [
            triplet.data.file_name().unwrap(),
            triplet.manifest.file_name().unwrap(),
            triplet.success.file_name().unwrap(),
        ] {
            assert!(dirs.bucket.join(&uploaded.object_prefix).join(name).is_file());
        }
    }

    #[test]
    fn spot_coherent_zero_book_ticker_keeps_same_shard_and_uploads_strict_tape() {
        assert!(Command::new("zstd")
            .arg("--version")
            .output()
            .expect("zstd is required for the upload-only contract")
            .status
            .success());
        let dirs = UploadTestDir::new();
        let mut config = test_config("http://unused".into());
        config.symbols = vec!["CHIPUSD1".into()];
        config.spool_dir = dirs.spool.clone();
        let session_id = "session-spot-coherent-side";
        let producer_id = 3;
        let session_start_ns = now_ns().unwrap();
        let mut segment = Segment::create(config.segment_config(), session_start_ns).unwrap();
        let stream_types = config.stream_types();
        segment
            .write(
                "session_start",
                json!({
                    "session_id": session_id,
                    "market": config.market.as_str(),
                    "symbols": config.symbols.len(),
                    "websocket_shards": stream_types.len(),
                    "websocket_streams": stream_types.len(),
                    "stream_types": stream_types,
                }),
                session_start_ns,
            )
            .unwrap();

        let mut states = HashMap::from([(
            "CHIPUSD1".to_owned(),
            OrderBookState::new("CHIPUSD1", Market::Spot),
        )]);
        let coverage = config
            .stream_types()
            .iter()
            .map(|stream_type| vec![format!("chipusd1@{stream_type}")])
            .collect::<Vec<_>>();
        let mut budget = PendingBudget::new(10);
        let mut process_state = ProcessState::new(false);
        process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            session_id,
            Event::StreamCoverageVerified { shards: coverage },
            &mut process_state,
        )
        .unwrap();

        let snapshot_received_at_ns = now_ns().unwrap();
        process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            session_id,
            Event::Snapshot {
                received_at_ns: snapshot_received_at_ns,
                symbol: "CHIPUSD1".into(),
                generation: 0,
                request_started_at_ns: snapshot_received_at_ns.saturating_sub(1),
                snapshot: json!({
                    "lastUpdateId": 100,
                    "bids": [["0.02215", "1"]],
                    "asks": [["0.02216", "1"]],
                }),
            },
            &mut process_state,
        )
        .unwrap();

        let aggregate_received_at_ns = now_ns().unwrap();
        let aggregate_event_time_ms = aggregate_received_at_ns / 1_000_000 - 1;
        let aggregate = json!({
            "stream": "chipusd1@aggTrade",
            "data": {
                "e": "aggTrade",
                "E": aggregate_event_time_ms,
                "s": "CHIPUSD1",
                "a": 1,
                "f": 1,
                "l": 1,
                "p": "0.02215",
                "q": "1",
                "T": aggregate_event_time_ms,
                "m": false,
            },
        });
        let event = event_from_frame_for_shard(
            Market::Spot,
            aggregate,
            aggregate_received_at_ns,
            producer_id,
        )
        .unwrap();
        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                session_id,
                event,
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );

        // This is the exact observed Spot CHIPUSD1 payload: both absent-side
        // values are zero, so it remains a normal book_ticker event.
        let zero_book_ticker = json!({
            "stream": "chipusd1@bookTicker",
            "data": {
                "u": 14_756_445_u64,
                "s": "CHIPUSD1",
                "b": "0.02215000",
                "B": "3946.00000000",
                "a": "0.00000000",
                "A": "0.00000000",
            },
        });
        let zero_book_ticker_received_at_ns = now_ns().unwrap();
        let book_state_before_ticker = states["CHIPUSD1"].checkpoint(session_id).unwrap();
        assert_eq!(
            book_state_before_ticker.bids,
            vec![["0.02215".to_owned(), "1".to_owned()]]
        );
        let event = event_from_frame_for_shard(
            Market::Spot,
            zero_book_ticker,
            zero_book_ticker_received_at_ns,
            producer_id,
        )
        .unwrap();
        assert!(matches!(event, Event::BookTicker { .. }));
        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                session_id,
                event,
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );
        let book_state_after_ticker = states["CHIPUSD1"].checkpoint(session_id).unwrap();
        assert_eq!(book_state_after_ticker, book_state_before_ticker);

        let trade_received_at_ns = now_ns().unwrap();
        let trade_event_time_ms = trade_received_at_ns / 1_000_000 - 1;
        let trade = json!({
            "stream": "chipusd1@trade",
            "data": {
                "e": "trade",
                "E": trade_event_time_ms,
                "s": "CHIPUSD1",
                "t": 1,
                "p": "0.02215",
                "q": "1",
                "T": trade_event_time_ms,
                "m": false,
            },
        });
        let event =
            event_from_frame_for_shard(Market::Spot, trade, trade_received_at_ns, producer_id)
                .unwrap();
        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                session_id,
                event,
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );

        let depth_received_at_ns = now_ns().unwrap();
        let depth_event_time_ms = depth_received_at_ns / 1_000_000 - 1;
        let depth = json!({
            "stream": "chipusd1@depth@100ms",
            "data": {
                "e": "depthUpdate",
                "E": depth_event_time_ms,
                "T": depth_event_time_ms,
                "s": "CHIPUSD1",
                "U": 101,
                "u": 101,
                "b": [["0.02215", "2"]],
                "a": [],
            },
        });
        let event =
            event_from_frame_for_shard(Market::Spot, depth, depth_received_at_ns, producer_id)
                .unwrap();
        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                session_id,
                event,
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );

        let artifacts = close_segment(
            segment,
            &config,
            &states,
            session_id,
            "test",
            &process_state,
        )
        .unwrap()
        .expect("Spot contract segment must be non-empty");
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(&artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["event_types"]["book_ticker"], 1);
        assert_eq!(manifest["event_types"]["raw_trade"], 1);
        assert_eq!(manifest["event_types"]["agg_trade"], 1);
        assert_eq!(manifest["lob_continuity"]["sequence_gaps"], 0);
        assert_eq!(process_state.sequence_gaps, 0);

        let manifest_sha256 = sha256_file(&artifacts.manifest).unwrap();
        write_success_marker(&artifacts.data, &artifacts.sha256).unwrap();
        let trust = BinanceMarketTapeTrustAnchor::from_lower_hex(
            &artifacts.sha256,
            &manifest_sha256,
        )
        .unwrap();
        let triplet = BinanceMarketTapeTriplet {
            data: artifacts.data.clone(),
            manifest: artifacts.manifest.clone(),
            success: artifacts.success.clone(),
        };
        let sealed = seal_binance_market_tape_triplet(&triplet, &trust).unwrap();
        verify_binance_market_tape_for_strict_gate(vec![sealed]).unwrap();

        let mut fake = FakeOss::default();
        let outcome = upload_pending_blocking_with(&dirs.config(), false, &mut |command, timeout| {
            fake.run(&dirs.bucket, command, timeout)
        })
        .unwrap();
        assert_eq!(outcome.uploaded, 1);
        assert_eq!(outcome.retried, 0);
        assert_eq!(outcome.pending_batches, 0);
        assert!(outcome.failures.is_empty());
        assert_eq!(fake.uploads, 3);
        assert!(!artifacts.data.exists());
        assert!(!artifacts.manifest.exists());
        assert!(!artifacts.success.exists());
        assert!(files_with_suffix(&dirs.spool, UPLOADED_CLEANUP_SUFFIX)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn book_ticker_and_force_order_are_archived_without_sequence_state() {
        let root = env::temp_dir().join(format!(
            "monday-binance-book-ticker-{}",
            now_ns().unwrap()
        ));
        let mut config = test_config("http://unused".into());
        config.market = Market::Usdm;
        config.dataset = "usdm_all".into();
        config.spool_dir = root.clone();
        let mut states = HashMap::from([(
            "BTCUSDT".to_owned(),
            OrderBookState::new("BTCUSDT", Market::Usdm),
        )]);
        let mut budget = PendingBudget::new(1);
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);

        for frame in [book_ticker_frame, force_order_frame] {
            let received_at_ns = now_ns().unwrap();
            let event = event_from_frame(frame(received_at_ns), received_at_ns).unwrap();
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                event,
                &mut process_state,
            )
            .unwrap();
        }
        assert_eq!(segment.event_count("book_ticker"), 1);
        assert_eq!(segment.event_count("force_order"), 1);
        assert_eq!(process_state.sequence_gaps, 0);
        drop(segment);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn force_order_is_usdm_only() {
        let root = env::temp_dir().join(format!(
            "monday-binance-force-order-{}",
            now_ns().unwrap()
        ));
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.clone();
        let mut states = HashMap::from([(
            "BTCUSDT".to_owned(),
            OrderBookState::new("BTCUSDT", Market::Spot),
        )]);
        let mut budget = PendingBudget::new(1);
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        let received_at_ns = now_ns().unwrap();
        let event = event_from_frame(force_order_frame(received_at_ns), received_at_ns).unwrap();
        assert!(process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            event,
            &mut process_state,
        )
        .unwrap_err()
        .to_string()
        .contains("USD-M"));
        assert_eq!(segment.event_count("force_order"), 0);
        drop(segment);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stream_coverage_requires_the_v2_stream_types() {
        let states = HashMap::from([(
            "BTCUSDT".to_owned(),
            OrderBookState::new("BTCUSDT", Market::Usdm),
        )]);
        let stream_types = [
            "depth@100ms".to_owned(),
            "aggTrade".to_owned(),
            "trade".to_owned(),
            "bookTicker".to_owned(),
            "forceOrder".to_owned(),
        ];
        let shards = stream_types
            .iter()
            .map(|stream_type| vec![format!("btcusdt@{stream_type}")])
            .collect::<Vec<_>>();
        assert_eq!(
            validate_stream_coverage_shards(&shards, &states, &stream_types).unwrap(),
            5
        );
        let legacy_shards = vec![
            vec!["btcusdt@depth@100ms".to_owned()],
            vec!["btcusdt@aggTrade".to_owned()],
        ];
        assert!(validate_stream_coverage_shards(&legacy_shards, &states, &stream_types)
            .unwrap_err()
            .to_string()
            .contains("does not match the active catalog"));
        let duplicate_shards = vec![
            vec!["btcusdt@depth@100ms".to_owned()],
            vec!["btcusdt@depth@100ms".to_owned()],
        ];
        assert!(validate_stream_coverage_shards(&duplicate_shards, &states, &stream_types)
            .unwrap_err()
            .to_string()
            .contains("duplicate"));
    }

    #[test]
    fn non_depth_shards_do_not_gate_depth_health() {
        let mut process_state = ProcessState::new(true);
        process_state.mark_shard_disconnected(vec![
            "btcusdt@trade".into(),
            "btcusdt@bookTicker".into(),
        ]);
        assert!(!process_state.streams_healthy());
        // Raw trade and bookTicker shards carry no LOB state, so they must
        // not hold back depth-only checkpoint gating.
        assert!(process_state.depth_streams_healthy());
        process_state.mark_stream_observed("btcusdt@trade");
        assert!(!process_state.streams_healthy());
        process_state.mark_stream_observed("btcusdt@bookTicker");
        assert!(process_state.streams_healthy());
        assert!(process_state.depth_streams_healthy());

        process_state.mark_shard_disconnected(vec!["btcusdt@forceOrder".into()]);
        assert!(process_state.depth_streams_healthy());
    }

    #[test]
    fn depth_without_source_clock_is_rejected_before_archival() {
        let frame = json!({
            "stream": "btcusdt@depth@100ms",
            "data": {"e":"depthUpdate","s":"BTCUSDT","U":10,"u":11,"b":[],"a":[]}
        });
        assert!(event_from_frame(frame, now_ns().unwrap())
            .unwrap_err()
            .to_string()
            .contains("field E is missing"));
    }

    #[test]
    fn depth_gap_resyncs_only_the_affected_symbol() {
        let root = tempfile::Builder::new()
            .prefix("monday-depth-gap-epoch-test-")
            .tempdir()
            .unwrap();
        let mut config = test_config("http://unused".into());
        config.market = Market::Usdm;
        config.spool_dir = root.path().to_path_buf();
        let mut budget = PendingBudget::new(10);
        config.symbols = vec!["BTCUSDT".into(), "ETHUSDT".into()];
        let mut btc = OrderBookState::new("BTCUSDT", Market::Usdm);
        btc
            .install_snapshot(
                &json!({
                    "lastUpdateId": 11_075_153_756_947_u64,
                    "bids": [["100", "1"]],
                    "asks": [["101", "1"]]
                }),
                &mut budget,
            )
            .unwrap();
        let mut eth = OrderBookState::new("ETHUSDT", Market::Usdm);
        eth.install_snapshot(
            &json!({
                "lastUpdateId": 42_u64,
                "bids": [["200", "1"]],
                "asks": [["201", "1"]]
            }),
            &mut budget,
        )
        .unwrap();
        let mut states = HashMap::from([
            ("BTCUSDT".to_owned(), btc),
            ("ETHUSDT".to_owned(), eth),
        ]);
        let mut segment =
            Segment::create(config.segment_config(), 1_784_349_725_319_895_632).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        let received_at_ns = 1_784_349_725_538_670_685;
        let event = event_from_frame(
            json!({
                "stream": "btcusdt@depth@100ms",
                "data": {
                    "e": "depthUpdate",
                    "E": 1_784_349_725_538_u64,
                    "T": 1_784_349_725_538_u64,
                    "s": "BTCUSDT",
                    "U": 11_075_153_761_705_u64,
                    "u": 11_075_153_767_256_u64,
                    "pu": 11_075_153_761_591_u64,
                    "b": [],
                    "a": []
                }
            }),
            received_at_ns,
        )
        .unwrap();

        let action = process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            event,
            &mut process_state,
        )
        .unwrap();

        assert_eq!(
            action,
            ProcessAction::ResyncSnapshots(vec![SnapshotRequest {
                symbol: "BTCUSDT".into(),
                generation: 1,
            }])
        );
        assert!(!action.restarts_capture_session());
        assert!(!states["BTCUSDT"].synced);
        assert_eq!(states["BTCUSDT"].last_update_id(), None);
        assert!(states["ETHUSDT"].synced);
        assert_eq!(states["ETHUSDT"].last_update_id(), Some(42));
        assert_eq!(process_state.snapshot_generation("BTCUSDT"), 1);
        assert_eq!(process_state.snapshot_generation("ETHUSDT"), 0);
        assert_eq!(process_state.sequence_gaps, 0);
        assert_eq!(process_state.health_sequence_gaps(), 1);
        assert_eq!(process_state.health_sequence_gap_total(), 1);
        assert_eq!(segment.event_count("sequence_gap"), 1);
        assert!(!segment.is_replay_safe());

        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                Event::Snapshot {
                    received_at_ns: received_at_ns + 1,
                    symbol: "BTCUSDT".into(),
                    generation: 1,
                    request_started_at_ns: received_at_ns,
                    snapshot: json!({
                        "lastUpdateId": 11_075_153_767_256_u64,
                        "bids": [["100", "1"]],
                        "asks": [["101", "1"]]
                    }),
                },
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );
        assert!(states["BTCUSDT"].synced);
        assert!(states["BTCUSDT"].continuity_complete());
        assert_eq!(states["BTCUSDT"].last_update_id(), Some(11_075_153_767_256));
        assert_eq!(budget.count(), 0);
        assert_eq!(process_state.health_sequence_gaps(), 0);
        assert_eq!(process_state.health_sequence_gap_total(), 1);
        assert!(!segment.is_replay_safe());
    }

    #[test]
    fn depth_source_gap_resyncs_one_symbol_while_rollback_remains_fatal() {
        let root = tempfile::Builder::new()
            .prefix("monday-depth-source-gap-resync-test-")
            .tempdir()
            .unwrap();
        let mut config = test_config("http://unused".into());
        config.market = Market::Usdm;
        config.symbols = vec!["BTCUSDT".into(), "ETHUSDT".into()];
        config.spool_dir = root.path().to_path_buf();
        let mut budget = PendingBudget::new(10);
        let mut states = HashMap::new();
        for (symbol, last_update_id) in [("BTCUSDT", 100_u64), ("ETHUSDT", 42_u64)] {
            let mut state = OrderBookState::new(symbol, Market::Usdm);
            state
                .install_snapshot(
                    &json!({
                        "lastUpdateId":last_update_id,
                        "bids":[["100","1"]],
                        "asks":[["101","1"]]
                    }),
                    &mut budget,
                )
                .unwrap();
            states.insert(symbol.to_owned(), state);
        }
        let received_at_ns = 1_784_349_725_538_670_685;
        let mut segment =
            Segment::create(config.segment_config(), received_at_ns - 1_000_000).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        let depth_event = |first_update_id,
                           final_update_id,
                           previous_final_update_id,
                           event_time_ms,
                           received_at_ns| {
            Event::Diff {
                received_at_ns,
                frame: json!({
                    "symbol":"BTCUSDT",
                    "U":first_update_id,
                    "u":final_update_id,
                    "pu":previous_final_update_id,
                }),
                depth: Box::new(ValidatedDepth {
                    diff: DepthDiff {
                        symbol: "BTCUSDT".into(),
                        first_update_id,
                        final_update_id,
                        previous_update_id: previous_final_update_id,
                        bids: Vec::new(),
                        asks: Vec::new(),
                    },
                    source_clock: DepthSourceClock {
                        symbol: "BTCUSDT".into(),
                        first_update_id,
                        final_update_id,
                        previous_final_update_id,
                        event_time_ms,
                        transaction_time_ms: Some(event_time_ms),
                        received_at_ns,
                    },
                }),
            }
        };

        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                depth_event(101, 101, Some(100), 1_784_349_725_538, received_at_ns),
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );
        let action = process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            depth_event(
                103,
                103,
                Some(102),
                1_784_349_725_539,
                received_at_ns + 1,
            ),
            &mut process_state,
        )
        .unwrap();
        assert_eq!(
            action,
            ProcessAction::ResyncSnapshots(vec![SnapshotRequest {
                symbol: "BTCUSDT".into(),
                generation: 1,
            }])
        );
        assert!(!action.restarts_capture_session());
        assert!(!states["BTCUSDT"].synced);
        assert_eq!(states["ETHUSDT"].last_update_id(), Some(42));
        assert_eq!(process_state.health_sequence_gaps(), 1);
        assert_eq!(process_state.health_sequence_gap_total(), 1);

        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                Event::Snapshot {
                    received_at_ns: received_at_ns + 2,
                    symbol: "BTCUSDT".into(),
                    generation: 1,
                    request_started_at_ns: received_at_ns + 1,
                    snapshot: json!({
                        "lastUpdateId":103_u64,
                        "bids":[["100","1"]],
                        "asks":[["101","1"]]
                    }),
                },
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );
        assert_eq!(process_state.health_sequence_gaps(), 0);
        assert_eq!(process_state.health_sequence_gap_total(), 1);
        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                depth_event(
                    104,
                    104,
                    Some(103),
                    1_784_349_725_540,
                    received_at_ns + 3,
                ),
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );

        let error = process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            depth_event(
                105,
                105,
                Some(102),
                1_784_349_725_541,
                received_at_ns + 4,
            ),
            &mut process_state,
        )
        .unwrap_err();
        assert!(error.to_string().contains("previous-update rollback"));
        assert_eq!(process_state.sequence_gaps, 1);
        assert!(process_state.active_order_book_gaps.is_empty());
        assert_eq!(process_state.health_sequence_gap_total(), 2);
        assert_eq!(segment.event_count("sequence_gap"), 2);
        assert!(!segment.is_replay_safe());
    }

    #[test]
    fn pending_depth_gap_requests_a_new_snapshot_without_ending_the_session() {
        let root = tempfile::Builder::new()
            .prefix("monday-pending-depth-gap-resync-test-")
            .tempdir()
            .unwrap();
        let mut config = test_config("http://unused".into());
        config.market = Market::Usdm;
        config.symbols = vec!["BTCUSDT".into(), "ETHUSDT".into()];
        config.spool_dir = root.path().to_path_buf();
        let mut budget = PendingBudget::new(10);
        let mut btc = OrderBookState::new("BTCUSDT", Market::Usdm);
        btc.apply_diff(
            &DepthDiff {
                symbol: "BTCUSDT".into(),
                first_update_id: 201,
                final_update_id: 202,
                previous_update_id: Some(200),
                bids: Vec::new(),
                asks: Vec::new(),
            },
            &mut budget,
        )
        .unwrap();
        let mut eth = OrderBookState::new("ETHUSDT", Market::Usdm);
        eth.install_snapshot(
            &json!({
                "lastUpdateId": 42_u64,
                "bids": [["200", "1"]],
                "asks": [["201", "1"]]
            }),
            &mut budget,
        )
        .unwrap();
        let mut states = HashMap::from([
            ("BTCUSDT".to_owned(), btc),
            ("ETHUSDT".to_owned(), eth),
        ]);
        let received_at_ns = 1_784_349_725_538_670_685;
        let mut segment =
            Segment::create(config.segment_config(), received_at_ns - 1_000_000).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);

        let action = process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            Event::Snapshot {
                received_at_ns,
                symbol: "BTCUSDT".into(),
                generation: 0,
                request_started_at_ns: received_at_ns - 1_000_000,
                snapshot: json!({
                    "lastUpdateId": 100_u64,
                    "bids": [["100", "1"]],
                    "asks": [["101", "1"]]
                }),
            },
            &mut process_state,
        )
        .unwrap();

        assert_eq!(
            action,
            ProcessAction::ResyncSnapshots(vec![SnapshotRequest {
                symbol: "BTCUSDT".into(),
                generation: 1,
            }])
        );
        assert!(!action.restarts_capture_session());
        assert!(!states["BTCUSDT"].synced);
        assert_eq!(states["BTCUSDT"].last_update_id(), None);
        assert!(states["ETHUSDT"].synced);
        assert_eq!(states["ETHUSDT"].last_update_id(), Some(42));
        assert_eq!(process_state.snapshot_generation("BTCUSDT"), 1);
        assert_eq!(process_state.snapshot_generation("ETHUSDT"), 0);
        assert_eq!(process_state.sequence_gaps, 0);
        assert_eq!(process_state.health_sequence_gaps(), 1);
        assert_eq!(process_state.health_sequence_gap_total(), 1);
        assert_eq!(segment.event_count("sequence_gap"), 1);
        assert!(!segment.is_replay_safe());
    }

    #[test]
    fn non_sequence_order_book_error_remains_session_fatal() {
        let root = tempfile::Builder::new()
            .prefix("monday-non-sequence-order-book-error-test-")
            .tempdir()
            .unwrap();
        let mut config = test_config("http://unused".into());
        config.market = Market::Usdm;
        config.symbols = vec!["BTCUSDT".into()];
        config.spool_dir = root.path().to_path_buf();
        let received_at_ns = 1_784_349_725_538_670_685;
        let mut segment =
            Segment::create(config.segment_config(), received_at_ns - 1_000_000).unwrap();
        let mut states = HashMap::from([(
            "BTCUSDT".to_owned(),
            OrderBookState::new("BTCUSDT", Market::Usdm),
        )]);
        let mut budget = PendingBudget::new(10);
        let mut process_state = trusted_process_state(&config.symbols);

        let error = process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            Event::Snapshot {
                received_at_ns,
                symbol: "BTCUSDT".into(),
                generation: 0,
                request_started_at_ns: received_at_ns - 1_000_000,
                snapshot: json!({"bids":[["100","1"]],"asks":[["101","1"]]}),
            },
            &mut process_state,
        )
        .unwrap_err();

        assert!(error.to_string().contains("snapshot missing lastUpdateId"));
        assert_eq!(process_state.sequence_gaps, 1);
        assert_eq!(process_state.health_sequence_gaps(), 1);
        assert_eq!(process_state.health_sequence_gap_total(), 1);
        assert!(process_state.active_order_book_gaps.is_empty());
        assert_eq!(segment.event_count("sequence_gap"), 1);
        assert!(!segment.is_replay_safe());
    }

    #[test]
    fn all_catalog_excludes_non_spot_and_security_tokens_and_records_manifest_sets() {
        let catalog = parse_symbol_catalog(
            Market::Spot,
            &json!({"symbols":[
                {"symbol":"BTCUSDT","status":"TRADING","isSpotTradingAllowed":true,"permissionSets":[["SPOT"]]},
                {"symbol":"BLOCKEDUSDT","status":"TRADING","isSpotTradingAllowed":false,"permissionSets":[["SPOT"]]},
                {"symbol":"SECURITYUSDT","status":"TRADING","isSpotTradingAllowed":true,"permissionSets":[["SPOT","TRD_GRP_261"]]},
                {"symbol":"HALTEDUSDT","status":"BREAK","isSpotTradingAllowed":true,"permissionSets":[["SPOT"]]}
            ]}),
        )
        .unwrap();
        assert_eq!(catalog.symbols, ["BTCUSDT", "SECURITYUSDT"]);
        assert_eq!(catalog.security_token_symbols, ["SECURITYUSDT"]);
        assert_eq!(catalog.excluded_symbols, ["BLOCKEDUSDT"]);

        let mut config = test_config("http://unused".into());
        config.symbols = catalog.symbols;
        config.security_token_symbols = catalog.security_token_symbols;
        config.excluded_symbols =
            Arc::new(RwLock::new(catalog.excluded_symbols.into_iter().collect()));
        let manifest = config.segment_config();
        assert_eq!(manifest.security_token_symbols, ["SECURITYUSDT"]);
        assert_eq!(manifest.excluded_symbols, ["BLOCKEDUSDT"]);
    }

    #[tokio::test]
    async fn symbol_discovery_times_out_when_exchange_info_stalls() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request);
            thread::sleep(Duration::from_millis(250));
        });

        let started = Instant::now();
        let error = discover_symbols_with_timeout(
            Market::Spot,
            &format!("http://{address}"),
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(error.chain().any(|cause| {
            cause
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout)
        }));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn snapshot_retries_429_and_5xx_then_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for response in [
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 38\r\nConnection: close\r\n\r\n{\"lastUpdateId\":1,\"bids\":[],\"asks\":[]}",
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 2048];
                let _ = stream.read(&mut request).unwrap();
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let config = test_config(format!("http://{address}"));
        let (_shutdown_tx, mut shutdown) = watch::channel(false);
        let snapshot = fetch_snapshot(&reqwest::Client::new(), &config, "BTCUSDT", &mut shutdown)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot["lastUpdateId"], 1);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn snapshots_wait_until_every_websocket_subscription_set_is_verified() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicU64::new(0));
        let server_requests = requests.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).unwrap();
            server_requests.fetch_add(1, Ordering::SeqCst);
            let body = r#"{"lastUpdateId":1,"bids":[["100","1"]],"asks":[["101","1"]]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let config = Arc::new(test_config(format!("http://{address}")));
        let symbols = config.active_symbols();
        let rate_limiter = snapshot_rate_limiter(config.snapshot_requests_per_second);
        let (sender, mut receiver) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (connected_tx, _) = broadcast::channel(2);
        let (_pause_tx, pause_rx) = watch::channel(0_u64);
        let (_resume_tx, resume_rx) = watch::channel(0_u64);
        let (_resync_tx, resync_rx) = snapshot_resync_channel();
        let producer = tokio::spawn(produce_snapshots_after_streams_connect(
            SnapshotProducerParams {
                config,
                sender,
                shutdown: shutdown_rx,
                stream_connected: connected_tx.subscribe(),
                expected_shards: 2,
                producer_id: 2,
                rotation_pause: pause_rx,
                rotation_resume: resume_rx,
                symbols,
                resync_requests: resync_rx,
                announce_coverage: true,
                rate_limiter,
            },
        ));

        connected_tx
            .send(vec!["btcusdt@depth@100ms".into()])
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), receiver.recv())
                .await
                .is_err()
        );
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        connected_tx
            .send(vec!["btcusdt@aggTrade".into()])
            .unwrap();
        assert!(matches!(
            receiver.recv().await,
            Some(Event::StreamCoverageVerified { shards })
                if shards == vec![
                    vec!["btcusdt@aggTrade".to_owned()],
                    vec!["btcusdt@depth@100ms".to_owned()]
                ]
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(Event::Snapshot { .. })
        ));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert!(matches!(
            receiver.recv().await,
            Some(Event::InitialSnapshotsComplete)
        ));
        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            producer.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn initial_snapshot_completion_is_emitted_after_last_snapshot() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let body = r#"{"lastUpdateId":1,"bids":[["100","1"]],"asks":[["101","1"]]}"#;
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 2048];
                let _ = stream.read(&mut request).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let mut config = test_config(format!("http://{address}"));
        config.symbols = vec!["BTCUSDT".into(), "ETHUSDT".into()];
        config.snapshot_requests_per_second = 1_000.0;
        let (sender, mut receiver) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (_pause_tx, pause_rx) = watch::channel(0_u64);
        let (_resume_tx, resume_rx) = watch::channel(0_u64);
        let (_resync_tx, resync_rx) = snapshot_resync_channel();
        let symbols = config.active_symbols();
        let rate_limiter = snapshot_rate_limiter(config.snapshot_requests_per_second);
        let producer = tokio::spawn(produce_snapshots(SnapshotLoopParams {
            config: Arc::new(config),
            sender,
            shutdown: shutdown_rx,
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
            last_pause_epoch: 0,
            symbols,
            resync_requests: resync_rx,
            rate_limiter,
        }));

        assert!(matches!(
            receiver.recv().await,
            Some(Event::Snapshot { .. })
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(Event::Snapshot { .. })
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(Event::InitialSnapshotsComplete)
        ));
        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            producer.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn one_sided_initial_snapshot_is_explicitly_excluded() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for body in [
                r#"{"lastUpdateId":1,"bids":[],"asks":[["438.00","50.0"]]}"#,
                r#"{"lastUpdateId":1,"bids":[["100","1"]],"asks":[["101","1"]]}"#,
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 2048];
                let _ = stream.read(&mut request).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let mut config = test_config(format!("http://{address}"));
        config.symbols = vec!["SCRIDR".into(), "BTCUSDT".into()];
        config.snapshot_requests_per_second = 5.0;
        let (sender, mut receiver) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (_pause_tx, pause_rx) = watch::channel(0_u64);
        let (_resume_tx, resume_rx) = watch::channel(0_u64);
        let (_resync_tx, resync_rx) = snapshot_resync_channel();
        let symbols = config.active_symbols();
        let rate_limiter = snapshot_rate_limiter(config.snapshot_requests_per_second);

        let producer = tokio::spawn(produce_snapshots(SnapshotLoopParams {
            config: Arc::new(config),
            sender,
            shutdown: shutdown_rx,
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
            last_pause_epoch: 0,
            symbols,
            resync_requests: resync_rx,
            rate_limiter,
        }));

        match receiver.recv().await {
            Some(Event::ExcludeSymbol { symbol, reason }) => {
                assert_eq!(symbol, "SCRIDR");
                assert!(reason.contains("one-sided initial snapshot"));
            }
            event => panic!("expected explicit one-sided exclusion, got {event:?}"),
        }
        let exclusion_received = Instant::now();
        assert!(matches!(
            receiver.recv().await,
            Some(Event::Snapshot { symbol, .. }) if symbol == "BTCUSDT"
        ));
        assert!(exclusion_received.elapsed() >= Duration::from_millis(150));
        assert!(matches!(
            receiver.recv().await,
            Some(Event::InitialSnapshotsComplete)
        ));
        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            producer.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn pause_during_snapshot_fetch_acknowledges_rotation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let (first_request_tx, first_request_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 2048];
            assert!(first.read(&mut request).await.unwrap() > 0);
            let _ = first_request_tx.send(());
            let first_reader = tokio::spawn(async move {
                let mut ignored = [0_u8; 1];
                let _ = first.read(&mut ignored).await;
            });
            let (mut second, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 2048];
            assert!(second.read(&mut request).await.unwrap() > 0);
            let body = r#"{"lastUpdateId":1,"bids":[["100","1"]],"asks":[["101","1"]]}"#;
            second
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            first_reader.abort();
        });
        let mut config = test_config(format!("http://{address}"));
        config.snapshot_requests_per_second = 1_000.0;
        let (sender, mut receiver) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (pause_tx, pause_rx) = watch::channel(0_u64);
        let (resume_tx, resume_rx) = watch::channel(0_u64);
        let (_resync_tx, resync_rx) = snapshot_resync_channel();
        let symbols = config.active_symbols();
        let rate_limiter = snapshot_rate_limiter(config.snapshot_requests_per_second);
        let producer = tokio::spawn(produce_snapshots(SnapshotLoopParams {
            config: Arc::new(config),
            sender,
            shutdown: shutdown_rx,
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
            last_pause_epoch: 0,
            symbols,
            resync_requests: resync_rx,
            rate_limiter,
        }));

        first_request_rx.await.unwrap();
        pause_tx.send(1).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::RotationBarrier {
                producer_id: 0,
                epoch: 1
            })
        ));
        resume_tx.send(1).unwrap();
        assert!(matches!(
            receiver.recv().await,
            Some(Event::Snapshot { symbol, .. }) if symbol == "BTCUSDT"
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(Event::InitialSnapshotsComplete)
        ));
        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            producer.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn pause_during_snapshot_backoff_preserves_retry_deadline() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let (first_response_tx, first_response_rx) = tokio::sync::oneshot::channel();
        let (second_request_tx, second_request_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 2048];
            assert!(first.read(&mut request).await.unwrap() > 0);
            first
                .write_all(
                    b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 5\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                )
                .await
                .unwrap();
            first_response_tx.send(()).unwrap();

            let (mut second, _) = listener.accept().await.unwrap();
            assert!(second.read(&mut request).await.unwrap() > 0);
            let _ = second_request_tx.send(());
        });
        let mut config = test_config(format!("http://{address}"));
        config.snapshot_requests_per_second = 1_000.0;
        let (sender, mut receiver) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (pause_tx, pause_rx) = watch::channel(0_u64);
        let (resume_tx, resume_rx) = watch::channel(0_u64);
        let (_resync_tx, resync_rx) = snapshot_resync_channel();
        let symbols = config.active_symbols();
        let rate_limiter = snapshot_rate_limiter(config.snapshot_requests_per_second);
        let producer = tokio::spawn(produce_snapshots(SnapshotLoopParams {
            config: Arc::new(config),
            sender,
            shutdown: shutdown_rx,
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
            last_pause_epoch: 0,
            symbols,
            resync_requests: resync_rx,
            rate_limiter,
        }));

        first_response_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        pause_tx.send(1).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::RotationBarrier {
                producer_id: 0,
                epoch: 1
            })
        ));
        resume_tx.send(1).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(250), second_request_rx)
                .await
                .is_err(),
            "snapshot retry ignored Retry-After after a rotation pause"
        );

        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), producer)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            TaskExit::Stopped(None)
        ));
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn pause_during_snapshot_rate_slot_acknowledges_rotation() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 2048];
                let _ = stream.read(&mut request).unwrap();
                let body = r#"{"lastUpdateId":1,"bids":[["100","1"]],"asks":[["101","1"]]}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let mut config = test_config(format!("http://{address}"));
        config.symbols = vec!["BTCUSDT".into(), "ETHUSDT".into()];
        config.snapshot_requests_per_second = 0.5;
        let (sender, mut receiver) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (pause_tx, pause_rx) = watch::channel(0_u64);
        let (resume_tx, resume_rx) = watch::channel(0_u64);
        let (_resync_tx, resync_rx) = snapshot_resync_channel();
        let symbols = config.active_symbols();
        let rate_limiter = snapshot_rate_limiter(config.snapshot_requests_per_second);
        let producer = tokio::spawn(produce_snapshots(SnapshotLoopParams {
            config: Arc::new(config),
            sender,
            shutdown: shutdown_rx,
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
            last_pause_epoch: 0,
            symbols,
            resync_requests: resync_rx,
            rate_limiter,
        }));

        assert!(matches!(
            receiver.recv().await,
            Some(Event::Snapshot { symbol, .. }) if symbol == "BTCUSDT"
        ));
        pause_tx.send(1).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::RotationBarrier {
                producer_id: 0,
                epoch: 1
            })
        ));
        resume_tx.send(1).unwrap();
        assert!(matches!(
            receiver.recv().await,
            Some(Event::Snapshot { symbol, .. }) if symbol == "ETHUSDT"
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(Event::InitialSnapshotsComplete)
        ));
        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            producer.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        server.join().unwrap();
    }

    #[test]
    fn runtime_exclusion_requires_a_new_capture_session() {
        assert!(ProcessAction::Excluded.restarts_capture_session());
        assert!(!ProcessAction::None.restarts_capture_session());
        assert!(!ProcessAction::InitialSnapshotsComplete.restarts_capture_session());
        assert!(!ProcessAction::ResyncSnapshots(Vec::new()).restarts_capture_session());
    }

    #[tokio::test]
    async fn snapshot_resync_queue_keeps_only_the_latest_generation() {
        let (sender, mut receiver) = snapshot_resync_channel();
        sender
            .enqueue(SnapshotRequest {
                symbol: "BTCUSDT".into(),
                generation: 1,
            })
            .unwrap();
        sender
            .enqueue(SnapshotRequest {
                symbol: "BTCUSDT".into(),
                generation: 2,
            })
            .unwrap();

        assert_eq!(
            receiver.recv().await.unwrap(),
            vec![SnapshotRequest {
                symbol: "BTCUSDT".into(),
                generation: 2,
            }]
        );
    }

    #[test]
    fn reconnecting_shard_stays_unhealthy_until_market_data_returns() {
        let mut process_state = ProcessState::new(true);
        process_state.mark_shard_disconnected(vec![
            "btcusdt@depth@100ms".into(),
            "ethusdt@depth@100ms".into(),
            "btcusdt@aggTrade".into(),
            "ethusdt@aggTrade".into(),
        ]);
        assert!(!process_state.streams_healthy());
        assert!(!process_state.depth_streams_healthy());

        process_state.mark_stream_observed("btcusdt@aggTrade");
        assert!(!process_state.streams_healthy());
        assert!(!process_state.depth_streams_healthy());

        process_state.mark_stream_observed("btcusdt@depth@100ms");
        assert!(!process_state.streams_healthy());
        assert!(!process_state.depth_streams_healthy());

        process_state.mark_stream_observed("ethusdt@aggTrade");
        assert!(!process_state.streams_healthy());

        process_state.mark_stream_observed("ethusdt@depth@100ms");
        assert!(process_state.streams_healthy());
        assert!(process_state.depth_streams_healthy());
    }

    #[test]
    fn book_ticker_reconnect_does_not_restart_or_reset_lob_state() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut budget = PendingBudget::new(1);
        let mut state = OrderBookState::new("BTCUSDT", Market::Spot);
        state
            .install_snapshot(
                &json!({
                    "lastUpdateId": 100,
                    "bids": [["100", "1"]],
                    "asks": [["101", "1"]],
                }),
                &mut budget,
            )
            .unwrap();
        let last_update_id = state.last_update_id();
        let bridged = state.bridged;
        let mut states = HashMap::from([("BTCUSDT".to_owned(), state)]);
        let mut process_state = trusted_process_state(&config.symbols);
        let streams = vec!["btcusdt@bookTicker".into(), "ethusdt@bookTicker".into()];
        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                Event::StreamDisconnected {
                    streams: streams.clone(),
                    reason: "test".into(),
                },
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );
        assert!(!segment.is_replay_safe());
        let state = states.get("BTCUSDT").unwrap();
        assert!(state.synced);
        assert_eq!(state.bridged, bridged);
        assert_eq!(state.last_update_id(), last_update_id);

        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                Event::StreamReconnected { streams },
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );
        assert!(process_state.streams_healthy());
        let state = states.get("BTCUSDT").unwrap();
        assert!(state.synced);
        assert_eq!(state.bridged, bridged);
        assert_eq!(state.last_update_id(), last_update_id);
    }

    #[test]
    fn aggregate_trade_reconnect_does_not_restart_capture_session() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut states = HashMap::from([(
            "BTCUSDT".to_owned(),
            OrderBookState::new("BTCUSDT", Market::Spot),
        )]);
        let mut budget = PendingBudget::new(1);
        let mut process_state = trusted_process_state(&config.symbols);
        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                Event::StreamDisconnected {
                    streams: vec!["btcusdt@aggTrade".into()],
                    reason: "test".into(),
                },
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );
        assert!(!segment.is_replay_safe());

        assert_eq!(
            archive_first_btc_aggregate_trade(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                &mut process_state,
            ),
            ProcessAction::None
        );
        assert!(process_state.streams_healthy());
    }

    #[test]
    fn depth_reconnect_invalidates_only_affected_symbols_and_requests_local_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        config.symbols = vec!["BTCUSDT".into(), "ETHUSDT".into()];
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut budget = PendingBudget::new(4);
        let mut btc = OrderBookState::new("BTCUSDT", Market::Spot);
        btc.install_snapshot(
            &json!({
                "lastUpdateId": 100,
                "bids": [["100", "1"]],
                "asks": [["101", "1"]],
            }),
            &mut budget,
        )
        .unwrap();
        let mut eth = OrderBookState::new("ETHUSDT", Market::Spot);
        eth.install_snapshot(
            &json!({
                "lastUpdateId": 200,
                "bids": [["200", "1"]],
                "asks": [["201", "1"]],
            }),
            &mut budget,
        )
        .unwrap();
        let eth_last_update_id = eth.last_update_id();
        let mut states = HashMap::from([
            ("BTCUSDT".to_owned(), btc),
            ("ETHUSDT".to_owned(), eth),
        ]);
        let mut process_state = trusted_process_state(&config.symbols);
        let streams = vec!["btcusdt@depth@100ms".into()];

        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                Event::StreamDisconnected {
                    streams: streams.clone(),
                    reason: "test".into(),
                },
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );
        assert!(!states["BTCUSDT"].synced);
        assert_eq!(states["BTCUSDT"].last_update_id(), None);
        assert!(states["ETHUSDT"].synced);
        assert_eq!(states["ETHUSDT"].last_update_id(), eth_last_update_id);

        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                Event::StreamReconnected { streams },
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::ResyncSnapshots(vec![SnapshotRequest {
                symbol: "BTCUSDT".into(),
                generation: 1,
            }])
        );
    }

    #[test]
    fn stale_snapshot_generation_is_ignored_until_matching_resync_arrives() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut budget = PendingBudget::new(2);
        let mut state = OrderBookState::new("BTCUSDT", Market::Spot);
        state
            .install_snapshot(
                &json!({
                    "lastUpdateId": 100,
                    "bids": [["100", "1"]],
                    "asks": [["101", "1"]],
                }),
                &mut budget,
            )
            .unwrap();
        let mut states = HashMap::from([("BTCUSDT".to_owned(), state)]);
        let mut process_state = trusted_process_state(&config.symbols);
        let streams = vec!["btcusdt@depth@100ms".into()];
        process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            Event::StreamDisconnected {
                streams: streams.clone(),
                reason: "test".into(),
            },
            &mut process_state,
        )
        .unwrap();
        process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            Event::StreamReconnected { streams },
            &mut process_state,
        )
        .unwrap();

        assert_eq!(
            process_event(
                &config,
                &mut segment,
                &mut states,
                &mut budget,
                "session-1",
                Event::Snapshot {
                    received_at_ns: now_ns().unwrap(),
                    symbol: "BTCUSDT".into(),
                    generation: 0,
                    request_started_at_ns: now_ns().unwrap(),
                    snapshot: json!({
                        "lastUpdateId": 150,
                        "bids": [["100", "3"]],
                        "asks": [["101", "2"]],
                    }),
                },
                &mut process_state,
            )
            .unwrap(),
            ProcessAction::None
        );
        assert!(!states["BTCUSDT"].synced);
        assert_eq!(states["BTCUSDT"].last_update_id(), None);

        process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            Event::Snapshot {
                received_at_ns: now_ns().unwrap(),
                symbol: "BTCUSDT".into(),
                generation: 1,
                request_started_at_ns: now_ns().unwrap(),
                snapshot: json!({
                    "lastUpdateId": 151,
                    "bids": [["100", "4"]],
                    "asks": [["101", "5"]],
                }),
            },
            &mut process_state,
        )
        .unwrap();
        assert!(states["BTCUSDT"].synced);
        assert_eq!(states["BTCUSDT"].last_update_id(), Some(151));
        states.get_mut("BTCUSDT").unwrap().apply_diff(&DepthDiff {
            symbol:"BTCUSDT".into(),first_update_id:152,final_update_id:152,
            previous_update_id:None,bids:vec![],asks:vec![],
        }, &mut budget).unwrap();
        archive_first_btc_aggregate_trade(&config,&mut segment,&mut states,&mut budget,&mut process_state);
        assert!(!segment.is_replay_safe());
        let next = begin_segment_rotation(&mut segment,&config,&states,"session-1","scheduled",&process_state).unwrap();
        assert!(!segment.is_replay_safe(), "the disconnected interval must remain unsafe");
        assert!(next.is_replay_safe(), "a fully resynchronized boundary must recover the next interval");
    }

    #[tokio::test]
    async fn idle_snapshot_producer_acknowledges_rotation_and_handles_local_resync() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_requests = requests.clone();
        let server = thread::spawn(move || {
            let body = r#"{"lastUpdateId":1,"bids":[["100","1"]],"asks":[["101","1"]]}"#;
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 2048];
                let read = stream.read(&mut request).unwrap();
                let request_text = String::from_utf8_lossy(&request[..read]).into_owned();
                server_requests.lock().unwrap().push(request_text);
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let mut config = test_config(format!("http://{address}"));
        config.symbols = vec!["ETHUSDT".into()];
        config.snapshot_requests_per_second = 1_000.0;
        let (sender, mut receiver) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (pause_tx, pause_rx) = watch::channel(0_u64);
        let (resume_tx, resume_rx) = watch::channel(0_u64);
        let (resync_tx, resync_rx) = snapshot_resync_channel();
        let symbols = config.active_symbols();
        let rate_limiter = snapshot_rate_limiter(config.snapshot_requests_per_second);
        let producer = tokio::spawn(produce_snapshots(SnapshotLoopParams {
            config: Arc::new(config),
            sender,
            shutdown: shutdown_rx,
            producer_id: 0,
            rotation_pause: pause_rx,
            rotation_resume: resume_rx,
            last_pause_epoch: 0,
            symbols,
            resync_requests: resync_rx,
            rate_limiter,
        }));

        assert!(matches!(
            receiver.recv().await,
            Some(Event::Snapshot { symbol, generation, .. })
                if symbol == "ETHUSDT" && generation == 0
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(Event::InitialSnapshotsComplete)
        ));

        pause_tx.send(1).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(Event::RotationBarrier {
                producer_id: 0,
                epoch: 1
            })
        ));
        resume_tx.send(1).unwrap();

        resync_tx
            .enqueue(SnapshotRequest {
                symbol: "BTCUSDT".into(),
                generation: 1,
            })
            .unwrap();
        assert!(matches!(
            receiver.recv().await,
            Some(Event::Snapshot { symbol, generation, .. })
                if symbol == "BTCUSDT" && generation == 1
        ));

        shutdown_tx.send(true).unwrap();
        assert!(matches!(
            producer.await.unwrap().unwrap(),
            TaskExit::Stopped(None)
        ));
        server.join().unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("symbol=ETHUSDT"));
        assert!(requests[1].contains("symbol=BTCUSDT"));
    }

    #[tokio::test]
    async fn invalid_snapshot_is_not_retried_and_becomes_persistent_manifest_exclusion() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let body = "{\"code\":-1121,\"msg\":\"Invalid symbol.\"}";
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).unwrap();
            write!(
                stream,
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let root = env::temp_dir().join(format!("monday-exclusion-test-{}", now_ns().unwrap()));
        let mut config = test_config(format!("http://{address}"));
        config.spool_dir = root.clone();
        config.symbols = vec!["BTCUSDT".into(), "BADUSDT".into()];
        let (_shutdown_tx, mut shutdown) = watch::channel(false);
        let error = fetch_snapshot(&reqwest::Client::new(), &config, "BADUSDT", &mut shutdown)
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<SnapshotUnavailable>().is_some());
        server.join().unwrap();

        if Command::new("zstd").arg("--version").output().is_err() {
            return;
        }
        let mut states = config
            .active_symbols()
            .into_iter()
            .map(|symbol| (symbol.clone(), OrderBookState::new(symbol, Market::Spot)))
            .collect::<HashMap<_, _>>();
        let mut budget = PendingBudget::new(10);
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        let action = process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            Event::ExcludeSymbol {
                symbol: "BADUSDT".into(),
                reason: error.to_string(),
            },
            &mut process_state,
        )
        .unwrap();
        assert_eq!(action, ProcessAction::Excluded);
        assert_eq!(config.active_symbols(), ["BTCUSDT"]);
        assert!(config.is_excluded("BADUSDT"));
        assert!(!states.contains_key("BADUSDT"));

        let artifacts = close_segment(
            segment,
            &config,
            &states,
            "session-1",
            "test",
            &trusted_process_state(&config.symbols),
        )
        .unwrap()
        .unwrap();
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["symbols"], json!(["BTCUSDT"]));
        assert_eq!(manifest["excluded_symbols"], json!(["BADUSDT"]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn retry_after_backoff_stops_immediately_on_shutdown() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let response = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).unwrap();
            stream.write_all(response.as_bytes()).unwrap();
        });
        let config = test_config(format!("http://{address}"));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            fetch_snapshot(
                &reqwest::Client::new(),
                &config,
                "BTCUSDT",
                &mut shutdown_rx,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        shutdown_tx.send(true).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("shutdown must beat 60s Retry-After")
            .unwrap()
            .unwrap();
        assert!(result.is_none());
        server.join().unwrap();
    }

    #[test]
    fn sync_and_process_watchdogs_trip_only_after_deadline() {
        let states = HashMap::from([(
            "BTCUSDT".into(),
            OrderBookState::new("BTCUSDT", Market::Spot),
        )]);
        let now = Instant::now();
        assert!(!sync_timed_out(
            &states,
            Some(now + Duration::from_secs(1)),
            now
        ));
        assert!(sync_timed_out(
            &states,
            Some(now - Duration::from_millis(1)),
            now
        ));
        assert!(!process_watchdog_expired(
            1_000,
            181_000,
            Duration::from_secs(180)
        ));
        assert!(process_watchdog_expired(
            1_000,
            181_001,
            Duration::from_secs(180)
        ));
    }

    #[test]
    fn process_watchdog_trips_stalled_consumer_with_fresh_arrivals() {
        let watchdog = armed_watchdog();
        watchdog
            .inner
            .last_processed_ms
            .store(1_000, Ordering::Relaxed);
        watchdog
            .inner
            .last_data_ms
            .store(181_000, Ordering::Relaxed);
        assert!(!watchdog.try_begin_exit_at(181_000, Duration::from_secs(180)));
        assert!(watchdog.try_begin_exit_at(181_001, Duration::from_secs(180)));
        assert_eq!(watchdog.state(), ProcessWatchdogState::Firing);
    }

    #[test]
    fn process_watchdog_trips_before_first_event_is_consumed() {
        let watchdog = armed_watchdog();
        watchdog.reset_session_diagnostics(&[]);
        watchdog
            .inner
            .consumer_started_ms
            .store(1_000, Ordering::Relaxed);
        watchdog
            .inner
            .last_data_ms
            .store(181_000, Ordering::Relaxed);
        assert_eq!(
            watchdog.inner.last_processed_ms.load(Ordering::Relaxed),
            UNKNOWN_ELAPSED_MS
        );
        assert!(!watchdog.try_begin_exit_at(181_000, Duration::from_secs(180)));
        assert!(watchdog.try_begin_exit_at(181_001, Duration::from_secs(180)));
    }

    #[test]
    fn process_watchdog_accepts_progress_but_still_trips_arrival_silence() {
        let watchdog = armed_watchdog();
        watchdog
            .inner
            .last_data_ms
            .store(181_000, Ordering::Relaxed);
        watchdog
            .inner
            .last_processed_ms
            .store(181_000, Ordering::Relaxed);
        assert!(!watchdog.try_begin_exit_at(181_001, Duration::from_secs(180)));
        watchdog.inner.last_data_ms.store(1_000, Ordering::Relaxed);
        assert!(watchdog.try_begin_exit_at(181_001, Duration::from_secs(180)));
    }

    #[test]
    fn process_watchdog_shutdown_disarms_the_consumer_deadline() {
        let watchdog = armed_watchdog();
        watchdog
            .inner
            .last_processed_ms
            .store(1_000, Ordering::Relaxed);
        watchdog
            .inner
            .last_data_ms
            .store(181_000, Ordering::Relaxed);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        assert!(publish_global_shutdown(&shutdown_tx, &watchdog));
        assert!(*shutdown_rx.borrow());
        assert!(!watchdog.try_begin_exit_at(181_001, Duration::from_secs(180)));
    }

    #[test]
    fn process_watchdog_recovery_stops_after_success_and_failure() {
        for fail in [false, true] {
            let mut observed = None;
            let result = with_recovery_watchdog(Duration::from_secs(180), |watchdog| {
                observed = Some(watchdog.clone());
                assert_eq!(watchdog.state(), ProcessWatchdogState::Armed);
                assert_eq!(
                    watchdog.inner.consumer_started_ms.load(Ordering::Relaxed),
                    UNKNOWN_ELAPSED_MS
                );
                if fail {
                    anyhow::bail!("recovery failed closed");
                }
                Ok(17)
            });
            assert_eq!(observed.unwrap().state(), ProcessWatchdogState::Stopped);
            if fail {
                assert_eq!(result.unwrap_err().to_string(), "recovery failed closed");
            } else {
                assert_eq!(result.unwrap(), 17);
            }
        }
    }

    #[test]
    fn process_watchdog_recovery_progress_does_not_require_a_consumer() {
        let watchdog = armed_watchdog();
        watchdog
            .inner
            .last_data_ms
            .store(181_000, Ordering::Relaxed);
        assert!(!watchdog.try_begin_exit_at(181_001, Duration::from_secs(180)));
        assert!(watchdog.try_begin_exit_at(361_001, Duration::from_secs(180)));
    }

    // Run the exit path in a child so exit(75) cannot terminate the test runner.
    #[test]
    fn process_watchdog_exit_child() {
        let Ok(mode) = env::var("MONDAY_WATCHDOG_TEST_CHILD") else {
            return;
        };
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::ERROR)
            .with_ansi(false)
            .without_time()
            .init();
        if mode == "recovery" {
            let _: anyhow::Result<()> = with_recovery_watchdog(Duration::from_millis(40), |_| {
                // Recovery has not returned and cannot refresh progress.
                let (_sender, receiver) = std::sync::mpsc::channel::<()>();
                receiver.recv().unwrap();
                Ok(())
            });
        } else {
            let shards = vec![
                StreamShard {
                    url: "wss://first".into(),
                    streams: BTreeSet::from(["btcusdt@trade".into()]),
                },
                StreamShard {
                    url: "wss://second".into(),
                    streams: BTreeSet::from(["ethusdt@trade".into()]),
                },
            ];
            let watchdog = ProcessWatchdog::start(
                Duration::from_millis(40),
                Arc::new(ProducerDiagnostics::new(&shards)),
            )
            .unwrap();
            watchdog.reset_session_diagnostics(&shards);
            if mode == "consumer" {
                watchdog.mark_processed();
            }
            loop {
                for producer_id in 0..shards.len() {
                    watchdog.mark_data_for(producer_id);
                    watchdog.mark_enqueued_for(producer_id);
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        panic!("watchdog did not terminate the stalled process");
    }

    fn watchdog_child_output(mode: &str) -> std::process::Output {
        // nosemgrep: rust.lang.security.current-exe.current-exe
        let test_binary = env::current_exe().unwrap();
        let mut child = Command::new(test_binary)
            .args([
                "--exact",
                "tests::process_watchdog_exit_child",
                "--nocapture",
            ])
            .env("MONDAY_WATCHDOG_TEST_CHILD", mode)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if child.try_wait().unwrap().is_some() {
                return child.wait_with_output().unwrap();
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                let output = child.wait_with_output().unwrap();
                panic!("watchdog child {mode} exceeded its deadline: {output:?}");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn process_watchdog_exits_75_while_recovery_is_blocked() {
        let output = watchdog_child_output("recovery");
        assert_eq!(output.status.code(), Some(75));
        assert!(String::from_utf8(output.stdout)
            .unwrap()
            .contains("process watchdog exiting after market-data stall"));
    }

    #[test]
    fn process_watchdog_flushes_all_producer_diagnostics_before_exit_75() {
        for mode in ["consumer", "first-event"] {
            let output = watchdog_child_output(mode);
            assert_eq!(output.status.code(), Some(75));
            let logs = String::from_utf8(output.stdout).unwrap();
            assert!(
                logs.contains("process watchdog exiting after market-data stall"),
                "{logs}"
            );
            assert_eq!(
                logs.matches("process watchdog producer diagnostic").count(),
                2,
                "{logs}"
            );
            for expected in [
                "producer_id=0",
                "producer_id=1",
                "wss://first",
                "wss://second",
                "btcusdt@trade",
                "ethusdt@trade",
            ] {
                assert!(logs.contains(expected), "missing {expected}: {logs}");
            }
            assert!(
                logs.contains(if mode == "consumer" {
                    "processed_age_ms=Some("
                } else {
                    "processed_age_ms=None"
                }),
                "{logs}"
            );
        }
    }

    #[test]
    fn producer_watchdog_diagnostics_identify_stale_producer() {
        let shards = vec![
            StreamShard {
                url: "wss://first".into(),
                streams: BTreeSet::from(["btcusdt@trade".into()]),
            },
            StreamShard {
                url: "wss://second".into(),
                streams: BTreeSet::from(["ethusdt@trade".into()]),
            },
        ];
        let diagnostics = ProducerDiagnostics::new(&shards);
        diagnostics.mark_received_at(0, 900);
        diagnostics.mark_enqueued_at(0, 910);
        diagnostics.mark_received_at(1, 100);
        diagnostics.mark_enqueued_at(1, 110);

        let snapshots = diagnostics.snapshot_at(1_000);
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].producer_id, 0);
        assert_eq!(snapshots[0].url, "wss://first");
        assert_eq!(snapshots[0].streams, vec!["btcusdt@trade"]);
        assert_eq!(snapshots[0].frame_age_ms, Some(100));
        assert_eq!(snapshots[0].enqueued_age_ms, Some(90));
        assert_eq!(snapshots[1].producer_id, 1);
        assert_eq!(snapshots[1].url, "wss://second");
        assert_eq!(snapshots[1].frame_age_ms, Some(900));
        assert_eq!(snapshots[1].enqueued_age_ms, Some(890));
    }

    #[test]
    fn producer_watchdog_diagnostics_refresh_metadata_per_session() {
        let first = vec![StreamShard {
            url: "wss://first".into(),
            streams: BTreeSet::from(["btcusdt@trade".into()]),
        }];
        let second = vec![StreamShard {
            url: "wss://second".into(),
            streams: BTreeSet::from(["ethusdt@bookTicker".into()]),
        }];
        let diagnostics = ProducerDiagnostics::new(&first);
        diagnostics.mark_received_at(0, 100);
        diagnostics.reset(&second);

        let snapshots = diagnostics.snapshot_at(250);
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].url, "wss://second");
        assert_eq!(snapshots[0].streams, vec!["ethusdt@bookTicker"]);
        assert_eq!(snapshots[0].frame_age_ms, None);
        assert_eq!(snapshots[0].enqueued_age_ms, None);
    }

    #[test]
    fn producer_watchdog_diagnostics_expose_queue_full_after_enqueue() {
        let shards = vec![StreamShard {
            url: "wss://first".into(),
            streams: BTreeSet::from(["btcusdt@trade".into()]),
        }];
        let diagnostics = ProducerDiagnostics::new(&shards);
        diagnostics.mark_received_at(0, 100);
        let (sender, _receiver) = mpsc::channel(1);
        sender.try_send(()).unwrap();

        let watchdog = ProcessWatchdog::new_state();
        watchdog.record_queue_health(QueueHealth::from_sender(&sender));
        let snapshots = diagnostics.snapshot_at(250);
        assert_eq!(snapshots[0].frame_age_ms, Some(150));
        assert_eq!(snapshots[0].enqueued_age_ms, None);
        let queue = QueueHealth::from_sender(&sender);
        assert_eq!(queue.remaining_capacity, 0);
        assert!(queue.saturated);
        assert_eq!(
            watchdog
                .inner
                .queue_remaining_capacity
                .load(Ordering::Relaxed),
            0
        );
        assert_eq!(watchdog.inner.queue_saturated.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn process_watchdog_reset_preserves_unknown_processed_age() {
        let watchdog = ProcessWatchdog::new_state();
        assert_eq!(
            watchdog.inner.last_processed_ms.load(Ordering::Relaxed),
            UNKNOWN_ELAPSED_MS
        );
        watchdog.mark_processed();
        assert_ne!(
            watchdog.inner.last_processed_ms.load(Ordering::Relaxed),
            UNKNOWN_ELAPSED_MS
        );
        watchdog.reset_session_diagnostics(&[]);
        assert_eq!(
            watchdog.inner.last_processed_ms.load(Ordering::Relaxed),
            UNKNOWN_ELAPSED_MS
        );
        assert_eq!(elapsed_age(UNKNOWN_ELAPSED_MS, 250), None);
    }

    #[test]
    fn producer_watchdog_diagnostics_keep_all_silent_producers_visible() {
        let shards = vec![
            StreamShard {
                url: "wss://first".into(),
                streams: BTreeSet::from(["btcusdt@trade".into()]),
            },
            StreamShard {
                url: "wss://second".into(),
                streams: BTreeSet::from(["ethusdt@trade".into()]),
            },
        ];
        let snapshots = ProducerDiagnostics::new(&shards).snapshot_at(1_000);
        assert_eq!(snapshots.len(), 2);
        assert!(snapshots
            .iter()
            .all(|snapshot| snapshot.frame_age_ms.is_none()));
        assert!(snapshots
            .iter()
            .all(|snapshot| snapshot.enqueued_age_ms.is_none()));
    }

    fn armed_watchdog() -> ProcessWatchdog {
        let watchdog = ProcessWatchdog::new_state();
        watchdog.inner.last_data_ms.store(1_000, Ordering::Relaxed);
        assert!(watchdog.arm());
        watchdog
    }

    #[tokio::test]
    async fn global_shutdown_receiver_observes_a_disarmed_watchdog() {
        let watchdog = armed_watchdog();
        let observed_watchdog = watchdog.clone();
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let receiver = tokio::spawn(async move {
            shutdown_rx
                .changed()
                .await
                .expect("observe global shutdown");
            assert!(*shutdown_rx.borrow());
            assert_eq!(observed_watchdog.state(), ProcessWatchdogState::Disarmed);
            assert!(!observed_watchdog.try_begin_exit_at(181_001, Duration::from_secs(180)));
        });

        assert!(publish_global_shutdown(&shutdown_tx, &watchdog));
        receiver.await.expect("join shutdown observer");
    }

    #[test]
    fn shutdown_disarm_and_watchdog_firing_are_one_atomic_race() {
        for _ in 0..32 {
            let watchdog = armed_watchdog();
            let publisher_watchdog = watchdog.clone();
            let firing_watchdog = watchdog.clone();
            let barrier = Arc::new(Barrier::new(3));
            let publisher_barrier = barrier.clone();
            let firing_barrier = barrier.clone();
            let (shutdown_tx, shutdown_rx) = watch::channel(false);

            let publisher = thread::spawn(move || {
                publisher_barrier.wait();
                publish_global_shutdown(&shutdown_tx, &publisher_watchdog)
            });
            let firing = thread::spawn(move || {
                firing_barrier.wait();
                firing_watchdog.try_begin_exit_at(181_001, Duration::from_secs(180))
            });
            barrier.wait();

            let published = publisher.join().expect("join shutdown publisher");
            let claimed_exit = firing.join().expect("join watchdog firing claimant");
            assert_ne!(published, claimed_exit);
            assert_eq!(*shutdown_rx.borrow(), published);
            assert_eq!(
                watchdog.state(),
                if published {
                    ProcessWatchdogState::Disarmed
                } else {
                    ProcessWatchdogState::Firing
                }
            );
        }
    }

    #[tokio::test]
    async fn changed_catalog_closes_only_the_current_generation_without_process_shutdown() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://[::1".into());
        config.dynamic_symbols = true;
        config.symbols = vec!["BAD\nSYMBOL".into()]; // invalid producer URLs avoid external sockets
        config.spool_dir = root.path().to_owned();
        let catalog = SymbolCatalog { symbols:vec!["BTCUSDT".into()],security_token_symbols:vec![],excluded_symbols:vec![] };
        let (catalog_tx, mut catalog_rx) = watch::channel(None);
        catalog_tx.send(Some(catalog.clone())).unwrap();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let watchdog = armed_watchdog();
        let result = tokio::time::timeout(Duration::from_secs(5),
            run_session(Arc::new(config),shutdown_rx.clone(),watchdog.clone(),&mut catalog_rx))
            .await.unwrap().unwrap();
        assert_eq!(result,Some(catalog));
        assert!(!*shutdown_rx.borrow());
        assert_eq!(watchdog.state(),ProcessWatchdogState::Armed);
        let manifests=files_with_suffix(root.path(),".manifest.json").unwrap();
        assert_eq!(manifests.len(),1);
        let manifest:Value=serde_json::from_reader(std::fs::File::open(&manifests[0]).unwrap()).unwrap();
        assert_eq!(manifest["has_replay_safe_checkpoint"],false);
    }

    #[tokio::test]
    async fn run_session_task_failure_keeps_watchdog_armed_for_reconnect() {
        let watchdog = armed_watchdog();
        let spool_dir = env::temp_dir().join(format!(
            "monday-watchdog-reconnect-test-{}",
            now_ns().unwrap()
        ));
        std::fs::create_dir_all(&spool_dir).unwrap();
        let mut config = test_config("http://[::1".into());
        // The newline makes the websocket URL invalid while the malformed REST
        // base makes the snapshot task fail too. Both failures happen only
        // after run_session has created its segment and spawned its producers.
        config.symbols = vec!["BAD\nSYMBOL".into()];
        config.spool_dir = spool_dir.clone();
        config.snapshot_retry_attempts = 1;
        let config = Arc::new(config);

        for attempt in 1..=2 {
            let (_shutdown_tx, shutdown_rx) = watch::channel(false);
            let (_catalog_tx, mut catalog_rx) = watch::channel(None);
            let error = tokio::time::timeout(Duration::from_secs(5), async {
                run_session(config.clone(), shutdown_rx, watchdog.clone(), &mut catalog_rx).await
            })
            .await
            .unwrap_or_else(|_| panic!("session attempt {attempt} did not fail promptly"))
            .expect_err("invalid producers must return to the reconnect loop");
            assert!(!error.to_string().is_empty());
            assert_eq!(watchdog.state(), ProcessWatchdogState::Armed);
        }

        std::fs::remove_dir_all(spool_dir).unwrap();
        assert!(watchdog.try_begin_exit_at(181_001, Duration::from_secs(180)));
    }

    #[test]
    fn snapshot_only_silent_symbol_closes_replay_unsafe() {
        assert!(Command::new("zstd")
            .arg("--version")
            .output()
            .expect("zstd is required for segment lifecycle tests")
            .status
            .success());
        let root = env::temp_dir().join(format!("monday-silent-symbol-test-{}", now_ns().unwrap()));
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.clone();
        config.symbols = vec!["BTCUSDT".into(), "TUSDUSDT".into()];
        let mut silent = OrderBookState::new("TUSDUSDT", Market::Spot);
        let mut bridged = OrderBookState::new("BTCUSDT", Market::Spot);
        let mut budget = PendingBudget::new(2);
        silent
            .install_snapshot(
                &json!({
                    "lastUpdateId": 100,
                    "bids": [["1", "1"]],
                    "asks": [["2", "1"]]
                }),
                &mut budget,
            )
            .unwrap();
        bridged
            .install_snapshot(
                &json!({
                    "lastUpdateId": 100,
                    "bids": [["100", "1"]],
                    "asks": [["102", "1"]]
                }),
                &mut budget,
            )
            .unwrap();
        bridged
            .apply_diff(
                &DepthDiff {
                    symbol: "BTCUSDT".into(),
                    first_update_id: 101,
                    final_update_id: 101,
                    previous_update_id: None,
                    bids: vec![["100".into(), "2".into()]],
                    asks: vec![],
                },
                &mut budget,
            )
            .unwrap();
        assert!(silent.synced);
        assert!(!silent.bridged);
        assert!(bridged.synced);
        assert!(bridged.bridged);
        let mut states = HashMap::from([
            ("BTCUSDT".to_owned(), bridged),
            ("TUSDUSDT".to_owned(), silent),
        ]);

        assert!(!sync_timed_out(
            &states,
            Some(Instant::now() - Duration::from_secs(1)),
            Instant::now(),
        ));

        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        archive_first_btc_aggregate_trade(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            &mut process_state,
        );
        let artifacts = close_segment(
            segment,
            &config,
            &states,
            "session-1",
            "test",
            &process_state,
        )
        .unwrap()
        .unwrap();
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["has_replay_safe_checkpoint"], false);
        assert_eq!(manifest["snapshot_ready_count"], 2);
        assert_eq!(manifest["bridged_count"], 1);
        assert_eq!(manifest["snapshot_only_symbols"], json!(["TUSDUSDT"]));
        assert_eq!(manifest["all_symbols_bridged"], false);
        let output = Command::new("zstd")
            .args(["-q", "-d", "-c"])
            .arg(artifacts.data)
            .output()
            .unwrap();
        assert!(output.status.success());
        let checkpoint = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| event["symbol"] == "TUSDUSDT")
            .unwrap();
        assert_eq!(checkpoint["type"], "checkpoint");
        assert_eq!(checkpoint["replay_safe"], false);
        assert_eq!(checkpoint["synced"], true);
        assert_eq!(checkpoint["bridged"], false);

        write_health(
            &root,
            LobHealthReport {
                market: config.market,
                dataset: &config.dataset,
                session_id: "session-1",
                status: "synced",
                sequence_gaps: 0,
                sequence_gap_total: 0,
                pending_upload_segments: 1,
                queue: QueueHealth {
                    capacity: 1,
                    remaining_capacity: 1,
                    saturated: false,
                },
                states: &states,
            },
        )
        .unwrap();
        let health: Value =
            serde_json::from_reader(std::fs::File::open(root.join("health.json")).unwrap())
                .unwrap();
        assert_eq!(health["snapshot_ready_count"], 2);
        assert_eq!(health["bridged_count"], 1);
        assert_eq!(health["snapshot_only_symbols"], json!(["TUSDUSDT"]));
        assert_eq!(health["all_symbols_bridged"], false);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trusted_epoch_without_aggregate_trade_closes_replay_unsafe() {
        assert!(Command::new("zstd")
            .arg("--version")
            .output()
            .expect("zstd is required for segment lifecycle tests")
            .status
            .success());
        let root = env::temp_dir().join(format!(
            "monday-untrusted-market-tape-test-{}",
            now_ns().unwrap()
        ));
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.clone();
        config.symbols = vec!["BTCUSDT".into()];
        let mut bridged = OrderBookState::new("BTCUSDT", Market::Spot);
        let mut budget = PendingBudget::new(1);
        bridged
            .install_snapshot(
                &json!({
                    "lastUpdateId": 100,
                    "bids": [["100", "1"]],
                    "asks": [["102", "1"]]
                }),
                &mut budget,
            )
            .unwrap();
        bridged
            .apply_diff(
                &DepthDiff {
                    symbol: "BTCUSDT".into(),
                    first_update_id: 101,
                    final_update_id: 101,
                    previous_update_id: None,
                    bids: vec![["100".into(), "2".into()]],
                    asks: vec![],
                },
                &mut budget,
            )
            .unwrap();
        let states = HashMap::from([("BTCUSDT".to_owned(), bridged)]);
        let segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let artifacts = close_segment(
            segment,
            &config,
            &states,
            "session-1",
            "test",
            &trusted_process_state(&config.symbols),
        )
        .unwrap()
        .unwrap();
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(&artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["has_replay_safe_checkpoint"], false);
        let output = Command::new("zstd")
            .args(["-q", "-d", "-c"])
            .arg(artifacts.data)
            .output()
            .unwrap();
        assert!(output.status.success());
        let checkpoint = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| event["type"] == "checkpoint")
            .unwrap();
        assert_eq!(checkpoint["replay_safe"], false);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn verified_trade_stream_with_one_real_trade_certifies_static_symbols() {
        let root = tempfile::Builder::new()
            .prefix("monday-per-symbol-aggregate-trade-test-")
            .tempdir()
            .unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        config.symbols = vec!["BTCUSDT".into(), "ETHUSDT".into()];
        let mut budget = PendingBudget::new(2);
        let mut states = HashMap::new();
        for symbol in &config.symbols {
            let mut state = OrderBookState::new(symbol, Market::Spot);
            state.verify_stream_coverage();
            state
                .install_snapshot(
                    &json!({
                        "lastUpdateId": 100,
                        "bids": [["100", "1"]],
                        "asks": [["102", "1"]]
                    }),
                    &mut budget,
                )
                .unwrap();
            if symbol == "BTCUSDT" {
                state
                    .apply_diff(
                        &DepthDiff {
                            symbol: symbol.clone(),
                            first_update_id: 101,
                            final_update_id: 101,
                            previous_update_id: None,
                            bids: vec![["100".into(), "2".into()]],
                            asks: vec![],
                        },
                        &mut budget,
                    )
                    .unwrap();
            }
            states.insert(symbol.clone(), state);
        }

        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let segment_start = segment.start_ns;
        write_checkpoints(
            &mut segment,
            &states,
            "session-1",
            "segment_open",
            true,
            segment_start,
        )
        .unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        archive_first_btc_aggregate_trade(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            &mut process_state,
        );
        let artifacts = close_segment(
            segment,
            &config,
            &states,
            "session-1",
            "test",
            &process_state,
        )
        .unwrap()
        .unwrap();
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(&artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["has_replay_safe_checkpoint"], true);
        assert!(manifest["trade_summaries"].get("ETHUSDT").is_none());
        assert_eq!(manifest["lob_continuity"]["missing_symbols"], json!([]));
        assert_eq!(
            manifest["lob_continuity"]["symbols"]["ETHUSDT"]["diff_count"],
            0
        );
        assert_eq!(
            manifest["lob_continuity"]["symbols"]["ETHUSDT"]["stream_coverage_verified"],
            true
        );

        let output = Command::new("zstd")
            .args(["-q", "-d", "-c"])
            .arg(artifacts.data)
            .output()
            .unwrap();
        assert!(output.status.success());
        let eth_checkpoint = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| event["type"] == "checkpoint" && event["symbol"] == "ETHUSDT")
            .unwrap();
        assert_eq!(eth_checkpoint["replay_safe"], true);
    }

    #[test]
    fn unseeded_rotation_preserves_catalog_for_crash_recovery() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = std::fs::canonicalize(root.path()).unwrap();
        let states = HashMap::from([(
            "BTCUSDT".to_owned(),
            OrderBookState::new("BTCUSDT", Market::Spot),
        )]);
        let mut process_state = trusted_process_state(&config.symbols);
        process_state.mark_shard_disconnected(vec!["btcusdt@trade".to_owned()]);
        let mut previous = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let original_start_ns = previous.start_ns;
        write_stream_coverage(
            &mut previous,
            "session-1",
            &process_state.stream_coverage_shards,
            original_start_ns,
        )
        .unwrap();
        let next = begin_segment_rotation(
            &mut previous,
            &config,
            &states,
            "session-1",
            "scheduled",
            &process_state,
        )
        .unwrap();
        assert!(!next.is_replay_safe());
        assert_eq!(next.event_count("checkpoint"), 0);
        assert_eq!(next.event_count("stream_coverage"), 1);
        assert!(previous.close().unwrap().is_some());
        // Dropping without close leaves the interrupted part, as a restart
        // sees it after the catalog's original segment has been finalized.
        drop(next);
        let parts = files_with_suffix(&config.spool_dir, ".jsonl.part").unwrap();
        assert_eq!(parts.len(), 1);
        let recovered = recover_recovery_batches(
            prepare_recovery_batches(&config.segment_config(), &parts, &parts).unwrap(),
            || {},
        )
        .unwrap();
        assert_eq!(recovered.len(), 1);
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(&recovered[0].manifest).unwrap()).unwrap();
        assert_eq!(manifest["symbols"], json!(["BTCUSDT"]));
        assert_eq!(manifest["stream_types"], json!(config.stream_types()));
        assert_eq!(manifest["has_replay_safe_checkpoint"], false);
        assert!(files_with_suffix(root.path(), ".part.corrupt")
            .unwrap()
            .is_empty());
        let artifact = &recovered[0];
        let manifest_sha256 = sha256_file(&artifact.manifest).unwrap();
        write_success_marker(&artifact.data, &artifact.sha256).unwrap();
        let trust =
            BinanceMarketTapeTrustAnchor::from_lower_hex(&artifact.sha256, &manifest_sha256)
                .unwrap();
        let triplet = BinanceMarketTapeTriplet {
            data: artifact.data.clone(),
            manifest: artifact.manifest.clone(),
            success: artifact.success.clone(),
        };
        let sealed = seal_binance_market_tape_triplet(&triplet, &trust).unwrap();
        let error = verify_binance_market_tape_for_strict_gate(vec![sealed])
            .expect_err("the recovered catalog must not grant replay readiness");
        assert!(
            error.to_string().contains("missing a replay-safe checkpoint"),
            "{error}"
        );
    }

    #[test]
    fn unverified_rotation_does_not_invent_a_recovery_catalog() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_owned();
        let states = HashMap::from([(
            "BTCUSDT".to_owned(),
            OrderBookState::new("BTCUSDT", Market::Spot),
        )]);
        let process_state = ProcessState::new(false);
        let mut previous = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut next = begin_segment_rotation(
            &mut previous,
            &config,
            &states,
            "session-1",
            "scheduled",
            &process_state,
        )
        .unwrap();
        assert!(!next.is_replay_safe());
        assert_eq!(next.event_count("stream_coverage"), 0);
        next.write(
            "sequence_gap",
            json!({"session_id":"session-1","kind":"stream_disconnect"}),
            next.start_ns,
        )
        .unwrap();
        previous.close().unwrap();
        drop(next);
        let parts = files_with_suffix(root.path(), ".jsonl.part").unwrap();
        let error =
            discover_recovery_catalog(&parts, config.market, &config.stream_types()).unwrap_err();
        assert!(error
            .to_string()
            .contains("no complete stream-coverage catalog"));
        assert_eq!(files_with_suffix(root.path(), ".jsonl.part").unwrap(), parts);
    }

    #[tokio::test]
    async fn unseeded_rotation_stays_replay_unsafe_after_later_trade() {
        let root = tempfile::Builder::new()
            .prefix("monday-unseeded-rotation-test-")
            .tempdir()
            .unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        let mut budget = PendingBudget::new(1);
        let mut state = OrderBookState::new("BTCUSDT", Market::Spot);
        state
            .install_snapshot(
                &json!({
                    "lastUpdateId": 100,
                    "bids": [["100", "1"]],
                    "asks": [["102", "1"]]
                }),
                &mut budget,
            )
            .unwrap();
        state
            .apply_diff(
                &DepthDiff {
                    symbol: "BTCUSDT".into(),
                    first_update_id: 101,
                    final_update_id: 101,
                    previous_update_id: None,
                    bids: vec![["100".into(), "2".into()]],
                    asks: vec![],
                },
                &mut budget,
            )
            .unwrap();
        let mut states = HashMap::from([("BTCUSDT".to_owned(), state)]);
        let process_state = trusted_process_state(&config.symbols);
        let segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut closing_segment = segment;
        let next_segment = begin_segment_rotation(
            &mut closing_segment,
            &config,
            &states,
            "session-1",
            "scheduled",
            &process_state,
        )
        .unwrap();
        let (resume_tx, _resume_rx) = watch::channel(0_u64);
        let finalizer = finish_segment_rotation(
            &mut closing_segment,
            next_segment,
            &resume_tx,
            1,
        );
        collect_segment_finalizer(finalizer).await.unwrap();
        let mut next = closing_segment;

        let mut process_state = process_state;
        archive_first_btc_aggregate_trade(
            &config,
            &mut next,
            &mut states,
            &mut budget,
            &mut process_state,
        );
        let artifacts = close_segment(next, &config, &states, "session-1", "test", &process_state)
            .unwrap()
            .unwrap();
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["has_replay_safe_checkpoint"], false);
    }

    #[test]
    fn reconnecting_shard_cannot_publish_a_replay_safe_checkpoint() {
        assert!(Command::new("zstd")
            .arg("--version")
            .output()
            .expect("zstd is required for segment lifecycle tests")
            .status
            .success());
        let root = tempfile::Builder::new()
            .prefix("monday-reconnecting-shard-test-")
            .tempdir()
            .unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        let mut budget = PendingBudget::new(1);
        let mut state = OrderBookState::new("BTCUSDT", Market::Spot);
        state
            .install_snapshot(
                &json!({
                    "lastUpdateId": 100,
                    "bids": [["100", "1"]],
                    "asks": [["102", "1"]]
                }),
                &mut budget,
            )
            .unwrap();
        state
            .apply_diff(
                &DepthDiff {
                    symbol: "BTCUSDT".into(),
                    first_update_id: 101,
                    final_update_id: 101,
                    previous_update_id: None,
                    bids: vec![["100".into(), "2".into()]],
                    asks: vec![],
                },
                &mut budget,
            )
            .unwrap();
        let mut states = HashMap::from([("BTCUSDT".to_owned(), state)]);
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        archive_first_btc_aggregate_trade(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            &mut process_state,
        );
        process_state.mark_shard_disconnected(vec![
            "btcusdt@depth@100ms".into(),
            "btcusdt@aggTrade".into(),
        ]);
        process_state.mark_stream_observed("btcusdt@aggTrade");
        assert!(!process_state.streams_healthy());
        assert!(!process_state.depth_streams_healthy());

        let mut aggregate_only_disconnect = trusted_process_state(&config.symbols);
        aggregate_only_disconnect.mark_shard_disconnected(vec!["btcusdt@aggTrade".into()]);
        assert!(!replay_checkpoint_ready(
            &segment,
            &states,
            &aggregate_only_disconnect
        ));

        let artifacts = close_segment(
            segment,
            &config,
            &states,
            "session-1",
            "test",
            &process_state,
        )
        .unwrap()
        .unwrap();
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["has_replay_safe_checkpoint"], false);
    }

    #[tokio::test]
    async fn scheduled_rotation_seeds_but_sequence_gap_does_not() {
        assert!(Command::new("zstd")
            .arg("--version")
            .output()
            .expect("zstd is required for segment lifecycle tests")
            .status
            .success());
        let root = tempfile::Builder::new()
            .prefix("monday-scheduled-segment-open-test-")
            .tempdir()
            .unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        config.symbols = vec!["BTCUSDT".into()];
        let mut state = OrderBookState::new("BTCUSDT", Market::Spot);
        let mut budget = PendingBudget::new(1);
        state
            .install_snapshot(
                &json!({
                    "lastUpdateId": 100,
                    "bids": [["100", "1"]],
                    "asks": [["102", "1"]]
                }),
                &mut budget,
            )
            .unwrap();
        state
            .apply_diff(
                &DepthDiff {
                    symbol: "BTCUSDT".into(),
                    first_update_id: 101,
                    final_update_id: 101,
                    previous_update_id: None,
                    bids: vec![["100".into(), "2".into()]],
                    asks: vec![],
                },
                &mut budget,
            )
            .unwrap();
        let mut states = HashMap::from([("BTCUSDT".to_owned(), state)]);
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        archive_first_btc_aggregate_trade(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            &mut process_state,
        );

        let mut closing_segment = segment;
        let next_segment = begin_segment_rotation(
            &mut closing_segment,
            &config,
            &states,
            "session-1",
            "scheduled",
            &process_state,
        )
        .unwrap();
        let (resume_tx, _resume_rx) = watch::channel(0_u64);
        let finalizer = finish_segment_rotation(
            &mut closing_segment,
            next_segment,
            &resume_tx,
            1,
        );
        collect_segment_finalizer(finalizer).await.unwrap();
        let mut next = closing_segment;
        let next_start_ns = next.start_ns;
        let received_at_ns = now_ns().unwrap();
        let event_time_ms = received_at_ns / 1_000_000;
        let trade = event_from_frame(
            json!({
                "stream": "btcusdt@aggTrade",
                "data": {"e":"aggTrade","E":event_time_ms,"s":"BTCUSDT","a":10,"f":12,"l":13,"p":"101","q":"0.2","T":event_time_ms,"m":true}
            }),
            received_at_ns,
        )
        .unwrap();
        process_event(
            &config,
            &mut next,
            &mut states,
            &mut budget,
            "session-1",
            trade,
            &mut process_state,
        )
        .unwrap();
        let artifacts = close_segment(next, &config, &states, "session-1", "test", &process_state)
            .unwrap()
            .unwrap();
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(&artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["has_replay_safe_checkpoint"], true);
        let output = Command::new("zstd")
            .args(["-q", "-d", "-c"])
            .arg(artifacts.data)
            .output()
            .unwrap();
        assert!(output.status.success());
        let opening = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| event["type"] == "checkpoint" && event["reason"] == "segment_open")
            .expect("scheduled rotation must seed the next segment");
        assert_eq!(opening["session_id"], "session-1");
        assert_eq!(opening["received_at_ns"], next_start_ns);
        assert_eq!(opening["replay_safe"], true);
        assert_eq!(opening["bridged"], true);

        let mut gap_segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        archive_btc_aggregate_trade(
            &config,
            &mut gap_segment,
            &mut states,
            &mut budget,
            &mut process_state,
            11,
        );
        process_state.sequence_gaps = 1;
        let mut closing_gap_segment = gap_segment;
        let next_gap_segment = begin_segment_rotation(
            &mut closing_gap_segment,
            &config,
            &states,
            "session-1",
            "scheduled",
            &process_state,
        )
        .unwrap();
        let finalizer = finish_segment_rotation(
            &mut closing_gap_segment,
            next_gap_segment,
            &resume_tx,
            2,
        );
        collect_segment_finalizer(finalizer).await.unwrap();
        let after_gap = closing_gap_segment;
        let gap_artifacts = close_segment(
            after_gap,
            &config,
            &states,
            "session-1",
            "test",
            &process_state,
        )
        .unwrap()
        .unwrap();
        let gap_output = Command::new("zstd")
            .args(["-q", "-d", "-c"])
            .arg(gap_artifacts.data)
            .output()
            .unwrap();
        assert!(gap_output.status.success());
        assert!(!String::from_utf8(gap_output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .any(|event| event["type"] == "checkpoint" && event["reason"] == "segment_open"));
    }

    #[tokio::test]
    async fn post_warmup_rotation_can_seed_after_an_incomplete_segment() {
        assert!(Command::new("zstd")
            .arg("--version")
            .output()
            .expect("zstd is required for segment lifecycle tests")
            .status
            .success());
        let root = tempfile::Builder::new()
            .prefix("monday-post-warmup-seed-test-")
            .tempdir()
            .unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        config.symbols = vec!["BTCUSDT".into()];
        let mut states = HashMap::from([(
            "BTCUSDT".to_owned(),
            OrderBookState::new("BTCUSDT", Market::Spot),
        )]);
        let mut budget = PendingBudget::new(1);
        let mut process_state = trusted_process_state(&config.symbols);
        let segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();

        // The first rotation occurs before snapshots complete, so its output
        // remains replay-unsafe and the next segment starts without a seed.
        let mut closing_segment = segment;
        let next_segment = begin_segment_rotation(
            &mut closing_segment,
            &config,
            &states,
            "session-1",
            "scheduled",
            &process_state,
        )
        .unwrap();
        let (resume_tx, _resume_rx) = watch::channel(0_u64);
        let finalizer = finish_segment_rotation(
            &mut closing_segment,
            next_segment,
            &resume_tx,
            1,
        );
        collect_segment_finalizer(finalizer).await.unwrap();
        let mut next = closing_segment;
        assert!(!next.is_replay_safe());
        let state = states.get_mut("BTCUSDT").unwrap();
        state
            .install_snapshot(
                &json!({
                    "lastUpdateId": 100,
                    "bids": [["100", "1"]],
                    "asks": [["102", "1"]]
                }),
                &mut budget,
            )
            .unwrap();
        state
            .apply_diff(
                &DepthDiff {
                    symbol: "BTCUSDT".into(),
                    first_update_id: 101,
                    final_update_id: 101,
                    previous_update_id: None,
                    bids: vec![["100".into(), "2".into()]],
                    asks: vec![],
                },
                &mut budget,
            )
            .unwrap();
        archive_first_btc_aggregate_trade(
            &config,
            &mut next,
            &mut states,
            &mut budget,
            &mut process_state,
        );

        let mut closing_next = next;
        let seeded_segment = begin_segment_rotation(
            &mut closing_next,
            &config,
            &states,
            "session-1",
            "scheduled",
            &process_state,
        )
        .unwrap();
        let finalizer = finish_segment_rotation(
            &mut closing_next,
            seeded_segment,
            &resume_tx,
            2,
        );
        collect_segment_finalizer(finalizer).await.unwrap();
        let mut seeded = closing_next;
        let seeded_start_ns = seeded.start_ns;
        let received_at_ns = now_ns().unwrap();
        let event_time_ms = received_at_ns / 1_000_000;
        let trade = event_from_frame(
            json!({
                "stream": "btcusdt@aggTrade",
                "data": {"e":"aggTrade","E":event_time_ms,"s":"BTCUSDT","a":10,"f":12,"l":13,"p":"101","q":"0.2","T":event_time_ms,"m":true}
            }),
            received_at_ns,
        )
        .unwrap();
        process_event(
            &config,
            &mut seeded,
            &mut states,
            &mut budget,
            "session-1",
            trade,
            &mut process_state,
        )
        .unwrap();
        let artifacts = close_segment(seeded, &config, &states, "session-1", "test", &process_state)
            .unwrap()
            .unwrap();
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(&artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["has_replay_safe_checkpoint"], true);
        let output = Command::new("zstd")
            .args(["-q", "-d", "-c"])
            .arg(artifacts.data)
            .output()
            .unwrap();
        assert!(output.status.success());
        let opening = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| event["type"] == "checkpoint" && event["reason"] == "segment_open")
            .expect("post-warmup rotation must seed the next segment");
        assert_eq!(opening["received_at_ns"], seeded_start_ns);
        assert_eq!(opening["replay_safe"], true);
    }

    #[test]
    fn missing_snapshot_times_out_and_closes_replay_unsafe() {
        assert!(Command::new("zstd")
            .arg("--version")
            .output()
            .expect("zstd is required for segment lifecycle tests")
            .status
            .success());
        let root = env::temp_dir().join(format!(
            "monday-missing-snapshot-test-{}",
            now_ns().unwrap()
        ));
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.clone();
        config.symbols = vec!["MISSINGUSDT".into()];
        let mut states = HashMap::from([(
            "MISSINGUSDT".to_owned(),
            OrderBookState::new("MISSINGUSDT", Market::Spot),
        )]);
        let mut budget = PendingBudget::new(1);
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut process_state = trusted_process_state(&config.symbols);
        let received_at_ns = now_ns().unwrap();
        let event_time_ms = received_at_ns / 1_000_000 - 1;
        let event = event_from_frame(
            json!({
                "stream": "missingusdt@depth@100ms",
                "data": {"e":"depthUpdate","E":event_time_ms,"s": "MISSINGUSDT", "U": 101, "u": 101, "b": [], "a": []}
            }),
            received_at_ns,
        )
        .unwrap();
        process_event(
            &config,
            &mut segment,
            &mut states,
            &mut budget,
            "session-1",
            event,
            &mut process_state,
        )
        .unwrap();
        let now = Instant::now();
        assert!(sync_timed_out(
            &states,
            Some(now - Duration::from_millis(1)),
            now,
        ));

        let artifacts = close_segment(
            segment,
            &config,
            &states,
            "session-1",
            "test",
            &trusted_process_state(&config.symbols),
        )
        .unwrap()
        .unwrap();
        let manifest: Value =
            serde_json::from_reader(std::fs::File::open(artifacts.manifest).unwrap()).unwrap();
        assert_eq!(manifest["has_replay_safe_checkpoint"], false);
        assert_eq!(manifest["snapshot_ready_count"], 0);
        assert_eq!(manifest["bridged_count"], 0);
        assert_eq!(manifest["snapshot_only_symbols"], json!([]));
        assert_eq!(manifest["all_symbols_bridged"], false);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn snapshot_backoff_honors_retry_after_and_caps_exponential_delay() {
        assert_eq!(
            snapshot_retry_delay(Some("0.25"), 0),
            Duration::from_millis(250)
        );
        assert_eq!(snapshot_retry_delay(None, 0), Duration::from_secs(1));
        assert_eq!(snapshot_retry_delay(None, 99), Duration::from_secs(32));
        assert_eq!(snapshot_retry_delay(Some("NaN"), 0), Duration::from_secs(1));
        assert_eq!(snapshot_retry_delay(Some("-1"), 1), Duration::from_secs(2));
    }

    #[tokio::test]
    async fn snapshot_rate_limiter_delays_missed_ticks_instead_of_bursting() {
        let limiter = snapshot_rate_limiter(5.0);
        let limiter = limiter.try_lock().unwrap();
        assert_eq!(
            limiter.missed_tick_behavior(),
            tokio::time::MissedTickBehavior::Delay
        );
    }

    #[tokio::test]
    async fn hot_queue_cannot_starve_post_select_rotation_check() {
        let (sender, mut receiver) = mpsc::channel(8);
        for value in 0..8 {
            sender.send(value).await.unwrap();
        }
        let start_ns = 1_700_000_000_000_000_000_u64;
        let mut now_ns = start_ns;
        let mut rotated = false;
        for _ in 0..8 {
            tokio::select! {
                biased;
                value = receiver.recv() => assert!(value.is_some()),
                _ = tokio::time::sleep(Duration::from_secs(3600)) => {
                    panic!("hot queue unexpectedly selected timer")
                }
            }
            now_ns += 10_000_000_000;
            if segment_due_at(start_ns, now_ns, 60).unwrap() {
                rotated = true;
                break;
            }
        }
        assert!(rotated, "post-select maintenance must rotate a hot queue");
    }

    #[tokio::test]
    async fn rotation_barrier_queues_local_snapshot_resync() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut states = HashMap::from([(
            "BTCUSDT".to_owned(),
            OrderBookState::new("BTCUSDT", config.market),
        )]);
        let mut budget = PendingBudget::new(config.max_pending_diffs);
        let mut process_state = ProcessState::new(false);
        let (sender, mut receiver) = mpsc::channel(3);
        let mut tasks = JoinSet::new();
        let (resync_tx, mut resync_rx) = snapshot_resync_channel();
        let resync_queues = HashMap::from([("BTCUSDT".to_owned(), resync_tx)]);
        let streams = vec!["btcusdt@depth@100ms".into()];

        sender
            .send(Event::StreamDisconnected {
                streams: streams.clone(),
                reason: "test".into(),
            })
            .await
            .unwrap();
        sender
            .send(Event::StreamReconnected { streams })
            .await
            .unwrap();
        sender
            .send(Event::RotationBarrier {
                producer_id: 0,
                epoch: 1,
            })
            .await
            .unwrap();

        assert_eq!(
            await_rotation_barriers(
                &config,
                &mut receiver,
                &mut tasks,
                &mut RotationBarrierState {
                    segment: &mut segment,
                    states: &mut states,
                    budget: &mut budget,
                    process_state: &mut process_state,
                    snapshot_resync_queues: &resync_queues,
                },
                &RotationBarrierSpec {
                    session_id: "session-1",
                    expected_producers: 1,
                    epoch: 1,
                    watchdog: None,
                    rotation_producers: &[],
                },
            )
            .await
            .unwrap(),
            RotationBarrierResult::Ready {
                initial_snapshots_complete: 0,
                resync_requested: true,
            }
        );
        assert_eq!(
            resync_rx.recv().await.unwrap(),
            vec![SnapshotRequest {
                symbol: "BTCUSDT".into(),
                generation: 1,
            }]
        );
    }

    #[tokio::test]
    async fn rotation_barriers_drain_captured_events_before_segment_boundary() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut states = config
            .symbols
            .iter()
            .map(|symbol| (symbol.clone(), OrderBookState::new(symbol, config.market)))
            .collect::<HashMap<_, _>>();
        let mut budget = PendingBudget::new(config.max_pending_diffs);
        let mut process_state = ProcessState::new(false);
        let (sender, mut receiver) = mpsc::channel(1);
        let mut tasks = JoinSet::new();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (pause_tx, mut pause_rx) = watch::channel(0_u64);
        let (resume_tx, mut resume_rx) = watch::channel(0_u64);
        let (captured_at_tx, captured_at_rx) = tokio::sync::oneshot::channel();
        sender
            .send(Event::StreamDisconnected {
                streams: vec!["btcusdt@depth@100ms".into()],
                reason: "test".into(),
            })
            .await
            .unwrap();
        let blocked_sender = sender.clone();
        let blocked_task = tokio::spawn(async move {
            let mut shutdown_rx = shutdown_rx;
            let received_at_ns = now_ns()?;
            captured_at_tx.send(received_at_ns).unwrap();
            send_or_shutdown(
                &blocked_sender,
                Event::Snapshot {
                    received_at_ns,
                    symbol: "BTCUSDT".into(),
                    generation: 1,
                    request_started_at_ns: received_at_ns,
                    snapshot: json!({
                        "lastUpdateId": 1,
                        "bids": [["100", "1"]],
                        "asks": [["101", "1"]]
                    }),
                },
                &mut shutdown_rx,
            )
            .await?;
            let mut last_pause_epoch = 0;
            acknowledge_rotation_pause(
                0,
                &blocked_sender,
                &mut pause_rx,
                &mut resume_rx,
                &mut last_pause_epoch,
                &mut shutdown_rx,
            )
            .await
        });
        let captured_at_ns = captured_at_rx.await.unwrap();
        pause_tx.send(1).unwrap();

        let barriers = tokio::time::timeout(
            Duration::from_secs(1),
            await_rotation_barriers(
                &config,
                &mut receiver,
                &mut tasks,
                &mut RotationBarrierState {
                    segment: &mut segment,
                    states: &mut states,
                    budget: &mut budget,
                    process_state: &mut process_state,
                    snapshot_resync_queues: &HashMap::new(),
                },
                &RotationBarrierSpec {
                    session_id: "session-1",
                    expected_producers: 1,
                    epoch: 1,
                    watchdog: None,
                    rotation_producers: &[],
                },
            ),
        )
        .await
        .expect("rotation barriers deadlocked on a full archive queue")
        .unwrap();

        assert_eq!(
            barriers,
            RotationBarrierResult::Ready {
                initial_snapshots_complete: 0,
                resync_requested: false,
            }
        );
        assert!(captured_at_ns < now_ns().unwrap());
        assert_eq!(segment.event_count("snapshot"), 1);
        assert!(receiver.try_recv().is_err());
        assert!(!segment.is_replay_safe());
        let mut closing_segment = segment;
        let next_segment = begin_segment_rotation(
            &mut closing_segment,
            &config,
            &states,
            "session-1",
            "scheduled",
            &process_state,
        )
        .unwrap();
        assert!(captured_at_ns <= next_segment.start_ns);
        tokio::task::yield_now().await;
        assert!(!blocked_task.is_finished());
        resume_tx.send(1).unwrap();
        assert!(blocked_task.await.unwrap().unwrap().is_none());
        drop(next_segment);
        drop(closing_segment);
    }

    #[tokio::test]
    async fn rotation_barrier_observes_unexpected_producer_exit() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut states = config
            .symbols
            .iter()
            .map(|symbol| (symbol.clone(), OrderBookState::new(symbol, config.market)))
            .collect::<HashMap<_, _>>();
        let mut budget = PendingBudget::new(config.max_pending_diffs);
        let mut process_state = ProcessState::new(false);
        let (_sender, mut receiver) = mpsc::channel(1);
        let mut tasks = JoinSet::new();
        tasks.spawn(async { Ok::<_, anyhow::Error>(TaskExit::Stopped(None)) });

        let result = tokio::time::timeout(
            Duration::from_millis(250),
            await_rotation_barriers(
                &config,
                &mut receiver,
                &mut tasks,
                &mut RotationBarrierState {
                    segment: &mut segment,
                    states: &mut states,
                    budget: &mut budget,
                    process_state: &mut process_state,
                    snapshot_resync_queues: &HashMap::new(),
                },
                &RotationBarrierSpec {
                    session_id: "session-1",
                    expected_producers: 1,
                    epoch: 1,
                    watchdog: None,
                    rotation_producers: &[],
                },
            ),
        )
        .await
        .expect("rotation barrier wait must observe an exited producer");
        assert!(result.is_err());
        assert!(tasks.is_empty());
    }

    #[tokio::test]
    async fn failed_rotation_close_leaves_next_segment_for_shutdown() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        let start_ns = now_ns().unwrap();
        let mut segment = Segment::create(config.segment_config(), start_ns).unwrap();
        segment
            .write("session_start", json!({"session_id":"session-1"}), start_ns)
            .unwrap();
        let (date, hour) = segment_partition(start_ns).unwrap();
        std::fs::remove_file(
            root.path()
                .join(format!("date={date}"))
                .join(format!("hour={hour}"))
                .join(format!("part-{start_ns}.jsonl.part")),
        )
        .unwrap();
        let next_segment = Segment::create(config.segment_config(), start_ns + 1).unwrap();
        let (resume_tx, mut resume_rx) = watch::channel(0_u64);

        let finalizer = finish_segment_rotation(&mut segment, next_segment, &resume_tx, 1);
        assert_eq!(*resume_rx.borrow_and_update(), 1);
        assert!(collect_segment_finalizer(finalizer).await.is_err());

        segment.mark_replay_unsafe();
        assert!(segment.close().unwrap().is_none());
    }

    #[tokio::test]
    async fn first_failure_survives_watchdog_exit_during_blocked_finalizer() {
        const CHILD_ROOT: &str = "MONDAY_TEST_BLOCKED_TEARDOWN_ROOT";
        const TEST: &str = "tests::first_failure_survives_watchdog_exit_during_blocked_finalizer";
        const SOURCE: &[u8] =
            b"{\"session_id\":\"blocked-session\",\"type\":\"agg_trade\",\"a\":12}\n";
        if let Some(root) = env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(root);
            std::fs::write(root.join("part-1.jsonl.part"), SOURCE).unwrap();
            init_tracing();
            let (_release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let mut pending = Some(spawn_segment_finalizer(move || {
                std::fs::write(root.join("finalizer-entered"), b"blocked").unwrap();
                ready_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                std::fs::write(root.join("finalizer-completed"), b"finished").unwrap();
                Ok(None)
            }));
            ready_rx.await.unwrap();
            let watchdog = ProcessWatchdog::start(
                Duration::from_millis(500),
                Arc::new(ProducerDiagnostics::new(&[])),
            )
            .unwrap();
            let failure = SessionFailure::new(
                anyhow::anyhow!(
                    "aggregate_trade_sequence_gap symbol=BTCUSDT expected=10 received=12"
                ),
                "process_event",
            );
            let (stop_tx, stop_rx) = watch::channel(false);
            let (sender, _receiver) = mpsc::channel(1);
            begin_session_teardown("blocked-session", Some(&failure), &stop_tx, sender);
            assert!(*stop_rx.borrow());
            assert_eq!(watchdog.state(), ProcessWatchdogState::Armed);
            collect_pending_segment_finalizer(&mut pending)
                .await
                .unwrap();
            panic!("watchdog must exit before the blocked finalizer completes");
        }

        let root = tempfile::tempdir().unwrap();
        let mut child = tokio::process::Command::new(env::current_exe().unwrap());
        child
            .args(["--exact", TEST, "--test-threads=1", "--nocapture"])
            .env(CHILD_ROOT, root.path())
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1")
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(8), child.output())
            .await
            .expect("watchdog child did not terminate")
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(75), "{stdout}");
        let first = stdout
            .find("capture session failure")
            .expect("first cause was lost");
        let exit = stdout
            .find("process watchdog exiting")
            .expect("watchdog did not fire");
        assert!(first < exit, "{stdout}");
        assert!(
            stdout.contains("session_id=\"blocked-session\""),
            "{stdout}"
        );
        assert!(stdout.contains("phase=\"process_event\""), "{stdout}");
        assert!(stdout.contains("failure_role=\"primary\""), "{stdout}");
        assert!(
            stdout.contains("aggregate_trade_sequence_gap symbol=BTCUSDT expected=10 received=12")
        );
        assert!(!stdout.contains("session failed; reconnecting"));
        assert!(root.path().join("finalizer-entered").is_file());
        assert!(!root.path().join("finalizer-completed").exists());
        assert_eq!(
            std::fs::read(root.path().join("part-1.jsonl.part")).unwrap(),
            SOURCE
        );
        eprintln!("{stdout}");
    }

    #[test]
    fn finalizer_failure_preserves_primary_cause_and_reports_its_role() {
        let root = tempfile::tempdir().unwrap();
        let trace = root.path().join("trace.log");
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(std::fs::File::create(&trace).unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let mut failure = Some(SessionFailure::new(
                anyhow::anyhow!("first cause"),
                "process_event",
            ));
            retain_finalizer_failure(
                "session-1",
                &mut failure,
                anyhow::anyhow!("compression timed out"),
            );
            let primary = failure.unwrap();
            assert_eq!(primary.error.to_string(), "first cause");
            assert_eq!(primary.phase, "process_event");

            let mut failure = None;
            retain_finalizer_failure(
                "session-2",
                &mut failure,
                anyhow::anyhow!("first finalizer failure"),
            );
            assert_eq!(failure.unwrap().phase, "scheduled_segment_finalizer");
        });
        let logs = std::fs::read_to_string(trace).unwrap();
        assert!(logs.contains("session_id=\"session-1\" phase=\"scheduled_segment_finalizer\" failure_role=\"secondary\""), "{logs}");
        assert!(logs.contains("session_id=\"session-2\" phase=\"scheduled_segment_finalizer\" failure_role=\"primary\""), "{logs}");
        assert!(!logs.contains("error=first cause"));
    }

    #[tokio::test]
    async fn scheduled_finalizer_does_not_block_async_health_tick() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let finalizer = spawn_segment_finalizer(move || {
            release_rx
                .recv()
                .expect("release blocked scheduled finalizer");
            Ok(None)
        });

        let health_tick = tokio::spawn(async {
            for _ in 0..2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        tokio::time::timeout(Duration::from_millis(250), health_tick)
            .await
            .expect("blocked finalizer stalled async health progress")
            .expect("health tick task panicked");
        assert!(!finalizer.is_finished());

        release_tx
            .send(())
            .expect("scheduled finalizer receiver still live");
        collect_segment_finalizer(finalizer)
            .await
            .expect("released scheduled finalizer must complete");
    }

    #[tokio::test]
    async fn scheduled_finalizer_error_is_fail_closed() {
        let finalizer =
            spawn_segment_finalizer(|| Err(anyhow::anyhow!("scheduled finalizer test failure")));
        let error = collect_segment_finalizer(finalizer)
            .await
            .expect_err("scheduled finalizer errors must fail closed");
        assert!(error.to_string().contains("scheduled finalizer test failure"));
    }

    #[tokio::test]
    async fn finished_scheduled_finalizer_error_is_polled_without_waiting_for_rotation() {
        let finalizer = spawn_segment_finalizer(|| {
            Err(anyhow::anyhow!("completed scheduled finalizer failure"))
        });
        let mut pending = Some(finalizer);
        tokio::time::timeout(Duration::from_millis(250), async {
            while !pending
                .as_ref()
                .expect("scheduled finalizer remains pending")
                .is_finished()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("scheduled finalizer did not complete promptly");

        let error = poll_finished_segment_finalizer(&mut pending)
            .await
            .expect_err("completed finalizer error must fail closed at the next poll");
        assert!(error
            .to_string()
            .contains("completed scheduled finalizer failure"));
        assert!(pending.is_none());
    }

    #[tokio::test]
    async fn shutdown_collects_pending_scheduled_finalizer_before_return() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let completed = Arc::new(AtomicU64::new(0));
        let completed_in_finalizer = completed.clone();
        let finalizer = spawn_segment_finalizer(move || {
            release_rx
                .recv()
                .expect("release pending shutdown finalizer");
            completed_in_finalizer.store(1, Ordering::Release);
            Ok(None)
        });
        let mut pending = Some(finalizer);
        let collection = tokio::spawn(async move {
            collect_pending_segment_finalizer(&mut pending).await
        });

        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!collection.is_finished());
        assert_eq!(completed.load(Ordering::Acquire), 0);
        release_tx
            .send(())
            .expect("pending shutdown finalizer receiver still live");
        collection
            .await
            .expect("shutdown collection task panicked")
            .expect("shutdown must collect pending finalizer");
        assert_eq!(completed.load(Ordering::Acquire), 1);
    }

    #[test]
    fn segment_rotation_aligns_to_utc_boundaries() {
        let minute_ns = 60 * 1_000_000_000_u64;
        let start_ns = 49 * minute_ns + 58 * 1_000_000_000;

        assert!(
            !segment_due_at(start_ns, 49 * minute_ns + 59 * 1_000_000_000, 600).unwrap()
        );
        assert!(segment_due_at(start_ns, 50 * minute_ns, 600).unwrap());
        assert!(
            !segment_due_at(50 * minute_ns, 59 * minute_ns + 58 * 1_000_000_000, 600).unwrap()
        );
        assert!(segment_due_at(50 * minute_ns, 60 * minute_ns, 600).unwrap());
    }
    async fn wait_for_rotation_phase(producer: &RotationProducer, phase: RotationPhase) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while producer.phase.load(Ordering::Relaxed) != phase as u8 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("producer never entered the blocking operation");
    }

    #[tokio::test]
    async fn rotation_pause_and_shutdown_interrupt_contended_rate_lock_without_consuming_tick() {
        for shutdown_requested in [false, true] {
            let limiter = snapshot_rate_limiter(0.1);
            let mut held = limiter.lock().await;
            held.tick().await;
            let (stop_tx, mut stop_rx) = watch::channel(false);
            let (pause_tx, mut pause_rx) = watch::channel(0_u64);
            let producer = RotationProducer::shared(0, "snapshot");
            let task_limiter = limiter.clone();
            let task = tokio::spawn(ROTATION_PRODUCER.scope(producer.clone(), async move {
                wait_for_snapshot_rate_slot(&task_limiter, &mut stop_rx, &mut pause_rx).await
            }));
            wait_for_rotation_phase(&producer, RotationPhase::RateLock).await;
            if shutdown_requested {
                stop_tx.send(true).unwrap();
            } else {
                pause_tx.send(1).unwrap();
            }
            let result = tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .expect("lock waiter ignored pause or shutdown while another task held the lock")
                .unwrap()
                .unwrap();
            assert!(matches!(result, ProducerWait::Stopped) == shutdown_requested);
            assert!(matches!(result, ProducerWait::PauseRequested) == !shutdown_requested);
            // The holder still owns the lock. Cancellation neither takes it nor consumes its next slot.
            assert!(tokio::time::timeout(Duration::from_millis(20), held.tick())
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn rotation_pause_and_shutdown_interrupt_partial_subscription_write() {
        use tokio::io::AsyncReadExt;
        for shutdown_requested in [false, true] {
            let (client, mut peer) = tokio::io::duplex(1);
            let mut websocket = tokio_tungstenite::WebSocketStream::from_raw_socket(
                client,
                tokio_tungstenite::tungstenite::protocol::Role::Client,
                None,
            )
            .await;
            let (stop_tx, mut stop_rx) = watch::channel(false);
            let (pause_tx, mut pause_rx) = watch::channel(0_u64);
            let producer = RotationProducer::shared(0, "websocket");
            let task = tokio::spawn(ROTATION_PRODUCER.scope(producer.clone(), async move {
                let result = write_subscription_proof(
                    websocket.send(Message::Text("subscription-proof".into())),
                    tokio::time::Instant::now() + Duration::from_secs(20),
                    &mut stop_rx,
                    &mut pause_rx,
                )
                .await;
                // Match receive_url: discard a socket whose frame was only partly written.
                drop(websocket);
                result
            }));
            wait_for_rotation_phase(&producer, RotationPhase::ProofWrite).await;
            if shutdown_requested {
                stop_tx.send(true).unwrap();
            } else {
                pause_tx.send(1).unwrap();
            }
            let result = tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .expect("blocked socket write ignored pause or shutdown")
                .unwrap()
                .unwrap();
            assert!(matches!(result, ProducerWait::Stopped) == shutdown_requested);
            assert!(matches!(result, ProducerWait::PauseRequested) == !shutdown_requested);
            let mut partial_frame = Vec::new();
            tokio::time::timeout(Duration::from_secs(1), peer.read_to_end(&mut partial_frame))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                partial_frame.len(),
                1,
                "test must interrupt a real partial frame"
            );
        }
    }

    #[tokio::test]
    async fn rotation_subscription_write_obeys_existing_absolute_proof_deadline() {
        let (client, _peer) = tokio::io::duplex(1);
        let mut websocket = tokio_tungstenite::WebSocketStream::from_raw_socket(
            client,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let (_stop_tx, mut stop_rx) = watch::channel(false);
        let (_pause_tx, mut pause_rx) = watch::channel(0_u64);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            write_subscription_proof(
                websocket.send(Message::Text("subscription-proof".into())),
                tokio::time::Instant::now() + Duration::from_millis(20),
                &mut stop_rx,
                &mut pause_rx,
            ),
        )
        .await
        .expect("proof write escaped its existing deadline")
        .unwrap();
        match result {
            ProducerWait::Ready(Err(error)) => {
                assert!(error.to_string().contains("proof request timed out"))
            }
            _ => panic!("blocked proof write must fail within its deadline"),
        }
    }

    #[tokio::test]
    async fn rotation_partial_write_pause_drains_full_queue_before_barrier_and_keeps_raw_input() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let received_at_ns = now_ns().unwrap();
        let event_time_ms = received_at_ns / 1_000_000;
        let event = event_from_frame(
            json!({"stream":"btcusdt@aggTrade", "data": {
                "e":"aggTrade", "E":event_time_ms, "T":event_time_ms, "s":"BTCUSDT",
                "a":42, "f":100, "l":101, "p":"100", "q":"1", "m":false,
            }}),
            received_at_ns,
        )
        .unwrap();
        let (sender, mut receiver) = mpsc::channel(1);
        sender.send(event).await.unwrap();
        let (client, _peer) = tokio::io::duplex(1);
        let mut websocket = tokio_tungstenite::WebSocketStream::from_raw_socket(
            client,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let (pause_tx, mut pause_rx) = watch::channel(0_u64);
        let (_resume_tx, mut resume_rx) = watch::channel(0_u64);
        let producer = RotationProducer::shared(0, "websocket");
        let task = tokio::spawn(ROTATION_PRODUCER.scope(producer.clone(), async move {
            assert!(matches!(
                write_subscription_proof(
                    websocket.send(Message::Text("subscription-proof".into())),
                    tokio::time::Instant::now() + Duration::from_secs(20),
                    &mut stop_rx,
                    &mut pause_rx,
                )
                .await?,
                ProducerWait::PauseRequested
            ));
            drop(websocket);
            acknowledge_rotation_pause(
                0,
                &sender,
                &mut pause_rx,
                &mut resume_rx,
                &mut 0,
                &mut stop_rx,
            )
            .await
        }));
        wait_for_rotation_phase(&producer, RotationPhase::ProofWrite).await;
        pause_tx.send(1).unwrap();
        wait_for_rotation_phase(&producer, RotationPhase::BarrierSend).await;
        assert!(
            !task.is_finished(),
            "barrier must wait behind captured data in the full queue"
        );
        let captured = receiver.recv().await.unwrap();
        assert!(matches!(captured, Event::AggregateTrade { .. }));
        archive_only(&mut segment, "rotation-retention", config.market, captured).unwrap();
        assert!(matches!(
            receiver.recv().await,
            Some(Event::RotationBarrier {
                producer_id: 0,
                epoch: 1
            })
        ));
        wait_for_rotation_phase(&producer, RotationPhase::Resume).await;
        assert_eq!(producer.enqueued_epoch.load(Ordering::Relaxed), 1);
        stop_tx.send(true).unwrap();
        assert!(matches!(
            task.await.unwrap().unwrap(),
            Some(TaskExit::Stopped(None))
        ));
        // BufWriter flushes on drop; retain the actual captured row as a raw recovery input.
        drop(segment);
        let parts = files_with_suffix(&config.spool_dir, ".jsonl.part").unwrap();
        assert_eq!(parts.len(), 1);
        let contents = std::fs::read_to_string(&parts[0]).unwrap();
        let row: Value = serde_json::from_str(contents.lines().next().unwrap()).unwrap();
        assert_eq!(row["received_at_ns"], received_at_ns);
        assert_eq!(row["frame"]["data"]["a"], 42);
        assert_eq!(row["session_id"], "rotation-retention");
        assert_eq!(contents.lines().count(), 1);
    }

    #[tokio::test]
    async fn rotation_timeout_identifies_missing_producer_and_logs_primary_before_teardown() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config("http://unused".into());
        config.spool_dir = root.path().to_path_buf();
        config.stall_timeout = Duration::from_secs(1);
        let mut segment = Segment::create(config.segment_config(), now_ns().unwrap()).unwrap();
        let mut states = HashMap::from([(
            "BTCUSDT".to_owned(),
            OrderBookState::new("BTCUSDT", config.market),
        )]);
        let mut budget = PendingBudget::new(config.max_pending_diffs);
        let mut process_state = ProcessState::new(false);
        let producers = vec![
            RotationProducer::shared(0, "websocket"),
            RotationProducer::shared(1, "snapshot"),
        ];
        for producer in &producers {
            producer.requested_epoch.store(1, Ordering::Relaxed);
        }
        let limiter = snapshot_rate_limiter(1.0);
        let held = limiter.lock().await;
        let (_stop_tx, mut stop_rx) = watch::channel(false);
        let (_pause_tx, mut pause_rx) = watch::channel(0_u64);
        let task_limiter = limiter.clone();
        let task = tokio::spawn(ROTATION_PRODUCER.scope(producers[1].clone(), async move {
            wait_for_snapshot_rate_slot(&task_limiter, &mut stop_rx, &mut pause_rx).await
        }));
        wait_for_rotation_phase(&producers[1], RotationPhase::RateLock).await;
        let (sender, mut receiver) = mpsc::channel(1);
        sender
            .send(Event::RotationBarrier {
                producer_id: 0,
                epoch: 1,
            })
            .await
            .unwrap();
        producers[0].enqueued_epoch.store(1, Ordering::Relaxed);
        let timeout = SUBSCRIPTION_PROOF_TIMEOUT + Duration::from_secs(1);
        let error = tokio::time::timeout(
            timeout + Duration::from_secs(2),
            await_rotation_barriers(
                &config,
                &mut receiver,
                &mut JoinSet::new(),
                &mut RotationBarrierState {
                    segment: &mut segment,
                    states: &mut states,
                    budget: &mut budget,
                    process_state: &mut process_state,
                    snapshot_resync_queues: &HashMap::new(),
                },
                &RotationBarrierSpec {
                    session_id: "missing-producer",
                    expected_producers: 2,
                    epoch: 1,
                    watchdog: None,
                    rotation_producers: &producers,
                },
            ),
        )
        .await
        .expect("barrier escaped its existing acknowledgement deadline")
        .unwrap_err();
        let detail = error.to_string();
        assert!(detail.contains("\"acknowledged\":[0]"), "{detail}");
        assert!(detail.contains("\"missing\":[1]"), "{detail}");
        assert!(detail.contains("\"role\":\"snapshot\""), "{detail}");
        assert!(detail.contains("\"phase\":\"rate_lock\""), "{detail}");
        assert!(detail.contains("\"enqueued_epoch\":0"), "{detail}");
        assert_eq!(producers[0].observed_epoch.load(Ordering::Relaxed), 1);
        let log = root.path().join("primary.log");
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(std::fs::File::create(&log).unwrap())
            .finish();
        let (session_stop_tx, session_stop_rx) = watch::channel(false);
        tracing::subscriber::with_default(subscriber, || {
            let failure = SessionFailure::new(error, "rotation_barrier");
            begin_session_teardown("missing-producer", Some(&failure), &session_stop_tx, sender);
        });
        assert!(*session_stop_rx.borrow());
        let trace = std::fs::read_to_string(log).unwrap();
        assert!(trace.contains("phase=\"rotation_barrier\""), "{trace}");
        assert!(trace.contains("failure_role=\"primary\""), "{trace}");
        assert!(trace.contains("\"missing\":[1]"), "{trace}");
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        drop(held);
    }
}
