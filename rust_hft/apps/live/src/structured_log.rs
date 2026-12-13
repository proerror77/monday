//! Off-executor async structured logging for `hft-live`:
//!
//! 1. [`AsyncFeedbackLog`]: wraps [`RuntimeFeedbackLog`] with a bounded channel (`4096`) and a
//!    dedicated OS writer thread (`hft-feedback-io`) holding one persistent `BufWriter<File>`.
//!    Ed25519 signing, JSON serialization, `write_all`, `flush`, and `sync_data` run strictly off
//!    Tokio worker threads while preserving the exact `SignedRuntimeAttributionEvent` NDJSON wire
//!    format.
//! 2. [`StructuredEventLogWriter`]: drains an `rtrb` wait-free SPSC ring (`16_384` slots) on a
//!    dedicated cold OS thread (`hft-telemetry-io`) into append-only NDJSON for downstream cold
//!    telemetry ingestion.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use engine::telemetry::{
    create_telemetry_event_ring, EngineTelemetry, SelectivityCountersSnapshot,
    TelemetryEventConsumer, TelemetryEventProducer, TelemetryEventRecord,
    DEFAULT_TELEMETRY_EVENT_RING_CAPACITY,
};
use governance::attribution::RuntimeAttributionEvent;
use hft_core::now_micros;
use tokio::sync::oneshot;

use crate::deployment_envelope::{IntakeError, RuntimeFeedbackLog};

/// Default bounded queue depth for [`AsyncFeedbackLog`].
pub const DEFAULT_FEEDBACK_CHANNEL_CAPACITY: usize = 4_096;

const FEEDBACK_BURST_DRAIN_LIMIT: usize = 64;
const TELEMETRY_DEFAULT_BATCH_SIZE: usize = 256;
const TELEMETRY_DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(50);
const TELEMETRY_DEFAULT_SELECTIVITY_INTERVAL: Duration = Duration::from_secs(5);

enum FeedbackCommand {
    Append(Box<RuntimeAttributionEvent>),
    FlushAndShutdown(oneshot::Sender<Result<(), IntakeError>>),
}

struct SharedWriterFailure {
    failed: AtomicBool,
    message: Mutex<Option<String>>,
}

impl SharedWriterFailure {
    fn new() -> Self {
        Self {
            failed: AtomicBool::new(false),
            message: Mutex::new(None),
        }
    }

    fn record(&self, error: &IntakeError) {
        if let Ok(mut guard) = self.message.lock() {
            if guard.is_none() {
                *guard = Some(error.to_string());
            }
        }
        self.failed.store(true, Ordering::Release);
    }

    fn check(&self) -> Result<(), IntakeError> {
        if !self.failed.load(Ordering::Acquire) {
            return Ok(());
        }
        let message = self
            .message
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_else(|| "async feedback writer failed".to_string());
        Err(IntakeError::DurableState(message))
    }
}

/// Non-blocking wrapper around [`RuntimeFeedbackLog`] that offloads Ed25519 signing,
/// JSON serialization, buffered writes, and `sync_data` onto a dedicated OS thread.
pub struct AsyncFeedbackLog {
    tx: Option<mpsc::SyncSender<FeedbackCommand>>,
    failure: Arc<SharedWriterFailure>,
    join_handle: Option<JoinHandle<()>>,
    capacity: usize,
}

impl AsyncFeedbackLog {
    /// Spawn a dedicated `hft-feedback-io` writer thread with capacity `4096`.
    pub fn spawn(feedback_log: RuntimeFeedbackLog) -> Result<Self, IntakeError> {
        Self::spawn_with_capacity(feedback_log, DEFAULT_FEEDBACK_CHANNEL_CAPACITY)
    }

    /// Spawn a dedicated `hft-feedback-io` writer thread with an explicit bounded capacity.
    pub fn spawn_with_capacity(
        feedback_log: RuntimeFeedbackLog,
        capacity: usize,
    ) -> Result<Self, IntakeError> {
        let capacity = capacity.max(1);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(feedback_log.path())
            .map_err(|error| IntakeError::DurableState(error.to_string()))?;
        let writer = BufWriter::new(file);
        let (tx, rx) = mpsc::sync_channel::<FeedbackCommand>(capacity);
        let failure = Arc::new(SharedWriterFailure::new());
        let thread_failure = Arc::clone(&failure);

        let join_handle = std::thread::Builder::new()
            .name("hft-feedback-io".to_string())
            .spawn(move || {
                run_feedback_writer_thread(feedback_log, writer, rx, thread_failure);
            })
            .map_err(|error| {
                IntakeError::DurableState(format!(
                    "failed to spawn hft-feedback-io thread: {error}"
                ))
            })?;

        Ok(Self {
            tx: Some(tx),
            failure,
            join_handle: Some(join_handle),
            capacity,
        })
    }

    /// Enqueue one attribution event without blocking the Tokio executor.
    /// Fails closed if the writer thread encountered a durable I/O error or the queue is full.
    pub fn try_enqueue(&self, event: RuntimeAttributionEvent) -> Result<(), IntakeError> {
        self.failure.check()?;
        let Some(tx) = self.tx.as_ref() else {
            return Err(IntakeError::DurableState(
                "async feedback log is already shut down".to_string(),
            ));
        };
        tx.try_send(FeedbackCommand::Append(Box::new(event)))
            .map_err(|err| match err {
                mpsc::TrySendError::Full(_) => IntakeError::DurableState(format!(
                    "async feedback log queue full (capacity {})",
                    self.capacity
                )),
                mpsc::TrySendError::Disconnected(_) => {
                    self.failure.check().err().unwrap_or_else(|| {
                        IntakeError::DurableState(
                            "async feedback writer thread exited unexpectedly".to_string(),
                        )
                    })
                }
            })
    }

    /// Drain all enqueued records, flush and `sync_data` the persistent file handle,
    /// and join the dedicated OS writer thread.
    pub async fn flush_and_shutdown(mut self) -> Result<(), IntakeError> {
        let tx = self.tx.take();
        let join_handle = self.join_handle.take();
        let (ack_tx, ack_rx) = oneshot::channel();

        if let Some(tx) = tx {
            let send_result = tx.send(FeedbackCommand::FlushAndShutdown(ack_tx));
            drop(tx);
            if send_result.is_err() {
                if let Some(handle) = join_handle {
                    let _ = tokio::task::spawn_blocking(move || handle.join()).await;
                }
                self.failure.check()?;
                return Err(IntakeError::DurableState(
                    "async feedback writer thread exited before flush acknowledgement".to_string(),
                ));
            }
        }

        let flush_result = ack_rx.await.map_err(|_| {
            self.failure.check().err().unwrap_or_else(|| {
                IntakeError::DurableState(
                    "async feedback writer dropped flush acknowledgement".to_string(),
                )
            })
        })?;

        if let Some(handle) = join_handle {
            tokio::task::spawn_blocking(move || handle.join())
                .await
                .map_err(|error| {
                    IntakeError::DurableState(format!("feedback join task failed: {error}"))
                })?
                .map_err(|_| {
                    IntakeError::DurableState("hft-feedback-io thread panicked".to_string())
                })?;
        }

        flush_result?;
        self.failure.check()
    }
}

impl Drop for AsyncFeedbackLog {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let (ack_tx, _ack_rx) = oneshot::channel();
            let _ = tx.try_send(FeedbackCommand::FlushAndShutdown(ack_tx));
            drop(tx);
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

fn write_signed_feedback_event(
    feedback_log: &RuntimeFeedbackLog,
    writer: &mut BufWriter<File>,
    event: &RuntimeAttributionEvent,
) -> Result<(), IntakeError> {
    let bytes = feedback_log.sign_ndjson_line(event)?;
    writer
        .write_all(&bytes)
        .map_err(|error| IntakeError::DurableState(error.to_string()))
}

fn flush_and_sync(writer: &mut BufWriter<File>) -> Result<(), IntakeError> {
    writer
        .flush()
        .map_err(|error| IntakeError::DurableState(error.to_string()))?;
    writer
        .get_ref()
        .sync_data()
        .map_err(|error| IntakeError::DurableState(error.to_string()))
}

fn run_feedback_writer_thread(
    feedback_log: RuntimeFeedbackLog,
    mut writer: BufWriter<File>,
    rx: mpsc::Receiver<FeedbackCommand>,
    failure: Arc<SharedWriterFailure>,
) {
    let mut sticky_error: Option<IntakeError> = None;

    let apply_append = |event: RuntimeAttributionEvent,
                        writer: &mut BufWriter<File>,
                        sticky_error: &mut Option<IntakeError>| {
        if sticky_error.is_some() {
            return;
        }
        if let Err(error) = write_signed_feedback_event(&feedback_log, writer, &event) {
            failure.record(&error);
            *sticky_error = Some(error);
        }
    };

    while let Ok(command) = rx.recv() {
        let mut shutdown_ack: Option<oneshot::Sender<Result<(), IntakeError>>> = None;
        let mut wrote_any = false;

        match command {
            FeedbackCommand::Append(event) => {
                apply_append(*event, &mut writer, &mut sticky_error);
                wrote_any = true;
            }
            FeedbackCommand::FlushAndShutdown(ack) => {
                shutdown_ack = Some(ack);
            }
        }

        // Coalesce immediately queued events in a burst before issuing flush + sync_data.
        let mut drained = 0usize;
        while shutdown_ack.is_none() && drained < FEEDBACK_BURST_DRAIN_LIMIT {
            match rx.try_recv() {
                Ok(FeedbackCommand::Append(event)) => {
                    apply_append(*event, &mut writer, &mut sticky_error);
                    wrote_any = true;
                    drained += 1;
                }
                Ok(FeedbackCommand::FlushAndShutdown(ack)) => {
                    shutdown_ack = Some(ack);
                }
                Err(_) => break,
            }
        }

        if shutdown_ack.is_some() {
            // Drain any remaining queued appends sent prior to shutdown.
            while let Ok(remaining) = rx.try_recv() {
                if let FeedbackCommand::Append(event) = remaining {
                    apply_append(*event, &mut writer, &mut sticky_error);
                    wrote_any = true;
                }
            }
        }

        if (wrote_any || shutdown_ack.is_some()) && sticky_error.is_none() {
            if let Err(error) = flush_and_sync(&mut writer) {
                failure.record(&error);
                sticky_error = Some(error);
            }
        }

        if let Some(ack) = shutdown_ack {
            let result = match sticky_error.take() {
                Some(error) => Err(error),
                None => Ok(()),
            };
            let _ = ack.send(result);
            return;
        }
    }

    // Channel closed without explicit FlushAndShutdown: flush any remaining bytes.
    if sticky_error.is_none() {
        if let Err(error) = flush_and_sync(&mut writer) {
            failure.record(&error);
        }
    }
}

/// Configuration for [`StructuredEventLogWriter`].
#[derive(Debug, Clone)]
pub struct StructuredEventLogConfig {
    pub path: PathBuf,
    pub ring_capacity: usize,
    pub batch_size: usize,
    pub poll_interval: Duration,
    pub selectivity_snapshot_interval: Option<Duration>,
}

impl StructuredEventLogConfig {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            ring_capacity: DEFAULT_TELEMETRY_EVENT_RING_CAPACITY,
            batch_size: TELEMETRY_DEFAULT_BATCH_SIZE,
            poll_interval: TELEMETRY_DEFAULT_POLL_INTERVAL,
            selectivity_snapshot_interval: Some(TELEMETRY_DEFAULT_SELECTIVITY_INTERVAL),
        }
    }
}

struct WriterWakeState {
    shutdown: Mutex<bool>,
    condvar: Condvar,
}

impl WriterWakeState {
    fn new() -> Self {
        Self {
            shutdown: Mutex::new(false),
            condvar: Condvar::new(),
        }
    }

    fn request_shutdown(&self) {
        if let Ok(mut guard) = self.shutdown.lock() {
            *guard = true;
            self.condvar.notify_all();
        }
    }

    fn wait_for_interval_or_shutdown(&self, timeout: Duration) -> bool {
        let Ok(guard) = self.shutdown.lock() else {
            return true;
        };
        if *guard {
            return true;
        }
        let Ok((guard, _)) = self.condvar.wait_timeout(guard, timeout) else {
            return true;
        };
        *guard
    }

    fn is_shutdown_requested(&self) -> bool {
        self.shutdown.lock().map(|g| *g).unwrap_or(true)
    }
}

/// Dedicated cold OS thread writer draining a wait-free `rtrb` SPSC ring of
/// [`TelemetryEventRecord`] entries into append-only NDJSON.
pub struct StructuredEventLogWriter {
    wake: Arc<WriterWakeState>,
    failure: Arc<SharedWriterFailure>,
    join_handle: Option<JoinHandle<()>>,
}

impl StructuredEventLogWriter {
    /// Spawn a cold `hft-telemetry-io` writer thread using default ring capacity (`16_384`).
    pub fn spawn(
        path: impl AsRef<Path>,
        telemetry: Arc<EngineTelemetry>,
    ) -> Result<(TelemetryEventProducer, Self), IntakeError> {
        Self::spawn_with_config(StructuredEventLogConfig::new(path), telemetry)
    }

    /// Spawn a cold `hft-telemetry-io` writer thread with custom configuration.
    pub fn spawn_with_config(
        config: StructuredEventLogConfig,
        telemetry: Arc<EngineTelemetry>,
    ) -> Result<(TelemetryEventProducer, Self), IntakeError> {
        if let Some(parent) = config.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| IntakeError::DurableState(error.to_string()))?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&config.path)
            .map_err(|error| IntakeError::DurableState(error.to_string()))?;
        let writer = BufWriter::new(file);
        let (producer, consumer) =
            create_telemetry_event_ring(config.ring_capacity, Arc::clone(&telemetry));
        let wake = Arc::new(WriterWakeState::new());
        let failure = Arc::new(SharedWriterFailure::new());

        let thread_wake = Arc::clone(&wake);
        let thread_failure = Arc::clone(&failure);
        let ctx = TelemetryWriterContext {
            batch_size: config.batch_size.max(1),
            poll_interval: config.poll_interval,
            selectivity_interval: config.selectivity_snapshot_interval,
        };

        let join_handle = std::thread::Builder::new()
            .name("hft-telemetry-io".to_string())
            .spawn(move || {
                run_structured_telemetry_writer(
                    consumer,
                    writer,
                    telemetry,
                    ctx,
                    thread_wake,
                    thread_failure,
                );
            })
            .map_err(|error| {
                IntakeError::DurableState(format!(
                    "failed to spawn hft-telemetry-io thread: {error}"
                ))
            })?;

        Ok((
            producer,
            Self {
                wake,
                failure,
                join_handle: Some(join_handle),
            },
        ))
    }

    /// Signal the cold writer to drain all remaining ring items, flush and `sync_data`,
    /// and join the OS thread.
    pub async fn flush_and_shutdown(mut self) -> Result<(), IntakeError> {
        self.wake.request_shutdown();
        if let Some(handle) = self.join_handle.take() {
            tokio::task::spawn_blocking(move || handle.join())
                .await
                .map_err(|error| {
                    IntakeError::DurableState(format!("telemetry join task failed: {error}"))
                })?
                .map_err(|_| {
                    IntakeError::DurableState("hft-telemetry-io thread panicked".to_string())
                })?;
        }
        self.failure.check()
    }
}

impl Drop for StructuredEventLogWriter {
    fn drop(&mut self) {
        self.wake.request_shutdown();
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

fn write_telemetry_record(
    writer: &mut BufWriter<File>,
    record: &TelemetryEventRecord,
) -> Result<(), IntakeError> {
    serde_json::to_writer(&mut *writer, record)
        .map_err(|error| IntakeError::DurableState(error.to_string()))?;
    writer
        .write_all(b"\n")
        .map_err(|error| IntakeError::DurableState(error.to_string()))
}

struct TelemetryWriterContext {
    batch_size: usize,
    poll_interval: Duration,
    selectivity_interval: Option<Duration>,
}

fn run_structured_telemetry_writer(
    mut consumer: TelemetryEventConsumer,
    mut writer: BufWriter<File>,
    telemetry: Arc<EngineTelemetry>,
    ctx: TelemetryWriterContext,
    wake: Arc<WriterWakeState>,
    failure: Arc<SharedWriterFailure>,
) {
    let mut batch = Vec::with_capacity(ctx.batch_size);
    let mut last_selectivity = SelectivityCountersSnapshot::default();
    let mut last_selectivity_emit = Instant::now();
    let mut failed = false;

    loop {
        batch.clear();
        let drained = consumer.drain_batch(&mut batch, ctx.batch_size);
        let mut wrote_any = false;

        if drained > 0 && !failed {
            for record in &batch {
                if let Err(error) = write_telemetry_record(&mut writer, record) {
                    failure.record(&error);
                    failed = true;
                    break;
                }
            }
            wrote_any = !failed;
        }

        if !failed {
            if let Some(interval) = ctx.selectivity_interval {
                if last_selectivity_emit.elapsed() >= interval {
                    let current = telemetry.selectivity.snapshot();
                    if current != last_selectivity {
                        let record = TelemetryEventRecord::SelectivitySnapshot {
                            timestamp_us: now_micros(),
                            counters: current,
                        };
                        if let Err(error) = write_telemetry_record(&mut writer, &record) {
                            failure.record(&error);
                            failed = true;
                        } else {
                            last_selectivity = current;
                            wrote_any = true;
                        }
                    }
                    last_selectivity_emit = Instant::now();
                }
            }
        }

        if wrote_any {
            if let Err(error) = writer
                .flush()
                .map_err(|e| IntakeError::DurableState(e.to_string()))
            {
                failure.record(&error);
                failed = true;
            }
        }

        let shutdown_now = wake.is_shutdown_requested();
        if drained == ctx.batch_size {
            continue;
        }

        if shutdown_now || consumer.is_abandoned() {
            // Final full drain before exiting.
            loop {
                batch.clear();
                let count = consumer.drain_batch(&mut batch, ctx.batch_size);
                if count == 0 {
                    break;
                }
                if !failed {
                    for record in &batch {
                        if let Err(error) = write_telemetry_record(&mut writer, record) {
                            failure.record(&error);
                            failed = true;
                            break;
                        }
                    }
                }
            }
            if !failed {
                let final_selectivity = telemetry.selectivity.snapshot();
                if final_selectivity != last_selectivity {
                    let record = TelemetryEventRecord::SelectivitySnapshot {
                        timestamp_us: now_micros(),
                        counters: final_selectivity,
                    };
                    if let Err(error) = write_telemetry_record(&mut writer, &record) {
                        failure.record(&error);
                        failed = true;
                    }
                }
            }
            if !failed {
                if let Err(error) = flush_and_sync(&mut writer) {
                    failure.record(&error);
                }
            }
            return;
        }

        if wake.wait_for_interval_or_shutdown(ctx.poll_interval) {
            continue;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;
    use ed25519_dalek::SigningKey;
    use governance::attribution::{
        verify_runtime_attribution_event, AttributionKind, AttributionMode, AttributionOutcome,
        SignedRuntimeAttributionEvent,
    };
    use std::collections::BTreeMap;

    fn sample_attribution_event(idx: u64) -> RuntimeAttributionEvent {
        RuntimeAttributionEvent {
            event_id: format!("fill:dep-1:ord-{idx}"),
            deployment_id: "dep-1".to_string(),
            asset_revision_id: "sv:test-v1".to_string(),
            mission_id: Some("mission-1".to_string()),
            mode: AttributionMode::Paper,
            outcome: AttributionOutcome::Healthy,
            kind: AttributionKind::Fill,
            strategy_id: Some("gbdt_wick".to_string()),
            order_id: Some(format!("ord-{idx}")),
            account_id: Some("bybit_linear_paper".to_string()),
            venue: Some("BYBIT_LINEAR".to_string()),
            symbol: Some("BTCUSDT".to_string()),
            metrics: BTreeMap::from([("fill_price".to_string(), 65_000.0 + idx as f64)]),
            reason: None,
            observed_at: DateTime::from_timestamp(1_700_000_000 + idx as i64, 0)
                .expect("valid timestamp"),
        }
    }

    #[tokio::test]
    async fn async_feedback_log_preserves_ed25519_ndjson_wire_format() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("feedback.jsonl");
        let signing_key = SigningKey::from_bytes(&[7_u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let trusted = BTreeMap::from([("runtime-feedback-1".to_string(), verifying_key)]);

        let log = RuntimeFeedbackLog::open(&path, "runtime-feedback-1", signing_key)
            .expect("open feedback log");
        let async_log = AsyncFeedbackLog::spawn(log).expect("spawn async feedback log");

        for idx in 0..25 {
            async_log
                .try_enqueue(sample_attribution_event(idx))
                .expect("enqueue event");
        }
        async_log
            .flush_and_shutdown()
            .await
            .expect("flush and shutdown");

        let raw = std::fs::read_to_string(&path).expect("read feedback.jsonl");
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 25);
        for (idx, line) in lines.iter().enumerate() {
            let signed: SignedRuntimeAttributionEvent =
                serde_json::from_str(line).expect("valid signed NDJSON line");
            verify_runtime_attribution_event(&signed, &trusted)
                .expect("Ed25519 signature and canonical hash must verify");
            assert_eq!(signed.event.event_id, format!("fill:dep-1:ord-{idx}"));
            assert_eq!(signed.key_id, "runtime-feedback-1");
        }
    }

    #[tokio::test]
    async fn structured_event_log_writer_drains_spsc_and_records_selectivity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("execution-telemetry.ndjson");
        let telemetry = Arc::new(EngineTelemetry::new(1_000_000));

        let mut cfg = StructuredEventLogConfig::new(&path);
        cfg.ring_capacity = 64;
        cfg.poll_interval = Duration::from_millis(5);
        cfg.selectivity_snapshot_interval = Some(Duration::from_millis(10));

        let (mut producer, writer) =
            StructuredEventLogWriter::spawn_with_config(cfg, Arc::clone(&telemetry))
                .expect("spawn structured event log writer");

        telemetry
            .selectivity
            .post_only_reject_count
            .fetch_add(3, Ordering::Relaxed);
        telemetry
            .selectivity
            .missed_touch_queue_count
            .fetch_add(2, Ordering::Relaxed);

        assert!(producer.try_push(TelemetryEventRecord::OrderSubmitted {
            timestamp_us: 1_000_100,
            order_id: "ord-1".to_string(),
            symbol: "BTCUSDT".to_string(),
            venue: Some("BYBIT_LINEAR".to_string()),
            strategy_id: "gbdt_wick".to_string(),
            side: "Buy".to_string(),
            quantity: "0.01".to_string(),
            price: Some("65000.0".to_string()),
        }));
        assert!(producer.try_push(TelemetryEventRecord::OrderAck {
            timestamp_us: 1_000_200,
            order_id: "ord-1".to_string(),
            ack_latency_us: Some(100),
        }));
        assert!(producer.try_push(TelemetryEventRecord::OrderFill {
            timestamp_us: 1_000_400,
            order_id: "ord-1".to_string(),
            fill_id: "fill-1".to_string(),
            price: "65000.0".to_string(),
            quantity: "0.01".to_string(),
            fill_latency_us: Some(300),
            end_to_end_latency_us: Some(350),
        }));
        assert!(producer.try_push(TelemetryEventRecord::FillMarkout {
            timestamp_us: 17_000_400,
            fill_ts_us: 1_000_400,
            order_id: "ord-1".to_string(),
            fill_id: "fill-1".to_string(),
            venue: "BYBIT_LINEAR".to_string(),
            symbol: "BTCUSDT".to_string(),
            side: "Buy".to_string(),
            fill_price: "65000".to_string(),
            fill_qty: "0.01".to_string(),
            fee_bps: "5.5".to_string(),
            h0s: "-5.5".to_string(),
            h1s: "4.5".to_string(),
            h2s: "14.5".to_string(),
            h4s: "34.5".to_string(),
            h8s: "-25.5".to_string(),
            h16s: "44.5".to_string(),
        }));

        drop(producer);
        writer
            .flush_and_shutdown()
            .await
            .expect("flush and shutdown structured log");

        let raw = std::fs::read_to_string(&path).expect("read telemetry ndjson");
        let records: Vec<TelemetryEventRecord> = raw
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid telemetry record JSON"))
            .collect();
        assert!(
            records.len() >= 4,
            "expected 3 order events + selectivity snapshot"
        );
        assert!(matches!(
            &records[0],
            TelemetryEventRecord::OrderSubmitted { order_id, .. } if order_id == "ord-1"
        ));
        assert!(matches!(
            &records[1],
            TelemetryEventRecord::OrderAck { order_id, ack_latency_us: Some(100), .. } if order_id == "ord-1"
        ));
        assert!(matches!(
            &records[2],
            TelemetryEventRecord::OrderFill { order_id, fill_id, .. } if order_id == "ord-1" && fill_id == "fill-1"
        ));
        assert!(matches!(
            &records[3],
            TelemetryEventRecord::FillMarkout { order_id, fill_id, h0s, h16s, .. }
                if order_id == "ord-1" && fill_id == "fill-1" && h0s == "-5.5" && h16s == "44.5"
        ));
        assert!(records.iter().any(|record| matches!(
            record,
            TelemetryEventRecord::SelectivitySnapshot { counters, .. }
                if counters.post_only_reject_count == 3 && counters.missed_touch_queue_count == 2
        )));
    }
}
